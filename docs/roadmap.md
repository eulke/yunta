# Public Capability Roadmap

This page tracks Yunta's product capabilities as they ship. Every entry reflects current repository state in plain product terms.

| Capability | Status | Summary |
|---|---|---|
| Workspace tooling, dependency boundaries, smell ratchet, and single-source CI | `Available` | Workspace lints, architectural dependency checks (`xtask deps`), prose and boundary checks (`xtask smells`), doc integrity (`xtask docs`), diff-aware `quick` verification, and generated `.github/workflows/ci.yml`. |
| Workflow language, static checker, event log, fold/scheduler, and SQLite store | `Available` | Span-preserving `saphyr` YAML parser, typed expression evaluator, static `check` across 21 rules, pure `fold`/`next` state machine, session contract builder, WAL SQLite + content-addressed blob store, JSON Schemas, and core `starter` and `fragua` packs. |
| OS confinement, egress proxy, and provider CLI drivers | `Available` | macOS Seatbelt and Linux bubblewrap backends, authenticated per-session egress proxy, hardlink and environment isolation, `session-bridge` and `sandbox-helper`, persistent Claude Code, Codex, and Antigravity ACP drivers with quota classification, contract suites, and `xtask canary`. |
| Execution engine, hermetic workspaces, daemon, CLI, and MCP server | `Available` | Hermetic git worktree leases, deterministic prompt compilation and 4-phase judgment, gate notes with line passages and round diffing, compare-and-swap workflow saves, pack lockfiles, JSON-RPC 2.0 `0600` Unix daemon, wasm32-capable `client` and `render` over Surco, full `yunta` CLI, and `yunta mcp` server with CLI/MCP event-log parity. |
| Interactive terminal UI and cross-platform Windows client | `Available` | Full-screen terminal interface (`yunta-ui` `wasm32`-ready Surco `App` + thin `yunta-tui` host over `surco-tui::run`) with all six screens, interactive Plan Review Desk with inline passage notes and 2-step confirmation, Surco guards, < 5 ms frame budget, and CLI/MCP/TUI event-log parity; Windows client boundary verified under `xtask deps`. |
| Team server, authentication, organization policies, and container deployment | `In progress` | HTTPS/WebSocket API, RBAC, policy layers and ceilings, key-through-gateway mode, and rootless container images. |
| Browser web UI and visual workflow canvas | `Planned` | WebAssembly web interface with span-preserving visual workflow editor and live run inspection. |
| Native desktop application | `Planned` | Hardware-accelerated macOS, Linux, and Windows desktop client sharing the Surco UI layer. |
| External bridges (GitHub, Jira, Slack) and workspace naming templates | `Planned` | Inbound webhooks, PR/issue sync, Jira and Slack triage, and configurable branch/worktree templates. |
| Supply-chain hardening and untrusted-input safety profile | `Planned` | Untrusted-input static verification, policy guards, and hardened pack auditing. |
| Federated knowledge and guarded learning loop | `Planned` | Local, Git, and RAG knowledge sources with deterministic replay snapshots and anti-weakening draft-PR learning proposals. |
| Ephemeral test environments, flaky test diagnosis, and PR-only merge queue | `Planned` | Isolated Compose/Kubernetes preview services, JUnit flake attribution, and guarded PR-only merge queue. |
| Multi-node cluster and standalone `yunta-worker` | `Planned` | Distributed execution across isolated worker binaries with Postgres/S3 control plane and failover fencing. |
| Packaging, notarized releases, and compatibility suite | `Planned` | Multi-platform binaries, Homebrew tap, signed desktop packages, SBOMs, and published protocol schemas. |
