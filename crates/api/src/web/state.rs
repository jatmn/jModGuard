//! API-owned dashboard state without moderation or compiled guild caches.
//! Discord mutations are admitted to the bot queue; this state has no bot token/client.
use super::GuildList;
use super::display_cache::DisplayCache;
use super::oauth::{DiscordUser, OAuthClient};
use crate::config::ApiProcessConfig;
use crate::db::{self, Db};
use anyhow::{Context as _, Result};
use axum::body::Bytes;
use dashmap::DashMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfigObservation {
    version: u64,
    revision: String,
}

impl ConfigObservation {
    fn from_primary(primary: db::VersionState) -> Self {
        Self {
            version: primary.config,
            revision: primary.config_revision,
        }
    }

    fn observe_primary(&mut self, primary: db::VersionState) -> bool {
        let next = Self::from_primary(primary);
        let changed = *self != next;
        *self = next;
        changed
    }
}

/// One user's role IDs in one guild, when Discord returned them, and the
/// access epoch read before that request.
pub(super) type MemberRolesSlot = Option<(Instant, Vec<u64>, i64)>;
type MemberRolesCache =
    std::collections::HashMap<(u64, u64), Arc<tokio::sync::Mutex<MemberRolesSlot>>>;

/// How long one analytics summary is served without rereading the database.
pub const ANALYTICS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
/// Most cached analytics summaries kept at once (memberships x ranges).
const ANALYTICS_CACHE_MAX: usize = 256;
/// Guild ID, membership ID and range in days.
pub type AnalyticsCacheKey = (i64, String, i64);

#[derive(Clone)]
pub(super) enum AnalyticsLoadResult {
    Response(Bytes),
    Unavailable,
}

type AnalyticsLoads =
    std::sync::Mutex<HashMap<AnalyticsCacheKey, watch::Sender<Option<AnalyticsLoadResult>>>>;

pub(super) enum AnalyticsLoad<'a> {
    Leader(AnalyticsLoadGuard<'a>),
    Follower(watch::Receiver<Option<AnalyticsLoadResult>>),
    Independent,
}

/// Owns one registration until its request completes or is cancelled.
pub(super) struct AnalyticsLoadGuard<'a> {
    loads: &'a AnalyticsLoads,
    key: Option<&'a AnalyticsCacheKey>,
}

impl AnalyticsLoadGuard<'_> {
    pub(super) fn publish_response(mut self, body: &Bytes) {
        // Removing the registration first keeps new subscribers from missing
        // the response between the count and the publish.
        if let Some(sender) = self.take_sender()
            && sender.receiver_count() > 0
        {
            sender.send_replace(Some(AnalyticsLoadResult::Response(body.clone())));
        }
    }

    pub(super) fn unavailable(mut self) {
        if let Some(sender) = self.take_sender() {
            sender.send_replace(Some(AnalyticsLoadResult::Unavailable));
        }
    }

    fn take_sender(&mut self) -> Option<watch::Sender<Option<AnalyticsLoadResult>>> {
        let key = self.key.take()?;
        self.loads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
    }
}

impl Drop for AnalyticsLoadGuard<'_> {
    fn drop(&mut self) {
        // Closing an unfinished channel lets waiting requests retry.
        drop(self.take_sender());
    }
}

/// Short-lived encoded analytics responses per membership. Display data only: every
/// request still authorizes the user and captures the active membership before
/// a lookup, and a different membership never shares an entry.
#[derive(Default)]
pub struct AnalyticsCache {
    entries: std::sync::Mutex<std::collections::HashMap<AnalyticsCacheKey, (Instant, Bytes)>>,
    loads: AnalyticsLoads,
}

impl AnalyticsCache {
    #[cfg(test)]
    pub(super) fn expire_for_test(&self, key: &AnalyticsCacheKey) {
        self.entries.lock().unwrap().get_mut(key).unwrap().0 -= ANALYTICS_CACHE_TTL;
    }

    pub fn get(&self, key: &AnalyticsCacheKey, now: Instant) -> Option<Bytes> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(key)
            .filter(|(at, _)| now.saturating_duration_since(*at) < ANALYTICS_CACHE_TTL)
            .map(|(_, body)| body.clone())
    }

    pub(super) fn join_load<'a>(&'a self, key: &'a AnalyticsCacheKey) -> AnalyticsLoad<'a> {
        let mut loads = self.loads.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sender) = loads.get(key) {
            return AnalyticsLoad::Follower(sender.subscribe());
        }
        if loads.len() >= ANALYTICS_CACHE_MAX {
            // Unregistered keys can still complete independently when full.
            return AnalyticsLoad::Independent;
        }
        let (sender, _) = watch::channel(None);
        loads.insert(key.clone(), sender);
        AnalyticsLoad::Leader(AnalyticsLoadGuard {
            loads: &self.loads,
            key: Some(key),
        })
    }

    pub fn put(&self, key: AnalyticsCacheKey, body: Bytes, now: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= ANALYTICS_CACHE_MAX && !entries.contains_key(&key) {
            entries.retain(|_, (at, _)| now.saturating_duration_since(*at) < ANALYTICS_CACHE_TTL);
            // Admitting a new key costs only the oldest fresh summary.
            if entries.len() >= ANALYTICS_CACHE_MAX
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(oldest, _)| oldest.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(key, (now, body));
    }

    pub fn prune(&self, now: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, (at, _)| now.saturating_duration_since(*at) < ANALYTICS_CACHE_TTL);
        if entries.capacity() > entries.len().saturating_mul(4).max(32) {
            entries.shrink_to_fit();
        }
    }
}

#[cfg(test)]
mod analytics_cache_tests {
    use super::*;

    #[test]
    fn analytics_loads_are_bounded_and_released_when_their_request_ends() {
        let cache = AnalyticsCache::default();
        let keys: Vec<_> = (0..=ANALYTICS_CACHE_MAX as i64)
            .map(|guild| (guild, "membership".to_owned(), 7))
            .collect();
        let leaders: Vec<_> = keys[..ANALYTICS_CACHE_MAX]
            .iter()
            .map(|key| match cache.join_load(key) {
                AnalyticsLoad::Leader(leader) => leader,
                _ => panic!("new keys must lead while registry slots are available"),
            })
            .collect();
        assert!(matches!(
            cache.join_load(&keys[0]),
            AnalyticsLoad::Follower(_)
        ));
        assert!(matches!(
            cache.join_load(&keys[ANALYTICS_CACHE_MAX]),
            AnalyticsLoad::Independent
        ));
        drop(leaders);
        assert!(cache.loads.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn analytics_cache_expires_and_stays_bounded() {
        let cache = AnalyticsCache::default();
        let start = tokio::time::Instant::now().into_std();
        let key = |guild: i64, days: i64| (guild, "membership".to_owned(), days);
        let body = Bytes::from(vec![b'7']);
        cache.put(key(1, 7), body.clone(), start);
        let held = cache.get(&key(1, 7), start).unwrap();
        assert_eq!(held, body);
        assert_eq!(held.as_ptr(), body.as_ptr(), "hits share the encoded bytes");
        drop(body);
        assert_eq!(
            cache.get(&key(1, 30), start),
            None,
            "ranges never share an entry"
        );
        assert_eq!(cache.get(&(1, "other".to_owned(), 7), start), None);
        let later = start + ANALYTICS_CACHE_TTL;
        assert_eq!(
            cache.get(&key(1, 7), later),
            None,
            "entries expire after the TTL"
        );
        // Filling past the bound drops expired entries first, then one summary.
        for guild in 0..ANALYTICS_CACHE_MAX as i64 {
            cache.put(key(guild + 10, 30), Bytes::from_static(b"null"), later);
        }
        let new = Bytes::from_static(br#""new""#);
        cache.put(key(5, 90), new.clone(), later);
        assert!(cache.entries.lock().unwrap().len() <= ANALYTICS_CACHE_MAX);
        assert_eq!(cache.get(&key(5, 90), later), Some(new));
        assert!(!cache.entries.lock().unwrap().contains_key(&key(1, 7)));
        assert_eq!(held.as_ref(), b"7", "eviction keeps active responses valid");
    }

    fn full_cache(start: Instant) -> (AnalyticsCache, Vec<AnalyticsCacheKey>) {
        let cache = AnalyticsCache::default();
        let keys: Vec<_> = (0..ANALYTICS_CACHE_MAX as i64)
            .map(|guild| (guild, "membership".to_owned(), 7))
            .collect();
        for (offset, key) in keys.iter().enumerate() {
            let at = start + std::time::Duration::from_millis(offset as u64);
            cache.put(key.clone(), Bytes::from(key.0.to_string()), at);
        }
        (cache, keys)
    }

    fn hits(cache: &AnalyticsCache, keys: &[AnalyticsCacheKey], now: Instant) -> usize {
        keys.iter()
            .filter(|key| cache.get(key, now) == Some(Bytes::from(key.0.to_string())))
            .count()
    }

    #[tokio::test(start_paused = true)]
    async fn full_analytics_cache_replaces_an_existing_key_in_place() {
        let start = tokio::time::Instant::now().into_std();
        let (cache, keys) = full_cache(start);
        let now = start + std::time::Duration::from_secs(1);
        let replaced = Bytes::from_static(b"replaced");
        cache.put(keys[0].clone(), replaced.clone(), now);
        assert_eq!(cache.get(&keys[0], now), Some(replaced));
        assert_eq!(hits(&cache, &keys[1..], now), ANALYTICS_CACHE_MAX - 1);
        assert_eq!(cache.entries.lock().unwrap().len(), ANALYTICS_CACHE_MAX);
    }

    #[tokio::test(start_paused = true)]
    async fn full_analytics_cache_admits_a_new_key_by_evicting_one_fresh_summary() {
        let start = tokio::time::Instant::now().into_std();
        let (cache, keys) = full_cache(start);
        let now = start + std::time::Duration::from_secs(1);
        let new = (-1, "membership".to_owned(), 7);
        cache.put(new.clone(), Bytes::from_static(b"new"), now);
        assert_eq!(cache.get(&new, now), Some(Bytes::from_static(b"new")));
        assert_eq!(hits(&cache, &keys, now), ANALYTICS_CACHE_MAX - 1);
        assert_eq!(cache.get(&keys[0], now), None, "the oldest summary leaves");
        assert_eq!(cache.entries.lock().unwrap().len(), ANALYTICS_CACHE_MAX);
    }

    #[tokio::test(start_paused = true)]
    async fn full_analytics_cache_evicts_expired_summaries_before_fresh_ones() {
        let start = tokio::time::Instant::now().into_std();
        let (cache, keys) = full_cache(start);
        // The first two summaries expire; every later one is still fresh.
        let now = start + ANALYTICS_CACHE_TTL + std::time::Duration::from_millis(1);
        let new = (-1, "membership".to_owned(), 7);
        cache.put(new.clone(), Bytes::from_static(b"new"), now);
        assert_eq!(cache.get(&new, now), Some(Bytes::from_static(b"new")));
        assert_eq!(hits(&cache, &keys[2..], now), ANALYTICS_CACHE_MAX - 2);
        let entries = cache.entries.lock().unwrap();
        assert_eq!(entries.len(), ANALYTICS_CACHE_MAX - 1);
        assert!(!entries.contains_key(&keys[0]) && !entries.contains_key(&keys[1]));
    }
}

/// Dashboard state cannot run the moderation engine.
/// ```compile_fail
/// fn moderation(state: &jmodguard_api::web::state::ApiState) {
///     let _ = &state.automod;
/// }
/// ```
pub struct ApiState {
    pub db: Db,
    pub tenant: crate::tenant::TenantRuntime,
    pub cfg: Arc<ApiProcessConfig>,
    pub oauth: Arc<OAuthClient>,
    writer: Option<jmodguard::control::WriterLink>,
    /// Display caches only. Authorization must refresh the guild list.
    pub(super) guild_cache: DisplayCache<GuildList>,
    pub(super) auth_sessions:
        DashMap<tower_sessions::session::Id, Arc<tokio::sync::Mutex<super::SessionAuth>>>,
    // One small ID/timestamp per retirement, bounded by sign-outs/rotations
    // within the tombstone lifetime. This must share the session store's lifetime:
    // if a persistent store is added, persist tombstones there or clear it on startup.
    pub(super) retired_auth_sessions: DashMap<tower_sessions::session::Id, Instant>,
    pub(super) auth_sessions_swept_at: std::sync::Mutex<Option<Instant>>,
    pub(super) user_cache: DisplayCache<DiscordUser>,
    /// Discord role IDs per (user, guild) for Web UI access roles. Each slot is
    /// filled by one request at a time, expires after `MEMBER_ROLES_TTL` and is
    /// dropped early by a newer gateway access mark for that user or guild.
    pub(super) member_roles: std::sync::Mutex<MemberRolesCache>,
    pub preview: DashMap<String, crate::web::preview::PreviewGrant>,
    pub usage_cache: crate::web::usage::UsageCache,
    pub backups: crate::web::backups::BackupManager,
    pub(super) bunny_costs: super::bunny_costs::Cache,
    pub resource_cache: crate::web::resources::ResourceCache,
    pub analytics_cache: AnalyticsCache,
    config_observation: tokio::sync::Mutex<ConfigObservation>,
    /// Replaces the in-memory session store for one `web::router` build.
    session_store: std::sync::Mutex<Option<tower_sessions::MemoryStore>>,
    /// Live in-memory session store handle for periodic expired-session eviction.
    active_session_store: std::sync::Mutex<Option<tower_sessions::MemoryStore>>,
    caches_swept_at: std::sync::Mutex<Option<Instant>>,
}

fn open_writer_link(cfg: &ApiProcessConfig) -> Option<jmodguard::control::WriterLink> {
    if cfg.bot.control_target.is_empty() {
        return None;
    }
    jmodguard::control::try_writer_link(&cfg.bot.control_target, cfg.bot.control_secret.as_str())
        .ok()
        .flatten()
}

impl ApiState {
    pub fn new(cfg: ApiProcessConfig, db: Db) -> Result<Arc<Self>> {
        let oauth = OAuthClient::from_config(&cfg)?;
        Self::with_oauth(cfg, db, oauth)
    }

    pub(super) fn with_oauth(
        cfg: ApiProcessConfig,
        db: Db,
        oauth: OAuthClient,
    ) -> Result<Arc<Self>> {
        match super::discord_retry::load_deadlines(&db) {
            Ok(deadlines) => oauth.restore_deadlines(deadlines),
            Err(error) => {
                tracing::warn!("discord retry deadlines were not loaded: {error:#}");
            }
        }
        oauth.attach_retry_store(db.clone());
        let writer = if db.is_read_only() {
            open_writer_link(&cfg).inspect(|link| oauth.attach_writer(link.clone()))
        } else {
            None
        };
        let oauth = Arc::new(oauth);
        let primed =
            db::get_primary_versions_sync(&db).context("failed to prime API config observation")?;
        db.require_config_version(primed.config);
        let tenant =
            crate::tenant::TenantRuntime::open(&db, &cfg.db, &cfg.guild_stores, &cfg.evidence)?;
        Ok(Arc::new(Self {
            db,
            tenant,
            cfg: Arc::new(cfg),
            oauth,
            writer,
            guild_cache: DisplayCache::guild_lists(),
            auth_sessions: DashMap::with_shard_amount(8),
            retired_auth_sessions: DashMap::with_shard_amount(8),
            auth_sessions_swept_at: std::sync::Mutex::new(None),
            user_cache: DisplayCache::profiles(),
            member_roles: std::sync::Mutex::new(std::collections::HashMap::new()),
            preview: DashMap::with_shard_amount(8),
            usage_cache: crate::web::usage::UsageCache::default(),
            backups: crate::web::backups::BackupManager::default(),
            bunny_costs: super::bunny_costs::Cache::default(),
            resource_cache: crate::web::resources::ResourceCache::default(),
            analytics_cache: AnalyticsCache::default(),
            config_observation: tokio::sync::Mutex::new(ConfigObservation::from_primary(primed)),
            session_store: std::sync::Mutex::new(None),
            active_session_store: std::sync::Mutex::new(None),
            caches_swept_at: std::sync::Mutex::new(None),
        }))
    }

    pub(crate) fn set_active_session_store(&self, store: tower_sessions::MemoryStore) {
        *self
            .active_session_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(store);
    }

    /// Periodically reclaims expired sessions and bounded in-memory caches so
    /// idle periods do not retain stale heap allocations indefinitely.
    pub async fn sweep_caches(&self) {
        let now = Instant::now();
        {
            let Ok(mut swept_at) = self.caches_swept_at.try_lock() else {
                return;
            };
            if swept_at.is_some_and(|at| {
                now.saturating_duration_since(at) < super::AUTH_SESSION_SWEEP_INTERVAL
            }) {
                return;
            }
            *swept_at = Some(now);
        }
        self.sweep_auth_sessions(now);
        if self.retired_auth_sessions.capacity()
            > self.retired_auth_sessions.len().saturating_mul(4).max(64)
        {
            self.retired_auth_sessions.shrink_to_fit();
        }
        if self.auth_sessions.capacity() > self.auth_sessions.len().saturating_mul(4).max(64) {
            self.auth_sessions.shrink_to_fit();
        }
        {
            let mut roles = self
                .member_roles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            roles.retain(|_, slot| {
                if Arc::strong_count(slot) != 1 {
                    return true;
                }
                let Ok(guard) = slot.try_lock() else {
                    return true;
                };
                guard.as_ref().is_some_and(|(at, _, _)| {
                    now.saturating_duration_since(*at) < super::MEMBER_ROLES_TTL
                })
            });
            if roles.capacity() > roles.len().saturating_mul(4).max(64) {
                roles.shrink_to_fit();
            }
        }
        self.analytics_cache.prune(now);
        super::preview::prune_expired_in(self, now);
        self.usage_cache.prune().await;
        self.oauth.prune_cooldowns();
        let store = self
            .active_session_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(store) = store {
            super::resources::evict_expired_sessions(&store).await;
        }
    }

    /// Called on authentication before insertion; no task or store I/O is needed.
    /// Inactivity uses the same bound as the session cookie. A request owning an
    /// Arc (including one queued on the mutex) cannot lose its single-flight owner.
    pub(super) fn sweep_auth_sessions(&self, now: Instant) {
        let Ok(mut swept_at) = self.auth_sessions_swept_at.try_lock() else {
            return;
        };
        if swept_at.is_some_and(|at| {
            now.saturating_duration_since(at) < super::AUTH_SESSION_SWEEP_INTERVAL
        }) {
            return;
        }
        *swept_at = Some(now);
        self.retired_auth_sessions.retain(|_, retired_at| {
            now.saturating_duration_since(*retired_at) < super::AUTH_SESSION_TOMBSTONE_TTL
        });
        self.auth_sessions.retain(|_, entry| {
            if Arc::strong_count(entry) != 1 {
                return true;
            }
            let Ok(mut auth) = entry.try_lock() else {
                return true;
            };
            let expired = auth.expired(now);
            if expired {
                auth.retire();
            }
            !expired
        });
    }

    /// Logout and successful OAuth callbacks retire before deleting/rotating
    /// the store record. Wait for refresh to finish; never split its coordinator.
    pub(super) async fn retire_auth_session(
        &self,
        session: &tower_sessions::Session,
    ) -> Result<()> {
        let cookie_id = session.id();
        // Loading clears an unknown cookie ID. A coordinator can still belong
        // to a real session whose store row was deleted by another request.
        session.get::<u64>(super::SESSION_USER).await?;
        let id = session
            .id()
            .or_else(|| cookie_id.filter(|id| self.auth_sessions.contains_key(id)));
        let Some(id) = id else { return Ok(()) };
        // Fence even independently hydrated handles that never acquired an Arc.
        self.retired_auth_sessions
            .entry(id)
            .or_insert_with(Instant::now);
        let Some(entry) = self
            .auth_sessions
            .get(&id)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return Ok(());
        };
        let mut auth = entry.lock().await;
        auth.retire();
        self.auth_sessions
            .remove_if(&id, |_, current| Arc::ptr_eq(current, &entry));
        Ok(())
    }

    /// Use this store for the next `web::router` build. Production leaves it empty.
    pub fn install_session_store(&self, store: tower_sessions::MemoryStore) {
        *self
            .session_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(store);
    }

    pub(crate) fn take_session_store(&self) -> Option<tower_sessions::MemoryStore> {
        self.session_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// API requests load config from the DB directly; no compiled bot cache is
    /// needed. Preserve the read floor and primary-confirmed rollback behavior.
    pub async fn poll_config_version(&self) -> Result<bool> {
        let mut previous = self.config_observation.lock().await;
        let remote = db::poll_version_state(&self.db).await?;
        if remote.config == previous.version
            && remote.config_revision == previous.revision
            && remote.config >= self.db.required_config_version()
        {
            return Ok(false);
        }
        let floor = previous.version.max(self.db.required_config_version());
        let generation = self.db.config_write_generation();
        let primary = db::get_primary_versions(&self.db).await?;
        Ok(self.reconcile_primary(&mut previous, primary, floor, generation))
    }

    fn reconcile_primary(
        &self,
        previous: &mut ConfigObservation,
        primary: db::VersionState,
        floor: u64,
        generation: u64,
    ) -> bool {
        if !self
            .db
            .rebaseline_required_config_version(floor, primary.config, generation)
        {
            return false;
        }
        self.db.require_config_version(primary.config);
        previous.observe_primary(primary)
    }

    pub async fn commit(&self, op: db::ControlOp) -> Result<db::ControlReply> {
        self.commit_actor(0, op).await
    }

    pub(super) fn has_writer(&self) -> bool {
        self.writer.is_some()
    }

    pub(super) async fn server_enrollment_removal_supported(&self) -> bool {
        if !self.db.is_read_only() {
            return true;
        }
        match &self.writer {
            Some(writer) => writer.supports_server_enrollment_removal().await,
            None => false,
        }
    }

    pub async fn commit_actor(
        &self,
        actor_user_id: i64,
        op: db::ControlOp,
    ) -> Result<db::ControlReply> {
        if self.db.is_read_only() {
            let Some(writer) = self.writer.clone() else {
                anyhow::bail!("{}", jmodguard::control::CONTROL_LINK_UNAVAILABLE);
            };
            if let Some(save) = super::save::current() {
                return match writer
                    .submit_save(op, actor_user_id, &save.id, save.lookup)
                    .await?
                {
                    db::ControlReply::StillWaiting => Err(super::save::SaveError::Pending.into()),
                    db::ControlReply::Failed {
                        code: Some(code), ..
                    } if code == "save_unknown" => Err(super::save::SaveError::Unknown.into()),
                    db::ControlReply::Failed {
                        code: Some(code), ..
                    } if code == "save_expired" => Err(super::save::SaveError::Expired.into()),
                    reply => Ok(reply),
                };
            }
            writer.submit(op, actor_user_id).await
        } else {
            if super::save::current().is_some_and(|save| save.lookup) {
                return Err(super::save::SaveError::Unknown.into());
            }
            db::apply_control_as(&self.db, Some(&self.tenant), op, None, actor_user_id).await
        }
    }

    pub async fn commit_json(&self, op: db::ControlOp) -> Result<(bool, serde_json::Value)> {
        self.commit_json_actor(0, op).await
    }

    pub async fn commit_json_actor(
        &self,
        actor_user_id: i64,
        op: db::ControlOp,
    ) -> Result<(bool, serde_json::Value)> {
        match self.commit_actor(actor_user_id, op).await? {
            db::ControlReply::Saved { body } => Ok((false, body)),
            db::ControlReply::Unchanged { body } => Ok((true, body)),
            db::ControlReply::Waiting => anyhow::bail!("waiting"),
            db::ControlReply::Busy => anyhow::bail!("busy"),
            db::ControlReply::StillWaiting => {
                anyhow::bail!("{}", jmodguard::control::OUTCOME_UNKNOWN)
            }
            db::ControlReply::Failed { message, code } => {
                Err(jmodguard::control::failure_error(message, code.as_deref()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        writer: Db,
        api: Arc<ApiState>,
        path: std::path::PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jmodguard_api_state_{:032x}.db",
                rand::random::<u128>()
            ));
            let writer = Db::open(&path, 2).unwrap();
            let mut cfg = ApiProcessConfig::default();
            cfg.db.path = path.clone();
            cfg.db.pool_size = 2;
            let mut opts = cfg.db_open_options();
            // This fixture writes on the API pool to prove generation floors.
            // Production `db_open_options` stays read-only.
            opts.read_only = false;
            let db = Db::open_with(opts).unwrap();
            let api = ApiState::new(cfg, db).unwrap();
            Self { writer, api, path }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
            crate::tenant::remove_sidecars(&self.path);
        }
    }
    async fn prefix(db: &Db, value: &str) {
        db::patch_settings(db, 7, Some(Some(value.into())), None, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn api_observes_first_cross_process_write_without_bot_cache() {
        let f = Fixture::new();
        let baseline = f.api.db.required_config_version();
        assert!(!f.api.poll_config_version().await.unwrap());
        prefix(&f.writer, "updated").await;
        assert!(f.api.poll_config_version().await.unwrap());
        assert_eq!(f.api.db.required_config_version(), baseline + 1);
        assert_eq!(
            db::get_settings(&f.api.db, 7).await.unwrap().prefix,
            "updated"
        );
        assert!(!f.api.poll_config_version().await.unwrap());
    }

    #[tokio::test]
    async fn api_confirms_counter_reuse_and_rollback_against_primary() {
        let f = Fixture::new();
        let baseline = f.api.db.required_config_version();
        prefix(&f.writer, "different-lineage").await;
        f.writer
            .with_conn(move |conn| {
                let tx = conn.transaction_immediate()?;
                tx.execute_batch_bounded(
                    &format!("UPDATE meta SET value='{baseline}' WHERE key='config_version'"),
                    64 * 1024 * 1024,
                )?;
                tx.commit()
            })
            .await
            .unwrap();
        assert!(
            f.api.poll_config_version().await.unwrap(),
            "same counter, different revision"
        );
        assert_eq!(f.api.db.required_config_version(), baseline);
        prefix(&f.writer, "advance").await;
        assert!(f.api.poll_config_version().await.unwrap());
        assert!(f.api.db.required_config_version() > baseline);
        f.writer.with_conn(move |conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded(&format!("UPDATE meta SET value='{baseline}' WHERE key='config_version'; UPDATE meta SET value='restored-revision' WHERE key='config_revision'"), 64 * 1024 * 1024)?;
            tx.commit()
        }).await.unwrap();
        assert!(f.api.poll_config_version().await.unwrap());
        assert_eq!(f.api.db.required_config_version(), baseline);
        assert_eq!(
            f.api.config_observation.lock().await.revision,
            "restored-revision"
        );
    }

    #[tokio::test]
    async fn api_rejects_snapshot_that_precedes_a_concurrent_local_write() {
        let f = Fixture::new();
        let primary = db::get_primary_versions(&f.api.db).await.unwrap();
        let floor = f.api.db.required_config_version();
        let generation = f.api.db.config_write_generation();
        prefix(&f.api.db, "committed-during-read").await;
        let mut previous = f.api.config_observation.lock().await;
        let before = previous.clone();
        assert!(
            !f.api
                .reconcile_primary(&mut previous, primary, floor, generation)
        );
        assert_eq!(*previous, before);
        assert!(f.api.db.required_config_version() > floor);
        drop(previous);
        assert!(f.api.poll_config_version().await.unwrap());
        assert_eq!(
            db::get_settings(&f.api.db, 7).await.unwrap().prefix,
            "committed-during-read"
        );
    }
}
