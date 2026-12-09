import { useSyncExternalStore } from "react";

/**
 * @template {Record<string, unknown>} T
 * @typedef {{
 *   getSnapshot: () => T,
 *   subscribe: (listener: () => void) => () => void,
 *   set: (patch: Partial<T>) => void,
 * }} StateStore
 */

// API controllers need the latest status synchronously between awaits (in
// particular busy/auth guards). React subscribes to immutable UI snapshots;
// controllers never render the root or write control values into the DOM.
/**
 * @template {Record<string, unknown>} T
 * @param {T} initial
 * @returns {StateStore<T>}
 */
export function createState(initial) {
  let snapshot = initial;
  /** @type {Set<() => void>} */
  const listeners = new Set();
  return {
    getSnapshot: () => snapshot,
    subscribe(listener) {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    set(patch) {
      snapshot = { ...snapshot, ...patch };
      for (const listener of listeners) listener();
    },
  };
}

/**
 * @template {Record<string, unknown>} T
 * @template [S=T]
 * @param {StateStore<T>} store
 * @param {(snapshot: T) => S} [select]
 * @returns {S}
 */
export function useStore(store, select = /** @type {(snapshot: T) => S} */ (snapshot => /** @type {unknown} */ (snapshot))) {
  return useSyncExternalStore(store.subscribe, () => select(store.getSnapshot()));
}
