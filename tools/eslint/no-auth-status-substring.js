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

function inferStringKind(node, lookupKind) {
    node = unwrap(node);
    if (!node) return NO;
    if (node.type === "Literal") return typeof node.value === "string" ? YES : NO;
    if (node.type === "TemplateLiteral") return YES;
    if (node.type === "Identifier") return lookupKind(node) ?? NO;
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

function isFunction(node) {
    return (
        node.type === "FunctionDeclaration" ||
        node.type === "FunctionExpression" ||
        node.type === "ArrowFunctionExpression"
    );
}

function isDeferredCallback(fn) {
    const call = fn.parent;
    return call?.type === "CallExpression" && call.arguments.includes(fn) && deferredCalleeMatch(call.callee);
}

function contains(outer, inner) {
    return outer.range[0] <= inner.range[0] && inner.range[1] <= outer.range[1];
}

// True when `child` runs only on some paths through `parent`.
function isConditionalEdge(parent, child) {
    switch (parent.type) {
        case "IfStatement":
        case "ConditionalExpression":
            return child !== parent.test;
        case "LogicalExpression":
            return child === parent.right;
        case "AssignmentExpression":
            return child === parent.right && ["||=", "&&=", "??="].includes(parent.operator);
        case "AssignmentPattern":
            return child === parent.right;
        case "WhileStatement":
            return child === parent.body;
        case "ForStatement":
            return child !== parent.init;
        case "ForInStatement":
        case "ForOfStatement":
            return child !== parent.right;
        case "SwitchStatement":
            return child !== parent.discriminant;
        case "TryStatement":
            return child !== parent.finalizer;
        case "ChainExpression":
            return true;
        default:
            return isFunction(parent);
    }
}

function runsWhenever(node, stmt) {
    for (let child = node; child !== stmt; child = child.parent) {
        if (isConditionalEdge(child.parent, child)) return false;
    }
    return true;
}

// True when every normal completion of `stmt` runs one of `writes`.
function definitelyWrites(stmt, writes) {
    if (writes.some((w) => contains(stmt, w.node) && runsWhenever(w.node, stmt))) return true;
    if (stmt.type === "IfStatement") {
        return Boolean(stmt.alternate) && definitelyWrites(stmt.consequent, writes) && definitelyWrites(stmt.alternate, writes);
    }
    if (stmt.type === "BlockStatement") return stmt.body.some((inner) => definitelyWrites(inner, writes));
    return false;
}

// True when every path through `stmt` leaves the function by return or throw.
function definitelyExits(stmt) {
    if (stmt.type === "ReturnStatement" || stmt.type === "ThrowStatement") return true;
    if (stmt.type === "IfStatement") {
        return Boolean(stmt.alternate) && definitelyExits(stmt.consequent) && definitelyExits(stmt.alternate);
    }
    if (stmt.type === "BlockStatement") return stmt.body.some(definitelyExits);
    return false;
}

// True when `node` holds a break or continue outside nested functions.
function containsJump(node) {
    if (!node || typeof node.type !== "string" || isFunction(node)) return false;
    if (node.type === "BreakStatement" || node.type === "ContinueStatement") return true;
    for (const key of Object.keys(node)) {
        if (key === "parent") continue;
        const value = node[key];
        if (Array.isArray(value) ? value.some(containsJump) : containsJump(value)) return true;
    }
    return false;
}

function statementList(node) {
    if (node.type === "Program" || node.type === "BlockStatement" || node.type === "StaticBlock") return node.body;
    if (node.type === "SwitchCase") return node.consequent;
    return undefined;
}

function propertyKey(prop) {
    if (prop.computed) return prop.key.type === "Literal" ? prop.key.value : undefined;
    return prop.key.name ?? prop.key.value;
}

// Describe the write of `id`: the node it spans, and where its value comes from.
function describeWrite(id) {
    let child = id;
    let patternKind;
    let fallback;
    let element;
    for (let parent = id.parent; parent; child = parent, parent = parent.parent) {
        if (parent.type === "Property" && parent.parent?.type === "ObjectPattern" && parent.value === child) {
            patternKind ??= propertyKey(parent) === "message" ? YES : NO;
            element ??= parent;
        } else if (parent.type === "ArrayPattern" || parent.type === "RestElement") {
            patternKind ??= NO;
            element ??= parent.type === "RestElement" ? parent : child;
        } else if (parent.type === "AssignmentPattern" && parent.left === child) {
            // Only the binding's own default; an enclosing pattern's default is
            // an object or array the rule does not pick properties out of.
            if (child === id) fallback = parent.right;
        } else if (parent.type !== "ObjectPattern") {
            break;
        }
    }
    const root = child;
    const container = root.parent;
    // A destructured binding takes a property of the right-hand side, so only
    // its default (if any) is a value the rule can see. Its node is the
    // pattern element, so an earlier element is visible to a later default;
    // `source` is the right-hand side, which runs before any element is written.
    const plain = root === id;
    const write = { node: element ?? root, patternKind, value: fallback };
    if (container?.type === "VariableDeclarator" && container.id === root) {
        if (plain) write.node = container;
        const loop = container.parent.parent;
        const loopHead = (loop?.type === "ForInStatement" || loop?.type === "ForOfStatement") && loop.left === container.parent;
        if (plain && !loopHead) write.value = container.init;
        if (!plain) write.source = loopHead ? loop.right : container.init;
    } else if (container?.type === "AssignmentExpression" && container.left === root) {
        if (plain) write.node = container;
        if (!plain) write.source = container.right;
        if (container.operator !== "=") write.compound = container;
        else if (plain) write.value = container.right;
    } else if ((container?.type === "ForInStatement" || container?.type === "ForOfStatement") && container.left === root) {
        write.source = container.right;
    } else if (container?.type === "UpdateExpression") {
        write.node = container;
        write.compound = container;
    }
    return write;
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
        const sourceCode = context.sourceCode;
        const writesByVariable = new Map();
        const writeKinds = new Map();
        const writeNeedles = new Map();

        function resolve(id) {
            for (let scope = sourceCode.getScope(id); scope; scope = scope.upper) {
                const variable = scope.set.get(id.name);
                if (variable) return variable;
            }
            return undefined;
        }

        function writesOf(variable) {
            let writes = writesByVariable.get(variable);
            if (writes) return writes;
            const ids = new Set(variable.references.filter((ref) => ref.isWrite()).map((ref) => ref.identifier));
            for (const def of variable.defs) {
                if (def.type === "Parameter" || def.type === "CatchClause") ids.add(def.name);
            }
            writes = [...ids].map(describeWrite);
            writesByVariable.set(variable, writes);
            return writes;
        }

        // Writes whose value can be the one read at `id`: earlier in source,
        // not inside a deferred callback that `id` is outside of, not always
        // followed by a return or throw before control can reach `id`, and
        // not overwritten on every path between the write and the read.
        function reachingWrites(id) {
            const variable = resolve(id);
            if (!variable) return [];
            const writes = writesOf(variable);
            return writes.filter((write) => {
                if (write.node.range[1] > id.range[0]) return false;
                if (write.source && contains(write.source, id) && !inFunctionWithin(write.source, id)) return false;
                for (const anc of sourceCode.getAncestors(write.node)) {
                    if (isFunction(anc) && !contains(anc, id) && isDeferredCallback(anc)) return false;
                }
                if (exitsBefore(write.node, id)) return false;
                const later = writes.filter(
                    (other) => other.node.range[0] >= write.node.range[1] && other.node.range[1] <= id.range[0],
                );
                if (later.length === 0) return true;
                for (let child = id; child.parent; child = child.parent) {
                    const list = statementList(child.parent);
                    if (!list) continue;
                    for (const stmt of list) {
                        if (stmt === child) break;
                        if (definitelyWrites(stmt, later)) return false;
                    }
                }
                return true;
            });
        }

        // True when control always leaves the write's function by return or
        // throw after `node` and before reaching `id`. A try or catch around
        // the write, or a break or continue first, keeps the write.
        function exitsBefore(node, id) {
            const ownFunction = sourceCode.getAncestors(node).findLast(isFunction);
            if (ownFunction && !contains(ownFunction, id)) return false;
            const path = [];
            for (let child = node; ; child = child.parent) {
                const parent = child.parent;
                if (parent.type === "TryStatement" && child !== parent.finalizer) return false;
                if (contains(parent, id)) break;
                path.push(child);
            }
            for (const child of path) {
                const list = statementList(child.parent);
                const at = list ? list.indexOf(child) : -1;
                if (at < 0) continue;
                for (const stmt of list.slice(at + 1)) {
                    if (containsJump(stmt)) return false;
                    if (definitelyExits(stmt)) return true;
                }
            }
            return false;
        }

        // True when `id` sits in a function defined inside `outer` that can
        // run after the write `outer` feeds: one stored for later rather than
        // called or passed to a synchronous call right there.
        function inFunctionWithin(outer, id) {
            return sourceCode.getAncestors(id).some((anc) => {
                if (!isFunction(anc) || !contains(outer, anc)) return false;
                const call = anc.parent;
                const runsNow =
                    (call?.type === "CallExpression" || call?.type === "NewExpression") &&
                    (call.callee === anc || call.arguments.includes(anc)) &&
                    !isDeferredCallback(anc);
                return !runsNow;
            });
        }

        function kindAt(id) {
            return reachingWrites(id).some((write) => writeKind(write) === YES) ? YES : NO;
        }

        function writeKind(write) {
            if (writeKinds.has(write)) return writeKinds.get(write);
            writeKinds.set(write, NO);
            let kind;
            if (write.compound) {
                const op = write.compound.operator;
                kind =
                    op === "+=" || op === "||=" || op === "??=" || op === "&&="
                        ? mergeKind(kindAt(write.compound.left), inferStringKind(write.compound.right, kindAt))
                        : NO;
            } else {
                const value = write.value ? inferStringKind(write.value, kindAt) : NO;
                kind = write.patternKind === YES || value === YES ? YES : NO;
            }
            writeKinds.set(write, kind);
            return kind;
        }

        function needlesOf(node) {
            const direct = searchedText(node);
            if (direct) return [direct];
            node = unwrap(node);
            if (node?.type === "ConditionalExpression") return [...needlesOf(node.consequent), ...needlesOf(node.alternate)];
            if (node?.type === "LogicalExpression") return [...needlesOf(node.left), ...needlesOf(node.right)];
            if (node?.type !== "Identifier") return [];
            return reachingWrites(node).flatMap((write) => {
                if (write.compound || !write.value) return [];
                if (!writeNeedles.has(write)) {
                    writeNeedles.set(write, []);
                    writeNeedles.set(write, needlesOf(write.value));
                }
                return writeNeedles.get(write);
            });
        }

        function isMessage(node) {
            return inferStringKind(node, kindAt) === YES;
        }

        return {
            CallExpression(node) {
                const method = methodName(node.callee);
                const callee = unwrap(node.callee);
                const receiver = callee?.type === "MemberExpression" ? callee.object : undefined;
                if (method === "test" || method === "exec") {
                    const patterns = receiver ? needlesOf(receiver) : [];
                    if (patterns.some((p) => mentions401(p.text)) && isMessage(node.arguments[0])) {
                        context.report({ node, messageId: "substring" });
                    }
                    return;
                }
                if (!searchMethods.has(method)) return;
                const numericOnly = method === "includes" || method === "indexOf";
                const found = needlesOf(node.arguments[0]).filter((needle) => mentions401(needle.text));
                if (found.length === 0) return;
                if (numericOnly && found.every((needle) => needle.kind === "number") && !isMessage(receiver)) return;
                context.report({ node, messageId: "substring" });
            },
        };
    },
};
