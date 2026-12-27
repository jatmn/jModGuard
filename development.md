# Development notes

- Architecture & dual-process design: **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**
- CI routing, toolchains, and release gates: **[docs/CI.md](docs/CI.md)**
- Manual dependency & base-image pin rationale: **[docs/DEPENDENCY-PINS.md](docs/DEPENDENCY-PINS.md)**
- Contributor / agent commands: **[AGENTS.md](AGENTS.md)** and **[Makefile](Makefile)**
- Upgrades: **[docs/UPGRADE.md](docs/UPGRADE.md)** · Optional Bunny.net deploy: **[docs/DEPLOY-BUNNY.md](docs/DEPLOY-BUNNY.md)**

## Local validation

Run focused checks for the surface you edited before pushing, record the commands and results in the PR, and let **CI passed** run the full affected matrix in parallel:

```bash
make verify-fast      # fmt, service boundaries, pinned facts, shellcheck, cargo-deny
make check-core       # jmodguard clippy + tests + doctests
make check-bot        # jmodguard-bot clippy + tests + doctests
make check-api        # webui build + clippy (both feature modes) + api tests
make check-frontend   # Bun 1.5.0 lint + strict TypeScript check + frontend suites
make check-contracts  # workflow, flakes, selector, facts, Z3 SMT models, shellcheck, evals
make eval-agent       # deterministic offline governance evals and canary tests
```

The strict TypeScript checks use the checker shipped with the pinned Bun runtime. See [dependency pins](docs/DEPENDENCY-PINS.md) when upgrading Bun.

- `--only` runs only the named group without affected consumers or boundary checks; inspect full CI selection for paths with `bash scripts/select-checks.sh plan --files src/db.rs frontend/app.js`.
- After a follow-up edit (such as a review repair), rerun only checks for the touched code rather than re-running `--affected` or the full suite.
- Test code stays at or below 30% of production code, and CI fails a PR that adds tests beyond it. This covers all code in the repository, including scripts and tooling. Add a test only for a recorded failure or a high-risk contract. The rule is in [AGENTS.md](AGENTS.md#test-cost-and-review). Check your change with `node scripts/check-test-flakes.mjs cost`.
- Use `make check-affected` (`bash scripts/ci-preflight.sh --affected`, or `--base origin/<base-branch>` for non-`main` PRs) only to reproduce a CI failure locally or when CI cannot run. Run `bash scripts/ci-remote-database.sh` when changing remote SQL/transaction behavior and local libSQL container feedback is needed.
- Reserve full `bash scripts/ci-preflight.sh` for CI orchestration, toolchain, or workspace-wide build changes.
- Optional worktree-local hooks (`bash scripts/install-git-hooks.sh`, or `bash scripts/install-git-hooks.sh --base origin/<base-branch>` for PRs whose base is not `main`) check staged whitespace on commit and run `contracts` on push.
- Install `cargo-nextest` (`0.9.152`, matching `scripts/ci-setup.sh`) for fast parallel local Rust runs; preflight uses it automatically.
- Keep secrets, production domains, and operator-specific promote steps out of this repository.

## Dependency updates

- `.github/dependabot.yml` schedules weekly grouped minor/patch updates for Cargo and `tools/eslint` Bun (major updates remain separate, up to five open version-update PRs per ecosystem). `bash scripts/dependabot-config-test.sh` guards this YAML and the operator-copy contract.
- Manual Rust dependency pins, revisit triggers (including Chrono, Serenity/reqwest, `tokio-tungstenite`, `libsql-sqlite3-parser`, and `h2`), and Docker builder/runtime digest alignment live in **[docs/DEPENDENCY-PINS.md](docs/DEPENDENCY-PINS.md)** (and base-image rollout rules in **[docs/BUNNY-UPDATES.md](docs/BUNNY-UPDATES.md)**).
- Dependabot version updates run as **Actions → Dependabot Updates** dynamic workflows (`dynamic/dependabot/dependabot-updates`), not `.github/workflows` files. A missing Insights update log does not mean the schedule is idle: if a job stays **queued** on a `dependabot` label and is **cancelled** at 24 hours, no runner matched.
- Keep **Settings → Advanced Security → Dependabot on self-hosted runners** **disabled** so standard GitHub-hosted runners execute the job. This repository has no GitHub Actions self-hosted runners; CI uses standard GitHub-hosted runners. Keep Dependabot alerts and security updates enabled under **Settings → Advanced Security → Dependabot**.
- The Cargo Git patch points back to this repository (not GitHub Packages); do not put tokens in YAML.

### Socket Security manifest scan

`.github/workflows/socket.yml` is a separate GitHub Actions workflow, not CI. Set the repository Actions secret `SOCKET_SECURITY_API_KEY` before relying on it; a missing secret skips the scan without failing the job, and the key is not stored in git. The scan uploads discovered Cargo and npm manifests outside ignored paths to Socket and may comment on PRs. A new blocking alert can fail this check only when Socket compares a pull request change that touches a supported manifest. Push and full-report scans do not fail for alerts. Socket API errors do not fail this check. After enabling the key, let a scan run on `main` before relying on pull request comparisons; without a main baseline, Socket may treat existing dependencies as newly added.
