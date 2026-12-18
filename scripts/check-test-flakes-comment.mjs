import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { setTimeout as wait } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { explained, testAllowance, testCost } from "./check-test-flakes.mjs";

const marker = "<!-- jmodguard-test-cost -->";
function percent(numerator, denominator) {
    if (denominator <= 0) return "n/a";
    const value = 100 * numerator / denominator;
    if (value && Math.abs(value) < 0.01) return value > 0 ? "<0.01%" : ">-0.01%";
    return value.toFixed(2) + "%";
}
const signed = n => n > 0 ? "+" + n : String(n);

const gap = inventory => Math.max(0, inventory.added - testAllowance(inventory.product));
// Initial snapshot in #1378. Keep the reference fixed across PRs.
const initialGap = gap({ added: 217711, product: 156748 });

function progress(before, after) {
    const start = gap(before), end = gap(after);
    const reduction = Math.max(0, before.added - after.added);
    const contribution = Math.min(reduction, Math.max(0, start - end));
    const change = before.product && after.product ?
        signed(Number((100 * (after.added / after.product - before.added / before.product)).toFixed(3))) + " percentage points" : "n/a";
    const overall = initialGap - end;
    const summary = overall ? `has ${overall < 0 ? "grown" : "shrunk"} by ${Math.abs(overall)} lines (${percent(Math.abs(overall), initialGap)})` : "is unchanged";
    return [
        `**Cleanup toward 30%** · ${change} · ${start} → ${end} lines above goal`,
        reduction ? `- **This PR** removes ${reduction} net test lines` +
            (start ? ` and closes ${contribution} lines (${percent(contribution, start)}) of the prior gap through test reductions.` : ".") :
            "- **This PR** makes no net test reduction.",
        `- **Since [#1378](https://github.com/jatmn/jModGuard/issues/1378)** (\`ede9f5f\`) the gap ${summary}, including production changes.`,
    ].join("\n");
}

export function report(diff, before, after, pr) {
    const { added, removed, growth, churn, productAdded, productRemoved, product, over, warn } = diff;
    const gate = over && !explained(pr.body) ? "**Explanation required** — add a `Test cost:` line explaining the distinct risk and why cheaper tests cannot cover it." :
        over ? "**Explanation present** — reviewers should verify the justification." : "**No explanation required.**";
    const notes = [];
    if (!churn && !productAdded && !productRemoved) notes.push("No measured Rust or Web UI changes. General tooling is excluded.");
    if (warn) notes.push("Review fixture reuse, duplicate cases and avoidable waits.");
    if (productAdded && !churn) notes.push("Production changed without test edits. Identify the existing regression check or the missing case.");
    if (growth < 0) notes.push("Verify removed assertions are redundant or the behavior was retired.");
    return [
        marker,
        "### Test cost · `" + pr.head.sha.slice(0, 8) + "`",
        "",
        gate,
        ...(over ? ["Net test growth is at least 30 lines and exceeds the 30% allowance."] : []),
        "",
        "| Nonblank lines | Base | Added | Removed | Net | After merge |",
        "|:--|--:|--:|--:|--:|--:|",
        `| Production | ${before.product} | +${productAdded} | −${productRemoved} | ${signed(product)} | ${after.product} |`,
        `| Tests and fixtures | ${before.added} | +${added} | −${removed} | ${signed(growth)} | ${after.added} |`,
        `| Tests / production | ${percent(before.added, before.product)} | ${percent(added, productAdded)} | — | ${percent(growth, product)} | ${percent(after.added, after.product)} |`,
        "",
        `**Test churn** ${churn} lines added + removed.`,
        "",
        progress(before, after),
        ...notes.map(note => "\n" + note),
        "",
        "[Policy](https://github.com/jatmn/jModGuard/blob/main/docs/CI.md#test-cost) · Rust and Web UI estimates only. No executed-line coverage measured. Net ratio needs positive production growth.",
    ].join("\n");
}

export function updateComment(api, number, body) {
    const path = `issues/${number}/comments`;
    for (let page = 1; ; page++) {
        const comments = api(`${path}?per_page=100&page=${page}`);
        const existing = comments.find(c => c.user?.login === "github-actions[bot]" && c.body?.startsWith(marker));
        if (existing) {
            const next = body ?? marker + "\nNo Rust or Web UI line changes remain.";
            if (existing.body !== next) api(`issues/comments/${existing.id}`, "-X", "PATCH", "-f", "body=" + next);
            return;
        }
        if (comments.length < 100) break;
    }
    if (body) api(path, "-X", "POST", "-f", "body=" + body);
}

// GitHub can retain the opening base SHA after regenerating the merge against newer main.
// Match the exact GitHub merge and its PR parent, then measure against its first parent.
export function matchesMerge(pr, merge, head) {
    return pr.state === "open" && pr.base.ref === "main" && pr.mergeable === true &&
        pr.merge_commit_sha === merge && pr.head.sha === head;
}

async function main() {
    const { number } = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, "utf8"));
    const run = (cmd, ...args) => execFileSync(cmd, args, { encoding: "utf8", maxBuffer: 32 * 1024 * 1024 }).trim();
    const api = (path, ...args) => JSON.parse(run("gh", "api", `repos/${process.env.GITHUB_REPOSITORY}/${path}`, ...args));
    const current = () => api(`pulls/${number}`);
    // GitHub regenerates the merge ref asynchronously. Inspect blobs only, never run PR code.
    for (let attempt = 0; attempt < 5; attempt++) {
        if (attempt) await wait(3000);
        const pr = current();
        if (pr.state !== "open" || pr.base.ref !== "main") return;
        if (pr.mergeable === false) {
            return updateComment(api, number, marker + "\nTest cost unavailable until merge conflicts are resolved.");
        }
        if (pr.mergeable == null) continue;
        try {
            run("git", "-c", "credential.helper=!gh auth git-credential", "fetch", "--no-tags", "--depth=2",
                "origin", `refs/pull/${number}/merge`);
        } catch (error) {
            if (attempt === 4) throw error;
            continue;
        }
        const [merge, base, head] = run("git", "rev-parse", "FETCH_HEAD", "FETCH_HEAD^1", "FETCH_HEAD^2").split("\n");
        if (!matchesMerge(pr, merge, head)) continue;
        const diff = testCost(base, merge);
        const measured = diff.churn || diff.productAdded || diff.productRemoved || explained(pr.body);
        const before = measured && testCost(null, base);
        const after = measured && testCost(null, merge);
        const live = current();
        if (!matchesMerge(live, merge, head)) return;
        return updateComment(api, number, measured ? report(diff, before, after, live) : null);
    }
    throw new Error("GitHub has no current merge ref for this PR");
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
