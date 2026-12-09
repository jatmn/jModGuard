.PHONY: help verify-fast check-fmt check-core check-runtime check-bot check-api check-updater check-frontend check-contracts check-boundaries check-smt check-supply-chain check-affected

TEST_RUNNER := $(shell command -v cargo-nextest >/dev/null 2>&1 && echo "cargo nextest run" || echo "cargo test")

help:
	@printf '%s\n' \
	  'Common local verification targets:' \
	  '  make verify-fast       fmt, boundaries, shellcheck, pinned-facts, cargo-deny' \
	  '  make check-core        clippy + tests for jmodguard' \
	  '  make check-runtime     clippy + tests for jmodguard-runtime' \
	  '  make check-bot         clippy + tests for jmodguard-bot' \
	  '  make check-api         webui build + clippy (both feature modes) + api tests' \
	  '  make check-updater     clippy + tests for jmodguard-updater' \
	  '  make check-frontend    ESLint + frontend test suites' \
	  '  make check-contracts   contracts lane (workflow, flakes, select-checks, facts, smt, shellcheck)' \
	  '  make check-boundaries  service/dependency boundary checks' \
	  '  make check-smt         Z3 SMT-LIB2 formal model verification' \
	  '  make check-supply-chain cargo-deny (--workspace) + cargo-audit' \
	  '  make check-affected    run all CI-selected groups for current checkout'

verify-fast: check-fmt check-boundaries
	bash scripts/check-pinned-facts.sh
	bash scripts/check-shellcheck.sh
	cargo deny --workspace check bans licenses sources

check-fmt:
	cargo fmt --check

check-core:
	cargo clippy --locked -p jmodguard --all-targets -- -D warnings
	$(TEST_RUNNER) --locked -p jmodguard

check-runtime:
	cargo clippy --locked -p jmodguard-runtime --all-targets -- -D warnings
	$(TEST_RUNNER) --locked -p jmodguard-runtime

check-bot:
	cargo clippy --locked -p jmodguard-bot --all-targets -- -D warnings
	$(TEST_RUNNER) --locked -p jmodguard-bot

check-api:
	bash scripts/ci-preflight.sh --only api-clippy --only api-test --only api-no-default

check-updater:
	cargo clippy --locked -p jmodguard-updater --all-targets -- -D warnings
	$(TEST_RUNNER) --locked -p jmodguard-updater

check-frontend:
	bash scripts/ci-preflight.sh --only frontend

check-contracts:
	bash scripts/ci-preflight.sh --only contracts

check-boundaries:
	bash scripts/ci-preflight.sh --only boundaries

check-smt:
	bash scripts/check-smt-models.sh

check-supply-chain:
	bash scripts/ci-preflight.sh --only supply-chain

check-affected:
	bash scripts/ci-preflight.sh --affected
