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
mod bounded_tests {
    use super::*;
    #[test]
    fn render_uses_the_first_recognized_opening_before_each_close() {
        let vars = BTreeMap::from([
            ("".into(), "empty".into()),
            ("名".into(), "{raw}".into()),
            ("a{名".into(), "outer".into()),
        ]);
        for (template, expected) in [
            ("{} {名}", "empty {raw}"),
            ("{a{名}}", "outer}"),
            ("{x{名}}", "{x{raw}}"),
            ("before}{unfinished{{", "before}{unfinished{{"),
        ] {
            assert_eq!(render(template, &vars), expected);
        }
    }

    #[test]
    fn bounded_render_preserves_template_semantics() {
        // Expected text follows docs/TEMPLATES.md: unknown variables and stray braces
        // stay literal, and a substituted value is not rendered again. Pin both
        // renderers to it so a change shared by both cannot pass as agreement.
        let vars = BTreeMap::from([("user".into(), "alice {unknown}".into())]);
        for (template, expected) in [
            ("hi {user}", "hi alice {unknown}"),
            ("hi {user}, {missing}!", "hi alice {unknown}, {missing}!"),
            ("{{user}}", "{alice {unknown}}"),
            ("{unknown} {user}", "{unknown} alice {unknown}"),
            ("literal {", "literal {"),
            ("{outer {user} tail", "{outer alice {unknown} tail"),
        ] {
            assert_eq!(render(template, &vars), expected, "{template:?}");
            assert_eq!(
                render_bounded(template, &vars, 2000),
                expected,
                "{template:?}"
            );
        }
    }
    #[test]
    fn oversized_substitutions_stop_at_unicode_budget() {
        let vars = BTreeMap::from([("body".into(), "🦀".repeat(10_000))]);
        for limit in [0, 1, 2, 3, 1999, 2000] {
            let out = render_bounded("{body}{body}{body}", &vars, limit);
            assert!(out.encode_utf16().count() <= limit);
            if limit > 0 {
                assert!(out.ends_with('…'));
            }
        }
    }
    #[test]
    fn substitution_budget_matches_rendering_with_an_empty_value() {
        for template in [
            "{key}💬{key}",
            "{{key}} {missing}",
            "{key}{other}",
            "{key",
            "",
        ] {
            for key in ["key", "missing", "other"] {
                let vars = BTreeMap::from([
                    ("other".into(), "🦀🦀x".into()),
                    ("key".into(), "saved".into()),
                ]);
                let mut blank = vars.clone();
                blank.insert(key.into(), String::new());
                for limit in 0..12 {
                    let used = render_bounded(template, &blank, limit)
                        .encode_utf16()
                        .count();
                    assert_eq!(
                        substitution_budget(template, &vars, key, limit),
                        limit - used
                    );
                }
            }
        }
    }

    #[test]
    fn render_within_reports_whether_the_complete_expansion_fit() {
        let exact_ellipsis = format!("{}…", "a".repeat(1999));
        let over_ellipsis = format!("{}…", "a".repeat(2000));
        let crabs = "🦀".repeat(1000);
        let odd_crabs = format!("a{crabs}");
        let half = format!("{}|", "🦀".repeat(500));
        for (template, body, limit, fits) in [
            ("{body}", exact_ellipsis.as_str(), 2000, true),
            ("{body}", over_ellipsis.as_str(), 2000, false),
            ("{body}", crabs.as_str(), 2000, true),
            ("{body}", odd_crabs.as_str(), 2000, false),
            ("{body}", odd_crabs.as_str(), 2001, true),
            ("{body}{body}", half.as_str(), 2002, true),
            ("{body}{body}", half.as_str(), 2001, false),
            ("{body} {missing} {body}", half.as_str(), 2013, true),
            ("{body} {missing} {body}", half.as_str(), 2012, false),
        ] {
            let vars = BTreeMap::from([("body".to_string(), body.to_string())]);
            let full = render(template, &vars);
            assert_eq!(
                full.encode_utf16().count() <= limit,
                fits,
                "{template:?} {limit}"
            );
            let within = render_within(template, &vars, limit);
            assert_eq!(within, fits.then(|| full.clone()), "{template:?} {limit}");
            if fits {
                assert_eq!(render_bounded(template, &vars, limit), full);
            }
        }
        // A truncated render can end exactly like a complete one, so callers
        // cannot infer completion from the marker.
        let over = BTreeMap::from([("body".to_string(), over_ellipsis)]);
        assert_eq!(render_bounded("{body}", &over, 2000), exact_ellipsis);
        assert_eq!(render_within("{body}", &over, 2000), None);
    }
}

#[cfg(test)]
mod presentation_tests {
    use super::*;

    #[test]
    fn compact_duration_boundaries_and_intermediate_zeros() {
        for (seconds, expected) in [
            (0, "0s"),
            (1, "1s"),
            (59, "59s"),
            (60, "1m"),
            (61, "1m 1s"),
            (216, "3m 36s"),
            (818, "13m 38s"),
            (3600, "1h"),
            (86400, "1d"),
            (86438, "1d 0h 0m 38s"),
            (259200, "3d"),
            (604800, "1w"),
            (2591999, "4w 1d 23h 59m 59s"),
            (2592000, "1mo"),
            (5184001, "2mo 0w 0d 0h 0m 1s"),
            (6062706, "2mo 1w 3d 4h 5m 6s"),
            (31_103_999, "11mo 4w 1d 23h 59m 59s"),
            (31_104_000, "1y"), // 360 days = twelve fixed 30-day months.
            (31_104_001, "1y 0mo 0w 0d 0h 0m 1s"),
            (361 * 86_400, "1y 0mo 0w 1d"),
            (364 * 86_400, "1y 0mo 0w 4d"),
            (365 * 86_400, "1y 0mo 0w 5d"),
            (62_208_000, "2y"),
            (285_120_000, "9y 2mo"), // Previously 110mo.
            (285_998_706, "9y 2mo 1w 3d 4h 5m 6s"),
        ] {
            assert_eq!(format_duration(seconds), expected, "{seconds}");
            assert_eq!(format_compact_duration(seconds), expected, "{seconds}");
        }
    }

    #[test]
    fn compact_duration_recovers_seconds_and_keeps_all_intermediate_units() {
        let units = [
            ("y", 31_104_000u64),
            ("mo", 2_592_000),
            ("w", 604_800),
            ("d", 86_400),
            ("h", 3600),
            ("m", 60),
            ("s", 1),
        ];
        for (_, scale) in units {
            for multiple in [1, 2, 7, 12, 30, 59, 60, u64::MAX / scale] {
                let base = multiple * scale;
                for seconds in [base.saturating_sub(1), base, base.saturating_add(1)] {
                    let rendered = format_duration(seconds);
                    let mut total = 0u64;
                    let mut previous = None;
                    for token in rendered.split_whitespace() {
                        let end = token.find(|c: char| !c.is_ascii_digit()).unwrap();
                        let value: u64 = token[..end].parse().unwrap();
                        let index = units
                            .iter()
                            .position(|(unit, _)| unit == &&token[end..])
                            .unwrap();
                        if let Some(last) = previous {
                            assert_eq!(index, last + 1, "{rendered}");
                        }
                        total += value * units[index].1;
                        previous = Some(index);
                    }
                    assert_eq!(total, seconds, "{rendered}");
                    assert_eq!(format_compact_duration(seconds), rendered);
                }
            }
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
    fn about_embed_links_the_repo_and_shows_no_deployment_identifiers() {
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
        assert_eq!(embed.title, "🛡️ jModGuard");
        assert_eq!(
            embed.url.as_deref(),
            Some("https://github.com/jatmn/jModGuard")
        );
        assert_eq!(embed.color, ABOUT_COLOR);
        assert_eq!(embed.description, ABOUT_TAGLINE);
        let fields = embed
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.value.as_str(), f.inline))
            .collect::<Vec<_>>();
        assert_eq!(
            fields,
            [
                (
                    ABOUT_GET,
                    "**[github.com/jatmn/jModGuard](https://github.com/jatmn/jModGuard)**\nFree to download and host for your own server.",
                    false
                ),
                (
                    ABOUT_VERSION,
                    "[v0.2.1](https://github.com/jatmn/jModGuard/blob/main/CHANGELOG.md)",
                    true
                ),
                (ABOUT_UPTIME, "`5m 42s`", true),
                (ABOUT_HIGHLIGHTS_LABEL, ABOUT_HIGHLIGHTS, false),
                (
                    ABOUT_START,
                    "`?help` lists commands.\nManage settings in the [Web UI](https://mod.example.org).",
                    false
                ),
                (
                    ABOUT_LINKS,
                    "[Docs](https://github.com/jatmn/jModGuard/tree/main/docs) · [Changelog](https://github.com/jatmn/jModGuard/blob/main/CHANGELOG.md) · [License](https://github.com/jatmn/jModGuard/blob/main/LICENSE.md)",
                    false
                ),
                (ABOUT_INSTANCE, "Hosted by Example Community", false),
            ]
        );
        let text = about_text(&about);
        assert_eq!(
            text,
            format!(
                "**🛡️ jModGuard** — {ABOUT_TAGLINE}\n\
                 Get it: <https://github.com/jatmn/jModGuard>\n\
                 Version: v0.2.1 (<https://github.com/jatmn/jModGuard/blob/main/CHANGELOG.md>)\n\
                 Uptime: `5m 42s`\n\
                 {ABOUT_HIGHLIGHTS}\n\
                 `?help` lists commands.\n\
                 Web UI: <https://mod.example.org>\n\
                 Docs: <https://github.com/jatmn/jModGuard/tree/main/docs> · License: <https://github.com/jatmn/jModGuard/blob/main/LICENSE.md>\n\
                 This instance: Hosted by Example Community"
            )
        );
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
        // Ordinary prefixes, including ones with digits or an inner space, keep
        // the exact hint.
        for prefix in ["!", "jm!", "mod 2"] {
            let hint = format!("`{prefix}help` lists commands.");
            let about = About { prefix, ..about };
            assert!(about_text(&about).contains(&hint), "{prefix:?}");
            let embed = about_embed(&about);
            let start = embed.fields.iter().find(|f| f.name == ABOUT_START).unwrap();
            assert!(start.value.starts_with(&hint), "{prefix:?}");
        }
        let long = "x".repeat(500);
        let clipped = about_embed(&About {
            instance: &long,
            ..about
        });
        let line = &clipped.fields.last().unwrap().value;
        assert_eq!(line.encode_utf16().count(), ABOUT_INSTANCE_MAX);
    }

    #[test]
    fn about_shows_the_web_ui_link_only_for_a_public_https_url() {
        for internal in [
            "",
            "not a url",
            "http://mod.example.org",
            "https://localhost:8080",
            "https://127.0.0.1",
            "https://10.0.0.5",
            "https://[::1]:8080",
            "https://jmodguard-api",
            "https://api.internal",
            "https://bot.lan",
            "https://web.home.arpa",
            "https://user:secret@mod.example.org",
            // Reserved special-use names never resolve publicly.
            "https://dash.test",
            "https://mod.invalid",
            "https://mod.example",
            "https://mod.onion",
            "https://mod.alt",
            // Not DNS names: `)` would end the Markdown link at `https://a`.
            "https://a).evil.example.org",
            "https://mod*x.example.org",
            "https://-mod.example.org",
            "https://mod.example.org..",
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
        // A fully qualified name with its root dot stays accepted.
        assert!(about_start("https://mod.example.org.", "").contains("(https://mod.example.org.)"));
        // An internationalized name arrives as punycode and stays accepted.
        assert!(
            about_start("https://bücher.example.org", "")
                .contains("(https://xn--bcher-kva.example.org)")
        );
    }

    #[test]
    fn about_links_a_prerelease_version_to_the_changelog() {
        let embed = about_embed(&About {
            version: "0.3.0-rc.1",
            uptime_seconds: 0,
            prefix: "!",
            webui_url: "",
            instance: "",
        });
        let version = embed
            .fields
            .iter()
            .find(|f| f.name == ABOUT_VERSION)
            .unwrap();
        assert_eq!(
            version.value,
            "[v0.3.0-rc.1](https://github.com/jatmn/jModGuard/blob/main/CHANGELOG.md)"
        );
        assert!(embed.fields.iter().all(|f| f.name != ABOUT_INSTANCE));
    }

    /// Release status field value, with the line layout the stats embed shows.
    fn release_text(updates: &[crate::db::ComponentUpdate], now: i64) -> String {
        let embed = stats_embed(20, Some(1), 2, 3, Some(updates), now);
        field(&embed, STATS_RELEASE_SECTION).value.clone()
    }

    fn field<'a>(
        embed: &'a crate::log_embeds::LogEmbed,
        name: &str,
    ) -> &'a crate::log_embeds::Field {
        embed
            .fields
            .iter()
            .find(|field| field.name == format!("{} {name}", crate::emoji::label(name).unwrap()))
            .unwrap_or_else(|| panic!("{name} missing from {embed:?}"))
    }

    fn container_text(
        bot: &crate::cgroup::ContainerSample,
        api: Option<&crate::cgroup::ContainerSample>,
    ) -> String {
        let embed = stats_with_container_use(stats_embed(0, Some(0), 0, 0, None, 0), bot, api);
        field(&embed, STATS_CONTAINER_SECTION).value.clone()
    }

    #[test]
    fn screenshot_stats_preview() {
        use crate::log_embeds::Field;
        let embed = stats_embed(
            std::time::Duration::from_secs_f64(1361.499531819).as_secs(),
            Some(0),
            0,
            1,
            Some(&[]),
            1_000,
        );
        assert_eq!(embed.title, format!("{} Status", crate::emoji::STATUS));
        assert_eq!(embed.description, "**Server stats**");
        let stat = |name: &str, value: &str| Field {
            name: format!("{} {name}", crate::emoji::label(name).unwrap()),
            value: value.into(),
            inline: true,
        };
        assert_eq!(
            embed.fields[..4],
            [
                stat("Uptime", "`22m 41s`"),
                stat("Cases", "`0`"),
                stat("Warns", "`0`"),
                stat("Bans", "`1`"),
            ]
        );
        assert_eq!(
            embed.fields[4].name,
            format!(
                "{} Release status",
                crate::emoji::label("Release status").unwrap()
            )
        );
        assert!(!embed.fields[4].inline);
        assert_eq!(embed.fields.len(), 5);
    }

    #[test]
    fn stats_distinguishes_zero_cases_from_unavailable() {
        for (cases, expected) in [(Some(0), "0"), (Some(2), "2"), (None, "unavailable")] {
            for updates in [Some(&[][..]), None] {
                let embed = stats_embed(20, cases, 3, 4, updates, 1100);
                assert_eq!(field(&embed, "Cases").value, format!("`{expected}`"));
                assert_eq!(field(&embed, "Warns").value, "`3`");
                assert_eq!(field(&embed, "Bans").value, "`4`");
                assert!(
                    !embed.fields.iter().any(|f| f.name == "Moderation records"),
                    "{embed:?}"
                );
            }
        }
    }

    #[test]
    fn stats_embed_sections_values_and_attention_accent() {
        use crate::log_embeds::{GREEN, YELLOW};
        let source = "abcdef0123456789abcdef0123456789abcdef01";
        let current = |component: &str| {
            let candidate = sample_candidate("latest", source, &"b".repeat(64));
            let mut row = sample_api_update_row(
                Some(candidate.clone()),
                Some(1_100),
                None,
                Some(sample_observed(source)),
                Some(1_000),
                "latest",
            );
            row.component = component.into();
            row.installed = Some(candidate);
            row.installed_at = Some(950);
            row
        };
        let all_current = [current("bot"), current("api"), current("webui")];
        let bot = crate::cgroup::ContainerSample {
            memory: Some(crate::cgroup::MemoryUse {
                program_bytes: 2048,
                limit: crate::cgroup::MemoryLimit::Unlimited,
                source: crate::cgroup::MemorySource::CgroupStat,
            }),
            cpu_tenths: Some(12),
        };
        let embed = stats_with_container_use(
            stats_embed(61, Some(5), 2, 1, Some(&all_current), 1_200),
            &bot,
            Some(&bot),
        );
        assert_eq!(embed.color, GREEN, "{embed:?}");
        assert_eq!(
            embed.title,
            format!("{} {STATS_TITLE}", crate::emoji::STATUS)
        );
        assert_eq!(embed.description, "**Server stats**");
        let names = embed
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "Uptime",
                "Cases",
                "Warns",
                "Bans",
                "Release status",
                "Container use"
            ]
            .map(|name| format!("{} {name}", crate::emoji::label(name).unwrap()))
        );
        let inline = embed.fields.iter().map(|f| f.inline).collect::<Vec<_>>();
        assert_eq!(inline, [true, true, true, true, false, false]);
        assert_eq!(field(&embed, "Uptime").value, "`1m 1s`");
        let releases = field(&embed, "Release status")
            .value
            .lines()
            .collect::<Vec<_>>();
        assert_eq!(
            releases,
            [
                "**bot:** `abcdef0` · `installed 4m 10s` · latest `abcdef0` · up to date ✅",
                "**api:** `abcdef0` · `installed 4m 10s` · latest `abcdef0` · up to date ✅",
                "**webui:** `abcdef0` · `installed 4m 10s` · latest `abcdef0` · up to date ✅",
            ]
        );
        assert_eq!(
            field(&embed, "Container use").value,
            "**Bot CPU:** `1.2%`\n**Bot memory (real program use):** `2.0 KiB / no limit`\n**API CPU:** `1.2%`\n**API memory (real program use):** `2.0 KiB / no limit`"
        );

        // An unmanaged WebUI is not an attention state.
        let mut unmanaged = all_current.clone();
        unmanaged[2].installed = None;
        unmanaged[2].installed_at = None;
        unmanaged[2].desired = None;
        let embed = stats_embed(0, Some(0), 0, 0, Some(&unmanaged), 1_200);
        assert!(
            field(&embed, "Release status")
                .value
                .contains("**webui:** webui not managed by updater"),
            "{embed:?}"
        );
        assert_eq!(embed.color, GREEN);

        // Each stale, unknown, unverified, outdated or missing state needs attention.
        let mut variants: Vec<Vec<crate::db::ComponentUpdate>> = Vec::new();
        let mut stale_check = all_current.to_vec();
        stale_check[0].checked_at = Some(1_200 - 3 * 3_600);
        variants.push(stale_check);
        let mut unknown = all_current.to_vec();
        unknown[1].observed_at = None;
        variants.push(unknown);
        let mut unverified = all_current.to_vec();
        unverified[1].installed = None;
        unverified[1].installed_at = None;
        unverified[1].observed.as_mut().unwrap().base_image_sha = source.into();
        variants.push(unverified);
        let mut outdated = all_current.to_vec();
        outdated[0].candidate.as_mut().unwrap().source_sha = "c".repeat(40);
        variants.push(outdated);
        let mut failed = all_current.to_vec();
        failed[2].check_error = Some("registry error".into());
        variants.push(failed);
        variants.push(all_current[..2].to_vec());
        variants.push(Vec::new());
        for updates in &variants {
            let embed = stats_embed(0, Some(0), 0, 0, Some(updates), 1_200);
            assert_eq!(embed.color, YELLOW, "{embed:?}");
            assert_eq!(
                field(&embed, "Release status").value.lines().count(),
                3,
                "{embed:?}"
            );
        }
        let lookup_failed = stats_embed(0, Some(0), 0, 0, None, 1_200);
        assert_eq!(lookup_failed.color, YELLOW);
        assert_eq!(
            field(&lookup_failed, "Release status").value,
            "`unavailable`"
        );
    }

    #[test]
    fn stats_embed_stays_within_log_embed_limits_without_splitting_characters() {
        let mut embed = stats_with_container_use(
            stats_embed(u64::MAX, Some(i64::MAX), i64::MAX, i64::MIN, None, i64::MAX),
            &crate::cgroup::ContainerSample::unavailable(),
            None,
        );
        assert_eq!(embed.clone().bounded(), embed, "already bounded");
        embed.title = "🦀".repeat(300);
        for field in &mut embed.fields {
            field.name = "名".repeat(300);
            field.value = format!("`{}`", "🌕".repeat(900));
        }
        let bounded = embed.bounded();
        assert!(bounded.title.encode_utf16().count() <= 256);
        assert!(
            bounded
                .title
                .trim_end_matches('…')
                .chars()
                .all(|c| c == '🦀')
        );
        let mut total =
            bounded.title.encode_utf16().count() + bounded.description.encode_utf16().count();
        for field in &bounded.fields {
            assert!(field.name.encode_utf16().count() <= 256);
            assert!(field.value.encode_utf16().count() <= 1024);
            assert!(
                field
                    .value
                    .trim_start_matches('`')
                    .trim_end_matches('…')
                    .chars()
                    .all(|c| c == '🌕')
            );
            total += field.name.encode_utf16().count() + field.value.encode_utf16().count();
        }
        assert!(total <= 6000);
        assert!(bounded.fields.len() <= 25);
    }

    #[test]
    fn release_stats_hide_stale_observations_and_report_checked_update() {
        use crate::db::{ComponentObservation, ComponentRelease, ComponentUpdate};
        let candidate = ComponentRelease {
            upgrade: None,
            component: "api".into(),
            channel: "stable".into(),
            release_id: "v1".into(),
            source_sha: "b".repeat(40),
            published_at: "2026-09-23T00:00:00Z".into(),
            image: "ghcr.io/jatmn/jmodguard-api".into(),
            digest: format!("sha256:{}", "b".repeat(64)),
            min_schema: 15,
            max_schema: 15,
            result_schema: 15,
            min_api: 1,
            max_api: 1,
            launcher_protocol: 1,
            launcher: Some(crate::db::LauncherCompatibility {
                revision: crate::db::LAUNCHER_REVISION,
                min_revision: crate::db::REQUIRED_LAUNCHER_REVISION,
            }),
            base_abi: "debian-bookworm-amd64".into(),
        };
        let observed = ComponentObservation {
            guild_schema: None,
            update_protocol: 0,
            launcher_revision: 0,
            baked_launcher_revision: 0,
            source_sha: "a".repeat(40),
            executable_sha256: "c".repeat(64),
            admin_sha256: None,
            base_image_sha: "d".repeat(40),
            started_at: 900,
            min_schema: 15,
            max_schema: 15,
            api_capability: 1,
            self_update_enabled: false,
            base_abi: "debian-bookworm-amd64".into(),
        };
        let mut row = ComponentUpdate {
            component: "api".into(),
            channel: "stable".into(),
            cadence: "off".into(),
            candidate: Some(candidate),
            checked_at: Some(1000),
            check_error: None,
            desired: None,
            desired_launcher: None,
            installed: None,
            installed_launcher: None,
            launcher_sha256: None,
            launcher_installed_at: None,
            previous: None,
            observed: Some(observed),
            observed_at: Some(1000),
            installed_at: None,
            state: "running".into(),
            last_error: None,
        };
        let fresh = release_text(&[row.clone()], 1100);
        assert!(fresh.contains("`aaaaaaa`"));
        assert!(fresh.contains("stable `bbbbbbb` · different source ↔️"));
        assert!(!fresh.contains("update"));
        row.channel = "nightly".into();
        let wrong_channel = release_text(&[row.clone()], 1100);
        assert!(!wrong_channel.contains("different source"));
        let wrong_api = wrong_channel
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(wrong_api.contains("not checked"), "{wrong_api}");
        assert!(!wrong_api.contains('❓'), "{wrong_api}");
        assert!(!wrong_api.contains("↔️"), "{wrong_api}");
        assert!(wrong_channel.contains("**bot:** not checked"));
        assert!(wrong_channel.contains("**webui:** not checked"));
        row.channel = "stable".into();
        row.candidate.as_mut().unwrap().source_sha = "a".repeat(40);
        row.observed.as_mut().unwrap().base_image_sha = "a".repeat(40);
        let baked_current = release_text(&[row.clone()], 1100);
        let api_line = baked_current
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api_line.ends_with("⚠️"), "{api_line}");
        assert!(
            api_line.contains("stable `aaaaaaa` · source up to date (image digest unverified)")
        );
        row.channel = "nightly".into();
        let wrong_channel_current = release_text(&[row.clone()], 1100);
        assert!(!wrong_channel_current.contains("source up to date"));
        row.channel = "stable".into();
        // Source comparisons still use the full SHA, even when prefixes match.
        let mut same_prefix = row.clone();
        same_prefix.candidate.as_mut().unwrap().source_sha = format!("aaaaaaa{}", "b".repeat(33));
        let out = release_text(&[same_prefix], 1100);
        assert!(
            out.lines()
                .any(|line| line.starts_with("**api:**") && line.ends_with("↔️"))
        );

        for component in ["bot", "api", "webui"] {
            for (source, expected) in [
                ("abcdef0123456789abcdef0123456789abcdef01", "abcdef0"),
                ("ABCDEF0123456789ABCDEF0123456789ABCDEF01", "ABCDEF0"),
            ] {
                let mut display = row.clone();
                display.component = component.into();
                display.observed.as_mut().unwrap().source_sha = source.into();
                display.candidate.as_mut().unwrap().source_sha = source.into();
                display.installed = display.candidate.clone();
                let out = release_text(&[display], 1100);
                let line = out
                    .lines()
                    .find(|line| line.starts_with(&format!("**{component}:**")))
                    .unwrap();
                assert!(line.contains(&format!("`{expected}`")), "{line}");
                assert!(line.ends_with("✅"), "{line}");
            }
        }
        row.observed_at = Some(1);
        let stale = release_text(&[row], 9000);
        assert!(!stale.contains(&"a".repeat(40)));
        let stale_api = stale
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(stale_api.contains("check stale (2h)"), "{stale_api}");
        assert!(stale_api.contains("`aaaaaaa`"), "{stale_api}");
        assert!(!stale_api.contains('❓'), "{stale_api}");
        assert!(!stale_api.contains("unknown"), "{stale_api}");
    }

    #[test]
    fn missing_release_rows_use_the_unknown_icon() {
        let out = release_text(&[], 1_000);
        for component in ["bot", "api", "webui"] {
            assert_eq!(
                out.lines()
                    .find(|line| line.starts_with(&format!("**{component}:**")))
                    .unwrap(),
                &format!("**{component}:** not checked"),
                "{component} missing from {out}"
            );
        }
        assert!(!out.contains("**bot:** unknown"));
    }

    fn sample_api_update_row(
        candidate: Option<crate::db::ComponentRelease>,
        checked_at: Option<i64>,
        check_error: Option<String>,
        observed: Option<crate::db::ComponentObservation>,
        observed_at: Option<i64>,
        channel: &str,
    ) -> crate::db::ComponentUpdate {
        use crate::db::ComponentUpdate;
        ComponentUpdate {
            component: "api".into(),
            channel: channel.into(),
            cadence: "off".into(),
            candidate,
            checked_at,
            check_error,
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

    fn sample_observed(source_sha: &str) -> crate::db::ComponentObservation {
        use crate::db::ComponentObservation;
        ComponentObservation {
            guild_schema: None,
            update_protocol: 0,
            launcher_revision: 0,
            baked_launcher_revision: 0,
            source_sha: source_sha.into(),
            executable_sha256: "c".repeat(64),
            admin_sha256: None,
            base_image_sha: "d".repeat(40),
            started_at: 900,
            min_schema: 15,
            max_schema: 15,
            api_capability: 1,
            self_update_enabled: false,
            base_abi: "debian-bookworm-amd64".into(),
        }
    }

    fn sample_candidate(
        channel: &str,
        source_sha: &str,
        digest_hex: &str,
    ) -> crate::db::ComponentRelease {
        use crate::db::ComponentRelease;
        ComponentRelease {
            upgrade: None,
            component: "api".into(),
            channel: channel.into(),
            release_id: "v1".into(),
            source_sha: source_sha.into(),
            published_at: "2026-09-23T00:00:00Z".into(),
            image: "ghcr.io/jatmn/jmodguard-api".into(),
            digest: format!("sha256:{digest_hex}"),
            min_schema: 15,
            max_schema: 15,
            result_schema: 15,
            min_api: 1,
            max_api: 1,
            launcher_protocol: 1,
            launcher: None,
            base_abi: "debian-bookworm-amd64".into(),
        }
    }

    #[test]
    fn status_says_not_checked_when_there_is_no_candidate() {
        let source = "abcdef0123456789abcdef0123456789abcdef01";
        let observed = sample_observed(source);
        let row = sample_api_update_row(None, None, None, Some(observed), Some(1_000), "latest");
        let out = release_text(&[row], 1_100);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.contains("`abcdef0`"), "{api}");
        assert!(api.contains("not checked"), "{api}");
        assert!(!api.contains('❓'), "{api}");

        let candidate = sample_candidate("stable", source, &"b".repeat(64));
        let row = sample_api_update_row(
            Some(candidate),
            Some(1_100),
            None,
            Some(sample_observed(source)),
            Some(1_000),
            "latest",
        );
        let mismatch = release_text(&[row], 1_200);
        let api = mismatch
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.contains("not checked"), "{api}");
        assert!(!api.contains("↔️"), "{api}");
        assert!(!api.contains("different source"), "{api}");

        let missing = release_text(&[], 1_000);
        for component in ["bot", "api", "webui"] {
            assert_eq!(
                missing
                    .lines()
                    .find(|line| line.starts_with(&format!("**{component}:**")))
                    .unwrap(),
                &format!("**{component}:** not checked")
            );
        }
    }

    #[test]
    fn status_says_check_stale_with_hour_age() {
        let source = "abcdef0123456789abcdef0123456789abcdef01";
        let candidate = sample_candidate("latest", source, &"b".repeat(64));
        let row = sample_api_update_row(
            Some(candidate),
            Some(7_201),
            None,
            Some(sample_observed(source)),
            Some(1_000),
            "latest",
        );
        let now = 14_402;
        let out = release_text(std::slice::from_ref(&row), now);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.contains("`abcdef0`"), "{api}");
        assert!(api.contains("check stale (2h)"), "{api}");
        assert!(!api.contains('❓'), "{api}");

        let mut fresh_boundary = sample_api_update_row(
            Some(sample_candidate("latest", source, &"b".repeat(64))),
            Some(now - 7_199),
            None,
            Some(sample_observed(source)),
            Some(now - 3_600),
            "latest",
        );
        fresh_boundary.installed = fresh_boundary.candidate.clone();
        let out = release_text(&[fresh_boundary], now);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.ends_with("↔️") || api.ends_with('✅'), "{api}");
        assert!(!api.contains("check stale"), "{api}");

        let row = sample_api_update_row(
            Some(sample_candidate("latest", source, &"b".repeat(64))),
            Some(now - 3 * 3600),
            None,
            Some(sample_observed(source)),
            Some(1_000),
            "latest",
        );
        let out = release_text(&[row], now);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.contains("check stale (3h)"), "{api}");

        let boundary_now = 14_400;
        let mut fresh = sample_api_update_row(
            Some(sample_candidate("latest", source, &"b".repeat(64))),
            Some(boundary_now - 7_200),
            None,
            Some(sample_observed(source)),
            Some(1_000),
            "latest",
        );
        fresh.installed = fresh.candidate.clone();
        fresh.observed_at = Some(boundary_now - 3_600);
        let out = release_text(&[fresh], boundary_now);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.contains("check stale (2h)"), "{api}");
        assert!(!api.ends_with('✅'), "{api}");

        let mut future_checked = sample_api_update_row(
            Some(sample_candidate("latest", source, &"b".repeat(64))),
            Some(boundary_now + 60),
            None,
            Some(sample_observed(source)),
            Some(1_000),
            "latest",
        );
        future_checked.installed = future_checked.candidate.clone();
        let out = release_text(&[future_checked], boundary_now);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.contains("check stale"), "{api}");
        assert!(!api.contains("check stale (0h)"), "{api}");
        assert!(!api.ends_with('✅'), "{api}");
    }

    #[test]
    fn status_shows_only_a_safe_reason_when_a_release_check_fails() {
        let source = "abcdef0123456789abcdef0123456789abcdef01";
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
            let row = sample_api_update_row(
                Some(sample_candidate("latest", source, &"b".repeat(64))),
                Some(1_100),
                Some(error.into()),
                Some(sample_observed(source)),
                Some(1_000),
                "latest",
            );
            let out = release_text(&[row], 1_200);
            let api = out
                .lines()
                .find(|line| line.starts_with("**api:**"))
                .unwrap();
            assert_eq!(
                api,
                format!("**api:** `abcdef0` · `first seen 5m` · check failed ({reason})")
            );
        }
    }

    #[test]
    fn status_says_webui_is_not_managed_when_no_release_is_installed() {
        use crate::db::{ComponentRelease, ComponentUpdate};
        let source = "abcdef0123456789abcdef0123456789abcdef01";
        let candidate = ComponentRelease {
            upgrade: None,
            component: "webui".into(),
            channel: "latest".into(),
            release_id: "v1".into(),
            source_sha: source.into(),
            published_at: "2026-09-23T00:00:00Z".into(),
            image: "ghcr.io/jatmn/jmodguard-webui".into(),
            digest: format!("sha256:{}", "b".repeat(64)),
            min_schema: 15,
            max_schema: 15,
            result_schema: 15,
            min_api: 1,
            max_api: 1,
            launcher_protocol: 1,
            launcher: None,
            base_abi: "static-webui-v1".into(),
        };
        for candidate in [Some(candidate.clone()), None] {
            let row = ComponentUpdate {
                component: "webui".into(),
                channel: "latest".into(),
                cadence: "off".into(),
                candidate: candidate.clone(),
                checked_at: Some(1_100),
                check_error: None,
                desired: None,
                desired_launcher: None,
                installed: None,
                installed_launcher: None,
                launcher_sha256: None,
                launcher_installed_at: None,
                previous: None,
                observed: Some(sample_observed(source)),
                observed_at: Some(1_000),
                installed_at: None,
                state: "running".into(),
                last_error: None,
            };
            let out = release_text(&[row], 1_200);
            let webui = out
                .lines()
                .find(|line| line.starts_with("**webui:**"))
                .unwrap();
            assert!(webui.contains("webui not managed by updater"), "{webui}");
            assert!(!webui.contains('❓'), "{webui}");
            assert!(!webui.contains("first seen"), "{webui}");
            assert!(!webui.contains("unknown"), "{webui}");
        }

        let mut queued = ComponentUpdate {
            component: "webui".into(),
            channel: "latest".into(),
            cadence: "off".into(),
            candidate: Some(candidate.clone()),
            checked_at: Some(1_100),
            check_error: None,
            desired: Some(candidate.clone()),
            desired_launcher: None,
            installed: None,
            installed_launcher: None,
            launcher_sha256: None,
            launcher_installed_at: None,
            previous: None,
            observed: Some(sample_observed(source)),
            observed_at: Some(1_000),
            installed_at: None,
            state: "queued".into(),
            last_error: None,
        };
        queued.candidate.as_mut().unwrap().source_sha = "c".repeat(40);
        let out = release_text(&[queued], 1_200);
        let webui = out
            .lines()
            .find(|line| line.starts_with("**webui:**"))
            .unwrap();
        assert!(
            webui.ends_with("latest `ccccccc` · different source ↔️"),
            "{webui}"
        );
        assert!(!webui.contains("webui not managed by updater"), "{webui}");

        let mut api = sample_api_update_row(
            Some(sample_candidate("latest", source, &"b".repeat(64))),
            Some(1_100),
            None,
            Some({
                let mut observed = sample_observed(source);
                observed.base_image_sha = source.into();
                observed
            }),
            Some(1_000),
            "latest",
        );
        api.component = "api".into();
        let out = release_text(&[api], 1_200);
        let api_line = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api_line.ends_with("⚠️"), "{api_line}");
    }

    #[test]
    fn status_reports_confirmed_webui_storage_drift() {
        let source = "abcdef0123456789abcdef0123456789abcdef01";
        let mut release = sample_candidate("latest", source, &"b".repeat(64));
        release.component = "webui".into();
        let mut row = sample_api_update_row(
            Some(release.clone()),
            Some(1_100),
            None,
            None,
            None,
            "latest",
        );
        row.component = "webui".into();
        row.installed = Some(release);
        let webui_line = |row: &crate::db::ComponentUpdate| {
            release_text(std::slice::from_ref(row), 1_200)
                .lines()
                .find(|line| line.starts_with("**webui:**"))
                .unwrap()
                .to_owned()
        };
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
    fn status_wont_claim_up_to_date_from_stale_observation_with_fresh_check() {
        let running = "a".repeat(40);
        let candidate_source = "b".repeat(40);
        let candidate = sample_candidate("latest", &candidate_source, &"c".repeat(64));
        let mut row = sample_api_update_row(
            Some(candidate.clone()),
            Some(8_900),
            None,
            Some(sample_observed(&running)),
            Some(1_000),
            "latest",
        );
        row.installed = Some(candidate);
        row.observed.as_mut().unwrap().source_sha = candidate_source;
        let out = release_text(&[row], 9_000);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.contains("observation stale (2h)"), "{api}");
        assert!(!api.ends_with('✅'), "{api}");
        assert!(!api.contains("↔️"), "{api}");
    }

    #[test]
    fn status_compares_running_and_published_builds_after_a_fresh_check() {
        let source = "abcdef0123456789abcdef0123456789abcdef01";
        let candidate = sample_candidate("latest", source, &"b".repeat(64));
        let mut row = sample_api_update_row(
            Some(candidate.clone()),
            Some(1_100),
            None,
            Some(sample_observed(source)),
            Some(1_000),
            "latest",
        );
        row.installed = Some(candidate);
        let out = release_text(&[row], 1_200);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.contains("`abcdef0`"), "{api}");
        assert!(api.ends_with("latest `abcdef0` · up to date ✅"), "{api}");
        assert!(!api.contains("not checked"), "{api}");
        assert!(!api.contains("check stale"), "{api}");
        assert!(!api.contains("check failed"), "{api}");
        assert!(!api.contains('❓'), "{api}");

        let running = "1234567890abcdef1234567890abcdef12345678";
        let row = sample_api_update_row(
            Some(sample_candidate("latest", source, &"b".repeat(64))),
            Some(1_100),
            None,
            Some(sample_observed(running)),
            Some(1_000),
            "latest",
        );
        let out = release_text(&[row], 1_200);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(api.starts_with("**api:** `1234567`"), "{api}");
        assert!(
            api.ends_with("latest `abcdef0` · different source ↔️"),
            "{api}"
        );

        // The channel was republished at the running source with a new digest.
        let mut row = sample_api_update_row(
            Some(sample_candidate("latest", source, &"b".repeat(64))),
            Some(1_100),
            None,
            Some(sample_observed(source)),
            Some(1_000),
            "latest",
        );
        row.installed = Some(sample_candidate("latest", source, &"e".repeat(64)));
        let out = release_text(&[row], 1_200);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(
            api.ends_with("latest `abcdef0` · source up to date (image digest differs) ⚠️"),
            "{api}"
        );
        assert!(!api.contains("not checked"), "{api}");

        // A built-in fallback binary runs the candidate source while the
        // installed release names other source, so its digest is unknown.
        let mut row = sample_api_update_row(
            Some(sample_candidate("latest", source, &"b".repeat(64))),
            Some(1_100),
            None,
            Some(sample_observed(source)),
            Some(1_000),
            "latest",
        );
        row.observed.as_mut().unwrap().base_image_sha = source.into();
        row.installed = Some(sample_candidate("latest", &"e".repeat(40), &"e".repeat(64)));
        let out = release_text(&[row], 1_200);
        let api = out
            .lines()
            .find(|line| line.starts_with("**api:**"))
            .unwrap();
        assert!(
            api.ends_with("latest `abcdef0` · source up to date (image digest unverified) ⚠️"),
            "{api}"
        );

        // After a same-source rebuild, a baked fallback and the retained
        // managed install share the source, so the retained digest does not
        // identify the running image either way.
        for retained in ["b", "e"] {
            let mut row = sample_api_update_row(
                Some(sample_candidate("latest", source, &"b".repeat(64))),
                Some(1_100),
                None,
                Some(sample_observed(source)),
                Some(1_000),
                "latest",
            );
            row.observed.as_mut().unwrap().base_image_sha = source.into();
            row.installed = Some(sample_candidate("latest", source, &retained.repeat(64)));
            let out = release_text(&[row], 1_200);
            let api = out
                .lines()
                .find(|line| line.starts_with("**api:**"))
                .unwrap();
            assert!(
                api.ends_with("latest `abcdef0` · source up to date (image digest unverified) ⚠️"),
                "{retained}: {api}"
            );
        }

        // A fresh channel result stays visible when the running build cannot
        // be compared with it, and nothing claims that the builds match.
        let fresh = |observed: Option<crate::db::ComponentObservation>, observed_at| {
            let row = sample_api_update_row(
                Some(sample_candidate("latest", source, &"b".repeat(64))),
                Some(9_000),
                None,
                observed,
                observed_at,
                "latest",
            );
            release_text(&[row], 9_100)
                .lines()
                .find(|line| line.starts_with("**api:**"))
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            fresh(Some(sample_observed(source)), Some(1_000)),
            "**api:** observation stale (2h) · latest `abcdef0`"
        );
        assert_eq!(fresh(None, None), "**api:** unknown · latest `abcdef0`");
        // A managed build at the candidate source without an installed record.
        assert!(
            fresh(Some(sample_observed(source)), Some(9_000))
                .ends_with("latest `abcdef0` · source up to date (image digest unverified) ⚠️")
        );
        assert!(
            fresh(Some(sample_observed("not-a-source-sha")), Some(9_000))
                .ends_with("latest `abcdef0` · running build unknown ❓")
        );
    }

    #[test]
    fn status_does_not_wait_for_a_cpu_sample() {
        let (ready, running) = std::sync::mpsc::sync_channel(0);
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            ready.send(()).unwrap();
            done.send(container_text(
                &crate::cgroup::ContainerSample::unavailable(),
                None,
            ))
        });
        running.recv().unwrap();
        let text = result
            .recv_timeout(std::time::Duration::from_millis(200))
            .expect("status must render without waiting for a CPU sample");
        assert!(text.contains("**Bot CPU:** `unavailable`"), "{text}");
        assert!(
            text.contains("**Bot memory (real program use):** `not reported by host`"),
            "{text}"
        );
        assert!(text.contains("**API CPU:** `unavailable`"), "{text}");
        assert!(
            text.contains("**API memory (real program use):** `unavailable`"),
            "{text}"
        );
        assert!(!text.contains("0.0%"), "{text}");
        assert!(!text.contains("0 B"), "{text}");
    }

    #[test]
    fn container_use_shows_program_memory_and_leaves_the_api_unavailable() {
        let bot = crate::cgroup::ContainerSample {
            memory: Some(crate::cgroup::MemoryUse {
                program_bytes: 900,
                limit: crate::cgroup::MemoryLimit::Unlimited,
                source: crate::cgroup::MemorySource::CgroupStat,
            }),
            cpu_tenths: Some(250),
        };
        let text = container_text(&bot, None);
        assert!(text.contains("**Bot CPU:** `25.0%`"), "{text}");
        assert!(
            text.contains("**Bot memory (real program use):** `900 B / no limit`"),
            "{text}"
        );
        assert!(text.contains("**API CPU:** `unavailable`"), "{text}");
        assert!(
            text.contains("**API memory (real program use):** `unavailable`"),
            "{text}"
        );
    }

    #[test]
    fn container_memory_without_memory_stat_is_labeled() {
        let sample = crate::cgroup::ContainerSample {
            memory: Some(crate::cgroup::MemoryUse {
                program_bytes: 4096,
                limit: crate::cgroup::MemoryLimit::Unlimited,
                source: crate::cgroup::MemorySource::CgroupUsage,
            }),
            cpu_tenths: None,
        };
        let text = container_text(&sample, Some(&sample));
        assert!(
            text.contains(
                "**Bot memory (real program use):** `4.0 KiB / no limit (includes page cache)`"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "**API memory (real program use):** `4.0 KiB / no limit (includes page cache)`"
            ),
            "{text}"
        );
    }

    #[test]
    fn unreported_memory_is_named_and_the_api_copy_is_not_shown() {
        let no_memory = crate::cgroup::ContainerSample {
            memory: None,
            cpu_tenths: Some(3),
        };
        let embed = stats_with_container_use(
            stats_embed(0, Some(0), 0, 0, Some(&[]), 0),
            &no_memory,
            Some(&no_memory),
        );
        let text = field(&embed, "Container use").value.clone();
        assert_eq!(
            text,
            "**Bot CPU:** `0.3%`\n**Bot memory (real program use):** `not reported by host`\n**API CPU:** `0.3%`\n**API memory (real program use):** `not reported by host`"
        );
        let all = format!("{embed:?}");
        assert!(!all.contains("unavailable"), "{all}");
        assert!(!all.contains("pid"), "{all}");
    }

    #[test]
    fn container_memory_limit_renders_without_a_cpu_sample() {
        let bot = crate::cgroup::ContainerSample {
            memory: Some(crate::cgroup::MemoryUse {
                program_bytes: 4096,
                limit: crate::cgroup::MemoryLimit::Bytes(8192),
                source: crate::cgroup::MemorySource::CgroupStat,
            }),
            cpu_tenths: None,
        };
        let text = container_text(&bot, None);
        assert!(text.contains("**Bot CPU:** `unavailable`"), "{text}");
        assert!(
            text.contains("**Bot memory (real program use):** `4.0 KiB / 8.0 KiB`"),
            "{text}"
        );
    }

    #[test]
    fn embed_and_text_agree_on_the_memory_limit() {
        // The reader reports a v1 host ceiling as Unlimited and keeps real caps.
        for (limit, row) in [
            (
                crate::cgroup::MemoryLimit::Unlimited,
                "`85.8 MiB / no limit (includes page cache)`",
            ),
            (
                crate::cgroup::MemoryLimit::Bytes(512 << 20),
                "`85.8 MiB / 512.0 MiB (includes page cache)`",
            ),
        ] {
            let sample = crate::cgroup::ContainerSample {
                memory: Some(crate::cgroup::MemoryUse {
                    program_bytes: 90_000_000,
                    limit,
                    source: crate::cgroup::MemorySource::CgroupUsage,
                }),
                cpu_tenths: None,
            };
            let embed = container_text(&sample, Some(&sample));
            let text = stats_text_with_container_use(String::new(), &sample, Some(&sample));
            for line in [
                format!("**Bot memory (real program use):** {row}"),
                format!("**API memory (real program use):** {row}"),
            ] {
                assert!(embed.contains(&line), "{embed}");
                assert!(text.contains(&line), "{text}");
            }
            assert!(!embed.contains("GiB") && !text.contains("GiB"), "{embed}");
        }
    }

    #[test]
    fn unreadable_cgroup_layout_renders_unavailable() {
        let dir =
            std::env::temp_dir().join(format!("jmg-status-cgroup-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meminfo"), "MemTotal: 1\n").unwrap();
        std::fs::write(dir.join("stat"), "cpu 1 2 3\n").unwrap();
        let reading = crate::cgroup::read_cgroup(Some(&dir), Some(&dir));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(reading.memory.is_none());
        assert!(reading.cpu.is_none());
        let sample = crate::cgroup::ContainerSample {
            memory: reading.memory,
            cpu_tenths: None,
        };
        let text = container_text(&sample, None);
        assert!(text.contains("**Bot CPU:** `unavailable`"), "{text}");
        assert!(
            text.contains("**Bot memory (real program use):** `not reported by host`"),
            "{text}"
        );
        assert!(!text.contains("0.0%"), "{text}");
        assert!(!text.contains("0 B"), "{text}");
    }

    #[test]
    fn log_dates_preserve_the_instant_and_do_not_rewrite_content() {
        let raw = "2026-09-22T11:02:22.758612736-07:00";
        let mut vars = BTreeMap::from([
            ("time".into(), raw.into()),
            ("account_created".into(), raw.into()),
            ("joined".into(), "Unavailable".into()),
            ("content".into(), raw.into()),
        ]);
        format_log_timestamps(&mut vars);
        assert_eq!(vars["time"], "Sep 22, 2026 • 18:02:22 UTC");
        assert_eq!(vars["account_created"], vars["time"]);
        assert_eq!(vars["joined"], "Unavailable");
        assert_eq!(vars["content"], raw);
        vars.insert("time".into(), "operator-defined time".into());
        format_log_timestamps(&mut vars);
        assert_eq!(vars["time"], "operator-defined time");
    }
}
