import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { buildSync } from "esbuild";

const root = path.resolve(import.meta.dirname, "../..");
const source = path.join(root, "frontend");
const output = path.join(root, "dist/frontend");
fs.mkdirSync(path.join(output, "administration"), { recursive: true });
const bundle = buildSync({
  absWorkingDir: root,
  metafile: true,
  entryPoints: [path.join(source, "app.js"), path.join(source, "administration.js")],
  outdir: output,
  nodePaths: [path.join(import.meta.dirname, "node_modules")],
  bundle: true,
  minify: true,
  platform: "browser",
  format: "esm",
  splitting: true,
  chunkNames: "webui-runtime",
  target: "es2022",
  define: { "process.env.NODE_ENV": '"production"' },
  legalComments: "inline",
});
const jsFiles = Object.keys(bundle.metafile.outputs).map(file => path.relative(output, path.join(root, file)));
if (jsFiles.length !== 3 || !["app.js", "administration.js", "webui-runtime.js"].every(file => jsFiles.includes(file))) {
  throw new Error("WebUI build must emit the two entries and one shared runtime");
}
// Preserve project and dependency license text inside the existing assets.
/** @param {string} directory */
function licenseText(directory) {
  const name = fs.readdirSync(directory).find((name) => /^licen[cs]e(?:\.(?:md|txt))?$/i.test(name));
  if (name) return fs.readFileSync(path.join(directory, name), "utf8").replaceAll("*/", "* /");
  const pkg = JSON.parse(fs.readFileSync(path.join(directory, "package.json"), "utf8"));
  // This locked tarball omits LICENSE. Preserve the notice from the upstream source.
  if (pkg.name === "react-remove-scroll-bar" && pkg.version === "2.3.8") {
    return fs.readFileSync(new URL("./licenses/react-remove-scroll-bar-2.3.8.txt", import.meta.url), "utf8");
  }
  throw new Error("Missing dependency license: " + directory);
}
const projectNotice = "/*! jModGuard\n" + licenseText(root) + "\n*/";
for (const [file, emitted] of Object.entries(bundle.metafile.outputs)) {
  const packages = new Set();
  for (const [name, contribution] of Object.entries(emitted.inputs)) {
    if (!name.includes("node_modules/") || !contribution.bytesInOutput) continue;
    let directory = path.dirname(path.join(root, name));
    while (!fs.existsSync(path.join(directory, "package.json")) || !JSON.parse(fs.readFileSync(path.join(directory, "package.json"), "utf8")).name) {
      directory = path.dirname(directory);
    }
    packages.add(directory);
  }
  const notices = [...packages].sort().map((directory) =>
    "/*! " + path.relative(root, directory) + "\n" + licenseText(directory) + "\n*/").join("\n");
  fs.appendFileSync(path.join(root, file), "\n" + projectNotice + "\n" + notices + "\n");
}
const mantine = fileURLToPath(import.meta.resolve("@mantine/core/styles.css"));
const mantineNotifications = fileURLToPath(import.meta.resolve("@mantine/notifications/styles.layer.css"));
const css = buildSync({
  absWorkingDir: root,
  entryPoints: [path.join(import.meta.dirname, "style.css")],
  outfile: path.join(output, "style.css"),
  bundle: true,
  minify: true,
  metafile: true,
  legalComments: "inline",
  banner: {
    css: projectNotice + "\n/*! @mantine/core\n" + licenseText(path.dirname(mantine)) +
      "\n*/\n/*! @mantine/notifications\n" + licenseText(path.dirname(mantineNotifications)) + "\n*/",
  },
});
// Build-only audit evidence: not included in published assets.
fs.writeFileSync(path.join(root, "dist/webui-metafile.json"),
  JSON.stringify({ js: bundle.metafile, css: css.metafile }, null, 2) + "\n");
for (const name of ["index.html", "administration/index.html"]) {
  fs.copyFileSync(path.join(source, name), path.join(output, name));
}
