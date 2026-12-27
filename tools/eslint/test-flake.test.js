import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { ESLint } from "eslint";

const eslint = new ESLint({ overrideConfigFile: "tools/eslint/eslint.config.js" });
async function lint(body, filePath = "scripts/frontend-eslint-probe-test.mjs") {
    const [result] = await eslint.lintText(body, { filePath });
    return result.messages.map(({ ruleId, messageId }) => `${ruleId}:${messageId}`);
}

test("rejects real timers and clocks and swallowed assertion failures in a loop", async () => {
    assert.deepEqual(await lint(`
        import test from "node:test";
        import assert from "node:assert/strict";
        import { setTimeout as wait } from "node:timers/promises";
        test("uncontrolled", async (t) => {
            setTimeout(() => {}, 10);
            Date.now();
            t.mock.timers.enable({ apis: ["Date", "setTimeout"] });
            await wait(10);
            t.mock.reset();
            new Date();
            for (const value of [1, 2]) {
                try { assert.equal(value, 1); }
                catch { continue; }
            }
        });
    `), ["sleep", "clock", "sleep", "clock", "retry"].map((id) => `jmodguard/test-flake:${id}`));
});

test("accepts fixed dates, a fake clock and a loop that rethrows", async () => {
    assert.deepEqual(await lint(`
        import test from "node:test";
        import assert from "node:assert/strict";
        test("controlled", (t) => {
            t.mock.timers.enable({ apis: ["Date", "setTimeout"], now: 0 });
            Date.now();
            new Date();
            setTimeout(() => {}, 10);
            for (const value of [1, 2]) {
                try { assert.equal(value, 1); }
                catch (error) { throw new Error("case " + value, { cause: error }); }
            }
        });
        new Date(0);
    `), []);
});

test("rejects local copies of shared helpers and accepts imports", async () => {
    const suite = "scripts/frontend-state-tests/06-owner-servers-and-cases.mjs";
    assert.deepEqual(await lint(`
        import { findNode, fire } from '../frontend-state-harness.mjs';
        const btn = (root, text) => findNode(root, n => n.localName === 'button' && n.textContent === text);
        const clickBtn = (root, text) => fire(btn(root, text), 'click');
        const clickButton = (root, label) => fire(root, label);
        void clickBtn; void clickButton;
    `, suite), ["buttonLookup", "buttonClick", "redefined"].map((id) => `jmodguard/no-local-shared-helper:${id}`));
    assert.deepEqual(await lint(`
        import { button, clickButton } from './shared.mjs';
        const buttons = (root, label) => [...root.querySelectorAll('button')].filter(n => n.textContent === label);
        void button; void clickButton; void buttons;
    `, suite), []);
});

test("the frontend gate rejects deleting only the mock setup and reports inherited clocks", (t) => {
    const cwd = mkdtempSync(join(tmpdir(), "test-flake-eslint-"));
    t.after(() => rmSync(cwd, { recursive: true, force: true }));
    const git = (...args) => execFileSync("git", args, { cwd });
    const write = (file, source) => writeFileSync(join(cwd, file), source);
    const file = "scripts/frontend-clock-test.mjs";
    const mock = "    t.mock.timers.enable({ apis: ['Date'], now: 0 });\n";
    const source = `import test from 'node:test';
test('clock', (t) => {
${mock}    Date.now();
});
test('legacy', () => {
    Date.now();
});
`;
    const script = fileURLToPath(new URL("../../scripts/check-test-flakes.mjs", import.meta.url));
    const check = () => spawnSync(process.execPath, [script, "eslint"], {
        cwd,
        encoding: "utf8",
        env: {
            ...process.env,
            GITHUB_EVENT_NAME: "pull_request",
            JMODGUARD_DIFF_BASE: "",
            JMODGUARD_DIFF_HEAD: "",
            JMODGUARD_PREFLIGHT_BASE: "origin/main",
        },
    });
    git("init", "-q");
    mkdirSync(join(cwd, "scripts/frontend-state-tests"), { recursive: true });
    mkdirSync(join(cwd, "tools"));
    write(file, source);
    // ESLint fails when a configured test path matches no file.
    for (const stub of [
        "tools/test-flake-allowlist.tsv",
        "scripts/frontend-state-harness.mjs",
        "scripts/frontend-state-tests/shared.mjs",
        "scripts/administration-state-test.mjs",
        "scripts/package-webui-test.mjs",
    ]) write(stub, "");
    git("add", ".");
    const commit = (message) => git("-c", "user.name=Fixture", "-c", "user.email=fixture", "commit", "-qam", message);
    commit("base");
    // Main moves on after this branch started. Its newer findings are not inherited.
    write(file, source.replace(mock, ""));
    git("checkout", "-qb", "main-moved");
    commit("main removes the mock");
    git("update-ref", "refs/remotes/origin/main", "HEAD");
    git("checkout", "-q", "-");

    write(file, "\n" + source);
    const shifted = check();
    assert.equal(shifted.status, 0, shifted.stderr);
    assert.match(shifted.stderr, /Inherited test flake: .*clock in test legacy/);

    write(file, source.replace(mock, ""));
    const removed = check();
    assert.equal(removed.status, 1, removed.stderr);
    assert.match(removed.stderr, /^scripts\/frontend-clock-test\.mjs:3:5: clock in test clock/m);
});
