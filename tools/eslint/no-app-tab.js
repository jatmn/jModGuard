const SHELL_TABS = new Set(["tabAllowed", "tabNeedsGuildConfig"]);

function isAppShell(filename) {
    const path = filename.replaceAll("\\", "/");
    return path.endsWith("/frontend/app.js");
}

function isTabScreen(name) {
    return /^tab[A-Z]/.test(name) && !SHELL_TABS.has(name);
}

function report(context, node, name) {
    context.report({
        node,
        messageId: "tab",
        data: { name },
    });
}

export default {
    meta: {
        type: "problem",
        docs: {
            description: "Keep tab screens out of frontend/app.js.",
        },
        messages: {
            tab: "Move {{name}} into a frontend/*-ui.js module and import it. frontend/app.js does not declare tab screens.",
        },
        schema: [],
    },
    create(context) {
        if (!isAppShell(context.filename ?? "")) return {};
        return {
            FunctionDeclaration(node) {
                const name = node.id?.name;
                if (name && isTabScreen(name)) report(context, node.id, name);
            },
            VariableDeclarator(node) {
                if (node.id.type !== "Identifier" || !isTabScreen(node.id.name) || !node.init) return;
                if (node.init.type !== "FunctionExpression" && node.init.type !== "ArrowFunctionExpression") return;
                report(context, node.id, node.id.name);
            },
            AssignmentExpression(node) {
                if (node.left.type !== "Identifier" || !isTabScreen(node.left.name)) return;
                const value = node.right;
                if (!value || (value.type !== "FunctionExpression" && value.type !== "ArrowFunctionExpression")) return;
                report(context, node.left, node.left.name);
            },
        };
    },
};
