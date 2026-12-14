# jModGuard

Discord moderation bot (`crates/bot`) and dashboard API (`crates/api`) on the shared `jmodguard` library.

Match the existing types and tests. Run focused verification via `Makefile` targets (`make verify-fast`, `make check-core`, `make check-bot`, `make check-api`, `make check-runtime`, `make check-updater`, `make check-frontend`, `make check-contracts`). CI is the merge gate.

| Rule | Enforced by |
| --- | --- |
| `"code" in error` probes, and the same probe for `status`, `retryAfterMs`, and `message` | `apiErrorCode`, `apiErrorStatus`, `apiErrorRetryAfterMs`, `apiErrorMessage` in `frontend/api-client.js`; `tools/eslint/no-ad-hoc-api-error.js` |
| Tab screens (`function tabX`) stay out of `frontend/app.js` | `tools/eslint/no-app-tab.js` |
| Every `#[tokio::test]` in `crates/integration-tests/tests/remote_database_smoke.rs` holds `let name = shared_remote().await` | `check_remote_smoke_lock` in `scripts/check-service-boundaries.sh` |
