// Secondary Node reporter. Limit noise to one measured warning per file or shard.
export default async function* slowTests(events) {
    let slowest;
    for await (const { type, data } of events) {
        if (type !== "test:pass" || data.skip || data.todo || data.details.type === "suite") continue;
        const ms = data.details.duration_ms;
        if (ms >= 10000 && (!slowest || ms > slowest.ms)) slowest = { name: data.name, ms };
    }
    if (slowest) {
        const name = JSON.stringify(slowest.name).replaceAll("%", "%25");
        yield `::warning title=Slow frontend test::${name} took ${Math.round(slowest.ms)} ms. Compare with the base before attributing a regression.\n`;
    }
}
