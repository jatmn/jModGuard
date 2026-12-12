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

test("findBareTracingInstrumentFields catches bare fields under skip_all and allows explicit bindings", () => {
  const clean = `
    // #[tracing::instrument(skip_all, fields(commented_only))]
    #[tracing::instrument(name = "api.ban", skip_all, fields(guild_id = guild_id, status = tracing::field::Empty))]
    async fn ban(guild_id: u64) {}

    #[tracing::instrument(fields(user_id))]
    async fn without_skip_all(user_id: u64) {}
  `;
  assert.deepEqual(findBareTracingInstrumentFields("crates/api/src/lib.rs", clean), []);

  const broken = `
    #[tracing::instrument(name = "api.ban", skip_all, fields(guild_id, target = body.user_id))]
    async fn ban(guild_id: u64) {}
  `;
  const found = findBareTracingInstrumentFields("crates/api/src/lib.rs", broken);
  assert.equal(found.length, 1);
  assert.match(found[0], /bare field `guild_id`/);
});

test("checkAgentsMakefileTargets catches undocumented targets while ignoring prose", () => {
  withTempDir(dir => {
    writeFile(dir, "Makefile", "verify-fast:\n\techo ok\n");
    writeFile(dir, "AGENTS.md", "Please make sure to run `make verify-fast`.\n");
    writeFile(dir, "development.md", "Run `make verify-fast` and `make does-not-exist`.\n");
    const res = checkAgentsMakefileTargets(dir);
    assert.equal(res.pass, false);
    assert.equal(res.details.length, 1);
    assert.match(res.details[0], /does-not-exist/);
  });
});

test("checkMarkdownLinks catches broken file links, bad heading anchors, and root escapes", () => {
  assert.ok(extractMarkdownAnchors("# Hello World\n## `Local` validation!\n").has("local-validation"));
  withTempDir(dir => {
    writeFile(dir, "docs/A.md", "# Title\n\nSee [B](B.md#real-heading) and [missing](NOPE.md) and [bad anchor](B.md#missing-anchor) and [escape](../../etc/passwd).\n");
    writeFile(dir, "docs/B.md", "# Real Heading\n");
    const res = checkMarkdownLinks(dir, ["docs/A.md", "docs/B.md"]);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /NOPE\.md/);
    assert.match(joined, /#missing-anchor/);
    assert.match(joined, /escapes repository root/);
  });
});

test("checkMakefileScripts fails when a referenced script is missing", () => {
  withTempDir(dir => {
    writeFile(dir, "Makefile", "check:\n\tbash scripts/present.sh\n\tnode tools/missing.mjs\n");
    writeFile(dir, "scripts/present.sh", "#!/bin/sh\n");
    const res = checkMakefileScripts(dir);
    assert.equal(res.pass, false);
    assert.match(res.details.join("\n"), /tools\/missing\.mjs/);
  });
});

test("checkFrontendStrictTsComplete fails if ALLOWED_UNCHECKED_FRONTEND_JS regains an entry", () => {
  withTempDir(dir => {
    writeFile(dir, "scripts/frontend-api-contract-test.mjs", 'const ALLOWED_UNCHECKED_FRONTEND_JS = /** @type {const} */ (["frontend/legacy.js"]);\n');
    const res = checkFrontendStrictTsComplete(dir);
    assert.equal(res.pass, false);
    assert.match(res.details.join("\n"), /frontend\/legacy\.js/);
  });
});

test("checkWorkspaceHygiene catches dropped lock bans and too_many_arguments suppressions", () => {
  withTempDir(dir => {
    writeFile(dir, "clippy.toml", 'disallowed-types = [{ path = "std::sync::Mutex" }]\n');
    writeFile(dir, "src/lib.rs", "#[allow(clippy::too_many_arguments)]\nfn foo() {}\n");
    const res = checkWorkspaceHygiene(dir);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /std::sync::RwLock/);
    assert.match(joined, /too_many_arguments/);
  });
});

test("checkSmtConformanceRegistry catches unregistered .smt2 models", () => {
  withTempDir(dir => {
    writeFile(dir, "tests/models/a.smt2", "(check-sat)\n");
    writeFile(dir, "tests/models/b.smt2", "(check-sat)\n");
    writeFile(dir, "tests/models/expected-verdicts.tsv", "tests/models/a.smt2\tsat\n");
    writeFile(dir, "tests/smt_conformance.rs", 'const MODELS: &[&str] = &["tests/models/a.smt2"];\n');
    const res = checkSmtConformanceRegistry(dir);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /b\.smt2.*expected-verdicts\.tsv/);
    assert.match(joined, /b\.smt2.*smt_conformance\.rs/);
  });
});

test("checkPropertyShrinkerAndMutants catches missing shrinker or nonexistent mutants target", () => {
  withTempDir(dir => {
    writeFile(dir, "tests/property_invariants.rs", "// empty\n");
    writeFile(dir, ".cargo/mutants.toml", 'examine_globs = ["src/missing.rs"]\n');
    const res = checkPropertyShrinkerAndMutants(dir);
    assert.equal(res.pass, false);
    const joined = res.details.join("\n");
    assert.match(joined, /trait Shrink/);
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
