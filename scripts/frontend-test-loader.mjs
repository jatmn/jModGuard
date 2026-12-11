import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";

/** @type {typeof import("esbuild")} */
const esbuild = createRequire(new URL("../tools/webui/package.json", import.meta.url))("esbuild");

/**
 * @typedef {{
 *   fileSuffix: string,
 *   exportName: string,
 *   hookName: string,
 *   mode?: "observe" | "wrap",
 * }} ExportTestHook
 */

/**
 * @typedef {{
 *   React: Record<string, unknown>,
 *   mantine: Record<string, unknown>,
 *   createRoot?: unknown,
 *   flushSync?: unknown,
 * }} FrontendTestRuntime
 */

/**
 * @typedef {{
 *   entryPath: string,
 *   runtime: FrontendTestRuntime,
 *   stripExact?: string,
 *   footer?: string,
 *   testHooks?: ExportTestHook[],
 * }} BundleFrontendEntryOptions
 */

const VALID_EXPORT_ID = /^[A-Za-z_$][A-Za-z0-9_$]*$/;
const RESERVED_EXPORT_IDS = new Set(["default", "__esModule", "then"]);

/**
 * Derive valid ES named-export identifiers from a live module namespace object
 * so synthetic test shims stay automatically aligned with React and Mantine.
 *
 * @param {Record<string, unknown>} target
 * @returns {string[]}
 */
function namedExportsOf(target) {
  return Object.keys(target)
    .filter((key) => VALID_EXPORT_ID.test(key) && !RESERVED_EXPORT_IDS.has(key))
    .sort();
}

/**
 * Build an esbuild plugin that maps React, ReactDOM, and Mantine imports onto
 * the caller-provided `__jmgRuntime` object so JSDOM tests share one React and
 * Mantine instance while still resolving every `frontend/*.js` module with real
 * ES module semantics (no regex stripping of imports/exports).
 *
 * @param {FrontendTestRuntime} runtime
 * @param {ExportTestHook[]} testHooks
 * @returns {import("esbuild").Plugin}
 */
function createTestRuntimePlugin(runtime, testHooks) {
  const reactExports = namedExportsOf(runtime.React);
  const mantineExports = namedExportsOf(runtime.mantine);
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
              `export const { ${reactExports.join(", ")} } = R;\n`,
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
            `export const { ${mantineExports.join(", ")} } = M;\n`,
          loader: "js",
        };
      });

      if (testHooks.length > 0) {
        pluginBuild.onLoad({ filter: /\.js$/ }, (args) => {
          const normalized = args.path.split(path.sep).join("/");
          const matching = testHooks.filter((hook) => normalized.endsWith(hook.fileSuffix));
          if (matching.length === 0) return null;
          let contents = fs.readFileSync(args.path, "utf8");
          for (const { exportName, hookName, mode = "observe" } of matching) {
            const needle = `export function ${exportName}(`;
            if (!contents.includes(needle)) {
              throw new Error(`frontend-test-loader: expected "${needle}" in ${normalized}`);
            }
            contents = contents.replace(needle, `function __jmgOrig_${exportName}(`);
            contents +=
              mode === "wrap"
                ? `\nexport function ${exportName}(...args) {\n` +
                  `  if (__jmgTestHooks.${hookName}) return __jmgTestHooks.${hookName}(__jmgOrig_${exportName}, ...args);\n` +
                  `  return __jmgOrig_${exportName}(...args);\n` +
                  `}\n`
                : `\nexport function ${exportName}(...args) {\n` +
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
  runtime,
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
  const result = await esbuild.build({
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
    plugins: [createTestRuntimePlugin(runtime, testHooks)],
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
 * @param {FrontendTestRuntime} runtime
 * @returns {Promise<string>}
 */
export async function bundleFrontendExports(modulePath, exportNames, runtime) {
  const absModule = path.resolve(modulePath);
  const relImport = `./${path.basename(absModule)}`;
  const entry =
    `import { ${exportNames.join(", ")} } from ${JSON.stringify(relImport)};\n` +
    `Object.assign(__jmgExports, { ${exportNames.join(", ")} });\n`;
  const result = await esbuild.build({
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
    plugins: [createTestRuntimePlugin(runtime, [])],
  });
  const output = result.outputFiles?.[0];
  if (!output) {
    throw new Error(`frontend-test-loader: esbuild produced no output for ${absModule}`);
  }
  return output.text;
}
