#!/usr/bin/env node
// Direct ES-module unit tests for extracted frontend modules — no regex
// stripping, no vm.runInContext, and no global DOM setup required.
import assert from "./frontend-test-assert.mjs";
import test from "node:test";
import {
  botActionPhase,
  canonicalSaveBody,
  pageEnrollmentFor,
  saveFailureState,
} from "../frontend/api-client.js";
import {
  deletionDate,
  deletionReference,
  deletionResultText,
  newDeletionRequestId,
} from "../frontend/deletions-model.js";
import { previewInline, previewMarkdown } from "../frontend/markdown-preview.js";
import { parseSnowflake } from "../frontend/snowflake.js";
import { discoveryRecheckMs } from "../frontend/workspace-model.js";

test("api-client canonicalizes save bodies, scopes enrollment headers, and classifies save/job states", () => {
  assert.deepEqual(
    JSON.stringify(canonicalSaveBody({ b: 1, a: { z: 2, y: [3, { d: 4, c: 5 }] } })),
    JSON.stringify({ a: { y: [3, { c: 5, d: 4 }], z: 2 }, b: 1 }),
  );

  assert.equal(pageEnrollmentFor("/api/guilds/123/rules", "GET", "123", "enr-1"), "enr-1");
  assert.equal(pageEnrollmentFor("/api/guilds/123/settings", "GET", "123", "enr-1"), null);
  assert.equal(pageEnrollmentFor("/api/guilds/123/settings", "PUT", "123", "enr-1"), "enr-1");
  assert.equal(pageEnrollmentFor("/api/guilds/999/rules", "GET", "123", "enr-1"), null);
  assert.equal(pageEnrollmentFor("/api/guilds/0/rules", "POST", "0", "enr-1"), null);

  assert.equal(saveFailureState({ code: "save_expired" }), "expired");
  assert.equal(saveFailureState({ code: "save_unknown" }), "unknown");
  assert.equal(saveFailureState({ code: "save_pending" }), "pending");
  assert.equal(saveFailureState(new Error("boom")), "unresolved");

  assert.equal(botActionPhase({ state: "pending" }), "active");
  assert.equal(botActionPhase({ state: "claimed" }), "active");
  assert.equal(botActionPhase({ state: "running" }), "active");
  assert.equal(botActionPhase({ state: "succeeded" }), "succeeded");
  assert.equal(botActionPhase({ state: "failed" }), "terminal");
  assert.equal(botActionPhase({ state: "uncertain" }), "terminal");
  assert.equal(botActionPhase({ state: "mystery" }), "invalid");
  assert.equal(botActionPhase(null), "invalid");
});

test("a rate-limited role check waits as long as Discord asks", () => {
  assert.equal(discoveryRecheckMs([{ retry_after: 30 }]), 30_000);
});

test("snowflake parses raw IDs, mentions, and channel URLs", () => {
  assert.equal(parseSnowflake(" 1234567890 "), "1234567890");
  assert.equal(parseSnowflake("<@!987654321>"), "987654321");
  assert.equal(parseSnowflake("<#555666777>"), "555666777");
  assert.equal(parseSnowflake("<@&444333222>"), "444333222");
  assert.equal(parseSnowflake("https://discord.com/channels/111/222333"), "222333");
  assert.equal(parseSnowflake("https://ptb.discord.com/channels/111/222333/444"), "222333");
  assert.equal(parseSnowflake("https://discord.com/channels/111/222typo"), "");
  assert.equal(parseSnowflake("not-an-id"), "");
  assert.equal(parseSnowflake("0000"), "");
  assert.deepEqual(["<@!12>", "<@&12>", "<#12>", "12"].map(raw => parseSnowflake(raw, "user")), ["12", "", "", "12"]);
  assert.equal(parseSnowflake("https://discord.com/channels/111/222333", "role"), "");
});

test("deletions-model generates requester summaries without leaking private identifiers", () => {
  const id = newDeletionRequestId({ randomUUID: () => "ab401cde-1234-4567-89ab-0123456789ab" });
  assert.equal(id, "ab401cde1234456789ab0123456789ab");
  assert.equal(deletionReference(id), "AB401CDE");
  assert.equal(deletionDate(null), "an unknown date");

  const summary = deletionResultText(
    {
      request_id: id,
      completed_at_ms: Date.UTC(2026, 4, 15),
      result: { directory_entries: 2, cases_redacted: 1, retained_active_bans: 1 },
    },
    "Example Guild",
  );
  assert.match(summary, /reference AB401CDE/);
  assert.match(summary, /2 member-directory entries, 1 moderation cases edited/);
  assert.match(summary, /An active ban keeps only your Discord ID/);

  const banOnly = deletionResultText(
    {
      request_id: id,
      completed_at_ms: null,
      result: { retained_active_bans: 1 },
    },
    "Example Guild",
  );
  assert.match(banOnly, /Apart from the active ban described below/);
  assert.match(banOnly, /an unknown date/);
});

test("markdown-preview renders headings, fences, links, spoilers, and keeps unsafe links literal", () => {
  /** @type {import("../frontend/markdown-preview.js").ElementFactory} */
  const h = (tag, props, ...children) => ({ tag, props: props ?? null, children });
  const inline = previewInline("**bold** `code` [ok](https://example.test) [bad](javascript:alert(1)) ||secret||", h);
  assert.deepEqual(
    inline.map((node) => (typeof node === "string" ? node : /** @type {{ tag: string }} */ (node).tag)),
    ["strong", " ", "code", " ", "a", " [bad](javascript:alert(1)) ", "details"],
  );
  const blocks = previewMarkdown("# Heading\n> quote\n```js\nconst x = 1;\n```\n1. first\n2. second", h);
  assert.deepEqual(
    blocks.map((node) => /** @type {{ tag: string }} */ (node).tag),
    ["h1", "blockquote", "pre", "ol"],
  );
});
