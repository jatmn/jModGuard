# Upgrade guide

How to move an existing jModGuard install to a newer version (git tag or release).

For a **first** install, use [INSTALL.md](INSTALL.md) (Bunny, local, or AWS).
[SETUP.md](SETUP.md) is the local Discord walkthrough. For a Bunny
deploy, see [DEPLOY-BUNNY.md](DEPLOY-BUNNY.md). If you maintain your own
registry/CDN/secrets pipeline, follow this guide for product steps, then apply
your operator runbook for promote and rollout.

## 0. Check database compatibility

The oldest supported upgrade source is v0.2.0. Its core and guild databases
use the `jmodguard-core-1` and `jmodguard-guild-1` families at schema
versions 23 and 17. For an earlier database in either family, run v0.2.0 first.
Keep databases from other lineages paired with their original binaries and
backups. Use [SETUP.md](SETUP.md) to install into a fresh database.

Both bot and API must match the selected release. The bot initializes the database;
the API waits for completed bootstrap. See [DATABASE-BASELINE.md](DATABASE-BASELINE.md).

Finish any export or restore before changing either binary. Stop the API first,
then the bot. Start the matching bot and let it finish any journal recovery
before starting the API. Mixed versions cannot exchange export pause tokens.
The core database keeps the legacy `restore_fence=1` write barrier and records
the bot instance and job in `restore_fence_owner`. During restore bootstrap
only the owner record remains. Older releases ignore that record, so finish
recovery on the newer release before downgrading.

Tenant-runtime releases also require a separate shared guild database for a remote
core. Before rollout, configure both services with the shared-store URL/token pair
and an explicit evidence backend from [the Bunny runbook](DEPLOY-BUNNY.md#1-create-the-core-and-guild-databases).
Local installs use `{core-path}.guild.db` and, on Unix, `{core-path}.evidence` by default.
Keep these stores and evidence resources with their core catalog during recovery;
a missing owned guild database fails closed. Rollback across a schema change
requires the matching binaries and pre-upgrade core and guild backups.
The completed initial member import marker is preserved by compatible upgrades;
upgrading does not trigger another full roster or current-ban scan. See [MEMBERS.md](MEMBERS.md).

## 1. Pick a version

Prefer a **git tag** or release (`vX.Y.Z`) over an arbitrary `main` commit.
Nightly identities (`nightly-YYYYMMDD-<sha12>`) are separate from that stable
baseline. Owner Administration lists image candidates. See
[releases](RELEASES.md).
Read the release notes for:

- New or renamed `config.toml` / env keys
- Database migrations
- Breaking WebUI or Discord permission changes

## 2. Backup

Both `jmodguard-bot` and `jmodguard-api` can hold the shared DB open.

**In-app backup (local SQLite and Bunny Database):**

Use **Administration → Database backups** (`/administration/index.html`) as the
configured bot owner to create and download a complete logical backup archive
(core, every configured guild store, and private evidence by default) before
upgrading. Keep the previous binaries or container image tags with that archive
so rollback across a schema change remains possible.

**Cold copy (local SQLite alternative):**

1. Stop **both** processes.
2. Copy `jmodguard.db` plus `jmodguard.db-wal` / `jmodguard.db-shm` if present.
3. Copy every configured local guild database and its WAL/SHM files, plus the private evidence roots, while both processes remain stopped.
4. Keep the previous binaries or container image tags until you verify the upgrade.

**Hot copy (local SQLite):** use SQLite online backup or
`sqlite3 jmodguard.db "VACUUM INTO 'jmodguard-backup.db'"` — do not file-copy
the `.db` while either process is writing. See [CONFIGURATION.md](CONFIGURATION.md).

For Bunny Database, local file copies do not apply and `bsql .dump` alone is
insufficient for the jModGuard schema. Use **Administration → Database backups**
(in-place maintenance restore writes into the same database with an automatic
pre-restore backup and rollback on failure; swapping to a fresh Bunny database
is a manual operator step) and verify a complete restore drill before production.

## 3. Build or pull the new artifacts

From the tagged source:

```bash
git fetch --tags
git checkout vX.Y.Z   # or your chosen tag

cargo build --release --locked -p jmodguard-bot
bun install --cwd tools/webui --frozen-lockfile --ignore-scripts
bun run --cwd tools/webui build
cargo build --release --locked -p jmodguard-api
```

Or rebuild/push container images from `Dockerfile.bot` / `Dockerfile.api` at
that tag. On Bunny, upload built `dist/frontend/` from the **same** tag when the page
needs the new API; CSS/layout-only files can publish independently. Purge
the Pull Zone after the upload.

## 4. Config diff

Compare your `config.toml` to `config.example.toml` at the new tag. Add any
new keys (for example `bot.config_poll_secs` or `db.url` / `db.token`).
Env overrides (`JMODGUARD_*`) still win over the file.

## 5. Rollout order

Before starting or resuming a guild move, apply the
[settings writer restrictions](GUILD-STORES.md#settings-writers-during-an-upgrade)
on every host. Keep older writers stopped and block their restart, failover and
restore until the move finishes and both core and guild fences have cleared.

With the launcher-aware coordinated-update baseline installed, supported in-container upgrades
use **Administration → Updates → Update bot and API together / recovery**.
Paired upgrades need revision-38 launchers on both containers, a revision-38
or newer API image (its baked API serves maintenance recovery), and the bot
launcher link (`JMODGUARD_LAUNCHER_CONTROL_BIND` on the bot,
`JMODGUARD_LAUNCHER_CONTROL_TARGET` on the API). Schema changes ship in new images.
That flow enforces the stop/migrate/start ordering below and persists restart
recovery. See [Bunny updates](BUNNY-UPDATES.md#schema-upgrades-and-recovery).
Normal Update installs a required launcher before its application; the update page
shows whether that step is necessary. Optional launcher-only updates live under
Advanced launcher controls. See `BUNNY-UPDATES.md` for release capability labels.

The manual sequence remains for the one-time baseline and changes to the base OS,
configuration, credentials, or incompatible control protocol.


1. Stop the old API, then the old bot (or stop both).
2. Install the new binaries/images (and SPA assets if separate).
3. **Start the bot first** — it runs migrations (`migrate=true`).
   It resumes supported schema steps, seeds defaults and heals configuration overrides
   when needed. It does not adopt old/unmarked databases. The API waits for the durable
   bootstrap marker and terminal defaults written by the bot.
4. Confirm bot logs show `database ready (migrate=true)` and gateway/shards.
5. **Start the API** — it opens with `migrate=false` and waits for the bot to
   finish the schema/default-data bootstrap.
6. Confirm API logs show `API listening` and OAuth login still works.
7. Sanity check: change a setting in the WebUI; within `config_poll_secs` the
   bot should pick it up (prefix, rules, etc.).

Do **not** run a new API against a DB that has not been migrated by a new bot
(or an equivalent migrate step).

### Adopt basic report templates

The readable-log upgrade updates exact previous default templates once at bot
startup, including copies in guild scopes. Custom templates stay intact.
See [template upgrade behavior](TEMPLATES.md#existing-saved-templates).
The built-in `stats` command uses the shipped `status` alias. Saved overrides
for this built-in are ignored. The configured instance owner and granted
system admins can use both names and `/stats` in approved, active servers.
Publish matching frontend/API artifacts and reload older settings pages.

## 6. Verify

- Discord: prefix or slash command responds.
- WebUI: login, load a guild, save a harmless setting.
- Logs: no repeated `config_version poll failed` or schema-behind errors.
- Optional: `./scripts/smoke-dual-process.sh` on a non-production checkout.

## 7. Rollback

**Do not follow the rollback steps below while a guild move is fenced.** Keep
the [deployment restrictions](GUILD-STORES.md#settings-writers-during-an-upgrade)
in place and recover forward with the approved pair or a compatible newer pair.
Restoring a pre-upgrade backup can discard the fence or the triggers that enforce it.

If the upgrade fails and no move is fenced, follow these steps.

1. Stop both new processes.
2. Restore the local DB files or remote database backup taken in step 2.
3. Run the **previous** binaries/images (same version that matched that DB).
4. Start bot, then API.

Do not assume new migrations are reversible. Rollback = old code + matching
database backup unless a release note says otherwise.

## Bunny / dual-container notes

Both containers ship together in one app update. The bot container migrates,
and the API container keeps `/health` at 200 and `/ready` at 503 until the
schema matches. Both must keep using the same Bunny Database. Install the
matching WebUI from **Administration → Updates**, which publishes to Storage and
purges the Pull Zone ([BUNNY-UPDATES.md](BUNNY-UPDATES.md)), when the page needs
the new API. CSS-only UI updates do not
require new images. Topology: [DEPLOY-BUNNY.md](DEPLOY-BUNNY.md). Origin-pull
the API with **Override Origin URL** (`OriginUrl`), not OriginMagicContainers.

Select production from a reviewed release: full source SHA, exact bot/API
digests and matching recovery evidence. Source publication creates artifacts;
it does not authorize deployment.

Retain current and rollback images before publishing a candidate. Source image
workflows retain older versions; manual registry cleanup must protect those
inventories. Verify approved digests remain pullable. Rebuilding an old source
SHA can produce a different digest; approve that replacement explicitly rather
than silently substituting it. Tags, including SHA tags, can be retagged.

Before incident rollback or manual repair, wait for any active owner-selected
image update or Storage publication you started to finish; overlapping
changes can leave mixed frontend and API state.

Do not mix a new website with an old API when the page needs new endpoints.
For remote data recovery, restore into a separate database, verify it, and switch
configuration under the incident plan. Do not overwrite production to test a
restore. Start the matching bot then API and restore matching frontend assets
with a successful CDN purge. Rolling back images or frontend files does not
reverse migrations.

## Related

- [ARCHITECTURE.md](ARCHITECTURE.md) — dual-process and `config_version`
- [CONFIGURATION.md](CONFIGURATION.md) — config keys
