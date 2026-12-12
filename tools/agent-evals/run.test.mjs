import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  checkAgentsMakefileTargets,
  checkFrontendStrictTsComplete,
  checkMakefileScripts,
  checkMarkdownLinks,
  checkPropertyShrinkerAndMutants,
  checkSelectorRouting,
  checkSmtConformanceRegistry,
  checkTracingInstrumentFields,
  checkWorkspaceHygiene,
  extractMarkdownAnchors,
  findBareTracingInstrumentFields,
} from "./checks.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");

function withTempDir(fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agent-evals-test-"));
  try {
    return fn(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function writeFile(base, rel, content) {
  const abs = path.join(base, rel);
  fs.mkdirSync(path.dirname(abs), { recursive: true });
  fs.writeFileSync(abs, content);
}

test("findBareTracingInstrumentFields handles char literals, comments, and explicit bindings", () => {
  const clean = `
    // #[tracing::instrument(skip_all, fields(commented_only))]
    #[tracing::instrument(name = "api.ban", skip_all, fields(delim = ')', guild_id = guild_id, status = tracing::field::Empty))]
    async fn ban(guild_id: u64) {}

    #[tracing::instrument(fields(user_id))]
    async fn without_skip_all(user_id: u64) {}
  `;
  assert.deepEqual(findBareTracingInstrumentFields("crates/api/src/lib.rs", clean), []);

  const charLitBypass = `
    #[tracing::instrument(name = "api.ban", skip_all, fields(delim = ')', guild_id))]
    async fn ban(guild_id: u64) {}
  `;
  const charFound = findBareTracingInstrumentFields("crates/api/src/lib.rs", charLitBypass);
  assert.equal(charFound.length, 1);
  assert.match(charFound[0], /bare field `guild_id`/);

  const commentBypass = `
    #[tracing::instrument(name = "api.ban", skip_all, fields(guild_id /* = explicit */))]
    async fn ban(guild_id: u64) {}
  `;
  const commentFound = findBareTracingInstrumentFields("crates/api/src/lib.rs", commentBypass);
  assert.equal(commentFound.length, 1);
  assert.match(commentFound[0], /bare field `guild_id`/);
});

test("checkAgentsMakefileTargets validates multi-target commands while ignoring prose", () => {
  withTempDir(dir => {
    writeFile(dir, "Makefile", "verify-fast:\n\techo ok\ncheck-core:\n\techo ok\n");
    writeFile(dir, "AGENTS.md", "Please make sure to run `make verify-fast check-core`.\n");
    writeFile(
      dir,
      "development.md",
      "Run `make verify-fast missing-inline`.\n```bash\nmake check-core missing-fenced\n```\n",
    );
    const res = checkAgentsMakefileTargets(dir);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /missing-inline/);
    assert.match(joined, /missing-fenced/);
    assert.doesNotMatch(joined, /make sure/);
  });
});

test("checkMarkdownLinks handles GitHub slugs, indented/Setext headings, duplicates, percent-encoding, and reference links", () => {
  const anchors = extractMarkdownAnchors([
    "# Setup",
    "## Setup",
    "   ## Setup-1",
    "### `check_fmt`",
    "Setext Heading",
    "--------------",
  ].join("\n"));
  assert.ok(anchors.has("setup"));
  assert.ok(anchors.has("setup-1"));
  assert.ok(anchors.has("setup-1-1"), "duplicate collision must advance to setup-1-1");
  assert.ok(anchors.has("check_fmt"), "underscores must be preserved in GitHub slugs");
  assert.ok(anchors.has("setext-heading"), "Setext headings must be extracted");

  withTempDir(dir => {
    writeFile(dir, "docs/spaced doc.md", "# Real Heading\n\n## check_fmt\n\nSetext Target\n===\n");
    writeFile(
      dir,
      "docs/A.md",
      [
        "# Index",
        "Valid: [encoded](spaced%20doc.md#check_fmt) [setext](spaced%20doc.md#setext-target) [ref][good-ref]",
        "Broken: [missing](NOPE.md) [bad anchor](spaced%20doc.md#missing-anchor) [escape](../../etc/passwd) [bad][bad-ref]",
        "",
        "[good-ref]: spaced%20doc.md#real-heading",
        "[bad-ref]: missing-ref-target.md",
      ].join("\n"),
    );
    const res = checkMarkdownLinks(dir, ["docs/A.md", "docs/spaced doc.md"]);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /NOPE\.md/);
    assert.match(joined, /#missing-anchor/);
    assert.match(joined, /escapes repository root/);
    assert.match(joined, /missing-ref-target\.md/);
    assert.doesNotMatch(joined, /spaced%20doc\.md#check_fmt/);
    assert.doesNotMatch(joined, /spaced%20doc\.md#setext-target/);
    assert.doesNotMatch(joined, /spaced%20doc\.md#real-heading/);
  });
});

test("checkMakefileScripts fails cleanly on missing Makefile or missing script", () => {
  withTempDir(dir => {
    assert.equal(checkMakefileScripts(dir).pass, false);
    writeFile(dir, "Makefile", "check:\n\tbash scripts/present.sh\n\tnode tools/missing.mjs\n");
    writeFile(dir, "scripts/present.sh", "#!/bin/sh\n");
    const res = checkMakefileScripts(dir);
    assert.equal(res.pass, false);
    assert.match(res.details.join("\n"), /tools\/missing\.mjs/);
  });
});

test("checkFrontendStrictTsComplete fails cleanly on missing file or non-empty allowlist", () => {
  withTempDir(dir => {
    assert.equal(checkFrontendStrictTsComplete(dir).pass, false);
    writeFile(dir, "scripts/frontend-api-contract-test.mjs", 'const ALLOWED_UNCHECKED_FRONTEND_JS = /** @type {const} */ (["frontend/legacy.js"]);\n');
    const res = checkFrontendStrictTsComplete(dir);
    assert.equal(res.pass, false);
    assert.match(res.details.join("\n"), /frontend\/legacy\.js/);
  });
});

test("checkWorkspaceHygiene catches missing Mutex, missing RwLock, commented lock bans, and too_many_arguments", () => {
  // Missing RwLock + too_many_arguments suppression.
  withTempDir(dir => {
    writeFile(dir, "clippy.toml", 'disallowed-types = [{ path = "std::sync::Mutex" }]\n');
    writeFile(dir, "src/lib.rs", "#[allow(clippy::too_many_arguments)]\nfn foo() {}\n");
    const res = checkWorkspaceHygiene(dir);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /std::sync::RwLock/);
    assert.match(joined, /too_many_arguments/);
  });

  // Missing Mutex (commented out) while RwLock stays active.
  withTempDir(dir => {
    writeFile(
      dir,
      "clippy.toml",
      'disallowed-types = [\n  # { path = "std::sync::Mutex" },\n  { path = "std::sync::RwLock" },\n]\n',
    );
    writeFile(dir, "src/lib.rs", "fn clean() {}\n");
    const res = checkWorkspaceHygiene(dir);
    assert.equal(res.pass, false);
    assert.match(res.details.join("\n"), /std::sync::Mutex/);
  });
});

test("checkSmtConformanceRegistry catches nested unregistered models, comment-only mentions, and ignored tests", () => {
  withTempDir(dir => {
    writeFile(dir, "tests/models/a.smt2", "(check-sat)\n");
    writeFile(dir, "tests/models/nested/b.smt2", "(check-sat)\n");
    writeFile(dir, "tests/models/c.smt2", "(check-sat)\n");
    writeFile(
      dir,
      "tests/models/expected-verdicts.tsv",
      "tests/models/a.smt2\tsat\ntests/models/c.smt2\tsat\n",
    );
    writeFile(
      dir,
      "tests/smt_conformance.rs",
      [
        '// "tests/models/nested/b.smt2"',
        "fn check_manifest() {",
        "  let anchors: &[(&str, &[(&str, &str)])] = &[",
        '    ("tests/models/a.smt2", &[("tests/smt_conformance.rs", "test_a")]),',
        '    ("tests/models/c.smt2", &[("tests/smt_conformance.rs", "test_c_ignored")]),',
        "  ];",
        "}",
        "#[test]",
        "fn test_a() {}",
        "#[test]",
        "#[ignore]",
        "fn test_c_ignored() {}",
      ].join("\n"),
    );
    const res = checkSmtConformanceRegistry(dir);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /nested\/b\.smt2.*expected-verdicts\.tsv/);
    assert.match(joined, /nested\/b\.smt2.*not registered/);
    assert.match(joined, /test_c_ignored.*missing or ignored/);
    assert.doesNotMatch(joined, /tests\/models\/a\.smt2/);
  });
});

test("checkSelectorRouting fails when a path falls through to unclassified or drops a required group", () => {
  withTempDir(dir => {
    assert.equal(checkSelectorRouting(dir).pass, false);
    writeFile(
      dir,
      "scripts/select-checks.sh",
      [
        "#!/usr/bin/env bash",
        'if [ "$3" = "tools/agent-evals/run.mjs" ]; then',
        '  echo "select-checks: all groups: unclassified path: $3" >&2',
        '  echo "contracts"',
        "  exit 0",
        "fi",
        'echo "contracts"',
      ].join("\n"),
    );
    const res = checkSelectorRouting(dir);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /tools\/agent-evals\/run\.mjs fell through to unclassified path/);
    assert.match(joined, /frontend\/app\.js selected \[contracts\], expected to include frontend/);
  });
});

test("checkPropertyShrinkerAndMutants rejects comment-only markers, ignored meta-tests, and missing files", () => {
  withTempDir(dir => {
    assert.equal(checkPropertyShrinkerAndMutants(dir).pass, false);
    writeFile(
      dir,
      "tests/property_invariants.rs",
      [
        "// trait Shrink",
        "// fn run_property",
        "#[test]",
        "#[ignore]",
        "fn shrinker_minimizes_strings_numbers_vecs_and_tuples() {}",
      ].join("\n"),
    );
    writeFile(dir, ".cargo/mutants.toml", 'examine_globs = ["src/missing.rs"]\n');
    const res = checkPropertyShrinkerAndMutants(dir);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /trait Shrink/);
    assert.match(joined, /fn run_property/);
    assert.match(joined, /shrinker_minimizes_strings_numbers_vecs_and_tuples/);
    assert.match(joined, /src\/missing\.rs/);
  });
});

test("checkTracingInstrumentFields fails on bare skip_all fields in a synthetic crate", () => {
  withTempDir(dir => {
    writeFile(
      dir,
      "crates/api/src/lib.rs",
      '#[tracing::instrument(skip_all, fields(guild_id))]\nasync fn h(guild_id: u64) {}\n',
    );
    const res = checkTracingInstrumentFields(dir);
    assert.equal(res.pass, false);
    assert.match(res.details.join("\n"), /bare field `guild_id`/);
  });
});

test("CLI runner emits valid JSON, supports --filter and --list, and fails closed on invalid input", () => {
  const jsonRun = spawnSync("node", ["tools/agent-evals/run.mjs", "--json"], {
    cwd: root,
    encoding: "utf8",
  });
  assert.equal(jsonRun.status, 0, jsonRun.stderr || jsonRun.stdout);
  const parsed = JSON.parse(jsonRun.stdout);
  assert.equal(parsed.schema, 1);
  assert.equal(parsed.failed, 0);
  assert.equal(parsed.passed, parsed.total);
  assert.ok(parsed.total >= 9);

  const filtered = spawnSync("node", ["tools/agent-evals/run.mjs", "--json", "--filter", "tracing"], {
    cwd: root,
    encoding: "utf8",
  });
  assert.equal(filtered.status, 0, filtered.stderr || filtered.stdout);
  const filteredJson = JSON.parse(filtered.stdout);
  assert.equal(filteredJson.total, 1);
  assert.equal(filteredJson.cases[0].id, "tracing-instrument-no-bare-fields");

  const listRun = spawnSync("node", ["tools/agent-evals/run.mjs", "--list"], {
    cwd: root,
    encoding: "utf8",
  });
  assert.equal(listRun.status, 0);
  assert.match(listRun.stdout, /governance\/tracing-instrument-no-bare-fields/);

  const unmatched = spawnSync("node", ["tools/agent-evals/run.mjs", "--filter", "nonexistent-eval-id"], {
    cwd: root,
    encoding: "utf8",
  });
  assert.equal(unmatched.status, 2);

  const badFlag = spawnSync("node", ["tools/agent-evals/run.mjs", "--unknown-flag"], {
    cwd: root,
    encoding: "utf8",
  });
  assert.equal(badFlag.status, 2);
});
