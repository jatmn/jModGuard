# Commands

Commands are edited in the WebUI **Commands** tab as a form: no JSON. Enabled
commands are also registered as Discord **slash commands** (same logic,
different invocation).

- **Custom commands** live in the database (per server, with a global fallback)
  and can be renamed, reworded, re-permissioned, disabled or given a cooldown.
- **Built-in commands** ship with the bot. Each server can override its
  aliases, description, usage, behavior settings (default reason, delete days,
  default minutes/count/seconds, default subcommand), reply, log event, enabled
  state, cooldown, role/channel restrictions and
  [allowed roles](#permission-levels). The name and behavior kind stay
  fixed, and the permission can be raised but never set below the shipped level.
  A save is refused for an alias with spaces, a role ID of 0, or a delete-days,
  default timeout or default slowmode value outside the editor's limits.
  An override is a server row under the built-in's name that the writer marks
  with `builtin_override: true`; **Reset to default** deletes it. Unmarked server
  rows under a built-in name (older copies of global seeds, or a custom command
  that a later release turns into a built-in) are ignored. Global built-in rows
  are shipped seeds and are never applied, and the API refuses saving a
  built-in at the global scope. Copying configuration to or from the global
  scope skips built-in rows. A copy into the global scope replaces editable
  command rows, including those built-in seeds. The bot restores missing seeds
  when it opens the database.
  When two overrides claim the same new alias, the built-in whose name sorts
  first keeps it. While a rolling update pairs this API with an older bot,
  saving an override is refused until both are updated.
- **System admin only** lists fixed status commands. The configured instance
  owner and system admins with a current grant can run them only in an approved,
  active server. Prefix commands send status and the source server ID to the
  caller by direct message.
  If Discord blocks the DM, the caller can use `/stats` for a private reply.
  Legacy custom commands that use the status behavior follow the same rules.
  A guild command override cannot disable the built-in or change its aliases or access.

Prefix commands: `<prefix><name> <args>` (default prefix `!`). If an
argument is missing or invalid, the bot names it and shows the command syntax,
an example, and the help command. Public usage replies expire after 30 seconds.

## Built-in commands

| Command | Category | Permission | Description |
|---|---|---|---|
| `!ban <user> [--dm] [--minutes N] [reason]` | Moderation | mod | Ban a user; optional `--dm` DMs the reason (aliases: `!yeet`, `!b`) |
| `!softban <user> [reason]` | Moderation | mod | Ban, delete the last 24 hours of messages, then unban so the user can rejoin |
| `!unban <user> [reason]` | Moderation | mod | Unban a user (`!ub`) |
| `!kick <user> [--dm] [reason]` | Moderation | mod | Kick a user; optional `--dm` DMs the reason (`!k`) |
| `!timeout <user> [minutes [reason]]` | Moderation | mod | Omit both trailing arguments to use the configured default. Supply minutes before a reason. Use `0` to remove a timeout (`!mute`, `!t`) |
| `!warn <user> [reason]` | Moderation | mod | Warn a user (`!w`) |
| `!warns <user>` | Moderation | mod | List a user's warnings |
| `!warnclear <user>` | Moderation | mod | Clear a user's warnings |
| `!userinfo [user]` | Moderation | mod | Cached profile, warnings, and recent cases (defaults to you). A cached voice channel is named only when the caller can view it; otherwise the voice field is `unavailable` and omits the name and id. Channel mentions in case reasons use that rule. A private thread, including an archived one, also needs Manage Threads on the parent or known thread membership; uncached membership is `unavailable` and omits the id. An archived public thread stays with parent visibility. A user, role, or channel mention whose id is zero or does not fit is `unavailable` |
| `!purge [count]` | Moderation | mod | Delete recent messages. Supply a positive count (capped at 100), or omit it to use the configured default; pinned messages count toward it but are never deleted (`!clear`, `!p`) |
| `!say [#channel] <text>` | Moderation | mod | Post a message as the bot (`!echo`) |
| `!slowmode [seconds]` | Moderation | mod | Set slowmode on this channel. Omit seconds to use the configured default |
| `!banlist [limit]` | Moderation | mod | Recent bans tracked by the bot (`!bans`) |
| `!voice <user>` | Moderation | mod | Report a user's cached voice channel (`not cached` when the guild is absent from cache, for an id, mention, name, or nickname; hidden or uncached channels are reported without naming them) |
| `!setname <name>` | Admin | admin | Queue the bot's nickname for application in this server |
| `!prefix <prefix>` | Admin | admin | Change this server's command prefix |
| `!template <list\|get\|set\|reset> [event] [text]` | Admin | admin | Edit log event templates |
| `!rule <list\|toggle\|dryrun> [rule] [on\|off]` | Admin | admin | Toggle rules or set dry-run mode (including exact-image and repeated-text rules) |
| `!logchannel <list\|set\|unset> [event] [#channel]` | Admin | admin | Route events to channels |
| `!testregex <pattern> [sample]` | Admin | admin | Test a regex against raw + normalized text |
| `!help [command]` | Utility | everyone | List commands (`!commands`, `!h`) |
| `!about` | Utility | everyone | Project embed: repo link, version, uptime, highlights (plain text without Embed Links) |
| `!stats` (`!status`) | System admin only | system admin | Uptime, this server’s retained moderation counts, release state, and the bot and API containers’ CPU and memory |

`/kick` and `/ban` accept an optional boolean `dm` to DM the reason to the target.

For a timed ban, use `!ban <user> --minutes 60 [reason]` or the optional
`minutes` option on `/ban`. The duration must be a positive whole number.
The expiry is saved with the ban and survives a restart. The existing action
worker lifts due bans on its next poll; overdue bans are processed after startup.
Omitting the duration leaves a new ban permanent. Supplying a duration for an
already banned user sets a new expiry. The expiry attaches only to the ban the
command observed or recorded: if the user's recorded ban is lifted, replaced or
first recorded elsewhere while the command runs, the command reports that the
expiry was not saved and that ban stays permanent. If the bot cannot read the
recorded ban, the ban still goes ahead; only a ban the command sends itself then
takes the expiry. A manual unban cancels the pending expiry.
The expiry is saved before the moderation log is delivered.
An automatic unban is attempted once; a failed or uncertain Discord request is
logged for moderator follow-up and is not retried. See
[Timed-ban expiry](BOT-ACTIONS.md#timed-ban-expiry) for the operator checks.

Slash equivalents exist for the mod/admin commands (`/ban`, `/kick`, `/timeout`,
`/warn`, `/warns`, `/warnclear`, `/userinfo`, `/purge`, `/say`, `/slowmode`, `/voice`,
`/unban`, `/softban`,
`/setname`, `/prefix`, `/template`, `/rule`, `/testregex`, `/help`, `/about`,
`/stats`).

For `/rule`, set `name` to the rule ID, `action` to `dryrun`, and `value` to
`on` or `off`. `off` switches exact-image and repeated-text rules to normal
delete-and-ban mode.

## Permission levels

Checked before a command runs; the *caller's* level decides access:

| Level | Requirement |
|---|---|
| `everyone` | any member |
| `mod` | has Kick/Ban Members, Manage Messages, or Moderate Members |
| `admin` | Administrator or Manage Server |
| `owner` | the `bot.owner_id` in `config.toml` |

Extra per-command restrictions: `roles` (must hold one of these role IDs) and
`channels` (command only works in these channel IDs).

Allowed roles (`grant_roles`, **Also allow these roles** in the WebUI): a member
holding one of these role IDs passes the `mod` or `admin` level check without the
Discord permission. They never satisfy `owner`. They replace only the level check:
the `roles` and `channels` restrictions still apply, and so do the checks a
command makes when it runs (for example, the [role hierarchy](#role-hierarchy)
for ban, kick and timeout, and the onboarding trap's Manage Server check).
Built-in overrides and custom commands both take them. Only someone with Manage
Server (or Administrator) can add, change or remove them, because command
edits, resets and configuration copies need Manage Server in the API and in the
bot's writer; a Web UI `settings` role cannot edit commands. Allowed roles are per
server: a save at the global scope is refused, a copy into the global scope drops
them, and @everyone or role ID 0 is refused. Slash commands are registered without
`default_member_permissions`, so every member already sees them and the bot applies
the same check when one is used. An older bot ignores allowed roles and drops them
when it saves a command, so nobody gains access through them until both services
are updated; save them again afterwards if a rolling update removed them.

### Role hierarchy

`ban`, `softban`, `kick` and `timeout` (prefix and slash), and custom-command
`timeout`, `kick` and `ban` steps, apply the same role hierarchy as
[queued WebUI bans](BOT-ACTIONS.md#queued-bans), however the caller was allowed
to use the command. They refuse the server owner, and a member whose highest
role is not below the caller's, unless the caller owns the server. Equal roles
are refused; roles at the same position rank the lower role ID higher, as in
Discord. The check reads the server, the target and the caller from Discord
when the command runs (up to three requests), so cached roles do not decide.
Someone who is not in the server can still be banned by ID. When the bot cannot
read that data, or a member holds a role the server read does not list, the
command is refused and nothing is changed. A ban is checked before it holds
the member's ban slot, and again after the bot's lookup of an existing Discord
ban, right before it is recorded and sent. A custom command is refused before
any of its steps run, and checks again before each `timeout`, `kick` or `ban`
step; a step refused then is skipped, and the reply always ends with that
notice, whatever the response template. After the first skipped step, later
ones are counted on one summary line. Earlier steps are not undone.

## Custom commands (action plans)

The WebUI **Commands → New custom command** editor builds a command whose
behavior is a **list of steps** executed in order. Plans with target-capable
steps accept an optional first user argument (or slash `user` option). When
supplied, it is the target; targeted plans require the command's permission to
be at least `mod`. Without a target, self-service steps use the caller.
`timeout`, `kick`, and `ban` require a target.

| Step | Behavior |
|---|---|
| `reply` | send a message in the invoking channel (templates supported) |
| `dm` | DM the target user (or the caller when omitted) |
| `log` | emit a log event to its configured channel |
| `add_role` / `remove_role` | grant/revoke a role on the target (or caller when omitted) |
| `timeout` | timeout the required target |
| `kick` / `ban` | kick/ban the required target (gated by the command's permission and the [role hierarchy](#role-hierarchy)) |
| `delete_command_message` | delete the message that invoked the command |
| `react` | add an emoji reaction to the invoking message |
| `wait` | sleep N seconds before the next step |

Every step is audited; a failing step is logged and execution continues.

Example: a `!welcome` plan: `reply "Hi {user}, welcome to {guild}!"` →
`react 👋` → `log (plan_executed) "`{actor}` ran `{command}`"`.

## Response templates

Each command's `response` field is a template rendered after success, e.g.
`Banned {target} | {reason}`. Variables: `{user} {actor} {actor_id} {guild}
{channel} {target} {target_id} {reason} {minutes} {count} {name} {prefix}
{seconds} {duration} {response} {emoji}`. Built-in replies start with their
command's map emoji; `{emoji}` lets a custom reply opt in (see
[Templates](TEMPLATES.md#emoji)). Leave it empty and the behavior's built-in reply (if
any) is used. When `!say` posts into the invoking channel the reply is
suppressed as redundant — the posted text is already visible there — so a
prefix invocation sends nothing and the deferred slash answer is withdrawn.
A post into another channel still confirms in the invoking channel.

For timeout and slowmode, `{duration}` is the compact interval (for example
`1h 30m` or `1m 30s`). `{minutes}` and `{seconds}` retain their raw numeric
values for custom responses. The bot renders the exact shipped timeout and
slowmode response wording compactly at reply time; saved definitions remain
compatible with older bots, and other custom wording is preserved.

## Alias notes

Prefix aliases match exactly. Slash command names must be
`[a-z0-9_-]` — the slash sync sanitizes names automatically.

Stats replies with one embed in the log-notice style (see
[templates](TEMPLATES.md)): bold title **Status**, a colored side bar, and
inline-code values. The title and all six field names carry one Unicode emoji
from the shared map in `src/emoji.rs`, matching log titles and labels.
**Server stats** shows Uptime, Cases, Warns and Bans as
inline fields; **Release status** has one bot, api and webui line with its
running short SHA, age, the short SHA its channel publishes and state; **Container use** shows bot and API CPU and memory.
The side bar is green when every component is up to date (an unmanaged WebUI
included) and yellow, the system-notice color, when any release is not current,
unknown, stale, failed, unverified or the release lookup failed. Embed limits
and truncation match log reports, and mentions are disabled. If Discord
refuses the embed for missing permissions (Embed Links, 403/50013), the bot
sends the reply once as plain text instead. With the default (empty) response,
or a customized response that uses `{response}`, that plain text carries the
stats in the earlier text layout; a customized response without `{response}`
falls back to just its own text, as before. A customized command response is
sent as message text above the embed; one that uses `{response}` receives
that plain-text stats reply and no embed, so the data is not shown twice.
Uptime and release ages use compact years, months,
weeks, days, hours, minutes, and seconds (`13m 38s`; intermediate zeros stay, as in
`1d 0h 0m 38s`), with fixed 360-day years, 30-day months, and 7-day weeks,
rounded down to whole seconds; a newly started process shows `0s`. Release
availability is shown in words with an icon: ✅ up to date, ↔️ different source
(the channel publishes another source; which build is newer is not compared), ⚠️
source matches but the image digest is unverified or differs, ❓ unknown. The WebUI
line shows **Storage drift** when that state is recorded. A mismatch can clear the
observation while preserving a queued or failed install state, so the line can also
show `unknown`.
A component with no cached release row shows `not checked`, with no icon, SHA or age. Container use is
this bot process's own cgroup. Memory is real program use (`memory.current` minus
`inactive_file`) shown against `memory.max` (`max` means no limit). A cgroup v1
`memory.limit_in_bytes` at the unlimited sentinel, or at least the host's total
memory (`MemTotal`), caps nothing and is also shown as `no limit`; the host total
itself is never shown. A host that
does not report memory shows `not reported by host`. When
`memory.stat` is missing or unreadable, it is raw `memory.current` (or v1
`memory.usage_in_bytes`) marked `(includes page cache)`. CPU is the latest
background sample. `!status` does not wait for one; until a sample
exists that row is `unavailable`. When `JMODGUARD_READ_TARGET` points at the
API loopback read listener (for example `127.0.0.1:8083`) and
`JMODGUARD_CONTROL_SECRET` matches, the bot fetches
the API container sample in parallel with the rest of the reply (short
timeout). The values come from whichever API copy answered; they are not an
aggregate, and the copy's process ID is not shown.
A missing or slow reading is `unavailable`, never `0`.

Prefix `!status`
uses the same stats command, permissions and response; the slash name remains
`/stats`. On upgrade, untouched saved stats definitions gain the alias once.
Customized definitions remain unchanged; add `status` in the Commands editor if
needed. If any saved command already uses that name or alias, automatic alias
upgrade is skipped to preserve its routing.
