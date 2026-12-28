# Architecture

Crates separate workflow semantics, OS confinement, provider drivers, the daemon, and the interfaces.

## Workspace crates

| Crate | Owns | Depends on |
|---|---|---|
| `yunta-blocking` | Work that waits without an `await` | nothing in workspace |
| `yunta-provider-catalog` | Static CLI profiles (`wasm32`) | nothing in workspace |
| `yunta-domain` | IDs, docs, plans, YAML edits, expr, shell, policy, launch, drift, grants, naming, knowledge, metrics, learning, RAG, envs, queue, cluster, initiatives (`wasm32`) | `provider-catalog` |
| `yunta-domain-wasm` | WebAssembly bindings: workflow check, YAML edits, naming previews, code folds (`wasm32`) | `domain` |
| `yunta-contract` | Session rules, refusals, per-node run tools, plan guide, contract compiler, and schema publisher | `domain` |
| `yunta-store` | `EventStore`/`BlobStore`, `ControlStore`/`BlobBackend`, SQLite & Postgres (`LISTEN`), SigV4 S3 blobs, projections, kept words, side chats, backups | `blocking`, `domain` |
| `yunta-sandbox` | `Confinement`, Seatbelt & `bwrap`, `HostPaths`, `CaBundle`, probe, hardlink audit, egress proxy, redactor, process sweep | `blocking`, `domain` |
| `yunta-environments` | Service containers of a run, over Docker/Podman | `domain`, `sandbox` |
| `yunta-providers` | The one launch of each provider CLI, managed settings, probe steps, skills, policy broker, error classifier, persistent drivers | `provider-catalog`, `domain`, `sandbox` |
| `yunta-workspace` | Hermetic git, worktree leases, run/task/judgment trees, `--with-changes`, `gc` | `blocking`, `domain`, `sandbox` |
| `yunta-exec` | Output distillation, confined commands, 4-phase judging, prompt compilation | `domain`, `sandbox`, `providers`, `workspace` |
| `yunta-forge` | `ForgePort`, `GitHubForge` (HTTP/ETag), `UnconfiguredForge`, `InMemoryForge` double | `blocking` |
| `yunta-protocol` | JSON-RPC 2.0 framing, `ErrorCode`/`ProtocolError`, methods, RBAC, views, `SubscriptionEvent`, `methods.json` (`wasm32`) | `domain` |
| `yunta-engine` | Run engine, run thread, kept words, side chat, CAS `WorkflowStore`, `PackManager`, `KnowledgeRegistry`, `RagBroker`, metrics, learning, receipts | `blocking`, `domain`, `contract`, `store`, `sandbox`, `environments`, `providers`, `workspace`, `exec`, `forge`, `protocol` |
| `yunta-server` | Unix daemon, remote HTTP/WebSocket API, gateway, leader/`LISTEN`, RBAC, policy, audit, schedules, outbox | `blocking`, `domain`, `store`, `sandbox`, `environments`, `providers`, `workspace`, `forge`, `protocol`, `engine` |
| `yunta-worker` | Unix worker fenced by `lease_epoch`, presigned checkpoints, no DB/forge/engine links | `domain`, `sandbox`, `workspace`, `exec`, `protocol`, `client` |
| `yunta-client` | Transport-free `ClientCore` (`wasm32`), Unix (`socket`), HTTP/WSS (`https`) | `protocol` |
| `yunta-render` | Prose glossary, `GraphSpec`, `Stories` and `Document` builders, `RunWindow` (`wasm32`) | `domain`, `protocol` |
| `yunta-tui` | Ratatui terminal UI over `surco-tty` and `surco-tokens` | `domain`, `protocol`, `client`, `render` |
| `yunta-desktop` | GPUI desktop app: multi-window, PTY, Unix/WSS push (sub-workspace) | `domain`, `protocol`, `client`, `render` |
| `yunta-mcp` | MCP stdio server: non-internal methods as `<group>_<action>` | `domain`, `protocol`, `render` |
| `yunta-bridge` | What any bridge is built from: connection, people, `/yunta` commands, work, events | `domain`, `protocol`, `client`, `render` |
| `yunta-bridge-github` | GitHub issue and PR comments | `bridge`, `forge` |
| `yunta-bridge-jira` | Jira comments (ADF) and transitions | `bridge` |
| `yunta-bridge-slack` | Slack commands, threads and Block Kit | `bridge` |
| `yunta-testkit` | Compiled doubles (`fake-claude`, `fake-codex`, `fake-acp`), `ProtocolTestProvider`, `DriverContract` | `domain`, `protocol`, `sandbox`, `providers` |
| `yunta` | CLI binary, TUI/MCP launch, daemon start/restore, bridge install, session/sandbox helpers | `domain`, `protocol`, `client`, `render`, `tui`, `mcp` |
| `xtask` | Repository automation | `domain`, `protocol`, `engine`, `sandbox`, `providers`, `testkit` |

## Architectural boundaries

- `yunta-domain` holds workflow parsing, checking, expressions, events, `fold`, and `next` with zero async/I/O deps (`wasm32`).
- Presentation crates (`render`, `tui`, `desktop`, `mcp`, bridges) talk only via `yunta-client`/`yunta-protocol`.
- A bridge is a program outside Yunta that uses what the protocol offers all of them. No other crate names its tool. [deps] [smell bridge_tool_outside_bridge]
- Browser UI lives in `web/` (React + Vite), embeds into `yunta` via `target/web-dist/`, and loads `yunta-domain-wasm` lazily for Studio and a run's code.

## Product rules

- Every run uses OS confinement (`sandbox-exec` on macOS, `bwrap` on Linux) or explicit machine-level `sandbox: external`; no silent fallback. [deps]
- **Reading a run:** The daemon words a run once and `RunWindow` decides what its window holds, sends, and says; a screen only paints. [test engine/run_thread] [test render/run_window_script]
- **Side chat:** A question leaves its run as it was, and the box of its answer holds that run alone. [test engine/side_chat]
- User docs avoid internal agent links and keep required living manual pages. [test xtask/docs]

## Cross-cutting

- Production code passes the deny lints of `[workspace.lints]` and never drops a value with `let _`. [smell let_underscore_in_prod]
- `yunta-tui` and `yunta-desktop` never name `RunState`/`RunEvent`/`fold`/`next`; `yunta-render` never shadows Surco names. [smell ui_names_run_state] [smell surco_shadow_type]
- Fold reducers handle every event variant explicitly without `_ =>`. [smell wildcard_in_fold]
- Every HTTP client starts from a trust-store builder. [smell http_client_outside_owner]
- What waits without an `await` goes through `yunta_blocking`, so the daemon's other tasks go on. [test workspace/git::others_go_on_while_git_works]
- Daemon-side crates read the home and `PATH` only through `HostPaths`. [smell home_lookup_outside_owner]
- Smell counters never rise above `xtask/smells.baseline` or `origin/main`. [smell version_words]
