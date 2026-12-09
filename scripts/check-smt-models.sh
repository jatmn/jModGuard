#!/usr/bin/env bash
# Verify every formal SMT-LIB2 model under tests/models/ recursively with Z3
# against the explicit verdict manifest in tests/models/expected-verdicts.tsv.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
cd "$root"

manifest="tests/models/expected-verdicts.tsv"
if [ ! -f "$manifest" ]; then
  echo "check-smt-models: missing manifest $manifest" >&2
  exit 1
fi

models=()
while IFS= read -r -d '' model; do
  models+=("$model")
done < <(find tests/models -type f -name '*.smt2' -print0 | sort -z)

if [ "${#models[@]}" -eq 0 ]; then
  echo 'check-smt-models: no tests/models/**/*.smt2 files found' >&2
  exit 1
fi

if ! command -v z3 >/dev/null 2>&1; then
  if [ "${GITHUB_ACTIONS:-}" = true ] || [ "${JMODGUARD_REQUIRE_Z3:-0}" = 1 ]; then
    echo 'check-smt-models: z3 is required in CI (install with: apt-get install -y z3)' >&2
    exit 2
  fi
  if [ "${JMODGUARD_ALLOW_MISSING_Z3:-0}" != 1 ]; then
    smt_dirty="$(git status --porcelain --untracked-files=normal -- tests/models 2>/dev/null || true)"
    if [ -z "$smt_dirty" ]; then
      base_ref="${JMODGUARD_PREFLIGHT_BASE:-origin/main}"
      if ! merge_base="$(git merge-base "$base_ref" HEAD 2>/dev/null)"; then
        echo "check-smt-models: cannot determine merge-base with ${base_ref} while z3 is not installed; install z3 or set JMODGUARD_ALLOW_MISSING_Z3=1 to skip" >&2
        exit 2
      fi
      smt_dirty="$(git diff --name-only "$merge_base" -- tests/models 2>/dev/null || true)"
    fi
    if [ -n "$smt_dirty" ]; then
      echo 'check-smt-models: tests/models/ changed locally but z3 is not installed; install z3 or set JMODGUARD_ALLOW_MISSING_Z3=1 to skip' >&2
      exit 2
    fi
  fi
  echo 'check-smt-models: z3 not installed locally; skipping formal model verification' >&2
  exit 0
fi

python3 - "$manifest" "${models[@]}" <<'PY'
import os, re, subprocess, sys

manifest_path = sys.argv[1]
discovered = sys.argv[2:]
timeout_sec = int(os.environ.get("JMODGUARD_Z3_TIMEOUT_SEC", "30"))

def strip_smt_comments_and_strings(text):
    out = []
    in_string = False
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if in_string:
            if ch == '"':
                if i + 1 < n and text[i + 1] == '"':
                    i += 2
                    continue
                in_string = False
            i += 1
        elif ch == ';':
            while i < n and text[i] != '\n':
                i += 1
        elif ch == '"':
            in_string = True
            out.append('""')
            i += 1
        else:
            out.append(ch)
            i += 1
    return "".join(out)

expected = {}
with open(manifest_path, "r", encoding="utf-8") as f:
    for lineno, raw in enumerate(f, 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) != 2:
            print(f"check-smt-models: {manifest_path}:{lineno}: expected '<path>\\t<verdicts>'", file=sys.stderr)
            sys.exit(1)
        path, verdicts_raw = parts
        verdicts = verdicts_raw.split()
        if not verdicts or any(v not in ("sat", "unsat") for v in verdicts):
            print(f"check-smt-models: {manifest_path}:{lineno}: invalid verdicts {verdicts_raw!r}", file=sys.stderr)
            sys.exit(1)
        if path in expected:
            print(f"check-smt-models: {manifest_path}:{lineno}: duplicate entry for {path}", file=sys.stderr)
            sys.exit(1)
        expected[path] = verdicts

discovered_set = set(discovered)
manifest_set = set(expected.keys())
missing_from_manifest = sorted(discovered_set - manifest_set)
missing_from_disk = sorted(manifest_set - discovered_set)
if missing_from_manifest:
    print(f"check-smt-models: models missing from {manifest_path}: {', '.join(missing_from_manifest)}", file=sys.stderr)
    sys.exit(1)
if missing_from_disk:
    print(f"check-smt-models: manifest entries missing on disk: {', '.join(missing_from_disk)}", file=sys.stderr)
    sys.exit(1)

for model in discovered:
    exp = expected[model]
    with open(model, "r", encoding="utf-8") as f:
        code = strip_smt_comments_and_strings(f.read())
    if re.search(r"\(\s*echo\b", code):
        print(f"check-smt-models: {model} contains forbidden (echo ...) command", file=sys.stderr)
        sys.exit(1)
    check_sat_count = len(re.findall(r"\(\s*check-sat(?:-assuming)?\b", code))
    if check_sat_count != len(exp):
        print(f"check-smt-models: {model}: expected {len(exp)} (check-sat) commands per manifest, found {check_sat_count}", file=sys.stderr)
        sys.exit(1)
    try:
        proc = subprocess.run(["z3", model], capture_output=True, text=True, timeout=timeout_sec)
    except subprocess.TimeoutExpired:
        print(f"check-smt-models: z3 timed out after {timeout_sec}s on {model}", file=sys.stderr)
        sys.exit(1)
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
