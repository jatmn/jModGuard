#!/usr/bin/env node
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import vm from "node:vm";
import { fileURLToPath } from "node:url";
import * as apiClient from "../frontend/api-client.js";
import * as auditModel from "../frontend/audit-model.js";
import * as caseFormat from "../frontend/case-format.js";
import * as commandModel from "../frontend/command-model.js";
import * as costsModel from "../frontend/costs-model.js";
import * as enrollmentModel from "../frontend/enrollment-model.js";
import * as formatNumbers from "../frontend/format-numbers.js";
import * as markdownPreview from "../frontend/markdown-preview.js";
import * as membersModel from "../frontend/members-model.js";
import * as platformModel from "../frontend/platform-model.js";
import * as ruleModel from "../frontend/rule-model.js";
import * as templatePreview from "../frontend/template-preview.js";
import * as templateVariables from "../frontend/template-variables.js";
import * as usageModel from "../frontend/usage-model.js";
import * as workspaceModel from "../frontend/workspace-model.js";
import * as configPatch from "../frontend/config-patch.js";
import * as readCache from "../frontend/read-cache.js";
import * as workspaceLists from "../frontend/workspace-lists.js";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
// Exercise the production API controller without mounting the UI. Component
// behavior is covered separately with real React/DOM and browser checks.
const appSource = fs.readFileSync(path.join(root, "frontend/app.js"), "utf8");
const stateStart = appSource.indexOf("const state =");
assert.ok(stateStart >= 0, "frontend/app.js must define const state =");
const src = appSource.slice(stateStart)
  .replace(/\ncapturePreviewToken\(\);\nroot.render\(h\(App\)\);\ninit\(\);\n/, "\n");

function loadFrontend(fetchImpl, clock, timers) {
  const now = clock || { ms: 0 };
  let view = "startup-view";
  const context = vm.createContext({
    ...apiClient,
    ...auditModel,
    ...caseFormat,
    ...commandModel,
    ...costsModel,
    ...enrollmentModel,
    ...formatNumbers,
    ...markdownPreview,
    ...membersModel,
    ...platformModel,
    ...ruleModel,
    ...templatePreview,
    ...templateVariables,
    ...usageModel,
    ...workspaceModel,
    ...configPatch,
    ...readCache,
    ...workspaceLists,
    fetch: fetchImpl, showView(next) { view = next; },
    ui: { getSnapshot: () => ({ view }) },
    setStartupStatus() {}, showPreviewUnavailable() {},
    window: { JMODGUARD_API_BASE: "" },
    Date: { now: () => now.ms },
    Number,
    String,
    Math,
    JSON,
    Error,
    AbortController,
    setTimeout: timers?.setTimeout || setTimeout,
    clearTimeout: timers?.clearTimeout || clearTimeout,
    console,
  });
  return vm.runInContext(
    `${src}\n({ isApiWarmup, isOriginStarting, isUnauthenticated, isDiscordRateLimited, parseRetryAfterMs, waitForApiMe: () => waitForApiMe(() => true), api, apiError, API_WARMUP_BUDGET_MS, ORIGIN_REACHABILITY_BUDGET_MS, originGaveUpMessage })`,
    context,
  );
}

// Retry sleeps resume on a microtask and leave the logical clock to the
// scenario. Abort timers stay pending so the test can see them cleared. The
// cap turns a retry loop that never ends into a failure instead of a hang.
function immediateRetryTimers() {
  const retries = [];
  const aborts = new Map();
  let nextId = 0;
  return {
    retries,
    aborts,
    setTimeout(fn, ms) {
      nextId += 1;
      if (ms === 90_000) aborts.set(nextId, fn);
      else {
        retries.push(ms);
        if (retries.length > 10) throw new Error("waitForApiMe kept retrying");
        queueMicrotask(fn);
      }
      return nextId;
    },
    clearTimeout(id) {
      aborts.delete(id);
    },
  };
}

test("isOriginStarting retries proxy and network failures until axum answers", () => {
  const { isOriginStarting, isApiWarmup, apiError } = loadFrontend(async () => {});
  assert.equal(isApiWarmup(apiError("not ready", 503, 0)), true);
  assert.equal(isOriginStarting(apiError("not ready", 503, 0)), true);
  assert.equal(isOriginStarting(apiError("HTTP 502", 502, 0)), true);
  assert.equal(isOriginStarting(apiError("HTTP 504", 504, 0)), true);
  assert.equal(isOriginStarting(apiError("HTTP 503", 503, 0)), true);
  assert.equal(isOriginStarting(apiError("Failed to fetch")), true);
  assert.equal(isOriginStarting(apiError("not authenticated", 400, 0)), false);
  assert.equal(isOriginStarting(apiError("rate limited", 503, 0)), false);
});

test("waitForApiMe bootstraps with POST /api/me", async () => {
  let requestedUrl;
  let method;
  const fetchImpl = async (url, opts) => {
    requestedUrl = url;
    method = opts && opts.method;
    return {
      ok: true,
      status: 200,
      headers: { get: () => null },
      text: async () => JSON.stringify({ user: { username: "ok" }, guilds: [] }),
    };
  };
  const { waitForApiMe } = loadFrontend(fetchImpl);
  await waitForApiMe();
  assert.equal(requestedUrl, "/api/me");
  assert.equal(method, "POST");
});

test("waitForApiMe does not retry application JSON 503", async () => {
  let calls = 0;
  const fetchImpl = async () => {
    calls += 1;
    return {
      ok: false,
      status: 503,
      headers: { get: () => null },
      text: async () => JSON.stringify({ error: "rate limited" }),
    };
  };
  const { waitForApiMe } = loadFrontend(fetchImpl);
  await assert.rejects(waitForApiMe, (err) => {
    assert.equal(calls, 1);
    assert.equal(err.message, "rate limited");
    return true;
  });
});

test("waitForApiMe paces retries and restarts the proxy failure budget after warmup", async () => {
  const clock = { ms: 0 };
  const delays = [];
  const attemptStarts = [];
  const replies = [
    { status: 502, body: "Bad Gateway" },
    { status: 503, body: '{"error":"not ready"}' },
    { status: 502, body: "Bad Gateway", latency: 89_000 },
    { status: 503, body: '{"error":"not ready"}', headers: { "retry-after": "3" } },
    { status: 503, body: '{"error":"not ready"}' },
    { status: 200, body: '{"user":{"username":"ok"},"guilds":[]}' },
  ];
  const fetchImpl = async () => {
    attemptStarts.push(clock.ms);
    const { status, body, headers, latency = 0 } = replies.shift() ?? { status: 500 };
    clock.ms += latency;
    return new Response(body, { status, headers });
  };
  const timers = {
    setTimeout(fn, ms) {
      // Every fixture response arrives before its 90 s request deadline.
      if (ms === 90_000) return;
      delays.push(ms);
      queueMicrotask(() => {
        clock.ms += ms;
        fn();
      });
    },
    clearTimeout() {},
  };
  const { waitForApiMe } = loadFrontend(fetchImpl, clock, timers);
  // The second 502 arrives after 90 s total, but its own streak is only 89 s old.
  const me = await waitForApiMe();
  assert.equal(me.user.username, "ok");
  assert.deepEqual(delays, [500, 750, 1125, 3000, 2000]);
  assert.deepEqual(attemptStarts, [0, 500, 1_250, 91_375, 94_375, 96_375]);
});

test("waitForApiMe does not treat unauthenticated as warmup", async () => {
  let calls = 0;
  const fetchImpl = async () => {
    calls += 1;
    return {
      ok: false,
      status: 400,
      headers: { get: () => null },
      text: async () => JSON.stringify({ error: "not authenticated" }),
    };
  };
  const { waitForApiMe, isUnauthenticated } = loadFrontend(fetchImpl);
  await assert.rejects(waitForApiMe, (err) => {
    assert.equal(calls, 1);
    assert.equal(isUnauthenticated(err), true);
    return true;
  });
});

test("waitForApiMe gives up on persistent origin failures", async () => {
  const clock = { ms: 0 };
  let calls = 0;
  const fetchImpl = async () => {
    calls += 1;
    if (calls > 1) clock.ms = 90 * 1000;
    return {
      ok: false,
      status: 502,
      headers: { get: () => null },
      text: async () => "Bad Gateway",
    };
  };
  const timers = immediateRetryTimers();
  const { waitForApiMe, originGaveUpMessage, apiError } = loadFrontend(fetchImpl, clock, timers);
  await assert.rejects(waitForApiMe, (err) => {
    assert.equal(calls, 2);
    assert.equal(err.message, originGaveUpMessage(apiError("HTTP 502", 502, 0)));
    return true;
  });
  assert.equal(timers.retries.length, 1);
  assert.equal(timers.aborts.size, 0);
});

test("waitForApiMe does not spend warmup time on a late 502", async () => {
  const clock = { ms: 0 };
  let calls = 0;
  const fetchImpl = async () => {
    calls += 1;
    if (calls <= 2) {
      clock.ms = calls === 1 ? 0 : 91 * 1000;
      return {
        ok: false,
        status: 503,
        headers: { get: (name) => (name === "retry-after" ? "0" : null) },
        text: async () => JSON.stringify({ error: "not ready" }),
      };
    }
    if (calls === 3) {
      clock.ms = 92 * 1000;
      return {
        ok: false,
        status: 502,
        headers: { get: () => null },
        text: async () => "Bad Gateway",
      };
    }
    clock.ms = 93 * 1000;
    return {
      ok: true,
      status: 200,
      headers: { get: () => null },
      text: async () => JSON.stringify({ user: { username: "ok" }, guilds: [] }),
    };
  };
  const timers = immediateRetryTimers();
  const { waitForApiMe } = loadFrontend(fetchImpl, clock, timers);
  const me = await waitForApiMe();
  assert.equal(calls, 4);
  assert.equal(me.user.username, "ok");
  assert.equal(timers.retries.length, 3);
  assert.equal(timers.aborts.size, 0);
});

test("waitForApiMe warmup budget is longer than origin reachability", () => {
  const { API_WARMUP_BUDGET_MS, ORIGIN_REACHABILITY_BUDGET_MS } = loadFrontend(async () => {});
  assert.equal(API_WARMUP_BUDGET_MS, 8 * 60 * 1000);
  assert.equal(ORIGIN_REACHABILITY_BUDGET_MS, 90 * 1000);
  assert.ok(API_WARMUP_BUDGET_MS > ORIGIN_REACHABILITY_BUDGET_MS);
});

test("parseRetryAfterMs caps advertised delay", () => {
  const { parseRetryAfterMs } = loadFrontend(async () => {});
  assert.equal(parseRetryAfterMs("1"), 1000);
  assert.equal(parseRetryAfterMs("99"), 30000);
  assert.equal(parseRetryAfterMs("nope"), 0);
});

test("waitForApiMe does not shrink abort to leftover reachability before class is known", async () => {
  const clock = { ms: 0 };
  let calls = 0;
  let jumpedToDeadline = false;
  const pending = [];
  const fetchImpl = async (_url, opts) => {
    calls += 1;
    if (calls === 1) {
      return {
        ok: false,
        status: 502,
        headers: { get: () => null },
        text: async () => "Bad Gateway",
      };
    }
    if (calls === 2) {
      const abortTimer = pending.find((t) => t.ms === 90 * 1000);
      assert.ok(
        abortTimer,
        "attempt abort must stay the full 90s budget after prior 502s, not leftover consecutive time",
      );
      assert.ok(opts && opts.signal && !opts.signal.aborted);
      return {
        ok: false,
        status: 503,
        headers: { get: (name) => (name === "retry-after" ? "0" : null) },
        text: async () => JSON.stringify({ error: "not ready" }),
      };
    }
    return {
      ok: true,
      status: 200,
      headers: { get: () => null },
      text: async () => JSON.stringify({ user: { username: "ok" }, guilds: [] }),
    };
  };
  const timers = {
    setTimeout(fn, ms) {
      // Retry sleeps are short. Abort uses the full 90s budget.
      if (ms < 90 * 1000) {
        queueMicrotask(() => {
          if (!jumpedToDeadline) {
            jumpedToDeadline = true;
            clock.ms = 89 * 1000;
          }
          fn();
        });
        return 0;
      }
      const id = pending.length + 1;
      pending.push({ id, fn, ms });
      return id;
    },
    clearTimeout(id) {
      const i = pending.findIndex((t) => t.id === id);
      if (i >= 0) pending.splice(i, 1);
    },
  };
  const { waitForApiMe } = loadFrontend(fetchImpl, clock, timers);
  const me = await waitForApiMe();
  assert.equal(calls, 3);
  assert.equal(me.user.username, "ok");
  assert.equal(clock.ms, 89 * 1000);
});

test("waitForApiMe aborts a fetch that never settles after the reachability budget", async () => {
  const clock = { ms: 0 };
  let calls = 0;
  const fetchImpl = (_url, opts) => new Promise((_, reject) => {
    calls += 1;
    assert.ok(opts && opts.signal, "waitForApiMe must pass an AbortSignal");
    const abort = () => {
      const err = new Error("The operation was aborted");
      err.name = "AbortError";
      reject(err);
    };
    if (opts.signal.aborted) abort();
    else opts.signal.addEventListener("abort", abort);
  });
  const pending = [];
  const timers = {
    setTimeout(fn, ms) {
      const id = pending.length + 1;
      pending.push({ id, fn, ms });
      return id;
    },
    clearTimeout(id) {
      const i = pending.findIndex((t) => t.id === id);
      if (i >= 0) pending.splice(i, 1);
    },
  };
  const { waitForApiMe, originGaveUpMessage, apiError, ORIGIN_REACHABILITY_BUDGET_MS } =
    loadFrontend(fetchImpl, clock, timers);
  const done = waitForApiMe();
  const abortTimer = pending.find((t) => t.ms === ORIGIN_REACHABILITY_BUDGET_MS);
  assert.ok(abortTimer, "waitForApiMe must schedule an abort for a pending origin pull");
  clock.ms = ORIGIN_REACHABILITY_BUDGET_MS;
  abortTimer.fn();
  await assert.rejects(done, (err) => {
    assert.equal(calls, 1);
    assert.equal(err.message, originGaveUpMessage(apiError("Failed to fetch")));
    return true;
  });
});

test("discord guild rate limit is shown once and does not log out or replay", async () => {
  let calls = 0;
  const fetchImpl = async () => {
    calls += 1;
    return {
      ok: false,
      status: 429,
      headers: { get: (name) => (String(name).toLowerCase() === "retry-after" ? "5" : null) },
      text: async () => JSON.stringify({
        error: "Discord is temporarily rate limiting requests. Try again in about 5s.",
        code: "discord_rate_limited",
        retry_after: 5,
      }),
    };
  };
  const { api, isDiscordRateLimited, isUnauthenticated, isOriginStarting } = loadFrontend(fetchImpl);
  await assert.rejects(
    api("/api/guilds/10/cases/case-1", "POST", { note: "do not replay" }),
    (err) => {
      assert.equal(isDiscordRateLimited(err), true);
      assert.equal(isUnauthenticated(err), false);
      assert.equal(isOriginStarting(err), false);
      assert.equal(err.status, 429);
      assert.equal(err.code, "discord_rate_limited");
      assert.equal(err.retryAfterMs, 5000);
      assert.match(err.message, /rate limiting/);
      return true;
    },
  );
  assert.equal(calls, 1);
});
