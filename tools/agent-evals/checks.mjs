import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

/**
 * Iterate lines of Markdown tracking fenced code blocks (` ``` ` / `~~~`).
 * @param {string} markdown
 * @param {(ctx: { line: string, index: number, inFence: boolean, isFenceLine: boolean }) => void} visitor
 */
function forEachMarkdownLine(markdown, visitor) {
  const lines = markdown.split(/\r?\n/);
  let inFence = false;
  let fenceChar = "";
  let fenceLen = 0;
  for (let index = 0; index < lines.length; index++) {
    const line = lines[index];
    const fence = line.match(/^ {0,3}(`{3,}|~{3,})/);
    if (fence) {
      const ch = fence[1][0];
      const len = fence[1].length;
      if (!inFence) {
        inFence = true;
        fenceChar = ch;
        fenceLen = len;
        visitor({ line, index, inFence: true, isFenceLine: true });
        continue;
      }
      if (ch === fenceChar && len >= fenceLen && /^\s*$/.test(line.slice(fence[0].length))) {
        inFence = false;
        fenceChar = "";
        fenceLen = 0;
        visitor({ line, index, inFence: false, isFenceLine: true });
        continue;
      }
    }
    visitor({ line, index, inFence, isFenceLine: false });
  }
}

/**
 * Compute a GitHub-compatible Markdown heading slug.
 * Preserves underscores and keeps consecutive/edge hyphens as GitHub does.
 * @param {string} text
 * @returns {string}
 */
export function githubSlug(text) {
  return text
    .trim()
    .toLowerCase()
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .replace(/\s+/g, "-");
}

/**
 * Extract all heading slugs from a Markdown document, supporting ATX headings
 * (up to 3 leading spaces), Setext headings (`===` / `---`), fenced code blocks,
 * and collision-safe duplicate suffixes (`-1`, `-2`, ...).
 * @param {string} markdown
 * @returns {Set<string>}
 */
export function extractMarkdownAnchors(markdown) {
  const anchors = new Set();
  const lines = markdown.split(/\r?\n/);
  const fenceFlags = new Array(lines.length).fill(false);
  const isFenceLineFlags = new Array(lines.length).fill(false);
  forEachMarkdownLine(markdown, ({ index, inFence, isFenceLine }) => {
    fenceFlags[index] = inFence;
    isFenceLineFlags[index] = isFenceLine;
  });

  const addHeading = rawText => {
    const base = githubSlug(rawText);
    if (!base) return;
    if (!anchors.has(base)) {
      anchors.add(base);
      return;
    }
    let suffix = 1;
    while (anchors.has(`${base}-${suffix}`)) {
      suffix += 1;
    }
    anchors.add(`${base}-${suffix}`);
  };

  for (let i = 0; i < lines.length; i++) {
    if (fenceFlags[i] || isFenceLineFlags[i]) continue;
    const line = lines[i];
    const atx = line.match(/^ {0,3}#{1,6}\s+(.+?)\s*#*\s*$/);
    if (atx) {
      addHeading(atx[1]);
      continue;
    }
    if (
      i + 1 < lines.length &&
      !fenceFlags[i + 1] &&
      !isFenceLineFlags[i + 1] &&
      /\S/.test(line) &&
      !/^ {0,3}(?:>|[-*+]\s|\d+\.\s|\[[^\]]+\]:)/.test(line) &&
      /^ {0,3}(?:=+|-+)\s*$/.test(lines[i + 1])
    ) {
      addHeading(line);
      i += 1;
    }
  }
  return anchors;
}

/**
 * Strip fenced code blocks and inline code spans from Markdown before scanning links.
 * @param {string} markdown
 * @returns {string}
 */
function stripCodeFromMarkdown(markdown) {
  const out = [];
  forEachMarkdownLine(markdown, ({ line, inFence, isFenceLine }) => {
    if (!inFence && !isFenceLine) {
      out.push(line.replace(/`[^`]*`/g, ""));
    }
  });
  return out.join("\n");
}

/**
 * Recursively collect files matching `predicate` under `dir`.
 * @param {string} dir
 * @param {(relPath: string) => boolean} predicate
 * @param {string} [rootDir]
 * @returns {string[]}
 */
export function walkFiles(dir, predicate, rootDir = dir) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  const entries = fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name));
  for (const entry of entries) {
    if (entry.name === "node_modules" || entry.name === "target" || entry.name === ".git") {
      continue;
    }
    const abs = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkFiles(abs, predicate, rootDir));
    } else if (entry.isFile()) {
      const rel = path.relative(rootDir, abs).split(path.sep).join("/");
      if (predicate(rel)) out.push(rel);
    }
  }
  return out;
}

/**
 * Return all Rust source files under `src/` and `crates/`.
 * @param {string} root
 * @returns {string[]}
 */
function rustSourceFiles(root) {
  return [
    ...walkFiles(path.join(root, "src"), rel => rel.endsWith(".rs"), root),
    ...walkFiles(path.join(root, "crates"), rel => rel.endsWith(".rs"), root),
  ];
}

/**
 * Read a UTF-8 file or return `null` when absent.
 * @param {string} absPath
 * @returns {string | null}
 */
function readIfExists(absPath) {
  return fs.existsSync(absPath) ? fs.readFileSync(absPath, "utf8") : null;
}

/**
 * Advance past a Rust string, raw string, byte string, or character literal starting at `index`.
 * Returns the index of the first character after the literal, or `-1` if `source[index]` does not
 * start a literal (for example a lifetime like `'a` or `'static`).
 * @param {string} source
 * @param {number} index
 * @returns {number}
 */
function advanceRustLiteral(source, index) {
  const ch = source[index];
  // Normal string literal `"..."` or byte string `b"..."`.
  if (ch === '"') {
    let i = index + 1;
    while (i < source.length) {
      if (source[i] === "\\") i += 2;
      else if (source[i] === '"') return i + 1;
      else i += 1;
    }
    return source.length;
  }
  // Raw string literal `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
  if (ch === "r" || ((ch === "b" || ch === "c") && source[index + 1] === "r")) {
    let i = ch === "r" ? index + 1 : index + 2;
    let hashes = 0;
    while (source[i] === "#") {
      hashes += 1;
      i += 1;
    }
    if (source[i] === '"') {
      const prev = index > 0 ? source[index - 1] : "";
      if (!/[A-Za-z0-9_]/.test(prev)) {
        i += 1;
        const closing = '"' + "#".repeat(hashes);
        const end = source.indexOf(closing, i);
        return end === -1 ? source.length : end + closing.length;
      }
    }
  }
  // Character literal `'x'`, `'\''`, `'\x29'`, `'\u{29}'` (not a lifetime `'a` or `'static`).
  if (ch === "'") {
    if (source[index + 1] === "\\") {
      let i = index + 2;
      while (i < source.length && source[i] !== "'" && source[i] !== "\n") {
        i += 1;
      }
      if (source[i] === "'") return i + 1;
    } else if (index + 2 < source.length && source[index + 1] !== "\n" && source[index + 2] === "'") {
      return index + 3;
    }
  }
  return -1;
}

/**
 * Strip `//` line comments and nested block comments from Rust source while preserving
 * string/raw-string/char literals and line numbers.
 * @param {string} source
 * @returns {string}
 */
export function stripRustComments(source) {
  let out = "";
  let i = 0;
  while (i < source.length) {
    const litEnd = advanceRustLiteral(source, i);
    if (litEnd !== -1) {
      out += source.slice(i, litEnd);
      i = litEnd;
      continue;
    }
    if (source[i] === "/" && source[i + 1] === "/") {
      const nl = source.indexOf("\n", i + 2);
      if (nl === -1) break;
      out += "\n";
      i = nl + 1;
      continue;
    }
    if (source[i] === "/" && source[i + 1] === "*") {
      let depth = 1;
      i += 2;
      while (i < source.length && depth > 0) {
        if (source[i] === "/" && source[i + 1] === "*") {
          depth += 1;
          i += 2;
        } else if (source[i] === "*" && source[i + 1] === "/") {
          depth -= 1;
          i += 2;
        } else {
          if (source[i] === "\n") out += "\n";
          i += 1;
        }
      }
      continue;
    }
    out += source[i];
    i += 1;
  }
  return out;
}

/**
 * Strip `#` comments from TOML while respecting basic/literal strings.
 * @param {string} toml
 * @returns {string}
 */
function stripTomlComments(toml) {
  return toml
    .split(/\r?\n/)
    .map(line => {
      let quote = "";
      for (let i = 0; i < line.length; i++) {
        const ch = line[i];
        if (quote === '"' && ch === "\\") i += 1;
        else if (quote) {
          if (ch === quote) quote = "";
        } else if (ch === '"' || ch === "'") {
          quote = ch;
        } else if (ch === "#") {
          return line.slice(0, i);
        }
      }
      return line;
    })
    .join("\n");
}

/**
 * Extract all target names from a `make ...` command line (ignoring flags and `VAR=val`).
 * @param {string} restOfCommand
 * @returns {string[]}
 */
function extractMakeTargets(restOfCommand) {
  const withoutComment = restOfCommand.replace(/\s+#.*$/, "");
  const commandPart = withoutComment.split(/&&|\|\||[;|]/)[0];
  const tokens = commandPart.trim().split(/\s+/).filter(Boolean);
  const targets = [];
  let skipNext = false;
  for (const token of tokens) {
    if (skipNext) {
      skipNext = false;
      continue;
    }
    if (token === "-C" || token === "-f" || token === "-j" || token === "-I" || token === "-o" || token === "-W") {
      skipNext = true;
      continue;
    }
    if (token.startsWith("-") || token.includes("=")) continue;
    if (/^[a-z][a-z0-9_-]*$/.test(token)) {
      targets.push(token);
    }
  }
  return targets;
}

/**
 * Eval 1: Every `make <target>` cited in AGENTS.md / development.md exists in Makefile.
 * @param {string} root
 */
export function checkAgentsMakefileTargets(root) {
  const makefile = readIfExists(path.join(root, "Makefile"));
  if (makefile === null) {
    return { pass: false, details: ["missing Makefile"] };
  }
  const targets = new Set(
    [...makefile.matchAll(/^([A-Za-z0-9_.-]+):(?!=)/gm)].map(m => m[1]),
  );
  const missing = [];
  let checked = 0;
  for (const doc of ["AGENTS.md", "development.md"]) {
    const text = readIfExists(path.join(root, doc));
    if (text === null) {
      missing.push(`missing ${doc}`);
      continue;
    }
    forEachMarkdownLine(text, ({ line, inFence, isFenceLine }) => {
      if (isFenceLine) return;
      if (inFence) {
        const cmd = line.match(/^\s*make\s+(.+)$/);
        if (cmd) {
          for (const target of extractMakeTargets(cmd[1])) {
            checked += 1;
            if (!targets.has(target)) {
              missing.push(`${doc} references unknown Makefile target \`make ${target}\``);
            }
          }
        }
      } else {
        for (const match of line.matchAll(/`make\s+([^`]+)`/g)) {
          for (const target of extractMakeTargets(match[1])) {
            checked += 1;
            if (!targets.has(target)) {
              missing.push(`${doc} references unknown Makefile target \`make ${target}\``);
            }
          }
        }
      }
    });
  }
  if (checked === 0) {
    return { pass: false, details: ["no `make <target>` references found in AGENTS.md or development.md"] };
  }
  return {
    pass: missing.length === 0,
    details: missing.length === 0 ? [`verified ${checked} Makefile target references`] : missing,
  };
}

/**
 * Eval 2: Every relative Markdown link (inline and reference-style) in AGENTS.md, README.md,
 * development.md, and docs/*.md resolves to an existing file (and existing heading anchor).
 * @param {string} root
 * @param {string[]} [docFiles]
 */
export function checkMarkdownLinks(root, docFiles) {
  const files = docFiles ?? [
    ...["AGENTS.md", "README.md", "development.md"].filter(f => fs.existsSync(path.join(root, f))),
    ...walkFiles(path.join(root, "docs"), rel => rel.endsWith(".md"), root),
  ];
  const anchorCache = new Map();
  const broken = [];
  let checked = 0;

  const validateTarget = (rel, abs, rawTarget) => {
    if (/^(?:https?:|mailto:|data:)/i.test(rawTarget)) return;
    checked += 1;
    const hashIdx = rawTarget.indexOf("#");
    const pathAndQuery = hashIdx === -1 ? rawTarget : rawTarget.slice(0, hashIdx);
    const rawAnchor = hashIdx === -1 ? "" : rawTarget.slice(hashIdx + 1);
    const rawFile = pathAndQuery.split("?")[0];
    let decodedFile = rawFile;
    let decodedAnchor = rawAnchor;
    try {
      decodedFile = rawFile ? decodeURIComponent(rawFile) : "";
      decodedAnchor = rawAnchor ? decodeURIComponent(rawAnchor) : "";
    } catch {
      broken.push(`${rel}: malformed percent-encoding in link -> ${rawTarget}`);
      return;
    }
    const targetAbs = decodedFile ? path.resolve(path.dirname(abs), decodedFile) : abs;
    const targetRel = path.relative(root, targetAbs).split(path.sep).join("/");
    if (targetRel.startsWith("..")) {
      broken.push(`${rel}: link escapes repository root -> ${rawTarget}`);
      return;
    }
    if (!fs.existsSync(targetAbs)) {
      broken.push(`${rel}: broken link -> ${rawTarget} (resolved ${targetRel})`);
      return;
    }
    if (decodedAnchor && fs.statSync(targetAbs).isFile() && targetAbs.endsWith(".md")) {
      let anchors = anchorCache.get(targetAbs);
      if (!anchors) {
        anchors = extractMarkdownAnchors(fs.readFileSync(targetAbs, "utf8"));
        anchorCache.set(targetAbs, anchors);
      }
      if (!anchors.has(decodedAnchor.toLowerCase())) {
        broken.push(`${rel}: missing heading anchor #${decodedAnchor} in ${targetRel}`);
      }
    }
  };

  for (const rel of files) {
    const abs = path.join(root, rel);
    const raw = readIfExists(abs);
    if (raw === null) {
      broken.push(`missing doc file: ${rel}`);
      continue;
    }
    const text = stripCodeFromMarkdown(raw);
    for (const match of text.matchAll(/!?\[[^\]]*\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g)) {
      validateTarget(rel, abs, match[1]);
    }
    for (const match of text.matchAll(/^ {0,3}\[[^\]]+\]:\s*<?([^>\s]+)>?(?:\s+["'(].*)?$/gm)) {
      validateTarget(rel, abs, match[1]);
    }
  }
  return {
    pass: broken.length === 0,
    details: broken.length === 0 ? [`verified ${checked} local links across ${files.length} docs`] : broken,
  };
}

/**
 * Eval 3: Every script path invoked by Makefile exists on disk.
 * @param {string} root
 */
export function checkMakefileScripts(root) {
  const makefile = readIfExists(path.join(root, "Makefile"));
  if (makefile === null) {
    return { pass: false, details: ["missing Makefile"] };
  }
  const missing = [];
  let checked = 0;
  for (const match of makefile.matchAll(/\b(?:bash|node)\s+(?:--[a-z-]+\s+)*((?:scripts|tools)\/[^\s'"]+)/g)) {
    const scriptRel = match[1];
    checked += 1;
    if (!fs.existsSync(path.join(root, scriptRel))) {
      missing.push(`Makefile invokes missing script: ${scriptRel}`);
    }
  }
  if (checked === 0) {
    return { pass: false, details: ["no script invocations found in Makefile"] };
  }
  return {
    pass: missing.length === 0,
    details: missing.length === 0 ? [`verified ${checked} script references in Makefile`] : missing,
  };
}

/**
 * Eval 4: Frontend strict TypeScript coverage stays at 100% (no unchecked allowlist entries).
 * @param {string} root
 */
export function checkFrontendStrictTsComplete(root) {
  const text = readIfExists(path.join(root, "scripts/frontend-api-contract-test.mjs"));
  if (text === null) {
    return { pass: false, details: ["missing scripts/frontend-api-contract-test.mjs"] };
  }
  const match = text.match(/const ALLOWED_UNCHECKED_FRONTEND_JS\s*=\s*(?:\/\*\*[^*]*\*\/\s*)?\(\s*\[([\s\S]*?)\]\s*\)|const ALLOWED_UNCHECKED_FRONTEND_JS\s*=\s*\[([\s\S]*?)\]/);
  if (!match) {
    return { pass: false, details: ["could not locate ALLOWED_UNCHECKED_FRONTEND_JS in scripts/frontend-api-contract-test.mjs"] };
  }
  const body = (match[1] ?? match[2] ?? "").trim();
  if (body.length > 0) {
    return { pass: false, details: [`ALLOWED_UNCHECKED_FRONTEND_JS is non-empty: [${body}]`] };
  }
  return { pass: true, details: ["ALLOWED_UNCHECKED_FRONTEND_JS is empty (100% strict TS coverage)"] };
}

/**
 * Eval 5: Workspace clippy.toml actively bans std::sync locks and zero
 * `#[allow(clippy::too_many_arguments)]` suppressions exist under src/ or crates/.
 * @param {string} root
 */
export function checkWorkspaceHygiene(root) {
  const failures = [];
  const rawClippy = readIfExists(path.join(root, "clippy.toml"));
  if (rawClippy === null) {
    return { pass: false, details: ["missing clippy.toml"] };
  }
  const activeClippy = stripTomlComments(rawClippy);
  const disallowedBlock = activeClippy.match(/disallowed-types\s*=\s*\[([\s\S]*?)\]/)?.[1] ?? "";
  const activePaths = new Set(
    [...disallowedBlock.matchAll(/path\s*=\s*"([^"]+)"/g)].map(m => m[1]),
  );
  for (const banned of ["std::sync::Mutex", "std::sync::RwLock"]) {
    if (!activePaths.has(banned)) {
      failures.push(`clippy.toml disallowed-types no longer actively bans ${banned}`);
    }
  }
  const rustFiles = rustSourceFiles(root);
  for (const rel of rustFiles) {
    const text = stripRustComments(fs.readFileSync(path.join(root, rel), "utf8"));
    if (/#!?\[(?:allow|expect)\([^\]]*clippy::too_many_arguments/.test(text)) {
      failures.push(`${rel} contains clippy::too_many_arguments suppression`);
    }
  }
  return {
    pass: failures.length === 0,
    details: failures.length === 0
      ? [`verified active std::sync lock bans in clippy.toml and 0 too_many_arguments suppressions across ${rustFiles.length} Rust files`]
      : failures,
  };
}

/**
 * Check whether comment-stripped Rust source declares a non-ignored `#[test]` / `#[tokio::test]`
 * function named `fnName`.
 * @param {string} strippedSource
 * @param {string} fnName
 * @returns {boolean}
 */
function hasActiveRustTestFn(strippedSource, fnName) {
  const syncDecl = `fn ${fnName}(`;
  const asyncDecl = `async fn ${fnName}(`;
  let sawTestAttr = false;
  let sawDisablingAttr = false;
  for (const rawLine of strippedSource.split(/\r?\n/)) {
    const trimmed = rawLine.trim();
    if (!trimmed) continue;
    if (trimmed.startsWith("#[")) {
      if (/(?:^#\[(?:tokio::)?test\b|\btest\s*\()/.test(trimmed)) sawTestAttr = true;
      if (/#\[\s*ignore\b/.test(trimmed)) sawDisablingAttr = true;
      continue;
    }
    if (trimmed.includes(syncDecl) || trimmed.includes(asyncDecl)) {
      if (sawTestAttr && !sawDisablingAttr) return true;
    }
    sawTestAttr = false;
    sawDisablingAttr = false;
  }
  return false;
}

/**
 * Eval 6: Every Z3 `.smt2` model under tests/models/ (recursively) is registered in
 * expected-verdicts.tsv and mapped to an active, non-ignored test in tests/smt_conformance.rs.
 * @param {string} root
 */
export function checkSmtConformanceRegistry(root) {
  const modelsDir = path.join(root, "tests/models");
  const models = walkFiles(modelsDir, rel => rel.endsWith(".smt2"), root);
  if (models.length === 0) {
    return { pass: false, details: ["no .smt2 models found under tests/models/"] };
  }
  const manifest = readIfExists(path.join(modelsDir, "expected-verdicts.tsv"));
  if (manifest === null) {
    return { pass: false, details: ["missing tests/models/expected-verdicts.tsv"] };
  }
  const manifestModels = new Set(
    manifest
      .split(/\r?\n/)
      .map(l => l.trim())
      .filter(l => l && !l.startsWith("#"))
      .map(l => l.split(/\t/)[0]),
  );
  const rawConformance = readIfExists(path.join(root, "tests/smt_conformance.rs"));
  if (rawConformance === null) {
    return { pass: false, details: ["missing tests/smt_conformance.rs"] };
  }
  const conformance = stripRustComments(rawConformance);
  const anchorsMatch = conformance.match(/let\s+anchors\s*:[^=]+=\s*&\[([\s\S]*?)\];/);
  const failures = [];
  const registeredAnchors = new Map();
  if (!anchorsMatch) {
    failures.push("tests/smt_conformance.rs missing active `anchors` registry table");
  } else {
    const entryRe = /\(\s*"([^"]+\.smt2)"\s*,\s*&\[([\s\S]*?)\]\s*,?\s*\)/g;
    for (const match of anchorsMatch[1].matchAll(entryRe)) {
      const modelPath = match[1];
      const testPairs = [...match[2].matchAll(/\(\s*"([^"]+)"\s*,\s*"([^"]+)"\s*,?\s*\)/g)].map(
        m => [m[1], m[2]],
      );
      registeredAnchors.set(modelPath, testPairs);
    }
  }
  const sourceCache = new Map();
  for (const model of models) {
    if (!manifestModels.has(model)) {
      failures.push(`${model} is missing from tests/models/expected-verdicts.tsv`);
    }
    const pairs = registeredAnchors.get(model);
    if (!pairs || pairs.length === 0) {
      failures.push(`${model} is not registered with a conformance test anchor in tests/smt_conformance.rs`);
      continue;
    }
    for (const [testFile, fnName] of pairs) {
      let stripped = sourceCache.get(testFile);
      if (stripped === undefined) {
        const content = readIfExists(path.join(root, testFile));
        stripped = content === null ? null : stripRustComments(content);
        sourceCache.set(testFile, stripped);
      }
      if (stripped === null) {
        failures.push(`${model} anchor file missing: ${testFile}`);
      } else if (!hasActiveRustTestFn(stripped, fnName)) {
        failures.push(`${model} anchor test \`${fnName}\` missing or ignored in ${testFile}`);
      }
    }
  }
  return {
    pass: failures.length === 0,
    details: failures.length === 0
      ? [`verified all ${models.length} Z3 models are registered in expected-verdicts.tsv with active Rust conformance tests`]
      : failures,
  };
}

/**
 * Eval 7: `scripts/select-checks.sh` classifies every core repository surface without
 * falling through to the unclassified-path wildcard.
 * @param {string} root
 */
export function checkSelectorRouting(root) {
  if (!fs.existsSync(path.join(root, "scripts/select-checks.sh"))) {
    return { pass: false, details: ["missing scripts/select-checks.sh"] };
  }
  const samples = [
    ["development.md", "contracts"],
    ["docs/DEPENDENCY-PINS.md", "contracts"],
    [".cargo/mutants.toml", "contracts"],
    ["tools/agent-evals/run.mjs", "contracts"],
    [".github/workflows/pullfrog.yml", "pullfrog"],
    ["frontend/app.js", "frontend"],
    ["src/db.rs", "core"],
    ["migrations/guild/0016_baseline.sql", "core"],
    ["crates/api/src/lib.rs", "api-test"],
    ["crates/bot/src/main.rs", "bot-test"],
    ["crates/runtime/src/lib.rs", "runtime"],
    ["crates/updater/src/lib.rs", "updater"],
    ["crates/integration-tests/src/lib.rs", "integration"],
    ["tests/property_invariants.rs", "core"],
  ];
  const failures = [];
  for (const [samplePath, expectedGroup] of samples) {
    const res = spawnSync("bash", ["scripts/select-checks.sh", "plan", "--files", samplePath], {
      cwd: root,
      encoding: "utf8",
    });
    if (res.status !== 0) {
      failures.push(`select-checks.sh failed for ${samplePath}: ${res.stderr.trim()}`);
      continue;
    }
    if (res.stderr.includes("unclassified path:")) {
      failures.push(`${samplePath} fell through to unclassified path`);
      continue;
    }
    const groups = new Set(res.stdout.trim().split(/\s+/).filter(Boolean));
    if (!groups.has(expectedGroup)) {
      failures.push(`${samplePath} selected [${[...groups].join(", ")}], expected to include ${expectedGroup}`);
    }
  }
  return {
    pass: failures.length === 0,
    details: failures.length === 0 ? [`verified selector routing for ${samples.length} repository surfaces`] : failures,
  };
}

/**
 * Eval 8: Property shrinker harness + meta-test exist in active code and `.cargo/mutants.toml` targets valid files.
 * @param {string} root
 */
export function checkPropertyShrinkerAndMutants(root) {
  const failures = [];
  const rawProp = readIfExists(path.join(root, "tests/property_invariants.rs"));
  if (rawProp === null) {
    failures.push("missing tests/property_invariants.rs");
  } else {
    const activeProp = stripRustComments(rawProp);
    if (!/\btrait\s+Shrink\b/.test(activeProp)) {
      failures.push("tests/property_invariants.rs missing active `trait Shrink`");
    }
    if (!/\bfn\s+run_property\b/.test(activeProp)) {
      failures.push("tests/property_invariants.rs missing active `fn run_property`");
    }
    if (!hasActiveRustTestFn(activeProp, "shrinker_minimizes_strings_numbers_vecs_and_tuples")) {
      failures.push("tests/property_invariants.rs missing active non-ignored `#[test] fn shrinker_minimizes_strings_numbers_vecs_and_tuples`");
    }
  }
  const rawMutants = readIfExists(path.join(root, ".cargo/mutants.toml"));
  if (rawMutants === null) {
    failures.push("missing .cargo/mutants.toml");
  } else {
    const activeMutants = stripTomlComments(rawMutants);
    const examineBlock = activeMutants.match(/^examine_globs\s*=\s*\[([\s\S]*?)\]/m)?.[1];
    if (!examineBlock) {
      failures.push(".cargo/mutants.toml missing active examine_globs");
    } else {
      const globs = [...examineBlock.matchAll(/"([^"]+)"/g)].map(m => m[1]);
      if (globs.length === 0) failures.push(".cargo/mutants.toml examine_globs is empty");
      for (const file of globs) {
        if (!fs.existsSync(path.join(root, file))) {
          failures.push(`.cargo/mutants.toml examine_globs entry missing on disk: ${file}`);
        }
      }
    }
  }
  return {
    pass: failures.length === 0,
    details: failures.length === 0 ? ["verified active property shrinker harness and .cargo/mutants.toml targets"] : failures,
  };
}

/**
 * Scan balanced Rust parenthesized text starting just after `(`, skipping strings,
 * raw strings, and char literals. Returns the end index (just after matching `)`).
 * @param {string} source
 * @param {number} startAfterOpen
 * @returns {number}
 */
function scanBalancedRustParens(source, startAfterOpen) {
  let i = startAfterOpen;
  let depth = 1;
  while (i < source.length && depth > 0) {
    const litEnd = advanceRustLiteral(source, i);
    if (litEnd !== -1) {
      i = litEnd;
      continue;
    }
    if (source[i] === "(") depth += 1;
    else if (source[i] === ")") depth -= 1;
    i += 1;
  }
  return i;
}

/**
 * Inspect Rust source text for `#[tracing::instrument(... skip_all ... fields(...))]`
 * containing bare identifiers (which tracing-attributes treats as `Empty` unless explicitly
 * written as `name = value` or `name = tracing::field::Empty`).
 * @param {string} relPath
 * @param {string} source
 * @returns {string[]}
 */
export function findBareTracingInstrumentFields(relPath, source) {
  const stripped = stripRustComments(source);
  const violations = [];
  const attrRe = /#\[tracing::instrument\(/g;
  let match;
  while ((match = attrRe.exec(stripped)) !== null) {
    const bodyStart = match.index + match[0].length;
    const afterClose = scanBalancedRustParens(stripped, bodyStart);
    const body = stripped.slice(bodyStart, afterClose - 1);
    if (!/\bskip_all\b/.test(body)) continue;
    const fieldsIdx = body.search(/\bfields\s*\(/);
    if (fieldsIdx === -1) continue;
    const openParen = body.indexOf("(", fieldsIdx);
    const afterFieldsClose = scanBalancedRustParens(body, openParen + 1);
    const fieldsBody = body.slice(openParen + 1, afterFieldsClose - 1);

    // Split top-level comma-separated entries inside fields(...), respecting Rust literals and brackets.
    const entries = [];
    let start = 0;
    let eDepth = 0;
    let k = 0;
    while (k < fieldsBody.length) {
      const litEnd = advanceRustLiteral(fieldsBody, k);
      if (litEnd !== -1) {
        k = litEnd;
        continue;
      }
      const ch = fieldsBody[k];
      if (ch === "(" || ch === "[" || ch === "{") eDepth += 1;
      else if (ch === ")" || ch === "]" || ch === "}") eDepth -= 1;
      else if (ch === "," && eDepth === 0) {
        entries.push(fieldsBody.slice(start, k).trim());
        start = k + 1;
      }
      k += 1;
    }
    const tail = fieldsBody.slice(start).trim();
    if (tail) entries.push(tail);

    const line = stripped.slice(0, match.index).split(/\r?\n/).length;
    for (const entry of entries) {
      if (!entry) continue;
      if (!entry.includes("=")) {
        violations.push(
          `${relPath}:${line}: bare field \`${entry}\` under skip_all evaluates to Empty; bind explicitly (\`${entry} = ${entry}\` or \`${entry} = tracing::field::Empty\`)`,
        );
      }
    }
  }
  return violations;
}

/**
 * Eval 9: Every `#[tracing::instrument(skip_all, fields(...))]` in src/ and crates/
 * binds every field explicitly (no accidental bare `Empty` fields).
 * @param {string} root
 */
export function checkTracingInstrumentFields(root) {
  const rustFiles = rustSourceFiles(root);
  const violations = [];
  let instrumentedCount = 0;
  for (const rel of rustFiles) {
    const text = stripRustComments(fs.readFileSync(path.join(root, rel), "utf8"));
    const matches = text.match(/#\[tracing::instrument\(/g);
    if (!matches) continue;
    instrumentedCount += matches.length;
    violations.push(...findBareTracingInstrumentFields(rel, text));
  }
  if (instrumentedCount === 0) {
    return { pass: false, details: ["no #[tracing::instrument(...)] sites found in src/ or crates/"] };
  }
  return {
    pass: violations.length === 0,
    details: violations.length === 0
      ? [`verified ${instrumentedCount} #[tracing::instrument] sites have no bare skip_all fields`]
      : violations,
  };
}

export const EVAL_CASES = [
  {
    id: "agents-makefile-targets-exist",
    category: "docs-grounding",
    description: "Every `make <target>` cited in AGENTS.md and development.md exists in Makefile",
    run: checkAgentsMakefileTargets,
  },
  {
    id: "docs-local-links-resolve",
    category: "docs-grounding",
    description: "Every relative Markdown link and heading anchor in repo docs resolves",
    run: checkMarkdownLinks,
  },
  {
    id: "makefile-script-paths-exist",
    category: "docs-grounding",
    description: "Every script invoked by Makefile exists on disk",
    run: checkMakefileScripts,
  },
  {
    id: "frontend-strict-ts-complete",
    category: "architecture",
    description: "ALLOWED_UNCHECKED_FRONTEND_JS remains empty (100% strict TS coverage)",
    run: checkFrontendStrictTsComplete,
  },
  {
    id: "workspace-lock-and-arg-hygiene",
    category: "architecture",
    description: "clippy.toml actively bans std::sync locks and zero too_many_arguments suppressions remain",
    run: checkWorkspaceHygiene,
  },
  {
    id: "smt-models-have-conformance-coverage",
    category: "architecture",
    description: "Every Z3 .smt2 model is registered in expected-verdicts.tsv with an active conformance test",
    run: checkSmtConformanceRegistry,
  },
  {
    id: "selector-routes-every-surface",
    category: "governance",
    description: "scripts/select-checks.sh classifies core repo surfaces without wildcard fallthrough",
    run: checkSelectorRouting,
  },
  {
    id: "property-shrinker-and-mutants-valid",
    category: "governance",
    description: "Active property shrinker meta-test is present and .cargo/mutants.toml targets exist",
    run: checkPropertyShrinkerAndMutants,
  },
  {
    id: "tracing-instrument-no-bare-fields",
    category: "governance",
    description: "All #[tracing::instrument(skip_all, fields(...))] sites bind fields explicitly",
    run: checkTracingInstrumentFields,
  },
];
