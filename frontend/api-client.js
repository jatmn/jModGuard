/**
 * Pure API URL, error classification, idempotent save, and enrollment-scope
 * helpers shared by the workspace controller and tests.
 */

/** @typedef {import("./api-types.d.ts").BotActionState} BotActionState */
/** @typedef {import("./api-types.d.ts").SaveErrorCode} SaveErrorCode */
/** @typedef {Error & { status?: number, retryAfterMs?: number, code?: SaveErrorCode | string, saveLookup?: boolean }} ApiError */
/** @typedef {"expired" | "unknown" | "pending" | "unresolved"} SaveFailureState */
/** @typedef {"active" | "succeeded" | "terminal" | "invalid"} BotActionPhase */

export const API_WARMUP_BUDGET_MS = 8 * 60 * 1000;
export const ORIGIN_REACHABILITY_BUDGET_MS = 90 * 1000;

const ENROLLMENT_SCOPED_GET_SURFACES = new Set([
  "rules",
  "badwords",
  "known-spam",
  "known-bad-images",
  "commands",
  "templates",
  "logchannels",
  "actions",
  "events",
  "members",
  "member-sync",
  "bans",
  // Direct stats reads still require the loaded enrollment even though Command Center uses analytics.
  "stats",
  "analytics",
  "cases",
  "case-delete-roles",
  "access-roles",
  "server-names",
]);

const ENROLLMENT_PATH_RE =
  /^\/api\/guilds\/(\d+)\/(settings|rules|badwords|testbadwords|known-spam|known-bad-images|commands|templates|copy|logchannels|logfilters|ban|unban|actions|events|members|member-sync|bans|stats|analytics|cases|case-delete-roles|access-roles|server-names)(?:\/|\?|$)/;

/** @typedef {{ JMODGUARD_API_BASE?: string, location?: { origin: string } }} ApiWindow */

/** @param {ApiWindow} [win] */
export function apiBase(win = typeof window !== "undefined" ? window : undefined) {
  return (win?.JMODGUARD_API_BASE || "").replace(/\/$/, "");
}

/**
 * @param {string} path
 * @param {ApiWindow} [win]
 */
export function apiUrl(path, win) {
  return apiBase(win) + path;
}

/**
 * @param {string} path
 * @param {ApiWindow} [win]
 */
export function authUrl(path, win = typeof window !== "undefined" ? window : undefined) {
  const base = apiBase(win);
  if (!base) return path;
  return `${base}${path}?return_to=${encodeURIComponent(win?.location?.origin ?? "")}`;
}

/**
 * @param {string} message
 * @param {number} [status]
 * @param {number} [retryAfterMs]
 * @returns {ApiError}
 */
export function apiError(message, status, retryAfterMs) {
  /** @type {ApiError} */
  const err = new Error(message);
  err.status = status;
  err.retryAfterMs = retryAfterMs;
  return err;
}

/**
 * @param {string | number | null | undefined} header
 * @param {number} [capSeconds]
 */
export function parseRetryAfterMs(header, capSeconds = 30) {
  if (!header) return 0;
  const seconds = Number(header);
  if (!Number.isFinite(seconds) || seconds < 0) return 0;
  return Math.min(seconds, capSeconds) * 1000;
}

/**
 * @param {unknown} err
 * @returns {err is { status?: unknown, code?: unknown, message?: unknown, retryAfterMs?: unknown }}
 */
function isErrorLike(err) {
  return Boolean(err && typeof err === "object");
}

/**
 * @param {unknown} error
 * @returns {number | null}
 */
export function apiErrorStatus(error) {
  return isErrorLike(error) && typeof error.status === "number" ? error.status : null;
}

/**
 * @param {unknown} error
 * @returns {string | null}
 */
export function apiErrorCode(error) {
  return isErrorLike(error) && typeof error.code === "string" ? error.code : null;
}

/**
 * @param {unknown} error
 * @returns {number}
 */
export function apiErrorRetryAfterMs(error) {
  return isErrorLike(error) && typeof error.retryAfterMs === "number" ? error.retryAfterMs : 0;
}

/**
 * @param {unknown} error
 * @returns {string | null}
 */
export function apiErrorMessage(error) {
  return isErrorLike(error) && typeof error.message === "string" ? error.message : null;
}

/** @param {unknown} err */
export function isDiscordRateLimited(err) {
  return isErrorLike(err) && (err.status === 429 || err.code === "discord_rate_limited");
}

/** @param {unknown} err */
export function isUnauthenticated(err) {
  if (!isErrorLike(err)) return false;
  const msg = String(err.message);
  return (
    err.status === 401 ||
    err.code === "auth_lost" ||
    msg.includes("discord authorization failed") ||
    msg.includes("not authenticated") ||
    msg === "session expired"
  );
}

/** @param {unknown} err */
export function isApiWarmup(err) {
  return isErrorLike(err) && err.status === 503 && String(err.message) === "not ready";
}

/** @param {unknown} err */
export function isOriginStarting(err) {
  if (isDiscordRateLimited(err)) return false;
  if (isApiWarmup(err)) return true;
  if (!isErrorLike(err) || !err.status) return true;
  if (err.status === 502 || err.status === 504) return true;
  return err.status === 503 && String(err.message) === "HTTP 503";
}

/** @param {unknown} err */
export function originGaveUpMessage(err) {
  if (isApiWarmup(err)) {
    return "API did not become ready in time. Start the bot first and wait for database ready (migrate=true).";
  }
  return "Cannot reach the API. Check that the API container is running and that the Pull Zone OriginUrl rules send /api to it.";
}

/**
 * Bind edits and scoped reads to the membership this page loaded. Never
 * fetch a new token or retry against a replacement installation.
 *
 * @param {string} path
 * @param {string} [method]
 * @param {string | null | undefined} [activeGuildId]
 * @param {string | null | undefined} [enrollmentId]
 * @returns {string | null}
 */
export function pageEnrollmentFor(path, method = "GET", activeGuildId = null, enrollmentId = null) {
  const edit = path.match(ENROLLMENT_PATH_RE);
  const guildId = edit?.[1];
  const surface = edit?.[2];
  if (
    guildId &&
    surface &&
    (method !== "GET" || ENROLLMENT_SCOPED_GET_SURFACES.has(surface)) &&
    guildId !== "0" &&
    guildId === activeGuildId &&
    enrollmentId
  ) {
    return enrollmentId;
  }
  return null;
}

/**
 * @param {unknown} value
 * @returns {unknown}
 */
export function canonicalSaveBody(value) {
  if (Array.isArray(value)) return value.map(canonicalSaveBody);
  if (value && typeof value === "object") {
    const record = /** @type {Record<string, unknown>} */ (value);
    return Object.fromEntries(
      Object.keys(record)
        .sort()
        .map((key) => [key, canonicalSaveBody(record[key])]),
    );
  }
  return value;
}

/**
 * Failed/pending requests retain identity; only the existing explicit
 * expiry or reviewed-unknown paths may discard it.
 *
 * @param {unknown} error
 * @returns {SaveFailureState}
 */
export function saveFailureState(error) {
  const code = isErrorLike(error) ? error.code : undefined;
  if (code === "save_expired") return "expired";
  if (code === "save_unknown") return "unknown";
  if (code === "save_pending") return "pending";
  return "unresolved";
}

/**
 * Receipt progress is distinct from reconciliation of the saved mapping.
 *
 * @param {{ state?: string | null } | null | undefined} job
 * @returns {BotActionPhase}
 */
export function botActionPhase(job) {
  const state = job?.state;
  if (state === "pending" || state === "claimed" || state === "running") return "active";
  if (state === "succeeded") return "succeeded";
  if (state === "failed" || state === "uncertain" || state === "cancelled" || state === "expired") return "terminal";
  return "invalid";
}
