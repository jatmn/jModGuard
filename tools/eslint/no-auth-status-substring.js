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
        if (deferredCalleeMatch(anc.callee)) return true;
    }
    return false;
}

function inferStringKind(node, lookupKind) {
    node = unwrap(node);
    if (!node) return NO;
    if (node.type === "Literal") return typeof node.value === "string" ? YES : NO;
    if (node.type === "TemplateLiteral") return YES;
    if (node.type === "Identifier") return lookupKind(node.name) ?? NO;
    if (node.type === "ArrayExpression") return NO;
    if (node.type === "CallExpression") {
        if (node.callee.type === "Identifier" && node.callee.name === "String") return YES;
        const m = methodName(node.callee);
        if (m === "toString") return YES;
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
        if (prop === "message" || prop === "responseText") return YES;
        const m = methodName(node);
        if (m && stringReceiverMethods.has(m)) return inferStringKind(node.object, lookupKind);
        return NO;
    }
    if (node.type === "LogicalExpression") {
        const left = inferStringKind(node.left, lookupKind);
        const right = inferStringKind(node.right, lookupKind);
        if (node.operator === "??" || node.operator === "||") {
            if (left === YES || right === YES) return YES;
        }
        if (left === right) return left;
        return NO;
    }
    if (node.type === "ConditionalExpression") {
        const cons = inferStringKind(node.consequent, lookupKind);
        const alt = inferStringKind(node.alternate, lookupKind);
        if (cons === alt) return cons;
        return NO;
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

function deferredCalleeMatch(callee) {
    callee = unwrap(callee);
    if (callee?.type === "Identifier" && deferredCallees.has(callee.name)) return true;
    if (callee?.type === "MemberExpression") {
        const prop = callee.computed ? undefined : callee.property.name;
        if (prop === "then" || prop === "catch" || prop === "finally") return true;
        if (prop && deferredCallees.has(prop)) return true;
    }
    return false;
}

function branchStatements(branch) {
    if (!branch) return [];
    return branch.type === "BlockStatement" ? branch.body : [branch];
}

function statementContains(context, stmt, node) {
    return context.sourceCode.getAncestors(node).includes(stmt);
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
        const functionScopeByAst = new WeakMap();
        const declarationScope = new Map();
        const parameterBindings = new Set();
        function push(kind) {
            scopes.push({ kind, names: new Map(), needles: new Map() });
        }
        function deferredCallbackScopeIndex(node) {
            const ancestors = context.sourceCode.getAncestors(node);
            for (let i = ancestors.length - 1; i >= 0; i--) {
                const fnNode = ancestors[i];
                if (fnNode.type !== "ArrowFunctionExpression" && fnNode.type !== "FunctionExpression") continue;
                for (const anc of ancestors) {
                    if (anc.type !== "CallExpression" || !anc.arguments.includes(fnNode)) continue;
                    if (deferredCalleeMatch(anc.callee)) {
                        return functionScopeByAst.get(fnNode) ?? scopes.length - 1;
                    }
                }
            }
            return scopes.length - 1;
        }
        function definiteAssignNeedle(stmt, name, rhsNeedle) {
            if (stmt.type === "BlockStatement") {
                let last;
                for (const inner of stmt.body) {
                    const value = definiteAssignNeedle(inner, name, rhsNeedle);
                    if (value) last = value;
                }
                return last;
            }
            if (stmt.type !== "ExpressionStatement") return undefined;
            const expr = unwrap(stmt.expression);
            if (
                expr?.type === "AssignmentExpression" &&
                expr.operator === "=" &&
                expr.left.type === "Identifier" &&
                expr.left.name === name
            ) {
                return resolveNeedle(expr.right, rhsNeedle);
            }
            return undefined;
        }
        function optionalIfPreserves401(ifStmt, name, needleBeforeIf) {
            if (!needleBeforeIf || !mentions401(needleBeforeIf.text)) return false;
            const cons = definiteAssignNeedle(ifStmt.consequent, name, lookupNeedle);
            const alt = ifStmt.alternate ? definiteAssignNeedle(ifStmt.alternate, name, lookupNeedle) : undefined;
            if (cons && !alt && !mentions401(cons.text)) return true;
            return false;
        }
        function lookupNeedleAt(name, atNode) {
            if (parameterBindings.has(name)) {
                const bindIdx = bindingScopeIndex(name);
                if (bindIdx !== -1 && scopes[bindIdx].kind === "function") return undefined;
            }
            const declScope = declarationScope.get(name);
            let needle = declScope?.needles.get(name);
            if (needle === undefined) {
                const bindIdx = bindingScopeIndex(name);
                if (bindIdx !== -1) needle = scopes[bindIdx].needles.get(name);
            }
            const ancestors = context.sourceCode.getAncestors(atNode);
            const block = ancestors.findLast((anc) => anc.type === "BlockStatement");
            if (!block) return needle;

            function rhsNeedle(node) {
                return resolveNeedle(node, (ident) => lookupNeedleAt(ident, atNode));
            }
            function applyStmt(stmt) {
                if (statementContains(context, stmt, atNode)) {
                    if (stmt.type === "IfStatement") {
                        const branch = statementContains(context, stmt.consequent, atNode)
                            ? stmt.consequent
                            : stmt.alternate && statementContains(context, stmt.alternate, atNode)
                              ? stmt.alternate
                              : undefined;
                        for (const inner of branchStatements(branch)) {
                            if (statementContains(context, inner, atNode)) {
                                applyStmt(inner);
                                break;
                            }
                            applyStmt(inner);
                        }
                    } else if (stmt.type === "BlockStatement") {
                        for (const inner of stmt.body) {
                            if (statementContains(context, inner, atNode)) {
                                applyStmt(inner);
                                break;
                            }
                            applyStmt(inner);
                        }
                    }
                    return;
                }
                if (stmt.type === "ExpressionStatement") {
                    const expr = unwrap(stmt.expression);
                    if (
                        expr?.type === "AssignmentExpression" &&
                        expr.operator === "=" &&
                        expr.left.type === "Identifier" &&
                        expr.left.name === name
                    ) {
                        needle = resolveNeedle(expr.right, rhsNeedle) ?? needle;
                    }
                } else if (stmt.type === "IfStatement" && optionalIfPreserves401(stmt, name, needle)) {
                    return;
                }
            }
            for (const stmt of block.body) {
                if (statementContains(context, stmt, atNode)) {
                    applyStmt(stmt);
                    break;
                }
                applyStmt(stmt);
            }
            return needle;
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
        function bindingScopeIndex(name) {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].names.has(name)) return i;
            }
            return -1;
        }
        function lookupNeedle(name) {
            const idx = bindingScopeIndex(name);
            if (idx === -1) return undefined;
            return scopes[idx].needles.get(name);
        }
        function functionScope() {
            for (let i = scopes.length - 1; i >= 0; i--) {
                if (scopes[i].kind === "function") return scopes[i];
            }
            return scopes[0];
        }
        function bind(name, kind, needle, hoisted) {
            const scope = hoisted ? functionScope() : scopes[scopes.length - 1];
            if (!declarationScope.has(name)) declarationScope.set(name, scope);
            scope.names.set(name, kind);
            if (needle) scope.needles.set(name, needle);
            else scope.needles.delete(name);
        }
        function write(name, kind, needle, context, node, replace) {
            const fn = currentFunctionIndex();
            const deferred = assignmentIsDeferred(context, node);
            const bindScope = bindingScopeIndex(name);
            if (bindScope === -1) {
                const scope = scopes[scopes.length - 1];
                scope.names.set(name, kind);
                if (needle) scope.needles.set(name, needle);
                else scope.needles.delete(name);
                return;
            }
            if (bindScope < fn && deferred) {
                const scope = scopes[deferredCallbackScopeIndex(node)];
                scope.names.set(name, kind);
                if (needle) scope.needles.set(name, needle);
                else scope.needles.delete(name);
                return;
            }
            const nextKind = replace ? kind : mergeKind(scopes[bindScope].names.get(name), kind);
            scopes[bindScope].names.set(name, nextKind);
            if (needle) scopes[bindScope].needles.set(name, needle);
            else scopes[bindScope].needles.delete(name);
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
            if (param.type === "Identifier") parameterBindings.add(param.name);
            if (param.type === "AssignmentPattern") {
                if (param.left.type === "Identifier") parameterBindings.add(param.left.name);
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
        function inOptionalIfBranch(node) {
            const ancestors = context.sourceCode.getAncestors(node);
            for (let i = ancestors.length - 1; i >= 0; i--) {
                const anc = ancestors[i];
                if (anc.type !== "IfStatement") continue;
                const inBranch =
                    statementContains(context, anc.consequent, node) ||
                    (anc.alternate && statementContains(context, anc.alternate, node));
                if (!inBranch) return false;
                return anc.alternate == null;
            }
            return false;
        }
        function reportIf401(node, receiver, argNode) {
            const found = resolveNeedle(argNode, (ident) => lookupNeedleAt(ident, node));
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
                functionScopeByAst.set(node, scopes.length - 1);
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
                if (node.operator === "=") {
                    if (inOptionalIfBranch(node)) return;
                    write(
                        name,
                        inferStringKind(node.right, lookupKind),
                        resolveNeedle(node.right, lookupNeedle),
                        context,
                        node,
                        true,
                    );
                } else if (node.operator.endsWith("=")) {
                    const prev = lookupKind(name) ?? NO;
                    const kind = prev === YES ? YES : inferStringKind(node.right, lookupKind);
                    write(name, kind, undefined, context, node, true);
                }
            },
            CallExpression(node) {
                const method = methodName(node.callee);
                const callee = unwrap(node.callee);
                const receiver = callee?.type === "MemberExpression" ? callee.object : undefined;
                if (method === "test" || method === "exec") {
                    const pattern =
                        receiver?.type === "Literal" && receiver.regex
                            ? { text: receiver.regex.pattern, kind: "regex" }
                            : receiver?.type === "Identifier"
                              ? lookupNeedle(receiver.name)
                              : undefined;
                    if (pattern && mentions401(pattern.text) && isMessage(node.arguments[0])) {
                        context.report({ node, messageId: "substring" });
                    }
                    return;
                }
                if (!searchMethods.has(method)) return;
                reportIf401(node, receiver, node.arguments[0]);
            },
        };
    },
};