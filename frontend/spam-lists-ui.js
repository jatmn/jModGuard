/**
 * Spam-list tabs: Badwords (tabBadwords), Known spam (tabKnownSpam), and
 * Known-bad images (tabKnownBadImages), plus their shared RuleStatusCard and
 * ListTable components.
 */
import React, { useRef, useState } from "react";
import { Badge, Table } from "../tools/webui/mantine.js";
import {
  RULE_TRIGGERS,
  ruleOutcomeFor,
  ruleSummaryText,
  spamConfigured,
  spamRule,
  spamRuleBan,
} from "./rule-model.js";
import { useStore } from "./state.js";
import {
  DataTable,
  DraftCard,
  GoodToKnow,
  ListCard,
  SentinelCard,
  field,
  pageHeader,
} from "./ui-primitives.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").BadwordViewWire} BadwordViewWire
 * @typedef {import("./api-types.d.ts").GuildConfigResponseWire} GuildConfigResponseWire
 * @typedef {import("./api-types.d.ts").KnownBadImageWire} KnownBadImageWire
 * @typedef {import("./api-types.d.ts").KnownSpamEntryWire} KnownSpamEntryWire
 * @typedef {import("./api-types.d.ts").RuleConfigRowWire} RuleConfigRowWire
 * @typedef {import("./api-types.d.ts").RuleDefWire} RuleDefWire
 * @typedef {import("./api-types.d.ts").TestBadwordsResponseWire} TestBadwordsResponseWire
 */

/**
 * @typedef {{
 *   readonly value: unknown,
 *   readonly group?: string | null,
 *   readonly error?: string,
 * }} DraftEntry
 */

/**
 * @typedef {{
 *   drafts: Record<string, DraftEntry>,
 *   draftBaselines: Record<string, unknown>,
 * }} SpamListsUiSnapshot
 */

/**
 * @typedef {{
 *   title?: string,
 *   confirmLabel?: string,
 *   cancelLabel?: string,
 *   destructive?: boolean,
 * }} ConfirmActionOptions
 */

/**
 * @typedef {{
 *   variant?: string,
 *   size?: string,
 *   disabled?: boolean,
 *   savedFields?: readonly string[],
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} SpamListsActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof import("./icons.js").ACTION_ICONS,
 *   label: string,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} SpamListsIconButtonProps
 */

/**
 * @typedef {{
 *   ref?: React.Ref<HTMLInputElement>,
 *   draftKey?: string,
 *   className?: string,
 *   type?: string,
 *   value?: string,
 *   maxLength?: number,
 *   placeholder?: string,
 *   "aria-label"?: string,
 *   "data-search"?: boolean,
 *   "data-note"?: boolean,
 *   "data-url"?: boolean,
 *   "data-hash"?: boolean,
 *   onChange?: (event: React.ChangeEvent<HTMLInputElement>) => void,
 * }} SpamListsFieldInputProps
 */

/**
 * @typedef {{
 *   ref?: React.Ref<HTMLTextAreaElement>,
 *   draftKey?: string,
 *   rows?: number,
 *   maxLength?: number,
 *   placeholder?: string,
 *   "aria-label"?: string,
 * }} SpamListsFieldTextareaProps
 */

/**
 * @typedef {{
 *   draftKey?: string,
 *   defaultValue?: string,
 *   value?: string,
 *   "aria-label"?: string,
 *   "data-no-draft"?: boolean,
 *   onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   children?: React.ReactNode,
 * }} SpamListsFieldSelectProps
 */

/**
 * @typedef {{
 *   title: string,
 *   enabled: boolean,
 *   dryRun: boolean,
 *   disabled?: boolean,
 *   onEnabled: (on: boolean) => void,
 *   onDryRun: (on: boolean) => void,
 * }} RuleEditorHeaderProps
 */

/**
 * @typedef {{
 *   text: string,
 * }} RuleSummaryProps
 */

/**
 * @template T
 * @typedef {{
 *   readonly key: string,
 *   readonly label: string,
 *   readonly all: string,
 *   readonly options: readonly (readonly [string, string])[],
 *   readonly value: (row: T) => string,
 * }} ListTableFilter
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<SpamListsActionButtonProps>,
 *   FieldInput: React.ComponentType<SpamListsFieldInputProps>,
 *   FieldSelect: React.ComponentType<SpamListsFieldSelectProps>,
 *   FieldTextarea: React.ComponentType<SpamListsFieldTextareaProps>,
 *   IconButton: React.ComponentType<SpamListsIconButtonProps>,
 *   RuleEditorHeader: React.ComponentType<RuleEditorHeaderProps>,
 *   RuleSummary: React.ComponentType<RuleSummaryProps>,
 *   api: (path: string, method?: string, body?: unknown) => Promise<unknown>,
 *   canEditSettings: () => boolean,
 *   confirmAction: (message: string, options?: ConfirmActionOptions) => Promise<boolean>,
 *   currentDrafts: () => Record<string, DraftEntry>,
 *   editRule: (record: RuleConfigRowWire) => void,
 *   getConfig: () => Pick<GuildConfigResponseWire, "enrollment_id" | "rules" | "badwords" | "known_spam" | "known_bad_images">,
 *   getGuildId: () => string,
 *   getTab: () => string,
 *   handleEvent: (work: () => unknown, event?: unknown) => Promise<void>,
 *   isBotOwner: () => boolean,
 *   reloadAfter: <T>(work: () => Promise<T>, onSuccess?: (res: T) => void, capturedGuild?: string) => Promise<void>,
 *   saveRuleToggle: (record: RuleConfigRowWire, patch: { enabled?: boolean, dry_run?: boolean }) => Promise<void>,
 *   scopeSelect: (
 *     ref: React.Ref<HTMLSelectElement>,
 *     guildLabel?: string,
 *     globalLabel?: string,
 *     allowGlobal?: boolean,
 *     draftKey?: string,
 *     onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   ) => React.ReactElement,
 *   toast: (message: string, kind?: "info" | "success" | "error") => void,
 *   ui: import("./state.js").StateStore<SpamListsUiSnapshot>,
 * }} SpamListsDeps
 */

/** @type {ListTableFilter<{ readonly guild_id: string }>} */
const SCOPE_FILTER = {
  key: "scope",
  label: "Filter by scope",
  all: "All scopes",
  options: [
    ["guild", "This server"],
    ["global", "Global"],
  ],
  value: (row) => (String(row.guild_id) === "0" ? "global" : "guild"),
};

/** @param {{ readonly guild_id: string }} row */
function scopeName(row) {
  return String(row.guild_id) === "0" ? "Global" : "This server";
}

// Badwords splits a words paste on commas and new lines (jmodguard::normalize::badword_patterns).
const BADWORD_MAX_ENTRIES = 32;
/** @type {readonly (readonly [string, string])[]} */
const BADWORD_AUTO_HANDLED = [
  ["Upper and lower case", "SCAM, Scam and scam all match."],
  ["Accents", "Letters with accents match their plain letter."],
  ["Hidden characters", "Invisible zero-width characters are ignored."],
  ["Spacing", "Letters split up with spaces still match."],
  ["Leetspeak", "Common swaps like 5c4m for scam still match."],
  ["Whole words", "A word only matches on its own, not inside a longer word."],
];
/** @type {Record<string, string>} */
const BADWORD_MATCH_SOURCES = { saved: "Saved list", draft: "Draft above" };

const STOCKS_SPAM_EXAMPLE = "📈 **Looking for a community focused on stocks and trading?**\n\nJoin our growing community to learn from experienced investors, share market insights, discuss stock ideas, and exchange trading strategies.\nNo spam or aggressive promotion—just practical market discussions.\nWe welcome active investors and value your thoughts and feedback.\n👇 Interested? Join us here:";
const AI_SPAM_EXAMPLE = "I used to work as Full Stack AI developer at several software companies but I’m currently available and working remotely because my last contract ended. Right now I am resting at home. If you have any AI projects or need support, I’d be happy to help, just reach out.";

// The row under an add form: the note on the left, the primary Add on the right.
/** @param {{ children?: React.ReactNode }} props */
function ListFormSubmit({ children }) {
  return h("div", { className: "list-form-submit" }, children);
}

// Shown only after a test: the tested text, then each entry that matched it.
/** @param {{ result: TestBadwordsResponseWire & { sample: string } }} props */
function BadwordTestResult({ result }) {
  return h(
    "div",
    { className: "tester-result", role: "status" },
    h(
      "p",
      { className: "tester-result-title" },
      result.matched ? `“${result.sample}” matched:` : `“${result.sample}” didn't match the saved list or draft.`,
    ),
    result.matched
      ? h(
          "ul",
          { className: "tester-matches" },
          ...result.matches.map((match, index) =>
            h(
              "li",
              { key: index },
              h("span", { className: "mono" }, match.label),
              h(Badge, { component: "span", className: "badge" }, BADWORD_MATCH_SOURCES[match.source] || match.source),
            ),
          ),
        )
      : null,
    result.invalid_patterns
      ? h("p", { className: "field-help" }, `Skipped ${result.invalid_patterns} invalid saved patterns.`)
      : null,
  );
}

// The toggles here run the whole Exact image spam rule, so the summary names both of its
// triggers: a listed image, and the same images posted across channels.
/** @param {RuleDefWire} rule */
function knownBadTrigger(rule) {
  /** @type {Record<string, string>} */
  const shown = {};
  const params = /** @type {Record<string, unknown> | undefined} */ (rule.params);
  for (const f of RULE_TRIGGERS.attachment_flood.fields ?? []) {
    shown[f.key] = String(params?.[f.key] ?? f.fallback);
  }
  return `When someone posts a listed image, or ${RULE_TRIGGERS.attachment_flood.phrase(shown).replace(/^When someone /, "")}`;
}

/**
 * Bind Badwords, Known spam, and Known-bad images tabs to workspace runtime
 * helpers.
 *
 * @param {SpamListsDeps} deps
 */
export function createSpamListTabs(deps) {
  const {
    ActionButton,
    FieldInput,
    FieldSelect,
    FieldTextarea,
    IconButton,
    RuleEditorHeader,
    RuleSummary,
    api,
    canEditSettings,
    confirmAction,
    currentDrafts,
    editRule,
    getConfig,
    getGuildId,
    getTab,
    handleEvent,
    isBotOwner,
    reloadAfter,
    saveRuleToggle,
    scopeSelect,
    toast,
    ui,
  } = deps;

  // Status header: Enabled and Dry-run toggles, the rule summary in the editor's
  // words, and the editor for actions and exemptions.
  /** @param {{ record: RuleConfigRowWire | undefined, trigger: string }} props */
  function RuleStatusCard({ record, trigger }) {
    // Remount the toggles after every save attempt so they show the saved state.
    const [attempt, setAttempt] = useState(0);
    if (!record) return null;
    const rule = record.effective;
    const inactive = spamRule(record.rule_id) && !spamConfigured(record.rule_id, rule);
    /** @param {"enabled" | "dry_run"} key */
    const toggle = (key) => (/** @type {boolean} */ on) =>
      handleEvent(async () => {
        try {
          await saveRuleToggle(record, { [key]: on });
        } finally {
          setAttempt((value) => value + 1);
        }
      }, null);
    return h(
      SentinelCard,
      { component: "section", className: "list-card list-status", "aria-label": "Rule status", "data-no-draft": true },
      h(
        "div",
        { className: "sf-card-body" },
        canEditSettings()
          ? h(RuleEditorHeader, {
              key: attempt,
              title: record.name,
              enabled: rule.enabled,
              dryRun: rule.dry_run,
              disabled: inactive,
              onEnabled: toggle("enabled"),
              onDryRun: toggle("dry_run"),
            })
          : h("h3", { className: "sf-card-title" }, record.name),
        h(RuleSummary, {
          text: inactive
            ? `${record.name} is inactive. Open it to convert it.`
            : ruleSummaryText(trigger, ruleOutcomeFor(record.rule_id, rule, spamRuleBan(rule)), rule.enabled, rule.dry_run),
        }),
        h(
          "div",
          { className: "list-status-actions" },
          record.guild_override
            ? h(Badge, { component: "span", className: "badge override-tag" }, "server override")
            : record.global
              ? h(Badge, { component: "span", className: "badge badge-primary scope-tag" }, "global")
              : null,
          canEditSettings() && h(ActionButton, { variant: "default", onClick: () => editRule(record) }, "Edit actions & exemptions"),
        ),
      ),
    );
  }

  // The list as a table. Search and filters appear once it has items.
  /**
   * @template T
   * @param {{
   *   title: string,
   *   rows: readonly T[],
   *   headings: readonly string[],
   *   renderRow: (row: T) => React.ReactNode,
   *   searchText: (row: T) => string,
   *   searchLabel: string,
   *   filters?: readonly ListTableFilter<T>[],
   *   empty: string,
   * }} props
   */
  function ListTable({ title, rows, headings, renderRow, searchText, searchLabel, filters = [], empty }) {
    const [query, setQuery] = useState("");
    const [picked, setPicked] = useState(/** @type {Record<string, string>} */ ({}));
    const needle = query.trim().toLowerCase();
    const shown = rows.filter(
      (row) =>
        (!needle || searchText(row).toLowerCase().includes(needle)) &&
        filters.every((filter) => !picked[filter.key] || filter.value(row) === picked[filter.key]),
    );
    return h(
      ListCard,
      { title: `${title} (${rows.length})`, className: "list-table" },
      rows.length
        ? h(
            "div",
            { className: "list-toolbar", "data-no-draft": true },
            h(FieldInput, {
              type: "search",
              "data-search": true,
              "aria-label": searchLabel,
              placeholder: searchLabel,
              value: query,
              onChange: (event) => setQuery(event.target.value),
            }),
            ...filters.map((filter) =>
              h(
                FieldSelect,
                {
                  key: filter.key,
                  "aria-label": filter.label,
                  value: picked[filter.key] || "",
                  onChange: (event) => setPicked({ ...picked, [filter.key]: event.target.value }),
                },
                h("option", { value: "" }, filter.all),
                ...filter.options.map(([value, label]) => h("option", { key: value, value }, label)),
              ),
            ),
          )
        : null,
      rows.length
        ? h(
            DataTable,
            { headings: [...headings] },
            shown.length
              ? shown.map(renderRow)
              : h(Table.Tr, null, h(Table.Td, { colSpan: headings.length, className: "muted" }, "Nothing matches the search.")),
          )
        : h("p", { className: "muted" }, empty),
    );
  }

  function badwordsRule() {
    return (getConfig().rules || []).find((rule) => rule.rule_id === "badword");
  }

  /** @param {{ mode: string }} props */
  function BadwordEntryCount({ mode }) {
    const pattern = useStore(ui, ({ drafts }) => String(drafts["badwords:pattern"]?.value ?? ""));
    const entryCount = pattern.split(/[,\n\r]/).filter((entry) => entry.trim()).length;
    return h(
      "p",
      { className: "field-help entry-count", "aria-live": "polite" },
      mode === "regex" ? "One pattern, up to 512 bytes." : `${entryCount}/${BADWORD_MAX_ENTRIES} entries`,
    );
  }

  function tabBadwords() {
    const words = getConfig().badwords;
    const mode = useStore(ui, ({ drafts }) => String(drafts["badwords:mode"]?.value || "words"));
    const testerOpen = useStore(ui, ({ draftBaselines }) => Boolean(draftBaselines["badwords:tester-open"]));
    const patternRef = useRef(/** @type {HTMLTextAreaElement | null} */ (null));
    const noteRef = useRef(/** @type {HTMLInputElement | null} */ (null));
    const scopeRef = useRef(/** @type {HTMLSelectElement | null} */ (null));
    const sampleRef = useRef(/** @type {HTMLInputElement | null} */ (null));
    const [result, setResult] = useState(
      /** @type {(TestBadwordsResponseWire & { sample: string }) | null} */ (null),
    );

    return h(
      "div",
      { className: "list-page" },
      pageHeader("Badwords (bypass-resistant)", "Block words and phrases in your server's messages."),
      h(
        "ul",
        { className: "tag-group", "aria-label": "Words and phrases handle automatically" },
        h("li", { className: "muted" }, "Words and phrases handle automatically:"),
        ...BADWORD_AUTO_HANDLED.map(([label, title]) =>
          h("li", { key: label, className: "badge", title }, label),
        ),
      ),
      h(GoodToKnow, {
        items: [
          isBotOwner()
            ? "Global entries apply to every server."
            : "Global entries apply to every server. Only the bot owner can change them.",
        ],
      }),
      h(RuleStatusCard, { record: badwordsRule(), trigger: RULE_TRIGGERS.badword.phrase({}) }),
      canEditSettings() && h(
        DraftCard,
        { group: "badwords", className: "list-card list-add" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Add words"),
          h(
            "div",
            { className: "list-form-row" },
            field(
              "Entry type",
              h(
                FieldSelect,
                { draftKey: "badwords:mode", defaultValue: "words" },
                h("option", { value: "words" }, "Words or phrases"),
                h("option", { value: "regex" }, "Advanced regex"),
              ),
            ),
            field("Applies to", scopeSelect(scopeRef, "This server", "Global", true, "badwords:scope")),
          ),
          h(
            "div",
            { className: "list-entry" },
            h(FieldTextarea, {
              ref: patternRef,
              draftKey: "badwords:pattern",
              rows: 3,
              maxLength: mode === "regex" ? 512 : 4096,
              "aria-label": mode === "regex" ? "Advanced regex pattern" : "Words or phrases",
              placeholder: mode === "regex" ? "Advanced regex, e.g. (scam|pump and dump)" : "Words or phrases, separated by commas or newlines",
            }),
            h(
              "p",
              { className: "field-help entry-help" },
              mode === "regex"
                ? "Checked as written and as a lowercase copy with disguises removed. Add \\b for whole words."
                : "Matches whole words and catches common disguises.",
            ),
            h(BadwordEntryCount, { mode }),
          ),
          h(
            ListFormSubmit,
            null,
            field(
              "Note (optional)",
              h(FieldInput, { ref: noteRef, draftKey: "badwords:note", type: "text", "data-note": true }),
            ),
            h(
              ActionButton,
              {
                variant: "filled",
                onClick: async () => {
                  const patternEl = patternRef.current;
                  const scopeEl = scopeRef.current;
                  const noteEl = noteRef.current;
                  if (!patternEl || !scopeEl || !noteEl) return;
                  if (!patternEl.value.trim()) {
                    toast("Enter words, phrases or an advanced regex", "error");
                    return;
                  }
                  await reloadAfter(
                    () => api(`/api/guilds/${getGuildId()}/badwords`, "POST", {
                      scope: scopeEl.value,
                      [mode === "regex" ? "pattern" : "words"]: patternEl.value.trim(),
                      note: noteEl.value || null,
                    }),
                    () => toast("Badwords saved", "success"),
                  );
                },
              },
              "Add",
            ),
          ),
        ),
      ),
      h(/** @type {typeof ListTable<BadwordViewWire>} */ (ListTable), {
        title: "Words and patterns",
        rows: words,
        headings: ["Entry", "Type", "Scope", "Note", "Actions"],
        searchText: (w) => `${w.word || w.pattern} ${w.note || ""}`,
        searchLabel: "Search entries and notes",
        filters: [
          {
            key: "type",
            label: "Filter by type",
            all: "All types",
            options: [["word", "Word or phrase"], ["regex", "Advanced regex"]],
            value: (w) => (w.word ? "word" : "regex"),
          },
          SCOPE_FILTER,
        ],
        empty: "No words yet. Add some above, for example: scam, free nitro",
        renderRow: (w) => {
          const canDelete = String(w.guild_id) !== "0" || isBotOwner();
          return h(
            Table.Tr,
            { key: w.id },
            h(
              Table.Td,
              { className: "list-entry-cell" },
              h("span", { className: "mono" }, w.word || w.pattern),
              w.valid === false
                ? h(
                    Badge,
                    { component: "span", className: "badge badge-error", title: w.error || "failed compile limits" },
                    "not enforced",
                  )
                : null,
            ),
            h(Table.Td, {}, w.word ? "Word or phrase" : "Advanced regex"),
            h(Table.Td, {}, scopeName(w)),
            h(Table.Td, { className: "muted" }, w.note || "—"),
            h(
              Table.Td,
              {},
              canEditSettings() && (canDelete
                ? h(IconButton, {
                    action: "remove",
                    label: "Remove",
                    onClick: async () => {
                      await reloadAfter(
                        () => api(`/api/guilds/${getGuildId()}/badwords/${w.id}`, "DELETE"),
                        () => toast("Removed", "success"),
                      );
                    },
                  })
                : h("span", { className: "muted" }, "Owner only")),
            ),
          );
        },
      }),
      canEditSettings() && h(
        DraftCard,
        {
          group: "badwords-test",
          component: "details",
          className: "list-card list-extra",
          // Open stays open after the remount each save makes; it resets on leaving the page.
          open: testerOpen,
          onToggle: (event) => {
            const open = Boolean("open" in event.currentTarget && event.currentTarget.open);
            if (open !== Boolean(ui.getSnapshot().draftBaselines["badwords:tester-open"]))
              ui.set({ draftBaselines: { ...ui.getSnapshot().draftBaselines, "badwords:tester-open": open } });
          },
        },
        h("summary", null, "Live tester"),
        h(
          "div",
          { className: "sf-card-body" },
          h("p", { className: "field-help" }, "Checks text against your list and the draft above. It doesn't take any action."),
          h(
            ListFormSubmit,
            null,
            h(FieldInput, {
              ref: sampleRef,
              draftKey: "badwords:sample",
              type: "text",
              "aria-label": "Sample text",
              placeholder: "sample text to test, e.g. 5c@m 🅿🆁🅾🅼🅾",
            }),
            h(
              ActionButton,
              {
                variant: "default",
                onClick: async () => {
                  const sampleEl = sampleRef.current;
                  const patternEl = patternRef.current;
                  if (!sampleEl || !patternEl) return;
                  const sample = sampleEl.value;
                  if (!sample) {
                    toast("Enter sample text", "error");
                    return;
                  }
                  const draft = patternEl.value.trim();
                  const res = /** @type {TestBadwordsResponseWire} */ (
                    await api(`/api/guilds/${getGuildId()}/testbadwords`, "POST", {
                      sample,
                      ...(draft ? { [mode === "regex" ? "pattern" : "words"]: draft } : {}),
                    })
                  );
                  setResult({ sample, ...res });
                },
              },
              "Test",
            ),
          ),
          result ? h(BadwordTestResult, { result }) : null,
        ),
      ),
    );
  }

  // A failed add's reason belongs to its retained draft: it survives remounts and
  // the other entry's add, and goes away when the draft is edited or cleared.
  /**
   * @param {string} key
   * @param {string | null} error
   */
  function setKnownSpamAddError(key, error) {
    const drafts = ui.getSnapshot().drafts;
    const existing = drafts[key];
    if (!existing) return;
    const draft = { value: existing.value, group: existing.group };
    ui.set({ drafts: { ...drafts, [key]: error ? { ...draft, error } : draft } });
  }

  /** @param {{ draftKey: string }} props */
  function KnownSpamAddError({ draftKey }) {
    const error = useStore(ui, ({ drafts }) => drafts[draftKey]?.error);
    return error ? h("p", { className: "error", role: "alert" }, error) : null;
  }

  function tabKnownSpam() {
    const scopeRef = useRef(/** @type {HTMLSelectElement | null} */ (null));
    const guildId = getGuildId();
    const cfg = getConfig();
    const rows = cfg.known_spam || [];
    const rule = (cfg.rules || []).find((r) => r.rule_id === "known_spam");
    // The chosen form is view state, not an edit: it lives with the baselines, so it
    // survives the remount after each save and resets on leaving the page.
    const kind = useStore(ui, ({ draftBaselines }) => String(draftBaselines["known-spam:kind"] || "sample"));
    /** @param {string} value */
    const setKind = (value) =>
      ui.set({ draftBaselines: { ...ui.getSnapshot().draftBaselines, "known-spam:kind": value } });
    /** @param {"sample" | "url"} entryKind */
    const add = async (entryKind) => {
      const key = entryKind === "sample" ? "known-spam:sample" : "known-spam:url";
      const drafts = currentDrafts();
      const value = String(drafts[key]?.value || "");
      if (!value.trim()) {
        toast("Enter a full sample or URL pattern", "error");
        return;
      }
      const scopeEl = scopeRef.current;
      if (!scopeEl) return;
      const scope = scopeEl.value;
      const enrollment = getConfig()?.enrollment_id;
      const samePage = () => getGuildId() === guildId && getTab() === "known-spam" &&
        getConfig()?.enrollment_id === enrollment;
      setKnownSpamAddError(key, null);
      try {
        await reloadAfter(async () => {
          const res = await api(`/api/guilds/${guildId}/known-spam`, "POST", {
            scope,
            kind: entryKind,
            value,
            note: drafts["known-spam:note"]?.value || null,
          });
          // Acknowledged: keep this scope selected, without a draft, even if the refresh fails.
          if (samePage()) ui.set({ draftBaselines: { ...ui.getSnapshot().draftBaselines, "known-spam:scope": scope } });
          return res;
        }, () => toast("Known spam entry added", "success"), guildId);
      } catch (error) {
        // The browser cannot tell a rejected save from one whose outcome is unknown
        // or pending, so state only that the add was not confirmed.
        const label = entryKind === "sample" ? "Sample" : "URL pattern";
        const errObj =
          error && typeof error === "object"
            ? /** @type {{ saveLookup?: unknown, message?: unknown }} */ (error)
            : null;
        const lookup = errObj?.saveLookup
          ? " Retrying the same entry, note and scope only looks up the earlier request; no new save was sent."
          : "";
        const errDetail = errObj?.message || error;
        if (samePage()) setKnownSpamAddError(key, `${label} not confirmed as added: ${String(errDetail)}${lookup}`);
        throw error;
      }
    };
    const sample = kind === "sample";
    return h(
      "div",
      { className: "list-page" },
      pageHeader("Known spam", "Ban members who post spam you've already confirmed."),
      h(GoodToKnow, {
        items: [
          "The first match bans the member and deletes their messages from the last hour.",
          "In dry-run, matches are only logged.",
          "The rule below turns the list on or off and sets who is skipped.",
          "This server and global each hold up to 1024 entries, samples and URL patterns combined.",
          isBotOwner()
            ? "Global entries apply to every server."
            : "Global entries apply to every server. Only the bot owner can change them.",
        ],
      }),
      h(RuleStatusCard, { record: rule, trigger: RULE_TRIGGERS.known_spam.phrase({}) }),
      canEditSettings() && h(
        DraftCard,
        { group: "known-spam", className: "list-card list-add" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Add spam"),
          h(
            "div",
            { className: "list-form-row" },
            field(
              "Entry type",
              h(
                FieldSelect,
                { "data-no-draft": true, value: kind, onChange: (event) => setKind(event.target.value) },
                h("option", { value: "sample" }, "Full message sample"),
                h("option", { value: "url" }, "URL pattern"),
              ),
            ),
            field("Applies to", scopeSelect(scopeRef, "This server", "Global", true, "known-spam:scope")),
          ),
          sample
            ? h(
                "div",
                { className: "list-entry" },
                h(FieldTextarea, {
                  draftKey: "known-spam:sample",
                  rows: 5,
                  maxLength: 4096,
                  "aria-label": "Full sample message",
                  placeholder: "Paste the entire confirmed spam message. No regex needed.",
                }),
                h("p", { className: "field-help" }, "Matches the same whole message, even with case, accent, spacing or leetspeak changes. A reworded copy may not match."),
                h("p", { className: "field-help entry-count" }, "Up to 4096 bytes."),
              )
            : h(
                "div",
                { className: "list-entry" },
                h(FieldInput, {
                  draftKey: "known-spam:url",
                  "data-url": true,
                  maxLength: 512,
                  "aria-label": "URL wildcard",
                  placeholder: "tinyurl.com/*",
                }),
                h("p", { className: "field-help" }, "Use * as a wildcard, for example tinyurl.com/* or *.example.com/*."),
                h("p", { className: "field-help entry-count" }, "Up to 512 bytes."),
                h(GoodToKnow, {
                  summary: "How URL patterns match",
                  items: [
                    "http:// or https:// is optional.",
                    "tinyurl.com/* matches only that site. *.example.com/* matches its subdomains, not example.com itself.",
                    "No path means the whole site. Paths are case-sensitive.",
                    "* matches anything, including /.",
                    "Links without http:// also match.",
                    "Anything after ? or # in a link is ignored.",
                    "Patterns can't contain regex, ports, logins, ? or #.",
                  ],
                }),
              ),
          h(
            ListFormSubmit,
            null,
            field("Note (optional, up to 512 bytes)", h(FieldInput, { draftKey: "known-spam:note", "data-note": true, maxLength: 512 })),
            sample
              ? h(ActionButton, { variant: "filled", savedFields: ["known-spam:sample", "known-spam:note", "known-spam:scope"], onClick: () => add("sample") }, "Add sample")
              : h(ActionButton, { variant: "filled", savedFields: ["known-spam:url", "known-spam:note", "known-spam:scope"], onClick: () => add("url") }, "Add URL pattern"),
          ),
          h(KnownSpamAddError, { draftKey: sample ? "known-spam:sample" : "known-spam:url" }),
        ),
      ),
      h(/** @type {typeof ListTable<KnownSpamEntryWire>} */ (ListTable), {
        title: "Samples and URL patterns",
        rows,
        headings: ["Entry", "Type", "Scope", "Note", "Actions"],
        searchText: (row) => `${row.value} ${row.note || ""}`,
        searchLabel: "Search entries and notes",
        filters: [
          {
            key: "type",
            label: "Filter by type",
            all: "All types",
            options: [["sample", "Sample"], ["url", "URL pattern"]],
            value: (row) => (row.kind === "url" ? "url" : "sample"),
          },
          SCOPE_FILTER,
        ],
        empty: "No known spam entries.",
        renderRow: (row) =>
          h(
            Table.Tr,
            { key: row.id },
            h(Table.Td, { className: "list-entry-cell", style: { whiteSpace: "pre-wrap" } }, row.value),
            h(Table.Td, null, row.kind === "url" ? "URL pattern" : "Sample"),
            h(Table.Td, null, scopeName(row)),
            h(Table.Td, { className: "muted" }, row.note || "—"),
            h(
              Table.Td,
              null,
              canEditSettings() &&
                (String(row.guild_id) !== "0" || isBotOwner()
                  ? h(IconButton, {
                      action: "remove",
                      label: "Remove",
                      onClick: async () => {
                        if (
                          !(await confirmAction("Remove this known spam entry?", {
                            title: "Remove known spam entry",
                            confirmLabel: "Remove",
                            destructive: true,
                          }))
                        )
                          return;
                        await reloadAfter(() => api(`/api/guilds/${guildId}/known-spam/${row.id}`, "DELETE"), undefined, guildId);
                      },
                    })
                  : h("span", { className: "muted" }, "Owner only")),
            ),
          ),
      }),
      h(
        SentinelCard,
        { component: "details", className: "list-card list-extra" },
        h("summary", null, "Paste-as-sample examples (not active until saved)"),
        h(
          "div",
          { className: "sf-card-body" },
          h("p", null, "Copy the full owner sample you want to save into the sample field. These examples are not preloaded entries."),
          h("pre", { style: { whiteSpace: "pre-wrap" } }, STOCKS_SPAM_EXAMPLE),
          h("pre", { style: { whiteSpace: "pre-wrap" } }, AI_SPAM_EXAMPLE),
        ),
      ),
    );
  }

  /** @param {{ guildId: string }} props */
  function AddKnownBadImage({ guildId }) {
    const validHash = useStore(ui, ({ drafts }) => /^[a-fA-F0-9]{64}$/.test(String(drafts["known-bad:hash"]?.value ?? "")));
    return h(
      ActionButton,
      {
        variant: "filled",
        disabled: !validHash,
        savedFields: ["known-bad:hash", "known-bad:note"],
        onClick: async () => {
          const drafts = currentDrafts();
          const hash = String(drafts["known-bad:hash"]?.value ?? "");
          const note = String(drafts["known-bad:note"]?.value ?? "");
          await reloadAfter(
            () =>
              /** @type {Promise<{ readonly changed?: boolean }>} */ (
                api(`/api/guilds/${guildId}/known-bad-images`, "POST", { hash, note: note || null })
              ),
            (result) => toast(result.changed ? "Hash added." : "Hash already listed.", "success"),
            guildId,
          );
        },
      },
      "Add hash",
    );
  }

  function tabKnownBadImages() {
    const guildId = getGuildId();
    const cfg = getConfig();
    const rows = cfg.known_bad_images || [];
    const rule = (cfg.rules || []).find((r) => r.rule_id === "attachment_flood");
    if (guildId === "0") return h("p", { className: "muted" }, "Known-bad images are managed per server. Select a server.");
    return h(
      "div",
      { className: "list-page" },
      pageHeader("Known-bad images", "Ban images you've already confirmed as spam."),
      h(GoodToKnow, {
        items: [
          "A listed image matches the first time it's posted.",
          "Uses the Exact image spam rule: in dry-run it only logs, otherwise it deletes the message and bans the member.",
          "Up to 1024 images per server.",
          "Only the image's fingerprint (hash) and your note are kept, never the image.",
        ],
      }),
      h(RuleStatusCard, { record: rule, trigger: rule ? knownBadTrigger(rule.effective) : "" }),
      canEditSettings() && h(
        DraftCard,
        { group: "known-bad-images", className: "list-card list-add" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Add an image"),
          h(
            "div",
            { className: "list-entry" },
            field(
              "SHA-256 digest",
              h(FieldInput, {
                className: "mono",
                draftKey: "known-bad:hash",
                "data-hash": true,
                maxLength: 64,
              }),
            ),
            h("p", { className: "field-help" }, "Copy it from an exact-image notice in your log channel."),
          ),
          h(
            ListFormSubmit,
            null,
            field(
              "Note (optional)",
              h(FieldInput, {
                draftKey: "known-bad:note",
                "data-note": true,
                maxLength: 256,
              }),
            ),
            h(AddKnownBadImage, { guildId }),
          ),
        ),
      ),
      h(/** @type {typeof ListTable<KnownBadImageWire>} */ (ListTable), {
        title: "Images",
        rows,
        headings: ["SHA-256", "Added", "Source", "Actor", "Note", "Actions"],
        searchText: (row) => `${row.hash} ${row.note || ""} ${row.added_via} ${row.actor}`,
        searchLabel: "Search hashes or notes",
        empty: "No images yet. Add a hash above.",
        renderRow: (row) =>
          h(
            Table.Tr,
            { key: row.hash },
            h(Table.Td, { className: "list-entry-cell mono" }, row.hash),
            h(Table.Td, null, row.added_at),
            h(Table.Td, null, row.added_via),
            h(Table.Td, null, row.actor),
            h(Table.Td, { className: "muted" }, row.note || "—"),
            h(
              Table.Td,
              null,
              canEditSettings() && h(IconButton, {
                action: "remove",
                label: "Remove",
                onClick: async () => {
                  if (
                    !(await confirmAction(`Remove SHA-256 ${row.hash}?`, {
                      title: "Remove image hash",
                      confirmLabel: "Remove",
                      destructive: true,
                    }))
                  )
                    return;
                  await reloadAfter(() => api(`/api/guilds/${guildId}/known-bad-images/${row.hash}`, "DELETE"), undefined, guildId);
                },
              }),
            ),
          ),
      }),
    );
  }

  return { tabBadwords, tabKnownSpam, tabKnownBadImages };
}
