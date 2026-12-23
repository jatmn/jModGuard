/**
 * Server role/channel/member name directory hook (useServerNames) and
 * reusable ID/name picker (IdPicker, ruleNamesHint, flushPendingIds).
 */
import React, { useContext, useEffect, useRef, useState } from "react";
import { apiErrorMessage } from "./api-client.js";
import { UnstyledButton } from "../tools/webui/mantine.js";
import { Icon } from "./icons.js";
import { SEARCH_DELAY_MS } from "./list-controls.js";
import { parseSnowflake } from "./snowflake.js";
import { useStore } from "./state.js";
import { DraftGroup, Field, Label } from "./ui-primitives.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").MediaPresetChannelKind} MediaPresetChannelKind
 * @typedef {import("./api-types.d.ts").MemberListResponseWire} MemberListResponseWire
 * @typedef {import("./api-types.d.ts").MemberProfileWire} MemberProfileWire
 * @typedef {import("./api-types.d.ts").MemberStatusFilter} MemberStatusFilter
 * @typedef {import("./api-types.d.ts").OnboardingTrapSetupWire} OnboardingTrapSetupWire
 * @typedef {import("./api-types.d.ts").ServerChannelKind} ServerChannelKind
 * @typedef {import("./api-types.d.ts").ServerChannelNameWire} ServerChannelNameWire
 * @typedef {import("./api-types.d.ts").ServerNamesResponseWire} ServerNamesResponseWire
 * @typedef {import("./api-types.d.ts").ServerRoleNameWire} ServerRoleNameWire
 */

/**
 * @typedef {{
 *   status: "loading" | "loaded" | "failed" | "unavailable",
 *   roles: readonly ServerRoleNameWire[],
 *   channels: readonly ServerChannelNameWire[],
 *   onboardingTrap?: OnboardingTrapSetupWire,
 *   mediaPresetChannelKinds?: readonly MediaPresetChannelKind[],
 *   users: Map<string, string>,
 * }} ServerNamesState
 */

/**
 * @typedef {(id: string, name: string) => void} RememberUserFn
 */

/**
 * @typedef {() => boolean} PendingIdFlushFn
 */

/**
 * @typedef {{
 *   component?: React.ElementType,
 *   type?: "button" | "submit" | "reset",
 *   className?: string,
 *   "aria-label"?: string,
 *   title?: string,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} PickerActionButtonProps
 */

/**
 * @typedef {{
 *   type?: string,
 *   value?: string,
 *   size?: string,
 *   "aria-label"?: string,
 *   placeholder?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLInputElement>) => void,
 *   onKeyDown?: (event: React.KeyboardEvent<HTMLInputElement>) => void,
 *   onBlur?: (event: React.FocusEvent<HTMLInputElement>) => void,
 * }} PickerFieldInputProps
 */

/**
 * @typedef {{
 *   size?: string,
 *   defaultValue?: string,
 *   disabled?: boolean,
 *   onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   children?: React.ReactNode,
 * }} PickerFieldSelectProps
 */

/**
 * @typedef {{
 *   drafts: Record<string, { value: unknown, group?: string | null }>,
 *   edits: "clean" | "dirty",
 * }} PickerUiSnapshot
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<PickerActionButtonProps>,
 *   FieldInput: React.ComponentType<PickerFieldInputProps>,
 *   FieldSelect: React.ComponentType<PickerFieldSelectProps>,
 *   api: (path: string, method?: string, body?: unknown, signal?: AbortSignal) => Promise<unknown>,
 *   apiRead: (path: string, signal?: AbortSignal) => Promise<unknown>,
 *   getGuildId: () => string,
 *   markDirty: () => void,
 *   toast: (message: string, kind?: "info" | "success" | "error") => void,
 *   ui: import("./state.js").StateStore<PickerUiSnapshot>,
 * }} IdPickerDeps
 */

/** @param {ServerRoleNameWire | null | undefined} role */
function roleColor(role) {
  return role?.color ? `#${Number(role.color).toString(16).padStart(6, "0")}` : null;
}

/**
 * @param {Pick<ServerNamesState, "status" | "roles" | "channels">} names
 * @returns {string | null}
 */
export function ruleNamesHint(names) {
  if (names.status === "unavailable") return "Global rules use IDs: names differ in every server.";
  if (names.status === "loaded" && !names.roles.length && !names.channels.length)
    return "Names appear once the bot next connects to this server. Paste IDs meanwhile.";
  if (names.status === "failed") return "Couldn't load names. Paste IDs instead.";
  return null;
}

/**
 * Bind useServerNames, IdPicker, and flushPendingIds to workspace runtime
 * helpers.
 *
 * @param {IdPickerDeps} deps
 */
export function createIdPicker(deps) {
  const {
    ActionButton,
    FieldInput,
    FieldSelect,
    api,
    apiRead,
    getGuildId,
    markDirty,
    toast,
    ui,
  } = deps;

  // Role and channel names come from the bot's latest snapshot of this server
  // (POST /api/guilds/{id}/server-names); user names from the Members directory.
  // Global rules have no server, so their pickers take IDs only.
  // Passing another `userIds` array looks up the users not yet asked about. An editor
  // changes its array in place, so its edits send no read. `readNames` is false when a
  // view shows no roles or channels.
  /**
   * @param {readonly string[]} userIds
   * @param {boolean} [readNames]
   * @returns {[ServerNamesState, RememberUserFn]}
   */
  function useServerNames(userIds, readNames = true) {
    const guildId = getGuildId();
    const live = Boolean(guildId) && guildId !== "0";
    const [names, setNames] = useState(
      /** @type {() => ServerNamesState} */ (() => ({
        status: live ? "loading" : "unavailable",
        roles: [],
        channels: [],
        mediaPresetChannelKinds: [],
        users: new Map(),
      })),
    );
    const askedUsers = useRef(/** @type {Set<string>} */ (new Set())).current;
    useEffect(() => {
      if (!live || !readNames) return undefined;
      const controller = new AbortController();
      /** @type {Promise<ServerNamesResponseWire | null | undefined>} */ (
        apiRead(`/api/guilds/${guildId}/server-names`, controller.signal)
      ).then(
        (data) =>
          setNames((current) => ({
            ...current,
            status: "loaded",
            roles: Array.isArray(data?.roles) ? data.roles : [],
            channels: Array.isArray(data?.channels) ? data.channels : [],
            onboardingTrap: data?.onboarding_trap,
            mediaPresetChannelKinds: Array.isArray(data?.media_preset_channel_kinds) ? data.media_preset_channel_kinds : [],
          })),
        () => {
          if (!controller.signal.aborted) setNames((current) => ({ ...current, status: "failed" }));
        },
      );
      return () => controller.abort();
    }, [guildId, readNames]);
    useEffect(() => {
      const ids = [...new Set(userIds)].filter((id) => !askedUsers.has(id));
      if (!live || !ids.length) return undefined;
      const controller = new AbortController();
      // The API names at most 25 users per request. A failure leaves the rest as IDs.
      const lookUp = async () => {
        while (ids.length) {
          const batch = ids.splice(0, 25);
          const data = /** @type {Record<string, string> | null | undefined} */ (
            await api(`/api/guilds/${guildId}/members/names`, "POST", { user_ids: batch }, controller.signal)
          );
          if (controller.signal.aborted || getGuildId() !== guildId) return;
          for (const id of batch) askedUsers.add(id);
          const labels = Object.entries(data ?? {});
          if (labels.length) {
            setNames((current) => ({ ...current, users: new Map([...labels, ...current.users]) }));
          }
        }
      };
      lookUp().catch(() => {});
      return () => controller.abort();
    }, [guildId, userIds]);
    /** @type {RememberUserFn} */
    const rememberUser = (id, name) =>
      setNames((current) => ({ ...current, users: new Map(current.users).set(id, name) }));
    return [names, rememberUser];
  }

  // A chip without `onRemove` only shows the name. `conflict` marks it as an error and says why.
  /**
   * @param {{
   *   kind: "role" | "channel" | "user",
   *   id: string,
   *   names: ServerNamesState,
   *   onRemove?: () => void,
   *   conflict?: string,
   * }} props
   */
  function PickerChip({ kind, id, names, onRemove, conflict }) {
    const role = kind === "role" ? names.roles.find((r) => r.id === id) : null;
    const channel = kind === "channel" ? names.channels.find((c) => c.id === id) : null;
    const user = kind === "user" ? names.users.get(id) : null;
    const known = role?.name ?? channel?.name ?? user;
    const text = known != null
      ? (kind === "role" ? `@${known}` : kind === "channel" ? `#${known}` : known)
      : `${kind === "role" ? "Role" : kind === "channel" ? "Channel" : "User"} ${id}`;
    const bg = roleColor(role);
    return h(
      "li",
      { className: `badge picker-chip${conflict ? " badge-error" : ""}`, title: conflict ? `${id}: ${conflict}` : id },
      kind === "role"
        ? h("span", { className: "role-dot", style: bg ? { background: bg } : undefined, "aria-hidden": "true" })
        : null,
      kind === "channel"
        ? h(Icon, conflict
            ? { name: "alert-triangle" }
            : { name: channel?.kind === "voice" || channel?.kind === "stage" ? "volume" : "hash", intent: "neutral" })
        : null,
      kind === "user"
        ? h("span", { className: "server-icon server-icon-letter", "aria-hidden": "true" }, (Array.from(String(known || "?"))[0] || "?").toUpperCase())
        : null,
      h("span", { className: "picker-chip-text" }, text),
      conflict ? h("span", { className: "sr-only" }, ` (${conflict})`) : null,
      onRemove && h(
        ActionButton,
        {
          component: UnstyledButton,
          type: "button",
          className: "picker-chip-remove",
          "aria-label": `Remove ${text}`,
          title: `Remove ${text}`,
          onClick: onRemove,
        },
        h(Icon, { name: "x-circle" }),
      ),
    );
  }

  // Chips for the chosen roles, channels or users, plus controls to add more: a
  // native select of names when the bot has shared them, a member search for
  // users, and an ID box (Enter adds IDs, mentions or links). A channel picker
  // restricted by type requires a choice from the snapshot. Other pickers also
  // accept IDs the snapshot lacks, such as threads. Save commits
  // or refuses text still in the box through `pending`, as the old ID fields did.
  // The box text is picker state, so it survives the box being replaced when
  // names arrive, and member results are kept with the query they answer.
  // `draft: false` is for filters: choosing a value changes the view, not unsaved settings.
  // `memberStatus` widens member search, e.g. to banned or departed case subjects.
  // `conflicts` are the chosen IDs that are also in the list labelled `conflictsWith`.
  // `postable` leaves out forum and media channels, where the bot can't post.
  // `textKey` keeps the box text as one of the page's drafts too, for a picker on a page.
  /**
   * @param {{
   *   kind: "role" | "channel" | "user",
   *   label: string,
   *   hint?: string,
   *   ids: string[],
   *   names: ServerNamesState,
   *   rememberUser?: RememberUserFn,
   *   onChange?: () => void,
   *   pending?: Set<PendingIdFlushFn>,
   *   single?: boolean,
   *   idLabel?: string,
   *   draft?: boolean,
   *   memberStatus?: MemberStatusFilter,
   *   channelKinds?: readonly MediaPresetChannelKind[] | null,
   *   conflicts?: readonly string[],
   *   conflictsWith?: string,
   *   postable?: boolean,
   *   textKey?: string,
   * }} props
   */
  function IdPicker({
    kind,
    label,
    hint,
    ids,
    names,
    rememberUser,
    onChange,
    pending,
    single = false,
    idLabel,
    draft = true,
    memberStatus = "current",
    channelKinds = null,
    conflicts = [],
    conflictsWith = "",
    postable = false,
    textKey = "",
  }) {
    const [, bump] = useState(0);
    const [ownText, setOwnText] = useState("");
    const textDraft = useDraftIds(textKey, []);
    const text = textKey ? (textDraft.ids[0] ?? "") : ownText;
    /** @param {string} value */
    const setText = (value) => {
      if (!textKey) return setOwnText(value);
      textDraft.ids[0] = value;
      textDraft.onChange();
    };
    /** @typedef {{ query: string, members: readonly MemberProfileWire[], error?: string }} MemberSearchResult */
    const [found, setFound] = useState(/** @type {MemberSearchResult | null} */ (null));
    const [error, setError] = useState("");
    const searchAbort = useRef(/** @type {AbortController | null} */ (null));
    const searchTimer = useRef(/** @type {ReturnType<typeof setTimeout> | null} */ (null));
    const flushRef = useRef(/** @type {PendingIdFlushFn} */ (() => true));
    // Only results for the text now in the box can be chosen.
    const results = found && found.query === text.trim() ? found.members : null;
    const searchError = results && found ? found.error : null;
    /** @param {readonly string[]} next */
    const update = (next) => {
      ids.splice(0, ids.length, ...next);
      if (draft) markDirty();
      bump((n) => n + 1);
      onChange?.();
    };
    /** @param {string} id */
    const add = (id) => {
      if (!id || ids.includes(id)) return;
      // A single choice replaces the text too, or saving would put that text's ID back.
      if (single) {
        setError("");
        setText("");
      }
      update(single ? [id] : [...ids, id]);
    };
    // Stop a search still waiting for typing to settle or still in flight.
    const cancelSearch = () => {
      if (searchTimer.current !== null) clearTimeout(searchTimer.current);
      searchTimer.current = null;
      searchAbort.current?.abort();
    };
    const addTyped = () => {
      const raw = text.trim();
      if (!raw) return true;
      /** @type {string[]} */
      const typed = [];
      // A pasted list may be one ID per line, which the box turns into spaces.
      for (const part of raw.split(/[,\s]+/).filter(Boolean)) {
        const parsed = parseSnowflake(part, kind);
        if (!parsed) {
          setError(
            kind === "user" && names.status !== "unavailable"
              ? "Pick a matching member, or enter IDs as digits or mentions."
              : "Enter IDs as digits, mentions or links.",
          );
          return false;
        }
        typed.push(parsed);
      }
      setError("");
      setText("");
      if (single) {
        const last = typed.at(-1);
        if (last) update([last]);
      } else {
        const next = [...ids];
        // A short list is cheaper to scan than to copy into a set.
        const seen = ids.length + typed.length > 32 ? new Set(ids) : null;
        for (const id of typed) {
          if (seen ? seen.has(id) : next.includes(id)) continue;
          next.push(id);
          seen?.add(id);
        }
        update(next);
      }
      return true;
    };
    /** @param {MemberProfileWire} member */
    const choose = (member) => {
      rememberUser?.(member.user_id, member.display_name);
      add(member.user_id);
      setText("");
    };
    const roleOptions = kind === "role" ? names.roles.filter((r) => r.id !== getGuildId()) : [];
    const channelOptions =
      kind === "channel"
        ? names.channels.filter((c) =>
            channelKinds
              ? /** @type {readonly ServerChannelKind[]} */ (channelKinds).includes(c.kind)
              : c.kind !== "category" && !(postable && (c.kind === "forum" || c.kind === "media")),
          )
        : [];
    const optionCount = kind === "role" ? roleOptions.length : channelOptions.length;
    const useSelect = channelKinds !== null || (kind !== "user" && names.status === "loaded" && optionCount > 0);
    const noun = kind === "role" ? "role" : kind === "channel" ? "channel" : "member";
    // Names wait for typing to settle, as list search does, so one name sends one read.
    /** @param {string} value */
    const search = (value) => {
      const q = value.trim();
      if (kind !== "user" || names.status === "unavailable" || !q || parseSnowflake(q)) {
        setFound(null);
        return;
      }
      const guildId = getGuildId();
      searchTimer.current = setTimeout(() => {
        searchTimer.current = null;
        if (getGuildId() === guildId) void readMembers(guildId, q);
      }, SEARCH_DELAY_MS);
    };
    /**
     * @param {string} guildId
     * @param {string} q
     */
    const readMembers = async (guildId, q) => {
      const controller = new AbortController();
      searchAbort.current = controller;
      try {
        const page = /** @type {MemberListResponseWire | null | undefined} */ (
          await apiRead(
            `/api/guilds/${guildId}/members?${new URLSearchParams({ q, limit: "8", status: memberStatus })}`,
            controller.signal,
          )
        );
        if (searchAbort.current === controller && !controller.signal.aborted) {
          setFound({ query: q, members: Array.isArray(page?.members) ? page.members : [] });
        }
      } catch (err) {
        // A failed search is not an empty one: say why, so an ID can be pasted instead.
        if (searchAbort.current === controller && !controller.signal.aborted) {
          const detail = apiErrorMessage(err) || err;
          setFound({ query: q, members: [], error: String(detail).replace(/[.\s]+$/, "") });
        }
      }
    };
    // The search follows the box, so text put back after the page is rebuilt is searched too.
    useEffect(() => {
      search(text);
      return cancelSearch;
    }, [text]);
    flushRef.current = addTyped;
    useEffect(() => {
      if (!pending) return undefined;
      /** @type {PendingIdFlushFn} */
      const flush = () => flushRef.current();
      pending.add(flush);
      return () => {
        pending.delete(flush);
      };
    }, [pending]);
    /** @param {boolean} labelled */
    const textBox = (labelled) =>
      h(FieldInput, {
        type: "text",
        value: text,
        size: "sm",
        "aria-label": labelled ? undefined : idLabel || `Add a ${noun} by ID`,
        placeholder:
          kind === "user" && names.status !== "unavailable"
            ? "Search members by name, or paste an ID"
            : labelled
              ? `Paste a ${noun} ID${kind === "channel" ? ", #mention or link" : " or @mention"}`
              : "Or paste an ID",
        onChange: (e) => {
          setText(e.target.value);
          setError("");
        },
        onKeyDown: (e) => {
          // Enter that confirms an input method candidate belongs to the input method.
          if (e.key !== "Enter" || e.nativeEvent.isComposing) return;
          e.preventDefault();
          const singleMatch = results?.length === 1 ? results[0] : undefined;
          if (singleMatch && !parseSnowflake(text)) {
            choose(singleMatch);
            return;
          }
          // A name still waiting for typing to settle is searched now, not rejected as an ID.
          if (searchTimer.current && text.split(/[,\s]+/).some((part) => part && !parseSnowflake(part))) {
            cancelSearch();
            void readMembers(getGuildId(), text.trim());
            return;
          }
          addTyped();
        },
        onBlur: () => {
          if (parseSnowflake(text)) addTyped();
        },
      });
    /** @type {Map<string, ServerChannelNameWire[]>} */
    const channelGroups = new Map();
    if (kind === "channel") {
      /** @type {Map<string, string>} */
      const categories = new Map();
      for (const channel of names.channels) {
        if (channel.kind === "category") categories.set(channel.id, channel.name);
      }
      for (const channel of channelOptions) {
        const group = channel.parent_id ? (categories.get(channel.parent_id) ?? "") : "";
        const members = channelGroups.get(group);
        if (members) members.push(channel);
        else channelGroups.set(group, [channel]);
      }
    }
    /** @param {{ readonly id: string, readonly name: string }} item */
    const optionFor = (item) =>
      h(
        "option",
        { key: item.id, value: item.id, disabled: ids.includes(item.id) },
        kind === "role" ? `@${item.name}` : `#${item.name}`,
      );
    return h(
      "div",
      { className: "field id-picker", "data-no-draft": textKey ? true : undefined },
      h(
        Field,
        { className: "fieldset" },
        h(Label, { className: "fieldset-legend" }, label),
        useSelect
          ? h(
              FieldSelect,
              {
                size: "sm",
                defaultValue: "",
                disabled: channelKinds !== null && optionCount === 0,
                onChange: (e) => {
                  add(e.target.value);
                  e.target.value = "";
                },
              },
              h("option", { value: "" }, single ? `Choose a ${noun}…` : `Add a ${noun}…`),
              kind === "role"
                ? roleOptions.map(optionFor)
                : Array.from(channelGroups, ([name, members]) =>
                    name
                      ? h("optgroup", { key: name, label: name }, members.map(optionFor))
                      : members.map(optionFor),
                  ),
            )
          : textBox(true),
      ),
      useSelect && channelKinds === null ? textBox(false) : null,
      results
        ? h(
            "ul",
            { className: "menu picker-results", "aria-label": `Matching ${noun}s` },
            results.length
              ? results.map((member) =>
                  h(
                    "li",
                    { key: member.user_id },
                    h(
                      ActionButton,
                      { component: UnstyledButton, type: "button", onClick: () => choose(member) },
                      member.display_name,
                      h("span", { className: "muted" }, member.user_id),
                    ),
                  ),
                )
              : searchError
                ? h("li", { className: "err", role: "alert" }, `Couldn't search members: ${searchError}. Paste their ID instead.`)
                : h("li", { className: "muted" }, "No matching members."),
          )
        : null,
      error ? h("p", { className: "err", role: "alert" }, error) : null,
      ids.length
        ? h(
            "ul",
            { className: "picker-chips", "aria-label": label },
            ids.map((id) =>
              h(PickerChip, {
                key: id,
                kind,
                id,
                names,
                onRemove: () => update(ids.filter((other) => other !== id)),
                conflict: conflicts.includes(id) ? `also in ${conflictsWith}` : "",
              }),
            ),
          )
        : null,
      hint ? h("p", { className: "field-help" }, hint) : null,
    );
  }

  // Chosen IDs kept as one of the page's drafts, so they survive a refresh and the
  // save of another card. Pass the result to an IdPicker with `draft: false`.
  /**
   * @param {string} draftKey
   * @param {readonly string[]} saved
   * @returns {{ ids: string[], onChange: () => void }}
   */
  function useDraftIds(draftKey, saved) {
    const group = useContext(DraftGroup);
    const draft = useStore(ui, ({ drafts }) => /** @type {readonly string[] | undefined} */ (drafts[draftKey]?.value));
    const ids = [...(draft ?? saved)];
    return {
      ids,
      onChange: () => {
        const drafts = { ...ui.getSnapshot().drafts };
        // The lists are sets: taking one out and putting it back is no change.
        if ([...ids].sort().join() === [...saved].sort().join()) delete drafts[draftKey];
        else drafts[draftKey] = { value: [...ids], group };
        ui.set({ drafts, edits: Object.keys(drafts).length > 0 ? "dirty" : "clean" });
      },
    };
  }

  // Text still in an ID box when Save is pressed is added, or the save stops with
  // an error, so nothing typed is lost silently.
  /** @param {Set<PendingIdFlushFn>} pending */
  function flushPendingIds(pending) {
    const ok = [...pending].map((flush) => flush()).every(Boolean);
    if (!ok) toast("Fix the ID fields marked in red before saving.", "error");
    return ok;
  }

  return { useServerNames, IdPicker, PickerChip, flushPendingIds, useDraftIds };
}
