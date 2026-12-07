function searchedText(node) {
    if (!node) return undefined;
    if (node.type === "Literal") {
        if (node.regex) return { text: node.regex.pattern, kind: "regex" };
        if (typeof node.value === "string") return { text: node.value, kind: "text" };
        if (typeof node.value === "number") return { text: String(node.value), kind: "number" };
        return undefined;
    }
    if (node.type === "TemplateLiteral" && node.expressions.length === 0) {
        return { text: node.quasis[0].value.cooked ?? "", kind: "text" };
    }
    if (
        (node.type === "NewExpression" || node.type === "CallExpression") &&
        node.callee.type === "Identifier" &&
        node.callee.name === "RegExp"
    ) {
        const pattern = searchedText(node.arguments[0]);
        if (!pattern) return undefined;
        return { text: pattern.text, kind: "regex" };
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

function isStringExpr(node, lookup) {
    if (!node) return false;
    if (node.type === "Literal") return typeof node.value === "string";
    if (node.type === "TemplateLiteral") return true;
    if (node.type === "Identifier") return isStringExpr(lookup(node.name), lookup);
    if (node.type === "CallExpression") {
        if (node.callee.type === "Identifier" && node.callee.name === "String") return true;
        if (methodName(node.callee) === "toString") return true;
        return false;
    }
    if (node.type === "MemberExpression") {
        const prop = node.computed
            ? node.property.type === "Literal"
                ? node.property.value
                : undefined
            : node.property.name;
        return prop === "message";
    }
    if (node.type === "LogicalExpression") {
        return isStringExpr(node.left, lookup) || isStringExpr(node.right, lookup);
    }
    if (node.type === "BinaryExpression" && node.operator === "+") {
        return isStringExpr(node.left, lookup) || isStringExpr(node.right, lookup);
    }
    if (node.type === "ConditionalExpression") {
        return isStringExpr(node.consequent, lookup) || isStringExpr(node.alternate, lookup);
    }
    return false;
}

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
        const scopes = [new Map()];
        function lookup(name) {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].has(name)) return scopes[i].get(name);
            }
            return undefined;
        }
        function isMessage(node) {
            return isStringExpr(node, lookup);
        }
        return {
            "FunctionDeclaration, FunctionExpression, ArrowFunctionExpression"() {
                scopes.push(new Map());
            },
            "FunctionDeclaration, FunctionExpression, ArrowFunctionExpression:exit"() {
                scopes.pop();
            },
            VariableDeclarator(node) {
                if (node.id.type === "Identifier") scopes[scopes.length - 1].set(node.id.name, node.init);
            },
            AssignmentExpression(node) {
                if (node.left.type === "Identifier") scopes[scopes.length - 1].set(node.left.name, node.right);
            },
            CallExpression(node) {
                const method = methodName(node.callee);
                if (!searchMethods.has(method)) return;
                const found = searchedText(node.arguments[0]);
                if (!found || !mentions401(found.text)) return;
                // A number on includes/indexOf is a status lookup unless the
                // receiver is message text. Strings coerce 401 to "401" (#1190).
                if ((method === "includes" || method === "indexOf") && found.kind === "number") {
                    const receiver = node.callee.type === "MemberExpression" ? node.callee.object : undefined;
                    if (!isMessage(receiver)) return;
                }
                context.report({ node, messageId: "substring" });
            },
        };
    },
};
