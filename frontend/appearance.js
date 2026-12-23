import React, { useEffect, useState, useSyncExternalStore } from "react";
import { Icon } from "./icons.js";
import { MantineProvider, NativeSelect, Notifications, Tooltip, UnstyledButton } from "../tools/webui/mantine.js";

/** @type {import("@mantine/core").MantineColorSchemeManager} */
const colorSchemeManager = {
  get: fallback => fallback,
  set() {},
  clear() {},
  subscribe() {},
  unsubscribe() {},
};

/** @type {Record<string, string>} */
const STATUS_COLOR_VARS = { red: "--bad", green: "--good", yellow: "--warn" };

/**
 * @param {string} [variant]
 * @param {string} [color]
 */
function buttonVariantColors(variant = "default", color) {
  if (variant === "filled") {
    const status = color ? STATUS_COLOR_VARS[color] : undefined;
    if (status) {
      return {
        bg: `var(${status})`,
        hover: `color-mix(in oklab, var(${status}) 90%, var(--panel))`,
        color: "var(--panel)",
        bd: `1px solid var(${status})`,
      };
    }
    return {
      bg: "var(--accent)",
      hover: "var(--accent-hover)",
      color: "var(--accent-text)",
      bd: "1px solid var(--accent)",
    };
  }
  if (variant === "outline") {
    const status = color ? STATUS_COLOR_VARS[color] : undefined;
    if (status) {
      return {
        bg: `color-mix(in oklab, var(${status}) 6%, var(--panel))`,
        hover: `color-mix(in oklab, var(${status}) 12%, var(--panel))`,
        color: `var(${status})`,
        bd: `1px solid var(${status}-border)`,
      };
    }
    return {
      bg: "var(--btn-subtle-bg)",
      hover: "var(--btn-hover)",
      color: "var(--text)",
      bd: "1px solid var(--input-border)",
    };
  }
  if (variant === "subtle") {
    return {
      bg: "var(--btn-subtle-bg)",
      hover: "var(--btn-hover)",
      color: "var(--text)",
      bd: "1px solid var(--control-border)",
    };
  }
  if (variant === "transparent") {
    return {
      bg: "transparent",
      hover: "transparent",
      color: "var(--accent)",
      bd: "1px solid transparent",
    };
  }
  return {
    bg: "var(--btn-bg)",
    hover: "var(--btn-hover)",
    color: "var(--text)",
    bd: "1px solid var(--input-border)",
  };
}

const selectChevron = React.createElement(
  "svg",
  {
    className: "select-chevron",
    viewBox: "0 0 24 24",
    width: 16,
    height: 16,
    fill: "none",
    stroke: "currentColor",
    strokeWidth: 2,
    strokeLinecap: "round",
    strokeLinejoin: "round",
    "aria-hidden": "true",
    focusable: "false",
  },
  React.createElement("path", { d: "M6 9l6 6l6-6" }),
);

/** @type {import("@mantine/core").MantineThemeOverride} */
const webuiTheme = {
  fontFamily: "var(--font-sans)",
  fontFamilyMonospace: "var(--font-mono)",
  defaultRadius: "sm",
  radius: {
    xs: "calc(var(--radius-field) * 0.5)",
    sm: "var(--radius-field)",
    md: "var(--radius-box)",
    lg: "var(--radius-box)",
    xl: "var(--radius-box)",
  },
  fontSizes: {
    xs: "calc(var(--ui-font-size-sm) * 12 / 13)",
    sm: "var(--ui-font-size-sm)",
    md: "var(--ui-font-size)",
    lg: "calc(var(--ui-font-size) * 18 / 14)",
    xl: "var(--stat-value-size)",
  },
  lineHeights: {
    md: "1.5",
  },
  spacing: {
    xs: "calc(var(--ui-gap) * 0.5)",
    sm: "var(--ui-gap)",
    md: "var(--card-p)",
    lg: "calc(var(--card-p) * 1.25)",
    xl: "calc(var(--card-p) * 1.5)",
  },
  respectReducedMotion: true,
  components: {
    Paper: { defaultProps: { radius: "md" } },
    Input: {
      defaultProps: { size: "md" },
      /** @param {unknown} _theme @param {{ variant?: string, error?: unknown, success?: unknown }} props */
      styles: (_theme, { variant, error, success }) => variant === "unstyled" ? {} : {
        wrapper: {
          "--input-bg": variant === "filled" ? "var(--panel2)" : "var(--input)",
          ...(error || success ? {} : { "--input-bd": variant === "filled" ? "transparent" : "var(--input-border)" }),
        },
      },
    },
    TextInput: { defaultProps: { size: "md" } },
    Textarea: { defaultProps: { size: "md" } },
    NativeSelect: { defaultProps: { size: "md", rightSection: selectChevron } },
    Checkbox: {
      defaultProps: { size: "md" },
      vars: () => ({
        root: {
          "--checkbox-size": "var(--target-min)",
          "--checkbox-color": "var(--accent)",
          "--checkbox-icon-color": "var(--accent-text)",
        },
      }),
    },
    Switch: {
      defaultProps: { size: "md", withThumbIndicator: false },
      vars: () => ({
        root: {
          "--switch-height": "var(--target-min)",
          "--switch-width": "2.5rem",
          "--switch-thumb-size": ".875rem",
          "--switch-color": "var(--accent)",
        },
      }),
    },
    Button: {
      defaultProps: { variant: "default", size: "md" },
      /** @param {unknown} _theme @param {{ variant?: string, color?: string }} props */
      vars: (_theme, { variant = "default", color }) => {
        const { bg, hover, color: fg, bd } = buttonVariantColors(variant, color);
        return {
          root: {
            "--button-bg": bg,
            "--button-hover": hover,
            "--button-color": fg,
            "--button-bd": bd,
          },
        };
      },
    },
    ActionIcon: {
      defaultProps: { variant: "default", size: "sm" },
      /** @param {unknown} _theme @param {{ variant?: string, color?: string }} props */
      vars: (_theme, { variant = "default", color }) => {
        const { bg, hover, color: fg, bd } = buttonVariantColors(variant, color);
        return {
          root: {
            "--ai-bg": bg,
            "--ai-hover": hover,
            "--ai-color": fg,
            "--ai-bd": bd,
          },
        };
      },
    },
    Tooltip: {
      defaultProps: {
        multiline: true,
        interactive: true,
        events: { hover: true, focus: true, touch: true },
        transitionProps: { duration: 0 },
        zIndex: 400,
      },
    },
    Table: {
      defaultProps: {
        withRowBorders: true,
        verticalSpacing: ".375rem",
        horizontalSpacing: ".625rem",
      },
      vars: () => ({
        table: {
          "--table-border-color": "var(--shell-border)",
          "--table-striped-color": "var(--panel2)",
          "--table-hover-color": "var(--panel2)",
        },
      }),
    },
  },
};

function webuiColors() {
  return {
    variables: {
      "--mantine-color-body": "var(--panel)",
      "--mantine-color-text": "var(--text)",
      "--mantine-color-bright": "var(--text)",
      "--mantine-color-dimmed": "var(--muted)",
      "--mantine-color-placeholder": "var(--muted)",
      "--mantine-color-anchor": "var(--accent)",
      "--mantine-color-default": "var(--btn-bg)",
      "--mantine-color-default-hover": "var(--btn-hover)",
      "--mantine-color-default-color": "var(--text)",
      "--mantine-color-default-border": "var(--input-border)",
      "--mantine-color-disabled": "var(--panel2)",
      "--mantine-color-disabled-color": "var(--muted)",
      "--mantine-color-disabled-border": "var(--shell-border)",
      "--mantine-color-error": "var(--bad)",
      "--mantine-color-success": "var(--good)",
      "--mantine-primary-color-filled": "var(--accent)",
      "--mantine-primary-color-filled-hover": "var(--accent-hover)",
      "--mantine-primary-color-contrast": "var(--accent-text)",
      "--mantine-primary-color-light": "var(--selected)",
      "--mantine-primary-color-light-hover": "var(--side-hover)",
      "--mantine-primary-color-light-color": "var(--selected-text)",
      "--mantine-color-blue-filled": "var(--accent)",
      "--mantine-color-blue-filled-hover": "var(--accent-hover)",
      "--mantine-color-blue-light": "var(--selected)",
      "--mantine-color-blue-light-hover": "var(--side-hover)",
      "--mantine-color-blue-light-color": "var(--selected-text)",
      "--mantine-color-blue-outline": "var(--accent)",
      "--mantine-color-blue-outline-hover": "var(--btn-hover)",
      "--mantine-color-blue-text": "var(--accent)",
      "--mantine-color-red-filled": "var(--bad)",
      "--mantine-color-red-filled-hover": "color-mix(in oklab, var(--bad) 90%, var(--panel))",
      "--mantine-color-red-light": "color-mix(in oklab, var(--bad) 12%, var(--panel))",
      "--mantine-color-red-light-hover": "color-mix(in oklab, var(--bad) 18%, var(--panel))",
      "--mantine-color-red-light-color": "var(--bad)",
      "--mantine-color-red-outline": "var(--bad)",
      "--mantine-color-red-outline-hover": "color-mix(in oklab, var(--bad) 12%, var(--panel))",
      "--mantine-color-red-text": "var(--bad)",
      "--mantine-color-green-filled": "var(--good)",
      "--mantine-color-green-filled-hover": "color-mix(in oklab, var(--good) 90%, var(--panel))",
      "--mantine-color-green-light": "color-mix(in oklab, var(--good) 12%, var(--panel))",
      "--mantine-color-green-light-hover": "color-mix(in oklab, var(--good) 18%, var(--panel))",
      "--mantine-color-green-light-color": "var(--good)",
      "--mantine-color-green-outline": "var(--good)",
      "--mantine-color-green-outline-hover": "color-mix(in oklab, var(--good) 12%, var(--panel))",
      "--mantine-color-green-text": "var(--good)",
      "--mantine-color-yellow-filled": "var(--warn)",
      "--mantine-color-yellow-filled-hover": "color-mix(in oklab, var(--warn) 90%, var(--panel))",
      "--mantine-color-yellow-light": "color-mix(in oklab, var(--warn) 12%, var(--panel))",
      "--mantine-color-yellow-light-hover": "color-mix(in oklab, var(--warn) 18%, var(--panel))",
      "--mantine-color-yellow-light-color": "var(--warn)",
      "--mantine-color-yellow-outline": "var(--warn)",
      "--mantine-color-yellow-outline-hover": "color-mix(in oklab, var(--warn) 12%, var(--panel))",
      "--mantine-color-yellow-text": "var(--warn)",
      "--mantine-color-gray-0": "var(--panel2)",
      "--mantine-color-gray-1": "var(--panel2)",
      "--mantine-color-gray-2": "var(--panel2)",
      "--mantine-color-gray-3": "var(--shell-border)",
      "--mantine-color-gray-4": "var(--input-border)",
      "--mantine-color-gray-5": "var(--muted)",
      "--mantine-color-gray-6": "var(--muted)",
      "--mantine-color-gray-7": "var(--text)",
      "--mantine-color-gray-8": "var(--text)",
      "--mantine-color-gray-9": "var(--text)",
      "--mantine-color-dark-0": "var(--text)",
      "--mantine-color-dark-1": "var(--text)",
      "--mantine-color-dark-2": "var(--muted)",
      "--mantine-color-dark-3": "var(--muted)",
      "--mantine-color-dark-4": "var(--shell-border)",
      "--mantine-color-dark-5": "var(--panel2)",
      "--mantine-color-dark-6": "var(--panel2)",
      "--mantine-color-dark-7": "var(--panel)",
      "--mantine-color-dark-8": "var(--bg)",
      "--mantine-color-dark-9": "var(--bg)",
    },
    light: {},
    dark: {},
  };
}

/**
 * @param {{
 *   scheme: "light" | "dark",
 *   notifications?: boolean,
 *   notificationsLive?: boolean,
 *   children?: import("react").ReactNode,
 * }} props
 */
export function WebuiTheme({ scheme, notifications: showNotifications = true, notificationsLive = true, children }) {
  return React.createElement(MantineProvider, {
    theme: webuiTheme,
    defaultColorScheme: scheme,
    forceColorScheme: scheme,
    colorSchemeManager,
    cssVariablesResolver: webuiColors,
  },
  showNotifications && React.createElement(Notifications, {
    position: "bottom-right",
    zIndex: 1000,
    containerWidth: 440,
    ...(notificationsLive
      ? { role: "status", "aria-live": "polite", "aria-atomic": true }
      : { "aria-live": "off" }),
  }),
  children);
}

// Preference and resolved theme differ while following the system.
/** @typedef {"system" | "light" | "dark"} AppearancePreference */
/** @typedef {{kind: "system"} | {kind: "fixed", theme: "light" | "dark"}} AppearanceSelection */
/**
 * @param {AppearancePreference} preference
 * @returns {AppearanceSelection}
 */
function appearanceSelection(preference) {
  return preference === "system" ? { kind: "system" } : { kind: "fixed", theme: preference };
}
/**
 * @param {AppearanceSelection} selection
 * @param {boolean} systemDark
 * @returns {"light" | "dark"}
 */
function resolvedAppearance(selection, systemDark) {
  return (selection.kind === "system" ? systemDark : selection.theme === "dark") ? "dark" : "light";
}

/**
 * @param {string | null | undefined} value
 * @returns {value is AppearancePreference}
 */
function isAppearancePreference(value) {
  return value === "system" || value === "light" || value === "dark";
}

export function useAppearance() {
  const [preference, setSelected] = useState(/** @returns {AppearancePreference} */ () => {
    /** @type {string | null | undefined} */
    let saved;
    try { saved = window.localStorage.getItem("jmodguard.theme"); } catch (_) {}
    return isAppearancePreference(saved) ? saved : "system";
  });
  /** @param {AppearancePreference} value */
  const setPreference = value => {
    setSelected(value);
    try { window.localStorage.setItem("jmodguard.theme", value); } catch (_) {}
  };
  const [systemDark, setSystemDark] = useState(() => window.matchMedia("(prefers-color-scheme: dark)").matches);
  const scheme = resolvedAppearance(appearanceSelection(preference), systemDark);
  useEffect(() => {
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    const change = () => setSystemDark(media.matches);
    media.addEventListener("change", change);
    change();
    return () => media.removeEventListener("change", change);
  }, []);
  useEffect(() => {
    document.documentElement.dataset.theme = scheme;
    document.documentElement.dataset.mantineColorScheme = scheme;
    const meta = document.querySelector('meta[name="theme-color"]');
    const sidebar = window.getComputedStyle(document.documentElement).getPropertyValue("--sidebar").trim();
    if (meta && sidebar) meta.setAttribute("content", sidebar);
  }, [scheme]);
  return { preference, setPreference, scheme };
}

/** @typedef {{ preference: AppearancePreference, setPreference: (value: AppearancePreference) => void }} AppearanceProps */
/** @type {readonly [AppearancePreference, string, import("./icons.js").IconName][]} */
const APPEARANCES = [["system", "System", "monitor"], ["light", "Light", "sun"], ["dark", "Dark", "moon"]];

/** @param {AppearanceProps} props */
export function Appearance({ preference, setPreference }) {
  return React.createElement("label", { className: "theme-picker" }, "Appearance ",
    React.createElement(NativeSelect, {
      size: "sm", "aria-label": "Appearance", value: preference,
      onChange: event => {
        const value = event.target.value;
        if (isAppearancePreference(value)) setPreference(value);
      },
    }, ...APPEARANCES.map(([value, label]) => React.createElement("option", { key: value, value }, label))));
}

const NARROW_RAIL = "(max-width: 720px)";
/** @param {() => void} notify */
function watchNarrowRail(notify) {
  const media = window.matchMedia(NARROW_RAIL);
  media.addEventListener("change", notify);
  return () => media.removeEventListener("change", notify);
}

// The same choice as icon buttons for the server rail. In the collapsed desktop rail they form a
// column, so their labels open beside it instead of over the button above.
/** @param {AppearanceProps & { expanded: boolean }} props */
export function AppearanceToggle({ preference, setPreference, expanded }) {
  const narrow = useSyncExternalStore(watchNarrowRail, () => window.matchMedia(NARROW_RAIL).matches);
  const column = !expanded && !narrow;
  return React.createElement("div", { className: "sf-tri", role: "group", "aria-label": "Appearance" },
    ...APPEARANCES.map(([value, label, icon]) => React.createElement(Tooltip, {
      key: value,
      label: value === "system" ? "System theme (follows your device)" : `${label} theme`,
      position: column ? "right" : "top",
    }, React.createElement(UnstyledButton, {
      type: "button",
      "aria-label": `${label} theme`,
      "aria-pressed": value === preference,
      onClick: () => setPreference(value),
    }, React.createElement(Icon, { name: icon })))));
}
