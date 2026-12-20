# Changelog

All notable product releases of Yunta are documented here.

## Unreleased

### Run and host configuration
- A run freezes what the work is and never how this machine reaches a provider. Every launch of a run resolves gateways, provider profiles, secret sources, CA bundles, the upstream proxy, `env.pass`, and read permissions from the live `machine`, `organization`, and `person` layers over the project file the run started with, under the scope of the caller that started the run. A trusted-layer change reaches the next launch of a running or resumed run; an edit to `.yunta/config.yaml` after the start never does.
- The `run_environment_refreshed` event is removed, and `run_created` holds no host value.
- A launch whose host configuration does not resolve stops the run with the layer's diagnostic and fix (`config_invalid`). A launch that declares a secret the live layers do not give stops it the same way (`secret_unavailable`). The run resumes once the configuration resolves.

### Provider gateways
- A gateway is a property of its provider: `providers.<id>.gateway` is a URL, or a mapping with one of `url`, `env`, `file`, or `exec` plus `access` and, for an agent Yunta knows no base-URL setting for, `base_url_env`. The top-level `gateways:` map and its `ca_bundle`, `direct_egress`, `auth`, `id`, and `path` keys are removed; each fails as an unknown key.
- The gateway's credential is one of the provider's `secrets`, written as a secret name or `VARIABLE: SECRET`. A secret in one of the CLI's credential variables withholds the person's own login from the session, with or without a gateway. Corporate roots go in `network.ca_bundle`, the base path goes in the URL, and a gateway-bound provider opens its CLI's public hosts only when `hosts:` lists them.
- `provider.status` reports `builtin` instead of a gateway id and `direct_egress`; `gateway_unavailable` preflight issues name only the provider; session gateway labels name the provider.

### One trust store
- `network.ca_bundle` reaches every TLS client of the daemon as well as every launched process: knowledge search, webhook delivery, OIDC discovery and JWKS, the model gateway's upstream, the GitHub forge, the S3 blob store, and the PostgreSQL control store trust the system's roots plus the bundle from `yunta daemon start`. `YUNTA_WEBHOOK_CA_CERT`, `YUNTA_OIDC_CA_CERT`, and `YUNTA_GATEWAY_CA_CERT` are removed, and the daemon does not read `YUNTA_CA_CERT`.
- A daemon whose trusted layers give no usable trust store (a layer that does not parse, a bundle that does not load) still starts, so `yunta check --config` can report the cause, and it refuses each of its own clients with that diagnostic instead of trusting the system's roots alone. OIDC, the S3 store, the PostgreSQL store, and the built-in gateway stop `yunta daemon start` with exit code 1.
- A bundle must hold root certificates a TLS client accepts; a file that only looks like PEM is refused with `network_ca_bundle_invalid`.
- Client-side processes (CLI, MCP, and TUI against a server, the bridges, `yunta worker`, and `yunta login`) trust the system's roots plus `YUNTA_CA_CERT`, the remote WebSocket included, which trusts the system's roots instead of a built-in root list.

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
