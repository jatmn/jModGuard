# Deterministic Agent Evals (`tools/agent-evals/`)

Zero-network, deterministic governance evaluations that verify the repository's executable contracts, documentation grounding, architectural boundaries, and self-checking invariants remain intact for both human contributors and coding agents.

## Usage

```bash
# Run all eval cases (human-readable report; exits 0 iff all pass)
node tools/agent-evals/run.mjs

# Emit deterministic JSON for CI or agent tooling
node tools/agent-evals/run.mjs --json

# Run matching cases by ID or category substring
node tools/agent-evals/run.mjs --filter tracing

# List registered eval IDs and categories
node tools/agent-evals/run.mjs --list

# Run the eval suite and its negative-canary unit tests together
make eval-agent
```

## Design rules

- **Deterministic and offline:** No network requests, no LLM calls, no wall-clock races, no external npm dependencies.
- **Fail closed:** An unknown CLI flag or a `--filter` matching zero cases exits `2` rather than passing vacuously.
- **Proven with negative canaries:** Every evaluator in `checks.mjs` is covered by positive and broken-fixture unit tests in `run.test.mjs`.
- **Wired into CI:** `scripts/ci-preflight.sh` runs both `tools/agent-evals/run.mjs` and `tools/agent-evals/run.test.mjs` inside the `contracts` gate.
