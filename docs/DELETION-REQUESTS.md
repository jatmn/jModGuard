# Deletion requests

A deletion request removes one Discord account's data from one server's guild
store and from that server's core moderation records. The bot performs the work.
Discord itself is never changed: bans, timeouts, kicks and messages already sent
to Discord stay as they are.

This page describes storage, erasure and authorization. The dashboard
workflow is in [WebUI: handling a deletion request](WEBUI.md#handling-a-deletion-request).

## Who can handle requests

A server's own requests (`guild` origin) need a moderator of that server: the
server owner, a Discord permission of Administrator, Manage Server, Kick
Members, Ban Members, Manage Messages or Timeout Members, or a
[Web UI access role](WEBUI.md#access-by-discord-role) mapped to `moderator` or
`settings`. The API checks this with fresh Discord data for every request, and
the bot checks the actor again from its own Discord member data before it
records or changes a request. Losing the permission or role ends access on the
next fresh check. A moderator can act only in a server they moderate, and only
on that server's requests.

The bot owner handles `operator` requests through `/api/owner/deletions`. One
operator request is recorded in every hosted server under the same request ID,
so the operator can cover people who left a server or cannot sign in to its
dashboard. Server moderators never see operator requests, and the operator
workflow never shows one server's requests to another server's moderators.
The preview of what will change is available only after verification, so an
entered ID alone never reveals whether an account has data. Operator
confirmation names the servers whose preview the operator saw and the account
those counts were for (`{"guilds": [...], "subject_id": "..."}`); only those
servers' rows for that account are queued. The bot rechecks the account under
the per-guild lock that serializes every step of the request, so a stale or
concurrent API call cannot confirm a row for another account. A server whose request could not be
checked is never previewed. Recording an
operator request writes nothing until every hosted server can be read, and
the refusal (HTTP 503, `deletion_unreadable`, `written: false`) names each
unreadable server and any readable server that already holds the request from
an earlier attempt. Whether an unreadable server holds it is unknown. Owner
creates, steps and previews run one at a time. A step is never applied in a
server whose request could not be read, since an unchecked row could name
another account; that server is reported with its error. Verifying, previewing, confirming or retrying an
operator request ID that names different accounts in different servers is
refused with `deletion_conflict`; such a request can only be cancelled. A server not yet assigned a guild
store holds no requests, so it never blocks the others. A
request ID stays bound to one account: recording it again for the same account
fills servers an unfinished create missed, and an ID that has finished in any
server is closed, so a missed server needs a new request. An operator request
takes part only in the servers that hosted the bot when it began. Every row of
the request records that one start time as `created_at_ms`, including rows
added later to servers the first attempt missed, so any readable row gives the
same cutoff and the request expires as one. Replaying a create returns a live
row whatever its age (confirmation clears its expiry). A missed server can be
added only while the request's unconfirmed window, counted from that start, is
open; after it closes the create answers `deletion_conflict` and the owner
records a new request. The owner list reports `recovery_open` per request from
the server clock with the same rule the write applies, so a skewed browser
clock never hides or offers recovery wrongly. Recording it again, verifying,
previewing, confirming and retrying all act only in those servers, so a server
that joined later never receives the request and its outage never blocks the
request or its result. With no readable row the start is unknown and every
server counts. Cancel reaches every server. The
dashboard keeps the entered account after a partial create and reuses the same
request ID when Record request is selected again, offers Start a new request
instead, and drops the saved ID by itself once the API reports it closed. An
unfinished request that missed a server offers Record in the missing servers
under its own ID.

## Request lifecycle

Requests live in the guild store table `guild_deletion_requests` (guild schema
25), scoped to one membership like other tenant data.

| State | Meaning | Discord ID stored | Retention |
|---|---|---|---|
| `verifying` | Recorded. Account ownership is not yet confirmed. | Yes | 30 days from creation |
| `verified` | The handler recorded how the requester proved control of the account. | Yes | 30 days from creation |
| `queued` | Confirmed. Waiting for, or in, erasure. | Yes | Until it completes |
| `attention` | An attempt stopped before finishing. Work remains. | Yes | Until a retry completes |
| `complete` | Every step finished. | No | 90 days from completion |

- An entered ID alone never starts an erasure. Verification is a separate step
  that records one method: a direct message from the account, a message from it
  in the server, a signed-in support ticket, or another channel where the
  account proved control. Confirmation requires a verified request.
- A request is visible only to its origin. Requests recorded for one server
  (`guild`) and those recorded by the bot operator (`operator`) cannot see or
  change each other.
- Only `verifying` and `verified` requests can be cancelled. Cancelling deletes
  the row.
- One unfinished request per origin and account is allowed in a membership.
- Expired rows are hidden immediately. The bot prunes them in bounded batches
  every hour in every active server, and when a new request is recorded. If a
  database outage interrupts the hourly sweep, the bot runs it again within
  five minutes; a server whose guild store was unavailable is retried on its
  own every five minutes until it succeeds. A sweep that finds nothing expired
  takes no write lock.
- A completed request keeps the request ID, timestamps, the handlers' Discord
  IDs, the verification method, the attempt count and counts of what changed.
  It keeps no ID, name or excerpt of the requester. Logs name the request ID and
  the failing step, never the requester.

Guild erasure after the bot leaves a server deletes that membership's requests
with the rest of its data.

## What an erasure changes

For the requester's Discord ID in one membership:

- **Message snapshots** they wrote are deleted, 100 rows per transaction. The
  bot's process-only copy of their recent messages in that server is dropped too.
- **Member directory**: their entry, stays, state observations, targeted checks,
  pending rejoin notes and case index rows are deleted. Unresolved ban audit
  facts about them are deleted. Where they were the executor of another
  member's unresolved audit, only the executor is cleared.
- **Cases filed against them** keep the action, outcome, time, source and
  moderator. The subject ID becomes 0, the reason and text excerpts are removed,
  private attachment evidence is cancelled and deleted from storage, and notes
  and corrections in the case history are replaced by a removed marker.
- **Other cases** keep the other member's information. Where the requester was
  the moderator, the actor is removed. Their text excerpts are removed, along
  with private attachments from those messages. Mentions of their ID (`<@ID>`,
  `<@!ID>` or the bare ID) in reasons, excerpts and history are replaced with
  `[removed]`. A history entry they wrote keeps its text and loses its actor.
- **Core moderation records** for the server: their warnings, inactive ban list
  rows and audit log entries are deleted. Audit log entries about other members
  that name their ID keep the entry with the ID replaced by `[removed]`, so the
  other member's ban-reason history stays consistent; these are handled 200 per
  transaction. Where they were the moderator, the moderator ID and
  name are cleared. Mentions of their ID in other members' warning and ban
  reasons are replaced with `[removed]`. An active ban keeps the Discord ID,
  without names or reason, so an unban from the dashboard or a scheduled unban,
  including one already being dispatched, still works; the result counts these
  bans. When such a ban later ends, the unban records a new case with the ID;
  record another request after it if the person asks again.

A later replay of the original case recording is treated like a replay of a
removed case: it does not restore the facts or attach evidence.

Redacted cases carry a `redacted` object (`subject`, `actor`, `reason`,
`evidence`, `mentions`) so readers can show what was removed. A redacted
history entry has the body `{"removed":{}}` or `actor_removed: true`.

Free text is matched only by Discord ID. A name or nickname typed into a note
is not detected. Review the preview and remove a whole case with
**Remove case record** when its remaining text still identifies the requester.

The erasure does not change:

- Discord, including bans and messages or reports already posted to log
  channels.
- Server configuration that names the account, such as ignored-user lists for
  logs. Server administrators manage those settings.
- Short-lived work queues: dashboard bot actions, gateway ban deliveries and
  automod cleanup journal entries. They finish or expire on their own schedule.
- Other servers' data. The operator handles other hosted servers separately.
- The saved username and display name of someone with system admin or server
  admin access, or with a pending application. They are deleted when the last of
  these ends; see [Names on the access lists](DATABASE-BASELINE.md#names-on-the-access-lists).

## Immutability exceptions

Cases and their history are otherwise immutable. Guild schema 25 adds
`guild_erasure_grants`. A redaction inserts a grant for the case, rewrites the
case and history and cancels evidence, then deletes the grant, all in one
transaction. Without a grant the SQL guards reject these updates as before. A
granted case update must keep the action, outcome, time and source, and must add
the `redacted` object. Deleting a requester's unresolved audit facts, or clearing
the executor, uses a `user:<ID>` grant the same way.

## Running and retrying

Confirming or retrying a request writes a `user_erasure:<guild>` marker to core
`meta`, then queues the request, while holding the bot's per-guild tenant lock.
A bot task checks markers every five seconds. Under the same lock it counts an
attempt and runs each step: snapshots, member directory, cases, private evidence
cleanup and core records. Guild-store steps are bounded and idempotent and record
their counts in the same transaction as their changes, so a repeated step neither
repeats work nor double-counts it. Core record counts are added right after the
core transaction; an interruption between the two can under-count them, never
over-count. The marker is removed only when no queued request remains and no
newer marker replaced it. Retry restarts the attempt count.

- A database outage, write fence or lease change leaves the request queued; the
  next tick resumes it. After five interrupted attempts it needs attention.
- A ban that is still being recorded for the account (a pending member ban, or
  a case about them that is still `attempted`) stops the attempt with
  `moderation_in_progress`.
- Private evidence that cannot be deleted yet stops it with
  `evidence_cleanup_pending`. Any cancelled evidence in the server that still
  waits for cleanup, including from another case removal, keeps the request
  from completing, because an in-flight upload could otherwise land later. Follow the
  [private evidence cleanup instructions](TENANT-RUNTIME.md#cases-history-and-evidence).
- A case that still names the account after redaction stops it with
  `cases_remaining`. Any other failure stops it with `erasure_failed`.

A stopped request keeps the Discord ID so a retry can finish. It is never
reported as complete until every step has run and no case names the account.

## In-flight writes, backups and restore

- **In-flight writes.** Activity after the steps run is not part of the
  request. If the person stays in or rejoins the server, new messages, member
  events or a member sync can create new snapshots or a new directory entry,
  and a later moderation action can create a new case. A Discord ban that stays
  in place can be imported again by member sync.
- **Backups.** Database backups taken before the erasure still contain the
  data until the backup is deleted or expires under the operator's or hosting
  provider's retention.
- **Restore.** Restoring a guild store or core database from a backup taken
  before the erasure restores the erased data and the request's earlier state.
  After a restore, check completed requests from the last 90 days and record and
  run them again for any that are missing or no longer complete.

## Storage and access

Requests are stored with the rest of the server's guild-store data and get the
same at-rest protection and access controls as that store. They contain only
what verification and erasure need: the Discord ID until completion, the
handlers' Discord IDs, the verification method and counts.
