import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const evals = path.dirname(fileURLToPath(import.meta.url));

// ci-preflight.sh runs the evals on this repository, which proves they accept
// valid input. This repository breaks each rule once.
const brokenRepository = {
  "Makefile": "verify-fast:\n\tbash scripts/missing.sh\n",
  "AGENTS.md": "Run `make verify-fast missing-target`. See [setup](docs/A.md#no-such-heading) and [gone](NOPE.md).\n",
  "development.md": "",
  "docs/A.md": "# Real Heading\n",
  "clippy.toml": [
    "disallowed-types = [",
    '  # { path = "std::sync::Mutex" },',
    '  { path = "std::sync::RwLock" },',
    "]",
  ].join("\n"),
  "crates/api/src/lib.rs": [
    "#[allow(clippy::too_many_arguments)]",
    "#[tracing::instrument(skip_all, fields(delim = ')', guild_id))]",
    "async fn ban(guild_id: u64) {}",
  ].join("\n"),
  "tests/models/a.smt2": "(check-sat)\n",
  "tests/models/b.smt2": "(check-sat)\n",
  "tests/models/expected-verdicts.tsv": "tests/models/a.smt2\tsat\n",
  "tests/smt_conformance.rs": [
    "let anchors: &[(&str, &[(&str, &str)])] = &[",
    '    ("tests/models/a.smt2", &[("tests/smt_conformance.rs", "ignored_test")]),',
    "];",
    "#[test]",
    "#[ignore]",
    "fn ignored_test() {}",
  ].join("\n"),
  "scripts/select-checks.sh": 'echo "unclassified path: $3" >&2\necho contracts\n',
  ".cargo/mutants.toml": 'examine_globs = ["src/missing.rs"]\n',
};

const expectedFailures = {
  "agents-makefile-targets-exist": [/unknown Makefile target `make missing-target`/],
  "docs-local-links-resolve": [/missing heading anchor #no-such-heading/, /broken link -> NOPE\.md/],
  "makefile-script-paths-exist": [/missing script: scripts\/missing\.sh/],
  "workspace-lock-and-arg-hygiene": [/no longer actively bans std::sync::Mutex/, /too_many_arguments suppression/],
  "smt-models-have-conformance-coverage": [/b\.smt2 is missing from/, /`ignored_test` missing or ignored/],
  "selector-routes-every-surface": [/src\/db\.rs fell through to unclassified path/],
  "mutants-config-valid": [/missing on disk: src\/missing\.rs/],
  "tracing-instrument-no-bare-fields": [/bare field `guild_id`/],
};

test("the runner fails and names the violation for every broken rule", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "agent-evals-test-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  for (const [file, content] of Object.entries(brokenRepository)) {
    fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
    fs.writeFileSync(path.join(root, file), content);
  }
  const installed = path.join(root, "tools/agent-evals");
  fs.mkdirSync(installed, { recursive: true });
  for (const file of ["run.mjs", "checks.mjs"]) fs.copyFileSync(path.join(evals, file), path.join(installed, file));

  const run = spawnSync(process.execPath, [path.join(installed, "run.mjs"), "--json"], { encoding: "utf8" });
  assert.equal(run.status, 1, run.stderr);
  const results = new Map(JSON.parse(run.stdout).cases.map((result) => [result.id, result]));
  for (const [id, messages] of Object.entries(expectedFailures)) {
    assert.equal(results.get(id)?.pass, false, id);
    for (const message of messages) assert.match(results.get(id).details.join("\n"), message);
  }
});
