//! Discord-only activity reports. No database write and no message text.
//!
//! Member diffs require the previous member this process already cached.
//! A missing previous member is not a change.

use std::collections::{BTreeMap, BTreeSet};

use serenity::model::channel::{ChannelType, GuildChannel, PartialGuildChannel};
use serenity::model::guild::{Member, Role};
use serenity::model::id::ChannelId;
use serenity::model::misc::ImageHash;
use serenity::model::permissions::Permissions;
use serenity::model::voice::VoiceState;

use crate::templates;

const NAME_UNITS: usize = 80;
const LIST_UNITS: usize = 700;
const DETAIL_UNITS: usize = 500;

pub(crate) struct ActivityReport {
    pub event: &'static str,
    pub vars: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemberView {
    pub user_id: u64,
    pub username: String,
    pub global_name: Option<String>,
    pub nick: Option<String>,
    pub roles: BTreeSet<u64>,
}

impl MemberView {
    pub(crate) fn from_member(member: &Member) -> Self {
        Self {
            user_id: member.user.id.get(),
            username: member.user.name.clone(),
            global_name: member.user.global_name.clone(),
            nick: member.nick.clone(),
            roles: member.roles.iter().map(|id| id.get()).collect(),
        }
    }

    pub(crate) fn from_voice(state: &VoiceState) -> Self {
        if let Some(member) = &state.member {
            return Self::from_member(member);
        }
        let id = state.user_id.get();
        let label = id.to_string();
        Self {
            user_id: id,
            username: label,
            global_name: None,
            nick: None,
            roles: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleView {
    pub id: u64,
    pub guild_id: u64,
    pub name: String,
    pub permissions: Permissions,
    pub colour: u32,
    pub secondary_colour: Option<u32>,
    pub tertiary_colour: Option<u32>,
    pub hoist: bool,
    pub mentionable: bool,
    pub position: u16,
    pub unicode_emoji: Option<String>,
    pub icon: Option<ImageHash>,
}

impl RoleView {
    pub(crate) fn from_role(role: &Role) -> Self {
        Self {
            id: role.id.get(),
            guild_id: role.guild_id.get(),
            name: role.name.clone(),
            permissions: role.permissions,
            colour: role.colour.0,
            secondary_colour: role.colours.secondary_colour.map(|colour| colour.0),
            tertiary_colour: role.colours.tertiary_colour.map(|colour| colour.0),
            hoist: role.hoist,
            mentionable: role.mentionable,
            position: role.position,
            unicode_emoji: role.unicode_emoji.clone(),
            icon: role.icon,
        }
    }

    pub(crate) fn unknown(id: u64, guild_id: u64) -> Self {
        Self {
            id,
            guild_id,
            name: String::new(),
            permissions: Permissions::empty(),
            colour: 0,
            secondary_colour: None,
            tertiary_colour: None,
            hoist: false,
            mentionable: false,
            position: 0,
            unicode_emoji: None,
            icon: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoleAction {
    Created,
    Updated,
    Deleted,
}

impl RoleAction {
    fn label(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
            Self::Deleted => "deleted",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThreadView {
    pub id: u64,
    pub guild_id: u64,
    pub parent_id: Option<u64>,
    pub name: String,
    pub owner_id: Option<u64>,
    pub archived: Option<bool>,
    pub locked: Option<bool>,
    pub auto_archive_minutes: Option<u16>,
    pub invitable: Option<bool>,
}

impl ThreadView {
    pub(crate) fn from_guild(channel: &GuildChannel) -> Option<Self> {
        if !is_thread(channel.kind) {
            return None;
        }
        let meta = channel.thread_metadata;
        Some(Self {
            id: channel.id.get(),
            guild_id: channel.guild_id.get(),
            parent_id: channel.parent_id.map(|id| id.get()),
            name: channel.name.clone(),
            owner_id: channel.owner_id.map(|id| id.get()),
            archived: meta.map(|meta| meta.archived),
            locked: meta.map(|meta| meta.locked),
            auto_archive_minutes: meta.map(|meta| u16::from(meta.auto_archive_duration)),
            invitable: meta.map(|meta| meta.invitable),
        })
    }

    pub(crate) fn from_deleted(
        partial: &PartialGuildChannel,
        full: Option<&GuildChannel>,
    ) -> Option<Self> {
        if let Some(full) = full {
            return Self::from_guild(full);
        }
        if !is_thread(partial.kind) {
            return None;
        }
        Some(Self {
            id: partial.id.get(),
            guild_id: partial.guild_id.get(),
            parent_id: Some(partial.parent_id.get()),
            name: String::new(),
            owner_id: None,
            archived: None,
            locked: None,
            auto_archive_minutes: None,
            invitable: None,
        })
    }
}

fn is_thread(kind: ChannelType) -> bool {
    matches!(
        kind,
        ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
    )
}

pub(crate) fn member_activity_reports(old: &MemberView, new: &MemberView) -> Vec<ActivityReport> {
    if old.user_id != new.user_id {
        return Vec::new();
    }
    let mut reports = Vec::new();
    let added: Vec<u64> = new.roles.difference(&old.roles).copied().collect();
    let removed: Vec<u64> = old.roles.difference(&new.roles).copied().collect();
    if !added.is_empty() || !removed.is_empty() {
        let mut vars = member_vars(new);
        vars.insert("added".into(), role_list(&added));
        vars.insert("removed".into(), role_list(&removed));
        reports.push(ActivityReport {
            event: "member_role_update",
            vars,
        });
    }
    if old.nick != new.nick {
        let mut vars = member_vars(new);
        vars.insert("before".into(), optional_label(&old.nick));
        vars.insert("after".into(), optional_label(&new.nick));
        reports.push(ActivityReport {
            event: "nickname_change",
            vars,
        });
    }
    if old.username != new.username || old.global_name != new.global_name {
        let mut vars = member_vars(new);
        vars.insert("before".into(), bound_text(&old.username, NAME_UNITS));
        vars.insert("after".into(), bound_text(&new.username, NAME_UNITS));
        vars.insert("before_global".into(), optional_label(&old.global_name));
        vars.insert("after_global".into(), optional_label(&new.global_name));
        reports.push(ActivityReport {
            event: "username_change",
            vars,
        });
    }
    reports
}

pub(crate) fn voice_report(
    member: &MemberView,
    old_channel: Option<u64>,
    new_channel: Option<u64>,
) -> Option<ActivityReport> {
    let (event, channel, before) = match (old_channel, new_channel) {
        (None, Some(channel)) => ("voice_join", channel, None),
        (Some(channel), None) => ("voice_leave", channel, None),
        (Some(before), Some(channel)) if before != channel => ("voice_move", channel, Some(before)),
        _ => return None,
    };
    let mut vars = member_vars(member);
    vars.insert("channel".into(), channel_mention(channel));
    vars.insert("channel_id".into(), channel.to_string());
    vars.insert("source_channel_id".into(), channel.to_string());
    if let Some(before) = before {
        vars.insert("before".into(), channel_mention(before));
        vars.insert("before_channel_id".into(), before.to_string());
    }
    Some(ActivityReport { event, vars })
}

pub(crate) fn role_change_report(
    action: RoleAction,
    old: Option<&RoleView>,
    new: Option<&RoleView>,
) -> Option<ActivityReport> {
    let current = new.or(old)?;
    if current.guild_id == 0 || current.id == 0 {
        return None;
    }
    if action == RoleAction::Updated && old.is_some_and(|old| old == current) {
        return None;
    }
    let mut vars = BTreeMap::new();
    vars.insert("action".into(), action.label().into());
    vars.insert("role".into(), role_mention(current.id));
    vars.insert("role_id".into(), current.id.to_string());
    vars.insert("role_name".into(), name_or_unavailable(&current.name));
    vars.insert("detail".into(), role_detail(action, old, new));
    Some(ActivityReport {
        event: "role_change",
        vars,
    })
}

pub(crate) fn thread_created(thread: &ThreadView) -> Option<ActivityReport> {
    thread_created_at(thread, chrono::Utc::now())
}

pub(crate) fn thread_created_at(
    thread: &ThreadView,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<ActivityReport> {
    let mut report = thread_report("thread_create", thread, None)?;
    let notice = if thread_snowflake_is_new(thread.id, now) {
        "created"
    } else {
        "joined/visible"
    };
    report.vars.insert("notice".into(), notice.into());
    Some(report)
}

// Serenity 0.12.5 drops newly_created; the snowflake window is the creation signal.
fn thread_snowflake_is_new(id: u64, now: chrono::DateTime<chrono::Utc>) -> bool {
    if id == 0 {
        return false;
    }
    let created = ChannelId::new(id).created_at().unix_timestamp();
    now.timestamp().abs_diff(created) <= 60
}

pub(crate) fn thread_deleted(thread: &ThreadView) -> Option<ActivityReport> {
    thread_report("thread_delete", thread, None)
}

pub(crate) fn thread_updated(old: Option<&ThreadView>, new: &ThreadView) -> Option<ActivityReport> {
    if let Some(old) = old
        && old.name == new.name
        && old.archived == new.archived
        && old.locked == new.locked
        && old.auto_archive_minutes == new.auto_archive_minutes
        && old.invitable == new.invitable
    {
        return None;
    }
    thread_report("thread_update", new, old)
}

fn thread_report(
    event: &'static str,
    thread: &ThreadView,
    old: Option<&ThreadView>,
) -> Option<ActivityReport> {
    if thread.guild_id == 0 || thread.id == 0 {
        return None;
    }
    let mut vars = BTreeMap::new();
    vars.insert("thread".into(), channel_mention(thread.id));
    vars.insert("thread_id".into(), thread.id.to_string());
    vars.insert("thread_name".into(), name_or_unavailable(&thread.name));
    match thread.parent_id {
        Some(parent) if parent != 0 => {
            vars.insert("channel".into(), channel_mention(parent));
            vars.insert("source_channel_id".into(), parent.to_string());
        }
        _ => {
            vars.insert("channel".into(), "unavailable".into());
        }
    }
    if let Some(owner) = thread.owner_id.filter(|id| *id != 0) {
        let label = owner.to_string();
        vars.extend(templates::user_vars(owner, &label, &label));
    } else {
        vars.insert("mention".into(), "unavailable".into());
    }
    if event == "thread_update" {
        vars.insert(
            "before".into(),
            old.map(|old| name_or_unavailable(&old.name))
                .unwrap_or_else(|| "unavailable".into()),
        );
        vars.insert("archived".into(), flag_label(thread.archived));
        vars.insert("locked".into(), flag_label(thread.locked));
        vars.insert(
            "auto_archive".into(),
            archive_label(thread.auto_archive_minutes),
        );
        vars.insert("invitable".into(), flag_label(thread.invitable));
    }
    Some(ActivityReport { event, vars })
}

fn member_vars(member: &MemberView) -> BTreeMap<String, String> {
    let display = member
        .nick
        .as_deref()
        .map(str::trim)
        .filter(|nick| !nick.is_empty())
        .or_else(|| {
            member
                .global_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
        .unwrap_or(member.username.as_str());
    templates::user_vars(
        member.user_id,
        &bound_text(&member.username, NAME_UNITS),
        &bound_text(display, NAME_UNITS),
    )
}

fn role_detail(action: RoleAction, old: Option<&RoleView>, new: Option<&RoleView>) -> String {
    let text = match action {
        RoleAction::Created => format!(
            "created {}",
            name_or_unavailable(new.map(|role| role.name.as_str()).unwrap_or(""))
        ),
        RoleAction::Deleted => format!(
            "deleted {}",
            name_or_unavailable(old.or(new).map(|role| role.name.as_str()).unwrap_or(""))
        ),
        RoleAction::Updated => match (old, new) {
            (Some(old), Some(new)) => role_changes(old, new),
            _ => "updated; previous role state unavailable".into(),
        },
    };
    bound_text(&text, DETAIL_UNITS)
}

fn role_changes(old: &RoleView, new: &RoleView) -> String {
    let mut parts = Vec::new();
    if old.name != new.name {
        parts.push(format!(
            "name {} → {}",
            name_or_unavailable(&old.name),
            name_or_unavailable(&new.name)
        ));
    }
    if old.colour != new.colour
        || old.secondary_colour != new.secondary_colour
        || old.tertiary_colour != new.tertiary_colour
    {
        parts.push("colour changed".into());
    }
    if old.permissions != new.permissions {
        parts.push("permissions changed".into());
    }
    if old.hoist != new.hoist {
        parts.push(format!("hoist {}", on_off(new.hoist)));
    }
    if old.mentionable != new.mentionable {
        parts.push(format!("mentionable {}", on_off(new.mentionable)));
    }
    if old.position != new.position {
        parts.push(format!("position {} → {}", old.position, new.position));
    }
    if old.unicode_emoji != new.unicode_emoji {
        parts.push("emoji changed".into());
    }
    if old.icon != new.icon {
        parts.push("icon changed".into());
    }
    if parts.is_empty() {
        "updated".into()
    } else {
        parts.join("; ")
    }
}

fn role_list(ids: &[u64]) -> String {
    if ids.is_empty() {
        return "none".into();
    }
    use std::fmt::Write as _;
    let mut text = String::new();
    for id in ids {
        if !text.is_empty() {
            text.push(' ');
        }
        write!(text, "<@&{id}>").expect("writing to a string");
        // Mentions and separators are ASCII. Once over budget, later IDs
        // cannot affect the displayed prefix or the clipping decision.
        if text.len() > LIST_UNITS {
            return bound_text(&text, LIST_UNITS);
        }
    }
    text
}

fn role_mention(id: u64) -> String {
    format!("<@&{id}>")
}

fn channel_mention(id: u64) -> String {
    format!("<#{id}>")
}

fn optional_label(value: &Option<String>) -> String {
    match value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        Some(text) => bound_text(text, NAME_UNITS),
        None => "none".into(),
    }
}

fn name_or_unavailable(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "unavailable".into()
    } else {
        bound_text(trimmed, NAME_UNITS)
    }
}

fn archive_label(minutes: Option<u16>) -> String {
    match minutes {
        Some(0) => "off".into(),
        Some(mins) => format!("{mins} minutes"),
        None => "unavailable".into(),
    }
}

fn flag_label(value: Option<bool>) -> String {
    match value {
        Some(true) => "yes".into(),
        Some(false) => "no".into(),
        None => "unavailable".into(),
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

fn bound_text(text: &str, units: usize) -> String {
    if text.encode_utf16().count() <= units {
        return text.to_string();
    }
    let marker = " [display clipped]";
    let keep = units.saturating_sub(marker.encode_utf16().count());
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let next = ch.len_utf16();
        if used + next > keep {
            break;
        }
        out.push(ch);
        used += next;
    }
    out.push_str(marker);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(
        id: u64,
        username: &str,
        global: Option<&str>,
        nick: Option<&str>,
        roles: &[u64],
    ) -> MemberView {
        MemberView {
            user_id: id,
            username: username.into(),
            global_name: global.map(str::to_string),
            nick: nick.map(str::to_string),
            roles: roles.iter().copied().collect(),
        }
    }

    #[test]
    fn member_diffs_cover_roles_nickname_and_username_only() {
        let old = member(
            42,
            "oldname",
            Some("Old Display"),
            Some("Old Nick"),
            &[1, 2],
        );
        assert!(member_activity_reports(&old, &old).is_empty());

        let nick = member(
            42,
            "oldname",
            Some("Old Display"),
            Some("New Nick"),
            &[1, 2],
        );
        let reports = member_activity_reports(&old, &nick);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].event, "nickname_change");
        assert_eq!(reports[0].vars["before"], "Old Nick");
        assert_eq!(reports[0].vars["after"], "New Nick");

        let cleared = member(42, "oldname", Some("Old Display"), None, &[1, 2]);
        let reports = member_activity_reports(&old, &cleared);
        assert_eq!(reports[0].vars["after"], "none");

        let renamed = member(
            42,
            "newname",
            Some("New Display"),
            Some("Old Nick"),
            &[1, 2],
        );
        let reports = member_activity_reports(&old, &renamed);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].event, "username_change");
        assert_eq!(reports[0].vars["before"], "oldname");
        assert_eq!(reports[0].vars["after"], "newname");
        assert_eq!(reports[0].vars["before_global"], "Old Display");
        assert_eq!(reports[0].vars["after_global"], "New Display");

        let display_only = member(
            42,
            "oldname",
            Some("New Display"),
            Some("Old Nick"),
            &[1, 2],
        );
        assert_eq!(
            member_activity_reports(&old, &display_only)[0].event,
            "username_change"
        );

        let roles = member(
            42,
            "oldname",
            Some("Old Display"),
            Some("Old Nick"),
            &[2, 3],
        );
        let reports = member_activity_reports(&old, &roles);
        assert_eq!(reports[0].event, "member_role_update");
        assert_eq!(reports[0].vars["added"], "<@&3>");
        assert_eq!(reports[0].vars["removed"], "<@&1>");
        assert!(!reports[0].vars.contains_key("content"));
    }
}
