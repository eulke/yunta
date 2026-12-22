# Architecture

Yunta separates pure workflow semantics, OS confinement, provider drivers, daemon replay, and Surco interfaces across crates with checked dependency boundaries.

## Workspace crates

| Crate | Owns | Depends on |
|---|---|---|
| `yunta-provider-catalog` | Static CLI profiles (`wasm32`) | nothing in workspace |
| `yunta-domain` | IDs, docs, YAML edits, expr, shell, policy, naming, knowledge, metrics, learning, RAG, envs, flakiness, queue, cluster, initiatives (`wasm32`) | `provider-catalog` |
| `yunta-domain-wasm` | Lazy WebAssembly bindings for pure workflow check, lossless YAML edits, and workspace naming previews (`wasm32`) | `domain` |
| `yunta-contract` | Session rules, refusals, per-node run tools, contract compiler, and schema publisher | `domain` |
| `yunta-store` | `EventStore`/`BlobStore`, `ControlStore`/`BlobBackend`, SQLite & Postgres (`LISTEN`), SigV4 S3 blobs, projections, backups | `domain` |
| `yunta-sandbox` | `Confinement`, macOS Seatbelt & Linux `bwrap`, probe, hardlink audit, egress proxy, redactor, process sweep, Compose envs | `domain` |
| `yunta-providers` | Profile binding, skills, symlink-safe policy broker, error classifier, persistent drivers | `provider-catalog`, `domain`, `sandbox` |
| `yunta-workspace` | Hermetic git wrapper, worktree leases, run/task/judgment trees, `--with-changes`, and `gc` | `domain`, `sandbox` |
| `yunta-exec` | Output distillation, confined commands, 4-phase judging, and immutable-to-volatile prompt compilation | `domain`, `contract`, `sandbox`, `providers`, `workspace` |
| `yunta-forge` | `ForgePort` trait, `GitHubForge` HTTP/ETag client, `UnconfiguredForge` fallback, and `InMemoryForge` double | nothing in workspace |
| `yunta-protocol` | JSON-RPC 2.0 framing, `ErrorCode`/`ProtocolError`, methods, RBAC, views, `SubscriptionEvent`, `methods.json` (`wasm32`) | `domain` |
| `yunta-engine` | Run engine, gate notes, CAS `WorkflowStore`, `PackManager`, `KnowledgeRegistry`, `RagBroker`, metrics, learning, receipts | `domain`, `contract`, `store`, `sandbox`, `providers`, `workspace`, `exec`, `forge`, `protocol` |
| `yunta-server` | Unix daemon, remote HTTP `/rpc`+`/ws`+`/blobs`+`/healthz`+`/metrics`+gateway, leader/`LISTEN`, RBAC, policy, audit, schedules, outbox | `domain`, `store`, `sandbox`, `providers`, `workspace`, `forge`, `protocol`, `engine` |
| `yunta-worker` | Continuous Unix worker fenced by `lease_epoch` with presigned checkpoints, zero DB/forge/engine links | `domain`, `sandbox`, `workspace`, `exec`, `protocol`, `client` |
| `yunta-client` | Transport-free `ClientCore` (`wasm32`), Unix (`socket`), HTTP/WSS and bridge helpers (`https`) | `domain`, `protocol` |
| `yunta-render` | Single prose glossary, proof-file folding, canonical `GraphSpec` builders, `Stories`, and `Document` builders (`wasm32`) | `domain`, `protocol` |
| `yunta-tui` | Native Ratatui terminal cockpit over `surco-tty`, `surco-tokens`, `TuiApp`, and `DaemonPerformer` | `domain`, `protocol`, `client`, `render` |
| `yunta-desktop` | Native GPUI desktop workstation: multi-window, PTY, Unix/WSS push (sub-workspace) | `domain`, `protocol`, `client`, `render` |
| `yunta-mcp` | Control MCP stdio server exposing non-internal methods as `<group>_<action>` with JSON and Markdown | `domain`, `protocol`, `render` |
| `yunta-bridge-github` | GitHub webhook/PR bridge (`X-Hub-Signature-256`, `yunta-forge`, `events.since`, `/yunta`) | `domain`, `forge`, `protocol`, `client`, `render` |
| `yunta-bridge-jira` | Jira webhook/REST bridge (HMAC/Connect JWT `qsh`, ADF, transitions, `/yunta`) | `domain`, `protocol`, `client`, `render` |
| `yunta-bridge-slack` | Slack Events, Slash Commands, Block Kit, `events.since` bridge (`X-Slack-Signature`, `/yunta`) | `domain`, `protocol`, `client`, `render` |
| `yunta-testkit` | Compiled doubles (`fake-claude`, `fake-codex`, `fake-acp`), `ProtocolTestProvider`, `DriverContract` | `domain`, `protocol`, `sandbox`, `providers` |
| `yunta` | CLI binary, TUI/MCP launch, daemon start/restore, Unix bridges, session/sandbox helpers | `domain`, `protocol`, `client`, `render`, `tui`, `mcp` |
| `xtask` | `deps`, `smells`, `docs`, `schema`, `sdk`, `tokens`, `web`, `packs`, `quick`, `phase`, `canary`, `ci.yml` | `domain`, `protocol`, `engine`, `sandbox`, `providers`, `testkit` |

## Architectural boundaries

- `yunta-domain` holds workflow parsing, checking, expressions, events, `fold`, and `next` with zero async/I/O deps (`wasm32`).
- Presentation crates (`render`, `tui`, `desktop`, `mcp`, bridges) talk only via `yunta-client`/`yunta-protocol`.
- Browser UI lives in `web/` (TypeScript + React + Vite), embeds into `yunta` via `target/web-dist/`, and loads `yunta-domain-wasm` lazily for workflow studio checks and edits.
- Surco tokens unify visual identity; `yunta-tui` drives Ratatui over `surco-tty`, `yunta-desktop` uses GPUI directly, and CLI/MCP/bridges emit pure `surco-core` documents.
- Heavy UI hosts stay out of `[workspace].default-members` so routine builds stay fast.

## Product rules

- Every run uses OS confinement (`sandbox-exec` on macOS, `bwrap` on Linux) or explicit machine-level `sandbox: external`; no silent fallback. [deps]
- All workspace boundary rules hold under `cargo xtask deps --check`. [deps]
- User docs avoid internal agent links and keep required living manual pages. [test xtask/docs]
- Committed `.github/workflows/ci.yml` matches `xtask/src/ci.rs` byte for byte. [test xtask/ci::committed_ci_workflow_matches_generated_table]

## Cross-cutting

- Production code forbids `unsafe`, `unwrap`, `expect`, `panic`, `todo`, `unimplemented`, `indexing_slicing`, `exit`, and `dbg_macro`. [smell let_underscore_in_prod]
- `yunta-tui` and `yunta-desktop` never name `RunState`/`RunEvent`/`fold`/`next`; `yunta-render` never shadows Surco names. [smell ui_names_run_state] [smell surco_shadow_type]
- Fold reducers handle every event variant explicitly without `_ =>`. [smell wildcard_in_fold]
- Every HTTP client starts from a trust-store builder. [smell http_client_outside_owner]
- Smell counters never rise above `xtask/smells.baseline` or `origin/main`. [smell version_words]
