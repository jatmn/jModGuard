//! One durable request slot shared by the member importer across guild stores.

use super::*;
use crate::db::write_budget::BoundedWrites;

#[derive(Debug, Clone)]
pub struct MemberSyncRequestClaim {
    pub bot_id: i64,
    pub worker_id: String,
    pub generation: i64,
}

enum RequestLease {
    Released,
    ReservedUntil(i64),
}

struct RequestSlot {
    request_after_ms: i64,
    lease: RequestLease,
    generation: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestAdmission {
    Ready,
    Paced,
    Leased,
}

impl RequestSlot {
    fn from_saved(after: i64, owner: Option<String>, until: Option<i64>, generation: i64) -> Self {
        Self {
            request_after_ms: after,
            lease: match (owner, until) {
                (Some(_), Some(until)) => RequestLease::ReservedUntil(until),
                _ => RequestLease::Released,
            },
            generation,
        }
    }

    fn admission(&self, now_ms: i64) -> RequestAdmission {
        if self.request_after_ms > now_ms {
            RequestAdmission::Paced
        } else if matches!(self.lease, RequestLease::ReservedUntil(until) if until > now_ms) {
            RequestAdmission::Leased
        } else {
            RequestAdmission::Ready
        }
    }
}

/// Reserve a request before calling Discord. An unknown commit outcome leaves
/// the conservative deadline and lease in place until a later claim can prove
/// that the slot is free; callers must not retry the HTTP request immediately.
pub async fn claim_member_sync_request(
    db: &Db,
    bot_id: i64,
    worker_id: String,
    now_ms: i64,
    min_interval_ms: i64,
    lease_ms: i64,
) -> Result<Option<MemberSyncRequestClaim>> {
    anyhow::ensure!(
        bot_id > 0
            && now_ms > 0
            && min_interval_ms >= 15_000
            && (30_000..=300_000).contains(&lease_ms)
            && !worker_id.is_empty()
            && worker_id.len() <= 64,
        "invalid member sync request claim"
    );
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let row = tx.query_row(
            "SELECT request_after_ms,lease_owner,lease_until_ms,generation FROM member_sync_pacing WHERE bot_id=?1",
            params![bot_id],
            |r| Ok((r.get::<i64>(0)?, r.get::<Option<String>>(1)?, r.get::<Option<i64>>(2)?, r.get::<i64>(3)?)),
        ).optional()?;
        let (after, owner, until, generation) = row.unwrap_or((0, None, None, 0));
        let slot = RequestSlot::from_saved(after, owner, until, generation);
        if slot.admission(now_ms) != RequestAdmission::Ready {
            tx.finish_read()?;
            return Ok(None);
        }
        tx.ensure_mutation_receipt()?;
        let next_generation = slot.generation.checked_add(1).context("member sync pacing generation exhausted")?;
        tx.execute_rows(
            "INSERT INTO member_sync_pacing(bot_id,request_after_ms,lease_owner,lease_until_ms,generation)
             VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(bot_id) DO UPDATE SET
               request_after_ms=MAX(member_sync_pacing.request_after_ms,excluded.request_after_ms),
               lease_owner=excluded.lease_owner,lease_until_ms=excluded.lease_until_ms,generation=excluded.generation",
            params![bot_id, now_ms.saturating_add(min_interval_ms), worker_id.as_str(), now_ms.saturating_add(lease_ms), next_generation],
            1,
        )?;
        tx.commit()?;
        Ok(Some(MemberSyncRequestClaim { bot_id, worker_id, generation: next_generation }))
    }).await
}

/// A Serenity rate-limit callback may discover a later provider deadline while
/// the request is still sleeping. Persist it immediately, independent of the
/// HTTP result, so another worker cannot consume an earlier slot.
pub async fn extend_member_sync_request_after(
    db: &Db,
    bot_id: i64,
    deadline_ms: i64,
) -> Result<()> {
    anyhow::ensure!(
        bot_id > 0 && deadline_ms > 0,
        "invalid member sync pacing deadline"
    );
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO member_sync_pacing(bot_id,request_after_ms) VALUES(?1,?2)
             ON CONFLICT(bot_id) DO UPDATE SET request_after_ms=MAX(member_sync_pacing.request_after_ms,excluded.request_after_ms)",
            params![bot_id, deadline_ms],
            1,
        )?;
        tx.commit()
    }).await
}

pub async fn finish_member_sync_request(
    db: &Db,
    claim: MemberSyncRequestClaim,
    request_after_ms: i64,
) -> Result<bool> {
    anyhow::ensure!(request_after_ms > 0, "invalid member sync pacing deadline");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        let changed = tx.execute_matching(
            "UPDATE member_sync_pacing SET request_after_ms=MAX(request_after_ms,?4),lease_owner=NULL,lease_until_ms=NULL
             WHERE bot_id=?1 AND lease_owner=?2 AND generation=?3",
            params![claim.bot_id, claim.worker_id, claim.generation, request_after_ms],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }).await
}
