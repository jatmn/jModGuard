/**
 * Members directory, member import/reconcile status panel, and member history
 * viewer tab.
 */
import React, { useEffect, useRef, useState } from "react";
import { Badge, Box, Table } from "../tools/webui/mantine.js";
import {
  ListControls,
  ListLoadProgress,
  ListSortHeading,
  caseListQuery,
  listLoadProgress,
  readListPage,
  useListControls,
} from "./list-controls.js";
import {
  memberDuration,
  memberGapCause,
  memberGapWhen,
  memberInstant,
  memberPageLabel,
  memberSyncStatusLabel,
  memberTime,
} from "./members-model.js";
import { createState, useStore } from "./state.js";
import {
  DataTable,
  SentinelCard,
  helpTooltip,
  pageHeader,
  renderPagedTable,
} from "./ui-primitives.js";
import { MEMBERS_LIST } from "./workspace-lists.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").BotActionRecord} BotActionRecord
 * @typedef {import("./api-types.d.ts").MemberHistoryPageWire} MemberHistoryPageWire
 * @typedef {import("./api-types.d.ts").MemberListResponseWire} MemberListResponseWire
 * @typedef {import("./api-types.d.ts").MemberProfileWire} MemberProfileWire
 * @typedef {import("./api-types.d.ts").MemberSyncOperation} MemberSyncOperation
 * @typedef {import("./api-types.d.ts").MemberSyncStatusWire} MemberSyncStatusWire
 */

/**
 * @typedef {MemberSyncStatusWire & {
 *   readonly committed_count?: number | null,
 *   readonly committed?: number | null,
 *   readonly initial_completed_at_ms?: number | null,
 *   readonly as_of_ms?: number | null,
 *   readonly elapsed_seconds?: number | null,
 * }} MemberSyncStatusCompat
 */

/**
 * @typedef {{
 *   variant?: string,
 *   size?: string,
 *   disabled?: boolean,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} MemberActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof import("./icons.js").ACTION_ICONS,
 *   label: string,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} MemberIconButtonProps
 */

/**
 * @typedef {{
 *   coverage: React.ReactNode,
 *   summary: React.ReactNode[],
 *   notes: React.ReactNode[],
 *   details: React.ReactNode,
 *   error: React.ReactNode,
 * }} SyncViewSnapshot
 */

/**
 * @typedef {
 *   | { kind: "idle" }
 *   | { kind: "awaiting-receipt" | "awaiting-status", job: { id: string, operation: MemberSyncOperation, state: string } }
 * } SyncControlState
 */

/**
 * @typedef {
 *   | { rows: readonly MemberProfileWire[], renderRow: (member: MemberProfileWire, index: number) => React.ReactElement<{ "aria-rowindex"?: number }>, fallback?: undefined }
 *   | { fallback?: React.ReactNode, rows?: undefined, renderRow?: undefined }
 * } MemberRowsState
 */

/**
 * @typedef {{
 *   invalidateResults?: () => void,
 *   loadChangedFilters?: () => void,
 *   first?: () => void,
 *   next?: () => void,
 *   refresh?: () => void,
 *   cancel?: () => void,
 * }} MemberTabHandlers
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<MemberActionButtonProps>,
 *   IconButton: React.ComponentType<MemberIconButtonProps>,
 *   apiRead: <T = unknown>(path: string, signal?: AbortSignal) => Promise<T>,
 *   canManageServer: () => boolean,
 *   confirmAction: (message: string, options?: { title?: string, confirmLabel?: string, destructive?: boolean }) => Promise<boolean>,
 *   getEnrollmentId: () => string | null | undefined,
 *   getGuildId: () => string,
 *   getTab: () => string,
 *   isPreview: () => boolean,
 *   navigate: (tab: string, destination?: URLSearchParams | null) => unknown,
 *   registerAuthLossCleanup: (fn: () => void) => () => void,
 *   submitBotAction: (path: string, method: string, body: Record<string, unknown>) => Promise<BotActionRecord>,
 *   takePendingMember: (guildId: string) => { guildId: string, userId: string } | null,
 * }} MembersDeps
 */

/** @type {readonly ["members", "bans", "verify", "audit", "local_history"]} */
const SYNC_PHASES = ["members", "bans", "verify", "audit", "local_history"];

/** @type {Record<string, string>} */
const PHASE_LABELS = {
  members: "Members",
  bans: "Current bans",
  verify: "Departure checks",
  audit: "Audit log entries",
  local_history: "Local case history",
};

/** @type {Record<string, string>} */
const SYNC_STATUS_TONES = {
  complete: "badge-success",
  needs_attention: "badge-error",
  paused: "badge-warning",
  waiting: "badge-warning",
};

/** @type {readonly (readonly [MemberSyncOperation, string])[]} */
const SYNC_OPERATIONS = [
  ["pause", "Pause"],
  ["resume", "Resume"],
  ["retry", "Retry"],
  ["reconcile", "Reconcile from Discord"],
];

/** @type {Record<string, string>} */
const HISTORY_SOURCE_LABELS = {
  discord_audit: "Discord audit action",
  discord_audit_unresolved: "Confirmed Discord audit action; local case association unresolved",
  application_audit_linked: "Bot action linked to Discord audit",
  gateway_observation_unlinked: "Gateway observation; action time unconfirmed",
  state_reconciliation: "Verified from current Discord state; transition time unknown",
  application: "Bot action",
};

/** @param {unknown} error */
function errorStatusOf(error) {
  return error && typeof error === "object" && "status" in error && typeof error.status === "number"
    ? error.status
    : null;
}

/** @param {unknown} error */
function errorCodeOf(error) {
  return error && typeof error === "object" && "code" in error && typeof error.code === "string"
    ? error.code
    : null;
}

/** @param {unknown} error */
function retryAfterMsOf(error) {
  return error && typeof error === "object" && "retryAfterMs" in error && typeof error.retryAfterMs === "number"
    ? error.retryAfterMs
    : 0;
}

/**
 * @param {{ store: import("./state.js").StateStore<SyncViewSnapshot> }} props
 */
function MemberImportStatus({ store }) {
  const { coverage, summary, notes, details, error } = useStore(store);
  return h(
    React.Fragment,
    null,
    coverage,
    h(
      "section",
      { "aria-label": "Member import status" },
      h("div", { className: "row" }, ...summary),
      // Fixed slots keep an opened Details disclosure open across status refreshes.
      h("div", null, ...notes),
      details,
      error,
    ),
  );
}

/**
 * Bind Members tab to workspace runtime helpers.
 *
 * @param {MembersDeps} deps
 */
export function createMembersTab(deps) {
  const {
    ActionButton,
    IconButton,
    apiRead,
    canManageServer,
    confirmAction,
    getEnrollmentId,
    getGuildId,
    getTab,
    isPreview,
    navigate,
    registerAuthLossCleanup,
    submitBotAction,
    takePendingMember,
  } = deps;

  function tabMembers() {
    const guildId = getGuildId();
    const enrollmentId = getEnrollmentId();
    /** @type {React.MutableRefObject<MemberTabHandlers>} */
    const handlers = useRef({});
    // Only the import status subscribes to countdown and status refreshes.
    const [syncView] = useState(() =>
      createState(/** @type {SyncViewSnapshot} */ ({
        coverage: null,
        summary: [h("p", { key: "loading" }, "Loading import status…")],
        notes: [],
        details: null,
        error: null,
      })),
    );
    const [memberRows, setMemberRows] = useState(/** @type {MemberRowsState} */ ({}));
    const [progress, setProgress] = useState(/** @type {number | null} */ (null));
    const [detailParts, setDetailParts] = useState(/** @type {React.ReactNode[]} */ ([]));
    const [pagination, setPagination] = useState({ first: true, next: true, label: "" });
    // A case file's "Member page" link opens this list searched to that member.
    const [memberHandoff] = useState(() => takePendingMember(guildId));
    const controls = useListControls(
      MEMBERS_LIST,
      guildId,
      () => handlers.current.loadChangedFilters?.(),
      () => getGuildId() === guildId && getEnrollmentId() === enrollmentId && getTab() === "members",
      () => handlers.current.invalidateResults?.(),
    );
    useEffect(() => {
      const alive = () =>
        getGuildId() === guildId && getEnrollmentId() === enrollmentId && getTab() === "members";
      let listRequest = 0;
      let statusRequest = 0;
      let detailRequest = 0;
      /** @type {AbortController | null} */
      let listAbort = null;
      /** @type {AbortController | null} */
      let statusAbort = null;
      /** @type {AbortController | null} */
      let detailAbort = null;
      /** @type {ReturnType<typeof setTimeout> | null} */
      let timer = null;
      /** @type {ReturnType<typeof setTimeout> | null} */
      let countdownTimer = null;
      let lifecycle = "active";
      let after = "";
      /** @type {string | null} */
      let nextAfter = null;
      // The page a pending list read will show, and the page currently shown.
      let requestedPage = { number: 1, offset: 0 };
      let shownPage = { number: 1, offset: 0, rows: 0 };
      /** @type {MemberSyncStatusCompat | null} */
      let latestStatus = null;
      let latestStatusRevision = -1;
      let statusRead = "current";
      /** @type {unknown} */
      let lastStatusError = null;
      let latestStatusReceivedAt = 0;
      let pollAttempt = 0;
      let pollDueAt = 0;
      /** @type {SyncControlState} */
      let syncControl = { kind: "idle" };
      /** @type {string | null} */
      let syncActionOutcome = null;
      const controlPending = () => syncControl.kind !== "idle";
      /**
       * @param {BotActionRecord} job
       * @param {MemberSyncOperation} operation
       */
      const observeControl = (job, operation) => {
        syncControl = {
          kind: job.state === "succeeded" ? "awaiting-status" : "awaiting-receipt",
          job: { id: job.id, operation, state: job.state },
        };
      };
      /** @type {React.ReactNode} */
      let emptyMembersCell = null;
      const emptyMembersText = () =>
        latestStatus?.status === "complete"
          ? "No members match these filters."
          : "No saved members match yet. Import may still be incomplete.";
      const aliveHere = () => lifecycle === "active" && alive();
      const clearTimer = () => {
        if (timer !== null) clearTimeout(timer);
        timer = null;
      };
      const clearCountdown = () => {
        if (countdownTimer !== null) clearTimeout(countdownTimer);
        countdownTimer = null;
      };
      /** @param {MemberSyncStatusCompat | null | undefined} sync */
      const auditPaginationStalled = (sync) =>
        sync?.audit_recovery_status === "needs_attention" &&
        sync?.audit_recovery_reason === "pagination_stalled";
      /** @param {MemberSyncStatusCompat | null | undefined} sync */
      const memberSyncRetryEnabled = (sync) =>
        (sync?.status != null && ["needs_attention", "waiting"].includes(sync.status)) ||
        (sync?.status === "complete" && auditPaginationStalled(sync));
      const schedulePoll = () => {
        clearTimer();
        if (!aliveHere()) return;
        const scheduled = ["queued", "running", "waiting"];
        /** @type {number[]} */
        const attempts = [];
        const importAttempt = latestStatus?.next_attempt_at;
        if (importAttempt != null || (latestStatus?.status != null && scheduled.includes(latestStatus.status)))
          attempts.push(Number(importAttempt) || 0);
        const auditAttempt = latestStatus?.audit_recovery_next_attempt_at;
        const auditStatus = latestStatus?.audit_recovery_status;
        // Stalled pagination keeps a checkpoint for manual Retry.
        if (
          auditStatus !== "complete" &&
          !auditPaginationStalled(latestStatus) &&
          (auditAttempt != null || (auditStatus != null && scheduled.includes(auditStatus)))
        )
          attempts.push(Number(auditAttempt) || 0);
        const reconcileAttempt = latestStatus?.automatic_reconcile_at;
        if (reconcileAttempt != null) attempts.push(Number(reconcileAttempt) || 0);
        if (statusRead !== "retry-needed" && !controlPending() && !attempts.length) {
          pollDueAt = 0;
          return;
        }
        if (!pollDueAt) {
          let delay = Math.min(10000 * 2 ** Math.min(pollAttempt, 5), 300000);
          // Worker deadlines pace successful reads when no control is pending.
          if (statusRead === "current" && attempts.length && !controlPending()) {
            const statusNow = Number(latestStatus?.as_of) || latestStatusReceivedAt;
            const elapsed = Date.now() - latestStatusReceivedAt;
            delay = Math.max(delay, Math.min(...attempts) - statusNow - elapsed);
          }
          delay = Math.max(delay, retryAfterMsOf(lastStatusError));
          pollDueAt = Date.now() + delay;
        }
        if (document.visibilityState !== "visible") return;
        timer = setTimeout(() => {
          timer = null;
          if (Date.now() < pollDueAt) return schedulePoll();
          pollDueAt = 0;
          ++pollAttempt;
          loadStatus();
        }, Math.min(Math.max(0, pollDueAt - Date.now()), 2147483647));
      };
      /** @param {number | string | null | undefined} value */
      const asDate = (value) => memberTime(value);
      /** @param {MemberSyncStatusCompat} sync */
      const renderStatus = (sync) => {
        clearCountdown();
        const complete = sync.status === "complete";
        // Before the bot admits the first job, or after its metadata is lost, there is no run to describe.
        const noJob = !sync.run_id && ["queued", "needs_attention"].includes(sync.status);
        /** @type {React.ReactNode[]} */
        const summary = [];
        /** @type {React.ReactNode[]} */
        const notes = [];
        const title = sync.run_kind === "reconcile" ? "Reconcile from Discord" : "Initial member import";
        const currentPhase =
          sync.phase === "complete" && sync.status !== "complete" && sync.local_history_complete === false
            ? SYNC_PHASES.indexOf("local_history")
            : SYNC_PHASES.indexOf(/** @type {typeof SYNC_PHASES[number]} */ (String(sync.phase || "")));
        const stalled = sync.coverage === "stalled";
        const statusLabel = stalled ? "Stalled" : memberSyncStatusLabel(sync.status);
        const statusTone = stalled ? "badge-warning" : SYNC_STATUS_TONES[sync.status] || "badge-info";
        /** @type {Record<string, number | null | undefined>} */
        const phaseCounts = {
          members: sync.member_processed,
          bans: sync.ban_processed,
          verify: sync.verify_processed,
          audit: sync.audit_processed,
        };
        // Local case history records only completion, never a committed count.
        /** @param {string | undefined} phase */
        const phaseNotCounted = (phase) => phase === "local_history";
        const processed = Number(sync.processed ?? sync.committed_count ?? sync.committed ?? 0);
        const currentPhaseKey = SYNC_PHASES[currentPhase];
        const phaseProcessed = currentPhaseKey != null && phaseCounts[currentPhaseKey] != null ? Number(phaseCounts[currentPhaseKey]) : null;
        const total = sync.total_estimate == null ? null : Number(sync.total_estimate);
        const percent =
          sync.status === "complete"
            ? 100
            : sync.percent == null
              ? null
              : Math.min(99, Math.max(0, Number(sync.percent)));
        const totalKind = sync.total_is_estimated === false ? "counted" : "estimated";
        const memberPhase = sync.phase === "members";
        let totalDescription = "current phase total unknown";
        if (total !== null && sync.total_is_estimated === false)
          totalDescription = `${total.toLocaleString()} members counted`;
        else if (total !== null && memberPhase)
          totalDescription = `approximately ${total.toLocaleString()} members estimated`;
        const ranFor = !!sync.started_at && Number(sync.last_success_at) >= Number(sync.started_at);
        if (complete) {
          // A finished run is history: one line with its counts, date and duration.
          /** @type {string[]} */
          const counts = [];
          const members = sync.member_processed ?? (sync.total_is_estimated === false ? sync.total_estimate : null);
          if (members != null) counts.push(`${Number(members).toLocaleString()} members`);
          if (sync.ban_processed != null) counts.push(`${Number(sync.ban_processed).toLocaleString()} bans`);
          const verb = sync.run_kind === "reconcile" ? "Reconciled" : "Imported";
          const finishedAt = memberInstant(
            sync.last_success_at ??
              (sync.run_kind === "reconcile" ? null : (sync.initial_completed_at_ms ?? sync.initial_completed_at)),
          );
          summary.push(
            h(
              "p",
              { role: "status" },
              counts.length ? `${verb} ${counts.join(" and ")}` : `${title} complete`,
              finishedAt ? " on " : null,
              finishedAt
                ? h(
                    "time",
                    { dateTime: finishedAt.toISOString() },
                    finishedAt.toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" }),
                  )
                : null,
              ranFor ? ` (${memberDuration(Number(sync.last_success_at) - Number(sync.started_at))})` : null,
            ),
          );
        } else if (noJob && sync.status === "queued") {
          summary.push(
            h(
              "p",
              { role: "status", className: "muted" },
              "The bot will create the first import job when it is online. Import controls become available after that job exists.",
            ),
          );
        } else {
          const progressText =
            percent === null ? "" : ` · ${Math.round(percent)}% of ${totalKind} member phase`;
          summary.push(
            h(
              "p",
              { role: "status", className: "row" },
              h(Badge, { component: "span", className: `badge${statusTone ? ` ${statusTone}` : ""}` }, statusLabel),
              h(
                "span",
                null,
                `${title}${currentPhase >= 0 && currentPhaseKey ? ` · Stage: ${PHASE_LABELS[currentPhaseKey]}` : ""}${progressText}`,
              ),
              sync.status_reason ? h("span", { className: "muted" }, sync.status_reason) : null,
            ),
          );
        }
        if (noJob && sync.status === "needs_attention") {
          notes.push(
            h(
              Box,
              { component: "p", className: "alert alert-warning" },
              "Import metadata is unavailable. Controls are disabled until the saved job is restored or repaired.",
            ),
          );
        }
        const serverReadAt = Number(sync.as_of ?? sync.as_of_ms);
        const statusNow =
          Number.isFinite(serverReadAt) && serverReadAt > 0
            ? serverReadAt + Math.max(0, Date.now() - latestStatusReceivedAt)
            : Date.now();
        if (!complete && !noJob) {
          notes.push(
            h("progress", {
              max: "100",
              value: percent ?? undefined,
              "aria-label": "Import progress",
              "aria-valuetext":
                percent === null
                  ? phaseNotCounted(currentPhaseKey) && currentPhaseKey
                    ? `${PHASE_LABELS[currentPhaseKey]} stage; records not counted`
                    : `${phaseProcessed == null ? "Unknown number of" : phaseProcessed} records committed in current phase; total unknown`
                  : `${Math.round(percent)} percent of ${totalKind} member stage`,
            }),
          );
          const elapsed =
            sync.elapsed_seconds ??
            (sync.started_at ? Math.max(0, (statusNow - Number(sync.started_at)) / 1000) : null);
          const workerUnconfirmed = sync.estimate_reason != null && ["worker_unconfirmed", "worker_offline"].includes(sync.estimate_reason);
          const forecastUnknown =
            stalled || workerUnconfirmed ||
            ["paused", "needs_attention"].includes(sync.status) ||
            (sync.status === "waiting" && sync.estimate_reason !== "rate_limited") ||
            sync.estimate_reason === "discord_unavailable";
          const phaseFinish = Number(sync.phase_finish_at);
          const forecastAvailable =
            !forecastUnknown &&
            sync.phase_remaining_seconds != null &&
            sync.phase_finish_at != null &&
            Number.isFinite(phaseFinish) &&
            phaseFinish > statusNow;
          const remaining = workerUnconfirmed
            ? "Unknown until worker activity is confirmed"
            : !forecastAvailable
              ? "Unknown"
              : `about ${Math.ceil((phaseFinish - statusNow) / 60000)} minutes for this phase`;
          const overallFinish = Number(sync.overall_finish_at);
          const finish = forecastAvailable
            ? asDate(
                sync.overall_finish_at != null && Number.isFinite(overallFinish) && overallFinish > statusNow
                  ? sync.overall_finish_at
                  : sync.phase_finish_at,
              )
            : "Unknown";
          notes.push(
            h(
              "p",
              { className: "muted" },
              `Elapsed: ${elapsed == null ? "Unknown" : `${Math.round(Number(elapsed) / 60)} minutes`} · Remaining: ${remaining} · Expected finish: ${finish}`,
            ),
          );
        }
        if (
          sync.phase === "members" &&
          sync.phase_finish_at != null &&
          sync.estimate_reason?.startsWith("preliminary member-stage estimate")
        ) {
          notes.push(
            h(
              "p",
              { className: "muted" },
              "Preliminary member-stage estimate; later stages have unknown totals.",
            ),
          );
        }
        if (sync.estimate_reason === "worker_unconfirmed")
          notes.push(
            h(
              "p",
              { className: "muted" },
              "Worker activity is not recently confirmed. The bot may be between paced pages; timing will resume when activity is confirmed.",
            ),
          );
        if (sync.estimate_reason === "worker_offline")
          notes.push(
            h("p", { className: "muted" }, "The bot worker is offline. Timing will resume when it is online."),
          );
        if (sync.next_attempt_at) {
          const nextAttempt = Number(sync.next_attempt_at);
          const rateLimited =
            sync.status === "waiting" &&
            (sync.status_reason === "rate_limited" || sync.estimate_reason === "rate_limited");
          let retryText = `Next attempt: ${asDate(sync.next_attempt_at)}`;
          if (rateLimited && Number.isFinite(nextAttempt)) {
            const seconds = Math.max(0, Math.ceil((nextAttempt - statusNow) / 1000));
            retryText = `${seconds ? `Rate limit: retry in ${Math.floor(seconds / 60)}m ${seconds % 60}s` : "Rate limit: retry due now"} · ${retryText}`;
            if (
              seconds &&
              aliveHere() &&
              document.visibilityState === "visible" &&
              statusRead !== "retry-needed" &&
              latestStatus === sync
            ) {
              countdownTimer = setTimeout(() => {
                countdownTimer = null;
                if (aliveHere() && latestStatus === sync) renderStatus(sync);
              }, 1000);
            }
          }
          notes.push(h("p", { className: "muted" }, retryText));
        } else if (stalled) {
          notes.push(h("p", { className: "muted" }, "Next attempt: not scheduled"));
        }
        /**
         * @param {MemberSyncOperation} operation
         * @param {string} label
         */
        function syncControlButton(operation, label) {
          // Mirror the API's validate_member_sync_operation: omit controls this state can never accept.
          const valid = {
            pause: ["queued", "running", "waiting"].includes(sync.status),
            resume: sync.status === "paused",
            retry: memberSyncRetryEnabled(sync),
            reconcile: sync.status === "complete" && !!sync.initial_completed_at,
          }[operation];
          if (!valid) return null;
          const disabled = !sync.run_id || controlPending();
          return h(
            ActionButton,
            {
              size: "sm",
              disabled,
              onClick: async () => {
                if (!latestStatus?.run_id) return;
                if (
                  operation === "reconcile" &&
                  !(await confirmAction(
                    "Request a full current-member and current-ban reconciliation from Discord? This can take a while.",
                    { title: "Reconcile member directory", confirmLabel: "Start reconciliation" },
                  ))
                )
                  return;
                /** @type {BotActionRecord} */
                let job;
                try {
                  job = await submitBotAction(`/api/guilds/${guildId}/member-sync/actions`, "POST", {
                    operation,
                  });
                } catch (error) {
                  const status = errorStatusOf(error);
                  const code = errorCodeOf(error);
                  if (
                    status !== 409 ||
                    code === null ||
                    !["member_sync_missing_job", "member_sync_invalid_operation"].includes(code)
                  )
                    throw error;
                  if (!aliveHere()) return;
                  syncActionOutcome = error instanceof Error ? error.message : String(error);
                  if (latestStatus) renderStatus(latestStatus);
                  loadStatus();
                  return;
                }
                if (!aliveHere()) return;
                syncActionOutcome = null;
                if (["pending", "claimed", "running", "succeeded"].includes(job.state)) {
                  observeControl(job, operation);
                } else {
                  syncActionOutcome = `${label} action ${job.state}. Check Bot actions for details.`;
                }
                if (latestStatus) renderStatus(latestStatus);
                schedulePoll();
                loadStatus();
              },
            },
            label,
          );
        }
        const reconciling = sync.coverage === "reconciling";
        const auditRecovery = sync.gap_auto_clear && sync.status === "complete" &&
          (reconciling || sync.coverage == null) &&
          (sync.audit_recovery_status === undefined ||
            (sync.audit_recovery_status !== null && ["queued", "running"].includes(sync.audit_recovery_status)));
        const reconcileInNotice = sync.reconciliation_needed && !reconciling && !auditRecovery && !isPreview() && canManageServer();
        const reconcileButton = reconcileInNotice && syncControlButton("reconcile", "Reconcile from Discord");
        /** @type {React.ReactNode} */
        let coverage;
        if (sync.reconciliation_needed) {
          const when = memberGapWhen(sync.gap_at);
          const cause = memberGapCause(sync.reconciliation_reason, when);
          let recovery = "Select Reconcile from Discord to re-check the full member and ban lists. This can take a while on large servers.";
          if (sync.automatic_reconcile_at && !reconciling) {
            recovery = Number(sync.automatic_reconcile_at) > statusNow
              ? `Next automatic Reconcile: ${asDate(sync.automatic_reconcile_at)}. You can select Reconcile from Discord to start sooner.`
              : "The bot can queue an automatic Reconcile. You can select Reconcile from Discord to start sooner.";
          } else if (reconciling) {
            recovery = "The bot will re-check the member and ban lists using its normal request pace.";
          } else if (sync.coverage && !sync.initial_completed_at) {
            recovery = "The bot can reconcile this gap after the initial import finishes.";
          } else if (sync.coverage && !sync.run_id) {
            recovery = "The saved import job needs repair before Reconcile can run.";
          } else if (sync.run_kind === "reconcile" && sync.status === "needs_attention") {
            recovery = "Resolve the reported error and select Retry to resume Reconcile.";
          } else if (sync.run_kind === "reconcile" && sync.status === "paused") {
            recovery = "Select Resume to continue Reconcile.";
          } else if (sync.phase === "complete" && sync.local_history_complete === false) {
            recovery = "The bot is finishing local case history.";
          } else if (sync.status === "waiting" || sync.audit_recovery_status === "waiting" ||
                     (sync.gap_auto_clear && sync.audit_recovery_reason === "permission_denied")) {
            recovery = "The bot will retry at the next attempt shown below.";
          }
          coverage = auditRecovery
            ? h(
                "p",
                { id: "member-coverage-notice", className: "muted", role: "status" },
                `The bot restarted${when}. Ban and unban actions from the restart are being caught up automatically; no action is needed.`,
              )
            : h(
                "div",
                { id: "member-coverage-notice", className: reconciling ? "muted" : "alert alert-warning alert-wrap", role: "status" },
                h(
                  "div",
                  {},
                  h("strong", {}, reconciling ? "Member list reconciling" : "Member list may be out of date"),
                  h("p", {}, `${cause}, so it may have missed some joins, leaves, or bans. ${recovery}`),
                ),
                reconcileButton && h("div", { className: "row" }, reconcileButton),
              );
        } else {
          coverage = h(
            "p",
            { id: "member-coverage-notice", className: "muted", role: "status" },
            complete
              ? "Member list: up to date"
              : sync.coverage === "not_started"
                ? "Member list: not imported"
                : [
                  "Member list: ",
                  h("span", { key: "partial", className: "badge badge-warning" }, "partial"),
                  " ",
                  // Not live: opening the explanation must not re-announce the status line.
                  h(
                    "span",
                    { key: "help", "aria-live": "off" },
                    helpTooltip(
                      "About partial results",
                      "Results stay partial until the import finishes. Older join or ban dates may be missing.",
                    ),
                  ),
                ],
          );
        }
        if (sync.audit_recovery_status && sync.audit_recovery_status !== "complete") {
          const phase =
            sync.audit_recovery_phase === "ban"
              ? "Ban actions"
              : sync.audit_recovery_phase === "unban"
                ? "Unban actions"
                : "Ban and unban actions";
          notes.push(
            h(
              "p",
              { className: "muted" },
              `Bounded audit recovery: ${phase} · ${sync.audit_recovery_status} · ${Number(sync.audit_recovery_processed || 0).toLocaleString()} entries checked${sync.audit_recovery_reason ? ` · ${sync.audit_recovery_reason}` : ""}`,
            ),
          );
          if (sync.audit_recovery_next_attempt_at)
            notes.push(
              h(
                "p",
                { className: "muted" },
                `Audit recovery next attempt: ${asDate(sync.audit_recovery_next_attempt_at)}`,
              ),
            );
          if (sync.audit_recovery_last_progress_at)
            notes.push(
              h(
                "p",
                { className: "muted" },
                `Audit recovery last progressed: ${asDate(sync.audit_recovery_last_progress_at)}`,
              ),
            );
        }
        if (syncControl.kind !== "idle")
          notes.push(
            h(
              "p",
              { role: "status" },
              `${syncControl.job.operation.slice(0, 1).toUpperCase()}${syncControl.job.operation.slice(1)} requested · bot action ${syncControl.job.state}. Waiting for the import status to reflect it.`,
            ),
          );
        if (syncActionOutcome) notes.push(h("p", { className: "err", role: "status" }, syncActionOutcome));
        if (!isPreview() && canManageServer()) {
          for (const [operation, label] of SYNC_OPERATIONS) {
            const control = operation === "reconcile" && reconcileInNotice ? null : syncControlButton(operation, label);
            if (control) summary.push(control);
          }
        }
        // Counters and secondary times stay one click away, collapsed by default.
        /** @type {React.ReactNode} */
        let details = null;
        if (!noJob) {
          /** @type {Array<[string, string]>} */
          const facts = [];
          const initialCompletedAt = sync.initial_completed_at_ms ?? sync.initial_completed_at;
          if (sync.run_kind === "reconcile" && initialCompletedAt)
            facts.push(["Initial import finished", asDate(initialCompletedAt)]);
          /** @type {readonly (readonly ["last_success_processed" | "last_success_inserted" | "last_success_updated" | "last_success_unchanged", string])[]} */
          const runCountFields = [
            ["last_success_processed", "processed"],
            ["last_success_inserted", "inserted"],
            ["last_success_updated", "updated"],
            ["last_success_unchanged", "unchanged"],
          ];
          const runCounts = runCountFields
            .filter(([key]) => sync[key] != null)
            .map(([key, label]) => `${Number(sync[key]).toLocaleString()} ${label}`);
          if (complete) {
            if (runCounts.length) facts.push(["Run results", runCounts.join(" · ")]);
          } else {
            if (sync.last_success_at)
              facts.push([
                "Last successful run",
                `${asDate(sync.last_success_at)}${runCounts.length ? ` · ${runCounts.join(" · ")}` : ""}`,
              ]);
            facts.push(["Last progress", asDate(sync.last_progress_at)]);
          }
          if (Number(sync.unseen_candidate_count || 0) > 0)
            facts.push(["Departure checks waiting", Number(sync.unseen_candidate_count).toLocaleString()]);
          if (sync.as_of_ms || sync.as_of) facts.push(["Status checked", asDate(sync.as_of_ms ?? sync.as_of)]);
          details = h(
            "details",
            null,
            h("summary", null, "Details"),
            h(
              DataTable,
              { headings: ["Stage", "State", "Saved"], striped: false },
              SYNC_PHASES.map((phase, index) =>
                h(
                  Table.Tr,
                  { key: phase },
                  h(Table.Td, null, PHASE_LABELS[phase]),
                  h(
                    Table.Td,
                    null,
                    complete || (currentPhase >= 0 && index < currentPhase)
                      ? "Done"
                      : index === currentPhase
                        ? statusLabel
                        : "Pending",
                  ),
                  h(
                    Table.Td,
                    null,
                    phaseNotCounted(phase)
                      ? "Not counted"
                      : phaseCounts[phase] == null
                        ? "Unknown"
                        : Number(phaseCounts[phase]).toLocaleString(),
                  ),
                ),
              ),
              h(
                Table.Tr,
                { key: "summary" },
                h(Table.Th, { scope: "row" }, "Total"),
                h(
                  Table.Td,
                  { colSpan: 2 },
                  `${Number.isFinite(processed) ? processed.toLocaleString() : "0"} records saved in this run · ${totalDescription}`,
                ),
              ),
            ),
            h(
              "dl",
              { className: "member-sync-details" },
              ...facts.flatMap(([label, value]) => [
                h("dt", { key: `${label}-t` }, label),
                h("dd", { key: `${label}-d` }, value),
              ]),
            ),
          );
        }
        syncView.set({ coverage, summary, notes, details, error: null });
      };
      const loadStatus = async () => {
        if (!aliveHere()) return;
        clearTimer();
        pollDueAt = 0;
        // A succeeded receipt is durable before this primary status read starts.
        // Its effect (or a later state) must therefore be visible in the result.
        const succeededId = syncControl.kind === "awaiting-status" ? syncControl.job.id : null;
        const request = ++statusRequest;
        statusAbort?.abort();
        statusAbort = new AbortController();
        try {
          /** @type {MemberSyncStatusCompat} */
          const sync = await apiRead(`/api/guilds/${guildId}/member-sync`, statusAbort.signal);
          if (!aliveHere() || request !== statusRequest) return;
          const revision = Number(sync.progress_revision ?? 0);
          if (latestStatus && revision < latestStatusRevision && controlPending()) {
            syncActionOutcome =
              "Import status changed after a restore. Check Bot actions before repeating the requested control.";
            syncControl = { kind: "idle" };
          }
          if (latestStatus && (revision !== latestStatusRevision ||
            sync.status !== latestStatus.status ||
            sync.audit_recovery_status !== latestStatus.audit_recovery_status ||
            sync.audit_recovery_processed !== latestStatus.audit_recovery_processed)) pollAttempt = 0;
          statusRead = "current";
          lastStatusError = null;
          if (succeededId && syncControl.kind !== "idle" && syncControl.job.id === succeededId) syncControl = { kind: "idle" };
          latestStatus = sync;
          latestStatusRevision = revision;
          latestStatusReceivedAt = Date.now();
          if (emptyMembersCell)
            setMemberRows({ fallback: h(Table.Tr, null, h(Table.Td, { colSpan: 5, className: "muted" }, emptyMembersText())) });
          renderStatus(sync);
          schedulePoll();
          if (syncControl.kind !== "idle") {
            const pendingId = syncControl.job.id;
            const pendingOperation = syncControl.job.operation;
            try {
              /** @type {BotActionRecord[]} */
              const jobs = await apiRead(`/api/guilds/${guildId}/actions`, statusAbort.signal);
              if (!aliveHere() || request !== statusRequest || syncControl.kind === "idle" || syncControl.job.id !== pendingId) return;
              const job = jobs.find((item) => item.id === pendingId);
              if (job && ["failed", "uncertain", "cancelled", "expired"].includes(job.state)) {
                syncActionOutcome = `${pendingOperation} action ${job.state}. Check Bot actions for details.`;
                syncControl = { kind: "idle" };
              } else if (job) {
                observeControl(job, pendingOperation);
                if (job.state === "succeeded") {
                  // This status was read before the receipt. Read again in causal order.
                  loadStatus();
                  return;
                }
              }
              renderStatus(sync);
              schedulePoll();
            } catch (_error) {
              // Keep the acknowledged request visible and retry its receipt on the next poll.
            }
          }
        } catch (error) {
          if (!aliveHere() || request !== statusRequest) return;
          statusRead = "retry-needed";
          lastStatusError = error;
          if (latestStatus) renderStatus(latestStatus);
          else syncView.set({ coverage: null, summary: [], notes: [], details: null });
          syncView.set({
            error: h(
              "p",
              { className: "err", role: "status" },
              latestStatus
                ? "Could not refresh import status. Showing the last saved status; retrying shortly while visible."
                : "Could not load import status. Retrying shortly while visible.",
            ),
          });
          schedulePoll();
        } finally {
          if (request === statusRequest) statusAbort = null;
        }
      };
      const loadMembers = async () => {
        const request = ++listRequest;
        listAbort?.abort();
        const controller = new AbortController();
        listAbort = controller;
        emptyMembersCell = null;
        const target = requestedPage;
        const size = controls.pageSize();
        setProgress(listLoadProgress(size));
        setPagination({ first: true, next: true, label: "" });
        setMemberRows({ fallback: h(Table.Tr, {}, h(Table.Td, { colSpan: 5 }, "Loading members…")) });
        try {
          const q = controls.query();
          if (after) q.set("after", after);
          const page = /** @type {MemberListResponseWire} */ (/** @type {unknown} */ (await readListPage({
            read: apiRead,
            path: `/api/guilds/${guildId}/members`,
            query: q,
            collection: "members",
            size,
            signal: controller.signal,
            onProgress: setProgress,
          })));
          if (!aliveHere() || request !== listRequest) return;
          nextAfter = page.next_cursor || null;
          const members = page.members || [];
          shownPage = { ...target, rows: members.length };
          setPagination({
            first: !after,
            next: !nextAfter,
            label: memberPageLabel(shownPage.number, shownPage.offset, shownPage.rows,
              page.total ?? (nextAfter ? null : shownPage.offset + shownPage.rows)),
          });
          /** @param {MemberProfileWire} member */
          const renderRow = (member) =>
            h(
              Table.Tr,
              { key: member.user_id },
              h(
                Table.Td,
                {},
                h("strong", {}, member.display_name || member.username || member.user_id),
                member.username ? h("small", { className: "muted" }, ` @${member.username}`) : null,
              ),
              h(
                Table.Td,
                {},
                h("code", {}, member.user_id),
                " ",
                h(IconButton, {
                  action: "copy",
                  label: `Copy user ID ${member.user_id}`,
                  onClick: () => navigator.clipboard.writeText(member.user_id),
                }),
              ),
              h(Table.Td, {}, asDate(member.joined_at_ms)),
              h(
                Table.Td,
                {},
                member.is_banned
                  ? "Currently banned"
                  : member.is_current
                    ? "Current"
                    : member.ever_banned
                      ? "Previously banned"
                      : "Departed",
                member.is_banned && member.current_ban_reason
                  ? h("small", { className: "muted" }, ` · Current reason: ${member.current_ban_reason}`)
                  : null,
              ),
              h(
                Table.Td,
                {},
                h(IconButton, {
                  action: "view",
                  label: "View history",
                  onClick: () => openMember(member.user_id, member.display_name),
                }),
              ),
            );
          emptyMembersCell = members.length
            ? null
            : h(Table.Td, { colSpan: 5, className: "muted" }, emptyMembersText());
          setMemberRows(members.length
            ? { rows: members, renderRow }
            : { fallback: h(Table.Tr, {}, emptyMembersCell) });
        } catch (_error) {
          if (!aliveHere() || request !== listRequest) return;
          setPagination({ first: !after, next: true, label: "" });
          setMemberRows({
            fallback: h(Table.Tr, {}, h(Table.Td, { colSpan: 5, className: "err", role: "alert" }, "Could not load members. Refresh to retry.")),
          });
        } finally {
          if (aliveHere() && request === listRequest) setProgress(null);
        }
      };
      /**
       * @param {string} userId
       * @param {string | null | undefined} displayName
       */
      const openMember = async (userId, displayName) => {
        const request = ++detailRequest;
        detailAbort?.abort();
        detailAbort = new AbortController();
        /** @type {string | null} */
        let cursor = null;
        setDetailParts([h("p", {}, "Loading member history…")]);
        /** @type {React.ReactNode[]} */
        const parts = [];
        const appendPage = async () => {
          const q = new URLSearchParams({ limit: "50" });
          if (cursor) q.set("after", cursor);
          /** @type {MemberHistoryPageWire} */
          const page = await apiRead(
            `/api/guilds/${guildId}/members/${userId}/history?${q}`,
            detailAbort?.signal,
          );
          if (!aliveHere() || request !== detailRequest) return;
          if (!cursor)
            parts.push(
              h(
                "h3",
                { className: "sf-card-title" },
                displayName ? `History for ${displayName} (${userId})` : `History for ${userId}`,
              ),
            );
          for (const event of page.entries || []) {
            const sourceLabel = (event.source_kind && HISTORY_SOURCE_LABELS[event.source_kind]) || "";
            const eventLabel =
              event.source_kind === "gateway_observation_unlinked"
                ? `${event.kind || "Ban state"} observation`
                : event.source_kind === "discord_audit_unresolved"
                  ? `${event.kind === "ban" ? "Ban" : event.kind === "unban" ? "Unban" : "Discord"} audit entry`
                  : event.kind || "Observation";
            const visibleLabel =
              event.kind === "member_state_observation"
                ? "Membership absence"
                : event.kind === "membership_state_observation"
                  ? "Membership state check"
                  : event.kind === "ban_present_state_observation"
                    ? "Ban present (time unknown)"
                    : event.kind === "ban_absent_state_observation" || event.kind === "ban_state_observation"
                      ? "Ban absent (time unknown)"
                      : eventLabel;
            const caseId = event.case_id;
            parts.push(
              h(
                "p",
                {},
                h("strong", {}, `${visibleLabel} · ${asDate(event.occurred_at_ms)}`),
                caseId
                  ? h(
                      React.Fragment,
                      null,
                      ` · Case ${caseId} `,
                      h(IconButton, {
                        action: "view",
                        label: `Open case ${caseId}`,
                        onClick: () => {
                          if (!aliveHere()) return;
                          navigate("cases", caseListQuery(guildId, caseId) ?? undefined);
                        },
                      }),
                    )
                  : null,
                h(
                  "span",
                  { className: "muted" },
                  `${sourceLabel ? ` ${sourceLabel}` : ""}${event.source_kind === "discord_audit_unresolved" && event.observation_id ? ` · Audit entry ${event.observation_id}` : ""}${event.observed_at_ms && event.source_kind === "state_reconciliation" ? ` · Checked ${asDate(event.observed_at_ms)}` : ""}${event.outcome ? ` · ${event.outcome}` : ""}${event.moderator_id ? ` · moderator ${event.moderator_id}` : ""}${event.reason ? ` · ${event.reason}` : ""}`,
                ),
              ),
            );
          }
          cursor = page.next_cursor || null;
          if (cursor) {
            setDetailParts([
              ...parts,
              h(
                ActionButton,
                {
                  size: "sm",
                  onClick: async () => {
                    setDetailParts([...parts]);
                    await appendPage();
                  },
                },
                "More history",
              ),
            ]);
          } else {
            if (!(page.entries || []).length)
              parts.push(h("p", { className: "muted" }, "No known events. Older history may be unavailable."));
            setDetailParts([...parts]);
          }
        };
        try {
          await appendPage();
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error);
          if (aliveHere() && request === detailRequest && message !== "Failed to fetch")
            setDetailParts([h("p", { className: "err" }, "Could not load history.")]);
        }
      };
      const invalidateResults = () => {
        ++listRequest;
        listAbort?.abort();
        emptyMembersCell = null;
        ++detailRequest;
        detailAbort?.abort();
        after = "";
        nextAfter = null;
        requestedPage = { number: 1, offset: 0 };
        shownPage = { number: 1, offset: 0, rows: 0 };
        setPagination({ first: true, next: true, label: "" });
        setProgress(null);
        setMemberRows({ fallback: h(Table.Tr, {}, h(Table.Td, { colSpan: 5 }, "Loading members…")) });
        setDetailParts([]);
      };
      handlers.current = {
        invalidateResults: () => {
          if (aliveHere()) invalidateResults();
        },
        loadChangedFilters: () => {
          if (!aliveHere()) return;
          invalidateResults();
          loadMembers();
        },
        first: () => {
          after = "";
          requestedPage = { number: 1, offset: 0 };
          loadMembers();
        },
        next: () => {
          if (nextAfter) {
            after = nextAfter;
            requestedPage = { number: shownPage.number + 1, offset: shownPage.offset + shownPage.rows };
            loadMembers();
          }
        },
        refresh: () => {
          loadStatus();
          loadMembers();
        },
        cancel: () => {
          ++listRequest;
          listAbort?.abort();
          setProgress(null);
          setPagination({ first: !after, next: true, label: "" });
          setMemberRows({
            fallback: h(Table.Tr, null, h(Table.Td, { colSpan: 5, role: "status" }, "Loading canceled. Refresh to try again.")),
          });
        },
      };
      const visibility = () => {
        if (document.visibilityState === "visible" && aliveHere()) {
          if (latestStatus) renderStatus(latestStatus);
          if (!pollDueAt && !statusAbort) loadStatus();
          else schedulePoll();
        } else {
          clearTimer();
          clearCountdown();
        }
      };
      document.addEventListener("visibilitychange", visibility);
      const dispose = () => {
        unregisterAuthLoss();
        lifecycle = "disposed";
        clearTimer();
        clearCountdown();
        listAbort?.abort();
        statusAbort?.abort();
        detailAbort?.abort();
        document.removeEventListener("visibilitychange", visibility);
      };
      const unregisterAuthLoss = registerAuthLossCleanup(dispose);
      loadStatus();
      if (memberHandoff) controls.replaceFilters({ q: memberHandoff.userId, status: "all" });
      else loadMembers();
      return dispose;
    }, [guildId, enrollmentId]);
    return h(
      "div",
      null,
      pageHeader(
        "Members",
        "Search saved member identities and known join dates. Default order is newest join first.",
      ),
      h(MemberImportStatus, { store: syncView }),
      h(
        SentinelCard,
        { component: "section" },
        h(
          "div",
          { className: "sf-card-body" },
          h(ListControls, { controls }),
          h(
            "div",
            { className: "row" },
            h(ActionButton, { variant: "default", onClick: () => handlers.current.refresh?.() }, "Refresh"),
            h(
              ActionButton,
              { variant: "default", disabled: pagination.first, onClick: () => handlers.current.first?.() },
              "First page",
            ),
            h(
              ActionButton,
              { variant: "default", disabled: pagination.next, onClick: () => handlers.current.next?.() },
              "Next page",
            ),
            h("span", { className: "muted", "aria-live": "polite" }, pagination.label),
          ),
          progress !== null ? h(ListLoadProgress, { loaded: progress, onCancel: () => handlers.current.cancel?.() }) : null,
          renderPagedTable({
            headings: [
              ...MEMBERS_LIST.columns.map((column) => h(ListSortHeading, { key: column.key, column, controls })),
              "History",
            ],
            rows: memberRows.rows,
            renderRow: memberRows.renderRow ?? (() => h(Table.Tr, null)),
            fallback: memberRows.fallback,
          }),
        ),
      ),
      detailParts.length
        ? h(
            SentinelCard,
            { component: "section", "aria-label": "Member history" },
            h("div", { className: "sf-card-body" }, ...detailParts),
          )
        : null,
    );
  }

  return { tabMembers };
}
