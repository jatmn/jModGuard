//! Per-user deletion requests for one membership, and the bounded steps that
//! remove or redact that person's data. Discord moderation actions are never changed.
use super::case_history::{CaseHistoryBody, CaseHistoryData};
use super::cases::{CaseData, CaseEvidence, CaseId};
use super::tenant_logs::verify_scope;
use super::*;
use crate::db::write_budget::BoundedWrites;
use serde::Deserialize;

/// Opaque request reference shown to the handler. It never contains the subject.
pub type DeletionRequestId = CaseId;

const DAY_MS: i64 = 86_400_000;
/// A request that was never confirmed is removed with its Discord ID after this period.
pub const UNCONFIRMED_RETENTION_MS: i64 = 30 * DAY_MS;

/// Whether a request that began at `recorded_at_ms` can still be recorded in
/// a server it missed. The store enforces this when it adds the row, and the
/// owner list reports it from the same server clock.
pub fn recovery_open(recorded_at_ms: i64, now_ms: i64) -> bool {
    now_ms < recorded_at_ms.saturating_add(UNCONFIRMED_RETENTION_MS)
}
/// A completed request keeps only its status and counts for this period.
pub const COMPLETED_RETENTION_MS: i64 = 90 * DAY_MS;
/// Bounded work per transaction.
const SNAPSHOT_BATCH: i64 = 100;
const PRUNE_BATCH: i64 = 100;
pub const CASE_BATCH: u32 = 25;
pub const LIST_LIMIT: i64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionOrigin {
    /// Recorded by a moderator of this server.
    Guild,
    /// Recorded privately by the bot operator for every hosted server.
    Operator,
}

impl DeletionOrigin {
    fn as_sql(self) -> &'static str {
        match self {
            Self::Guild => "guild",
            Self::Operator => "operator",
        }
    }
    fn parse(value: &str) -> Result<Self> {
        match value {
            "guild" => Ok(Self::Guild),
            "operator" => Ok(Self::Operator),
            _ => Err(DeletionError::Invalid.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionState {
    /// Recorded; the handler has not yet confirmed account ownership.
    Verifying,
    /// Ownership confirmed; waiting for the handler to confirm the erasure.
    Verified,
    /// Confirmed and waiting for, or in, erasure.
    Queued,
    /// The last attempt stopped before finishing. Work remains.
    Attention,
    /// Every step finished. The Discord ID is no longer stored.
    Complete,
}

impl DeletionState {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "verifying" => Ok(Self::Verifying),
            "verified" => Ok(Self::Verified),
            "queued" => Ok(Self::Queued),
            "attention" => Ok(Self::Attention),
            "complete" => Ok(Self::Complete),
            _ => Err(DeletionError::Invalid.into()),
        }
    }
}

/// How the handler confirmed that the requester controls the Discord account.
/// An entered ID alone never verifies a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationMethod {
    /// The request arrived as a direct message from that account.
    DiscordDm,
    /// The account confirmed the request in a server channel.
    ServerMessage,
    /// The account confirmed through a signed-in support ticket.
    SignedInTicket,
    /// Another channel where the account proved control, such as a reply from it.
    OtherChannel,
}

impl VerificationMethod {
    fn as_sql(self) -> &'static str {
        match self {
            Self::DiscordDm => "discord_dm",
            Self::ServerMessage => "server_message",
            Self::SignedInTicket => "signed_in_ticket",
            Self::OtherChannel => "other_channel",
        }
    }
    fn parse(value: &str) -> Result<Self> {
        match value {
            "discord_dm" => Ok(Self::DiscordDm),
            "server_message" => Ok(Self::ServerMessage),
            "signed_in_ticket" => Ok(Self::SignedInTicket),
            "other_channel" => Ok(Self::OtherChannel),
            _ => Err(DeletionError::Invalid.into()),
        }
    }
}

/// Counts only. Never IDs, names or excerpts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ErasureCounts {
    pub directory_entries: u64,
    pub message_snapshots: u64,
    pub cases_redacted: u64,
    pub history_entries: u64,
    pub evidence_items: u64,
    pub audit_records: u64,
    pub core_records: u64,
    /// Active bans keep the Discord ID so an unban, including a scheduled one
    /// already being dispatched, still works.
    pub retained_active_bans: u64,
}

impl ErasureCounts {
    pub fn add(&mut self, other: &Self) {
        self.directory_entries += other.directory_entries;
        self.message_snapshots += other.message_snapshots;
        self.cases_redacted += other.cases_redacted;
        self.history_entries += other.history_entries;
        self.evidence_items += other.evidence_items;
        self.audit_records += other.audit_records;
        self.core_records += other.core_records;
        // Each attempt reports the bans it currently retains; repeating it must not add them again.
        self.retained_active_bans = self.retained_active_bans.max(other.retained_active_bans);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeletionRequest {
    pub request_id: DeletionRequestId,
    pub origin: DeletionOrigin,
    pub state: DeletionState,
    /// Present until the request completes or expires.
    #[serde(serialize_with = "crate::ids::ser_opt_i64_str")]
    pub subject_id: Option<i64>,
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub created_by: i64,
    pub created_at_ms: i64,
    #[serde(serialize_with = "crate::ids::ser_opt_i64_str")]
    pub verified_by: Option<i64>,
    pub verified_at_ms: Option<i64>,
    pub verification: Option<VerificationMethod>,
    #[serde(serialize_with = "crate::ids::ser_opt_i64_str")]
    pub confirmed_by: Option<i64>,
    pub confirmed_at_ms: Option<i64>,
    pub attempts: i64,
    /// A short code naming the unfinished step, never data.
    pub attention: Option<String>,
    pub result: ErasureCounts,
    pub updated_at_ms: i64,
    pub completed_at_ms: Option<i64>,
    pub expires_at_ms: Option<i64>,
}

/// What an erasure would change in this server's guild store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ErasurePreview {
    pub directory_entries: u64,
    pub message_snapshots: u64,
    /// Cases filed against the requester.
    pub cases_about: u64,
    /// Other cases that name the requester as actor, evidence author or in text.
    pub cases_mentioning: u64,
    pub history_entries: u64,
    pub evidence_items: u64,
    pub audit_records: u64,
    /// A ban for this account is still being recorded; erasure waits for it.
    pub moderation_in_progress: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum DeletionError {
    #[error("invalid deletion request")]
    Invalid,
    #[error("deletion request not found")]
    NotFound,
    #[error("deletion request is not in a state that allows this step")]
    State,
    #[error("an unfinished deletion request already exists for this account")]
    Duplicate(DeletionRequestId),
    #[error("deletion request identity conflicts")]
    Conflict,
}

/// One handler step on a request. The erasure itself runs in the bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionStep {
    Verify(VerificationMethod),
    Confirm,
    Retry,
    Cancel,
}

/// What remains after an attempt's steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErasureRemaining {
    None,
    /// Cancelled private evidence still waits for its storage cleanup.
    Evidence,
    /// A case still names the subject.
    Cases,
}

/// Result of a guild-store directory step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryErasure {
    Done(ErasureCounts),
    /// A ban for this account is still being recorded. Retry later.
    ModerationInProgress,
}

const REQUEST_COLUMNS: &str = "request_id,origin,state,subject_id,created_by,created_at_ms,verified_by,verified_at_ms,verification,confirmed_by,confirmed_at_ms,attempts,attention,result,updated_at_ms,completed_at_ms,expires_at_ms";

fn read_request(row: &crate::db_compat::Row) -> Result<DeletionRequest> {
    let verification: Option<String> = row.get(8)?;
    let result: String = row.get(13)?;
    Ok(DeletionRequest {
        request_id: CaseId::try_from(row.get::<String>(0)?)?,
        origin: DeletionOrigin::parse(&row.get::<String>(1)?)?,
        state: DeletionState::parse(&row.get::<String>(2)?)?,
        subject_id: row.get(3)?,
        created_by: row.get(4)?,
        created_at_ms: row.get(5)?,
        verified_by: row.get(6)?,
        verified_at_ms: row.get(7)?,
        verification: verification
            .as_deref()
            .map(VerificationMethod::parse)
            .transpose()?,
        confirmed_by: row.get(9)?,
        confirmed_at_ms: row.get(10)?,
        attempts: row.get(11)?,
        attention: row.get(12)?,
        result: serde_json::from_str(&result)?,
        updated_at_ms: row.get(14)?,
        completed_at_ms: row.get(15)?,
        expires_at_ms: row.get(16)?,
    })
}

fn load_request(
    conn: &impl SqlExecutor,
    scope: &GuildDataScope,
    id: &CaseId,
) -> Result<Option<DeletionRequest>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REQUEST_COLUMNS} FROM guild_deletion_requests
         WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3"
    ))?;
    let mut rows = stmt.query_map(
        params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str()],
        read_request,
    )?;
    let request = rows.next().transpose()?;
    drop(rows);
    drop(stmt);
    Ok(request)
}

/// A request is visible to its origin only, and not after it expires.
fn visible(
    request: Option<DeletionRequest>,
    origin: DeletionOrigin,
    now_ms: i64,
) -> Option<DeletionRequest> {
    request.filter(|request| {
        request.origin == origin && request.expires_at_ms.is_none_or(|expires| expires > now_ms)
    })
}

fn add_counts(
    tx: &impl SqlExecutor,
    scope: &GuildDataScope,
    id: &CaseId,
    counts: &ErasureCounts,
    now_ms: i64,
) -> Result<()> {
    let current: String = tx.query_row(
        "SELECT result FROM guild_deletion_requests WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3",
        params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str()],
        |r| Ok(r.get(0)?),
    )?;
    let mut total: ErasureCounts = serde_json::from_str(&current)?;
    total.add(counts);
    tx.execute_rows(
        "UPDATE guild_deletion_requests SET result=?4,updated_at_ms=?5
         WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3",
        params![
            scope.guild_id(),
            scope.enrollment.id.as_str(),
            id.as_str(),
            serde_json::to_string(&total)?,
            now_ms
        ],
        1,
    )?;
    Ok(())
}

/// The work steps only run for a confirmed request still waiting to finish.
fn require_queued(
    tx: &impl SqlExecutor,
    scope: &GuildDataScope,
    id: &CaseId,
    subject: i64,
) -> Result<()> {
    let state: Option<(String, Option<i64>)> = tx
        .query_row(
            "SELECT state,subject_id FROM guild_deletion_requests WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3",
            params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    anyhow::ensure!(
        state.is_some_and(|(state, stored)| state == "queued" && stored == Some(subject)),
        DeletionError::State
    );
    Ok(())
}

/// Replace `<@ID>`, `<@!ID>` and the bare decimal ID (not part of a longer number).
pub fn redact_mentions(text: &str, subject: i64) -> Option<String> {
    let id = subject.to_string();
    if subject <= 0 || !text.contains(&id) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut changed = false;
    while index < text.len() {
        let rest = &text[index..];
        let mention = ["<@!", "<@"].into_iter().find_map(|prefix| {
            let after = rest.strip_prefix(prefix)?;
            let tail = after.strip_prefix(id.as_str())?;
            tail.starts_with('>').then_some(prefix.len() + id.len() + 1)
        });
        if let Some(length) = mention {
            out.push_str("[removed]");
            index += length;
            changed = true;
            continue;
        }
        if rest.starts_with(id.as_str())
            && (index == 0 || !bytes[index - 1].is_ascii_digit())
            && bytes
                .get(index + id.len())
                .is_none_or(|next| !next.is_ascii_digit())
        {
            out.push_str("[removed]");
            index += id.len();
            changed = true;
            continue;
        }
        let ch = rest.chars().next().unwrap_or_default();
        out.push(ch);
        index += ch.len_utf8().max(1);
    }
    changed.then_some(out)
}

/// What redacting one case removes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CaseRedactionPlan {
    pub about_subject: bool,
    /// Message IDs of removed text evidence, so matching attachments are cancelled.
    pub removed_messages: Vec<i64>,
}

/// Redact one case's facts for `subject`. Returns `None` when nothing names them.
pub fn redact_case_data(data: &mut CaseData, subject: i64) -> Option<CaseRedactionPlan> {
    let mut plan = CaseRedactionPlan::default();
    let mut changed = false;
    if data.subject_id == subject {
        plan.about_subject = true;
        data.subject_id = 0;
        data.redacted.subject = true;
        if data.reason.take().is_some() {
            data.redacted.reason = true;
        }
        if let CaseEvidence::Text(items) = &data.evidence {
            plan.removed_messages = items.iter().map(|item| item.message_id).collect();
            data.evidence = CaseEvidence::Unavailable;
        }
        data.redacted.evidence = true;
        changed = true;
    }
    if data.actor_id == Some(subject) {
        data.actor_id = None;
        data.redacted.actor = true;
        changed = true;
    }
    if let Some(reason) = &data.reason
        && let Some(redacted) = redact_mentions(reason, subject)
    {
        data.reason = Some(redacted);
        data.redacted.mentions = true;
        changed = true;
    }
    if let CaseEvidence::Text(items) = &mut data.evidence {
        let before = items.len();
        items.retain(|item| {
            if item.author_id == subject {
                plan.removed_messages.push(item.message_id);
                false
            } else {
                true
            }
        });
        if items.len() != before {
            data.redacted.evidence = true;
            changed = true;
        }
        for item in items.iter_mut() {
            if let Some(redacted) = redact_mentions(&item.text, subject) {
                item.text = redacted;
                data.redacted.mentions = true;
                changed = true;
            }
        }
        if items.is_empty() {
            data.evidence = CaseEvidence::Unavailable;
        }
    }
    changed.then_some(plan)
}

/// Redact one history entry. On a case about the requester, free text is removed.
pub fn redact_history_entry(data: &mut CaseHistoryData, subject: i64, about_subject: bool) -> bool {
    let mut changed = false;
    if data.actor_id == Some(subject) {
        data.actor_id = None;
        data.actor_removed = true;
        changed = true;
    }
    let remove_text = match &data.body {
        CaseHistoryBody::Removed {} => false,
        CaseHistoryBody::Note { .. } | CaseHistoryBody::Correction { .. } if about_subject => true,
        _ => false,
    };
    if remove_text {
        data.body = CaseHistoryBody::Removed {};
        return true;
    }
    let mut mention = |text: &mut String| {
        if let Some(redacted) = redact_mentions(text, subject) {
            *text = redacted;
            changed = true;
        }
    };
    match &mut data.body {
        CaseHistoryBody::Note { text } => mention(text),
        CaseHistoryBody::Correction {
            reason,
            explanation,
            ..
        } => {
            mention(explanation);
            if let Some(super::case_history::CaseReasonCorrection::Set(reason)) = reason {
                mention(reason);
            }
        }
        CaseHistoryBody::Policy { description, .. } => mention(description),
        CaseHistoryBody::Removed {} => {}
    }
    changed
}

/// Serialize a case in its stored layout, keeping the private ban attempt tag.
fn stored_case_payload(data: &CaseData) -> Result<String> {
    #[derive(Serialize)]
    struct StoredCase<'a> {
        #[serde(flatten)]
        data: &'a CaseData,
        #[serde(skip_serializing_if = "Option::is_none")]
        ban_attempt_tag: Option<&'a crate::ban_reason::BanAttemptTag>,
    }
    Ok(serde_json::to_string(&StoredCase {
        data,
        ban_attempt_tag: data.ban_attempt_tag.as_ref(),
    })?)
}

struct ScannedCase {
    about_subject: bool,
    history_entries: u64,
    evidence_items: u64,
}

/// A ban for the subject is still being recorded: the member directory holds a
/// pending ban, or a case about them is still `attempted`. Redacting now would
/// let its settlement or a later recovery record their ID again.
fn moderation_in_progress(
    tx: &impl SqlExecutor,
    scope: &GuildDataScope,
    subject: i64,
) -> Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM guild_member_pending_bans WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3)
             OR EXISTS(SELECT 1 FROM guild_cases WHERE guild_id=?1 AND enrollment_id=?2 AND deleted=0
                 AND list_subject=?3 AND list_outcome='attempted')",
        params![scope.guild_id(), scope.enrollment.id.as_str(), subject],
        |r| Ok(r.get(0)?),
    )
}

fn snapshot_count(tx: &impl SqlExecutor, scope: &GuildDataScope, subject: i64) -> Result<i64> {
    tx.query_row(
        "SELECT COUNT(*) FROM guild_message_snapshots WHERE guild_id=?1 AND enrollment_id=?2 AND author_id=?3",
        params![scope.guild_id(), scope.enrollment.id.as_str(), subject],
        |r| Ok(r.get(0)?),
    )
}

/// Live cases whose payload or history contains the subject's digits, after a keyset cursor.
/// Callers decide exact matches; a longer ID containing the digits is skipped by the cursor.
fn candidate_cases(
    tx: &impl SqlExecutor,
    scope: &GuildDataScope,
    subject: i64,
    after: Option<&CaseId>,
    limit: u32,
) -> Result<Vec<(CaseId, String)>> {
    let mut stmt = tx.prepare(
        "SELECT c.case_id,c.payload FROM guild_cases c
         WHERE c.guild_id=?1 AND c.enrollment_id=?2 AND c.deleted=0 AND c.case_id>?3
           AND (instr(c.payload,?4)>0 OR EXISTS(SELECT 1 FROM guild_case_history h
                WHERE h.guild_id=c.guild_id AND h.enrollment_id=c.enrollment_id
                  AND h.case_id=c.case_id AND instr(h.payload,?4)>0))
         ORDER BY c.case_id LIMIT ?5",
    )?;
    let rows = stmt.query_map(
        params![
            scope.guild_id(),
            scope.enrollment.id.as_str(),
            after.map_or("", CaseId::as_str),
            subject.to_string(),
            i64::from(limit)
        ],
        |r| Ok((r.get::<String>(0)?, r.get::<String>(1)?)),
    )?;
    let mut cases = Vec::new();
    for row in rows {
        let (id, payload) = row?;
        cases.push((CaseId::try_from(id)?, payload));
    }
    Ok(cases)
}

fn case_history_rows(
    tx: &impl SqlExecutor,
    scope: &GuildDataScope,
    case: &CaseId,
) -> Result<Vec<(String, String)>> {
    let mut stmt = tx.prepare(
        "SELECT entry_id,payload FROM guild_case_history WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 ORDER BY sequence",
    )?;
    let rows = stmt.query_map(
        params![
            scope.guild_id(),
            scope.enrollment.id.as_str(),
            case.as_str()
        ],
        |r| Ok((r.get::<String>(0)?, r.get::<String>(1)?)),
    )?;
    rows.collect()
}

/// Plan the redaction of one case without writing. Returns the new case payload
/// (if it changes), changed history entries, and the evidence selection.
struct PlannedCase {
    payload: Option<String>,
    about_subject: bool,
    removed_messages: Vec<i64>,
    history: Vec<(String, String)>,
}

fn plan_case(
    tx: &impl SqlExecutor,
    scope: &GuildDataScope,
    case: &CaseId,
    payload: &str,
    subject: i64,
) -> Result<Option<PlannedCase>> {
    let mut data: CaseData = serde_json::from_str(payload)?;
    let plan = redact_case_data(&mut data, subject);
    let about_subject = plan.as_ref().is_some_and(|plan| plan.about_subject);
    let mut history = Vec::new();
    for (entry, payload) in case_history_rows(tx, scope, case)? {
        let mut entry_data: CaseHistoryData = serde_json::from_str(&payload)?;
        if redact_history_entry(&mut entry_data, subject, about_subject) {
            history.push((entry, serde_json::to_string(&entry_data)?));
        }
    }
    if plan.is_none() && history.is_empty() {
        return Ok(None);
    }
    let removed_messages = plan
        .as_ref()
        .map(|plan| plan.removed_messages.clone())
        .unwrap_or_default();
    let payload = plan.map(|_| stored_case_payload(&data)).transpose()?;
    Ok(Some(PlannedCase {
        payload,
        about_subject,
        removed_messages,
        history,
    }))
}

fn live_evidence_count(
    tx: &impl SqlExecutor,
    scope: &GuildDataScope,
    case: &CaseId,
    all: bool,
    messages: &str,
) -> Result<i64> {
    tx.query_row(
        "SELECT COUNT(*) FROM guild_case_evidence WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND cancelled=0
         AND (?4 OR message_id IN (SELECT value FROM json_each(?5)))",
        params![scope.guild_id(), scope.enrollment.id.as_str(), case.as_str(), all, messages],
        |r| Ok(r.get(0)?),
    )
}

impl GuildDataStore {
    /// Record a new request in the `verifying` state. Retrying the same ID and
    /// subject returns the stored request.
    pub async fn create_deletion_request(
        &self,
        scope: GuildDataScope,
        origin: DeletionOrigin,
        id: DeletionRequestId,
        subject: i64,
        actor: i64,
        now_ms: i64,
    ) -> Result<DeletionRequest> {
        self.create_deletion_request_at(scope, origin, id, subject, actor, now_ms, None)
            .await
    }

    /// Like `create_deletion_request`, but the row records `recorded_at_ms` as
    /// the time the request began. An operator request records every server's
    /// row with the same start time, including rows added later to servers the
    /// first attempt missed, so the request keeps one participation cutoff and
    /// one unconfirmed-retention deadline whichever rows remain readable.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_deletion_request_at(
        &self,
        scope: GuildDataScope,
        origin: DeletionOrigin,
        id: DeletionRequestId,
        subject: i64,
        actor: i64,
        now_ms: i64,
        recorded_at_ms: Option<i64>,
    ) -> Result<DeletionRequest> {
        self.check_target(&scope.placement)?;
        let recorded_at_ms = recorded_at_ms.unwrap_or(now_ms);
        anyhow::ensure!(
            subject > 0 && actor > 0 && now_ms > 0,
            DeletionError::Invalid
        );
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        let core = self.core.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                if let Err(error) = Self::confirm_captured_enrollment(&core, &scope) {
                    tx.finish_read()?;
                    return Err(error);
                }
                verify_scope(&tx, &expected, &scope, true)?;
                let existing = load_request(&tx, &scope, &id)?;
                // An expired row is gone for every reader; a reused ID starts over.
                let expired = existing
                    .as_ref()
                    .is_some_and(|row| row.expires_at_ms.is_some_and(|at| at <= now_ms));
                if let Some(existing) = existing.filter(|_| !expired) {
                    anyhow::ensure!(
                        existing.origin == origin && existing.subject_id == Some(subject),
                        DeletionError::Conflict
                    );
                    tx.finish_read()?;
                    return Ok(existing);
                }
                // The start time only shapes a new row. A live row is returned
                // above whatever its age: confirmation clears its expiry, so a
                // replay of a queued request past the unconfirmed window still
                // succeeds. A new row must still fit in the request's window;
                // once it has passed the request can take no more servers, and
                // the owner records a new request instead.
                if recorded_at_ms <= 0 || recorded_at_ms > now_ms {
                    tx.finish_read()?;
                    return Err(DeletionError::Invalid.into());
                }
                if !recovery_open(recorded_at_ms, now_ms) {
                    tx.finish_read()?;
                    return Err(DeletionError::Conflict.into());
                }
                let duplicate: Option<String> = tx
                    .query_row(
                        "SELECT request_id FROM guild_deletion_requests WHERE guild_id=?1 AND enrollment_id=?2
                         AND origin=?3 AND subject_id=?4 AND (expires_at_ms IS NULL OR expires_at_ms>?5) LIMIT 1",
                        params![scope.guild_id(), scope.enrollment.id.as_str(), origin.as_sql(), subject, now_ms],
                        |r| Ok(r.get(0)?),
                    )
                    .optional()?;
                if let Some(duplicate) = duplicate {
                    tx.finish_read()?;
                    return Err(DeletionError::Duplicate(CaseId::try_from(duplicate)?).into());
                }
                tx.ensure_mutation_receipt()?;
                if expired {
                    tx.execute_rows(
                        "DELETE FROM guild_deletion_requests WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND expires_at_ms<=?4",
                        params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str(), now_ms],
                        1,
                    )?;
                }
                prune_expired_tx(&tx, &scope, now_ms)?;
                tx.execute_rows(
                    "INSERT INTO guild_deletion_requests(guild_id,enrollment_id,request_id,origin,state,subject_id,created_by,created_at_ms,updated_at_ms,expires_at_ms)
                     VALUES(?1,?2,?3,?4,'verifying',?5,?6,?7,?9,?8)",
                    params![
                        scope.guild_id(),
                        scope.enrollment.id.as_str(),
                        id.as_str(),
                        origin.as_sql(),
                        subject,
                        actor,
                        recorded_at_ms,
                        recorded_at_ms.saturating_add(UNCONFIRMED_RETENTION_MS),
                        now_ms
                    ],
                    1,
                )?;
                let created = load_request(&tx, &scope, &id)?.ok_or(DeletionError::NotFound)?;
                tx.commit()?;
                Ok(created)
            })
            .await
    }

    /// Apply one handler step. Returns the request afterwards, or `None` after Cancel.
    /// Repeating a step that already happened returns the stored request.
    #[allow(clippy::too_many_arguments)]
    pub async fn step_deletion_request(
        &self,
        scope: GuildDataScope,
        origin: DeletionOrigin,
        id: DeletionRequestId,
        step: DeletionStep,
        actor: i64,
        now_ms: i64,
    ) -> Result<Option<DeletionRequest>> {
        self.check_target(&scope.placement)?;
        anyhow::ensure!(actor > 0 && now_ms > 0, DeletionError::Invalid);
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        let core = self.core.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                if let Err(error) = Self::confirm_captured_enrollment(&core, &scope) {
                    tx.finish_read()?;
                    return Err(error);
                }
                verify_scope(&tx, &expected, &scope, true)?;
                let request = visible(load_request(&tx, &scope, &id)?, origin, now_ms)
                    .ok_or(DeletionError::NotFound)?;
                let guild = scope.guild_id();
                let enrollment = scope.enrollment.id.clone();
                let changed = match (step, request.state) {
                    (DeletionStep::Verify(method), DeletionState::Verifying) => {
                        tx.ensure_mutation_receipt()?;
                        tx.execute_rows(
                            "UPDATE guild_deletion_requests SET state='verified',verified_by=?4,verified_at_ms=?5,verification=?6,updated_at_ms=?5
                             WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND state='verifying'",
                            params![guild, enrollment.as_str(), id.as_str(), actor, now_ms, method.as_sql()],
                            1,
                        )?
                    }
                    (DeletionStep::Verify(method), _) if request.verification == Some(method) => 0,
                    (DeletionStep::Confirm, DeletionState::Verified) => {
                        tx.ensure_mutation_receipt()?;
                        tx.execute_rows(
                            "UPDATE guild_deletion_requests SET state='queued',confirmed_by=?4,confirmed_at_ms=?5,expires_at_ms=NULL,attention=NULL,updated_at_ms=?5
                             WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND state='verified'",
                            params![guild, enrollment.as_str(), id.as_str(), actor, now_ms],
                            1,
                        )?
                    }
                    (DeletionStep::Retry, DeletionState::Attention) => {
                        tx.ensure_mutation_receipt()?;
                        tx.execute_rows(
                            "UPDATE guild_deletion_requests SET state='queued',attention=NULL,attempts=0,updated_at_ms=?4
                             WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND state='attention'",
                            params![guild, enrollment.as_str(), id.as_str(), now_ms],
                            1,
                        )?
                    }
                    (
                        DeletionStep::Confirm | DeletionStep::Retry,
                        DeletionState::Queued | DeletionState::Complete,
                    ) => 0,
                    (DeletionStep::Cancel, DeletionState::Verifying | DeletionState::Verified) => {
                        tx.ensure_mutation_receipt()?;
                        tx.execute_rows(
                            "DELETE FROM guild_deletion_requests WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND state IN ('verifying','verified')",
                            params![guild, enrollment.as_str(), id.as_str()],
                            1,
                        )?;
                        tx.commit()?;
                        return Ok(None);
                    }
                    _ => {
                        tx.finish_read()?;
                        return Err(DeletionError::State.into());
                    }
                };
                if changed == 0 {
                    tx.finish_read()?;
                    return Ok(Some(request));
                }
                let updated = load_request(&tx, &scope, &id)?.ok_or(DeletionError::NotFound)?;
                tx.commit()?;
                Ok(Some(updated))
            })
            .await
    }

    pub async fn deletion_request(
        &self,
        scope: GuildDataScope,
        origin: DeletionOrigin,
        id: DeletionRequestId,
        now_ms: i64,
    ) -> Result<Option<DeletionRequest>> {
        self.check_target(&scope.placement)?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let request = visible(load_request(&tx, &scope, &id)?, origin, now_ms);
                tx.finish_read()?;
                Ok(request)
            })
            .await
    }

    /// Requests of one origin, excluding expired rows: every unfinished request
    /// first, newest first, then completed ones, so work that needs a retry is
    /// never pushed out by completed requests.
    pub async fn deletion_requests(
        &self,
        scope: GuildDataScope,
        origin: DeletionOrigin,
        now_ms: i64,
    ) -> Result<Vec<DeletionRequest>> {
        self.check_target(&scope.placement)?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let mut stmt = tx.prepare(&format!(
                    "SELECT {REQUEST_COLUMNS} FROM guild_deletion_requests
                     WHERE guild_id=?1 AND enrollment_id=?2 AND origin=?3
                       AND (expires_at_ms IS NULL OR expires_at_ms>?4)
                     ORDER BY state='complete', created_at_ms DESC, request_id LIMIT ?5"
                ))?;
                let rows = stmt.query_map(
                    params![
                        scope.guild_id(),
                        scope.enrollment.id.as_str(),
                        origin.as_sql(),
                        now_ms,
                        LIST_LIMIT
                    ],
                    read_request,
                )?;
                let requests = rows.collect::<Result<Vec<_>>>()?;
                drop(stmt);
                tx.finish_read()?;
                Ok(requests)
            })
            .await
    }

    /// Confirmed requests waiting for erasure, oldest first.
    pub async fn queued_deletion_requests(
        &self,
        scope: GuildDataScope,
    ) -> Result<Vec<(DeletionRequestId, i64)>> {
        self.check_target(&scope.placement)?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let mut stmt = tx.prepare(
                    "SELECT request_id,subject_id FROM guild_deletion_requests
                     WHERE guild_id=?1 AND enrollment_id=?2 AND state='queued'
                     ORDER BY confirmed_at_ms, request_id LIMIT ?3",
                )?;
                let rows = stmt.query_map(
                    params![scope.guild_id(), scope.enrollment.id.as_str(), LIST_LIMIT],
                    |r| Ok((r.get::<String>(0)?, r.get::<i64>(1)?)),
                )?;
                let mut queued = Vec::new();
                for row in rows {
                    let (id, subject) = row?;
                    queued.push((CaseId::try_from(id)?, subject));
                }
                drop(stmt);
                tx.finish_read()?;
                Ok(queued)
            })
            .await
    }

    /// What an erasure for `subject` would change in this guild store. Reads only.
    pub async fn deletion_preview(
        &self,
        scope: GuildDataScope,
        subject: i64,
    ) -> Result<ErasurePreview> {
        self.check_target(&scope.placement)?;
        anyhow::ensure!(subject > 0, DeletionError::Invalid);
        let expected = self.expected.clone();
        let read_scope = scope.clone();
        let mut preview = self
            .db
            .with_conn(move |conn| {
                let scope = read_scope;
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let count = |sql: &str| -> Result<u64> {
                    let value: i64 = tx.query_row(
                        sql,
                        params![scope.guild_id(), scope.enrollment.id.as_str(), subject],
                        |r| Ok(r.get(0)?),
                    )?;
                    Ok(value.max(0) as u64)
                };
                let preview = ErasurePreview {
                    directory_entries: count("SELECT COUNT(*) FROM guild_member_directory WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3")?,
                    message_snapshots: snapshot_count(&tx, &scope, subject)?.max(0) as u64,
                    audit_records: count("SELECT COUNT(*) FROM guild_member_unresolved_audits WHERE guild_id=?1 AND enrollment_id=?2 AND (user_id=?3 OR executor_id=?3)")?,
                    moderation_in_progress: moderation_in_progress(&tx, &scope, subject)?,
                    ..ErasurePreview::default()
                };
                tx.finish_read()?;
                Ok(preview)
            })
            .await?;
        let mut after = None;
        loop {
            let (page, next) = self
                .scan_subject_cases(scope.clone(), subject, after)
                .await?;
            for case in page {
                if case.about_subject {
                    preview.cases_about += 1;
                } else {
                    preview.cases_mentioning += 1;
                }
                preview.history_entries += case.history_entries;
                preview.evidence_items += case.evidence_items;
            }
            let Some(next) = next else { break };
            after = Some(next);
        }
        Ok(preview)
    }

    /// One page of cases that name `subject`, each read in its own snapshot so a
    /// long case history never holds one interactive transaction open.
    async fn scan_subject_cases(
        &self,
        scope: GuildDataScope,
        subject: i64,
        after: Option<CaseId>,
    ) -> Result<(Vec<ScannedCase>, Option<CaseId>)> {
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let page = candidate_cases(&tx, &scope, subject, after.as_ref(), CASE_BATCH)?;
                let next = (page.len() == CASE_BATCH as usize)
                    .then(|| page.last().map(|(case, _)| case.clone()))
                    .flatten();
                let mut scanned = Vec::new();
                for (case, payload) in &page {
                    let Some(planned) = plan_case(&tx, &scope, case, payload, subject)? else {
                        continue;
                    };
                    let messages = serde_json::to_string(&planned.removed_messages)?;
                    let attachments =
                        live_evidence_count(&tx, &scope, case, planned.about_subject, &messages)?;
                    scanned.push(ScannedCase {
                        about_subject: planned.about_subject,
                        history_entries: planned.history.len() as u64,
                        evidence_items: planned.removed_messages.len() as u64
                            + attachments.max(0) as u64,
                    });
                }
                tx.finish_read()?;
                Ok((scanned, next))
            })
            .await
    }

    /// Count an attempt. Returns the subject and attempt number while the request is queued.
    pub async fn begin_deletion_attempt(
        &self,
        scope: GuildDataScope,
        id: DeletionRequestId,
        now_ms: i64,
    ) -> Result<Option<(i64, i64)>> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let row: Option<(i64, i64)> = tx
                    .query_row(
                        "SELECT subject_id,attempts FROM guild_deletion_requests WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND state='queued'",
                        params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((subject, attempts)) = row else {
                    tx.finish_read()?;
                    return Ok(None);
                };
                tx.ensure_mutation_receipt()?;
                tx.execute_rows(
                    "UPDATE guild_deletion_requests SET attempts=attempts+1,updated_at_ms=?4
                     WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND state='queued'",
                    params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str(), now_ms],
                    1,
                )?;
                tx.commit()?;
                Ok(Some((subject, attempts + 1)))
            })
            .await
    }

    /// Delete up to one batch of the subject's message snapshots. Returns the number removed.
    pub async fn erase_subject_snapshots(
        &self,
        scope: GuildDataScope,
        id: DeletionRequestId,
        subject: i64,
        now_ms: i64,
    ) -> Result<u64> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                verify_scope(&tx, &expected, &scope, true)?;
                require_queued(&tx, &scope, &id, subject)?;
                let pending = snapshot_count(&tx, &scope, subject)?.min(SNAPSHOT_BATCH);
                if pending == 0 {
                    tx.finish_read()?;
                    return Ok(0);
                }
                tx.ensure_mutation_receipt()?;
                let removed = tx.execute_rows(
                    "DELETE FROM guild_message_snapshots WHERE (guild_id,enrollment_id,channel_id,message_id) IN
                     (SELECT guild_id,enrollment_id,channel_id,message_id FROM guild_message_snapshots
                      WHERE guild_id=?1 AND enrollment_id=?2 AND author_id=?3 LIMIT ?4)",
                    params![scope.guild_id(), scope.enrollment.id.as_str(), subject, SNAPSHOT_BATCH],
                    u64::try_from(pending)?,
                )? as u64;
                tx.execute_rows(
                    "UPDATE guild_snapshot_health SET physical_sample_at_ms=NULL WHERE singleton=1",
                    (),
                    1,
                )?;
                add_counts(
                    &tx,
                    &scope,
                    &id,
                    &ErasureCounts {
                        message_snapshots: removed,
                        ..ErasureCounts::default()
                    },
                    now_ms,
                )?;
                tx.commit()?;
                Ok(removed)
            })
            .await
    }

    /// Remove the subject's member-directory entry, stays and observations, and the
    /// unresolved audit facts about them. Waits while a ban for them is being recorded.
    pub async fn erase_subject_directory(
        &self,
        scope: GuildDataScope,
        id: DeletionRequestId,
        subject: i64,
        now_ms: i64,
    ) -> Result<DirectoryErasure> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                verify_scope(&tx, &expected, &scope, true)?;
                require_queued(&tx, &scope, &id, subject)?;
                let guild = scope.guild_id();
                let enrollment = scope.enrollment.id.clone();
                let count = |sql: &str| -> Result<i64> {
                    tx.query_row(sql, params![guild, enrollment.as_str(), subject], |r| Ok(r.get(0)?))
                };
                if moderation_in_progress(&tx, &scope, subject)? {
                    tx.finish_read()?;
                    return Ok(DirectoryErasure::ModerationInProgress);
                }
                let directory = count("SELECT COUNT(*) FROM guild_member_directory WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3")?;
                let audits = count("SELECT COUNT(*) FROM guild_member_unresolved_audits WHERE guild_id=?1 AND enrollment_id=?2 AND (user_id=?3 OR executor_id=?3)")?;
                let other = count(
                    "SELECT (SELECT COUNT(*) FROM guild_member_stays WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3)
                          + (SELECT COUNT(*) FROM guild_member_state_observations WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3)
                          + (SELECT COUNT(*) FROM guild_member_target_checks WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3)
                          + (SELECT COUNT(*) FROM guild_member_pending_rejoin_notes WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3)
                          + (SELECT COUNT(*) FROM guild_member_case_index WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3)",
                )?;
                if directory == 0 && audits == 0 && other == 0 {
                    tx.finish_read()?;
                    return Ok(DirectoryErasure::Done(ErasureCounts::default()));
                }
                tx.ensure_mutation_receipt()?;
                super::member_directory::clear_pending_rejoin_note_tx(&tx, &scope, subject)?;
                for table in [
                    "guild_member_target_checks",
                    "guild_member_state_observations",
                    "guild_member_stays",
                    "guild_member_case_index",
                    "guild_member_directory",
                ] {
                    let rows: i64 = tx.query_row(
                        &format!("SELECT COUNT(*) FROM {table} WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3"),
                        params![guild, enrollment.as_str(), subject],
                        |r| Ok(r.get(0)?),
                    )?;
                    if rows > 0 {
                        tx.execute_rows(
                            &format!("DELETE FROM {table} WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3"),
                            params![guild, enrollment.as_str(), subject],
                            u64::try_from(rows)?,
                        )?;
                    }
                }
                if audits > 0 {
                    let grant = format!("user:{subject}");
                    tx.execute_rows(
                        "INSERT INTO guild_erasure_grants(guild_id,enrollment_id,grant_key) VALUES(?1,?2,?3)",
                        params![guild, enrollment.as_str(), grant.as_str()],
                        1,
                    )?;
                    tx.execute_rows(
                        "DELETE FROM guild_member_unresolved_audits WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3",
                        params![guild, enrollment.as_str(), subject],
                        u64::try_from(audits)?,
                    )?;
                    tx.execute_matching(
                        "UPDATE guild_member_unresolved_audits SET executor_id=NULL WHERE guild_id=?1 AND enrollment_id=?2 AND executor_id=?3",
                        params![guild, enrollment.as_str(), subject],
                    )?;
                    tx.execute_rows(
                        "DELETE FROM guild_erasure_grants WHERE guild_id=?1 AND enrollment_id=?2 AND grant_key=?3",
                        params![guild, enrollment.as_str(), grant.as_str()],
                        1,
                    )?;
                }
                super::member_directory::bump_revision(&tx, &scope)?;
                let counts = ErasureCounts {
                    directory_entries: directory.max(0) as u64,
                    audit_records: audits.max(0) as u64,
                    ..ErasureCounts::default()
                };
                add_counts(&tx, &scope, &id, &counts, now_ms)?;
                tx.commit()?;
                Ok(DirectoryErasure::Done(counts))
            })
            .await
    }

    /// Redact up to one page of cases after `after`. Returns the cursor for the
    /// next page, or `None` when every case has been checked.
    pub async fn redact_subject_cases(
        &self,
        scope: GuildDataScope,
        id: DeletionRequestId,
        subject: i64,
        after: Option<CaseId>,
        now_ms: i64,
    ) -> Result<Option<CaseId>> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        let core = self.core.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                if let Err(error) = Self::confirm_captured_enrollment(&core, &scope) {
                    tx.finish_read()?;
                    return Err(error);
                }
                verify_scope(&tx, &expected, &scope, true)?;
                require_queued(&tx, &scope, &id, subject)?;
                let page = candidate_cases(&tx, &scope, subject, after.as_ref(), CASE_BATCH)?;
                let next = (page.len() == CASE_BATCH as usize)
                    .then(|| page.last().map(|(case, _)| case.clone()))
                    .flatten();
                let mut planned = Vec::new();
                for (case, payload) in &page {
                    if let Some(plan) = plan_case(&tx, &scope, case, payload, subject)? {
                        planned.push((case.clone(), plan));
                    }
                }
                if planned.is_empty() {
                    tx.finish_read()?;
                    return Ok(next);
                }
                tx.ensure_mutation_receipt()?;
                let guild = scope.guild_id();
                let enrollment = scope.enrollment.id.clone();
                let mut counts = ErasureCounts::default();
                for (case, plan) in planned {
                    tx.execute_rows(
                        "INSERT INTO guild_erasure_grants(guild_id,enrollment_id,grant_key) VALUES(?1,?2,?3)",
                        params![guild, enrollment.as_str(), case.as_str()],
                        1,
                    )?;
                    if let Some(payload) = &plan.payload {
                        tx.execute_rows(
                            "UPDATE guild_cases SET payload=?4 WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND deleted=0",
                            params![guild, enrollment.as_str(), case.as_str(), payload.as_str()],
                            1,
                        )?;
                        counts.cases_redacted += 1;
                    }
                    for (entry, payload) in &plan.history {
                        tx.execute_rows(
                            "UPDATE guild_case_history SET payload=?5 WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND entry_id=?4",
                            params![guild, enrollment.as_str(), case.as_str(), entry.as_str(), payload.as_str()],
                            1,
                        )?;
                    }
                    counts.history_entries += plan.history.len() as u64;
                    let messages = serde_json::to_string(&plan.removed_messages)?;
                    counts.evidence_items += plan.removed_messages.len() as u64;
                    let attachments = live_evidence_count(&tx, &scope, &case, plan.about_subject, &messages)?;
                    if attachments > 0 {
                        tx.execute_rows(
                            "UPDATE guild_case_evidence SET cancelled=1,state=CASE state WHEN 0 THEN 0 ELSE 2 END,channel_id=NULL,message_id=NULL,attachment_id=NULL,sha256=NULL
                             WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND cancelled=0
                               AND (?4 OR message_id IN (SELECT value FROM json_each(?5)))",
                            params![guild, enrollment.as_str(), case.as_str(), plan.about_subject, messages.as_str()],
                            u64::try_from(attachments)?,
                        )?;
                        counts.evidence_items += attachments as u64;
                    }
                    if plan.about_subject {
                        tx.execute_rows(
                            "DELETE FROM guild_member_case_index WHERE guild_id=?1 AND enrollment_id=?2 AND case_id=?3 AND user_id=?4",
                            params![guild, enrollment.as_str(), case.as_str(), subject],
                            1,
                        )?;
                    }
                    tx.execute_rows(
                        "DELETE FROM guild_erasure_grants WHERE guild_id=?1 AND enrollment_id=?2 AND grant_key=?3",
                        params![guild, enrollment.as_str(), case.as_str()],
                        1,
                    )?;
                }
                add_counts(&tx, &scope, &id, &counts, now_ms)?;
                tx.commit()?;
                Ok(next)
            })
            .await
    }

    /// What still blocks completion after the erasure steps. New activity after the
    /// steps ran (a later message or member event) is not part of this request.
    pub async fn subject_erasure_remaining(
        &self,
        scope: GuildDataScope,
        subject: i64,
    ) -> Result<ErasureRemaining> {
        self.check_target(&scope.placement)?;
        let expected = self.expected.clone();
        let read_scope = scope.clone();
        let evidence = self
            .db
            .with_conn(move |conn| {
                let scope = read_scope;
                let tx = conn.transaction_primary_snapshot()?;
                verify_scope(&tx, &expected, &scope, true)?;
                let evidence: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM guild_case_evidence WHERE guild_id=?1 AND enrollment_id=?2 AND cancelled=1 AND state!=3)",
                    params![scope.guild_id(), scope.enrollment.id.as_str()],
                    |r| Ok(r.get(0)?),
                )?;
                tx.finish_read()?;
                Ok(evidence)
            })
            .await?;
        let mut after = None;
        loop {
            let (page, next) = self
                .scan_subject_cases(scope.clone(), subject, after)
                .await?;
            if !page.is_empty() {
                return Ok(ErasureRemaining::Cases);
            }
            let Some(next) = next else { break };
            after = Some(next);
        }
        Ok(if evidence {
            ErasureRemaining::Evidence
        } else {
            ErasureRemaining::None
        })
    }

    /// Add counts from work outside this store, such as core moderation records.
    pub async fn add_deletion_counts(
        &self,
        scope: GuildDataScope,
        id: DeletionRequestId,
        subject: i64,
        counts: ErasureCounts,
        now_ms: i64,
    ) -> Result<()> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                verify_scope(&tx, &expected, &scope, true)?;
                require_queued(&tx, &scope, &id, subject)?;
                tx.ensure_mutation_receipt()?;
                add_counts(&tx, &scope, &id, &counts, now_ms)?;
                tx.commit()
            })
            .await
    }

    /// Finish a request: drop the Discord ID and keep counts until the retention period ends.
    pub async fn complete_deletion_request(
        &self,
        scope: GuildDataScope,
        id: DeletionRequestId,
        subject: i64,
        now_ms: i64,
    ) -> Result<()> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                verify_scope(&tx, &expected, &scope, true)?;
                require_queued(&tx, &scope, &id, subject)?;
                tx.ensure_mutation_receipt()?;
                tx.execute_rows(
                    "UPDATE guild_deletion_requests SET state='complete',subject_id=NULL,attention=NULL,
                         completed_at_ms=?4,updated_at_ms=?4,expires_at_ms=?5
                     WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND state='queued'",
                    params![
                        scope.guild_id(),
                        scope.enrollment.id.as_str(),
                        id.as_str(),
                        now_ms,
                        now_ms.saturating_add(COMPLETED_RETENTION_MS)
                    ],
                    1,
                )?;
                tx.commit()
            })
            .await
    }

    /// Stop an attempt that could not finish. `code` names the step, never data.
    pub async fn mark_deletion_attention(
        &self,
        scope: GuildDataScope,
        id: DeletionRequestId,
        code: &'static str,
        now_ms: i64,
    ) -> Result<()> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                verify_scope(&tx, &expected, &scope, true)?;
                tx.ensure_mutation_receipt()?;
                tx.execute_matching(
                    "UPDATE guild_deletion_requests SET state='attention',attention=?4,updated_at_ms=?5
                     WHERE guild_id=?1 AND enrollment_id=?2 AND request_id=?3 AND state='queued'",
                    params![scope.guild_id(), scope.enrollment.id.as_str(), id.as_str(), code, now_ms],
                )?;
                tx.commit()
            })
            .await
    }

    /// Remove expired requests. Returns how many were removed.
    pub async fn prune_deletion_requests(&self, scope: GuildDataScope, now_ms: i64) -> Result<u64> {
        self.check_target(&scope.placement)?;
        self.refuse_fenced_guild_write(scope.guild_id()).await?;
        let expected = self.expected.clone();
        self.db
            .with_conn(move |conn| {
                let expired = "SELECT EXISTS(SELECT 1 FROM guild_deletion_requests WHERE guild_id=?1 AND enrollment_id=?2 AND expires_at_ms<=?3)";
                // Most sweeps find nothing; check on a snapshot before taking the writer lock.
                let snapshot = conn.transaction_primary_snapshot()?;
                verify_scope(&snapshot, &expected, &scope, true)?;
                let any: bool = snapshot.query_row(
                    expired,
                    params![scope.guild_id(), scope.enrollment.id.as_str(), now_ms],
                    |r| Ok(r.get(0)?),
                )?;
                snapshot.finish_read()?;
                if !any {
                    return Ok(0);
                }
                let mut tx = conn.transaction_primary_write()?;
                verify_scope(&tx, &expected, &scope, true)?;
                tx.ensure_mutation_receipt()?;
                let removed = prune_expired_tx(&tx, &scope, now_ms)?;
                tx.commit()?;
                Ok(removed)
            })
            .await
    }
}

fn prune_expired_tx(tx: &impl SqlExecutor, scope: &GuildDataScope, now_ms: i64) -> Result<u64> {
    let expired: i64 = tx.query_row(
        "SELECT COUNT(*) FROM (SELECT 1 FROM guild_deletion_requests WHERE guild_id=?1 AND enrollment_id=?2 AND expires_at_ms<=?3 LIMIT ?4)",
        params![scope.guild_id(), scope.enrollment.id.as_str(), now_ms, PRUNE_BATCH],
        |r| Ok(r.get(0)?),
    )?;
    if expired == 0 {
        return Ok(0);
    }
    let removed = tx.execute_rows(
        "DELETE FROM guild_deletion_requests WHERE (guild_id,enrollment_id,request_id) IN
         (SELECT guild_id,enrollment_id,request_id FROM guild_deletion_requests
          WHERE guild_id=?1 AND enrollment_id=?2 AND expires_at_ms<=?3 LIMIT ?4)",
        params![
            scope.guild_id(),
            scope.enrollment.id.as_str(),
            now_ms,
            PRUNE_BATCH
        ],
        u64::try_from(expired)?,
    )?;
    Ok(removed as u64)
}
