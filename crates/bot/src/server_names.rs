//! Keeps the guild store's role and channel names current for the Web UI
//! pickers (#621) and preset channel selection. A failed write is logged and
//! never affects live moderation. Each refresh stores the whole snapshot again, so a missed
//! event heals on the next role or channel change or Gateway reconnect.

use crate::db::guild_data::{OnboardingTrapSetup, ServerChannelName, ServerNames, ServerRoleName};
use crate::state::BotState;
use parking_lot::Mutex;
use serenity::model::{
    channel::{ChannelType, GuildChannel, PermissionOverwrite, PermissionOverwriteType},
    guild::{Guild, Role},
    id::{RoleId, UserId},
    permissions::Permissions,
};
use serenity::prelude::Context;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::sync::{Arc, LazyLock};

fn channel_kind(kind: ChannelType) -> Option<&'static str> {
    Some(match kind {
        ChannelType::Text => "text",
        ChannelType::Voice => "voice",
        ChannelType::Category => "category",
        ChannelType::News => "announcement",
        ChannelType::Stage => "stage",
        ChannelType::Forum => "forum",
        ChannelType::Unknown(16) => "media",
        // Threads, DMs and directories are not server channels a rule can name.
        _ => return None,
    })
}

pub fn snapshot<'a>(
    roles: impl IntoIterator<Item = &'a Role>,
    channels: impl IntoIterator<Item = &'a GuildChannel>,
) -> ServerNames {
    ServerNames {
        roles: roles
            .into_iter()
            .map(|role| ServerRoleName {
                id: role.id.get().to_string(),
                name: role.name.clone(),
                color: role.colour.0,
                position: i64::from(role.position),
                managed: role.managed,
            })
            .collect(),
        channels: channels
            .into_iter()
            .filter_map(|channel| {
                Some(ServerChannelName {
                    id: channel.id.get().to_string(),
                    name: channel.name.clone(),
                    kind: channel_kind(channel.kind)?.to_owned(),
                    parent_id: channel.parent_id.map(|id| id.get().to_string()),
                    position: i64::from(channel.position),
                })
            })
            .collect(),
        observed_at_ms: None,
        onboarding_trap: None,
    }
}

fn onboarding_setup(guild: &Guild, bot_id: UserId) -> OnboardingTrapSetup {
    let bot_permissions = guild.members.get(&bot_id).and_then(|bot| {
        let everyone = guild.roles.get(&RoleId::new(guild.id.get()))?;
        let mut permissions = everyone.permissions;
        let mut top = everyone;
        for id in &bot.roles {
            let role = guild.roles.get(id)?;
            permissions |= role.permissions;
            if top == everyone || role > top {
                top = role;
            }
        }
        Some((permissions, top))
    });
    let roles_at_or_above_bot = bot_permissions.map_or_else(Vec::new, |(_, top)| {
        guild
            .roles
            .values()
            .filter(|role| {
                role.id.get() != guild.id.get() && (top.id.get() == guild.id.get() || *role >= top)
            })
            .map(|role| role.id.to_string())
            .collect()
    });
    let mut grants: std::collections::HashSet<RoleId> = guild
        .roles
        .values()
        .filter(|role| !role.permissions.is_empty())
        .map(|role| role.id)
        .collect();
    let mut member_grants = std::collections::HashSet::new();
    for overwrite in guild
        .channels
        .values()
        .flat_map(|channel| &channel.permission_overwrites)
    {
        if overwrite.allow.is_empty() {
            continue;
        }
        match overwrite.kind {
            PermissionOverwriteType::Role(role) => {
                grants.insert(role);
            }
            PermissionOverwriteType::Member(user) => {
                if let Some(member) = guild.members.get(&user) {
                    member_grants.extend(member.roles.iter().copied());
                }
            }
            _ => {}
        }
    }
    OnboardingTrapSetup {
        bot_can_kick: bot_permissions.map(|(permissions, _)| {
            guild.owner_id == bot_id
                || permissions.intersects(Permissions::ADMINISTRATOR | Permissions::KICK_MEMBERS)
        }),
        roles_at_or_above_bot,
        roles_with_grants: grants.into_iter().map(|role| role.to_string()).collect(),
        roles_with_member_grants: member_grants
            .into_iter()
            .map(|role| role.to_string())
            .collect(),
    }
}

pub(crate) fn refresh_for_member_grants(
    app: &Arc<BotState>,
    ctx: &Context,
    guild_id: u64,
    user_id: UserId,
) {
    schedule_refresh(app, ctx, guild_id, Some(user_id));
}

const MAX_PENDING_MEMBERS: usize = 128;

enum PendingRefresh {
    Full,
    Members(HashSet<UserId>),
    MemberOverflow,
}

impl PendingRefresh {
    fn needs_snapshot<'a>(
        &self,
        overwrites: impl Iterator<Item = &'a PermissionOverwrite>,
    ) -> bool {
        // A grant can belong to a user absent from the member cache.
        let mut member_grants = overwrites.filter_map(|overwrite| match overwrite.kind {
            PermissionOverwriteType::Member(user) if !overwrite.allow.is_empty() => Some(user),
            _ => None,
        });
        match self {
            Self::Full => true,
            Self::Members(users) => member_grants.any(|user| users.contains(&user)),
            Self::MemberOverflow => member_grants.next().is_some(),
        }
    }
}

/// Busy guilds and changes waiting for their next pass. An empty slot keeps
/// ownership with the worker while it reads the cache and publishes a snapshot.
static REFRESHING: LazyLock<Mutex<HashMap<u64, Option<PendingRefresh>>>> =
    LazyLock::new(Default::default);

/// Store the cached guild's names after a Gateway guild, role or channel event.
/// The cache already reflects the event. One task per guild writes at a time and
/// repeats while newer events arrive, so the last write is always the latest
/// cache and a burst of reorder events costs a few writes, not one each. Runs in
/// the background so activity logs and moderation never wait for it.
pub fn refresh_from_cache(app: &Arc<BotState>, ctx: &Context, guild_id: u64) {
    schedule_refresh(app, ctx, guild_id, None);
}

fn schedule_refresh(app: &Arc<BotState>, ctx: &Context, guild_id: u64, member: Option<UserId>) {
    if !enqueue_refresh(guild_id, member) {
        return;
    }
    let (app, cache) = (Arc::clone(app), Arc::clone(&ctx.cache));
    tokio::spawn(async move {
        refresh_pending(&app, &cache, guild_id).await;
    });
}

async fn refresh_pending(app: &BotState, cache: &serenity::cache::Cache, guild_id: u64) {
    while let Some(pending) = take_refresh(guild_id) {
        // Eligibility and the owned snapshot use the same cache observation.
        let observed_at_ms = jmodguard::control::now_ms();
        let names = cache
            .guild(guild_id)
            .and_then(|guild| snapshot_for_refresh(&guild, cache.current_user().id, &pending));
        if let Some(names) = names {
            record(app, guild_id, names, observed_at_ms).await;
        } else {
            // Keep a sustained stream of negative batches from monopolizing
            // the worker's executor thread.
            tokio::task::yield_now().await;
        }
    }
}

fn snapshot_for_refresh(
    guild: &Guild,
    bot_id: UserId,
    pending: &PendingRefresh,
) -> Option<ServerNames> {
    let overwrites = guild
        .channels
        .values()
        .flat_map(|channel| &channel.permission_overwrites);
    if !pending.needs_snapshot(overwrites) {
        return None;
    }
    let mut names = snapshot(guild.roles.values(), guild.channels.values());
    names.onboarding_trap = Some(onboarding_setup(guild, bot_id));
    Some(names)
}

/// True when this caller should start the refresh task for `guild_id`.
fn enqueue_refresh(guild_id: u64, member: Option<UserId>) -> bool {
    let mut running = REFRESHING.lock();
    let (start, pending) = match running.entry(guild_id) {
        Entry::Occupied(entry) => (false, entry.into_mut()),
        Entry::Vacant(entry) => (true, entry.insert(None)),
    };
    if let Some(user) = member {
        match pending.get_or_insert_with(|| PendingRefresh::Members(HashSet::new())) {
            PendingRefresh::Members(users) if users.len() < MAX_PENDING_MEMBERS => {
                users.insert(user);
            }
            PendingRefresh::Members(users) if !users.contains(&user) => {
                // Drop the IDs and check for any positive member grant on the next pass.
                *pending = Some(PendingRefresh::MemberOverflow);
            }
            _ => {}
        }
    } else {
        *pending = Some(PendingRefresh::Full);
    }
    start
}

/// Take the next batch, or release the guild when no changes remain.
fn take_refresh(guild_id: u64) -> Option<PendingRefresh> {
    let mut running = REFRESHING.lock();
    let next = running.get_mut(&guild_id).and_then(Option::take);
    if next.is_none() {
        running.remove(&guild_id);
    }
    next
}

async fn record(app: &BotState, guild_id: u64, names: ServerNames, observed_at_ms: i64) {
    let Some(enrollment) = crate::cases::capture(app, guild_id).await else {
        return;
    };
    let (store, scope) = match app.tenant.live(enrollment).await {
        Ok(live) => live,
        Err(error) => {
            tracing::warn!(guild_id, "server names scope unavailable: {error:#}");
            return;
        }
    };
    if let Err(error) = store
        .replace_server_names(scope, names, observed_at_ms)
        .await
    {
        tracing::warn!(guild_id, "server names not saved: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_overflow_requires_a_positive_individual_overwrite() {
        let guild = 9_007_199_254_740_002;
        let member = UserId::new(1);
        let role_allow = PermissionOverwrite {
            allow: Permissions::VIEW_CHANNEL,
            deny: Permissions::empty(),
            kind: PermissionOverwriteType::Role(RoleId::new(17)),
        };
        let unrelated_member = UserId::new(MAX_PENDING_MEMBERS as u64 + 2);
        let member_deny = PermissionOverwrite {
            allow: Permissions::empty(),
            deny: Permissions::VIEW_CHANNEL,
            kind: PermissionOverwriteType::Member(unrelated_member),
        };
        let member_allow = PermissionOverwrite {
            allow: Permissions::VIEW_CHANNEL,
            deny: Permissions::empty(),
            kind: PermissionOverwriteType::Member(unrelated_member),
        };
        for id in 1..=MAX_PENDING_MEMBERS {
            assert_eq!(
                enqueue_refresh(guild, Some(UserId::new(id as u64))),
                id == 1
            );
        }
        assert!(!enqueue_refresh(guild, Some(member)));
        assert!(matches!(
            take_refresh(guild),
            Some(PendingRefresh::Members(users)) if users.len() == MAX_PENDING_MEMBERS
        ));
        for id in 1..=MAX_PENDING_MEMBERS + 1 {
            assert!(!enqueue_refresh(guild, Some(UserId::new(id as u64))));
        }
        let overflow = take_refresh(guild).unwrap();
        assert!(!overflow.needs_snapshot(std::iter::empty()));
        assert!(!overflow.needs_snapshot([&role_allow, &member_deny].into_iter()));
        assert!(overflow.needs_snapshot([&role_allow, &member_allow].into_iter()));
        for id in 1..=MAX_PENDING_MEMBERS + 1 {
            assert!(!enqueue_refresh(guild, Some(UserId::new(id as u64))));
        }
        assert!(!enqueue_refresh(guild, None));
        assert!(!enqueue_refresh(guild, Some(member)));
        assert!(
            take_refresh(guild)
                .unwrap()
                .needs_snapshot(std::iter::empty())
        );
        assert!(take_refresh(guild).is_none());
        assert!(enqueue_refresh(guild, Some(member)));
        assert!(matches!(
            take_refresh(guild),
            Some(PendingRefresh::Members(users)) if users == HashSet::from([member])
        ));
        assert!(take_refresh(guild).is_none());
    }
}
