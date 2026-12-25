//! The one shared emoji map for Discord log reports.
//!
//! Standard Unicode emoji only, never custom server emotes, so every guild can
//! render them. Discord output built from a shipped template gets one emoji
//! before its title and one before each field label: log embeds, command
//! replies, reason DMs, `!userinfo`, `!voice`, `!status` and notices. Stored
//! templates and WebUI chrome stay emoji-free; the WebUI's Discord preview
//! receives this map from the API. Custom templates are unchanged unless they
//! opt in with `{emoji}`.

use std::collections::BTreeMap;

/// Template type to title emoji. Every log event has exactly one entry.
pub const EVENTS: &[(&str, &str)] = &[
    ("member_join", "📥"),
    ("member_leave", "📤"),
    ("member_rejoin", "📋"),
    ("member_ban", "🔨"),
    ("member_unban", "✅"),
    ("member_kick", "👢"),
    ("message_edit", "✏️"),
    ("message_delete", "🗑️"),
    ("message_bulk_delete", "🗑️"),
    ("automod", "🛡️"),
    ("automod_delete", "🛡️"),
    ("mod_action", "⚖️"),
    ("timeout_add", "⏱️"),
    ("timeout_remove", "⏱️"),
    ("plan_executed", "⌨️"),
    ("system", "⚙️"),
    ("member_role_update", "🏷️"),
    ("role_change", "🏷️"),
    ("voice_join", "🔊"),
    ("voice_leave", "🔇"),
    ("voice_move", "🔀"),
    ("nickname_change", "📛"),
    ("username_change", "📛"),
    ("thread_create", "🧵"),
    ("thread_update", "🧵"),
    ("thread_delete", "🧵"),
];

/// `mod_action` reports pick a more specific title emoji from `{action}`.
pub const ACTIONS: &[(&str, &str)] = &[
    ("ban", "🔨"),
    ("softban", "🔨"),
    ("unban", "✅"),
    ("kick", "👢"),
    ("timeout", "⏱️"),
    ("warn", "⚠️"),
    ("warnclear", "⚠️"),
    ("purge", "🗑️"),
    ("slowmode", "🐢"),
];

/// Replies, DMs and notices from shipped text templates, by kind. Built-in
/// command replies use their command name, looked up in [`ACTIONS`] first.
pub const REPLIES: &[(&str, &str)] = &[
    ("banned", "🔨"),
    ("kicked", "👢"),
    ("setname", "📛"),
    ("prefix", "⚙️"),
    ("userinfo", "👤"),
    ("voice", "🔊"),
    ("failed", "⚠️"),
];

/// Title emoji for the `!status` embed.
pub const STATUS: &str = "📊";

/// Field label to emoji, for shipped templates and the `!status` embed.
pub const LABELS: &[(&str, &str)] = &[
    ("User", "👤"),
    ("ID", "🆔"),
    ("Global name", "🪪"),
    ("Nick", "📛"),
    ("Account", "📅"),
    ("Joined", "⏰"),
    ("Roles", "🏷️"),
    ("Voice", "🔊"),
    ("Warnings", "⚠️"),
    ("Author", "👤"),
    ("Owner", "👤"),
    ("User ID", "🆔"),
    ("Moderator", "🧑‍⚖️"),
    ("Run by", "🧑‍⚖️"),
    ("Reason", "📝"),
    ("Time", "⏰"),
    ("Joined at", "⏰"),
    ("Left at", "⏰"),
    ("Account created", "📅"),
    ("Duration", "⌛"),
    ("Time in server", "⌛"),
    ("Account age", "⌛"),
    ("Channel", "📍"),
    ("Parent", "📍"),
    ("From", "📍"),
    ("To", "📍"),
    ("Cases", "📋"),
    ("Uptime", "⏱️"),
    ("Warns", "⚠️"),
    ("Bans", "🔨"),
    ("Release status", "🚀"),
    ("Container use", "📦"),
    ("Details", "ℹ️"),
    ("Detail", "ℹ️"),
    ("Notice", "📢"),
    ("Message", "🔗"),
    ("Before (last observed)", "⏪"),
    ("Before", "⏪"),
    ("Before name", "⏪"),
    ("After", "⏩"),
    ("Attachments", "📎"),
    ("Coverage", "🔍"),
    ("Last observed text", "💬"),
    ("Evidence", "🧾"),
    ("Unique count", "🔢"),
    ("Retained", "💾"),
    ("Known missing", "❓"),
    ("Storage unknown", "❔"),
    ("Filtered", "🧹"),
    ("Transcript omitted", "✂️"),
    ("Rule", "📏"),
    ("Action", "⚡"),
    ("Command", "⌨️"),
    ("Added", "➕"),
    ("Removed", "➖"),
    ("Role", "🏷️"),
    ("Name", "🔤"),
    ("Username", "🔤"),
    ("Display name", "🪪"),
    ("Thread", "🧵"),
    ("Archived", "🗄️"),
    ("Locked", "🔒"),
    ("Auto-archive", "⏲️"),
    ("Invitable", "✉️"),
];

fn lookup(table: &[(&str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(name, _)| *name == key).map(|(_, e)| *e)
}

/// Every emoji in the map.
pub fn all() -> impl Iterator<Item = &'static str> {
    EVENTS
        .iter()
        .chain(ACTIONS)
        .chain(REPLIES)
        .chain(LABELS)
        .map(|(_, emoji)| *emoji)
        .chain([STATUS])
}

/// Title emoji for one report. `None` for an unknown template type.
pub fn title(event: &str, vars: &BTreeMap<String, String>) -> Option<&'static str> {
    if event == "mod_action"
        && let Some(emoji) = vars
            .get("action")
            .and_then(|action| lookup(ACTIONS, action.trim().to_ascii_lowercase().as_str()))
    {
        return Some(emoji);
    }
    lookup(EVENTS, event)
}

/// Emoji for a shipped field label, if mapped.
pub fn label(name: &str) -> Option<&'static str> {
    lookup(LABELS, name)
}

/// Title emoji for a reply, DM or notice kind (a built-in command name or a [`REPLIES`] kind).
pub fn reply(kind: &str) -> Option<&'static str> {
    lookup(ACTIONS, kind).or_else(|| lookup(REPLIES, kind))
}

/// The label that starts a template line: `**Label:**` or plain `Label: `.
pub fn line_label(line: &str) -> Option<&str> {
    let label = match line.strip_prefix("**") {
        Some(rest) => rest.split_once(":**")?.0,
        None => line.split_once(": ")?.0,
    };
    let mut chars = label.chars();
    (chars.next().is_some_and(char::is_alphabetic)
        && chars.all(|c| c.is_alphanumeric() || " #()-".contains(c)))
    .then_some(label)
}

/// Decorate a shipped text template before substitution, so values never gain
/// emoji. The first line is its title (inside a fully bold line, otherwise in
/// front); each later line that starts with a mapped label gets that label's
/// emoji. A first line that starts with a variable is not a title.
pub fn decorate_template(title: Option<&str>, template: &str) -> String {
    let mut lines = template.split('\n');
    let mut out = match lines.next() {
        Some(first) if !first.is_empty() && !first.starts_with('{') => {
            match first
                .strip_prefix("**")
                .and_then(|rest| rest.strip_suffix("**"))
                .filter(|inner| !inner.contains("**"))
            {
                Some(inner) => format!("**{}**", decorate(title, inner)),
                None => decorate(title, first),
            }
        }
        Some(first) => first.to_string(),
        None => String::new(),
    };
    for line in lines {
        out.push('\n');
        match line_label(line).and_then(label) {
            Some(emoji) => {
                let bold = line.starts_with("**");
                let start = if bold { 2 } else { 0 };
                out.push_str(&line[..start]);
                out.push_str(&decorate(Some(emoji), &line[start..]));
            }
            _ => out.push_str(line),
        }
    }
    out
}

/// Per-template emoji the WebUI's Discord preview applies, from this map only.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PreviewEmoji {
    /// Title emoji, also the `{emoji}` value for custom templates.
    pub title: Option<&'static str>,
    /// `{action}`-specific title emoji (`mod_action` only).
    pub actions: BTreeMap<&'static str, &'static str>,
    /// Label emoji for the shipped template's fields.
    pub labels: BTreeMap<&'static str, &'static str>,
}

/// Preview data for one log template type and its shipped text.
pub fn preview(event: &str, shipped: &str) -> PreviewEmoji {
    PreviewEmoji {
        title: lookup(EVENTS, event),
        actions: if event == "mod_action" {
            ACTIONS.iter().copied().collect()
        } else {
            BTreeMap::new()
        },
        labels: shipped
            .lines()
            .skip(1)
            .filter_map(|line| {
                let name = line.strip_prefix("**")?.split_once(":** ")?.0;
                LABELS.iter().find(|(known, _)| *known == name).copied()
            })
            .collect(),
    }
}

/// Prefix `text` with `emoji` once; text already starting with a map emoji is unchanged.
pub fn decorate(emoji: Option<&str>, text: &str) -> String {
    match emoji {
        Some(emoji)
            if text.as_bytes().first().is_none_or(u8::is_ascii)
                || !all().any(|known| text.starts_with(known)) =>
        {
            format!("{emoji} {text}")
        }
        _ => text.to_string(),
    }
}

/// Supply `{emoji}` for templates that opt in. Unknown types leave it unset, so
/// the token stays visible like any other unknown variable. Caller values win.
pub fn with_var(event: &str, vars: &BTreeMap<String, String>) -> Option<BTreeMap<String, String>> {
    let emoji = title(event, vars)?;
    if vars.contains_key("emoji") {
        return None;
    }
    let mut vars = vars.clone();
    vars.insert("emoji".into(), emoji.into());
    Some(vars)
}
