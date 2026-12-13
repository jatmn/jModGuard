const READERS = {
    code: "apiErrorCode",
    status: "apiErrorStatus",
    retryAfterMs: "apiErrorRetryAfterMs",
    message: "apiErrorMessage",
};

const ERROR_NAMES = new Set(["e", "err", "error"]);

function isApiClient(filename) {
    return filename.replaceAll("\\", "/").endsWith("/frontend/api-client.js");
}

function isErrorObject(node) {
    if (node.type === "Identifier") return ERROR_NAMES.has(node.name);
    if (node.type === "MemberExpression" && !node.computed && node.property.type === "Identifier") {
        return ERROR_NAMES.has(node.property.name);
    }
    return false;
}

export default {
    meta: {
        type: "problem",
        docs: {
            description: "Read API error fields from frontend/api-client.js.",
        },
        messages: {
            probe: "Read {{field}} with {{fn}} from frontend/api-client.js.",
        },
        schema: [],
    },
    create(context) {
        const filename = context.filename ?? "";
        if (isApiClient(filename)) return {};
        return {
            BinaryExpression(node) {
                if (node.operator !== "in" || node.left.type !== "Literal") return;
                const field = node.left.value;
                const fn = typeof field === "string" ? READERS[field] : undefined;
                if (!fn || !isErrorObject(node.right)) return;
                context.report({ node, messageId: "probe", data: { field, fn } });
            },
        };
    },
};
