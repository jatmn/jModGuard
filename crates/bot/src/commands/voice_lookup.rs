//! Cached voice-channel lookup for the `!voice` command.

use serenity::model::guild::Guild;
use serenity::model::id::{ChannelId, GuildId, UserId};
use serenity::model::voice::VoiceState;

use super::member_can_view_channel;

/// Shipped success line when the member is in a cached voice channel.
pub const IN_CHANNEL_TEMPLATE: &str = "**{target}** is in **{channel}** (`{channel_id}`)";
/// Rendered when the member has no cached voice state or left a channel.
pub const NOT_IN_CHANNEL_TEMPLATE: &str = "**{target}** is not in a voice channel.";
/// Rendered when the guild is not present in the gateway cache.
pub const GUILD_NOT_CACHED_TEMPLATE: &str = "**{target}** voice state is not cached.";
/// Rendered when the target is in voice but the channel cannot be named (hidden or uncached).
pub const CHANNEL_UNAVAILABLE_TEMPLATE: &str =
    "**{target}** is in a voice channel that cannot be reported.";

const CHANNEL_NAME_CLIP: usize = 100;

/// Render one shipped `!voice` reply with its map emoji.
pub fn render_reply(template: &str, vars: &std::collections::BTreeMap<String, String>) -> String {
    let template = jmodguard::emoji::decorate_template(jmodguard::emoji::reply("voice"), template);
    crate::templates::render(&template, vars)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceLookupSnapshot {
    InChannel {
        channel_id: u64,
        channel_name: String,
    },
    NotInChannel,
    /// Guild absent from the gateway cache.
    GuildNotCached,
    /// In voice, but the actor may not view the channel or it is missing from cache.
    ChannelUnavailable,
}

/// Reads the gateway cache and returns an owned snapshot. Callers must drop the
/// cache reference before awaiting.
pub fn snapshot_cached_voice(
    cache: &serenity::cache::Cache,
    guild_id: GuildId,
    actor_id: UserId,
    actor_roles: &[serenity::model::id::RoleId],
    target: UserId,
) -> VoiceLookupSnapshot {
    let Some(guild) = cache.guild(guild_id) else {
        return VoiceLookupSnapshot::GuildNotCached;
    };
    match guild.voice_states.get(&target) {
        None => VoiceLookupSnapshot::NotInChannel,
        Some(state) => snapshot_voice_state(cache, guild_id, &guild, actor_id, actor_roles, state),
    }
}

fn snapshot_voice_state(
    cache: &serenity::cache::Cache,
    guild_id: GuildId,
    guild: &Guild,
    actor_id: UserId,
    actor_roles: &[serenity::model::id::RoleId],
    state: &VoiceState,
) -> VoiceLookupSnapshot {
    let Some(channel_id) = state.channel_id else {
        return VoiceLookupSnapshot::NotInChannel;
    };
    if !channel_belongs_to_guild(cache, guild_id, guild, channel_id) {
        return VoiceLookupSnapshot::ChannelUnavailable;
    }
    if !actor_can_view_channel(guild, actor_id, actor_roles, channel_id)
        || !super::private_thread_visible_to(guild, actor_id, actor_roles, channel_id)
    {
        return VoiceLookupSnapshot::ChannelUnavailable;
    }
    let channel_name = guild
        .channels
        .get(&channel_id)
        .map(|channel| clip_channel_name(&channel.name))
        .unwrap_or_else(|| channel_id.to_string());
    VoiceLookupSnapshot::InChannel {
        channel_id: channel_id.get(),
        channel_name,
    }
}

fn channel_belongs_to_guild(
    cache: &serenity::cache::Cache,
    guild_id: GuildId,
    guild: &Guild,
    channel_id: ChannelId,
) -> bool {
    if guild.channels.contains_key(&channel_id) {
        return true;
    }
    for cached_guild_id in cache.guilds() {
        if cache
            .guild(cached_guild_id)
            .is_some_and(|cached| cached.channels.contains_key(&channel_id))
        {
            return cached_guild_id == guild_id;
        }
    }
    false
}

fn actor_can_view_channel(
    guild: &Guild,
    actor_id: UserId,
    actor_roles: &[serenity::model::id::RoleId],
    channel_id: ChannelId,
) -> bool {
    member_can_view_channel(guild, actor_id, actor_roles, channel_id)
}

fn clip_channel_name(name: &str) -> String {
    let (prefix, fit) = jmodguard::scalars::clip(name, CHANNEL_NAME_CLIP);
    if fit != jmodguard::scalars::ScalarFit::Over {
        return name.to_owned();
    }
    let mut clipped = String::with_capacity(prefix.len() + '…'.len_utf8());
    clipped.push_str(prefix);
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use serenity::model::channel::{
        GuildChannel, PermissionOverwrite, PermissionOverwriteType::Role as RoleOverwrite,
    };
    use serenity::model::guild::Role;
    use serenity::model::id::RoleId;
    use serenity::model::permissions::Permissions;

    #[test]
    fn hidden_voice_channel_is_not_named_without_view_permission() {
        let (guild_id, target) = (GuildId::new(10), UserId::new(42));
        for hidden in [false, true] {
            let mut everyone = Role::default();
            everyone.id = RoleId::new(10);
            everyone.permissions = Permissions::VIEW_CHANNEL;
            let mut channel = GuildChannel::default();
            channel.id = ChannelId::new(100);
            channel.guild_id = guild_id;
            channel.name = "Secret".into();
            if hidden {
                channel.permission_overwrites = vec![PermissionOverwrite {
                    kind: RoleOverwrite(everyone.id),
                    allow: Permissions::empty(),
                    deny: Permissions::VIEW_CHANNEL,
                }];
            }
            let mut guild = Guild::default();
            guild.id = guild_id;
            guild.owner_id = UserId::new(99);
            guild.roles.insert(everyone.id, everyone);
            guild.channels.insert(channel.id, channel);
            let state: VoiceState = serde_json::from_value(serde_json::json!({
                "channel_id": "100", "deaf": false, "guild_id": "10", "mute": false,
                "self_deaf": false, "self_mute": false, "self_stream": null, "self_video": false,
                "session_id": "fixture", "suppress": false, "user_id": "42",
            }))
            .unwrap();
            guild.voice_states.insert(target, state);
            let cache = serenity::cache::Cache::new();
            let mut event: serenity::model::event::GuildCreateEvent =
                serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
            cache.update(&mut event);
            let expected = if hidden {
                VoiceLookupSnapshot::ChannelUnavailable
            } else {
                VoiceLookupSnapshot::InChannel {
                    channel_id: 100,
                    channel_name: "Secret".into(),
                }
            };
            assert_eq!(
                snapshot_cached_voice(&cache, guild_id, UserId::new(1), &[], target),
                expected
            );
        }
    }
}
