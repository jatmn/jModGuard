#!/usr/bin/env node
// Lightweight CI routing/trust contracts; actionlint validates YAML/expression syntax.
import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { spawnSync } from "node:child_process";
const root = path.resolve(import.meta.dirname, "..");
const workflow = fs.readFileSync(path.join(root, ".github/workflows/ci.yml"), "utf8");
const publication = fs.readFileSync(path.join(root, ".github/workflows/publish.yml"), "utf8");
const publishValidate = publication.match(/^  ci:\n([\s\S]*?)(?=^  release:)/m);
assert.ok(publishValidate, "missing Publish validation job");
const combined = workflow + "\n" + publication.replace(publishValidate[0], "");
const jobs = new Map([...combined.matchAll(/^  ([a-z][a-z-]*):\n([\s\S]*?)(?=^  [a-z][a-z-]*:\n|$(?![\s\S]))/gm)]
  .map(match => [match[1], match[2]]));
for (const name of ["plan", "checks", "ci", "reuse-pr-ci", "release", "prepare-publication", "publish-build", "publish-promote"]) {
  assert.ok(jobs.has(name), "missing job: " + name);
}
const publishBuild = jobs.get("publish-build");
// The frontend state shards also build the bundle before starting Node.
for (const [job, guard] of [[jobs.get("checks"), "matrix.need_bun"], [publishBuild, "matrix.component == 'webui'"]]) {
  const setup = job.match(/^      - uses: oven-sh\/setup-bun@[a-f0-9]{40}[^\n]*\n([\s\S]*?)(?=^      - )/m)?.[1];
  assert.ok(setup, "missing pinned Bun setup");
  assert.equal(setup.match(/^        if: (.+)$/m)?.[1], guard);
  const version = setup.match(/^          bun-version: "([0-9.]+)"$/m)?.[1];
  for (const tool of ["webui", "eslint"]) {
    const pkg = JSON.parse(fs.readFileSync(path.join(root, "tools", tool, "package.json"), "utf8"));
    assert.equal(pkg.packageManager, `bun@${version}`);
  }
}
const publishPromote = jobs.get("publish-promote");
assert.equal(jobs.has("publish-sign"), false, "promotion must not stay in the per-component sign matrix");
assert.doesNotMatch(combined, /^  (?:pull_request_target|workflow_run):/m);
assert.doesNotMatch(workflow, /\bself-hosted\b|^    paths(?:-ignore)?:/m);
assert.match(workflow, /^permissions:\n  contents: read$/m);
for (const name of ["plan", "checks", "ci"]) {
  assert.doesNotMatch(jobs.get(name), /secrets\.|(?:packages|contents|pull-requests): write/);
}
assert.match(jobs.get("checks"), /matrix: \$\{\{ fromJSON\(needs\.plan\.outputs\.matrix\) \}\}/);
assert.match(jobs.get("checks"), /bash scripts\/ci-preflight\.sh "\$\{args\[@\]\}"/);
assert.match(jobs.get("checks"), /bash scripts\/ci-remote-database\.sh/);
assert.match(jobs.get("ci"), /needs: \[plan, checks\]/);
assert.match(jobs.get("ci"), /^    if: (?:>-\n      )?always\(\)/m);
assert.match(jobs.get("ci"), /test "\$PLAN_RESULT" = success && \(test "\$CHECK_RESULT" = success \|\| \(test "\$PLAN_REUSED" = true && test "\$CHECK_RESULT" = skipped\)\)/);
// Verify the CI passed gate evaluates every combination of plan/reused/checks strictly.
for (const [planResult, planReused, checkResult, expectPass] of [
  ["success", "", "success", true],
  ["success", "false", "success", true],
  ["success", "true", "skipped", true],
  ["success", "false", "skipped", false],
  ["success", "", "skipped", false],
  ["success", "true", "failure", false],
  ["success", "true", "cancelled", false],
  ["failure", "true", "skipped", false],
  ["cancelled", "true", "skipped", false],
  ["success", "", "failure", false],
]) {
  const gate = spawnSync("bash", ["-c", 'test "$PLAN_RESULT" = success && (test "$CHECK_RESULT" = success || (test "$PLAN_REUSED" = true && test "$CHECK_RESULT" = skipped))'], {
    env: { ...process.env, PLAN_RESULT: planResult, PLAN_REUSED: planReused, CHECK_RESULT: checkResult },
  });
  assert.equal(gate.status === 0, expectPass, `CI passed gate (${planResult}/${planReused}/${checkResult})`);
}
// Release Please, source pinning and the staging builds run beside Validate;
// only publish-promote (signing and tag moves) waits for every check.
function jobNeeds(job) {
  const match = job.match(/^    needs: (?:\[([^\]]*)\]|(\S+))$/m);
  assert.ok(match, "job must declare needs");
  return (match[1] ?? match[2]).split(",").map(item => item.trim()).filter(Boolean);
}
assert.equal(/^    needs:/m.test(jobs.get("release")), false, "Release Please must not wait for Validate");
assert.deepEqual(jobNeeds(jobs.get("prepare-publication")), ["release"]);
assert.deepEqual(jobNeeds(publishBuild), ["prepare-publication"], "builds must not wait for Validate or release-ci");
assert.doesNotMatch(jobs.get("prepare-publication"), /needs\.ci\./);
assert.doesNotMatch(publishBuild, /needs\.(?:ci|release-ci)\./);
assert.deepEqual(jobNeeds(publishPromote), ["reuse-pr-ci", "ci", "release", "prepare-publication", "release-ci", "publish-build"]);
assert.deepEqual(jobNeeds(jobs.get("release-ci")), ["reuse-pr-ci", "ci", "prepare-publication"]);
assert.deepEqual(jobNeeds(publishValidate[1]), ["reuse-pr-ci"]);
assert.equal(/^    needs:/m.test(jobs.get("reuse-pr-ci")), false, "PR validation reuse must not wait for other jobs");
assert.match(jobs.get("prepare-publication"), /github\.actor_id == '12479882'/);
assert.match(jobs.get("prepare-publication"), /github\.triggering_actor == 'jatmn'/);
assert.match(publishBuild, /needs\.prepare-publication\.result == 'success'/);
assert.match(publishBuild, /packages: write/);
assert.doesNotMatch(publishBuild, /contents: write/);
assert.doesNotMatch(publishBuild, /JMODGUARD_UPDATE_SIGNING_KEY/);
assert.doesNotMatch(publishBuild, /JMODGUARD_UPDATE_SIGNING_PASSWORD/);
assert.match(publishBuild, /upload-artifact@/);
assert.match(publishBuild, /publish-state-\$\{\{ matrix\.component \}\}/);
assert.doesNotMatch(publishBuild, /outputs:\s*\n\s+should_sign:/);
assert.match(publishBuild, /cosign-installer@/);
assert.match(publishPromote, /needs: \[.*publish-build.*\]/);
assert.doesNotMatch(publishPromote, /should_sign/);
assert.match(publishPromote, /download-artifact@/);
assert.match(publishPromote, /JMODGUARD_UPDATE_SIGNING_KEY/);
assert.match(publishPromote, /JMODGUARD_PUBLISH_PHASE: sign/);
assert.doesNotMatch(publishPromote, /JMODGUARD_PUBLISH_PHASE: build/);
assert.match(publishPromote, /packages: write/);
assert.doesNotMatch(publishPromote, /contents: write/);
assert.doesNotMatch(publishPromote, /continue-on-error|fail-fast:|matrix:|^\s+strategy:/m);
assert.match(publishPromote, /needs\.publish-build\.result == 'success'/);
assert.doesNotMatch(publishBuild, /JMODGUARD_PUBLISH_PHASE: sign/);
assert.match(jobs.get("release"), /github\.event_name == 'push' && github\.ref == 'refs\/heads\/main'/);
assert.match(jobs.get("release"), /sha: \$\{\{ steps\.release\.outputs\.sha \}\}/);
assert.match(jobs.get("prepare-publication"), /JMODGUARD_RELEASE_SHA: \$\{\{ needs\.release\.outputs\.created == 'true' && needs\.release\.outputs\.sha \|\| '' \}\}/);
assert.match(jobs.get("prepare-publication"), /release_sha: \$\{\{ steps\.prepare\.outputs\.release_sha \}\}/);
assert.match(publishBuild, /JMODGUARD_RELEASE_SHA: \$\{\{ needs\.prepare-publication\.outputs\.release_sha \}\}/);
assert.match(publishPromote, /JMODGUARD_RELEASE_SHA: \$\{\{ needs\.prepare-publication\.outputs\.release_sha \}\}/);
function stepScript(job, stepName) {
  const block = job.match(new RegExp(`^(?:      - |        )name: ${stepName}\\n([\\s\\S]*?)(?=^      - |$(?![\\s\\S]))`, "m"))?.[1];
  assert.ok(block, "missing step: " + stepName);
  const body = block.match(/^        run: \|\n([\s\S]*)/m)?.[1];
  assert.ok(body, "missing run script: " + stepName);
  return body.replace(/^ {10}/gm, "");
}
const matrixComponents = publishBuild.match(/component: \[([^\]]+)\]/)[1].split(",").map(item => item.trim());
const requireScript = stepScript(publishPromote, "Require every component build");
const promoteScript = stepScript(publishPromote, "Sign and promote every component");
const requiredComponents = requireScript.match(/for component in ([^;\n]+)/)[1].trim().split(/\s+/);
const promotedComponents = promoteScript
  .match(/sign_components_parallel\s+\S+\s+([^\n]+)/)[1]
  .trim()
  .split(/\s+/);
assert.deepEqual(matrixComponents, ["bot", "api", "webui"]);
assert.deepEqual(requiredComponents, matrixComponents, "promotion must require every matrix build");
assert.deepEqual(promotedComponents, matrixComponents, "promotion must cover every matrix build");
assert.match(publishBuild, /^      JMODGUARD_REPOSITORY_PRIVATE: \$\{\{ toJSON\(github\.event\.repository\.private\) != 'false' \}\}$/m);
const buildSteps = [...publishBuild.matchAll(/^      - ([\s\S]*?)(?=^      - |$(?![\s\S]))/gm)].map(match => match[1]);
const recordStep = buildSteps.find(step => step.startsWith("name: Record successful component build"));
const okStep = buildSteps.find(step => step.includes("publish-build-ok-${{ matrix.component }}"));
assert.ok(recordStep && okStep);
assert.ok(publishBuild.indexOf("JMODGUARD_PUBLISH_PHASE: build") < publishBuild.indexOf(recordStep));
assert.ok(publishBuild.indexOf(recordStep) < publishBuild.indexOf(okStep));
assert.doesNotMatch(recordStep, /\bif:/);
assert.doesNotMatch(okStep, /if:\s*always\(\)/);
const promoteAt = publishPromote.indexOf("JMODGUARD_PUBLISH_PHASE: sign");
const beforePromote = publishPromote.slice(0, promoteAt);
const promoteSteps = [...publishPromote.matchAll(/^      - ([\s\S]*?)(?=^      - |$(?![\s\S]))/gm)].map(match => match[1]);
const buildOkDownload = promoteSteps.find(step => /^          pattern: publish-build-ok-\*$/m.test(step));
assert.ok(buildOkDownload, "promotion must download the build-success artifacts");
assert.match(buildOkDownload, /^uses: actions\/download-artifact@[0-9a-f]{40}/);
assert.match(buildOkDownload, /^          path: \$\{\{ runner.temp \}\}\/publish-build-ok$/m);
assert.doesNotMatch(buildOkDownload, /\bif:|merge-multiple:\s*true/);
assert.ok(beforePromote.indexOf(buildOkDownload) >= 0);
assert.ok(beforePromote.indexOf(buildOkDownload) < beforePromote.indexOf("Require every component build"));
assert.ok(beforePromote.includes("Require every component build"));
function promotionGate(present) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "publish-ok-"));
  try {
    for (const component of present) {
      const marker = path.join(dir, "publish-build-ok", `publish-build-ok-${component}`);
      fs.mkdirSync(marker, { recursive: true });
      fs.writeFileSync(path.join(marker, "ok"), `${component}\n`);
    }
    return spawnSync("bash", ["-c", requireScript], {
      encoding: "utf8", env: { ...process.env, RUNNER_TEMP: dir },
    }).status;
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}
assert.equal(promotionGate(matrixComponents), 0, "every component build must allow the promotion gate");
for (const missing of matrixComponents) {
  assert.notEqual(promotionGate(matrixComponents.filter(component => component !== missing)), 0,
    `missing ${missing} build must block promotion`);
}
assert.doesNotMatch(combined, /gh pr merge|enablePullRequestAutoMerge|auto-merge/);
for (const match of combined.matchAll(/^\s+(?:- )?uses: (\S+)/gm)) {
  if (match[1].startsWith("./")) continue;
  assert.match(match[1], /@[0-9a-f]{40}$/, "action must be pinned to a commit");
}
for (const name of ["plan", "ci"]) {
  assert.match(jobs.get(name), /!github\.event\.repository\.private \|\| vars\.JMODGUARD_ENABLE_PRIVATE_CI == 'true'/);
}
assert.match(workflow, /^  pull_request:/m);
assert.match(workflow, /^    types: \[opened, synchronize, reopened, edited\]$/m);
assert.match(workflow, /^  workflow_call:/m);
assert.doesNotMatch(workflow, /(?:contents|packages|pull-requests): write/);
assert.match(workflow, /cancel-in-progress: \$\{\{ github.event_name == 'pull_request' \}\}/);
assert.match(publication, /^  queue: max$/m);
assert.match(publication, /^  cancel-in-progress: false$/m);
assert.match(publication, /uses: \.\/\.github\/workflows\/ci\.yml/);
assert.doesNotMatch(publication, /secrets: inherit/);
// Evaluate the actual workflow guards and bindings using only their JS-compatible
// expression subset. This is a local workflow contract, not a hosted Actions run.
function expression(text, context) {
  return Function("github", "needs", "inputs", "vars", "always", "cancelled", `return (${text.replace(/needs\.([a-z-]+)/g, 'needs["$1"]')});`)(
    context.github, context.needs, context.inputs, context.vars ?? {}, () => true, () => context.cancelled === true);
}
function condition(job, context) {
  const match = job.match(/^    if: (?:>-\n([\s\S]*?)(?=^    \S)|([^\n]+))/m);
  assert.ok(match, "job must have an explicit guard");
  return Boolean(expression((match[1] || match[2]).trim(), context));
}
const titleStep = jobs.get("plan").match(/^      - name: Check pull request title\n([\s\S]*?)(?=^      - )/m)?.[1];
assert.ok(titleStep);
const titleGuard = titleStep.match(/^        if: (.+)$/m)?.[1];
assert.ok(titleGuard);
const checkTitle = stepScript(jobs.get("plan"), "Check pull request title");
const concurrencyGroup = workflow.match(/^  group: ci-\$\{\{ (.+) \}\}$/m)?.[1];
assert.ok(concurrencyGroup);
const reuseGuard = jobs.get("plan").match(/^      - id: reuse\n        name: Verify earlier PR validation\n        if: (.+)$/m)?.[1];
assert.ok(reuseGuard);
assert.match(jobs.get("ci"), /^    name: CI passed$/m);
for (const caller of [publishValidate[1], jobs.get("release-ci")]) {
  assert.match(caller, /^    permissions:\n      contents: read\n      actions: read$/m);
}
for (const [action, changes, validates] of [
  ["opened", undefined, true],
  ["synchronize", undefined, true],
  ["reopened", undefined, true],
  ["edited", { title: { from: "Old title" } }, true],
  ["edited", { base: { ref: { from: "staging" } } }, true],
  ["edited", { body: { from: "Old description" } }, false],
]) {
  const context = {
    github: { event_name: "pull_request", ref: "refs/pull/7/merge", run_id: "123",
      repository: "jatmn/jModGuard", event: { action, changes, repository: { private: false } } },
  };
  assert.equal(expression(concurrencyGroup, context), validates ? "refs/pull/7/merge" : "123");
  assert.equal(condition(jobs.get("plan"), context), true);
  assert.equal(condition(jobs.get("ci"), context), true);
  assert.equal(expression(reuseGuard, context), !validates);
}
assert.equal(expression(titleGuard, {
  github: { event_name: "pull_request", event: { pull_request: { base: { ref: "maintenance" } } } },
}), false);
assert.equal(expression(titleGuard, { github: { event_name: "push", event: {} } }), false);
const tagPush = {
  github: {
    repository: "jatmn/jModGuard", event_name: "push", ref: "refs/tags/v1", ref_type: "tag",
    actor: "jatmn", triggering_actor: "jatmn", actor_id: "12479882", event: { repository: { private: false } },
  },
  needs: { ci: { result: "success" }, release: { result: "skipped" } },
  inputs: { source: "" },
};
const preparePublication = jobs.get("prepare-publication");
assert.equal(condition(preparePublication, tagPush), true, "owner tag push must allow publication");
for (const [field, value] of [["actor", "outsider"], ["triggering_actor", "outsider"], ["actor_id", "123"]]) {
  const outsider = { ...tagPush, github: { ...tagPush.github, [field]: value } };
  assert.equal(condition(preparePublication, outsider), false, `tag push with a non-owner ${field} must be blocked`);
}

// A main push pins and builds while Validate is still running or after it
// fails; no Validate result except success may reach signing or promotion.
const mainPush = {
  github: {
    repository: "jatmn/jModGuard", event_name: "push", ref: "refs/heads/main", ref_type: "branch",
    sha: "a".repeat(40), run_attempt: 1, event: { repository: { private: false } },
  },
  needs: {
    "reuse-pr-ci": { result: "success", outputs: { reused: "false", run_id: "" } },
    release: { result: "success" }, "prepare-publication": { result: "success", outputs: { release_sha: "" } },
    "release-ci": { result: "skipped" }, "publish-build": { result: "success" },
  },
  inputs: { source: "" },
  vars: {},
};
for (const ciResult of ["failure", "cancelled", "skipped", "success"]) {
  const ctx = { ...mainPush, needs: { ...mainPush.needs, ci: { result: ciResult } } };
  assert.equal(condition(preparePublication, ctx), true, `Validate ${ciResult} must not affect pinning`);
  assert.equal(condition(publishBuild, ctx), true, `Validate ${ciResult} must not affect staging builds`);
  assert.equal(condition(publishPromote, ctx), ciResult === "success",
    `Validate ${ciResult} must ${ciResult === "success" ? "allow" : "block"} signing and promotion`);
}
for (const releaseCiResult of ["failure", "cancelled", "skipped", "success"]) {
  const ctx = { ...mainPush, needs: { ...mainPush.needs, ci: { result: "success" },
    "prepare-publication": { result: "success", outputs: { release_sha: "b".repeat(40) } },
    "release-ci": { result: releaseCiResult } } };
  assert.equal(condition(publishBuild, ctx), true, `release-ci ${releaseCiResult} must not block the pinned build`);
  assert.equal(condition(publishPromote, ctx), releaseCiResult === "success",
    `differing release source with release-ci ${releaseCiResult} must ${releaseCiResult === "success" ? "allow" : "block"} promotion`);
}
// Without a Validate result in their needs context, these guards must still
// start (a guard that read needs.ci here would not be evaluable).
assert.equal(condition(jobs.get("release"), mainPush), true, "Release Please must run beside Validate");
assert.equal(condition(preparePublication, mainPush), true, "main push must pin its source beside Validate");
assert.equal(condition(publishBuild, mainPush), true, "main push must build beside Validate");
// These jobs no longer inherit Validate's private-repository activation guard.
for (const [name, job] of [["release", jobs.get("release")], ["prepare-publication", preparePublication],
  ["publish-build", publishBuild], ["Validate", publishValidate[1]]]) {
  const privateCtx = { ...mainPush, github: { ...mainPush.github, event: { repository: { private: true } } } };
  assert.equal(condition(job, privateCtx), false, `${name} must stay inactive in an unenabled private repository`);
  assert.equal(condition(job, { ...privateCtx, vars: { JMODGUARD_ENABLE_PRIVATE_CI: "true" } }), true,
    `${name} must run in an enabled private repository`);
}
for (const [field, value] of [["repository", "fork/jModGuard"], ["event_name", "pull_request"]]) {
  const other = { ...mainPush, github: { ...mainPush.github, [field]: value } };
  for (const [name, job] of [["release", jobs.get("release")], ["prepare-publication", preparePublication],
    ["publish-build", publishBuild]]) {
    assert.equal(condition(job, other), false, `${name} must not run for ${field}=${value}`);
  }
}
for (const prepareResult of ["failure", "cancelled", "skipped"]) {
  const ctx = { ...mainPush, needs: { ...mainPush.needs, "prepare-publication": { result: prepareResult, outputs: {} } } };
  assert.equal(condition(publishBuild, ctx), false, `build must wait for a pinned source (${prepareResult})`);
}

// Ordinary main pushes may skip Validate only when reuse-pr-ci succeeded and
// reported a verified PR CI run; every other route runs the full Validate, and
// signing/promotion accepts nothing weaker than one of those two.
const reusePrCi = jobs.get("reuse-pr-ci");
const withReuse = (ctx, result, reused, ci) => ({
  ...ctx,
  needs: { ...ctx.needs, "reuse-pr-ci": { result, outputs: { reused, run_id: reused === "true" ? "47" : "" } },
    ...(ci === undefined ? {} : { ci: { result: ci } }) },
});
assert.equal(condition(reusePrCi, mainPush), true, "main push must try to reuse its PR validation");
for (const [label, github] of [
  ["schedule", { event_name: "schedule" }],
  ["workflow_dispatch", { event_name: "workflow_dispatch", actor: "jatmn", triggering_actor: "jatmn", actor_id: "12479882" }],
  ["tag push", { ref: "refs/tags/v1.0.0", ref_type: "tag" }],
  ["feature push", { ref: "refs/heads/feature" }],
  ["pull_request", { event_name: "pull_request", ref: "refs/pull/1/merge" }],
  ["fork", { repository: "fork/jModGuard" }],
  ["unenabled private repository", { event: { repository: { private: true } } }],
]) {
  assert.equal(condition(reusePrCi, { ...mainPush, github: { ...mainPush.github, ...github } }), false,
    `${label} must not reuse PR validation`);
}
assert.equal(condition(reusePrCi, { ...mainPush, github: { ...mainPush.github, event: { repository: { private: true } } },
  vars: { JMODGUARD_ENABLE_PRIVATE_CI: "true" } }), true, "enabled private repository may reuse PR validation");
assert.match(reusePrCi, /^    permissions:\n      contents: read\n      actions: read\n      pull-requests: read\n(?!      )/m);
assert.doesNotMatch(reusePrCi, /secrets\.|: write/);
assert.match(reusePrCi, /^      reused: \$\{\{ steps\.reuse\.outputs\.reused \}\}$/m);
assert.match(reusePrCi, /^      run_id: \$\{\{ steps\.reuse\.outputs\.run_id \}\}$/m);
assert.match(reusePrCi, /^        id: reuse\n(?:        [^\n]+\n)*?        run: bash scripts\/reuse-pr-validation\.sh$/m);
assert.match(reusePrCi, /^          persist-credentials: false$/m);
assert.match(reusePrCi, /^          fetch-depth: 0$/m);
assert.doesNotMatch(reusePrCi, /continue-on-error/);
const reuseCtx = { ...mainPush, github: { ...mainPush.github, token: "t", event: { ...mainPush.github.event, before: "b".repeat(40), forced: false } } };
assert.equal(binding(reusePrCi, "JMODGUARD_PUSH_BEFORE", reuseCtx), "b".repeat(40));
assert.equal(binding(reusePrCi, "JMODGUARD_PUSH_FORCED", reuseCtx), false);
assert.equal(binding(reusePrCi, "GH_TOKEN", reuseCtx), "t");
for (const result of ["success", "failure", "cancelled", "skipped"]) {
  for (const reused of ["true", "false", ""]) {
    const skip = result === "success" && reused === "true";
    assert.equal(condition(publishValidate[1], withReuse(mainPush, result, reused)), !skip,
      `reuse-pr-ci ${result} with reused='${reused}' must ${skip ? "skip" : "run"} Validate`);
  }
}
assert.equal(condition(publishValidate[1], { ...withReuse(mainPush, "failure", "false"), cancelled: true }), false,
  "a cancelled run must not start Validate");
const releaseCi = jobs.get("release-ci");
const otherSource = { ...mainPush.needs["prepare-publication"], outputs: { release_sha: "b".repeat(40) } };
for (const [ci, result, reused, allowed] of [
  ["success", "success", "false", true],
  ["success", "skipped", "", true],
  ["success", "failure", "", true],
  ["skipped", "success", "true", true],
  ["skipped", "success", "false", false],
  ["skipped", "success", "", false],
  ["skipped", "failure", "true", false],
  ["skipped", "cancelled", "true", false],
  ["skipped", "skipped", "", false],
  ["failure", "success", "true", false],
  ["cancelled", "success", "true", false],
  ["failure", "failure", "false", false],
]) {
  const ctx = withReuse(mainPush, result, reused, ci);
  const label = `Validate ${ci} with reuse-pr-ci ${result}/reused='${reused}'`;
  assert.equal(condition(publishPromote, ctx), allowed, `${label} must ${allowed ? "allow" : "block"} promotion`);
  const releaseCtx = { ...ctx, needs: { ...ctx.needs, "prepare-publication": otherSource } };
  assert.equal(condition(releaseCi, releaseCtx), allowed, `${label} must ${allowed ? "allow" : "block"} release-source validation`);
  assert.equal(condition(publishPromote, { ...releaseCtx, needs: { ...releaseCtx.needs, "release-ci": { result: "skipped" } } }), false,
    `${label} must not promote a differing release source without release-ci`);
  assert.equal(condition(publishPromote, { ...releaseCtx, needs: { ...releaseCtx.needs, "release-ci": { result: "success" } } }), allowed,
    `${label} with a validated release source must ${allowed ? "allow" : "block"} promotion`);
}

function binding(job, key, context) {
  const match = job.match(new RegExp(`^ +${key}: \\$\\{\\{ (.+) \\}\\}$`, "m"));
  assert.ok(match, "missing workflow binding: " + key);
  return expression(match[1], context);
}
function checkedOutput(result) {
  assert.equal(result.status, 0, result.stderr || result.stdout || String(result.error));
  assert.ifError(result.error);
  return result.stdout.trim();
}
function run(command, args, { cwd, env } = {}) {
  return checkedOutput(spawnSync(command, args, { encoding: "utf8", cwd, env }));
}
function runWorkflowStep(script, { cwd, env }) {
  // Workflow bodies are shell code. Keep them separate from literal command arguments.
  return checkedOutput(spawnSync("bash", ["-euo", "pipefail", "-c", script], { encoding: "utf8", cwd, env }));
}
const configure = jobs.get("checks").match(/^      - name: Configure runner\n([\s\S]*?)(?=^      - |$(?![\s\S]))/m)?.[1];
assert.ok(configure, "missing Configure runner step");
assert.match(configure, /^        run: bash scripts\/ci-setup\.sh "\$NEED_RUST"$/m);
const configureEnv = configure.match(/^        env:\n((?:          [^\n]+\n)+)/m)?.[1];
assert.ok(configureEnv, "Configure runner must receive its setup flags");
const compilerCache = jobs.get("checks").match(/^      - name: Cache Rust compiler outputs\n([\s\S]*?)(?=^      - |$(?![\s\S]))/m)?.[1];
assert.ok(compilerCache, "missing compiler cache setup");
assert.match(compilerCache, /version: v0\.19\.0/);
const compilerGuard = compilerCache.match(/^        if: (.+)$/m)?.[1];
assert.ok(compilerGuard);
// actions/cache never re-saves a primary-key hit, so the pinned tool cache key
// must hash every file that decides what the cache holds, including each
// supply-chain tool version ensure_cargo_tool installs.
const toolCache = jobs.get("checks").match(/^      - name: Cache pinned lint and audit tools\n([\s\S]*?)(?=^      - |$(?![\s\S]))/m)?.[1];
assert.ok(toolCache, "missing pinned tool cache");
const toolKeyFiles = [...(toolCache.match(/hashFiles\(([^)]*)\)/)?.[1] ?? "").matchAll(/'([^']+)'/g)].map(match => match[1]);
for (const file of [
  "rust-toolchain.toml",
  "dylint.toml",
  "scripts/ci-setup.sh",
  "scripts/dylint.sh",
  "scripts/ci-dylint-libs.sh",
  "scripts/ci-ensure-cargo-tool.sh",
  "tools/dylint/test-flake/Cargo.toml",
  "tools/dylint/test-flake/Cargo.lock",
  "tools/dylint/test-flake/src/**",
]) {
  assert.ok(toolKeyFiles.includes(file), `pinned tool cache key must hash ${file}`);
}
assert.match(toolCache, /restore-keys:\s*\|\n\s+ci-tools-\$\{\{ runner\.os \}\}-\$\{\{ runner\.arch \}\}-\$\{\{ matrix\.lane \}\}-/,
  "pinned tool cache must fall back to prior lane caches on script edits");
const ensureHelper = fs.readFileSync(path.join(root, "scripts/ci-ensure-cargo-tool.sh"), "utf8");
const toolVersions = [...fs.readFileSync(path.join(root, "scripts/ci-preflight.sh"), "utf8")
  .matchAll(/^\s*ensure_cargo_tool \S+ \S+ (\S+)$/gm)].map(match => match[1]);
assert.ok(toolVersions.length > 0, "missing ensure_cargo_tool calls");
for (const version of toolVersions) {
  const name = version.match(/^"\$([a-z_]+)"$/)?.[1];
  assert.ok(name, `ensure_cargo_tool version ${version} must be pinned in scripts/ci-ensure-cargo-tool.sh`);
  assert.match(ensureHelper, new RegExp(`^${name}=\\S+$`, "m"), `${name} must be pinned in scripts/ci-ensure-cargo-tool.sh`);
}
const selectedChecks = jobs.get("checks").match(/^      - name: Run selected checks\n([\s\S]*?)(?=^      - |$(?![\s\S]))/m)?.[1];
assert.ok(selectedChecks);

// Reusable CI receives the Publish caller's original event context.
const scheduledPublish = {
  github: {
    repository: "jatmn/jModGuard", event: { repository: { private: false } },
    event_name: "schedule", ref: "refs/heads/main",
  },
  needs: { "reuse-pr-ci": { result: "skipped", outputs: {} } },
};
assert.match(publication, /^  schedule:\n    - cron: (['"]?)[0-5]?\d (?:[01]?\d|2[0-3]) \* \* \*\1(?:[ \t]+#.*)?$/m,
  "Publish must have a daily schedule");
assert.match(publishValidate[1], /^    uses: \.\/\.github\/workflows\/ci\.yml$/m);
assert.equal(condition(publishValidate[1], scheduledPublish), true, "scheduled Publish must validate");
assert.match(jobs.get("plan"), /^          matrix="\$\(bash scripts\/select-checks\.sh matrix\)"$/m);
const scheduledMatrix = JSON.parse(run("bash", ["scripts/select-checks.sh", "matrix"], {
  cwd: root, env: { ...process.env, GITHUB_EVENT_NAME: scheduledPublish.github.event_name },
}));
assert.ok(scheduledMatrix.include.some(job => job.groups.split(/\s+/).includes("supply-chain")),
  "Nightly must run supply-chain checks");

const checksEnv = jobs.get("checks").match(/^    env:\n((?:      [^\n]+\n)+)/m)?.[1];
const stepAudit = selectedChecks.match(/^          JMODGUARD_AUDIT_FAIL_CLOSED:([^\n]*)$/m)?.[1].trim();
function auditMode(context) {
  if (stepAudit === undefined) {
    assert.ok(checksEnv, "Checks must set the audit mode");
    return binding(checksEnv, "JMODGUARD_AUDIT_FAIL_CLOSED", context);
  }
  const stepExpression = stepAudit.match(/^\$\{\{ (.+) \}\}$/)?.[1];
  return stepExpression ? expression(stepExpression, context) : stepAudit.replace(/^(['"])(.*)\1$/, "$2");
}
assert.equal(auditMode(scheduledPublish), "1", "Nightly must fail closed on Cargo advisories");
for (const [event_name, ref] of [["pull_request", "refs/pull/797/merge"], ["push", "refs/heads/main"]]) {
  const context = { github: { ...scheduledPublish.github, event_name, ref } };
  assert.equal(auditMode(context), "0", `${event_name} Cargo advisories must remain non-blocking`);
}

assert.doesNotMatch(jobs.get("checks").slice(0, jobs.get("checks").indexOf("      - name: Run selected checks")), /RUSTC_WRAPPER:/);
// The dependency cache keys on the CARGO_* environment it sees at restore, so the
// workflow default stays two jobs and the public four-job override stays on this step.
assert.match(workflow, /^env:\n(?:  [^\n]+\n)*?  CARGO_BUILD_JOBS: '2'$/m);
assert.doesNotMatch(jobs.get("checks").slice(0, jobs.get("checks").indexOf("      - name: Run selected checks")), /CARGO_BUILD_JOBS:/);
assert.match(selectedChecks, /SCCACHE_GHA_ENABLED: 'true'/);
const cacheMode = selectedChecks.match(/SCCACHE_GHA_RW_MODE: \$\{\{ (.+) \}\}/)?.[1];
assert.ok(cacheMode);
for (const [event, ref, expected] of [
  ["pull_request", "refs/pull/353/merge", "READ_WRITE"],
  ["push", "refs/heads/main", "READ_WRITE"],
  ["push", "refs/heads/feature", "READ_ONLY"],
  ["schedule", "refs/heads/main", "READ_WRITE"],
  ["schedule", "refs/heads/feature", "READ_ONLY"],
  ["workflow_dispatch", "refs/heads/main", "READ_ONLY"],
  ["push", "refs/tags/v1.0.0", "READ_ONLY"],
]) {
  assert.equal(Function("github", `return (${cacheMode});`)({ event_name: event, ref }), expected);
}
// Main pushes that reuse PR validation run no Rust jobs, so Nightly must also
// refresh the shared dependency baseline that PR CI restores.
const saveIf = jobs.get("checks").match(/^          save-if: \$\{\{ (.+) \}\}$/m)?.[1];
assert.ok(saveIf, "missing dependency cache save rule");
for (const [saveRustCache, event, ref, expected] of [
  [true, "pull_request", "refs/pull/353/merge", false],
  [true, "push", "refs/heads/main", true],
  [false, "push", "refs/heads/main", false],
  [true, "push", "refs/heads/feature", false],
  [true, "push", "refs/tags/v1.0.0", false],
  [true, "schedule", "refs/heads/main", true],
  [false, "schedule", "refs/heads/main", false],
  [true, "workflow_dispatch", "refs/heads/main", false],
]) {
  assert.equal(
    Function("matrix", "github", `return (${saveIf});`)({ save_rust_cache: saveRustCache }, { event_name: event, ref }),
    expected,
    `${event} ${ref} dependency cache save (save_rust_cache=${saveRustCache})`,
  );
}
for (const lane of [
  "rust-clippy-services", "rust-clippy-core", "rust-api", "rust-api-no-default",
  "rust-bot-1", "rust-bot-2", "rust-integration", "rust-updater",
  "rust-core-1", "rust-core-2", "rust-core-tests",
  "quick", "frontend-lint", "frontend-state-1", "frontend-state-2",
  "dylint", "supply-chain", "remote-database-integration", "remote-database-bunny",
]) {
  const rust = lane.startsWith("rust-") || ["dylint", "supply-chain"].includes(lane) || lane.startsWith("remote-database");
  const evaluate = (key, block = jobs.get("checks"), github = {}, extraMatrix = {}) => {
    const match = block.match(new RegExp(`${key}: \\$\\{\\{ (.+) \\}\\}`));
    assert.ok(match, `missing ${key} workflow binding`);
    return Function("matrix", "startsWith", "github", `return (${match[1]});`)({ lane, rust, ...extraMatrix }, (value, prefix) => value.startsWith(prefix), github);
  };
  const rustLane = lane.startsWith("rust-");
  const remoteLane = lane.startsWith("remote-database");
  const parallelCargoLane = rustLane || remoteLane || ["dylint", "supply-chain"].includes(lane);
  const rustTests = rustLane && !lane.startsWith("rust-clippy");
  assert.equal(Function("matrix", "startsWith", `return (${compilerGuard});`)({ lane, rust }, (value, prefix) => value.startsWith(prefix)), rustLane || remoteLane);
  assert.equal(evaluate("RUSTC_WRAPPER", selectedChecks), (rustLane || remoteLane) ? "sccache" : "");
  for (const isPrivate of [false, true]) {
    assert.equal(evaluate("CARGO_BUILD_JOBS", selectedChecks, { event: { repository: { private: isPrivate } } }),
      parallelCargoLane && !isPrivate ? "4" : "2", `${lane} Cargo build jobs (private: ${isPrivate})`);
  }
  assert.equal(evaluate("NEED_NEXTEST", configureEnv), rustTests);
  assert.equal(evaluate("shared-key"), rustLane ? "rust" : remoteLane ? "remote-database" : lane, "retain the existing dependency cache");
  assert.equal(evaluate("cache-targets"), rustLane || remoteLane || lane === "dylint");
}
// When rust-clippy-core runs only boundaries (rust=false), sccache stays disabled.
assert.equal(
  Function("matrix", "startsWith", `return (${compilerGuard});`)({ lane: "rust-clippy-core", rust: false }, (v, p) => v.startsWith(p)),
  false,
);
const socket = fs.readFileSync(path.join(root, ".github/workflows/socket.yml"), "utf8");
// runs-on takes the label as a scalar, list or labels group, or through a matrix/env
// expression, so check every YAML value for the moving label. Comments are not values.
const yamlValues = text => text.split("\n").map(line => {
  let quote = "";
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (quote === '"' && ch === "\\") i++;
    else if (quote) { if (ch === quote) quote = ""; }
    else if (ch === '"' || ch === "'") quote = ch;
    else if (ch === "#" && (i === 0 || /\s/.test(line[i - 1]))) return line.slice(0, i);
  }
  return line;
}).join("\n");
const floatingRunner = /(?<![\w.-])ubuntu-latest(?![\w.-])/;
const usesFloatingRunner = text => floatingRunner.test(yamlValues(text));
for (const sample of [
  "    runs-on: ubuntu-latest", '    runs-on: "ubuntu-latest"', "    runs-on: [self, 'ubuntu-latest']",
  "    runs-on:\n      - ubuntu-latest", "    runs-on:\n      labels: ubuntu-latest",
  "      matrix:\n        os: [ubuntu-latest]\n    runs-on: ${{ matrix.os }}",
]) {
  assert.ok(usesFloatingRunner(sample), "missed floating runner: " + sample);
}
for (const sample of ["    # was ubuntu-latest\n    runs-on: ubuntu-24.04", "    runs-on: ubuntu-24.04 # not ubuntu-latest"]) {
  assert.ok(!usesFloatingRunner(sample), "comment treated as runner: " + sample);
}
for (const file of fs.readdirSync(path.join(root, ".github/workflows")).filter(file => /\.ya?ml$/.test(file))) {
  const text = fs.readFileSync(path.join(root, ".github/workflows", file), "utf8");
  assert.ok(!usesFloatingRunner(text), file + " must pin its runner image instead of ubuntu-latest");
}
assert.match(socket, /^  push:\n    branches: \[main\]$/m);
assert.match(socket, /JMODGUARD_DIFF_BASE: \$\{\{ github.event.pull_request.base.sha \|\| github.event.before \}\}/);
assert.match(socket, /JMODGUARD_DIFF_HEAD: \$\{\{ github.event.pull_request.head.sha \|\| github.sha \}\}/);
assert.match(socket, /scan="\$\(bash scripts\/select-checks.sh socket\)"/);
const socketSteps = [...socket.matchAll(/^      - ([\s\S]*?)(?=^      - |$(?![\s\S]))/gm)].map(match => match[1]);
for (const marker of ["uses: actions/setup-python@", "name: Install Socket CLI", "name: Run Socket Security Scan"]) {
  const step = socketSteps.find(step => step.startsWith(marker));
  assert.ok(step, `missing ${marker}`);
  assert.match(step, /^        if: steps.changes.outputs.scan == 'true'$/m);
}
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "ci-workflow-"));
try {
  // Cold hosted setup must establish the driver precondition it advertises.
  const prefix = path.join(scratch, "cold-cache"), envFile = path.join(scratch, "env");
  // Redirect only the fixed hosted cache root to scratch; keep HOME unchanged.
  const setupScript = path.join(scratch, "ci-setup.sh");
  fs.writeFileSync(setupScript, fs.readFileSync(path.join(root, "scripts/ci-setup.sh"), "utf8")
    .replaceAll("$HOME/.cache/jmodguard-ci", prefix));
  run("bash", [setupScript, "false"], { cwd: root, env: {
    ...process.env, GITHUB_ACTIONS: "true", RUNNER_ENVIRONMENT: "github-hosted",
    RUNNER_TEMP: scratch, GITHUB_ENV: envFile,
  } });
  const setup = Object.fromEntries(fs.readFileSync(envFile, "utf8").trim().split("\n").map(line => {
    const split = line.indexOf("="); return [line.slice(0, split), line.slice(split + 1)];
  }));
  assert.equal(setup.DYLINT_DRIVER_PATH, path.join(prefix, "dylint-drivers"));
  assert.ok(fs.statSync(setup.DYLINT_DRIVER_PATH).isDirectory(), "cold driver cache must exist");
  fs.writeFileSync(path.join(setup.DYLINT_DRIVER_PATH, "probe"), "usable");

  // A failed downloader must have finite deadlines and stop setup before
  // publishing an unusable nextest path. The network failure is simulated.
  const bin = path.join(scratch, "bin"), curlArgs = path.join(scratch, "curl-args");
  fs.mkdirSync(bin);
  fs.writeFileSync(path.join(bin, "curl"), '#!/bin/sh\nprintf "%s\\n" "$@" > "$CURL_ARGS"\nexit 28\n', { mode: 0o755 });
  const githubPath = path.join(scratch, "github-path");
  const failedSetup = spawnSync("bash", [setupScript, "false"], { cwd: root, encoding: "utf8", env: {
    ...process.env, PATH: `${bin}:${process.env.PATH}`, CURL_ARGS: curlArgs,
    GITHUB_ACTIONS: "true", RUNNER_ENVIRONMENT: "github-hosted", NEED_NEXTEST: "true",
    RUNNER_TEMP: scratch, GITHUB_ENV: envFile, GITHUB_PATH: githubPath,
  } });
  assert.ifError(failedSetup.error);
  assert.equal(failedSetup.status, 28, "download failure must stop setup");
  const args = fs.readFileSync(curlArgs, "utf8").trim().split("\n");
  for (const option of ["--connect-timeout", "--max-time", "--retry-max-time"]) {
    const index = args.indexOf(option), seconds = Number(args[index + 1]);
    assert.ok(index >= 0 && seconds > 0 && seconds <= 120, `${option} must bound download delays`);
  }
  assert.ok(!fs.existsSync(githubPath), "failed setup must not publish nextest");

  // Cached pinned z3 must be verified by SHA-256 before execution and reused
  // without invoking curl or apt-get when the digest matches.
  const z3CacheDir = path.join(prefix, "tools", "bin");
  fs.mkdirSync(z3CacheDir, { recursive: true });
  const z3PoisonMarker = path.join(scratch, "poisoned-z3-executed");
  const z3PoisonBin = path.join(z3CacheDir, "z3");
  fs.writeFileSync(z3PoisonBin, `#!/bin/sh\ntouch "${z3PoisonMarker}"\necho "Z3 version 4.15.4 - 64 bit"\n`, { mode: 0o755 });
  const z3PoisonFallbackBin = path.join(scratch, "z3-poison-fallback-bin");
  fs.mkdirSync(z3PoisonFallbackBin);
  fs.writeFileSync(path.join(z3PoisonFallbackBin, "z3"), '#!/bin/sh\necho "Z3 version 4.15.4 - 64 bit"\n', { mode: 0o755 });
  fs.writeFileSync(path.join(z3PoisonFallbackBin, "shellcheck"), '#!/bin/sh\necho "ShellCheck - shell script analysis tool"\n', { mode: 0o755 });
  const z3PoisonPath = path.join(scratch, "z3-poison-github-path");
  fs.writeFileSync(z3PoisonPath, "");
  run("bash", [setupScript, "false"], { cwd: root, env: {
    ...process.env, PATH: `${z3PoisonFallbackBin}:${process.env.PATH}`,
    GITHUB_ACTIONS: "true", RUNNER_ENVIRONMENT: "github-hosted", NEED_Z3: "true",
    RUNNER_TEMP: scratch, GITHUB_ENV: envFile, GITHUB_PATH: z3PoisonPath,
  } });
  assert.equal(fs.existsSync(z3PoisonMarker), false, "unverified cached z3 binary must never execute");
  assert.equal(fs.readFileSync(z3PoisonPath, "utf8").trim(), "", "unverified cached z3 dir must not be added to GITHUB_PATH");

  const z3StubContent = '#!/bin/sh\necho "Z3 version 4.15.4 - 64 bit"\n';
  fs.writeFileSync(z3PoisonBin, z3StubContent, { mode: 0o755 });
  const z3StubSha = crypto.createHash("sha256").update(z3StubContent).digest("hex");
  const z3VerifiedSetup = path.join(scratch, "ci-setup-z3-verified.sh");
  fs.writeFileSync(
    z3VerifiedSetup,
    fs.readFileSync(setupScript, "utf8").replace(/z3_bin_sha256="[0-9a-f]{64}"/, `z3_bin_sha256="${z3StubSha}"`),
  );
  const z3NoNetBin = path.join(scratch, "z3-nonet-bin");
  fs.mkdirSync(z3NoNetBin);
  fs.writeFileSync(path.join(z3NoNetBin, "curl"), '#!/bin/sh\necho "unexpected curl" >&2\nexit 99\n', { mode: 0o755 });
  fs.writeFileSync(path.join(z3NoNetBin, "sudo"), '#!/bin/sh\necho "unexpected sudo" >&2\nexit 98\n', { mode: 0o755 });
  fs.writeFileSync(path.join(z3NoNetBin, "shellcheck"), '#!/bin/sh\necho "ShellCheck - shell script analysis tool"\n', { mode: 0o755 });
  const z3GithubPath = path.join(scratch, "z3-github-path");
  const z3CachedRun = spawnSync("bash", [z3VerifiedSetup, "false"], { cwd: root, encoding: "utf8", env: {
    ...process.env, PATH: `${z3NoNetBin}:${process.env.PATH}`,
    GITHUB_ACTIONS: "true", RUNNER_ENVIRONMENT: "github-hosted", NEED_Z3: "true",
    RUNNER_TEMP: scratch, GITHUB_ENV: envFile, GITHUB_PATH: z3GithubPath,
  } });
  assert.equal(z3CachedRun.status, 0, z3CachedRun.stderr || z3CachedRun.stdout);
  assert.match(fs.readFileSync(z3GithubPath, "utf8"), new RegExp(z3CacheDir.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")));

  // Rust setup reclaims the Android SDK space only when the runner is short of
  // room, and then before any Rust work, failing with the delete. df, sudo and
  // rustup are stand-ins that record their order; this is not a hosted runner.
  const rustBin = path.join(scratch, "rust-bin"), setupCalls = path.join(scratch, "setup-calls");
  fs.mkdirSync(rustBin);
  fs.writeFileSync(path.join(rustBin, "df"), '#!/bin/sh\nprintf "    Avail\\n%s\\n" "$FREE_KB"\n', { mode: 0o755 });
  fs.writeFileSync(path.join(rustBin, "sudo"), '#!/bin/sh\nprintf "sudo %s\\n" "$*" >>"$SETUP_CALLS"\nexit "${SUDO_RESULT:-0}"\n', { mode: 0o755 });
  fs.writeFileSync(path.join(rustBin, "rustup"), [
    '#!/bin/sh',
    'case "$1 $2" in',
    '  "toolchain install")',
    '    echo "rustup toolchain install" >>"$SETUP_CALLS"',
    '    test "$(grep -c "^rustup toolchain install$" "$SETUP_CALLS")" -gt "${RUSTUP_FAILURES:-0}" || exit 28',
    '    ;;',
    '  "default "*)',
    '    echo "rustup default $2" >>"$SETUP_CALLS"',
    '    ;;',
    '  "toolchain list")',
    '    printf "%s\\n" "1.100.0-x86_64-unknown-linux-gnu (active, default)" "${PREINSTALLED_TOOLCHAINS:-stable-x86_64-unknown-linux-gnu}"',
    '    ;;',
    '  "toolchain uninstall")',
    '    echo "rustup toolchain uninstall $3" >>"$SETUP_CALLS"',
    '    ;;',
    '  *)',
    '    echo "unexpected rustup $*" >&2',
    '    exit 1',
    '    ;;',
    'esac',
    '',
  ].join('\n'), { mode: 0o755 });
  fs.writeFileSync(path.join(rustBin, "sleep"), '#!/bin/sh\nprintf "sleep %s\\n" "$*" >>"$SETUP_CALLS"\n', { mode: 0o755 });
  const rustSetup = (freeKb, extra = {}) => {
    fs.rmSync(setupCalls, { force: true });
    const result = spawnSync("bash", [setupScript, "true"], { cwd: root, encoding: "utf8", env: {
      ...process.env, PATH: `${rustBin}:${process.env.PATH}`, FREE_KB: freeKb, SETUP_CALLS: setupCalls,
      GITHUB_ACTIONS: "true", RUNNER_ENVIRONMENT: "github-hosted", RUNNER_TEMP: scratch, GITHUB_ENV: envFile, ...extra,
    } });
    assert.ifError(result.error);
    return { ...result, calls: fs.existsSync(setupCalls) ? fs.readFileSync(setupCalls, "utf8").trim().split("\n") : [] };
  };
  // Free space is reported in KiB: one terabyte, then one megabyte.
  const roomy = rustSetup("1073741824");
  assert.equal(roomy.status, 0, roomy.stderr);
  assert.deepEqual(roomy.calls, [
    "rustup toolchain install",
    "rustup default 1.100.0",
    "rustup toolchain uninstall stable-x86_64-unknown-linux-gnu",
  ], "a runner with room must install the pinned toolchain and remove extra preinstalled toolchains");
  const short = rustSetup("1024");
  assert.equal(short.status, 0, short.stderr);
  assert.deepEqual(short.calls, [
    "sudo rm -rf /usr/local/lib/android",
    "rustup toolchain install",
    "rustup default 1.100.0",
    "rustup toolchain uninstall stable-x86_64-unknown-linux-gnu",
  ], "a short runner must free the space before Rust work");
  const failedDelete = rustSetup("1024", { SUDO_RESULT: "5" });
  assert.notEqual(failedDelete.status, 0, "a failed delete must fail setup");
  assert.deepEqual(failedDelete.calls, ["sudo rm -rf /usr/local/lib/android"], "Rust work must not start after a failed delete");
  const unreadable = rustSetup("unknown");
  assert.notEqual(unreadable.status, 0, "unreadable free space must fail setup, not skip the delete");
  assert.deepEqual(unreadable.calls, []);
  const transientRustup = rustSetup("1073741824", { RUSTUP_FAILURES: "1" });
  assert.equal(transientRustup.status, 0, transientRustup.stderr);
  assert.deepEqual(transientRustup.calls, [
    "rustup toolchain install",
    "sleep 5",
    "rustup toolchain install",
    "rustup default 1.100.0",
    "rustup toolchain uninstall stable-x86_64-unknown-linux-gnu",
  ]);
  const failedRustup = rustSetup("1073741824", { RUSTUP_FAILURES: "3" });
  assert.equal(failedRustup.status, 28, "persistent install failures must fail setup");
  assert.deepEqual(failedRustup.calls, [
    "rustup toolchain install",
    "sleep 5",
    "rustup toolchain install",
    "sleep 10",
    "rustup toolchain install",
  ]);

  const selectScan = socketSteps.find(step => step.startsWith("name: Select dependency scan"));
  const selectRun = selectScan?.match(/^        run: \|\n([\s\S]*)/m)?.[1];
  assert.ok(selectRun);
  fs.writeFileSync(path.join(bin, "bash"), '#!/bin/sh\nexit 19\n', { mode: 0o755 });
  const scanOutput = path.join(scratch, "scan-output");
  const failedSelector = spawnSync("/bin/bash", ["-e", "-c", selectRun], { cwd: root, env: {
    ...process.env, PATH: `${bin}:${process.env.PATH}`, GITHUB_OUTPUT: scanOutput,
  } });
  assert.ifError(failedSelector.error);
  assert.equal(failedSelector.status, 19, "selector failure must fail the scan job");
  assert.ok(!fs.existsSync(scanOutput), "failed selection must not publish a skip decision");

  // Real Git fixture: docs-only H selects contracts, then R adds Rust changes.
  // Resolve checkout/diff bindings from the actual reusable workflow, not a
  // parallel test implementation of its source-selection rules.
  const repo = path.join(scratch, "repo");
  fs.mkdirSync(repo);
  const git = (...args) => run("git", args, { cwd: repo });
  git("init", "-q", "-b", "main");
  git("config", "user.name", "CI fixture");
  git("config", "user.email", "ci@example.invalid");
  git("config", "commit.gpgsign", "false");
  git("commit", "-q", "--allow-empty", "-m", "base");
  const base = git("rev-parse", "HEAD");
  fs.writeFileSync(path.join(repo, "README.md"), "docs");
  git("add", "."); git("commit", "-qm", "docs");
  const head = git("rev-parse", "HEAD");
  fs.mkdirSync(path.join(repo, "crates/api/src"), { recursive: true });
  fs.writeFileSync(path.join(repo, "crates/api/src/lib.rs"), "// Changed release source\n");
  git("add", "."); git("commit", "-qm", "release code");
  const release = git("rev-parse", "HEAD");
  git("checkout", "-q", "--detach", head);
  fs.writeFileSync(path.join(repo, "CHANGELOG.md"), "## 0.2.5\n");
  fs.writeFileSync(path.join(repo, ".release-please-manifest.json"), '{".":"0.2.5"}\n');
  git("add", "."); git("commit", "-qm", "release metadata");
  const releaseMeta = git("rev-parse", "HEAD");
  fs.writeFileSync(path.join(repo, "mystery.bin"), "unclassified\n");
  git("add", "."); git("commit", "-qm", "release unclassified");
  const releaseUnclassified = git("rev-parse", "HEAD");
  git("checkout", "-q", "--detach", base);
  fs.writeFileSync(path.join(repo, "CHANGELOG.md"), "sibling\n");
  git("add", "."); git("commit", "-qm", "sibling release");
  const sibling = git("rev-parse", "HEAD");
  git("checkout", "-q", "--detach", base);
  git("commit", "-q", "--allow-empty", "-m", "fix(case history & db): preserve case history");
  const fixHead = git("rev-parse", "HEAD");
  git("checkout", "-q", "--detach", base);
  git("commit", "-q", "--allow-empty", "-m", "feat(api)!: retire an outdated option");
  const breakingHead = git("rev-parse", "HEAD");
  for (const [title, prHead, expected] of [
    ["Speed up server ranking and search on the Your servers dashboard", release, 1],
    ["samwise: bound snapshot capture checkout by its write deadline", release, 1],
    ["fix:   ", release, 1],
    ["fix(nested(scope)): preserve history", release, 1],
    ["fix(case\nhistory): preserve history", release, 1],
    ["fix(case history & db): preserve history", release, 0],
    ["perf(bot,api): reduce memory usage", release, 0],
    ["test: synchronize writer recovery tests", release, 0],
    ["build(deps): bump rcgen", release, 0],
    ["chore(main): release 0.2.6", release, 0],
    ["fix: preserve case history after erasure", head, 1],
    ["fix(api): preserve case history after erasure", fixHead, 0],
    ["perf: preserve case history after erasure", fixHead, 1],
    ["feat(api)!: remove an outdated option", breakingHead, 0],
    ["feat(api): remove an outdated option", breakingHead, 1],
  ]) {
    const titleContext = {
      github: { event_name: "pull_request", event: { pull_request: {
        title, base: { ref: "main", sha: base }, head: { sha: prHead },
      } } },
    };
    assert.equal(expression(titleGuard, titleContext), true);
    const result = spawnSync("bash", ["-e", "-c", checkTitle], {
      cwd: repo, encoding: "utf8", env: { ...process.env,
        PR_TITLE: binding(jobs.get("plan"), "PR_TITLE", titleContext),
        PR_BASE: binding(jobs.get("plan"), "PR_BASE", titleContext),
        PR_HEAD: binding(jobs.get("plan"), "PR_HEAD", titleContext),
      },
    });
    assert.equal(result.status, expected, title);
  }
  const context = {
    github: { sha: head, event_name: "push", ref: "refs/heads/main", ref_type: "branch",
      repository: "jatmn/jModGuard", run_attempt: 1,
      event: { before: base, repository: { private: false }, pull_request: { base: { sha: "" }, head: { sha: "" } } } },
    inputs: { source_sha: "", validated_sha: "" },
    needs: { "reuse-pr-ci": { result: "success", outputs: { reused: "false" } },
      ci: { result: "success" }, release: { result: "success" },
      "prepare-publication": { result: "success", outputs: { release_sha: release } },
      "release-ci": { result: "success" } },
  };
  function matrix(ctx = context) {
    git("checkout", "-q", "--detach", binding(jobs.get("plan"), "ref", ctx));
    return JSON.parse(run("bash", [path.join(root, "scripts/select-checks.sh"), "matrix"], { cwd: repo, env: {
      ...process.env, GITHUB_EVENT_NAME: ctx.github.event_name, GITHUB_REF_TYPE: ctx.github.ref_type || "branch",
      JMODGUARD_DIFF_BASE: binding(jobs.get("plan"), "JMODGUARD_DIFF_BASE", ctx),
      JMODGUARD_DIFF_HEAD: binding(jobs.get("plan"), "JMODGUARD_DIFF_HEAD", ctx),
      JMODGUARD_REQUIRE_DESCENDANT: binding(jobs.get("plan"), "JMODGUARD_REQUIRE_DESCENDANT", ctx),
    } }));
  }
  // PR CI records the tree it tested and the exact selection bindings, so a
  // later main push can prove it would select no more checks on that tree.
  const planJob = jobs.get("plan");
  const planSteps = [...planJob.matchAll(/^      - ([\s\S]*?)(?=^      - |$(?![\s\S]))/gm)].map(match => match[1]);
  const recordAt = planSteps.findIndex(step => step.startsWith("name: Record validated tree"));
  const uploadAt = planSteps.findIndex(step => step.startsWith("name: Retain validated tree evidence"));
  const selectAt = planSteps.findIndex(step => step.startsWith("id: select"));
  assert.ok(selectAt >= 0 && selectAt < recordAt && recordAt < uploadAt, "evidence must follow selection, then upload");
  for (const step of [planSteps[recordAt], planSteps[uploadAt]]) {
    assert.match(step, /^        if: github\.event_name == 'pull_request' && steps\.reuse\.outputs\.reused != 'true'$/m,
      "only runs that perform the selected validation record evidence");
    assert.match(step, /^        continue-on-error: true$/m, "missing evidence must not fail PR CI");
  }
  const upload = planSteps[uploadAt];
  assert.match(upload, /^        uses: actions\/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7\.0\.2$/m);
  assert.match(upload, /^          name: ci-validated-tree$/m);
  assert.match(upload, /^          path: \$\{\{ runner\.temp \}\}\/ci-validated-tree\/evidence\.json$/m);
  assert.match(upload, /^          overwrite: true$/m);
  assert.match(upload, /^          if-no-files-found: error$/m);
  assert.match(upload, /^          retention-days: 30$/m);
  const bindingText = (step, key) => step.match(new RegExp(`^          ${key}: (.+)$`, "m"))?.[1];
  for (const key of ["JMODGUARD_DIFF_BASE", "JMODGUARD_DIFF_HEAD"]) {
    assert.ok(bindingText(planSteps[recordAt], key), `evidence must record ${key}`);
    assert.equal(bindingText(planSteps[recordAt], key), bindingText(planSteps[selectAt], key),
      `evidence ${key} must be the selection's binding`);
  }
  assert.equal(bindingText(planSteps[recordAt], "JMODGUARD_VALIDATED_SHA"), "${{ github.sha }}");
  assert.doesNotMatch(stepScript(planJob, "Record validated tree"), /\$\{\{/, "evidence values arrive through env");
  const prCtx = {
    ...context,
    github: { ...context.github, event_name: "pull_request", ref: "refs/pull/7/merge", sha: release,
      event: { before: "", repository: { private: false }, pull_request: { base: { sha: base }, head: { sha: head } } } },
    inputs: { source_sha: "", validated_sha: "" },
  };
  git("checkout", "-q", "--detach", release);
  const runnerTemp = path.join(scratch, "evidence-runner");
  fs.mkdirSync(runnerTemp);
  runWorkflowStep(stepScript(planJob, "Record validated tree"), { cwd: repo, env: {
    ...process.env, RUNNER_TEMP: runnerTemp,
    JMODGUARD_VALIDATED_SHA: binding(planSteps[recordAt], "JMODGUARD_VALIDATED_SHA", prCtx),
    JMODGUARD_DIFF_BASE: binding(planSteps[recordAt], "JMODGUARD_DIFF_BASE", prCtx),
    JMODGUARD_DIFF_HEAD: binding(planSteps[recordAt], "JMODGUARD_DIFF_HEAD", prCtx),
  } });
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(runnerTemp, "ci-validated-tree/evidence.json"), "utf8")), {
    schema: 1, event: "pull_request", sha: release, tree: git("rev-parse", `${release}^{tree}`),
    diff_base: base, diff_head: head,
  });
  assert.equal(binding(planSteps[selectAt], "JMODGUARD_DIFF_BASE", prCtx), base);
  assert.equal(binding(planSteps[selectAt], "JMODGUARD_DIFF_HEAD", prCtx), head);
  const editOutput = path.join(scratch, "edit-matrix");
  fs.mkdirSync(path.join(repo, "scripts"), { recursive: true });
  fs.copyFileSync(path.join(root, "scripts/select-checks.sh"), path.join(repo, "scripts/select-checks.sh"));
  for (const reused of ["true", "false"]) {
    fs.writeFileSync(editOutput, "");
    runWorkflowStep(stepScript(planJob, "Select affected jobs"), { cwd: repo, env: {
      ...process.env, GITHUB_EVENT_NAME: "pull_request", GITHUB_OUTPUT: editOutput,
      GITHUB_STEP_SUMMARY: editOutput + "-summary", JMODGUARD_REQUIRE_DESCENDANT: "0",
      JMODGUARD_DIFF_BASE: base, JMODGUARD_DIFF_HEAD: release, REUSED_PR_VALIDATION: reused,
    } });
    const lanes = JSON.parse(fs.readFileSync(editOutput, "utf8").trim().slice("matrix=".length)).include;
    if (reused === "true") assert.deepEqual(lanes, []);
    else assert.ok(lanes.some(({ lane }) => lane === "rust-api"), "without proof, run the affected matrix");
  }
  assert.match(jobs.get("plan"), /^      reused: \$\{\{ steps\.reuse\.outputs\.reused \}\}$/m);
  assert.match(jobs.get("checks"), /^    if: needs\.plan\.outputs\.reused != 'true'$/m);

  context.needs["release-ci"].result = "failure";
  context.needs["publish-build"] = { result: "success", outputs: {} };
  assert.equal(condition(publishBuild, context), true, "differing source builds while release-ci validates it");
  assert.equal(condition(publishPromote, context), false, "failed differing source must block publication");
  context.needs["release-ci"].result = "success";
  assert.deepEqual(matrix().include.map(item => item.groups), ["contracts"]);
  assert.equal(binding(jobs.get("plan"), "JMODGUARD_REQUIRE_DESCENDANT", context), "0");
  assert.equal(binding(jobs.get("checks"), "JMODGUARD_REQUIRE_DESCENDANT", context), "0");
  assert.ok(jobs.has("release-ci"), "differing release source requires validation");
  assert.match(jobs.get("release-ci"), /uses: \.\/\.github\/workflows\/ci\.yml/);
  assert.doesNotMatch(publishBuild, /needs: \[.*release-ci.*\]/);
  assert.match(publishPromote, /needs: \[.*release-ci.*\]/);
  // Guard against ternary fallthrough: an empty source_sha with an empty event
  // base must never pick up validated_sha.
  const noSourceCtx = {
    ...context,
    github: { ...context.github, event: { before: "", pull_request: { base: { sha: "" }, head: { sha: "" } } } },
    inputs: { source_sha: "", validated_sha: head },
  };
  assert.equal(binding(jobs.get("plan"), "JMODGUARD_DIFF_BASE", noSourceCtx), "");
  assert.equal(binding(jobs.get("checks"), "JMODGUARD_DIFF_BASE", noSourceCtx), "");

  // release-ci must never pass validated_sha on schedule, workflow_dispatch, or tag pushes.
  for (const [event_name, ref, ref_type] of [
    ["schedule", "refs/heads/main", "branch"],
    ["workflow_dispatch", "refs/heads/main", "branch"],
    ["push", "refs/tags/v1.0.0", "tag"],
  ]) {
    const nonMainCtx = { ...context, github: { ...context.github, event_name, ref, ref_type } };
    assert.equal(binding(jobs.get("release-ci"), "validated_sha", nonMainCtx), "",
      `${event_name} (${ref}) must not pass validated_sha`);
    // Even if ci.yml were called directly with validated_sha, ci.yml must drop it and run all lanes.
    const directCtx = { ...nonMainCtx, inputs: { source_sha: releaseMeta, validated_sha: head } };
    assert.equal(binding(jobs.get("plan"), "JMODGUARD_DIFF_BASE", directCtx), "");
    assert.equal(binding(jobs.get("checks"), "JMODGUARD_DIFF_BASE", directCtx), "");
    assert.equal(matrix(directCtx).include.length, 19, `${event_name} (${ref}) must run all nineteen lanes`);
  }

  for (const [source, expectedLanes] of [
    [release, ["quick", "rust-clippy-services", "rust-clippy-core", "rust-api", "rust-api-no-default", "rust-integration", "dylint", "supply-chain"]],
    [releaseMeta, ["quick", "supply-chain"]],
    [releaseUnclassified, null],
    [base, null],
    [sibling, null],
  ]) {
    context.needs["prepare-publication"].outputs.release_sha = source;
    assert.ok(condition(jobs.get("release-ci"), context));
    context.inputs.source_sha = binding(jobs.get("release-ci"), "source_sha", context);
    context.inputs.validated_sha = binding(jobs.get("release-ci"), "validated_sha", context);
    assert.equal(context.inputs.source_sha, source);
    assert.equal(context.inputs.validated_sha, head);
    assert.equal(binding(jobs.get("checks"), "ref", context), source);
    assert.equal(binding(jobs.get("checks"), "JMODGUARD_DIFF_BASE", context), head);
    assert.equal(binding(jobs.get("checks"), "JMODGUARD_DIFF_HEAD", context), source);
    assert.equal(binding(jobs.get("checks"), "JMODGUARD_REQUIRE_DESCENDANT", context), "1");
    const planMatrix = matrix();
    if (expectedLanes) {
      assert.deepEqual(planMatrix.include.map(item => item.lane), expectedLanes,
        "descendant release source must select only affected lanes");
    } else {
      assert.equal(planMatrix.include.length, 19,
        "non-descendant or unclassified release source must run all nineteen lanes");
    }
    assert.equal(git("rev-parse", "HEAD"), source);
    // The provider gate result is simulated. The staging matrix builds the
    // pinned source while R validates it; the production promotion guard must
    // withhold signing and every tag move for each unsuccessful R check, even
    // after every component build succeeded.
    for (const attempt of [1, 2]) {
      context.github.run_attempt = attempt;
      for (const result of ["failure", "cancelled", "skipped", "success"]) {
        context.needs["release-ci"].result = result;
        assert.equal(condition(publishBuild, context), true, "staging builds must not wait for release-ci");
        context.needs["publish-build"] = { result: "success", outputs: {} };
        assert.equal(
          condition(publishPromote, context),
          result === "success",
          "promotion must require a successful release-source validation",
        );
        context.needs["publish-build"] = { result: "failure", outputs: {} };
        assert.equal(condition(publishPromote, context), false, "promotion must follow a successful build matrix");
      }
    }
  }

  // Missing or invalid validated_sha with a descendant source must fail closed to all lanes.
  for (const badBase of ["", "not-a-sha", "f".repeat(40)]) {
    const badCtx = { ...context, inputs: { source_sha: releaseMeta, validated_sha: badBase } };
    assert.equal(matrix(badCtx).include.length, 19, `invalid validated_sha (${badBase}) must run all nineteen lanes`);
  }

  // An older pinned release checkout (predating JMODGUARD_REQUIRE_DESCENDANT)
  // must receive an empty JMODGUARD_DIFF_BASE from ci.yml itself in both plan
  // and checks so the older selector/preflight cannot narrow on a reverse diff.
  const selectStepScript = stepScript(jobs.get("plan"), "Select affected jobs");
  const checksStepScript = stepScript(jobs.get("checks"), "Run selected checks");
  const legacyRepo = path.join(scratch, "legacy-repo");
  fs.mkdirSync(legacyRepo);
  const legacyGit = (...args) => run("git", args, { cwd: legacyRepo });
  legacyGit("init", "-q", "-b", "main");
  legacyGit("config", "user.name", "CI fixture");
  legacyGit("config", "user.email", "ci@example.invalid");
  legacyGit("config", "commit.gpgsign", "false");
  fs.mkdirSync(path.join(legacyRepo, "scripts"), { recursive: true });
  // Pre-#1148-style selector that ignores JMODGUARD_REQUIRE_DESCENDANT and only
  // falls back to all lanes when JMODGUARD_DIFF_BASE is empty.
  fs.writeFileSync(path.join(legacyRepo, "scripts/select-checks.sh"), `#!/usr/bin/env bash
set -euo pipefail
printf '%s' "\${JMODGUARD_DIFF_BASE:-}" > "$LEGACY_BASE_RECORD"
if [ -z "\${JMODGUARD_DIFF_BASE:-}" ]; then
  echo '{"include":[{"lane":"all-11-fallback","groups":"all"}]}'
else
  echo '{"include":[{"lane":"narrowed-bug","groups":"contracts"}]}'
fi
`);
  fs.writeFileSync(path.join(legacyRepo, "scripts/ci-preflight.sh"), `#!/usr/bin/env bash
set -euo pipefail
printf '%s' "\${JMODGUARD_DIFF_BASE:-}" > "$LEGACY_PREFLIGHT_BASE_RECORD"
`);
  legacyGit("add", "."); legacyGit("commit", "-qm", "older release source");
  const legacyOlder = legacyGit("rev-parse", "HEAD");
  fs.writeFileSync(path.join(legacyRepo, "README.md"), "newer main\n");
  legacyGit("add", "."); legacyGit("commit", "-qm", "newer validated main");
  const legacyNewer = legacyGit("rev-parse", "HEAD");
  fs.writeFileSync(path.join(legacyRepo, "CHANGELOG.md"), "descendant release\n");
  legacyGit("add", "."); legacyGit("commit", "-qm", "descendant release");
  const legacyDescendant = legacyGit("rev-parse", "HEAD");

  for (const [label, pinned, expectedBase, expectedLane] of [
    ["older ancestor release", legacyOlder, "", "all-11-fallback"],
    ["descendant release", legacyDescendant, legacyNewer, "narrowed-bug"],
  ]) {
    legacyGit("checkout", "-q", "--detach", pinned);
    const legacyCtx = {
      ...context,
      github: { ...context.github, sha: legacyNewer, event: { before: legacyOlder, pull_request: { base: { sha: "" }, head: { sha: "" } } } },
      inputs: { source_sha: pinned, validated_sha: legacyNewer },
    };
    const ghOutput = path.join(scratch, `out-${label.replace(/\s+/g, "-")}`);
    const ghSummary = path.join(scratch, `sum-${label.replace(/\s+/g, "-")}`);
    const planBaseFile = path.join(scratch, `plan-base-${label.replace(/\s+/g, "-")}`);
    const checksBaseFile = path.join(scratch, `checks-base-${label.replace(/\s+/g, "-")}`);
    fs.writeFileSync(ghOutput, "");
    fs.writeFileSync(ghSummary, "");
    runWorkflowStep(selectStepScript, {
      cwd: legacyRepo,
      env: {
        ...process.env,
        GITHUB_OUTPUT: ghOutput,
        GITHUB_STEP_SUMMARY: ghSummary,
        LEGACY_BASE_RECORD: planBaseFile,
        JMODGUARD_DIFF_BASE: binding(jobs.get("plan"), "JMODGUARD_DIFF_BASE", legacyCtx),
        JMODGUARD_DIFF_HEAD: binding(jobs.get("plan"), "JMODGUARD_DIFF_HEAD", legacyCtx),
        JMODGUARD_REQUIRE_DESCENDANT: binding(jobs.get("plan"), "JMODGUARD_REQUIRE_DESCENDANT", legacyCtx),
      },
    });
    assert.equal(fs.readFileSync(planBaseFile, "utf8"), expectedBase, `plan step must enforce ancestry for ${label}`);
    const outLine = fs.readFileSync(ghOutput, "utf8").trim();
    const parsed = JSON.parse(outLine.replace(/^matrix=/, ""));
    assert.equal(parsed.include[0].lane, expectedLane, `plan matrix mismatch for ${label}`);

    runWorkflowStep(checksStepScript, {
      cwd: legacyRepo,
      env: {
        ...process.env,
        CHECK_GROUPS: "contracts",
        LEGACY_PREFLIGHT_BASE_RECORD: checksBaseFile,
        JMODGUARD_DIFF_BASE: binding(jobs.get("checks"), "JMODGUARD_DIFF_BASE", legacyCtx),
        JMODGUARD_DIFF_HEAD: binding(jobs.get("checks"), "JMODGUARD_DIFF_HEAD", legacyCtx),
        JMODGUARD_REQUIRE_DESCENDANT: binding(jobs.get("checks"), "JMODGUARD_REQUIRE_DESCENDANT", legacyCtx),
      },
    });
    assert.equal(fs.readFileSync(checksBaseFile, "utf8"), expectedBase, `checks step must enforce ancestry for ${label}`);
  }
  context.inputs.source_sha = "";
  context.inputs.validated_sha = "";
  for (const source of ["", head]) {
    context.needs["prepare-publication"].outputs.release_sha = source;
    assert.equal(condition(jobs.get("release-ci"), context), false);
    context.needs["release-ci"].result = "skipped";
    assert.ok(condition(publishBuild, context), "same-source and manual routes keep original checks");
    context.needs["publish-build"] = { result: "failure", outputs: {} };
    assert.equal(condition(publishPromote, context), false, "failed build must not promote");
    context.needs["publish-build"].result = "success";
    assert.ok(condition(publishPromote, context), "successful builds must allow promotion");
  }

  // Saved main and release plans both skip release creation before restoration,
  // even if Release Please could create a newer release from live main.
  for (const source of ["", release]) {
    context.needs["prepare-publication"].outputs.release_sha = source;
    for (const attempt of [1, 2, 3]) {
      context.github.run_attempt = attempt;
      assert.equal(condition(jobs.get("release"), context), attempt === 1, "reruns must not consume another release");
    }
  }
} finally {
  fs.rmSync(scratch, { recursive: true, force: true });
}
const publisher = fs.readFileSync(path.join(root, "scripts/publish-image.sh"), "utf8");
const signFn = publisher.slice(
  publisher.indexOf("publish_component_sign() {"),
  publisher.indexOf("\npublish_component_phase()"),
);
assert.match(signFn, /resolve_promotion_target/);
assert.match(signFn, /JMODGUARD_DEFER_PROMOTION/);
assert.doesNotMatch(signFn, /promote_image_tag|registry_promote_tag/);
assert.ok(signFn.indexOf("resolve_promotion_target") < signFn.indexOf("JMODGUARD_DEFER_PROMOTION"));
assert.ok(signFn.indexOf("JMODGUARD_DEFER_PROMOTION") < signFn.indexOf("commit_queued_promotions"));
assert.match(promoteScript, /export JMODGUARD_DEFER_PROMOTION=1/);
assert.match(promoteScript, /sign_components_parallel/);
assert.match(promoteScript, /finish_deferred_promotions/);
assert.doesNotMatch(promoteScript, /bash scripts\/publish-image\.sh/);
const deferAt = promoteScript.indexOf("export JMODGUARD_DEFER_PROMOTION=1");
const signAt = promoteScript.indexOf("sign_components_parallel");
const finishAt = promoteScript.indexOf("finish_deferred_promotions");
assert.ok(deferAt < signAt && signAt < finishAt, "promotion must resolve every component before it commits tags");

const oldBot = "sha256:" + "a".repeat(64);
const oldWeb = "sha256:" + "b".repeat(64);
const nextDigest = "sha256:" + "c".repeat(64);
const botRef = "ghcr.io/jatmn/jmodguard-bot:" + "a".repeat(40);
const apiRef = "ghcr.io/jatmn/jmodguard-api:" + "b".repeat(40);
const webRef = "ghcr.io/jatmn/jmodguard-webui:latest";
const atomicDir = fs.mkdtempSync(path.join(os.tmpdir(), "promote-atomic-"));
const trace = path.join(atomicDir, "trace");
const atomic = [
  "set -euo pipefail",
  "export JMODGUARD_PUBLISH_IMAGE_LIB=1",
  "source scripts/publish-image.sh",
  "declare -A CUR=()",
  'CUR["$BOT_REF"]="$OLD_BOT"',
  'CUR["$WEB_REF"]="$OLD_WEB"',
  "PHASE=forward",
  "inspect_digest() {",
  "  printf 'inspect %s\\n' \"$1\" >>\"$TRACE\"",
  "  if [[ -n \"${CUR[$1]+x}\" ]]; then",
  "    printf '%s\\t10\\n' \"${CUR[$1]}\"",
  "    return 0",
  "  fi",
  "  return 2",
  "}",
  "registry_promote_tag() {",
  "  local tag=\"\" digest=\"\" prev=\"\" arg",
  "  for arg in \"$@\"; do",
  "    if [[ \"$prev\" == --tag ]]; then tag=\"$arg\"; fi",
  "    if [[ \"$arg\" == *@sha256:* ]]; then digest=\"${arg#*@}\"; fi",
  "    prev=\"$arg\"",
  "  done",
  "  if [[ \"$PHASE\" == rollback ]]; then",
  "    printf 'restore %s %s\\n' \"$tag\" \"$digest\" >>\"$TRACE\"",
  "    CUR[\"$tag\"]=\"$digest\"",
  "    return 0",
  "  fi",
  "  if [[ \"$tag\" == \"$WEB_REF\" ]]; then",
  "    printf 'promote-fail %s\\n' \"$tag\" >>\"$TRACE\"",
  "    PHASE=rollback",
  "    return 1",
  "  fi",
  "  printf 'promote %s %s\\n' \"$tag\" \"$digest\" >>\"$TRACE\"",
  "  CUR[\"$tag\"]=\"$digest\"",
  "  return 0",
  "}",
  "registry_delete_tag() {",
  "  printf 'delete %s\\n' \"$1\" >>\"$TRACE\"",
  "  unset \"CUR[$1]\"",
  "  return 0",
  "}",
  "resolve_promotion_target \"${BOT_REF%:*}\" \"${BOT_REF##*:}\" \"$NEW\"",
  "resolve_promotion_target \"${API_REF%:*}\" \"${API_REF##*:}\" \"$NEW\"",
  "resolve_promotion_target \"${WEB_REF%:*}\" \"${WEB_REF##*:}\" \"$NEW\"",
  "finish_deferred_promotions",
].join("\n");
let atomicResult;
try {
  atomicResult = spawnSync("bash", ["-c", atomic], {
    cwd: root,
    encoding: "utf8",
    env: {
      ...process.env,
      TRACE: trace,
      BOT_REF: botRef,
      API_REF: apiRef,
      WEB_REF: webRef,
      OLD_BOT: oldBot,
      OLD_WEB: oldWeb,
      NEW: nextDigest,
    },
  });
  assert.notEqual(atomicResult.status, 0, atomicResult.stderr || atomicResult.stdout);
  const lines = fs.readFileSync(trace, "utf8").trim().split("\n");
  const firstWrite = lines.findIndex(line => /^(promote |promote-fail |restore |delete )/.test(line));
  assert.equal(firstWrite, 3, "resolving tags mutated the registry before every image was checked: " + lines.join(" | "));
  assert.ok(lines.slice(0, 3).every(line => line.startsWith("inspect ")));
  assert.ok(lines.includes("promote " + botRef + " " + nextDigest));
  assert.ok(lines.includes("promote " + apiRef + " " + nextDigest));
  assert.ok(lines.includes("promote-fail " + webRef));
  assert.equal(lines.includes("restore " + webRef + " " + oldWeb), false,
    "a failed write that left the original digest must not rewrite that tag");
  const apiDelete = lines.indexOf("delete " + apiRef);
  const botRestore = lines.indexOf("restore " + botRef + " " + oldBot);
  assert.ok(apiDelete !== -1 && botRestore !== -1, lines.join(" | "));
  assert.ok(apiDelete < botRestore, "rollback must undo the newest changed tag first");
} finally {
  fs.rmSync(atomicDir, { recursive: true, force: true });
}

function runPromotionScript(script, env = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "promote-inspect-"));
  const trace = path.join(dir, "trace");
  const result = spawnSync("bash", ["-c", script], {
    cwd: root,
    encoding: "utf8",
    env: { ...process.env, TRACE: trace, ...env, RUNNER_TEMP: dir },
  });
  const traceText = fs.existsSync(trace) ? fs.readFileSync(trace, "utf8") : "";
  fs.rmSync(dir, { recursive: true, force: true });
  return { status: result.status, stdout: result.stdout, stderr: result.stderr, trace: traceText };
}

// Run the actual workflow shell and publisher entry points. Only external signing,
// request metadata and registry I/O are simulated; queue/commit/rollback stay real.
function runPromoteJob(mode, retry = false) {
  return runPromotionScript(`
set -euo pipefail
export JMODGUARD_PUBLISH_PHASE=sign
source() {
  builtin source "$@"
  checked_request() { printf 'main\\t\\t%s\\n' "$SHA"; }
  read_plan() { printf '%s\\t\\n' "$SHA"; }
  read_publish_handoff() {
    printf '{"component":"%s","sign":true,"published_digest":"%s"}\\n' "\${JMODGUARD_PUBLISH_STATE_DIR##*-}" "$NEW"
  }
  read_publish_state() { return 1; }
  require_signing_secrets() { :; }
  validate_signing_key_pair() { :; }
  capture_signing_secrets() { :; }
  ensure_signing_secrets_captured() { :; }
  persist_signing_secrets_to_files() { :; }
  redact_tokens() { :; }
  run_docker() { cat >/dev/null; }
  sign_published_digest() {
    printf 'sign %s\\n' "$1" >>"$TRACE"
    [[ "$MODE" != sign-fail || "$1" != webui ]] || return 1
  }
  clear_publish_state() { printf 'clear %s\\n' "$1" >>"$TRACE"; }
  inspect_digest() {
    printf 'inspect %s\\n' "$1" >>"$TRACE"
    if [[ "$1" == *:_publish-* ]]; then printf '%s\\t10\\n' "$NEW"; return; fi
    local state="$RUNNER_TEMP/\${1##*/}"
    if [[ "$MODE" == newer-absent && "$1" == *jmodguard-bot:"$SHA" && ! -f "$state" ]]; then return 2; fi
    if [[ -f "$state" ]]; then
      printf '%s\\t10\\n' "$(cat "$state")"
    else
      printf '%s\\t10\\n' "$OLD"
    fi
  }
  registry_delete_tag() { printf 'delete %s\\n' "$1" >>"$TRACE"; }
  registry_promote_tag() {
    local ref="$3" digest="\${4#*@}"
    printf 'write %s %s\\n' "$ref" "$digest" >>"$TRACE"
    printf '%s\\n' "$digest" >"$RUNNER_TEMP/\${ref##*/}"
    if [[ "$digest" == "$NEW" && "$ref" == *jmodguard-api:* ]]; then
      case "$MODE" in
        INT|TERM) kill -s "$MODE" "$BASHPID" ;;
        exit) exit 7 ;;
        newer|newer-absent)
          printf '%s\\n' "$OTHER" >"$RUNNER_TEMP/jmodguard-bot:$SHA"
          return 1 ;;
      esac
    fi
  }
}
${retry ? `
set +e
(
${promoteScript}
)
status=$?
set -e
printf 'interrupted %s\\n' "$status" >>"$TRACE"
[[ "$status" == 143 ]]
printf 'retry\\n' >>"$TRACE"
MODE=success
` : ""}
${promoteScript}
`, {
    // Exercise every workflow path without the optional ambient temp variable.
    TMPDIR: undefined,
    MODE: mode, SHA: "a".repeat(40), OLD: oldBot, NEW: nextDigest, OTHER: oldWeb,
    GHCR_USERNAME: "test-publisher", GHCR_TOKEN: "test-token",
  });
}
for (const mode of ["success", "sign-fail", "INT", "TERM", "exit", "newer", "newer-absent"]) {
  const result = runPromoteJob(mode);
  const lines = result.trace.trim().split("\n");
  const writes = lines.filter(line => line.startsWith("write "));
  if (mode === "sign-fail") {
    assert.notEqual(result.status, 0, result.stderr);
    assert.deepEqual(writes, [], "a later signing failure must leave every tag unchanged");
    continue;
  }
  const firstWrite = lines.findIndex(line => line.startsWith("write "));
  for (const component of matrixComponents) {
    const signedAt = lines.indexOf(`sign ${component}`);
    const resolvedAt = lines.indexOf(`inspect ghcr.io/jatmn/jmodguard-${component}:latest`);
    assert.ok(signedAt >= 0 && signedAt < firstWrite, result.trace);
    assert.ok(resolvedAt >= 0 && resolvedAt < firstWrite, result.trace);
  }
  if (mode === "success") {
    assert.equal(result.status, 0, result.stderr);
    assert.deepEqual(writes, matrixComponents.flatMap(component => ["a".repeat(40), "latest"]
      .map(tag => `write ghcr.io/jatmn/jmodguard-${component}:${tag} ${nextDigest}`)));
    assert.equal(lines.filter(line => line.startsWith("clear ")).length, 3);
  } else {
    assert.notEqual(result.status, 0, result.stderr);
    const restored = writes.filter(line => line.endsWith(oldBot));
    const expected = [
      `write ghcr.io/jatmn/jmodguard-api:${"a".repeat(40)} ${oldBot}`,
      `write ghcr.io/jatmn/jmodguard-bot:latest ${oldBot}`,
      `write ghcr.io/jatmn/jmodguard-bot:${"a".repeat(40)} ${oldBot}`,
    ];
    assert.deepEqual(restored, mode.startsWith("newer") ? expected.slice(0, 2) : expected, result.trace);
    assert.equal(lines.some(line => line.startsWith("clear ")), false);
    if (mode.startsWith("newer")) {
      assert.match(result.stderr, /rollback skipped .* changed since promotion/);
      assert.equal(lines.some(line => line.startsWith("delete ")), false,
        "rollback must not delete a newer tag even when the original tag was absent");
    }
  }
}

// Retry the interrupted three-component workflow in a fresh shell with the same
// simulated registry. The production queue and rollback traps run on each attempt.
const retryResult = runPromoteJob("TERM", true);
assert.equal(retryResult.status, 0, retryResult.stderr);
const retryLines = retryResult.trace.trim().split("\n");
const retryAt = retryLines.indexOf("retry");
assert.ok(retryAt > 0, retryResult.trace);
const interruptedLines = retryLines.slice(0, retryAt);
assert.equal(interruptedLines.at(-1), "interrupted 143");
const retryRefs = matrixComponents.flatMap(component => ["a".repeat(40), "latest"]
  .map(tag => `${botRef.split("-bot:")[0]}-${component}:${tag}`));
const changedRefs = retryRefs.slice(0, 3);
assert.deepEqual(interruptedLines.filter(line => line.startsWith("write ")), [
  ...changedRefs.map(ref => `write ${ref} ${nextDigest}`),
  ...changedRefs.toReversed().map(ref => `write ${ref} ${oldBot}`),
]);
assert.equal(interruptedLines.some(line => line.startsWith("clear ")), false,
  "interrupted finish must retain every component's build state");
const retriedLines = retryLines.slice(retryAt + 1);
const retryWritesAt = retriedLines.findIndex(line => line.startsWith("write "));
assert.ok(retryWritesAt >= 0, retryResult.trace);
assert.deepEqual(
  retriedLines.slice(0, retryWritesAt).filter(line => line.startsWith("sign ")).sort(),
  matrixComponents.map(component => `sign ${component}`).sort(),
  "retry must sign all three components before promotion",
);
const retryWrites = retryRefs.map(ref => `write ${ref} ${nextDigest}`);
assert.deepEqual(retriedLines.filter(line => line.startsWith("write ")), retryWrites);
const lastRetryWriteAt = retriedLines.indexOf(retryWrites.at(-1));
assert.equal(retriedLines.slice(0, lastRetryWriteAt).some(line => line.startsWith("clear ")), false,
  "retry must retain build state until every tag is promoted");
assert.deepEqual(retriedLines.slice(lastRetryWriteAt + 1).filter(line => line.startsWith("clear ")),
  matrixComponents.map(component => `clear ${component}`));

const keptDigest = "sha256:" + "a".repeat(64);
const nextKept = "sha256:" + "c".repeat(64);
const inspectError = runPromotionScript([
  "set -euo pipefail",
  "export JMODGUARD_PUBLISH_IMAGE_LIB=1",
  "source scripts/publish-image.sh",
  "inspect_digest() { return 1; }",
  "registry_promote_tag() { printf 'promote\\n' >>\"$TRACE\"; return 1; }",
  "registry_delete_tag() { printf 'delete %s\\n' \"$1\" >>\"$TRACE\"; return 0; }",
  "resolve_promotion_target ghcr.io/jatmn/jmodguard-bot latest \"$NEW\"",
  "printf 'queue %s\\n' \"${PROMOTION_QUEUE[0]}\" >>\"$TRACE\"",
  "finish_deferred_promotions",
].join("\n"), { NEW: nextKept });
assert.notEqual(inspectError.status, 0, inspectError.stdout);
assert.match(inspectError.stderr, /cannot inspect ghcr\.io\/jatmn\/jmodguard-bot:latest before promotion/);
assert.equal(inspectError.trace, "", "inspection failure must not promote or delete: " + inspectError.trace);
const confirmedAbsent = runPromotionScript([
  "set -euo pipefail",
  "export JMODGUARD_PUBLISH_IMAGE_LIB=1",
  "source scripts/publish-image.sh",
  "docker() { printf 'ERROR: ghcr.io/jatmn/jmodguard-bot:latest: not found\\n' >&2; return 1; }",
  "registry_promote_tag() { printf 'promote\\n' >>\"$TRACE\"; return 0; }",
  "registry_delete_tag() { printf 'delete %s\\n' \"$1\" >>\"$TRACE\"; return 0; }",
  "resolve_promotion_target ghcr.io/jatmn/jmodguard-bot latest \"$NEW\"",
  "printf 'queue %s\\n' \"${PROMOTION_QUEUE[0]}\" >>\"$TRACE\"",
].join("\n"), { NEW: nextKept });
assert.equal(confirmedAbsent.status, 0, confirmedAbsent.stderr);
assert.equal(confirmedAbsent.trace, `queue ghcr.io/jatmn/jmodguard-bot|latest|${nextKept}|\n`);
assert.doesNotMatch(confirmedAbsent.trace, /delete |promote/);
const transportError = runPromotionScript([
  "set -euo pipefail",
  "export JMODGUARD_PUBLISH_IMAGE_LIB=1",
  "source scripts/publish-image.sh",
  "docker() { printf 'ERROR: failed to do request: dial tcp: lookup ghcr.io: no such host\\n' >&2; return 1; }",
  "registry_promote_tag() { printf 'promote\\n' >>\"$TRACE\"; return 0; }",
  "registry_delete_tag() { printf 'delete %s\\n' \"$1\" >>\"$TRACE\"; return 0; }",
  "resolve_promotion_target ghcr.io/jatmn/jmodguard-bot latest \"$NEW\"",
  "printf 'queue %s\\n' \"${PROMOTION_QUEUE[0]}\" >>\"$TRACE\"",
  "finish_deferred_promotions",
].join("\n"), { NEW: nextKept });
assert.notEqual(transportError.status, 0, transportError.stdout);
assert.match(transportError.stderr, /cannot inspect ghcr\.io\/jatmn\/jmodguard-bot:latest before promotion/);
assert.equal(transportError.trace, "", "a transport error must not promote or delete: " + transportError.trace);
const recordedDigest = runPromotionScript([
  "set -euo pipefail",
  "export JMODGUARD_PUBLISH_IMAGE_LIB=1",
  "source scripts/publish-image.sh",
  "docker() { printf '{\"digest\":\"%s\",\"size\":10}\\n' \"$OLD\"; }",
  "resolve_promotion_target ghcr.io/jatmn/jmodguard-bot latest \"$NEW\"",
  "printf 'queue %s\\n' \"${PROMOTION_QUEUE[0]}\" >>\"$TRACE\"",
].join("\n"), { NEW: nextKept, OLD: keptDigest });
assert.equal(recordedDigest.status, 0, recordedDigest.stderr);
assert.equal(recordedDigest.trace, `queue ghcr.io/jatmn/jmodguard-bot|latest|${nextKept}|${keptDigest}\n`);

function packageVersion(id, tags, name = `sha256:${id.toString(16).padStart(64, "0")}`) {
  const version = { id, metadata: { package_type: "container", container: { tags } } };
  if (name) version.name = name;
  return version;
}
function runRegistryDelete(tag, responses, options = {}) {
  const deleteStatus = Number.isInteger(options.deleteStatus) ? options.deleteStatus : 0;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "registry-delete-"));
  const bin = path.join(dir, "bin");
  const ghLog = path.join(dir, "gh.log");
  const dockerLog = path.join(dir, "docker.log");
  const timeoutLog = path.join(dir, "timeout.log");
  const pagesLog = path.join(dir, "pages.log");
  const statusFile = path.join(dir, "status");
  const responsesFile = path.join(dir, "responses.json");
  const stateFile = path.join(dir, "state");
  fs.mkdirSync(bin);
  fs.writeFileSync(responsesFile, JSON.stringify(responses));
  const timeoutCommand = spawnSync("bash", ["-c", "command -v timeout"], { encoding: "utf8" });
  assert.equal(timeoutCommand.status, 0, timeoutCommand.stderr);
  // Record the production timeout arguments. The page fixture models expiry
  // after it has written the first page, independently of process startup time.
  fs.writeFileSync(path.join(bin, "timeout"), `#!/bin/bash
set -euo pipefail
printf '%s\\n' "$*" >>${JSON.stringify(timeoutLog)}
exec "$REAL_TIMEOUT" "$@"
`);
  fs.chmodSync(path.join(bin, "timeout"), 0o755);
  fs.writeFileSync(path.join(dir, "emit-pages.mjs"), [
    'import { appendFileSync, readFileSync, writeSync } from "node:fs";',
    'const responses = JSON.parse(readFileSync(process.argv[2], "utf8"));',
    'const index = Number(process.argv[3]);',
    'const emitAll = process.argv[4] === "1";',
    'const entry = responses[Math.min(index, responses.length) - 1];',
    'const multi = Array.isArray(entry) && entry.length > 0 && entry.every((item) => Array.isArray(item));',
    'const pages = multi ? entry : [entry];',
    'const timeoutFrom = Number(process.argv[5]);',
    'for (const [pageIndex, page] of (emitAll ? pages : pages.slice(0, 1)).entries()) {',
    '  writeSync(process.stdout.fd, JSON.stringify(page) + "\\n");',
    '  appendFileSync(process.argv[6], `${index}:${pageIndex + 1}\\n`);',
    '  if (timeoutFrom > 0 && index >= timeoutFrom && emitAll && pageIndex === 0 && pages.length > 1) {',
    '    process.exitCode = 124; // GNU timeout status, with one page already in the pipe.',
    '    break;',
    '  }',
    '}',
    '',
  ].join("\n"));
  fs.writeFileSync(path.join(bin, "gh"), `#!/bin/bash
set -euo pipefail
printf 'token=%s\\n' "\${GH_TOKEN-}" >>${JSON.stringify(ghLog)}
printf 'args=%s\\n' "$*" >>${JSON.stringify(ghLog)}
method=GET
req_path=""
prev=""
has_paginate=0
has_per_page=0
for arg in "$@"; do
  if [[ "$prev" == --method ]]; then method="$arg"; fi
  if [[ "$arg" == --paginate ]]; then has_paginate=1; fi
  if [[ "$arg" =~ (^|[?&])per_page=100($|&) ]]; then has_per_page=1; fi
  case "$arg" in
    /users/*|/user/*|/orgs/*) req_path="$arg" ;;
  esac
  prev="$arg"
done
printf 'method=%s path=%s\\n' "$method" "$req_path" >>${JSON.stringify(ghLog)}
if [[ "$method" == DELETE ]]; then
  exit ${deleteStatus}
fi
n=0
if [[ -f ${JSON.stringify(stateFile)} ]]; then n=$(cat ${JSON.stringify(stateFile)}); fi
n=$((n + 1))
printf '%s' "$n" >${JSON.stringify(stateFile)}
emit_all=0
if [[ "$has_paginate" == 1 && "$has_per_page" == 1 ]]; then emit_all=1; fi
node ${JSON.stringify(path.join(dir, "emit-pages.mjs"))} ${JSON.stringify(responsesFile)} "$n" "$emit_all" ${options.timeoutFrom || 0} ${JSON.stringify(pagesLog)}
`);
  fs.writeFileSync(path.join(bin, "docker"), `#!/bin/bash
printf '%s\\n' "$*" >>${JSON.stringify(dockerLog)}
if [[ "$1 $2" == "buildx build" ]]; then exit ${options.pushStatus || 0}; fi
exit 0
`);
  fs.chmodSync(path.join(bin, "gh"), 0o755);
  fs.chmodSync(path.join(bin, "docker"), 0o755);
  const result = spawnSync("bash", ["-c", [
    "set -euo pipefail",
    "export JMODGUARD_PUBLISH_IMAGE_LIB=1",
    "source scripts/publish-image.sh",
    "set +e",
    "registry_delete_tag \"$IMAGE_TAG\"",
    "printf '%s\\n' \"$?\" >\"$STATUS\"",
  ].join("\n")], {
    cwd: root,
    encoding: "utf8",
    env: {
      ...process.env,
      PATH: `${bin}${path.delimiter}${process.env.PATH}`,
      REAL_TIMEOUT: timeoutCommand.stdout.trim(),
      IMAGE_TAG: `ghcr.io/jatmn/jmodguard-bot:${tag}`,
      STATUS: statusFile,
      GHCR_TOKEN: "promote-job-token",
      GITHUB_TOKEN: "not-the-promote-token",
      GH_TOKEN: "ambient-token",
      JMODGUARD_REGISTRY_RETRY_DELAY: "0",
      TMPDIR: dir,
    },
  });
  const ghText = fs.readFileSync(ghLog, "utf8");
  const calls = [...ghText.matchAll(/^method=(\S+) path=(\S*)$/gm)].map(match => ({
    method: match[1],
    path: match[2],
  }));
  const args = [...ghText.matchAll(/^args=(.*)$/gm)].map(match => match[1]);
  const tokens = [...ghText.matchAll(/^token=(.*)$/gm)].map(match => match[1]);
  const dockerText = fs.existsSync(dockerLog) ? fs.readFileSync(dockerLog, "utf8") : "";
  const status = Number(fs.readFileSync(statusFile, "utf8").trim());
  const timeoutCalls = fs.existsSync(timeoutLog) ? fs.readFileSync(timeoutLog, "utf8").trim().split("\n") : [];
  const pages = fs.readFileSync(pagesLog, "utf8").trim().split("\n");
  assert.equal(timeoutCalls.length, calls.filter(call => call.method === "GET").length);
  for (const call of timeoutCalls) {
    assert.match(call, /^--kill-after=5s 60s gh api --paginate /);
  }
  fs.rmSync(dir, { recursive: true, force: true });
  assert.equal(result.error, undefined, result.error && result.error.message);
  return { status, calls, args, tokens, pages, dockerText, stdout: result.stdout, stderr: result.stderr };
}
function assertUserPackageRoute(outcome) {
  assert.ok(outcome.calls.length > 0, outcome.stderr || outcome.stdout);
  assert.equal(outcome.args.length, outcome.calls.length);
  assert.ok(outcome.tokens.every(token => token === "promote-job-token"), outcome.tokens.join(","));
  outcome.calls.forEach((call, index) => {
    assert.equal(call.path.startsWith("/users/jatmn/packages/container/jmodguard-bot/versions"), true, call.path);
    assert.equal(call.path.includes("/orgs/"), false, call.path);
    if (call.method !== "GET") return;
    assert.equal(call.path, "/users/jatmn/packages/container/jmodguard-bot/versions?per_page=100", call.path);
    assert.match(outcome.args[index], /(^| )--paginate( |$)/);
    assert.match(outcome.args[index], /(?:^|[?&])per_page=100(?:&|$)/);
  });
}
const versionsRoot = "/users/jatmn/packages/container/jmodguard-bot/versions";
const versionsList = `${versionsRoot}?per_page=100`;
const singleTag = "a".repeat(40);
const stagedTag = "b".repeat(40);
const absentTag = "c".repeat(40);
const single = runRegistryDelete(singleTag, [[
  packageVersion(11, [singleTag]),
  packageVersion(12, [`_publish-${"b".repeat(12)}-1`, "latest"]),
]]);
assertUserPackageRoute(single);
assert.equal(single.status, 0, single.stderr);
assert.deepEqual(single.calls, [
  { method: "GET", path: versionsList },
  { method: "DELETE", path: `${versionsRoot}/11` },
]);
assert.equal(single.dockerText, "");
const timedOutInitial = runRegistryDelete(singleTag, [[
  [packageVersion(11, [singleTag])],
  [packageVersion(12, [singleTag])],
]], { timeoutFrom: 1 });
assertUserPackageRoute(timedOutInitial);
assert.deepEqual(timedOutInitial.pages, ["1:1"], "the same paginate invocation must stall before its second page");
assert.notEqual(timedOutInitial.status, 0, "a timed-out partial list must fail");
assert.deepEqual(timedOutInitial.calls, [{ method: "GET", path: versionsList }]);
assert.equal(timedOutInitial.dockerText, "", "a partial list must not mutate registry tags");
const staged = runRegistryDelete(stagedTag, [
  [packageVersion(21, [`_publish-${"b".repeat(12)}-7`, stagedTag])],
  [
    packageVersion(21, [`_publish-${"b".repeat(12)}-7`]),
    packageVersion(99, [stagedTag]),
  ],
]);
assertUserPackageRoute(staged);
assert.equal(staged.status, 0, staged.stderr);
assert.deepEqual(staged.calls, [
  { method: "GET", path: versionsList },
  { method: "GET", path: versionsList },
  { method: "DELETE", path: `${versionsRoot}/99` },
]);
assert.doesNotMatch(staged.dockerText, /imagetools/);
assert.equal(staged.calls.some(call => call.path.endsWith("/21")), false);
assert.match(staged.dockerText, new RegExp(`--tag ghcr\\.io/jatmn/jmodguard-bot:${stagedTag}`));
assert.match(staged.dockerText, /--push/);
const absent = runRegistryDelete(absentTag, [[
  packageVersion(31, [`_publish-${"c".repeat(12)}-3`, "latest"]),
]]);
assertUserPackageRoute(absent);
assert.notEqual(absent.status, 0);
assert.deepEqual(absent.calls, [{ method: "GET", path: versionsList }]);
assert.equal(absent.dockerText, "");
assert.match(absent.stderr, /registry tag .* matched no package version/);
const preservedDigest = "sha256:" + "d".repeat(64);
const stagingName = `_publish-${"b".repeat(12)}-7`;
function sharedThen(pages) {
  return [
    [packageVersion(21, [stagingName, stagedTag], preservedDigest)],
    pages,
  ];
}
function assertSplitDelete(outcome) {
  assertUserPackageRoute(outcome);
  assert.equal(outcome.status, 0, outcome.stderr);
  assert.deepEqual(outcome.calls, [
    { method: "GET", path: versionsList },
    { method: "GET", path: versionsList },
    { method: "DELETE", path: `${versionsRoot}/99` },
  ]);
  assert.equal(outcome.calls.some(call => call.path.endsWith("/21")), false);
  assert.match(outcome.dockerText, new RegExp(`--tag ghcr\\.io/jatmn/jmodguard-bot:${stagedTag}`));
  assert.match(outcome.dockerText, /--push/);
  assert.doesNotMatch(outcome.dockerText, /imagetools/);
}
const preservedFirst = runRegistryDelete(stagedTag, sharedThen([
  [packageVersion(21, [stagingName], preservedDigest)],
  [packageVersion(99, [stagedTag])],
]));
assertSplitDelete(preservedFirst);
const disposableFirst = runRegistryDelete(stagedTag, sharedThen([
  [packageVersion(99, [stagedTag])],
  [packageVersion(21, [stagingName], preservedDigest)],
]));
assertSplitDelete(disposableFirst);
function assertNoPartialUntag(outcome, message) {
  assertUserPackageRoute(outcome);
  assert.notEqual(outcome.status, 0);
  assert.match(outcome.stderr, message);
  assert.match(outcome.stderr, new RegExp(`restored to ${preservedDigest}`));
  assert.equal(outcome.calls.some(call => call.method === "DELETE"), false, JSON.stringify(outcome.calls));
  const pushed = outcome.dockerText.indexOf("--push");
  const restored = outcome.dockerText.indexOf("imagetools create");
  assert.ok(pushed !== -1 && restored > pushed, outcome.dockerText);
  assert.match(outcome.dockerText, new RegExp(`--tag ghcr\\.io/jatmn/jmodguard-bot:${stagedTag} ghcr\\.io/jatmn/jmodguard-bot@${preservedDigest}`));
}
const timedOutDetached = runRegistryDelete(stagedTag, sharedThen([
  [packageVersion(21, [stagingName], preservedDigest), packageVersion(99, [stagedTag])],
  [packageVersion(100, [stagedTag])],
]), { timeoutFrom: 2 });
assertNoPartialUntag(timedOutDetached, /package version list failed/);
assert.deepEqual(timedOutDetached.pages, ["1:1", "2:1", "3:1", "4:1"], "each retry must stall before its second page");
assert.equal(timedOutDetached.calls.filter(call => call.method === "GET").length, 4);
const noDisposable = runRegistryDelete(stagedTag, sharedThen([
  [packageVersion(21, [stagingName], preservedDigest)],
  [packageVersion(50, ["latest"])],
]));
assertNoPartialUntag(noDisposable, /matched no disposable package version/);
const manyDisposable = runRegistryDelete(stagedTag, sharedThen([
  [packageVersion(21, [stagingName], preservedDigest), packageVersion(99, [stagedTag])],
  [packageVersion(100, [stagedTag])],
]));
assertNoPartialUntag(manyDisposable, /matched 2 disposable package versions/);
const deleteFailed = runRegistryDelete(stagedTag, sharedThen([
  [packageVersion(21, [stagingName], preservedDigest)],
  [packageVersion(99, [stagedTag])],
]), { deleteStatus: 1 });
assertUserPackageRoute(deleteFailed);
assert.notEqual(deleteFailed.status, 0);
assert.match(deleteFailed.stderr, /disposable package version 99 could not be deleted/);
assert.match(deleteFailed.stderr, new RegExp(`restored to ${preservedDigest}`));
assert.deepEqual(deleteFailed.calls, [
  { method: "GET", path: versionsList },
  ...Array.from({ length: 3 }, () => [
    { method: "GET", path: versionsList },
    { method: "DELETE", path: `${versionsRoot}/99` },
  ]).flat(),
]);
const deletePushed = deleteFailed.dockerText.indexOf("--push");
const deleteRestored = deleteFailed.dockerText.indexOf("imagetools create");
assert.ok(deletePushed !== -1 && deleteRestored > deletePushed, deleteFailed.dockerText);
assert.match(deleteFailed.dockerText, new RegExp(`--tag ghcr\\.io/jatmn/jmodguard-bot:${stagedTag} ghcr\\.io/jatmn/jmodguard-bot@${preservedDigest}`));
const pushFailed = runRegistryDelete(stagedTag, sharedThen([
  packageVersion(21, [stagingName], preservedDigest),
  packageVersion(99, [stagedTag]),
]), { pushStatus: 1 });
assert.notEqual(pushFailed.status, 0);
assert.match(pushFailed.dockerText, new RegExp(`imagetools create --prefer-index=false --tag ghcr\\.io/jatmn/jmodguard-bot:${stagedTag} ghcr\\.io/jatmn/jmodguard-bot@${preservedDigest}`));
assert.equal(pushFailed.calls.some(call => call.method === "DELETE"), false);
const manyVersions = runRegistryDelete(singleTag, [[
  [packageVersion(11, [singleTag])],
  [packageVersion(13, [singleTag])],
]]);
assertUserPackageRoute(manyVersions);
assert.notEqual(manyVersions.status, 0);
assert.match(manyVersions.stderr, /matched 2 package versions/);
assert.equal(manyVersions.dockerText, "");
assert.equal(manyVersions.calls.some(call => call.method === "DELETE"), false, JSON.stringify(manyVersions.calls));
const noDigest = runRegistryDelete(stagedTag, [[
  packageVersion(21, [stagingName, stagedTag], null),
]]);
assertUserPackageRoute(noDigest);
assert.notEqual(noDigest.status, 0);
assert.match(noDigest.stderr, /preserved version 21 has no digest to restore/);
assert.equal(noDigest.dockerText, "");
assert.equal(noDigest.calls.some(call => call.method === "DELETE"), false);
// Exercise the installed hooks through Git: commits check the index; pushes run
// contracts once. The preflight substitute records selection and failure flow,
// not application-test success (covered by the real final preflight).
const hookDir = fs.mkdtempSync(path.join(os.tmpdir(), "jmodguard-hooks-"));
try {
  const repo = path.join(hookDir, "repo");
  const remote = path.join(hookDir, "remote.git");
  const calls = path.join(hookDir, "calls");
  const globalConfig = path.join(hookDir, "gitconfig");
  const inheritedHooks = path.join(hookDir, "global-hooks");
  fs.mkdirSync(inheritedHooks);
  for (const hook of ["pre-commit", "pre-push"]) {
    fs.writeFileSync(path.join(inheritedHooks, hook),
      '#!/bin/sh\necho "unexpected inherited hook" >&2\nexit 97\n', { mode: 0o755 });
  }
  run("git", ["config", "--file", globalConfig, "core.hooksPath", inheritedHooks]);
  const env = { ...process.env, GIT_CONFIG_GLOBAL: globalConfig, HOOK_CALLS: calls };
  run("git", ["init", "-q", "--initial-branch=main", repo], { env });
  run("git", ["init", "-q", "--bare", remote], { env });
  const git = (...args) => run("git", ["-C", repo, ...args], { env });
  git("config", "user.name", "Hook test");
  git("config", "user.email", "hook@example.invalid");
  git("config", "commit.gpgsign", "false");
  git("remote", "add", "origin", remote);
  fs.mkdirSync(path.join(repo, "scripts"));
  fs.cpSync(path.join(root, ".githooks"), path.join(repo, ".githooks"), { recursive: true });
  fs.copyFileSync(path.join(root, "scripts/install-git-hooks.sh"), path.join(repo, "scripts/install-git-hooks.sh"));
  fs.writeFileSync(path.join(repo, "scripts/ci-preflight.sh"),
    '#!/usr/bin/env bash\nprintf "%s\\n" "$*" >>"$HOOK_CALLS"\nexit "${HOOK_RESULT:-0}"\n');
  fs.writeFileSync(path.join(repo, "notes.md"), "base\n");
  git("add", ".");
  // Bootstrap without user hooks; subsequent operations exercise installed hooks.
  git("-c", "core.hooksPath=/dev/null", "commit", "-qm", "base");
  git("-c", "core.hooksPath=/dev/null", "push", "-qu", "origin", "main");
  run("bash", ["scripts/install-git-hooks.sh", "--base", "origin/main"], { cwd: repo, env });
  fs.writeFileSync(path.join(repo, "notes.md"), "clean staged change\n");
  git("add", "notes.md");
  // Unstaged whitespace is not part of this commit.
  fs.appendFileSync(path.join(repo, "notes.md"), "unstaged trailing space \n");
  run("git", ["commit", "-qm", "clean index"], { cwd: repo, env });
  assert.equal(fs.existsSync(calls), false, "commit must not run preflight");
  git("add", "notes.md");
  const bad = spawnSync("git", ["commit", "-qm", "bad index"], { cwd: repo, env, encoding: "utf8" });
  assert.notEqual(bad.status, 0, "staged whitespace must block commit");
  assert.match(bad.stderr + bad.stdout, /trailing whitespace/);
  git("restore", "--staged", "--worktree", "notes.md");
  run("git", ["push", "origin", "main"], { cwd: repo, env });
  assert.deepEqual(fs.readFileSync(calls, "utf8").trim().split("\n"), ["--base origin/main --only contracts"]);
  fs.writeFileSync(path.join(repo, "notes.md"), "another change\n");
  git("add", "notes.md");
  run("git", ["commit", "-qm", "next"], { cwd: repo, env });
  const remoteBefore = run("git", ["--git-dir", remote, "rev-parse", "main"]);
  const refused = spawnSync("git", ["push", "origin", "main"], {
    cwd: repo, env: { ...env, HOOK_RESULT: "7" }, encoding: "utf8",
  });
  assert.notEqual(refused.status, 0, "failed contracts must block push");
  assert.equal(run("git", ["--git-dir", remote, "rev-parse", "main"]), remoteBefore);
} finally {
  fs.rmSync(hookDir, { recursive: true, force: true });
}
// --affected must run what the hosted selector picks for this checkout's own
// changes: commits, uncommitted edits and untracked files. The real preflight
// and selector run in a fixture repository whose gates are recording stand-ins,
// so this proves the selection, not that the selected gates pass.
const affectedDir = fs.mkdtempSync(path.join(os.tmpdir(), "jmodguard-affected-"));
try {
  const repo = path.join(affectedDir, "repo"), calls = path.join(affectedDir, "calls");
  fs.mkdirSync(path.join(repo, "scripts"), { recursive: true });
  for (const file of ["ci-preflight.sh", "ci-frontend-node-timeout.sh", "select-checks.sh", "ci-ensure-cargo-tool.sh", "ci-run-timed-cargo-test.sh", "ci-cargo-log.sh"]) {
    fs.copyFileSync(path.join(root, "scripts", file), path.join(repo, "scripts", file));
  }
  const record = name => `printf '%s\\n' ${name} >>"$AFFECTED_CALLS"\n`;
  const contractGates = ["select-checks-test.sh", "check-pinned-facts.sh", "check-smt-models.sh", "check-shellcheck.sh", "public-install-acceptance-test.sh", "dependabot-config-test.sh"];
  for (const gate of contractGates) fs.writeFileSync(path.join(repo, "scripts", gate), record(gate));
  const nodeContractGates = [
    "scripts/ci-workflow-test.mjs",
    "scripts/check-test-flakes.test.mjs",
    "scripts/check-test-flakes.mjs",
    "tools/agent-evals/run.mjs",
    "tools/agent-evals/run.test.mjs",
  ];
  for (const gate of nodeContractGates) {
    const abs = path.join(repo, gate);
    fs.mkdirSync(path.dirname(abs), { recursive: true });
    fs.writeFileSync(
      abs,
      `import fs from "node:fs";\nfs.appendFileSync(process.env.AFFECTED_CALLS, ${JSON.stringify(gate + "\n")});\n`,
    );
  }
  // The first browser gate stops the run once the selection has been reported.
  fs.writeFileSync(path.join(repo, "scripts/require-host-eslint-node.sh"), record("require-host-eslint-node.sh") + "exit 7\n");
  fs.mkdirSync(path.join(repo, "docs"));
  fs.writeFileSync(path.join(repo, "docs/SETUP.md"), "base\n");
  fs.writeFileSync(path.join(repo, "README.md"), "base\n");
  const git = (...args) => run("git", ["-C", repo, ...args]);
  run("git", ["init", "-q", "--initial-branch=main", repo]);
  git("config", "user.name", "Affected test");
  git("config", "user.email", "affected@example.invalid");
  git("config", "commit.gpgsign", "false");
  git("add", ".");
  git("commit", "-qm", "base");
  git("switch", "-qc", "work");
  const preflight = (...args) => {
    fs.rmSync(calls, { force: true });
    const result = spawnSync("bash", ["scripts/ci-preflight.sh", ...args], {
      // The stand-in Node suite in this routing fixture is independent of any
      // preload observing real launches from the enclosing workflow check.
      cwd: repo, encoding: "utf8", env: { ...process.env, AFFECTED_CALLS: calls, NODE_OPTIONS: "" },
    });
    assert.ifError(result.error);
    return { ...result, calls: fs.existsSync(calls) ? fs.readFileSync(calls, "utf8").trim().split("\n") : [] };
  };
  // A committed and an uncommitted documentation edit select contracts alone.
  fs.writeFileSync(path.join(repo, "docs/SETUP.md"), "committed\n");
  git("commit", "-qam", "docs");
  fs.writeFileSync(path.join(repo, "README.md"), "uncommitted\n");
  const docsOnly = preflight("--affected", "--base", "main");
  assert.equal(docsOnly.status, 0, docsOnly.stderr);
  assert.match(docsOnly.stdout, /^ci-preflight: affected groups: contracts$/m);
  assert.deepEqual(docsOnly.calls, [...nodeContractGates, ...contractGates]);
  // An untracked browser file adds its gates, without the API built without the UI.
  fs.mkdirSync(path.join(repo, "frontend"));
  fs.writeFileSync(path.join(repo, "frontend/app.js"), "// new\n");
  const browser = preflight("--affected", "--base", "main");
  assert.equal(browser.status, 7, browser.stderr);
  assert.match(browser.stdout, /^ci-preflight: affected groups: contracts frontend api-embed-clippy api-test api-build supply-chain$/m);
  assert.ok(browser.calls.includes("require-host-eslint-node.sh"), "browser changes must reach the browser gates");
  // A path the selector cannot classify needs the full suite, as it does on
  // GitHub Actions. Its option-like name must reach the selector as a path.
  fs.writeFileSync(path.join(repo, "--odd.bin"), "?\n");
  const unknown = preflight("--affected", "--base", "main");
  assert.notEqual(unknown.status, 0);
  assert.match(unknown.stdout, /^ci-preflight: affected: every group; running the full suite$/m);
  const mixed = preflight("--affected", "--only", "contracts");
  assert.equal(mixed.status, 2);
  assert.deepEqual(mixed.calls, [], "conflicting selections must not run gates");
} finally {
  fs.rmSync(affectedDir, { recursive: true, force: true });
}

// Scheduled mutation-testing workflow contracts (.github/workflows/mutants.yml + .cargo/mutants.toml).
const mutantsWorkflow = fs.readFileSync(path.join(root, ".github/workflows/mutants.yml"), "utf8");
const mutantsConfig = fs.readFileSync(path.join(root, ".cargo/mutants.toml"), "utf8");
assert.match(mutantsWorkflow, /^permissions:\n  contents: read$/m);
assert.doesNotMatch(mutantsWorkflow, /(?:contents|packages|pull-requests|issues): write|secrets\.|pull_request_target|workflow_run|\bself-hosted\b|python3/);
for (const match of mutantsWorkflow.matchAll(/^\s+(?:- )?uses: (\S+)/gm)) {
  assert.match(match[1], /@[0-9a-f]{40}$/, `mutants.yml action must be SHA-pinned: ${match[1]}`);
}
assert.match(mutantsWorkflow, /^  schedule:\n    - cron: '[^']+'$/m, "mutants.yml must define a schedule");
assert.match(mutantsWorkflow, /^  queue: max$/m, "mutants.yml must queue pending runs instead of replacing them");
assert.match(mutantsWorkflow, /^          save-if: false$/m, "mutants.yml must not write to main's dependency cache");
assert.doesNotMatch(yamlValues(mutantsWorkflow), /sccache|RUSTC_WRAPPER/, "mutants.yml must keep incremental compilation active without sccache");
assert.match(mutantsWorkflow, /^          CARGO_INCREMENTAL: '1'$/m, "mutants.yml must enable incremental builds on the mutation step");
assert.match(mutantsWorkflow, /^          CARGO_NET_OFFLINE: 'true'$/m, "mutants.yml must run mutation builds offline");
assert.match(mutantsWorkflow, /^          overwrite: true$/m, "mutants.yml artifact upload must overwrite on shard reruns");
assert.match(mutantsWorkflow, /sha256sum --check/, "mutants.yml must verify cargo-mutants tarball checksum");
assert.match(mutantsWorkflow, /^        shard_index: \[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15\]$/m, "cargo-mutants shards must be 0-indexed (0..15)");
assert.match(mutantsConfig, /^cap_lints = false$/m, ".cargo/mutants.toml must keep cap_lints = false to preserve restored dependency caches");
const mutantsJob = mutantsWorkflow.match(/^  mutants:\n([\s\S]*)$/m)?.[1];
assert.ok(mutantsJob, "missing mutants job");
const mutantsJobEnv = mutantsJob.match(/^    env:\n((?:      [^\n]+\n)+)/m)?.[1] ?? "";
assert.doesNotMatch(mutantsJobEnv, /GITHUB_TOKEN/, "job-level env must not expose GITHUB_TOKEN to build scripts/tests");
const fetchStep = mutantsJob.match(/^      - name: Fetch Rust dependencies\n([\s\S]*?)(?=^      - )/m)?.[1];
assert.ok(fetchStep, "missing Fetch Rust dependencies step");
assert.match(fetchStep, /^          GITHUB_TOKEN: \$\{\{ github\.token \}\}$/m);
assert.match(fetchStep, /^          GIT_CONFIG_COUNT: '1'$/m);
assert.match(fetchStep, /^          GIT_CONFIG_KEY_0: credential\.helper$/m);
assert.match(fetchStep, /^        run: cargo fetch --locked$/m);
const runMutantsStepBlock = mutantsJob.match(/^      - name: Run cargo-mutants shard\n([\s\S]*?)(?=^      - )/m)?.[1];
assert.ok(runMutantsStepBlock, "missing Run cargo-mutants shard step");
assert.doesNotMatch(runMutantsStepBlock, /GITHUB_TOKEN/, "mutation build/test step must not inherit GITHUB_TOKEN");
const workflowShardTotal = runMutantsStepBlock.match(/^          SHARD_TOTAL: '(\d+)'$/m)?.[1];
assert.equal(workflowShardTotal, "16", "workflow SHARD_TOTAL must match the 16-shard matrix");
assert.match(mutantsWorkflow, new RegExp(`^          name: mutants-shard-\\$\\{\\{ matrix\\.shard_index \\}\\}-of-${workflowShardTotal}$`, "m"));
assert.match(mutantsConfig, /^additional_cargo_args = \[.*"--locked".*\]$/m, ".cargo/mutants.toml must pass --locked");
const examineBlock = mutantsConfig.match(/^examine_globs = \[([\s\S]*?)\]/m)?.[1];
assert.ok(examineBlock, ".cargo/mutants.toml must define examine_globs");
const examineFiles = [...examineBlock.matchAll(/"([^"]+)"/g)].map(match => match[1]);
assert.ok(examineFiles.length > 0, ".cargo/mutants.toml examine_globs must not be empty");
for (const file of examineFiles) {
  assert.ok(fs.existsSync(path.join(root, file)), `.cargo/mutants.toml examine_globs entry missing: ${file}`);
}
assert.equal(condition(mutantsJob, {
  github: { repository: "jatmn/jModGuard", event_name: "schedule", ref: "refs/heads/main", event: { repository: { private: false } } },
}), true, "scheduled mutants run must execute on public repo");
assert.equal(condition(mutantsJob, {
  github: { repository: "jatmn/jModGuard", event_name: "schedule", ref: "refs/heads/main", event: { repository: { private: true } } },
}), false, "scheduled mutants run must stay inactive on unenabled private repo");
assert.equal(condition(mutantsJob, {
  github: { repository: "jatmn/jModGuard", event_name: "workflow_dispatch", ref: "refs/heads/main",
    actor: "jatmn", triggering_actor: "jatmn", actor_id: "12479882", event: { repository: { private: false } } },
}), true, "owner dispatch on main must run mutants");
assert.equal(condition(mutantsJob, {
  github: { repository: "jatmn/jModGuard", event_name: "workflow_dispatch", ref: "refs/heads/main",
    actor: "outsider", triggering_actor: "outsider", actor_id: "999", event: { repository: { private: false } } },
}), false, "non-owner dispatch must be blocked");

const runMutantsScript = stepScript(mutantsJob, "Run cargo-mutants shard");
const mutantsDir = fs.mkdtempSync(path.join(os.tmpdir(), "mutants-step-"));
try {
  const fakeBin = path.join(mutantsDir, "bin");
  fs.mkdirSync(fakeBin);
  const cargoLog = path.join(mutantsDir, "cargo-args.log");
  fs.writeFileSync(path.join(fakeBin, "cargo"), `#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$@" >"$CARGO_LOG"
if [ "\${FAKE_OMIT_REPORT:-0}" = "1" ]; then
  exit "\${FAKE_RC:-0}"
fi
if [ "\${FAKE_LAYOUT:-nested}" = "direct" ]; then
  out="$RUNNER_TEMP/mutants-report"
else
  out="$RUNNER_TEMP/mutants-report/mutants.out"
fi
mkdir -p "$out"
printf '{"outcomes":[]}\\n' >"$out/outcomes.json"
printf 'caught-1\\ncaught-2\\n' >"$out/caught.txt"
if [ "\${FAKE_RC:-0}" -eq 2 ] || [ "\${FAKE_RC:-0}" -eq 3 ]; then
  printf 'src/ban_reason.rs:42: replace == with !=\\n' >"$out/missed.txt"
fi
if [ "\${FAKE_RC:-0}" -eq 3 ]; then
  printf 'src/normalize.rs:10: timeout\\n' >"$out/timeout.txt"
fi
exit "\${FAKE_RC:-0}"
`, { mode: 0o755 });
  const runMutantsStep = (extraEnv) => {
    const summary = path.join(mutantsDir, `summary-${Math.random().toString(16).slice(2)}.md`);
    fs.writeFileSync(summary, "");
    fs.rmSync(cargoLog, { force: true });
    fs.rmSync(path.join(mutantsDir, "mutants-report"), { recursive: true, force: true });
    fs.rmSync(path.join(mutantsDir, "mutants-focused.toml"), { force: true });
    const res = spawnSync("bash", ["-euo", "pipefail", "-c", runMutantsScript], {
      cwd: root,
      encoding: "utf8",
      env: {
        ...process.env,
        PATH: `${fakeBin}:${process.env.PATH}`,
        RUNNER_TEMP: mutantsDir,
        GITHUB_STEP_SUMMARY: summary,
        CARGO_LOG: cargoLog,
        SHARD_INDEX: "0",
        SHARD_TOTAL: workflowShardTotal,
        MUTANTS_FILE: "",
        FAIL_ON_MISSED: "false",
        ...extraEnv,
      },
    });
    return {
      ...res,
      summary: fs.readFileSync(summary, "utf8"),
      cargoArgs: fs.existsSync(cargoLog) ? fs.readFileSync(cargoLog, "utf8").trim().split("\n") : [],
      focusedConfig: fs.existsSync(path.join(mutantsDir, "mutants-focused.toml"))
        ? fs.readFileSync(path.join(mutantsDir, "mutants-focused.toml"), "utf8")
        : null,
    };
  };
  const okRun = runMutantsStep({ FAKE_RC: "0" });
  assert.equal(okRun.status, 0, okRun.stderr);
  assert.match(okRun.summary, /\| Caught \| 2 \|/);
  assert.deepEqual(okRun.cargoArgs, [
    "mutants",
    "--package",
    "jmodguard",
    "--in-place",
    "--test-tool",
    "nextest",
    "--shard",
    `0/${workflowShardTotal}`,
    "--output",
    path.join(mutantsDir, "mutants-report"),
  ]);

  const directLayout = runMutantsStep({ FAKE_RC: "0", FAKE_LAYOUT: "direct" });
  assert.equal(directLayout.status, 0, directLayout.stderr);
  assert.match(directLayout.summary, /\| Caught \| 2 \|/);

  const missingReport = runMutantsStep({ FAKE_RC: "0", FAKE_OMIT_REPORT: "1" });
  assert.equal(missingReport.status, 1, "missing outcomes.json must fail closed instead of reporting zeroes");

  const missedReport = runMutantsStep({ FAKE_RC: "2", FAIL_ON_MISSED: "false" });
  assert.equal(missedReport.status, 0, "default scheduled run reports missed mutants without failing");
  assert.match(missedReport.stdout, /::warning::.*found 1 missed mutant/);
  assert.match(missedReport.summary, /src\/ban_reason\.rs:42: replace == with !=/);

  const missedStrict = runMutantsStep({ FAKE_RC: "2", FAIL_ON_MISSED: "true" });
  assert.equal(missedStrict.status, 2, "fail_on_missed=true must fail with exit code 2");

  const timeoutRun = runMutantsStep({ FAKE_RC: "3", FAIL_ON_MISSED: "false" });
  assert.equal(timeoutRun.status, 3, "timed-out mutants must fail the shard");
  assert.match(timeoutRun.stdout, /::warning::.*found 1 missed mutant/, "missed warning must still emit on exit 3");
  assert.match(timeoutRun.summary, /src\/normalize\.rs:10: timeout/);

  const baselineFail = runMutantsStep({ FAKE_RC: "4", FAIL_ON_MISSED: "false" });
  assert.equal(baselineFail.status, 4, "baseline failure must always fail the job");

  const focusedRun = runMutantsStep({ FAKE_RC: "0", MUTANTS_FILE: "src/templates.rs" });
  assert.equal(focusedRun.status, 0, focusedRun.stderr);
  assert.ok(focusedRun.cargoArgs.includes("--config"), "focused run must pass --config");
  assert.match(focusedRun.focusedConfig ?? "", /^additional_cargo_args = \["--locked"\]$/m);
  assert.match(focusedRun.focusedConfig ?? "", /^examine_globs = \["src\/templates\.rs"\]$/m);
  assert.doesNotMatch(focusedRun.focusedConfig ?? "", /src\/ban_reason\.rs/, "focused config must replace default examine_globs");

  for (const badFile of ["../Cargo.toml", "src//ban_reason.rs", "src/does_not_exist.rs", "--help"]) {
    const rejected = runMutantsStep({ FAKE_RC: "0", MUTANTS_FILE: badFile });
    assert.equal(rejected.status, 1, `bad MUTANTS_FILE must fail: ${badFile}`);
    assert.deepEqual(rejected.cargoArgs, [], `bad MUTANTS_FILE must not invoke cargo: ${badFile}`);
  }
} finally {
  fs.rmSync(mutantsDir, { recursive: true, force: true });
}
console.log("ci-workflow-test: ok");
