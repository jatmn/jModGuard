#!/usr/bin/env bash
# Verify every formal SMT-LIB2 model under tests/models/ with Z3.
# Convention: a `(check-sat)` immediately followed by `(get-value ...)` models
# a concrete counterexample (expects `sat`); every other `(check-sat)` proves a
# safety invariant by refutation (expects `unsat`).
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
cd "$root"

models=()
while IFS= read -r -d '' model; do
  models+=("$model")
done < <(find tests/models -maxdepth 1 -type f -name '*.smt2' -print0 | sort -z)

if [ "${#models[@]}" -eq 0 ]; then
  echo 'check-smt-models: no tests/models/*.smt2 files found' >&2
  exit 1
fi

if ! command -v z3 >/dev/null 2>&1; then
  if [ "${GITHUB_ACTIONS:-}" = true ] || [ "${JMODGUARD_REQUIRE_Z3:-0}" = 1 ]; then
    echo 'check-smt-models: z3 is required in CI (install with: apt-get install -y z3)' >&2
    exit 2
  fi
  echo 'check-smt-models: z3 not installed locally; skipping formal model verification' >&2
  exit 0
fi

python3 - "${models[@]}" <<'PY'
import re, subprocess, sys

def expected_verdicts(path):
    with open(path, "r", encoding="utf-8") as f:
        lines = []
        for raw in f:
            stripped = raw.split(";", 1)[0].strip()
            if stripped:
                lines.append(stripped)
    expected = []
    for idx, line in enumerate(lines):
        if "(check-sat)" in line:
            nxt = lines[idx + 1] if idx + 1 < len(lines) else ""
            expected.append("sat" if "(get-value" in nxt else "unsat")
    return expected

for model in sys.argv[1:]:
    exp = expected_verdicts(model)
    if not exp:
        print(f"check-smt-models: {model} contains no (check-sat) commands", file=sys.stderr)
        sys.exit(1)
    proc = subprocess.run(["z3", model], capture_output=True, text=True)
    if proc.returncode != 0:
        print(f"check-smt-models: z3 failed on {model} (exit {proc.returncode}):\n{proc.stdout}{proc.stderr}", file=sys.stderr)
        sys.exit(1)
    if re.search(r"^\(error\b", proc.stdout + proc.stderr, re.M):
        print(f"check-smt-models: z3 reported error on {model}:\n{proc.stdout}{proc.stderr}", file=sys.stderr)
        sys.exit(1)
    got = [line.strip() for line in proc.stdout.splitlines() if line.strip() in ("sat", "unsat", "unknown")]
    if got != exp:
        print(f"check-smt-models: verdict mismatch in {model}: expected {exp}, got {got}", file=sys.stderr)
        sys.exit(1)
    print(f"check-smt-models: {model}: {len(got)}/{len(exp)} verdicts verified ({', '.join(got)})")
PY
