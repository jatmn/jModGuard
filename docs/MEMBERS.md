# Member directory and import

The Members page is a guild-scoped directory of current members and people with
confirmed ban history. It stores Discord user IDs, current/last-observed names,
known membership stays, and references to selected moderation cases. It does not
archive messages or infer activity from idle members. Current members retain their
known join date indefinitely. An ordinary departure without retained ban history
becomes eligible for cleanup after a five-minute grace period. A confirmed ban
retains known join context and case history through unban, rejoin, and later leave.

## Initial import

Each new bot identity and guild enrollment gets one initial import. The bot
lists existing members itself; administrators do not supply a member list. The
default page is 100 members, and requests from the new sync worker are spaced
at least 15 seconds apart across its guilds. A guild with roughly 11,000 members
needs about 110 populated pages plus a terminal request, so the member phase
takes roughly 28 minutes at the default pace, plus latency, other guilds,
current bans, retries, and any available history recovery. The top of the
Members page is a short status area: one live-coverage line, then the import.
A running, waiting, paused or failed import shows its state, reason, progress bar
and timing in that compact view, and distinguishes this estimate from known totals.
A finished import is one line with its member and ban counts, finish date and
duration. Every date on the page uses one time zone label (for example PT, not
PDT beside PST). Before the bot admits a genuinely new enrollment, the page says it is awaiting
the first bot initialization and disables run controls. Once a saved run exists,
its controls become available. Missing metadata for an already admitted
enrollment instead needs attention; it never authorizes a new initial seed.
Command Center reports **not imported** until the bot creates that first job. A
queued or running import shows **stalled** after more than one hour without
progress, or after twice the expected page interval when that is longer. Its
status shows the saved reason and next attempt.
While the page is visible, the status keeps following an acknowledged sync
control and separate audit recovery even if the initial import is complete.
The member-stage finish time is a preliminary forecast from a recent bot
initialization with a known guild count, then anchored to committed pages and
the shared request pace across active guilds and competing paced checks. Once
successive pages are committed, it also uses their measured interval. If progress
becomes too old to support that forecast, the remaining time and finish time
become unknown. An unconfirmed worker is not labeled as crashed. A completed
member stage uses the actual number traversed rather than retaining the
starting guild estimate.
Its collapsed **Details** show saved counts for each phase; current-ban and audit totals
may be unknown, so those phases use indeterminate progress. Existing version10
runs keep their old aggregate count and known member total, but cannot
reconstruct earlier ban, check, or audit counts after migration; Details
mark those counts unknown. Local case history
may still be finishing after the Discord phases are done. That stage records
only whether it finished, so its row and the progress bar's screen-reader text
say **Not counted** instead of giving a count.
For a known Discord rate limit, the status counts down to the next attempt and
uses a recent count and pace anchor to revise the member-stage finish time.
Paused, offline, stale or unpredictable work has no finish forecast. Details
show the last progress time separately from the time the status was checked.
A later Reconcile has its own counters; the prior successful run's time
and final counts remain visible independently.

An unfinished import resumes from its durable cursor after restart. A full
Discord members, bans, or audit page whose cursor repeats or moves the wrong
way is not committed. That job stops in needs attention. An administrator can
select Retry, and a full Reconcile can take over stalled bounded audit recovery.
A paused
import stays paused. Completion is durable for the bot identity and enrollment:
source commits, image releases, schema upgrades, restarts, and redeployments do
not start another initial import. An empty directory or missing job metadata is
not permission to reseed. Retry on a completed initial import is a no-op,
except it resumes audit recovery that stopped because a Discord page did not
advance. Controls recheck the saved import state at execution; a queued control
that is no longer allowed does not overwrite needs attention or a pause.
A queued Pause or Resume delivered after the import reaches `complete` instead
succeeds as a no-op with a `member_sync_already_completed` receipt. Once the
initial import is complete, the bot schedules a full **Reconcile from Discord**
for a recorded gap that audit-only recovery cannot clear. It uses the existing
request pace and backoff. Automatic runs start at least six hours after the
last full Reconcile started. An administrator can select **Reconcile from
Discord** sooner once the previous run finishes.
The Members status and Command Center badge show the gap's reason and time.
Coverage shows **reconciling** when recovery is queued or running and
**unverified** before the bot queues eligible work, during cooldown or backoff,
or when the job needs attention. A blocked run reports why and how it resumes.
Reconcile retries permission errors on its saved backoff. Live events and
bounded checks for affected users continue throughout recovery.
A bot process's first Gateway Ready is a restart gap. When a shutdown signal
stops the previous process while every Ready shard is still connected, it
records that time as a planned stop; the stop counts only if that process then
released its lease. If the new process reaches Ready within 10 minutes of it
and the initial import is complete, the gap shows only a muted note and the
completed audit recovery below clears it on its own. Joins and leaves missed in those minutes
are accepted until the next live event or Reconcile; departure cleanup still
checks membership since the gap. A crash, a stop without a connected Gateway
or a confirmed release, a restart during the initial import, a longer or
unknown downtime (including a stop time ahead of the new host's clock), a replaced Gateway session inside one process, an
unavailable guild, or a failed per-user save still needs Reconcile, and any
such gap keeps a later short restart from clearing itself. A short restart
whose audit pagination stalls falls back to a full Reconcile. Bounded audit
recovery retries permission errors on its saved backoff. A full Reconcile
includes the pending audit window and releases departure cleanup when the
covered gap and local case history are complete.
The bot separately catches up
available ban and unban audit actions after a Gateway gap using the same paced
request budget; this audit-only recovery does not list all members or current
bans and does not change the original initial-import completion time. The status
reports its ban/unban stage, checked-entry count, waiting reason, and next
attempt separately from the completed initial import.
An ordinary departed person's saved stay waits through a known pending audit
gap before cleanup; a current-member/current-ban absence check alone cannot
exclude a ban and later unban during that gap. Once available audit recovery
settles, a targeted absence check allows safe ordinary cleanup, while a
recovered ban retains that person's known join context.
If another coverage gap is observed while a reconciliation is still
finishing, that older run cannot clear the newer warning. The bot schedules
the next full scan when the cooldown expires.

The bot uses its existing Discord HTTP client and rate limiter. Current ban-list
entries establish present ban state, identity, and any supplied current reason,
but Discord does not return the original ban or join date in that list. Imported
roster rows carry the actual join timestamp supplied by Discord. Older events
unavailable locally or beyond
Discord's audit retention remain unknown. A snapshot observation never becomes
a falsely dated ban or join action.
When a current-ban snapshot is the only evidence of a ban, per-user history
shows a ban-present observation with unknown event time rather than inventing
a dated ban action. An absence check instead shows a ban-absent observation.
A failed historic ban attempt does not stand in for a confirmed present state.
A later exact case or audit action remains a separate canonical history entry.

## Search and history

The page searches saved user IDs, pasted mentions, display names, and usernames
without making a Discord request. The displayed name uses the first nonempty
server nickname, global display name, or username, then falls back to the ID.
Results can be filtered by current membership, current ban, previous ban, and
known join-date range (UTC calendar dates).
Current members and newest join first are the defaults. The Member, User ID,
Joined and Status headings each toggle between ascending and descending.
Member names are ordered by the displayed name with ASCII case ignored.
Unknown join dates use zero for ordering and stay outside date filters.
Ties use numeric user ID in the selected direction. The URL saves the sort,
filters and page size. Changes restart pagination from the first page.

The Members API accepts `sort=name|user_id|joined|status` and `dir=asc|desc`.
If `dir` is omitted, `joined` defaults to descending and the other sorts
default to ascending. Use `from` and `to` for inclusive UTC join dates.
The API also accepts the `joined_from` and `joined_to` date aliases and the
`joined_newest` (descending) and `joined_oldest` (ascending) sort aliases.
An unknown `status` returns HTTP 400 with a JSON `error` field.

Use the opaque `next_cursor` as `after` with the same guild enrollment, search,
status, join dates, sort, and direction. A mismatch returns HTTP 400. Cursors
issued before filter binding, including timestamp-and-ID cursors, require a
restart without `after`. Clients can change the page limit and total-count
option between requests. Each request defaults to 50 members and caps the response
at 250. With `include_total=true`, the response
includes the number of matches across all pages. Paging reads the current saved
directory, so changes to a member's sort value between requests can move it
across the cursor. The sort and status filters use scoped indexes. Substring
search and join-date restrictions can examine additional rows in that index.

A case file's **Member page** link opens this search for that user ID across all
retained members, so banned and departed subjects are found too.
Displayed timestamps use the viewer's local time zone. History is paginated and
links selected actions to canonical cases. Distinct repeated bans and unbans
remain distinct actions when their identities are known. Unknown action dates
and incomplete coverage are labeled as such. An unlinked Gateway ban/unban
observation is labeled separately from an audit-ID verified action; a later
audit record may describe the same Discord change. The directory does not
merge them by matching user and nearby time or count them as two verified
actions. A confirmed, dated Discord ban or unban audit entry can appear with
its audit ID, actor, and reason while its association to a local bot case is
unresolved. It has no case link and may describe a bot action already listed;
the page does not count it as another canonical case. Once the exact audit
source links to that case, the unresolved entry is replaced by the linked
case entry. Bot-owned actions retain their exact operation-to-audit source
links when that association is known.
An idempotent bot unban response saying the person was already unbanned remains
a successful control receipt but is recorded as an attempted case, not proof
of an earlier ban. Older application unban cases without that response detail
cannot establish retained ban history by themselves; confirmed ban cases and
dated audit actions still do.

When an explicit reconciliation confirms that a previously saved member or
current ban is absent, the history shows a state-reconciliation observation.
The time of the actual departure or unban remains unknown; the separate check
time says only when Discord's current state was verified. An ordinary live
rejoin keeps only its current stay, while a person with confirmed ban history
keeps earlier known stays.
When a tokenless remove arrives for a rejoined member, one paced user check
resolves the membership instance. A confirmed absence closes that saved stay
at the original remove event time and supplies its saved join date to the
departure message; a still-present or newer stay is not reported as departed.
If a ban check or pending-ban verification changes the row first, the remove
event no longer applies. When that saved stay is still current, a second check
is queued. Confirmed absence then has no known departure time.
The queued check survives a bot restart. A ban observation alone can establish
that the person is no longer a current member but cannot invent the departure
time; a later matching remove may provide it.

The API requires fresh Manage Guild authorization, the WebUI's captured
`x-jmodguard-enrollment` token, and a live tenant-store scope for reads. Sync
controls are submitted as typed bot actions with stable request IDs; the bot
rechecks actor permission before applying them. A read-only preview cannot
request sync work. Member IDs are JSON strings.

## Retention and deployment

Member profile and stay ownership belongs to the guild store. Case reasons and
evidence stay in canonical case storage; directory history links those cases
without copying private payloads. Authorized case removal deletes its projection
from member history. Guild erasure removes the directory with the existing
enrollment erasure policy. Operator-managed backups must preserve the
initial completion record and retained history. A deliberate fresh database is
a new installation and cannot restore history that was not backed up.

Independent installations normally use distinct bot identities and databases.
Running the same Discord token against separate databases needs operator-level
Gateway and pacing coordination; one database's worker lease cannot coordinate
another database.

## Storage sizing

The directory fixtures below were measured against guild schema v12 in local
SQLite with 4 KiB pages and `VACUUM`. These are historical measurements, not
absolute sizes measured for the current v14 schema. They include the nullable
stay identity on paced target checks; the bulk fixtures have no pending checks.

Guild migration 0013 adds the unresolved-audit table and its user-history index,
plus scope/source guards. It adds empty-store overhead and storage for each
unresolved audit, including any saved reason. Guild migration 0014 replaces the
case-retention trigger without adding tables, indexes or columns. Neither
migration changes the directory, stay, case-index or state-observation row
layouts measured below. The same-row-mix growth comparisons therefore remain
useful estimates when unresolved audits are absent, but the v12 absolute totals
do not include v13's added schema overhead. Measure a current v14 store for its
absolute footprint and account separately for unresolved-audit rows.

An empty guild store measured 274,432 bytes. With one saved stay per
current member, 11,000 ordinary-name members measured 7,888,896 bytes total
(7,614,464 bytes above the empty store). A fixture using long Unicode global
names and nicknames measured 12,189,696 bytes total (11,915,264 bytes above
empty). Adding two extra stays, four case-index identities, and one unknown-time
state observation for each of 110 retained banned people raised the ordinary
fixture by 212,992 bytes to 8,101,888 bytes total. A separate hypothetical
fixture using the unresolved-audit extension with 110 own-audit rows added
28,672 bytes to the ordinary fixture; this row count is a storage sensitivity,
not an assumed ban frequency.
Canonical case payloads, WAL files, backups, and provider replication are
outside these directory/index measurements.

At the planning input's net growth of 3,285 current members per year, a
43,850-member ordinary-name fixture, representing ten years at that rate,
measured 30,658,560 bytes total (30,384,128 bytes above the empty store).
The difference from the same-name 11,000-member fixture is 22,769,664 bytes
over ten years, or about 2.28 MB (2.17 MiB) per year under the same row mix
and indexing. Churn and retained ban/case frequency can change that rate. The plan's earlier 2.50 MB
ordinary and 3.26 MB Unicode figures excluded final stays and indexes; the
historical v12 fixtures above include those rows and indexes. The earlier candidate
measurements used a different row shape and name generator, so their difference
from these figures is not a pure schema overhead estimate.

For the v22 sort-index migration, local SQLite 3.46.1 with 4 KiB
pages measured 22.1 MiB of file growth for short names and 34.7 MiB
for long Unicode names. Both synthetic fixtures had 50,000 rows in one
enrollment (45,000 current, 2,500 banned, 2,500 previously banned), with
empty nicknames on half the rows. The migration reserved 98.7 MiB for
each fixture. The v23 rebuild of the four name indexes added 0.2 MiB
and 12.8 MiB, respectively, after reusing pages from the dropped indexes.
These measurements cover database pages on local SQLite. They exclude
WAL and provider storage.
