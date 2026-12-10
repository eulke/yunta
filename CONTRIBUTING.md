# Contributing to Yunta

Thank you for contributing to Yunta. This guide covers the local development setup, verification tiers, and pull request requirements.

## Prerequisites

- Rust toolchain pinned by [rust-toolchain.toml](rust-toolchain.toml) (installed automatically by `rustup`).
- Recommended local accelerators:
  - [`sccache`](https://github.com/mozilla/sccache) with `RUSTC_WRAPPER=sccache` so external dependencies stay cached across branches and worktrees.
  - [`cargo-nextest`](https://nexte.st/) for fast parallel test execution.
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

## Code quality and documentation rules

- Workspace lints forbid `unsafe` code and deny `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `indexing_slicing`, `exit`, and `dbg_macro` in production code (unit tests exempt assertion helpers via `clippy.toml`).
- Every numeric `const` carries a `///` comment explaining why it has that value.
- Documentation, comments, and UI text use clear present-tense English.
- Update the living manual under `docs/` (including `docs/roadmap.md`) in the same pull request as user-visible changes.
- `.github/workflows/ci.yml` is generated from `xtask/src/ci.rs` via `cargo xtask ci --write-workflow`. Never hand-edit it.
- Pull requests merge when every check required by the `ok` CI job is green.
