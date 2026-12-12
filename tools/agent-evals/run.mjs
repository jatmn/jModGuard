#!/usr/bin/env node
import path from "node:path";
import { fileURLToPath } from "node:url";
import { EVAL_CASES } from "./checks.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");

function parseArgs(argv) {
  let json = false;
  let list = false;
  let filter = "";
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--json") {
      json = true;
    } else if (arg === "--list") {
      list = true;
    } else if (arg === "--filter") {
      const value = argv[i + 1];
      if (!value || value.startsWith("-")) {
        throw new Error("--filter requires a non-empty value");
      }
      filter = value;
      i += 1;
    } else if (arg === "--help" || arg === "-h") {
      console.log("Usage: node tools/agent-evals/run.mjs [--json] [--list] [--filter <substring>]");
      process.exit(0);
    } else {
      throw new Error(`unknown argument: ${arg}`);
    }
  }
  return { json, list, filter };
}

let opts;
try {
  opts = parseArgs(process.argv.slice(2));
} catch (error) {
  console.error(`agent-evals: ${error.message}`);
  process.exit(2);
}

const needle = opts.filter.toLowerCase();
const selected = opts.filter
  ? EVAL_CASES.filter(
      c => c.id.toLowerCase().includes(needle) || c.category.toLowerCase().includes(needle),
    )
  : EVAL_CASES;

if (selected.length === 0) {
  console.error(`agent-evals: --filter ${JSON.stringify(opts.filter)} matched 0 cases`);
  process.exit(2);
}

if (opts.list) {
  if (opts.json) {
    console.log(
      JSON.stringify(
        selected.map(({ id, category, description }) => ({ id, category, description })),
        null,
        2,
      ),
    );
  } else {
    for (const c of selected) {
      console.log(`${c.category}/${c.id} - ${c.description}`);
    }
  }
  process.exit(0);
}

const results = [];
let passed = 0;
let failed = 0;

for (const evalCase of selected) {
  const outcome = evalCase.run(root);
  if (outcome.pass) passed += 1;
  else failed += 1;
  results.push({
    id: evalCase.id,
    category: evalCase.category,
    description: evalCase.description,
    pass: outcome.pass,
    details: outcome.details,
  });
}

if (opts.json) {
  console.log(
    JSON.stringify(
      {
        schema: 1,
        passed,
        failed,
        total: results.length,
        cases: results,
      },
      null,
      2,
    ),
  );
} else {
  for (const r of results) {
    const tag = r.pass ? "PASS" : "FAIL";
    console.log(`[${tag}] ${r.category}/${r.id}`);
    for (const detail of r.details) {
      console.log(`       ${detail}`);
    }
  }
  console.log(`agent-evals: ${passed}/${results.length} passed (${failed} failed)`);
}

process.exit(failed === 0 ? 0 : 1);
