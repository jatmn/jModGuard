use super::access_roles::{
    AccessRoleWire, AccessRolesBody, AccessRolesResponse, AccessRolesSaveResponse,
};
use super::cases::{
    CaseDeleteRolesResponse, CaseDeleteRolesRevisionResponse, CaseDetailResponse, CaseEvidenceItem,
    CaseEvidenceListResponse, CaseHistoryItem, CaseHistoryResponse, CaseListResponse,
    CaseNoteResponse, DirectoryNameEntry, RemoveCaseResponse,
};
use super::deletions::{
    self, DeletionPreviewResponse, DeletionRequestResponse, DeletionStepResponse,
    GuildDeletionListResponse, HostedGuildInfo, OwnerCreateResponse, OwnerDeletionListResponse,
    OwnerGroupedDeletionRequest, OwnerGuildDeletionRequest, OwnerGuildOutcome, OwnerGuildsResponse,
};
use super::discovery::{DiscoveryCheck, DiscoveryFailureReason, MeDiscoveryFailureWire};
use super::preview::PreviewProfile;
use super::{
    ApiError, LogoutResponse, MeEnrollmentGuildWire, MeGuildAccess, MeGuildWire, MePreviewWire,
    MeResponse, MeUserWire, save,
};
use crate::bot_actions::{Action, MemberSyncOperation};
use crate::db::guild_data::{
    AccessLevel, CaseAction, CaseData, CaseEvidence, CaseHistoryBody, CaseHistoryData, CaseId,
    CaseOutcome, CaseReasonCorrection, CaseRedaction, CaseSort, CaseSource, CaseSourceKind,
    CaseSummary, DeletionOrigin, DeletionRequest, DeletionState, ErasureCounts, ErasurePreview,
    TextEvidence, VerificationMethod,
};
use crate::db::{BOT_ACTION_STATES, BotAction, CoreErasurePreview, ManagedServerStatus};
use axum::response::IntoResponse;
use jmodguard::ban_reason::BanAttemptTag;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const ID_ADMIN: i64 = 9_007_199_254_740_993;
const ID_USER: i64 = 234_567_890_123_456_789;
const ID_CHAN: i64 = 345_678_901_234_567_890;
const ID_ADMIN_S: &str = "9007199254740993";
const ID_GUILD_S: &str = "123456789012345678";
const ID_USER_S: &str = "234567890123456789";
const ID_CHAN_S: &str = "345678901234567890";
const ID_MSG_S: &str = "456789012345678901";
const ID_ATT_S: &str = "567890123456789012";
const ID_ROLE_S: &str = "678901234567890123";
const HEX_01: &str = "0123456789abcdef0123456789abcdef";
const HEX_FE: &str = "fedcba9876543210fedcba9876543210";
const NOW_MS: i64 = 1_740_000_010_000;

fn rep(ch: &str, n: usize) -> String {
    ch.repeat(n)
}

/// Collect every variant of a wire enum by stepping through an exhaustive
/// `match` chain. Adding a variant forces updating the `next` match, which
/// directly emits the new variant into the serialized contract fixture.
fn collect_chain<T>(first: T, mut next: impl FnMut(&T) -> Option<T>) -> Vec<T> {
    let mut items = Vec::new();
    let mut cursor = Some(first);
    while let Some(item) = cursor {
        let following = next(&item);
        items.push(item);
        cursor = following;
    }
    items
}

/// Exhaustively enumerate unit variants of a wire enum (no wildcard arm).
macro_rules! enum_chain {
    (@step $ty:path, $first:ident, [$($arms:tt)*], $cur:ident, $next:ident $(, $rest:ident)*) => {
        enum_chain!(
            @step $ty, $first,
            [$($arms)* <$ty>::$cur => Some(<$ty>::$next),],
            $next $(, $rest)*
        )
    };
    (@step $ty:path, $first:ident, [$($arms:tt)*], $last:ident) => {
        collect_chain(<$ty>::$first, |v| match v {
            $($arms)*
            <$ty>::$last => None,
        })
    };
    ($ty:path: $first:ident $(, $rest:ident)* $(,)?) => {
        enum_chain!(@step $ty, $first, [], $first $(, $rest)*)
    };
}

/// Exhaustively enumerate payload-carrying variants of a wire enum (no wildcard arm).
macro_rules! variant_chain {
    (@step $first:expr, [$($arms:tt)*], $cur:pat, $next_pat:pat => $next_val:expr $(, $rest_pat:pat => $rest_val:expr)*) => {
        variant_chain!(
            @step $first,
            [$($arms)* $cur => Some($next_val),],
            $next_pat $(, $rest_pat => $rest_val)*
        )
    };
    (@step $first:expr, [$($arms:tt)*], $last:pat) => {
        collect_chain($first, |v| match v {
            $($arms)*
            $last => None,
        })
    };
    ($first_pat:pat => $first_val:expr $(, $rest_pat:pat => $rest_val:expr)* $(,)?) => {
        variant_chain!(@step $first_val, [], $first_pat $(, $rest_pat => $rest_val)*)
    };
}

/// Compile-time struct field exhaustiveness guard (no `..` wildcard): adding or
/// removing any field on `$ty` fails compilation even when `#[serde(default)]`
/// and `skip_serializing_if` are present.
macro_rules! assert_fields {
    ($val:expr, $ty:path: $($field:ident),+ $(,)?) => {{
        let $ty { $($field: _,)+ } = $val;
    }};
}

/// Deserialize a checked-in contract fixture value into `$ty` and enforce
/// compile-time field exhaustiveness in one step.
macro_rules! fixture_checked {
    ($expected:expr, $path:expr, $ty:path: $($field:ident),+ $(,)?) => {{
        let val: $ty = from_fixture($expected, $path);
        assert_fields!(&val, $ty: $($field),+);
        val
    }};
}

fn ptr<'a>(root: &'a Value, path: &str) -> &'a Value {
    root.pointer(path)
        .unwrap_or_else(|| panic!("missing contract fixture path {path}"))
}

fn parse_json<T: DeserializeOwned>(val: Value) -> T {
    serde_json::from_value(val)
        .unwrap_or_else(|e| panic!("deserialize {} failed: {e}", std::any::type_name::<T>()))
}

fn from_fixture<T: DeserializeOwned>(expected: &Value, path: &str) -> T {
    parse_json(ptr(expected, path).clone())
}

fn owner_ok<T>(guild_id: &str, ok: T) -> OwnerGuildOutcome<T> {
    OwnerGuildOutcome::Ok {
        guild_id: guild_id.into(),
        ok: Box::new(ok),
    }
}

fn owner_err<T>(
    guild_id: &str,
    error: &str,
    code: Option<&'static str>,
    request_id: Option<&str>,
) -> OwnerGuildOutcome<T> {
    OwnerGuildOutcome::Err {
        guild_id: guild_id.into(),
        error: error.into(),
        code,
        request_id: request_id.map(str::to_owned),
    }
}

fn sample_names_map() -> BTreeMap<String, DirectoryNameEntry> {
    BTreeMap::from([
        (
            ID_GUILD_S.into(),
            DirectoryNameEntry {
                display_name: "Alice".into(),
                username: Some("alice".into()),
            },
        ),
        (
            ID_ADMIN_S.into(),
            DirectoryNameEntry {
                display_name: "Moderator".into(),
                username: None,
            },
        ),
    ])
}

async fn save_error_wire(error: save::SaveError) -> Value {
    let response = ApiError(error.into()).into_response();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .expect("read ApiError response body");
    let body: Value = serde_json::from_slice(&bytes).expect("parse ApiError JSON");
    json!({ "status": status, "body": body })
}

fn build_deletions_fixture(expected: &Value) -> Value {
    let complete_request = fixture_checked!(
        expected, "/deletions/sample_complete_request",
        DeletionRequest: request_id, origin, state, subject_id, created_by, created_at_ms,
        verified_by, verified_at_ms, verification, confirmed_by, confirmed_at_ms, attempts,
        attention, result, updated_at_ms, completed_at_ms, expires_at_ms
    );
    let active_request: DeletionRequest =
        from_fixture(expected, "/deletions/sample_active_request");
    assert_fields!(
        &complete_request.result,
        ErasureCounts: directory_entries, message_snapshots, cases_redacted, history_entries,
        evidence_items, audit_records, core_records, retained_active_bans
    );

    let sample_preview = ErasurePreview {
        directory_entries: 1,
        message_snapshots: 2,
        cases_about: 3,
        cases_mentioning: 4,
        history_entries: 5,
        evidence_items: 6,
        audit_records: 7,
        moderation_in_progress: true,
    };
    let preview_response = DeletionPreviewResponse {
        subject_id: ID_GUILD_S.into(),
        guild: sample_preview.clone(),
        core: CoreErasurePreview {
            warnings: 2,
            bans: 1,
            audit_log_entries: 4,
            active_bans: 1,
        },
    };
    let retention = deletions::retention();
    let req_id = active_request.request_id.as_str();
    let err_plain = owner_err(ID_CHAN_S, "guild database unavailable", None, None);
    let owner_create_responses = variant_chain!(
        OwnerCreateResponse::Created { .. } => OwnerCreateResponse::Created {
            request_id: req_id.into(),
            guilds: vec![
                owner_ok(ID_GUILD_S, active_request.clone()),
                owner_err(
                    ID_USER_S,
                    "An active deletion request already exists for this account.",
                    Some("deletion_request_active"),
                    Some(HEX_01),
                ),
                err_plain.clone(),
            ],
        },
        OwnerCreateResponse::Unreadable { .. } => OwnerCreateResponse::Unreadable {
            error: "Some guild databases could not be inspected.".into(),
            code: "deletion_owner_stores_unreadable",
            request_id: req_id.into(),
            written: false,
            existing_guilds: vec![ID_GUILD_S.into()],
            guilds: vec![err_plain.clone()],
        },
    );

    json!({
        "origins": enum_chain!(DeletionOrigin: Guild, Operator),
        "states": enum_chain!(DeletionState: Verifying, Verified, Queued, Attention, Complete),
        "verification_methods": enum_chain!(
            VerificationMethod: DiscordDm, ServerMessage, SignedInTicket, OtherChannel
        ),
        "sample_complete_request": complete_request,
        "sample_active_request": active_request,
        "sample_preview": sample_preview,
        "sample_guild_list_response": GuildDeletionListResponse {
            enrollment_id: "enr_01".into(),
            requests: vec![complete_request.clone(), active_request.clone()],
            retention: retention.clone(),
        },
        "sample_request_response": DeletionRequestResponse {
            request: active_request.clone(),
        },
        "sample_step_responses": vec![
            DeletionStepResponse { request: Some(active_request.clone()) },
            DeletionStepResponse { request: None },
        ],
        "sample_preview_response": preview_response,
        "sample_owner_list_response": OwnerDeletionListResponse {
            requests: vec![OwnerGroupedDeletionRequest {
                request_id: req_id.into(),
                guilds: vec![OwnerGuildDeletionRequest {
                    guild_id: ID_GUILD_S.into(),
                    request: active_request.clone(),
                }],
                recovery_open: true,
            }],
            hosted_guilds: vec![HostedGuildInfo {
                guild_id: ID_GUILD_S.into(),
                joined_at_ms: 1_739_000_000_000,
            }],
            unavailable_guilds: vec![ID_USER_S.into()],
            retention,
        },
        "sample_owner_create_responses": owner_create_responses,
        "sample_owner_step_response": OwnerGuildsResponse {
            request_id: req_id.into(),
            guilds: vec![
                owner_ok(ID_GUILD_S, Some(active_request.clone())),
                owner_ok(ID_USER_S, None),
                owner_err(ID_CHAN_S, "guild database unavailable", None, None),
            ],
        },
        "sample_owner_preview_response": OwnerGuildsResponse {
            request_id: req_id.into(),
            guilds: vec![
                owner_ok(ID_GUILD_S, preview_response),
                owner_err(
                    ID_CHAN_S,
                    "guild database unavailable",
                    Some("deletion_store_unavailable"),
                    None,
                ),
            ],
        },
    })
}

fn build_cases_fixture(expected: &Value, names: &BTreeMap<String, DirectoryNameEntry>) -> Value {
    let op_id = CaseId::try_from(HEX_01.to_owned()).expect("valid case operation id");
    let obs_id = CaseId::try_from(HEX_FE.to_owned()).expect("valid case observation id");
    let sources = variant_chain!(
        CaseSource::Application { .. } => CaseSource::Application { operation_id: op_id },
        CaseSource::GatewayObservation { .. } => CaseSource::GatewayObservation {
            observation_id: obs_id.clone(),
        },
        CaseSource::DiscordAudit { .. } => CaseSource::DiscordAudit { entry_id: ID_ADMIN },
    );
    let summary = fixture_checked!(
        expected, "/cases/sample_summary",
        CaseSummary: action, outcome, subject_id, actor_id, source_kind, occurred_at_ms,
        subject_redacted, actor_redacted
    );
    let redacted_summary: CaseSummary = from_fixture(expected, "/cases/sample_redacted_summary");

    let mut sample_case = fixture_checked!(
        expected, "/cases/sample_case",
        CaseData: ban_attempt_tag, source, action, outcome, subject_id, actor_id,
        occurred_at_ms, reason, evidence, redacted
    );
    // Explicitly populate #[serde(skip)] field to verify it never leaks onto the wire.
    sample_case.ban_attempt_tag =
        Some(BanAttemptTag::try_from("0123456789abcdef0123".to_owned()).expect("valid ban tag"));
    let redacted_case: CaseData = from_fixture(expected, "/cases/sample_redacted_case");
    assert_fields!(&sample_case.redacted, CaseRedaction: subject, actor, reason, evidence, mentions);
    match &sample_case.evidence {
        CaseEvidence::Text(items) => {
            assert_eq!(items.len(), 1);
            assert_fields!(
                &items[0],
                TextEvidence: channel_id, message_id, author_id, occurred_at_ms, text
            );
        }
        other => panic!("expected CaseEvidence::Text in sample_case, got {other:?}"),
    }

    let remove_response = fixture_checked!(
        expected, "/cases/sample_remove_response",
        RemoveCaseResponse: removed, cleanup_pending, discord_action_reversed
    );

    let history_bodies = variant_chain!(
        CaseHistoryBody::Note { .. } => CaseHistoryBody::Note {
            text: "Reviewed evidence with moderation team.".into(),
        },
        CaseHistoryBody::Correction { .. } => CaseHistoryBody::Correction {
            outcome: Some(CaseOutcome::Succeeded),
            reason: Some(CaseReasonCorrection::Set("Confirmed spam wave".into())),
            explanation: "Clarified reason after review".into(),
        },
        CaseHistoryBody::Policy { .. } => CaseHistoryBody::Policy {
            rule_id: "mention_spam".into(),
            revision: "rev_01".into(),
            description: "Limits mass mentions".into(),
        },
        CaseHistoryBody::Removed {} => CaseHistoryBody::Removed {},
    );
    let history: Vec<CaseHistoryItem> = history_bodies
        .into_iter()
        .enumerate()
        .map(|(idx, body)| {
            let removed = matches!(body, CaseHistoryBody::Removed {});
            CaseHistoryItem {
                id: format!("hist_{:02}", idx + 1),
                sequence: (idx + 1).to_string(),
                entry: CaseHistoryData {
                    actor_id: (!removed).then_some(ID_ADMIN),
                    recorded_at_ms: NOW_MS + (idx as i64) * 1_000,
                    body,
                    actor_removed: removed,
                },
            }
        })
        .collect();

    json!({
        "actions": enum_chain!(CaseAction: Ban, Delete, Kick, Warning, Timeout, Unban, TimeoutRemoval),
        "outcomes": enum_chain!(CaseOutcome: Attempted, Succeeded, Failed, Uncertain),
        "source_kinds": enum_chain!(CaseSourceKind: Application, GatewayObservation, DiscordAudit),
        "sorts": enum_chain!(CaseSort: Date, Case, Action, Subject, Actor, Outcome),
        "reason_corrections": variant_chain!(
            CaseReasonCorrection::Clear => CaseReasonCorrection::Clear,
            CaseReasonCorrection::Set(_) => CaseReasonCorrection::Set("Updated moderation reason".into()),
        ),
        "sample_sources": sources,
        "sample_summary": summary,
        "sample_redacted_summary": redacted_summary,
        "sample_case": sample_case,
        "sample_redacted_case": redacted_case,
        "sample_list_response": CaseListResponse {
            cases: vec![HEX_01.into()],
            summaries: BTreeMap::from([(HEX_01.into(), summary)]),
            names: names.clone(),
            can_delete: true,
            next_cursor: Some("cursor_cases_02".into()),
            total: Some(42),
        },
        "sample_detail_response": CaseDetailResponse {
            id: HEX_01.into(),
            case: sample_case,
            names: names.clone(),
            can_delete: true,
        },
        "sample_history_response": CaseHistoryResponse { history, names: names.clone() },
        "sample_note_response": CaseNoteResponse { result: "created".into() },
        "sample_remove_response": remove_response,
        "sample_evidence_list_response": CaseEvidenceListResponse {
            evidence: vec![CaseEvidenceItem {
                id: "ev_01".into(),
                bytes: 4_096,
                sha256: rep("a", 64),
                channel_id: ID_CHAN_S.into(),
                message_id: ID_MSG_S.into(),
                attachment_id: ID_ATT_S.into(),
            }],
        },
        "sample_delete_roles_response": CaseDeleteRolesResponse {
            roles: vec![ID_ROLE_S.into()],
            revision: "rev_case_del_01".into(),
            can_delete: true,
            delegated_roles_require_member_scope: false,
        },
        "sample_delete_roles_revision_response": CaseDeleteRolesRevisionResponse {
            revision: "rev_case_del_02".into(),
        },
    })
}

fn build_session_fixture(expected: &Value) -> Value {
    let access_body = fixture_checked!(
        expected, "/session/sample_access_roles_body",
        AccessRolesBody: roles, revision
    );
    let access_roles_resp = |roles, rev: &str, del: Option<Vec<String>>| AccessRolesResponse {
        roles,
        revision: rev.into(),
        ttl_secs: super::MEMBER_ROLES_TTL.as_secs(),
        case_delete_roles: del,
    };

    json!({
        "guild_access_levels": enum_chain!(MeGuildAccess: None, Dashboard, Moderator, Settings, Manage),
        "access_levels": enum_chain!(AccessLevel: Dashboard, Moderator, Settings),
        "preview_profiles": enum_chain!(PreviewProfile: Administrator, Moderator, Settings, Member),
        "discovery_checks": enum_chain!(DiscoveryCheck: ServerList, RoleAccess),
        "discovery_failure_reasons": enum_chain!(DiscoveryFailureReason: RateLimited, TimedOut, DiscordUnavailable, DatabaseUnavailable, Internal),
        "sample_me": MeResponse {
            user: MeUserWire {
                id: ID_ADMIN_S.into(),
                username: "admin_user".into(),
                global_name: Some("Admin User".into()),
                avatar_url: format!("https://cdn.discordapp.com/avatars/{ID_ADMIN_S}/abcdef0123456789.png"),
            },
            guilds: vec![MeGuildWire {
                id: ID_GUILD_S.into(),
                name: "Example Server".into(),
                icon: Some("icon_hash_1".into()),
                manage: true,
                access: MeGuildAccess::Manage,
                can_ban_members: true,
                can_delete_cases: true,
                can_handle_deletions: true,
                enrolled: true,
            }],
            enrollment_guilds: vec![MeEnrollmentGuildWire {
                id: ID_USER_S.into(),
                name: "Pending Server".into(),
                icon: None,
                enrolled: false,
                enrollment_status: ManagedServerStatus::Pending,
            }],
            enrollment_statuses: BTreeMap::from([(ID_GUILD_S.into(), ManagedServerStatus::SetUp)]),
            role_scope_missing: false,
            role_discovery_incomplete: true,
            discovery_failures: vec![MeDiscoveryFailureWire {
                check: DiscoveryCheck::RoleAccess,
                guild_id: Some(ID_MSG_S.into()),
                guild_name: Some("Role Server".into()),
                reason: DiscoveryFailureReason::RateLimited,
                retry_after: Some(30),
            }],
            is_bot_owner: false,
            is_system_admin: true,
            install_url: Some("https://discord.com/oauth2/authorize?client_id=1234567890".into()),
            can_enroll_server: true,
            can_request_server_enrollment: true,
            needs_server_approval: false,
            preview: Some(MePreviewWire {
                guild_id: ID_GUILD_S.into(),
                profile: PreviewProfile::Moderator,
            }),
        },
        "sample_logout": LogoutResponse { return_to: "/dashboard".into() },
        "sample_access_roles": access_roles_resp(
            vec![
                AccessRoleWire { role_id: ID_CHAN_S.into(), level: AccessLevel::Moderator },
                AccessRoleWire { role_id: ID_MSG_S.into(), level: AccessLevel::Settings },
            ],
            "rev_access_01",
            Some(vec![ID_ATT_S.into()]),
        ),
        "sample_access_roles_without_delete": access_roles_resp(
            vec![AccessRoleWire { role_id: ID_CHAN_S.into(), level: AccessLevel::Dashboard }],
            "rev_access_02",
            None,
        ),
        "sample_access_roles_save": AccessRolesSaveResponse {
            revision: "rev_access_03".into(),
            roles: vec![AccessRoleWire { role_id: ID_CHAN_S.into(), level: AccessLevel::Settings }],
        },
        "sample_access_roles_body": access_body,
    })
}

async fn build_live_contract_fixtures(expected: &Value) -> Value {
    let action_payloads = variant_chain!(
        Action::Ban { .. } => Action::Ban {
            user_id: ID_USER,
            reason: "spam".into(),
            delete_message_days: 1,
            duration_minutes: Some(60),
        },
        Action::Unban { .. } => Action::Unban {
            user_id: ID_USER,
            reason: "appeal accepted".into(),
        },
        Action::SetLogChannel { .. } => Action::SetLogChannel {
            event: "member_ban".into(),
            channel_id: Some(ID_CHAN),
        },
        Action::MemberSync { .. } => Action::MemberSync {
            operation: MemberSyncOperation::Reconcile,
        },
        Action::LeaveGuild {} => Action::LeaveGuild {},
    );
    let sample_action: BotAction = from_fixture(expected, "/bot_actions/sample_action");
    assert_eq!(sample_action.action, action_payloads[0]);

    let mut save_errors = serde_json::Map::new();
    for err in enum_chain!(save::SaveError: Pending, Unknown, Expired) {
        let key = match err {
            save::SaveError::Pending => "pending",
            save::SaveError::Unknown => "unknown",
            save::SaveError::Expired => "expired",
        };
        save_errors.insert(key.into(), save_error_wire(err).await);
    }

    json!({
        "deletions": build_deletions_fixture(expected),
        "bot_actions": {
            "states": BOT_ACTION_STATES,
            "member_sync_operations": enum_chain!(MemberSyncOperation: Pause, Resume, Retry, Reconcile),
            "sample_action_payloads": action_payloads,
            "sample_action": sample_action,
        },
        "save_errors": Value::Object(save_errors),
        "cases": build_cases_fixture(expected, &sample_names_map()),
        "session": build_session_fixture(expected),
    })
}

/// Only these sections are compared with the live Rust types. The rest of
/// `api_contract_fixtures.json` is checked by the frontend contract test alone.
#[tokio::test]
async fn api_contract_fixtures_match_live_rust_serializers() {
    let expected: Value =
        serde_json::from_str(include_str!("api_contract_fixtures.json")).expect("valid fixture");
    let actual = build_live_contract_fixtures(&expected).await;
    for (section, live) in actual.as_object().expect("fixture sections") {
        assert_eq!(
            live, &expected[section],
            "{section} in api_contract_fixtures.json drifted from live Rust API serialization; update api_contract_fixtures.json and frontend/api-types.d.ts together"
        );
    }
}
