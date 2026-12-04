# Releases and image updates

Bot, API and WebUI are independent GHCR packages. Owner Administration discovers
image tags and exact digests through the existing API. Selecting and applying an
update is an owner action; see [BUNNY-UPDATES.md](BUNNY-UPDATES.md).

## Channels

| Channel | Identity | Produced by |
|---|---|---|
| Main | Full source SHA and `latest` | Changed component inputs on trusted main pushes |
| Stable | `vMAJOR.MINOR.PATCH` | Release Please version followed by a tag/manual image build |
| Nightly | `nightly-YYYYMMDD-<sha12>` | GitHub Actions schedule on main |

Nightly identifiers never enter Release Please's stable version/changelog baseline.
Nightly publication must not move `latest` or a stable tag. Manual commit-SHA builds
publish all eligible components; sources predating the WebUI package skip that image.

## Release migrations

Before tagging a release, fold the migrations added since the previous release
into one migration per changed database family. Keep the previous release's
schema as the upgrade starting point and keep its recorded version valid.
Compare a fresh install with an upgrade from the previous release, including the
schema and retained rows, before tagging. Check that the images advertise the
completed schema versions and the supported migration origins.

The oldest supported release for database upgrades is v0.2.0 (core schema 23
and guild-store schema 17). For an earlier database in the same schema family,
run v0.2.0 first. See [Database baseline](DATABASE-BASELINE.md).

## Publication

GitHub Actions runs the pinned Release Please action on trusted main pushes,
beside the checks. It opens/updates release PRs; the owner merges them. The resulting release tag
is published in the same workflow using the release's reported source SHA,
which need not equal the workflow's triggering commit. Images are built while the
checks run, but none is signed or promoted until they pass. If the source differs, all existing
CI check groups must pass at that pinned source before any component publishes.
A release can be created even when its commit's checks then fail; publish it only
by rerunning the failed jobs in that run once they pass. A manual
`source=refs/tags/<tag>` dispatch validates current `main`, not that source, so
it is not a recovery path for a release whose checks failed.
The retained plan preserves that tag and source on retries, with the same validation
rule. Release Please runs only on the first attempt; retries never create another
release. Owner-pushed `v*` tags also publish after checks. Creating a GitHub Release manually does not start a separate build;
select its tag as `source` in an owner-dispatched **Publish** run on `main`.

If a release was created before the action, preparation, or plan-artifact upload
failed, a retry without that plan is refused. First confirm that a successful
CI run validated the tag's exact commit; a manual run validates current `main`, not
the tag. Then recover with a fresh owner-dispatched
**Publish** run on `main` using `source=refs/tags/<created-tag>`. An empty source only
runs checks, and an ordinary main run cannot recreate that release's output.

All components in a publication use one resolved source SHA. Each image is verified
before its digest is promoted to the channel tag. Images and channels remain independent;
operators should verify component compatibility and release notes before an update.

See [CI and publishing](CI.md) for source selection, registry credentials,
retry behavior and offline publication tests. Local contract tests do not push images
or prove live registry or provider rollout durability.
