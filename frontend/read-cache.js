/**
 * Bounded per-tab display-read cache (memory + sessionStorage) and response
 * shape / visibility helpers.
 *
 * Display reads opted into `cache` are kept per signed-in user in memory and in
 * this tab's sessionStorage. A cached copy renders at once on navigation or
 * reload while the same read revalidates it, and visible pages revalidate every
 * few minutes. Sign-out and auth loss clear it.
 */

import { isUnauthenticated } from "./api-client.js";

export const READ_CACHE_PREFIX = "jmodguard.read:";
export const READ_CACHE_ENTRIES = 32;
// Bound the combined length of keys and serialized values, both in storage (leaving
// room for request identities) and for the copies kept in memory. That length is an
// admission proxy, not JS heap bytes. A visible view keeps its own data either way.
export const READ_CACHE_STORAGE_LIMIT = 1024 * 1024;
export const READ_REFRESH_MS = 3 * 60 * 1000;

/**
 * @typedef {{
 *   readonly length: number,
 *   key(index: number): string | null,
 *   getItem(key: string): string | null,
 *   setItem(key: string, value: string): void,
 *   removeItem(key: string): void,
 * }} StorageLike
 */

/**
 * @typedef {{
 *   at: number,
 *   data: Record<string, unknown>,
 * }} ReadCacheEntry
 */

/**
 * @typedef {{
 *   getStorage: () => StorageLike | null | undefined,
 *   getApiBase: () => string,
 *   getUserId: () => string | null | undefined,
 *   isPreview: () => boolean,
 *   isSessionEnding: () => boolean,
 *   stringify?: (value: unknown) => string,
 *   parse?: (text: string) => unknown,
 * }} ReadCacheEnv
 */

/**
 * @param {unknown} data
 * @returns {data is Record<string, unknown>}
 */
export function isReadObject(data) {
  return data != null && typeof data === "object" && !Array.isArray(data);
}

/**
 * Validate a display-read response payload against an expected collection
 * key (or `"stats"`).
 * @param {unknown} data
 * @param {string} shape
 * @returns {data is Record<string, unknown>}
 */
export function validDisplayRead(data, shape) {
  if (!isReadObject(data)) return false;
  if (shape === "stats") {
    return (
      ["events", "warns", "bans"].every(
        (key) => typeof data[key] === "number" && Number.isSafeInteger(data[key]) && data[key] >= 0,
      ) &&
      (data.cases == null ||
        (typeof data.cases === "number" && Number.isSafeInteger(data.cases) && data.cases >= 0))
    );
  }
  const collection = data[shape];
  return (
    Array.isArray(collection) &&
    collection.every(isReadObject) &&
    (data.next_cursor == null || typeof data.next_cursor === "string") &&
    (data.names == null || isReadObject(data.names)) &&
    (data.moderators == null || (Array.isArray(data.moderators) && data.moderators.every(isReadObject)))
  );
}

/**
 * List all keys belonging to the display-read cache in a Storage instance.
 * @param {StorageLike} storage
 * @returns {string[]}
 */
export function storedReadKeys(storage) {
  /** @type {string[]} */
  const keys = [];
  for (let i = 0; i < storage.length; i += 1) {
    const key = storage.key(i);
    if (key?.startsWith(READ_CACHE_PREFIX)) keys.push(key);
  }
  return keys;
}

/**
 * Write `key`/`value` to sessionStorage, evicting display-read cache entries
 * first if storage quota is exceeded (request identities must be persisted
 * before dispatch; display copies can always be fetched again).
 * @param {StorageLike} storage
 * @param {string} key
 * @param {string} value
 */
export function setSessionItemWithReadCacheFallback(storage, key, value) {
  try {
    storage.setItem(key, value);
  } catch (error) {
    const name =
      error && typeof error === "object" && "name" in error ? /** @type {{ name?: unknown }} */ (error).name : null;
    if (name !== "QuotaExceededError") throw error;
    for (const oldKey of storedReadKeys(storage)) storage.removeItem(oldKey);
    storage.setItem(key, value);
  }
}

/**
 * Whether a read error represents an authorization/enrollment failure that
 * should discard cached display copies rather than serve stale data.
 * @param {unknown} error
 * @param {string | null | undefined} enrollment
 * @returns {boolean}
 */
export function readAccessFailed(error, enrollment) {
  if (isUnauthenticated(error)) return true;
  if (!error || typeof error !== "object") return false;
  const err = /** @type {{ status?: unknown, code?: unknown }} */ (error);
  return (
    err.status === 403 ||
    err.status === 409 ||
    err.code === "guild_access_denied" ||
    err.code === "guild_access_unverified" ||
    (Boolean(enrollment) && err.code === "discord_rate_limited")
  );
}

/**
 * Wait until the document becomes visible or `signal` aborts. Running chunks
 * can finish while hidden; a background read waits here before dispatching
 * another chunk, outside that chunk's network deadline.
 * @param {AbortSignal} signal
 * @param {{ visibilityState: string, addEventListener: Document["addEventListener"], removeEventListener: Document["removeEventListener"] }} [doc]
 * @returns {Promise<void> | undefined}
 */
export function waitForReadVisibility(signal, doc = document) {
  signal.throwIfAborted();
  if (doc.visibilityState === "visible") return;
  return new Promise((resolve, reject) => {
    const cleanup = () => {
      doc.removeEventListener("visibilitychange", visible);
      signal.removeEventListener("abort", abort);
    };
    const visible = () => {
      if (doc.visibilityState !== "visible") return;
      cleanup();
      resolve();
    };
    const abort = () => {
      cleanup();
      reject(signal.reason);
    };
    doc.addEventListener("visibilitychange", visible);
    signal.addEventListener("abort", abort, { once: true });
  });
}

/**
 * Create a bounded in-memory + sessionStorage display-read cache bound to
 * environment accessors (session storage, API base, signed-in user, preview).
 * @param {ReadCacheEnv} env
 */
export function createReadCache(env) {
  /** @type {Map<string, { entry: ReadCacheEntry, weight: number }>} */
  const cache = new Map();
  let weightTotal = 0;
  const stringify = (/** @type {unknown} */ value) => (env.stringify ?? JSON.stringify)(value);
  const parse = (/** @type {string} */ text) => (env.parse ?? JSON.parse)(text);

  /**
   * @param {string} path
   * @param {string | number | null | undefined} listSize
   * @param {string | null | undefined} enrollment
   * @returns {string | null}
   */
  function readCacheKey(path, listSize, enrollment) {
    const user = env.getUserId();
    if (!user || env.isPreview() || env.isSessionEnding() || (path.startsWith("/api/guilds/") && !enrollment)) {
      return null;
    }
    return READ_CACHE_PREFIX + stringify([env.getApiBase(), user, path, listSize, enrollment]);
  }

  /** @param {string} key */
  function forgetRead(key) {
    const old = cache.get(key);
    if (!old) return;
    cache.delete(key);
    weightTotal -= old.weight;
  }

  /**
   * @param {string} key
   * @param {ReadCacheEntry} entry
   * @param {number} [weight]
   */
  function rememberRead(key, entry, weight) {
    const old = cache.get(key);
    const nextWeight = weight ?? (old?.entry === entry ? old.weight : key.length + stringify(entry).length);
    forgetRead(key);
    if (nextWeight > READ_CACHE_STORAGE_LIMIT) return;
    cache.set(key, { entry, weight: nextWeight });
    weightTotal += nextWeight;
    for (const oldKey of cache.keys()) {
      if (cache.size <= READ_CACHE_ENTRIES && weightTotal <= READ_CACHE_STORAGE_LIMIT) break;
      forgetRead(oldKey);
    }
  }

  /**
   * @param {string} key
   * @param {string} shape
   * @returns {ReadCacheEntry | null}
   */
  function cachedRead(key, shape) {
    const hit = cache.get(key);
    if (hit) return hit.entry;
    try {
      const storage = env.getStorage();
      const raw = storage?.getItem(key);
      if (raw == null) return null;
      const saved = parse(raw);
      if (
        isReadObject(saved) &&
        typeof saved.at === "number" &&
        Number.isSafeInteger(saved.at) &&
        saved.at >= 0 &&
        saved.at <= 8.64e15 &&
        validDisplayRead(saved.data, shape)
      ) {
        return { at: saved.at, data: saved.data };
      }
    } catch {
      /* An unreadable copy is only a cache miss. */
    }
    return null;
  }

  /** @param {string} key */
  function discardRead(key) {
    forgetRead(key);
    try {
      env.getStorage()?.removeItem(key);
    } catch {
      /* Optional storage can be unavailable. */
    }
  }

  /**
   * @param {string} key
   * @param {Record<string, unknown>} data
   * @param {number} at
   */
  function storeRead(key, data, at) {
    /** @type {ReadCacheEntry} */
    const entry = { at, data };
    let value;
    try {
      value = stringify(entry);
    } catch {
      // A response too large to serialize is too large to cache.
      discardRead(key);
      return;
    }
    const size = key.length + value.length;
    rememberRead(key, entry, size);
    try {
      const storage = env.getStorage();
      if (!storage) return;
      if (size > READ_CACHE_STORAGE_LIMIT) {
        storage.removeItem(key);
        return;
      }
      const others = storedReadKeys(storage)
        .filter((oldKey) => oldKey !== key)
        .map((oldKey) => ({
          key: oldKey,
          size: oldKey.length + (storage.getItem(oldKey) ?? "").length,
        }));
      let used = others.reduce((total, item) => total + item.size, size);
      for (const [index, old] of others.entries()) {
        if (others.length - index < READ_CACHE_ENTRIES && used <= READ_CACHE_STORAGE_LIMIT) break;
        storage.removeItem(old.key);
        used -= old.size;
      }
      setSessionItemWithReadCacheFallback(storage, key, value);
    } catch {
      /* Memory still holds this tab's copy. */
    }
  }

  function clearReadCache() {
    cache.clear();
    weightTotal = 0;
    try {
      const storage = env.getStorage();
      if (!storage) return;
      for (const key of storedReadKeys(storage)) storage.removeItem(key);
    } catch {
      /* Nothing readable is left to clear. */
    }
  }

  return {
    readCacheKey,
    forgetRead,
    rememberRead,
    cachedRead,
    storeRead,
    discardRead,
    clearReadCache,
  };
}
