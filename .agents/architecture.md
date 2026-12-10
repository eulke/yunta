# Architecture

Yunta separates pure workflow semantics, operating-system confinement, provider protocol drivers, daemon state and replay, and Surco-rendered interfaces across distinct crates with checked dependency boundaries.

## Workspace crates

| Crate | Owns | Depends on |
|---|---|---|
| `yunta-domain` | Validated identifiers, documents, span-preserving `saphyr` YAML loader, closed typed expression language, config layers, workflow AST, static `check`, walk simulator, events, failures, pure `fold`, and deterministic `next` scheduler | nothing in the workspace |
| `yunta-contract` | Session rules table, structured refusals, per-node run tool catalog, immutable-to-volatile contract compiler, and document schema publisher | `domain` |
| `yunta-store` | `EventStore` and `BlobStore` traits, WAL-mode SQLite log and transactional projections, content-addressed local objects, outbox, cursors, backups, and forward migrations | `domain` |
| `yunta-sandbox` | Declarative `Confinement`, macOS Seatbelt and Linux `bubblewrap` backends, startup probe, hardlink alias audit, authenticated egress proxy, fresh env builder, secret redactor, process-group cleanup, and Linux `sandbox-helper` | `domain` |
| `yunta-providers` | Declarative provider profiles (`claude`, `codex`, `antigravity`), skill materialization, symlink-safe write policy broker, error classification, and persistent bidirectional protocol drivers (`ClaudeControlDriver`, `CodexAppServerDriver`, `AcpDriver`) | `domain`, `contract`, `sandbox` |
| `yunta-testkit` | Compiled Rust protocol doubles (`fake-claude`, `fake-codex`, `fake-acp`), Unix-socket MCP `TestToolServer`, and `DriverContract` suite | `domain`, `contract`, `sandbox`, `providers` |
| `yunta` | CLI binary with internal `session-bridge` and `sandbox-helper` subcommands (`yunta-sandbox` gated behind `cfg(unix)`) | `domain` |
| `xtask` | Dependency boundary checks, smell ratchet, agent and living doc checks, schema sync, diff-aware `quick` runner, stage checks, live `canary` probe, and `.github/workflows/ci.yml` generation | `domain`, `sandbox`, `providers`, `testkit` |

## Architectural boundaries

- Pure domain logic (`yunta-domain`) holds workflow parsing, static checking, expression evaluation, event log types, `fold`, and the `next` scheduler with zero async runtime or I/O dependencies, compiling cleanly for `wasm32-unknown-unknown`.
- Execution primitives (`yunta-exec`, `yunta-sandbox`, `yunta-providers`, `yunta-workspace`) isolate OS confinement, egress proxy, provider CLI drivers, and hermetic git worktrees behind typed contracts.
- Presentation crates (`yunta-render`, `yunta-ui`, `yunta-tui`, `yunta-web`, `yunta-desktop`, `yunta-mcp`, and bridges) read protocol views through `yunta-client` and `yunta-protocol` rather than internal engine or domain run state.
- Surco owns terminal, web, and desktop drawing; Yunta presentation crates build Surco views and never shadow Surco primitive types or depend directly on terminal/window/browser runtimes.
- Heavy UI hosts (`yunta-desktop`, `yunta-web`) stay out of `[workspace].default-members` so routine builds and `cargo xtask quick` stay fast.

## Product rules

- Every run is confined by an operating-system sandbox (`sandbox-exec` on macOS, `bwrap` on Linux) or explicit machine-level `sandbox: external`; Yunta never silently falls back to an unconfined session. [deps]
- Every workspace boundary rule between core, worker, presentation, browser, Windows client, and Surco crates holds under `cargo xtask deps --check`. [deps]
- User-facing documentation stays free of internal agent doc links and maintains the required living manual files. [test xtask/docs]
- The committed `.github/workflows/ci.yml` matches the single job table in `xtask/src/ci.rs` byte for byte. [test xtask/ci::committed_ci_workflow_matches_generated_table]

## Cross-cutting

- Production code forbids `unsafe`, `unwrap`, `expect`, `panic`, `todo`, `unimplemented`, `indexing_slicing`, `exit`, and `dbg_macro`; unit tests exempt the five assertion helpers via `clippy.toml`. [smell let_underscore_in_prod]
- `yunta-ui` never references internal domain `RunState`, `RunEvent`, `fold`, or `next`, and presentation crates never shadow Surco primitive names (`Doc`, `Screen`, `Piece`, `Element`, `Line`, `Span`, `Cells`). [smell ui_names_run_state] [smell surco_shadow_type]
- Fold reducers handle every event variant explicitly with zero wildcard `_ =>` arms. [smell wildcard_in_fold]
- Smell counters never rise above `xtask/smells.baseline` or the `origin/main` merge base. [smell version_words]
