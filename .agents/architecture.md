# Architecture

Crates separate workflow semantics, OS confinement, provider drivers, the daemon, and the interfaces.

## Workspace crates

| Crate | Owns | Depends on |
|---|---|---|
| `yunta-provider-catalog` | Static CLI profiles (`wasm32`) | nothing in workspace |
| `yunta-domain` | IDs, docs, YAML edits, expr, shell, policy, launch, drift, grants, naming, knowledge, metrics, learning, RAG, envs, queue, cluster, initiatives (`wasm32`) | `provider-catalog` |
| `yunta-domain-wasm` | WebAssembly bindings: workflow check, YAML edits, naming previews, code folds (`wasm32`) | `domain` |
| `yunta-contract` | Session rules, refusals, per-node run tools, contract compiler, and schema publisher | `domain` |
| `yunta-store` | `EventStore`/`BlobStore`, `ControlStore`/`BlobBackend`, SQLite & Postgres (`LISTEN`), SigV4 S3 blobs, projections, kept words, side chats, backups | `domain` |
| `yunta-sandbox` | `Confinement`, Seatbelt & `bwrap`, `HostPaths`, `CaBundle`, probe, hardlink audit, egress proxy, redactor, process sweep, Compose envs | `domain` |
| `yunta-providers` | The one launch of each provider CLI, managed settings, probe steps, skills, policy broker, error classifier, persistent drivers | `provider-catalog`, `domain`, `sandbox` |
| `yunta-workspace` | Hermetic git, worktree leases, run/task/judgment trees, `--with-changes`, `gc` | `domain`, `sandbox` |
| `yunta-exec` | Output distillation, confined commands, 4-phase judging, prompt compilation | `domain`, `sandbox`, `providers`, `workspace` |
| `yunta-forge` | `ForgePort`, `GitHubForge` (HTTP/ETag), `UnconfiguredForge`, `InMemoryForge` double | nothing in workspace |
| `yunta-protocol` | JSON-RPC 2.0 framing, `ErrorCode`/`ProtocolError`, methods, RBAC, views, `SubscriptionEvent`, `methods.json` (`wasm32`) | `domain` |
| `yunta-engine` | Run engine, run thread, kept words, side chat, CAS `WorkflowStore`, `PackManager`, `KnowledgeRegistry`, `RagBroker`, metrics, learning, receipts | `domain`, `contract`, `store`, `sandbox`, `providers`, `workspace`, `exec`, `forge`, `protocol` |
| `yunta-server` | Unix daemon, remote HTTP `/rpc`+`/ws`+`/blobs`+`/healthz`+`/metrics`+gateway, leader/`LISTEN`, RBAC, policy, audit, schedules, outbox | `domain`, `store`, `sandbox`, `providers`, `workspace`, `forge`, `protocol`, `engine` |
| `yunta-worker` | Unix worker fenced by `lease_epoch`, presigned checkpoints, no DB/forge/engine links | `domain`, `sandbox`, `workspace`, `exec`, `protocol`, `client` |
| `yunta-client` | Transport-free `ClientCore` (`wasm32`), Unix (`socket`), HTTP/WSS and bridge helpers (`https`) | `domain`, `protocol` |
| `yunta-render` | Prose glossary, `GraphSpec`, `Stories` and `Document` builders, `RunWindow` (`wasm32`) | `domain`, `protocol` |
| `yunta-tui` | Ratatui terminal UI over `surco-tty` and `surco-tokens` | `domain`, `protocol`, `client`, `render` |
| `yunta-desktop` | GPUI desktop app: multi-window, PTY, Unix/WSS push (sub-workspace) | `domain`, `protocol`, `client`, `render` |
| `yunta-mcp` | MCP stdio server: non-internal methods as `<group>_<action>` | `domain`, `protocol`, `render` |
| `yunta-bridge-github` | GitHub webhook/PR bridge (`X-Hub-Signature-256`, `yunta-forge`, `events.since`, `/yunta`) | `domain`, `forge`, `protocol`, `client`, `render` |
| `yunta-bridge-jira` | Jira webhook/REST bridge (HMAC/Connect JWT `qsh`, ADF, transitions, `/yunta`) | `domain`, `protocol`, `client`, `render` |
| `yunta-bridge-slack` | Slack Events, Slash Commands, Block Kit, `events.since` bridge (`X-Slack-Signature`, `/yunta`) | `domain`, `protocol`, `client`, `render` |
| `yunta-testkit` | Compiled doubles (`fake-claude`, `fake-codex`, `fake-acp`), `ProtocolTestProvider`, `DriverContract` | `domain`, `protocol`, `sandbox`, `providers` |
| `yunta` | CLI binary, TUI/MCP launch, daemon start/restore, Unix bridges, session/sandbox helpers | `domain`, `protocol`, `client`, `render`, `tui`, `mcp` |
| `xtask` | `deps`, `smells`, `docs`, `schema`, `sdk`, `tokens`, `web`, `packs`, `quick`, `phase`, `canary`, `ci.yml` | `domain`, `protocol`, `engine`, `sandbox`, `providers`, `testkit` |

## Architectural boundaries

- `yunta-domain` holds workflow parsing, checking, expressions, events, `fold`, and `next` with zero async/I/O deps (`wasm32`).
- Presentation crates (`render`, `tui`, `desktop`, `mcp`, bridges) talk only via `yunta-client`/`yunta-protocol`.
- Browser UI lives in `web/` (React + Vite), embeds into `yunta` via `target/web-dist/`, and loads `yunta-domain-wasm` lazily for Studio and a run's code.
- Heavy UI hosts stay out of `[workspace].default-members` so routine builds stay fast.

## Product rules

- Every run uses OS confinement (`sandbox-exec` on macOS, `bwrap` on Linux) or explicit machine-level `sandbox: external`; no silent fallback. [deps]
- All workspace boundary rules hold under `cargo xtask deps --check`. [deps]
- **Reading a run:** The daemon words a run once and `RunWindow` decides what its window holds, sends, and says; a screen only paints. [test engine/run_thread] [test render/run_window_script]
- **Side chat:** A question leaves its run as it was, and the box of its answer holds that run alone. [test engine/side_chat]
- User docs avoid internal agent links and keep required living manual pages. [test xtask/docs]
- Committed `.github/workflows/ci.yml` matches `xtask/src/ci.rs` byte for byte. [test xtask/ci::committed_ci_workflow_matches_generated_table]

## Cross-cutting

- Production code passes the deny lints of `[workspace.lints]` and never drops a value with `let _`. [smell let_underscore_in_prod]
- `yunta-tui` and `yunta-desktop` never name `RunState`/`RunEvent`/`fold`/`next`; `yunta-render` never shadows Surco names. [smell ui_names_run_state] [smell surco_shadow_type]
- Fold reducers handle every event variant explicitly without `_ =>`. [smell wildcard_in_fold]
- Every HTTP client starts from a trust-store builder. [smell http_client_outside_owner]
- Daemon-side crates read the home and `PATH` only through `HostPaths`. [smell home_lookup_outside_owner]
- Smell counters never rise above `xtask/smells.baseline` or `origin/main`. [smell version_words]
