.PHONY: help verify-fast check-fmt check-core check-runtime check-bot check-api check-updater check-frontend check-contracts check-boundaries check-dylint check-smt check-supply-chain check-affected eval-agent

help:
	@printf '%s\n' \
	  'Common local verification targets:' \
	  '  make verify-fast       fmt, boundaries, shellcheck, pinned-facts, cargo-deny' \
	  '  make check-core        clippy + tests + doctests for jmodguard' \
	  '  make check-runtime     clippy + tests + doctests for jmodguard-runtime' \
	  '  make check-bot         clippy + tests + doctests for jmodguard-bot' \
	  '  make check-api         webui build + clippy (both feature modes) + api tests + doctests' \
	  '  make check-updater     clippy + tests + doctests for jmodguard-updater' \
	  '  make check-frontend    ESLint + TypeScript check + frontend test suites' \
	  '  make check-contracts   contracts lane (workflow, flakes, select-checks, facts, smt, shellcheck, evals)' \
	  '  make check-boundaries  service/dependency boundary checks' \
	  '  make check-dylint      repo-owned + upstream Dylint lints (includes scalar_clip, untyped_web_json)' \
	  '  make check-smt         Z3 SMT-LIB2 formal model verification' \
	  '  make check-supply-chain cargo-deny (--workspace) + cargo-audit' \
	  '  make check-affected    run all CI-selected groups for current checkout' \
	  '  make eval-agent        deterministic offline governance evals and canary tests'

verify-fast: check-fmt check-boundaries
	bash scripts/check-pinned-facts.sh
	bash scripts/check-shellcheck.sh
	cargo deny --workspace check bans licenses sources

check-fmt:
	cargo fmt --check

check-core:
	bash scripts/ci-preflight.sh --only core-clippy --only core

check-runtime:
	bash scripts/ci-preflight.sh --only runtime-clippy --only runtime

check-bot:
	bash scripts/ci-preflight.sh --only bot-clippy --only bot-test

check-api:
	bash scripts/ci-preflight.sh --only api-clippy --only api-test --only api-no-default

check-updater:
	bash scripts/ci-preflight.sh --only updater-clippy --only updater

check-frontend:
	bash scripts/ci-preflight.sh --only frontend

check-contracts:
	bash scripts/ci-preflight.sh --only contracts

check-boundaries:
	bash scripts/ci-preflight.sh --only boundaries

check-dylint:
	bash scripts/ci-preflight.sh --only dylint

check-smt:
	bash scripts/check-smt-models.sh

check-supply-chain:
	bash scripts/ci-preflight.sh --only supply-chain

check-affected:
	bash scripts/ci-preflight.sh --affected

eval-agent:
	node tools/agent-evals/run.mjs
	node --test tools/agent-evals/run.test.mjs
