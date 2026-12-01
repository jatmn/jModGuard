import React, { useEffect, useState } from "react";
import { Box, MantineProvider } from "../tools/webui/mantine.js";

const colorSchemeManager = {
  get: fallback => fallback,
  set() {},
  clear() {},
  subscribe() {},
  unsubscribe() {},
};

const webuiTheme = {
  fontFamily: 'Inter, "Segoe UI", system-ui, sans-serif',
  defaultRadius: "sm",
  respectReducedMotion: true,
  components: {
    Paper: { defaultProps: { radius: "md" }, styles: { root: { "--paper-border-color": "var(--shell-border)" } } },
    Button: {
      styles: (_theme, { variant }) => variant === "default" ? {} : { root: { "--button-color": "var(--accent-text)" } },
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
      "--mantine-color-default-border": "var(--shell-border)",
      "--mantine-primary-color-filled": "var(--accent)",
      "--mantine-primary-color-filled-hover": "var(--accent-hover)",
    },
    light: {},
    dark: {},
  };
}

export function WebuiTheme({ scheme, children }) {
  return React.createElement(MantineProvider, {
    theme: webuiTheme,
    defaultColorScheme: scheme,
    forceColorScheme: scheme,
    colorSchemeManager,
    cssVariablesResolver: webuiColors,
  }, children);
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
