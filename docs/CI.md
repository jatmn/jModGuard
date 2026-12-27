# GitHub Actions CI and image publishing

`.github/workflows/ci.yml` validates PRs and runs on standard ephemeral `ubuntu-26.04` runners.
`.github/workflows/publish.yml` queues trusted events and calls the same validation
workflow before release/publication. CI and publication stay inactive while the repository is private. The owner can
set repository variable `JMODGUARD_ENABLE_PRIVATE_CI=true` for an explicit trial;
it is not needed after publication. Pullfrog and Socket retain their separate triggers.

There are no registered GitHub Actions self-hosted runners. Pullfrog and Socket
remain separate workflows; neither replaces CI or publishes images.

## Affected checks

`scripts/select-checks.sh` computes changes with local Git history, without the
GitHub path-filter file limit. PRs use the event base/head merge base and cover
all changes in the PR, including an earlier code edit followed by a docs commit.
Main pushes use the entire event `before..after` range. Renames select both the
old and new paths; deletions count. Missing commits, unknown paths and CI control
changes select every group. Proven empty diffs run contracts only.
Opening a draft PR already runs CI; marking it ready does not repeat the same
commit's checks. New commits and reopened PRs still run affected checks.

| Touched surface | Checks |
|---|---|
| Documentation or sample configuration | Contracts. `docs/CI.md` also runs `runner-tests` because the audit-expiry self-check reads that file for the enforced date |
| Frontend | Frontend and the default-feature API checks that embed the generated UI (`api-embed-clippy`, `api-test`, `api-build`); the API built without the UI cannot observe these files |
| API or bot | That service, integration, boundaries, formatting, scoped Dylint and supply chain, plus the API, updater and remote database groups for bot changes |
| Shared root source or migrations | Core plus bot/API/updater/integration consumers and remote databases |
| Runtime | Runtime and its core/integration consumers, boundaries, formatting, Dylint and supply chain |
| Updater | Updater plus bot/API consumers and boundaries, formatting, Dylint and supply chain |
| Cargo manifests/lockfile, toolchain or vendor | Relevant Rust gates, with global inputs selecting all Rust gates |
| CI runner scripts or the Rust toolchain pin | The runner regression suites (`runner-tests`), plus all Rust gates for the toolchain |
| Unknown paths or CI orchestration | All checks |

The updater tests also read `scripts/publish-image.sh` and core tests read the bot
and API Dockerfiles. Frontend tests replay the API template preview golden cases
produced by `src/log_embeds.rs` and read `src/types.rs` for command forms and audit
events. Changes to those files select these consumers in addition to their usual
groups.

Selected groups run in up to nineteen jobs (within GitHub's 20-job public
concurrency limit): quick contracts/shell checks/formatting, three frontend
lanes (`frontend-lint` plus two parallel `frontend-state-*` runners covering
shards `1/4,2/4` and `3/4,4/4`), eleven Rust jobs, Dylint, supply chain and
two remote-database jobs. Rust work is balanced by step across two independent
Clippy lanes (`rust-clippy-services` for API/bot/integration and
`rust-clippy-core` for core/runtime/updater/boundaries, keeping every package's
`cargo clippy` pass feature-independent), default-feature API tests
(`rust-api`), `--no-default-features` API tests and binary build
(`rust-api-no-default`), two hash-partitioned bot test shards (`rust-bot-1`
and `rust-bot-2`), integration tests plus dual-process smoke or standalone
service builds (`rust-integration`), runtime/updater tests (`rust-updater`),
two hash-partitioned core unit-test shards (`rust-core-1` and `rust-core-2`),
and core integration tests plus doctests (`rust-core-tests`). Remote database
fixtures split into `remote-database-integration` (`remote_database_smoke` and
`guild_store_smoke`) and `remote-database-bunny` (`bunny_evidence`, skipping
`tools/webui`), both backed by `sccache`. Each selected group still runs its
existing independent package commands and feature variants. When `integration`
is selected, its `dual_process_smoke` build covers both default-feature service
binaries so standalone `api-build` and `bot-build` are not repeated; when
`integration` is omitted, those standalone build groups still run. Explicit
workspace lockfile verification (`cargo update --workspace --locked`) runs once
in `supply-chain` (always selected for Rust/publication plans) and once in full
local preflight, while every Cargo invocation retains `--locked`.
`rust-clippy-*` lanes run only static checks and skip installing `cargo-nextest`;
non-Node Rust, supply-chain, and `remote-database-bunny` lanes skip
`actions/setup-node` and Bun setup; lanes that do not inspect Git history use
shallow `fetch-depth: 1` checkouts. Each job has its own Cargo target
directory. The Rust and remote-database jobs restore their shared dependency
cache (at most one designated lane per shared cache key saves on `main` pushes
and scheduled runs to avoid cache-save races) and use pinned
sccache 0.19.0 to share compiler outputs through GitHub's cache.
Source, feature, compiler and embedded-file changes invalidate compiler entries;
cache hits never skip tests. Linking and check-only compiler calls still run,
and simultaneous cold misses can compile the same input before either saves it.
A Rust toolchain is not installed for documentation-only contracts. Rust jobs
delete the runner's unused Android SDKs only when less than 12 GiB is free. The
delete takes one to two minutes and then finishes before any Rust work, failing
setup if it fails; the heaviest job writes about 7 GiB. Each job logs its free
space and which path it took. PR runs cancel
superseded runs; trusted publication runs queue without replacement or cancellation
(up to GitHub’s limit of 100 waiting runs). Bun and
Rust caches reduce repeated downloads/compilation. PRs do not save the shared
Rust target cache; GitHub isolates fork/PR caches from default-branch writes.
Compiler-cache writes from PRs stay in that PR's merge-ref scope, which main and
other PRs cannot restore. Main pushes and the daily scheduled run populate the
shared dependency and compiler baselines (the schedule keeps them fresh when main
pushes reuse PR validation); manual/tag validations use them read-only. Compiler-cache statistics
are included in each Rust job's log and summary.
Cache entries contain no credentials.

Require **CI passed** in branch rules. It is always evaluated for an eligible
run and fails if planning or any selected job fails, is cancelled, or is skipped.
Do not require individual matrix jobs, whose presence depends on changed paths.
The workflow has no top-level path filters that leave required checks pending.

## Toolchains and gates

Rust follows `rust-toolchain.toml` (1.100.0), with clippy and rustfmt. Hosted
Rust setup installs that pinned toolchain, sets it as the rustup default, and
removes any other preinstalled runner toolchains before `Swatinem/rust-cache`
runs so runner image updates do not split the dependency cache key. Dylint uses
6.4.0 and nightly-2026-08-20 from `dylint.toml` (installed with `--profile
minimal` plus `llvm-tools-preview` and `rustc-dev`); the script installs source
tools and their driver in a dedicated cache. After a run,
`scripts/ci-dylint-libs.sh` publishes the installed tools, the metadata-built
upstream lint libraries, and the prebuilt repo-owned `test_flake` library into
the pinned `ci-tools-…` cache layout so later cache hits skip the per-run
install and library builds (and scoped PR runs with an unchanged cached
`test_flake` library skip re-running its `rust-fixture` self-test). It checks
every source before writing and fails the job, writing nothing, when it cannot
publish the complete layout, because a saved primary key is never re-saved.
The `quick` lane caches checksum-pinned prebuilt Z3 4.15.4 in the same
`ci-tools-…` cache (re-verifying the pinned binary SHA-256 before execution and
falling back to `apt-get` if unavailable) and runs
`shellcheck` across independent script clusters in parallel.
CI and Publish use Bun 1.5.0 to install the frozen tool dependencies with
lifecycle scripts disabled and run the WebUI build. The frontend lane uses
`bun lint` with the existing ESLint rules and `bun check` for both strict
TypeScript projects. Node 26 still runs the sharded test suites with their
heap limits and timeouts, the ESLint API checks, and publication helpers.
Both workflows install Cosign 2.6.5 through the SHA-pinned v4 installer. The
updater reads the v2 simple-signing envelope from the digest's signature tag.
Switching to the v3 default bundle format requires an updater migration
([dependency tracker](https://github.com/jatmn/jModGuard/issues/668)).
Cargo deny 0.22.0 and cargo audit 0.23.0 remain pinned in `scripts/ci-ensure-cargo-tool.sh`,
which the tool cache key hashes. The local complete gate is:

```bash
bash scripts/ci-preflight.sh
```

`bash scripts/ci-preflight.sh --affected` instead runs the groups this selector
picks for the checkout's commits since the base plus its uncommitted and
untracked files, and the full suite when every group is selected. It runs those
groups one after another, so it takes about as long as all the hosted jobs
added together rather than the longest one. Use it to reproduce a CI failure,
not as a routine pre-push step. Preflight
builds without debug info unless the caller sets `CARGO_PROFILE_DEV_DEBUG` or
`CARGO_PROFILE_TEST_DEBUG`, matching the hosted jobs.

The hosted Rust test jobs (other than `rust-clippy-*`) install checksum-pinned cargo-nextest 0.9.152. Preflight uses
it to run tests in parallel, in a separate process per test, without launching
Cargo for every test. It runs two tests per available CPU, because the slow
cases wait on timers and deadlines rather than the CPU; set
`NEXTEST_TEST_THREADS` to override. The existing 180-second per-test limit remains. Doctests still use the timed Cargo
path, and the ignored two-process smoke still runs after building both services.
Local preflight uses nextest when installed, with the existing GNU timeout
fallback for unavailable nextest or unsupported arguments.

The contracts, Pullfrog, and frontend checks require `setsid` from util-linux.
Each Node test file runs in its own process session with a
600-second limit and a 2 GiB JS heap cap. Preflight passes `--test-timeout=60000`
on Node 24 and later to set a default per-test timeout. Node 20 and 22 apply that
flag to the whole file, so preflight relies on explicit per-test timeouts and
the session limit on those versions. A session timeout or an interrupted
preflight stops the whole session. `scripts/frontend-state-test.mjs` and
`scripts/administration-state-test.mjs` compare objects through
`scripts/frontend-test-assert.mjs`, which reports a short preview. A failed
`node:assert` comparison can inspect and diff a mounted node's entire React tree.

CI passes selected groups as repeated `--only` arguments. Ordinary contributors
run focused local checks for the code they changed and rely on **CI passed** for
complete affected validation, including after follow-up commits;
see [Local validation](../development.md#local-validation). CI/build-control changes
still require a full local preflight. Optional hooks check staged whitespace at
commit and lightweight contracts at push, without repeating the full suite.
The `runner-tests` group in the quick job also runs the real-Cargo timeout-runner
and tool-installer regressions. Those exercises use the runner scripts and the
Rust toolchain pin. The ordinary integration suite runs the two
in-process smoke cases; the post-build smoke invocation runs only the ignored
executable case, so each case runs once. Separate `bash scripts/ci-remote-database.sh` starts disposable
loopback-only libSQL containers for the existing remote database, guild store,
and Bunny journal tests. These fixtures do not contact Discord, Bunny accounts,
or operator databases.

Both Bun audits fail on high/critical findings or endpoint errors, including
`bun audit --cwd tools/eslint --audit-level=high`. Cargo advisory reports remain
non-blocking for PRs/ordinary main pushes; operational audit failures always fail.
Scheduled runs set `JMODGUARD_AUDIT_FAIL_CLOSED=1`, run all gates, and withhold
Nightly publication when an advisory is outstanding. `RUSTSEC-2026-0258` is the
one ignored cargo-audit advisory (see #349); its UTC expiry is in
`.cargo/audit-expiries` (2027-04-15). Every ignored advisory needs an expiry
there; any other unfixable advisory is handled by pinning or dropping that
package. Preflight fails on the expiry date while the ignore remains. Scheduled
runs still fail closed on every other advisory.

### Test cost

Run `node scripts/check-test-flakes.mjs cost` from the repo root to inspect a change.
For a repository baseline, run `node scripts/check-test-flakes.mjs cost --inventory`
on a clean checkout and record the commit. The inventory includes local edits
and nonignored new files. It reports test and fixture lines per 100 product lines
and how many more test lines fit under the limit.

**The project limit is 30 test lines per 100 production lines.** CI fails a PR
when the project would be over the limit after the merge and the PR adds more
net test lines than 30% of its own net production growth. The 30-line exemption
below does not apply then. A PR that adds no net tests always passes, so removing
production code never blocks. To get under the limit, remove tests that repeat
another check, cannot fail, or guard something that has never failed.

A `Test cost:` line does not lift the limit. The owner can grant an exception by
adding the `test-limit-exception` label **and** having a `Test cost:` line in the
description. CI reads the label when it starts, so edit the description after
labelling. Only the owner applies this label. Agents must never add it.

The PR plan checks the merge checkout against its base parent before validation reuse, even
on description edits. Locally the checker uses the same base as the flake checks.
It estimates nonblank Rust and Web UI lines, including test helpers and inline
Rust test sections recognized by the timeout scanner. It excludes general tooling.
Tooling tests and data fixtures are recognized by file name and reported
separately. Growth of 30 lines or more there shows in the PR comment.
Moves count as removal and addition. Computed or macro-generated tests can be missed.

- At 100 test additions plus deletions, CI warns even on a net reduction.
- At 30 or more net new test lines exceeding 30% of net product growth, CI
  warns and requires a nonempty line beginning with `Test cost:` in the PR
  description. This also covers test-only additions. CI checks presence and
  reviewers assess the reason. Name the recorded failure or high-risk contract
  and why cheaper coverage cannot reach it. For example, `Test cost: the existing in-memory
  fixture cannot reproduce recovery after a process restart.` Keep it on one line.
- Frontend CI reports the slowest passing Node test per file or shard when it
  takes at least 10 seconds. Nextest retains its 60-second SLOW signal.
  Compare like-for-like timings before attributing a slowdown. A timing
  warning alone never fails CI. Existing timeout, sleep and retry checks apply.

### PR test cost comment

On PRs to `main`, GitHub Actions updates one **Test cost** comment when the PR
opens, reopens, changes commits or gets edited. It skips PRs with no measured
changes and clears the previous report if those changes are reverted. Adding or
removing a label also refreshes it. A nonempty
`Test cost:` line in the description requests a report even for tooling-only PRs.
The comment uses the default branch's checker. The PR plan remains the merge gate,
including on PRs that change the checker itself.

To refresh the report manually, tick **🔄 Re-run test cost** at the bottom of
the bot comment. Anyone who can edit that comment can use the checkbox.
The workflow checks the latest merge and description, updates the same comment,
resets the checkbox and reconciles the test cost review. It leaves the CI suite
alone. If a refresh fails before the reset, uncheck it and tick it again.

For automation, read the latest `github-actions[bot]` comment beginning with
`<!-- jmodguard-test-cost -->`. Its second line contains
`<!-- test-cost state=CHANGES_REQUESTED head=FULL_SHA -->` for a blocker.
Match the full PR head and refresh the comment on description edits even when
the SHA stays the same. A missing or stale report cannot establish a pass.

- 🚫 **CHANGES_REQUESTED** means the project would be over its limit or the
  required explanation is missing. CI fails and the bot requests changes on the
  PR. The comment names the change that is needed.
- 🔎 **ADVISORY** calls for inspection, including large rewrites, cleanup,
  explained growth, granted exceptions and growth in uncounted tests.
- ✅ **PASS** means this policy has no finding. ℹ️ **NO_CHANGES** means the
  PR has no measured changes. Neither establishes overall CI success.

The bot keeps one active test cost request and dismisses only its own marked
request when the violation clears, including on description edits. It never
approves the PR. On PRs authored by GitHub Actions, the comment and CI carry
the verdict because the bot cannot review itself. If GitHub denies review
creation or dismissal, check the report workflow and have a maintainer
resolve any stale request. Confirm required checks and open reviews separately.

Read the **Added** ratio as added test lines per 100 added production lines.
**Net** uses net changes and shows `n/a` without positive production growth.
**Base** and **After merge** use independent inventories, so moving code into
a test module can reclassify unchanged lines. These estimates describe test
size. They cannot establish which lines executed or whether a regression
would fail. A production change without test edits is normal. The project limit
section shows the ratio after the merge and the remaining room, with a warning
from 29%.

The separate `test-cost.yml` workflow uses `pull_request_target` and
`issue_comment` edits with read access to contents and write access to PR
comments and reviews. A manual request must change only the unchecked control
on the GitHub Actions report for an open PR. Both paths run only the trusted
default-branch checkout. It verifies GitHub's merge commit and
PR head, then compares that merge with its first parent even if the PR metadata
names an older base. It never checks out or executes proposed code.
Keep PR text, paths and file contents out of the comment. No new secrets or
test runs are required.

### Test flake checks

The Dylint lane builds the repo-owned `test_flake` lint from the checkout.
The frontend lane applies the corresponding ESLint rule to the Node frontend
test files. Use signals and fixture clocks to control timing. The Rust lint
resolves standard-library, Tokio, and Chrono calls through the compiler, and
accepts Tokio time in a paused runtime. The ESLint rule recognizes fixed dates,
fixture bindings, and Node mock timers in the scope where they are enabled.

The contracts group compares test timeout literals and runner settings with
the Git base and rejects nextest retry settings. The two language lints also
flag assertion failures caught inside loops. The checks cover direct patterns
in test source. Timing behavior hidden in shared helpers, evaluated browser
scripts, or computed budgets still needs review.

`tools/test-flake-allowlist.tsv` records pre-existing debt by test, pattern,
maximum occurrence count, and backlog issue. CI rejects new or larger entries
and newly introduced findings. Unlisted inherited findings are reported so
parallel fixture work can remove them without adding exceptions. Remove or
lower a row when its test stops needing the exception.

## Publication and trust

PR validation jobs use `pull_request`, `contents: read`, and no repository publishing secrets.
They never publish images. Checkout does not persist credentials. A read-only
workflow token authenticates the repository's Cargo Git patch while private.
Pullfrog keeps its separate owner identity/command checks.

An ordinary main push can reuse the CI run of the PR it merged instead of
repeating it. **Reuse PR validation** accepts that run only if all of these hold:
the push is not forced; exactly one merged same-repository (non-fork) PR targeting
`main` has the pushed commit as its merge commit; merging that PR head into the
push's previous main commit reproduces the pushed tree cleanly, and every pushed
path is one the PR changed, with a clean whitespace check over the pushed range;
the PR's head branch has never had another PR and the PR never changed its base
(manually or by GitHub's automatic stacked-PR retarget),
so every run on that branch tested a merge into `main` with `main`'s workflow; and
a successful `pull_request` run of `ci.yml` for that head and branch has a
successful **CI passed** job and an available `ci-validated-tree` artifact (kept
30 days; recording it is best-effort and never fails PR CI). That artifact must record the same tree, that previous
main commit as its diff base, and the PR head. The PR run then selected the same
or more checks on the same files. Otherwise, including any API, Git or artifact
error, Publish runs the full **Validate**. Squash, merge-commit and rebase merges
can all qualify. If `main` moved after the PR's last CI run, the PR's diff base
differs, so Validate runs; using **Update branch** before merging lets the merge
reuse the updated run. Schedules, tags and manual runs always run full validation.

After successful checks, trusted main pushes publish changed components. Release
Please, source pinning and the component image builds run beside those checks;
builds push only unsigned staging references. **Promote images**, which signs
and moves every publication tag, still requires the checks (and release-source
validation when it applies) to succeed in the same run, or Validate to be skipped
only because that verified PR run was reused. Staging references are
not deleted afterwards, including when a later check fails, and a public bot or
API build still refreshes its `:buildcache` tag (never signed or promoted). Owner
pushes of `v*` tags publish release images. A daily schedule runs full validation
and produces Nightly images if every gate passes. The owner can run **Publish → Run workflow**
on `main`; leave `source` empty for checks only or supply a full lowercase commit
SHA or `refs/tags/<tag>` to publish that historical source. Plain branch names and
abbreviated SHAs are rejected. Manual/tag publication checks the owner's login,
numeric account ID and rerun actor. Historical images retain their actual source
layout and compatibility limitations.

One preparation job resolves all components to the same source SHA. Its small
`publication-plan` artifact is retained for 90 days and restored on retries of
that run; a mutable tag is not resolved again. An expired, unreadable or missing
retry plan fails rather than silently changing the source. Release Please runs
only on the first attempt; retries restore the plan without creating another release.
If a release was created before the action, preparation, or artifact upload failed
to retain its plan, first confirm that a successful CI run validated the tag's
exact commit (the manual run validates current `main`, not the tag), then start a
fresh owner-dispatched **Publish** run on `main` with
`source=refs/tags/<created-tag>`. An empty source runs checks only; a later ordinary
main run cannot recreate the already-consumed release output. Start a new run for
a deliberate new selection. For each rebuilt component the publisher pushes only a
staging reference at build time, records the digest from the build output metadata,
verifies the image contents, signs that digest with the pinned update key, and
verifies the signature with the committed public key at `deploy/update-signing.pub`
and its entry in the public Sigstore Rekor transparency log before promoting the
immutable source-SHA tag, any planned version label, and `latest`, `stable`, or
`nightly`. The private signing key is stored only as a GitHub
Actions secret and is removed from the workflow environment before build steps; an
empty signing secret fails publication before any moving tag is updated.
If Rekor is unreachable, signing or verification fails publication instead of
skipping the log; rerun the failed job once Rekor is available.
Nightly tags never move `latest`. An explicit rerun republishes its pinned source.

If **Promote images** fails or is cancelled after signing but before
`finish_deferred_promotions`, signatures may already exist, but that attempt has
not moved any publication tags. The promotion queue exists only in that job's
shell; signing alone does not complete publication. Rerun the failed **Promote
images** job in the same workflow run while its build artifacts are available
(the `publish-state-*` and `publish-build-ok-*` artifacts are retained for one day).
The job restores the pinned plan and build handoffs, signs the existing staging
digests again in parallel with isolated per-component workers, merges every
component's queue in component order, and calls `finish_deferred_promotions`
only after every component succeeds. It does not rebuild images. Calling only
`finish_deferred_promotions` in a fresh shell cannot recover the lost queue. If
the build artifacts or staging images are unavailable, start a fresh
owner-dispatched **Publish** run with the original full source SHA or release
tag as described above, so all components are built again.

If failure or cancellation occurs inside `finish_deferred_promotions`, some tags
may already have moved. For example, the bot's tags may be promoted before an
interruption while promoting the API, with WebUI promotion still pending. The
publisher attempts to roll back changed tags in reverse order on failure, `INT`,
`TERM`, or shell exit. It retains component build state until every queued tag
has been promoted successfully. A hard kill can prevent rollback, and registry
errors or a concurrent tag change can leave a partial publication. Check the job's
rollback diagnostics and current tag digests before retrying.

Recover through the same **Promote images** rerun described above. It repeats the
three-component parallel signing step and reconstructs the promotion queue from the pinned plan,
staging digests, and current registry tags. All `publish-build-ok-*` markers must
be downloaded and present before signing starts. A successful retry promotes all
queued tags and then clears the component build state. If the retained artifacts
or staging images are gone, start a fresh pinned-source **Publish** run.

Each component compares its actual production inputs against the source revision
in its public `latest` image and confirms `latest` and the recorded SHA tag agree.
Unchanged inputs skip compilation and registry login. Bot-only production source
does not rebuild the API; API-only source does not rebuild the bot. Shared source,
launcher, migrations, every Cargo manifest and the license affect both services.
The WebUI has its own inputs, including schema/compatibility-label sources. Missing
history or registry evidence rebuilds conservatively. PR tests do not build/push
release images. Bot and API builds layer third-party dependency compilation and
workspace crates in dependency order and reuse builder-stage layers through a
per-component `:buildcache` registry cache (`mode=max`, `ignore-error=true`),
with `:latest` as fallback. Only confirmed public-repository non-manual builds
(`JMODGUARD_REPOSITORY_PRIVATE=false`) export `:buildcache`; private-repo CI
trials, unset visibility, manual historical builds, and WebUI/legacy builds
retain inline cache export so private build inputs are never published to a
public cache tag. `cargo fetch` reads `GITHUB_TOKEN` only through an ephemeral
BuildKit secret mount and inline credential helper, so exported cache layers
contain no credentials.

The package jobs alone receive `packages: write`; each uses the ephemeral
`GITHUB_TOKEN`, not a registry PAT. For all three existing GHCR packages, grant
this repository **Write** under **Package settings → Manage Actions access**.
Keep anonymous package reads available to public installers. Publication jobs
serialize per component, and trusted workflow runs share a concurrency group.

## Releases

The pinned Release Please action uses `release-please-config.json` and
`.release-please-manifest.json` on trusted main pushes, beside the checks. It opens/updates
Stable release PRs and creates releases after the owner merges them. It never
merges a PR.

Use a Conventional Commit title for PRs targeting `main`, such as
`fix(api): keep member history available` or `test: cover writer recovery`.
Title edits and base-branch changes rerun CI. Wait for the new **CI passed**
result before merging. A description edit keeps any active code run going.
When CI can verify successful validation for the same PR head, base, and
tested tree, it skips redundant check jobs and reports a fresh **CI passed**
result immediately. Without that evidence it runs the normal validation. With this
repository's squash settings, GitHub uses the commit subject
for a one-commit squash and the PR title for a multi-commit squash. For a
one-commit PR, CI checks that the title and subject use the same type and
breaking-change marker. Keep that format if you edit the squash subject because
Release Please reads the commit on `main`.
`feat`, `fix`, `perf`, and `revert` appear in stable release notes.
Routine changes such as `test` or `ci` do not start a release on their own.

Enable GitHub Actions permission to create pull requests if using
the default token. PRs created with `GITHUB_TOKEN` do not automatically trigger
new PR workflows: the owner must close/reopen the release PR to start CI before
merging it. A release created by this action is published within the same trusted
workflow, since tags created with `GITHUB_TOKEN` do not trigger another run.
Because the action no longer waits for the checks, it can create a release on
the first attempt even when that commit's checks then fail. Its images are not
promoted until a rerun of the failed jobs in the same run succeeds (the plan is
restored and the successful builds are reused while their one-day handoff
artifacts last; after that, the rerun stops at the build-marker check). Do not
recover such a release with an owner dispatch of `source=refs/tags/<tag>`: a
manual run validates the current `main` commit, not the tag's source. If the
failure is real, fix it on `main` and release again.
The plan binds the action's release tag to its reported source SHA, which can
differ from the workflow's triggering commit. When it differs, the same reusable
CI workflow checks out that exact pinned source and validates the diff from the
already-validated workflow commit (`github.sha`, checked by Validate or the reused
PR run) to that release source,
selecting only the check groups affected by changed paths (the triggering
commit's earlier event diff is not reused). If the release source is not a
descendant of the validated commit, if the run is scheduled or non-main, if
history is missing, or if any changed path cannot be classified, validation fails
closed and runs every check group before any component can publish.
The components are built from the pinned source while it is validated; a failed,
cancelled, or skipped source-validation gate blocks signing and promotion of all three.
Same-source releases reuse the checks already passed. Retries skip Release Please,
restore the original tag/source, and apply the same source-validation rule.
Owner-selected historical/manual publication keeps its existing policy: validate
the current workflow commit, then build and verify the selected historical source.
See [RELEASES.md](RELEASES.md).

## Dependency tools

Dependabot version updates appear in **Actions → Dependabot Updates**. Keep
**Dependabot on self-hosted runners** disabled. These jobs propose dependency
updates; the PR then receives the selected application CI checks.

Set the
repository Actions secret `SOCKET_SECURITY_API_KEY` to a Socket API key before
relying on the scan. A missing secret skips the scan and does not fail the job, and the key is not stored in git.
The scan uploads discovered Cargo and npm manifests outside ignored paths to Socket, including workspace and member `Cargo.toml` files, `Cargo.lock`, and `tools/eslint/package.json` and its lockfile. It may comment on a pull request with the GitHub Actions token.
Socket runs once per PR update and on main pushes, without a duplicate feature-
branch push scan. `select-checks.sh socket` uses the same complete Git diff to
select Cargo/npm manifests, lockfiles, npm/ignore configuration and scanner changes.
Known unrelated source/documentation changes skip Python/CLI setup and the scan;
unknown paths or unavailable history still scan. This uses no GitHub path-filter
file limit and includes deleted or renamed dependency inputs.
A new blocking alert can fail this check only when Socket compares a pull request change that touches a supported manifest. Push and full-report scans do not fail for alerts. Socket API errors do not fail this check. The CI passed check remains the merge gate.
After enabling the key, let a scan run on `main` before relying on pull request comparisons; without a main baseline, Socket may treat existing dependencies as newly added.

## Local contract checks

```bash
bash scripts/select-checks-test.sh
bash scripts/publish-image-test.sh
node scripts/ci-workflow-test.mjs
```

Publisher tests simulate Docker/registry responses and never publish images.
They do not prove live GHCR access, a GitHub-hosted run, or provider rollout.
