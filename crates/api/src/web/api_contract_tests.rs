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

    let sample_action: BotAction = serde_json::from_value(json!({
        "id": "act_01",
        "guild_id": "123456789012345678",
        "actor_id": "9007199254740993",
        "action": Action::Ban {
            user_id: 234567890123456789,
            reason: "spam".to_owned(),
            delete_message_days: 1,
            duration_minutes: Some(60),
        },
        "state": "running",
        "outcome": null,
        "enrollment_id": "enr_01",
        "joined_at_ns": "1740000000000000000",
        "created_at": 1_740_000_000,
        "expires_at": 1_740_000_600,
    }))
    .expect("valid BotAction wire fixture");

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
            "origins": [
                DeletionOrigin::Guild,
                DeletionOrigin::Operator,
            ],
            "states": [
                DeletionState::Verifying,
                DeletionState::Verified,
                DeletionState::Queued,
                DeletionState::Attention,
                DeletionState::Complete,
            ],
            "verification_methods": [
                VerificationMethod::DiscordDm,
                VerificationMethod::ServerMessage,
                VerificationMethod::SignedInTicket,
                VerificationMethod::OtherChannel,
            ],
            "sample_complete_request": complete_request,
            "sample_active_request": active_request,
            "sample_preview": sample_preview,
        },
        "bot_actions": {
            "states": BOT_ACTION_STATES,
            "member_sync_operations": [
                MemberSyncOperation::Pause,
                MemberSyncOperation::Resume,
                MemberSyncOperation::Retry,
                MemberSyncOperation::Reconcile,
            ],
            "sample_action": sample_action,
        },
        "save_errors": {
            "pending": save_error_wire(save::SaveError::Pending).await,
            "unknown": save_error_wire(save::SaveError::Unknown).await,
            "expired": save_error_wire(save::SaveError::Expired).await,
        },
        "resources": {
            "now_ms": now_ms,
            "cpu_limits": [
                CpuLimit::Millicores(1_500),
                CpuLimit::Unlimited,
            ],
            "memory_limits": [
                MemoryLimit::Bytes(536_870_912),
                MemoryLimit::Unlimited,
            ],
            "current_available": resources::current(Some(&available_status), now_ms),
            "current_stale": resources::current(Some(&stale_status), now_ms),
            "current_unavailable": resources::current(None, now_ms),
        },
        "list_controls": {
            "sort_directions": [
                SortDirection::Asc,
                SortDirection::Desc,
            ],
        },
    })
}

/// Compile-time exhaustiveness guards: adding a variant to any contract enum
/// forces updating `build_live_contract_fixtures`, `api_contract_fixtures.json`,
/// and `frontend/api-types.d.ts` together.
#[expect(
    dead_code,
    reason = "compile-time exhaustiveness guard for wire-contract enums"
)]
fn assert_contract_enums_exhaustive(
    enums: (
        DeletionOrigin,
        DeletionState,
        VerificationMethod,
        MemberSyncOperation,
        save::SaveError,
        CpuLimit,
        MemoryLimit,
        MemorySource,
        SortDirection,
    ),
) {
    let (
        origin,
        state,
        method,
        sync_op,
        save_err,
        cpu_limit,
        memory_limit,
        memory_source,
        sort_dir,
    ) = enums;
    match origin {
        DeletionOrigin::Guild | DeletionOrigin::Operator => {}
    }
    match state {
        DeletionState::Verifying
        | DeletionState::Verified
        | DeletionState::Queued
        | DeletionState::Attention
        | DeletionState::Complete => {}
    }
    match method {
        VerificationMethod::DiscordDm
        | VerificationMethod::ServerMessage
        | VerificationMethod::SignedInTicket
        | VerificationMethod::OtherChannel => {}
    }
    match sync_op {
        MemberSyncOperation::Pause
        | MemberSyncOperation::Resume
        | MemberSyncOperation::Retry
        | MemberSyncOperation::Reconcile => {}
    }
    match save_err {
        save::SaveError::Pending | save::SaveError::Unknown | save::SaveError::Expired => {}
    }
    match cpu_limit {
        CpuLimit::Millicores(_) | CpuLimit::Unlimited => {}
    }
    match memory_limit {
        MemoryLimit::Bytes(_) | MemoryLimit::Unlimited => {}
    }
    match memory_source {
        MemorySource::CgroupStat | MemorySource::CgroupUsage => {}
    }
    match sort_dir {
        SortDirection::Asc | SortDirection::Desc => {}
    }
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
