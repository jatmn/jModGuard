//! Template rendering shared by log events, command responses, and plan steps.

use std::collections::BTreeMap;

/// The Automod Delete editor receives this same opt-in list from the API.
pub const AUTOMOD_CLEANUP_VARIABLES: &[&str] = &[
    "cleanup_action",
    "cleanup_total",
    "cleanup_channels",
    "cleanup_first",
    "cleanup_last",
    "cleanup_sample",
    "cleanup_evidence",
    "cleanup_failures",
    "cleanup_source_channels",
];

pub fn template_keys(template: &str) -> impl Iterator<Item = &str> {
    template.split_inclusive('}').filter_map(|chunk| {
        let (_, key) = chunk.strip_suffix('}')?.rsplit_once('{')?;
        Some(key)
    })
}

pub fn uses_automod_cleanup(template: &str) -> bool {
    template_keys(template).any(|key| AUTOMOD_CLEANUP_VARIABLES.contains(&key))
}

/// Compact Discord elapsed time, using fixed 360-day years (twelve 30-day
/// months), 30-day months, and 7-day weeks, not calendar years or months.
/// Leading/trailing zero units are omitted; intermediate zeros stay, so one
/// day and 38 seconds is `1d 0h 0m 38s`. `mo` distinguishes months from minutes.
pub fn format_duration(seconds: u64) -> String {
    let years = seconds / 31_104_000;
    let seconds = seconds % 31_104_000;
    let parts = [
        (years, "y"),
        (seconds / 2_592_000, "mo"),
        ((seconds % 2_592_000) / 604_800, "w"),
        ((seconds % 2_592_000) % 604_800 / 86_400, "d"),
        ((seconds % 86_400) / 3_600, "h"),
        ((seconds % 3_600) / 60, "m"),
        (seconds % 60, "s"),
    ];
    let Some(start) = parts.iter().position(|(count, _)| *count > 0) else {
        return "0s".into();
    };
    let end = parts
        .iter()
        .rposition(|(count, _)| *count > 0)
        .unwrap_or(start);
    parts[start..=end]
        .iter()
        .map(|(count, unit)| format!("{count}{unit}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Compatibility entry point for Stats; all Discord durations share one format.
pub fn format_compact_duration(seconds: u64) -> String {
    format_duration(seconds)
}

fn release_status_icon(availability: &str) -> &'static str {
    match availability {
        "up to date" => "✅",
        "different source" => "↔️",
        "source up to date (image digest differs)"
        | "source up to date (image digest unverified)" => "⚠️",
        _ => "❓",
    }
}

fn is_ascii_hex_sha40(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn running_short_sha(item: &crate::db::ComponentUpdate) -> Option<String> {
    if item.state == "drift" {
        return None;
    }
    let sha = item.observed.as_ref().map(|v| v.source_sha.as_str())?;
    is_ascii_hex_sha40(sha).then(|| sha[..7].to_string())
}

fn release_check_failure(error: &str) -> String {
    // Persisted errors can contain provider details. Render only a known
    // reason or a status code from the registry and reqwest error formats.
    // Errors are persisted as `{error:#}` chains joined by ": ", so classify
    // the root cause, for example the "operation timed out" under reqwest's
    // "error sending request".
    let error = error.rsplit(": ").next().unwrap_or(error);
    let status = error
        .strip_prefix("registry returned HTTP ")
        .or_else(|| error.strip_prefix("HTTP status client error ("))
        .or_else(|| error.strip_prefix("HTTP status server error ("))
        .and_then(|rest| rest.split([' ', ')']).next())
        .filter(|code| code.len() == 3 && code.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (100..=599).contains(code));
    if let Some(status) = status {
        return format!("check failed (HTTP {status})");
    }
    let reason = match error {
        "release lookup timed out" | "operation timed out" => "timeout",
        "unsupported base ABI" => "unsupported image ABI",
        "unsigned image"
        | "bad image signature"
        | "expired image signature"
        | "image signature used an untrusted key" => error,
        _ => "release source error",
    };
    format!("check failed ({reason})")
}

fn release_status_reason(
    item: &crate::db::ComponentUpdate,
    component: &str,
    now: i64,
) -> Option<String> {
    if component == "webui" && item.installed.is_none() && item.desired.is_none() {
        return Some("webui not managed by updater".into());
    }
    if let Some(error) = item.check_error.as_deref() {
        return Some(release_check_failure(error));
    }
    if item.candidate.is_none()
        || item
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.channel != item.channel)
        || item.checked_at.is_none()
    {
        return Some("not checked".into());
    }
    if crate::db::release_check_is_stale(item.checked_at, now) {
        let hours = item
            .checked_at
            .filter(|&checked| checked <= now)
            .map(|checked| now.saturating_sub(checked) / 3600);
        return Some(match hours {
            Some(hours) => format!("check stale ({hours}h)"),
            None => "check stale".into(),
        });
    }
    None
}

fn release_status_line(
    component: &str,
    short_sha: Option<&str>,
    age_clause: Option<String>,
    tail: String,
) -> String {
    match (short_sha, age_clause) {
        (Some(sha), Some(age)) => format!("**{component}:** `{sha}` · `{age}` · {tail}"),
        (Some(sha), None) => format!("**{component}:** `{sha}` · {tail}"),
        (None, Some(age)) => format!("**{component}:** `{age}` · {tail}"),
        (None, None) => format!("**{component}:** {tail}"),
    }
}

/// Absolute UTC timestamp for Discord display, without fractional-second noise.
pub fn format_timestamp(time: chrono::DateTime<chrono::Utc>) -> String {
    time.format("%b %d, %Y • %H:%M:%S UTC").to_string()
}

/// Format known timestamp variables only at the presentation boundary.
/// Raw event timestamps remain available to audit correlation before this call.
pub fn format_log_timestamps(vars: &mut BTreeMap<String, String>) {
    for key in ["time", "account_created", "joined"] {
        if let Some(value) = vars.get_mut(key)
            && let Ok(time) = chrono::DateTime::parse_from_rfc3339(value)
        {
            *value = format_timestamp(time.with_timezone(&chrono::Utc));
        }
    }
}

/// Title of the `!stats` / `!status` embed.
pub const STATS_TITLE: &str = "Status";
/// Section headings, in display order. Server stats is the description so its
/// counts can stay separate inline fields.
pub const STATS_SERVER_SECTION: &str = "Server stats";
pub const STATS_RELEASE_SECTION: &str = "Release status";
pub const STATS_CONTAINER_SECTION: &str = "Container use";

/// Memory row text when the host's cgroup does not report program memory.
pub const MEMORY_NOT_REPORTED: &str = "not reported by host";

fn inline_code(value: &str) -> String {
    format!("`{value}`")
}

/// Stats reply as one log-notice embed, using the log embed type and limits.
/// Release status comes from cached observations; this makes no network request
/// from a Discord command. A missing case count means the guild store or
/// membership is unavailable; `updates: None` means the release lookup failed.
/// Release lines name missing, stale, or failed checks. The accent is green when
/// every component is current (an unmanaged WebUI included) and yellow when any
/// release needs attention.
///
/// ```
/// let embed = jmodguard::templates::stats_embed(20, Some(1), 2, 3, Some(&[]), 1_000);
/// assert_eq!(embed.title, format!("{} Status", jmodguard::emoji::STATUS));
/// ```
pub fn stats_embed(
    uptime_seconds: u64,
    cases: Option<i64>,
    warns: i64,
    bans: i64,
    updates: Option<&[crate::db::ComponentUpdate]>,
    now: i64,
) -> crate::log_embeds::LogEmbed {
    use crate::log_embeds::{Field, GREEN, LogEmbed, YELLOW};
    let (releases, attention) = match updates {
        Some(updates) => release_status_lines(updates, now),
        None => (inline_code("unavailable"), true),
    };
    let stat = |name: &str, value: String| Field {
        name: crate::emoji::decorate(crate::emoji::label(name), name),
        value: inline_code(&value),
        inline: true,
    };
    LogEmbed {
        title: crate::emoji::decorate(Some(crate::emoji::STATUS), STATS_TITLE),
        color: if attention { YELLOW } else { GREEN },
        description: format!("**{STATS_SERVER_SECTION}**"),
        fields: vec![
            stat("Uptime", format_compact_duration(uptime_seconds)),
            stat(
                "Cases",
                cases.map_or_else(|| "unavailable".into(), |count| count.to_string()),
            ),
            stat("Warns", warns.to_string()),
            stat("Bans", bans.to_string()),
            Field {
                name: crate::emoji::decorate(
                    crate::emoji::label(STATS_RELEASE_SECTION),
                    STATS_RELEASE_SECTION,
                ),
                value: releases,
                inline: false,
            },
        ],
        url: None,
    }
    .bounded()
}

/// One line per component and whether any component needs attention.
fn release_status_lines(updates: &[crate::db::ComponentUpdate], now: i64) -> (String, bool) {
    let mut lines = Vec::new();
    let mut attention = false;
    for component in ["bot", "api", "webui"] {
        let Some(item) = updates.iter().find(|item| item.component == component) else {
            lines.push(format!("**{component}:** not checked"));
            attention = true;
            continue;
        };
        let storage_drift = component == "webui" && item.state == "drift";
        let observation_fresh = item
            .observed_at
            .is_some_and(|at| now.saturating_sub(at) <= 7200)
            && item.state != "drift";
        let short_sha = running_short_sha(item);
        let (time, label) = match (
            item.installed_at,
            item.installed.as_ref(),
            item.observed.as_ref(),
        ) {
            (Some(time), Some(installed), Some(observed))
                if installed.source_sha == observed.source_sha =>
            {
                (Some(time), "installed")
            }
            _ => (item.observed.as_ref().map(|v| v.started_at), "first seen"),
        };
        let age_clause = time.filter(|_| observation_fresh).map(|time| {
            format!(
                "{} {}",
                label,
                format_compact_duration(now.saturating_sub(time).max(0) as u64)
            )
        });
        if let Some(reason) = release_status_reason(item, component, now) {
            let webui_unmanaged = reason == "webui not managed by updater";
            attention |= !webui_unmanaged;
            let sha_for_line = if webui_unmanaged {
                None
            } else {
                short_sha.as_deref()
            };
            let age_for_line = if webui_unmanaged { None } else { age_clause };
            let reason = if storage_drift && !webui_unmanaged {
                format!("Storage drift · {reason}")
            } else {
                reason
            };
            lines.push(release_status_line(
                component,
                sha_for_line,
                age_for_line,
                reason,
            ));
            continue;
        }
        // The channel check is fresh here, so its build stays visible even
        // when the running build cannot be compared with it.
        let candidate = item
            .candidate
            .as_ref()
            .filter(|release| is_ascii_hex_sha40(&release.source_sha));
        let channel_build =
            candidate.map(|release| format!("{} `{}`", release.channel, &release.source_sha[..7]));
        if !observation_fresh {
            let reason = if storage_drift {
                "Storage drift".to_string()
            } else if item.observed_at.is_none() {
                "unknown".to_string()
            } else {
                let hours = item
                    .observed_at
                    .map(|at| now.saturating_sub(at) / 3600)
                    .unwrap_or(0);
                format!("observation stale ({hours}h)")
            };
            let tail = match &channel_build {
                Some(build) => format!("{reason} · {build}"),
                None => reason,
            };
            attention = true;
            lines.push(release_status_line(component, None, None, tail));
            continue;
        }
        let running_source = item
            .observed
            .as_ref()
            .map(|observed| observed.source_sha.as_str())
            .filter(|sha| is_ascii_hex_sha40(sha));
        let availability = if let Some(candidate) = candidate {
            let same_source = running_source == Some(candidate.source_sha.as_str());
            // The installed digest describes the running image only when the
            // observation identifies that managed build. A built-in fallback
            // runs its baked source (`source_sha == base_image_sha`) while the
            // installed release is retained, and a same-source managed build
            // looks the same. WebUI observations come from verified readback.
            let running_managed = component == "webui"
                || item
                    .observed
                    .as_ref()
                    .is_some_and(|observed| observed.source_sha != observed.base_image_sha);
            let installed_digest = item
                .installed
                .as_ref()
                .filter(|installed| {
                    running_managed && running_source == Some(installed.source_sha.as_str())
                })
                .map(|installed| installed.digest.as_str());
            if same_source && installed_digest == Some(candidate.digest.as_str()) {
                "up to date"
            } else if same_source && installed_digest.is_some() {
                // The channel was republished at the running source.
                "source up to date (image digest differs)"
            } else if same_source {
                // No installed digest identifies the running image.
                "source up to date (image digest unverified)"
            } else if running_source.is_some() {
                // A channel can be republished from older source, so a
                // different SHA does not say which build is newer.
                "different source"
            } else {
                "running build unknown"
            }
        } else {
            "not checked"
        };
        attention |= availability != "up to date";
        let icon = release_status_icon(availability);
        // Name the channel build the running build was compared with.
        let tail = match &channel_build {
            Some(build) => format!("{build} · {availability} {icon}"),
            None => availability.into(),
        };
        lines.push(release_status_line(
            component,
            short_sha.as_deref(),
            age_clause,
            tail,
        ));
    }
    (lines.join("\n"), attention)
}

/// Plain-text stats header in the pre-embed layout. The plain text is used
/// for a custom response template's `{response}` and when Discord refuses the
/// embed for missing Embed Links. A missing case count means the guild store
/// or membership is unavailable.
pub fn stats_response(uptime_seconds: u64, cases: Option<i64>, warns: i64, bans: i64) -> String {
    render(
        "**📊 Stats (this server)**\n\n**⏱️ Uptime:** `{uptime}`\n**📋 Cases:** `{cases}`\n**⚠️ Warns:** `{warns}`\n**🔨 Bans:** `{bans}`",
        &BTreeMap::from([
            ("uptime".into(), format_compact_duration(uptime_seconds)),
            (
                "cases".into(),
                cases.map_or_else(|| "unavailable".into(), |count| count.to_string()),
            ),
            ("warns".into(), warns.to_string()),
            ("bans".into(), bans.to_string()),
        ]),
    )
}

/// Plain-text stats with the same release lines as the embed. None means the
/// release lookup failed.
pub fn stats_response_with_update_availability(
    uptime_seconds: u64,
    cases: Option<i64>,
    warns: i64,
    bans: i64,
    updates: Option<&[crate::db::ComponentUpdate]>,
    now: i64,
) -> String {
    let releases = match updates {
        Some(updates) => release_status_lines(updates, now).0,
        None => "unavailable".into(),
    };
    render(
        "{moderation}\n\n**Release status**\n{releases}",
        &BTreeMap::from([
            (
                "moderation".into(),
                stats_response(uptime_seconds, cases, warns, bans),
            ),
            ("releases".into(), releases),
        ]),
    )
}

/// Append the plain-text Container use section, with the embed's rows.
pub fn stats_text_with_container_use(
    moderation: String,
    bot: &crate::cgroup::ContainerSample,
    api: Option<&crate::cgroup::ContainerSample>,
) -> String {
    render(
        "{moderation}\n\n**Container use**\n{containers}",
        &BTreeMap::from([
            ("moderation".into(), moderation),
            ("containers".into(), container_use_section(bot, api)),
        ]),
    )
}

const CONTAINER_USE_TEMPLATE: &str = "\
**Bot CPU:** `{bot_cpu}`\n\
**Bot memory (real program use):** `{bot_memory}`\n\
**API CPU:** `{api_cpu}`\n\
**API memory (real program use):** `{api_memory}`";

/// Append the Container use section to a stats embed.
///
/// `api` stays `None` when no private reading arrived. Those rows then render
/// as `unavailable`, not zero. Which API copy answered is not shown. Memory a
/// host does not report is named as such. The bot sample is a cache copy;
/// this function does not read cgroup files or wait for a CPU sample.
pub fn stats_with_container_use(
    mut embed: crate::log_embeds::LogEmbed,
    bot: &crate::cgroup::ContainerSample,
    api: Option<&crate::cgroup::ContainerSample>,
) -> crate::log_embeds::LogEmbed {
    embed.fields.push(crate::log_embeds::Field {
        name: crate::emoji::decorate(
            crate::emoji::label(STATS_CONTAINER_SECTION),
            STATS_CONTAINER_SECTION,
        ),
        value: container_use_section(bot, api),
        inline: false,
    });
    embed.bounded()
}

fn container_use_section(
    bot: &crate::cgroup::ContainerSample,
    api: Option<&crate::cgroup::ContainerSample>,
) -> String {
    let (api_cpu, api_memory) = match api {
        Some(api) => (cpu_value(api), memory_value(api)),
        None => ("unavailable".to_string(), "unavailable".to_string()),
    };
    render(
        CONTAINER_USE_TEMPLATE,
        &BTreeMap::from([
            ("bot_cpu".into(), cpu_value(bot)),
            ("bot_memory".into(), memory_value(bot)),
            ("api_cpu".into(), api_cpu),
            ("api_memory".into(), api_memory),
        ]),
    )
}

fn cpu_value(sample: &crate::cgroup::ContainerSample) -> String {
    sample
        .cpu_tenths
        .map(format_cpu_tenths)
        .unwrap_or_else(|| "unavailable".to_string())
}

fn memory_value(sample: &crate::cgroup::ContainerSample) -> String {
    let Some(memory) = sample.memory else {
        return MEMORY_NOT_REPORTED.to_string();
    };
    let used = format_bytes(memory.program_bytes);
    let base = match memory.limit {
        crate::cgroup::MemoryLimit::Unlimited => format!("{used} / no limit"),
        crate::cgroup::MemoryLimit::Bytes(limit) => format!("{used} / {}", format_bytes(limit)),
    };
    match memory.source {
        crate::cgroup::MemorySource::CgroupStat => base,
        crate::cgroup::MemorySource::CgroupUsage => format!("{base} (includes page cache)"),
    }
}

fn format_cpu_tenths(tenths: u32) -> String {
    format!("{}.{}%", tenths / 10, tenths % 10)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes < KIB {
        return format!("{bytes} B");
    }
    let (unit, suffix) = if bytes < MIB {
        (KIB, "KiB")
    } else if bytes < GIB {
        (MIB, "MiB")
    } else {
        (GIB, "GiB")
    };
    let mut whole = bytes / unit;
    let mut frac = ((bytes % unit) * 10 + unit / 2) / unit;
    if frac >= 10 {
        whole += 1;
        frac = 0;
    }
    format!("{whole}.{frac} {suffix}")
}

/// Public project repository linked from `!about`. Self-hosted copies keep it.
const PROJECT_REPO_URL: &str = "https://github.com/jatmn/jModGuard";
/// Brand title of the `!about` embed.
const ABOUT_TITLE: &str = "🛡️ jModGuard";
/// `!about` accent color.
const ABOUT_COLOR: u32 = 0x8ab4f8;
const ABOUT_TAGLINE: &str =
    "A data-driven Discord moderation bot you can host for your own servers.";
const ABOUT_HIGHLIGHTS: &str = "\
• Automod for spam bots, floods, invites and bad words\n\
• Moderation commands with cases and escalation\n\
• Event logs sent to the channels you choose\n\
• Commands, rules and messages editable without code";
const ABOUT_GET: &str = "📥 Get jModGuard";
const ABOUT_VERSION: &str = "🏷️ Version";
const ABOUT_UPTIME: &str = "⏱️ Uptime";
const ABOUT_HIGHLIGHTS_LABEL: &str = "✨ Highlights";
const ABOUT_START: &str = "🧭 Get started";
const ABOUT_LINKS: &str = "🔗 Links";
const ABOUT_INSTANCE: &str = "🏠 This instance";
const ABOUT_INSTANCE_MAX: usize = 200;
/// Longest guild prefix `!about` shows in its help hint; longer ones show `/help`.
const ABOUT_PREFIX_MAX: usize = 32;

/// Public facts for `!about`. It holds no Discord application, client, server
/// or user IDs, hostnames or internal addresses; the only configured values
/// are the Web UI URL, shown only as a public HTTPS origin, and the operator line.
/// There is no bot avatar: Discord's custom-avatar URL contains the bot's user ID.
pub struct About<'a> {
    pub version: &'a str,
    pub uptime_seconds: u64,
    /// Command prefix for this server, shown only through `about_help_hint`.
    pub prefix: &'a str,
    /// `bot.about_webui_url` as configured.
    pub webui_url: &'a str,
    /// `bot.about_instance` as configured.
    pub instance: &'a str,
}

/// Whether `text` holds a Discord ID (application, server, channel or user
/// snowflake): a run of 17 or more ASCII digits.
fn has_discord_id(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_digit())
        .any(|run| run.len() >= 17)
}

/// The origin of a configured Web UI URL when it is a public HTTPS address: a
/// dotted DNS name with no credentials, IP literal, Discord ID or local,
/// internal or reserved name. Paths are dropped and an ID-bearing host is
/// refused so a configured URL cannot carry a server ID.
/// A name passing this check may still resolve only on a private network.
pub fn public_webui_url(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let Some(url::Host::Domain(host)) = url.host() else {
        return None;
    };
    // At most one trailing dot (the DNS root); `a.org..` has an empty label.
    let host = host.strip_suffix('.').unwrap_or(host);
    // URL parsing accepts characters such as `)` and `*` in a host; a DNS name
    // has only letters, digits and inner hyphens (IDNs arrive as punycode).
    let dns_label = |label: &str| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    // Local/internal suffixes plus special-use names that never resolve
    // publicly (RFC 6761, RFC 7686, RFC 9476).
    let local = [
        "localhost",
        "local",
        "localdomain",
        "internal",
        "intranet",
        "lan",
        "home",
        "corp",
        "home.arpa",
        "test",
        "invalid",
        "example",
        "onion",
        "alt",
    ];
    if !host.contains('.')
        || has_discord_id(host)
        || !host.split('.').all(dns_label)
        || local
            .iter()
            .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// Where the `!about` version links: the changelog. The binary only knows its
/// Cargo version, and main and nightly images report the last stable version
/// (docs/RELEASES.md), so a release-tag link could point at older code than the
/// running build.
fn about_version_url() -> String {
    format!("{PROJECT_REPO_URL}/blob/main/CHANGELOG.md")
}

/// The `!about` help pointer, shared by the embed and the plain text. The guild
/// prefix is free text from settings, so it is shown only when it cannot change
/// the output: a Discord ID (a mention prefix carries the bot's application ID),
/// a backtick (it would end the code span and let the rest render as Markdown or
/// a link), a line break or other control character, or a prefix longer than
/// [`ABOUT_PREFIX_MAX`] (Discord's length limits would clip the closing backtick)
/// falls back to `/help`.
fn about_help_hint(prefix: &str) -> String {
    let plain = !has_discord_id(prefix)
        && !prefix.is_empty()
        && prefix.chars().count() <= ABOUT_PREFIX_MAX
        && !prefix
            .chars()
            .any(|c| c == '`' || c.is_control() || (c.is_whitespace() && c != ' '));
    let command = if plain {
        format!("{prefix}help")
    } else {
        "/help".into()
    };
    format!("{} lists commands.", inline_code(&command))
}

fn about_instance_line(instance: &str) -> Option<String> {
    let line = instance.split_whitespace().collect::<Vec<_>>().join(" ");
    (!line.is_empty()).then(|| crate::log_embeds::clip(&line, ABOUT_INSTANCE_MAX))
}

/// Branded `!about` embed: project link, version, uptime, highlights and
/// pointers. Uses only public project URLs and the checked Web UI origin.
pub fn about_embed(about: &About<'_>) -> crate::log_embeds::LogEmbed {
    use crate::log_embeds::{Field, LogEmbed};
    let field = |name: &str, value: String, inline: bool| Field {
        name: name.into(),
        value,
        inline,
    };
    let repo_label = PROJECT_REPO_URL.trim_start_matches("https://");
    let webui = match public_webui_url(about.webui_url) {
        Some(url) => format!("Manage settings in the [Web UI]({url})."),
        None => "Server admins manage settings in the Web UI.".into(),
    };
    let mut fields = vec![
        field(
            ABOUT_GET,
            format!(
                "**[{repo_label}]({PROJECT_REPO_URL})**\nFree to download and host for your own server."
            ),
            false,
        ),
        field(
            ABOUT_VERSION,
            format!("[v{}]({})", about.version, about_version_url()),
            true,
        ),
        field(
            ABOUT_UPTIME,
            inline_code(&format_duration(about.uptime_seconds)),
            true,
        ),
        field(ABOUT_HIGHLIGHTS_LABEL, ABOUT_HIGHLIGHTS.into(), false),
        field(
            ABOUT_START,
            format!("{}\n{webui}", about_help_hint(about.prefix)),
            false,
        ),
        field(
            ABOUT_LINKS,
            format!(
                "[Docs]({PROJECT_REPO_URL}/tree/main/docs) · [Changelog]({PROJECT_REPO_URL}/blob/main/CHANGELOG.md) · [License]({PROJECT_REPO_URL}/blob/main/LICENSE.md)"
            ),
            false,
        ),
    ];
    if let Some(line) = about_instance_line(about.instance) {
        fields.push(field(ABOUT_INSTANCE, line, false));
    }
    LogEmbed {
        title: ABOUT_TITLE.into(),
        color: ABOUT_COLOR,
        description: ABOUT_TAGLINE.into(),
        fields,
        url: Some(PROJECT_REPO_URL.into()),
    }
    .bounded()
}

/// Plain-text `!about` for a `{response}` template and for channels where
/// Discord refuses embeds. Same facts as [`about_embed`].
pub fn about_text(about: &About<'_>) -> String {
    let mut lines = vec![
        format!("**{ABOUT_TITLE}** — {ABOUT_TAGLINE}"),
        format!("Get it: <{PROJECT_REPO_URL}>"),
        format!("Version: v{} (<{}>)", about.version, about_version_url()),
        format!(
            "Uptime: {}",
            inline_code(&format_duration(about.uptime_seconds))
        ),
        ABOUT_HIGHLIGHTS.into(),
        about_help_hint(about.prefix),
    ];
    if let Some(url) = public_webui_url(about.webui_url) {
        lines.push(format!("Web UI: <{url}>"));
    }
    lines.push(format!(
        "Docs: <{PROJECT_REPO_URL}/tree/main/docs> · License: <{PROJECT_REPO_URL}/blob/main/LICENSE.md>"
    ));
    if let Some(line) = about_instance_line(about.instance) {
        lines.push(format!("This instance: {line}"));
    }
    lines.join("\n")
}

/// Renders a template, replacing `{variable}` tokens with values from `vars`.
/// Unknown tokens are left untouched so template mistakes are visible.
pub fn render(template: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    for chunk in template.split_inclusive('}') {
        if let Some(body) = chunk.strip_suffix('}') {
            // The first recognized opening brace wins, even when a key
            // itself contains an opening brace.
            if let Some((start, value)) = body
                .match_indices('{')
                .find_map(|(start, _)| vars.get(&body[start + 1..]).map(|value| (start, value)))
            {
                out.push_str(&body[..start]);
                out.push_str(value);
                continue;
            }
        }
        out.push_str(chunk);
    }
    out
}

/// Render a Discord-sized report without first allocating an expanded message.
/// The limit counts UTF-16 units; unknown tokens retain the normal renderer's behavior.
pub fn render_bounded(template: &str, vars: &BTreeMap<String, String>, max_units: usize) -> String {
    bounded_output(template, max_units, |key| vars.get(key).map(String::as_str)).0
}

fn bounded_output<'a>(
    template: &str,
    max_units: usize,
    lookup: impl Fn(&str) -> Option<&'a str>,
) -> (String, usize) {
    let (mut out, mut remaining, complete) = expand_within(template, max_units, lookup);
    if !complete && max_units > 0 {
        // Make room for the marker even if the previous character used two units.
        if remaining == 0 {
            remaining = out
                .pop()
                .expect("nonempty output used the positive budget")
                .len_utf16();
        }
        out.push('…');
        remaining -= 1;
    }
    (out, remaining)
}

/// The complete rendering when it fits in `max_units` UTF-16 units, otherwise `None`.
/// Expansion stops at the limit, so an oversized candidate is never allocated in full.
pub fn render_within(
    template: &str,
    vars: &BTreeMap<String, String>,
    max_units: usize,
) -> Option<String> {
    let (out, _, complete) =
        expand_within(template, max_units, |key| vars.get(key).map(String::as_str));
    complete.then_some(out)
}

/// Expanded prefix that fits, the units left, and whether the whole template fit.
fn expand_within<'a>(
    template: &str,
    max_units: usize,
    lookup: impl Fn(&str) -> Option<&'a str>,
) -> (String, usize, bool) {
    let mut out = String::new();
    let mut remaining = max_units;
    let mut append = |text: &str| {
        for ch in text.chars() {
            if ch.len_utf16() > remaining {
                return false;
            }
            out.push(ch);
            remaining -= ch.len_utf16();
        }
        true
    };
    for chunk in template.split_inclusive('}') {
        let complete = if chunk.ends_with('}') {
            if let Some(start) = chunk.rfind('{') {
                if let Some(value) = lookup(&chunk[start + 1..chunk.len() - 1]) {
                    append(&chunk[..start]) && append(value)
                } else {
                    append(chunk)
                }
            } else {
                append(chunk)
            }
        } else {
            append(chunk)
        };
        if !complete {
            return (out, remaining, false);
        }
    }
    (out, remaining, true)
}

/// UTF-16 units still available for one template substitution after rendering the rest.
pub fn substitution_budget(
    template: &str,
    vars: &BTreeMap<String, String>,
    key: &str,
    max_units: usize,
) -> usize {
    bounded_output(template, max_units, |token| {
        if key == token {
            Some("")
        } else {
            vars.get(token).map(String::as_str)
        }
    })
    .1
}

/// Builds the standard variable map for a user.
pub fn user_vars(user_id: u64, username: &str, display_name: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("user".into(), display_name.to_string());
    m.insert("user_id".into(), user_id.to_string());
    m.insert("mention".into(), format!("<@{}>", user_id));
    m.insert("username".into(), username.to_string());
    m
}

#[cfg(test)]
mod presentation_tests {
    use super::*;
    use crate::db::{
        ComponentObservation, ComponentRelease, ComponentUpdate, test_observation, test_release,
    };

    const SOURCE: &str = "abcdef0123456789abcdef0123456789abcdef01";

    #[test]
    fn compact_duration_boundaries_and_intermediate_zeros() {
        for (seconds, expected) in [
            (0, "0s"),
            (60, "1m"),
            (818, "13m 38s"),
            (86438, "1d 0h 0m 38s"),
            (2592000, "1mo"),
            (6062706, "2mo 1w 3d 4h 5m 6s"),
            (31_103_999, "11mo 4w 1d 23h 59m 59s"),
            (31_104_000, "1y"), // 360 days = twelve fixed 30-day months.
            (31_104_001, "1y 0mo 0w 0d 0h 0m 1s"),
            (365 * 86_400, "1y 0mo 0w 5d"),
            (285_120_000, "9y 2mo"), // Previously 110mo.
        ] {
            assert_eq!(format_duration(seconds), expected, "{seconds}");
            assert_eq!(format_compact_duration(seconds), expected, "{seconds}");
        }
    }

    /// Discord snowflakes (application, client, server and user IDs) are 17+ digits.
    fn has_snowflake(text: &str) -> bool {
        text.split(|c: char| !c.is_ascii_digit())
            .any(|run| run.len() >= 17)
    }

    fn about_start(webui_url: &str, instance: &str) -> String {
        let embed = about_embed(&About {
            version: "0.2.1",
            uptime_seconds: 342,
            prefix: "?",
            webui_url,
            instance,
        });
        let start = embed.fields.iter().find(|f| f.name == ABOUT_START).unwrap();
        start.value.clone()
    }

    #[test]
    fn about_shows_no_deployment_identifiers() {
        let id = "1234567890123456789";
        let about = About {
            version: "0.2.1",
            uptime_seconds: 342,
            prefix: "?",
            // A configured path or query could carry a server ID; only the origin is shown.
            webui_url: &format!(" https://Mod.Example.org/guilds/{id}?client_id={id} "),
            instance: "Hosted by\nExample   Community",
        };
        let embed = about_embed(&about);
        let text = about_text(&about);
        // Everything sent is free of IDs and links only to the public project or
        // the accepted Web UI origin. The whole serialized embed is scanned so
        // every field it carries, including any image URL, is covered: `"`
        // starts a JSON URL value, `(` a Markdown link and `<` a plain-text link.
        let public_only = |value: &str| {
            assert!(!has_snowflake(value), "{value}");
            for link in value
                .split(['(', '<', '"'])
                .skip(1)
                .filter(|s| s.starts_with("http"))
            {
                assert!(
                    link.starts_with("https://github.com/jatmn/jModGuard")
                        || link.starts_with("https://mod.example.org)")
                        || link.starts_with("https://mod.example.org>"),
                    "{link}"
                );
            }
        };
        public_only(&serde_json::to_string(&embed).unwrap());
        public_only(&text);
        // The guild prefix is free text from settings. A mention prefix carries
        // the bot's ID, and a backtick, a line break or a prefix long enough for
        // Discord's limits to clip the closing backtick would let the rest render
        // as Markdown, so such prefixes point at `/help` in both formats instead.
        let long_prefix = format!("[x](https://evil.example.org){}", "a".repeat(2000));
        for prefix in [
            "<@123456789012345678>",
            "<@!123456789012345678>",
            "1234567890123456789",
            "a` [x](https://evil.example.org) `",
            "a\n[x](https://evil.example.org)",
            "a\u{2028}[x](https://evil.example.org)",
            long_prefix.as_str(),
        ] {
            let about = About { prefix, ..about };
            let embed = about_embed(&about);
            let text = about_text(&about);
            let start = embed.fields.iter().find(|f| f.name == ABOUT_START).unwrap();
            assert!(
                start.value.starts_with("`/help` lists commands.\n"),
                "{prefix:?}: {}",
                start.value
            );
            assert!(
                text.contains("\n`/help` lists commands.\n"),
                "{prefix:?}: {text}"
            );
            public_only(&serde_json::to_string(&embed).unwrap());
            public_only(&text);
        }
    }

    #[test]
    fn about_shows_the_web_ui_link_only_for_a_public_https_url() {
        for internal in [
            "https://user:secret@mod.example.org",
            // A reserved special-use name never resolves publicly.
            "https://dash.test",
            // Not DNS names: `)` would end the Markdown link at `https://a`.
            "https://a).evil.example.org",
            // Dropping the path is not enough: a per-server host can carry an ID.
            "https://123456789012345678.dash.example.org",
            "https://g-123456789012345678.example.org/",
        ] {
            let start = about_start(internal, "");
            assert_eq!(
                start, "`?help` lists commands.\nServer admins manage settings in the Web UI.",
                "{internal}"
            );
            let text = about_text(&About {
                version: "0.2.1",
                uptime_seconds: 342,
                prefix: "?",
                webui_url: internal,
                instance: "",
            });
            assert!(!text.contains("Web UI"), "{internal}: {text}");
        }
        assert!(
            about_start("https://mod.example.org:8443/", "")
                .contains("(https://mod.example.org:8443)")
        );
    }

    /// An API row whose candidate is `SOURCE` at digest `b`.
    fn api_row(
        checked_at: i64,
        observed: Option<ComponentObservation>,
        observed_at: Option<i64>,
    ) -> ComponentUpdate {
        ComponentUpdate {
            component: "api".into(),
            channel: "latest".into(),
            cadence: "off".into(),
            candidate: Some(release_at(SOURCE, 'b')),
            checked_at: Some(checked_at),
            check_error: None,
            desired: None,
            desired_launcher: None,
            installed: None,
            installed_launcher: None,
            launcher_sha256: None,
            launcher_installed_at: None,
            previous: None,
            observed,
            observed_at,
            installed_at: None,
            state: "running".into(),
            last_error: None,
        }
    }

    fn release_at(source_sha: &str, digest: char) -> ComponentRelease {
        ComponentRelease {
            source_sha: source_sha.into(),
            ..test_release("api", digest)
        }
    }

    /// The row's release status line, with the layout the stats embed shows.
    fn release_line(row: ComponentUpdate, now: i64) -> String {
        let prefix = format!("**{}:**", row.component);
        let embed = stats_embed(20, Some(1), 2, 3, Some(&[row]), now);
        let name = crate::emoji::label(STATS_RELEASE_SECTION).unwrap();
        let name = format!("{name} {STATS_RELEASE_SECTION}");
        let field = embed.fields.iter().find(|field| field.name == name);
        field
            .unwrap_or_else(|| panic!("{name} missing from {embed:?}"))
            .value
            .lines()
            .find(|line| line.starts_with(&prefix))
            .unwrap()
            .to_owned()
    }

    #[test]
    fn status_shows_only_a_safe_reason_when_a_release_check_fails() {
        for (error, reason) in [
            ("registry returned HTTP 429 Too Many Requests", "HTTP 429"),
            (
                "HTTP status server error (503 Service Unavailable)",
                "HTTP 503",
            ),
            ("release lookup timed out", "timeout"),
            // reqwest timeouts as persisted through `{error:#}`.
            ("error sending request: operation timed out", "timeout"),
            (
                "request or response body error: operation timed out",
                "timeout",
            ),
            ("unsupported base ABI", "unsupported image ABI"),
            (
                "registry returned HTTP 429123 at https://private.example/192.0.2.1",
                "release source error",
            ),
        ] {
            let mut row = api_row(1_100, Some(test_observation(SOURCE, 900)), Some(1_000));
            row.check_error = Some(error.into());
            let api = release_line(row, 1_200);
            assert_eq!(
                api,
                format!("**api:** `abcdef0` · `first seen 5m` · check failed ({reason})")
            );
        }
    }

    #[test]
    fn status_reports_confirmed_webui_storage_drift() {
        let mut row = api_row(1_100, None, None);
        row.component = "webui".into();
        row.candidate.as_mut().unwrap().component = "webui".into();
        row.installed = row.candidate.clone();
        let webui_line = |row: &ComponentUpdate| release_line(row.clone(), 1_200);
        assert_eq!(webui_line(&row), "**webui:** unknown · latest `abcdef0`");

        row.state = "drift".into();
        assert_eq!(
            webui_line(&row),
            "**webui:** Storage drift · latest `abcdef0`"
        );

        row.check_error = Some("registry returned HTTP 503".into());
        assert_eq!(
            webui_line(&row),
            "**webui:** Storage drift · check failed (HTTP 503)"
        );
    }

    #[test]
    fn status_compares_running_and_published_builds_after_a_fresh_check() {
        let mut row = api_row(1_100, Some(test_observation(SOURCE, 900)), Some(1_000));
        row.installed = row.candidate.clone();
        let api = release_line(row, 1_200);
        assert!(api.contains("`abcdef0`"), "{api}");
        assert!(api.ends_with("latest `abcdef0` · up to date ✅"), "{api}");
        assert!(!api.contains("not checked"), "{api}");
        assert!(!api.contains("check stale"), "{api}");
        assert!(!api.contains("check failed"), "{api}");
        assert!(!api.contains('❓'), "{api}");

        let running = "1234567890abcdef1234567890abcdef12345678";
        let row = api_row(1_100, Some(test_observation(running, 900)), Some(1_000));
        let api = release_line(row, 1_200);
        assert!(api.starts_with("**api:** `1234567`"), "{api}");
        assert!(
            api.ends_with("latest `abcdef0` · different source ↔️"),
            "{api}"
        );

        // The channel was republished at the running source with a new digest.
        let mut row = api_row(1_100, Some(test_observation(SOURCE, 900)), Some(1_000));
        row.installed = Some(release_at(SOURCE, 'e'));
        let api = release_line(row, 1_200);
        assert!(
            api.ends_with("latest `abcdef0` · source up to date (image digest differs) ⚠️"),
            "{api}"
        );
        assert!(!api.contains("not checked"), "{api}");

        // A built-in fallback binary runs the candidate source while the
        // installed release names other source, so its digest is unknown.
        let mut row = api_row(1_100, Some(test_observation(SOURCE, 900)), Some(1_000));
        row.observed.as_mut().unwrap().base_image_sha = SOURCE.into();
        row.installed = Some(release_at(&"e".repeat(40), 'e'));
        let api = release_line(row, 1_200);
        assert!(
            api.ends_with("latest `abcdef0` · source up to date (image digest unverified) ⚠️"),
            "{api}"
        );

        // After a same-source rebuild, a baked fallback and the retained
        // managed install share the source, so the retained digest does not
        // identify the running image either way.
        for retained in ['b', 'e'] {
            let mut row = api_row(1_100, Some(test_observation(SOURCE, 900)), Some(1_000));
            row.observed.as_mut().unwrap().base_image_sha = SOURCE.into();
            row.installed = Some(release_at(SOURCE, retained));
            let api = release_line(row, 1_200);
            assert!(
                api.ends_with("latest `abcdef0` · source up to date (image digest unverified) ⚠️"),
                "{retained}: {api}"
            );
        }

        // A fresh channel result stays visible when the running build cannot
        // be compared with it, and nothing claims that the builds match.
        let fresh = |installed: Option<ComponentRelease>, observed, observed_at| {
            let mut row = api_row(9_000, observed, observed_at);
            row.installed = installed;
            release_line(row, 9_100)
        };
        assert_eq!(
            fresh(None, Some(test_observation(SOURCE, 900)), Some(1_000)),
            "**api:** observation stale (2h) · latest `abcdef0`"
        );
        assert_eq!(
            fresh(
                Some(release_at(SOURCE, 'b')),
                Some(test_observation(SOURCE, 900)),
                Some(1_000),
            ),
            "**api:** observation stale (2h) · latest `abcdef0`"
        );
        assert_eq!(
            fresh(None, None, None),
            "**api:** unknown · latest `abcdef0`"
        );
        // A managed build at the candidate source without an installed record.
        assert!(
            fresh(None, Some(test_observation(SOURCE, 900)), Some(9_000))
                .ends_with("latest `abcdef0` · source up to date (image digest unverified) ⚠️")
        );
        assert!(
            fresh(
                None,
                Some(test_observation("not-a-source-sha", 900)),
                Some(9_000)
            )
            .ends_with("latest `abcdef0` · running build unknown ❓")
        );
    }
}
