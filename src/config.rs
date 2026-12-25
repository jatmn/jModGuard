use anyhow::{Context as _, Result};
use serde::Deserialize;
use std::env;
use std::path::PathBuf;

use crate::db::{DbOpenOptions, MAX_RETENTION_DAYS};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
// Private loader adapter; runtime constructors accept only a process configuration.
struct Config {
    pub actions: crate::bot_actions::Limits,
    pub action_worker: ActionWorkerConfig,
    pub member_sync: MemberSyncConfig,
    pub enrollment: EnrollmentConfig,
    pub image_spam: crate::image_spam::Limits,
    pub discord: DiscordConfig,
    pub db: DbConfig,
    pub guild_stores: GuildStoresConfig,
    pub evidence: EvidenceConfig,
    pub web: WebConfig,
    pub legal: LegalConfig,
    pub bot: BotConfig,
    pub log: LogConfig,
}

#[derive(Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct DiscordConfig {
    pub token: String,
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct DbConfig {
    pub path: PathBuf,
    /// Remote libSQL URL. Empty = local SQLite file at `path`.
    pub url: String,
    /// Access token for remote DB (never send to the browser).
    pub token: String,
    pub pool_size: u32,
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    pub bind: String,
    pub base_url: String,
    pub oauth_client_id: String,
    pub oauth_client_secret: String,
    /// Extra browser origins allowed to call the API with credentials (CDN SPA).
    /// Empty = same-origin only (no CORS layer). Env: `JMODGUARD_CORS_ORIGINS`
    /// (comma-separated).
    pub cors_origins: Vec<String>,
    pub hosting_estimate: HostingEstimateConfig,
}

/// Local block and USD estimate settings for the owner resource view.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HostingEstimateConfig {
    pub enabled: bool,
    /// Operator declaration that the sampled Bot and API scopes are disjoint.
    /// Applies only when both identities are present and ancestry is inconclusive.
    pub assume_disjoint_cgroups: bool,
    pub memory_usd_per_block_hour: f64,
    pub cpu_usd_per_core_hour: f64,
}

// Local 64 MiB block assumption and default rates from issue #782 (2026-11-24).
impl HostingEstimateConfig {
    pub const MEMORY_BLOCK_MIB: u64 = 64;

    fn apply_env(&mut self) -> Result<()> {
        if let Some(raw) = nonempty_env("JMODGUARD_HOSTING_ESTIMATE") {
            *self = serde_json::from_str(&raw)
                .context("JMODGUARD_HOSTING_ESTIMATE must be a hosting estimate JSON object")?;
        }
        anyhow::ensure!(
            [self.memory_usd_per_block_hour, self.cpu_usd_per_core_hour]
                .into_iter()
                .all(|price| price.is_finite() && price >= 0.0),
            "hosting estimate prices must be finite and nonnegative"
        );
        Ok(())
    }
}

impl Default for HostingEstimateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            assume_disjoint_cgroups: false,
            memory_usd_per_block_hour: 0.005 / 16.0,
            cpu_usd_per_core_hour: 0.02,
        }
    }
}

/// Operator-supplied public policy details. These fields are published by the API.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LegalConfig {
    pub operator_name: String,
    pub privacy_contact: String,
    pub deletion_instructions: String,
    pub subprocessors: Vec<String>,
    pub jurisdiction: String,
    pub effective_date: String,
}

impl std::fmt::Debug for DiscordConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordConfig")
            .field("token", &"<redacted>")
            .finish()
    }
}

impl std::fmt::Debug for DbConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbConfig")
            .field("path", &self.path)
            .field("url", &"<redacted>")
            .field("token", &"<redacted>")
            .field("pool_size", &self.pool_size)
            .finish()
    }
}

impl std::fmt::Debug for WebConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebConfig")
            .field("bind", &self.bind)
            .field("base_url", &self.base_url)
            .field("oauth_client_id", &self.oauth_client_id)
            .field("oauth_client_secret", &"<redacted>")
            .field("cors_origins", &self.cors_origins)
            .field("hosting_estimate", &self.hosting_estimate)
            .finish()
    }
}

impl DbConfig {
    /// Remote diagnostics never include credentials, paths, queries or fragments.
    pub fn log_label(&self) -> String {
        if self.url.is_empty() {
            return self.path.display().to_string();
        }
        match url::Url::parse(&self.url) {
            Ok(url) => match url.host_str() {
                Some(host) => format!("{}://{host}", url.scheme()),
                None => "<remote database>".into(),
            },
            Err(_) => "<invalid remote database URL>".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BotConfig {
    pub default_prefix: String,
    pub owner_id: u64,
    /// Deprecated. Only used for the legacy database settings fallback.
    pub retention_days: Option<u32>,
    pub status: String,
    /// Public Web UI URL linked from `!about`. Empty or non-public URLs are not shown.
    pub about_webui_url: String,
    /// Optional operator line about this instance, shown by `!about`.
    pub about_instance: String,
    /// How often the bot polls durable `config_version` for cross-process cache invalidation.
    pub config_poll_secs: u64,
    /// Automatically retain eligible guild messages unless explicitly disabled.
    pub message_capture_enabled: bool,
    /// Bot control listener. Not the public health or web bind.
    pub control_bind: String,
    /// API dial target for the control link. No default. Empty disables writes.
    pub control_target: String,
    /// Bot-launcher listener for paired-upgrade steps and owner upgrade recovery.
    pub launcher_bind: String,
    /// API dial target for the bot launcher link. Empty leaves paired upgrades pending.
    pub launcher_target: String,
    /// API loopback bind for container-use readings (`JMODGUARD_READ_BIND`).
    pub read_bind: String,
    /// Bot dial target for private API container-use readings. Empty disables them.
    pub read_target: String,
    /// Shared HMAC secret for the private writer link. Not a database token.
    pub control_secret: ControlSecret,
}

/// Dedicated writer-link secret. Debug output never includes the value.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct ControlSecret(String);

impl std::fmt::Debug for ControlSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControlSecret(<redacted>)")
    }
}

impl ControlSecret {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    pub level: String,
    pub directory: PathBuf,
    pub discord_concurrency: usize,
    pub discord_timeout_secs: u64,
    pub group_automod_cleanup_deletes: bool,
    pub automod_cleanup_settle_secs: u64,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("jmodguard.db"),
            url: String::new(),
            token: String::new(),
            pool_size: 8,
        }
    }
}

/// Protected store connection details. Identities here must match the catalog; no URLs belong in SQL.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct GuildStoresConfig {
    pub max_handles: u32,
    #[serde(default)]
    pub stores: Vec<GuildStoreConfig>,
}
impl Default for GuildStoresConfig {
    fn default() -> Self {
        Self {
            max_handles: 8,
            stores: Vec::new(),
        }
    }
}
impl GuildStoresConfig {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            (2..=32).contains(&self.max_handles),
            "guild_stores.max_handles must be 2..32"
        );
        let mut dedicated = std::collections::BTreeSet::new();
        let mut ids = std::collections::BTreeSet::new();
        for store in &self.stores {
            store.validate()?;
            if !store.id.is_empty() {
                anyhow::ensure!(ids.insert(store.id.clone()), "duplicate guild store id");
            }
            if store.dedicated_guild_id > 0 {
                anyhow::ensure!(
                    dedicated.insert(store.dedicated_guild_id),
                    "duplicate dedicated guild store"
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct GuildStoreConfig {
    pub id: String,
    pub dedicated_guild_id: i64,
    pub path: PathBuf,
    pub url: String,
    pub token: String,
}
impl Default for GuildStoreConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            dedicated_guild_id: 0,
            path: PathBuf::new(),
            url: String::new(),
            token: String::new(),
        }
    }
}
impl std::fmt::Debug for GuildStoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuildStoreConfig")
            .field("id", &self.id)
            .field("dedicated_guild_id", &self.dedicated_guild_id)
            .field("path", &self.path)
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .finish()
    }
}
impl GuildStoreConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.id.is_empty() {
            crate::db::guild_stores::StoreId::parse(&self.id)?;
        }
        anyhow::ensure!(
            self.dedicated_guild_id >= 0,
            "dedicated_guild_id must be 0 or a positive snowflake"
        );
        if !self.url.trim().is_empty() {
            anyhow::ensure!(
                !self.token.trim().is_empty(),
                "guild store token is required when url is set"
            );
        }
        if !self.token.trim().is_empty() {
            anyhow::ensure!(
                !self.url.trim().is_empty(),
                "guild store url is required when token is set"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct EvidenceConfig {
    pub backend: String,
    pub root: PathBuf,
    pub buffer_bytes: usize,
    pub storage_id: String,
    pub bunny: BunnyEvidenceConfig,
}
impl Default for EvidenceConfig {
    fn default() -> Self {
        Self {
            backend: "local".into(),
            root: PathBuf::new(),
            buffer_bytes: 65536,
            storage_id: String::new(),
            bunny: BunnyEvidenceConfig::default(),
        }
    }
}
impl EvidenceConfig {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            matches!(self.backend.as_str(), "local" | "bunny" | "none"),
            "evidence.backend must be local, bunny, or none"
        );
        anyhow::ensure!(
            self.buffer_bytes > 0,
            "evidence.buffer_bytes must be positive"
        );
        if !self.storage_id.is_empty() {
            crate::db::guild_data::CaseId::try_from(self.storage_id.clone())?;
        }
        if self.backend == "bunny" {
            anyhow::ensure!(
                !self.bunny.zone.is_empty() && !self.bunny.access_key.is_empty(),
                "bunny evidence zone and access_key are required"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct BunnyEvidenceConfig {
    pub hostname: String,
    pub zone: String,
    pub access_key: String,
    pub timeout_secs: u64,
}
impl Default for BunnyEvidenceConfig {
    fn default() -> Self {
        Self {
            hostname: "storage.bunnycdn.com".into(),
            zone: String::new(),
            access_key: String::new(),
            timeout_secs: 30,
        }
    }
}
impl std::fmt::Debug for BunnyEvidenceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BunnyEvidenceConfig")
            .field("hostname", &self.hostname)
            .field("zone", &self.zone)
            .field("access_key", &"<redacted>")
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8080".into(),
            base_url: "http://localhost:8080".into(),
            oauth_client_id: String::new(),
            oauth_client_secret: String::new(),
            cors_origins: Vec::new(),
            hosting_estimate: HostingEstimateConfig::default(),
        }
    }
}

impl Default for BotConfig {
    fn default() -> Self {
        Self {
            default_prefix: "!".into(),
            owner_id: 0,
            retention_days: None,
            status: "moderating".into(),
            about_webui_url: String::new(),
            about_instance: String::new(),
            config_poll_secs: 5,
            message_capture_enabled: true,
            control_bind: "127.0.0.1:8082".into(),
            control_target: String::new(),
            launcher_bind: "127.0.0.1:8084".into(),
            launcher_target: String::new(),
            read_bind: crate::read_link::default_read_bind().to_owned(),
            read_target: String::new(),
            control_secret: ControlSecret::default(),
        }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            directory: PathBuf::from("logs"),
            discord_concurrency: 8,
            discord_timeout_secs: 10,
            group_automod_cleanup_deletes: true,
            automod_cleanup_settle_secs: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct EnrollmentConfig {
    pub enabled: bool,
    pub poll_secs: u32,
    pub batch_size: u32,
    pub sweep_pause_secs: u32,
    pub retry_secs: u32,
    pub request_timeout_secs: u32,
}
impl Default for EnrollmentConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_secs: 15,
            batch_size: 16,
            sweep_pause_secs: 3600,
            retry_secs: 60,
            request_timeout_secs: 10,
        }
    }
}
impl EnrollmentConfig {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.poll_secs > 0 && self.sweep_pause_secs > 0 && self.retry_secs > 0,
            "enrollment intervals must be positive"
        );
        anyhow::ensure!(
            (1..=200).contains(&self.batch_size),
            "enrollment batch size must be 1..200"
        );
        anyhow::ensure!(
            (1..=300).contains(&self.request_timeout_secs),
            "enrollment request timeout must be 1..300 seconds"
        );
        Ok(())
    }
    fn apply_env(&mut self) -> Result<()> {
        if let Ok(value) = env::var("JMODGUARD_ENROLLMENT_REPAIR_ENABLED") {
            self.enabled = value
                .parse()
                .context("invalid JMODGUARD_ENROLLMENT_REPAIR_ENABLED (expected true/false)")?;
        }
        for (name, target) in [
            ("JMODGUARD_ENROLLMENT_POLL_SECS", &mut self.poll_secs),
            ("JMODGUARD_ENROLLMENT_BATCH_SIZE", &mut self.batch_size),
            (
                "JMODGUARD_ENROLLMENT_SWEEP_PAUSE_SECS",
                &mut self.sweep_pause_secs,
            ),
            ("JMODGUARD_ENROLLMENT_RETRY_SECS", &mut self.retry_secs),
            (
                "JMODGUARD_ENROLLMENT_REQUEST_TIMEOUT_SECS",
                &mut self.request_timeout_secs,
            ),
        ] {
            if let Ok(value) = env::var(name) {
                *target = value.parse().with_context(|| format!("invalid {name}"))?;
            }
        }
        Ok(())
    }
}

/// Configuration retained by the Discord worker. It cannot hold OAuth credentials.
/// ```compile_fail
/// fn oauth_access(cfg: &jmodguard::config::BotProcessConfig) {
///     let _ = &cfg.web;
/// }
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BotProcessConfig {
    pub actions: crate::bot_actions::Limits,
    pub action_worker: ActionWorkerConfig,
    pub member_sync: MemberSyncConfig,
    pub enrollment: EnrollmentConfig,
    pub image_spam: crate::image_spam::Limits,
    pub discord: DiscordConfig,
    pub db: DbConfig,
    pub guild_stores: GuildStoresConfig,
    pub evidence: EvidenceConfig,
    pub bot: BotConfig,
    pub log: LogConfig,
}

/// API process configuration has no bot credential or worker controls.
/// ```compile_fail
/// fn bot_secret(cfg: &jmodguard::config::ApiProcessConfig) { let _ = &cfg.discord; }
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ApiProcessConfig {
    pub actions: crate::bot_actions::Limits,
    pub db: DbConfig,
    pub guild_stores: GuildStoresConfig,
    pub evidence: EvidenceConfig,
    pub web: WebConfig,
    pub legal: LegalConfig,
    pub bot: BotConfig,
    pub log: LogConfig,
}

impl From<Config> for BotProcessConfig {
    fn from(c: Config) -> Self {
        Self {
            actions: c.actions,
            action_worker: c.action_worker,
            member_sync: c.member_sync,
            enrollment: c.enrollment,
            image_spam: c.image_spam,
            discord: c.discord,
            db: c.db,
            guild_stores: c.guild_stores,
            evidence: c.evidence,
            bot: c.bot,
            log: c.log,
        }
    }
}
impl From<Config> for ApiProcessConfig {
    fn from(c: Config) -> Self {
        Self {
            actions: c.actions,
            db: c.db,
            guild_stores: c.guild_stores,
            evidence: c.evidence,
            web: c.web,
            legal: c.legal,
            bot: c.bot,
            log: c.log,
        }
    }
}
impl From<BotProcessConfig> for Config {
    fn from(c: BotProcessConfig) -> Self {
        Self {
            actions: c.actions,
            action_worker: c.action_worker,
            member_sync: c.member_sync,
            enrollment: c.enrollment,
            image_spam: c.image_spam,
            discord: c.discord,
            db: c.db,
            guild_stores: c.guild_stores,
            evidence: c.evidence,
            web: WebConfig::default(),
            legal: LegalConfig::default(),
            bot: c.bot,
            log: c.log,
        }
    }
}
impl From<ApiProcessConfig> for Config {
    fn from(c: ApiProcessConfig) -> Self {
        Self {
            actions: c.actions,
            action_worker: ActionWorkerConfig::default(),
            member_sync: MemberSyncConfig::default(),
            enrollment: EnrollmentConfig::default(),
            image_spam: crate::image_spam::Limits::default(),
            discord: DiscordConfig::default(),
            db: c.db,
            guild_stores: c.guild_stores,
            evidence: c.evidence,
            web: c.web,
            legal: c.legal,
            bot: c.bot,
            log: c.log,
        }
    }
}
impl BotProcessConfig {
    pub fn is_remote_db(&self) -> bool {
        !self.db.url.trim().is_empty()
    }
    pub fn load() -> Result<Self> {
        Config::load_for(false).map(Into::into)
    }
    pub fn db_open_options(&self) -> DbOpenOptions {
        self.db.open_options(&self.bot, true)
    }
    pub fn health_bind(&self) -> Option<String> {
        health_bind_from_env()
    }
}
impl ApiProcessConfig {
    pub fn load() -> Result<Self> {
        let cfg = Config::load_for(true)?;
        cfg.validate_cors()?;
        cfg.validate_public_base_url()?;
        Ok(cfg.into())
    }
    pub fn db_open_options(&self) -> DbOpenOptions {
        self.db.open_options(&self.bot, false)
    }
}
impl DbConfig {
    fn open_options(&self, bot: &BotConfig, migrate: bool) -> DbOpenOptions {
        DbOpenOptions {
            path: self.path.clone(),
            url: self.url.clone(),
            token: self.token.clone(),
            pool_size: self.pool_size,
            migrate,
            read_only: !migrate,
            default_prefix: bot.default_prefix.clone(),
            retention_days: bot.retention_days.unwrap_or(7),
        }
    }
}

impl Config {
    /// Load the requested process shape from JMODGUARD_CONFIG or config.toml.
    /// File sections belonging only to the other process are ignored by serde.
    fn load_for(api: bool) -> Result<Self> {
        let path = env::var("JMODGUARD_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("config.toml"));
        let mut cfg = if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read config file {}", path.display()))?;
            Self::parse_file(&raw, api)
                .with_context(|| format!("failed to parse config file {}", path.display()))?
        } else {
            tracing::warn!("config.toml not found; using defaults. See config.example.toml.");
            Self::default()
        };
        cfg.apply_env_for(api)?;
        cfg.actions.validate()?;
        cfg.guild_stores.validate()?;
        cfg.evidence.validate()?;
        if !api {
            cfg.enrollment.validate()?;
            cfg.image_spam.validate()?;
            anyhow::ensure!(
                (5..=10).contains(&cfg.log.automod_cleanup_settle_secs),
                "log.automod_cleanup_settle_secs must be between 5 and 10"
            );
            cfg.action_worker.validate()?;
            cfg.member_sync.validate()?;
        }
        Ok(cfg)
    }

    fn parse_file(raw: &str, api: bool) -> Result<Self> {
        let parsed = if api {
            toml::from_str::<ApiProcessConfig>(raw).map(Self::from)
        } else {
            toml::from_str::<BotProcessConfig>(raw).map(Self::from)
        };
        parsed.map_err(|error| {
            // Do not retain the TOML error as a source: Display and Debug quote
            // the input line and invalid value, which can contain credentials.
            if let Some(span) = error.span() {
                let before = &raw[..raw.floor_char_boundary(span.start.min(raw.len()))];
                let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
                let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
                anyhow::anyhow!("invalid TOML at line {line}, column {column}")
            } else {
                anyhow::anyhow!("invalid TOML configuration")
            }
        })
    }

    fn retention_days_in_range(days: u32, source: &str) -> Result<u32> {
        if days > MAX_RETENTION_DAYS {
            anyhow::bail!("{source} must be between 0 and {MAX_RETENTION_DAYS} (got {days})");
        }
        Ok(days)
    }

    /// Reject a public HTTP bind that still uses a localhost or non-HTTPS
    /// OAuth origin.
    ///
    /// Call this from `jmodguard-api` only. Local `127.0.0.1` binds keep the
    /// SETUP.md default `http://localhost:8080`. Container images bind
    /// `0.0.0.0:8080`, so they must set `JMODGUARD_WEB_BASE_URL` to the public
    /// HTTPS origin browsers open (the CDN hostname on Bunny). Magic Container
    /// hostnames are not a stable, detectable class — this check enforces
    /// HTTPS + non-loopback, not a particular DNS suffix.
    pub fn validate_public_base_url(&self) -> Result<()> {
        if !bind_is_unspecified(&self.web.bind) {
            return Ok(());
        }
        let url = url::Url::parse(&self.web.base_url)
            .with_context(|| format!("invalid web.base_url `{}`", self.web.base_url))?;
        let host = url.host_str().unwrap_or("");
        if host_is_loopback(host) {
            anyhow::bail!(
                "jmodguard-api is bound on `{}` but web.base_url is `{}`. \
                 Set JMODGUARD_WEB_BASE_URL to the public HTTPS origin \
                 (the CDN hostname browsers open, not a Magic Container). \
                 It must match the Discord OAuth redirect.",
                self.web.bind,
                self.web.base_url
            );
        }
        if url.scheme() != "https" {
            anyhow::bail!(
                "jmodguard-api is bound on `{}` so web.base_url must be https \
                 (got `{}`). Discord OAuth and Secure session cookies require it.",
                self.web.bind,
                self.web.base_url
            );
        }
        Ok(())
    }

    /// Reject CORS values which would otherwise make tower-http panic while
    /// building a credentialed `AllowOrigin::list` layer.
    ///
    /// Call this from `jmodguard-api` only. The bot never serves HTTP, so a
    /// typo in `web.cors_origins` must not take down the Discord gateway.
    pub fn validate_cors(&self) -> Result<()> {
        for origin in &self.web.cors_origins {
            let origin = origin.trim();
            if origin.is_empty() {
                anyhow::bail!("web.cors_origins cannot contain an empty origin");
            }
            if origin == "*" {
                anyhow::bail!(
                    "web.cors_origins cannot contain `*`; credentialed CORS requires explicit origins"
                );
            }
            origin
                .parse::<http::header::HeaderValue>()
                .with_context(|| format!("invalid web.cors_origins entry `{origin}`"))?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn apply_env(&mut self) -> Result<()> {
        self.apply_env_for(false)
    }

    fn apply_env_for(&mut self, api: bool) -> Result<()> {
        match (
            nonempty_env("JMODGUARD_GUILD_STORE_URL"),
            nonempty_env("JMODGUARD_GUILD_STORE_TOKEN"),
        ) {
            (Some(url), Some(token)) => {
                let shared = match self
                    .guild_stores
                    .stores
                    .iter()
                    .position(|store| store.dedicated_guild_id == 0)
                {
                    Some(index) => &mut self.guild_stores.stores[index],
                    None => {
                        self.guild_stores.stores.push(GuildStoreConfig::default());
                        self.guild_stores
                            .stores
                            .last_mut()
                            .expect("shared entry was inserted")
                    }
                };
                shared.url = url;
                shared.token = token;
                if let Some(id) = nonempty_env("JMODGUARD_GUILD_STORE_ID") {
                    shared.id = id;
                }
            }
            (None, None) => {
                anyhow::ensure!(
                    nonempty_env("JMODGUARD_GUILD_STORE_ID").is_none(),
                    "JMODGUARD_GUILD_STORE_ID requires the shared store URL/token pair"
                );
            }
            _ => anyhow::bail!(
                "JMODGUARD_GUILD_STORE_URL and JMODGUARD_GUILD_STORE_TOKEN must be set together and non-empty"
            ),
        }
        if !api {
            if let Ok(raw) = env::var("JMODGUARD_IMAGE_SPAM_LIMITS") {
                self.image_spam = serde_json::from_str(&raw)
                    .context("invalid JMODGUARD_IMAGE_SPAM_LIMITS JSON")?;
                self.image_spam.validate()?;
            }
            if let Ok(raw) = env::var("JMODGUARD_LOG_GROUP_AUTOMOD_CLEANUP_DELETES") {
                self.log.group_automod_cleanup_deletes = raw
                    .trim()
                    .parse()
                    .context("JMODGUARD_LOG_GROUP_AUTOMOD_CLEANUP_DELETES must be true or false")?;
            }
            if let Ok(raw) = env::var("JMODGUARD_LOG_AUTOMOD_CLEANUP_SETTLE_SECS") {
                self.log.automod_cleanup_settle_secs = raw.trim().parse().context(
                    "JMODGUARD_LOG_AUTOMOD_CLEANUP_SETTLE_SECS must be between 5 and 10",
                )?;
            }
            self.enrollment.apply_env()?;
            self.action_worker.apply_env()?;
            self.member_sync.apply_env()?;
            if let Ok(v) = env::var("JMODGUARD_DISCORD_TOKEN") {
                self.discord.token = v.trim().to_string();
            }
        }
        if let Ok(v) = env::var("JMODGUARD_EVIDENCE_BACKEND") {
            self.evidence.backend = v;
        }
        if let Ok(v) = env::var("JMODGUARD_EVIDENCE_ROOT") {
            self.evidence.root = PathBuf::from(v);
        }
        if let Ok(v) = env::var("JMODGUARD_BUNNY_EVIDENCE_ZONE") {
            self.evidence.bunny.zone = v;
        }
        if let Ok(v) = env::var("JMODGUARD_BUNNY_EVIDENCE_ACCESS_KEY") {
            self.evidence.bunny.access_key = v;
        }
        for (name, target) in [
            (
                "JMODGUARD_ACTION_PENDING_PER_GUILD",
                &mut self.actions.pending_per_guild,
            ),
            (
                "JMODGUARD_ACTION_MAX_AGE_SECS",
                &mut self.actions.max_age_secs,
            ),
            (
                "JMODGUARD_ACTION_HISTORY_RETENTION_SECS",
                &mut self.actions.history_retention_secs,
            ),
            (
                "JMODGUARD_ACTION_CLEANUP_BATCH_SIZE",
                &mut self.actions.cleanup_batch_size,
            ),
        ] {
            if let Ok(value) = env::var(name) {
                *target = value.parse().with_context(|| format!("invalid {name}"))?;
            }
        }
        self.actions.validate()?;
        if let Ok(v) = env::var("JMODGUARD_DB_PATH") {
            self.db.path = PathBuf::from(v.trim());
        }
        let portable = (
            nonempty_env("JMODGUARD_DB_URL"),
            nonempty_env("JMODGUARD_DB_TOKEN"),
        );
        let bunny = (
            nonempty_env("BUNNY_DATABASE_URL"),
            nonempty_env("BUNNY_DATABASE_AUTH_TOKEN"),
        );
        let selected = if portable.0.is_some() || portable.1.is_some() {
            match portable {
                (Some(url), Some(token)) => Some((url, token)),
                _ => anyhow::bail!(
                    "JMODGUARD_DB_URL and JMODGUARD_DB_TOKEN must be set together and non-empty"
                ),
            }
        } else if bunny.0.is_some() || bunny.1.is_some() {
            match bunny {
                (Some(url), Some(token)) => Some((url, token)),
                _ => anyhow::bail!(
                    "BUNNY_DATABASE_URL and BUNNY_DATABASE_AUTH_TOKEN must be set together and non-empty"
                ),
            }
        } else {
            None
        };
        if let Some((url, token)) = selected {
            self.db.url = url;
            self.db.token = token;
        }
        if env_flag("JMODGUARD_REQUIRE_REMOTE_DB")
            && (self.db.url.trim().is_empty() || self.db.token.trim().is_empty())
        {
            anyhow::bail!(
                "JMODGUARD_REQUIRE_REMOTE_DB is set but no complete remote database URL/token pair was found. \
                 Set BUNNY_DATABASE_URL and BUNNY_DATABASE_AUTH_TOKEN \
                 (or JMODGUARD_DB_URL and JMODGUARD_DB_TOKEN). \
                 Unset JMODGUARD_REQUIRE_REMOTE_DB only for a local SQLite run."
            );
        }
        if api {
            for (name, target) in [
                (
                    "JMODGUARD_LEGAL_OPERATOR_NAME",
                    &mut self.legal.operator_name,
                ),
                (
                    "JMODGUARD_LEGAL_PRIVACY_CONTACT",
                    &mut self.legal.privacy_contact,
                ),
                (
                    "JMODGUARD_LEGAL_DELETION_INSTRUCTIONS",
                    &mut self.legal.deletion_instructions,
                ),
                ("JMODGUARD_LEGAL_JURISDICTION", &mut self.legal.jurisdiction),
                (
                    "JMODGUARD_LEGAL_EFFECTIVE_DATE",
                    &mut self.legal.effective_date,
                ),
            ] {
                if let Ok(value) = env::var(name) {
                    *target = value;
                }
            }
            if let Ok(value) = env::var("JMODGUARD_LEGAL_SUBPROCESSORS") {
                self.legal.subprocessors = if value.trim().is_empty() {
                    Vec::new()
                } else {
                    serde_json::from_str(&value).map_err(|_| {
                        anyhow::anyhow!(
                            "JMODGUARD_LEGAL_SUBPROCESSORS must be a JSON array of strings"
                        )
                    })?
                };
            }
            if let Ok(v) = env::var("JMODGUARD_WEB_BIND") {
                self.web.bind = v.trim().to_string();
            }
            if let Ok(v) = env::var("JMODGUARD_WEB_BASE_URL") {
                self.web.base_url = v.trim().trim_end_matches('/').to_string();
            }
            if let Ok(v) = env::var("JMODGUARD_OAUTH_CLIENT_ID") {
                self.web.oauth_client_id = v.trim().to_string();
            }
            if let Ok(v) = env::var("JMODGUARD_OAUTH_CLIENT_SECRET") {
                self.web.oauth_client_secret = v.trim().to_string();
            }
            if let Ok(v) = env::var("JMODGUARD_CORS_ORIGINS") {
                self.web.cors_origins = v
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            self.web.hosting_estimate.apply_env()?;
        }
        if let Ok(value) = env::var("JMODGUARD_CONTROL_SECRET") {
            self.bot.control_secret = ControlSecret(value);
        }
        if let Ok(value) = env::var("JMODGUARD_CONTROL_BIND") {
            self.bot.control_bind = value;
        }
        if let Ok(value) = env::var("JMODGUARD_CONTROL_TARGET") {
            self.bot.control_target = value;
        }
        if let Ok(value) = env::var("JMODGUARD_LAUNCHER_CONTROL_BIND") {
            self.bot.launcher_bind = value;
        }
        if let Ok(value) = env::var("JMODGUARD_LAUNCHER_CONTROL_TARGET") {
            self.bot.launcher_target = value;
        }
        if let Ok(value) = env::var("JMODGUARD_READ_BIND") {
            self.bot.read_bind = value;
        }
        if let Ok(value) = env::var("JMODGUARD_READ_TARGET") {
            self.bot.read_target = value;
        }
        if let Ok(v) = env::var("JMODGUARD_OWNER_ID") {
            let v = v.trim();
            if !v.is_empty() {
                self.bot.owner_id = v.parse().with_context(|| {
                    format!("JMODGUARD_OWNER_ID must be a Discord snowflake, got `{v}`")
                })?;
            }
        }
        if let Ok(v) = env::var("JMODGUARD_DB_POOL_SIZE") {
            let v = v.trim();
            if !v.is_empty() {
                let parsed: u32 = v.parse().with_context(|| {
                    format!("JMODGUARD_DB_POOL_SIZE must be an integer, got `{v}`")
                })?;
                if parsed < 2 {
                    anyhow::bail!("JMODGUARD_DB_POOL_SIZE must be at least 2, got `{parsed}`");
                }
                self.db.pool_size = parsed;
            }
        }
        if let Ok(v) = env::var("JMODGUARD_DEFAULT_PREFIX") {
            let v = v.trim();
            if !v.is_empty() {
                self.bot.default_prefix = v.to_string();
            }
        }
        if let Ok(v) = env::var("JMODGUARD_RETENTION_DAYS") {
            let v = v.trim();
            if !v.is_empty() {
                let parsed: u32 = v.parse().with_context(|| {
                    format!("JMODGUARD_RETENTION_DAYS must be an integer, got `{v}`")
                })?;
                self.bot.retention_days = Some(Self::retention_days_in_range(
                    parsed,
                    "JMODGUARD_RETENTION_DAYS",
                )?);
            }
        }
        if let Ok(v) = env::var("JMODGUARD_BOT_STATUS") {
            let v = v.trim();
            if !v.is_empty() {
                self.bot.status = v.to_string();
            }
        }
        if let Ok(v) = env::var("JMODGUARD_ABOUT_WEBUI_URL") {
            let v = v.trim();
            if !v.is_empty() {
                self.bot.about_webui_url = v.to_string();
            }
        }
        if let Ok(v) = env::var("JMODGUARD_ABOUT_INSTANCE") {
            let v = v.trim();
            if !v.is_empty() {
                self.bot.about_instance = v.to_string();
            }
        }
        if let Ok(v) = env::var("JMODGUARD_CONFIG_POLL_SECS") {
            let v = v.trim();
            if !v.is_empty() {
                self.bot.config_poll_secs = v.parse().with_context(|| {
                    format!("JMODGUARD_CONFIG_POLL_SECS must be a positive integer, got `{v}`")
                })?;
            }
        }
        if let Ok(v) = env::var("JMODGUARD_MESSAGE_CAPTURE_ENABLED") {
            self.bot.message_capture_enabled = v
                .trim()
                .parse()
                .context("JMODGUARD_MESSAGE_CAPTURE_ENABLED must be true or false")?;
        }
        if let Ok(v) = env::var("JMODGUARD_LOG_DISCORD_CONCURRENCY") {
            self.log.discord_concurrency = v
                .trim()
                .parse()
                .context("JMODGUARD_LOG_DISCORD_CONCURRENCY must be a positive integer")?;
        }
        if let Ok(v) = env::var("JMODGUARD_LOG_DISCORD_TIMEOUT_SECS") {
            self.log.discord_timeout_secs = v
                .trim()
                .parse()
                .context("JMODGUARD_LOG_DISCORD_TIMEOUT_SECS must be a positive integer")?;
        }
        if let Ok(v) = env::var("JMODGUARD_LOG_LEVEL") {
            self.log.level = v.trim().to_string();
        }
        if let Ok(v) = env::var("JMODGUARD_LOG_DIRECTORY") {
            self.log.directory = PathBuf::from(v.trim());
        }
        // File and env both feed the legacy terminal default on bot migrate-open.
        if let Some(days) = self.bot.retention_days {
            Self::retention_days_in_range(days, "bot.retention_days")?;
        }
        Ok(())
    }
}

fn health_bind_from_env() -> Option<String> {
    match env::var("JMODGUARD_HEALTH_BIND") {
        Ok(value) => {
            let value = value.trim();
            if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            }
        }
        Err(_) => None,
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name).ok().and_then(|value| {
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    })
}

fn env_flag(name: &str) -> bool {
    match env::var(name) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

fn bind_is_unspecified(bind: &str) -> bool {
    let host = bind_host(bind);
    host == "0.0.0.0" || host == "::" || host == "[::]"
}

fn host_is_loopback(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Ok(address) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    match address {
        std::net::IpAddr::V4(address) => address.is_loopback() || address.is_unspecified(),
        std::net::IpAddr::V6(address) => {
            address.is_loopback()
                || address.is_unspecified()
                || address
                    .to_ipv4_mapped()
                    .is_some_and(|address| address.is_loopback() || address.is_unspecified())
        }
    }
}

fn bind_host(bind: &str) -> &str {
    let bind = bind.trim();
    if let Some(rest) = bind.strip_prefix('[')
        && let Some((host, _)) = rest.split_once("]:")
    {
        return host;
    }
    bind.rsplit_once(':').map(|(host, _)| host).unwrap_or(bind)
}

#[cfg(test)]
mod tests {
    use super::Config;
    use parking_lot::Mutex;
    use std::ffi::OsString;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct SavedEnv(Vec<(&'static str, Option<OsString>)>);

    impl SavedEnv {
        fn capture(names: &[&'static str]) -> Self {
            Self(
                names
                    .iter()
                    .map(|name| (*name, std::env::var_os(name)))
                    .collect(),
            )
        }
    }

    impl Drop for SavedEnv {
        fn drop(&mut self) {
            for (name, value) in self.0.drain(..) {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    #[test]
    fn process_options_fix_migration_role_and_keep_shared_settings() {
        let raw = "[db]\npath='custom.db'\npool_size=3\n[bot]\ndefault_prefix='?'\nowner_id=42\nconfig_poll_secs=2\n[log]\ndiscord_concurrency=4\ndiscord_timeout_secs=6\n";
        let bot: super::BotProcessConfig = Config::parse_file(raw, false).unwrap().into();
        let api: super::ApiProcessConfig = Config::parse_file(raw, true).unwrap().into();
        let bot_db = bot.db_open_options();
        let api_db = api.db_open_options();
        assert!(bot_db.migrate);
        assert!(!api_db.migrate);
        assert_eq!(bot_db.path, api_db.path);
        assert_eq!(api_db.pool_size, 3);
        assert_eq!(bot_db.default_prefix, "?");
        assert_eq!(api.bot.owner_id, 42);
        assert_eq!(api.bot.config_poll_secs, 2);
        assert_eq!(bot.log.discord_concurrency, 4);
        assert_eq!(bot.log.discord_timeout_secs, 6);
    }

    #[test]
    fn rejects_wildcard_credentialed_cors_origin() {
        let mut cfg = Config::default();
        cfg.web.cors_origins = vec!["*".into()];
        let err = cfg.validate_cors().unwrap_err();
        assert!(err.to_string().contains("cannot contain `*`"));
    }

    #[test]
    fn require_remote_db_fails_closed_without_credentials() {
        let _env_lock = ENV_LOCK.lock();
        const NAMES: &[&str] = &[
            "JMODGUARD_DB_URL",
            "JMODGUARD_DB_TOKEN",
            "BUNNY_DATABASE_URL",
            "BUNNY_DATABASE_AUTH_TOKEN",
            "JMODGUARD_REQUIRE_REMOTE_DB",
        ];
        let _saved = SavedEnv::capture(NAMES);
        for name in NAMES {
            unsafe { std::env::remove_var(name) };
        }
        unsafe { std::env::set_var("JMODGUARD_REQUIRE_REMOTE_DB", "1") };

        let mut cfg = Config::default();
        let err = cfg.apply_env().unwrap_err();
        assert!(
            err.to_string().contains("JMODGUARD_REQUIRE_REMOTE_DB"),
            "unexpected: {err:#}"
        );
        assert!(cfg.db.url.is_empty());
    }

    #[test]
    fn require_remote_db_fails_closed_with_url_but_no_token() {
        let _env_lock = ENV_LOCK.lock();
        const NAMES: &[&str] = &[
            "JMODGUARD_DB_URL",
            "JMODGUARD_DB_TOKEN",
            "BUNNY_DATABASE_URL",
            "BUNNY_DATABASE_AUTH_TOKEN",
            "JMODGUARD_REQUIRE_REMOTE_DB",
        ];
        let _saved = SavedEnv::capture(NAMES);
        for name in NAMES {
            unsafe { std::env::remove_var(name) };
        }
        unsafe { std::env::set_var("JMODGUARD_REQUIRE_REMOTE_DB", "1") };

        let mut cfg = Config::default();
        cfg.db.url = "libsql://example.bunnydb.test".into();
        let err = cfg.apply_env().unwrap_err();
        assert!(
            err.to_string()
                .contains("complete remote database URL/token pair"),
            "unexpected: {err:#}"
        );
    }

    #[test]
    fn public_bind_requires_non_loopback_https_origin() {
        let mut cfg = Config::default();
        cfg.web.bind = "0.0.0.0:8080".into();
        cfg.web.base_url = "http://localhost:8080".into();
        let err = cfg.validate_public_base_url().unwrap_err();
        assert!(
            err.to_string().contains("JMODGUARD_WEB_BASE_URL"),
            "unexpected: {err:#}"
        );

        cfg.web.base_url = "https://jmodguard.example.b-cdn.net".into();
        cfg.validate_public_base_url().unwrap();

        cfg.web.base_url = "http://dashboard.example.com".into();
        let err = cfg.validate_public_base_url().unwrap_err();
        assert!(
            err.to_string().contains("web.base_url must be https"),
            "unexpected: {err:#}"
        );

        for origin in ["https://127.0.0.2", "https://[::]", "https://localhost."] {
            cfg.web.base_url = origin.into();
            assert!(
                cfg.validate_public_base_url().is_err(),
                "public bind must reject {origin}"
            );
        }

        cfg.web.bind = "127.0.0.1:8080".into();
        cfg.web.base_url = "http://localhost:8080".into();
        cfg.validate_public_base_url().unwrap();
    }

    #[test]
    fn api_loader_requires_https_for_public_bind() {
        const CHILD: &str = "JMODGUARD_TEST_PUBLIC_BIND_CHILD";
        const TEST_NAME: &str = "config::tests::api_loader_requires_https_for_public_bind";
        const CHECKED_LOADERS: &str = "checked API and bot config loaders";
        if std::env::var_os(CHILD).is_some() {
            let Err(err) = super::ApiProcessConfig::load() else {
                panic!("API accepted a public HTTP origin");
            };
            assert!(
                err.to_string().contains("web.base_url must be https"),
                "unexpected: {err:#}"
            );
            assert_eq!(
                super::BotProcessConfig::load().unwrap().bot.default_prefix,
                "?"
            );
            println!("{CHECKED_LOADERS}");
            return;
        }

        let path = std::env::temp_dir().join(format!(
            "jmodguard-config-{:032x}.toml",
            rand::random::<u128>()
        ));
        std::fs::write(
            &path,
            r#"
            [web]
            bind = "0.0.0.0:8080"
            base_url = "http://dashboard.example.com"

            [bot]
            default_prefix = "?"
            "#,
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("JMODGUARD_CONFIG", &path)
            .output();
        std::fs::remove_file(&path).unwrap();

        let output = output.unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(CHECKED_LOADERS),
            "{}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn invalid_owner_id_env_fails_closed() {
        let _env_lock = ENV_LOCK.lock();
        const NAMES: &[&str] = &["JMODGUARD_OWNER_ID"];
        let _saved = SavedEnv::capture(NAMES);
        unsafe { std::env::set_var("JMODGUARD_OWNER_ID", "not-a-snowflake") };
        let mut cfg = Config::default();
        let err = cfg.apply_env().unwrap_err();
        assert!(
            err.to_string().contains("JMODGUARD_OWNER_ID"),
            "unexpected: {err:#}"
        );
    }
}

/// Bot-only queue scheduling. API ignores this file section and its environment keys.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ActionWorkerConfig {
    pub poll_secs: u32,
    pub cleanup_interval_secs: u32,
    #[serde(flatten)]
    pub limits: crate::bot_actions::WorkerLimits,
}

/// One paced directory importer per bot process. Discord imposes its own bucket
/// limits in addition to this deliberately slower installation-wide budget.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MemberSyncConfig {
    pub page_size: u16,
    pub min_request_interval_secs: u32,
    pub request_timeout_secs: u32,
    pub retry_base_secs: u32,
    pub retry_max_secs: u32,
}
impl Default for MemberSyncConfig {
    fn default() -> Self {
        Self {
            page_size: 100,
            min_request_interval_secs: 15,
            request_timeout_secs: 30,
            retry_base_secs: 30,
            retry_max_secs: 3600,
        }
    }
}
impl MemberSyncConfig {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            (1..=500).contains(&self.page_size),
            "member sync page size must be 1..=500"
        );
        anyhow::ensure!(
            self.min_request_interval_secs >= 15,
            "member sync interval must be at least 15 seconds"
        );
        anyhow::ensure!(
            self.request_timeout_secs > 0 && self.request_timeout_secs <= 120,
            "member sync request timeout must be 1..=120 seconds"
        );
        anyhow::ensure!(
            self.retry_base_secs > 0 && self.retry_max_secs >= self.retry_base_secs,
            "invalid member sync retry interval"
        );
        Ok(())
    }
    fn apply_env(&mut self) -> Result<()> {
        if let Ok(value) = env::var("JMODGUARD_MEMBER_SYNC_PAGE_SIZE") {
            self.page_size = value
                .parse()
                .context("invalid JMODGUARD_MEMBER_SYNC_PAGE_SIZE")?;
        }
        for (name, target) in [
            (
                "JMODGUARD_MEMBER_SYNC_INTERVAL_SECS",
                &mut self.min_request_interval_secs,
            ),
            (
                "JMODGUARD_MEMBER_SYNC_TIMEOUT_SECS",
                &mut self.request_timeout_secs,
            ),
            (
                "JMODGUARD_MEMBER_SYNC_RETRY_BASE_SECS",
                &mut self.retry_base_secs,
            ),
            (
                "JMODGUARD_MEMBER_SYNC_RETRY_MAX_SECS",
                &mut self.retry_max_secs,
            ),
        ] {
            if let Ok(value) = env::var(name) {
                *target = value.parse().with_context(|| format!("invalid {name}"))?;
            }
        }
        self.validate()
    }
}
impl Default for ActionWorkerConfig {
    fn default() -> Self {
        Self {
            poll_secs: 1,
            cleanup_interval_secs: 3600,
            limits: Default::default(),
        }
    }
}
impl ActionWorkerConfig {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.poll_secs > 0 && self.cleanup_interval_secs > 0,
            "action intervals must be positive"
        );
        self.limits.validate()
    }
    fn apply_env(&mut self) -> Result<()> {
        for (name, target) in [
            ("JMODGUARD_ACTION_POLL_SECS", &mut self.poll_secs),
            (
                "JMODGUARD_ACTION_CLEANUP_INTERVAL_SECS",
                &mut self.cleanup_interval_secs,
            ),
            ("JMODGUARD_ACTION_BATCH_SIZE", &mut self.limits.batch_size),
            (
                "JMODGUARD_ACTION_REQUEST_TIMEOUT_SECS",
                &mut self.limits.request_timeout_secs,
            ),
        ] {
            if let Ok(value) = env::var(name) {
                *target = value.parse().with_context(|| format!("invalid {name}"))?;
            }
        }
        self.validate()
    }
}

#[cfg(test)]
mod logging_privacy_tests {
    use super::*;

    #[test]
    fn remote_database_labels_omit_private_url_parts() {
        for url in [
            "libsql://user:PRIVATE_PASSWORD@example.com/PRIVATE_PATH?token=PRIVATE_QUERY#PRIVATE_FRAGMENT",
            "https://user:PRIVATE_PASSWORD@example.com:8443/PRIVATE_PATH?token=PRIVATE_QUERY",
        ] {
            let cfg = DbConfig {
                url: url.into(),
                ..Default::default()
            };
            let label = cfg.log_label();
            assert_eq!(
                label,
                format!("{}://example.com", url.split(':').next().unwrap())
            );
        }
        let cfg = DbConfig {
            url: "PRIVATE_INVALID_URL".into(),
            ..Default::default()
        };
        assert!(!cfg.log_label().contains("PRIVATE_"));
    }

    #[test]
    fn config_debug_redacts_nested_secrets() {
        let secret = "SENTINEL_PRIVATE_CREDENTIAL";
        let mut bot = BotProcessConfig::default();
        bot.discord.token = secret.into();
        bot.db.url = format!("libsql://user:{secret}@example.com/private?token={secret}");
        bot.db.token = secret.into();
        let api = ApiProcessConfig {
            db: bot.db.clone(),
            web: WebConfig {
                oauth_client_secret: secret.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        for output in [
            format!("{bot:?}"),
            format!("{api:?}"),
            format!("{:?}", bot.db_open_options()),
            format!("{:?}", api.db_open_options()),
        ] {
            assert!(!output.contains(secret), "Debug exposed a credential");
            assert!(!output.contains("/private"), "Debug exposed the DB URL");
            assert!(output.contains("<redacted>"));
        }
    }

    #[test]
    fn config_parse_errors_omit_source_and_values() {
        for api in [false, true] {
            for raw in [
                "[db]\ntoken = \"SENTINEL_PRIVATE_CREDENTIAL",
                "[db]\npool_size = \"SENTINEL_PRIVATE_CREDENTIAL\"",
            ] {
                let error = Config::parse_file(raw, api).unwrap_err();
                let output = format!("{error:#} {error:?}");
                assert!(!output.contains("SENTINEL_PRIVATE_CREDENTIAL"));
                assert!(output.contains("line 2"));
                assert!(output.contains("column"));
            }
        }
    }
}
