// Pure Administration (updates + backups) domain helpers shared by
// frontend/administration.js and contract/unit tests.

/**
 * @typedef {import("./api-types.d.ts").UpdateComponentName} UpdateComponentName
 * @typedef {import("./api-types.d.ts").UpdateChannel} UpdateChannel
 * @typedef {import("./api-types.d.ts").UpdateCadence} UpdateCadence
 * @typedef {import("./api-types.d.ts").UpgradePhase} UpgradePhase
 * @typedef {import("./api-types.d.ts").ComponentReleaseWire} ComponentReleaseWire
 * @typedef {import("./api-types.d.ts").ComponentObservationWire} ComponentObservationWire
 * @typedef {import("./api-types.d.ts").ComponentUpdateWire} ComponentUpdateWire
 * @typedef {import("./api-types.d.ts").BootMismatchRecordWire} BootMismatchRecordWire
 * @typedef {import("./api-types.d.ts").CompatibilityCheckWire} CompatibilityCheckWire
 * @typedef {import("./api-types.d.ts").LauncherStatusWire} LauncherStatusWire
 * @typedef {import("./api-types.d.ts").ServiceUpgradeWire} ServiceUpgradeWire
 * @typedef {import("./api-types.d.ts").UpdatesSnapshotWire} UpdatesSnapshotWire
 * @typedef {import("./api-types.d.ts").BackupAuditAction} BackupAuditAction
 * @typedef {import("./api-types.d.ts").BackupAuditOutcome} BackupAuditOutcome
 * @typedef {import("./api-types.d.ts").BackupAuditEntryWire} BackupAuditEntryWire
 * @typedef {import("./api-types.d.ts").BackupArtifactRecordWire} BackupArtifactRecordWire
 * @typedef {import("./api-types.d.ts").BackupJobSnapshotWire} BackupJobSnapshotWire
 * @typedef {import("./api-types.d.ts").BackupDeploymentInfoWire} BackupDeploymentInfoWire
 * @typedef {import("./api-types.d.ts").BackupsOverviewWire} BackupsOverviewWire
 * @typedef {import("./api-types.d.ts").BackupPreviewStoreSummaryWire} BackupPreviewStoreSummaryWire
 * @typedef {import("./api-types.d.ts").BackupPreviewWire} BackupPreviewWire
 *
 * @typedef {Pick<ComponentReleaseWire, "release_id" | "source_sha"> & {
 *   published_at?: ComponentReleaseWire["published_at"],
 *   digest?: ComponentReleaseWire["digest"],
 *   channel?: ComponentReleaseWire["channel"],
 *   result_schema?: ComponentReleaseWire["result_schema"],
 *   upgrade?: { readonly guild_schema?: number } | null,
 * }} ReleaseInfo
 * @typedef {Partial<ComponentObservationWire>} ObservedComponent
 * @typedef {{
 *   readonly component: UpdateComponentName,
 *   readonly channel: UpdateChannel | (string & {}),
 *   readonly cadence: UpdateCadence | (string & {}),
 *   readonly state: ComponentUpdateWire["state"],
 *   readonly observed_at?: ComponentUpdateWire["observed_at"],
 *   readonly observed?: ObservedComponent | null,
 *   readonly installed_at?: ComponentUpdateWire["installed_at"],
 *   readonly installed?: ReleaseInfo | null,
 *   readonly previous?: ReleaseInfo | null,
 *   readonly desired?: ReleaseInfo | null,
 *   readonly candidate?: ReleaseInfo | null,
 *   readonly checked_at?: ComponentUpdateWire["checked_at"],
 *   readonly check_error?: ComponentUpdateWire["check_error"],
 *   readonly last_error?: ComponentUpdateWire["last_error"],
 *   readonly desired_launcher?: ReleaseInfo | null,
 *   readonly installed_launcher?: ReleaseInfo | null,
 *   readonly launcher_sha256?: ComponentUpdateWire["launcher_sha256"],
 *   readonly launcher_installed_at?: ComponentUpdateWire["launcher_installed_at"],
 * }} ComponentRecord
 * @typedef {{
 *   readonly reason: BootMismatchRecordWire["reason"],
 *   readonly expected: BootMismatchRecordWire["expected"],
 *   readonly running?: BootMismatchRecordWire["running"] | null,
 * }} BootMismatch
 * @typedef {Partial<CompatibilityCheckWire> & {
 *   readonly state?: LauncherStatusWire["state"],
 *   readonly running?: number | null,
 *   readonly minimum?: number | null,
 *   readonly available?: number | null,
 *   readonly reason?: string | null,
 * }} ComponentCheckInfo
 * @typedef {{
 *   readonly components: readonly ComponentRecord[],
 *   readonly base_image_sha?: UpdatesSnapshotWire["base_image_sha"],
 *   readonly boot_mismatches?: Readonly<Partial<Record<UpdateComponentName, BootMismatch>>>,
 *   readonly compatibility?: Readonly<Partial<Record<UpdateComponentName, ComponentCheckInfo>>>,
 *   readonly launchers?: Readonly<Partial<Record<UpdateComponentName, ComponentCheckInfo>>>,
 *   readonly coordinated_upgrade_path?: UpdatesSnapshotWire["coordinated_upgrade_path"],
 *   readonly service_upgrade?: { readonly phase: UpgradePhase | (string & {}), readonly error?: string | null } | null,
 *   readonly webui_purge_pending?: UpdatesSnapshotWire["webui_purge_pending"],
 *   readonly apply_enabled?: UpdatesSnapshotWire["apply_enabled"],
 *   readonly webui_storage_configured?: UpdatesSnapshotWire["webui_storage_configured"],
 *   readonly unattended_enabled?: UpdatesSnapshotWire["unattended_enabled"],
 *   readonly alert_channel?: UpdatesSnapshotWire["alert_channel"],
 *   readonly queued?: UpdatesSnapshotWire["queued"],
 * }} UpdatesSnapshot
 * @typedef {Pick<BackupJobSnapshotWire, "id" | "state"> & Partial<Omit<BackupJobSnapshotWire, "id" | "state">>} BackupJob
 * @typedef {Pick<BackupArtifactRecordWire, "id" | "kind" | "filename" | "created_at_unix" | "archive_bytes" | "archive_sha256"> & {
 *   readonly encrypted?: BackupArtifactRecordWire["encrypted"],
 * }} BackupArtifact
 * @typedef {{
 *   readonly id: BackupAuditEntryWire["id"] | string,
 *   readonly created_at: BackupAuditEntryWire["created_at"],
 *   readonly actor_user_id: BackupAuditEntryWire["actor_user_id"] | number,
 *   readonly action: BackupAuditAction | (string & {}),
 *   readonly outcome: BackupAuditOutcome | (string & {}),
 *   readonly archive_checksum?: BackupAuditEntryWire["archive_checksum"],
 *   readonly detail?: BackupAuditEntryWire["detail"],
 * }} BackupAuditEntry
 * @typedef {Pick<BackupDeploymentInfoWire,
 *   "remote_database" | "core_schema_family" | "core_schema_version" | "guild_schema_family" | "guild_schema_version" | "evidence_backend" | "size_cap_bytes"
 * > & {
 *   readonly configured_stores: readonly unknown[],
 *   readonly maintenance_active?: BackupDeploymentInfoWire["maintenance_active"],
 * }} BackupDeploymentInfo
 * @typedef {{
 *   readonly deployment?: BackupDeploymentInfo,
 *   readonly active_job?: BackupJob | null,
 *   readonly artifacts?: readonly BackupArtifact[],
 *   readonly audit?: readonly BackupAuditEntry[],
 * }} BackupsPayload
 * @typedef {Pick<BackupPreviewStoreSummaryWire, "store_id" | "archive_family" | "archive_version" | "archive_rows"> & {
 *   readonly will_migrate?: BackupPreviewStoreSummaryWire["will_migrate"],
 *   readonly live_version?: BackupPreviewStoreSummaryWire["live_version"],
 *   readonly live_rows?: BackupPreviewStoreSummaryWire["live_rows"],
 * }} BackupStorePreview
 * @typedef {Pick<BackupPreviewWire, "compatible" | "confirmation_phrase" | "archive_sha256" | "release_version" | "archive_bytes"> & {
 *   readonly preview_id: string,
 *   readonly refusal_reason?: BackupPreviewWire["refusal_reason"],
 *   readonly core: Pick<BackupPreviewWire["core"], "archive_family" | "archive_version" | "live_version" | "archive_rows" | "live_rows"> & {
 *     readonly will_migrate?: boolean,
 *   },
 *   readonly guild_stores?: readonly BackupStorePreview[],
 *   readonly evidence: Pick<BackupPreviewWire["evidence"], "included" | "live_backend" | "object_count" | "total_bytes">,
 *   readonly warnings?: BackupPreviewWire["warnings"],
 * }} BackupPreview
 */

/** @type {Record<UpdateComponentName, string>} */
export const COMPONENT_DESCRIPTIONS = {
  api: "Dashboard service",
  bot: "Discord moderation",
  webui: "Browser workspace",
};

/** @type {readonly UpdateChannel[]} */
export const UPDATE_CHANNELS = ["latest", "stable", "nightly"];

/** @type {readonly UpdateCadence[]} */
export const UPDATE_CADENCES = ["off", "daily", "weekly", "monthly"];

/** @type {Record<UpgradePhase, boolean>} */
export const ACTIVE_UPGRADE_PHASES = {
  preparing: true,
  stopping_api: true,
  stopping_bot: true,
  starting_bot: true,
  starting_api: true,
  complete: false,
  aborted: false,
};

/**
 * Mirrors Rust `UpgradePhase::active(self)`: every non-terminal phase keeps
 * paired upgrade controls locked (unknown future phases also fail closed).
 * @param {string | null | undefined} phase
 */
export function isActiveUpgradePhase(phase) {
  if (!phase) return false;
  return Object.hasOwn(ACTIVE_UPGRADE_PHASES, phase)
    ? ACTIVE_UPGRADE_PHASES[/** @type {UpgradePhase} */ (phase)]
    : true;
}

/** @param {ComponentRecord} record */
export function applicationPending(record) {
  // A launcher failure changes the shared state but leaves a service request active.
  // Failed WebUI publications intentionally retain desired for recovery, not retry.
  return record.state === "queued" || Boolean(record.component !== "webui" &&
    record.desired && record.desired.digest !== record.installed?.digest);
}

/** @param {ComponentRecord} record */
export function componentPending(record) {
  return applicationPending(record) || Boolean(record.desired_launcher &&
    record.desired_launcher.digest !== record.installed_launcher?.digest);
}

/** @param {ReleaseInfo | null | undefined} release */
export function releaseText(release) {
  return release ? `${release.release_id} · ${release.source_sha} · ${release.published_at}` : "No checked candidate";
}

/** @param {number | null | undefined} bytes */
export function formatBackupBytes(bytes) {
  if (bytes == null || !Number.isFinite(bytes)) return "unknown";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
}

/** @param {string | null | undefined} hash */
export function shortChecksum(hash) {
  if (!hash) return "—";
  return hash.length > 16 ? `${hash.slice(0, 12)}…` : hash;
}

/**
 * @param {number | null | undefined} timestamp
 * @param {number} [nowMs]
 */
export function formatAge(timestamp, nowMs = Date.now()) {
  if (!timestamp) return "unknown";
  const seconds = Math.max(0, Math.floor(nowMs / 1000) - timestamp);
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)} minutes ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} hours ago`;
  return `${Math.floor(seconds / 86400)} days ago`;
}

/**
 * @param {number | null | undefined} timestamp
 * @param {number} [nowMs]
 */
export function formatUptime(timestamp, nowMs = Date.now()) {
  if (!timestamp) return "unknown";
  const elapsed = Math.max(0, Math.floor(nowMs / 1000) - timestamp);
  const days = Math.floor(elapsed / 86400);
  const hours = Math.floor(elapsed % 86400 / 3600);
  const minutes = Math.floor(elapsed % 3600 / 60);
  const seconds = elapsed % 60;
  return [days ? `${days}d` : "", days || hours ? `${hours}h` : "",
    days || hours || minutes ? `${minutes}m` : "", `${seconds}s`].filter(Boolean).join(" ");
}
