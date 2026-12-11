import fs from "node:fs";
import path from "node:path";
import { build } from "../tools/webui/node_modules/esbuild/lib/main.js";

/**
 * @typedef {{
 *   fileSuffix: string,
 *   exportName: string,
 *   hookName: string,
 * }} ExportTestHook
 */

/**
 * @typedef {{
 *   entryPath: string,
 *   stripExact?: string,
 *   footer?: string,
 *   testHooks?: ExportTestHook[],
 * }} BundleFrontendEntryOptions
 */

const REACT_NAMED_EXPORTS = [
  "Fragment",
  "createContext",
  "useCallback",
  "useContext",
  "useEffect",
  "useId",
  "useLayoutEffect",
  "useMemo",
  "useRef",
  "useState",
  "useSyncExternalStore",
];

const MANTINE_NAMED_EXPORTS = [
  "ActionIcon",
  "Badge",
  "Box",
  "Button",
  "Checkbox",
  "FocusTrap",
  "MantineProvider",
  "Modal",
  "NativeSelect",
  "Notifications",
  "Paper",
  "Progress",
  "Switch",
  "Table",
  "TextInput",
  "Textarea",
  "Tooltip",
  "UnstyledButton",
  "notifications",
];

/**
 * Build an esbuild plugin that maps React, ReactDOM, and Mantine imports onto
 * the caller-provided `__jmgRuntime` object so JSDOM tests share one React and
 * Mantine instance while still resolving every `frontend/*.js` module with real
 * ES module semantics (no regex stripping of imports/exports).
 *
 * @param {ExportTestHook[]} testHooks
 * @returns {import("esbuild").Plugin}
 */
function createTestRuntimePlugin(testHooks) {
  return {
    name: "jmodguard-frontend-test-runtime",
    setup(pluginBuild) {
      pluginBuild.onResolve(
        { filter: /^(react|react-dom|react-dom\/client|@mantine\/core|@mantine\/notifications)$/ },
        (args) => ({ path: args.path, namespace: "jmg-runtime" }),
      );
      pluginBuild.onResolve(
        { filter: /(?:^|\/)tools\/webui\/mantine\.js$/ },
        () => ({ path: "mantine", namespace: "jmg-runtime" }),
      );
      pluginBuild.onLoad({ filter: /.*/, namespace: "jmg-runtime" }, (args) => {
        if (args.path === "react") {
          return {
            contents:
              `const R = __jmgRuntime.React;\n` +
              `export default R;\n` +
              `export const { ${REACT_NAMED_EXPORTS.join(", ")} } = R;\n`,
            loader: "js",
          };
        }
        if (args.path === "react-dom") {
          return {
            contents: `export const { flushSync } = __jmgRuntime;\n`,
            loader: "js",
          };
        }
        if (args.path === "react-dom/client") {
          return {
            contents: `export const { createRoot } = __jmgRuntime;\n`,
            loader: "js",
          };
        }
        return {
          contents:
            `const M = __jmgRuntime.mantine;\n` +
            `export const { ${MANTINE_NAMED_EXPORTS.join(", ")} } = M;\n`,
          loader: "js",
        };
      });

      if (testHooks.length > 0) {
        pluginBuild.onLoad({ filter: /\.js$/ }, (args) => {
          const normalized = args.path.split(path.sep).join("/");
          const matching = testHooks.filter((hook) => normalized.endsWith(hook.fileSuffix));
          if (matching.length === 0) return null;
          let contents = fs.readFileSync(args.path, "utf8");
          for (const { exportName, hookName } of matching) {
            const needle = `export function ${exportName}(`;
            if (!contents.includes(needle)) {
              throw new Error(`frontend-test-loader: expected "${needle}" in ${normalized}`);
            }
            contents = contents.replace(needle, `function __jmgOrig_${exportName}(`);
            contents +=
              `\nexport function ${exportName}(...args) {\n` +
              `  __jmgTestHooks.${hookName}?.(...args);\n` +
              `  return __jmgOrig_${exportName}(...args);\n` +
              `}\n`;
          }
          return {
            contents,
            resolveDir: path.dirname(args.path),
            loader: "js",
          };
        });
      }
    },
  };
}

/**
 * Bundle a frontend entry file and all of its local ES module imports into an
 * IIFE string suitable for isolated per-test execution with caller-supplied
 * globals and `__jmgRuntime` / `__jmgTestHooks`.
 *
 * @param {BundleFrontendEntryOptions} options
 * @returns {Promise<string>}
 */
export async function bundleFrontendEntry({
  entryPath,
  stripExact,
  footer = "",
  testHooks = [],
}) {
  const absEntry = path.resolve(entryPath);
  let source = fs.readFileSync(absEntry, "utf8");
  if (stripExact) {
    if (!source.includes(stripExact)) {
      throw new Error(`frontend-test-loader: expected auto-boot snippet not found in ${absEntry}`);
    }
    source = source.replace(stripExact, "\n");
  }
  const result = await build({
    stdin: {
      contents: footer ? `${source}\n${footer}\n` : source,
      resolveDir: path.dirname(absEntry),
      sourcefile: path.basename(absEntry),
    },
    bundle: true,
    write: false,
    format: "iife",
    platform: "browser",
    target: "es2022",
    plugins: [createTestRuntimePlugin(testHooks)],
  });
  const output = result.outputFiles?.[0];
  if (!output) {
    throw new Error(`frontend-test-loader: esbuild produced no output for ${absEntry}`);
  }
  return output.text;
}

/**
 * Bundle a frontend module and expose named exports onto `__jmgExports`.
 *
 * @param {string} modulePath
 * @param {string[]} exportNames
 * @returns {Promise<string>}
 */
export async function bundleFrontendExports(modulePath, exportNames) {
  const absModule = path.resolve(modulePath);
  const relImport = `./${path.basename(absModule)}`;
  const entry =
    `import { ${exportNames.join(", ")} } from ${JSON.stringify(relImport)};\n` +
    `Object.assign(__jmgExports, { ${exportNames.join(", ")} });\n`;
  const result = await build({
    stdin: {
      contents: entry,
      resolveDir: path.dirname(absModule),
      sourcefile: "__jmg_exports_entry.js",
    },
    bundle: true,
    write: false,
    format: "iife",
    platform: "browser",
    target: "es2022",
    plugins: [createTestRuntimePlugin([])],
  });
  const output = result.outputFiles?.[0];
  if (!output) {
    throw new Error(`frontend-test-loader: esbuild produced no output for ${absModule}`);
  }
  return output.text;
}
