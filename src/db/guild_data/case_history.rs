//! Inactive append-only case history; original facts and Discord state stay unchanged.
use super::tenant_logs::verify_scope;
use super::*;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseReasonCorrection {
    Clear,
    Set(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CaseHistoryBody {
    Note {
        text: String,
    },
    Correction {
        outcome: Option<CaseOutcome>,
        reason: Option<CaseReasonCorrection>,
        explanation: String,
    },
    /// Selected caller-observed policy context, not the whole configuration or proof of execution.
    Policy {
        rule_id: String,
        revision: String,
        description: String,
    },
    /// A deletion request removed this entry's text.
    Removed {},
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseHistoryData {
    #[serde(
        serialize_with = "crate::ids::ser_opt_i64_str",
        deserialize_with = "crate::ids::de_opt_i64"
    )]
    pub actor_id: Option<i64>,
    pub recorded_at_ms: i64,
    pub body: CaseHistoryBody,
    /// A deletion request removed the actor, who was the requester.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub actor_removed: bool,
}

/// Explicit trusted budgets; no new installation defaults are chosen here. Entry
/// bytes/page counts reuse CaseLimits. Evidence-item budget has no effect on text history.
#[derive(Debug, Clone, Copy)]
pub struct CaseHistoryLimits {
    pub entry: CaseLimits,
    pub max_entries: u32,
    pub max_total_bytes: u64,
}
impl CaseHistoryLimits {
    fn validate(self) -> Result<()> {
        self.entry.validate()?;
        anyhow::ensure!(
            self.max_entries > 0
                && self.max_total_bytes > 0
                && self.max_total_bytes <= i64::MAX as u64,
            CaseError::Limit
        );
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseHistoryRef {
    pub id: CaseId,
    /// Primary insertion order within this case; not a timestamp or a global cursor.
    pub sequence: i64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum AppendCaseHistory {
    Created(CaseHistoryRef),
    Existing(CaseHistoryRef),
}

fn validate(data: &CaseHistoryData, limits: CaseHistoryLimits) -> Result<()> {
    limits.validate()?;
    anyhow::ensure!(
        data.actor_id.is_none_or(|id| id > 0) && data.recorded_at_ms > 0,
        CaseError::Invalid
    );
    let strings: [&str; 3] = match &data.body {
        CaseHistoryBody::Note { text } => {
            anyhow::ensure!(!text.trim().is_empty(), CaseError::Invalid);
            [text, "", ""]
        }
        CaseHistoryBody::Correction {
            outcome,
            reason,
            explanation,
        } => {
            anyhow::ensure!(
                (outcome.is_some() || reason.is_some()) && !explanation.trim().is_empty(),
                CaseError::Invalid
            );
            match reason {
                Some(CaseReasonCorrection::Set(reason)) => [explanation, reason, ""],
                _ => [explanation, "", ""],
            }
        }
        CaseHistoryBody::Policy {
            rule_id,
            revision,
            description,
        } => {
            anyhow::ensure!(
                !rule_id.trim().is_empty()
                    && !revision.trim().is_empty()
                    && !description.trim().is_empty(),
                CaseError::Invalid
            );
            [rule_id, revision, description]
        }
        CaseHistoryBody::Removed {} => ["", "", ""],
    };
    let bytes = strings.into_iter().try_fold(0usize, |total, text| {
        total.checked_add(text.len()).ok_or(CaseError::Limit)
    })?;
    anyhow::ensure!(
        bytes <= limits.entry.max_record_bytes as usize,
        CaseError::Limit
    );
    Ok(())
}

fn decode_history_payload(
    payload: Option<String>,
    limits: CaseHistoryLimits,
) -> Result<CaseHistoryData> {
    let data = serde_json::from_str(&payload.ok_or(CaseError::Limit)?)?;
    validate(&data, limits)?;
    Ok(data)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryParent {
    Live,
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryReplayIdentity {
    ExactPayload,
    NoteIntent,
}

fn history_parent(
    conn: &impl SqlExecutor,
    scope: &GuildDataScope,
    case: &CaseId,
) -> Result<HistoryParent> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND deleted=0)", params![scope.guild_id(),scope.enrollment.id.as_str(),case.as_str()], |r| Ok(if r.get::<bool>(0)? { HistoryParent::Live } else { HistoryParent::Unavailable }))
}

impl GuildDataStore {
    /// Retain the same entry ID and payload across retries. Different entries append;
    /// they never overwrite original facts or compute an authoritative effective outcome.
    pub async fn append_case_history(
        &self,
        scope: GuildDataScope,
        case: CaseId,
        id: CaseId,
        data: CaseHistoryData,
        limits: CaseHistoryLimits,
    ) -> Result<AppendCaseHistory> {
        self.append_history(
            scope,
            case,
            id,
            data,
            limits,
            HistoryReplayIdentity::ExactPayload,
        )
        .await
    }

    /// One authenticated note intent. Its first committed timestamp is retained
    /// across retries; a changed actor or note conflicts with the original intent.
    pub async fn append_case_note(
        &self,
        scope: GuildDataScope,
        case: CaseId,
        id: CaseId,
        actor_id: Option<i64>,
        text: String,
        limits: CaseHistoryLimits,
    ) -> Result<AppendCaseHistory> {
        let data = CaseHistoryData {
            actor_id,
            recorded_at_ms: chrono::Utc::now().timestamp_millis().max(1),
            body: CaseHistoryBody::Note { text },
            actor_removed: false,
        };
        self.append_history(
            scope,
            case,
            id,
            data,
            limits,
            HistoryReplayIdentity::NoteIntent,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn append_history(
        &self,
        scope: GuildDataScope,
        case: CaseId,
        id: CaseId,
        data: CaseHistoryData,
        limits: CaseHistoryLimits,
        replay_identity: HistoryReplayIdentity,
    ) -> Result<AppendCaseHistory> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        validate(&data, limits)?;
        let payload = serde_json::to_string(&data)?;
        anyhow::ensure!(
            payload.len() <= limits.entry.max_record_bytes as usize,
            CaseError::Limit
        );
        let expected = self.expected.clone();
        let core = self.core.clone();
        self.db.with_conn(move |conn| {
            let mut tx=conn.transaction_primary_write()?;
            if let Err(error) = Self::confirm_captured_enrollment(&core, &scope) {
                tx.finish_read()?;
                return Err(error);
            }
            verify_scope(&tx,&expected,&scope,true)?;
            anyhow::ensure!(history_parent(&tx,&scope,&case)? == HistoryParent::Live, CaseError::Conflict);
            if replay_identity == HistoryReplayIdentity::NoteIntent {
                let existing = tx.query_row(
                    "SELECT sequence,CASE WHEN length(CAST(payload AS BLOB))<=?5 THEN payload ELSE NULL END
                     FROM guild_case_history WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND entry_id=?4",
                    params![scope.guild_id(),scope.enrollment.id.as_str(),case.as_str(),id.as_str(),i64::from(limits.entry.max_record_bytes)],
                    |r| Ok((r.get::<i64>(0)?,r.get::<Option<String>>(1)?)),
                ).optional()?;
                if let Some((sequence, payload)) = existing {
                    let original: CaseHistoryData = serde_json::from_str(&payload.ok_or(CaseError::Limit)?)?;
                    anyhow::ensure!(original.actor_id == data.actor_id && original.body == data.body, CaseError::Conflict);
                    tx.finish_read()?;
                    return Ok(AppendCaseHistory::Existing(CaseHistoryRef { id, sequence }));
                }
            }
            let existing=tx.query_row("SELECT sequence,payload=?5 FROM guild_case_history WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND entry_id=?4",params![scope.guild_id(),scope.enrollment.id.as_str(),case.as_str(),id.as_str(),payload.as_str()],|r|Ok((r.get::<i64>(0)?,r.get::<bool>(1)?))).optional()?;
            if let Some((sequence,equal))=existing {
                anyhow::ensure!(equal,CaseError::Conflict);
                tx.finish_read()?;
                return Ok(AppendCaseHistory::Existing(CaseHistoryRef{id,sequence}));
            }
            let (count,last,bytes)=tx.query_row("SELECT COUNT(*),COALESCE(MAX(sequence),0),COALESCE(SUM(length(CAST(payload AS BLOB))),0) FROM guild_case_history WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3",params![scope.guild_id(),scope.enrollment.id.as_str(),case.as_str()],|r|Ok((r.get::<i64>(0)?,r.get::<i64>(1)?,r.get::<i64>(2)?)))?;
            anyhow::ensure!(count>=0 && count<i64::from(limits.max_entries) && bytes>=0 && (bytes as u64).checked_add(payload.len() as u64).is_some_and(|total|total<=limits.max_total_bytes),CaseError::Limit);
            let sequence=last.checked_add(1).filter(|n|*n>0).ok_or(CaseError::Limit)?;
            tx.ensure_mutation_receipt()?;
            tx.execute_rows("INSERT INTO guild_case_history(guild_id,enrollment_id,case_id,entry_id,sequence,payload) VALUES(?1,?2,?3,?4,?5,?6)",params![scope.guild_id(),scope.enrollment.id.as_str(),case.as_str(),id.as_str(),sequence,payload.as_str()], 1)?;
            tx.commit()?;
            Ok(AppendCaseHistory::Created(CaseHistoryRef{id,sequence}))
        }).await
    }

    pub async fn case_history_entry(
        &self,
        scope: GuildDataScope,
        case: CaseId,
        id: CaseId,
        limits: CaseHistoryLimits,
    ) -> Result<Option<CaseHistoryData>> {
        self.check_target(&scope.placement)?;
        limits.validate()?;
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            let tx=conn.transaction_primary_snapshot()?;
            verify_scope(&tx,&expected,&scope,true)?;
            if history_parent(&tx,&scope,&case)? == HistoryParent::Unavailable { tx.finish_read()?; return Ok(None); }
            let row=tx.query_row("SELECT CASE WHEN length(CAST(payload AS BLOB))<=?5 THEN payload ELSE NULL END FROM guild_case_history WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND entry_id=?4",params![scope.guild_id(),scope.enrollment.id.as_str(),case.as_str(),id.as_str(),i64::from(limits.entry.max_record_bytes)],|r|Ok(r.get::<Option<String>>(0)?)).optional()?;
            let result = row.map(|payload| decode_history_payload(payload, limits)).transpose()?;
            tx.finish_read()?;
            Ok(result)
        }).await
    }

    /// Read one bounded sequence page with its payloads in a single primary snapshot.
    /// Missing or removed parents yield an empty page after scope verification.
    pub async fn case_history_page(
        &self,
        scope: GuildDataScope,
        case: CaseId,
        after_sequence: i64,
        count: u32,
        limits: CaseHistoryLimits,
    ) -> Result<Vec<(CaseHistoryRef, CaseHistoryData)>> {
        self.check_target(&scope.placement)?;
        limits.validate()?;
        limits.entry.page(count)?;
        anyhow::ensure!(after_sequence >= 0, CaseError::Invalid);
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                if history_parent(&tx, &scope, &case)? == HistoryParent::Unavailable {
                    tx.finish_read()?;
                    return Ok(Vec::new());
                }
                let mut stmt = tx.prepare(
                    "SELECT entry_id, sequence,
                        CASE WHEN length(CAST(payload AS BLOB))<=?6 THEN payload END
                 FROM guild_case_history
                 WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND sequence>?4
                 ORDER BY sequence LIMIT ?5",
                )?;
                let rows = stmt.query_map(
                    params![
                        scope.guild_id(),
                        scope.enrollment.id.as_str(),
                        case.as_str(),
                        after_sequence,
                        i64::from(count),
                        i64::from(limits.entry.max_record_bytes)
                    ],
                    |row| {
                        Ok((
                            row.get::<String>(0)?,
                            row.get::<i64>(1)?,
                            row.get::<Option<String>>(2)?,
                        ))
                    },
                )?;
                let mut page = Vec::new();
                for row in rows {
                    let (id, sequence, payload) = row?;
                    let reference = CaseHistoryRef {
                        id: CaseId::try_from(id)?,
                        sequence,
                    };
                    page.push((reference, decode_history_payload(payload, limits)?));
                }
                drop(stmt);
                tx.finish_read()?;
                Ok(page)
            })
            .await
    }

    /// Sequence keyset page of IDs only. Missing/removed parent yields an empty page;
    /// invalid captured membership still fails. No history payloads are bulk-loaded.
    pub async fn case_history_ids(
        &self,
        scope: GuildDataScope,
        case: CaseId,
        after_sequence: i64,
        count: u32,
        limits: CaseHistoryLimits,
    ) -> Result<Vec<CaseHistoryRef>> {
        self.check_target(&scope.placement)?;
        limits.validate()?;
        limits.entry.page(count)?;
        anyhow::ensure!(after_sequence >= 0, CaseError::Invalid);
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            let tx=conn.transaction_primary_snapshot()?;
            verify_scope(&tx,&expected,&scope,true)?;
            if history_parent(&tx,&scope,&case)? == HistoryParent::Unavailable { tx.finish_read()?; return Ok(Vec::new()); }
            let mut stmt=tx.prepare("SELECT entry_id,sequence FROM guild_case_history WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND sequence>?4 ORDER BY sequence LIMIT ?5")?;
            let rows=stmt.query_map(params![scope.guild_id(),scope.enrollment.id.as_str(),case.as_str(),after_sequence,i64::from(count)],|r|Ok((r.get::<String>(0)?,r.get::<i64>(1)?)))?;
            let mut refs=Vec::new();
            for row in rows {let (id,sequence)=row?;refs.push(CaseHistoryRef{id:CaseId::try_from(id)?,sequence});}
            drop(stmt);
            tx.finish_read()?;
            Ok(refs)
        }).await
    }
}
