import { createState, useStore } from "./state.js";
import { Appearance, useAppearance, WebuiTheme } from "./appearance.js";
import { ACTION_ICONS, Icon } from "./icons.js";
import { noAutofill } from "./no-autofill.js";
/* Owner Administration: component updates. Database Usage and Platform analytics
   are Owner sections of the main workspace. React owns rendering; the API remains
   authoritative. */
import React, { useEffect, useState } from "react";
import { createRoot } from "react-dom/client";
import { Badge, Box, Button, Checkbox, NativeSelect, Paper, Table, TextInput } from "../tools/webui/mantine.js";

const h = React.createElement;
// Access, snapshot freshness and mutation activity are independent dimensions.
/** @typedef {"checking" | "allowed" | "denied"} OwnerAccess */
/** @typedef {"fresh" | "stale"} SnapshotFreshness */
/** @typedef {"good" | "warn" | "bad" | "neutral"} NoticeTone */
/** @typedef {"api" | "bot" | "webui"} ComponentName */
/** @typedef {keyof typeof ACTION_ICONS} ActionMeaning */
/** @typedef {Error & { status?: number, code?: string }} ApiError */
/**
 * @typedef {{
 *   release_id: string,
 *   source_sha: string,
 *   published_at?: string,
 *   digest?: string,
 *   channel?: string,
 *   result_schema?: number,
 *   upgrade?: { guild_schema?: number },
 * }} ReleaseInfo
 */
/**
 * @typedef {{
 *   base_image_sha?: string,
 *   source_sha?: string,
 *   executable_sha256?: string,
 *   started_at?: number,
 *   max_schema?: number,
 *   guild_schema?: number | null,
 *   self_update_enabled?: boolean,
 * }} ObservedComponent
 */
/**
 * @typedef {{
 *   component: ComponentName,
 *   channel: string,
 *   cadence: string,
 *   state: string,
 *   observed_at?: number | null,
 *   observed?: ObservedComponent | null,
 *   installed_at?: number | null,
 *   installed?: ReleaseInfo | null,
 *   previous?: ReleaseInfo | null,
 *   desired?: ReleaseInfo | null,
 *   candidate?: ReleaseInfo | null,
 *   checked_at?: number | null,
 *   check_error?: string | null,
 *   last_error?: string | null,
 *   desired_launcher?: ReleaseInfo | null,
 *   installed_launcher?: ReleaseInfo | null,
 *   launcher_sha256?: string | null,
 *   launcher_installed_at?: number | null,
 * }} ComponentRecord
 */
/**
 * @typedef {{
 *   reason: string,
 *   expected: { release_id: string, source_sha: string },
 *   running?: string | null,
 * }} BootMismatch
 */
/**
 * @typedef {{
 *   installable?: boolean,
 *   reason?: string | null,
 *   running?: number | null,
 *   minimum?: number | null,
 *   available?: number | null,
 * }} ComponentCheckInfo
 */
/**
 * @typedef {{
 *   components: ComponentRecord[],
 *   base_image_sha?: string,
 *   boot_mismatches?: Partial<Record<ComponentName, BootMismatch>>,
 *   compatibility?: Partial<Record<ComponentName, ComponentCheckInfo>>,
 *   launchers?: Partial<Record<ComponentName, ComponentCheckInfo>>,
 *   coordinated_upgrade_path?: string,
 *   service_upgrade?: { phase: string, error?: string | null } | null,
 *   webui_purge_pending?: string | null,
 *   apply_enabled?: boolean,
 *   webui_storage_configured?: boolean,
 *   unattended_enabled?: boolean,
 *   alert_channel?: string | null,
 *   queued?: boolean,
 * }} UpdatesSnapshot
 */
/**
 * @typedef {{
 *   id: string,
 *   state: string,
 *   phase?: string,
 *   message?: string,
 *   finished_at?: number | null,
 *   error?: string | null,
 * }} BackupJob
 */
/**
 * @typedef {{
 *   id: string,
 *   kind: string,
 *   filename: string,
 *   encrypted?: boolean,
 *   created_at_unix: number,
 *   archive_bytes: number,
 *   archive_sha256: string,
 * }} BackupArtifact
 */
/**
 * @typedef {{
 *   id: string | number,
 *   created_at: number,
 *   actor_user_id: string | number,
 *   action: string,
 *   outcome: string,
 *   archive_checksum?: string | null,
 *   detail?: string | null,
 * }} BackupAuditEntry
 */
/**
 * @typedef {{
 *   remote_database: boolean,
 *   core_schema_family: string,
 *   core_schema_version: number,
 *   configured_stores: unknown[],
 *   guild_schema_family: string,
 *   guild_schema_version: number,
 *   evidence_backend: string,
 *   size_cap_bytes: number,
 *   maintenance_active?: boolean,
 * }} BackupDeploymentInfo
 */
/**
 * @typedef {{
 *   deployment?: BackupDeploymentInfo,
 *   active_job?: BackupJob | null,
 *   artifacts?: BackupArtifact[],
 *   audit?: BackupAuditEntry[],
 * }} BackupsPayload
 */
/**
 * @typedef {{
 *   store_id: string,
 *   archive_family: string,
 *   archive_version: number,
 *   will_migrate?: boolean,
 *   live_version?: number | null,
 *   archive_rows: number,
 *   live_rows?: number | null,
 * }} BackupStorePreview
 */
/**
 * @typedef {{
 *   preview_id: string,
 *   compatible: boolean,
 *   refusal_reason?: string | null,
 *   confirmation_phrase: string,
 *   archive_sha256: string,
 *   release_version: string,
 *   archive_bytes: number,
 *   core: {
 *     archive_family: string,
 *     archive_version: number,
 *     will_migrate?: boolean,
 *     live_version: number,
 *     archive_rows: number,
 *     live_rows: number,
 *   },
 *   guild_stores?: BackupStorePreview[],
 *   evidence: {
 *     included: boolean,
 *     live_backend: string,
 *     object_count: number,
 *     total_bytes: number,
 *   },
 *   warnings?: string[],
 * }} BackupPreview
 */
/**
 * @typedef {{
 *   section: "updates" | "backups",
 *   snapshot: UpdatesSnapshot | null,
 *   status: { message: string, tone: NoticeTone },
 *   activity: "idle" | "busy",
 *   freshness: SnapshotFreshness,
 *   access: OwnerAccess,
 *   signIn: "optional" | "required",
 *   actionMessage: string,
 *   policyRevision: number,
 *   backups: BackupsPayload | null,
 *   backupStatus: { message: string, tone: NoticeTone },
 *   backupBusy: boolean,
 *   backupPreview: BackupPreview | null,
 *   backupUnlockId: string | null,
 * }} AdminUiState
 */
/** @type {Record<NoticeTone, string>} */
const ALERT_TONE_CLASS = { good: "alert-success", warn: "alert-warning", bad: "alert-error", neutral: "" };
/** @type {Record<NoticeTone, string>} */
const BADGE_TONE_CLASS = { good: "badge-success", warn: "badge-warning", bad: "badge-error", neutral: "" };
/** @type {Record<ComponentName, string>} */
const COMPONENT_DESCRIPTIONS = { api: "Dashboard service", bot: "Discord moderation", webui: "Browser workspace" };

const ui = createState(/** @type {AdminUiState} */ ({
  section: "updates",
  snapshot: null,
  status: { message: "Checking your access and release state…", tone: "neutral" },
  activity: "idle",
  freshness: "stale",
  access: "checking",
  signIn: "optional",
  actionMessage: "",
  policyRevision: 0,
  backups: null,
  backupStatus: { message: "", tone: "neutral" },
  backupBusy: false,
  backupPreview: null,
  backupUnlockId: null,
}));
const rootElement = document.getElementById("content");
if (!rootElement) throw new Error("Missing #content root element");
const root = createRoot(rootElement);

/** @type {{ kind: "idle" } | { kind: "running", promise: Promise<void> }} */
let refreshFlight = { kind: "idle" };

let rateLimitUntil = 0;
/** @type {ReturnType<typeof setTimeout> | undefined} */
let refreshTimer;
/** @type {ReturnType<typeof setTimeout> | undefined} */
let backupPollTimer;

/** @param {unknown} error */
function errorMessage(error) {
  if (error && typeof error === "object" && "message" in error && typeof error.message === "string") {
    return error.message;
  }
  return String(error);
}

/**
 * @param {unknown} error
 * @returns {error is ApiError}
 */
function isApiError(error) {
  return Boolean(error && typeof error === "object" && ("status" in error || "code" in error));
}

/**
 * @param {string} message
 * @param {NoticeTone} [tone]
 */
function notice(message, tone = "neutral") { ui.set({ status: { message, tone } }); }
/**
 * @param {string} message
 * @param {NoticeTone} [tone]
 */
function backupNotice(message, tone = "neutral") { ui.set({ backupStatus: { message, tone } }); }

/** @param {number | null | undefined} bytes */
function formatBytes(bytes) {
  if (bytes == null || !Number.isFinite(bytes)) return "unknown";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
}

/** @param {string | null | undefined} hash */
function shortChecksum(hash) {
  if (!hash) return "—";
  return hash.length > 16 ? `${hash.slice(0, 12)}…` : hash;
}

async function refreshBackups() {
  try {
    const data = /** @type {BackupsPayload} */ (await request("/api/owner/backups", {}));
    ui.set({ backups: data });
    if (data.active_job && data.active_job.state === "running") {
      backupNotice(data.active_job.message || "Backup operation in progress…", "warn");
      scheduleBackupPoll(data.active_job.id);
    }
    return data;
  } catch (error) {
    backupNotice(`Backups could not be loaded: ${errorMessage(error)}`, "bad");
    return null;
  }
}

/** @param {string} jobId */
function scheduleBackupPoll(jobId) {
  clearTimeout(backupPollTimer);
  backupPollTimer = setTimeout(async () => {
    try {
      const res = /** @type {{ job?: BackupJob }} */ (await request(`/api/owner/backups/jobs/${encodeURIComponent(jobId)}`, {}));
      const job = res.job;
      if (!job) return;
      if (job.state === "running") {
        backupNotice(job.message || `Running (${job.phase})…`, "warn");
        scheduleBackupPoll(jobId);
      } else {
        ui.set({ backupBusy: false });
        if (job.state === "succeeded") {
          backupNotice(job.message || "Backup operation completed.", "good");
        } else {
          backupNotice(job.error || job.message || "Backup operation failed.", "bad");
        }
        await refreshBackups();
      }
    } catch (error) {
      ui.set({ backupBusy: false });
      backupNotice(`Backup job status check failed: ${errorMessage(error)}`, "bad");
    }
  }, 500);
}

/** @param {BackupArtifact} artifact */
function downloadBackupArtifact(artifact) {
  // Submit a native POST form so the browser sends Cookie + Origin headers and
  // streams multi-GB Content-Disposition: attachment responses directly to disk
  // without buffering the archive into JS Blob/ArrayBuffer memory.
  const form = document.createElement("form");
  form.method = "POST";
  form.action = apiBase() + `/api/owner/backups/${encodeURIComponent(artifact.id)}/download`;
  form.style.display = "none";
  document.body.appendChild(form);
  form.submit();
  form.remove();
  backupNotice(`Download started for ${artifact.filename}.`, "good");
}

/**
 * @param {File} file
 * @returns {Promise<{ needs_password?: boolean, preview_id: string, preview?: Omit<BackupPreview, "preview_id"> }>}
 */
async function uploadBackupForPreview(file) {
  /** @type {Record<string, string>} */
  const headers = { "Content-Type": "application/octet-stream" };
  if (previewToken) headers["x-jmodguard-preview"] = previewToken;
  const response = await fetch(apiBase() + "/api/owner/backups/restore/preview", {
    method: "POST",
    credentials: "include",
    cache: "no-store",
    headers,
    body: file,
  });
  const value = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(value.error || `Upload failed (${response.status})`);
  return value;
}

/** @param {{ display: AdminUiState }} props */
function BackupsSection({ display }) {
  const [includeEvidence, setIncludeEvidence] = useState(true);
  const [exportPassword, setExportPassword] = useState("");
  const [selectedFile, setSelectedFile] = useState(/** @type {File | null} */ (null));
  const [unlockPassword, setUnlockPassword] = useState("");
  const [confirmation, setConfirmation] = useState("");

  const data = display.backups;
  const busy = display.backupBusy || Boolean(data?.active_job && data.active_job.state === "running");
  const preview = display.backupPreview;
  const unlockId = display.backupUnlockId;

  async function onCreateBackup() {
    if (busy) return;
    ui.set({ backupBusy: true });
    const password = exportPassword;
    setExportPassword("");
    backupNotice("Starting backup export…");
    try {
      /** @type {{ include_evidence: boolean, password?: string }} */
      const payload = { include_evidence: includeEvidence };
      if (password) payload.password = password;
      const res = /** @type {{ job?: BackupJob }} */ (await request("/api/owner/backups/export", payload));
      if (res.job?.id) {
        backupNotice(res.job.message || "Backup export running…", "warn");
        scheduleBackupPoll(res.job.id);
      } else {
        ui.set({ backupBusy: false });
        await refreshBackups();
      }
    } catch (error) {
      ui.set({ backupBusy: false });
      backupNotice(`Backup export failed: ${errorMessage(error)}`, "bad");
    }
  }

  async function onUploadPreview() {
    if (busy || !selectedFile) return;
    ui.set({ backupBusy: true, backupPreview: null, backupUnlockId: null });
    setConfirmation("");
    backupNotice("Uploading and validating backup archive…");
    try {
      const res = await uploadBackupForPreview(selectedFile);
      if (res.needs_password) {
        ui.set({ backupUnlockId: res.preview_id, backupBusy: false });
        backupNotice("This backup archive is encrypted. Enter the archive password to validate and preview it.", "warn");
      } else {
        ui.set({ backupPreview: res.preview ? { preview_id: res.preview_id, ...res.preview } : null, backupBusy: false });
        backupNotice(res.preview?.compatible
          ? "Backup validated. Review the dry-run preview and warnings before confirming restore."
          : `Backup refused: ${res.preview?.refusal_reason || "incompatible archive"}`,
        res.preview?.compatible ? "good" : "bad");
        await refreshBackups();
      }
    } catch (error) {
      ui.set({ backupBusy: false });
      backupNotice(`Preview failed: ${errorMessage(error)}`, "bad");
    }
  }

  async function onUnlockPreview() {
    if (busy || !unlockId || !unlockPassword) return;
    const password = unlockPassword;
    setUnlockPassword("");
    ui.set({ backupBusy: true });
    backupNotice("Decrypting and validating backup archive…");
    try {
      const res = /** @type {{ preview_id: string, preview?: Omit<BackupPreview, "preview_id"> }} */ (
        await request("/api/owner/backups/restore/unlock", { preview_id: unlockId, password })
      );
      ui.set({ backupUnlockId: null, backupPreview: res.preview ? { preview_id: res.preview_id, ...res.preview } : null, backupBusy: false });
      backupNotice(res.preview?.compatible
        ? "Encrypted backup unlocked and validated. Review the dry-run preview before confirming restore."
        : `Backup refused: ${res.preview?.refusal_reason || "incompatible archive"}`,
      res.preview?.compatible ? "good" : "bad");
      await refreshBackups();
    } catch (error) {
      ui.set({ backupBusy: false });
      backupNotice(`Unlock failed: ${errorMessage(error)}`, "bad");
    }
  }

  async function onCancelPreview() {
    const id = preview?.preview_id || unlockId;
    if (!id) return;
    setConfirmation("");
    setUnlockPassword("");
    ui.set({ backupPreview: null, backupUnlockId: null });
    try {
      await request("/api/owner/backups/restore/cancel", { preview_id: id });
      backupNotice("Restore preview cancelled.", "neutral");
      await refreshBackups();
    } catch (error) {
      backupNotice(`Cancel failed: ${errorMessage(error)}`, "bad");
    }
  }

  async function onApplyRestore() {
    if (busy || !preview?.compatible || confirmation.trim() !== preview.confirmation_phrase) return;
    ui.set({ backupBusy: true });
    const phrase = confirmation.trim();
    const id = preview.preview_id;
    setConfirmation("");
    backupNotice("Entering maintenance window and starting restore…", "warn");
    try {
      const res = /** @type {{ job?: BackupJob }} */ (await request("/api/owner/backups/restore/apply", { preview_id: id, confirmation: phrase }));
      ui.set({ backupPreview: null });
      if (res.job?.id) {
        backupNotice(res.job.message || "Restore running in maintenance mode…", "warn");
        scheduleBackupPoll(res.job.id);
      } else {
        ui.set({ backupBusy: false });
        await refreshBackups();
      }
    } catch (error) {
      ui.set({ backupBusy: false });
      backupNotice(`Restore could not start: ${errorMessage(error)}`, "bad");
    }
  }

  const deployment = data?.deployment;
  const artifacts = data?.artifacts || [];
  const audit = data?.audit || [];
  const confirmReady = Boolean(preview?.compatible && confirmation.trim() === preview.confirmation_phrase && !busy);

  return h("div", { id: "backups", className: "administration-backups" },
    display.backupStatus.message && h(Box, {
      component: "p",
      id: "backup-status",
      className: `alert administration-notice ${ALERT_TONE_CLASS[display.backupStatus.tone]}`,
      role: "status",
      "aria-live": "polite",
    }, display.backupStatus.message),

    h(Paper, { component: "section", id: "backup-export-card", withBorder: true, className: "sf-card administration-card" },
      h("div", { className: "sf-card-body" },
        h("div", { className: "administration-card-heading" },
          h("div", null,
            h("h2", { className: "sf-card-title" }, "Create & download backup"),
            h("p", { className: "muted" }, "Exports a complete logical backup of core, every configured guild store, and private evidence (by default). Secrets and database tokens are never packed into the archive.")),
          deployment && badge(deployment.remote_database ? "Remote libSQL" : "Local SQLite", "neutral", "update")),
        deployment && h("div", { className: "administration-info" },
          h("p", { className: "administration-detail" }, h("strong", null, "Core schema: "), h("span", null, `${deployment.core_schema_family} v${deployment.core_schema_version}`)),
          h("p", { className: "administration-detail" }, h("strong", null, "Guild stores: "), h("span", null, `${deployment.configured_stores.length} configured (${deployment.guild_schema_family} v${deployment.guild_schema_version})`)),
          h("p", { className: "administration-detail" }, h("strong", null, "Evidence backend: "), h("span", null, deployment.evidence_backend)),
          h("p", { className: "administration-detail" }, h("strong", null, "Archive size cap: "), h("span", null, formatBytes(deployment.size_cap_bytes)))),
        h(Checkbox, {
          id: "backup-include-evidence",
          label: "Include private evidence objects (recommended — required for a complete restore)",
          checked: includeEvidence,
          disabled: busy,
          onChange: event => setIncludeEvidence(event.target.checked),
        }),
        h("label", { className: "fieldset field" },
          h("span", { className: "fieldset-legend" }, "Optional archive password (off by default)"),
          h(TextInput, noAutofill({
            id: "backup-export-password",
            type: "password",
            size: "sm",
            placeholder: "Leave blank for an unencrypted archive",
            value: exportPassword,
            disabled: busy,
            /** @param {import("react").ChangeEvent<HTMLInputElement>} event */
            onChange: event => setExportPassword(event.target.value),
          }))),
        h("div", { className: "sf-card-actions administration-actions" },
          h(Button, {
            id: "backup-create-btn",
            type: "button",
            size: "xs",
            disabled: busy,
            onClick: onCreateBackup,
          }, busy ? "Working…" : "Create backup")),
        h("div", { id: "backup-artifacts" },
          h("h3", { className: "backup-subheading" }, "Available backups & pre-restore snapshots"),
          artifacts.length === 0
            ? h("p", { className: "muted" }, "No backups have been created during this API session yet.")
            : h(Table, { className: "backup-table" },
                h("thead", null, h("tr", null,
                  h("th", null, "Type"),
                  h("th", null, "Created"),
                  h("th", null, "Size"),
                  h("th", null, "SHA-256"),
                  h("th", null, "Action"))),
                h("tbody", null, artifacts.map(art => h("tr", { key: art.id },
                  h("td", null, art.kind === "pre_restore" ? "Pre-restore snapshot" : "Manual export", art.encrypted ? " (encrypted)" : ""),
                  h("td", null, age(art.created_at_unix)),
                  h("td", null, formatBytes(art.archive_bytes)),
                  h("td", null, h("code", null, shortChecksum(art.archive_sha256))),
                  h("td", null, h(Button, {
                    type: "button",
                    size: "sm", variant: "default",
                    "data-download-id": art.id,
                    onClick: () => {
                      try { downloadBackupArtifact(art); } catch (err) { backupNotice(`Download failed: ${errorMessage(err)}`, "bad"); }
                    },
                  }, "Download"))))))))),

    h(Paper, { component: "section", id: "backup-restore-card", withBorder: true, className: "sf-card administration-card" },
      h("div", { className: "sf-card-body" },
        h("div", { className: "administration-card-heading" },
          h("div", null,
            h("h2", { className: "sf-card-title" }, "Restore from backup"),
            h("p", { className: "muted" }, "Validates integrity and schema compatibility, shows a dry-run preview, requires typed confirmation, creates an automatic downloadable pre-restore backup, and pauses writes during apply.")),
          badge("Replaces every hosted server", "warn", "attention")),
        h("p", { className: "alert alert-warning administration-notice" },
          "Instance-wide restore replaces EVERY hosted Discord server on this deployment, not just one. Credentials and tokens stay in your deployment configuration."),
        h("label", { className: "fieldset field" },
          h("span", { className: "fieldset-legend" }, "Backup archive (.jmgbak)"),
          h("input", {
            id: "backup-restore-file",
            type: "file",
            accept: ".jmgbak,application/octet-stream",
            disabled: busy,
            /** @param {import("react").ChangeEvent<HTMLInputElement>} event */
            onChange: event => setSelectedFile(event.target.files?.[0] || null),
          })),
        h("div", { className: "sf-card-actions administration-actions" },
          h(Button, {
            id: "backup-preview-btn",
            type: "button",
            size: "xs",
            variant: "default",
            disabled: busy || !selectedFile,
            onClick: onUploadPreview,
          }, "Upload & preview restore")),

        unlockId && h("div", { id: "backup-unlock-panel", className: "backup-subpanel" },
          h("h3", { className: "backup-subheading" }, "Unlock encrypted backup"),
          h("label", { className: "fieldset field" },
            h("span", { className: "fieldset-legend" }, "Archive password"),
            h(TextInput, noAutofill({
              id: "backup-unlock-password",
              type: "password",
              size: "sm",
              value: unlockPassword,
              disabled: busy,
              /** @param {import("react").ChangeEvent<HTMLInputElement>} event */
              onChange: event => setUnlockPassword(event.target.value),
            }))),
          h("div", { className: "sf-card-actions administration-actions" },
            h(Button, { id: "backup-unlock-btn", type: "button", size: "xs", disabled: busy || !unlockPassword, onClick: onUnlockPreview }, "Unlock & preview"),
            h(Button, { id: "backup-cancel-unlock-btn", type: "button", size: "sm", variant: "default", disabled: busy, onClick: onCancelPreview }, "Cancel"))),

        preview && h("div", { id: "backup-preview-panel", className: "backup-subpanel" },
          h("div", { className: "administration-card-heading" },
            h("h3", { className: "backup-subheading" }, "Dry-run restore preview"),
            badge(preview.compatible ? "Compatible" : "Incompatible — refused", preview.compatible ? "good" : "bad", preview.compatible ? "approve" : "attention")),
          !preview.compatible && h("p", { id: "backup-refusal-reason", className: "alert alert-error administration-notice" }, preview.refusal_reason),
          h("div", { className: "administration-info" },
            h("p", { className: "administration-detail" }, h("strong", null, "Archive SHA-256: "), h("span", null, preview.archive_sha256)),
            h("p", { className: "administration-detail" }, h("strong", null, "Archive release / size: "), h("span", null, `v${preview.release_version} · ${formatBytes(preview.archive_bytes)}`))),
          h(Table, { className: "backup-table" },
            h("thead", null, h("tr", null,
              h("th", null, "Dataset"),
              h("th", null, "Archive schema"),
              h("th", null, "Live schema"),
              h("th", null, "Archive rows / objects"),
              h("th", null, "Live rows"))),
            h("tbody", null,
              h("tr", null,
                h("td", null, "Core database"),
                h("td", null, `${preview.core.archive_family} v${preview.core.archive_version}${preview.core.will_migrate ? " (will migrate)" : ""}`),
                h("td", null, `v${preview.core.live_version}`),
                h("td", null, String(preview.core.archive_rows)),
                h("td", null, String(preview.core.live_rows))),
              ...(preview.guild_stores || []).map(store => h("tr", { key: store.store_id },
                h("td", null, `Guild store ${store.store_id.slice(0, 8)}…`),
                h("td", null, `${store.archive_family} v${store.archive_version}${store.will_migrate ? " (will migrate)" : ""}`),
                h("td", null, store.live_version != null ? `v${store.live_version}` : "unmatched"),
                h("td", null, String(store.archive_rows)),
                h("td", null, store.live_rows != null ? String(store.live_rows) : "—"))),
              h("tr", null,
                h("td", null, "Private evidence"),
                h("td", null, preview.evidence.included ? "Included" : "Not included"),
                h("td", null, preview.evidence.live_backend),
                h("td", null, `${preview.evidence.object_count} (${formatBytes(preview.evidence.total_bytes)})`),
                h("td", null, "—")))),
          h("ul", { className: "backup-warnings" }, (preview.warnings || []).map((w, idx) => h("li", { key: idx }, w))),
          preview.compatible && h("div", { className: "backup-confirm-box" },
            h("p", null, "To confirm this destructive instance-wide restore, type ", h("code", { id: "backup-confirm-phrase" }, preview.confirmation_phrase), " below:"),
            h(TextInput, noAutofill({
              id: "backup-confirm-input",
              "aria-label": "Restore confirmation phrase",
              size: "sm",
              placeholder: preview.confirmation_phrase,
              value: confirmation,
              disabled: busy,
              /** @param {import("react").ChangeEvent<HTMLInputElement>} event */
              onChange: event => setConfirmation(event.target.value),
            }))),
          h("div", { className: "sf-card-actions administration-actions" },
            preview.compatible && h(Button, {
              id: "backup-apply-btn",
              type: "button",
              size: "xs",
              color: "red",
              disabled: !confirmReady,
              onClick: onApplyRestore,
            }, "Apply restore"),
            h(Button, {
              id: "backup-cancel-preview-btn",
              type: "button",
              size: "sm", variant: "default",
              disabled: busy,
              onClick: onCancelPreview,
            }, "Cancel preview"))))),

    h(Paper, { component: "section", id: "backup-audit-card", withBorder: true, className: "sf-card administration-card" },
      h("div", { className: "sf-card-body" },
        h("h2", { className: "sf-card-title" }, "Backup & restore audit log"),
        audit.length === 0
          ? h("p", { className: "muted" }, "No backup or restore activity has been recorded yet.")
          : h(Table, { id: "backup-audit-table", className: "backup-table" },
              h("thead", null, h("tr", null,
                h("th", null, "When"),
                h("th", null, "Actor"),
                h("th", null, "Action"),
                h("th", null, "Outcome"),
                h("th", null, "Checksum"),
                h("th", null, "Detail"))),
              h("tbody", { id: "backup-audit-rows" }, audit.map(entry => h("tr", { key: entry.id },
                h("td", null, age(entry.created_at)),
                h("td", null, String(entry.actor_user_id)),
                h("td", null, entry.action),
                h("td", null, entry.outcome),
                h("td", null, h("code", null, shortChecksum(entry.archive_checksum))),
                h("td", null, entry.detail || "—"))))))));
}
function restorePolicySelections() { ui.set({ policyRevision: ui.getSnapshot().policyRevision + 1 }); }
/** @param {ComponentRecord} record */
function applicationPending(record) {
  // A launcher failure changes the shared state but leaves a service request active.
  // Failed WebUI publications intentionally retain desired for recovery, not retry.
  return record.state === "queued" || Boolean(record.component !== "webui" &&
    record.desired && record.desired.digest !== record.installed?.digest);
}

/** @param {ComponentRecord} record */
function pending(record) {
  return applicationPending(record) || Boolean(record.desired_launcher &&
    record.desired_launcher.digest !== record.installed_launcher?.digest);
}

/** @param {number} normal */
function nextRefreshDelay(normal) {
  return Math.max(normal, Math.max(0, rateLimitUntil - Date.now()));
}

function scheduleRefresh() {
  clearTimeout(refreshTimer);
  if ((ui.getSnapshot().access === "denied") || document.visibilityState === "hidden") return;
  refreshTimer = setTimeout(() => refresh(), nextRefreshDelay(ui.getSnapshot().snapshot?.components.some(pending) ? 2000 : 30000));
}

/** @param {Response} response */
function retryWaitMs(response) {
  const header = response.headers && typeof response.headers.get === "function"
    ? response.headers.get("retry-after") : null;
  const seconds = Number(header);
  if (!Number.isFinite(seconds) || seconds < 1) return 1000;
  return Math.min(seconds, 900) * 1000;
}

function apiBase() {
  return (window.JMODGUARD_API_BASE || "").replace(/\/$/, "");
}

function readPreviewToken() {
  const fragmentToken = new window.URLSearchParams(window.location.hash.slice(1)).get("preview");
  if (fragmentToken) return fragmentToken;
  try {
    return window.sessionStorage.getItem("jmodguard_preview");
  } catch (_) {
    return null;
  }
}

const previewToken = readPreviewToken();
const workspaceHref = previewToken ? `/#preview=${encodeURIComponent(previewToken)}` : "/";

/**
 * @param {string} path
 * @param {unknown} [body]
 * @returns {Promise<Record<string, unknown>>}
 */
async function request(path, body) {
  /** @type {Record<string, string>} */
  const headers = body === undefined ? {} : { "Content-Type": "application/json" };
  if (previewToken) headers["x-jmodguard-preview"] = previewToken;
  const response = await fetch(apiBase() + path, {
    method: body === undefined ? "GET" : "POST",
    credentials: "include", cache: "no-store",
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const value = await response.json().catch(() => ({}));
  if (response.status === 429) {
    rateLimitUntil = Date.now() + retryWaitMs(response);
    throw new Error(value.error || "Discord is temporarily rate limiting requests.");
  }
  if (response.status === 401 || (path === "/api/me" && response.status === 400) ||
      (response.status === 400 && ["not authenticated", "session expired"].includes(value.error))) {
    ui.set({ access: "denied", freshness: "stale" });
    clearTimeout(refreshTimer);
    ui.set({ signIn: "required" });

    throw new Error("Sign in again to manage updates.");
  }
  if (response.status === 403) {
    ui.set({ access: "denied", freshness: "stale", signIn: "optional", snapshot: null });
    clearTimeout(refreshTimer);
  }
  if (!response.ok) {
    /** @type {ApiError} */
    const err = new Error(value.error || `Request failed (${response.status})`);
    err.status = response.status;
    err.code = value.code;
    throw err;
  }
  rateLimitUntil = 0;
  return value;
}

/** @param {number | null | undefined} timestamp */
function age(timestamp) {
  if (!timestamp) return "unknown";
  const seconds = Math.max(0, Math.floor(Date.now() / 1000) - timestamp);
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)} minutes ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} hours ago`;
  return `${Math.floor(seconds / 86400)} days ago`;
}

/** @param {number | null | undefined} timestamp */
function uptime(timestamp) {
  if (!timestamp) return "unknown";
  const elapsed = Math.max(0, Math.floor(Date.now() / 1000) - timestamp);
  const days = Math.floor(elapsed / 86400);
  const hours = Math.floor(elapsed % 86400 / 3600);
  const minutes = Math.floor(elapsed % 3600 / 60);
  const seconds = elapsed % 60;
  return [days ? `${days}d` : "", days || hours ? `${hours}h` : "",
    days || hours || minutes ? `${minutes}m` : "", `${seconds}s`].filter(Boolean).join(" ");
}

/**
 * @param {import("react").ReactNode[]} items
 * @param {string} label
 * @param {unknown} value
 */
function line(items, label, value) {
  items.push(h("p", { key: label, className: "administration-detail" },
    h("strong", null, label + ": "), h("span", null, String(value))));
}

/**
 * @param {{ component: string }} record
 * @param {string} label
 * @param {() => Promise<Record<string, unknown>>} callback
 */
async function mutate(record, label, callback) {
  if ((ui.getSnapshot().activity === "busy") || (ui.getSnapshot().freshness === "stale") || ui.getSnapshot().access !== "allowed") return;
  ui.set({ activity: "busy" });
  clearTimeout(refreshTimer);
  // Finish any older read before submitting; it must never overwrite the result.
  if (refreshFlight.kind === "running") await refreshFlight.promise;
  if (ui.getSnapshot().access !== "allowed" || (ui.getSnapshot().freshness === "stale")) { ui.set({ activity: "idle" }); restorePolicySelections(); scheduleRefresh(); return; }
  ui.set({ actionMessage: `${record.component.toUpperCase()}: ${label}…` });
  notice(ui.getSnapshot().actionMessage);

  try {
    const result = /** @type {Partial<UpdatesSnapshot>} */ (await callback());
    if (result.components) {
      ui.set({ snapshot: /** @type {UpdatesSnapshot} */ (result), freshness: "fresh" });
    } else {
      await refresh();
    }
    // The queued acknowledgement is not progress. Say we are waiting only when
    // the snapshot just read still has that component's work pending.
    const current = ui.getSnapshot().snapshot?.components?.find((item) => item.component === record.component);
    const name = record.component.toUpperCase();
    ui.set({ actionMessage: result.queued
      ? current && pending(current)
        ? `${name}: update request accepted. Waiting for the component to report its result.`
        : `${name}: update request accepted.`
      : `${name}: ${label} completed.` });
    if (ui.getSnapshot().freshness !== "stale") notice(ui.getSnapshot().actionMessage, "good");
  } catch (error) {
    const message = `${record.component.toUpperCase()}: ${errorMessage(error)}`;
    // A failed check may have persisted an error; show that state too.
    if ((ui.getSnapshot().access === "allowed")) await refresh();
    ui.set({ actionMessage: message });
    notice(message, "bad");
  } finally {
    ui.set({ activity: "idle" });
    restorePolicySelections();

    scheduleRefresh();
  }
}

/**
 * @param {string} label
 * @param {ComponentName} component
 * @param {(item: ComponentRecord) => Promise<Record<string, unknown>>} callback
 * @param {{ hidden?: boolean, disabled?: boolean }} [props]
 */
function action(label, component, callback, props = {}) {
  return h(Button, { type: "button", size: "sm", variant: "default", ...props,
    onClick: () => {
      const record = ui.getSnapshot().snapshot?.components.find(item => item.component === component);
      if (!record) return;
      return mutate(record, label, () => {
        const current = ui.getSnapshot().snapshot?.components.find(item => item.component === component);
        if (!current) return Promise.reject(new Error(`Component ${component} is unavailable.`));
        return callback(current);
      });
    } }, label);
}

// Status badges and page controls draw the shared SVG icon set (frontend/icons.js), never glyphs.
/**
 * @param {string} text
 * @param {NoticeTone} tone
 * @param {ActionMeaning} meaning
 */
function badge(text, tone, meaning) {
  const { icon, intent } = ACTION_ICONS[meaning];
  const toneClass = BADGE_TONE_CLASS[tone];
  return h(Badge, { component: "span", className: `badge administration-badge${toneClass ? ` ${toneClass}` : ""}` },
    h(Icon, { name: icon, intent }), h("span", null, text));
}

/** @param {ReleaseInfo | null | undefined} release */
function releaseText(release) {
  return release ? `${release.release_id} · ${release.source_sha} · ${release.published_at}` : "No checked candidate";
}

/** @param {{ record: ComponentRecord, revision: number }} props */
function ComponentCard({ record, revision }) {
  const [channel, setChannel] = useState(record.channel);
  const [cadence, setCadence] = useState(record.cadence);
  useEffect(() => { setChannel(record.channel); setCadence(record.cadence); }, [record.channel, record.cadence, revision]);
  const snapshot = ui.getSnapshot().snapshot;
  if (!snapshot) return null;
  /** @type {import("react").ReactNode[]} */
  const content = [];
  /** @type {import("react").ReactNode[]} */
  const details = [];
  /** @type {import("react").ReactNode[]} */
  const heading = [];
  const mismatch = snapshot.boot_mismatches?.[record.component];
  if (mismatch) {
    heading.push(badge("Boot mismatch", "warn", "attention"));
    line(content, "Startup problem", mismatch.reason);
    line(content, "Expected release", `${mismatch.expected.release_id} · ${mismatch.expected.source_sha}`);
    line(content, "Startup executable", mismatch.running || "Application stopped");
  }
  const fresh = record.observed_at && Date.now() / 1000 - record.observed_at < 7200 && record.state !== "drift";
  const observed = fresh ? record.observed : null;
  line(details, "Base image build SHA", observed?.base_image_sha || (record.component === "api" ? snapshot.base_image_sha : "unknown"));
  line(details, record.component === "webui" ? "Storage-observed SHA" : "Running executable SHA", observed?.source_sha || "unknown");
  line(details, "Verified running file SHA-256", observed?.executable_sha256 || "unknown");
  line(content, "Uptime", uptime(observed?.started_at));
  line(details, "Managed release installed", age(record.installed_at));
  const checked = record.checked_at && Date.now() / 1000 - record.checked_at < 7200 && !record.check_error;
  const candidateCurrent = checked && record.candidate?.channel === record.channel;
  const webuiRepacked = record.component === "webui" && [record.installed, record.previous, record.desired].some((release) => release?.source_sha === record.candidate?.source_sha && release?.digest !== record.candidate?.digest);
  const releaseLabel = record.candidate?.release_id || "No checked candidate";
  line(content, "Available release", candidateCurrent ? (/^[a-f0-9]{40}$/.test(releaseLabel) ? releaseLabel.slice(0, 12) : releaseLabel) : "Check now to confirm this channel");
  line(details, "Available release", candidateCurrent ? releaseText(record.candidate) : "No current candidate");
  if (webuiRepacked) line(content, "Release warning", "This WebUI source SHA has a different image digest; file bytes may differ, so publish a new source commit");
  const compatibility = snapshot.compatibility?.[record.component];
  const launcher = snapshot.launchers?.[record.component];
  if (record.component !== "webui") {
    line(content, "Launcher requirement", candidateCurrent ? launcher?.reason || "Check with a launcher-aware API to determine this release's requirement." : "Check now to determine the release requirement.");
    if (launcher?.running != null) line(details, "Launcher capability", `${launcher.running} running; ${launcher.minimum} required; ${launcher.available} included in release`);
  }
  if (record.component !== "webui" && snapshot.coordinated_upgrade_path === "/api/service-upgrade/recovery") {
    const target = record.candidate;
    const changesSchema = target && observed && (target.result_schema !== observed.max_schema ||
    target.upgrade?.guild_schema !== observed.guild_schema);
    if (changesSchema) line(content, "Required action", "This release changes the database. Update bot and API together; both services will briefly stop.");
    if (snapshot.service_upgrade) line(content, "Paired upgrade", snapshot.service_upgrade.error || snapshot.service_upgrade.phase);
    content.push(h("a", { key: "paired-upgrade", href: `${apiBase()}/api/service-upgrade/recovery` }, "Update bot and API together / recovery"));
  }

  if (candidateCurrent) line(content, "Compatibility", compatibility?.installable ? "Ready for this deployment" : compatibility?.reason || "Unable to verify");
  line(content, "Last check", record.checked_at ? age(record.checked_at) : "never");
  const bakedSourceCurrent = record.component !== "webui" && !record.installed && observed &&
    observed.source_sha === observed.base_image_sha && observed.source_sha === record.candidate?.source_sha;
  let availability = "unknown";
  if (candidateCurrent && observed && !webuiRepacked) {
    if (record.installed?.digest === record.candidate?.digest && observed.source_sha === record.candidate?.source_sha) {
    availability = "up to date";
    } else if (bakedSourceCurrent) {
    // A direct image deploy records no managed install, so only the source SHA is confirmed.
    availability = "up to date";
    line(details, "Image digest", "unverified; no managed install is recorded, so only the running source SHA matches the available release");
    } else if (record.candidate && observed.source_sha !== record.candidate.source_sha) {
    availability = "update available";
    }
  }
  const inProgress = pending(record);
  const purgePending = record.component === "webui" && snapshot.webui_purge_pending;
  const problem = record.check_error || record.last_error || purgePending || record.state === "failed" || record.state === "drift";
  heading.push(badge((ui.getSnapshot().freshness === "stale") ? "Status unavailable" : inProgress ? "Update pending" : problem ? "Needs attention" : availability === "up to date" ? "Up to date" : availability === "update available" ? "Update available" : "Check status",
    (ui.getSnapshot().freshness === "stale") || problem ? "bad" : inProgress || availability === "update available" ? "warn" : availability === "up to date" ? "good" : "neutral",
    (ui.getSnapshot().freshness === "stale") || problem ? "attention" : inProgress ? "retry" : availability === "up to date" ? "approve" : "update"));
  line(content, "Availability", availability);
  if (record.desired_launcher && record.desired_launcher.digest !== record.installed_launcher?.digest) {
    line(content, "Launcher", "Update pending — waiting for the launcher to report its result");
  }
  line(content, "Update state", record.check_error ? `Check failed: ${record.check_error}` : record.last_error ? record.state === "drift" ? `Storage drift: ${record.last_error}` : `Install failed: ${record.last_error}` : record.state);
  if (purgePending) line(content, "CDN purge", `Pending: ${purgePending}. Check now retries the purge.`);
  line(details, "Launcher release", record.installed_launcher ? releaseText(record.installed_launcher) : "baked into base image");
  line(details, "Launcher SHA-256", record.launcher_sha256 || "unknown");
  const pairActive = Boolean(snapshot.service_upgrade && !["complete", "aborted"].includes(snapshot.service_upgrade.phase));
  const canApply = !pairActive && snapshot.apply_enabled && candidateCurrent && !webuiRepacked && compatibility?.installable && (record.component === "webui" ? snapshot.webui_storage_configured : Boolean(observed?.self_update_enabled));
  const candidatePending = applicationPending(record) && record.desired?.digest === record.candidate?.digest;
  // WebUI keeps a same-digest publication available to repair Storage unless its card shows Up to date.
  // A service with a problem or a pending request for another digest stays updatable so the owner can retry or supersede it.
  const supersedable = applicationPending(record) && record.desired?.digest !== record.candidate?.digest;
  const applicationCurrent = record.component === "webui" ? availability === "up to date" && !problem
    : record.installed?.digest === record.candidate?.digest || (availability === "up to date" && !problem && !supersedable);
  const help = !snapshot.apply_enabled ? "On-demand installation is disabled for this deployment."
    : record.component === "webui" ? !snapshot.webui_storage_configured ? "Configure WebUI Storage to enable installation." : ""
    : !observed?.self_update_enabled ? "Self-update is not enabled or the running component could not be verified." : "";
  return h(Paper, { component: "section", withBorder: true, className: "sf-card administration-card" },
    h("div", { className: "sf-card-body" },
      h("div", { className: "administration-card-heading" },
        h("div", null, h("h2", { className: "sf-card-title" }, record.component.toUpperCase()),
          h("p", { className: "muted" }, COMPONENT_DESCRIPTIONS[record.component])), ...heading),
      h("div", { className: "administration-info" }, content),
      h("details", { className: "administration-technical" }, h("summary", null, "Version & technical details"), h("div", null, details)),
      h("p", { className: "muted administration-help", hidden: !help }, help),
      h("div", { className: "sf-card-actions administration-actions" },
        action("Check now", record.component, item => request("/api/updates/check", { component: item.component }), { disabled: (ui.getSnapshot().activity === "busy") || (ui.getSnapshot().freshness === "stale") }),
        action(record.component === "webui" ? "Update WebUI" : "Update", record.component,
          item => {
            if (!item.candidate?.digest) return Promise.reject(new Error("No candidate release available."));
            return request("/api/updates/install", { component: item.component, digest: item.candidate.digest });
          },
          { hidden: !record.candidate, disabled: (ui.getSnapshot().activity === "busy") || (ui.getSnapshot().freshness === "stale") || !canApply || applicationCurrent || candidatePending }),
        record.component !== "webui" && h("details", { className: "administration-technical" },
          h("summary", null, "Advanced launcher controls"),
          h("p", null, "Update already includes any required launcher update. Use this only for an optional one. It restarts the service."),
          action("Update launcher", record.component,
            item => {
              if (!item.candidate?.digest) return Promise.reject(new Error("No candidate release available."));
              return request("/api/updates/install", { component: item.component, digest: item.candidate.digest, launcher: true });
            },
            { hidden: !record.candidate, disabled: (ui.getSnapshot().activity === "busy") || (ui.getSnapshot().freshness === "stale") || pairActive || !snapshot.apply_enabled || !candidateCurrent || !launcher?.installable || record.desired_launcher?.digest === record.candidate?.digest || record.installed_launcher?.digest === record.candidate?.digest }))),
      h("fieldset", { className: "fieldset administration-policy", disabled: (ui.getSnapshot().activity === "busy") || (ui.getSnapshot().freshness === "stale") },
        h("legend", { className: "fieldset-legend" }, "Release policy"),
        h("label", { className: "fieldset field" }, h("span", { className: "fieldset-legend" }, "Release channel"),
          h(NativeSelect, { size: "sm", "aria-label": `${record.component} release channel`, value: channel,
            onChange: event => {
              const value = event.target.value; setChannel(value);
              return mutate(record, "Save release channel", () => {
                const item = ui.getSnapshot().snapshot?.components.find(entry => entry.component === record.component);
                if (!item) return Promise.reject(new Error(`Component ${record.component} is unavailable.`));
                return request("/api/updates/policy", { component: item.component, channel: value, cadence: value === "latest" ? "off" : item.cadence });
              });
            } }, ...["latest", "stable", "nightly"].map(value => h("option", { key: value, value }, value === "latest" ? "Latest published build" : value === "stable" ? "Stable releases" : "Nightly releases")))),
        h("label", { className: "fieldset field" }, h("span", { className: "fieldset-legend" }, "Automatic installation"),
          h(NativeSelect, { size: "sm", "aria-label": `${record.component} automatic installation cadence`, value: cadence,
            onChange: event => {
              const value = event.target.value; setCadence(value);
              return mutate(record, "Save automatic installation", () => {
                const item = ui.getSnapshot().snapshot?.components.find(entry => entry.component === record.component);
                if (!item) return Promise.reject(new Error(`Component ${record.component} is unavailable.`));
                return request("/api/updates/policy", { component: item.component, channel: item.channel, cadence: value });
              });
            } }, ...["off", "daily", "weekly", "monthly"].map(value => h("option", { key: value, value,
              disabled: value !== "off" && (!snapshot.unattended_enabled || record.channel === "latest") }, value === "off" ? "Automatic install off" : value)))))));
}

/** @param {{ revision: number }} props */
function AlertChannelCard({ revision }) {
  const saved = ui.getSnapshot().snapshot?.alert_channel || "";
  const [value, setValue] = useState(saved);
  useEffect(() => { setValue(saved); }, [saved, revision]);
  const blocked = (ui.getSnapshot().activity === "busy") || (ui.getSnapshot().freshness === "stale");
  return h(Paper, { component: "section", withBorder: true, id: "alert-channel", className: "sf-card administration-card" },
    h("div", { className: "sf-card-body" },
      h("h2", { className: "sf-card-title" }, "Boot repair alerts"),
      h("p", { className: "muted" }, "The bot posts here once when boot repair can't restore the recorded bot or API release."),
      !saved && h("p", { id: "alert-channel-unset", className: "muted" }, "No alert channel is set. Mismatches are logged and shown on the component cards."),
      h("label", { className: "fieldset field" }, h("span", { className: "fieldset-legend" }, "Alert channel ID"),
        h(TextInput, noAutofill({ id: "alert-channel-id", size: "sm", inputMode: "numeric", value, disabled: blocked,
          /** @param {import("react").ChangeEvent<HTMLInputElement>} event */
          onChange: event => setValue(event.target.value) }))),
      h("div", { className: "sf-card-actions" },
        h(Button, { id: "save-alert-channel", type: "button", size: "sm", variant: "default", disabled: blocked || value.trim() === saved,
          onClick: () => mutate({ component: "alerts" }, "Save alert channel",
            () => request("/api/updates/alert-channel", { channel_id: value.trim() })) }, "Save alert channel"))));
}

function refresh() {
  if (document.visibilityState === "hidden") return;
  if (refreshFlight.kind === "running") return refreshFlight.promise;
  clearTimeout(refreshTimer);

  refreshFlight = { kind: "running", promise: (async () => {
    try {
      ui.set({ snapshot: /** @type {UpdatesSnapshot} */ (await request("/api/updates", {})) });
      if (document.visibilityState === "hidden") return;
      ui.set({ access: "allowed" });
      if (ui.getSnapshot().activity !== "busy") ui.set({ actionMessage: "" });
      ui.set({ freshness: "fresh", signIn: "optional" });
      notice(ui.getSnapshot().actionMessage || "Status refreshed. Release availability reflects the last successful release check.");
    } catch (error) {
      if (isApiError(error) && error.status === 503 && error.code === "restore_maintenance") {
        // Reloading Administration during restore maintenance: let the
        // maintenance-safe owner backup endpoint establish access directly.
        try {
          const data = /** @type {BackupsPayload} */ (await request("/api/owner/backups", {}));
          if (document.visibilityState === "hidden") return;
          ui.set({
            access: "allowed",
            section: "backups",
            signIn: "optional",
            freshness: "stale",
            backups: data,
          });
          notice("Database restore maintenance is active. Showing Database backups status.", "warn");
          if (data.active_job && data.active_job.state === "running") {
            backupNotice(data.active_job.message || "Database restore in progress…", "warn");
            scheduleBackupPoll(data.active_job.id);
          } else if (data.deployment?.maintenance_active) {
            backupNotice("Maintenance mode remains active; check the restore job status or download the pre-restore backup.", "bad");
          }
          return;
        } catch (backupError) {
          ui.set({ freshness: "stale" });
          notice(`Status could not be refreshed: ${errorMessage(backupError)}`, "bad");
          return;
        }
      }
      ui.set({ freshness: "stale" });
      notice(`Status could not be refreshed: ${errorMessage(error)}`, "bad");
    } finally {
      refreshFlight = { kind: "idle" };

      if (ui.getSnapshot().activity !== "busy") scheduleRefresh();
    }
  })() };
  return refreshFlight.promise;
}

function Administration() {
  const appearance = useAppearance();
  return h(WebuiTheme, { scheme: appearance.scheme }, h(AdministrationView, { appearance }));
}

/** @param {{ appearance: ReturnType<typeof useAppearance> }} props */
function AdministrationView({ appearance }) {
  const display = useStore(ui);
  useEffect(() => {
    const visible = () => {
      if (document.visibilityState !== "hidden" && ui.getSnapshot().access !== "denied") refresh();
    };
    document.addEventListener("visibilitychange", visible);
    return () => { document.removeEventListener("visibilitychange", visible); clearTimeout(refreshTimer); clearTimeout(backupPollTimer); };
  }, []);
  if (display.access === "denied" && display.signIn !== "required") return h(Paper, { component: "section", withBorder: true, className: "sf-card" },
    h("div", { className: "sf-card-body" },
      h("h1", { className: "sf-card-title" }, "Owner access required"),
      h("p", null, "Administration is available only to the configured bot owner."),
      h("a", { href: workspaceHref }, "Back to workspace"),
    ),
  );
  const loaded = window.JMODGUARD_WEBUI_SHA || "unknown (local or legacy asset)";
  const installedWeb = display.snapshot?.components.find(item => item.component === "webui")?.observed?.source_sha || "unknown or changed outside this updater";
  const differentWeb = /^[a-f0-9]{40}$/.test(loaded) && /^[a-f0-9]{40}$/.test(installedWeb) && loaded !== installedWeb;
  /** @type {import("react").ReactNode[]} */
  const details = [];
  line(details, "Loaded WebUI SHA", loaded); line(details, "Storage-observed SHA", installedWeb);
  const base = apiBase();
  const login = base ? `${base}/login?return_to=${encodeURIComponent(window.location.origin)}` : "/login?return_to=%2Fadministration%2Findex.html";
  const onBackups = display.section === "backups";
  return h(React.Fragment, null,
    h("header", { className: "administration-header" },
      h("div", null, h("span", { className: "eyebrow" }, "OWNER ADMINISTRATION"), h("h1", { id: "admin-title" }, onBackups ? "Database backups" : "Updates")),
      h("div", { className: "administration-tools" },
        display.access === "allowed" && h("nav", { className: "administration-tabs", "aria-label": "Administration sections" },
          h(Button, {
            id: "admin-tab-updates",
            type: "button",
            size: "sm",
            variant: onBackups ? "default" : "filled",
            "aria-pressed": !onBackups,
            onClick: () => ui.set({ section: "updates" }),
          }, "Updates"),
          h(Button, {
            id: "admin-tab-backups",
            type: "button",
            size: "sm",
            variant: onBackups ? "filled" : "default",
            "aria-pressed": onBackups,
            onClick: () => { ui.set({ section: "backups" }); refreshBackups(); },
          }, "Database backups")),
        h(Button, { id: "refresh-status", type: "button", size: "sm", variant: "default", disabled: (display.activity === "busy"),
          leftSection: h(Icon, { name: ACTION_ICONS.retry.icon, intent: ACTION_ICONS.retry.intent }),
          onClick: () => {
            if (onBackups) return refreshBackups();
            if (ui.getSnapshot().activity !== "busy") { ui.set({ actionMessage: "" }); return refresh(); }
          } }, "Refresh status"),
        h(Appearance, appearance),
        h(Button, { component: "a", size: "sm", variant: "default", leftSection: h(Icon, { name: ACTION_ICONS.back.icon, intent: ACTION_ICONS.back.intent }), href: workspaceHref }, "Back to workspace"))),
    h(Box, { component: "p", id: "update-status", className: `alert administration-notice ${ALERT_TONE_CLASS[display.status.tone]}`.trim(), role: "status", "aria-live": "polite" }, display.status.message),
    h("div", { id: "sign-in", className: (display.signIn === "required") ? "" : "hidden" }, h(Button, { component: "a", id: "sign-in-link", variant: "filled", href: login }, "Sign in with Discord")),
    h("div", { id: "updates", className: display.access === "allowed" && !onBackups ? "sf-stack" : "hidden" },
      h("header", { className: "page-header administration-overview" }, h("h2", null, "Component updates"), h("span", { className: "page-header-detail muted" }, "Check releases and manage the API, bot, and WebUI independently. Release discovery runs hourly.")),
      h("p", { id: "automatic-state", className: "muted" }, display.snapshot?.unattended_enabled ? "Automatic installation policies are available." : "Automatic installation is disabled for this deployment. Hourly checks and Check now still work."),
      h("div", { id: "browser-version", className: "administration-browser" }, display.snapshot && h(React.Fragment, null,
        h("details", null, h("summary", null, "Browser version"), h("div", null, details)),
        differentWeb && badge("A different WebUI version is installed. Reload this page to load it.", "warn", "retry"),
        differentWeb && h(Button, { size: "sm", variant: "default", type: "button", disabled: (display.activity === "busy"), onClick: () => window.location.reload() }, "Reload page"))),
      h("div", { id: "update-cards", className: "administration-grid" }, display.snapshot?.components.map(record => h(ComponentCard, { key: record.component, record, revision: ui.getSnapshot().policyRevision }))),
      display.snapshot && h(AlertChannelCard, { revision: ui.getSnapshot().policyRevision })),
    display.access === "allowed" && onBackups && h(BackupsSection, { display }));
}

root.render(h(Administration));
refresh();
