import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { setTimeout as wait } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { explained, requiredFix, room, testCost, testCostVerdict, withLimit } from "./check-test-flakes.mjs";

const marker = "<!-- jmodguard-test-cost -->";
const refresh = "- [ ] 🔄 **Re-run test cost**";

// GitHub lets editors of a comment toggle its checkboxes. Only accept that one edit.
export function reportNumber(event) {
    if (!event.issue) return event.number;
    const { issue, comment, changes } = event;
    if (event.action !== "edited" || !issue.pull_request || issue.state !== "open" ||
        comment?.user?.login !== "github-actions[bot]") return;
    const normalize = body => body?.replaceAll("\r\n", "\n").trimEnd();
    const before = normalize(changes?.body?.from);
    const after = normalize(comment.body);
    if (!before?.startsWith(marker) || !before.endsWith("\n" + refresh)) return;
    if (after?.replace(/^- \[[xX]\] /m, "- [ ] ") === before && after !== before) return issue.number;
}

function percent(numerator, denominator) {
    if (denominator <= 0) return "n/a";
    const value = 100 * numerator / denominator;
    if (value && Math.abs(value) < 0.01) return value > 0 ? "<0.01%" : ">-0.01%";
    return value.toFixed(2) + "%";
}
const lines = n => n.toLocaleString("en-US");
const signed = n => n > 0 ? "+" + lines(n) : lines(n);

function projectLimit(before, after) {
    const left = room(after);
    const icon = left < 0 ? "🚫" : 100 * after.added > 29 * after.product ? "⚠️" : "✅";
    return `#### 🎯 Project limit: 30%\n\n${icon} **${percent(after.added, after.product)}** after merge · ` +
        (left < 0 ? `**${lines(-left)}** lines over the limit` : `room for **${lines(left)}** more test lines (was ${lines(room(before))})`);
}

function verdictTitle(state, diff) {
    if (state === "CHANGES_REQUESTED") return "🚫 CHANGES REQUESTED";
    if (state === "NO_CHANGES") return "ℹ️ No measured changes";
    if (diff.limited) return "🔑 Exception granted";
    if (diff.over) return "📝 Explanation provided";
    if (diff.growth < 0) return "🧹 Cleanup";
    if (diff.warn) return "⚠️ Review test churn";
    if (state === "ADVISORY") return "🔍 Uncounted tests grew";
    return "✅ No explanation required";
}

function requiredChange(diff, pr) {
    return `Tests grew by **${lines(diff.growth)} lines** (production net **${signed(diff.product)}**).\n\n` +
        `**Required change** — ${requiredFix(diff, pr)}`;
}

export function report(diff, before, after, pr) {
    const { added, removed, growth, churn, productAdded, productRemoved, product, over, uncounted, warn } = diff;
    const state = testCostVerdict(diff, pr);
    const notes = [];
    if (over && state === "ADVISORY") notes.push("Check that the explanation identifies a distinct risk and rules out a cheaper fixture.");
    if (warn) notes.push("Check for duplicated setup, unrelated rewrites and avoidable waits.");
    if (growth < 0) notes.push("Check that no removed test guarded a recorded failure or a high-risk contract listed in AGENTS.md.");
    if (uncounted >= 30) notes.push(`Tooling tests and data fixtures, which the limit does not count, grew by ${lines(uncounted)} lines.`);
    const table = [
        "| Nonblank lines | Base | Added | Removed | Net | After merge |",
        "|:--|--:|--:|--:|--:|--:|",
        `| 🧪 Tests and fixtures | ${lines(before.added)} | +${lines(added)} | −${lines(removed)} | **${signed(growth)}** | ${lines(after.added)} |`,
        `| 🛠️ Production | ${lines(before.product)} | +${lines(productAdded)} | −${lines(productRemoved)} | **${signed(product)}** | ${lines(after.product)} |`,
        `| Tests / production | ${percent(before.added, before.product)} | ${percent(added, productAdded)} | — | ${percent(growth, product)} | **${percent(after.added, after.product)}** |`,
    ].join("\n");
    return [
        marker + `\n<!-- test-cost state=${state} head=${pr.head.sha} -->`,
        `### ${verdictTitle(state, diff)} · Test cost · \`${pr.head.sha.slice(0, 8)}\``,
        state === "CHANGES_REQUESTED" ? requiredChange(diff, pr) :
            state === "NO_CHANGES" ? "General tooling is outside the Rust and Web UI count." : "",
        table,
        `${warn && !over ? "⚠️ " : ""}**Test churn** · ${lines(churn)} lines added + removed`,
        notes.length ? "#### 🔎 Reviewer checks\n\n" + notes.map(note => "- " + note).join("\n") : "",
        "---",
        projectLimit(before, after),
        "---",
        "[Test cost policy](https://github.com/jatmn/jModGuard/blob/main/docs/CI.md#test-cost) · Rust and Web UI estimates only. No executed-line coverage measured. Net ratio needs positive production growth.",
    ].filter(Boolean).join("\n\n");
}

function* botEntries(api, path, prefix) {
    for (let page = 1; ; page++) {
        const entries = api(`${path}?per_page=100&page=${page}`);
        for (const entry of entries) {
            if (entry.user?.login === "github-actions[bot]" && entry.body?.startsWith(prefix)) yield entry;
        }
        if (entries.length < 100) return;
    }
}

export function updateComment(api, number, body) {
    const path = `issues/${number}/comments`;
    const [existing] = botEntries(api, path, marker);
    if (!existing && !body) return;
    const next = (body ?? marker + "\nℹ️ No Rust or Web UI line changes remain.") + "\n\n" + refresh;
    if (existing?.body === next) return;
    api(existing ? `issues/comments/${existing.id}` : path, "-X", existing ? "PATCH" : "POST", "-f", "body=" + next);
}

const reviewMarker = "<!-- jmodguard-test-cost-review -->";

// One request per unresolved violation. Never approve a PR or dismiss someone else's review.
export function syncReview(api, number, pr, diff) {
    const path = `pulls/${number}/reviews`;
    const active = [...botEntries(api, path, reviewMarker)].filter(r => r.state === "CHANGES_REQUESTED");
    if (testCostVerdict(diff, pr) === "CHANGES_REQUESTED") {
        if (active.length || pr.user?.login === "github-actions[bot]") return;
        const body = `${reviewMarker}\n### 🚫 Test cost · CHANGES REQUESTED\n\n${requiredChange(diff, pr)}\n\nThe Test cost comment shows the current requirement.`;
        const review = api(path, "-X", "POST", "-f", "event=REQUEST_CHANGES", "-f", "commit_id=" + pr.head.sha, "-f", "body=" + body);
        if (review.state !== "CHANGES_REQUESTED" || review.commit_id !== pr.head.sha) {
            throw new Error("Could not verify the test cost change request for this commit");
        }
    } else {
        for (const review of active) {
            api(`${path}/${review.id}/dismissals`, "-X", "PUT", "-f", "message=The test cost requirement is satisfied.");
        }
    }
}

// GitHub can retain the opening base SHA after regenerating the merge against newer main.
// Match the exact GitHub merge and its PR parent, then measure against its first parent.
export function matchesMerge(pr, merge, head) {
    return pr.state === "open" && pr.base.ref === "main" && pr.mergeable === true &&
        pr.merge_commit_sha === merge && pr.head.sha === head;
}

async function main() {
    const event = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, "utf8"));
    const number = reportNumber(event);
    if (!Number.isSafeInteger(number) || number <= 0) return;
    const run = (cmd, ...args) => execFileSync(cmd, args, { encoding: "utf8", maxBuffer: 32 * 1024 * 1024 }).trim();
    const api = (path, ...args) => JSON.parse(run("gh", "api", `repos/${process.env.GITHUB_REPOSITORY}/${path}`, ...args));
    const current = () => api(`pulls/${number}`);
    // GitHub regenerates the merge ref asynchronously. Inspect blobs only, never run PR code.
    for (let attempt = 0; attempt < 5; attempt++) {
        if (attempt) await wait(3000);
        const pr = current();
        if (pr.state !== "open" || pr.base.ref !== "main") return;
        if (pr.mergeable === false) {
            return updateComment(api, number, marker + "\n⚠️ Test cost unavailable until merge conflicts are resolved.");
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
        const before = testCost(null, base), after = testCost(null, merge);
        const diff = withLimit(testCost(base, merge), after);
        const showReport = Boolean(event.issue) || testCostVerdict(diff, pr) !== "NO_CHANGES" || explained(pr.body);
        const live = current();
        if (!matchesMerge(live, merge, head) || explained(live.body) !== explained(pr.body) ||
            requiredFix(diff, live) !== requiredFix(diff, pr)) return;
        updateComment(api, number, showReport ? report(diff, before, after, live) : null);
        return syncReview(api, number, live, diff);
    }
    throw new Error("GitHub has no current merge ref for this PR");
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
