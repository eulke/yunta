# Changelog

All notable product releases of Yunta are documented here.

## 0.1.1

### Provider gateways and confinement
- First-class provider gateways (`gateways:` and `providers.<id>.gateway`) with four-tier configuration lock-in (`machine` > `org` > `person` > `project`), CLI alias and override enforcement across `command` and `acp`, SSRF and endpoint validation, and organization policy controls (`gateways_required`, `gateways_allow`, `gateways_forbid_dynamic_url`, `gateways_allow_private`).
- OS sandbox confinement for loopback and private gateways: pinned loopback ports under macOS Seatbelt and Linux `bwrap` (via per-session Unix-to-loopback bridges), session-local `ca_bundle` staging, bounded URL and auth source resolution, Claude credential and cloud-switch isolation with startup crash sweep cleanup, and Codex `modelProvider` verification on resume.
- Preflight `gateway_unavailable` classification and remediation, `provider.status` gateway visibility with remote origin redaction across RPC, events, receipts, and verification, `yunta doctor --box --provider`, and gateway status surfacing across CLI, Web, Desktop, and TUI.

### Reliability and packaging
- Per-invocation `YUNTA_SESSION` marks in `box.run` so concurrent sandbox diagnostic commands do not sweep sibling processes on exit.
- Offline Homebrew formula test (`yunta completions bash`) in `scripts/render-homebrew-formula.sh` so `brew test` passes inside Homebrew's sandbox without starting a local daemon.

## 0.1.0

### Core workflow engine and storage
- Span-preserving YAML workflow language (`version: 1`) with typed expression evaluation, subworkflow calls (`kind: call`), typed workflow inputs, and 23 static check rules (`yunta check`, including `--profile untrusted-safe`).
- Pure append-only event log, deterministic `fold`/`next` state machine, and content-addressed blob storage backed by WAL SQLite (local) and PostgreSQL + S3 presigned blobs (server and cluster).
- Hermetic git worktree leases with configurable `${...}` branch and worktree naming templates, multi-repo routing, `branch_rebound` replay tracking, and `yunta gc`.
- Four-phase criterion judgment (`base`, `proof`, `head`, `delivered`), isolated judgment builds, gate review notes with line passages and round diffing, and verifiable `Receipt` digests.
- Preflight readiness checks (`run.preflight` readiness and launch modes) with typed input validation and `input_invalid` classification before spending tokens.
- Bundled workflow packs (`starter`, `fragua`, `bugfix-repro`, `test-coverage`, `merge-repair`) with canonical Ed25519-signed `packs.lock` support.

### Confinement and provider sessions
- Operating-system confinement on macOS (`sandbox-exec`) and Linux (`bwrap`) with fresh environments, private home directories, hardlink auditing, authenticated per-session egress proxies, and authenticated git forge support.
- Persistent drivers for Claude Code (`claude`), OpenAI Codex (`codex`), and Antigravity (`agy` / `antigravity`) with auto model selection, session MCP bridging, quota classification, and live `xtask canary` verification.

### Interfaces and external bridges
- One JSON-RPC 2.0 protocol (`115` methods, WebSocket push subscriptions, generated TypeScript SDK, and public schemas under `schemas/` and `crates/protocol/schemas/methods.json`) across CLI, MCP server (`yunta mcp`), native Ratatui TUI (`yunta tui`), browser web workspace (`yunta-web` with embedded WASM validator via `yunta open`), and native GPUI desktop application (`yunta-desktop` on macOS, Linux, and Windows).
- Guided onboarding and readiness checks, span-preserving visual workflow editing (`WorkflowEdit`) in Web Studio and TUI, tear-off panels and embedded PTY terminals in Desktop, and typed workflow input forms across CLI, Web, Desktop, and TUI.
- Cross-platform Windows client binary (CLI, TUI, MCP) connecting over HTTPS to remote Unix servers.
- Bidirectional GitHub, Jira, and Slack bridges with atomic incident deduplication, delegated actor mapping, and CLI event-log parity.

### Team server, governance, and cluster scaling
- Remote HTTP server (`/rpc`, `/healthz`, `/metrics`, `/.well-known/jwks.json`) with OIDC and SHA-256 bearer tokens, full `(Method, Role)` RBAC, schedules, HMAC-SHA256 webhooks, live backups, and redacted diagnostics.
- Monotonic organization policy ceilings, Ed25519-signed policy bundles, key-through-gateway mode, `yunta/verified` commit checks, and separate JSONL audit export.
- Local, Git, and Control-Plane HTTP RAG federated knowledge mirrors with RBAC-before-relevance filtering, receipt SHA pinning, toggleable four-quadrant metrics, and guarded evolution and learning proposals with cross-surface parity.
- Digest-pinned egress-blocked Compose and Kubernetes (`PodSecurity: restricted`) ephemeral test environments, JUnit flakiness diagnosis, and PR-only merge queue (`pr_api_strict`) with `RejudgmentReceipt` verification.
- Active-Passive leader election, WFQ scheduling, standalone `yunta-worker` binary fenced by `lease_epoch`, 32 MiB filtered checkpoints, multi-repo Initiative DAGs, and gradual Adoption Levels 0–3.

### Packaging and compatibility
- Multi-platform release archives (`yunta`, `yunta-worker`, Windows client, `yunta-desktop`), rootless GHCR control-plane and worker container images, Homebrew tap formula, `install.sh` with SHA-256 verification, CycloneDX SBOMs, GitHub build provenance attestations, living manual (`docs/`), and committed Replay compatibility corpus.
