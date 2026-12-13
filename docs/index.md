# Yunta Manual

This manual documents Yunta from product overview down to technical guarantees. It evolves in lockstep with the codebase so every page reflects current behavior.

## 1. Product overview and tutorial

- [Core Concepts](concepts.md) — workflows, runs, gates, evidence, operating-system confinement, hermetic workspaces, and deployment profiles.
- [Tutorial](tutorial.md) — hands-on walkthrough from `yunta init` through plan review notes, forge sync, receipt verification, and `yunta mcp`.
- [Public Roadmap](roadmap.md) — live capability status (`Available`, `In progress`, `Planned`).

## 2. Guides

- [Writing Workflows](guides/writing-workflows.md) — workflow YAML structure, static check rules, and revision-checked compare-and-swap saves.
- [Interactive Terminal Interface (TUI)](guides/tui.md) — native Ratatui terminal cockpit over `surco-tty`, live daemon push views, inline Plan Review notes, and reflow-safe two-step confirmations.
- [Browser Web Workspace and Visual Workflow Editor](guides/web.md) — WebAssembly browser app, 3-layer calm destinations (`Today · Work · Health · Knowledge · Settings`), span-preserving workflow editor, and loopback `yunta open`.
- [Native Desktop Application](guides/desktop.md) — hardware-accelerated macOS, Linux, and Windows desktop host over `surco-desktop`, single-foreground session continuity, non-destructive tray/notifications, and multi-daemon connectivity.
- [Workspace Naming and Federated Knowledge](guides/workspace-and-knowledge.md) — configurable branch/worktree templates, `branch_rebound` tracking, Local and Git knowledge mirrors, RBAC-before-relevance filtering, and receipt SHA pinning.
- [Team Server and Remote Clients](guides/server.md) — remote HTTP JSON-RPC server, bearer tokens and RBAC, Windows clients, schedules, live backups, and redacted diagnostics.
- [Organizations, Policy Bundles, and Gateway](guides/organizations.md) — monotonic policy ceilings, Ed25519 signed bundles, key-through-gateway with JWKS, `yunta/verified`, `remote_only`, audit JSONL export, and rootless containers.
- [Public Events, Webhooks, and External Bridges](guides/bridges.md) — `events.since`/`events.ack` cursors, HMAC-SHA256 webhooks, and runnable GitHub, Jira, and Slack bridges (`yunta bridge`).
- [Bidirectional Ingestion, Untrusted Safety, and Gradual Adoption](guides/ingestion-and-adoption.md) — `WorkItemEnvelope`, `incidents` deduplication, Jira and GitHub issue ingestion, delegated actor mapping, `--profile untrusted-safe`, Ed25519 signed packs, and adoption levels.
- [Postgres/S3 Storage, Toggleable Metrics, Federated RAG, and Guarded Learning](guides/metrics-rag-and-learning.md) — PostgreSQL event store, S3 presigned blobs, four-quadrant opt-in metrics, Control-Plane HTTP RAG with deterministic replay, and anti-weakening draft-PR learning proposals.
- [Ephemeral Environments, JUnit Flakiness, and PR-Only Merge Queue](guides/environments-and-merge-queue.md) — egress-blocked Compose test stacks, strict JUnit flakiness diagnosis, PR-only `pr_api_strict` merge queue with `RejudgmentReceipt` verification, guarded `yunta/merge-repair`, and Adoption Level 2.
- [Cluster Scaling, Standalone Workers, Kubernetes Environments, and Initiatives](guides/cluster-and-initiatives.md) — Active-Passive leader failover, WFQ scheduling, standalone `yunta-worker` fenced by `lease_epoch`, 32 MiB filtered checkpoints, Kubernetes `PodSecurity: restricted` environments, multi-repo Initiative DAGs, and Adoption Level 3.
- [Writing and Auditing Packs](guides/writing-packs.md) — pack manifests, lockfiles, auditing, and bundled `starter`, `fragua`, and `bugfix-repro` packs.
- [Recovery and Workspace Cleanup](guides/recovery.md) — daemon lifecycle, event-log projection rebuilds, resuming stopped runs, and garbage collection.

## 3. Security and operation

- [Security Model](../SECURITY.md) — threat model, macOS Seatbelt and Linux bubblewrap confinement, egress proxy policy, honest credential-reachability tables, and security disclosure.
- [Confinement and Provider Sessions](explanation/security-and-sessions.md) — OS sandbox architecture, authenticated egress proxy, session MCP bridge, persistent Claude Code, Codex, and Antigravity drivers, and canary verification.
- [Contributing](../CONTRIBUTING.md) — local toolchain, compiler cache setup, tiered verification commands (`quick`, `phase`, `ci`), and code quality standards.

## 4. Technical reference

- [Workflow Language, Contracts, and Event Store](reference/language.md) — workflow YAML structure, node kinds, typed expressions, static check rules, bundled packs (`starter`, `fragua`), event fold, and SQLite store.
- [Protocol Reference](reference/protocol.md) — JSON-RPC 2.0 handshake, method groups, structured errors, and CLI/MCP parity.
- [Compatibility Guarantees and Version Matrix](compatibility.md) — event-log replay guarantees, protocol and schema versioning, provider CLI version ranges, and release artifact matrix.
- [Changelog](../CHANGELOG.md) and [Code of Conduct](../CODE_OF_CONDUCT.md).
- Public JSON Schemas live under `schemas/` and protocol method schemas live at `crates/protocol/schemas/methods.json`.
