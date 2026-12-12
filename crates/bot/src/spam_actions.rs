//! Dedicated spam delete-and-ban path. Never uses the generic automod executor.
use crate::db::guild_data::{CaseAction, CaseEvidence, CaseOutcome, TextEvidence};
use crate::state::BotState;
use parking_lot::Mutex;
use serenity::client::Context;
use serenity::model::id::{ChannelId, GuildId, MessageId, UserId};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

const KEEP: Duration = Duration::from_secs(90);

fn release_gateway_ban_suppression(outcome: &CaseOutcome) -> bool {
    matches!(outcome, CaseOutcome::Failed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReportDisposition {
    /// The match produced an operator-visible outcome or was deliberately
    /// cancelled by a current policy/lifecycle gate.
    Consumed,
    /// No outcome was produced because transient state or a stale test proof
    /// prevented delivery. Text detection may release its exact reservation.
    Retryable,
}

#[derive(Clone)]
pub enum MatchPolicy {
    Image(jmodguard::image_spam::Policy),
    ImageMetadata {
        policy: jmodguard::image_spam::Policy,
        serials: [u64; 2],
    },
    Text(jmodguard::text_spam::Policy),
}

#[derive(Default)]
struct OwnDeletes {
    image: Vec<crate::image_spam::OwnDelete>,
    text: Vec<crate::text_spam::OwnDelete>,
}

enum OwnDelete {
    Image(crate::image_spam::OwnDelete),
    Text(crate::text_spam::OwnDelete),
}

impl OwnDeletes {
    fn finish(&mut self, delete: OwnDelete, succeeded: bool) {
        match delete {
            OwnDelete::Image(mut delete) => {
                delete.finish(succeeded);
                self.image.push(delete);
            }
            OwnDelete::Text(mut delete) => {
                delete.finish(succeeded);
                self.text.push(delete);
            }
        }
    }
}

impl MatchPolicy {
    fn parse(kind: Kind, rule: &crate::types::RuleDef) -> Option<Self> {
        match kind {
            Kind::Image => jmodguard::image_spam::Policy::parse(rule)
                .ok()
                .map(Self::Image),
            Kind::Text => jmodguard::text_spam::Policy::parse(rule)
                .ok()
                .map(Self::Text),
        }
    }

    fn enforce(&self) -> bool {
        match self {
            Self::Image(policy) | Self::ImageMetadata { policy, .. } => policy.enforce,
            Self::Text(policy) => policy.enforce,
        }
    }

    fn still_proving(&self, app: &BotState, found: &Match) -> bool {
        self.still_proving_with_deletes(app, found, &OwnDeletes::default())
    }

    fn still_proving_with_deletes(
        &self,
        app: &BotState,
        found: &Match,
        own_deletes: &OwnDeletes,
    ) -> bool {
        match self {
            Self::Image(policy) | Self::ImageMetadata { policy, .. } => {
                let proof = crate::image_spam::MatchProof {
                    token: found.token,
                    messages: &found.messages,
                    evidence: &found.excerpts,
                    policy,
                    now: app.image_spam.now(),
                };
                if let Self::ImageMetadata { serials, .. } = self {
                    app.image_spam.metadata_still_proving(
                        found.guild,
                        found.author,
                        proof,
                        &own_deletes.image,
                        *serials,
                    )
                } else if own_deletes.image.is_empty() {
                    app.image_spam
                        .match_still_proving(found.guild, found.author, proof)
                } else {
                    app.image_spam.enforcement_still_proving(
                        found.guild,
                        found.author,
                        proof,
                        &own_deletes.image,
                    )
                }
            }
            Self::Text(policy) => app.text_spam.match_still_proving(
                (found.guild, found.author),
                found.token,
                &found.messages,
                policy,
                Instant::now(),
                &own_deletes.text,
            ),
        }
    }
}

pub struct Match {
    pub kind: Kind,
    pub guild: u64,
    pub author: u64,
    pub channel: u64,
    pub policy: MatchPolicy,
    pub token: (u64, u64),
    pub messages: Vec<(u64, u64)>,
    pub excerpts: Vec<TextEvidence>,
    pub proving_hashes: Vec<jmodguard::image_spam::Hash>,
    pub attachments: Vec<ProvingAttachment>,
    pub reason: String,
}

#[derive(Clone)]
pub struct ProvingAttachment {
    pub channel: u64,
    pub message: u64,
    pub file: jmodguard::image_spam::Attachment,
    pub proving_hash: jmodguard::image_spam::Hash,
}

fn fetched_matches_proving(
    fetched: &jmodguard::image_spam::Hash,
    proving: &jmodguard::image_spam::Hash,
) -> bool {
    fetched == proving
}

/// A reservation suppresses overlapping dispatch; only success completes it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum EffectProgress {
    #[default]
    Ready,
    InFlight,
    Completed,
}

impl EffectProgress {
    fn claim(&mut self) -> bool {
        if *self != Self::Ready {
            return false;
        }
        *self = Self::InFlight;
        true
    }

    fn finish(&mut self, success: bool) {
        // A late failure must not erase an already observed success.
        if success {
            *self = Self::Completed;
        } else if *self != Self::Completed {
            *self = Self::Ready;
        }
    }
}

struct Applied {
    until: Instant,
    ban: EffectProgress,
    deletes: BTreeMap<(u64, u64), EffectProgress>,
}

impl Applied {
    fn new(now: Instant) -> Self {
        Self {
            until: now + KEEP,
            ban: EffectProgress::Ready,
            deletes: BTreeMap::new(),
        }
    }
}

#[derive(Default)]
pub struct Gate {
    #[cfg(test)]
    capture_probe: Mutex<Option<CaptureProbe>>,
    inner: Mutex<HashMap<(u64, u64), Applied>>,
}

impl Gate {
    pub(crate) fn prune_now(&self) {
        self.prune(Instant::now());
        let mut inner = self.inner.lock();
        if inner.capacity() > inner.len().saturating_mul(4).max(64) {
            inner.shrink_to_fit();
        }
    }

    fn prune(&self, now: Instant) {
        self.inner.lock().retain(|_, applied| applied.until > now);
    }

    fn claim_delete(
        &self,
        guild: u64,
        author: u64,
        channel: u64,
        message: u64,
        now: Instant,
    ) -> bool {
        self.prune(now);
        let mut inner = self.inner.lock();
        let applied = inner
            .entry((guild, author))
            .or_insert_with(|| Applied::new(now));
        applied.until = now + KEEP;
        let key = (channel, message);
        applied.deletes.entry(key).or_default().claim()
    }

    fn finish_delete(
        &self,
        guild: u64,
        author: u64,
        channel: u64,
        message: u64,
        now: Instant,
        success: bool,
    ) {
        let mut inner = self.inner.lock();
        let Some(applied) = inner.get_mut(&(guild, author)) else {
            return;
        };
        let key = (channel, message);
        if let Some(progress) = applied.deletes.get_mut(&key) {
            progress.finish(success);
            if *progress == EffectProgress::Ready {
                applied.deletes.remove(&key);
            }
        } else if success {
            applied.deletes.insert(key, EffectProgress::Completed);
        }
        applied.until = now + KEEP;
    }

    fn claim_ban(&self, guild: u64, author: u64, now: Instant) -> bool {
        self.prune(now);
        let mut inner = self.inner.lock();
        let applied = inner
            .entry((guild, author))
            .or_insert_with(|| Applied::new(now));
        applied.until = now + KEEP;
        applied.ban.claim()
    }

    fn finish_ban(&self, guild: u64, author: u64, now: Instant, success: bool) {
        let mut inner = self.inner.lock();
        let Some(applied) = inner.get_mut(&(guild, author)) else {
            return;
        };
        applied.ban.finish(success);
        applied.until = now + KEEP;
    }
}

pub(crate) async fn report(app: &Arc<BotState>, ctx: &Context, found: Match) -> ReportDisposition {
    let (rule, name) = match found.kind {
        Kind::Image => ("attachment_flood", "Exact image spam"),
        Kind::Text => ("repeat_text", "Repeated text"),
    };
    if !found.policy.enforce() {
        if !found.policy.still_proving(app, &found) {
            return ReportDisposition::Retryable;
        }
        let vars = BTreeMap::from([
            ("rule".into(), format!("{name} test")),
            ("mention".into(), format!("<@{}>", found.author)),
            ("user_id".into(), found.author.to_string()),
            ("source_channel_id".into(), found.channel.to_string()),
            ("channel".into(), format!("<#{}>", found.channel)),
            ("action".into(), "log only; no punishment".into()),
            ("reason".into(), found.reason.clone()),
            ("content".into(), automod_evidence(&found)),
        ]);
        crate::logging::emit(app, ctx, GuildId::new(found.guild), "automod", vars).await;
        return ReportDisposition::Consumed;
    }
    enforce(
        app,
        std::sync::Arc::clone(&ctx.http),
        ctx.cache.as_ref(),
        found,
        rule,
        name,
    )
    .await
}

#[tracing::instrument(
    name = "bot.spam.enforce",
    skip_all,
    fields(
        guild_id = found.guild,
        target_user_id = found.author,
        rule = %rule,
        kind = ?found.kind,
    )
)]
pub(crate) async fn enforce(
    app: &Arc<BotState>,
    http: Arc<serenity::http::Http>,
    cache: &serenity::cache::Cache,
    found: Match,
    rule: &str,
    name: &str,
) -> ReportDisposition {
    if app.poll_config_version().await.is_err() {
        return ReportDisposition::Retryable;
    }
    let Ok(cfg) = app.configs.get(&app.db, found.guild).await else {
        return ReportDisposition::Retryable;
    };
    let Some(rule_def) = cfg.rules.get(rule) else {
        return ReportDisposition::Consumed;
    };
    let policy = match found.kind {
        Kind::Image => {
            crate::image_spam::policy_for_config(&cfg, rule_def).map(|policy| match &found.policy {
                MatchPolicy::ImageMetadata { serials, .. } => MatchPolicy::ImageMetadata {
                    policy,
                    serials: *serials,
                },
                _ => MatchPolicy::Image(policy),
            })
        }
        Kind::Text => MatchPolicy::parse(found.kind, rule_def),
    };
    let Some(policy) = policy else {
        return ReportDisposition::Consumed;
    };
    if !policy.enforce() || !rule_def.enabled {
        return ReportDisposition::Consumed;
    }
    if crate::db::guild_stores::guild_is_write_fenced(&app.db, found.guild as i64)
        .await
        .unwrap_or(true)
    {
        return ReportDisposition::Retryable;
    }
    let enrollment = crate::cases::capture(app, found.guild).await;
    let Some(enrollment) = enrollment.clone() else {
        return ReportDisposition::Consumed;
    };
    if app.tenant.live(enrollment.clone()).await.is_err() {
        return ReportDisposition::Consumed;
    }
    let token = (cfg.version, cfg.durable_version);
    if token != found.token {
        return ReportDisposition::Consumed;
    }
    if !policy.still_proving(app, &found) {
        emit_automod_skip(
            app,
            http.as_ref(),
            &found,
            name,
            "enforce skipped; matched observations were invalidated",
            "one or more proving messages were edited, deleted, or expired",
        )
        .await;
        return ReportDisposition::Consumed;
    }
    punish_proven_match(
        app,
        http,
        cache,
        found,
        SpamRuleContext {
            id: rule,
            name,
            def: rule_def,
        },
        enrollment,
    )
    .await
}

async fn emit_automod_skip(
    app: &Arc<BotState>,
    http: &serenity::http::Http,
    found: &Match,
    name: &str,
    action: &str,
    content: &str,
) {
    let vars = BTreeMap::from([
        ("rule".into(), name.into()),
        ("mention".into(), format!("<@{}>", found.author)),
        ("user_id".into(), found.author.to_string()),
        ("source_channel_id".into(), found.channel.to_string()),
        ("channel".into(), format!("<#{}>", found.channel)),
        ("action".into(), action.into()),
        ("reason".into(), found.reason.clone()),
        ("content".into(), content.into()),
    ]);
    crate::logging::emit_to(app, http, GuildId::new(found.guild), "automod", vars).await;
}

fn spawn_reconciled_settlement(
    app: &Arc<BotState>,
    http: &Arc<serenity::http::Http>,
    guild: u64,
    channel: u64,
    message: u64,
    settlement: crate::automod_delete_marks::AutomodSettlement,
) {
    crate::logging::spawn_reconciled_automod_delete(
        Arc::clone(app),
        Arc::clone(http),
        crate::logging::OwnedAutomodDeleteContext {
            guild_id: guild,
            channel,
            message,
            rule_id: settlement.rule_id,
            rule_name: settlement.rule_name,
            reason: settlement.reason,
        },
        settlement.retained,
        settlement.fallback_to_bulk,
    );
}

async fn settle_unconfirmed_delete_mark(
    app: &Arc<BotState>,
    http: &Arc<serenity::http::Http>,
    guild: u64,
    channel: u64,
    message: u64,
    delete_attempt: crate::automod_delete_marks::AutomodDeleteAttempt,
) {
    let removal =
        app.automod_delete_marks
            .remove_unconfirmed(guild, channel, message, delete_attempt);
    if let Some(settlement) = removal.released_settlement.clone() {
        spawn_reconciled_settlement(app, http, guild, channel, message, settlement);
    }
    if removal.action == crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete {
        crate::logging::replay_unconfirmed_plain_delete(
            app,
            http.as_ref(),
            GuildId::new(guild),
            ChannelId::new(channel),
            MessageId::new(message),
            &removal,
        )
        .await;
    }
}

// Member lookup, earlier deletes, and ban preparation can all outlive the
// admitted configuration or match window.
async fn proven_match_is_current(
    app: &BotState,
    found: &Match,
    rule: &str,
    rule_def: &jmodguard::types::RuleDef,
    own_deletes: &OwnDeletes,
) -> bool {
    crate::automod::recheck_live_rule(app, found.guild, rule, rule_def, |cfg| {
        (found.kind != Kind::Image || (cfg.version, cfg.durable_version) == found.token)
            && found
                .policy
                .still_proving_with_deletes(app, found, own_deletes)
    })
    .await
}

struct SpamRuleContext<'a> {
    id: &'a str,
    name: &'a str,
    def: &'a jmodguard::types::RuleDef,
}

async fn punish_proven_match(
    app: &Arc<BotState>,
    http: Arc<serenity::http::Http>,
    cache: &serenity::cache::Cache,
    found: Match,
    rule_ctx: SpamRuleContext<'_>,
    enrollment: crate::db::GuildEnrollment,
) -> ReportDisposition {
    let SpamRuleContext {
        id: rule,
        name,
        def: rule_def,
    } = rule_ctx;
    let member = tokio::time::timeout(
        Duration::from_secs(10),
        http.as_ref()
            .get_member(GuildId::new(found.guild), UserId::new(found.author)),
    )
    .await
    .ok()
    .and_then(Result::ok);
    if member.is_none() {
        emit_automod_skip(
            app,
            http.as_ref(),
            &found,
            name,
            "enforce skipped; membership could not be confirmed",
            "member lookup failed or timed out",
        )
        .await;
        return ReportDisposition::Consumed;
    }
    if !found.policy.clone().still_proving(app, &found) {
        emit_automod_skip(
            app,
            http.as_ref(),
            &found,
            name,
            "enforce skipped; matched observations were invalidated",
            "one or more proving messages were edited, deleted, or expired",
        )
        .await;
        return ReportDisposition::Consumed;
    }
    if crate::db::guild_stores::guild_is_write_fenced(&app.db, found.guild as i64)
        .await
        .unwrap_or(true)
    {
        return ReportDisposition::Retryable;
    }
    let roles: Vec<u64> = member
        .as_ref()
        .map(|m| m.roles.iter().map(|r| r.get()).collect())
        .unwrap_or_default();
    let status = crate::commands::cached_moderator_status(
        app,
        cache,
        GuildId::new(found.guild),
        found.author,
        &roles,
    );
    let is_moderator = status == crate::commands::ModeratorStatus::Moderator;
    let withhold_ban = jmodguard::custom_rules::withhold_member_penalty(
        rule_def.skip_moderators,
        status == crate::commands::ModeratorStatus::Unknown,
    );
    if scope_blocks_enforcement(
        rule_def,
        found.author,
        found.messages.iter().map(|(channel, _)| *channel),
        &roles,
        is_moderator,
    ) {
        let vars = BTreeMap::from([
            ("rule".into(), name.into()),
            ("mention".into(), format!("<@{}>", found.author)),
            ("user_id".into(), found.author.to_string()),
            ("source_channel_id".into(), found.channel.to_string()),
            ("channel".into(), format!("<#{}>", found.channel)),
            (
                "action".into(),
                "enforce skipped; exemption recheck failed".into(),
            ),
            ("reason".into(), found.reason),
            (
                "content".into(),
                "matched channel/user/role is whitelisted".into(),
            ),
        ]);
        crate::logging::emit_to(
            app,
            http.as_ref(),
            GuildId::new(found.guild),
            "automod",
            vars,
        )
        .await;
        return ReportDisposition::Consumed;
    }
    let cleanup = crate::logging::begin_cleanup(
        app,
        found.guild,
        found.author,
        crate::logging::CleanupRule {
            id: rule,
            name,
            reason: &found.reason,
            action: "ban",
            join_only: false,
            sample: found
                .excerpts
                .iter()
                .find(|item| !item.text.is_empty())
                .map(|item| {
                    (
                        item.channel_id as u64,
                        item.message_id as u64,
                        item.text.as_str(),
                    )
                }),
            hash: found.proving_hashes.first(),
        },
    )
    .await;
    let now = Instant::now();
    let mut deleted_count = 0;
    let mut delete_notes = Vec::new();
    let mut own_deletes = OwnDeletes::default();
    let mut proof_stale = false;
    // Image hashes are configured separately from the rule; text has no extra inputs.
    let known_bad_hashes = match &found.policy {
        MatchPolicy::Image(policy) | MatchPolicy::ImageMetadata { policy, .. } => {
            Some(&policy.known_bad_hashes)
        }
        MatchPolicy::Text(_) => None,
    };
    let sweep_rule_is_current = || {
        crate::automod::recheck_live_rule(app, found.guild, rule, rule_def, |cfg| {
            known_bad_hashes.is_none_or(|hashes| hashes == &cfg.known_bad_hashes)
        })
    };
    for (channel, message) in &found.messages {
        if proof_stale || !app.activation.may_record() {
            break;
        }
        if !proven_match_is_current(app, &found, rule, rule_def, &own_deletes).await {
            proof_stale = true;
            break;
        }
        if !app
            .spam_gate
            .claim_delete(found.guild, found.author, *channel, *message, now)
        {
            delete_notes.push(format!("{channel}/{message} already handled this window"));
            continue;
        }
        // Register before awaiting HTTP: Gateway may deliver the echo before
        // REST completes. Only a successful response makes this proof usable.
        let own_delete = match found.kind {
            Kind::Image => app
                .image_spam
                .begin_delete(found.guild, found.author, found.token, *channel, *message)
                .map(OwnDelete::Image),
            Kind::Text => app
                .text_spam
                .begin_delete(found.guild, found.author, found.token, *channel, *message)
                .map(OwnDelete::Text),
        };
        let Some(own_delete) = own_delete else {
            app.spam_gate
                .finish_delete(found.guild, found.author, *channel, *message, now, false);
            proof_stale = true;
            break;
        };
        let prepared = app.automod_delete_marks.prepare_delete(
            found.guild,
            *channel,
            *message,
            rule,
            name,
            &found.reason,
        );
        let delete_attempt = prepared.attempt;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            crate::discord::race_discord_call(
                &app.activation,
                http.as_ref().delete_message(
                    ChannelId::new(*channel),
                    MessageId::new(*message),
                    Some("spam match"),
                ),
            ),
        )
        .await;
        // An already-gone 404 is idempotent for reporting, but does not
        // prove this enforcement performed the deletion.
        own_deletes.finish(
            own_delete,
            matches!(&result, Ok(crate::discord::DiscordCall::Finished(Ok(())))),
        );
        let outcome = match result {
            Ok(crate::discord::DiscordCall::Finished(Ok(()))) => {
                deleted_count += 1;
                app.recent_messages.forget(found.guild, *channel, *message);
                let grouped = match &cleanup {
                    Some(cleanup) => {
                        cleanup
                            .deleted(app, *channel, *message, prepared, false)
                            .await
                    }
                    None => false,
                };
                if !grouped {
                    crate::logging::spawn_prepared_automod_delete(
                        std::sync::Arc::clone(app),
                        Arc::clone(&http),
                        prepared,
                        crate::logging::OwnedAutomodDeleteContext {
                            guild_id: found.guild,
                            channel: *channel,
                            message: *message,
                            rule_id: rule.to_owned(),
                            rule_name: name.to_owned(),
                            reason: found.reason.clone(),
                        },
                    )
                    .await;
                }
                CaseOutcome::Succeeded
            }
            Ok(crate::discord::DiscordCall::Finished(Err(error))) => {
                let unknown_message = crate::discord::http_error_response(&error)
                    .is_some_and(|(_, code)| code == 10008);
                if unknown_message {
                    // REST confirmed the post is gone even if Gateway never echoes it.
                    match found.kind {
                        Kind::Image => app.image_spam.invalidate(found.guild, *channel, *message),
                        Kind::Text => app.text_spam.invalidate(found.guild, *channel, *message),
                    }
                    proof_stale = true;
                }
                if let Some(cleanup) = &cleanup {
                    if unknown_message {
                        cleanup
                            .deleted(app, *channel, *message, prepared, true)
                            .await;
                    } else {
                        cleanup.failed(
                            *channel,
                            *message,
                            crate::logging::cleanup_delete_failure(&error),
                        );
                    }
                }
                settle_unconfirmed_delete_mark(
                    app,
                    &http,
                    found.guild,
                    *channel,
                    *message,
                    delete_attempt,
                )
                .await;
                delete_outcome(&error)
            }
            Ok(crate::discord::DiscordCall::Cancelled) | Err(_) => {
                if let Some(cleanup) = &cleanup {
                    if cleanup
                        .deleted(app, *channel, *message, prepared, true)
                        .await
                    {
                        delete_notes
                            .push(format!("{channel}/{message} delete observed during purge"));
                    } else {
                        cleanup.failed(*channel, *message, "delete outcome unknown");
                    }
                }
                if let Some(settlement) =
                    app.automod_delete_marks.take_uncertain_gateway_settlement(
                        found.guild,
                        *channel,
                        *message,
                        delete_attempt,
                    )
                {
                    spawn_reconciled_settlement(
                        app,
                        &http,
                        found.guild,
                        *channel,
                        *message,
                        settlement,
                    );
                } else {
                    settle_unconfirmed_delete_mark(
                        app,
                        &http,
                        found.guild,
                        *channel,
                        *message,
                        delete_attempt,
                    )
                    .await;
                }
                CaseOutcome::Uncertain
            }
        };
        app.spam_gate.finish_delete(
            found.guild,
            found.author,
            *channel,
            *message,
            now,
            matches!(outcome, CaseOutcome::Succeeded),
        );
        delete_notes.push(format!("{channel}/{message} {outcome:?}"));
        if !app.activation.may_record() {
            break;
        }
        crate::cases::record(
            app,
            Some(enrollment.clone()),
            crate::cases::CaseEntry {
                action: CaseAction::Delete,
                outcome,
                subject: found.author,
                actor: None,
                reason: Some(found.reason.clone()),
                evidence: message_evidence(&found.excerpts, *channel, *message, found.author),
            },
            crate::cases::application_source(),
        )
        .await;
    }
    let mut ban_outcome = None;
    if withhold_ban {
        tracing::warn!(
            guild_id = found.guild,
            user_id = found.author,
            rule,
            "{}",
            jmodguard::custom_rules::UNKNOWN_MODERATOR_WARNING
        );
    } else if !proof_stale
        && let Some(ban_action) = rule_def
            .actions
            .iter()
            .find(|action| action.action == "ban")
        && app.spam_gate.claim_ban(found.guild, found.author, now)
    {
        let decision = crate::member_directory::observe_ban_handoff(
            app,
            http.as_ref(),
            found.guild,
            found.author,
            crate::member_directory::MarkerSave::Missing,
        )
        .await;
        match decision {
            crate::member_directory::BanContinuation::Stop => {}
            crate::member_directory::BanContinuation::AlreadyFinished { reason } => {
                crate::cases::settle_present_application_ban(
                    app,
                    Some(enrollment.clone()),
                    found.author,
                    reason.as_deref(),
                )
                .await;
            }
            crate::member_directory::BanContinuation::RecordOnly { reason } => {
                if continue_present_spam_ban(
                    app,
                    enrollment.clone(),
                    found.author,
                    rule,
                    &found.reason,
                    reason.as_deref(),
                )
                .await
                {
                    ban_outcome = Some(CaseOutcome::Succeeded);
                    if let Some(cleanup) = &cleanup {
                        cleanup.outcome(CaseOutcome::Succeeded, None);
                    }
                }
            }
            crate::member_directory::BanContinuation::BanThenRecord => {
                if app.activation.may_record() {
                    let pending_ban =
                        crate::member_directory::begin_ban_attempt(app, found.guild, found.author)
                            .await;
                    if app.activation.may_record() {
                        let attempted = match crate::db::guild_data::CaseId::try_from(
                            pending_ban.operation_id().to_owned(),
                        ) {
                            Ok(operation_id) => {
                                crate::cases::begin_application_attempt(
                                    app,
                                    Some(enrollment.clone()),
                                    crate::cases::AttemptCaseEntry {
                                        action: CaseAction::Ban,
                                        subject: found.author,
                                        actor: None,
                                        reason: Some(found.reason.clone()),
                                        evidence: evidence(found.excerpts.clone()),
                                        operation_id,
                                    },
                                )
                                .await
                            }
                            Err(_) => None,
                        };
                        let purge_seconds = ban_action.ban_delete_message_seconds();
                        if !proven_match_is_current(app, &found, rule, rule_def, &own_deletes).await
                        {
                            app.spam_gate
                                .finish_ban(found.guild, found.author, now, false);
                            pending_ban.finish(app, CaseOutcome::Failed).await;
                            if let Some(attempt) = attempted {
                                attempt.finish(app, CaseOutcome::Failed).await;
                            }
                            proof_stale = true;
                        } else {
                            let discord_reason = crate::cases::ban_dispatch_reason(
                                &found.reason,
                                attempted.as_ref(),
                            );
                            if let Some(cleanup) = &cleanup {
                                cleanup.begin_purge(
                                    purge_seconds,
                                    chrono::Utc::now().timestamp_millis(),
                                );
                            }
                            let ban_token = pending_ban.token();
                            if let Some(outcome) = dispatch_spam_ban(
                                app,
                                enrollment.clone(),
                                SpamBanDispatch {
                                    found: &found,
                                    rule,
                                    now,
                                    pending_ban,
                                    attempted,
                                    cleanup: cleanup.as_ref(),
                                },
                                crate::discord::automod_ban(
                                    http.as_ref(),
                                    GuildId::new(found.guild),
                                    UserId::new(found.author),
                                    ban_action,
                                    &discord_reason,
                                    ban_token,
                                ),
                            )
                            .await
                            {
                                if outcome == CaseOutcome::Succeeded && purge_seconds > 0 {
                                    let sweep_at_ms = chrono::Utc::now().timestamp_millis();
                                    deleted_count += crate::recent_messages::sweep_after_ban(
                                        app,
                                        http.as_ref(),
                                        &enrollment,
                                        crate::recent_messages::BanSweep {
                                            author: found.author,
                                            seconds: purge_seconds,
                                            sweep_at_ms,
                                        },
                                        cleanup.as_ref(),
                                        sweep_rule_is_current,
                                    )
                                    .await;
                                }
                                ban_outcome = Some(outcome);
                            }
                        }
                    }
                }
            }
        }
    }
    drop(cleanup);
    let action = if proof_stale {
        "remaining actions skipped; match proof or rule is no longer current".into()
    } else if withhold_ban {
        format!(
            "delete matched messages; {}",
            jmodguard::custom_rules::UNKNOWN_MODERATOR_WARNING
        )
    } else {
        match ban_outcome {
            None => "delete remaining; ban already applied this window".into(),
            Some(outcome) => format!("ban {outcome:?}, deleted {deleted_count} messages"),
        }
    };
    let notes = delete_notes.join("; ");
    let content = if found.kind == Kind::Image {
        let evidence = automod_evidence(&found);
        if notes.is_empty() {
            evidence
        } else if evidence.is_empty() {
            notes
        } else {
            format!("{evidence}; {notes}")
        }
    } else {
        notes
    };
    let vars = BTreeMap::from([
        ("rule".into(), name.into()),
        ("mention".into(), format!("<@{}>", found.author)),
        ("user_id".into(), found.author.to_string()),
        ("source_channel_id".into(), found.channel.to_string()),
        ("channel".into(), format!("<#{}>", found.channel)),
        ("action".into(), action),
        ("reason".into(), found.reason),
        ("content".into(), content),
    ]);
    crate::logging::emit_to(
        app,
        http.as_ref(),
        GuildId::new(found.guild),
        "automod",
        vars,
    )
    .await;
    ReportDisposition::Consumed
}

pub(crate) async fn continue_present_spam_ban(
    app: &BotState,
    enrollment: crate::db::GuildEnrollment,
    author: u64,
    rule: &str,
    reason: &str,
    discord_reason: Option<&str>,
) -> bool {
    crate::cases::settle_present_application_ban(
        app,
        Some(enrollment.clone()),
        author,
        discord_reason,
    )
    .await;
    app.activation.may_record()
        && crate::db::record_enrolled_ban_if_absent(
            &app.db,
            Some(enrollment),
            crate::db::EnrolledBanInput {
                user_id: author as i64,
                user_name: None,
                user_display_name: None,
                moderator_id: None,
                moderator_name: None,
                reason: &format!("[automod:{rule}] {reason}"),
                occurred_at: None,
            },
            crate::db::BanRecord::Retry,
            None,
        )
        .await
        .ok()
        .flatten()
        .is_some()
}

fn delete_outcome(error: &serenity::Error) -> CaseOutcome {
    if let serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) = error
        && response.status_code.as_u16() == 404
    {
        return CaseOutcome::Succeeded;
    }
    crate::cases::classify_discord(Some(error))
}

fn proving_hashes(found: &Match) -> Vec<jmodguard::image_spam::Hash> {
    let mut hashes = found.proving_hashes.clone();
    hashes.sort_unstable();
    hashes.dedup();
    hashes
}

fn automod_evidence(found: &Match) -> String {
    match found.kind {
        Kind::Text => found
            .messages
            .iter()
            .map(|(channel, message)| format!("channel {channel}, message {message}"))
            .collect::<Vec<_>>()
            .join("; "),
        Kind::Image => {
            crate::image_spam::image_notice_evidence(&found.messages, &proving_hashes(found))
        }
    }
}

fn message_evidence(
    excerpts: &[TextEvidence],
    channel: u64,
    message: u64,
    author: u64,
) -> CaseEvidence {
    if let Some(item) = excerpts
        .iter()
        .find(|item| item.channel_id == channel as i64 && item.message_id == message as i64)
    {
        return CaseEvidence::Text(vec![item.clone()]);
    }
    crate::cases::text_excerpt(channel, message, author, "")
}

fn evidence(excerpts: Vec<TextEvidence>) -> CaseEvidence {
    let excerpts: Vec<_> = excerpts
        .into_iter()
        .filter(|item| {
            item.channel_id > 0
                && item.message_id > 0
                && item.author_id > 0
                && item.occurred_at_ms > 0
                && !item.text.is_empty()
        })
        .collect();
    if excerpts.is_empty() {
        CaseEvidence::Unavailable
    } else {
        CaseEvidence::Text(excerpts)
    }
}

struct RemoveCapture(std::path::PathBuf);
impl Drop for RemoveCapture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
struct CaptureProbe {
    phases: tokio::sync::mpsc::UnboundedSender<&'static str>,
    release: tokio::sync::oneshot::Receiver<()>,
}

struct SpamBanDispatch<'a> {
    found: &'a Match,
    rule: &'a str,
    now: Instant,
    pending_ban: crate::member_directory::PendingBan,
    attempted: Option<crate::cases::ApplicationAttempt>,
    cleanup: Option<&'a crate::logging::Cleanup<'a>>,
}

/// Discord ban, then the case and the core mirror. Capture is last so a slow
/// download cannot delay or drop the mirror.
#[tracing::instrument(
    name = "bot.spam.dispatch_ban",
    skip_all,
    fields(
        guild_id = dispatch.found.guild,
        target_user_id = dispatch.found.author,
        rule = %dispatch.rule,
    )
)]
async fn dispatch_spam_ban<B>(
    app: &Arc<BotState>,
    enrollment: crate::db::GuildEnrollment,
    dispatch: SpamBanDispatch<'_>,
    ban: B,
) -> Option<CaseOutcome>
where
    B: std::future::Future<Output = Result<(), Box<serenity::Error>>>,
{
    let SpamBanDispatch {
        found,
        rule,
        now,
        pending_ban,
        attempted,
        cleanup,
    } = dispatch;
    let operation_id = pending_ban.operation_id().to_owned();
    let suppression = app.suppress_next_gateway_case(
        crate::state::GatewayCaseAction::Ban,
        found.guild,
        found.author,
        Some(&operation_id),
    );
    let discord = tokio::time::timeout(
        Duration::from_secs(10),
        crate::discord::race_discord_call(&app.activation, ban),
    )
    .await;
    if matches!(discord, Ok(crate::discord::DiscordCall::Cancelled)) {
        app.spam_gate
            .finish_ban(found.guild, found.author, now, false);
        if let Some(cleanup) = cleanup {
            cleanup.outcome(CaseOutcome::Uncertain, None);
        }
        pending_ban.finish(app, CaseOutcome::Uncertain).await;
        return None;
    }
    let outcome = match discord {
        Ok(crate::discord::DiscordCall::Finished(Ok(()))) => CaseOutcome::Succeeded,
        Ok(crate::discord::DiscordCall::Finished(Err(error))) => {
            crate::cases::classify_discord(Some(&error))
        }
        Ok(crate::discord::DiscordCall::Cancelled) | Err(_) => CaseOutcome::Uncertain,
    };
    if let Some(cleanup) = cleanup {
        cleanup.outcome(outcome.clone(), None);
    }
    app.spam_gate.finish_ban(
        found.guild,
        found.author,
        now,
        matches!(outcome, CaseOutcome::Succeeded),
    );
    if release_gateway_ban_suppression(&outcome) {
        app.release_gateway_case_suppression(suppression);
    }
    if !app.activation.may_record() {
        return None;
    }
    let case_id = if let Some(attempt) = attempted {
        attempt.finish(app, outcome.clone()).await
    } else {
        None
    };
    if let Some(cleanup) = cleanup {
        cleanup.case(&outcome, case_id.clone());
    }
    pending_ban.finish(app, outcome.clone()).await;
    if matches!(outcome, CaseOutcome::Succeeded) {
        let _ = crate::db::record_enrolled_ban_if_absent(
            &app.db,
            Some(enrollment.clone()),
            crate::db::EnrolledBanInput {
                user_id: found.author as i64,
                user_name: None,
                user_display_name: None,
                moderator_id: None,
                moderator_name: None,
                reason: &format!("[automod:{rule}] {}", found.reason),
                occurred_at: None,
            },
            crate::db::BanRecord::Fresh,
            Some(&operation_id),
        )
        .await;
    }
    if app.activation.may_record()
        && found.kind == Kind::Image
        && let Some(case_id) = case_id
    {
        capture_attachments(app, enrollment, case_id, &found.attachments).await;
    }
    Some(outcome)
}

async fn capture_attachments(
    app: &BotState,
    enrollment: crate::db::GuildEnrollment,
    case_id: crate::db::guild_data::CaseId,
    attachments: &[ProvingAttachment],
) {
    #[cfg(test)]
    let probe = app.spam_gate.capture_probe.lock().take();
    #[cfg(test)]
    if let Some(probe) = probe {
        probe.phases.send("capture-start").unwrap();
        let _ = probe.release.await;
    }
    if !app.tenant.evidence_enabled() {
        return;
    }
    let hasher = app.image_spam.hasher();
    let budget = app.image_spam.download_timeout();
    let started = Instant::now();
    let limits = crate::tenant::evidence_limits();
    let sizes: Vec<u64> = attachments.iter().map(|item| item.file.size).collect();
    let plan = crate::tenant::plan_case_evidence_captures(&sizes, limits);
    if plan.skipped_invalid > 0 || plan.skipped_item_limit > 0 || plan.skipped_byte_limit > 0 {
        tracing::warn!(
            guild_id = enrollment.guild_id,
            case_id = case_id.as_str(),
            proving_total = attachments.len(),
            capturing = plan.admitted.len(),
            skipped_invalid = plan.skipped_invalid,
            skipped_item_limit = plan.skipped_item_limit,
            skipped_byte_limit = plan.skipped_byte_limit,
            max_items_per_case = limits.max_items_per_case,
            max_file_bytes = limits.max_file_bytes,
            max_case_bytes = limits.max_case_bytes,
            "proving attachment capture plan excludes files that cannot be admitted to case evidence"
        );
    }
    let admitted_total = plan.admitted.len();
    let mut captured = 0usize;
    for index in plan.admitted {
        let item = &attachments[index];
        let remaining = budget.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            tracing::warn!(
                guild_id = enrollment.guild_id,
                case_id = case_id.as_str(),
                proving_total = attachments.len(),
                admitted = admitted_total,
                captured_before_timeout = captured,
                "attachment capture budget exhausted"
            );
            break;
        }
        let origin = crate::db::guild_data::EvidenceOrigin {
            channel_id: item.channel as i64,
            message_id: item.message as i64,
            attachment_id: item.file.id as i64,
        };
        let path = std::env::temp_dir().join(format!(
            "jmodguard-attach-{:032x}.part",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        match hasher.fetch_file(&item.file, remaining, &path).await {
            Ok(digest) if fetched_matches_proving(&digest, &item.proving_hash) => {}
            Ok(_) => {
                let _ = std::fs::remove_file(&path);
                tracing::warn!(
                    guild_id = enrollment.guild_id,
                    case_id = case_id.as_str(),
                    channel_id = item.channel,
                    message_id = item.message,
                    attachment_id = item.file.id,
                    "attachment re-fetch digest does not match proving hash"
                );
                continue;
            }
            Err(error) => {
                tracing::warn!(guild_id = enrollment.guild_id, "{error:#}");
                continue;
            }
        }
        let _guard = RemoveCapture(path.clone());
        if let Err(error) = app
            .tenant
            .capture_selected_attachment(
                enrollment.clone(),
                case_id.clone(),
                origin,
                item.file.size,
                path,
            )
            .await
        {
            tracing::warn!(
                guild_id = enrollment.guild_id,
                "attachment capture failed: {error:#}"
            );
        } else {
            captured += 1;
        }
    }
}

/// True when any matched channel is outside the rule's current scope.
/// Moderator status is the caller's lookup; a failed lookup is not a moderator.
fn scope_blocks_enforcement(
    rule: &jmodguard::types::RuleDef,
    author: u64,
    channels: impl IntoIterator<Item = u64>,
    roles: &[u64],
    is_moderator: bool,
) -> bool {
    channels.into_iter().any(|channel| {
        !jmodguard::custom_rules::spam_scope_admits(
            rule,
            author,
            channel,
            Some(roles),
            is_moderator,
        )
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) static IMAGE_ENFORCEMENT_TEST_LOCK: tokio::sync::Mutex<()> =
        tokio::sync::Mutex::const_new(());

    #[test]
    fn image_notice_evidence_uses_hash_and_locations_without_a_url() {
        let hash = [1u8; 32];
        let found = Match {
            kind: Kind::Image,
            guild: 1,
            author: 2,
            channel: 10,
            policy: MatchPolicy::Image(jmodguard::image_spam::Policy {
                mode: "exact_image_test".into(),
                window_secs: 60,
                min_channels: 3,
                min_attachments: 2,
                known_bad_hashes: Default::default(),
                enforce: false,
            }),
            token: (0, 0),
            messages: vec![(10, 100), (11, 101)],
            excerpts: vec![],
            proving_hashes: vec![hash],
            attachments: Vec::new(),
            reason: "Verified identical image bytes".into(),
        };
        let evidence = automod_evidence(&found);
        assert!(evidence.contains("channel 10, message 100"));
        assert!(evidence.contains("channel 11, message 101"));
        assert!(evidence.contains("sha256 "));
        let sha = evidence.find("sha256 ").expect("hash marker");
        let first_channel = evidence.find("channel ").expect("location");
        assert!(
            sha < first_channel,
            "proving hashes must precede locations in delivered evidence: {evidence}"
        );
        assert!(evidence.contains(&"01".repeat(32)));
        assert!(!evidence.contains("http"));
        assert!(!evidence.contains("cdn"));
        let mut text = found;
        text.kind = Kind::Text;
        text.policy = MatchPolicy::Text(jmodguard::text_spam::Policy {
            mode: "exact_text".into(),
            window_secs: 60,
            min_channels: 3,
            min_length: 20,
            enforce: false,
        });
        let text_evidence = automod_evidence(&text);
        assert_eq!(
            text_evidence,
            "channel 10, message 100; channel 11, message 101"
        );
        assert!(!text_evidence.contains("sha256"));
    }

    #[test]
    fn re_fetch_digest_must_match_proving_hash() {
        let proving = [1u8; 32];
        let other = [2u8; 32];
        assert!(fetched_matches_proving(&proving, &proving));
        assert!(!fetched_matches_proving(&other, &proving));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_delete_and_ban_claims_can_be_retried() {
        let gate = Gate::default();
        let now = tokio::time::Instant::now().into_std();
        assert!(gate.claim_delete(1, 2, 10, 100, now));
        assert!(!gate.claim_delete(1, 2, 10, 100, now));
        gate.finish_delete(1, 2, 10, 100, now, false);
        assert!(gate.claim_delete(1, 2, 10, 100, now));
        gate.finish_delete(1, 2, 10, 100, now, true);
        assert!(!gate.claim_delete(1, 2, 10, 100, now));

        assert!(gate.claim_ban(1, 2, now));
        assert!(!gate.claim_ban(1, 2, now));
        gate.finish_ban(1, 2, now, false);
        assert!(gate.claim_ban(1, 2, now));
        gate.finish_ban(1, 2, now, true);
        assert!(!gate.claim_ban(1, 2, now));
    }

    #[test]
    fn uncertain_ban_keeps_gateway_suppression() {
        assert!(!release_gateway_ban_suppression(&CaseOutcome::Succeeded));
        assert!(!release_gateway_ban_suppression(&CaseOutcome::Uncertain));
        assert!(release_gateway_ban_suppression(&CaseOutcome::Failed));
    }

    #[tokio::test]
    async fn image_ban_future_finishes_before_capture_starts() {
        let (phases, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let (finish_ban, pending_ban) = tokio::sync::oneshot::channel();
        let (release, pending_capture) = tokio::sync::oneshot::channel();
        let path =
            std::env::temp_dir().join(format!("spam_order_{:032x}.db", rand::random::<u128>()));
        let app =
            BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
        assert!(
            crate::db::claim_active_bot(
                &app.db,
                app.activation.instance(),
                jmodguard::control::now_ms(),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        app.activation.mark_lock_held(true);
        let enrollment = crate::db::enroll_guild(&app.db, 10, 100)
            .await
            .unwrap()
            .unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        let app_ban = std::sync::Arc::clone(&app);
        let enrollment_ban = enrollment.clone();
        *app.spam_gate.capture_probe.lock() = Some(CaptureProbe {
            phases: phases.clone(),
            release: pending_capture,
        });
        let task = tokio::spawn(async move {
            let pending = crate::member_directory::begin_ban_attempt(&app_ban, 10, 99).await;
            let operation =
                crate::db::guild_data::CaseId::try_from(pending.operation_id().to_owned()).unwrap();
            let attempted = crate::cases::begin_application_attempt(
                &app_ban,
                Some(enrollment_ban.clone()),
                crate::cases::AttemptCaseEntry {
                    action: CaseAction::Ban,
                    subject: 99,
                    actor: None,
                    reason: Some("image spam".into()),
                    evidence: CaseEvidence::Unavailable,
                    operation_id: operation,
                },
            )
            .await;
            let found = Match {
                kind: Kind::Image,
                guild: 10,
                author: 99,
                channel: 5,
                policy: MatchPolicy::Image(jmodguard::image_spam::Policy {
                    mode: "exact_image_test".into(),
                    window_secs: 60,
                    min_channels: 3,
                    min_attachments: 2,
                    known_bad_hashes: Default::default(),
                    enforce: true,
                }),
                token: (0, 0),
                messages: Vec::new(),
                excerpts: Vec::new(),
                proving_hashes: Vec::new(),
                attachments: Vec::new(),
                reason: "image spam".into(),
            };
            dispatch_spam_ban(
                &app_ban,
                enrollment_ban,
                SpamBanDispatch {
                    found: &found,
                    rule: "attachment_flood",
                    now: app_ban.start,
                    pending_ban: pending,
                    attempted,
                    cleanup: None,
                },
                async {
                    phases.send("ban-enter").unwrap();
                    pending_ban.await.unwrap();
                    phases.send("ban-complete").unwrap();
                    Ok(())
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            assert_eq!(observed.recv().await, Some("ban-enter"));
            // On this current-thread runtime the paused timer can advance only after
            // runnable tasks (including a prematurely spawned capture) have been polled.
            tokio::time::pause();
            let early = tokio::time::timeout(Duration::from_millis(1), observed.recv()).await;
            tokio::time::resume();
            assert!(
                early.is_err(),
                "capture started while the ban was pending: {early:?}"
            );
            finish_ban.send(()).unwrap();
            for phase in ["ban-complete", "capture-start"] {
                assert_eq!(observed.recv().await, Some(phase));
            }
        })
        .await
        .expect("capture must start after the ban completes");
        let mirrored: i64 = app
            .db
            .with_conn(|conn| {
                use crate::db::SqlExecutor;
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM bans WHERE guild_id=?1 AND user_id=?2 AND active=1",
                    crate::db::params![10_i64, 99_i64],
                    |row| {
                        let count: i64 = row.get(0).map_err(|error| anyhow::anyhow!("{error}"))?;
                        Ok(count)
                    },
                )?;
                Ok(count)
            })
            .await
            .unwrap();
        assert_eq!(
            mirrored, 1,
            "the ban mirror must exist before capture starts"
        );
        let analytics = crate::db::enrolled_guild_analytics(&app.db, enrollment.clone(), 1)
            .await
            .unwrap();
        assert_eq!(analytics.series[0].bans, 1);
        assert_eq!(
            analytics.series[0].automod, 1,
            "dedicated spam enforcement counts as a spam hit"
        );
        release.send(()).unwrap();
        let outcome = task.await.unwrap();
        assert_eq!(outcome, Some(CaseOutcome::Succeeded));
        let (store, scope) = app.tenant.live(enrollment).await.unwrap();
        let ids = store
            .case_ids(scope.clone(), None, 20, crate::tenant::case_limits())
            .await
            .unwrap();
        assert_eq!(ids.len(), 1);
        let stored = store
            .case(scope, ids[0].clone(), crate::tenant::case_limits())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.outcome, CaseOutcome::Succeeded);
        drop(app);
        let _ = std::fs::remove_file(&path);
        crate::tenant::remove_sidecars(&path);
    }

    #[test]
    fn enforcement_recheck_sees_moderator_and_channel_scope_changes() {
        let mut rule = crate::defaults::default_rules().remove(1);
        rule.skip_moderators = true;
        rule.include_channels = vec![11];
        let blocks = |channels: &[(u64, u64)], is_moderator: bool| {
            scope_blocks_enforcement(
                &rule,
                5,
                channels.iter().map(|(channel, _)| *channel),
                &[],
                is_moderator,
            )
        };
        assert!(!blocks(&[(11, 1)], false));
        assert!(blocks(&[(11, 1)], true));
        assert!(blocks(&[(11, 1), (12, 2)], false));
    }

    const MEMBER_JSON: &str = r#"{
        "user": {
            "id": "99",
            "username": "member",
            "global_name": null,
            "avatar": null,
            "banner": null,
            "accent_color": null,
            "locale": null,
            "verified": null,
            "email": null,
            "public_flags": null,
            "member": null,
            "primary_guild": null,
            "avatar_decoration_data": null,
            "collectibles": null
        },
        "nick": null,
        "avatar": null,
        "banner": null,
        "roles": [],
        "joined_at": null,
        "premium_since": null,
        "deaf": false,
        "mute": false,
        "flags": 0,
        "permissions": null,
        "communication_disabled_until": null,
        "unusual_dm_activity_until": null,
        "avatar_decoration_data": null
    }"#;

    pub(crate) struct DiscordRequest {
        pub method: String,
        pub path: String,
        pub body: String,
        pub reason: String,
    }

    impl DiscordRequest {
        pub(crate) fn summary(&self) -> String {
            if self.method == "PUT" && self.path.contains("/bans/") {
                return format!("{} {} {}", self.method, self.path, self.body);
            }
            format!("{} {}", self.method, self.path)
        }
    }

    pub(crate) fn assert_ban_request(request: &str, guild: u64, user: u64, seconds: u32) {
        let path = format!("PUT /api/v10/guilds/{guild}/bans/{user} ");
        let body = request
            .strip_prefix(&path)
            .unwrap_or_else(|| panic!("{request}"));
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body, serde_json::json!({"delete_message_seconds": seconds}));
    }

    pub(crate) fn read_http_request(stream: &mut std::net::TcpStream) -> Option<DiscordRequest> {
        use std::io::Read;
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(_) => return None,
            }
            if buf.windows(4).any(|window| window == b"\r\n\r\n") || buf.len() > 65_536 {
                break;
            }
        }
        let header_end = buf.windows(4).position(|window| window == b"\r\n\r\n")?;
        let header = String::from_utf8_lossy(&buf[..header_end]);
        let mut parts = header.lines().next()?.split_whitespace();
        let reason = header
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case("x-audit-log-reason"))
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let length = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + 4 + length {
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8(buf[header_end + 4..header_end + 4 + length].to_vec()).ok()?;
        Some(DiscordRequest {
            method,
            path,
            body,
            reason,
        })
    }

    pub(crate) fn serve_discord_stub<F>(
        listener: std::net::TcpListener,
        lines: Arc<Mutex<Vec<String>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        before_response: F,
    ) where
        F: FnMut(&str, &str, &str) -> Option<(&'static str, &'static str)> + Send + 'static,
    {
        use std::io::Write;
        let before_response = Arc::new(Mutex::new(before_response));
        listener.set_nonblocking(true).unwrap();
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let lines = Arc::clone(&lines);
                    let before_response = Arc::clone(&before_response);
                    std::thread::spawn(move || {
                        let Some(request) = read_http_request(&mut stream) else {
                            return;
                        };
                        lines.lock().push(request.summary());
                        let DiscordRequest {
                            method,
                            path,
                            body: request_body,
                            ..
                        } = request;
                        let response_override =
                            before_response.lock()(&method, &path, &request_body);
                        let body = if method == "GET" && path.contains("/members/") {
                            MEMBER_JSON
                        } else if method == "POST" && path.ends_with("/messages") {
                            r#"{"id":"1000","channel_id":"999","author":{"id":"1","username":"fixture","discriminator":"0001","avatar":null},"content":"fixture","timestamp":"2026-01-01T00:00:00Z","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0}"#
                        } else {
                            ""
                        };
                        let status = if method == "GET" && path.contains("/bans/") {
                            "404 Not Found"
                        } else if body.is_empty() {
                            "204 No Content"
                        } else {
                            "200 OK"
                        };
                        let (status, body) = response_override.unwrap_or((status, body));
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    }

    #[tokio::test]
    async fn ban_purge_repeated_text_uses_saved_selection_and_keeps_matched_deletes() {
        use serenity::client::EventHandler;
        use std::sync::atomic::{AtomicBool, Ordering};
        #[derive(Clone, Copy, Debug)]
        enum ConfigEdit {
            Disable,
            Remove,
            Unrelated,
            PurgeWindow,
            InvalidateEvidence,
            EchoOwnDeletes,
            BulkEchoOwnDeletes,
            UnconfirmedOwnDelete,
            UnknownMessageWithoutEcho,
            RestoreAuthorAfterEchoes,
        }
        use ConfigEdit::*;

        let ban = ("PUT", "/api/v10/guilds/10/bans/99");
        let ban_lookup = ("GET", "/api/v10/guilds/10/bans/99");
        let member = ("GET", "/api/v10/guilds/10/members/99");
        let first_match_delete = ("DELETE", "");
        let first_sweep = ("DELETE", "/api/v10/channels/16/messages/46");
        let second_sweep = ("DELETE", "/api/v10/channels/15/messages/45");
        for (purge, dry, mut edit_on, expected, swept, matched) in [
            (false, false, None, 0, 0, 3),
            (true, false, None, 3600, 2, 3),
            (true, false, Some((ban, Disable)), 3600, 0, 3),
            (true, false, Some((ban, Remove)), 3600, 0, 3),
            (true, false, Some((first_sweep, Disable)), 3600, 1, 3),
            (true, false, Some((member, Disable)), 3600, 0, 0),
            (true, false, Some((member, Remove)), 3600, 0, 0),
            (true, false, Some((member, Unrelated)), 3600, 2, 3),
            (true, false, Some((ban, Unrelated)), 3600, 2, 3),
            (true, false, Some((first_sweep, Unrelated)), 3600, 2, 3),
            (true, false, Some((ban, PurgeWindow)), 3600, 0, 3),
            (true, false, Some((first_sweep, PurgeWindow)), 3600, 1, 3),
            (false, false, Some((ban_lookup, Disable)), 0, 0, 3),
            (false, false, Some((ban_lookup, Remove)), 0, 0, 3),
            (true, false, Some((first_match_delete, Disable)), 3600, 0, 1),
            (
                true,
                false,
                Some((first_match_delete, Unrelated)),
                3600,
                2,
                3,
            ),
            (
                true,
                false,
                Some((first_match_delete, InvalidateEvidence)),
                3600,
                0,
                1,
            ),
            (
                false,
                false,
                Some((ban_lookup, InvalidateEvidence)),
                0,
                0,
                3,
            ),
            (
                true,
                false,
                Some((first_match_delete, EchoOwnDeletes)),
                3600,
                2,
                3,
            ),
            (
                true,
                false,
                Some((first_match_delete, BulkEchoOwnDeletes)),
                3600,
                2,
                3,
            ),
            (
                false,
                false,
                Some((first_match_delete, UnconfirmedOwnDelete)),
                0,
                0,
                1,
            ),
            (
                false,
                false,
                Some((first_match_delete, UnknownMessageWithoutEcho)),
                0,
                0,
                1,
            ),
            (
                false,
                false,
                Some((ban_lookup, RestoreAuthorAfterEchoes)),
                0,
                0,
                3,
            ),
            (true, true, None, 3600, 0, 0),
        ] {
            let path = std::env::temp_dir()
                .join(format!("text_ban_purge_{:032x}.db", rand::random::<u128>()));
            let app =
                BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
            let now_ms = jmodguard::control::now_ms();
            assert!(
                crate::db::claim_active_bot(
                    &app.db,
                    app.activation.instance(),
                    now_ms,
                    Arc::new(AtomicBool::new(false))
                )
                .await
                .unwrap()
            );
            app.activation.mark_lock_held(true);
            let enrollment = crate::db::enroll_guild(&app.db, 10, 100)
                .await
                .unwrap()
                .unwrap();
            let scope = crate::db::ScopeWire {
                global: false,
                guild_id: enrollment.guild_id,
                enrollment_id: enrollment.id.clone(),
                joined_at_ns: enrollment.joined_at_ns,
            };
            app.tenant.activate(enrollment).await.unwrap();
            let mut rule = crate::defaults::default_rules().remove(2);
            rule.skip_moderators = false;
            rule.dry_run = dry;
            rule.actions = serde_json::from_value(if dry {
                serde_json::json!([{"action":"log", "purge_last_hour":purge}])
            } else {
                serde_json::json!([{"action":"delete"}, {"action":"ban", "purge_last_hour":purge}])
            })
            .unwrap();
            crate::db::upsert_rule(&app.db, 10, "repeat_text", &rule)
                .await
                .unwrap();
            app.recent_messages.remember(10, 99, 15, 45, now_ms);
            app.recent_messages.remember(10, 99, 16, 46, now_ms);
            // A separate opener models a save with no in-process version floor update.
            let external_writer = edit_on
                .filter(|(route, edit)| {
                    *route == ban
                        || *route == first_sweep
                        || (*route == first_match_delete && matches!(edit, Disable | Unrelated))
                })
                .map(|_| crate::db::Db::open(&path, 2).unwrap());
            app.poll_config_version().await.unwrap();
            let cfg = app.configs.get(&app.db, 10).await.unwrap();
            let policy =
                jmodguard::text_spam::Policy::parse(cfg.rules.get("repeat_text").unwrap()).unwrap();
            let token = (cfg.version, cfg.durable_version);
            let text = "abcdefghijklmnopqrst";
            let observed_at = cfg.loaded_at;
            let messages = app
                .text_spam
                .seed_exact_text(
                    10,
                    99,
                    token,
                    &policy,
                    observed_at,
                    &[(42, 11, text), (43, 12, text), (44, 13, text)],
                )
                .expect("real text detector match");
            let (first_channel, first_message) = messages[0];
            let first_match = format!("/api/v10/channels/{first_channel}/messages/{first_message}");
            if let Some((route, edit)) = edit_on
                && route == first_match_delete
            {
                edit_on = Some((("DELETE", first_match.as_str()), edit));
            }
            let (stale_channel, stale_message) = messages[1];
            let unknown_message_without_echo =
                edit_on.is_some_and(|(_, edit)| matches!(edit, UnknownMessageWithoutEcho));
            let restore_author =
                edit_on.is_some_and(|(_, edit)| matches!(edit, RestoreAuthorAfterEchoes));
            let bulk_echo = edit_on.is_some_and(|(_, edit)| matches!(edit, BulkEchoOwnDeletes));
            let echo_own_deletes = edit_on.and_then(|(_, edit)| match edit {
                EchoOwnDeletes | BulkEchoOwnDeletes | RestoreAuthorAfterEchoes => Some(true),
                UnconfirmedOwnDelete => Some(false),
                _ => None,
            });
            let delete_routes: Vec<_> = messages
                .iter()
                .map(|(channel, message)| {
                    (
                        format!("/api/v10/channels/{channel}/messages/{message}"),
                        *channel,
                        *message,
                    )
                })
                .collect();
            let found = Match {
                kind: Kind::Text,
                guild: 10,
                author: 99,
                channel: 11,
                policy: MatchPolicy::Text(policy.clone()),
                token,
                messages,
                excerpts: Vec::new(),
                proving_hashes: Vec::new(),
                attachments: Vec::new(),
                reason: "repeated text".into(),
            };
            let lines = Arc::new(Mutex::new(Vec::new()));
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let http = Arc::new(
                serenity::http::HttpBuilder::new("token")
                    .proxy(format!("http://{addr}"))
                    .ratelimiter_disabled(true)
                    .build(),
            );
            let ctx = if echo_own_deletes.is_some() {
                app.activation.note_discord_connected();
                Some(
                    crate::commands::mod_reason_dm::fixture_context_for_dm_order_test(
                        Arc::clone(&http),
                        Arc::new(serenity::cache::Cache::new()),
                    )
                    .await,
                )
            } else {
                None
            };
            let stop = Arc::new(AtomicBool::new(false));
            let server_lines = Arc::clone(&lines);
            let server_stop = Arc::clone(&stop);
            let writer = Arc::clone(&app);
            let runtime = tokio::runtime::Handle::current();
            let mut edit_route = edit_on.and_then(|((method, path), edit)| {
                let upsert = |id: &str, rule| crate::db::ControlOp::UpsertRule {
                    request: scope.clone(),
                    target: scope.clone(),
                    id: id.into(),
                    rule,
                    clear_guild_override: false,
                    replace_velocity_limit: false,
                };
                let op = match edit {
                    Disable => {
                        rule.enabled = false;
                        Some(upsert("repeat_text", rule))
                    }
                    Remove => Some(crate::db::ControlOp::DeleteRule {
                        request: scope.clone(),
                        target: scope.clone(),
                        id: "repeat_text".into(),
                    }),
                    Unrelated => {
                        rule = cfg.rules["velocity"].clone();
                        rule.log_automod = !rule.log_automod;
                        Some(upsert("velocity", rule))
                    }
                    PurgeWindow => {
                        rule.actions[1].purge_last_hour = false;
                        Some(upsert("repeat_text", rule))
                    }
                    InvalidateEvidence => None,
                    EchoOwnDeletes
                    | BulkEchoOwnDeletes
                    | UnconfirmedOwnDelete
                    | UnknownMessageWithoutEcho
                    | RestoreAuthorAfterEchoes => return None,
                };
                Some((method, path.to_owned(), op))
            });
            let first_delete_route = first_match.clone();
            let server = std::thread::spawn(move || {
                serve_discord_stub(
                    listener,
                    server_lines,
                    server_stop,
                    move |method, path, _| {
                        if let Some((m, p, _)) = &edit_route
                            && *m == method
                            && p == path
                        {
                            let (_, _, edit) = edit_route.take().unwrap();
                            if let Some(edit) = edit {
                                let saved = runtime
                                    .block_on(crate::db::apply_control(
                                        external_writer.as_ref().unwrap_or(&writer.db),
                                        Some(&writer.tenant),
                                        edit,
                                        Some(writer.activation.instance()),
                                    ))
                                    .unwrap();
                                assert!(matches!(saved, crate::db::ControlReply::Saved { .. }));
                            } else {
                                writer
                                    .text_spam
                                    .invalidate(10, stale_channel, stale_message);
                            }
                        }
                        if let Some((succeeds, ctx)) = echo_own_deletes.zip(ctx.as_ref())
                            && method == "DELETE"
                            && let Some((_, channel, message)) =
                                delete_routes.iter().find(|(route, _, _)| route == path)
                        {
                            let handler = crate::handlers::Handler {
                                app: Arc::clone(&writer),
                            };
                            if bulk_echo {
                                runtime.block_on(handler.message_delete_bulk(
                                    ctx.clone(),
                                    ChannelId::new(*channel),
                                    vec![MessageId::new(*message), MessageId::new(80)],
                                    Some(GuildId::new(10)),
                                ));
                            } else {
                                runtime.block_on(handler.message_delete(
                                    ctx.clone(),
                                    ChannelId::new(*channel),
                                    MessageId::new(*message),
                                    Some(GuildId::new(10)),
                                ));
                            }
                            assert_eq!(writer.text_spam.author_of(10, *channel, *message), None);
                            if !succeeds {
                                return Some(("404 Not Found", ""));
                            }
                        }
                        if unknown_message_without_echo
                            && method == "DELETE"
                            && path == first_delete_route
                        {
                            return Some((
                                "404 Not Found",
                                r#"{"code":10008,"message":"Unknown Message"}"#,
                            ));
                        }
                        if restore_author && (method, path) == ban_lookup {
                            assert!(
                                writer
                                    .text_spam
                                    .seed_exact_text(
                                        10,
                                        99,
                                        token,
                                        &policy,
                                        observed_at,
                                        &[(47, 14, "unrelated eligible content")],
                                    )
                                    .is_none()
                            );
                            assert_eq!(writer.text_spam.author_of(10, 14, 47), Some(99));
                        }
                        None
                    },
                )
            });
            let disposition = enforce(
                &app,
                http,
                &serenity::cache::Cache::new(),
                found,
                "repeat_text",
                "Repeated text",
            )
            .await;
            stop.store(true, Ordering::Relaxed);
            server.join().unwrap();
            assert_eq!(disposition, ReportDisposition::Consumed);
            let seen = lines.lock().clone();
            let stopped_during_ban_lookup =
                edit_on.is_some_and(|(route, _)| route == ban_lookup) && !restore_author;
            if unknown_message_without_echo {
                assert_eq!(
                    app.text_spam.author_of(10, first_channel, first_message),
                    None
                );
            }
            assert_eq!(
                crate::db::active_ban_recorded(&app.db, 10, 99)
                    .await
                    .unwrap(),
                matched == 3 && !stopped_during_ban_lookup,
                "{edit_on:?}: {seen:?}"
            );
            if dry {
                assert!(
                    seen.is_empty(),
                    "dry-run must not delete, ban, purge or fetch history: {seen:?}"
                );
            } else if matched == 0 {
                assert_eq!(
                    seen,
                    ["GET /api/v10/guilds/10/members/99"],
                    "disabling during member lookup must stop matched deletes: {seen:?}"
                );
            } else if matched == 1 {
                assert_eq!(
                    seen,
                    [
                        "GET /api/v10/guilds/10/members/99".to_owned(),
                        format!("DELETE {first_match}"),
                    ],
                    "a dispatched DELETE can finish, but remaining actions must stop: {seen:?}"
                );
            } else if stopped_during_ban_lookup {
                assert!(
                    seen.iter()
                        .any(|line| line == "GET /api/v10/guilds/10/bans/99"),
                    "{seen:?}"
                );
                assert_eq!(
                    seen.iter()
                        .filter(|line| line.starts_with("DELETE "))
                        .count(),
                    matched,
                    "{seen:?}"
                );
                assert!(
                    seen.iter().all(|line| !line.starts_with("PUT ")),
                    "a changed rule or stale proof must stop a ban even with zero purge: {seen:?}"
                );
            } else {
                let bans: Vec<_> = seen
                    .iter()
                    .filter(|line| line.starts_with("PUT ") && line.contains("/bans/99"))
                    .collect();
                assert_eq!(bans.len(), 1, "{seen:?}");
                assert_ban_request(bans[0], 10, 99, expected);
                let deletes: Vec<_> = seen
                    .iter()
                    .filter(|line| line.starts_with("DELETE "))
                    .collect();
                assert_eq!(
                    deletes.len(),
                    3 + swept,
                    "config edit on {edit_on:?}: {seen:?}"
                );
                for (channel, message) in [(11, 42), (12, 43), (13, 44)] {
                    assert!(
                        deletes.contains(&&format!(
                            "DELETE /api/v10/channels/{channel}/messages/{message}"
                        )),
                        "matched deletes stay intact: {seen:?}"
                    );
                }
                for ((method, path), should_sweep) in
                    [(first_sweep, swept >= 1), (second_sweep, swept == 2)]
                {
                    assert_eq!(
                        deletes.contains(&&format!("{method} {path}")),
                        should_sweep,
                        "config edit on {edit_on:?}: {seen:?}"
                    );
                }
            }
            assert!(
                !seen
                    .iter()
                    .any(|line| line.starts_with("GET ") && line.contains("/messages")),
                "no history scan: {seen:?}"
            );
            drop(app);
            let _ = std::fs::remove_file(&path);
            crate::tenant::remove_sidecars(&path);
        }
    }

    #[tokio::test]
    async fn unknown_moderator_deletes_spam_message_without_kick_or_ban() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tracing::instrument::WithSubscriber;

        #[derive(Clone)]
        struct CapturedLog(Arc<Mutex<Vec<u8>>>);
        impl Write for CapturedLog {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let lines = Arc::new(Mutex::new(Vec::new()));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        struct Stop(Arc<AtomicBool>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let stop_guard = Stop(Arc::clone(&stop));
        let server_lines = Arc::clone(&lines);
        let server_stop = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            serve_discord_stub(listener, server_lines, server_stop, |_, _, _| None)
        });

        let path = std::env::temp_dir().join(format!(
            "spam_unknown_mod_{:032x}.db",
            rand::random::<u128>()
        ));
        let app =
            BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
        assert!(
            crate::db::claim_active_bot(
                &app.db,
                app.activation.instance(),
                jmodguard::control::now_ms(),
                std::sync::Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        app.activation.mark_lock_held(true);
        let enrollment = crate::db::enroll_guild(&app.db, 10, 100)
            .await
            .unwrap()
            .unwrap();
        app.tenant.activate(enrollment).await.unwrap();
        let mut rule = crate::defaults::default_rules().remove(2);
        rule.enabled = true;
        rule.skip_moderators = true;
        rule.dry_run = false;
        rule.actions =
            serde_json::from_value(serde_json::json!([{"action":"delete"}, {"action":"ban"}]))
                .unwrap();
        crate::db::upsert_rule(&app.db, 10, "repeat_text", &rule)
            .await
            .unwrap();
        app.poll_config_version().await.unwrap();
        let cfg = app.configs.get(&app.db, 10).await.unwrap();
        let token = (cfg.version, cfg.durable_version);
        let policy = jmodguard::text_spam::Policy::parse(&cfg.rules["repeat_text"]).unwrap();
        let now = cfg.loaded_at;
        let text = "abcdefghijklmnopqrst";
        let messages = app
            .text_spam
            .seed_exact_text(
                10,
                99,
                token,
                &policy,
                now,
                &[(42, 11, text), (43, 12, text), (44, 13, text)],
            )
            .expect("three channels still prove the match");
        let found = Match {
            kind: Kind::Text,
            guild: 10,
            author: 99,
            channel: 11,
            policy: MatchPolicy::Text(policy),
            token,
            messages,
            excerpts: Vec::new(),
            proving_hashes: Vec::new(),
            attachments: Vec::new(),
            reason: "repeated text".into(),
        };
        let http = serenity::http::HttpBuilder::new("token")
            .proxy(format!("http://{addr}"))
            .ratelimiter_disabled(true)
            .build();
        let cache = serenity::cache::Cache::new();
        let log = CapturedLog(Arc::new(Mutex::new(Vec::new())));
        let writer = log.clone();
        let subscriber = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        let disposition = enforce(
            &app,
            Arc::new(http),
            &cache,
            found,
            "repeat_text",
            "Repeated text",
        )
        .with_subscriber(subscriber)
        .await;
        drop(stop_guard);
        let _ = server.join();
        assert_eq!(disposition, ReportDisposition::Consumed);
        let seen = lines.lock().clone();
        assert!(
            seen.iter()
                .any(|line| line.starts_with("DELETE ") && line.contains("/messages/42")),
            "the matched message must be deleted: {seen:?}"
        );
        assert!(
            seen.iter().all(|line| !line.contains("/bans/")),
            "unknown moderator status must not ban: {seen:?}"
        );
        assert!(
            seen.iter()
                .all(|line| !(line.starts_with("DELETE ") && line.contains("/members/"))),
            "unknown moderator status must not kick: {seen:?}"
        );
        let output = String::from_utf8(log.0.lock().clone()).unwrap();
        assert!(
            output.contains("WARN")
                && output.contains(jmodguard::custom_rules::UNKNOWN_MODERATOR_WARNING),
            "{output}"
        );
        let report = crate::logging::observed_delete_report(
            &app,
            GuildId::new(10),
            ChannelId::new(11),
            MessageId::new(42),
            None,
        )
        .expect("automod delete");
        assert_eq!(report.event, "automod_delete");
        assert_eq!(report.vars["rule"], "Repeated text");
        drop(app);
        let _ = std::fs::remove_file(&path);
        crate::tenant::remove_sidecars(&path);
    }
}
