import { execFileSync } from "node:child_process";
import { cpSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join, relative, resolve } from "node:path";
import { createInterface } from "node:readline";
import { Readable } from "node:stream";
import { fileURLToPath, pathToFileURL } from "node:url";

const allowlistPath = "tools/test-flake-allowlist.tsv";
const maxBuffer = 64 * 1024 * 1024;
const git = (...args) => execFileSync("git", args, { encoding: "utf8", maxBuffer });
const rev = (ref) => {
    try {
        return git("rev-parse", "--verify", "--quiet", ref + "^{commit}").trim();
    } catch (error) {
        if (error.status !== 1 && error.status !== 128) throw error;
        return undefined;
    }
};

const isAncestor = (ancestor, descendant) => {
    try {
        git("merge-base", "--is-ancestor", ancestor, descendant);
        return true;
    } catch (error) {
        if (error.status !== 1 && error.status !== 128) throw error;
        return false;
    }
};

const mergeBase = (a, b) => {
    try {
        return git("merge-base", a, b).trim();
    } catch (error) {
        if (error.status !== 1 && error.status !== 128) throw error;
        return undefined;
    }
};

function baseRevision() {
    const head = rev("HEAD");
    const rawEventBase = process.env.JMODGUARD_DIFF_BASE;
    const eventBase = process.env.JMODGUARD_REQUIRE_DESCENDANT === "1" ?
        (rawEventBase && /^[0-9a-f]{40}$/.test(rawEventBase) && head &&
            rev(rawEventBase) && isAncestor(rawEventBase, head) ? rawEventBase : "") :
        rawEventBase;
    const base = eventBase && !/^0+$/.test(eventBase) ?
        rev(eventBase) : rev(process.env.JMODGUARD_PREFLIGHT_BASE || "origin/main");
    if (eventBase && !/^0+$/.test(eventBase) && !base) {
        throw new Error("Cannot verify the CI base for the test flake checks");
    }
    if (base && process.env.GITHUB_EVENT_NAME === "pull_request" &&
        rev("HEAD^2") === process.env.JMODGUARD_DIFF_HEAD) {
        const mainParent = rev("HEAD^1");
        // GitHub can regenerate the merge checkout after main advances while
        // still supplying the earlier base SHA in the pull request event.
        const checkedOutMerge = head === process.env.GITHUB_SHA &&
            /^refs\/pull\/[1-9]\d*\/merge$/.test(process.env.GITHUB_REF ?? "");
        if (mainParent === base ||
            checkedOutMerge && mergeBase(base, mainParent) === base) return mainParent;
    }
    if (base && eventBase && !/^0+$/.test(eventBase) &&
        process.env.GITHUB_EVENT_NAME !== "pull_request") return base;
    const common = base && base !== head ? mergeBase(base, head) : undefined;
    if (common) return common;
    if (head && git("status", "--porcelain", "-z")) return head;
    return rev("HEAD^") || git("hash-object", "-t", "tree", "--stdin").trim();
}

const keyOf = ({ kind, file, test }) => [kind, file, test].join("\t");

export function readAllowlist(text) {
    const entries = new Map();
    for (const row of text.split("\n")) {
        if (!row || row.startsWith("#")) continue;
        const [kind, file, test, limit, issue, extra] = row.split("\t");
        if (!["clock", "sleep", "retry"].includes(kind) || !file || !test ||
            !/^[1-9]\d*$/.test(limit) || !Number.isSafeInteger(Number(limit)) || !/^#[1-9]\d*$/.test(issue) ||
            extra !== undefined) throw new Error(`Invalid row in ${allowlistPath}: ${row}`);
        const key = keyOf({ kind, file, test });
        if (entries.has(key)) throw new Error(`Duplicate entry in ${allowlistPath}: ${key}`);
        entries.set(key, { limit: Number(limit), issue });
    }
    return entries;
}

function checkShrink(before, after) {
    const violations = [];
    for (const [key, current] of after) {
        const old = before.get(key);
        if (!old || current.limit > old.limit || current.issue !== old.issue) {
            violations.push(`${allowlistPath}: exception must shrink or stay unchanged (${key})`);
        }
    }
    return violations;
}

function repository(base, head) {
    // The PR reporter only reads Git objects. Never materialize the proposed tree.
    const revisions = head ? [base, head] : [base];
    const files = new Map();
    const original = new Set(git("ls-tree", "-r", "--name-only", "-z", base).split("\0"));
    const changed = git("diff", "--name-only", "-z", "--no-renames", ...revisions, "--").split("\0");
    const untracked = head ? [] : git("ls-files", "--others", "--exclude-standard", "-z").split("\0");
    for (const file of [...changed, ...untracked].filter(Boolean)) {
        const hunks = original.has(file) ?
            [...git("--literal-pathspecs", "diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--unified=0", ...revisions, "--", file)
                .matchAll(/^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/gm)]
                .map(([, oldStart, oldCount, start, count]) => (
                    { oldStart: +oldStart, oldCount: +(oldCount ?? 1), start: +start, count: +(count ?? 1) }
                )) : [];
        files.set(file, hunks);
    }
    const current = head && new Set(git("ls-tree", "-r", "--name-only", "-z", head).split("\0"));
    const before = (file) => original.has(file) ? git("cat-file", "blob", `${base}:${file}`) : "";
    return {
        files,
        before,
        after: head ? (file) => current.has(file) ? git("cat-file", "blob", `${head}:${file}`) : "" :
            (file) => lstatSync(file, { throwIfNoEntry: false })?.isFile() ? readFileSync(file, "utf8") : "",
        original,
        baseLine(file, line) {
            let offset = 0;
            for (const { oldCount, start, count } of files.get(file) ?? []) {
                // A delete-only hunk starts at the preceding line on the head side.
                if (line < start + (count || 1)) break;
                offset += oldCount - count;
            }
            return line + offset;
        },
        modified(file, start, end = start) {
            return !original.has(file) || files.get(file)?.some((hunk) =>
                hunk.count && hunk.start <= end && hunk.start + hunk.count > start
            );
        },
    };
}

function frontendTest(file) {
    return /^scripts\/(?:frontend.*|administration-state-test|package-webui-test)\.mjs$/.test(file);
}

// Tooling tests and data fixtures sit outside the 30% limit. Report them by file
// name so that counted tests cannot move there unnoticed.
function uncountedTest(file) {
    // ci-run-timed-cargo-test.sh runs tests and is not one.
    return !/^vendor\/|\.lock$|\/ci-run-/.test(file) &&
        /(?:^|\/)(?:tests|fixtures|test_fixtures)\/|[-_.](?:self)?(?:tests?|fixtures?)\.\w+$/.test(file);
}

export const testAllowance = product => Math.floor(3 * Math.max(0, product) / 10);

// The same zero-context Git hunks and Rust test ranges drive timeout checks.
// Count each side independently so a rewrite cannot hide behind zero net growth.
export function testCost(base, head) {
    const repo = repository(base ?? git("hash-object", "-t", "tree", "--stdin").trim(), head);
    let added = 0, removed = 0, productAdded = 0, productRemoved = 0, uncounted = 0;
    const touched = [];
    const nonblank = text => text.split("\n").filter(line => line.trim()).length;
    for (const [file, hunks] of repo.files) {
        const rust = /^(?:src|crates|tests)\/.*\.rs$/.test(file);
        const uiTest = frontendTest(file);
        if (!rust && !uiTest && !/^frontend\/.*\.(?:js|d\.ts|html|css)$/.test(file)) {
            if (uncountedTest(file)) uncounted += nonblank(repo.after(file)) - nonblank(repo.before(file));
            continue;
        }
        function count(text, side) {
            const isTest = rust ? rustTestSection(file, text) : () => uiTest;
            const ranges = new Set();
            for (const h of hunks) {
                const start = side === 1 ? h.start : h.oldStart;
                const size = side === 1 ? h.count : h.oldCount;
                for (let i = start; i < start + size; i++) ranges.add(i);
            }
            let offset = 0, tests = 0;
            for (const [index, line] of text.split("\n").entries()) {
                if (line.trim() && (!repo.original.has(file) || ranges.has(index + 1))) {
                    if (isTest(offset)) tests++;
                    else if (side === 1) productAdded++;
                    else productRemoved++;
                }
                offset += line.length + 1;
            }
            return tests;
        }
        const plus = count(repo.after(file), 1), minus = count(repo.before(file), -1);
        added += plus;
        removed += minus;
        if (plus + minus) touched.push({ file, churn: plus + minus, plus, minus });
    }
    const product = productAdded - productRemoved;
    const growth = added - removed, churn = added + removed;
    const over = growth >= 30 && growth > testAllowance(product);
    return { added, removed, growth, churn, productAdded, productRemoved, product, touched, over, uncounted, warn: over || churn >= 100 };
}

// Lines left before the project reaches 30%. Negative when it is over.
export const room = inventory => testAllowance(inventory.product) - inventory.added;

// Past the limit, a PR may only add tests within 30% of its own production growth.
// `limited` is the number of test lines the PR must still remove.
export const withLimit = (diff, after) => (
    { ...diff, limited: Math.max(0, Math.min(-room(after), diff.growth - testAllowance(diff.product))) }
);

export const explained = body => /^Test cost:[ \t]+\S/im.test(body ?? "");

const limitLabel = "test-limit-exception";
const testCostFix = "Add a `Test cost:` line to the PR description naming the recorded failure or high-risk contract and why cheaper tests cannot cover it.";
const limitFix = limited => "The project would be over its limit of 30 test lines per 100 production lines. " +
    `Remove at least ${limited} low-value test line${limited === 1 ? "" : "s"}, here or elsewhere in the project. ` +
    `Only the owner can grant an exception, with the \`${limitLabel}\` label and a \`Test cost:\` line.`;

// The change a PR still needs, or an empty string.
export function requiredFix({ over, limited }, pr) {
    if (limited && !(explained(pr.body) && pr.labels?.some(label => label.name === limitLabel))) return limitFix(limited);
    return over && !explained(pr.body) ? testCostFix : "";
}

export function testCostVerdict(diff, pr) {
    if (requiredFix(diff, pr)) return "CHANGES_REQUESTED";
    if (diff.warn || diff.limited || diff.growth < 0 || diff.uncounted >= 30) return "ADVISORY";
    return diff.churn || diff.productAdded || diff.productRemoved ? "PASS" : "NO_CHANGES";
}

function checkCost(inventory) {
    const project = testCost(null);
    const ratio = project.product ? (100 * project.added / project.product).toFixed(1) + "%" : "n/a";
    const summary = `Tests and fixtures: ${project.added}, product: ${project.product} nonblank lines. Test/product: ${ratio} (limit 30%, ${room(project)} lines left).`;
    if (inventory) {
        console.log(`${summary}\nNot counted: ${project.uncounted} lines of tooling tests and data fixtures.`);
        return;
    }
    const diff = withLimit(testCost(baseRevision()), project);
    const { added, removed, growth, churn, product, touched, over, warn, limited } = diff;
    const message = `Tests +${added}/-${removed} (net ${growth}, churn ${churn}), product net ${product} nonblank lines.`;
    console.log(`${message}\n${summary}`);
    for (const { file, plus, minus } of touched.sort((a, b) => b.churn - a.churn).slice(0, 5)) {
        console.log(`  ${JSON.stringify(file)} +${plus}/-${minus}`);
    }
    if (!warn && !limited) return;
    console.log(`::warning title=Review test cost::${message} ${limited ? limitFix(limited) : "Check fixture reuse, unique failures and timing."}`);
    if ((over || limited) && process.env.GITHUB_EVENT_NAME === "pull_request") {
        const { pull_request: pr } = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, "utf8"));
        const fix = requiredFix(diff, pr);
        if (fix) {
            console.error(`::error title=Test cost — CHANGES_REQUESTED::${message} ${fix}`);
            process.exitCode = 1;
        }
    }
}

function runnerFile(file) {
    return file === ".config/nextest.toml" || file === "nextest.toml" ||
        /^\.github\/workflows\//.test(file) || /^scripts\/ci-[^/]*\.(?:mjs|sh)$/.test(file);
}

const rustUnit = { nanos: 1e-6, micros: 1e-3, millis: 1, secs: 1000, secs_f64: 1000, secs_f32: 1000, mins: 60000 };
const rustDuration = String.raw`(?:(?:std|tokio)::time::)?Duration::from_(nanos|micros|millis|secs_f64|secs_f32|secs|mins)\s*\(\s*([\d_]+(?:\.\d+)?)\s*\)`;
const budgetName = String.raw`\w*(?:timeout|deadline|time_budget)`;

function rustTestSection(file, text) {
    if (/^(?:tests\/|crates\/integration-tests\/)|\/(?:test_support\/|signing_fixture\.rs$|process_ready_test_lock\.rs$)/.test(file)) return () => true;
    if (/(?:\/tests?[/.]|(?:^|\/)(?:test(?:s|_\w*)|\w+_tests?)\.rs$)/.test(file)) return () => true;
    // Repository Rust is rustfmt-formatted. Recognize inline test functions and
    // cfg(test) fixture modules by the indentation of their closing brace.
    const testAttribute = /^ *#\[(?:cfg\((?:test|feature = "test-support"|any\(test, feature = "test-support"\))\)|(?:[\w:]+::)?test)(?:\]|\([^\n]*\)\])/;
    const followingAttribute = /^[ \t]*#\[[^\]]*\]/;
    const nextClosing = new Map();
    const nextDeclaration = [];
    const candidates = [];
    let offset = text.length + 1;
    for (const line of text.split("\n").reverse()) {
        const lineEnd = offset - 1;
        offset = lineEnd - line.length;
        const indent = /^ */.exec(line)[0].length;
        const declaration = nextDeclaration[indent];
        if (declaration && testAttribute.test(line)) {
            candidates.push({ start: offset, ...declaration });
        }
        // Within each run of attributes, remember the furthest declaration
        // reachable for each indent. A declaration may be more indented than
        // its marker, while a closing brace must have the marker's indent.
        if (!followingAttribute.test(line)) nextDeclaration.length = 0;
        if (/\b(?:mod|fn)\b/.test(line)) {
            const singleLine = /(?:;|\})\s*(?:\/\/.*)?$/.test(line);
            for (let depth = nextDeclaration.length; depth <= indent; depth++) {
                nextDeclaration.push({ lineEnd, end: singleLine ? lineEnd : nextClosing.get(depth) ?? text.length });
            }
        }
        if (line[indent] === "}") nextClosing.set(indent, lineEnd);
    }

    // A declaration consumes its line, including any potential marker there.
    const sections = [];
    let previousDeclarationEnd = -1;
    for (const { start, lineEnd, end } of candidates.reverse()) {
        if (start <= previousDeclarationEnd) continue;
        sections.push([start, end]);
        previousDeclarationEnd = lineEnd;
    }
    return (index) => sections.some(([start, end]) => index >= start && index < end);
}

export function timeoutBudgets(file, text, firstLine = 1, lastLine = Infinity) {
    const found = [];
    function collect(regex, classify, inScope = () => true) {
        // Both ends of every match advance in source order within this regex pass.
        let line = 1;
        let newline = text.indexOf("\n");
        function lineAt(offset) {
            while (newline !== -1 && newline < offset) {
                line++;
                newline = text.indexOf("\n", newline + 1);
            }
            return line;
        }
        for (const match of text.matchAll(regex)) {
            const start = lineAt(match.index);
            if (start > lastLine) break;
            const end = lineAt(match.index + match[0].length);
            if (end < firstLine || !inScope(match.index)) continue;
            const [name, value] = classify(match);
            found.push({ name, value, start, end });
        }
    }
    if (file.endsWith(".rs")) {
        const inTest = rustTestSection(file, text);
        const duration = (value, unit) => Number(value.replaceAll("_", "")) * rustUnit[unit];
        collect(new RegExp(String.raw`\b((?:[\w:]+::)?(?:timeout|recv_timeout|wait_timeout))\s*\(\s*` + rustDuration, "g"),
            ([, name, unit, value]) => [name.split("::").at(-1), duration(value, unit)], inTest);
        collect(new RegExp(String.raw`\b(?=` + budgetName + String.raw`)(\w+)[ \t]*(?::[^=\n]+)?=\s*` + rustDuration, "gi"),
            ([, name, unit, value]) => [name, duration(value, unit)], inTest);
        collect(new RegExp(String.raw`\belapsed\s*\(\s*\)\s*<=?\s*` + rustDuration, "g"),
            ([, unit, value]) => ["elapsed budget", duration(value, unit)], inTest);
    }
    if (frontendTest(file)) {
        collect(/\b(timeout|\w*(?:Timeout|Deadline)(?:Ms)?)\s*[:=]\s*(\d+(?:_\d+)*)(?:\s*\*\s*(\d+(?:_\d+)*))?/g,
            ([, name, value, scale]) => [name, Number(value.replaceAll("_", "")) * Number((scale ?? "1").replaceAll("_", ""))]);
    }
    if (runnerFile(file)) {
        collect(/\b(period)\s*=\s*"(\d+)\s*(ms|s|m|h)"/g,
            ([, name, value, unit]) => [name, Number(value) * { ms: 1, s: 1000, m: 60000, h: 3600000 }[unit]]);
        collect(/\b(terminate-after|timeout-minutes|JMODGUARD_TEST_TIMEOUT_SEC)\s*[:=]\s*["']?(\d+)/g,
            ([, name, value]) => [name, Number(value)]);
    }
    return found;
}

function configuredRetries(file, text) {
    if (!runnerFile(file)) return [];
    const lines = [];
    for (const [index, line] of text.split("\n").entries()) {
        if (/^\s*#/.test(line)) continue;
        if (/(?:^|[\s"'=])--retries(?:[\s="'$]|$)/.test(line) && !/--retries[ =]+0\b/.test(line) ||
            /\bNEXTEST_RETRIES\s*[:=]\s*(?!["']?0\b)\S/.test(line) ||
            /^\s*retries\s*=\s*(?!0\b)\S/.test(line)) lines.push(index + 1);
    }
    return lines;
}

function contracts(repo, beforeList, afterList) {
    const errors = beforeList ? checkShrink(beforeList, afterList) : [];
    if (!existsSync(allowlistPath)) errors.push(`${allowlistPath}: retain the baseline file when it becomes empty`);
    for (const [file, hunks] of repo.files) {
        if (!file.endsWith(".rs") && !frontendTest(file) && !runnerFile(file)) continue;
        const after = repo.after(file);
        for (const line of configuredRetries(file, after)) {
            if (repo.modified(file, line)) errors.push(`${file}:${line}: nextest retries mask test failures`);
        }

        const paired = hunks.filter(({ oldCount, count }) => oldCount && count);
        if (!paired.length) continue;
        const first = paired[0], last = paired.at(-1);
        const before = timeoutBudgets(file, repo.before(file), first.oldStart, last.oldStart + last.oldCount - 1);
        const current = timeoutBudgets(file, after, first.start, last.start + last.count - 1);
        for (const { oldStart, oldCount, start, count } of paired) {
            const replaced = before.filter((budget) => budget.start < oldStart + oldCount && budget.end >= oldStart);
            const replacements = current.filter((budget) => budget.start < start + count && budget.end >= start);
            for (const budget of replacements) {
                const index = replaced.findIndex((old) => old.name === budget.name);
                if (index === -1) continue;
                const [old] = replaced.splice(index, 1);
                if (budget.value > old.value) {
                    errors.push(`${file}:${budget.start}: ${budget.name} increased; fix the test's synchronization`);
                }
            }
        }
    }
    return errors;
}

function finding(root, file, start, end, column, message) {
    const match = /^(sleep|clock|retry) in test (.*): /.exec(message);
    if (!match) throw new Error(`Unrecognized test flake diagnostic: ${message}`);
    return { file: relative(root, resolve(root, file)), start, end, column, message, kind: match[1], test: match[2] };
}

async function rustFindings(input = process.stdin, root = process.cwd()) {
    const findings = [];
    for await (const line of createInterface({ input, crlfDelay: Infinity })) {
        if (!line.startsWith("{")) {
            console.log(line);
            continue;
        }
        const data = JSON.parse(line);
        if (data.reason !== "compiler-message") continue;
        const { message } = data;
        if (message.code?.code !== "test_flake") {
            if (message.rendered) process.stderr.write(message.rendered);
            continue;
        }
        const span = message.spans.find((entry) => entry.is_primary);
        if (!span) throw new Error("Rust test flake diagnostic has no primary span");
        findings.push(finding(root, span.file_name, span.line_start, span.line_end, span.column_start, message.message));
    }
    return findings;
}

function runLocalDylint(root, library, rustflags, args) {
    if (!library) throw new Error("The Rust Dylint check needs the current local lint library");
    const env = { ...process.env };
    env.DYLINT_RUSTFLAGS = [env.RUSTFLAGS, ...rustflags].filter(Boolean).join(" ");
    delete env.RUSTFLAGS;
    delete env.CARGO_ENCODED_RUSTFLAGS;
    if (env.CARGO_TARGET_DIR) env.CARGO_TARGET_DIR = resolve(env.CARGO_TARGET_DIR);
    return execFileSync("cargo", [
        "dylint", "--no-metadata", "--fail-on-no-libraries", "--lib-path", resolve(library),
        "--", "--locked", "--message-format=json", ...args,
    ], { cwd: root, env, encoding: "utf8", maxBuffer, stdio: ["ignore", "pipe", "inherit"] });
}

async function runTestFlakeDylint(root, library, args) {
    const output = runLocalDylint(
        root,
        library,
        ["-A scalar_clip", "-A untyped_web_json", "--force-warn=test_flake"],
        args,
    );
    return rustFindings(Readable.from([output]), root);
}

async function runSimpleLintFixture(root, library, lintName, allowLints, testTargets) {
    const output = runLocalDylint(
        root,
        library,
        [`--force-warn=${lintName}`, ...allowLints.map((name) => `-A ${name}`)],
        testTargets.flatMap((target) => ["--test", target]),
    );
    const hits = [];
    for await (const line of createInterface({ input: Readable.from([output]), crlfDelay: Infinity })) {
        if (!line.startsWith("{")) continue;
        const data = JSON.parse(line);
        if (data.reason !== "compiler-message") continue;
        const { message } = data;
        if (message.code?.code !== lintName) continue;
        const span = message.spans.find((entry) => entry.is_primary);
        if (!span) throw new Error(`Rust ${lintName} diagnostic has no primary span`);
        hits.push(`${relative(root, resolve(root, span.file_name))}:${span.line_start}:${message.message}`);
    }
    return hits.sort();
}

async function runScalarClipFixture(root, library) {
    return runSimpleLintFixture(
        root,
        library,
        "scalar_clip",
        ["test_flake", "untyped_web_json"],
        ["scalar_clip"],
    );
}

async function runUntypedWebJsonFixture(root, library) {
    return runSimpleLintFixture(
        root,
        library,
        "untyped_web_json",
        ["test_flake", "scalar_clip"],
        ["untyped_web_json", "untyped_web_json_in_tests"],
    );
}

async function rustBaseline(base, library, packages) {
    const scratch = mkdtempSync(join(tmpdir(), "test-flake-base-"));
    try {
        const archive = join(scratch, "base.tar");
        const root = join(scratch, "source");
        mkdirSync(root);
        git("archive", "--format=tar", `--output=${archive}`, base);
        execFileSync("tar", ["-xf", archive, "-C", root]);
        // The API embeds generated frontend files, which are outside Git.
        if (existsSync("dist/frontend")) {
            cpSync("dist/frontend", join(root, "dist/frontend"), { recursive: true });
        }
        return await runTestFlakeDylint(root, library, ["--all-targets", ...packages]);
    } finally {
        rmSync(scratch, { recursive: true, force: true });
    }
}

async function eslintRunner() {
    const { ESLint } = createRequire(new URL("../tools/eslint/package.json", import.meta.url))("eslint");
    const { frontendTests } = await import("../tools/eslint/eslint.config.js");
    const root = process.cwd();
    const configFile = fileURLToPath(new URL("../tools/eslint/eslint.config.js", import.meta.url));
    const lint = new ESLint({ overrideConfigFile: configFile });
    // Baseline files can still contain helpers this change already removed.
    const baselineLint = new ESLint({
        overrideConfigFile: configFile,
        overrideConfig: { rules: { "jmodguard/no-local-shared-helper": "off" } },
    });
    const findings = (results) => results.flatMap((file) => file.messages.map((message) => {
        if (message.ruleId !== "jmodguard/test-flake") {
            throw new Error(`${file.filePath}:${message.line}: ${message.ruleId ?? "eslint"}: ${message.message}`);
        }
        return finding(root, file.filePath, message.line, message.endLine, message.column, message.message);
    }));
    return {
        current: async () => findings(await lint.lintFiles(frontendTests)),
        baseline: async (repo, files) => findings((await Promise.all(
            files.map((file) => baselineLint.lintText(repo.before(file), { filePath: file }))
        )).flat()),
    };
}

const occurrence = ({ file, start, end, column, message }) => JSON.stringify([file, start, end, column, message]);

async function enforce(repo, beforeList, afterList, findings, baseline) {
    const errors = [];
    const seen = new Set();
    const used = new Map();
    const pending = [];
    for (const hit of findings.sort((a, b) => a.file.localeCompare(b.file) || a.start - b.start || a.column - b.column)) {
        const key = keyOf(hit);
        // A library and its test binary can report the same source location.
        const location = `${hit.file}:${hit.start}:${hit.column}`;
        if (seen.has(`${location}\t${key}`)) continue;
        seen.add(`${location}\t${key}`);
        const diagnostic = `${location}: ${hit.message}`;
        if (repo.modified(hit.file, hit.start, hit.end)) {
            errors.push(diagnostic);
        } else if (afterList.has(key) || beforeList?.has(key)) {
            const count = (used.get(key) ?? 0) + 1;
            used.set(key, count);
            if (count > (afterList.get(key)?.limit ?? 0)) errors.push(diagnostic);
        } else if (hit.kind === "retry") {
            errors.push(diagnostic);
        } else {
            pending.push({ hit, diagnostic });
        }
    }
    if (pending.length) {
        const files = [...new Set(pending.map(({ hit }) => hit.file))];
        const inherited = new Set((await baseline(files)).map(occurrence));
        // Map the whole unchanged span back to the base. A second occurrence
        // of the same call in the test cannot stand in for a newly unmocked one.
        for (const { hit, diagnostic } of pending) {
            const previous = {
                ...hit,
                start: repo.baseLine(hit.file, hit.start),
                end: repo.baseLine(hit.file, hit.end),
            };
            if (inherited.has(occurrence(previous))) console.error(`Inherited test flake: ${diagnostic}`);
            else errors.push(diagnostic);
        }
    }
    return errors;
}

async function main() {
    const [mode, ...args] = process.argv.slice(2);
    if (mode === "cost") {
        if (args.length === 0) return checkCost(false);
        if (args.length === 1 && args[0] === "--inventory") return checkCost(true);
        throw new Error("Usage: cost [--inventory]");
    }
    const [library, ...packages] = args;
    if (mode === "rust-fixture") {
        const root = fileURLToPath(new URL("../tools/dylint/test-flake", import.meta.url));
        const findings = await runTestFlakeDylint(root, library, [
            "--test", "catch_unwind", "--test", "clock_sleep",
        ]);
        const retries = [
            "bound_fallback_swallows_failure", "fallback_after_failure", "retry_until_success",
            "swallow_failure", "swallow_failure_inside_assertion",
        ];
        const actual = findings.map(({ kind, file, test }) => `${kind}:${file}:${test}`).sort();
        const expected = [
            ...retries.map((test) => `retry:tests/catch_unwind.rs:${test}`),
            "clock:tests/clock_sleep.rs:std_clock_is_not_paused_by_tokio",
            "clock:tests/clock_sleep.rs:std_instant",
            "clock:tests/clock_sleep.rs:std_system_time",
            "clock:tests/clock_sleep.rs:tokio_after_resume",
            "clock:tests/clock_sleep.rs:tokio_before_later_pause",
            "clock:tests/clock_sleep.rs:tokio_unpaused",
            "sleep:tests/clock_sleep.rs:std_sleep",
            "sleep:tests/clock_sleep.rs:tokio_after_resume",
            "sleep:tests/clock_sleep.rs:tokio_before_later_pause",
            "sleep:tests/clock_sleep.rs:tokio_unpaused",
        ].sort();
        if (actual.join("\n") !== expected.join("\n")) {
            throw new Error(`Unexpected test_flake fixture diagnostics:\n${actual.join("\n")}`);
        }
        const scalarClipActual = await runScalarClipFixture(root, library);
        const scalarClipExpected = [
            "tests/scalar_clip.rs:4:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
            "tests/scalar_clip.rs:8:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
            "tests/scalar_clip.rs:16:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
            "tests/scalar_clip.rs:21:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
            "tests/scalar_clip.rs:25:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
            "tests/scalar_clip.rs:29:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
            "tests/scalar_clip.rs:34:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
            "tests/scalar_clip.rs:38:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
            "tests/scalar_clip.rs:42:clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take",
        ].sort();
        if (scalarClipActual.join("\n") !== scalarClipExpected.join("\n")) {
            throw new Error(`Unexpected scalar_clip fixture diagnostics:\n${scalarClipActual.join("\n")}`);
        }
        const untypedWebJsonActual = await runUntypedWebJsonFixture(root, library);
        const untypedWebJsonMessage =
            "do not return untyped axum::Json<serde_json::Value>; return a typed Serialize response struct instead";
        const untypedWebJsonExpected = [
            41, 53, 59, 86, 90, 94, 98, 102, 106, 110, 114, 119, 123, 127, 134, 138, 142, 146, 150,
            154, 161, 165, 170, 177, 181, 185, 189, 194, 198, 203, 207, 211, 215, 216, 221, 227,
            231, 235, 241, 248, 250, 254, 261, 265,
        ]
            .map((line) => `tests/untyped_web_json.rs:${line}:${untypedWebJsonMessage}`)
            .sort();
        if (untypedWebJsonActual.join("\n") !== untypedWebJsonExpected.join("\n")) {
            throw new Error(`Unexpected untyped_web_json fixture diagnostics:\n${untypedWebJsonActual.join("\n")}`);
        }
        console.log("dylint: test_flake, scalar_clip, and untyped_web_json fixtures passed");
        return;
    }
    if (!["contracts", "rust", "eslint"].includes(mode)) throw new Error("Select cost, contracts, rust or eslint");
    const base = baseRevision();
    const repo = repository(base);
    const before = repo.original.has(allowlistPath) ? readAllowlist(repo.before(allowlistPath)) : undefined;
    const after = readAllowlist(repo.after(allowlistPath));
    let errors;
    if (mode === "contracts") {
        errors = contracts(repo, before, after);
    } else if (mode === "rust") {
        errors = await enforce(repo, before, after, await rustFindings(), () => rustBaseline(base, library, packages));
    } else {
        const lint = await eslintRunner();
        errors = await enforce(repo, before, after, await lint.current(), (files) => lint.baseline(repo, files));
    }
    for (const error of errors) console.error(error);
    if (errors.length) process.exitCode = 1;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    await main();
}
