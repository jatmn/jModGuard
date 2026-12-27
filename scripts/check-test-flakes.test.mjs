import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import slowTests from "./ci-slow-tests.mjs";
import { matchesMerge, report, reportNumber, syncReview, updateComment } from "./check-test-flakes-comment.mjs";
import { testCost, timeoutBudgets, withLimit } from "./check-test-flakes.mjs";

const script = fileURLToPath(new URL("./check-test-flakes.mjs", import.meta.url));
const allowlist = "tools/test-flake-allowlist.tsv";
const entry = "clock\tsrc/test.rs\ttests::legacy\t2\t#666\n";
const compilerSource = "fn first() {}\nfn legacy() {}\nfn unpaused() {}\nfn retrying() {}\n";
const sample = (duration) => `
pub async fn production() {
    timeout(Duration::from_secs(90), x()).await;
}
#[tokio::test]
#[allow(unused_variables)]
#[cfg(any(test, feature = "test-support"))]
async fn example() {
    timeout(
        Duration::from_millis(${duration}),
        fixture(),
    ).await;
}
`;

function frontendBudgets(first, second) {
    return `// Frontend budgets
test("first", { timeout: ${first} }, run);

test("second", { timeout: ${second} }, run);
`;
}

function fixture(t) {
    const cwd = mkdtempSync(join(tmpdir(), "test-flake-policy-"));
    t.after(() => rmSync(cwd, { recursive: true, force: true }));
    const run = (bin, args, options) => spawnSync(bin, args, {
        cwd, encoding: "utf8", ...options,
        env: {
            ...process.env,
            GITHUB_EVENT_NAME: "",
            JMODGUARD_DIFF_BASE: "",
            JMODGUARD_DIFF_HEAD: "",
            JMODGUARD_PREFLIGHT_BASE: "",
            JMODGUARD_REQUIRE_DESCENDANT: "",
            ...options?.env,
        },
    });
    function git(...args) {
        const result = run("git", args);
        assert.equal(result.status, 0, result.stderr);
        return result.stdout.trim();
    }
    function write(file, content) {
        if (file.includes("/")) mkdirSync(join(cwd, file.split("/").slice(0, -1).join("/")), { recursive: true });
        writeFileSync(join(cwd, file), content);
    }
    git("init", "-q");
    write(allowlist, entry);
    write("src/service.rs", sample("1_000"));
    write("scripts/frontend-state-tests/01-split.mjs", frontendBudgets(1000, 1000));
    write("scripts/frontend-state-tests/01-cases.mjs", "old();\n".repeat(50));
    write("src/test.rs", compilerSource);
    write("scripts/frontend-budget-test.mjs", frontendBudgets(1000, 1000));
    git("add", ".");
    git("-c", "user.name=Fixture", "-c", "user.email=fixture", "commit", "-qm", "base");
    git("update-ref", "refs/remotes/origin/main", "HEAD");
    return { cwd, git, write, run: (mode, options, ...args) => run(process.execPath, [script, mode, ...args], options) };
}

test("the contracts gate rejects a budget increase, runner retries, and allowlist growth", (t) => {
    const { write, run } = fixture(t);
    write("src/service.rs", sample("1_001"));
    write("scripts/frontend-state-tests/01-split.mjs", frontendBudgets(1000, 1001));
    write(".config/nextest.toml", "[profile.default]\nretries = { backoff = \"fixed\", count = 2 }\n");
    write(allowlist, entry.replace("\t2\t", "\t3\t"));
    const result = run("contracts");
    assert.equal(result.status, 1);
    assert.match(result.stderr, /service\.rs:.*timeout increased/);
    assert.match(result.stderr, /01-split\.mjs:.*timeout increased/);
    assert.match(result.stderr, /nextest retries mask test failures/);
    assert.match(result.stderr, /exception must shrink/);
});

test("a shorter test budget and allowlist and ordinary production budget changes pass", (t) => {
    const { write, run } = fixture(t);
    write("src/service.rs", sample("999").replace("from_secs(90)", "from_secs(120)"));
    write(".config/nextest.toml", "[profile.default]\nretries = 0\n");
    write(allowlist, entry.replace("\t2\t", "\t1\t"));
    const result = run("contracts");
    assert.equal(result.status, 0, result.stderr);
});

test("the contracts gate reports a budget increase in the later of two shifted hunks", (t) => {
    const { write, run } = fixture(t);
    write("scripts/frontend-budget-test.mjs", "\n\n\n" + frontendBudgets(999, 1001));
    const result = run("contracts");
    assert.equal(result.status, 1, result.stderr);
    assert.equal(result.stderr, "scripts/frontend-budget-test.mjs:7: timeout increased; fix the test's synchronization\n");
});

test("the contracts gate rejects nonzero nextest retries in a workflow", (t) => {
    const { write, run } = fixture(t);
    const path = ".github/workflows/test.yml";
    write(path, "jobs:\n  check:\n    steps:\n      - run: cargo nextest run --retries 0\n");
    const disabled = run("contracts");
    assert.equal(disabled.status, 0, disabled.stderr);
    write(path, "jobs:\n  check:\n    steps:\n      - run: cargo nextest run --retries 2\n");
    const enabled = run("contracts");
    assert.equal(enabled.status, 1, enabled.stderr);
    assert.match(enabled.stderr, /^\.github\/workflows\/test\.yml:4: nextest retries mask test failures$/m);
});

test("a verified GitHub merge checkout uses its main parent even with a stale event base", (t) => {
    const { git, write, run } = fixture(t);
    const base = git("rev-parse", "HEAD");
    const asAuthor = (...args) => git("-c", "user.name=Fixture", "-c", "user.email=fixture", ...args);
    git("switch", "-qc", "updated-main");
    write("src/service.rs", sample("1_001"));
    asAuthor("commit", "-qam", "main updates timeout");
    git("switch", "-qc", "feature", base);
    write("feature.txt", "feature change\n");
    git("add", "feature.txt");
    asAuthor("commit", "-qm", "feature change");
    const feature = git("rev-parse", "HEAD");
    git("switch", "-q", "updated-main");
    asAuthor("merge", "--no-ff", "-q", "-m", "GitHub merge checkout", feature);
    const env = {
        GITHUB_EVENT_NAME: "pull_request",
        GITHUB_REF: "refs/pull/1/merge",
        GITHUB_SHA: git("rev-parse", "HEAD"),
        JMODGUARD_DIFF_BASE: base,
        JMODGUARD_DIFF_HEAD: feature,
    };
    const pr = { state: "open", mergeable: true, merge_commit_sha: env.GITHUB_SHA, base: { ref: "main", sha: base }, head: { sha: feature } };
    assert.ok(matchesMerge(pr, env.GITHUB_SHA, feature));
    assert.ok(!matchesMerge(pr, base, feature));
    assert.ok(!matchesMerge(pr, env.GITHUB_SHA, base));
    const inherited = run("contracts", { env });
    assert.equal(inherited.status, 0, inherited.stderr);
    const ordinary = run("contracts", { env: { ...env, GITHUB_REF: "refs/heads/feature" } });
    assert.equal(ordinary.status, 1);
    assert.match(ordinary.stderr, /timeout increased/);

    write("src/service.rs", sample("1_002"));
    const introduced = run("contracts", { env });
    assert.equal(introduced.status, 1);
    assert.match(introduced.stderr, /timeout increased/);
});

test("inline Rust test ranges follow attributes and use the marker's closing indent", () => {
    const source = `
#[cfg(test)]
mod fixtures {
    const TEST_TIMEOUT: Duration = Duration::from_secs(1);
    #[tokio::test(start_paused = true)] // trailing comment
    #[allow(unused_variables)]
    async fn example() {
        let read_deadline = Duration::from_millis(20);
        let not_a_budget = Duration::from_millis(50);
        timeout(Duration::from_millis(100), fixture()).await;
    }
}
fn production() {
    let read_deadline = Duration::from_secs(90);
}
`;
    assert.deepEqual(timeoutBudgets("src/service.rs", source).map(({ name, value }) => [name, value]), [
        ["timeout", 100], ["TEST_TIMEOUT", 1000], ["read_deadline", 20],
    ]);
});

test("timeout budget spans track source lines independently in each pattern pass", () => {
    for (const separator of ["\n", "\r\n"]) {
        for (const padding of [0, 1, 7]) {
            const lines = [
                ...Array(padding).fill("// 🕰"),
                "fn production() { timeout(Duration::from_secs(90), work()); }",
                "#[test]",
                "fn test_limits() {",
                "    let read_deadline = Duration::from_secs(2);",
                "    timeout(",
                "        Duration::from_millis(5), work()); recv_timeout(Duration::from_secs(1));",
                "    assert!(timer.elapsed() <= Duration::from_secs(3));",
                "}",
            ];
            const span = (name, value, start, end = start) => ({ name, value, start: padding + start, end: padding + end });
            const expected = [
                span("timeout", 5, 5, 6), span("recv_timeout", 1000, 6),
                span("read_deadline", 2000, 4), span("elapsed budget", 3000, 7),
            ];
            const source = lines.join(separator);
            assert.deepEqual(timeoutBudgets("src/service.rs", source), expected);
            for (let line = 1; line <= lines.length; line++) {
                assert.deepEqual(timeoutBudgets("src/service.rs", source, line, line),
                    expected.filter(budget => budget.start <= line && line <= budget.end));
            }
            const js = [...Array(padding).fill(""), "const readDeadlineMs", " = 1_000 *", " 2; run({ timeout: 5 });"];
            assert.deepEqual(timeoutBudgets("scripts/frontend-budget-test.mjs", js.join(separator)), [
                span("readDeadlineMs", 2000, 1, 3), span("timeout", 5, 3),
            ]);
        }
    }
});

test("the contracts gate finishes on a long malformed Rust attribute run", (t) => {
    const { write, run } = fixture(t);
    const attributes = "#[test]\n#[" + "]]\n#[".repeat(4096) + "\n";
    write("src/service.rs", attributes + sample("1_001"));
    const result = run("contracts", { timeout: 5000 });
    assert.ifError(result.error);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /timeout increased/);
});

test("the compiler gate requires a matching base diagnostic and always rejects unlisted retries", (t) => {
    const { cwd, write, run } = fixture(t);
    write("src/test.rs", "\n" + compilerSource + "fn added() {}\n");
    const clock = (name) => `clock in test ${name}: use an injected or paused clock (tokio::time::Instant::now)`;
    const retry = "retry in test retrying: do not mask assertion failures";
    const record = (line, message) => JSON.stringify({
        reason: "compiler-message",
        message: {
            code: { code: "test_flake" },
            message,
            spans: [{ file_name: "src/test.rs", is_primary: true, column_start: 1, line_start: line, line_end: line }],
        },
    });
    write("bin/cargo", `#!/usr/bin/env node
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
assert.equal(readFileSync("src/test.rs", "utf8"), ${JSON.stringify(compilerSource)});
assert.deepEqual(process.argv.slice(-2), ["-p", "fixture"]);
console.log(${JSON.stringify(record(1, clock("first")))});
console.log(${JSON.stringify(record(4, retry))});
`);
    chmodSync(join(cwd, "bin/cargo"), 0o755);
    const result = run("rust", {
        input: [
            record(2, clock("first")), record(3, clock("tests::legacy")), record(4, clock("unpaused")),
            record(5, retry), record(6, clock("added")),
        ].join("\n"),
        env: { PATH: `${join(cwd, "bin")}:${process.env.PATH}` },
    }, "test-flake-fixture.so", "-p", "fixture");
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /Inherited test flake: .*src\/test.rs:2:1: clock in test first/);
    assert.match(result.stderr, /^src\/test.rs:4:1: clock in test unpaused/m);
    assert.match(result.stderr, /^src\/test.rs:5:1: retry in test retrying/m);
    assert.match(result.stderr, /^src\/test.rs:6:1: clock in test added/m);
    assert.doesNotMatch(result.stderr, /tests::legacy/);
});

test("JMODGUARD_REQUIRE_DESCENDANT=1 accepts an ancestor base and falls back for non-ancestor or missing bases", (t) => {
    const { git, write, run } = fixture(t);
    const asAuthor = (...args) => git("-c", "user.name=Fixture", "-c", "user.email=fixture", ...args);
    const base = git("rev-parse", "HEAD");
    write("src/service.rs", sample("1_001"));
    asAuthor("commit", "-qam", "descendant raises timeout");
    const descendant = git("rev-parse", "HEAD");
    git("update-ref", "refs/remotes/origin/main", descendant);

    const againstAncestor = run("contracts", {
        env: {
            GITHUB_EVENT_NAME: "push",
            JMODGUARD_DIFF_BASE: base,
            JMODGUARD_DIFF_HEAD: descendant,
            JMODGUARD_REQUIRE_DESCENDANT: "1",
        },
    });
    assert.equal(againstAncestor.status, 1, againstAncestor.stderr);
    assert.match(againstAncestor.stderr, /timeout increased/);

    // Checking out an older commit when validated_sha is a newer descendant must
    // not compare backwards against the newer commit (or throw on missing SHA).
    write("src/service.rs", sample("900"));
    asAuthor("commit", "-qam", "newer shrinks timeout");
    const newer = git("rev-parse", "HEAD");
    git("checkout", "-q", "--detach", base);
    const nonAncestor = run("contracts", {
        env: {
            GITHUB_EVENT_NAME: "push",
            JMODGUARD_DIFF_BASE: newer,
            JMODGUARD_DIFF_HEAD: base,
            JMODGUARD_REQUIRE_DESCENDANT: "1",
        },
    });
    assert.equal(nonAncestor.status, 0, nonAncestor.stderr);

    const missingBase = run("contracts", {
        env: {
            GITHUB_EVENT_NAME: "push",
            JMODGUARD_DIFF_BASE: "f".repeat(40),
            JMODGUARD_DIFF_HEAD: base,
            JMODGUARD_REQUIRE_DESCENDANT: "1",
        },
    });
    assert.equal(missingBase.status, 0, missingBase.stderr);

    // An orphan commit with no common ancestor with origin/main must fall back
    // to HEAD^ / empty tree instead of crashing in git merge-base.
    git("checkout", "-q", "--orphan", "unrelated-release");
    write("src/service.rs", sample("1_000"));
    asAuthor("add", "src/service.rs", "tools/test-flake-allowlist.tsv");
    asAuthor("commit", "-qm", "orphan root");
    const orphan = git("rev-parse", "HEAD");
    const unrelated = run("contracts", {
        env: {
            GITHUB_EVENT_NAME: "push",
            JMODGUARD_DIFF_BASE: newer,
            JMODGUARD_DIFF_HEAD: orphan,
            JMODGUARD_REQUIRE_DESCENDANT: "1",
        },
    });
    assert.equal(unrelated.status, 0, unrelated.stderr);
});

test("test cost distinguishes churn, inline tests, production growth and PR justification", t => {
    const { cwd, git, write, run } = fixture(t);
    const file = "scripts/frontend-state-tests/01-cases.mjs";
    const env = { GITHUB_EVENT_NAME: "pull_request", GITHUB_EVENT_PATH: join(cwd, "event.json") };
    write(file, "newCase();\n".repeat(50));
    const inventory = run("cost", { env }, "--inventory");
    assert.equal(inventory.status, 0, inventory.stderr);
    assert.match(inventory.stdout, /Tests and fixtures: 69, product: 3 nonblank lines.*-69 lines left/);
    const rewrite = run("cost", { env });
    assert.equal(rewrite.status, 0, rewrite.stderr);
    assert.match(rewrite.stdout, /::warning.*net 0, churn 100/);
    write("src/another.rs", "fn f() {}\n".repeat(100) + "#[cfg(test)]\nmod cases {\n" + "    case!();\n".repeat(27) + "}\n");
    write("event.json", JSON.stringify({ pull_request: { body: "" } }));
    const boundary = run("cost", { env });
    assert.equal(boundary.status, 0, "exactly 30% is allowed");
    assert.match(boundary.stdout, /net 30, churn 130.*product net 100/);
    write("tests/extra.rs", "case!();\n");
    const over = run("cost", { env });
    assert.equal(over.status, 1, over.stdout + over.stderr);
    assert.match(over.stderr, /::error .*CHANGES_REQUESTED.*Test cost:/);
    const explained = { body: "Test cost: exercise restart recovery" };
    write("event.json", JSON.stringify({ pull_request: explained }));
    const limited = run("cost", { env });
    assert.equal(limited.status, 1, "a reason alone cannot pass the project limit");
    assert.match(limited.stderr, /::error .*test-limit-exception/);
    write("event.json", JSON.stringify({ pull_request: { ...explained, labels: [{ name: "test-limit-exception" }] } }));
    assert.equal(run("cost", { env }).status, 0);
    write("src/product.rs", "fn f() {}\n".repeat(300));
    write("event.json", JSON.stringify({ pull_request: { body: "" } }));
    assert.equal(run("cost", { env }).status, 0, "enough production growth lifts the limit");
    rmSync(join(cwd, "src/product.rs"));

    git("add", "src", "scripts", "tests");
    const tree = git("write-tree");
    write(file, "unrelated checkout edit");
    const previous = process.cwd();
    process.chdir(cwd);
    t.after(() => process.chdir(previous));
    const diff = testCost("HEAD", tree);
    const before = testCost(null, "HEAD"), after = testCost(null, tree);
    const render = body => report(diff, before, after, { head: { sha: tree }, body });
    const blocked = render("");
    assert.ok(blocked.includes(`state=CHANGES_REQUESTED head=${tree}`));
    assert.match(blocked, /🚫 CHANGES REQUESTED[\s\S]*Required change[\s\S]*Test cost:/);
    assert.ok(blocked.includes("| 🧪 Tests and fixtures | 69 | +81 | −50 | **+31** | 100 |"));
    assert.match(render("Test cost: restart"), /state=ADVISORY[\s\S]*Explanation provided[\s\S]*31\.00%/);

    const bot = { login: "github-actions[bot]" }, state = "CHANGES_REQUESTED";
    const reviews = [{ user: bot, state, id: 1, body: "Another workflow" }];
    const writes = [];
    const api = (path, _flag, verb, ...args) => {
        if (!verb) return reviews;
        writes.push([path, verb]);
        if (verb !== "POST") return;
        assert.ok(args.includes("event=REQUEST_CHANGES") && args.includes("commit_id=" + tree));
        const body = args.at(-1).slice(5);
        const review = { user: bot, state, id: 2, body, commit_id: tree };
        reviews.push(review, { ...review, user: { login: "human" }, id: 3 });
        return review;
    };
    const sync = body => syncReview(api, 42, { head: { sha: tree }, body }, diff);
    sync("");
    sync("");
    sync("Test cost: restart");
    assert.deepEqual(writes, [["pulls/42/reviews", "POST"], ["pulls/42/reviews/2/dismissals", "PUT"]]);
});

test("past the project limit only tests beyond a PR's own allowance are blocked", () => {
    const render = (growth, product, tests, uncounted = 0) => {
        const after = { added: tests, product: 1000 };
        const diff = { added: Math.max(0, growth), removed: Math.max(0, -growth), growth, churn: Math.abs(growth),
            productAdded: product, productRemoved: 0, product, uncounted };
        return report(withLimit(diff, after), after, after, { head: { sha: "abc" }, body: "Test cost: restart" });
    };
    assert.match(render(1, 0, 300), /state=PASS[\s\S]*room for \*\*0\*\*/);
    assert.match(render(1, 0, 301), /state=CHANGES_REQUESTED[\s\S]*at least 1 low-value test line,[\s\S]*test-limit-exception/);
    assert.match(render(5, 10, 400), /at least 2 low-value test lines/);
    assert.match(render(3, 10, 400), /state=PASS/);
    assert.match(render(-5, 0, 400), /state=ADVISORY[\s\S]*Cleanup/);
    assert.match(render(0, 100, 200), /state=PASS/);
    assert.match(render(0, 0, 200, 30), /state=ADVISORY[\s\S]*Uncounted tests grew/);
});

test("one test cost comment survives edits and a reverted diff", () => {
    const marker = "<!-- jmodguard-test-cost -->";
    const comments = Array(100).fill({ user: { login: "author" }, body: marker });
    const writes = [];
    const api = (path, _flag, verb, _field, body) => {
        if (!verb) return path.endsWith("page=1") ? comments.slice(0, 100) : comments.slice(100);
        writes.push([verb, path]);
        comments[100] = { id: 7, user: { login: "github-actions[bot]" }, body: body.slice(5) };
    };
    for (const body of [null, marker, marker, marker + " changed", null, null]) updateComment(api, 42, body);
    assert.deepEqual(writes, [["POST", "issues/42/comments"], ["PATCH", "issues/comments/7"], ["PATCH", "issues/comments/7"]]);
    const comment = comments[100], from = comment.body;
    assert.match(from, /No Rust or Web UI[\s\S]*- \[ \] 🔄 \*\*Re-run test cost\*\*$/);
    const click = { action: "edited", issue: { number: 42, pull_request: {}, state: "open" }, comment, changes: { body: { from } } };
    comment.body = from.replace("[ ]", "[x]").replaceAll("\n", "\r\n");
    assert.equal(reportNumber(click), 42);
    assert.equal(reportNumber({ ...click, comment: { ...comment, user: { login: "author" } } }), undefined);
    assert.equal(reportNumber({ ...click, comment: { ...comment, body: comment.body + " changed" } }), undefined);
    updateComment(api, 42, null);
    assert.equal(comments[100].body, from);
    assert.equal(reportNumber({ ...click, comment: comments[100], changes: { body: { from: comment.body } } }), undefined);
});

test("only the slowest qualifying frontend result is annotated", async () => {
    const pass = ms => ({ type: "test:pass", data: { name: "case", details: { duration_ms: ms } } });
    const warnings = [];
    for await (const line of slowTests([pass(9999)])) warnings.push(line);
    assert.equal(warnings.length, 0);
    for await (const line of slowTests([pass(11000), pass(10000)])) warnings.push(line);
    assert.equal(warnings.length, 1);
    assert.match(warnings[0], /::warning.*11000 ms/);
});
