# Guild-store identity and placement

The data layer stores nonsecret directory metadata for shared and dedicated guild
stores. Bot and API processes now route live tenant data through `TenantRuntime`; see
[tenant runtime](TENANT-RUNTIME.md). Catalog rows still never store URLs or tokens.
There is no supported operator workflow for moving populated guilds between stores.

## Stored identities

Migration0010 creates two empty tables in the existing `jmodguard-core-1` database:

- `guild_store_catalog`: opaque 32-character lowercase hexadecimal store ID and an optional
  dedicated guild ID. No dedicated owner means a shared store. Ownership is immutable.
- `guild_store_placements`: positive guild ID, registered store ID and opaque placement
  revision. Multiple guilds may select a shared store; only its owner may select a dedicated
  store. An index supports store reference checks without scanning every placement.

Store IDs are installation identifiers, not provider IDs, database URLs, credential handles
or proof that a physical store exists. Keep connection details and credentials in protected
installation configuration. Registration alone cannot establish physical isolation.
The separate store handle below checks the database against that registration.
Membership/enrollment IDs remain a separate lifecycle concept.

## Library operations

`jmodguard::db::guild_stores` exposes typed IDs, registrations and placements:

| Operation | Contract |
|---|---|
| `register_store` | Register an explicit ID and shared/dedicated policy. Same ID/policy retry returns the existing record. A changed policy conflicts. |
| `store_registration` | Primary lookup of a single ID; missing IDs return `None`. |
| `assign_initial_placement` | Assign an unplaced guild to a registered, permitted store. Same guild/store retry returns the original revision. Any different placement conflicts. |
| `guild_placement` | Primary lookup of one guild and validation of its referenced store/ownership. Missing placement returns `None`; invalid references fail. |

Generate a `StoreId` once and retain it across registration retries. Store/placement fields
are private with read accessors; no deserializer can bypass ID construction checks. Invalid
guild IDs are rejected, and ID validation errors never echo a supplied URL or secret.

All decisions share one primary transaction. Actual writes use existing mutation receipts
and lost-commit reconciliation; reads, matching retries and rejected changes create no
receipt. None changes configuration/slash versions. SQL checks and triggers independently
reject unknown/dedicated-owner-mismatched placements, invalid revisions, changed catalog
ownership and deletion of a referenced store. This does not depend on a connection-local
foreign-key PRAGMA, including over remote libSQL streams.

These operations are trusted internal storage APIs, not user authorization. Future callers
must authenticate and authorize installation-level operations; a guild user cannot select
an arbitrary database. No catalog write is exposed through today's API.

## Separate store schema and handle

`jmodguard::db::guild_data` adds `GuildStoreOptions` and `GuildDataStore`. Trusted
installation code supplies connection settings and the expected `StoreRegistration`.
Options intentionally have no Debug/Serialize implementation. Missing remote URL/token
pairs fail instead of falling back to a local file. Synchronous open/initialization belongs
on a startup or blocking worker, like core database opening.

The separate `jmodguard-guild-1` family starts at the v0.2.0 baseline (schema
version 17) and applies migrations 0017–0025 to reach version 26. The baseline
includes the earlier schema changes described below. Version1 introduced an immutable singleton identity (family, store ID,
shared/dedicated owner), immutable initial
guild/revision bindings and mutation receipts. Version2 adds captured membership and
log-channel settings; see [transactional tenant operations](TENANT-LOG-CHANNELS.md).
Version3 adds [selected cases and bounded text evidence](TENANT-CASES.md).
Version4 adds [owned append-only case history](CASE-HISTORY.md).
Version5 adds [explicit source associations](CASE-SOURCES.md).
Version6 adds an [evidence ownership journal](CASE-EVIDENCE.md).
Version7 adds durable [Bunny transfer attempts](BUNNY-EVIDENCE.md) for the opt-in HTTP adapter.
Version8 allows closed-scope erasure after owned data is gone and stores delegated
case-removal role IDs. Version9 adds bounded, latest-observed message snapshots with
fixed 24-hour expiry and store-level capture health. Departure erasure deletes
those rows in transactions of at most 100 and removes membership only after
they are gone. Version10 adds the bounded member directory, stays, case projection,
sync state and immutable initial-seed completion, plus member-state observations,
durable targeted checks and bounded audit recovery ([MEMBERS.md](MEMBERS.md)).
Version11 tracks coverage-gap generations and last-successful-run totals, and
updates member-state observation constraints. Version12 adds nullable committed
counts by import phase and a measured member-page interval; old aggregate counts
do not invent historical phase counts.
Version13 preserves exact, dated bot-executor audit actions while their local case
source association remains unresolved; a later exact source link consumes the staged
action without creating a duplicate case. Version14 lets case-retention updates
preserve in-flight member import pages. Version 15 is the local write fence checked before guild-store mutations, plus one `guild_writer_epoch` row. A leased guild commit reads that row in the same transaction and rolls back unless it equals the holder's generation. There are no core
configuration/default/enrollment tables or general event archives. Version16 adds an
optional immutable ban-attempt tag to case JSON, without table changes or rewriting
legacy cases. Version17 adds `guild_member_pending_rejoin_notes` for durable
member-rejoin log receipts keyed to the current stay. Version18 adds
`guild_member_seed.gap_auto_clear` so a short-restart coverage gap can clear
when audit recovery completes ([MEMBERS.md](MEMBERS.md)). Version19 adds
`guild_tenant_settings.access_roles` for [WebUI access roles](WEBUI.md#access-by-discord-role). Version20 adds
`guild_server_names`: one bounded row per membership with the bot's latest role and
channel names for the rule editor pickers. Names are display data only. Version 21
adds virtual sort keys and scoped indexes for the [Cases list](TENANT-CASES.md).
Version 22 adds virtual sort keys and scoped indexes for the [Members list](MEMBERS.md#search-and-history).
Version 23 replaces the virtual Member name key and rebuilds its four indexes to skip empty names.
Version 24 adds separate columns for onboarding setup observations and private
case visibility. Existing case and server-name JSON keeps its original shape,
and the dashboard shows setup checks as unavailable until the bot records an
observation. For stores on schema 23, use matching bot and API images with the
[paired upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery). Apply starts the
bot to migrate the stores before it starts the API.
Version 25 adds `guild_deletion_requests` and `guild_erasure_grants` for
[deletion requests](DELETION-REQUESTS.md), and lets a granted transaction redact
one person's data from otherwise immutable cases, history, evidence and
unresolved audits. Use the same paired upgrade for stores on schema 24.
Version 26 adds a chronological case index for each subject within a membership.
Guild-store migrations run separately from core bootstrap.

| Operation | Contract |
|---|---|
| `initialize` | At bot startup, initialize an empty database atomically, upgrade a matching store at version 17 or later to schema 26, or verify a current identity. Refuse core, foreign, unmarked, newer or mismatched stores without adopting them. |
| `open` | Verify the current schema 26 identity and ownership. Ordinary runtime opens create no schema or binding. |
| `bind_initial_placement` | Verify identity and install the catalog's initial guild/revision in one primary transaction. Matching retries write nothing; a different revision or dedicated owner conflicts. |
| `verify_placement` | Check identity, ownership and the exact stored guild/revision in one primary snapshot; missing bindings fail. This is not authorization for a later separate data operation. |

The wrapper keeps its raw pool private and reuses the existing SQLite/libSQL transport,
HTTPS connector, timeouts, pool and receipt recovery. Clones share that pool; separately
opened handles allocate their own configurable pool (minimum2). Initialization reconciles
a lost commit response by checking the committed identity/schema on primary; subsequent
binding writes use mutation receipts. Reads and matching retries create no receipts.
Each binding/check compares the expected store with a memo kept on that pooled
connection. A hit reads schema_version, user_version, and the singleton
store_identity row. The catalog is read again after a new connection, a change
to either version, or when verification against the expected registration fails.
The remote stream reset
that runs before each pooled operation does not drop the memo. A hit does not
start a write transaction. This memo is not a routing cache.
SQL guards prevent identity/binding updates, deletes and replacement, and enforce dedicated
ownership without relying on foreign-key or recursive-trigger settings.

The stamp is a logical identity stored in the database, not provider attestation: a restored
or cloned database can retain the same ID and revision. Checks detect a different expected
identity/policy and missing required tables/triggers; they are not a full schema-integrity
validator or protection from an administrator who can replace SQL definitions. No new
third-party dependency, service task, live connection or routing cache is enabled.

## Writer handover

The core active-bot lease admits the writer; each guild store's
`guild_writer_epoch` is the atomic handover boundary for that store. A fresh
core claim advances the generation. Guild operations capture that generation
when checking out a connection and require an equal store epoch in the same
write transaction as their data. Epoch advancement takes the same writer lock
and never lowers the stored generation.

- A replacement cannot commit guild data while its store epoch is missing or
  belongs to an earlier generation. Startup and handle opening attempt to raise
  it; deferred raises are retried. An unavailable store does not prevent other
  stores from handing over, and its replacement writes remain fenced.
- An old transaction that already holds the guild writer lock and passes its
  final core lease probe may finish before the replacement epoch advances,
  even if the core lease changes or expires during capacity sampling or COMMIT.
  The epoch raise waits for that transaction to finish.
- Once the replacement epoch commits, old-generation transactions fail their
  epoch check and roll back. The replacement can then commit using its generation.

The coverage-gap mark checks the captured epoch in its SQL batch under that
same writer lock; it does not need another epoch query at COMMIT. Core lease
probes still reject observed lease loss, but release core resources before the
guild commit so unrelated core writes and lease renewal can proceed.

This is per-store fencing, not instantaneous revocation across all databases
at the core lease's expiration time. It does not undo already-dispatched Discord
actions. A lost remote COMMIT response still requires the existing receipt
reconciliation; a timeout is not proof that the transaction rolled back.

### Settings writers during an upgrade

The production API opens the database read-only and forwards dashboard saves
to the active bot. Core schema 39 enforces the guild move fence in the database
as well as in the bot. Once migration 0039 commits, even connections opened
before the upgrade cannot change a frozen guild's settings or enqueue a new
nickname job. The guard applies in every move phase, including when a previous
writer regains the bot lease. Workers can still settle requests already sent
to Discord.

**Block restarts, restores and rollbacks to older builds on every host until
the move fences clear.** The application has no live move orchestrator. Set
these deployment and recovery controls before publishing a fence or resuming
an interrupted move.

1. Drain and stop older writers before migration. Disable their restart and
   failover jobs, including on standby hosts. Restrict deployment and restore
   permissions to the approved release pair. Block automated rollback and
   pre-upgrade database restores. Restoring schema 38 would remove the guard.
2. Use the [paired core upgrade](BUNNY-UPDATES.md#schema-upgrades-and-recovery).
   Keep existing fence rows intact. Pin the bot and API image digests and check
   the installed and running executables as well as the base images. Confirm
   core schema 39 or later and verify that the approved bot holds the lease.
   If any older writer can still start, leave the move paused.
3. Keep these controls in place through crash recovery. Use the approved pair
   or a compatible newer pair for recovery. Before lifting the restrictions,
   confirm that the move is complete. Check the core primary for a
   `guild_write_fences` row and each affected guild store's primary for a
   `guild_local_write_fence` row. Both checks must show no fence for the
   guild. Never delete a fence to enable rollback.

## Activation and recovery limits

Placement revisions are metadata, not writer leases. A placement lookup cannot stop an
older process from writing. Live operations require captured tenant checks in the same
transaction; `verify_placement` alone is insufficient. There is no store-delete or
placement-rebinding library operation. Persisted `guild_write_fences` still block writes
and erasure so an interrupted operation cannot silently become writable after an upgrade.

The catalog tables remain in the existing application database; identity and tenant
tables belong to separate guild-store databases. The directory/global-policy database split remains future work. No core guild data,
case/evidence records or credentials are copied into these tables; historical guild data
and membership are unchanged. This is not the final tenant schema or removal/purge mechanism.

Start matching bot/API binaries with bot migration first. Version10 and version11 binaries reject version12;
rollback needs the pre-upgrade database and matching binaries. Owner-triggered
logical backup export and maintenance restore are available in **Administration →
Database backups** (walking the evidence journal and preserving guild-store
triggers, indexes, and identity stamps); scheduled backup automation, live
Bunny validation, and distributed consistency certification remain separate. The local
SQLite [member-directory sizing fixtures](MEMBERS.md#storage-sizing) estimate
stored bytes only.
Local tests cover separate schema rejection, identity replacement after open, conflicting
revisions and receipt-free binding retries, as well as fresh/recognized-core startup,
persistence, no automatic placement, shared/dedicated isolation, conflicting/concurrent requests, receipt-free retries and SQL
constraints with foreign keys disabled. Disposable loopback libSQL checks cross-connection
reads, actual lost-commit recovery and dedicated ownership on remote transaction streams.

The core and guild-store remote smoke binaries each need their own empty disposable libSQL
server. CI runs them sequentially against separate containers at the same pinned digest.
The guild-store smoke covers schema initialization and binding after lost commit responses,
reopen visibility and wrong-store rejection. It never reuses or resets the core test database.
