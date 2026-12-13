# Architecture

Yunta separates pure workflow semantics, OS confinement, provider drivers, daemon replay, and Surco interfaces across crates with checked dependency boundaries.

## Workspace crates

| Crate | Owns | Depends on |
|---|---|---|
| `yunta-domain` | IDs, docs, YAML edits, expr, policy, naming, knowledge, metrics, learning, RAG, envs, flakiness, merge queue, cluster, initiatives (`wasm32`) | nothing in workspace |
| `yunta-contract` | Session rules, refusals, per-node run tools, contract compiler, and document schema publisher | `domain` |
| `yunta-store` | `EventStore`/`BlobStore`, `ControlStore`/`BlobBackend`, checksummed SQLite & Postgres (`LISTEN`), SigV4 S3 blobs, projections, backups | `domain` |
| `yunta-sandbox` | `Confinement`, macOS Seatbelt & Linux `bwrap`, probe, hardlink audit, egress proxy, env, redactor, process cleanup, Compose envs | `domain` |
| `yunta-providers` | Provider profiles (`claude`, `codex`, `antigravity`), skills, symlink-safe policy broker, error classifier, and persistent drivers | `domain`, `sandbox` |
| `yunta-workspace` | Hermetic git wrapper, worktree lease table, run/task/judgment trees, `--with-changes`, and `gc` | `domain`, `sandbox` |
| `yunta-exec` | Output distillation, confined commands, 4-phase criterion judging, and immutable-to-volatile prompt compilation | `domain`, `contract`, `sandbox`, `providers`, `workspace` |
| `yunta-forge` | `ForgePort` trait, real `GitHubForge` HTTP/ETag client, `UnconfiguredForge` production fallback, and `InMemoryForge` test double | nothing in workspace |
| `yunta-protocol` | JSON-RPC 2.0 framing, `ErrorCode`/`ProtocolError`, 111 methods, RBAC `Role::can_invoke`, views, `methods.json` (`wasm32`) | `domain` |
| `yunta-engine` | Run engine, gate notes, CAS `WorkflowStore`, `PackManager`, `KnowledgeRegistry`, `RagBroker`, metrics, learning loop, receipts | `domain`, `contract`, `store`, `sandbox`, `providers`, `workspace`, `exec`, `forge`, `protocol` |
| `yunta-server` | Unix daemon, remote HTTP `/rpc`+`/blobs`+`/healthz`+`/metrics`+gateway, leader/`LISTEN`, RBAC, policy, audit, schedules, outbox | `domain`, `store`, `sandbox`, `providers`, `workspace`, `forge`, `protocol`, `engine` |
| `yunta-worker` | Continuous Unix worker fenced by `lease_epoch` with presigned checkpoints, zero DB/forge/engine links | `domain`, `sandbox`, `workspace`, `exec`, `protocol`, `client` |
| `yunta-client` | Transport-free `ClientCore` (`wasm32`), browser (`browser`), Unix socket (`socket`), HTTP and shared bridge helpers (`https`) | `domain`, `protocol` |
| `yunta-render` | Single prose glossary, Yunta Surco pieces, proof-file folding, `Stories`, and `Doc` builders (`wasm32`-ready) | `domain`, `protocol` |
| `yunta-ui` | Host-independent Surco `App` (`YuntaApp`, Plan Desk, Web/Desktop workspace, workflow editor, `Stories`, `wasm32`) | `domain`, `protocol`, `client`, `render` |
| `yunta-tui` | Thin terminal host (`surco_tui::run` + `DaemonPerformer`) | `protocol`, `client`, `ui` |
| `yunta-web` | WASM browser host over `surco-web` (`wasm32`) | `domain`, `protocol`, `client`, `render`, `ui` |
| `yunta-desktop` | Native desktop host over `surco-desktop` (separate sub-workspace) | `domain`, `protocol`, `client`, `render`, `ui` |
| `yunta-mcp` | Control MCP stdio server exposing non-internal methods as `<group>_<action>` with JSON and Markdown | `domain`, `protocol`, `render` |
| `yunta-bridge-github` | GitHub webhook and PR bridge (`X-Hub-Signature-256`, `yunta-forge`, `events.since`, `/yunta`) | `domain`, `forge`, `protocol`, `client`, `render` |
| `yunta-bridge-jira` | Jira webhook and REST bridge (HMAC/Connect JWT `qsh`, ADF comments, transitions, `/yunta`) | `domain`, `protocol`, `client`, `render` |
| `yunta-bridge-slack` | Slack Events, Slash Commands, Block Kit, and `events.since` bridge (`X-Slack-Signature`, `/yunta`) | `domain`, `protocol`, `client`, `render` |
| `yunta-testkit` | Compiled protocol doubles (`fake-claude`, `fake-codex`, `fake-acp`), `ProtocolTestProvider`, `TestToolServer`, `DriverContract` | `domain`, `sandbox`, `providers` |
| `yunta` | CLI binary, TUI/MCP launch, daemon start/restore, Unix bridges, and session/sandbox helpers | `domain`, `protocol`, `client`, `render`, `ui`, `tui`, `mcp` |
| `xtask` | `deps`, `smells`, `docs`, `schema`, `packs`, `quick`, `phase`, `canary`, and `.github/workflows/ci.yml` generator | `domain`, `protocol`, `engine`, `sandbox`, `providers`, `testkit` |

## Architectural boundaries

- `yunta-domain` holds workflow parsing, checking, expressions, events, `fold`, and `next` with zero async or I/O dependencies, compiling for `wasm32-unknown-unknown`.
- Presentation crates (`yunta-render`, `yunta-ui`, `yunta-tui`, `yunta-web`, `yunta-desktop`, `yunta-mcp`, bridges) read protocol views via `yunta-client`/`yunta-protocol` rather than engine internals.
- Surco owns drawing; Yunta presentation crates build Surco pieces/views and never shadow Surco types or depend on terminal/window/browser runtimes directly.
- Heavy UI hosts stay out of `[workspace].default-members` so routine builds stay fast.

## Product rules

- Every run uses OS confinement (`sandbox-exec` on macOS, `bwrap` on Linux) or explicit machine-level `sandbox: external`; no silent fallback. [deps]
- All workspace boundary rules hold under `cargo xtask deps --check`. [deps]
- User docs avoid internal agent links and keep required living manual pages. [test xtask/docs]
- Committed `.github/workflows/ci.yml` matches `xtask/src/ci.rs` byte for byte. [test xtask/ci::committed_ci_workflow_matches_generated_table]

## Cross-cutting

- Production code forbids `unsafe`, `unwrap`, `expect`, `panic`, `todo`, `unimplemented`, `indexing_slicing`, `exit`, and `dbg_macro`. [smell let_underscore_in_prod]
- `yunta-ui` never names internal `RunState`/`RunEvent`/`fold`/`next`; presentation crates never shadow Surco primitive names. [smell ui_names_run_state] [smell surco_shadow_type]
- Fold reducers handle every event variant explicitly without `_ =>`. [smell wildcard_in_fold]
- Smell counters never rise above `xtask/smells.baseline` or `origin/main`. [smell version_words]
