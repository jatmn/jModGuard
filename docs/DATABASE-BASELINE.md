# Fresh database baseline

This overhaul starts a new database lineage, `jmodguard-core-1`. Point it at an
empty database for a new installation. Databases created by the previous application
or unpublished development baselines with a different marker are unsupported. This release does not
copy, convert, erase or adopt them. Recreate development fixtures explicitly.

The v0.2.0 baseline writes `meta.schema_family` in the same transaction as
its tables and `user_version=23`. An interrupted uncommitted initialization leaves
no partial marker. Bot startup resumes the remaining schema and bootstrap steps
from the recorded version. API startup waits for the bot to publish the completed
bootstrap marker.

Both processes check the family on an authoritative snapshot. Foreign/unmarked schemas,
invalid initialized versions and schemas newer than the running binary fail startup
without clearing readiness or rewriting application rows. A schema-family/version
mismatch is non-retryable. Version numbers describe steps within this lineage; they do
not authorize migration from an unrelated database with the same numeric version.
This is a compatibility guard, not a credential/tenant security boundary or a complete
schema-integrity validator.

New schemas omit the retired `messages`, `members`, `users` and unused `mutes` tables.
Their archive, roster, user-profile and retention data helpers are removed from the
shared library. Ordinary event reporting and the detector's working state do not need
SQL history. Warnings, bans, selected events, nickname jobs and mutation receipts remain
in the new schema; this does not import records from an unsupported database.

The application is still being overhauled. The full case/evidence model, membership-scoped tenant
data, shared/dedicated routing, scoped database privileges, erasure and recovery
contracts are not implemented by this baseline. Existing configuration/default healing,
legacy global-channel schema scaffolding and the unused internal retention field await
later cleanup; they do not provide old-environment import support.

Local regressions check schema contents, reopen with retained moderation records,
unsupported-database preservation, newer/invalid version rejection, empty API startup
and atomic rollback of the first schema/marker. The optional remote libSQL smoke now
checks the absence of archive tables on a disposable local server. This does not establish
Bunny behavior. No Bunny resource was created,
modified or used to establish provider-specific behavior.
## Setup and recovery boundary

Use a new local SQLite path or an empty remote libSQL database, with matching bot/API
binaries. Start the bot to initialize it, then the API. Core migration
`0023_baseline.sql` creates the v0.2.0 schema. Migrations 0024–0033 follow,
then 0035 takes core schema 33 (v0.2.3) directly to 35. Migrations 0036–0040
bring the database to **core schema 40**.
Guild stores start from `0016_baseline.sql` at schema version 17. Migrations
0017–0025 bring them to **guild schema 26**.

Existing installations at or past those baseline versions resume from their
recorded version. For a recognized earlier database, upgrade
to v0.2.0 first. Keep the family marker and version intact when upgrading.

Keep a backup with the binaries/images that support its family and version. A backup from an unsupported
lineage requires its matching release; it cannot be restored into this baseline as
an upgrade. This is a schema boundary, not an automatic backup or restore implementation.

## Core schema history through v0.2.0

The following changes are part of the baseline for fresh installs. Their original
SQL remains in the test fixtures to verify release upgrades.

### Action storage extension

Migration 0006 adds an initially empty durable action queue and replay-floor metadata
within `jmodguard-core-1`. Bot startup can extend version 5 while retaining configuration
and moderation records; the API waits for the updated bootstrap marker. Deploy matched
bot/API builds. Older binaries that support only version 5 reject version 6 on startup;
rollback requires the matching pre-upgrade database backup, not a version-marker edit.
This does not add a production backup implementation or an old-lineage migration.
This storage foundation is now used by [queued administrative actions](BOT-ACTIONS.md);
runtime activation adds no further schema change.

### Membership observation extension

Migration 0007 adds an empty `guild_enrollments` table for the bot's own membership
observations. It does not infer a join from old settings/jobs or bind queue/nickname work.
The bot initializes it; the matching API waits for completed bootstrap. Older binaries
supporting only version6 reject version7. Preserve matched pre-upgrade backups for rollback.
No data erasure or authorization boundary is activated. See [membership observations](ENROLLMENTS.md).

### Action membership extension

Migration 0008 binds new queue work to observed membership without recreating the table
introduced in 0007. Earlier actions are never adopted: unstarted work becomes cancelled,
running work uncertain, and resolved/uncertain receipts remain. All existing settings and
moderation data stay in place. Runtime activation is documented separately. Deploy matched builds
with bot migration first; version7 binaries reject version8, so use the matched pre-upgrade
backup for rollback. See [membership-bound queue storage](BOT-ACTIONS.md#membership-bound-storage).

### Nickname membership extension

Migration 0009 captures request identity, membership and immutable nickname on new work.
Existing nickname rows become dormant and remain unbound, even if an active membership
already exists. They require a fresh settings save or Re-sync after membership observation;
startup and rejoin never adopt them. Settings/moderation records remain intact. Deploy
matched bot/API builds, bot first. Version8 binaries reject version9; rollback requires
matching pre-upgrade backup and binaries. No live upgrade/restore automation is supplied.

### Guild-store catalog extension

Migration0010 adds empty `guild_store_catalog` and `guild_store_placements` tables with
SQL constraints/triggers for valid shared/dedicated ownership. It does not infer placements
from existing configuration, membership or data and does not move any records. Current
bot/API operation continues against the configured database. Deploy matched builds, bot
first; version10 binaries reject version11. Rollback requires matching pre-upgrade backup
and binaries. See [catalog scope and limits](GUILD-STORES.md).

Migration 0011 adds live `guild_erasure_jobs` and the historical `backup_cleanup_intents`
table. The latter has no application producer or consumer; its schema is retained for
compatibility. These tables are not a departed-guild membership ledger.

Migration 0012 adds `guild_write_fences`. Bot/API operations still enforce these
fences; retain the table and existing rows when upgrading.
Migration 0013 adds per-guild, per-event `log_filters` for ignored user/bot IDs
and source channel IDs. Start the bot before the API so the new table exists.
Migration 0014 adds optional banned-user and moderator display names to retained
ban rows. Existing rows keep their exact IDs and have no fabricated names.
Migration 0015 adds component-update coordination and managed-WebUI asset metadata.
Core migration 0016 persists a per-bot shared member-sync request gate so
rate-limit delays and the minimum request interval survive worker restart
across guilds ([MEMBERS.md](MEMBERS.md)).

## Separate guild-store family

The `GuildDataStore` library initializes/verifies `jmodguard-guild-1`, version 26,
using `migrations/guild/0016_baseline.sql` through `0025_subject_case_dates.sql`.
The v0.2.0 baseline includes the version 16 payload format with optional immutable
ban attempt tags, and the version 17 `guild_member_pending_rejoin_notes` table for
durable member-rejoin log delivery.
Version 18 adds `guild_member_seed.gap_auto_clear`; existing coverage gaps keep 0
and still need an explicit Reconcile.
Version 19 adds `guild_tenant_settings.access_roles` (WebUI role -> access level
mappings); existing rows keep none.
Version 20 adds `guild_server_names` (the bot's latest role and channel names for
WebUI pickers, display only); upgraded stores start empty until the bot's next
Gateway snapshot. Version 21 adds virtual keys and scoped indexes for case list sorting.
Version 22 adds virtual keys and scoped indexes for member directory sorting.
Version 23 corrects the virtual member name sort key for empty names.
Version 24 stores onboarding setup observations and private case visibility in
separate columns, preserving legacy JSON payloads. For stores on schema 23, use
matching bot and API images with the [paired upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery).
The new bot migrates the stores before the matching API starts.
Version 25 adds [deletion requests](DELETION-REQUESTS.md) and the
transaction-scoped grants that let an erasure redact one person's data from
cases, case history, evidence and unresolved audits. Existing rows are not
changed. For stores on schema 24, use the same paired upgrade.
Version 26 indexes live cases by subject, date and case ID for chronological member case lists.
Earlier binaries must not open stores that use a newer guild schema. This separate
database holds identity, placement bindings, receipts, membership/log-channel
settings, selected cases, history, sources, evidence ownership, Bunny transfer
progress, tenant settings, bounded latest-message snapshots and the bounded
[member directory](MEMBERS.md). Initialize verifies and upgrades a matching earlier
store atomically at bot startup. Ordinary opens require version 26. See
[tenant runtime](TENANT-RUNTIME.md) and the [core and guild schema versions](#setup-and-recovery-boundary).
Each opener refuses the other family. No records are moved by startup.
Guild migration 0009 adds bounded latest-message snapshots with fixed 24-hour expiry
and store-level capture health. Guild migration 0010 adds the member directory,
stays, case projection, sync state and immutable initial-seed completion.
Guild migration 0011 tracks coverage-gap generations and last-successful-run
totals, and updates member-state observation constraints.
Guild migration 0012 adds nullable per-phase committed counters and the measured
member-page interval. Existing version10 aggregate progress cannot reconstruct
earlier ban, check, or audit counts, so those historical phase counts remain
unknown after upgrade. Initial completion, run cursors and retries are preserved.
Guild migration 0013 preserves exact, dated bot-executor audit actions while their
local case-source association remains unresolved.
Guild migration 0014 stops case-retention triggers from bumping import page
`directory_revision` when only ban-history metadata changes.
See [store initialization and recovery limits](GUILD-STORES.md#separate-store-schema-and-handle).

Selected case payload removal, replay-key cleanup and live guild erasure are described in
[tenant case storage](TENANT-CASES.md) and [tenant runtime](TENANT-RUNTIME.md).

Guild migration 0009 starts with no retained message payloads. It adds snapshot
expiry/identity constraints and bounded store-health metadata. Deploy matching
bot/API builds; old guild-store binaries reject version9. Rollback requires a
matching pre-upgrade backup and binaries. See [application database budgets](DATABASE-CAPACITY.md).

Core migration 0017 adds ordered guild event/ban page indexes and a state/expiry
index for the bot-action poll. Core migration 0018 deletes surplus active ban
rows for the same guild and user, keeping the row that already has an actor or
a real reason, otherwise the earliest id. Inactive history stays. A unique index
then rejects a second active row. Upgrade the bot and API together through the
existing paired schema protocol. Migration 0020 adds the gateway ban delivery inbox: full received ban/unban/audit facts and stable retry results, scoped to the captured guild membership.
Migration 0015 adds `guild_local_write_fence` so a member-sync status read can see a fence inside the guild transaction, and `guild_writer_epoch` so a leased guild commit must match the holder's generation before it lands. Core fences remain in the other database. A newer holder raises that epoch in the guild store before it acts. The core writer lock is not held across the guild commit.

## Known spam configuration extension

Migration0024 adds the empty scoped known-spam sample/URL collection. The core
schema becomes 24; it does not change the guild schema. Deploy matching bot/API builds using
the existing paired update protocol; older binaries reject schema24. Rollback
requires the pre-upgrade database backup. Existing Badwords and repeated-text
configuration is preserved. See [Known spam](KNOWN-SPAM.md).

## Analytics daily counters

Migration0025 adds the `analytics_member_daily` join/leave totals and time-ordered
warn/ban indexes for the Analytics views. The core schema becomes 25; it does not
change the guild schema. Deploy matching bot/API builds using the existing paired
update protocol; older binaries reject schema25. Rollback requires the pre-upgrade
database backup. Existing moderation records are unchanged. See
[Analytics daily counters](LOGGING-DATA.md#analytics-daily-counters).

## Owner server directory extension

Migration 0026 adds the `guild_join_info` table: display facts (name, icon, member
count) and the adder of each server the bot has been enrolled in, one row per guild and
retained after departure. The core schema becomes 26; it does not change the guild
schema. The adder carries the join time of the membership it was captured for. These
rows are display data only and never authorize access. Deploy matching bot/API builds
using the existing paired update protocol; older binaries reject schema26. Rollback
requires the pre-upgrade database backup. See
[the owner server directory](OVERHAUL.md#implemented-owner-server-directory).

## Bans list ordering

Migration 0027 adds guild-scoped Bans list indexes and copies the latest reason
edits from the existing audit trail into the indexed list data. The core schema
becomes 27. Deploy matching bot and API builds through the paired update protocol.
Rollback requires the pre-upgrade database backup.

## Bot Resources rollups

Migration 0028 adds two empty tables for the owner **Bot Resources** page.
`resource_rollups` holds per-process (bot or API) CPU, memory and activity
rollups: minute rows kept 48 hours and hour rows kept 31 days, keyed by process,
span and start. `resource_status` holds the bot's latest status. Only the bot
writes them, once a minute in one transaction that also prunes expired rows by
primary-key range. Each row is bounded to 16 KiB, so the tables stay near a few
thousand rows. They hold this application's own measurements, never provider
billing data, user IDs or message content. The core schema becomes 28; the guild
schema does not change. Deploy matching bot and API builds through the paired
update protocol. Rollback requires the pre-upgrade database backup.

## Automod cleanup journal

Migration 0029 adds the core journal used to recover interrupted automod delete
notices. It stores message identifiers and delivery state for the captured guild
membership. Deploy matching bot and API builds through the paired update
protocol for core schema 29 and guild schema 24.

## Audit Log date order

Migration 0030 adds a virtual UTC millisecond key and a guild-scoped date index
to the Audit Log. Existing event records are retained. Deploy matching bot and
API images for core schema 30 using the core migration steps in
[Schema upgrades and recovery](BUNNY-UPDATES.md#schema-upgrades-and-recovery).
The guild schema stays at 24. Rollback requires the pre-upgrade database backup.


## Bunny cost snapshots

Migration 0031 adds a core table for scoped Bunny statistics estimates. Each
service and UTC month holds daily cost estimates, a monthly total, and a
completion marker used to resume backfill. Deploy both bot and API through
the [paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery) to
core schema 31. The bot applies the migration. The guild schema stays at 24.


## Delegated server enrollment

Migration 0032 stores server admin grants and reviewed guild enrollment requests.
The migration preserves Discord-based dashboard access for the exact active
memberships known at upgrade. New memberships need approval. Deploy both bot and API
through the [paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery)
to core schema 32. The bot applies the migration. The guild schema stays at 25.

## System admin approvals

Migration 0033 adds the table of owner-issued system admin grants. The bot applies
the migration during the [paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery)
to core schema 33. The guild schema stays at 25.


## Server enrollment requests

Migration 0035 stores pending server admin applications and denied server
requests. A newly approved admin application becomes the grant for the existing
server request. Existing server admin grants and pending or approved guild
requests retain their identities. Databases from main builds at schema 34 keep
their existing applications, denials, and rate windows when they upgrade to 35.
Databases already at schema 35 skip the migration.


## System log destinations

Migration 0035 moves old per-server system log channel IDs into the system
admin console as destinations awaiting approval. A system admin must approve a
channel in a server where the bot is enrolled before system logs can reach it.
The bot must have View Channel, Send Messages, and Embed Links in the approved
text or announcement channel. A persisted guild move fence pauses system log
delivery and approval changes. The approval ends with the current bot
enrollment. Outstanding legacy system
log requests are closed during the upgrade. Migration removes any global
system rows from the active channel table. Historical global rows stay in
`legacy_global_log_channels` with delivery disabled. Compatibility rows in
guild stores never backed system log delivery and grant no approval.
System audit records and log templates keep their existing storage. Existing
guild ignore filters no longer apply to system logs.

The bot applies this migration during the
[paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery) to core schema
35. The guild schema stays at 25.

## Owner database backup audit log

Migration 0036 adds `backup_audit_log` in core to record owner-visible audit
entries for **Administration → Database backups** exports, downloads, dry-run
restore previews, restore starts, completions, failures, and cancellations.
Audit rows record actor ID, timestamp, schema versions, archive SHA-256
checksum, outcome, and bounded sanitized detail; archive contents, passwords,
credentials, and moderation/member payloads are never stored in audit rows.
The bot applies this migration during the
[paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery) to core schema
36. The guild schema stays at 25. Rollback across this schema hop still requires
matching older binaries and a pre-upgrade backup.

## Ban list moderator names

Migration 0037 rebuilds the core ban moderator index to include moderator names.
The Bans dashboard can then find each moderator and their greatest stored name
directly in the index. The bot applies the migration during the
[paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery) to schema 37.
The guild schema stays at 25. Rollback requires matching older binaries and a
pre-upgrade backup.

## Ban history date ranges

Migration 0038 indexes each subject's bans by date and row ID, so the dashboard
can seek directly into a date range and paginate ties in row-ID order. The bot
applies this index during the [paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery)
to schema 38. The guild schema stays at 25. Rollback requires matching older
binaries and a pre-upgrade backup.

## Settings during guild moves

Migration 0039 adds core triggers for settings inserts, updates and deletes
and for nickname job creation and replacement. They honor existing move fences
without rewriting rows. A worker can still acknowledge or record the outcome
of a nickname edit already in flight.

The `fenced_inherited_settings` view identifies global fields inherited by at
least one frozen guild. Global writes cannot change those fields. A field
overridden by every frozen guild remains editable. If a frozen guild also
inherits the configured prefix or retention period through the global layer,
startup keeps that field's stored default until a bootstrap after the fence
clears.

Startup seeds a missing global row with an empty override. If a stored
settings row has a malformed field, all its fields inherit from the parent.
Startup skips frozen guild rows and defers global repair only when the repair
would change an inherited value for a frozen guild. It retries on the first
bootstrap where the affected field is clear. While a move prevents removal
of a legacy global nickname, patches and copies preserve a matching guild
nickname. Outside that case, fields matching the parent normalize to inheritance.

Use the [paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery)
to core schema 39. The guild schema stays at 26. While a move is fenced,
follow the [writer restrictions](GUILD-STORES.md#settings-writers-during-an-upgrade)
and recover forward. Outside a move, rollback requires matching older binaries
and a pre-upgrade backup.

## Names on the access lists

Migration 0040 adds `account_names`, an empty table for the Discord username
and display name of people on the **System admins**, **Server admins** and
**Server approvals** pages. The `access_accounts` view defines who that is: a
row in `system_admins` or `server_admins`, or one in `server_admin_requests`
that has not been denied. The API reads the view first and asks the bot to save
a name only for a person in it. The bot checks again in the write transaction.

Triggers on those three tables delete the name in the transaction that removes
the person's last row or denies their request. An approval keeps the name
because it inserts the grant before it deletes the request. Names are display
data and never authorize access.

Use the [paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery)
to core schema 40. The guild schema stays at 26. Rollback requires matching
older binaries and a pre-upgrade backup.
