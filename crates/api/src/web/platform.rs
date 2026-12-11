//! Owner-only platform analytics: fleet-wide series for one range (7, 30 or
//! 90 days) and current member directory totals. Directory totals probe each active
//! guild's store within a bounded request budget; unavailable stores are
//! reported as unknown instead of failing the whole read, and directories
//! whose coverage is not established make the totals partial.
use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower_sessions::Session;

use super::state::ApiState;
use super::usage::authorize;
use crate::db;

type Reply<T> = Result<Json<T>, (StatusCode, Json<Value>)>;

/// One guild store probe may wait this long before it counts as unavailable.
const STORE_PROBE: Duration = Duration::from_secs(4);
/// The whole member-total enumeration stops after this budget.
const MEMBER_BUDGET: Duration = Duration::from_secs(20);

fn error(status: StatusCode, message: &'static str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformQuery {
    pub(super) days: Option<i64>,
    pub(super) include_members: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlatformGuildMembers {
    pub current: i64,
    pub coverage: db::guild_data::DirectoryCoverage,
    pub reconciliation_reason: Option<String>,
    pub gap_at: Option<i64>,
    pub status_reason: Option<String>,
    pub next_attempt_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlatformMembersCounted {
    pub servers: i64,
    pub current: i64,
    pub banned: i64,
    pub known: i64,
    pub guilds_counted: i64,
    pub guilds_unavailable: i64,
    pub guilds_incomplete: i64,
    pub by_guild: BTreeMap<String, PlatformGuildMembers>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_guild_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PlatformMembersResponse {
    Unavailable {
        #[serde(skip_serializing_if = "Option::is_none")]
        servers: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        guilds_unavailable: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        snapshot_guild_ids: Option<Vec<String>>,
    },
    Complete(PlatformMembersCounted),
    Partial(PlatformMembersCounted),
}

#[derive(Debug, Clone, Serialize)]
pub struct PlatformAnalyticsResponse {
    #[serde(flatten)]
    pub core: db::PlatformAnalytics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<PlatformMembersResponse>,
}

pub async fn analytics(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Query(query): Query<PlatformQuery>,
) -> Reply<PlatformAnalyticsResponse> {
    authorize(&app, &session, &headers).await?;
    let days = query.days.unwrap_or(db::ANALYTICS_DEFAULT_WINDOW_DAYS);
    if !db::ANALYTICS_RANGES.contains(&days) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "analytics range must be 7, 30 or 90 days",
        ));
    }
    let core = db::platform_analytics(&app.db, days).await.map_err(|_| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "platform analytics unavailable",
        )
    })?;
    let members = if query.include_members.unwrap_or(true) {
        Some(member_totals(&app, false).await)
    } else {
        None
    };
    Ok(Json(PlatformAnalyticsResponse { core, members }))
}

pub async fn members(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> Reply<PlatformMembersResponse> {
    authorize(&app, &session, &headers).await?;
    Ok(Json(member_totals(&app, true).await))
}

/// Sums the member directory across active guilds. `by_guild` maps each
/// counted guild's decimal-string ID to its current count and directory
/// coverage. The split route also identifies every guild in its snapshot.
async fn member_totals(
    app: &Arc<ApiState>,
    include_snapshot_guild_ids: bool,
) -> PlatformMembersResponse {
    let began = Instant::now();
    let enrollments = match db::list_active_guild_enrollments(&app.db).await {
        Ok(rows) => rows,
        Err(_) => {
            return PlatformMembersResponse::Unavailable {
                servers: None,
                guilds_unavailable: None,
                snapshot_guild_ids: None,
            };
        }
    };
    let servers = enrollments.len() as i64;
    let mut current = 0i64;
    let mut banned = 0i64;
    let mut known = 0i64;
    let mut counted = 0i64;
    let mut unavailable = 0i64;
    let mut incomplete = 0i64;
    let mut by_guild = BTreeMap::new();
    let snapshot_guild_ids = include_snapshot_guild_ids.then(|| {
        enrollments
            .iter()
            .map(|enrollment| enrollment.guild_id.to_string())
            .collect::<Vec<_>>()
    });
    for enrollment in enrollments {
        let guild_id = enrollment.guild_id.to_string();
        // Clamp each probe to the remaining budget so the last probe cannot
        // run past it.
        let remaining = MEMBER_BUDGET.saturating_sub(began.elapsed());
        if remaining.is_zero() {
            unavailable += 1;
            continue;
        }
        let probe = tokio::time::timeout(STORE_PROBE.min(remaining), async {
            let (store, scope) = app.tenant.live(enrollment.clone()).await?;
            #[cfg(test)]
            super::enrollment_tests::before_platform_directory_totals().await;
            store.directory_totals(scope).await
        })
        .await;
        match probe {
            Ok(Ok(totals)) => {
                current += totals.current;
                banned += totals.banned;
                known += totals.known;
                counted += 1;
                if !totals.coverage.is_complete() {
                    incomplete += 1;
                }
                by_guild.insert(
                    guild_id,
                    PlatformGuildMembers {
                        current: totals.current,
                        coverage: totals.coverage,
                        reconciliation_reason: totals.reconciliation_reason,
                        gap_at: totals.gap_at,
                        status_reason: totals.status_reason,
                        next_attempt_at: totals.next_attempt_at,
                    },
                );
            }
            _ => unavailable += 1,
        }
    }
    if counted == 0 && unavailable > 0 {
        PlatformMembersResponse::Unavailable {
            servers: Some(servers),
            guilds_unavailable: Some(unavailable),
            snapshot_guild_ids,
        }
    } else {
        let payload = PlatformMembersCounted {
            servers,
            current,
            banned,
            known,
            guilds_counted: counted,
            guilds_unavailable: unavailable,
            guilds_incomplete: incomplete,
            by_guild,
            snapshot_guild_ids,
        };
        if unavailable == 0 && incomplete == 0 {
            PlatformMembersResponse::Complete(payload)
        } else {
            PlatformMembersResponse::Partial(payload)
        }
    }
}
