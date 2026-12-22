import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";

const EXPORT_DECL = /^export (?:async )?(?:function|const|let|class) ([A-Za-z_][A-Za-z0-9_]*)/gm;

function isStateSuite(filename) {
    const path = filename.replaceAll("\\", "/");
    return /\/scripts\/frontend-state-tests\/[^/]+\.mjs$/.test(path) && !path.endsWith("/shared.mjs");
}

function exportedHelpers(filename) {
    const source = readFileSync(join(dirname(filename), "shared.mjs"), "utf8");
    return new Set([...source.matchAll(EXPORT_DECL)].map((match) => match[1]));
}

function isFunctionInit(node) {
    return node?.type === "ArrowFunctionExpression" || node?.type === "FunctionExpression";
}

function helperParams(node) {
    if (node.type === "FunctionDeclaration") return node.params;
    if (node.type === "VariableDeclarator" && isFunctionInit(node.init)) return node.init.params;
    return [];
}

function ownBodyText(context, node) {
    const fn = node.type === "FunctionDeclaration" ? node : node.init;
    if (!fn?.body) return "";
    if (fn.body.type !== "BlockStatement") return context.sourceCode.getText(fn.body);
    const [only] = fn.body.body;
    if (fn.body.body.length === 1 && only?.type === "ReturnStatement" && only.argument) {
        return context.sourceCode.getText(only.argument);
    }
    return "";
}

function looksLikeButtonLookup(text) {
    const filtered = /\.filter\s*\(/.test(text);
    const firstMatch = /(?:\[0\]|\.at\s*\(\s*0\s*\))/.test(text);
    // Collectors that keep every match are a different helper from button().
    if (filtered && !firstMatch) return false;
    const searchesRoot = /\bfindNode\s*\(/.test(text) || /\.querySelectorAll\s*\(\s*['"]button['"]\s*\)/.test(text);
    const buttonNode = /localName\s*===\s*['"]button['"]/.test(text) || /\.querySelectorAll\s*\(\s*['"]button['"]\s*\)/.test(text);
    const byText = /\btextContent\b/.test(text) || /\btextOf\s*\(/.test(text);
    const singleMatch = /\bfindNode\s*\(/.test(text) || /\.find\s*\(/.test(text) || (filtered && firstMatch);
    return searchesRoot && buttonNode && byText && singleMatch;
}

function looksLikeButtonClick(text) {
    if (!/\bfire\s*\(/.test(text) || !/['"]click['"]/.test(text)) return false;
    return looksLikeButtonLookup(text) || /\b(?:btn|button|buttonIn|clickBtn)\s*\(/.test(text);
}

function report(context, node, messageId, data) {
    context.report({ node, messageId, data });
}

export default {
    meta: {
        type: "problem",
        docs: {
            description: "Keep frontend state-test suites on the helpers exported by shared.mjs.",
        },
        messages: {
            redefined: "Import {{name}} from scripts/frontend-state-tests/shared.mjs instead of redefining it.",
            buttonLookup: "Use button from scripts/frontend-state-tests/shared.mjs instead of a local button-by-text lookup.",
            buttonClick: "Use clickButton from scripts/frontend-state-tests/shared.mjs instead of a local button click helper.",
        },
        schema: [],
    },
    create(context) {
        const filename = context.filename ?? "";
        if (!isStateSuite(filename)) return {};
        const exported = exportedHelpers(filename);

        const inspect = (node, name) => {
            if (!name) return;
            if (exported.has(name)) {
                report(context, node, "redefined", { name });
                return;
            }
            if (helperParams(node).length !== 2) return;
            const text = ownBodyText(context, node);
            if (!text) return;
            if (looksLikeButtonClick(text)) {
                report(context, node, "buttonClick");
                return;
            }
            if (looksLikeButtonLookup(text)) report(context, node, "buttonLookup");
        };

        return {
            FunctionDeclaration(node) {
                inspect(node, node.id?.name);
            },
            VariableDeclarator(node) {
                if (node.id.type !== "Identifier" || !isFunctionInit(node.init)) return;
                inspect(node, node.id.name);
            },
        };
    },
};
