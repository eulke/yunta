# Changelog

All notable product releases of Yunta are documented here.

## 0.1.0

### Core workflow engine and storage
- Span-preserving YAML workflow language (`version: 1`) with typed expression evaluation and 21 static check rules (`yunta check`, including `--profile untrusted-safe`).
- Pure append-only event log, deterministic `fold`/`next` state machine, and content-addressed blob storage backed by WAL SQLite (local) and PostgreSQL + S3 presigned blobs (server and cluster).
- Hermetic git worktree leases with configurable `${...}` branch and worktree naming templates, `branch_rebound` replay tracking, and `yunta gc`.
- Four-phase criterion judgment (`base`, `proof`, `head`, `delivered`), gate review notes with line passages and round diffing, and verifiable `Receipt` digests.
- Bundled workflow packs (`starter`, `fragua`, `bugfix-repro`, `test-coverage`, `merge-repair`) with canonical Ed25519-signed `packs.lock` support.

### Confinement and provider sessions
- Operating-system confinement on macOS (`sandbox-exec`) and Linux (`bwrap`) with fresh environments, private home directories, hardlink auditing, and authenticated per-session egress proxies.
- Persistent drivers for Claude Code (`claude`), OpenAI Codex (`codex`), and Antigravity (`agy` / `antigravity`) with session MCP bridging, quota classification, and live `xtask canary` verification.

### Calm interfaces and external bridges
- One JSON-RPC 2.0 protocol (`106` methods, public schemas under `schemas/` and `crates/protocol/schemas/methods.json`) across CLI, MCP server (`yunta mcp`), TUI (`yunta tui`), browser web workspace (`yunta-web` WASM via `yunta open`), and native desktop application (`yunta-desktop` over `surco-desktop` on macOS, Linux, and Windows).
- Span-preserving visual workflow editing (`WorkflowEdit` + Surco `Flowchart`) in both Web and TUI.
- Cross-platform Windows client binary (CLI, TUI, MCP) connecting over HTTPS to remote Unix servers.
- Bidirectional GitHub, Jira, and Slack bridges with atomic incident deduplication, delegated actor mapping, and CLI event-log parity.

### Team server, governance, and cluster scaling
- Remote HTTP server (`/rpc`, `/healthz`, `/metrics`, `/.well-known/jwks.json`) with SHA-256 bearer tokens, full `(Method, Role)` RBAC, schedules, HMAC-SHA256 webhooks, live backups, and redacted diagnostics.
- Monotonic organization policy ceilings, Ed25519-signed policy bundles, key-through-gateway mode, `yunta/verified` commit checks, and separate JSONL audit export.
- Local, Git, and Control-Plane HTTP RAG federated knowledge mirrors with RBAC-before-relevance filtering, receipt SHA pinning, toggleable four-quadrant metrics, and guarded anti-weakening learning proposals.
- Digest-pinned egress-blocked Compose and Kubernetes (`PodSecurity: restricted`) ephemeral test environments, JUnit flakiness diagnosis, and PR-only merge queue (`pr_api_strict`) with `RejudgmentReceipt` verification.
- Active-Passive leader election, WFQ scheduling, standalone `yunta-worker` binary fenced by `lease_epoch`, 32 MiB filtered checkpoints, multi-repo Initiative DAGs, and gradual Adoption Levels 0–3.

### Packaging and compatibility
- Multi-platform release archives (`yunta`, `yunta-worker`, Windows client, `yunta-desktop`), rootless GHCR control-plane and worker container images, Homebrew tap formula, `install.sh` with SHA-256 verification, CycloneDX SBOMs, GitHub build provenance attestations, and committed Replay compatibility corpus.
