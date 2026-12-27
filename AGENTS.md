# jModGuard

Discord moderation bot (`crates/bot`) and dashboard API (`crates/api`) on the shared `jmodguard` library.

Match the existing types and tests. Run focused verification via `Makefile` targets (`make verify-fast`, `make check-core`, `make check-bot`, `make check-api`, `make check-runtime`, `make check-updater`, `make check-frontend`, `make check-contracts`). CI is the merge gate.

| Rule | Enforced by |
| --- | --- |
| `"code" in error` probes, and the same probe for `status`, `retryAfterMs`, and `message` | `apiErrorCode`, `apiErrorStatus`, `apiErrorRetryAfterMs`, `apiErrorMessage` in `frontend/api-client.js`; `tools/eslint/no-ad-hoc-api-error.js` |
| Tab screens (`function tabX`) stay out of `frontend/app.js` | `tools/eslint/no-app-tab.js` |
| Frontend state-test suites import helpers from `scripts/frontend-state-tests/shared.mjs` instead of redefining them, including local button-by-text lookup and click copies | `tools/eslint/no-local-shared-helper.js` |
| Every `#[tokio::test]` in `crates/integration-tests/tests/remote_database_smoke.rs` holds `let name = shared_remote().await` | `check_remote_smoke_lock` in `scripts/check-service-boundaries.sh` |

## Test cost and review

Test code stays at or below 30 nonblank lines per 100 production lines across the
project. CI enforces the limit. Never add the `test-limit-exception` label: only
the owner does.

Add a test only when one of these holds:

- It reproduces a failure that happened in CI or on released code.
- It guards a high-risk contract that nothing else checks: authorization, server
  isolation, data erasure, migrations, rollback, failover, secrets, or a wrong or
  duplicate Discord action.

Most features, refactors and copy or layout changes need no new test. Do not test
constants, static text, test helpers, cases production cannot reach, or variations
of a case that is already covered. One check per behavior is enough.

Reuse the existing implementation, runner and fixture. Extend a case before adding
a suite, and remove a weaker test when a new one replaces it.
For example, dashboard bans and unbans use `submitBotAction`, API handlers use
`enqueue_action`, and the bot dispatches through `action_worker`. Test the
selected target in the row UI and request recovery in the existing helper tests.
Explain any new implementation path or fixture that cannot reuse these owners.

| Test setup | Existing fixture |
| --- | --- |
| Serenity commands | `commands::mod_reason_dm::fixture_context_for_dm_order_test(http, cache)` uses the supplied HTTP client and cache. Its loopback gateway closes before the helper returns. |
| Discord HTTP errors | `logging::tests::fixture_discord_http_error(status, code)` produces a Serenity error through a local proxy. |
| Bot cases starting from the same migrated core | Migrate once with `logging::CoreTemplate::new()`. Use `copy_to` and open a fresh writable copy for each row. |
| API writer links | In `crates/api/src/web/enrollment_tests.rs`, `Fixture::attach_save_writer` starts a bot writer and links a read-only API to it. |
| Updater receipts | In `crates/updater/src/controller_tests.rs`, `bot_and_linked_api_control` links a read-only `UpdateControl` to the bot. The test claims the writer separately. |
| Members | `memberView(h, enrollmentId)` replaces the harness config with that enrollment and renders the Members panel. |
| Browser layout | `withBuiltFirefox` shares the default browser process with an isolated tab and user context per test. Passing `defaultFontSize` starts a separate browser process and profile. |

Reviewers should flag duplicate setup, unrelated test rewrites, a second path for
an existing operation, and avoidable real waits or repeated browser and database
startup. Cite the changed line, the existing case or helper to reuse and the
smaller correction. Flag tests that do not meet the rule above. Do not ask for a
new test, or for a removed one back, unless it meets that rule. Name the recorded
failure or the contract when you do. For timing claims, compare the same case on
base and head or describe the extra work as a risk.

When monitoring a PR, treat a **CHANGES REQUESTED** test cost report from
`github-actions[bot]` for the current head as blocking. Check the latest report,
open reviews and required CI after each edit. Remove low-value or duplicate tests
first. Supply a `Test cost:` reason only for a test that meets the rule above.
Wait for the request to clear and CI to pass before declaring the PR ready.

Run `node scripts/check-test-flakes.mjs cost` for the change estimate. Follow
[the PR rules](docs/CI.md#test-cost).
