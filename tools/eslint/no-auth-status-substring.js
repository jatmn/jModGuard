const YES = 1;
const NO = 0;

const searchMethods = new Set([
    "includes",
    "indexOf",
    "search",
    "match",
    "startsWith",
    "endsWith",
]);

const deferredCallees = new Set([
    "queueMicrotask",
    "setTimeout",
    "setInterval",
    "requestAnimationFrame",
    "requestIdleCallback",
]);

const stringReceiverMethods = new Set([
    "trim",
    "trimStart",
    "trimEnd",
    "toLowerCase",
    "toUpperCase",
    "normalize",
    "replace",
    "replaceAll",
    "slice",
    "substring",
    "padStart",
    "padEnd",
    "concat",
    "toString",
]);

function unwrap(node) {
    let cur = node;
    while (cur?.type === "ChainExpression") cur = cur.expression;
    return cur;
}

function searchedText(node) {
    node = unwrap(node);
    if (!node) return undefined;
    if (node.type === "Literal") {
        if (node.regex) return { text: node.regex.pattern, kind: "regex" };
        if (typeof node.value === "string") return { text: node.value, kind: "text" };
        if (typeof node.value === "number") return { text: String(node.value), kind: "number" };
        if (typeof node.value === "bigint") return { text: String(node.value), kind: "number" };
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
    node = unwrap(node);
    if (node?.type !== "MemberExpression") return undefined;
    if (node.computed) return typeof node.property.value === "string" ? node.property.value : undefined;
    return node.property.name;
}

function calleeIdentifier(node) {
    node = unwrap(node);
    if (!node) return undefined;
    if (node.type === "Identifier") return node.name;
    if (node.type === "MemberExpression") return calleeIdentifier(node.object);
    return undefined;
}

function mergeKind(prev, next) {
    if (prev === YES || next === YES) return YES;
    if (prev === NO && next === NO) return NO;
    return next === undefined ? prev ?? NO : next;
}

function assignmentIsDeferred(context, node) {
    const ancestors = context.sourceCode.getAncestors(node);
    let callback = undefined;
    for (let i = ancestors.length - 1; i >= 0; i--) {
        const anc = ancestors[i];
        if (anc.type === "ArrowFunctionExpression" || anc.type === "FunctionExpression") {
            callback = anc;
            break;
        }
    }
    if (!callback) return false;
    for (const anc of ancestors) {
        if (anc.type !== "CallExpression" || !anc.arguments.includes(callback)) continue;
        const root = calleeIdentifier(anc.callee);
        const isThen = anc.callee.type === "MemberExpression" && anc.callee.property.name === "then";
        if (isThen || (root && deferredCallees.has(root))) return true;
    }
    return false;
}

function inferStringKind(node, lookupKind) {
    node = unwrap(node);
    if (!node) return NO;
    if (node.type === "Literal") return typeof node.value === "string" ? YES : NO;
    if (node.type === "TemplateLiteral") return YES;
    if (node.type === "Identifier") return lookupKind(node.name) ?? NO;
    if (node.type === "CallExpression") {
        if (node.callee.type === "Identifier" && node.callee.name === "String") return YES;
        const m = methodName(node.callee);
        if (m && stringReceiverMethods.has(m)) {
            return inferStringKind(
                node.callee.type === "MemberExpression" ? node.callee.object : undefined,
                lookupKind,
            );
        }
        return NO;
    }
    if (node.type === "MemberExpression") {
        const prop = node.computed
            ? node.property.type === "Literal"
                ? node.property.value
                : undefined
            : node.property.name;
        if (prop === "message") return YES;
        const m = methodName(node);
        if (m && stringReceiverMethods.has(m)) return inferStringKind(node.object, lookupKind);
        return NO;
    }
    if (node.type === "LogicalExpression") {
        return mergeKind(inferStringKind(node.left, lookupKind), inferStringKind(node.right, lookupKind));
    }
    if (node.type === "ConditionalExpression") {
        return mergeKind(inferStringKind(node.consequent, lookupKind), inferStringKind(node.alternate, lookupKind));
    }
    if (node.type === "BinaryExpression" && node.operator === "+") {
        return mergeKind(inferStringKind(node.left, lookupKind), inferStringKind(node.right, lookupKind));
    }
    return NO;
}

function resolveNeedle(node, lookupNeedle) {
    const direct = searchedText(node);
    if (direct) return direct;
    node = unwrap(node);
    if (node?.type === "Identifier") return lookupNeedle(node.name);
    return undefined;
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
        const scopes = [{ kind: "program", names: new Map(), needles: new Map() }];
        function push(kind) {
            scopes.push({ kind, names: new Map(), needles: new Map() });
        }
        function currentFunctionIndex() {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].kind === "function") return i;
            }
            return 0;
        }
        function lookupKind(name) {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].names.has(name)) return scopes[i].names.get(name);
            }
            return undefined;
        }
        function lookupNeedle(name) {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].needles.has(name)) return scopes[i].needles.get(name);
            }
            return undefined;
        }
        function functionScope() {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].kind === "function") return scopes[i];
            }
            return scopes[0];
        }
        function bind(name, kind, needle, hoisted) {
            const scope = hoisted ? functionScope() : scopes[scopes.length - 1];
            scope.names.set(name, kind);
            if (needle) scope.needles.set(name, needle);
        }
        function write(name, kind, context, node) {
            const fn = currentFunctionIndex();
            const deferred = assignmentIsDeferred(context, node);
            let bindScope = -1;
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].names.has(name)) {
                    bindScope = i;
                    break;
                }
            }
            if (bindScope === -1) {
                scopes[scopes.length - 1].names.set(name, kind);
                return;
            }
            const merged = mergeKind(scopes[bindScope].names.get(name), kind);
            if (bindScope < fn && deferred) {
                scopes[fn].names.set(name, merged);
                return;
            }
            scopes[bindScope].names.set(name, merged);
        }
        function bindPattern(pattern, kind, hoisted) {
            if (!pattern) return;
            if (pattern.type === "Identifier") bind(pattern.name, kind, undefined, hoisted);
            else if (pattern.type === "AssignmentPattern") {
                bindPattern(pattern.left, inferStringKind(pattern.right, lookupKind), hoisted);
            } else if (pattern.type === "RestElement") bindPattern(pattern.argument, NO, hoisted);
            else if (pattern.type === "ObjectPattern") {
                for (const prop of pattern.properties) {
                    if (prop.type === "RestElement") bindPattern(prop, NO, hoisted);
                    else {
                        const key = prop.key?.name ?? prop.key?.value;
                        bindPattern(prop.value, key === "message" ? YES : NO, hoisted);
                    }
                }
            } else if (pattern.type === "ArrayPattern") {
                for (const element of pattern.elements) bindPattern(element, NO, hoisted);
            }
        }
        function bindParam(param) {
            if (!param) return;
            if (param.type === "AssignmentPattern") {
                bindPattern(param.left, inferStringKind(param.right, lookupKind), false);
            } else if (param.type === "RestElement") bindPattern(param.argument, NO, false);
            else bindPattern(param, NO, false);
        }
        function bindDeclarator(id, init, hoisted) {
            const needle = resolveNeedle(init, lookupNeedle);
            const kind = inferStringKind(init, lookupKind);
            if (id.type === "Identifier") bind(id.name, kind, needle, hoisted);
            else bindPattern(id, NO, hoisted);
        }
        function isMessage(node) {
            return inferStringKind(node, lookupKind) === YES;
        }
        function reportIf401(node, receiver, argNode) {
            const found = resolveNeedle(argNode, lookupNeedle);
            if (!found || !mentions401(found.text)) return;
            const method = methodName(node.callee);
            if ((method === "includes" || method === "indexOf") && found.kind === "number") {
                if (!isMessage(receiver)) return;
            }
            context.report({ node, messageId: "substring" });
        }
        return {
            "FunctionDeclaration, FunctionExpression, ArrowFunctionExpression"(node) {
                push("function");
                if (node.id?.type === "Identifier") bind(node.id.name, NO, undefined, false);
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
                bindDeclarator(node.id, node.init, hoisted);
            },
            AssignmentExpression(node) {
                if (node.left.type !== "Identifier") return;
                const name = node.left.name;
                const prev = lookupKind(name) ?? NO;
                let kind;
                if (node.operator === "=") {
                    kind = inferStringKind(node.right, lookupKind);
                } else if (node.operator.endsWith("=")) {
                    kind = prev === YES ? YES : inferStringKind(node.right, lookupKind);
                } else {
                    return;
                }
                write(name, mergeKind(prev, kind), context, node);
            },
            CallExpression(node) {
                const method = methodName(node.callee);
                const callee = unwrap(node.callee);
                const receiver = callee?.type === "MemberExpression" ? callee.object : undefined;
                if (method === "test" || method === "exec") {
                    const direct = receiver?.type === "Literal" && receiver.regex
                        ? { text: receiver.regex.pattern, kind: "regex" }
                        : receiver?.type === "Identifier"
                            ? lookupNeedle(receiver.name)
                            : undefined;
                    if (direct && mentions401(direct.text)) reportIf401(node, node.arguments[0], node.arguments[0]);
                    return;
                }
                if (!searchMethods.has(method)) return;
                reportIf401(node, receiver, node.arguments[0]);
            },
        };
    },
};