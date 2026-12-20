# Connect a team server

Use a shared daemon when the person who starts a run, the machine that executes it and the reviewer are in different places. A Windows client also uses this setup for live work.

1. Choose the Unix host that owns the repository and provider access. Check a [local workflow](configure.md) there first.
2. Configure TLS and start the listener. Probe `/healthz` before connecting clients.
3. Set up login or issue a limited token. Connect a client, list the workflows and check that its project and role match your intent.
4. Add [bridges](bridges.md) and [organization policy](organizations.md) as needed. Plan storage, backups and a restore test before relying on the shared history.

## Starting the remote HTTP/HTTPS listener

Pass `--listen <host:port>` when starting the daemon on a Unix host. Provide `--tls-cert` and `--tls-key` to terminate TLS 1.3 directly, and optionally `--tls-client-ca` to require mutual TLS (mTLS) from remote clients and bridges:

```bash
yunta daemon start --listen 0.0.0.0:8443 \
  --tls-cert /etc/yunta/server.pem \
  --tls-key /etc/yunta/server.key \
  --tls-client-ca /etc/yunta/bridge-ca.pem
```

The server exposes HTTP/HTTPS and WebSocket endpoints:

- `POST /rpc` — authenticated JSON-RPC 2.0 endpoint (`Authorization: Bearer <token>`, `X-Yunta-Surface`).
- `GET /ws` — authenticated WebSocket endpoint (`wss://` over TLS) for live `subscribe` push updates.
- `GET /healthz` — JSON readiness check reporting server version and dead-lettered webhook deliveries (`failed_webhooks`).
- `GET /metrics` — OpenMetrics exposition telemetry (`application/openmetrics-text; version=1.0.0; charset=utf-8`) covering RPC totals, active/waiting runs, and failed webhook deliveries.
- `GET /.well-known/jwks.json` — RFC 8037 Ed25519 public key for verifying signed policy bundles and gateway run tokens.
- `GET /.well-known/yunta-oidc` — public OIDC issuer and client discovery metadata for `yunta login`.
- `GET /auth/login`, `GET /auth/callback`, and `POST /auth/logout` — interactive browser OIDC PKCE sign-in and session sign-out endpoints issuing full-role `HttpOnly; SameSite=Lax` web session cookies mapped from OIDC group claims (mutating endpoints enforce same-origin `Host`/`Origin` checks). Pending PKCE login state persists in the shared control store so callbacks work across multi-pod deployments, and when OIDC `client_id` is configured on a remote server, unauthenticated browser navigation to the SPA redirects automatically to `/auth/login`.
- `POST /gateway/v1/messages` (and `/gateway/messages`, `/gateway/v1/responses`, `/gateway/v1/chat/completions`) — optional streaming model gateway endpoint (enabled with `--gateway-upstream` or `YUNTA_GATEWAY_UPSTREAM`).

HTTP REST and WebSocket endpoints (`/rpc`, `/ws`, `/blobs/{digest}`, `/metrics`, `/gateway/*`, `/internal/opened-places`, and `/auth/*`) enforce `policy.rate_limit_per_minute` (backed by the shared control store in clustered PostgreSQL deployments) and return HTTP `429` JSON responses when exceeded.

Remote and PostgreSQL daemons persist their Ed25519 signing seed at `<data_dir>/signing.key` (`0600`) on first startup unless overridden by `YUNTA_SIGNING_KEY` or `YUNTA_SIGNING_KEY_FILE`. Pure local solo daemons (without `--listen` or `--postgres-url`) keep an ephemeral in-memory signing keypair until `policy.save` persists an organization policy bundle, writing `<data_dir>/signing.key` lazily on demand, and advertise enterprise capabilities (`remote`, `cluster`, `merge_queue`, `initiatives`) only when remote/PostgreSQL mode or local queue/initiative state is configured. Operational state—hashed tokens, protocol audit logs, registered projects, per-project schedules and firing history, webhook endpoints and delivery outbox, public events and reader cursors, run starters, signed policy bundles, browser web sessions, opened review places, remote workflow draft pull requests, gateway run token budgets, rate-limit windows, merge-queue reconcile locks, and UTC spend buckets—persists in the configured control store (SQLite locally or PostgreSQL in clustered deployments) across daemon restarts. In clustered PostgreSQL deployments, `LISTEN/NOTIFY` fans out policy updates, adoption changes, merge-queue snapshots, initiative transitions, run deletions, and forced decision-change updates across API pods, and unspecified `--listen` addresses (`0.0.0.0` / `::`) normalize to loopback addresses rather than advertising unreachable bind addresses when `--internal-url` is omitted. Live Kubernetes cluster environment provisioning is compiled in only when `yunta-engine` is built with the opt-in `k8s` Cargo feature.

When terminating TLS at a reverse proxy in front of `--listen`, set `YUNTA_TRUSTED_PROXIES` to a comma-separated list of proxy IPs or CIDRs (defaults to loopback `127.0.0.0/8,::1/128`, or set `none` to disable proxy header trust). Only peers matching `YUNTA_TRUSTED_PROXIES` may assert `X-Forwarded-Proto: https` for `Secure` cookies and `wss://` Content-Security-Policy headers.

## OIDC authentication and `yunta login`

Pass `--oidc-issuer <url>` (along with optional `--oidc-audience`, `--oidc-client-id`, `--oidc-groups-claim`, and `--oidc-role-map`, or the matching `YUNTA_OIDC_*` environment variables) with `--listen` to accept externally issued `RS256`, `ES256`, and `EdDSA` JWTs verified against the issuer's OIDC discovery document and JWKS. Group claims map to the highest configured Yunta role.

Developers sign in from macOS, Linux, or Windows with `yunta login`:

```bash
yunta --server https://yunta.internal:8443 login
yunta --server https://yunta.internal:8443 login --device
```

`yunta login` discovers the issuer from `/.well-known/yunta-oidc`, runs RFC 7636 PKCE Authorization Code Flow over a loopback callback (or RFC 8628 Device Authorization Grant with `--device`), and stores the short-lived bearer token in `<YUNTA_HOME or ~/.yunta>/credentials.json` (`0600` on Unix), preserving entries for other servers and failing closed if the file is corrupt. Setting `YUNTA_HOME` redirects the local socket, personal config, credentials file, and default data directory together. Subsequent commands targeting `--server` (or `YUNTA_SERVER`) use the stored credential automatically when `--token` and `YUNTA_TOKEN` are unset.

## Bearer tokens and role-based access control

Tokens draw 256 bits of OS cryptographic randomness and are stored strictly as SHA-256 hashes; raw token values are shown only once on creation and registered with the secret redactor so they never appear in logs or diagnostic bundles (long-lived service tokens stay registered for the daemon lifetime, ephemeral `web` and `gate_link` tokens expire from redaction once past their expiry, and webhook signing secrets are tracked per webhook name and evicted on rotation or removal).

```bash
yunta token create ci-reader --role viewer
yunta token list
yunta token revoke tok-1
```

Every remote RPC call enforces the closed role matrix (`viewer`, `runner`, `approver`, `admin`, `worker`, `bridge_relay`, `deployer`). Service tokens require `admin`, `bridge_relay` may only mint single-use viewer-scoped `gate_link` tokens (`15m` max lifetime) and cannot presign blob uploads, `worker` tokens are bound strictly to their own `worker_id` (`worker_id_mismatch`), project-scoped tokens are isolated to their bound project across RPCs and live WebSocket subscriptions (`project_scope_denied`), and single-use `web` and `gate_link` tokens cannot authenticate as persistent Bearer API tokens. Remote callers cannot access personal host configuration (`config.get`/`config.check`/`config.save` with `scope: "person"`), arbitrary host paths via `config.check(path)`, or personal host packs (`pack.*` with `global: true`).

## Connecting from remote hosts and Windows

On macOS, Linux, and Windows, pass `--server https://<host:port>` and `--token <tok>` (or set `YUNTA_SERVER` and `YUNTA_TOKEN`) to use CLI, `yunta mcp`, or `yunta tui` over the cross-platform HTTPS/TLS 1.3 transport. Set `YUNTA_CA_CERT` to trust a private enterprise CA bundle on top of the system's roots (every client-side process reads it: these commands, `yunta login`, `yunta worker`, and the bridges) and `YUNTA_CLIENT_IDENTITY_PEM` when connecting to an mTLS listener:

```bash
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" list --runs
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" tui
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" mcp
```

## Remote workflow edits

Remote servers do not maintain a personal workflow layer. Saving a workflow to the `person` place over a remote connection fails with `refused`. Saving a valid workflow to `project` enforces compare-and-swap `expected` revisions (matching either the live on-disk SHA-256 revision or an existing persisted draft PR revision) and opens or updates a draft pull request targeting the repository's resolved default base branch through the configured forge rather than writing directly to the default branch.

## Schedules, webhooks, backups, restore, and diagnostics

- **Restart-idempotent cron schedules:** `yunta schedule set <name> <workflow> <cron>`, `schedule list`, `schedule fire <name>`, and `schedule remove <name>` (as well as `.yunta/schedules.yaml` loaded at startup) evaluate five-field UTC cron expressions in a background loop on the active leader, persist claimed `(name, fire_at_ms)` slots in the control store so restarts never double-fire a slot, and enforce `catchup` (`skip` or `once`) and `overlap` (`skip`, `queue`, or `allow`).
- **Asynchronous signed webhooks and corporate upstream proxies:** `yunta webhook set <name> <url> <secret>` registers an HTTP/HTTPS receiver. Every outward public event atomically enqueues a pending delivery row in the same database transaction as the event log; a leader-gated background worker redacts secrets while keeping webhook bodies valid JSON (emitting `"[REDACTED]"` if a broken policy regex puts the redactor into fail-closed mode), signs each request with HMAC-SHA256 (`X-Yunta-Timestamp` and `X-Yunta-Signature`), rejects cloud-metadata and private/loopback IP destinations by default (set `YUNTA_WEBHOOK_ALLOW_PRIVATE=1` on self-hosted internal networks to permit RFC 1918 / loopback receivers), retries transient failures with exponential backoff, and marks exhausted rows as dead-lettered (`failed_deliveries` in `daemon.status` and `failed_webhooks` in `GET /healthz`). OIDC discovery and JWKS fetches similarly block cloud metadata unconditionally and reject private/loopback addresses unless the operator-configured `--oidc-issuer` is itself a literal loopback or private IP (or `YUNTA_OIDC_ALLOW_PRIVATE=1` is set), preventing DNS rebinding from public issuer hostnames onto internal RFC 1918 networks. Corporate outbound proxies may be pinned via `network.upstream_proxy` in `machine`, `organization`, or `person` configuration layers (rejected in project config); the session egress proxy chains permitted traffic through the upstream proxy while continuing to enforce private-IP and metadata SSRF guards locally. Behind TLS inspection, `network.ca_bundle` in the `machine` or `organization` layer gives webhook delivery, OIDC discovery and JWKS, the model gateway's upstream, knowledge search, the GitHub forge, the S3 blob store, and the PostgreSQL control store the same roots as every launched session; the daemon reads it at start (see [Corporate TLS root CAs](configure.md#corporate-tls-root-cas-and-upstream-proxies)).
- **Live backups and safe restore:** `yunta backup <archive.tar.gz|dir>` runs SQLite `VACUUM INTO` (`0600`) on local deployments (or `pg_dump --format=custom` on PostgreSQL deployments), copies the content-addressed `objects/` tree and optional `signing.key` while runs are active (serialized with `yunta gc`), and writes a SHA-256 `manifest.json` (packing an atomic `0600` `.tar.gz` archive when the destination ends in `.tar.gz` or `.tgz`). `yunta restore <archive.tar.gz|dir>` verifies manifest checksums, gzip stream integrity, and `PRAGMA integrity_check` in a private staging directory before touching live storage, refuses to run while a daemon holds `<socket>.lock`, removes stale `yunta.db-wal`, `yunta.db-shm`, and `yunta.db-journal` sidecars, sets `0600`/`0700` permissions, and atomically swaps `objects/` so stale blobs are purged cleanly.
- **Local daemon lifecycle and multi-repository routing:** `yunta daemon start` holds an exclusive kernel lock on `<socket>.lock` (`0600`), watches its bound socket inode, handles `SIGINT` and `SIGTERM` cleanly with SQLite WAL checkpointing, binds its on-demand loopback web UI to a deterministic preferred port in `49152..60000` derived from `<data_dir>` (falling back to an ephemeral port only when occupied so browser storage persists across restarts), and accepts `--idle-exit <duration>` (used automatically with `15m` when CLI, TUI, or MCP auto-starts a local daemon, disabled for explicit foreground starts and service units, and rejected when combined with `--listen`). A single local daemon serves multiple local repositories dynamically through the Unix-socket `initialize.project_root` handshake, auto-registering each git repository under a stable project slug so runs stay pinned to their owning repository across restarts, resuming interrupted runs concurrently per project, building a per-project forge client whose `forge.token` resolves strictly from machine or person configuration layers (or daemon environment variables) and never from project `.yunta/config.yaml`, and failing closed with `unregistered_project_root` on project-scoped methods (including `ingestion.submit`) invoked from an unregistered non-git directory. Project-scoped bearer tokens and explicit ingestion target projects also fail closed with `not_found` when the referenced project is unregistered instead of falling back to the default repository. When a rebuilt binary connects to an idle local daemon at the same executable path with no other clients or active runs, it hands off automatically; otherwise it warns and leaves the running daemon untouched until `yunta daemon restart`.
- **Redacted diagnostics and rolling JSON logs:** `yunta daemon start` writes structured JSON-per-line logs to `<data_dir>/logs/daemon.log*` (daily rotation, 7-day retention, `0700` directory, filtered by `YUNTA_LOG`). `yunta diagnose [run-id] [--output <path.tar.gz>]` collects daemon version, sandbox backend, redacted config, redacted tail of the rolling daemon log, and run event kinds without leaking registered secrets, optionally writing a checksummed `0600` `.tar.gz` archive.

[Manage shared storage](metrics-rag-and-learning.md) · [Recover and restore](recovery.md) · [Scale to workers](cluster-and-initiatives.md)
