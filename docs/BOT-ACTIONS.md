# Queued administrative actions

The API queues typed ban, unban and log-channel requests and returns HTTP 202 with a receipt.
The bot executes them using its existing Discord client. The WebUI reports pending work
and provides an Actions tab for manual status refresh, cancellation of unstarted work,
and force-cancel of stuck log-channel requests. Acceptance
is not completion. The API needs OAuth credentials but no bot token.
The nickname outbox remains a separate active path; see
[nickname membership checks](ENROLLMENTS.md#nickname-reconciliation).

## Storage contract

- Admission accepts positive guild/actor IDs and validated typed payloads. No SQL,
  executable code, arbitrary URLs or credentials are part of the action protocol.
  Snowflakes accept string or integer input and serialize as strings; an optional
  channel ID also accepts/serializes null for a clear. Claim tokens are never serialized.
- A request key is `<positive Unix seconds>_<nonce>` (at most 64 ASCII characters).
  Retrying the same guild/key/actor/payload returns the existing receipt. A conflicting
  actor or payload fails. A receipt belonging to another membership also fails; it is
  never rebound to a new join. Unknown remote commit outcomes require the **same** key.
- Primary transactions enforce a per-guild pending limit and one active action per
  target (user for unban, event for log configuration). Uncertain work occupies both
  limits within its membership. Ban and unban are separate targets (`ban:<user>`,
  `unban:<user>`). Reads and cancellation
  require the current membership; scoped helpers also check the caller's captured identity.
  These checks are not user authorization or tenant credential isolation.
- Claims are exclusive. Beginning consumes the claim once before any future dispatch;
  both begin and completion match the stored guild, actor, payload, expiry, claim and
  enrollment ID/join timestamp, and require that membership to remain active.
  Expired pending/claimed work cannot begin. Expired running work becomes uncertain and
  is never automatically retried. A known late result can resolve its original claim while that membership remains active.
- Completion commits its status and local unban record/audit or log-setting change in
  one transaction. This records a **trusted caller's reported result**, not proof that
  Discord performed an operation. SQL receipts cannot make a remote Discord action
  atomic or guarantee exactly-once delivery. The dispatch library reports outcomes as described below.
  Direct writes and queued completion share log-mapping/version semantics: a clear
  advances configuration versions/revisions only when a mapping is actually deleted.
  An absent-mapping queued clear still commits its completed action state atomically.
- Pending and claimed work can be cancelled within its guild. Claimed work has not
  begun a Discord mutation. Running ban or unban work cannot be cancelled as if Discord
  never ran. Log-channel `running` and `uncertain` rows can be force-cancelled
  because Discord is not mutated until local completion; that frees the event so a
  newer save can run. A newer queued log-channel request supersedes active queued
  work for that guild/event and current membership atomically, matching a direct
  log-channel upsert/delete. Late completion cannot overwrite the newer setting.
  It cannot undo a remote effect already performed.
  Clearing an absent mapping still supersedes queued changes, but does not advance
  configuration versions or revisions when no mapping was deleted.
- A confirmed queued ban without a saved owned Gateway echo uses request time
  provisionally. Its retained `member_ban` event holds the exact row, membership
  and original expiry needed for recovery, independently of the prunable receipt.
  Saving its first exact owned echo reconciles the row in the same transaction as
  the inbox insert, using the observation time and the existing later-ban/unban
  boundaries. A current row regains its original deadline; an ended row cannot
  affect a newer ban. The pending marker is consumed once, so replay cannot
  re-date the row, extend expiry or resurrect it after a later unban. A deadline
  already consumed by automatic unban stays consumed, including when that
  dispatch is still in flight or finishes failed/uncertain.
- Cleanup removes only a bounded batch of resolved operational history. Age uses the
  later of completion and request timestamp. It never purges unresolved uncertain work
  or retained moderation audits. Deletions and a monotonically increasing admission
  cutoff commit together; old keys remain invalid after pruning, restart, clock rollback
  or a later retention increase. Extant matching receipts can acknowledge retries only
  within their original current membership.

`bot_actions::Limits`, configured through `[actions]` in both services, supplies defaults: 32 active requests per guild,
300-second maximum age, seven-day resolved-history retention and 128-row cleanup batch.
The bot runs one sequential task with poll and cleanup timers, skipping missed ticks.
Polling defaults to one second and cleanup to one hour. No new client or dependency is
added; the worker waits for a real Gateway bot identity before draining. Protocol forward clock tolerance is five minutes. Poll-time expiry processing
is capped at 64 rows per state group and recent history reads at 50 rows.

## Membership-bound storage

Migration 0008 binds every new action to an active `guild_enrollments` identity and join
timestamp. Retirement/replacement cancels pending/claimed work and marks running work
uncertain in the same transaction as the membership change. Matching/stale membership
observations remain write-free. A former membership's uncertain outcome remains retained
and does not block a new membership's target. Direct log writes do not cancel that old
uncertain record; erasure/reconciliation remain separate work.

Use `enqueue_enrolled_bot_action`, `enrolled_bot_action`, `recent_enrolled_bot_actions`
and `cancel_enrolled_bot_action` for API callers that have captured membership during
authorization. Each verifies guild, enrollment ID and join timestamp inside the primary
transaction before admitting/replaying, reading or cancelling. Changed identity returns
`EnrollmentChanged`; failed membership verification returns `EnrollmentUnverified` without
exposing database details. These values identify a scope; they grant no user permission.

The existing guild-ID helpers remain trusted internal operations: they resolve current
membership at the operation, without protecting an earlier authorization snapshot. They
must not replace captured-scope helpers in dashboard routes. Status reads hide
old/unbound memberships. `bot_action_dispatch` rechecks running claim identity,
current membership and persisted guild write fences at the primary, preserving whether
dispatch was blocked by enrollment replacement or a write fence. It does not perform
Discord validation or a mutation. Both the action poll advisory and claim selection
exclude fenced guilds. Once an action poll opens a claim transaction, expiry processing
can expire overdue `pending`/`claimed` work and mark overdue `running` work uncertain
across guilds. Local log-channel completion checks the write fence again in the same
transaction as the setting write so a fence raised during Discord channel validation
still fails closed. Unban completion preserves the Discord result but skips its local
ban-mirror and event writes if a write fence appeared after dispatch.

Pre-0008 actions remain unbound. Migration cancels unstarted work, marks running work
uncertain, and keeps resolved/uncertain receipts; no old request is assigned to an existing
membership. Old keys cannot be resubmitted as new work. Start matched bot/API builds,
bot first; rollback needs matched pre-upgrade backup/binaries. Runtime activation
adds no schema migration; the current core lineage runs through step 0020.
Migration 0015 stores component-update coordination; 0016 persists shared per-bot
member-sync pacing. Migration 0017 indexes ordered event/ban pages and expiring
bot actions. Migration 0018 keeps one active ban row per guild and user.

## Dispatch library

`action_worker` provides the bot-side executor and sequential batch drain, scheduled by
`jmodguard-bot`. The API uses only captured admission/read/cancel helpers. The
service-boundary guard rejects unscoped API queue access and bot-token dispatch in the API.

The executor first checks the bot's own join timestamp through REST. When that positive
observation proves that a gateway rejoin was missed, it advances the enrolled membership
and atomically cancels the old, still-unconsumed claim; later requests can bind to the
repaired membership instead of repeating `bot_membership_changed`. Missing or unreadable
REST timestamps remain unavailable failures, not proof of a changed membership. A REST
timestamp may match a Gateway timestamp after omitting its subseconds, but any later
positive timestamp—even later in the same Unix second—is replacement evidence. Exact
stored enrollment IDs and timestamps remain the durable dispatch fence, so an observed
replacement still cancels stale work instead of replaying it.
If a persisted guild write fence races that repair, the old claim finishes without
dispatch. Its outcome code remains `guild_move_fenced` for compatibility with stored
action receipts. Other repair-storage failures use the existing unavailable outcome when
a receipt can still be written; expiry remains the fallback when the database itself cannot
persist that receipt.

After that check, the executor consumes the immutable claim on the primary before any
dispatch-capable operation. A copied/stale/modified claim cannot begin again. It then
fetches the acting user's member record and guild roles. Unban requires BAN_MEMBERS; log
configuration requires MANAGE_GUILD or a role the guild mapped to the `settings`
[access level](WEBUI.md#access-by-discord-role). Guild owner and administrator
permissions are honored; installation-owner status grants no dispatch bypass. An active
member timeout denies either action for non-owner, non-administrator actors, even when
their roles retain the required permission; authorization resumes after expiry. No OAuth,
member roster, message cache, new client or additional library is needed. Callers supply
the bot's existing HTTP client and real cached bot identity; placeholder identity is refused.

Immediately before unban, a primary check verifies the running claim and active membership
again. Channel changes verify a text-based channel belongs to that guild. Clear requires no
channel lookup. Final SQL completion rechecks the claim/membership and preserves direct
configuration supersession. Failed validation produces a failed receipt without dispatch.

The configured timeout bounds validation and the Discord mutation. A timeout before invoking
unban is failed; after invocation it is uncertain. Discord's specific Unknown Ban response
is an already-unbanned success, other explicit client rejections are failed (except 408),
and transport/server/timeout ambiguity is uncertain. The worker does not automatically
resend failed or uncertain actions. The underlying SDK's HTTP/rate-limit behavior remains;
this is not a guarantee of exactly one wire request. Once an unban reaches the Discord
mutation boundary, the worker also records one tenant case using the durable action ID as
its application source, preserving the captured enrollment, actor and reason. Succeeded
and uncertain unban cases that may still receive a bot-executor audit entry remember that
identity in-process so it can be linked; `already_unbanned` records the case but does not
register audit pending identity because Discord made no mutation. Unmarked manual/external
unbans still do not. Before
dispatch it registers a bounded one-shot suppression so the matching gateway echo does
not create another case; unmarked manual/external unbans still do. A definitive Discord
rejection releases the marker immediately, while an uncertain result retains it for the
bounded gateway window.

`finish_dispatched_bot_action` shares the existing atomic receipt/effect/audit transaction.
For a successful local log-setting result, it checks expiry after acquiring the primary
writer lock. Expired local work becomes failed without changing mappings or configuration
versions. Confirmed remote unban results may be recorded late in their original membership.
The existing trusted `finish_bot_action` data-layer helper retains its earlier contract;
worker integrations must use the deadline-aware variant.

If receipt persistence fails after Discord was called, local effects roll back together;
the worker reports the error and never resends the action. If completion is rejected
because the action was superseded or its membership ended, the worker warns with the
action ID, reported state/outcome and whether the remote mutation started. It preserves
the recorded cancellation or uncertainty and does not retry the action. Aborting a worker
after begin leaves consumed work running; later expiry processing marks it uncertain. No restart or
claim timeout reclaims it. This favors avoiding duplicate effects over automatic completion.
A missed departure, a permission change after the REST check, or a request already sent
cannot be made atomic with SQL. Replica writer coordination and live Discord validation
remain prerequisites for broader guarantees.

`WorkerLimits` is a trusted library input separate from storage `Limits`: defaults are
four sequential actions per drain and 15 seconds per validation/Discord operation block.
Validation accepts 1–64 actions and 1–120 seconds and runs before consuming a claim.
These are implementation defaults/bounds, not measured capacity or active deployment
requirements. Bot-only `[action_worker]` configuration exposes these limits and timers.
Claim and receipt SQL retain the existing database operation deadlines outside that block.

Local worker tests cover duplicate/modified claims, claimed cancellation before dispatch, cancellation/expiry, permission and
membership changes, missed-rejoin repair, failed verification, current-role authorization,
channel supersession, request timeouts, abandoned dispatch, receipt rollback, batch bounds
and late local effects.
The disposable remote-libSQL smoke exercises lost completion responses without resending
and deadline-aware log completion. Mock outcomes do not validate live Discord behavior.

## Timed-ban expiry

The same bot task lifts due timed bans (`!ban <user> --minutes N`, see
[COMMANDS.md](COMMANDS.md)) after each queue drain, examining at most `batch_size` due
bans per poll and making at most `batch_size` database reads to find them. The initial
advisory statement checks actions first and searches for expiries when no actions are due.
If action work is due, the worker checks expiry after the drain using the current time. A combined
read failure falls back to the separate checks. Eligible expiries require an active
enrollment in an unfenced guild whose retry time has arrived or is unset. An advisory
miss skips expiry without opening a primary transaction or clearing retry history.
Replica lag can defer an expiry to a later poll. Selection and claim use the primary.
Before consuming a deadline the worker
checks the bot's own join timestamp through REST, as the executor does. An unavailable
check defers that guild's expiries; the rest of the poll continues with other guilds. The
guild is then skipped until a retry time held in the bot process: 60 seconds after that
failed check finishes, doubling after each consecutive failure up to 15 minutes, and
cleared by a successful check. Checks in one poll run in turn and each may wait for the
request timeout, so the delay counts from that check's end rather than the poll's start. A
poll checks guilds without a retry time first. Guilds whose retry time has arrived come
after them, earliest retry time first; one read passes over those that no longer have a
due expiry. Primary selection can discard a stale retry when it exhausts eligible work
or passes over the guild to reach a later retry. Guilds that keep failing therefore
cannot fill every poll's batch and starve other guilds, even when there are enough of
them to keep every poll busy. A restart checks each guild again. A newer join repairs the
enrollment. The old membership's deadline is then never dispatched. That check answered,
so it clears the guild's retry time. While the deadline is consumed and the unban
runs, the worker holds the same in-process slot as a ban command, so a concurrent ban of
that user is refused instead of being undone. A command that holds the slot defers the
expiry.

As for a queued unban, a confirmed automatic unban (not Discord's `already_unbanned`
response) is saved to the guild's member directory, so a missed Gateway callback does
not leave the user shown as banned. The save is dated when the unban request was sent,
so a ban the directory observed after that time, such as an external re-ban during the
request, is kept and queued for a Discord ban check. If that save fails, the bot logs
`confirmed automatic unban state not saved` and records a member-directory coverage gap.

A consumed deadline is not restored. Each automatic unban is attempted **once**: a
failed or uncertain Discord request is not retried after a poll, restart or upgrade.
The bot logs `automatic unban failed or uncertain; moderator follow-up required` and
records the tenant case outcome. If the bot's membership changed, or a fence appeared
after the deadline was consumed, it logs `automatic unban skipped` and the ban stays
active. For either message, verify the ban in Discord and use `!unban` or the dashboard
if the user should no longer be banned.

## Queued bans

`POST .../ban` (Ban Members, page membership, `request_id`) queues a real Discord ban:
`user_id`, an optional `reason` (default `banned via WebUI`, at most 512 characters, no
control characters), `delete_message_days` (0 to 7) and an optional positive
`duration_minutes`. Before Discord is called the worker rechecks the requester's Ban
Members like an unban, then applies the ban command's refusals and Discord's role
hierarchy: never the server owner (`cannot_ban_owner`) or the bot (`cannot_ban_bot`), the
bot must hold Ban Members (`bot_missing_ban_permission`), and a member whose highest role is
not below the bot's (`target_role_not_below_bot`) or the requester's, unless the requester
owns the server (`target_role_not_below_moderator`), is refused. Ban, kick and timeout
commands apply the same owner and moderator checks; see
[Role hierarchy](COMMANDS.md#role-hierarchy). Someone who is not in the
server is banned by ID; Discord's Unknown User is `unknown_user`, and an unreadable check is
`ban_check_unavailable`. Like a ban command, a queued ban holds the user's ban slot from
before these checks until its completion commits. It is refused (`ban_in_progress`) while
a ban command, an automatic unban or a gateway ban/unban observation for that user holds
the slot, and a ban command started meanwhile is refused. Refusals are failed receipts
without a Discord request.

The worker then calls Discord create-ban with the reason as the audit-log reason and the
deletion window. Discord's Missing Permissions is `bot_missing_permissions`; other explicit
rejections are `discord_rejected`, and transport ambiguity or a timeout after the call is
uncertain, as for unban. Only a confirmed ban (`banned`) writes local records: completion
commits the receipt, the ban row (moderator = requester, `operation_id` = action ID, filling
the bot's own gateway echo row when it arrived first), its deadline when a duration was
given (bound to the action's membership, lifted by the timed-ban expiry below) and one
`member_ban` audit event in one transaction, skipping local writes if a write fence
appeared. A later unban or ban wins, as for gateway deliveries. The echo row keeps its
observation time, so a later unban ends it even when applied after completion, and an echo
already ended stays ended. Its deadline checks later boundaries against that observation,
so an unban between request start and the owned echo does not suppress the current ban's
deadline. A matching owned echo saved in the delivery inbox supplies that observation
even if it has not been projected yet; completion dates its row at the observation so
an older unban applied later cannot end it. The first matching delivery supplies that
boundary, rather than a later redelivery. Without a known echo, a ban row, unban event,
or gateway unban or another ban delivery saved after the request was sent (applied or
still pending) records this ban as an ended row. In that fallback, a row completion
inserts is dated when the request was sent, as a gateway row is dated when it was
observed, so an unban or ban observed after the request
still ends or follows it even if it is saved after completion. None of these replaces the
current ban or takes this ban's deadline. The worker also records one tenant ban case with the action ID
as its application source so the later Discord audit entry links to it. Failed and uncertain bans
write no ban row or case and release the gateway echo marker, so a ban Discord did apply
whose echo arrives afterwards is recorded from its gateway event like a manual ban. An
echo consumed before an uncertain result, or a timed-out call, records only the ban row,
with no case; the uncertain receipt asks the moderator to check Discord. A bot that is offline leaves the request queued
until it expires (`expired_before_execution`).

The Bans page dialog shows the receipt it was given and then reads `POST .../actions`
every two seconds for at most one minute while it stays open, to show the result or
refusal. Bot actions keeps the result.

## HTTP, browser and deployment contract

Ban (`POST .../ban`), unban (`POST .../unban`), set log channel (`PUT .../logchannels/{event}`) and clear log channel
(`DELETE .../logchannels/{event}`) require a JSON `request_id` and the loaded page's
`x-jmodguard-enrollment` header. Routes are under `/api/guilds/{guild_id}`. Actor identity
comes from the session, never the body. Every request rechecks Discord permissions.
`GET` and `POST .../actions`, and `DELETE .../actions/{id}`, also require the page membership; status
returns up to the latest 50 receipts filtered to the caller's current action permissions.
The SPA reads that list with `POST` so a CDN cannot reuse a cached `GET`. `GET` and `POST .../logchannels/{event}` return one mapping; the receipt watcher reads it with `POST`.
Unstarted (`pending`/`claimed`) work can be cancelled. Log-channel work that is `running`
or `uncertain` can also be force-cancelled so a newer save can run; this does not undo
Discord. Running ban or unban work cannot be cancelled. Global guild-0 paths do not admit actions.

The browser saves the request key, payload identity and membership in session storage
before sending. A lost response retains that key across retries/reloads in the same tab.
It clears it only after a valid receipt or explicit user confirmation. Old-membership,
expired or invalid keys require explicit clearing and a separate reviewed submission;
there is no automatic retry with a new key. Denied session storage prevents submission.
The Actions tab uses manual refresh, with no general background polling. A log-channel
save is the exception: the edited row immediately shows its accepted queued value and a
bounded receipt watcher removes that marker or restores the authoritative mapping when
the action finishes, so normal saves do not require a configuration refresh. The watcher
reads `POST .../actions`, and a failed receipt reads `POST .../logchannels/{event}`. Cancel unstarted work
from that table, including claimed requests. Force-cancel a stuck log-channel request that
is running or unknown so a new save can run; this does not undo Discord. Refresh bans after
completion to see the applied result. “Outcome unknown” requires inspection;
submitting fresh work can repeat an effect already performed.

Deploy matching bot, API and frontend builds, bot first, and reload old browser pages.
Older clients without request IDs/page headers are rejected. Use one bot and one API;
shared sessions, distributed worker ownership and complete tenant isolation remain future
work. Both services still require database write access. Public library helpers are trusted
internal operations, not a security API. Assign the bot token only to the bot and OAuth
credentials only to the API; ignoring a shared file's fields does not hide its raw contents.

The Members status card uses `POST .../member-sync/actions` for typed
`pause`, `resume`, `retry`, and `reconcile` requests with the same stable
`request_id` idempotency key, page-membership, and fresh Manage Guild checks. The
bot records a receipt after applying a control to scoped guild-store sync state. The store
rechecks the saved import state at execution. Replaying an already applied
operation key returns the current status without changing it. Otherwise, a
control incompatible with the saved state fails with
`member_sync_invalid_operation` instead of overwriting needs attention or a
pause, with one completed-state exception: a queued `pause` or `resume` delivered
after the import reaches `complete` succeeds as a no-op with a
`member_sync_already_completed` receipt. `retry` on a completed initial import
also returns that receipt without starting another seed, unless audit recovery
stopped because a Discord page did not advance; requeueing that recovery returns
`member_sync_updated`. `reconcile` is the
separate explicit full Discord scan. See [MEMBERS.md](MEMBERS.md).

## Runtime controls

Environment overrides TOML. `[actions]` is shared; configure the same storage policy in
both processes. `[action_worker]` is bot-only and ignored by the API. UI controls remain
future work. All timers must be positive; protocol bounds remain validated in code.

| Section / field | Default | Environment override |
|---|---:|---|
| `actions.pending_per_guild` | 32 | `JMODGUARD_ACTION_PENDING_PER_GUILD` |
| `actions.max_age_secs` | 300 | `JMODGUARD_ACTION_MAX_AGE_SECS` |
| `actions.history_retention_secs` | 604800 | `JMODGUARD_ACTION_HISTORY_RETENTION_SECS` |
| `actions.cleanup_batch_size` | 128 | `JMODGUARD_ACTION_CLEANUP_BATCH_SIZE` |
| `action_worker.poll_secs` | 1 | `JMODGUARD_ACTION_POLL_SECS` |
| `action_worker.cleanup_interval_secs` | 3600 | `JMODGUARD_ACTION_CLEANUP_INTERVAL_SECS` |
| `action_worker.batch_size` | 4 | `JMODGUARD_ACTION_BATCH_SIZE` |
| `action_worker.request_timeout_secs` | 15 | `JMODGUARD_ACTION_REQUEST_TIMEOUT_SECS` |

Migrations 0006 and 0008 extend the recognized `jmodguard-core-1` baseline; start the matching bot
before the API. See [schema/setup and rollback boundaries](DATABASE-BASELINE.md).
Local SQLite tests and the optional disposable remote-libSQL smoke cover storage and
transport contracts. They do not validate live Discord/Bunny operations.
