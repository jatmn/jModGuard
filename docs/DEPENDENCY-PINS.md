# Manual dependency and base-image pins

Automated weekly Dependabot updates cover ordinary Cargo workspace and `tools/eslint` Bun packages (`.github/dependabot.yml`). The entries below are held manually and have explicit revisit triggers:

## TypeScript checks

The TypeScript checker comes with Bun 1.5.0 and follows its TypeScript 7.1 semantics. When bumping Bun, update both host manifests and CI together and run both strict checks with `make check-frontend`.

## Container base images

- There is no Docker Dependabot job. `Dockerfile.bot` and `Dockerfile.api` pin `rust:1.100.0-trixie` and `debian:trixie-slim` by `linux/amd64` digest.
- Bump those builder and runtime digests together with `rust-toolchain.toml` and workspace Cargo version requirements so the container builder, CI toolchain, and base ABI metadata (`io.jmodguard.base-abi`, see [docs/BUNNY-UPDATES.md](BUNNY-UPDATES.md)) stay aligned.

## Rust dependency constraints

- **`libsql-sqlite3-parser` Git patch:** Excluded from Dependabot in `.github/dependabot.yml`. Maintain its reviewed revision and security regression test manually until a published release includes [GHSA-8m95-fffc-h4c5](https://github.com/advisories/GHSA-8m95-fffc-h4c5).
- **`tokio-tungstenite` vendored patch (`vendor/`):** Serenity 0.12.5 requires `tokio-tungstenite` 0.21 and constructs `WebSocketConfig` with a struct literal (made non-exhaustive in 0.25). The patch exposes 0.21 using 0.24 sources for `rustls` 0.23. The bot's independent test server already uses 0.30.
- **Serenity + `reqwest` 0.12:** Serenity 0.12.5 enables `reqwest`'s `rustls-tls` feature and the bot passes `reqwest` responses to Serenity. Moving both to `reqwest` 0.13 requires a Serenity release containing [serenity-rs/serenity#3492](https://github.com/serenity-rs/serenity/pull/3492).
- **libSQL + `h2` 0.3:** The libSQL remote client and connector use Hyper 0.14. The `h2` 0.3 advisory exception and expiry are tracked in [#349](https://github.com/jatmn/jModGuard/issues/349).
- **Exact transitive pins:** Axum 0.8.9 pins `matchit` to 0.8.4 and `crypto-common` 0.1.7 pins `generic-array` to 0.14.7; Cargo can advance those copies once their parent crates relax exact requirements.
- **Chrono 0.4.45 retention (decided 2026-11-25):** Retained because the workspace shares timestamp and serialization types with Serenity 0.12.5. Keep the informational maintenance warning visible in `cargo audit` ([RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html)) and revisit when Serenity releases its Jiff timestamp backend ([serenity-rs/serenity#3619](https://github.com/serenity-rs/serenity/pull/3619)) or RustSec updates the advisory.
