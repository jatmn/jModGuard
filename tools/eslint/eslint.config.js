/**
 * Host-only ESLint config for jModGuard browser scripts.
 * Paths are relative to the repository root.
 */
import js from "@eslint/js";
import { defineConfig } from "eslint/config";
import globals from "globals";
import noAuthStatusSubstring from "./no-auth-status-substring.js";
import testFlake from "./test-flake.js";

export const frontendTests = [
    "scripts/frontend*-test.mjs",
    "scripts/administration-state-test.mjs",
    "scripts/package-webui-test.mjs",
];

const sharedRules = {
    "no-unused-vars": ["error", {
        argsIgnorePattern: "^_",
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
            jmodguard: { rules: { "no-auth-status-substring": noAuthStatusSubstring } },
        },
        rules: {
            ...sharedRules,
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
            ],
            "no-restricted-syntax": ["error",
                {
                    selector: "Property[key.name='dangerouslySetInnerHTML']",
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
        plugins: { jmodguard: { rules: { "test-flake": testFlake } } },
        rules: { "jmodguard/test-flake": "error" },
    },
]);
