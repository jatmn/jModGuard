import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

/**
 * Compute a GitHub-compatible Markdown heading slug.
 * @param {string} text
 * @returns {string}
 */
export function githubSlug(text) {
  return text
    .trim()
    .toLowerCase()
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/[^\p{L}\p{N}\s-]/gu, "")
    .replace(/\s+/g, "-")
    .replace(/-+/g, "-")
    .replace(/^-|-$/g, "");
}

/**
 * Extract all heading slugs from a Markdown document, respecting fenced code blocks
 * and GitHub duplicate-heading suffixes (`-1`, `-2`, ...).
 * @param {string} markdown
 * @returns {Set<string>}
 */
export function extractMarkdownAnchors(markdown) {
  const anchors = new Set();
  const counts = new Map();
  let inFence = false;
  let fenceChar = "";
  for (const rawLine of markdown.split(/\r?\n/)) {
    const fence = rawLine.match(/^\s*(`{3,}|~{3,})/);
    if (fence) {
      if (!inFence) {
        inFence = true;
        fenceChar = fence[1][0];
      } else if (fence[1][0] === fenceChar) {
        inFence = false;
        fenceChar = "";
      }
      continue;
    }
    if (inFence) continue;
    const heading = rawLine.match(/^#{1,6}\s+(.+?)\s*#*\s*$/);
    if (!heading) continue;
    const base = githubSlug(heading[1]);
    if (!base) continue;
    const seen = counts.get(base) ?? 0;
    counts.set(base, seen + 1);
    anchors.add(seen === 0 ? base : `${base}-${seen}`);
  }
  return anchors;
}

/**
 * Strip fenced code blocks and inline code spans from Markdown before scanning links.
 * @param {string} markdown
 * @returns {string}
 */
function stripCodeFromMarkdown(markdown) {
  const lines = [];
  let inFence = false;
  let fenceChar = "";
  for (const line of markdown.split(/\r?\n/)) {
    const fence = line.match(/^\s*(`{3,}|~{3,})/);
    if (fence) {
      if (!inFence) {
        inFence = true;
        fenceChar = fence[1][0];
      } else if (fence[1][0] === fenceChar) {
        inFence = false;
        fenceChar = "";
      }
      continue;
    }
    if (!inFence) {
      lines.push(line.replace(/`[^`]*`/g, ""));
    }
  }
  return lines.join("\n");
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
 * Eval 1: Every `make <target>` cited in AGENTS.md / development.md exists in Makefile.
 * @param {string} root
 */
export function checkAgentsMakefileTargets(root) {
  const makefilePath = path.join(root, "Makefile");
  if (!fs.existsSync(makefilePath)) {
    return { pass: false, details: ["missing Makefile"] };
  }
  const makefile = fs.readFileSync(makefilePath, "utf8");
  const targets = new Set(
    [...makefile.matchAll(/^([A-Za-z0-9_.-]+):(?!=)/gm)].map(m => m[1]),
  );
  const missing = [];
  let checked = 0;
  for (const doc of ["AGENTS.md", "development.md"]) {
    const abs = path.join(root, doc);
    if (!fs.existsSync(abs)) {
      missing.push(`missing ${doc}`);
      continue;
    }
    const text = fs.readFileSync(abs, "utf8");
    let inFence = false;
    let fenceChar = "";
    for (const line of text.split(/\r?\n/)) {
      const fence = line.match(/^\s*(`{3,}|~{3,})/);
      if (fence) {
        if (!inFence) {
          inFence = true;
          fenceChar = fence[1][0];
        } else if (fence[1][0] === fenceChar) {
          inFence = false;
          fenceChar = "";
        }
        continue;
      }
      if (inFence) {
        const cmd = line.match(/^\s*make\s+([a-z][a-z0-9_-]*)\b/);
        if (cmd) {
          checked += 1;
          if (!targets.has(cmd[1])) {
            missing.push(`${doc} references unknown Makefile target \`make ${cmd[1]}\``);
          }
        }
      } else {
        for (const match of line.matchAll(/`make\s+([a-z][a-z0-9_-]*)(?:\s[^`]*)?`/g)) {
          checked += 1;
          if (!targets.has(match[1])) {
            missing.push(`${doc} references unknown Makefile target \`make ${match[1]}\``);
          }
        }
      }
    }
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
 * Eval 2: Every relative Markdown link in AGENTS.md, README.md, development.md, and docs/*.md
 * resolves to an existing file (and existing heading anchor when `#anchor` is present).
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
  for (const rel of files) {
    const abs = path.join(root, rel);
    if (!fs.existsSync(abs)) {
      broken.push(`missing doc file: ${rel}`);
      continue;
    }
    const text = stripCodeFromMarkdown(fs.readFileSync(abs, "utf8"));
    for (const match of text.matchAll(/!?\[[^\]]*\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g)) {
      const rawTarget = match[1];
      if (/^(?:https?:|mailto:|data:)/i.test(rawTarget)) continue;
      checked += 1;
      const [pathAndQuery, anchorPart] = rawTarget.split("#");
      const filePart = pathAndQuery.split("?")[0];
      const targetAbs = filePart ? path.resolve(path.dirname(abs), filePart) : abs;
      const targetRel = path.relative(root, targetAbs).split(path.sep).join("/");
      if (targetRel.startsWith("..")) {
        broken.push(`${rel}: link escapes repository root -> ${rawTarget}`);
        continue;
      }
      if (!fs.existsSync(targetAbs)) {
        broken.push(`${rel}: broken link -> ${rawTarget} (resolved ${targetRel})`);
        continue;
      }
      if (anchorPart && fs.statSync(targetAbs).isFile() && targetAbs.endsWith(".md")) {
        let anchors = anchorCache.get(targetAbs);
        if (!anchors) {
          anchors = extractMarkdownAnchors(fs.readFileSync(targetAbs, "utf8"));
          anchorCache.set(targetAbs, anchors);
        }
        if (!anchors.has(anchorPart.toLowerCase())) {
          broken.push(`${rel}: missing heading anchor #${anchorPart} in ${targetRel}`);
        }
      }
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
  const makefilePath = path.join(root, "Makefile");
  const makefile = fs.readFileSync(makefilePath, "utf8");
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
  const contractPath = path.join(root, "scripts/frontend-api-contract-test.mjs");
  const text = fs.readFileSync(contractPath, "utf8");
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
 * Eval 5: Workspace clippy.toml keeps std::sync locks disallowed and zero
 * `#[allow(clippy::too_many_arguments)]` suppressions exist under src/ or crates/.
 * @param {string} root
 */
export function checkWorkspaceHygiene(root) {
  const failures = [];
  const clippyToml = fs.readFileSync(path.join(root, "clippy.toml"), "utf8");
  for (const banned of ["std::sync::Mutex", "std::sync::RwLock"]) {
    if (!clippyToml.includes(banned)) {
      failures.push(`clippy.toml no longer bans ${banned}`);
    }
  }
  const rustFiles = [
    ...walkFiles(path.join(root, "src"), rel => rel.endsWith(".rs"), root),
    ...walkFiles(path.join(root, "crates"), rel => rel.endsWith(".rs"), root),
  ];
  for (const rel of rustFiles) {
    const text = fs.readFileSync(path.join(root, rel), "utf8");
    if (/#!?\[(?:allow|expect)\([^\]]*clippy::too_many_arguments/.test(text)) {
      failures.push(`${rel} contains clippy::too_many_arguments suppression`);
    }
  }
  return {
    pass: failures.length === 0,
    details: failures.length === 0
      ? [`verified std::sync lock bans in clippy.toml and 0 too_many_arguments suppressions across ${rustFiles.length} Rust files`]
      : failures,
  };
}

/**
 * Eval 6: Every Z3 `.smt2` model under tests/models/ is registered in expected-verdicts.tsv
 * and anchored in tests/smt_conformance.rs.
 * @param {string} root
 */
export function checkSmtConformanceRegistry(root) {
  const modelsDir = path.join(root, "tests/models");
  const models = fs
    .readdirSync(modelsDir)
    .filter(name => name.endsWith(".smt2"))
    .sort()
    .map(name => `tests/models/${name}`);
  if (models.length === 0) {
    return { pass: false, details: ["no .smt2 models found under tests/models/"] };
  }
  const manifest = fs.readFileSync(path.join(modelsDir, "expected-verdicts.tsv"), "utf8");
  const manifestModels = new Set(
    manifest
      .split(/\r?\n/)
      .map(l => l.trim())
      .filter(l => l && !l.startsWith("#"))
      .map(l => l.split(/\t/)[0]),
  );
  const conformance = fs.readFileSync(path.join(root, "tests/smt_conformance.rs"), "utf8");
  const failures = [];
  for (const model of models) {
    if (!manifestModels.has(model)) {
      failures.push(`${model} is missing from tests/models/expected-verdicts.tsv`);
    }
    if (!conformance.includes(`"${model}"`)) {
      failures.push(`${model} is not registered in tests/smt_conformance.rs`);
    }
  }
  return {
    pass: failures.length === 0,
    details: failures.length === 0
      ? [`verified all ${models.length} Z3 models are registered in expected-verdicts.tsv and tests/smt_conformance.rs`]
      : failures,
  };
}

/**
 * Eval 7: `scripts/select-checks.sh` classifies every core repository surface without
 * falling through to the unclassified-path wildcard.
 * @param {string} root
 */
export function checkSelectorRouting(root) {
  const samples = [
    ["development.md", "contracts"],
    ["docs/DEPENDENCY-PINS.md", "contracts"],
    [".cargo/mutants.toml", "contracts"],
    ["tools/agent-evals/run.mjs", "contracts"],
    ["frontend/app.js", "frontend"],
    ["src/db.rs", "core"],
    ["crates/api/src/lib.rs", "api-test"],
    ["crates/bot/src/main.rs", "bot-test"],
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
 * Eval 8: Property shrinker harness + meta-test exist and `.cargo/mutants.toml` targets valid files.
 * @param {string} root
 */
export function checkPropertyShrinkerAndMutants(root) {
  const failures = [];
  const propText = fs.readFileSync(path.join(root, "tests/property_invariants.rs"), "utf8");
  for (const marker of ["trait Shrink", "fn run_property", "fn shrinker_minimizes_strings_numbers_vecs_and_tuples"]) {
    if (!propText.includes(marker)) {
      failures.push(`tests/property_invariants.rs missing \`${marker}\``);
    }
  }
  const mutantsToml = fs.readFileSync(path.join(root, ".cargo/mutants.toml"), "utf8");
  const examineBlock = mutantsToml.match(/^examine_globs = \[([\s\S]*?)\]/m)?.[1];
  if (!examineBlock) {
    failures.push(".cargo/mutants.toml missing examine_globs");
  } else {
    const globs = [...examineBlock.matchAll(/"([^"]+)"/g)].map(m => m[1]);
    if (globs.length === 0) failures.push(".cargo/mutants.toml examine_globs is empty");
    for (const file of globs) {
      if (!fs.existsSync(path.join(root, file))) {
        failures.push(`.cargo/mutants.toml examine_globs entry missing on disk: ${file}`);
      }
    }
  }
  return {
    pass: failures.length === 0,
    details: failures.length === 0 ? ["verified property shrinker harness and .cargo/mutants.toml targets"] : failures,
  };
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
  const violations = [];
  const attrRe = /#\[tracing::instrument\(/g;
  let match;
  while ((match = attrRe.exec(source)) !== null) {
    // Skip attributes that appear inside a `//` line comment.
    const lineStart = source.lastIndexOf("\n", match.index) + 1;
    if (source.slice(lineStart, match.index).includes("//")) continue;
    let i = match.index + match[0].length;
    let depth = 1;
    let inString = false;
    while (i < source.length && depth > 0) {
      const ch = source[i];
      if (inString) {
        if (ch === "\\") i += 1;
        else if (ch === '"') inString = false;
      } else if (ch === '"') {
        inString = true;
      } else if (ch === "(") {
        depth += 1;
      } else if (ch === ")") {
        depth -= 1;
      }
      i += 1;
    }
    const body = source.slice(match.index + match[0].length, i - 1);
    if (!/\bskip_all\b/.test(body)) continue;
    const fieldsIdx = body.search(/\bfields\s*\(/);
    if (fieldsIdx === -1) continue;
    const openParen = body.indexOf("(", fieldsIdx);
    let j = openParen + 1;
    let fDepth = 1;
    let fStr = false;
    while (j < body.length && fDepth > 0) {
      const ch = body[j];
      if (fStr) {
        if (ch === "\\") j += 1;
        else if (ch === '"') fStr = false;
      } else if (ch === '"') {
        fStr = true;
      } else if (ch === "(") {
        fDepth += 1;
      } else if (ch === ")") {
        fDepth -= 1;
      }
      j += 1;
    }
    const fieldsBody = body.slice(openParen + 1, j - 1);
    // Split top-level comma-separated entries inside fields(...).
    const entries = [];
    let start = 0;
    let eDepth = 0;
    let eStr = false;
    for (let k = 0; k < fieldsBody.length; k++) {
      const ch = fieldsBody[k];
      if (eStr) {
        if (ch === "\\") k += 1;
        else if (ch === '"') eStr = false;
      } else if (ch === '"') {
        eStr = true;
      } else if (ch === "(" || ch === "[" || ch === "{") {
        eDepth += 1;
      } else if (ch === ")" || ch === "]" || ch === "}") {
        eDepth -= 1;
      } else if (ch === "," && eDepth === 0) {
        entries.push(fieldsBody.slice(start, k).trim());
        start = k + 1;
      }
    }
    const tail = fieldsBody.slice(start).trim();
    if (tail) entries.push(tail);

    const line = source.slice(0, match.index).split(/\r?\n/).length;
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
  const rustFiles = [
    ...walkFiles(path.join(root, "src"), rel => rel.endsWith(".rs"), root),
    ...walkFiles(path.join(root, "crates"), rel => rel.endsWith(".rs"), root),
  ];
  const violations = [];
  let instrumentedCount = 0;
  for (const rel of rustFiles) {
    const text = fs.readFileSync(path.join(root, rel), "utf8");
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
    description: "clippy.toml bans std::sync locks and zero too_many_arguments suppressions remain",
    run: checkWorkspaceHygiene,
  },
  {
    id: "smt-models-have-conformance-coverage",
    category: "architecture",
    description: "Every Z3 .smt2 model is registered in expected-verdicts.tsv and tests/smt_conformance.rs",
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
    description: "Property shrinker meta-test is present and .cargo/mutants.toml targets exist",
    run: checkPropertyShrinkerAndMutants,
  },
  {
    id: "tracing-instrument-no-bare-fields",
    category: "governance",
    description: "All #[tracing::instrument(skip_all, fields(...))] sites bind fields explicitly",
    run: checkTracingInstrumentFields,
  },
];
