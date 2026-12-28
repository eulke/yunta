# Contributing to Yunta

Thank you for contributing to Yunta. This guide covers the local development setup, verification tiers, and pull request requirements.

## Prerequisites

- Rust toolchain pinned by [rust-toolchain.toml](rust-toolchain.toml) (installed automatically by `rustup`).
- Recommended local accelerators:
  - [`sccache`](https://github.com/mozilla/sccache) with `RUSTC_WRAPPER=sccache` so external dependencies stay cached across branches and worktrees.
  - [`cargo-nextest`](https://nexte.st/) for fast parallel test execution. The jobs of `cargo xtask ci` that run tests need it, because CI runs its tests through it.
  - [`cargo-deny`](https://embarkstudios.github.io/cargo-deny/) for local license and dependency checks.
  - [`cargo-sweep`](https://github.com/holmgr/cargo-sweep) for selective disk cleanup (`cargo sweep --time 3`) instead of blanket `cargo clean`.

## Verification tiers

Keep local iteration fast by matching the check tier to the change:

1. **Inner loop (seconds):** Run targeted tests for the crate you are editing:
   ```sh
   RUSTC_WRAPPER=sccache cargo nextest run -p <crate> -E '<filter>'
   ```
2. **Diff-aware subgraph (`quick`):** Run dependency checks, tests, clippy, docs, and smell checks only over crates affected by your diff (heavy UI hosts stay excluded unless directly edited):
   ```sh
   RUSTC_WRAPPER=sccache cargo xtask quick
   ```
3. **Stage suite (`phase`):** Run a full stage verification without wiping build caches:
   ```sh
   RUSTC_WRAPPER=sccache cargo xtask phase base
   ```
4. **Local CI parity (`ci`):** Run all CI jobs matching your host OS from the single job table in `xtask/src/ci.rs`:
   ```sh
   RUSTC_WRAPPER=sccache cargo xtask ci
   ```

## Build and check the manual

Edit the English Markdown in [the manual](docs/index.md). Keep the first link of each topic list item pointed at one guide. The site reads the order and labels from this page and checks that every manual page appears once. Use relative links and descriptive alt text. The same content works on GitHub and in a static directory.

From the repository root, use Node.js 24 or later and the web lockfile. Open `target/manual/index.html` directly after the build. The manual needs no server, provider account or external scripts. The CI web job also offers the directory as the `yunta-manual` artifact.

```sh
npm --prefix web ci
npm --prefix web run docs:build
```

The build checks local files, section anchors, Markdown navigation, images, and YAML syntax, and emits `llms.txt`, `llms-full.txt`, and mirrored `.md` pages alongside HTML. Browser tests cover search, interactive explorers, syntax-highlighted YAML tracers, theme switching, and offline reading at three widths. The CLI test parses documented shell commands. The example check uses an isolated repository, exercises the command-only tutorial, checks the backoff workflow, and compares the Fragua routes with the simulator.

```sh
(cd web && npx playwright install chromium)
npm --prefix web run docs:test
cargo test --locked -p yunta --test docs_sync
cargo build --locked --bin yunta
./scripts/check-manual.sh
```

To make an example part of the executable fixture, put `workflow=<name>` or `config=project` after the YAML fence language, or `file=<relative-path>` after a shell fence language. The build writes these files under `target/manual-examples/`. Keep each guide usable without JavaScript.

### Publish the manual

Each push to `main` runs [the Pages workflow](.github/workflows/pages.yml). It builds the manual, runs the browser checks and publishes only `target/manual/` at [the project site](https://eulke.github.io/yunta/). The deployment job alone has permission to publish. A pull request builds a downloadable preview in CI.

To repeat a deployment, choose **Actions → Publish manual → Run workflow** on `main`. Keep GitHub Pages set to **GitHub Actions**. Use relative links so the same files work under `/yunta/` and when opened from disk.

### Refresh product screenshots

Use the isolated example project from the real browser tests. Build the web workspace and CLI first. Keep the generated screenshots in the build directory until you inspect them for sensitive content and confirm the selected state still matches the guide.

```sh
cargo xtask web
cargo build --locked --bin yunta
YUNTA_E2E_SCREENSHOT_DIR="$PWD/target/manual-shots" ./scripts/run-web-e2e.sh live-workspace
```

Use the Chromium desktop captures for `studio` and `knowledge` under `docs/assets/`. Two pictures do not come from these tests:

- `health.png` needs a month of runs, and the tests make three at most. Take it from a sample project, in **Health → System snapshot** with the 30-day period, at 1440 × 900 pixels and twice the density.
- `decision.png` shows the run `plan_gate` that `crates/testkit/data/run_thread.json` records.

Use the existing asset names so the README and offline pages stay in sync.

## Code quality and documentation rules

- Workspace lints forbid `unsafe` code and deny `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `indexing_slicing`, `exit`, and `dbg_macro` in production code (unit tests exempt assertion helpers via `clippy.toml`).
- Every numeric `const` carries a `///` comment explaining why it has that value.
- Documentation, comments, and UI text use clear present-tense English.
- Update the living manual under `docs/` (including `docs/roadmap.md`) in the same pull request as user-visible changes.
- `.github/workflows/ci.yml` is generated from `xtask/src/ci.rs` via `cargo xtask ci --write-workflow`. Never hand-edit it.
- Pull requests merge when every check required by the `ok` CI job is green.

## CI and releases

- **Pull requests:** `.github/workflows/ci.yml` runs on every pull request and every push to `main`. Tests run under the `ci` profile of `.config/nextest.toml` (`cargo nextest run --profile ci`): every test of a run goes to its end, so one failing test hides no other, and nextest stops a test still running after five minutes, which then fails by name instead of holding its job to the job's limit. Each test runs in a process of its own, so two tests share nothing in memory. A `static` lock keeps no two tests apart, and a lock on a file taken with `std::fs::File::lock` does, under `cargo test` as well. Doctests, which nextest does not run, run on `cargo test --doc` in a step of their own, whether or not a test failed and with no limit per doctest. Unit tests of the job table refuse a `cargo test` or `cargo nextest run` command that goes around this, in this workflow and in every other one; tests that a script or a cargo plugin starts are outside their reach. A test that fails once fails the run and is never retried.
- **A job with no runner:** A job GitHub gives no runner waits fifteen minutes in the queue and is cancelled with no step run, which is no result. `.github/workflows/retry.yml` runs the failed jobs of such a CI or Release run again, up to eight attempts. A job that ran and failed is never run again.
- **Nightly:** `.github/workflows/nightly.yml` checks the security advisories, runs the replay corpus and the workspace's tests on Linux, runs the canary, and fails when the version `main` carries is not the latest published release, naming both versions and the fix: run the Release workflow.
- **Canary:** `.github/workflows/canary.yml` installs the newest Claude Code and Codex from their authors' own installers on Linux and macOS and launches each through the built `yunta`, with one turn (`yunta provider probe <id> --turn`) and the key the repository secret `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` gives. A provider without its secret is skipped, and the summary says so. It is no pull-request check: a pull request from a fork has no secrets, and a provider outage must not block a merge. Start it by hand with `gh workflow run canary.yml`. On your own machine, `cargo xtask canary --provider <id>` drives a live multi-turn session against the installed CLI, and `--bench <N>` measures session startup.
- **Built-in prices:** `crates/engine/data/prices.json` is the copy of the public price list of models that Yunta is built with. `cargo xtask prices` downloads the list and writes it; run it before a release, read the diff and commit it. CI checks its form and never its prices, so a price that changes fails no build.
- **Release** runs on every push to `main`, including a pull request merge. It reads `[workspace.package].version` from `Cargo.toml` and skips publication if a GitHub release for `v<version>` already exists. Publication requires the audit, builds and canary to pass. To retry manually, choose **Actions → Release → Run workflow** on `main`.
