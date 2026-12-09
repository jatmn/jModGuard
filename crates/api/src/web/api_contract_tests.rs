use super::deletions::VerifyBody;
use super::list_controls::{ListQuery, SortDirection};
use super::{ApiError, resources, save};
use crate::bot_actions::{Action, MemberSyncOperation};
use crate::db::guild_data::{
    DeletionOrigin, DeletionRequest, DeletionRequestId, DeletionState, ErasureCounts,
    ErasurePreview, VerificationMethod,
};
use crate::db::{BOT_ACTION_STATES, BotAction};
use axum::response::IntoResponse;
use jmodguard::cgroup::{CgroupScopes, CpuLimit, MemoryLimit, MemorySource, MemoryUse};
use jmodguard::resources::{DiskUse, ProcessInfo, ProcessStatus};
use serde_json::{Value, json};
use std::collections::BTreeMap;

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

fn all_deletion_origins() -> Vec<DeletionOrigin> {
    collect_chain(DeletionOrigin::Guild, |origin| match origin {
        DeletionOrigin::Guild => Some(DeletionOrigin::Operator),
        DeletionOrigin::Operator => None,
    })
}

fn all_deletion_states() -> Vec<DeletionState> {
    collect_chain(DeletionState::Verifying, |state| match state {
        DeletionState::Verifying => Some(DeletionState::Verified),
        DeletionState::Verified => Some(DeletionState::Queued),
        DeletionState::Queued => Some(DeletionState::Attention),
        DeletionState::Attention => Some(DeletionState::Complete),
        DeletionState::Complete => None,
    })
}

fn all_verification_methods() -> Vec<VerificationMethod> {
    collect_chain(VerificationMethod::DiscordDm, |method| match method {
        VerificationMethod::DiscordDm => Some(VerificationMethod::ServerMessage),
        VerificationMethod::ServerMessage => Some(VerificationMethod::SignedInTicket),
        VerificationMethod::SignedInTicket => Some(VerificationMethod::OtherChannel),
        VerificationMethod::OtherChannel => None,
    })
}

fn all_member_sync_operations() -> Vec<MemberSyncOperation> {
    collect_chain(MemberSyncOperation::Pause, |op| match op {
        MemberSyncOperation::Pause => Some(MemberSyncOperation::Resume),
        MemberSyncOperation::Resume => Some(MemberSyncOperation::Retry),
        MemberSyncOperation::Retry => Some(MemberSyncOperation::Reconcile),
        MemberSyncOperation::Reconcile => None,
    })
}

fn all_sample_actions() -> Vec<Action> {
    collect_chain(
        Action::Ban {
            user_id: 234567890123456789,
            reason: "spam".to_owned(),
            delete_message_days: 1,
            duration_minutes: Some(60),
        },
        |action| match action {
            Action::Ban { .. } => Some(Action::Unban {
                user_id: 234567890123456789,
                reason: "appeal accepted".to_owned(),
            }),
            Action::Unban { .. } => Some(Action::SetLogChannel {
                event: "member_ban".to_owned(),
                channel_id: Some(345678901234567890),
            }),
            Action::SetLogChannel { .. } => Some(Action::MemberSync {
                operation: MemberSyncOperation::Reconcile,
            }),
            Action::MemberSync { .. } => Some(Action::LeaveGuild {}),
            Action::LeaveGuild {} => None,
        },
    )
}

fn all_save_errors() -> Vec<(&'static str, save::SaveError)> {
    collect_chain(
        ("pending", save::SaveError::Pending),
        |(_, err)| match err {
            save::SaveError::Pending => Some(("unknown", save::SaveError::Unknown)),
            save::SaveError::Unknown => Some(("expired", save::SaveError::Expired)),
            save::SaveError::Expired => None,
        },
    )
}

fn all_cpu_limits() -> Vec<CpuLimit> {
    collect_chain(CpuLimit::Millicores(1_500), |limit| match limit {
        CpuLimit::Millicores(_) => Some(CpuLimit::Unlimited),
        CpuLimit::Unlimited => None,
    })
}

fn all_memory_limits() -> Vec<MemoryLimit> {
    collect_chain(MemoryLimit::Bytes(536_870_912), |limit| match limit {
        MemoryLimit::Bytes(_) => Some(MemoryLimit::Unlimited),
        MemoryLimit::Unlimited => None,
    })
}

fn all_memory_sources() -> Vec<MemorySource> {
    collect_chain(MemorySource::CgroupStat, |source| match source {
        MemorySource::CgroupStat => Some(MemorySource::CgroupUsage),
        MemorySource::CgroupUsage => None,
    })
}

fn all_sort_directions() -> Vec<SortDirection> {
    collect_chain(SortDirection::Asc, |dir| match dir {
        SortDirection::Asc => Some(SortDirection::Desc),
        SortDirection::Desc => None,
    })
}

async fn save_error_wire(error: save::SaveError) -> Value {
    let response = ApiError(error.into()).into_response();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .expect("read ApiError response body");
    let body: Value = serde_json::from_slice(&bytes).expect("parse ApiError JSON");
    json!({
        "status": status,
        "body": body,
    })
}

async fn build_live_contract_fixtures() -> Value {
    let complete_request = DeletionRequest {
        request_id: DeletionRequestId::try_from("0123456789abcdef0123456789abcdef".to_owned())
            .expect("valid request id"),
        origin: DeletionOrigin::Guild,
        state: DeletionState::Complete,
        subject_id: None,
        created_by: 9007199254740993,
        created_at_ms: 1_740_000_000_000,
        verified_by: Some(9007199254740993),
        verified_at_ms: Some(1_740_000_060_000),
        verification: Some(VerificationMethod::DiscordDm),
        confirmed_by: Some(9007199254740993),
        confirmed_at_ms: Some(1_740_000_120_000),
        attempts: 1,
        attention: None,
        result: ErasureCounts {
            directory_entries: 1,
            message_snapshots: 2,
            cases_redacted: 3,
            history_entries: 4,
            evidence_items: 5,
            audit_records: 6,
            core_records: 7,
            retained_active_bans: 1,
        },
        updated_at_ms: 1_740_000_180_000,
        completed_at_ms: Some(1_740_000_180_000),
        expires_at_ms: Some(1_747_776_180_000),
    };

    let active_request = DeletionRequest {
        request_id: DeletionRequestId::try_from("fedcba9876543210fedcba9876543210".to_owned())
            .expect("valid request id"),
        origin: DeletionOrigin::Operator,
        state: DeletionState::Attention,
        subject_id: Some(123456789012345678),
        created_by: 9007199254740993,
        created_at_ms: 1_740_000_000_000,
        verified_by: Some(9007199254740993),
        verified_at_ms: Some(1_740_000_060_000),
        verification: Some(VerificationMethod::SignedInTicket),
        confirmed_by: Some(9007199254740993),
        confirmed_at_ms: Some(1_740_000_120_000),
        attempts: 2,
        attention: Some("moderation_in_progress".to_owned()),
        result: ErasureCounts::default(),
        updated_at_ms: 1_740_000_240_000,
        completed_at_ms: None,
        expires_at_ms: None,
    };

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

    let sample_action_payloads = all_sample_actions();
    let sample_action: BotAction = serde_json::from_value(json!({
        "id": "act_01",
        "guild_id": "123456789012345678",
        "actor_id": "9007199254740993",
        "action": sample_action_payloads[0],
        "state": "running",
        "outcome": null,
        "enrollment_id": "enr_01",
        "joined_at_ns": "1740000000000000000",
        "created_at": 1_740_000_000,
        "expires_at": 1_740_000_600,
    }))
    .expect("valid BotAction wire fixture");

    let mut save_errors = serde_json::Map::new();
    for (key, err) in all_save_errors() {
        save_errors.insert(key.to_owned(), save_error_wire(err).await);
    }

    let now_ms = 1_740_000_010_000_i64;
    let available_status = ProcessStatus {
        sampled_at_ms: Some(now_ms - 4_000),
        interval_ms: 5_000,
        info: ProcessInfo {
            version: "0.2.5".to_owned(),
            commit: Some("abcdef1".to_owned()),
            started_at_ms: now_ms - 600_000,
            pod: Some("api-1".to_owned()),
            region: Some("us-east".to_owned()),
            ready: true,
            cpu_limit: Some(CpuLimit::Millicores(1_500)),
            schedulable_cpus: Some(2),
        },
        cpu_tenths: Some(300),
        memory: Some(MemoryUse {
            program_bytes: 134_217_728,
            limit: MemoryLimit::Bytes(536_870_912),
            source: MemorySource::CgroupStat,
        }),
        cgroup_scopes: CgroupScopes::default(),
        disk: vec![DiskUse {
            kind: "tmp".to_owned(),
            path: Some("/tmp".to_owned()),
            bytes: Some(4_096),
            limit_bytes: Some(1_073_741_824),
            complete: true,
            reason: None,
        }],
        gauges: BTreeMap::from([("active_sessions".to_owned(), 3)]),
    };

    let stale_status = ProcessStatus {
        sampled_at_ms: Some(now_ms - 60_000),
        interval_ms: 5_000,
        info: ProcessInfo {
            version: "0.2.5".to_owned(),
            commit: None,
            started_at_ms: now_ms - 600_000,
            pod: None,
            region: None,
            ready: true,
            cpu_limit: Some(CpuLimit::Unlimited),
            schedulable_cpus: Some(4),
        },
        cpu_tenths: Some(125),
        memory: Some(MemoryUse {
            program_bytes: 67_108_864,
            limit: MemoryLimit::Unlimited,
            source: MemorySource::CgroupUsage,
        }),
        cgroup_scopes: CgroupScopes::default(),
        disk: Vec::new(),
        gauges: BTreeMap::new(),
    };

    json!({
        "deletions": {
            "origins": all_deletion_origins(),
            "states": all_deletion_states(),
            "verification_methods": all_verification_methods(),
            "sample_complete_request": complete_request,
            "sample_active_request": active_request,
            "sample_preview": sample_preview,
        },
        "bot_actions": {
            "states": BOT_ACTION_STATES,
            "member_sync_operations": all_member_sync_operations(),
            "sample_action_payloads": sample_action_payloads,
            "sample_action": sample_action,
        },
        "save_errors": Value::Object(save_errors),
        "resources": {
            "now_ms": now_ms,
            "cpu_limits": all_cpu_limits(),
            "memory_limits": all_memory_limits(),
            "memory_sources": all_memory_sources(),
            "current_available": resources::current(Some(&available_status), now_ms),
            "current_stale": resources::current(Some(&stale_status), now_ms),
            "current_unavailable": resources::current(None, now_ms),
        },
        "list_controls": {
            "sort_directions": all_sort_directions(),
        },
    })
}

#[tokio::test]
async fn api_contract_fixtures_match_live_rust_serializers() {
    let expected: Value =
        serde_json::from_str(include_str!("api_contract_fixtures.json")).expect("valid fixture");
    let actual = build_live_contract_fixtures().await;
    assert_eq!(
        actual, expected,
        "api_contract_fixtures.json drifted from live Rust API serialization; update api_contract_fixtures.json and frontend/api-types.d.ts together"
    );

    // Private DB fields must never leak onto the wire.
    assert!(
        actual["bot_actions"]["sample_action"]
            .get("claim")
            .is_none()
    );
    assert!(
        actual["bot_actions"]["sample_action"]
            .get("server_admin_request_id")
            .is_none()
    );

    // Verify request-body deserializers accept every enum value in the contract fixture.
    for method in expected["deletions"]["verification_methods"]
        .as_array()
        .expect("verification_methods array")
    {
        let _: VerifyBody =
            serde_json::from_value(json!({ "method": method })).expect("VerifyBody accepts method");
    }

    for payload in expected["bot_actions"]["sample_action_payloads"]
        .as_array()
        .expect("sample_action_payloads array")
    {
        let parsed: Action = serde_json::from_value(payload.clone())
            .expect("Action deserializes every sample payload");
        assert_eq!(
            serde_json::to_value(parsed).expect("re-serialize Action"),
            *payload
        );
    }

    for dir in expected["list_controls"]["sort_directions"]
        .as_array()
        .expect("sort_directions array")
    {
        let canonical: ListQuery<String, String> = serde_json::from_value(json!({
            "after": "cursor_1",
            "subject": "123456789012345678",
            "actor": "9007199254740993",
            "outcome": "open",
            "q": "spam",
            "from": "2026-01-01",
            "to": "2026-01-31",
            "sort": "created",
            "dir": dir,
        }))
        .expect("ListQuery accepts canonical query keys");
        assert_eq!(canonical.outcome.as_deref(), Some("open"));

        let legacy: ListQuery<String, String> = serde_json::from_value(json!({
            "status": "resolved",
            "dir": dir,
        }))
        .expect("ListQuery accepts legacy status alias");
        assert_eq!(legacy.outcome.as_deref(), Some("resolved"));
    }
}
