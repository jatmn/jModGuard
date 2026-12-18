# jModGuard

Discord moderation bot (`crates/bot`) and dashboard API (`crates/api`) on the shared `jmodguard` library.

Match the existing types and tests. Run focused verification via `Makefile` targets (`make verify-fast`, `make check-core`, `make check-bot`, `make check-api`, `make check-runtime`, `make check-updater`, `make check-frontend`, `make check-contracts`). CI is the merge gate.

| Rule | Enforced by |
| --- | --- |
| `"code" in error` probes, and the same probe for `status`, `retryAfterMs`, and `message` | `apiErrorCode`, `apiErrorStatus`, `apiErrorRetryAfterMs`, `apiErrorMessage` in `frontend/api-client.js`; `tools/eslint/no-ad-hoc-api-error.js` |
| Tab screens (`function tabX`) stay out of `frontend/app.js` | `tools/eslint/no-app-tab.js` |
| Every `#[tokio::test]` in `crates/integration-tests/tests/remote_database_smoke.rs` holds `let name = shared_remote().await` | `check_remote_smoke_lock` in `scripts/check-service-boundaries.sh` |

## Test cost and review

Aim for about 30 nonblank test and fixture lines per 100 production lines across
the project. Reuse the existing implementation, runner and fixture. Extend a
case before adding a suite. Preserve distinct failure coverage when consolidating.
For example, dashboard bans and unbans use `submitBotAction`, API handlers use
`enqueue_action`, and the bot dispatches through `action_worker`. Test the
selected target in the row UI and request recovery in the existing helper tests.
Explain any new implementation path or fixture that cannot reuse these owners.

Reviewers should flag duplicate setup, unrelated test rewrites, a second path for
an existing operation, and avoidable real waits or repeated browser and database
startup. Cite the changed line, the existing case or helper to reuse and the
smaller correction. For removals, identify any lost assertion. For timing claims,
compare the same case on base and head or describe the extra work as a risk.
Treat size warnings as prompts to inspect the diff. Never request deletion solely
to meet a ratio.

When monitoring a PR, treat a **CHANGES REQUESTED** test cost report from
`github-actions[bot]` for the current head as blocking. Check the latest report,
open reviews and required CI after each edit. Preserve distinct assertions and
consolidate duplication or supply the specific missing `Test cost:` reason.
Wait for the request to clear and CI to pass before declaring the PR ready.
Advisory findings require inspection and never authorize deleting coverage.

Run `node scripts/check-test-flakes.mjs cost` for the change estimate. Follow
[the PR rules](docs/CI.md#test-cost) and report distinct failures and timing evidence.
