//! One active bot during a rollout overlap.
//!
//! The lease is a short meta row taken under the writer lock. It is not a
//! process-lifetime transaction. Discord connect, the started notice, and rule
//! triggers stay closed until this process both holds that lease and has
//! received Discord Ready.

use crate::db::{self, Db};
use crate::{set_process_ready, shutdown_signal};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::Instant;

const RENEW_EVERY: Duration = Duration::from_secs(5);
const RENEW_START_MARGIN: Duration = Duration::from_millis(100);
/// Host clocks can disagree. The local deadline ends this far before the lease row.
const LEASE_SAFETY_MARGIN: Duration = Duration::from_secs(5);
/// In-flight rule work must finish inside the observed shutdown grace.
pub const HANDOFF_DEADLINE: Duration = Duration::from_secs(8);
/// Lost-lease exits release the row before terminating so a replacement need not
/// wait for TTL expiry.
const LEASE_RELEASE_BEFORE_EXIT: Duration = Duration::from_secs(2);

/// Ownership and its confirmed time horizon are distinct. The unbounded
/// horizon supports callers that explicitly mark ownership without a DB claim.
#[derive(Clone, Copy, Debug)]
enum AuthorityHorizon {
    Unbounded,
    ConfirmedUntil(Instant),
}

impl AuthorityHorizon {
    fn deadline(self) -> Option<Instant> {
        match self {
            Self::Unbounded => None,
            Self::ConfirmedUntil(deadline) => Some(deadline),
        }
    }

    fn is_current(self) -> bool {
        self.deadline()
            .is_none_or(|deadline| Instant::now() < deadline)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseOwnership {
    Waiting,
    Held,
}

struct WriterAuthority {
    ownership: LeaseOwnership,
    horizon: AuthorityHorizon,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum RecordingState {
    Open,
    CutOff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum GatewayState {
    AwaitingReady,
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum RecoveryState {
    Idle,
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntakeState {
    Accepting,
    Draining,
}

pub struct Activation {
    instance: String,
    authority: Mutex<WriterAuthority>,
    gateway: AtomicU8,
    // Shared with the database claim's cancellation boundary. Interpret this
    // transport flag through intake_state(), rather than as lease loss.
    shutting_down: Arc<AtomicBool>,
    shutdown_wait: tokio::sync::Notify,
    recording: AtomicU8,
    cutoff_wait: tokio::sync::Notify,
    in_flight: std::sync::atomic::AtomicUsize,
    moderation_depth: std::sync::atomic::AtomicUsize,
    recovery: AtomicU8,
    backup_paused: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    recovery_finished: tokio::sync::Notify,
    exit_hook: fn(i32),
    #[cfg(test)]
    startup_delay: Mutex<Duration>,
    /// Simulated time between a claim's request and its confirmed return.
    #[cfg(test)]
    claim_delay: Mutex<Duration>,
    #[cfg(test)]
    renewal_fault: AtomicBool,
    #[cfg(test)]
    renewal_fault_delay: Mutex<Duration>,
    #[cfg(test)]
    renewal_attempts: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    renewal_stopped_for_authority: AtomicBool,
    #[cfg(test)]
    renewal_loop_stopped_at: Mutex<Option<Instant>>,
    #[cfg(test)]
    renewal_stall: AtomicBool,
    #[cfg(test)]
    renewal_started: tokio::sync::Notify,
    #[cfg(test)]
    renewal_confirmed: tokio::sync::Notify,
    #[cfg(test)]
    lease_ttl: Mutex<Duration>,
    #[cfg(test)]
    lease_margin: Mutex<Duration>,
    #[cfg(test)]
    wall_clock: (i64, Instant),
}

pub struct RuleHold {
    activation: Arc<Activation>,
}

impl Drop for RuleHold {
    fn drop(&mut self) {
        self.activation
            .moderation_depth
            .fetch_sub(1, Ordering::Release);
        self.activation.in_flight.fetch_sub(1, Ordering::Release);
    }
}

/// Control work is in flight, but it does not block moderation.
pub struct ControlHold {
    activation: Arc<Activation>,
}

impl Drop for ControlHold {
    fn drop(&mut self) {
        self.activation.in_flight.fetch_sub(1, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterLockPoll {
    Waiting,
    Ready,
}

impl Activation {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            instance: fresh_instance(),
            authority: Mutex::new(WriterAuthority {
                ownership: LeaseOwnership::Waiting,
                horizon: AuthorityHorizon::Unbounded,
            }),
            gateway: AtomicU8::new(GatewayState::AwaitingReady as u8),
            shutting_down: Arc::new(AtomicBool::new(false)),
            shutdown_wait: tokio::sync::Notify::new(),
            recording: AtomicU8::new(RecordingState::Open as u8),
            cutoff_wait: tokio::sync::Notify::new(),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            moderation_depth: std::sync::atomic::AtomicUsize::new(0),
            recovery: AtomicU8::new(RecoveryState::Idle as u8),
            backup_paused: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-support"))]
            recovery_finished: tokio::sync::Notify::new(),
            #[cfg(not(test))]
            exit_hook: |code| std::process::exit(code),
            #[cfg(test)]
            exit_hook: |_| {},
            #[cfg(test)]
            startup_delay: Mutex::new(Duration::ZERO),
            #[cfg(test)]
            claim_delay: Mutex::new(Duration::ZERO),
            #[cfg(test)]
            renewal_fault: AtomicBool::new(false),
            #[cfg(test)]
            renewal_fault_delay: Mutex::new(Duration::ZERO),
            #[cfg(test)]
            renewal_attempts: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            renewal_stopped_for_authority: AtomicBool::new(false),
            #[cfg(test)]
            renewal_loop_stopped_at: Mutex::new(None),
            #[cfg(test)]
            renewal_stall: AtomicBool::new(false),
            #[cfg(test)]
            renewal_started: tokio::sync::Notify::new(),
            #[cfg(test)]
            renewal_confirmed: tokio::sync::Notify::new(),
            #[cfg(test)]
            lease_ttl: Mutex::new(Duration::from_millis(
                u64::try_from(db::ACTIVE_BOT_LEASE_TTL_MS).unwrap_or(60_000),
            )),
            #[cfg(test)]
            lease_margin: Mutex::new(LEASE_SAFETY_MARGIN),
            #[cfg(test)]
            wall_clock: (chrono::Utc::now().timestamp_millis(), Instant::now()),
        })
    }

    fn now_ms(&self) -> i64 {
        #[cfg(test)]
        {
            let elapsed =
                i64::try_from(self.wall_clock.1.elapsed().as_millis()).unwrap_or(i64::MAX);
            self.wall_clock.0.saturating_add(elapsed)
        }
        #[cfg(not(test))]
        {
            chrono::Utc::now().timestamp_millis()
        }
    }

    pub fn recovery_in_progress(&self) -> bool {
        self.recovery.load(Ordering::Acquire) == RecoveryState::Running as u8
    }

    pub fn set_recovery_in_progress(&self, active: bool) {
        let state = if active {
            RecoveryState::Running
        } else {
            RecoveryState::Idle
        };
        self.recovery.store(state as u8, Ordering::Release);
        #[cfg(any(test, feature = "test-support"))]
        if !active {
            self.recovery_finished.notify_waiters();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn wait_for_recovery_finish(&self) {
        loop {
            let finished = self.recovery_finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            if !self.recovery_in_progress() {
                return;
            }
            finished.await;
        }
    }

    #[cfg(test)]
    pub fn fail_next_renewal(&self) {
        self.renewal_fault.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub fn stall_next_renewal(&self) {
        self.renewal_stall.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub fn renewal_stopped_for_authority(&self) -> bool {
        self.renewal_stopped_for_authority.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn renewal_loop_stopped_at(&self) -> Option<Instant> {
        *self.renewal_loop_stopped_at.lock()
    }

    #[cfg(test)]
    pub fn set_lease_window(&self, ttl: Duration, margin: Duration) {
        *self.lease_ttl.lock() = ttl;
        *self.lease_margin.lock() = margin;
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }

    pub fn allows_discord_connect(&self) -> bool {
        self.lease_held()
            && !self.is_shutting_down()
            && !self.recording_cut_off()
            && self.authority_current()
    }

    pub fn allows_started_notice(&self) -> bool {
        self.allows_rule_trigger()
    }

    pub fn is_backup_paused(&self) -> bool {
        self.backup_paused.load(Ordering::Acquire)
    }

    pub fn set_backup_paused(&self, paused: bool) {
        self.backup_paused.store(paused, Ordering::Release);
    }

    pub fn refresh_authority_after_backup(&self) {
        self.note_authority(Instant::now());
    }

    /// True when this process holds a valid active writer lease and is not cut off,
    /// independent of the temporary backup write pause.
    pub fn has_writer_authority(&self) -> bool {
        self.lease_held() && !self.recording_cut_off() && self.authority_current()
    }

    pub fn allows_rule_trigger(&self) -> bool {
        self.lease_held()
            && self.gateway.load(Ordering::Acquire) == GatewayState::Ready as u8
            && !self.is_shutting_down()
            && !self.is_backup_paused()
            && self.authority_current()
    }

    /// In-flight work may still record until cut-off, lease loss, backup pause,
    /// or the confirmed authority deadline.
    /// New intake uses [`Self::allows_rule_trigger`] and stops at shutdown.
    pub fn may_record(&self) -> bool {
        self.lease_held()
            && !self.recording_cut_off()
            && !self.is_backup_paused()
            && self.authority_current()
    }

    pub fn hold_rule(self: &Arc<Self>) -> RuleHold {
        self.in_flight.fetch_add(1, Ordering::Release);
        self.moderation_depth.fetch_add(1, Ordering::Release);
        RuleHold {
            activation: Arc::clone(self),
        }
    }

    /// Admit one control job. `None` means recording has stopped, and `in_flight`
    /// is left unchanged. This does not increment moderation depth.
    pub fn hold_control(self: &Arc<Self>) -> Option<ControlHold> {
        if !self.may_record() {
            return None;
        }
        self.in_flight.fetch_add(1, Ordering::Release);
        if !self.may_record() {
            self.in_flight.fetch_sub(1, Ordering::Release);
            return None;
        }
        Some(ControlHold {
            activation: Arc::clone(self),
        })
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn moderation_depth(&self) -> usize {
        self.moderation_depth.load(Ordering::Acquire)
    }

    pub fn cut_off(&self) {
        self.recording
            .store(RecordingState::CutOff as u8, Ordering::Release);
        self.cutoff_wait.notify_waiters();
    }

    /// Resolves when [`Self::cut_off`] has run. The waiter is registered before
    /// the flag is read again, and the flag stays set for a waiter that arrives
    /// after cutoff.
    pub async fn until_cutoff(&self) {
        let notified = self.cutoff_wait.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.recording_cut_off() {
            return;
        }
        notified.await;
    }

    pub fn note_discord_connected(&self) {
        self.gateway
            .store(GatewayState::Ready as u8, Ordering::Release);
    }

    pub fn mark_lock_held(&self, held: bool) {
        self.authority.lock().ownership = if held {
            LeaseOwnership::Held
        } else {
            LeaseOwnership::Waiting
        };
    }

    fn lease_held(&self) -> bool {
        self.authority.lock().ownership == LeaseOwnership::Held
    }

    fn recording_cut_off(&self) -> bool {
        self.recording.load(Ordering::Acquire) == RecordingState::CutOff as u8
    }

    fn intake_state(&self) -> IntakeState {
        if self.shutting_down.load(Ordering::Acquire) {
            IntakeState::Draining
        } else {
            IntakeState::Accepting
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.intake_state() == IntakeState::Draining
    }

    /// Stop new intake. In-flight work may finish until [`Self::cut_off`].
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        // One renewal waiter; retain a permit if it has not entered backoff yet.
        self.shutdown_wait.notify_one();
    }

    /// Lease loss or a killed renewal. No further record, ban, or log.
    pub fn note_lease_lost(&self) {
        self.mark_lock_held(false);
        self.cut_off();
    }

    pub fn publish_process_ready(&self) {
        set_process_ready(self.allows_rule_trigger());
    }

    fn refuse_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutting_down)
    }

    fn lease_ttl(&self) -> Duration {
        #[cfg(test)]
        {
            *self.lease_ttl.lock()
        }
        #[cfg(not(test))]
        {
            Duration::from_millis(u64::try_from(db::ACTIVE_BOT_LEASE_TTL_MS).unwrap_or(60_000))
        }
    }

    fn lease_margin(&self) -> Duration {
        #[cfg(test)]
        {
            *self.lease_margin.lock()
        }
        #[cfg(not(test))]
        {
            LEASE_SAFETY_MARGIN
        }
    }

    /// Time left before the confirmed writer-lease authority ends, if held.
    pub fn authority_remaining(&self) -> Option<Duration> {
        self.authority_deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    fn authority_deadline(&self) -> Option<Instant> {
        self.authority.lock().horizon.deadline()
    }

    /// A successful claim starts at `requested_at`, which is captured before the
    /// request. A process that has already cut off does not extend that horizon.
    fn note_authority(&self, requested_at: Instant) {
        if self.recording_cut_off() {
            return;
        }
        let window = self.lease_ttl().saturating_sub(self.lease_margin());
        let deadline = requested_at.checked_add(window).unwrap_or(requested_at);
        self.authority.lock().horizon = AuthorityHorizon::ConfirmedUntil(deadline);
    }

    fn authority_current(&self) -> bool {
        self.authority.lock().horizon.is_current()
    }
}

/// One attempt of the production wait. Does not sleep.
pub async fn poll_writer_lock(db: &Db, activation: &Activation) -> anyhow::Result<WriterLockPoll> {
    if activation.is_shutting_down() {
        activation.mark_lock_held(false);
        return Ok(WriterLockPoll::Waiting);
    }
    let requested_at = Instant::now();
    let now_ms = activation.now_ms();
    if db::claim_active_bot(db, activation.instance(), now_ms, activation.refuse_flag()).await? {
        #[cfg(test)]
        {
            let delay = *activation.claim_delay.lock();
            tokio::time::sleep(delay).await;
        }
        activation.note_authority(requested_at);
        activation.mark_lock_held(true);
        Ok(WriterLockPoll::Ready)
    } else {
        activation.mark_lock_held(false);
        Ok(WriterLockPoll::Waiting)
    }
}

fn writer_lease_lost(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("active bot lease"))
}

/// Production wait used before the Discord client is constructed.
///
/// Returns `Ok(false)` when shutdown wins. Returns `Ok(true)` as soon as the
/// lease is free, without sleeping. The sleep is only the startup backoff
/// while another instance still holds the lease.
pub async fn wait_for_writer_lock(db: &Db, activation: &Arc<Activation>) -> anyhow::Result<bool> {
    let budget = db::startup_retry_budget(db.is_remote());
    let started = Instant::now();
    // A crashed holder can retain its full TTL. Local database-open retries
    // alone are shorter than that; allow takeover plus a polling interval.
    let takeover_budget =
        Duration::from_millis(u64::try_from(db::ACTIVE_BOT_LEASE_TTL_MS).unwrap_or(60_000))
            + RENEW_EVERY;
    let deadline = started + budget.budget.max(takeover_budget);
    let mut attempt = 0_u32;
    loop {
        if activation.is_shutting_down() {
            return Ok(false);
        }
        attempt += 1;
        match poll_writer_lock(db, activation).await {
            Ok(WriterLockPoll::Ready) => {
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                tracing::info!(
                    attempt,
                    retried = attempt > 1,
                    elapsed_ms,
                    "active-bot lease held"
                );
                return Ok(true);
            }
            Ok(WriterLockPoll::Waiting) => {}
            Err(error) if db::is_startup_retryable(&error, db.is_remote()) => {
                tracing::info!(attempt, "active-bot lease not ready; retrying: {error:#}");
            }
            Err(error) => return Err(error),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for the active-bot lease");
        }
        let sleep_for =
            db::startup_backoff(attempt, budget.initial_backoff, budget.max_backoff).min(remaining);
        if sleep_for.is_zero() {
            anyhow::bail!("timed out waiting for the active-bot lease");
        }
        tokio::select! {
            _ = shutdown_signal() => return Ok(false),
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
}

fn spawn_renewal(
    db: Db,
    activation: Arc<Activation>,
    tenant: Option<crate::tenant::TenantRuntime>,
) -> tokio::task::JoinHandle<()> {
    spawn_renewal_every(db, activation, tenant, RENEW_EVERY)
}

fn spawn_renewal_every(
    db: Db,
    activation: Arc<Activation>,
    tenant: Option<crate::tenant::TenantRuntime>,
    every: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(renewal_loop(db, activation, tenant, every))
}

fn renewal_loop(
    db: Db,
    activation: Arc<Activation>,
    tenant: Option<crate::tenant::TenantRuntime>,
    every: Duration,
) -> impl Future<Output = ()> {
    use tracing::instrument::WithSubscriber;
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    async move {
        let mut armed = db.leased_generation();
        let mut interval = tokio::time::interval(every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        let mut last_error = None;
        let mut loss_reason = "active-bot lease expired before renewal";
        loop {
            let lost_at_deadline = wait_for_renewal_tick(&activation, &mut interval, every).await;
            if lost_at_deadline {
                // Shutdown notices still record until the notice drain cuts off.
                if !activation.is_shutting_down() {
                    lose_lease(&activation);
                }
                break;
            }
            if activation.is_shutting_down() {
                break;
            }
            if !activation.authority_current() {
                lose_lease(&activation);
                break;
            }
            let mut backoff = Duration::from_millis(250);
            let started_at = Instant::now();
            let deadline = activation.authority_deadline().unwrap_or(started_at);
            // A hung stream must leave room for a fresh CAS. Keep this cap
            // fixed across retries, including windows shorter than six seconds;
            // the confirmed deadline still bounds their combined budget.
            let attempt_budget = deadline.saturating_duration_since(started_at) / 2;
            let (requested_at, result) = loop {
                let requested_at = Instant::now();
                if requested_at >= deadline {
                    loss_reason = "active-bot lease renewal exhausted its authority window";
                    break (requested_at, Err(anyhow::anyhow!(loss_reason)));
                }
                let attempt_deadline = (requested_at + attempt_budget).min(deadline);
                #[cfg(test)]
                activation.renewal_attempts.fetch_add(1, Ordering::AcqRel);
                #[cfg(test)]
                let fault = activation.renewal_fault.swap(false, Ordering::AcqRel);
                #[cfg(not(test))]
                let fault = false;
                #[cfg(test)]
                let stall = activation.renewal_stall.swap(false, Ordering::AcqRel);
                #[cfg(not(test))]
                let stall = false;
                #[cfg(test)]
                activation.renewal_started.notify_one();
                let claim = async {
                    if fault {
                        #[cfg(test)]
                        {
                            let delay = *activation.renewal_fault_delay.lock();
                            tokio::time::sleep(delay).await;
                        }
                        Err(anyhow::anyhow!("active-bot lease renewal failed: connection reset"))
                    } else if stall {
                        std::future::pending::<anyhow::Result<bool>>().await
                    } else if activation.is_backup_paused() {
                        // This bot armed `restore_fence` for its own backup export
                        // or restore replay. `meta` stays in place throughout replay,
                        // so every renewal tick genuinely verifies owner+generation
                        // and extends the database lease while keeping other writers fenced.
                        db::renew_active_bot_during_backup_maintenance(
                            &db,
                            activation.instance(),
                            activation.now_ms(),
                        )
                        .await
                    } else {
                        let db_deadline = std::time::Instant::now()
                            + deadline.saturating_duration_since(Instant::now());
                        db::renew_active_bot(
                            &db,
                            activation.instance(),
                            activation.now_ms(),
                            db_deadline,
                            activation.refuse_flag(),
                        )
                        .await
                    }
                };
                let result = match tokio::time::timeout_at(attempt_deadline, claim).await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!("active-bot lease renewal timed out")),
                };
                match result {
                    Err(error) => {
                        last_error = Some(format!("{error:#}"));
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if activation.is_shutting_down()
                            || remaining <= backoff
                            || db::is_database_operation_timeout(&error)
                        {
                            if remaining <= backoff && !activation.is_shutting_down() {
                                #[cfg(test)]
                                activation
                                    .renewal_stopped_for_authority
                                    .store(true, Ordering::Release);
                            }
                            loss_reason = if remaining <= backoff || db::is_database_operation_timeout(&error) {
                                "active-bot lease renewal exhausted its authority window"
                            } else {
                                "active-bot lease renewal interrupted by shutdown"
                            };
                            break (requested_at, Err(error));
                        }
                        tokio::select! {
                            biased;
                            _ = activation.shutdown_wait.notified() => {
                                loss_reason = "active-bot lease renewal interrupted by shutdown";
                                break (requested_at, Err(error));
                            }
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = backoff.saturating_mul(2).min(Duration::from_secs(1));
                    }
                    Ok(false) => {
                        loss_reason = "active-bot lease renewal matched no row: another instance holds it, it expired, or a restore is in progress";
                        break (requested_at, Ok(false));
                    }
                    Ok(true) => break (requested_at, Ok(true)),
                }
            };
            if matches!(result, Ok(true)) {
                if !activation.authority_current() {
                    if !activation.is_shutting_down() {
                        loss_reason = "active-bot lease renewal completed too late";
                        lose_lease(&activation);
                    }
                    break;
                }
                last_error = None;
                activation.note_authority(requested_at);
                #[cfg(test)]
                activation.renewal_confirmed.notify_one();
                let generation = db.leased_generation();
                if generation != armed {
                    if let Some(tenant) = &tenant
                        && let Err(error) = tenant.raise_held_writer_epoch().await
                    {
                        if writer_lease_lost(&error) {
                            let _ = db::release_active_bot(&db, activation.instance()).await;
                            loss_reason = "active bot lease is not held";
                            last_error = Some(format!("{error:#}"));
                            lose_lease(&activation);
                        } else {
                            loss_reason = "guild writer epoch raise failed";
                            last_error = Some(format!("{error:#}"));
                            lose_lease(&activation);
                        }
                        break;
                    }
                    armed = generation;
                }
            }
            if !settle_renewal(&activation, &result) {
                if activation.is_shutting_down() {
                    tracing::info!(reason = loss_reason, "active-bot lease renewal stopped");
                }
                break;
            }
        }
        #[cfg(test)]
        {
            *activation
                .renewal_loop_stopped_at
                .lock() = Some(Instant::now());
        }
        if !activation.is_shutting_down() {
            // Cut off Discord work before exiting, even if the task ended after
            // an already-observed cutoff. A running, unleased bot is unhealthy.
            activation.note_lease_lost();
            set_process_ready(false);
            let instance = activation.instance();
            release_held_active_bot_before_exit(&db, instance).await;
            if activation.is_shutting_down() {
                return;
            }
            tracing::error!(
                reason = loss_reason,
                last_error = last_error.as_deref().unwrap_or("none"),
                "active-bot lease lost outside shutdown; exiting for restart"
            );
            (activation.exit_hook)(1);
        }
    }.with_subscriber(dispatch)
}

/// `true` when the confirmed deadline arrives before the next renewal tick.
async fn wait_for_renewal_tick(
    activation: &Activation,
    interval: &mut tokio::time::Interval,
    every: Duration,
) -> bool {
    let tick = interval.tick();
    tokio::pin!(tick);
    let Some(deadline) = activation.authority_deadline() else {
        tick.await;
        return false;
    };
    // A slow claim (or startup work) may leave less than one normal tick.
    // Wake early enough to start a renewal while confirmed authority remains.
    let renew_at = deadline
        .checked_sub(every.saturating_add(RENEW_START_MARGIN))
        .unwrap_or(deadline);
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => true,
        _ = tokio::time::sleep_until(renew_at) => false,
        _ = &mut tick => false,
    }
}

fn lose_lease(activation: &Activation) {
    activation.note_lease_lost();
    set_process_ready(false);
}

async fn release_held_active_bot_before_exit(db: &Db, instance: &str) {
    let release = db::release_active_bot(db, instance);
    match tokio::time::timeout(LEASE_RELEASE_BEFORE_EXIT, release).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!("active-bot lease release before exit failed: {error:#}");
        }
        Err(_) => tracing::warn!("active-bot lease release before exit timed out"),
    }
}

/// One path for a lost lease. `true` means keep renewing.
/// Shutdown leaves cutoff to the notice drain so those notices still send.
fn settle_renewal(activation: &Activation, result: &anyhow::Result<bool>) -> bool {
    if matches!(result, Ok(true)) {
        if activation.recording_cut_off() {
            return false;
        }
        activation.mark_lock_held(true);
        return true;
    }
    if activation.is_shutting_down() {
        return false;
    }
    activation.note_lease_lost();
    set_process_ready(false);
    false
}

pub async fn finish_in_flight(activation: &Activation) {
    let deadline = Instant::now() + HANDOFF_DEADLINE;
    while activation.in_flight() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A missing or short control secret only disables the listener. The lease and
/// moderation do not wait on it.
pub async fn claim_writer_lease(
    secret: &str,
    db: &Db,
    activation: &Arc<Activation>,
    tenant: Option<&crate::tenant::TenantRuntime>,
) -> anyhow::Result<bool> {
    if let Err(error) = jmodguard::control::load_writer_key(secret) {
        tracing::error!("control listener disabled: {error}");
    }
    // Refuse control jobs for this lease term before the claim returns. The
    // listener starts only after this function, and recovery's first read is
    // still ahead of it.
    activation.set_recovery_in_progress(true);
    let previous = db.leased_generation();
    let claimed = match wait_for_writer_lock(db, activation).await {
        Ok(claimed) => claimed,
        Err(error) => {
            activation.set_recovery_in_progress(false);
            return Err(error);
        }
    };
    if !claimed {
        activation.set_recovery_in_progress(false);
        return Ok(false);
    }
    // Renew before any guild-store startup work can consume this claim's
    // authority window. Dropping the handle leaves renewal running.
    let _renewal = spawn_renewal(db.clone(), Arc::clone(activation), tenant.cloned());
    #[cfg(test)]
    {
        let delay = *activation.startup_delay.lock();
        tokio::time::sleep(delay).await;
    }
    if db.leased_generation() != previous
        && let Some(tenant) = tenant
        && let Err(error) = tenant.raise_held_writer_epoch().await
    {
        activation.mark_lock_held(false);
        if writer_lease_lost(&error) {
            let _ = db::release_active_bot(db, activation.instance()).await;
        }
        activation.set_recovery_in_progress(false);
        return Err(error);
    }
    anyhow::ensure!(
        activation.may_record(),
        "active-bot lease expired during startup"
    );
    let db = db.clone();
    let activation = Arc::clone(activation);
    tokio::spawn(async move {
        if let Err(error) = crate::recovery::run(&db, &activation).await {
            tracing::error!("maintenance recovery stopped: {error:#}");
        }
    });
    Ok(true)
}

/// Drain in-flight work, run shutdown notices while recording is still allowed,
/// then clear the lock and cancel in-flight Discord work. Notices stay inside
/// [`HANDOFF_DEADLINE`].
pub async fn drain_for_shutdown_notices(
    activation: &Activation,
    notices: impl std::future::Future<Output = ()> + Send,
) {
    let deadline = Instant::now() + HANDOFF_DEADLINE;
    while activation.in_flight() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if activation.may_record() && !remaining.is_zero() {
        let _ = tokio::time::timeout(remaining, notices).await;
    }
    activation.note_lease_lost();
}

fn fresh_instance() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let value = nanos ^ (tick << 64) ^ (std::process::id() as u128);
    format!("{value:032x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use jmodguard::db::SqlExecutor;
    use std::sync::Arc;

    fn temp_db(label: &str) -> (std::path::PathBuf, Db) {
        let path = std::env::temp_dir().join(format!(
            "active_bot_{label}_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Db::open(&path, 2).unwrap();
        (path, db)
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// Conformance with tests/models/worker-lease-failover.smt2 (1, 3): the local
    /// window is timed from the claim request, so even a claim that returns a
    /// second later ends at least the safety margin before the stored expiry.
    /// A rival whose clock is within the margin cannot claim while this
    /// process still acts.
    #[tokio::test(start_paused = true)]
    async fn smt_worker_lease_failover_local_window_ends_a_margin_before_the_stored_expiry() {
        let ttl_ms = db::ACTIVE_BOT_LEASE_TTL_MS;
        let margin_ms = i64::try_from(LEASE_SAFETY_MARGIN.as_millis()).unwrap();
        let window = Duration::from_millis(u64::try_from(ttl_ms).unwrap()) - LEASE_SAFETY_MARGIN;
        assert!(margin_ms > 0 && margin_ms < ttl_ms);
        assert!(RENEW_EVERY + RENEW_START_MARGIN < window);

        let (path, db) = temp_db("smt_failover");
        let holder = Activation::new();
        *holder.claim_delay.lock() = Duration::from_secs(1);
        let read_floor = holder.now_ms();
        let started = Instant::now();
        assert_eq!(
            poll_writer_lock(&db, &holder).await.unwrap(),
            WriterLockPoll::Ready
        );
        // Measured on the paused Tokio clock that the claim delay advances.
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(1), "the claim delay elapsed");
        let now_after = holder.now_ms();
        let remaining = holder.authority_remaining().expect("claim sets a deadline");
        let row = db
            .with_conn(|conn| db::meta_string_conn(conn, "active_bot_lease"))
            .await
            .unwrap()
            .expect("lease row");
        let expiry: i64 = row
            .rsplit_once(' ')
            .and_then(|(_, expires)| expires.parse().ok())
            .expect("lease expiry");
        assert!(expiry >= read_floor + ttl_ms);
        // The claim delay ran after the request, so it used up authority. On
        // the paused Tokio clock alone: a window timed from completion fails.
        assert!(
            remaining + Duration::from_secs(1) <= window,
            "{remaining:?} left; the one-second claim delay must count against {window:?}"
        );
        // The deadline is the claim request plus the window. The request came
        // after `started`, so at most the elapsed time has been used up.
        assert!(
            remaining + elapsed >= window,
            "{remaining:?} left after {elapsed:?} of a {window:?} window"
        );
        let local_deadline = now_after + i64::try_from(remaining.as_millis()).unwrap();
        assert!(
            local_deadline <= expiry - margin_ms,
            "local deadline {local_deadline} must end {margin_ms} ms before {expiry}"
        );
        drop(db);
        cleanup(&path);
    }

    #[tokio::test(start_paused = true)]
    async fn black_holed_first_renewal_retries_and_extends_the_stored_lease() {
        for window in [Duration::from_secs(15), Duration::from_secs(3)] {
            let (path, db) = temp_db("renew-black-hole");
            let activation = Activation::new();
            activation.set_lease_window(window + Duration::from_secs(1), Duration::from_secs(1));
            assert!(wait_for_writer_lock(&db, &activation).await.unwrap());
            let before = activation.authority_deadline().unwrap();
            let read_lease = || {
                db.with_conn_sync(|conn| db::meta_string_conn(conn, "active_bot_lease"))
                    .unwrap()
                    .unwrap()
            };
            let before_row = read_lease();
            // The existing fault hook leaves the first CAS pending indefinitely.
            // Only the real renewal loop's timeout can reach the SQLite retry.
            activation.stall_next_renewal();
            let renewal = spawn_renewal_every(
                db.clone(),
                Arc::clone(&activation),
                None,
                Duration::from_secs(1),
            );
            let observed = tokio::time::timeout_at(before, async {
                while activation.authority_deadline() == Some(before)
                    && !activation.recording_cut_off()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            renewal.abort();
            let _ = renewal.await;
            assert!(observed.is_ok(), "hung CAS must leave time for a retry");
            // A missed interval tick may run again before this observer wakes.
            assert!(activation.renewal_attempts.load(Ordering::Acquire) >= 2);
            assert!(activation.authority_deadline().unwrap() > before);
            assert!(activation.may_record());
            assert!(!activation.recording_cut_off());
            let after_row = read_lease();
            let expires = |row: &str| row.rsplit_once(' ').unwrap().1.parse::<i64>().unwrap();
            assert!(expires(&after_row) > expires(&before_row));
            drop(db);
            cleanup(&path);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_renewal_error_retries_through_the_activation_loop() {
        // Retain the shorter 20s TTL regression: 5s margin/tick leave a 10s window.
        let (path, db) = temp_db("renew-slow-error");
        let activation = Activation::new();
        activation.set_lease_window(Duration::from_secs(20), LEASE_SAFETY_MARGIN);
        assert!(wait_for_writer_lock(&db, &activation).await.unwrap());
        let before = activation.authority_deadline().unwrap();
        let read_lease = || {
            db.with_conn_sync(|conn| {
                conn.query_row(
                    "SELECT value FROM meta WHERE key='active_bot_lease'",
                    (),
                    |row| Ok(row.get::<String>(0)?),
                )
            })
            .unwrap()
        };
        let before_row = read_lease();
        *activation.renewal_fault_delay.lock() = Duration::from_secs(3);
        activation.fail_next_renewal();
        let began = Instant::now();
        let renewal = spawn_renewal(db.clone(), Arc::clone(&activation), None);
        let observed = tokio::time::timeout(Duration::from_secs(12), async {
            while activation.authority_deadline() == Some(before) && !activation.recording_cut_off()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        renewal.abort();
        let _ = renewal.await;
        observed.unwrap();
        assert!(
            activation.authority_deadline().unwrap() > before,
            "a 3s non-timeout error must retry and extend authority"
        );
        assert!(activation.may_record());
        assert_eq!(activation.renewal_attempts.load(Ordering::Acquire), 2);
        let after_row = read_lease();
        let expires = |row: &str| row.rsplit_once(' ').unwrap().1.parse::<i64>().unwrap();
        assert!(
            expires(&after_row) > expires(&before_row),
            "lease extended durably"
        );
        assert!(began.elapsed() >= RENEW_EVERY + Duration::from_secs(3));
        eprintln!(
            "3s injected transport error; activation loop retried twice; authority and SQLite lease extended"
        );
        drop(db);
        cleanup(&path);
    }

    #[tokio::test(start_paused = true)]
    async fn instant_renewal_errors_have_bounded_backoff_inside_authority() {
        let (path, db) = temp_db("renew-instant-errors");
        let activation = Activation::new();
        assert!(wait_for_writer_lock(&db, &activation).await.unwrap());
        let window = Duration::from_secs(10);
        let deadline = Instant::now() + window;
        activation.authority.lock().horizon = AuthorityHorizon::ConfirmedUntil(deadline);
        activation.fail_next_renewal();
        let retrying = Arc::clone(&activation);
        let faults = tokio::spawn(async move {
            loop {
                retrying.fail_next_renewal();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let began = Instant::now();
        let renewal = spawn_renewal_every(
            db.clone(),
            Arc::clone(&activation),
            None,
            Duration::from_millis(20),
        );
        let finished = tokio::time::timeout(window + Duration::from_secs(1), renewal).await;
        faults.abort();
        let _ = faults.await;
        finished.unwrap().unwrap();
        let attempts = activation.renewal_attempts.load(Ordering::Acquire);
        assert!(
            (9..=12).contains(&attempts),
            "250ms to 1s backoff: {attempts} attempts"
        );
        assert!(
            activation.renewal_stopped_for_authority(),
            "must stop retrying once remaining authority cannot fit the next backoff"
        );
        let stopped_at = activation
            .renewal_loop_stopped_at()
            .expect("renewal loop records when it exits");
        assert!(
            stopped_at.duration_since(began) >= window - Duration::from_secs(2),
            "renewal should run until authority nears expiry"
        );
        assert!(!activation.may_record());
        eprintln!("instant bot errors: {attempts} attempts; authority backoff exhausted");
        drop(db);
        cleanup(&path);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_startup_epoch_raise_keeps_the_lease_held_and_renewing() {
        let _recovery = crate::recovery::recovery_test_lock().lock().await;
        let (path, db) = temp_db("slow-startup");
        let cfg = crate::config::DbConfig {
            path: path.clone(),
            ..Default::default()
        };
        let tenant =
            crate::tenant::TenantRuntime::open(&db, &cfg, &Default::default(), &Default::default())
                .unwrap();
        let activation = Activation::new();
        activation.set_lease_window(Duration::from_secs(20), LEASE_SAFETY_MARGIN);
        // Startup work outlasts this deliberately shorter 15s authority window.
        // Keep the real cadence so concurrent DB tests cannot exhaust a tiny TTL.
        *activation.startup_delay.lock() = Duration::from_secs(16);
        let started = Instant::now();
        assert!(
            claim_writer_lease("", &db, &activation, Some(&tenant))
                .await
                .unwrap()
        );
        assert!(started.elapsed() > Duration::from_secs(15));
        assert!(
            activation.may_record(),
            "startup work outlasting the original authority window must finish with a renewed lease"
        );
        let deadline = activation.authority_deadline().unwrap();
        tokio::time::sleep(RENEW_EVERY + Duration::from_millis(100)).await;
        assert!(activation.authority_deadline().unwrap() > deadline);
        assert!(!activation.recording_cut_off());
        activation.begin_shutdown();
        drop(tenant);
        drop(db);
        crate::tenant::remove_sidecars(&path);
        cleanup(&path);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_core_claim_renews_before_remaining_authority_expires() {
        let (path, db) = temp_db("slow-claim");
        let activation = Activation::new();
        activation.set_lease_window(Duration::from_secs(20), LEASE_SAFETY_MARGIN);
        assert!(wait_for_writer_lock(&db, &activation).await.unwrap());
        tokio::time::advance(Duration::from_secs(12)).await;
        // Model a confirmed claim that spent 12s of its 15s window.
        activation.note_authority(Instant::now() - Duration::from_secs(12));
        let deadline = activation.authority_deadline().unwrap();
        let renewal = spawn_renewal_every(db.clone(), Arc::clone(&activation), None, RENEW_EVERY);
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert!(
            activation.may_record(),
            "a slow claim must renew before its remaining authority expires"
        );
        assert!(activation.authority_deadline().unwrap() > deadline);
        assert!(!activation.recording_cut_off());
        activation.begin_shutdown();
        renewal.abort();
        drop(db);
        cleanup(&path);
    }

    #[tokio::test]
    async fn zero_row_renewal_logs_once_and_exits_without_retry() {
        use crate::logging::persistence_log_tests::CapturedLog;
        use tracing::instrument::WithSubscriber;
        static EXIT_CODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
        for expired in [false, true] {
            EXIT_CODE.store(0, Ordering::Release);
            let (path, db) = temp_db("lease-zero-row");
            let mut activation = Activation::new();
            Arc::get_mut(&mut activation).unwrap().exit_hook = |code| {
                EXIT_CODE.store(code, Ordering::Release);
            };
            assert!(wait_for_writer_lock(&db, &activation).await.unwrap());
            let owner = if expired {
                activation.instance().to_owned()
            } else {
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()
            };
            let expires = if expired { 0 } else { i64::MAX };
            let writer = Db::open(&path, 2).unwrap();
            writer
                .with_conn(move |conn| {
                    let tx = conn.transaction_immediate()?;
                    db::write_meta_string_conn(
                        &tx,
                        "active_bot_lease",
                        &format!("{owner} {expires}"),
                    )?;
                    tx.commit()
                })
                .await
                .unwrap();
            let log = CapturedLog::default();
            let dispatch = log.dispatch();
            let renewal = tracing::dispatcher::with_default(&dispatch, || {
                spawn_renewal_every(
                    db.clone(),
                    Arc::clone(&activation),
                    None,
                    Duration::from_millis(20),
                )
            });
            tokio::time::timeout(Duration::from_secs(2), renewal.with_subscriber(dispatch))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                activation.renewal_attempts.load(Ordering::Acquire),
                1,
                "zero rows must not retry"
            );
            assert!(activation.recording_cut_off());
            assert!(!activation.may_record());
            assert_eq!(EXIT_CODE.load(Ordering::Acquire), 1);
            let text = log.text();
            assert_eq!(
                text.lines().filter(|line| line.contains("ERROR")).count(),
                1,
                "{text}"
            );
            assert_eq!(
                text.lines().count(),
                1,
                "lease loss must not double-log: {text}"
            );
            assert!(text.contains("renewal matched no row: another instance holds it, it expired, or a restore is in progress"));
            if expired {
                let stored = db
                    .with_conn(|conn| db::meta_string_conn(conn, "active_bot_lease"))
                    .await
                    .unwrap();
                assert!(
                    stored.is_none(),
                    "lost-lease exit must release the row before terminating"
                );
            }
            drop(writer);
            drop(db);
            cleanup(&path);
        }
    }

    fn stored_lease_expiry(db: &Db, activation: &Activation) -> i64 {
        let row = db
            .with_conn_sync(|conn| db::meta_string_conn(conn, "active_bot_lease"))
            .unwrap()
            .expect("holder lease row");
        let (owner, expiry) = row.rsplit_once(' ').unwrap();
        assert_eq!(owner, activation.instance());
        expiry.parse().unwrap()
    }

    // Hold a real SQLite writer through the first renewal attempt. The native
    // busy timeout measures wall time, so the contended CAS tests keep this
    // lock for a measured interval after the attempt starts.
    async fn hold_core_writer(
        db: Db,
        hold_after_attempt: Duration,
    ) -> (
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let (locked, began) = tokio::sync::oneshot::channel();
        let (attempted, release) = tokio::sync::oneshot::channel();
        let writer = tokio::spawn(async move {
            db.with_conn(move |conn| {
                let tx = conn.transaction_immediate()?;
                locked.send(()).unwrap();
                release.blocking_recv()?;
                std::thread::sleep(hold_after_attempt);
                tx.commit()
            })
            .await
            .unwrap();
        });
        began.await.unwrap();
        (attempted, writer)
    }

    #[tokio::test(start_paused = true)]
    async fn local_replacement_waits_for_a_crashed_holders_longer_lease() {
        let (path, db) = temp_db("long-takeover");
        let old = Activation::new();
        let replacement = Activation::new();
        // The crashed holder still has 35s on its row: beyond the old local
        // DB-open budget, but within the production lease TTL.
        let now = replacement.now_ms();
        assert!(
            db::claim_active_bot(
                &db,
                old.instance(),
                now - db::ACTIVE_BOT_LEASE_TTL_MS + 35_000,
                old.refuse_flag()
            )
            .await
            .unwrap()
        );
        let result = tokio::time::timeout(
            Duration::from_secs(45),
            wait_for_writer_lock(&db, &replacement),
        )
        .await;
        assert!(result.unwrap().unwrap());
        assert!(replacement.may_record());
        db::release_active_bot(&db, replacement.instance())
            .await
            .unwrap();
        drop(db);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn production_lease_survives_a_seventeen_second_database_stall() {
        let (path, db) = temp_db("production-stall");
        let writer_db = Db::open(&path, 2).unwrap();
        let activation = Activation::new();
        assert!(wait_for_writer_lock(&db, &activation).await.unwrap());
        let before = activation.authority_deadline().unwrap();
        let before_expiry = stored_lease_expiry(&db, &activation);
        let (attempted, writer) =
            hold_core_writer(writer_db, Duration::from_secs(17) - RENEW_EVERY).await;
        let renewal = spawn_renewal(db.clone(), Arc::clone(&activation), None);
        tokio::time::timeout_at(before, activation.renewal_started.notified())
            .await
            .unwrap();
        attempted.send(()).unwrap();
        writer.await.unwrap();
        let recovered = tokio::time::timeout(
            Duration::from_secs(8),
            activation.renewal_confirmed.notified(),
        )
        .await;
        activation.begin_shutdown();
        renewal.abort();
        let _ = renewal.await;
        recovered.unwrap();
        assert!(stored_lease_expiry(&db, &activation) > before_expiry);
        assert!(
            activation.authority_deadline().unwrap() > before,
            "a short primary stall must not exhaust the production lease"
        );
        assert!(!activation.recording_cut_off());
        drop(db);
        cleanup(&path);
    }

    #[tokio::test]
    async fn shutdown_interrupts_the_renewal_backoff() {
        let (path, db) = temp_db("renew-backoff-shutdown");
        let activation = Activation::new();
        assert!(wait_for_writer_lock(&db, &activation).await.unwrap());
        activation.fail_next_renewal();
        tokio::time::pause();
        let renewal = spawn_renewal_every(
            db.clone(),
            Arc::clone(&activation),
            None,
            Duration::from_millis(20),
        );
        // The first attempt fails at once, so the loop is in its 250ms backoff.
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(activation.renewal_attempts.load(Ordering::Acquire), 1);
        activation.begin_shutdown();
        tokio::time::timeout(Duration::from_millis(100), renewal)
            .await
            .expect("shutdown must not wait out the backoff")
            .unwrap();
        assert_eq!(activation.renewal_attempts.load(Ordering::Acquire), 1);
        drop(db);
        cleanup(&path);
    }

    #[tokio::test]
    async fn cas_reply_after_authority_deadline_is_lost_without_extension() {
        use crate::logging::persistence_log_tests::CapturedLog;
        static EXIT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
        static EXIT_DB: Mutex<Option<Db>> = Mutex::new(None);
        // Uniform 1/5 clock scale: TTL 4s, margin 1s, tick 1s.
        // Release a real SQLite writer once CAS starts. Delay delivery of its
        // successful reply until the caller's horizon has passed.
        let (path, db) = temp_db("cas-late");
        let writer_db = Db::open(&path, 2).unwrap();
        *EXIT_DB.lock() = Some(db.clone());
        let mut activation = Activation::new();
        Arc::get_mut(&mut activation).unwrap().exit_hook = |code| {
            let db = EXIT_DB.lock().take().expect("one fatal exit");
            assert!(
                db.with_conn_sync(|conn| db::meta_string_conn(conn, "active_bot_lease"))
                    .unwrap()
                    .is_none(),
                "the lease row must be released before the exit"
            );
            EXIT.store(code, Ordering::Release);
        };
        activation.set_lease_window(Duration::from_secs(4), Duration::from_secs(1));
        assert!(wait_for_writer_lock(&db, &activation).await.unwrap());
        let before = activation.authority_deadline().unwrap();
        let before_expiry = stored_lease_expiry(&db, &activation);
        let (release, writer) = hold_core_writer(writer_db, Duration::ZERO).await;
        let log = CapturedLog::default();
        let renewal = tracing::dispatcher::with_default(&log.dispatch(), || {
            renewal_loop(
                db.clone(),
                Arc::clone(&activation),
                None,
                Duration::from_secs(1),
            )
        });
        tokio::pin!(renewal);
        tokio::select! {
            _ = &mut renewal => panic!("renewal stopped before the CAS"),
            started = tokio::time::timeout(Duration::from_secs(5), activation.renewal_started.notified()) => started.unwrap(),
        }
        tokio::time::pause();

        // With the writer still locked, register a waker on the pending CAS.
        // Suspend this current-thread dispatcher until the database worker
        // wakes it. Its timers cannot run during the blocking receive.
        struct CasReady(std::sync::mpsc::Sender<()>);
        impl std::task::Wake for CasReady {
            fn wake(self: Arc<Self>) {
                let _ = self.0.send(());
            }
        }
        let (wake, ready) = std::sync::mpsc::channel();
        let waker = std::task::Waker::from(Arc::new(CasReady(wake)));
        assert!(
            renewal
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&waker))
                .is_pending()
        );
        release.send(()).unwrap();
        ready
            .recv_timeout(Duration::from_secs(2))
            .expect("committed CAS reply");
        assert!(stored_lease_expiry(&db, &activation) > before_expiry);
        // The same production future next polls with both a ready CAS and an
        // elapsed attempt timer, past its original authority horizon.
        tokio::time::advance(
            activation.authority_remaining().unwrap() + Duration::from_millis(100),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), renewal)
            .await
            .unwrap();
        writer.await.unwrap();
        assert_eq!(activation.authority_deadline(), Some(before));
        assert!(!activation.may_record());
        assert!(activation.recording_cut_off());
        assert_eq!(EXIT.load(Ordering::Acquire), 1);
        assert_eq!(
            activation.renewal_attempts.load(Ordering::Acquire),
            1,
            "late CAS is never retried"
        );
        let text = log.text();
        assert!(
            text.contains("reason=\"active-bot lease renewal completed too late\""),
            "{text}"
        );
        assert_eq!(
            text.lines().filter(|line| line.contains("ERROR")).count(),
            1
        );
        drop(db);
        cleanup(&path);
    }
}
