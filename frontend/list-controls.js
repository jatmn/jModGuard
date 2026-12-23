import { Button, NativeSelect, Table, TextInput, UnstyledButton } from "../tools/webui/mantine.js";
import React, { useEffect, useRef, useState } from "react";
import { Icon } from "./icons.js";
import { noAutofill } from "./no-autofill.js";

const h = React.createElement;
const SEARCH_LIMIT = 200;
export const SEARCH_DELAY_MS = 300;
const commonKeys = ["q", "from", "to"];
/** @typedef {"50" | "100" | "250" | "500" | "1000" | "all"} ListPageSizeValue */
/** @typedef {import("./api-types.d.ts").SortDirection} ListSortDir */
/** @typedef {{ label: string }} ListFilterOption */
/**
 * @typedef {{
 *   key: string,
 *   label: string,
 *   kind?: string,
 *   options?: Record<string, ListFilterOption>,
 *   idLabel?: string,
 *   placeholder?: string,
 *   emptyLabel?: string,
 *   render?: (value: string, onChange: (value: string) => void) => import("react").ReactNode,
 * }} ListFilterDef
 */
/**
 * @typedef {{
 *   key: string,
 *   label: string,
 *   title?: string,
 *   initialDir?: ListSortDir,
 *   orderLabels?: Partial<Record<ListSortDir, string>>,
 * }} ListColumnDef
 */
/**
 * @typedef {{
 *   list: string,
 *   filters: ListFilterDef[],
 *   legacyFilters?: Record<string, string>,
 *   commonFilters?: boolean,
 *   defaultSort: string,
 *   defaultDir: ListSortDir,
 *   columns: ListColumnDef[],
 *   dateLabels?: { from?: string, to?: string },
 *   filterLabel?: string,
 *   searchPlaceholder?: string,
 * }} ListConfig
 */
/**
 * @typedef {{
 *   filters: Record<string, string>,
 *   sort: string,
 *   dir: ListSortDir,
 *   pageSize: ListPageSizeValue,
 * }} ListView
 */
/** @typedef {(options?: { silent?: boolean }) => boolean | Promise<boolean>} ListChangeGuard */
/** @type {readonly ListPageSizeValue[]} */
const PAGE_SIZES = ["50", "100", "250", "500", "1000", "all"];
/** @type {ListPageSizeValue} */
const DEFAULT_PAGE_SIZE = "50";
const REQUEST_PAGE_SIZE = 250;
const PAGE_TIMEOUT_MS = 30000;
/** @type {{ list: string, guildId: string, timer: ReturnType<typeof setTimeout>, flush: () => void } | null} */
let pendingListSearch = null;

/**
 * @param {string | null | undefined} value
 * @returns {value is ListPageSizeValue}
 */
function isPageSizeValue(value) {
  return typeof value === "string" && PAGE_SIZES.includes(/** @type {ListPageSizeValue} */ (value));
}

/** @param {ListConfig} config */
function filterKeys(config) {
  const keys = config.filters.map(({ key }) => key);
  return config.commonFilters === false ? keys : [...keys, ...commonKeys];
}

// Filter keys older links used, mapped to their current key.
/** @param {ListConfig} config */
function legacyFilterKeys(config) {
  return Object.keys(config.legacyFilters ?? {});
}

/**
 * @param {ListConfig} config
 * @returns {Record<string, string>}
 */
function emptyFilters(config) {
  return Object.fromEntries(filterKeys(config).map((key) => [key, ""]));
}

/**
 * @param {string | null | undefined} id
 * @returns {id is string}
 */
function validCaseId(id) {
  return /^[a-f0-9]{32}$/.test(id ?? "");
}

/** @param {URLSearchParams} [query] */
export function readListLocation(query = new URLSearchParams(location.search)) {
  const list = query.get("list");
  const guild = query.get("guild");
  const caseId = query.get("case");
  return { list, guild, caseId: list === "cases" && guild && validCaseId(caseId) ? caseId : null };
}

/**
 * @param {string} list
 * @param {string} guildId
 */
export function flushPendingListSearch(list, guildId) {
  if (pendingListSearch?.list === list && pendingListSearch.guildId === guildId) {
    pendingListSearch.flush();
  }
}

/** @param {URLSearchParams} query */
export function workspaceHref(query) {
  const search = query.toString();
  return location.pathname + (search ? "?" + search : "") + location.hash;
}

/** @param {URLSearchParams} query */
function replaceListLocation(query) {
  history.replaceState(history.state, "", workspaceHref(query));
}

/**
 * @param {string | null | undefined} guildId
 * @param {string | null | undefined} caseId
 */
export function caseListQuery(guildId, caseId) {
  if (!guildId || !validCaseId(caseId)) return null;
  return new URLSearchParams({ list: "cases", guild: guildId, case: caseId });
}

/** @param {ListConfig} config */
export function listLinkKeys(config) {
  return ["list", "guild", "case", "sort", "dir", "page_size", ...filterKeys(config), ...legacyFilterKeys(config)];
}

/**
 * @param {ListConfig} config
 * @param {string} guildId
 * @param {Record<string, string>} [filters]
 */
export function filteredListQuery(config, guildId, filters) {
  return viewQuery(config, guildId, {
    filters: { ...emptyFilters(config), ...filters },
    sort: config.defaultSort,
    dir: config.defaultDir,
    pageSize: listPageSize(config),
  }, new URLSearchParams());
}

/** @param {string} value */
function boundedSearch(value) {
  return Array.from(value).slice(0, SEARCH_LIMIT).join("");
}

/** @param {ListConfig} config */
function pageSizePreference(config) {
  return `jmodguard.list-page-size.${config.list}`;
}

/**
 * @param {ListConfig} config
 * @param {string | null} [requested]
 * @returns {ListPageSizeValue}
 */
export function listPageSize(config, requested) {
  if (isPageSizeValue(requested)) return requested;
  try {
    const stored = window.localStorage.getItem(pageSizePreference(config));
    if (isPageSizeValue(stored)) return stored;
  } catch (_) {}
  return DEFAULT_PAGE_SIZE;
}

/**
 * @param {ListConfig} config
 * @param {string} guildId
 * @returns {ListView}
 */
function readView(config, guildId) {
  const query = new URLSearchParams(location.search);
  const filters = emptyFilters(config);
  const linked = query.get("list") === config.list && query.get("guild") === guildId;
  const pageSize = listPageSize(config, linked ? query.get("page_size") : null);
  /** @type {ListView} */
  const initial = { filters, sort: config.defaultSort, dir: config.defaultDir, pageSize };
  if (!linked) return initial;
  for (const key of filterKeys(config)) filters[key] = query.get(key) || "";
  for (const [legacy, key] of Object.entries(config.legacyFilters ?? {})) {
    filters[key] ||= query.get(legacy) || "";
  }
  const textKeys = config.filters.filter(({ kind }) => kind === "text").map(({ key }) => key);
  if (config.commonFilters !== false) textKeys.push("q");
  for (const key of textKeys) {
    filters[key] = boundedSearch((filters[key] ?? "").trim());
  }
  const sort = query.get("sort");
  const dir = query.get("dir");
  return {
    filters,
    sort: sort && config.columns.some((column) => column.key === sort) ? sort : initial.sort,
    dir: dir === "asc" || dir === "desc" ? dir : initial.dir,
    pageSize,
  };
}

/**
 * @param {ListConfig} config
 * @param {string} guildId
 * @param {ListView} view
 * @param {URLSearchParams} [query]
 */
function viewQuery(config, guildId, view, query = new URLSearchParams(location.search)) {
  const link = readListLocation(query);
  // A case link belongs to the Cases list for its original server.
  if (link.list !== config.list || link.guild !== guildId || !link.caseId) query.delete("case");
  query.set("list", config.list);
  query.set("guild", guildId);
  query.set("sort", view.sort);
  query.set("dir", view.dir);
  query.set("page_size", view.pageSize);
  for (const key of legacyFilterKeys(config)) query.delete(key);
  for (const [key, value] of Object.entries(view.filters)) {
    if (value) query.set(key, value);
    else query.delete(key);
  }
  return query;
}

/** @param {ListView} view */
function hasFilters(view) {
  return Object.values(view.filters).some(Boolean);
}

/**
 * @param {ListConfig} config
 * @param {string} guildId
 * @param {() => void} onChange
 * @param {ListChangeGuard} [canChange]
 * @param {() => void} [onSearchInput]
 */
export function useListControls(config, guildId, onChange, canChange = () => true, onSearchInput) {
  const [view, setView] = useState(() => readView(config, guildId));
  const current = useRef(view);
  const guard = useRef(canChange);
  guard.current = canChange;
  const [drafts, setDrafts] = useState(/** @type {Record<string, string>} */ ({}));
  /** @type {import("react").MutableRefObject<Map<string, ReturnType<typeof setTimeout>>>} */
  const timers = useRef(new Map());
  /** @param {string} key */
  const cancelText = (key) => {
    const timer = timers.current.get(key);
    clearTimeout(timer);
    if (pendingListSearch?.timer === timer) pendingListSearch = null;
    timers.current.delete(key);
  };
  const cancelTexts = () => {
    for (const key of timers.current.keys()) cancelText(key);
  };
  useEffect(() => cancelTexts, []);
  useEffect(() => {
    // Include a non-default saved preference in links copied before any interaction.
    if (current.current.pageSize !== DEFAULT_PAGE_SIZE && guard.current({ silent: true })) {
      replaceListLocation(viewQuery(config, guildId, current.current));
    }
  }, [config, guildId]);

  /**
   * @param {ListView} next
   * @param {() => void} [onCommitted]
   */
  const commit = (next, onCommitted) => {
    const finish = () => {
      current.current = next;
      setView(next);
      replaceListLocation(viewQuery(config, guildId, next));
      onChange();
      onCommitted?.();
    };
    const allowed = guard.current();
    if (allowed && typeof allowed === "object" && typeof allowed.then === "function") {
      return allowed.then((ok) => {
        if (ok) finish();
        return ok;
      });
    }
    if (!allowed) return false;
    finish();
    return true;
  };
  /** @param {string} pageSize */
  const setPageSize = (pageSize) => {
    const previous = current.current;
    if (!isPageSizeValue(pageSize) || previous.pageSize === pageSize) return;
    commit({ ...previous, pageSize }, () => {
      try { window.localStorage.setItem(pageSizePreference(config), pageSize); } catch (_) {}
    });
  };
  /**
   * @param {string} key
   * @param {string} value
   * @param {boolean} [reload]
   */
  const setFilter = (key, value, reload = false) => {
    cancelText(key);
    setDrafts((previous) => {
      const remaining = { ...previous };
      delete remaining[key];
      return remaining;
    });
    const previous = current.current;
    if (previous.filters[key] === value && !reload) return;
    commit({ ...previous, filters: { ...previous.filters, [key]: value } });
  };
  /** @param {Record<string, string>} filters */
  const withFilters = (filters) => ({ ...current.current, filters: { ...emptyFilters(config), ...filters } });
  /** @param {Record<string, string>} [filters] */
  const replaceFilters = (filters = {}) => {
    cancelTexts();
    setDrafts({});
    commit(withFilters(filters));
  };
  /** @param {Record<string, string>} filters */
  const filterLink = (filters) => ({
    href: workspaceHref(viewQuery(config, guildId, withFilters(filters))),
    /** @param {import("react").MouseEvent<HTMLAnchorElement>} event */
    onClick: (event) => {
      if (event.button || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
      event.preventDefault();
      replaceFilters(filters);
    },
  });
  /**
   * @param {string} key
   * @param {string} value
   */
  const setText = (key, value) => {
    const text = boundedSearch(value);
    const trimmed = text.trim();
    setDrafts((previous) => ({ ...previous, [key]: text }));
    cancelText(key);
    const reload = key === "q" && !!onSearchInput;
    if (reload) onSearchInput();
    const timer = setTimeout(() => setFilter(key, trimmed, reload), SEARCH_DELAY_MS);
    timers.current.set(key, timer);
    if (key === "q") {
      pendingListSearch = {
        list: config.list, guildId, timer,
        flush: () => {
          cancelText(key);
          const previous = current.current;
          replaceListLocation(viewQuery(config, guildId, {
            ...previous, filters: { ...previous.filters, q: trimmed },
          }));
        },
      };
    }
  };
  /** @param {ListColumnDef} column */
  const sortBy = (column) => {
    const previous = current.current;
    /** @type {ListSortDir} */
    const dir = previous.sort === column.key
      ? (previous.dir === "asc" ? "desc" : "asc")
      : column.initialDir || "asc";
    commit({ ...previous, sort: column.key, dir });
  };
  const query = () => {
    const { filters, sort, dir } = current.current;
    return new URLSearchParams({ sort, dir, ...Object.fromEntries(Object.entries(filters).filter(([, value]) => value)) });
  };
  return {
    config, view, drafts, setText, setFilter, replaceFilters, filterLink, sortBy, query, setPageSize,
    pageSize: () => current.current.pageSize,
    filtered: () => hasFilters(current.current),
  };
}

/** @typedef {ReturnType<typeof useListControls>} ListControlsHandle */

/** @param {{ label: string, children?: import("react").ReactNode }} props */
function ListField({ label, children }) {
  return h("div", { className: "field" }, h("label", null, label, children));
}

/** @param {{ controls: ListControlsHandle }} props */
function ListPageSize({ controls }) {
  return h(ListField, { label: "Rows per page" },
    h(NativeSelect, {
      size: "sm",
      value: controls.view.pageSize,
      onChange: (event) => controls.setPageSize(event.target.value),
    }, ...PAGE_SIZES.map((size) => h("option", { key: size, value: size }, size === "all" ? "All" : size))),
  );
}

/**
 * @typedef {{
 *   names: import("./id-picker-ui.js").ServerNamesState,
 *   rememberUser?: import("./id-picker-ui.js").RememberUserFn,
 *   memberStatus?: import("./api-types.d.ts").MemberStatusFilter,
 * }} ListUserPickerExtraProps
 */

/**
 * @typedef {ListUserPickerExtraProps & {
 *   kind: "user",
 *   label: string,
 *   ids: string[],
 *   single: boolean,
 *   draft: boolean,
 *   onChange: () => void,
 *   idLabel?: string,
 * }} ListUserPickerProps
 */

/**
 * @param {{
 *   controls: ListControlsHandle,
 *   UserPicker?: import("react").ComponentType<ListUserPickerProps>,
 *   userPickerProps?: ListUserPickerExtraProps,
 *   filterOptions?: Record<string, Record<string, ListFilterOption>>,
 * }} props
 */
export function ListControls({ controls, UserPicker, userPickerProps, filterOptions = {} }) {
  const { config, view, drafts, setText, setFilter, replaceFilters } = controls;
  const { filters } = view;
  const { from: fromLabel = "From", to: toLabel = "To" } = config.dateLabels ?? {};
  /**
   * @param {string} key
   * @param {string} label
   * @param {{ min?: string, max?: string }} bounds
   */
  const date = (key, label, bounds) => h(ListField, { label },
    h(TextInput, noAutofill({
      size: "sm",
      type: "date",
      value: filters[key] ?? "",
      ...bounds,
      /** @param {import("react").ChangeEvent<HTMLInputElement>} event */
      onChange: (event) => setFilter(key, event.target.value),
    })),
  );
  /**
   * @param {string} key
   * @param {string} label
   * @param {string | undefined} placeholder
   * @param {string} [type]
   */
  const text = (key, label, placeholder, type = "text") => h(ListField, { key, label },
    h(TextInput, noAutofill({
      size: "sm",
      type,
      value: drafts[key] ?? filters[key] ?? "",
      placeholder,
      maxLength: SEARCH_LIMIT * 2,
      /** @param {import("react").ChangeEvent<HTMLInputElement>} event */
      onChange: (event) => setText(key, event.target.value),
    })),
  );
  /** @type {Array<{ key: string, label: string, options?: Record<string, ListFilterOption> }>} */
  const chipDefs = [
    ...config.filters.filter(({ kind }) => kind !== "user"),
    { key: "q", label: "Search" },
    { key: "from", label: fromLabel },
    { key: "to", label: toLabel },
  ];
  const chips = chipDefs.filter(({ key }) => filters[key]).map(({ key, label, options }) => {
    const raw = filters[key] ?? "";
    const value = (filterOptions[key] ?? options)?.[raw]?.label ?? raw;
    return h(Button, {
      key, type: "button", size: "xs", variant: "outline",
      "aria-label": `Remove ${label.toLowerCase()} filter`,
      onClick: () => setFilter(key, ""),
    }, `${label}: ${value}`, " ×");
  });
  return h("div", { className: "list-filters", "data-no-draft": true, role: "group", "aria-label": config.filterLabel },
    ...config.filters.map(({ key, label, options, kind, idLabel, render, placeholder, emptyLabel }) => {
      if (kind === "user") {
        if (!UserPicker || !userPickerProps) throw new Error(`ListControls filter "${key}" requires UserPicker`);
        const currentValue = filters[key];
        const ids = currentValue ? [currentValue] : [];
        return h(UserPicker, {
          ...userPickerProps,
          key, label, idLabel, ids,
          kind: "user",
          single: true,
          draft: false,
          onChange: () => setFilter(key, ids[0] || ""),
        });
      }
      if (kind === "text") return text(key, label, placeholder);
      if (render) return h(ListField, { key, label }, render(filters[key] ?? "", (value) => setFilter(key, value)));
      return h(ListField, { key, label },
        h(NativeSelect, {
          size: "sm",
          value: filters[key] ?? "",
          onChange: (event) => setFilter(key, event.target.value),
        },
        h("option", { value: "" }, emptyLabel ?? `Any ${label.toLowerCase()}`),
        ...Object.entries(filterOptions[key] ?? options ?? {}).map(([value, entry]) => h("option", { key: value, value }, entry.label)),
        ),
      );
    }),
    text("q", "Search", config.searchPlaceholder, "search"),
    date("from", `${fromLabel} (UTC)`, { max: filters.to || undefined }),
    date("to", `${toLabel} (UTC)`, { min: filters.from || undefined }),
    h(ListPageSize, { controls }),
    hasFilters(view) || Object.values(drafts).some(Boolean)
      ? h(Button, { type: "button", size: "sm", variant: "default", onClick: () => replaceFilters() }, "Clear filters")
      : null,
    chips.length ? h("div", { className: "row list-filter-chips" }, ...chips) : null,
  );
}

/** @param {{ column: ListColumnDef, controls: ListControlsHandle }} props */
export function ListSortHeading({ column, controls }) {
  const { sort, dir } = controls.view;
  const active = sort === column.key;
  return h(Table.Th, { scope: "col", "aria-sort": active ? (dir === "asc" ? "ascending" : "descending") : undefined },
    h(UnstyledButton, { type: "button", className: "list-sort", title: column.title, onClick: () => controls.sortBy(column) },
      column.label,
      active ? h(Icon, {
        name: dir === "asc" ? "chevron-up" : "chevron-down",
        intent: "neutral",
        className: "list-sort-mark",
      }) : null,
      active && column.orderLabels?.[dir] ? h("span", { className: "muted list-sort-order" }, column.orderLabels[dir]) : null,
    ),
  );
}

/**
 * What a list says instead of its records: canceled, failed, loading or empty.
 *
 * @typedef {{
 *   what: string,
 *   empty: import("react").ReactNode,
 *   filtered?: import("react").ReactNode,
 *   controls?: ListControlsHandle,
 *   result?: { canceled?: boolean, error?: { message: string } | null, loading?: boolean },
 * }} ListStateProps
 */

/** @param {ListStateProps} props */
function listState({ what, empty, filtered, controls, result = {} }) {
  const failed = !result.canceled && result.error;
  return {
    className: failed ? "err" : "muted",
    role: failed ? "alert" : result.canceled || result.loading ? "status" : undefined,
    children: result.canceled
      ? "Loading canceled. Refresh to try again."
      : failed
        ? `Could not load ${what}: ${failed.message}`
        : result.loading
          ? `Loading ${what}…`
          : controls?.filtered() ? filtered : empty,
  };
}

/**
 * The state as a table's only row.
 *
 * @param {ListStateProps & { colSpan: number }} props
 */
export function ListStateRow({ colSpan, ...state }) {
  return h(Table.Tr, null, h(Table.Td, { colSpan, ...listState(state) }));
}

/**
 * The state in a card that lists its records without a table.
 *
 * @param {ListStateProps} props
 */
export function ListStateText(props) {
  return h("p", listState(props));
}

/**
 * @typedef {{
 *   names?: Record<string, unknown>,
 *   summaries?: Record<string, unknown>,
 *   next_cursor?: string | null,
 *   [key: string]: unknown,
 * }} ListPagePayload
 */

/**
 * @param {(path: string, signal: AbortSignal) => Promise<ListPagePayload>} read
 * @param {string} path
 * @param {AbortSignal} signal
 * @returns {Promise<ListPagePayload>}
 */
async function readListChunk(read, path, signal) {
  signal.throwIfAborted();
  const controller = new AbortController();
  const abort = () => controller.abort();
  signal.addEventListener("abort", abort, { once: true });
  const timeout = setTimeout(abort, PAGE_TIMEOUT_MS);
  try {
    const payload = await read(path, controller.signal);
    controller.signal.throwIfAborted();
    return payload;
  } catch (error) {
    if (!signal.aborted && controller.signal.aborted) {
      throw new Error("Request timed out. Refresh to try again.");
    }
    throw error;
  } finally {
    signal.removeEventListener("abort", abort);
    clearTimeout(timeout);
  }
}

/**
 * @param {{
 *   read: (path: string, signal: AbortSignal) => Promise<ListPagePayload>,
 *   path: string,
 *   query: URLSearchParams | string,
 *   collection: string,
 *   size: ListPageSizeValue | string | number,
 *   signal: AbortSignal,
 *   onProgress: (loaded: number) => void,
 *   beforeChunk?: () => Promise<void> | void,
 *   shouldContinue?: () => boolean,
 * }} options
 * @returns {Promise<ListPagePayload | null>}
 */
export async function readListPage({ read, path, query, collection, size, signal, onProgress, beforeChunk, shouldContinue }) {
  const target = size === "all" ? Infinity : Number(size);
  const params = new URLSearchParams(query);
  const seen = new Set([params.get("after")]);
  /** @type {unknown[]} */
  const rows = [];
  /** @type {Record<string, unknown>} */
  const names = {};
  /** @type {Record<string, unknown>} */
  const summaries = {};
  /** @type {ListPagePayload | undefined} */
  let first;
  /** @type {string | null} */
  let next;
  do {
    params.set("limit", String(Math.min(target - rows.length, REQUEST_PAGE_SIZE)));
    if (collection === "bans") {
      if (first) params.set("skip_metadata", "true");
    } else if (params.get("removed") !== "true") {
      if (first) params.delete("include_total");
      else params.set("include_total", "true");
    }
    if (beforeChunk) await beforeChunk();
    // Check after the wait. A skipped continuation leaves no complete page.
    if (first !== undefined && shouldContinue?.() === false) return null;
    const page = await readListChunk(read, `${path}?${params}`, signal);
    first ??= page;
    const rawBatch = page[collection];
    if (rawBatch !== undefined && rawBatch !== null && !Array.isArray(rawBatch)) {
      throw new Error(`Invalid list response: expected ${collection} array. Refresh to try again.`);
    }
    const batch = rawBatch ?? [];
    rows.push(...batch);
    Object.assign(names, page.names);
    Object.assign(summaries, page.summaries);
    next = page.next_cursor || null;
    if (!next || target <= REQUEST_PAGE_SIZE || rows.length >= target) break;
    if (!batch.length || seen.has(next)) throw new Error("The list cursor did not advance. Refresh to try again.");
    seen.add(next);
    params.set("after", next);
    onProgress(rows.length);
  } while (next);
  return { ...first, [collection]: rows, names, summaries, next_cursor: next };
}

/** @param {ListPageSizeValue | string | number} size */
export function listLoadProgress(size) {
  return size === "all" || Number(size) > REQUEST_PAGE_SIZE ? 0 : null;
}

/** @param {{ loaded: number, onCancel: () => void }} props */
export function ListLoadProgress({ loaded, onCancel }) {
  return h("div", { className: "row" },
    h("span", { className: "muted", role: "status" },
      loaded === 0 ? "Loading rows…" : `${loaded.toLocaleString()} rows loaded…`,
    ),
    h(Button, { type: "button", size: "sm", variant: "default", onClick: onCancel }, "Cancel loading"),
  );
}
