#!/usr/bin/env node
// CI trust contracts. Job guards and bindings are evaluated from the workflow
// files, using the JS-compatible subset of the Actions expression language.
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

const directory = path.resolve(import.meta.dirname, "../.github/workflows");
const workflows = new Map(fs.readdirSync(directory).sort().map(file => {
  const text = fs.readFileSync(path.join(directory, file), "utf8");
  const [head, body] = text.split(/^jobs:\n/m);
  const jobs = [...body.matchAll(/^ {2}([a-z][a-z-]*):\n([\s\S]*?)(?=^ {2}[a-z][a-z-]*:\n|$(?![\s\S]))/gm)];
  return [file, { text, head, jobs: new Map(jobs.map(match => [match[1], match[2]])) }];
}));
const ci = workflows.get("ci.yml").jobs;
const publish = workflows.get("publish.yml").jobs;

function evaluate(text, { github, needs = {}, inputs = {}, vars = {} }) {
  const source = text.replace(/\bneeds\.([a-z-]+)/g, 'needs["$1"]');
  return Function("github", "needs", "inputs", "vars", "always", "cancelled", "startsWith", "contains", `return (${source});`)(
    github, needs, inputs, vars, () => true, () => false,
    (value, prefix) => value.startsWith(prefix), (value, part) => value.includes(part));
}
function binding(job, key, context) {
  const match = job.match(new RegExp(`^ +${key}: \\$\\{\\{ (.+) \\}\\}$`, "m"));
  assert.ok(match, "missing workflow binding: " + key);
  return evaluate(match[1], context);
}
function runs(job, context) {
  const guard = job.match(/^ {4}if: (?:>-\n([\s\S]*?)(?=^ {4}\S)|([^\n]+))/m);
  assert.ok(guard, "job must have an explicit guard");
  const text = (guard[1] ?? guard[2]).trim();
  // A job sees only the results it lists in needs. Without a status function,
  // Actions also skips it unless all of those succeeded.
  const listed = job.match(/^ {4}needs: \[?([^\]\n]+)/m)?.[1].split(",").map(name => name.trim()) ?? [];
  const needs = Object.fromEntries(Object.entries(context.needs ?? {})
    .map(([name, need]) => [name, listed.includes(name) ? need : { outputs: {} }]));
  const ready = /\b(?:always|cancelled)\(\)/.test(text) || listed.every(name => needs[name].result === "success");
  return ready && Boolean(evaluate(text, { ...context, needs }));
}
function stepStatus(job, name, env, cwd) {
  const step = job.match(new RegExp(`^ {6}- name: ${name}\\n([\\s\\S]*?)(?=^ {6}- |$(?![\\s\\S]))`, "m"))?.[1];
  const script = step?.match(/^ {8}run: (?:\|\n([\s\S]*)|(.+))/m);
  assert.ok(script, "missing step: " + name);
  const result = spawnSync("bash", ["-e", "-c", script[1] ?? script[2]], { cwd, env: { ...process.env, ...env } });
  assert.ifError(result.error);
  return result.status;
}

// Every write permission and secret, by job. Pull request code runs in ci.yml,
// so nothing there may be listed, and image builds must not see the signing key.
const privileges = [];
for (const [file, { text, head, jobs }] of workflows) {
  assert.match(head, /^permissions:\n/m, `${file} must limit the default token`);
  for (const [name, block] of [["default", head], ...jobs]) {
    for (const match of block.matchAll(/^ *([a-z-]+): write\b/gm)) privileges.push(`${file} ${name}: ${match[1]}`);
    for (const match of block.matchAll(/\bsecrets(?:\.(\w+)|: inherit)/g)) privileges.push(`${file} ${name}: secret ${match[1] ?? "inherit"}`);
  }
  for (const [, action] of text.matchAll(/^\s+(?:- )?uses: (\S+)/gm)) {
    assert.match(action, /^\.\/|@[0-9a-f]{40}$/, `${file} must pin ${action} to a commit`);
  }
  assert.equal(text.match(/^ +persist-credentials: false$/gm)?.length ?? 0, text.match(/uses: actions\/checkout@/g)?.length ?? 0,
    `${file} checkouts must not leave the token where repository code can read it`);
}
assert.deepEqual(privileges, [
  "publish.yml release: contents",
  "publish.yml release: pull-requests",
  "publish.yml publish-build: packages",
  "publish.yml publish-promote: packages",
  "publish.yml publish-promote: secret JMODGUARD_UPDATE_SIGNING_KEY",
  "publish.yml publish-promote: secret JMODGUARD_UPDATE_SIGNING_PASSWORD",
  "pullfrog.yml pullfrog: id-token",
  "pullfrog.yml auto-review: id-token",
  "socket.yml socket-security: issues",
  "socket.yml socket-security: secret SOCKET_SECURITY_API_KEY",
  "socket.yml socket-security: secret GITHUB_TOKEN",
  "test-cost.yml default: pull-requests",
]);

// Outsiders can start these with a privileged token. pullfrog-command-check.test.mjs
// covers Pullfrog; the test cost report must run only default-branch code.
assert.deepEqual([...workflows].filter(([, { head }]) => /^ {2}(?:pull_request_target|workflow_run|issue_comment):/m.test(head))
  .map(([file]) => file), ["pullfrog.yml", "test-cost.yml"]);
const testCost = workflows.get("test-cost.yml").jobs.get("report");
assert.doesNotMatch(testCost, /^ +(?:ref|repository):|\bhead\b/m, "the test cost report must not check out a pull request");
const repository = "jatmn/jModGuard";
const reportEdit = id => ({ github: { repository, event_name: "issue_comment", event: {
  repository: { private: false }, issue: { state: "open", pull_request: {} }, changes: { body: { from: "- [ ]" } },
  comment: { user: { id }, body: "<!-- jmodguard-test-cost -->\n- [x]" },
} } });
assert.equal(runs(testCost, reportEdit(41898282)), true, "a tick in the bot's report must refresh it");
assert.equal(runs(testCost, reportEdit(1)), false, "another user's comment must not start the report");
const socketScan = full_name => ({ github: { repository, event_name: "pull_request", event: { pull_request: { head: { repo: { full_name } } } } } });
assert.equal(runs(workflows.get("socket.yml").jobs.get("socket-security"), socketScan("fork/jModGuard")), false,
  "a fork must not reach the Socket key");

// Signing and tag moves need passing validation of the exact published source.
const [before, main, release] = ["a", "b", "c"].map(digit => digit.repeat(40));
const result = (value, outputs = {}) => ({ result: value, outputs });
const pinned = release_sha => result("success", { release_sha });
const mainPush = {
  github: { repository, event_name: "push", ref: "refs/heads/main", ref_type: "branch", sha: main, run_attempt: 1,
    event: { before, repository: { private: false }, pull_request: { base: {}, head: {} } } },
  needs: {
    "reuse-pr-ci": result("success", { reused: "false" }), ci: result("success"), release: result("success"),
    "prepare-publication": pinned(""), "release-ci": result("skipped"), "publish-build": result("success"),
  },
};
const withNeeds = needs => ({ ...mainPush, needs: { ...mainPush.needs, ...needs } });
const reused = value => result("success", { reused: value });
for (const [label, needs, allowed] of [
  ["passing validation", {}, true],
  ["failed validation", { ci: result("failure") }, false],
  ["cancelled validation", { ci: result("cancelled") }, false],
  ["skipped validation", { ci: result("skipped") }, false],
  ["validation reused from the merged PR", { ci: result("skipped"), "reuse-pr-ci": reused("true") }, true],
  ["reuse claimed by a failed job", { ci: result("skipped"), "reuse-pr-ci": result("failure", { reused: "true" }) }, false],
  ["failed validation beside reuse", { ci: result("failure"), "reuse-pr-ci": reused("true") }, false],
  ["a failed image build", { "publish-build": result("failure") }, false],
  ["no pinned source", { "prepare-publication": result("failure") }, false],
  ["a release source that passed", { "prepare-publication": pinned(release), "release-ci": result("success") }, true],
  ["a release source that failed", { "prepare-publication": pinned(release), "release-ci": result("failure") }, false],
  ["a release source that was not validated", { "prepare-publication": pinned(release) }, false],
]) {
  assert.equal(runs(publish.get("publish-promote"), withNeeds(needs)), allowed, `promotion after ${label}`);
}
assert.match(publish.get("publish-build"), /^ +JMODGUARD_PUBLISH_PHASE: build$/m, "component builds must stop before promotion");
assert.equal(runs(publish.get("publish-build"), withNeeds({ "prepare-publication": result("skipped") })), false,
  "a refused publication must not build");
assert.equal(runs(publish.get("release"), { ...mainPush, github: { ...mainPush.github, run_attempt: 2 } }), false,
  "a rerun must not create another release");
const ownerTag = { ...mainPush.github, ref: "refs/tags/v1", ref_type: "tag", actor: "jatmn", triggering_actor: "jatmn", actor_id: "12479882" };
for (const [label, github, allowed] of [
  ["the owner's tag", {}, true],
  ["another user's tag", { actor: "outsider" }, false],
  ["another user's rerun", { triggering_actor: "outsider" }, false],
  ["another account with the owner's name", { actor_id: "1" }, false],
  ["a fork", { repository: "fork/jModGuard" }, false],
  ["a pull request", { event_name: "pull_request" }, false],
]) {
  assert.equal(runs(publish.get("prepare-publication"), { ...mainPush, github: { ...ownerTag, ...github } }), allowed, `publication from ${label}`);
}

// CI must check out, diff and record the commit it was asked to validate.
const releaseCall = withNeeds({ "prepare-publication": pinned(release) });
const releaseInputs = Object.fromEntries(["source_sha", "validated_sha"].map(key => [key, binding(publish.get("release-ci"), key, releaseCall)]));
const pullRequest = { ...mainPush.github, event_name: "pull_request", event: { pull_request: { base: { sha: before }, head: { sha: release } } } };
for (const [label, github, inputs, expected] of [
  ["pull request", pullRequest, { source_sha: "", validated_sha: "" }, [main, before, release, "0"]],
  ["main push", mainPush.github, { source_sha: "", validated_sha: "" }, [main, before, main, "0"]],
  ["release source", mainPush.github, releaseInputs, [release, main, release, "1"]],
]) {
  for (const job of ["plan", "checks"]) {
    const keys = ["ref", "JMODGUARD_DIFF_BASE", "JMODGUARD_DIFF_HEAD", "JMODGUARD_REQUIRE_DESCENDANT"];
    assert.deepEqual(keys.map(key => binding(ci.get(job), key, { github, inputs })), expected, `${job} source for a ${label}`);
  }
}
for (const key of ["JMODGUARD_DIFF_BASE", "JMODGUARD_DIFF_HEAD"]) {
  const values = [...ci.get("plan").matchAll(new RegExp(`^ {10}${key}: (.+)$`, "gm"))].map(match => match[1]);
  assert.equal(values.length, 2, `selection and its evidence must both set ${key}`);
  assert.equal(values[0], values[1], `the evidence Publish reuses must record the selected ${key}`);
}
assert.equal(binding(ci.get("checks"), "JMODGUARD_AUDIT_FAIL_CLOSED", { github: { event_name: "schedule" } }), "1",
  "Nightly must fail on Cargo advisories");

// The merge gate must report every failed or missing job. GitHub counts a
// skipped required check as passing, so the gate itself must always run.
const gate = ci.get("ci");
for (const [plan, planReused, checks, passes] of [
  ["success", "", "success", true],
  ["success", "true", "skipped", true],
  ["success", "", "skipped", false],
  ["success", "", "failure", false],
  ["success", "", "cancelled", false],
  ["success", "true", "failure", false],
  ["failure", "", "skipped", false],
  ["failure", "true", "skipped", false],
]) {
  const label = `CI passed (plan ${plan}, reused '${planReused}', checks ${checks})`;
  const context = { ...mainPush, needs: { plan: result(plan, { reused: planReused }), checks: result(checks) } };
  assert.equal(runs(gate, context), true, `${label} must run`);
  const env = Object.fromEntries(["PLAN_RESULT", "PLAN_REUSED", "CHECK_RESULT"].map(key => [key, binding(gate, key, context)]));
  assert.equal(stepStatus(gate, "Require every selected job to pass", env) === 0, passes, label);
}
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "ci-workflow-"));
try {
  fs.mkdirSync(path.join(scratch, "scripts"));
  for (const script of ["ci-preflight.sh", "ci-remote-database.sh"]) fs.writeFileSync(path.join(scratch, "scripts", script), "exit 7\n");
  for (const groups of ["contracts fmt", "remote-database"]) {
    assert.equal(stepStatus(ci.get("checks"), "Run selected checks", { CHECK_GROUPS: groups, JMODGUARD_REQUIRE_DESCENDANT: "0" }, scratch), 7,
      `a failing ${groups} check must fail its job`);
  }
} finally {
  fs.rmSync(scratch, { recursive: true, force: true });
}
assert.doesNotMatch(ci.get("checks"), /continue-on-error/, "a failed check must not be ignored");
console.log("ci-workflow-test: ok");
