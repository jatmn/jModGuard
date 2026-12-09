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
    if (node.type === "Identifier") return lookup(node.name) === true;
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
        const scopes = [{ kind: "program", names: new Map() }];
        function push(kind) {
            scopes.push({ kind, names: new Map() });
        }
        function lookup(name) {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].names.has(name)) return scopes[i].names.get(name);
            }
            return undefined;
        }
        function functionScope() {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].kind === "function") return scopes[i];
            }
            return scopes[0];
        }
        function bind(name, isString, hoisted) {
            const scope = hoisted ? functionScope() : scopes[scopes.length - 1];
            scope.names.set(name, isString);
        }
        function currentFunctionIndex() {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].kind === "function") return i;
            }
            return 0;
        }
        function write(name, isString) {
            let bindScope = -1;
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].names.has(name)) {
                    bindScope = i;
                    break;
                }
            }
            if (bindScope === -1) {
                scopes[scopes.length - 1].names.set(name, isString);
                return;
            }
            const fn = currentFunctionIndex();
            for (let i = bindScope; i >= 0; i--) {
                if (scopes[i].kind === "function") {
                    if (i < fn) return;
                    break;
                }
            }
            scopes[bindScope].names.set(name, isString);
        }
        function bindPattern(pattern, isString, hoisted) {
            if (!pattern) return;
            if (pattern.type === "Identifier") bind(pattern.name, isString, hoisted);
            else if (pattern.type === "AssignmentPattern") bindPattern(pattern.left, isStringExpr(pattern.right, lookup), hoisted);
            else if (pattern.type === "RestElement") bindPattern(pattern.argument, false, hoisted);
            else if (pattern.type === "ObjectPattern") {
                for (const prop of pattern.properties) {
                    bindPattern(prop.type === "RestElement" ? prop : prop.value, false, hoisted);
                }
            } else if (pattern.type === "ArrayPattern") {
                for (const element of pattern.elements) bindPattern(element, false, hoisted);
            }
        }
        function bindParam(param) {
            if (!param) return;
            if (param.type === "AssignmentPattern") bindPattern(param.left, isStringExpr(param.right, lookup), false);
            else if (param.type === "RestElement") bindPattern(param.argument, false, false);
            else bindPattern(param, false, false);
        }
        function isMessage(node) {
            return isStringExpr(node, lookup);
        }
        return {
            "FunctionDeclaration, FunctionExpression, ArrowFunctionExpression"(node) {
                push("function");
                if (node.id?.type === "Identifier") bind(node.id.name, false, false);
                for (const param of node.params) bindParam(param);
            },
            "FunctionDeclaration, FunctionExpression, ArrowFunctionExpression:exit"() {
                scopes.pop();
            },
            BlockStatement() {
                push("block");
            },
            "BlockStatement:exit"() {
                scopes.pop();
            },
            "ForStatement, ForInStatement, ForOfStatement"() {
                push("block");
            },
            "ForStatement, ForInStatement, ForOfStatement:exit"() {
                scopes.pop();
            },
            SwitchStatement() {
                push("block");
            },
            "SwitchStatement:exit"() {
                scopes.pop();
            },
            CatchClause(node) {
                push("block");
                bindParam(node.param);
            },
            "CatchClause:exit"() {
                scopes.pop();
            },
            VariableDeclarator(node) {
                const hoisted = node.parent?.kind === "var";
                if (node.id.type === "Identifier") bind(node.id.name, isStringExpr(node.init, lookup), hoisted);
                else bindPattern(node.id, false, hoisted);
            },
            AssignmentExpression(node) {
                if (node.left.type === "Identifier") write(node.left.name, isStringExpr(node.right, lookup));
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
