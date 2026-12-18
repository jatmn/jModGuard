//! Durable received facts for the gateway ban lifecycle, not Discord commands.
use super::*;
use serde::Deserialize;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayBanPeer {
    pub id: String,
    pub observed_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GatewayBanPayload {
    Ban {
        user_name: String,
        user_display_name: Option<String>,
        owned_by_bot: bool,
        operation_id: Option<String>,
        member_was_banned: bool,
        pending_audits: Vec<i64>,
        overlapping_deliveries: Vec<GatewayBanPeer>,
        audit_after_ms: i64,
    },
    Unban {
        suppressed: bool,
    },
    Audit {
        entry_id: i64,
        attribution: GatewayBanAuditAttribution,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayBanDelivery {
    pub id: String,
    pub enrollment: GuildEnrollment,
    pub user_id: i64,
    pub observed_at: String,
    pub payload: GatewayBanPayload,
    pub case: Option<guild_data::CaseData>,
}

impl GatewayBanDelivery {
    fn kind(&self) -> &'static str {
        match self.payload {
            GatewayBanPayload::Ban { .. } => "ban",
            GatewayBanPayload::Unban { .. } => "unban",
            GatewayBanPayload::Audit { .. } => "audit",
        }
    }
}

/// Core mirror/event work is independent of selected-case acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayProjection {
    Pending,
    /// Still unapplied. Only the independent case is ready for recovery.
    AwaitingObservation,
    Applied,
}

impl GatewayProjection {
    fn from_applied(applied: bool) -> Self {
        if applied {
            Self::Applied
        } else {
            Self::Pending
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayCaseProgress {
    Pending,
    Complete,
}

impl GatewayCaseProgress {
    fn from_saved(saved: bool) -> Self {
        if saved { Self::Complete } else { Self::Pending }
    }
}

/// Durable recovery snapshot, not authority to bypass later primary checks.
pub struct PendingGatewayBanDelivery {
    pub sequence: i64,
    pub delivery: GatewayBanDelivery,
    pub projection: GatewayProjection,
    pub case: GatewayCaseProgress,
}

/// Save the immutable payload once. In particular a repeated audit callback may
/// have a different cached actor name; its existing delivery remains canonical.
pub async fn save_gateway_ban_delivery(
    db: &Db,
    delivery: GatewayBanDelivery,
) -> Result<GatewayBanDelivery> {
    let observed = DateTime::parse_from_rfc3339(&delivery.observed_at)?.timestamp_millis();
    anyhow::ensure!(
        !delivery.id.is_empty() && delivery.id.len() <= 128 && delivery.user_id > 0,
        "invalid gateway delivery"
    );
    let payload = serde_json::to_string(&delivery)?;
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &delivery.enrollment)?;
        let saved = {
            let mut unfenced =
                super::guild_stores::authorize_guild_write_mut(&mut tx, delivery.enrollment.guild_id)?;
            if let Some(saved) = unfenced.tx().query_row(
                "SELECT payload FROM gateway_ban_deliveries WHERE id=?1",
                params![delivery.id.clone()], |row| Ok(row.get::<String>(0)?),
            ).optional()? {
                let saved: GatewayBanDelivery = serde_json::from_str(&saved)?;
                anyhow::ensure!(saved.enrollment == delivery.enrollment && saved.user_id == delivery.user_id && saved.kind() == delivery.kind(), "gateway delivery identity conflict");
                if !matches!(delivery.payload, GatewayBanPayload::Audit { .. }) {
                    anyhow::ensure!(serde_json::to_string(&saved)? == payload, "gateway delivery payload changed");
                }
                Some(saved)
            } else {
                unfenced.tx_mut().ensure_mutation_receipt()?;
                unfenced.tx().execute_rows(
                    "INSERT INTO gateway_ban_deliveries (id,guild_id,enrollment_id,user_id,kind,observed_at_ms,payload,case_saved)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![delivery.id.clone(),delivery.enrollment.guild_id,delivery.enrollment.id.clone(),delivery.user_id,delivery.kind(),observed,payload,delivery.case.is_none()], 1,
                )?;
                super::bot_actions::reconcile_queued_ban_echo_conn(&unfenced.as_ref(), &delivery)?;
                None
            }
        };
        if let Some(saved) = saved {
            tx.finish_read()?;
            return Ok(saved);
        }
        tx.commit()?;
        Ok(delivery)
    }).await
}

// Unmatched audits stay durable. Only a matching identity (for acknowledgement)
// or an eligible observation can make projection useful. Case work remains
// independent. This is a scheduling hint, never proof of a unique match.
// Both event lookups must seek by user even before ANALYZE on a busy guild.
fn pending_gateway_page() -> String {
    let candidates = super::moderation::GATEWAY_AUDIT_CANDIDATES;
    format!(
        "SELECT d.rowid,d.payload,d.applied,d.case_saved,
           (d.kind!='audit' OR EXISTS (
             SELECT 1 FROM events v INDEXED BY idx_events_user
             WHERE v.guild_id=d.guild_id AND v.user_id=d.user_id AND v.event_type='member_ban'
               AND json_valid(v.data) AND CAST(json_extract(v.data,'$.audit_entry_id') AS TEXT)
                 =CAST(json_extract(d.payload,'$.payload.Audit.entry_id') AS TEXT))
           OR EXISTS (
             WITH audit(guild_id,user_id,enrollment_id,at_ms) AS
               (SELECT d.guild_id,d.user_id,d.enrollment_id,d.observed_at_ms)
             SELECT 1 FROM ({candidates})
             GROUP BY guild_id HAVING count(*)=1 AND original+retained=1 AND NOT COALESCE(lost,0)
               AND ((original AND COALESCE(json_extract(data,'$.audit_after_ms'),0)<d.observed_at_ms
                      AND CAST(COALESCE(json_extract(data,'$.audit_entry_id'),0) AS INTEGER)<=0)
                 OR EXISTS (SELECT 1 FROM json_each(data,'$.gateway_observations') o
                   WHERE json_extract(o.value,'$.at_ms') BETWEEN d.observed_at_ms AND d.observed_at_ms+5000
                     AND COALESCE(json_extract(o.value,'$.audit_after_ms'),0)<d.observed_at_ms)))) AS ready
         FROM gateway_ban_deliveries d
         JOIN guild_enrollments e ON e.guild_id=d.guild_id AND e.id=d.enrollment_id AND e.active=1
         WHERE d.rowid>?1 AND (d.applied=0 OR (d.applied=1 AND d.case_saved=0))
           AND (d.case_saved=0 OR ready)
         ORDER BY d.rowid LIMIT 32"
    )
}

/// A bounded round-robin page; an unmatched old audit cannot starve newer work.
pub async fn pending_gateway_ban_deliveries(
    db: &Db,
    after: i64,
) -> Result<Vec<PendingGatewayBanDelivery>> {
    db.with_conn(move |conn| {
        // A lagging replica can delay a poll, never authorize replay.
        let page = pending_gateway_page();
        let due: bool =
            conn.query_row_advisory(&format!("SELECT EXISTS({page})"), params![after], |row| {
                Ok(row.get(0)?)
            })?;
        if !due {
            return Ok(Vec::new());
        }
        let tx = conn.transaction_primary_snapshot()?;
        let rows = tx
            .prepare(&page)?
            .query_map(params![after], |row| {
                Ok((
                    row.get::<i64>(0)?,
                    row.get::<String>(1)?,
                    row.get::<bool>(2)?,
                    row.get::<bool>(3)?,
                    row.get::<bool>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>>>()?;
        let rows = rows
            .into_iter()
            .map(|(sequence, payload, applied, case_saved, ready)| {
                Ok(PendingGatewayBanDelivery {
                    sequence,
                    delivery: serde_json::from_str(&payload)?,
                    projection: if !applied && !ready {
                        GatewayProjection::AwaitingObservation
                    } else {
                        GatewayProjection::from_applied(applied)
                    },
                    case: GatewayCaseProgress::from_saved(case_saved),
                })
            })
            .collect::<Result<_>>()?;
        tx.finish_read()?;
        Ok(rows)
    })
    .await
}

pub async fn acknowledge_gateway_ban_case(db: &Db, delivery: GatewayBanDelivery) -> Result<()> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &delivery.enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, delivery.enrollment.guild_id)?;
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM gateway_ban_deliveries WHERE id=?1 AND case_saved=0)",
            params![delivery.id.clone()],
            |row| Ok(row.get(0)?),
        )?;
        let progress = GatewayCaseProgress::from_saved(!pending);
        if progress == GatewayCaseProgress::Complete {
            tx.finish_read()?;
            return Ok(());
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_matching(
            "UPDATE gateway_ban_deliveries SET case_saved=1 WHERE id=?1",
            params![delivery.id],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Persist a known unban boundary even if there is no old ban row to update.
/// Called by direct successful unbans as well as received gateway unbans.
pub(super) fn record_unban_boundary_conn(
    unfenced: &super::guild_stores::UnfencedGuild<'_, crate::db_compat::Transaction>,
    enrollment: &GuildEnrollment,
    user: i64,
    at: &str,
) -> Result<()> {
    anyhow::ensure!(
        unfenced.guild_id() == enrollment.guild_id,
        "unfenced guild capability does not match target guild"
    );
    let tx = unfenced.conn();
    let observed = DateTime::parse_from_rfc3339(at)?.timestamp_millis();
    let id = format!("unban-boundary:{}:{}:{}", enrollment.id, user, observed);
    let delivery = GatewayBanDelivery {
        id: id.clone(),
        enrollment: enrollment.clone(),
        user_id: user,
        observed_at: at.to_owned(),
        payload: GatewayBanPayload::Unban { suppressed: true },
        case: None,
    };
    tx.execute_rows("INSERT OR IGNORE INTO gateway_ban_deliveries (id,guild_id,enrollment_id,user_id,kind,observed_at_ms,payload,applied,case_saved) VALUES (?1,?2,?3,?4,'unban',?5,?6,1,1)",params![id,enrollment.guild_id,enrollment.id.clone(),user,observed,serde_json::to_string(&delivery)?],1)?;
    Ok(())
}

/// Apply only from the saved payload. Its durable result is committed with the
/// mirror/event write, so retry after a lost response returns the same row.
pub async fn apply_gateway_ban_delivery(db: &Db, id: String) -> Result<Option<GatewayBanWrite>> {
    db.with_conn(move |conn| {
        let tx=conn.transaction_primary_snapshot()?;
        let (payload,applied,result)=tx.query_row("SELECT payload,applied,ban_result FROM gateway_ban_deliveries WHERE id=?1",params![id.clone()],|row|Ok((row.get::<String>(0)?,row.get::<bool>(1)?,row.get::<Option<String>>(2)?))).optional()?.ok_or(EnrollmentChanged)?;
        let delivery:GatewayBanDelivery=serde_json::from_str(&payload)?;
        super::enrollments::verify_enrollment_conn(&tx,&delivery.enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx,delivery.enrollment.guild_id)?;
        tx.finish_read()?;
        if GatewayProjection::from_applied(applied) == GatewayProjection::Applied { return result.map(|r|serde_json::from_str(&r).map_err(Into::into)).transpose(); }
        match delivery.payload {
            GatewayBanPayload::Ban {user_name,user_display_name,owned_by_bot,operation_id,member_was_banned,pending_audits,audit_after_ms,..} => {
                super::moderation::record_gateway_ban_conn(conn,&delivery.enrollment,super::moderation::GatewayBanConnInput{guild_id:delivery.enrollment.guild_id,user_id:delivery.user_id,user_name:Some(user_name),user_display_name,reason:GATEWAY_BAN_REASON.to_owned(),now:delivery.observed_at,owned_by_bot,operation_id,member_was_banned,gateway_audit_entry_id:None,pending_audit_entries:pending_audits,audit_after_ms,delivery_id:Some(&id)}).map(Some)
            }
            GatewayBanPayload::Unban {suppressed} => {
                let mut tx=conn.transaction_primary_write()?;
                super::enrollments::verify_enrollment_conn(&tx,&delivery.enrollment)?;
                super::guild_stores::refuse_fenced_write(&tx,delivery.enrollment.guild_id)?;
                let applied:bool=tx.query_row("SELECT applied FROM gateway_ban_deliveries WHERE id=?1",params![id.clone()],|row|Ok(row.get(0)?))?;
                if GatewayProjection::from_applied(applied) == GatewayProjection::Applied {tx.finish_read()?;return Ok(None);}
                tx.ensure_mutation_receipt()?;
                // A delayed unban must not clear a newer ban.
                tx.execute_matching("UPDATE bans SET active=0 WHERE guild_id=?1 AND user_id=?2 AND active=1 AND julianday(created_at)<=julianday(?3)",params![delivery.enrollment.guild_id,delivery.user_id,delivery.observed_at.clone()])?;
                if !suppressed {
                    tx.execute_rows("INSERT INTO events (guild_id,event_type,user_id,data,created_at) VALUES (?1,'member_unban',?2,?3,?4)",params![delivery.enrollment.guild_id,delivery.user_id,serde_json::json!({"source":"discord","gateway_delivery_id":id}).to_string(),delivery.observed_at],1)?;
                }
                tx.execute_matching("UPDATE gateway_ban_deliveries SET applied=1 WHERE id=?1",params![id])?;
                tx.commit()?;
                Ok(None)
            }
            GatewayBanPayload::Audit {..} => anyhow::bail!("audit delivery requires reconciliation"),
        }
    }).await
}

/// Acknowledge only an audit already durably attached by the existing matcher.
pub async fn acknowledge_gateway_ban_audit(db: &Db, delivery: GatewayBanDelivery) -> Result<()> {
    let GatewayBanPayload::Audit { entry_id, .. } = delivery.payload else {
        anyhow::bail!("not an audit delivery")
    };
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &delivery.enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, delivery.enrollment.guild_id)?;
        anyhow::ensure!(
            super::moderation::gateway_audit_entry_id_known_for_user(
                &tx,
                delivery.enrollment.guild_id,
                delivery.user_id,
                entry_id
            )?,
            "audit is not reconciled"
        );
        let applied: bool = tx.query_row(
            "SELECT applied FROM gateway_ban_deliveries WHERE id=?1",
            params![delivery.id.clone()],
            |row| Ok(row.get(0)?),
        )?;
        if GatewayProjection::from_applied(applied) == GatewayProjection::Applied {
            tx.finish_read()?;
            return Ok(());
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_matching(
            "UPDATE gateway_ban_deliveries SET applied=1 WHERE id=?1",
            params![delivery.id],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
}
