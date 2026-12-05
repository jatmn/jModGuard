//! Inactive selected case storage. Never dispatches Discord actions or fetches evidence.
use super::tenant_logs::{valid_token, verify_scope};
use super::*;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CaseId(String);
impl CaseId {
    pub fn new() -> Self {
        Self(format!("{:032x}", rand::random::<u128>()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl Default for CaseId {
    fn default() -> Self {
        Self::new()
    }
}
impl TryFrom<String> for CaseId {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        anyhow::ensure!(valid_token(&value), CaseError::Invalid);
        Ok(Self(value))
    }
}
impl From<CaseId> for String {
    fn from(id: CaseId) -> Self {
        id.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CaseSource {
    Application {
        operation_id: CaseId,
    },
    GatewayObservation {
        observation_id: CaseId,
    },
    DiscordAudit {
        #[serde(
            serialize_with = "crate::ids::ser_i64_str",
            deserialize_with = "crate::ids::de_i64"
        )]
        entry_id: i64,
    },
}
impl CaseSource {
    pub(super) fn kind(&self) -> i64 {
        match self {
            Self::Application { .. } | Self::GatewayObservation { .. } => 0,
            Self::DiscordAudit { .. } => 1,
        }
    }

    pub(super) fn key(&self) -> Result<String> {
        match self {
            Self::Application { operation_id } => Ok(format!("app:{}", operation_id.as_str())),
            Self::GatewayObservation { observation_id } => {
                Ok(format!("app:{}", observation_id.as_str()))
            }
            Self::DiscordAudit { entry_id } => {
                anyhow::ensure!(*entry_id > 0, CaseError::Invalid);
                Ok(format!("discord:{entry_id}"))
            }
        }
    }
}
/// The variant of a [`CaseSource`] without its identifier, for list summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseSourceKind {
    Application,
    GatewayObservation,
    DiscordAudit,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseAction {
    Ban,
    Delete,
    Kick,
    Warning,
    Timeout,
    Unban,
    TimeoutRemoval,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseOutcome {
    Attempted,
    Succeeded,
    Failed,
    Uncertain,
}

/// Payload removal is terminal even while source replay identities remain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CasePayloadState {
    Live,
    Removed,
}

impl CasePayloadState {
    pub(super) fn from_deleted(deleted: bool) -> Self {
        if deleted { Self::Removed } else { Self::Live }
    }
}

/// Only these outcomes can cross the Attempted -> final settlement boundary.
#[derive(Clone, Copy)]
enum FinalCaseOutcome {
    Succeeded,
    Failed,
    Uncertain,
}

impl FinalCaseOutcome {
    fn from_outcome(outcome: &CaseOutcome) -> Result<Self> {
        match outcome {
            CaseOutcome::Succeeded => Ok(Self::Succeeded),
            CaseOutcome::Failed => Ok(Self::Failed),
            CaseOutcome::Uncertain => Ok(Self::Uncertain),
            CaseOutcome::Attempted => Err(CaseError::Invalid.into()),
        }
    }

    fn as_sql(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Uncertain => "uncertain",
        }
    }
}

/// Selected excerpt, not a chat archive. Guild/membership ownership comes from the case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextEvidence {
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub channel_id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub message_id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub author_id: i64,
    pub occurred_at_ms: i64,
    pub text: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CaseEvidence {
    Unavailable,
    Text(Vec<TextEvidence>),
}
/// Parts of a case that a per-user deletion request removed. Absent on ordinary cases.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseRedaction {
    /// The subject ID is 0 because it identified the requester.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subject: bool,
    /// The actor was the requester and is no longer recorded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub actor: bool,
    /// The reason described the requester and was removed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reason: bool,
    /// Evidence from the requester was removed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub evidence: bool,
    /// Mentions of the requester's ID were replaced in the remaining text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mentions: bool,
}

impl CaseRedaction {
    pub fn is_empty(&self) -> bool {
        !(self.subject || self.actor || self.reason || self.evidence || self.mentions)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseData {
    /// Persisted only by record_case; never serialized into API responses.
    #[serde(default, skip_serializing)]
    pub ban_attempt_tag: Option<crate::ban_reason::BanAttemptTag>,
    pub source: CaseSource,
    pub action: CaseAction,
    pub outcome: CaseOutcome,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub subject_id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_opt_i64_str",
        deserialize_with = "crate::ids::de_opt_i64"
    )]
    pub actor_id: Option<i64>,
    pub occurred_at_ms: i64,
    pub reason: Option<String>,
    pub evidence: CaseEvidence,
    #[serde(default, skip_serializing_if = "CaseRedaction::is_empty")]
    pub redacted: CaseRedaction,
}

/// Private list fields only; reason, source identifiers and evidence remain detail-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseSummary {
    pub action: CaseAction,
    pub outcome: CaseOutcome,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub subject_id: i64,
    #[serde(
        default,
        serialize_with = "crate::ids::ser_opt_i64_str",
        deserialize_with = "crate::ids::de_opt_i64"
    )]
    pub actor_id: Option<i64>,
    /// Lets a list tell a bot-recorded case with no actor from an unknown moderator.
    pub source_kind: CaseSourceKind,
    pub occurred_at_ms: i64,
    /// A deletion request removed the subject; `subject_id` is 0.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subject_redacted: bool,
    /// A deletion request removed the actor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub actor_redacted: bool,
}

// The size check also bounds the work if a stored record no longer fits the
// installation's current read limit. Parameter 3 is the limit in both readers.
pub(super) const CASE_SUMMARY_SQL: &str = "CASE WHEN length(CAST(payload AS BLOB))<=?3 THEN
    json_object('action',json_extract(payload,'$.action'),
                'outcome',json_extract(payload,'$.outcome'),
                'subject_id',json_extract(payload,'$.subject_id'),
                'actor_id',json_extract(payload,'$.actor_id'),
                'source_kind',(SELECT key FROM json_each(payload,'$.source')),
                'occurred_at_ms',json_extract(payload,'$.occurred_at_ms'),
                'subject_redacted',json(CASE WHEN json_extract(payload,'$.redacted.subject') THEN 'true' ELSE 'false' END),
                'actor_redacted',json(CASE WHEN json_extract(payload,'$.redacted.actor') THEN 'true' ELSE 'false' END))
    ELSE NULL END";

pub(super) fn parse_case_summary(payload: Option<String>) -> Result<CaseSummary> {
    let payload = payload.ok_or(CaseError::Limit)?;
    let summary: CaseSummary = serde_json::from_str(&payload)?;
    anyhow::ensure!(
        (summary.subject_id > 0 || (summary.subject_redacted && summary.subject_id == 0))
            && summary.actor_id.is_none_or(|id| id > 0)
            && summary.occurred_at_ms > 0,
        CaseError::Invalid
    );
    Ok(summary)
}

/// Optional exact-match filters for a live case ID page. Every set field must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaseFilter {
    pub action: Option<CaseAction>,
    pub outcome: Option<CaseOutcome>,
    pub subject_id: Option<i64>,
    pub actor_id: Option<i64>,
}

impl CaseFilter {
    /// Stored JSON values to compare, in SQL parameter order. Snowflakes are stored as strings.
    pub(super) fn sql_values(&self) -> Result<[Option<String>; 4]> {
        anyhow::ensure!(
            self.subject_id.is_none_or(|id| id > 0) && self.actor_id.is_none_or(|id| id > 0),
            CaseError::Invalid
        );
        fn tag<T: Serialize>(value: &T) -> Result<String> {
            match serde_json::to_value(value)? {
                serde_json::Value::String(tag) => Ok(tag),
                _ => Err(CaseError::Invalid.into()),
            }
        }
        Ok([
            self.action.as_ref().map(tag).transpose()?,
            self.outcome.as_ref().map(tag).transpose()?,
            self.subject_id.map(|id| id.to_string()),
            self.actor_id.map(|id| id.to_string()),
        ])
    }
}

/// Trusted installation budgets, configurable by future operator settings. No age expiry.
#[derive(Debug, Clone, Copy)]
pub struct CaseLimits {
    pub max_record_bytes: u32,
    pub max_evidence_items: u32,
    pub max_page_size: u32,
}
impl Default for CaseLimits {
    fn default() -> Self {
        Self {
            max_record_bytes: 65536,
            max_evidence_items: 32,
            max_page_size: 100,
        }
    }
}
impl CaseLimits {
    pub(super) fn validate(self) -> Result<()> {
        anyhow::ensure!(
            self.max_record_bytes > 0 && self.max_evidence_items > 0 && self.max_page_size > 0,
            CaseError::Limit
        );
        Ok(())
    }
    pub(super) fn page(self, count: u32) -> Result<()> {
        self.validate()?;
        anyhow::ensure!(count > 0 && count <= self.max_page_size, CaseError::Limit);
        Ok(())
    }
}
#[derive(Debug, thiserror::Error)]
pub enum CaseError {
    #[error("invalid moderation case")]
    Invalid,
    #[error("moderation case exceeds configured budget")]
    Limit,
    #[error("moderation case identity conflicts")]
    Conflict,
    #[error("case cleanup requires a closed membership")]
    Active,
}
#[derive(Debug, PartialEq, Eq)]
pub enum RecordCase {
    Created(CaseId),
    Existing(CaseId),
    Removed(CaseId),
}

fn validate_data(data: &CaseData, limits: CaseLimits) -> Result<()> {
    limits.validate()?;
    data.source.key()?;
    anyhow::ensure!(
        (data.subject_id > 0 || (data.redacted.subject && data.subject_id == 0))
            && data.actor_id.is_none_or(|id| id > 0)
            && data.occurred_at_ms > 0,
        CaseError::Invalid
    );
    anyhow::ensure!(
        data.ban_attempt_tag.is_none()
            || (data.action == CaseAction::Ban
                && matches!(data.source, CaseSource::Application { .. })),
        CaseError::Invalid
    );
    let mut text_bytes = data.reason.as_ref().map_or(0, |s| s.len());
    if let CaseEvidence::Text(items) = &data.evidence {
        anyhow::ensure!(
            !items.is_empty() && items.len() <= limits.max_evidence_items as usize,
            CaseError::Limit
        );
        for item in items {
            anyhow::ensure!(
                item.channel_id > 0
                    && item.message_id > 0
                    && item.author_id > 0
                    && item.occurred_at_ms > 0
                    && !item.text.is_empty(),
                CaseError::Invalid
            );
            text_bytes = text_bytes
                .checked_add(item.text.len())
                .ok_or(CaseError::Limit)?;
        }
    }
    anyhow::ensure!(
        text_bytes <= limits.max_record_bytes as usize,
        CaseError::Limit
    );
    Ok(())
}

impl GuildDataStore {
    /// Record observed facts under a stable source key. Retry with the same key and
    /// payload; conflicting facts fail. Removed keys never recreate their payload.
    pub async fn record_case(
        &self,
        scope: GuildDataScope,
        id: CaseId,
        data: CaseData,
        limits: CaseLimits,
    ) -> Result<RecordCase> {
        self.record_case_with_visibility(scope, id, data, limits, false)
            .await
    }

    pub(crate) async fn record_case_with_visibility(
        &self,
        scope: GuildDataScope,
        id: CaseId,
        mut data: CaseData,
        limits: CaseLimits,
        hide_from_member_history: bool,
    ) -> Result<RecordCase> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        validate_data(&data, limits)?;
        let source = data.source.key()?;
        data.reason = data
            .reason
            .map(|reason| crate::ban_reason::without_tag(&reason).to_owned());
        // Preserve the legacy field order for exact-payload replay comparisons.
        #[derive(Serialize)]
        struct StoredCase<'a> {
            #[serde(flatten)]
            data: &'a CaseData,
            #[serde(skip_serializing_if = "Option::is_none")]
            ban_attempt_tag: Option<&'a crate::ban_reason::BanAttemptTag>,
        }
        let payload = serde_json::to_string(&StoredCase {
            data: &data,
            ban_attempt_tag: data.ban_attempt_tag.as_ref(),
        })?;
        anyhow::ensure!(
            payload.len() <= limits.max_record_bytes as usize,
            CaseError::Limit
        );
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            #[cfg(any(test, feature = "test-support"))]
            // Dropping the receiver signals that the blocking call has exited, even on error.
            let _call_lifetime = take_case_record_stall(&source).map(|stall| stall());
            let mut tx = conn.transaction_primary_write()?;
            verify_scope(&tx, &expected, &scope, true)?;
            let matched = super::case_sources::source_match(&tx, &scope, &source)?;
            // Fetch only matching identities and a SQL equality bit, never another payload.
            // A deletion request may have redacted the stored facts. A replay of
            // the original record must not restore them.
            let mut stmt = tx.prepare("SELECT case_id,source_key,deleted,payload=?4 AND hide_from_member_history=?6,
                    json_type(payload,'$.redacted')='object'
                FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND (case_id=?3 OR case_id=?5)")?;
            let rows = stmt.query_map(params![scope.guild_id(),scope.enrollment.id.as_str(),id.as_str(),payload.as_str(),matched.as_ref().map_or("", |m| m.id.as_str()),hide_from_member_history], |r| Ok((r.get::<String>(0)?,r.get::<String>(1)?,r.get::<bool>(2)?,r.get::<Option<bool>>(3)?,r.get::<Option<bool>>(4)?)))?;
            let mut existing = None;
            for row in rows {
                let (found, key, deleted, equal, redacted) = row?;
                // A redacted case behaves like a removed one: its source is known,
                // and no evidence may be attached to it again.
                let deleted = deleted || redacted == Some(true);
                anyhow::ensure!(existing.is_none() && matched.as_ref().is_some_and(|m| m.id.as_str()==found), CaseError::Conflict);
                let found = CaseId::try_from(found)?;
                existing = Some(match CasePayloadState::from_deleted(deleted) {
                    CasePayloadState::Removed => RecordCase::Removed(found),
                    CasePayloadState::Live => {
                        anyhow::ensure!(key==source && equal==Some(true), CaseError::Conflict);
                        RecordCase::Existing(found)
                    }
                });
            }
            drop(stmt);
            if let Some(existing) = existing { tx.finish_read()?; return Ok(existing); }
            tx.ensure_mutation_receipt()?;
            tx.execute_rows(
                "INSERT INTO guild_cases(guild_id,enrollment_id,case_id,source_key,payload,deleted,hide_from_member_history)
                 VALUES(?1,?2,?3,?4,?5,0,?6)",
                params![scope.guild_id(),scope.enrollment.id.as_str(),id.as_str(),source.as_str(),payload.as_str(),hide_from_member_history],
                1,
            )?;
            if !hide_from_member_history {
                tx.execute_rows(
                    "INSERT OR IGNORE INTO guild_member_case_index(guild_id,enrollment_id,user_id,case_id,action_kind,occurred_at_ms) SELECT ?1,?2,CAST(json_extract(?5,'$.subject_id') AS INTEGER),?3,json_extract(?5,'$.action'),CAST(json_extract(?5,'$.occurred_at_ms') AS INTEGER) WHERE json_valid(?5) AND json_extract(?5,'$.subject_id') IS NOT NULL AND json_extract(?5,'$.action') IS NOT NULL",
                    params![
                        scope.guild_id(),
                        scope.enrollment.id.as_str(),
                        id.as_str(),
                        source.as_str(),
                        payload.as_str()
                    ],
                    1,
                )?;
            }
            tx.commit()?;
            Ok(RecordCase::Created(id))
        }).await
    }

    /// Inserts a guild case row without touching `guild_member_case_index` (tests only).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn insert_unindexed_case_for_test(
        &self,
        scope: GuildDataScope,
        case_id: CaseId,
        source_key: String,
        payload: String,
    ) -> Result<()> {
        self.check_target(&scope.placement)?;
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            let mut tx = conn.transaction_primary_write()?;
            verify_scope(&tx, &expected, &scope, true)?;
            tx.ensure_mutation_receipt()?;
            tx.execute_rows(
                "INSERT INTO guild_cases(guild_id,enrollment_id,case_id,source_key,payload,deleted) VALUES(?1,?2,?3,?4,?5,0)",
                params![
                    scope.guild_id(),
                    scope.enrollment.id.as_str(),
                    case_id.as_str(),
                    source_key.as_str(),
                    payload.as_str()
                ],
                1,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn remove_case_index_for_test(
        &self,
        scope: GuildDataScope,
        case_id: CaseId,
    ) -> Result<()> {
        self.check_target(&scope.placement)?;
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            let mut tx = conn.transaction_primary_write()?;
            verify_scope(&tx, &expected, &scope, true)?;
            tx.ensure_mutation_receipt()?;
            tx.execute_rows(
                "DELETE FROM guild_member_case_index WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3",
                params![
                    scope.guild_id(),
                    scope.enrollment.id.as_str(),
                    case_id.as_str()
                ],
                1,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn case(
        &self,
        scope: GuildDataScope,
        id: CaseId,
        limits: CaseLimits,
    ) -> Result<Option<CaseData>> {
        self.check_target(&scope.placement)?;
        limits.validate()?;
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            let tx = conn.transaction_primary_snapshot()?;
            verify_scope(&tx, &expected, &scope, true)?;
            let row = tx.query_row("SELECT CASE WHEN length(CAST(payload AS BLOB))<=?4 THEN payload ELSE NULL END FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND deleted=0", params![scope.guild_id(),scope.enrollment.id.as_str(),id.as_str(),limits.max_record_bytes as i64], |r| Ok(r.get::<Option<String>>(0)?)).optional()?;
            let result = match row {
                None => None,
                Some(None) => return Err(CaseError::Limit.into()),
                Some(Some(payload)) => { let data = serde_json::from_str(&payload)?; validate_data(&data, limits)?; Some(data) }
            };
            tx.finish_read()?;
            Ok(result)
        }).await
    }

    /// Read a bounded ID page's summaries in one scoped snapshot, including empty pages.
    /// Removed/missing records are omitted without changing the caller's ID cursor.
    pub async fn case_summaries(
        &self,
        scope: GuildDataScope,
        ids: Vec<CaseId>,
        limits: CaseLimits,
    ) -> Result<std::collections::BTreeMap<String, CaseSummary>> {
        self.check_target(&scope.placement)?;
        limits.validate()?;
        anyhow::ensure!(ids.len() <= limits.max_page_size as usize, CaseError::Limit);
        let ids = serde_json::to_string(&ids)?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let mut stmt = tx.prepare(&format!(
                    "SELECT case_id, {CASE_SUMMARY_SQL}
                     FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND deleted=0
                       AND case_id IN (SELECT value FROM json_each(?4))",
                ))?;
                let rows = stmt.query_map(
                    params![
                        scope.guild_id(),
                        scope.enrollment.id.as_str(),
                        i64::from(limits.max_record_bytes),
                        ids
                    ],
                    |r| Ok((r.get::<String>(0)?, r.get::<Option<String>>(1)?)),
                )?;
                let mut summaries = std::collections::BTreeMap::new();
                for row in rows {
                    let (id, payload) = row?;
                    summaries.insert(id, parse_case_summary(payload)?);
                }
                drop(stmt);
                tx.finish_read()?;
                Ok(summaries)
            })
            .await
    }

    /// Keyset page in opaque ID order, not chronology. Never loads evidence payloads.
    pub async fn case_ids(
        &self,
        scope: GuildDataScope,
        after: Option<CaseId>,
        count: u32,
        limits: CaseLimits,
    ) -> Result<Vec<CaseId>> {
        self.matching_case_ids(scope, after, count, CaseFilter::default(), limits)
            .await
    }

    /// [`Self::case_ids`] limited to live records whose stored facts match every set
    /// filter field. Still a keyset page in opaque ID order; a narrow filter may read
    /// past many non-matching rows to fill it.
    pub async fn matching_case_ids(
        &self,
        scope: GuildDataScope,
        after: Option<CaseId>,
        count: u32,
        filter: CaseFilter,
        limits: CaseLimits,
    ) -> Result<Vec<CaseId>> {
        limits.page(count)?;
        self.case_ids_by_removal(scope, after, i64::from(count), false, filter)
            .await
    }

    /// Retained removal identities only, for scoped cleanup recovery. No payloads.
    pub async fn removed_case_ids(
        &self,
        scope: GuildDataScope,
        after: Option<CaseId>,
        count: u32,
        limits: CaseLimits,
    ) -> Result<Vec<CaseId>> {
        limits.page(count)?;
        self.case_ids_by_removal(scope, after, i64::from(count), true, CaseFilter::default())
            .await
    }

    /// Page retained removal identities with one extra row to detect continuation.
    pub async fn removed_case_page(
        &self,
        scope: GuildDataScope,
        after: Option<CaseId>,
        count: u32,
        limits: CaseLimits,
    ) -> Result<(Vec<CaseId>, Option<CaseId>)> {
        limits.page(count)?;
        let mut ids = self
            .case_ids_by_removal(
                scope,
                after,
                i64::from(count) + 1,
                true,
                CaseFilter::default(),
            )
            .await?;
        let next = if ids.len() > count as usize {
            ids.pop();
            ids.last().cloned()
        } else {
            None
        };
        Ok((ids, next))
    }

    async fn case_ids_by_removal(
        &self,
        scope: GuildDataScope,
        after: Option<CaseId>,
        count: i64,
        removed: bool,
        filter: CaseFilter,
    ) -> Result<Vec<CaseId>> {
        self.check_target(&scope.placement)?;
        let [action, outcome, subject, actor] = filter.sql_values()?;
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            let tx = conn.transaction_primary_snapshot()?;
            verify_scope(&tx, &expected, &scope, true)?;
            // Removed rows keep no payload, so callers filter live pages only.
            let mut stmt = tx.prepare("SELECT case_id FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND deleted=?5 AND case_id>?3
                AND (?6 IS NULL OR json_extract(payload,'$.action')=?6)
                AND (?7 IS NULL OR json_extract(payload,'$.outcome')=?7)
                AND (?8 IS NULL OR json_extract(payload,'$.subject_id')=?8)
                AND (?9 IS NULL OR json_extract(payload,'$.actor_id')=?9)
                ORDER BY case_id LIMIT ?4")?;
            let rows = stmt.query_map(params![scope.guild_id(),scope.enrollment.id.as_str(),after.as_ref().map_or("",CaseId::as_str),count,removed,action,outcome,subject,actor], |r| Ok(r.get::<String>(0)?))?;
            let mut ids = Vec::new();
            for row in rows { ids.push(CaseId::try_from(row?)?); }
            drop(stmt);
            tx.finish_read()?;
            Ok(ids)
        }).await
    }

    pub async fn case_count(&self, scope: GuildDataScope, limits: CaseLimits) -> Result<i64> {
        self.check_target(&scope.placement)?;
        limits.validate()?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND deleted=0",
                    params![scope.guild_id(), scope.enrollment.id.as_str()],
                    |r| Ok(r.get(0)?),
                )?;
                tx.finish_read()?;
                Ok(count)
            })
            .await
    }

    /// Remove retained text/reason/actor/subject/outcome atomically. Keep only replay
    /// identities until closed-membership cleanup. No Discord side effect is performed.
    pub async fn remove_case(&self, scope: GuildDataScope, id: CaseId) -> Result<bool> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        let core = self.core.clone();
        self.db.with_conn(move |conn| {
            let mut tx = conn.transaction_primary_write()?;
            if let Err(error) = Self::confirm_captured_enrollment(&core, &scope) {
                tx.finish_read()?;
                return Err(error);
            }
            verify_scope(&tx, &expected, &scope, true)?;
            let state = tx.query_row("SELECT deleted=0 FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3", params![scope.guild_id(),scope.enrollment.id.as_str(),id.as_str()], |r| Ok(CasePayloadState::from_deleted(!r.get::<bool>(0)?))).optional()?;
            match state {
                Some(CasePayloadState::Live) => {},
                None | Some(CasePayloadState::Removed) => { tx.finish_read()?; return Ok(false); }
            }
            tx.ensure_mutation_receipt()?;
            tx.execute_rows("UPDATE guild_cases SET deleted=1,payload=NULL WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3", params![scope.guild_id(),scope.enrollment.id.as_str(),id.as_str()], 1)?;
            tx.commit()?;
            Ok(true)
        }).await
    }

    /// Bounded payload/replay-key cleanup only after the exact membership is closed.
    /// Directory erasure is coordinated separately by tenant runtime.
    pub async fn purge_closed_cases(
        &self,
        scope: GuildDataScope,
        count: u32,
        limits: CaseLimits,
    ) -> Result<usize> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        limits.page(count)?;
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            let mut tx = conn.transaction_primary_write()?;
            let (active,_) = verify_scope(&tx, &expected, &scope, false)?;
            anyhow::ensure!(!active, CaseError::Active);
            let any: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2)", params![scope.guild_id(),scope.enrollment.id.as_str()], |r| Ok(r.get(0)?))?;
            if !any { tx.finish_read()?; return Ok(0); }
            tx.prepare_reclaim()?;
            let removed = tx.execute_reclaim("DELETE FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND case_id IN (SELECT case_id FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 ORDER BY case_id LIMIT ?3)", params![scope.guild_id(),scope.enrollment.id.as_str(),count as i64])?;
            tx.commit()?;
            Ok(removed)
        }).await
    }

    /// Move one Attempted case to a final outcome. An already-final case is left unchanged.
    pub async fn settle_case_outcome(
        &self,
        scope: GuildDataScope,
        id: CaseId,
        outcome: CaseOutcome,
        limits: CaseLimits,
    ) -> Result<Option<CaseData>> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let final_outcome = FinalCaseOutcome::from_outcome(&outcome)?;
        let expected = self.expected.clone();
        self.db.with_conn(move |conn| {
            let mut tx = conn.transaction_primary_write()?;
            verify_scope(&tx, &expected, &scope, true)?;
            let payload: Option<String> = tx.query_row(
                "SELECT payload FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND deleted=0",
                params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str()],
                |row| Ok(row.get(0)?),
            ).optional()?;
            let Some(payload) = payload else {
                tx.finish_read()?;
                return Ok(None);
            };
            let current: CaseData = serde_json::from_str(&payload)?;
            match current.outcome {
                CaseOutcome::Attempted => {},
                CaseOutcome::Succeeded | CaseOutcome::Failed | CaseOutcome::Uncertain => {
                    tx.finish_read()?;
                    return Ok(None);
                }
            }
            tx.ensure_mutation_receipt()?;
            tx.execute_rows(
                "UPDATE guild_cases SET payload=json_set(payload, '$.outcome', ?4)
                 WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND deleted=0
                   AND json_extract(payload, '$.outcome')='attempted'",
                params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str(), final_outcome.as_sql()],
                1,
            )?;
            let updated: Option<String> = tx.query_row(
                "SELECT CASE WHEN length(CAST(payload AS BLOB))<=?4 THEN payload ELSE NULL END
                 FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND deleted=0",
                params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str(), limits.max_record_bytes as i64],
                |row| Ok(row.get(0)?),
            ).optional()?;
            let Some(updated) = updated else {
                tx.finish_read()?;
                return Err(CaseError::Limit.into());
            };
            let data: CaseData = serde_json::from_str(&updated)?;
            validate_data(&data, limits)?;
            anyhow::ensure!(data.outcome == outcome, CaseError::Conflict);
            tx.commit()?;
            Ok(Some(data))
        }).await
    }

    /// Settle only the subject's own tagged attempt. Legacy untagged cases stay pending.
    pub async fn settle_tagged_application_ban(
        &self,
        scope: GuildDataScope,
        subject_id: i64,
        discord_reason: &str,
        limits: CaseLimits,
    ) -> Result<Vec<(CaseId, CaseData)>> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        anyhow::ensure!(subject_id > 0, CaseError::Invalid);
        let Some(tag) = crate::ban_reason::attempt_tag(discord_reason) else {
            return Ok(Vec::new());
        };
        let tag = tag.to_owned();
        let expected = self.expected.clone();
        let chosen = self
            .db
            .with_conn({
                let scope = scope.clone();
                move |conn| {
                    let tx = conn.transaction_primary_snapshot()?;
                    verify_scope(&tx, &expected, &scope, true)?;
                    // Include final cases so replay cannot select another pending case.
                    // Refuse an ambiguous tag rather than guessing an identity.
                    let mut stmt = tx.prepare(
                        "SELECT case_id FROM guild_cases
                     WHERE guild_id=?1 AND enrollment_id=?2 AND deleted=0 AND json_valid(payload)
                       AND json_extract(payload, '$.action')='ban'
                       AND CAST(json_extract(payload, '$.subject_id') AS INTEGER)=?3
                       AND json_type(payload, '$.source.application') IS NOT NULL
                       AND json_extract(payload, '$.ban_attempt_tag')=?4 LIMIT 2",
                    )?;
                    let ids = stmt
                        .query_map(
                            params![
                                scope.guild_id(),
                                scope.enrollment.id.as_str(),
                                subject_id,
                                tag
                            ],
                            |row| Ok(row.get::<String>(0)?),
                        )?
                        .collect::<Result<Vec<_>>>()?;
                    drop(stmt);
                    tx.finish_read()?;
                    Ok(match ids.as_slice() {
                        [] => TaggedBanMatch::Missing,
                        [id] => TaggedBanMatch::Unique(CaseId::try_from(id.clone())?),
                        _ => TaggedBanMatch::Ambiguous,
                    })
                }
            })
            .await?;
        let TaggedBanMatch::Unique(id) = chosen else {
            return Ok(Vec::new());
        };
        let mut settled = Vec::new();
        if let Some(data) = self
            .settle_case_outcome(scope, id.clone(), CaseOutcome::Succeeded, limits)
            .await?
        {
            settled.push((id, data));
        }
        Ok(settled)
    }
}

enum TaggedBanMatch {
    Missing,
    Unique(CaseId),
    Ambiguous,
}

#[cfg(any(test, feature = "test-support"))]
type CaseRecordStall = Box<dyn FnOnce() -> tokio::sync::oneshot::Receiver<()> + Send>;
#[cfg(any(test, feature = "test-support"))]
static STALL_CASE_SOURCE: std::sync::Mutex<Option<(String, CaseRecordStall)>> =
    std::sync::Mutex::new(None);

/// Hold the next insert for this source inside its blocking database call.
#[cfg(any(test, feature = "test-support"))]
pub fn stall_next_case_record(
    source: String,
    stall: impl FnOnce() + Send + 'static,
) -> tokio::sync::oneshot::Sender<()> {
    let (finished, lifetime) = tokio::sync::oneshot::channel();
    *STALL_CASE_SOURCE.lock().unwrap() = Some((
        source,
        Box::new(move || {
            stall();
            lifetime
        }),
    ));
    finished
}

#[cfg(any(test, feature = "test-support"))]
fn take_case_record_stall(source: &str) -> Option<CaseRecordStall> {
    STALL_CASE_SOURCE
        .lock()
        .unwrap()
        .take_if(|(key, _)| key == source)
        .map(|(_, stall)| stall)
}
