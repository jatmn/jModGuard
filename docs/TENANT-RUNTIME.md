# Tenant runtime: stores, cases and live erasure

Bot and API processes now open a bounded `TenantRuntime` against the core directory
database. A local dual-process install creates one shared guild store beside the core
file (`jmodguard.db.guild.db`) and, on Unix, a private local evidence directory
(`jmodguard.db.evidence`). Remote core databases require an explicit shared
`[[guild_stores.stores]]` entry or the atomic `JMODGUARD_GUILD_STORE_URL` /
`JMODGUARD_GUILD_STORE_TOKEN` environment pair. Catalog rows store only opaque IDs and shared/dedicated
policy; URLs and tokens stay in process configuration.

This routing does not move a populated guild between stores.

## Routing and handles

`TenantRuntime` registers configured stores and caches a small number of handles
(default 8). At startup, the bot creates empty stores and upgrades matching older
stores. During service, a cache miss reopens the expected identity at the current
schema. An empty configured
store `id` rediscovers the stamped store identity, then the matching catalog row; a new
id is minted only when both are absent. There is no
per-guild task or connection pool. A dedicated store is used only for its owner guild;
every other guild uses the shared store. Initial placement is assigned once and cannot
be changed by this runtime. When `guild_store_placements` already exists, activation
admits that catalog row even if a dedicated store remains configured for the guild;
config is only the hint used to mint the first placement. Activation checks the captured active core enrollment and
absence of an erasure job in the same primary transaction that admits placement.
A departure before admission prevents activation; a departure after admission sees
that placement and queues cleanup. The runtime guild lock orders subsequent store
binding against its erasure worker. Delayed activation cannot recreate an erased
membership or enqueue erasure of a replacement membership.

Membership checks run on real reads and writes. A closed or stale enrollment cannot
record, list, serve or delete another membership's cases. Offline stores fail closed
without mutating directory rows.
The bounded [member directory](MEMBERS.md) uses the same captured tenant scope
for observations, history, status, and WebUI reads; its initial completion is
bound to the bot identity and enrollment rather than a software version.

## Cases, history and evidence

Selected Discord moderation outcomes (ban, kick, warning, timeout, unban, timeout
removal) are recorded in the guild store with attempted/succeeded/failed/uncertain
outcomes. Core warn/ban mirror rows are still written only after a successful action so
existing surfaces keep working. Dry-run, log-only and image-spam test reports do not
create cases. Bot command, automod and queued WebUI action paths own these application
cases. Gateway ban/unban observations continue to maintain core audit mirrors, but do
not create a second tenant case for bot-owned actions: those paths register a bounded,
one-shot in-process suppression before dispatch. Unmarked manual/external gateway
actions still create a case. Bot-owned Ban/Unban/Kick then bind a Discord audit entry
when `GUILD_AUDIT_LOG_ENTRY_CREATE` reports this bot as executor and an in-process
pending application identity matches the same action, guild and subject. That is the
dispatch's own source identity, not a subject/time search. `TenantRuntime::link_selected_source`
performs the durable association using the recorded application anchor.
A matched pair deferred by skippable live scope or a transient store error stays
quarantined for the same 30s/4096 bound; a later same-subject dispatch cannot reuse
those halves. Missing `VIEW_AUDIT_LOG`,
expired pending links and unmarked gateway cases stay application-sourced. Timeout is
not associated (member-update audits are too generic). Ordinary
messages are not archived in SQL. Selected operations capture their enrollment before
asynchronous effects and carry it through result recording; completion never adopts a
replacement enrollment.

The dashboard Cases tab pages through the current membership's records in opaque ID
order and filters them by action, outcome, subject and moderator. Subjects and moderators
show the names the member directory already stored; unknown users keep their IDs.
Opening a case shows its case file in a dialog: it reads the case, all admitted history
(up to 64 entries), the evidence index and, for settings-level access, channel names
together (read-only access keeps channel IDs), then shows a readable
timeline, the selected inline text as message cards, previews of image evidence and
authorized private evidence downloads. Case removal clears retained private facts in the guild-store
journal immediately. It does not reverse a Discord action. The delete HTTP response reports
`removed` for that journal step; `cleanup_pending` is true when object-backend cleanup
could not finish in the same request. The administrator-only
Removed records view pages through retained removal identities (`cases?removed=true`)
and allows explicit cleanup retry, including after a reload. It never restores private
payloads. Repeating DELETE retries owned-evidence cleanup. There is no automatic active-guild retry worker. Server owners and
Administrators may delete. Delegated case-removal role IDs can be stored, but they are
not applied yet. The WebUI now reads member roles for [access roles](WEBUI.md#access-by-discord-role);
case removal does not use them.

Local Unix evidence serving reads verified private objects after the journal confirms
they are available. Bunny serving is opt-in and proxies a GET after the same journal
check. Zone credentials never appear in API responses. If existing owned objects need
cleanup while the backend is disabled, they remain pending: `none` is not proof of
physical absence. Restore the owning backend and retry; do not change resource identity.

## Live erasure

Guild Delete with usable membership context retires the core observation and admits its
`guild_erasure_jobs` row in the same core transaction when a placement exists. A failed
queue write leaves retirement uncommitted so the confirmed departure can be retried. A bounded bot worker closes store membership, cancels in-flight
evidence, removes owned objects, purges cases, deletes owned message snapshots
in transactions of at most 100 rows, and deletes remaining store identity only
after those snapshots are gone, wipes directory-owned configuration and core
moderation rows, and clears placement. Enrollment timestamp fencing stays so an older
join cannot be resurrected. There is no permanent departed-guild ledger. The durable job can resume its
core cleanup suffix after the store binding has already been erased: the exact store
identity and absence of the guild binding are checked without weakening normal data-scope
validation. If activation stopped after placement binding but before membership insertion,
the same exact-placement recovery can remove that empty binding. Configuration deletions advance the existing observation metadata atomically;
moderation-only cleanup does not bump configuration versions.

The worker advances a bounded guild-ID cursor before each erasure attempt and wraps
at the end of the queue. A failed guild stays queued, while later ticks can erase
other guilds with healthy storage. The cursor is process-local and restarts from the
beginning; durable jobs, rather than cursor state, preserve cleanup obligations.
An idle tick makes one advisory read. If that read sees an empty queue or only
jobs held by guild write fences, the tick ends without opening a primary
snapshot. Fenced jobs stay queued until the fence clears while erasure can
proceed for other guilds. The worker selects jobs on the primary and checks
the fence again before erasure. Replica lag can delay an eligible job to a
later tick.

A rejoin after erasure completes binds a new enrollment on a fresh placement. Late
events using the old enrollment cannot recreate erased facts. If a newer enrollment
is active when directory cleanup checks for departure, the job settles as superseded
after erasing the old store scope. The new enrollment keeps its directory data and
can bind on the existing placement. A placement already absent at cleanup also
settles the job as superseded. A changed placement or an unconfirmed deletion
defers the job through the write-fence path.

Per-user [deletion requests](DELETION-REQUESTS.md) use a separate bounded bot
task. It runs only for guilds with a core `user_erasure:<guild>` marker, holds
the same per-guild lock, and redacts one account inside the active membership
without closing it.

## Fresh installation

Public installation is documented in [INSTALL.md](INSTALL.md). Owner-selected
image updates use the existing WebUI/API; see [BUNNY-UPDATES.md](BUNNY-UPDATES.md).
Live provider checks remain deferred.
Image and text spam enforcement is implemented separately; see
[IMAGE-SPAM.md](IMAGE-SPAM.md). Exact-image spam retains hash-only evidence; the API continues serving authorized
journal-available objects. See [guild stores](GUILD-STORES.md), [cases](TENANT-CASES.md),
[evidence](CASE-EVIDENCE.md) and [enrollments](ENROLLMENTS.md).

## Continuation and retry boundaries

Core moderation mirror and event writers carry the operation's captured enrollment
through asynchronous effects and check it with each primary write. A delayed old
completion cannot restore deleted core payload or change a replacement enrollment's
mirror. Existing queued-action completion keeps its own transactional membership fence.
Discord calls already dispatched cannot be recalled by these database checks.

A newer positive join also admits cleanup of the displaced enrollment before replacing
its core identity. Subsequent departure preserves that oldest outstanding store owner.
A confirmed departure without placement settles directory-only cleanup
atomically with retirement, including configuration observation metadata; it
does not create a store or infer a provider object's absence.

Gateway suppression retains individual local dispatch tokens. A definitive failure
releases only its own token; an echo consumes one outstanding token. The same bounded
30-second in-process lifetime applies; this is not durable audit correlation.

History note POSTs require a 32-hex `entry_id` retained for one note intent. The server
supplies the authenticated actor and first committed timestamp; retries with the same
actor/text return the existing entry. Changing the intent payload conflicts. A separate
identical note uses a new ID. The dashboard retains the intent while retrying an ambiguous
response and prevents simultaneous submission of the same form. Reloading or opening a
new form starts a new intent; clients must retain IDs when retrying across reloads.

Case-removal settings and tenant log mappings share the membership configuration
revision. Settings reads return that authoritative revision, including after log edits.

## Runtime recovery and producer coverage

Custom-command Timeout, Kick and Ban plan steps record the same selected application
outcomes as built-in moderation commands, including the actor and failed/uncertain
Discord result. Ban steps own their Gateway echo. Plans retain sequential execution,
continue after a step error, and keep the existing core summary; routine plan steps
still create no case. A queued unban that reports `already_unbanned` releases its echo
token because Discord made no mutation.

Cleanup pages include cancelled captures as well as settled deletion jobs. The existing
backend decides whether all writes have settled: local cleanup holds the resource lock;
an unresolved Bunny PUT remains blocked. A disabled backend reports pending cleanup.
Missing or empty guild databases with retained placements or erasure jobs are refused,
not recreated under the old identity. Restore the original store and retry; absence of
a newly created binding cannot prove that separately stored objects were removed.

Downloads recheck resource authority as well as journal availability and content hashes.
Local reads hold the stable resource lock and verify its marker; Bunny reads require the
original persisted binding and accepted transfer plus the configured resource marker.
Matching bytes do not authorize switching to an unmarked or backup resource.
