function searchedText(node) {
    if (!node) return undefined;
    if (node.type === "Literal") {
        if (typeof node.value === "string" || typeof node.value === "number") return String(node.value);
        return undefined;
    }
    if (node.type === "TemplateLiteral" && node.expressions.length === 0) {
        return node.quasis[0].value.cooked ?? "";
    }
    return undefined;
}

function mentions401(value) {
    return /(?:^|[^0-9])401(?:[^0-9]|$)/.test(value);
}

function methodName(node) {
    if (node?.type !== "MemberExpression") return undefined;
    if (node.computed) return typeof node.property.value === "string" ? node.property.value : undefined;
    return node.property.name;
}

const searchMethods = new Set(["includes", "indexOf", "search", "match"]);

export default {
    meta: {
        type: "problem",
        docs: {
            description: "Do not treat the digits 401 inside a message as an expired session.",
        },
        messages: {
            substring: "Compare err.status === 401 or an auth code. Digits 401 inside a message are not an expired session (#1190).",
        },
        schema: [],
    },
    create(context) {
        return {
            CallExpression(node) {
                if (!searchMethods.has(methodName(node.callee))) return;
                const value = searchedText(node.arguments[0]);
                if (value !== undefined && mentions401(value)) {
                    context.report({ node, messageId: "substring" });
                }
            },
        };
    },
};
