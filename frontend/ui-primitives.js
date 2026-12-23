import React, { createContext, useContext, useId, useState } from "react";
import { Badge, Box, Button, Checkbox, Modal, Paper, Switch, Table, Tooltip, UnstyledButton } from "../tools/webui/mantine.js";
import { Icon } from "./icons.js";
import { noAutofill } from "./no-autofill.js";
import { UNAVAILABLE } from "./resource-format.js";
import { usageAgeMs } from "./usage-model.js";
import { memberInstant, memberTime } from "./members-model.js";
import { caseEntry } from "./case-format.js";

const h = React.createElement;

/** @type {React.Context<boolean>} */
export const BusyContext = createContext(false);

export const DraftGroup = createContext(/** @type {string | null} */ (null));

export const FieldId = createContext(/** @type {string | undefined} */ (undefined));

/**
 * @param {React.ComponentProps<typeof Box>} props
 */
export function Field({ children, ...props }) {
  const id = useId();
  return h(FieldId.Provider, { value: id }, h(Box, props, children));
}

/**
 * @param {React.ComponentProps<"label">} props
 */
export function Label(props) {
  return h("label", { htmlFor: useContext(FieldId), ...props });
}

/**
 * @param {React.ComponentProps<typeof Paper> & { open?: boolean }} props
 */
export function SentinelCard({ className = "", withBorder = true, ...props }) {
  return h(Paper, { withBorder, ...props, className: className ? `sf-card ${className}` : "sf-card" });
}

/**
 * @param {React.ComponentProps<typeof Paper> & { group: string | null, open?: boolean }} props
 */
export function DraftCard({ group, children, ...props }) {
  return h(DraftGroup.Provider, { value: group }, h(SentinelCard, props, children));
}

/**
 * @param {React.ComponentProps<typeof Switch> & { "data-no-draft"?: boolean }} props
 */
export function FieldSwitch(props) {
  const working = useContext(BusyContext);
  return h(Switch, noAutofill({ ...props, disabled: working || props.disabled }));
}

/**
 * @param {React.ComponentProps<typeof Checkbox>} props
 */
export function FieldCheckbox(props) {
  const working = useContext(BusyContext);
  return h(Checkbox, noAutofill({ ...props, disabled: working || props.disabled }));
}

/**
 * @param {boolean | PromiseLike<boolean>} result
 * @param {() => void} next
 * @returns {boolean | Promise<boolean>}
 */
export function afterAllowed(result, next) {
  if (typeof result !== "boolean" && result && typeof result.then === "function") {
    return Promise.resolve(result).then((ok) => {
      if (ok) next();
      return ok;
    });
  }
  if (!result) return false;
  next();
  return true;
}

/**
 * @param {string | number | null | undefined} joinedAtNs
 * @returns {string}
 */
export function directoryTime(joinedAtNs) {
  if (joinedAtNs === null || joinedAtNs === undefined || joinedAtNs === "") return "Unknown";
  const date = new Date(Number(joinedAtNs) / 1e6);
  return Number.isNaN(date.getTime()) ? "Unknown" : date.toLocaleString(undefined, { timeZoneName: "short" });
}

/**
 * @param {{ guild_id?: string | number | null, icon_hash?: string | null }} server
 * @returns {string | null}
 */
export function serverIconUrl(server) {
  return server.icon_hash
    ? `https://cdn.discordapp.com/icons/${server.guild_id}/${server.icon_hash}.png`
    : null;
}

/**
 * A server's Discord CDN icon (the icon hash /api/me already returns), or a
 * letter avatar when it has none or the image fails to load.
 *
 * @param {{ guild: { id?: string | number | null, icon?: string | null, name?: string | null }, size?: number }} props
 */
export function ServerIcon({ guild, size = 20 }) {
  const url = serverIconUrl({ guild_id: guild.id, icon_hash: guild.icon });
  /** @type {[string | null, React.Dispatch<React.SetStateAction<string | null>>]} */
  const [failed, setFailed] = useState(/** @type {string | null} */ (null));
  if (url && failed !== url) {
    return h("img", { className: "server-icon", src: url, alt: "", width: size, height: size, onError: () => setFailed(url) });
  }
  const initial = Array.from(String(guild.name || "").trim())[0] || "?";
  return h("span", { className: "server-icon server-icon-letter", "aria-hidden": "true" }, initial.toUpperCase());
}

/**
 * @param {{ status?: string | null }} props
 */
export function ServerEnrollmentMarker({ status }) {
  if (status !== "set_up" && status !== "pending") return null;
  const ready = status === "set_up";
  const label = ready ? "Set up" : "Enrollment pending";
  return h("span", { title: label, className: "server-enrollment-marker" },
    h(Icon, { name: ready ? "check-circle" : "clock", intent: ready ? "success" : "warning" }),
    h("span", { className: "sr-only" }, label),
  );
}

/**
 * @param {string} label
 * @param {React.ReactNode} body
 * @param {React.ReactNode} caption
 */
export function usageMetric(label, body, caption) {
  return h(
    "div",
    { className: "du-metric" },
    h("span", { className: "du-metric-label" }, label),
    body,
    h("span", { className: "du-metric-caption" }, caption),
  );
}

/**
 * @param {React.ReactNode} text
 */
export function resourceValue(text) {
  return text == null ? h("span", { className: "br-unavailable" }, UNAVAILABLE) : text;
}

/**
 * @param {string} label
 * @param {React.ReactNode} value
 * @param {React.ReactNode} caption
 * @param {React.ReactNode} [chart]
 */
export function resourceMetric(label, value, caption, chart) {
  return h(
    "div",
    { className: "du-metric br-metric" },
    h("span", { className: "du-metric-label" }, label),
    h("strong", { className: "br-value" }, resourceValue(value)),
    caption ? h("span", { className: "du-metric-caption" }, caption) : null,
    chart || null,
  );
}

/**
 * @param {Array<[string, React.ReactNode]>} rows
 */
export function resourceFacts(rows) {
  const known = rows.filter(([, value]) => value != null && value !== "");
  const unknown = rows.filter(([, value]) => value == null || value === "").map(([label]) => label);
  return [
    h("dl", { key: "facts", className: "du-facts" }, ...known.map(([label, value]) => h("div", { key: label }, h("dt", null, label), h("dd", null, value)))),
    unknown.length ? h("p", { key: "unknown", className: "du-unknown" }, `Unavailable: ${unknown.join(", ")}.`) : null,
  ];
}

/**
 * @param {Omit<React.ComponentProps<"div">, "title"> & {
 *   headerClassName?: string,
 *   eyebrow?: React.ReactNode,
 *   title?: React.ReactNode,
 *   titleProps?: React.ComponentProps<typeof Modal.Title> | null,
 *   titleExtra?: React.ReactNode,
 *   headerActions?: React.ReactNode,
 *   headerSub?: React.ReactNode,
 *   closeLabel?: string,
 *   bodyClassName?: string,
 *   footer?: React.ReactNode,
 *   footerClassName?: string,
 * }} props
 */
export function ModalDialogShell({
  className = "",
  headerClassName = "",
  eyebrow = null,
  title,
  titleProps = null,
  titleExtra = null,
  headerActions = null,
  headerSub = null,
  closeLabel = "Close",
  bodyClassName = "",
  footer = null,
  footerClassName = "",
  children,
  ...rest
}) {
  const working = useContext(BusyContext);
  return h(
    "div",
    { className: `sf-modal-shell ${className}`.trim(), ...rest },
    h(
      Modal.Header,
      { className: headerClassName || undefined },
      h(
        "div",
        { className: "sf-modal-header-main" },
        h(
          "div",
          { className: "sf-modal-title-group" },
          eyebrow ? h("span", { className: "eyebrow" }, eyebrow) : null,
          h(
            "div",
            { className: "sf-modal-title-row" },
            h(Modal.Title, titleProps || undefined, title),
            titleExtra,
          ),
        ),
        headerActions ? h("div", { className: "sf-modal-header-actions" }, headerActions) : null,
        h(Modal.CloseButton, { "aria-label": closeLabel, title: closeLabel, disabled: working }),
      ),
      headerSub,
    ),
    h("div", { className: `sf-modal-body ${bodyClassName}`.trim() }, children),
    footer ? h("footer", { className: `sf-modal-footer ${footerClassName}`.trim() }, footer) : null,
  );
}

/**
 * @param {React.ReactNode} title
 * @param {React.ReactNode} body
 * @param {React.ReactNode} [action]
 * @param {React.ComponentProps<typeof Paper>} [attrs]
 */
export function emptyPanel(title, body, action, attrs) {
  const { className, ...rest } = attrs || {};
  return h(
    SentinelCard,
    { className: className ? `sf-empty-panel ${className}` : "sf-empty-panel", ...rest },
    h("div", { className: "sf-empty-panel-copy" }, h("h2", {}, title), h("p", {}, body), action || null),
  );
}

export function ownerAccessRequired() {
  return emptyPanel("Owner access required", "This section is available only to the configured bot owner.");
}

/**
 * @param {React.ReactNode} title
 * @param {string} id
 * @param {React.ReactNode} body
 * @param {string} [className]
 * @param {React.ReactNode} [control]
 */
export function analyticsPanel(title, id, body, className = "", control = null) {
  return h(
    SentinelCard,
    { component: "section", className: className ? `an-panel ${className}` : "an-panel", "aria-labelledby": id },
    h("header", { className: "an-panel-header" }, h("h3", { className: "an-panel-title", id }, title), control),
    body,
  );
}

/**
 * @param {{ importLink?: string | null, title?: string } | null | undefined} badge
 */
export function memberImportLink(badge) {
  return badge?.importLink ? h("a", { className: "link", href: badge.importLink, title: badge.title }, "Import") : null;
}

/**
 * @param {React.ReactNode} label
 * @param {...React.ReactNode} children
 */
export function field(label, ...children) {
  return h(Field, { className: "fieldset field" }, h(Label, { className: "fieldset-legend" }, label), ...children);
}

/**
 * @param {unknown} event
 * @returns {string}
 */
export function eventLabel(event) {
  return String(event).replaceAll("_", " ").replace(/^./, (c) => c.toUpperCase());
}

/**
 * @param {string} event
 */
export function eventHeading(event) {
  return h(
    "div",
    { className: "event-heading" },
    h("h3", { className: "sf-card-title" }, eventLabel(event)),
    h("code", { className: "muted" }, event),
  );
}

/**
 * One header line per page (#590): the title, an optional muted detail and actions.
 *
 * @param {React.ReactNode} title
 * @param {React.ReactNode} [detail]
 * @param {...React.ReactNode} actions
 */
export function pageHeader(title, detail, ...actions) {
  return h(
    "header",
    { className: "page-header" },
    h("h2", {}, title),
    detail ? h("span", { className: "page-header-detail muted" }, detail) : null,
    actions.length ? h("div", { className: "page-header-actions" }, ...actions) : null,
  );
}

/**
 * Explanatory text behind a keyboard-focusable info button using Mantine Tooltip.
 * Hover, keyboard focus, pointer-over-content and Escape dismiss are handled by
 * Tooltip's shared WCAG 1.4.13 defaults in frontend/appearance.js.
 *
 * @param {string} label
 * @param {React.ReactNode | React.ReactNode[]} content
 */
export function helpTooltip(label, content) {
  // An array is one short idea per line (#620).
  const body = Array.isArray(content)
    ? h(React.Fragment, null, ...content.map((line, index) => h("span", { key: index, className: "tooltip-line" }, line)))
    : content;
  return h(
    Tooltip,
    { label: body },
    h(
      UnstyledButton,
      {
        type: "button",
        className: "tooltip-trigger",
        "aria-label": label,
      },
      h("span", { "aria-hidden": "true" }, "ⓘ"),
    ),
  );
}

/**
 * Short notes a moderator may want, collapsed by default (#620): one idea per line.
 *
 * @param {{ items: React.ReactNode[], summary?: string }} props
 */
export function GoodToKnow({ items, summary = "Good to know" }) {
  return h(
    "details",
    { className: "good-to-know" },
    h("summary", null, summary),
    h("ul", null, ...items.filter(Boolean).map((item, index) => h("li", { key: index }, item))),
  );
}

/**
 * Relative time, with the exact time on hover.
 *
 * @param {{ ms?: number | string | null }} props
 */
export function CaseTime({ ms }) {
  const date = memberInstant(ms);
  if (!date) return h("span", { className: "muted" }, "Time unknown");
  return h("time", { dateTime: date.toISOString(), title: memberTime(ms) }, usageAgeMs(Number(ms), Date.now()));
}

/**
 * A table cell with the exact time written below, because a hover text needs a mouse.
 *
 * @param {{ ms?: number | string | null }} props
 */
export function TimeCell({ ms }) {
  return h(
    Table.Td,
    { className: "muted" },
    h(CaseTime, { ms }),
    memberInstant(ms) ? h("small", { className: "time-exact" }, memberTime(ms)) : null,
  );
}

/**
 * @param {{ name?: string | null, large?: boolean }} props
 */
export function LetterAvatar({ name, large = false }) {
  return h(
    "span",
    { className: `case-avatar${large ? " case-avatar-lg" : ""}`, "aria-hidden": "true" },
    (Array.from(String(name || "?").trim())[0] || "?").toUpperCase(),
  );
}

/**
 * A person cell with nobody to name: the bot itself, or why no one is known.
 *
 * @param {{ text: string, bot?: boolean }} props
 */
export function NoPersonCell({ text, bot = false }) {
  return h(
    "div",
    { className: "ban-person" },
    h("span", { className: "case-avatar", "aria-hidden": "true" }, h(Icon, { name: bot ? "bot" : "users" })),
    bot ? h("strong", { className: "ban-person-name" }, text) : h("span", { className: "muted" }, text),
  );
}

/**
 * One label, color and icon per stored value. An unknown value keeps its own words.
 *
 * @param {{
 *   table: Partial<Record<string, { label: string, badge: string, icon: keyof typeof import("./icons.js").ICON_PATHS }>>,
 *   value: string | null | undefined,
 * }} props
 */
export function EntryBadge({ table, value }) {
  const known = caseEntry(table, value);
  return h(
    Badge,
    { component: "span", className: `badge case-badge${known?.badge ? ` ${known.badge}` : ""}` },
    known ? h(Icon, { name: known.icon }) : null,
    known ? known.label : String(value || "Unknown").replaceAll("_", " "),
  );
}

/**
 * @param {React.ComponentProps<typeof Table> & {
 *   headings: Array<string | React.ReactNode>,
 *   rowCount?: number,
 * }} props
 */
export function DataTable({
  headings,
  children,
  className,
  rowCount,
  striped = "even",
  highlightOnHover = false,
  stickyHeader = false,
  ...tableProps
}) {
  return h(
    Paper,
    {
      className: "table-scroll",
      tabIndex: 0,
      role: "region",
      "aria-label": "Scrollable data table",
    },
    h(
      Table,
      { striped, highlightOnHover, stickyHeader, className, "aria-rowcount": rowCount, ...tableProps },
      h(
        Table.Thead,
        null,
        h(
          Table.Tr,
          { "aria-rowindex": rowCount ? 1 : undefined },
          ...headings.map((heading) => (typeof heading === "string" ? h(Table.Th, { key: heading, scope: "col" }, heading) : heading)),
        ),
      ),
      h(Table.Tbody, null, ...React.Children.toArray(children)),
    ),
  );
}

/**
 * When a cached display read was last confirmed by the API.
 *
 * @param {{ result: { revalidating?: boolean, updatedAt?: number | null, refreshError?: { message?: string } | null } }} props
 */
export function LastUpdated({ result }) {
  const text = result.revalidating
    ? "Refreshing…"
    : result.updatedAt
      ? `Last updated ${new Date(result.updatedAt).toLocaleTimeString()}`
      : null;
  return h(React.Fragment, null,
    text ? h("span", { className: "muted last-updated", role: "status" }, text) : null,
    result.refreshError ? h("span", { className: "err", role: "alert" },
      `Refresh failed: ${result.refreshError.message}. Showing the last successful response (stale).`,
    ) : null,
  );
}

const TABLE_WINDOW_SIZE = 100;

/**
 * @template T
 * @typedef {{
 *   rows: readonly T[],
 *   renderRow: (row: T, index: number) => React.ReactElement<{ "aria-rowindex"?: number }>,
 *   canMove?: () => boolean | PromiseLike<boolean>,
 *   table: React.ComponentProps<typeof Table> & { headings: Array<string | React.ReactNode> },
 * }} TableWindowProps
 */

/**
 * @template T
 * @typedef {React.ComponentProps<typeof Table> & {
 *   headings: Array<string | React.ReactNode>,
 *   rows: readonly T[] | null | undefined,
 *   renderRow: (row: T, index: number) => React.ReactElement<{ "aria-rowindex"?: number }>,
 *   fallback?: React.ReactNode,
 *   canMove?: () => boolean | PromiseLike<boolean>,
 * }} PagedTableProps
 */

/**
 * @template T
 * @param {PagedTableProps<T>} props
 */
export function PagedTable({ rows, renderRow, fallback, canMove, ...table }) {
  if (rows && rows.length >= 500) {
    /** @type {React.ComponentType<TableWindowProps<T>>} */
    const WindowComponent = TableWindow;
    return h(WindowComponent, { rows, renderRow, canMove, table });
  }
  return h(DataTable, table, rows?.map(renderRow) ?? fallback);
}

/**
 * Typed wrapper around generic `PagedTable` so `React.createElement` preserves
 * the row type parameter `T` across `rows` and `renderRow`.
 *
 * @template T
 * @param {PagedTableProps<T>} props
 */
export function renderPagedTable(props) {
  /** @type {React.ComponentType<PagedTableProps<T>>} */
  const TableComponent = PagedTable;
  return h(TableComponent, props);
}

/**
 * @template T
 * @param {TableWindowProps<T>} props
 */
function TableWindow({ rows, renderRow, canMove = () => true, table }) {
  const [requestedOffset, setOffset] = useState(0);
  const lastOffset = Math.floor((rows.length - 1) / TABLE_WINDOW_SIZE) * TABLE_WINDOW_SIZE;
  const offset = Math.min(requestedOffset, lastOffset);
  const end = Math.min(offset + TABLE_WINDOW_SIZE, rows.length);
  // Keep the navigation buttons focusable at the ends of the table.
  /**
   * @param {string} label
   * @param {boolean} available
   * @param {number} next
   */
  const move = (label, available, next) => h(Button, {
    type: "button", size: "sm", variant: "default", "aria-disabled": !available,
    onClick: () => { if (available) afterAllowed(canMove(), () => setOffset(next)); },
  }, label);
  return h(React.Fragment, null,
    h("div", { className: "row list-pagination" },
      move("Previous rows", offset > 0, offset - TABLE_WINDOW_SIZE),
      move("Next rows", end < rows.length, end),
      h("span", { className: "muted", role: "status" },
        `Showing rows ${(offset + 1).toLocaleString()}–${end.toLocaleString()} of ${rows.length.toLocaleString()} on this page`,
      ),
    ),
    h(DataTable, { ...table, rowCount: rows.length + 1 },
      rows.slice(offset, end).map((row, i) =>
        React.cloneElement(renderRow(row, offset + i), { "aria-rowindex": offset + i + 2 }),
      ),
    ),
  );
}

/**
 * @param {{ data: string }} props
 */
export function AuditRawDetails({ data }) {
  const [open, setOpen] = useState(false);
  let raw;
  if (open) {
    try {
      raw = JSON.stringify(JSON.parse(data), null, 1);
    } catch (_) {
      raw = data;
    }
  }
  return h("details", {
    className: "audit-raw",
    onToggle: (/** @type {React.SyntheticEvent<HTMLDetailsElement>} */ event) => setOpen(event.currentTarget.open),
  }, h("summary", null, "Raw"), open ? h("pre", { className: "mono" }, raw) : null);
}

/**
 * Two lines until clicked; a long reason never stretches the row. A disclosure,
 * not a row action, so it is the text itself rather than an icon button.
 *
 * @param {{ text: React.ReactNode }} props
 */
export function BanReasonText({ text }) {
  const [open, setOpen] = useState(false);
  return h(
    "span",
    {
      role: "button",
      tabIndex: 0,
      className: `ban-reason${open ? " ban-reason-open" : ""}`,
      "aria-expanded": open,
      title: open ? "Show less" : "Show the whole reason",
      onClick: () => setOpen(!open),
      onKeyDown: (/** @type {React.KeyboardEvent<HTMLSpanElement>} */ event) => {
        if (event.key !== "Enter" && event.key !== " ") return;
        event.preventDefault();
        setOpen(!open);
      },
    },
    text,
  );
}

/**
 * @param {{
 *   title: string,
 *   children?: React.ReactNode,
 *   className?: string,
 * }} props
 */
export function ListCard({ title, children, className = "" }) {
  return h(
    SentinelCard,
    { component: "section", className: `list-card ${className}`.trim(), "aria-label": title },
    h("div", { className: "sf-card-body" }, h("h3", { className: "sf-card-title" }, title), children),
  );
}

/**
 * A page's short notes in their own card: below its table, or beside its lists.
 *
 * @param {{ notes: readonly React.ReactNode[], children?: React.ReactNode }} props
 */
export function NotesCard({ notes, children }) {
  return h(
    ListCard,
    { title: "Good to know" },
    children,
    h("ul", { className: "list-notes" }, ...notes.map((note, index) => h("li", { key: index }, note))),
  );
}
