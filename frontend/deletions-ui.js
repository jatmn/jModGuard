/**
 * Guild and operator data-erasure request tabs (Deletions & Deletions (all servers)).
 */
import React, { useState } from "react";
import { Badge, Button, Table } from "../tools/webui/mantine.js";
import {
  DELETION_ATTENTION,
  DELETION_METHODS,
  DELETION_STATES,
  deletionReference,
  deletionResultText,
  newDeletionRequestId,
} from "./deletions-model.js";
import { memberTime } from "./members-model.js";
import { parseSnowflake } from "./snowflake.js";
import {
  DataTable,
  GoodToKnow,
  SentinelCard,
  field,
  ownerAccessRequired,
  pageHeader,
} from "./ui-primitives.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").CoreErasurePreviewWire} CoreErasurePreviewWire
 * @typedef {import("./api-types.d.ts").DeletionPreviewResponseWire} DeletionPreviewResponseWire
 * @typedef {import("./api-types.d.ts").DeletionRequest} DeletionRequest
 * @typedef {import("./api-types.d.ts").DeletionRetentionWire} DeletionRetentionWire
 * @typedef {import("./api-types.d.ts").DeletionState} DeletionState
 * @typedef {import("./api-types.d.ts").ErasureCounts} ErasureCounts
 * @typedef {import("./api-types.d.ts").ErasurePreview} ErasurePreview
 * @typedef {import("./api-types.d.ts").GuildDeletionListResponseWire} GuildDeletionListResponseWire
 * @typedef {import("./api-types.d.ts").OwnerDeletionListResponseWire} OwnerDeletionListResponseWire
 * @typedef {import("./api-types.d.ts").OwnerGuildOutcomeWire<DeletionPreviewResponseWire>} OwnerPreviewOutcomeWire
 * @typedef {import("./api-types.d.ts").OwnerGuildsResponseWire<DeletionPreviewResponseWire>} OwnerPreviewResponseWire
 */

/**
 * @typedef {{
 *   variant?: string,
 *   color?: string,
 *   size?: string,
 *   disabled?: boolean,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} DeletionActionButtonProps
 */

/**
 * @typedef {{
 *   type?: string,
 *   inputMode?: React.HTMLAttributes<HTMLInputElement>["inputMode"],
 *   value?: string,
 *   placeholder?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLInputElement>) => void,
 * }} DeletionFieldInputProps
 */

/**
 * @typedef {{
 *   value?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   children?: React.ReactNode,
 * }} DeletionFieldSelectProps
 */

/**
 * @template T
 * @typedef {{
 *   loading: boolean,
 *   data: T | null,
 *   error: (Error & { status?: number }) | null,
 *   refresh: () => void,
 * }} ApiReadHookResult
 */

/**
 * @typedef {Error & { code?: string, codes?: string[] }} DeletionApiError
 */

/**
 * @typedef {{
 *   subject_id: string,
 *   guild: Partial<ErasurePreview>,
 *   core: Partial<CoreErasurePreviewWire>,
 *   guilds?: string[],
 *   coveredGuilds?: Set<string>,
 * }} DeletionPreviewData
 */

/**
 * @typedef {{
 *   subject_id: string,
 *   guild: ErasurePreview,
 *   core: CoreErasurePreviewWire,
 *   guilds: string[],
 *   coveredGuilds: Set<string>,
 * }} OwnerPreviewData
 */

/** @typedef {Record<string, DeletionPreviewResponseWire | undefined>} GuildPreviewMap */
/** @typedef {Record<string, OwnerPreviewData | undefined>} OwnerPreviewMap */
/** @typedef {{ subject: string, id: string } | null} PendingOwnerCreate */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<DeletionActionButtonProps>,
 *   FieldInput: React.ComponentType<DeletionFieldInputProps>,
 *   FieldSelect: React.ComponentType<DeletionFieldSelectProps>,
 *   apiRequest: <T = unknown>(path: string, method?: string, body?: unknown, signal?: AbortSignal, headers?: Record<string, string>) => Promise<T>,
 *   confirmAction: (message: string, options?: { title?: string, confirmLabel?: string, destructive?: boolean }) => Promise<boolean>,
 *   getGuildId: () => string | null,
 *   isBotOwner: () => boolean,
 *   isPreview: () => boolean,
 *   selectedGuild: () => { name?: string | null } | null | undefined,
 *   toast: (message: string, kind?: string) => void,
 *   useApiRead: <T = unknown>(path: string | null) => ApiReadHookResult<T>,
 * }} DeletionsDeps
 */

/**
 * @typedef {(id: string, step: string, method: string, body?: unknown) => Promise<void>} DeletionStepCaller
 */

/**
 * @param {{ request: Pick<DeletionRequest, "state" | "attention"> }} props
 */
function DeletionStatus({ request }) {
  const info = DELETION_STATES[request.state] || { label: request.state, badge: "" };
  const attentionText = request.attention ? DELETION_ATTENTION[request.attention] : null;
  return h(
    React.Fragment,
    null,
    h(Badge, { component: "span", className: `badge${info.badge ? ` ${info.badge}` : ""}` }, info.label),
    request.state === "attention" && h("p", { className: "err" }, attentionText || "The erasure stopped before finishing. Retry."),
  );
}

/**
 * @param {{ preview: DeletionPreviewData | null | undefined }} props
 */
function DeletionPreview({ preview }) {
  const guild = preview?.guild || {};
  const core = preview?.core || {};
  /** @type {Array<[string, number | undefined]>} */
  const rows = [
    ["Member-directory entries", guild.directory_entries],
    ["Saved message snapshots", guild.message_snapshots],
    ["Cases filed against them", guild.cases_about],
    ["Other cases that name them", guild.cases_mentioning],
    ["Case history entries", guild.history_entries],
    ["Evidence items", guild.evidence_items],
    ["Unresolved audit records", guild.audit_records],
    ["Warnings", core.warnings],
    ["Ban list records", core.bans],
    ["Audit log entries", core.audit_log_entries],
  ];
  return h(
    "div",
    { className: "deletion-preview" },
    h("ul", null, ...rows.map(([label, count]) => h("li", { key: label }, `${label}: ${Number(count) || 0}`))),
    guild.moderation_in_progress && h("p", { className: "err" }, "A ban for this account is still being recorded. The erasure waits until it finishes."),
    Number(core.active_bans) > 0 && h("p", { className: "muted" }, "An active ban keeps only the Discord ID, so it can still be lifted."),
    h("p", { className: "muted" }, "Cases filed against them keep the action, time and moderator. Names typed into notes are not detected; remove such a case with Remove case record."),
  );
}

/**
 * One request's controls. `call` sends a step and returns the updated request.
 *
 * @param {{
 *   request: DeletionRequest,
 *   call: DeletionStepCaller,
 *   onPreview: (id: string) => Promise<void>,
 *   preview: DeletionPreviewData | null | undefined,
 *   where: string,
 *   deps: DeletionsDeps,
 * }} props
 */
function DeletionRequestControls({ request, call, onPreview, preview, where, deps }) {
  const { ActionButton, FieldSelect, confirmAction, isPreview, toast } = deps;
  const [method, setMethod] = useState(/** @type {string} */ (DELETION_METHODS[0]?.[0] ?? "discord_dm"));
  if (isPreview()) return h("span", { className: "muted" }, "Read-only preview");
  const id = request.request_id;
  const cancel = h(ActionButton, {
    variant: "subtle",
    size: "sm",
    onClick: async () => {
      if (
        !(await confirmAction("Cancel this request? It is deleted with the Discord ID it holds.", {
          title: "Cancel deletion request",
          confirmLabel: "Cancel request",
          destructive: true,
        }))
      )
        return;
      await call(id, "", "DELETE");
      toast("Request cancelled", "success");
    },
  }, "Cancel request");
  switch (request.state) {
    case "verifying":
      return h(
        "div",
        { className: "deletion-controls" },
        field(
          "How did they prove they control this account?",
          h(FieldSelect, { value: method, onChange: (event) => setMethod(event.target.value) },
            DELETION_METHODS.map(([value, label]) => h("option", { key: value, value }, label))),
        ),
        h(ActionButton, {
          variant: "filled",
          size: "sm",
          onClick: async () => {
            await call(id, "/verify", "POST", { method });
            toast("Request verified", "success");
          },
        }, "Mark verified"),
        cancel,
      );
    case "verified":
      return h(
        "div",
        { className: "deletion-controls" },
        h(ActionButton, { size: "sm", onClick: () => onPreview(id) }, "Preview what will be removed"),
        preview && h(DeletionPreview, { preview }),
        h(ActionButton, {
          variant: "filled",
          color: "red",
          size: "sm",
          disabled: !preview,
          onClick: async () => {
            if (!preview) return;
            if (
              !(await confirmAction(
                `Erase this account's data in ${where}? Discord moderation actions are not changed. This cannot be undone.`,
                { title: "Confirm data erasure", confirmLabel: "Erase data", destructive: true },
              ))
            )
              return;
            // An owner preview names the servers it covered; confirm only those.
            await call(id, "/confirm", "POST", preview.guilds ? { guilds: preview.guilds, subject_id: preview.subject_id } : null);
            toast("Erasure started", "success");
          },
        }, "Confirm erasure"),
        cancel,
      );
    case "attention":
      if (request.attention === "servers_missing") {
        return h("span", { className: "muted" }, "Waiting for every server to finish.");
      }
      return h(ActionButton, {
        variant: "filled",
        size: "sm",
        onClick: async () => {
          await call(id, "/retry", "POST");
          toast("Erasure resumed", "success");
        },
      }, "Retry");
    case "complete": {
      const text = deletionResultText(request, where);
      return h(
        "details",
        { className: "deletion-result" },
        h("summary", null, "Result for the requester"),
        h("pre", { className: "deletion-result-text" }, text),
        h(ActionButton, {
          size: "sm",
          onClick: async () => {
            await navigator.clipboard.writeText(text);
            toast("Result copied", "success");
          },
        }, "Copy result"),
      );
    }
    default:
      return h("span", { className: "muted" }, "The bot is erasing this account's data.");
  }
}

/**
 * @param {{ retention?: DeletionRetentionWire | null, operator?: boolean }} props
 */
function DeletionIntro({ retention, operator }) {
  return h(GoodToKnow, {
    items: [
      "Record the requester's Discord user ID, then confirm they control that account before anything is removed. An ID alone is not proof.",
      "The preview shows counts only, and only after verification.",
      "Erasure removes their member-directory entries and saved messages, and their IDs, excerpts and notes from moderation cases and history. Other members' information stays.",
      "Discord moderation actions, such as bans, are not changed.",
      `Unconfirmed requests are removed after ${retention?.unconfirmed_days ?? 30} days. Completed requests keep only counts for ${retention?.completed_days ?? 90} days.`,
      operator
        ? "Each server is erased separately; the status shows each server."
        : "To cover other servers this bot runs in, ask the bot operator privately. They can run one request across every server.",
    ],
  });
}

/**
 * @param {{ guilds?: readonly ({ readonly error?: string, readonly code?: string } | { readonly ok: unknown })[] } | null | undefined} response
 * @returns {DeletionApiError | null}
 */
function ownerStepFailures(response) {
  const failed = (response?.guilds || []).filter(
    /** @type {(guild: { readonly error?: string, readonly code?: string } | { readonly ok: unknown }) => guild is { readonly error: string, readonly code?: string }} */ (
      (guild) => "error" in guild && Boolean(guild.error)
    ),
  );
  const firstFailed = failed[0];
  if (!firstFailed) return null;
  /** @type {DeletionApiError} */
  const error = new Error(`${failed.length} server(s) did not accept this step: ${firstFailed.error}`);
  error.codes = failed.map((guild) => guild.code).filter(/** @type {(code: string | undefined) => code is string} */ ((code) => Boolean(code)));
  return error;
}

/**
 * @param {readonly DeletionRequest[]} rows
 * @returns {ErasureCounts}
 */
function sumErasureCounts(rows) {
  let directory_entries = 0;
  let message_snapshots = 0;
  let cases_redacted = 0;
  let history_entries = 0;
  let evidence_items = 0;
  let audit_records = 0;
  let core_records = 0;
  let retained_active_bans = 0;
  for (const row of rows) {
    const r = row.result;
    if (!r) continue;
    directory_entries += Number(r.directory_entries) || 0;
    message_snapshots += Number(r.message_snapshots) || 0;
    cases_redacted += Number(r.cases_redacted) || 0;
    history_entries += Number(r.history_entries) || 0;
    evidence_items += Number(r.evidence_items) || 0;
    audit_records += Number(r.audit_records) || 0;
    core_records += Number(r.core_records) || 0;
    retained_active_bans += Number(r.retained_active_bans) || 0;
  }
  return {
    directory_entries,
    message_snapshots,
    cases_redacted,
    history_entries,
    evidence_items,
    audit_records,
    core_records,
    retained_active_bans,
  };
}

/**
 * @param {readonly OwnerPreviewOutcomeWire[]} guilds
 * @param {string[]} covered
 * @param {string} subjectId
 * @returns {OwnerPreviewData}
 */
function aggregateOwnerPreview(guilds, covered, subjectId) {
  const guild = {
    directory_entries: 0,
    message_snapshots: 0,
    cases_about: 0,
    cases_mentioning: 0,
    history_entries: 0,
    evidence_items: 0,
    audit_records: 0,
    moderation_in_progress: false,
  };
  const core = {
    warnings: 0,
    bans: 0,
    audit_log_entries: 0,
    active_bans: 0,
  };
  for (const entry of guilds) {
    if (!("ok" in entry)) continue;
    const g = entry.ok.guild;
    if (g) {
      guild.directory_entries += Number(g.directory_entries) || 0;
      guild.message_snapshots += Number(g.message_snapshots) || 0;
      guild.cases_about += Number(g.cases_about) || 0;
      guild.cases_mentioning += Number(g.cases_mentioning) || 0;
      guild.history_entries += Number(g.history_entries) || 0;
      guild.evidence_items += Number(g.evidence_items) || 0;
      guild.audit_records += Number(g.audit_records) || 0;
      guild.moderation_in_progress = guild.moderation_in_progress || Boolean(g.moderation_in_progress);
    }
    const c = entry.ok.core;
    if (c) {
      core.warnings += Number(c.warnings) || 0;
      core.bans += Number(c.bans) || 0;
      core.audit_log_entries += Number(c.audit_log_entries) || 0;
      core.active_bans += Number(c.active_bans) || 0;
    }
  }
  return {
    guild,
    core,
    guilds: covered,
    coveredGuilds: new Set(covered),
    subject_id: subjectId,
  };
}

/** @param {unknown} error */
function isDeletionConflict(error) {
  if (!error || typeof error !== "object") return false;
  const err = /** @type {DeletionApiError} */ (error);
  return err.code === "deletion_conflict" || Boolean(err.codes?.includes("deletion_conflict"));
}

/**
 * Bind guild and operator deletion tabs to workspace runtime helpers.
 *
 * @param {DeletionsDeps} deps
 */
export function createDeletionTabs(deps) {
  const { ActionButton, FieldInput, apiRequest, getGuildId, isBotOwner, isPreview, selectedGuild, toast, useApiRead } = deps;

  function TabDeletions() {
    const guildId = getGuildId();
    const where = selectedGuild()?.name || "this server";
    /** @type {ApiReadHookResult<GuildDeletionListResponseWire>} */
    const result = useApiRead(`/api/guilds/${guildId}/deletions`);
    const [subject, setSubject] = useState("");
    const [previews, setPreviews] = useState(/** @type {GuildPreviewMap} */ ({}));
    const enrollment = result.data?.enrollment_id;
    /**
     * @template T
     * @param {string} path
     * @param {string} method
     * @param {unknown} [body]
     * @returns {Promise<T>}
     */
    const send = (path, method, body = null) => {
      if (!enrollment) throw new Error("Deletion requests are still loading.");
      return apiRequest(path, method, body, undefined, { "x-jmodguard-enrollment": enrollment });
    };
    /** @type {DeletionStepCaller} */
    const call = async (id, step, method, body = null) => {
      await send(`/api/guilds/${guildId}/deletions/${id}${step}`, method, body);
      result.refresh();
    };
    const record = async () => {
      const id = parseSnowflake(subject.trim());
      if (!id) throw new Error("Enter the requester's numeric Discord user ID.");
      try {
        await send(`/api/guilds/${guildId}/deletions/${newDeletionRequestId()}`, "PUT", { subject_id: id });
      } catch (error) {
        if (error && typeof error === "object" && /** @type {DeletionApiError} */ (error).code === "deletion_duplicate") {
          throw new Error("This account already has an unfinished request below.");
        }
        throw error;
      }
      setSubject("");
      toast("Request recorded. Verify the requester next.", "success");
      result.refresh();
    };
    /** @param {string} id */
    const onPreview = async (id) => {
      /** @type {DeletionPreviewResponseWire} */
      const preview = await send(`/api/guilds/${guildId}/deletions/${id}/preview`, "POST");
      setPreviews((current) => ({ ...current, [id]: preview }));
    };
    const requests = result.data?.requests || [];
    return h(
      "div",
      null,
      pageHeader(
        "Deletions",
        "Handle a request from someone who wants their data removed from this server.",
        h(ActionButton, { size: "sm", onClick: result.refresh }, "Refresh"),
      ),
      h(DeletionIntro, { retention: result.data?.retention }),
      !isPreview() && h(
        SentinelCard,
        { component: "section" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Record a request"),
          h("div", { className: "row form-actions", "data-no-draft": true },
            field("Requester's Discord user ID", h(FieldInput, {
              type: "text",
              inputMode: "numeric",
              value: subject,
              placeholder: "123456789012345678",
              onChange: (event) => setSubject(event.target.value),
            })),
            h(ActionButton, { variant: "filled", disabled: !enrollment, onClick: record }, "Record request"),
          ),
        ),
      ),
      h(
        SentinelCard,
        { component: "section", className: "sf-data-card" },
        h(
          "div",
          { className: "sf-card-body" },
          h(
            DataTable,
            { headings: ["Recorded", "Request", "Status", "Next step"] },
            result.loading || result.error || !requests.length
              ? h(Table.Tr, null, h(Table.Td, { colSpan: 4, className: result.error ? "err" : "muted" },
                result.loading ? "Loading…" : result.error ? `Could not load deletion requests: ${result.error.message}` : "No deletion requests."))
              : requests.map((request) => h(
                Table.Tr,
                { key: request.request_id },
                h(Table.Td, null, memberTime(request.created_at_ms)),
                h(Table.Td, null,
                  h("div", null, `Reference ${deletionReference(request.request_id)}`),
                  request.subject_id ? h("small", { className: "mono" }, `Account ${request.subject_id}`) : h("small", { className: "muted" }, "Account ID removed")),
                h(Table.Td, null, h(DeletionStatus, { request })),
                h(Table.Td, null, h(DeletionRequestControls, { request, call, onPreview, preview: previews[request.request_id], where, deps })),
              )),
          ),
        ),
      ),
    );
  }

  // The operator's private requests, grouped across every hosted server.
  function TabOwnerDeletions() {
    /** @type {ApiReadHookResult<OwnerDeletionListResponseWire>} */
    const result = useApiRead(isBotOwner() ? "/api/owner/deletions" : null);
    const [subject, setSubject] = useState("");
    const [previews, setPreviews] = useState(/** @type {OwnerPreviewMap} */ ({}));
    const [pendingCreate, setPendingCreate] = useState(/** @type {PendingOwnerCreate} */ (null));
    if (!isBotOwner()) {
      return ownerAccessRequired();
    }
    // A step that some servers refused is a failure, so the shared controls never
    // report success for it.
    /** @type {DeletionStepCaller} */
    const call = async (id, step, method, body = null) => {
      /** @type {{ guilds?: readonly { error?: string, code?: string }[] }} */
      const response = await apiRequest(`/api/owner/deletions/${id}${step}`, method, body);
      result.refresh();
      const failed = ownerStepFailures(response);
      if (failed) throw failed;
    };
    // Record `subject` under `requestId` in every hosted server. One request ID
    // stays bound to one account: a retry after a partial or failed create
    // reuses the same ID so the servers it missed join the same request.
    /**
     * @param {string} requestId
     * @param {string} subjectId
     */
    const recordIn = async (requestId, subjectId) => {
      /** @type {{ guilds?: readonly { error?: string, code?: string }[] }} */
      const response = await apiRequest(`/api/owner/deletions/${requestId}`, "PUT", { subject_id: subjectId });
      result.refresh();
      const failed = ownerStepFailures(response);
      if (failed) throw failed;
    };
    // A partial or uncertain create keeps its request ID for the next attempt.
    // A conflict means the ID can no longer take servers for this account (it
    // finished somewhere, or names another account), so the next attempt starts
    // a new request instead of retrying a closed one forever.
    const record = async () => {
      const id = parseSnowflake(subject.trim());
      if (!id) throw new Error("Enter the requester's numeric Discord user ID.");
      const requestId = pendingCreate?.subject === id ? pendingCreate.id : newDeletionRequestId();
      setPendingCreate({ subject: id, id: requestId });
      try {
        await recordIn(requestId, id);
      } catch (error) {
        const err = /** @type {DeletionApiError} */ (error);
        if (isDeletionConflict(err)) {
          setPendingCreate(null);
          err.message = `Request ${deletionReference(requestId)} can no longer take more servers for this account. Select Record request again to start a new request.`;
        } else {
          err.message = `${err.message} Select Record request again to finish request ${deletionReference(requestId)}.`;
        }
        throw err;
      }
      setPendingCreate(null);
      setSubject("");
      toast("Request recorded in every server. Verify the requester next.", "success");
    };
    /** @param {string} id */
    const onPreview = async (id) => {
      /** @type {OwnerPreviewResponseWire} */
      const response = await apiRequest(`/api/owner/deletions/${id}/preview`, "POST");
      const guilds = response?.guilds || [];
      // Confirmation needs every waiting server's counts. A server whose request
      // already finished, that never had it, or that has no guild store yet
      // answers with a code and has nothing to confirm; any other error (an
      // unavailable store that could hold the request) blocks.
      const failed = ownerStepFailures({
        guilds: guilds.filter((guild) => "error" in guild && Boolean(guild.error) && !guild.code),
      });
      if (failed) {
        setPreviews((current) => ({ ...current, [id]: undefined }));
        throw failed;
      }
      const okGuilds = guilds.filter(/** @type {(guild: OwnerPreviewOutcomeWire) => guild is { readonly guild_id: string, readonly ok: DeletionPreviewResponseWire }} */ ((guild) => "ok" in guild && Boolean(guild.ok)));
      const covered = okGuilds.map((guild) => guild.guild_id);
      if (!covered.length) {
        setPreviews((current) => ({ ...current, [id]: undefined }));
        throw new Error("No server is waiting for confirmation. Refresh the list.");
      }
      // The counts must all be for one account; confirmation is bound to it.
      const accounts = new Set(okGuilds.map((guild) => guild.ok.subject_id));
      const [subjectId] = accounts;
      if (accounts.size !== 1 || !subjectId) {
        setPreviews((current) => ({ ...current, [id]: undefined }));
        throw new Error("This request names more than one account. Cancel it and record a new one.");
      }
      const sum = aggregateOwnerPreview(guilds, covered, subjectId);
      setPreviews((current) => ({ ...current, [id]: sum }));
    };
    const groups = result.data?.requests || [];
    const hosted = result.data?.hosted_guilds || [];
    const unavailable = result.data?.unavailable_guilds || [];
    // Steps still owed by the handler come first: verify, then confirm, then retry.
    /** @type {readonly DeletionState[]} */
    const stateOrder = ["verifying", "verified", "attention", "queued", "complete"];
    return h(
      "div",
      null,
      pageHeader(
        "Deletions (all servers)",
        "Private requests that cover every server the bot hosts. Server moderators never see them.",
        h(ActionButton, { size: "sm", onClick: result.refresh }, "Refresh"),
      ),
      h(DeletionIntro, { retention: result.data?.retention, operator: true }),
      unavailable.length > 0 &&
        h("p", { className: "err", role: "alert" }, `Some servers could not be read: ${unavailable.join(", ")}`),
      h(
        SentinelCard,
        { component: "section" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Record a request for every server"),
          h("div", { className: "row form-actions", "data-no-draft": true },
            field("Requester's Discord user ID", h(FieldInput, {
              type: "text",
              inputMode: "numeric",
              value: subject,
              placeholder: "123456789012345678",
              onChange: (event) => setSubject(event.target.value),
            })),
            h(ActionButton, { variant: "filled", onClick: record }, "Record request"),
          ),
          pendingCreate && h(
            "p",
            { className: "muted" },
            `Record request finishes request ${deletionReference(pendingCreate.id)} for account ${pendingCreate.subject}. `,
            h(Button, { type: "button", variant: "subtle", size: "xs", onClick: () => setPendingCreate(null) }, "Start a new request instead"),
          ),
        ),
      ),
      h(
        SentinelCard,
        { component: "section", className: "sf-data-card" },
        h(
          "div",
          { className: "sf-card-body" },
          h(
            DataTable,
            { headings: ["Request", "Servers", "Next step"] },
            result.loading || result.error || !groups.length
              ? h(Table.Tr, null, h(Table.Td, { colSpan: 3, className: result.error ? "err" : "muted" },
                result.loading ? "Loading…" : result.error ? `Could not load deletion requests: ${result.error.message}` : "No operator deletion requests."))
              : groups.map((group) => {
                  const rows = group.guilds.map((guild) => guild.request);
                  // A hosted server with no row, or one that could not be read, has not
                  // finished: the request is never reported complete until every server is.
                  const present = new Set(group.guilds.map((guild) => guild.guild_id));
                  // A request takes part only in servers that hosted the bot when it was
                  // first recorded; the API records it again only there. So join time
                  // decides participation even for a server that cannot be read.
                  const recordedAt = Math.min(...rows.map((row) => row.created_at_ms));
                  /** @type {string[]} */
                  const missing = [];
                  // Unreadable IDs stay unknown unless the roster proves they joined later.
                  const unreadable = new Set(unavailable);
                  for (const { guild_id, joined_at_ms } of hosted) {
                    const takesPart = !Number.isFinite(joined_at_ms) || joined_at_ms <= recordedAt;
                    if (!takesPart) unreadable.delete(guild_id);
                    else if (!present.has(guild_id) && !unreadable.has(guild_id)) missing.push(guild_id);
                  }
                  const incomplete = missing.length > 0 || unreadable.size > 0;
                  // The servers a request missed can join it while the API reports
                  // recovery open, decided by the server clock; the PUT stays the final
                  // authority if the window closes after the list loads.
                  /** @param {DeletionRequest} row */
                  const stillOpen = (row) => group.recovery_open === true && Boolean(row.subject_id);
                  // The least advanced server decides the next step for the whole request.
                  let lead = stateOrder.map((phase) => rows.find((row) => row.state === phase)).find(Boolean) || rows[0];
                  if (!lead) return null;
                  if (incomplete && lead.state === "complete") lead = { ...lead, state: "attention", attention: "servers_missing" };
                  // One line per state and stop reason, so each server's instructions show.
                  /** @type {Map<string, { row: DeletionRequest, count: number }>} */
                  const counts = new Map();
                  for (const row of rows) {
                    const key = `${row.state}:${row.attention || ""}`;
                    const entry = counts.get(key) || { row, count: 0 };
                    entry.count += 1;
                    counts.set(key, entry);
                  }
                  // A preview covers only the servers it counted; a server that became
                  // ready afterwards needs a fresh preview before anything is confirmed.
                  const preview = previews[group.request_id];
                  const stale = Boolean(preview) && group.guilds.some((guild) =>
                    guild.request.state === "verified" && !preview?.coveredGuilds.has(guild.guild_id));
                  // The whole request finished when its last server did.
                  const finished = rows
                    .map((row) => row.completed_at_ms)
                    .filter(/** @type {(ms: number | null) => ms is number} */ ((ms) => typeof ms === "number" && Number.isFinite(ms)));
                  /** @type {DeletionRequest} */
                  const total = {
                    ...lead,
                    result: sumErasureCounts(rows),
                    completed_at_ms: finished.length ? Math.max(...finished) : lead.completed_at_ms,
                  };
                  const leadSubjectId = lead.subject_id;
                  return h(
                    Table.Tr,
                    { key: group.request_id },
                    h(Table.Td, null,
                      h("div", null, `Reference ${deletionReference(group.request_id)}`),
                      leadSubjectId ? h("small", { className: "mono" }, `Account ${leadSubjectId}`) : h("small", { className: "muted" }, "Account ID removed")),
                    h(Table.Td, null,
                      ...[...counts].map(([key, { row, count }]) =>
                        h("div", { key }, h(DeletionStatus, {
                          request: { ...lead, state: row.state, attention: row.attention ?? null },
                        }), ` ${count} server${count === 1 ? "" : "s"}`)),
                      missing.length > 0 && h("p", { className: "err" }, `Not recorded in ${missing.length} server${missing.length === 1 ? "" : "s"}: ${missing.join(", ")}.${stillOpen(lead) ? "" : " Record a new request to cover them."}`),
                      missing.length > 0 && stillOpen(lead) && leadSubjectId && !isPreview() && h(ActionButton, {
                        size: "sm",
                        onClick: async () => {
                          try {
                            await recordIn(group.request_id, leadSubjectId);
                          } catch (error) {
                            const err = /** @type {DeletionApiError} */ (error);
                            if (isDeletionConflict(err)) {
                              err.message = "This request can no longer take more servers. Record a new request to cover them.";
                            }
                            throw err;
                          }
                          toast("Request recorded in the missing servers", "success");
                        },
                      }, "Record in the missing servers"),
                      unreadable.size > 0 && h("p", { className: "err" }, "Some servers could not be read; their status is unknown.")),
                    h(Table.Td, null,
                      stale && lead.state === "verified" && h("p", { className: "muted" }, "Another server is ready since the preview. Preview again before confirming."),
                      h(DeletionRequestControls, {
                        request: total,
                        call,
                        onPreview,
                        preview: stale ? null : preview,
                        where: "the servers we host",
                        deps,
                      })),
                  );
                }),
          ),
        ),
      ),
    );
  }

  return { TabDeletions, TabOwnerDeletions };
}
