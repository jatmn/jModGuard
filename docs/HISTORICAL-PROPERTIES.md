# Historical regression properties

The [coverage ledger](historical-fix-coverage.tsv) inventories 399 candidate commits from the 773 commits reachable at `87e1dfed74a0`. Candidates came from fix markers in commit titles, squash bodies and published fix notes. Each property row names the contract, its executable test and the historical commit. A multi-fix commit can have additional unexamined contracts. Historical names on open rows are starting points for reading the original patch. The test reduction in #1378 later removed some of the named tests. Check out `1ad3cc77` to run them.

| Evidence | Commits |
| --- | ---: |
| Property added or extended during the audit | 40 |
| Existing bounded property inspected | 72 |
| Historical test observed passing, domain still to examine | 235 |
| Missing or unmatched historical test, patch still to trace | 40 |
| Documentation, dependency, merge or retired pipeline | 12 |

The ban-delivery model compares each prefix of generated audit delivery and unban sequences with durable history, the active ban and its event mirror. The cgroup properties exercise real temporary v1 and v2 filesystem trees. The checkout tests hold a real connection permit while advancing Tokio time past the original write deadline. The combined-memory UI property redistributes a byte total between processes around multiple billing block boundaries. These properties cover their stated domains. They do not establish correctness for arbitrary event interleavings or provider implementations.

## Reproducing the checks

Use `cargo nextest run --locked --workspace` for the default Rust workspace tests. To reproduce the retired memory estimate panel’s property, run `node --test --test-name-pattern='Bot Resources rounds combined memory' scripts/frontend-state-test.mjs` on `v0.2.6`. The browser chart tests also require the repository's Firefox fixture.

Run the two solver models with `z3 tests/models/case-pagination.smt2` and `z3 tests/models/read-templates-and-deadlines.smt2`. Unsatisfiable negations establish the modeled invariants. The pagination model assumes a fixed snapshot, unique IDs ranked by SQLite binary order, and a positive page limit. Its counterexample is a redacted subject key of zero rejected by the old cursor validator. The read-template model assumes a deterministic parser predicate and exact full-string cache hits. The deadline model uses integer times on one monotonic clock. Resetting a budget of two ticks after spending one admits one more tick at the original expiry.

## Reproducing the performance fixture

Use the same optimized build and CPU affinity for both revisions. The benchmark runs a real scoped read on a local guild with 24,000 live cases, eight matches, newest first, page size 25 and totals disabled. It checks the exact ordered IDs, continuation and total on every read. Each invocation records 25 samples after one warm-up per query. The benchmark is no longer in the test suite. Take `tests/cases/latency.rs` from `1ad3cc77`, copy it into the same test directory of each revision and add `mod latency;` to `tests/cases.rs` under `src/db/guild_data/`.

```sh
cargo --config 'profile.release.package.jmodguard.debug-assertions=true' test \
  --release --locked -p jmodguard --lib \
  db::guild_data::tests::cases::latency::current_thread -- --ignored --exact --nocapture
```

Run the sibling `multi_thread` test for the runtime control. Five trials alternated the revision order. With CPU affinity pinned to four logical CPUs the median of trial medians was 21.476 ms before and 0.168 ms after for the member lookup (127.8×). The unfiltered first page measured 0.538 ms before and 0.214 ms after (2.5×). These figures describe warm local-store latency.

Trial medians for member lookups, in microseconds.

| Paired trial | Current-thread base | Current-thread PR | Multithread base | Multithread PR |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 21502.754 | 176.811 | 19397.941 | 182.292 |
| 2 | 20952.112 | 164.217 | 20631.423 | 168.886 |
| 3 | 21295.985 | 168.034 | 20150.333 | 163.335 |
| 4 | 21475.552 | 173.575 | 20618.367 | 161.361 |
| 5 | 21815.237 | 166.892 | 20691.137 | 168.596 |
