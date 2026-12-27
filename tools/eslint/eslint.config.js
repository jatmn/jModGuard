/**
 * Host-only ESLint config for jModGuard browser scripts.
 * Paths are relative to the repository root.
 */
import js from "@eslint/js";
import { defineConfig } from "eslint/config";
import globals from "globals";
import noAdHocApiError from "./no-ad-hoc-api-error.js";
import noAppTab from "./no-app-tab.js";
import noAuthStatusSubstring from "./no-auth-status-substring.js";
import noLocalSharedHelper from "./no-local-shared-helper.js";
import testFlake from "./test-flake.js";

export const frontendTests = [
    "scripts/frontend*-test.mjs",
    "scripts/frontend-state-harness.mjs",
    "scripts/frontend-state-tests/*.mjs",
    "scripts/administration-state-test.mjs",
    "scripts/package-webui-test.mjs",
];

const sharedRules = {
    "no-unused-vars": ["error", {
        args: "all",
        argsIgnorePattern: "^_",
        caughtErrors: "all",
        caughtErrorsIgnorePattern: "^_",
        ignoreRestSiblings: true,
    }],
    "no-empty": ["error", { allowEmptyCatch: true }],
    "preserve-caught-error": "off",
    "eqeqeq": ["error", "always", { null: "ignore" }],
    "no-var": "error",
    "prefer-const": "error",
};

export default defineConfig([
    {
        files: [
            "frontend/**/*.js",
        ],
        extends: [js.configs.recommended],
        languageOptions: {
            ecmaVersion: 2022,
            sourceType: "module",
            globals: {
                ...globals.browser,
            },
        },
        plugins: {
            jmodguard: {
                rules: {
                    "no-ad-hoc-api-error": noAdHocApiError,
                    "no-app-tab": noAppTab,
                    "no-auth-status-substring": noAuthStatusSubstring,
                },
            },
        },
        rules: {
            ...sharedRules,
            "no-warning-comments": ["error", { terms: ["@ts-ignore", "@ts-nocheck", "@ts-expect-error"], location: "anywhere" }],
            "jmodguard/no-ad-hoc-api-error": "error",
            "jmodguard/no-app-tab": "error",
            "jmodguard/no-auth-status-substring": "error",
            "no-restricted-properties": ["error",
                {
                    property: "innerHTML",
                    message: "Render via React elements or textContent; do not assign innerHTML.",
                },
                {
                    property: "outerHTML",
                    message: "Render via React elements or textContent; do not assign outerHTML.",
                },
                {
                    property: "insertAdjacentHTML",
                    message: "Render via React elements or textContent; do not call insertAdjacentHTML.",
                },
                {
                    property: "dangerouslySetInnerHTML",
                    message: "Render via React elements and text children; do not use dangerouslySetInnerHTML.",
                },
            ],
            "no-restricted-syntax": ["error",
                {
                    selector: "Property[computed=false][key.name='dangerouslySetInnerHTML']",
                    message: "Render via React elements and text children; do not use dangerouslySetInnerHTML.",
                },
                {
                    selector: "Property[key.value='dangerouslySetInnerHTML']",
                    message: "Render via React elements and text children; do not use dangerouslySetInnerHTML.",
                },
                {
                    selector: "Property[key.type='TemplateLiteral'][key.expressions.length=0][key.quasis.0.value.cooked='dangerouslySetInnerHTML']",
                    message: "Render via React elements and text children; do not use dangerouslySetInnerHTML.",
                },
                {
                    selector: "JSXAttribute[name.name='dangerouslySetInnerHTML']",
                    message: "Render via React elements and text children; do not use dangerouslySetInnerHTML.",
                },
            ],
        },
    },
    {
        files: [
            "scripts/*.mjs",
            "tools/webui/*.mjs",
            "tools/eslint/*.js",
        ],
        ignores: frontendTests,
        extends: [js.configs.recommended],
        languageOptions: {
            ecmaVersion: 2024,
            sourceType: "module",
            globals: {
                ...globals.node,
            },
        },
        rules: {
            ...sharedRules,
            // Workflow contract tests spell out exact YAML indentation spaces in regexes.
            "no-regex-spaces": "off",
        },
    },
    {
        files: frontendTests,
        linterOptions: { noInlineConfig: true },
        languageOptions: { globals: globals.node },
        plugins: { jmodguard: { rules: { "no-local-shared-helper": noLocalSharedHelper, "test-flake": testFlake } } },
        rules: { "jmodguard/no-local-shared-helper": "error", "jmodguard/test-flake": "error" },
    },
]);
