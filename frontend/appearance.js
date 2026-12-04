import React, { useEffect, useState } from "react";
import { Box, MantineProvider, Notifications } from "../tools/webui/mantine.js";

const colorSchemeManager = {
  get: fallback => fallback,
  set() {},
  clear() {},
  subscribe() {},
  unsubscribe() {},
};

function buttonVariantColors(variant = "default", color) {
  if (variant === "filled") {
    if (color === "red") {
      return {
        bg: "var(--bad)",
        hover: "color-mix(in oklab, var(--bad) 90%, var(--panel))",
        color: "var(--panel)",
        bd: "1px solid var(--bad)",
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
    if (color === "red") {
      return {
        bg: "transparent",
        hover: "color-mix(in oklab, var(--bad) 8%, var(--panel))",
        color: "var(--bad)",
        bd: "1px solid var(--bad)",
      };
    }
    return {
      bg: "transparent",
      hover: "var(--panel2)",
      color: "var(--text)",
      bd: "1px solid var(--input-border)",
    };
  }
  if (variant === "subtle") {
    return {
      bg: "transparent",
      hover: "var(--panel2)",
      color: "var(--text)",
      bd: "1px solid transparent",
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
    bg: "var(--panel)",
    hover: "var(--panel2)",
    color: "var(--text)",
    bd: "1px solid var(--input-border)",
  };
}

const webuiTheme = {
  fontFamily: 'Inter, "Segoe UI", system-ui, sans-serif',
  defaultRadius: "sm",
  respectReducedMotion: true,
  components: {
    Paper: { defaultProps: { radius: "md" }, styles: { root: { "--paper-border-color": "var(--shell-border)" } } },
    Button: {
      defaultProps: { variant: "default", size: "md" },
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
  },
};

function webuiColors() {
  return {
    variables: {
      "--mantine-color-body": "var(--panel)",
      "--mantine-color-text": "var(--text)",
      "--mantine-color-dimmed": "var(--muted)",
      "--mantine-color-default": "var(--panel)",
      "--mantine-color-default-hover": "var(--panel2)",
      "--mantine-color-default-color": "var(--text)",
      "--mantine-color-default-border": "var(--input-border)",
      "--mantine-color-disabled": "var(--panel2)",
      "--mantine-color-disabled-color": "var(--muted)",
      "--mantine-primary-color-filled": "var(--accent)",
      "--mantine-primary-color-filled-hover": "var(--accent-hover)",
    },
    light: {},
    dark: {},
  };
}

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
/** @typedef {{kind: "system"} | {kind: "fixed", theme: string}} AppearanceSelection */
function appearanceSelection(preference) {
  return preference === "system" ? { kind: "system" } : { kind: "fixed", theme: preference };
}
function resolvedAppearance(selection, systemDark) {
  return (selection.kind === "system" ? systemDark : selection.theme === "dark") ? "dark" : "light";
}

export function useAppearance() {
  const [preference, setPreference] = useState(() => {
    let saved;
    try { saved = window.localStorage.getItem("jmodguard.theme"); } catch (_) {}
    return ["system", "light", "dark"].includes(saved) ? saved : "system";
  });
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
    document.querySelector('meta[name="theme-color"]').content = scheme === "dark" ? "#101e33" : "#e0eeff";
  }, [scheme]);
  return { preference, setPreference, scheme };
}

export function Appearance({ preference, setPreference }) {
  return React.createElement("label", { className: "theme-picker" }, "Appearance ",
    React.createElement(Box, { component: "select",
      className: "select select-sm", "aria-label": "Appearance", value: preference,
      onChange: event => {
        const value = event.target.value;
        setPreference(value);
        try { window.localStorage.setItem("jmodguard.theme", value); } catch (_) {}
      },
    }, ...["system", "light", "dark"].map(value =>
      React.createElement("option", { key: value, value }, value[0].toUpperCase() + value.slice(1)))));
}
