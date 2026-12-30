# Connect a team server

Use a shared daemon when the person who starts a run, the host that executes it, and the reviewer sit on different machines—or when connecting from Windows clients.

1. Choose a Unix host with repository and provider access, and verify a [local workflow](configure.md) there first.
2. Configure TLS, start the listener, and probe `GET /healthz`.
3. Configure OIDC login or issue scoped RBAC tokens, then connect a client and verify its role and project scope.
4. Install the [bridges](bridges.md) you want, and add [organization policy](organizations.md), and [scheduled backups](recovery.md) before scaling.

## Start the remote HTTP/HTTPS listener

Pass `--listen <host:port>` on a Unix host. Supply `--tls-cert` and `--tls-key` for native TLS 1.3 termination, and optionally `--tls-client-ca` to require mutual TLS (mTLS):

```bash
yunta daemon start --listen 0.0.0.0:8443 \
  --tls-cert /etc/yunta/server.pem \
  --tls-key /etc/yunta/server.key \
  --tls-client-ca /etc/yunta/bridge-ca.pem
```

### Exposed endpoints

| Endpoint | Purpose |
| --- | --- |
| `POST /rpc` | Authenticated JSON-RPC 2.0 endpoint (`Authorization: Bearer <token>`, `X-Yunta-Surface`) |
| `GET /ws` | Authenticated WebSocket (`wss://`) for live `subscribe` notifications |
| `GET /healthz` | Readiness check reporting server version and dead-lettered webhooks (`failed_webhooks`) |
| `GET /metrics` | OpenMetrics telemetry covering RPC counts, active/waiting runs, and webhook failures |
| `GET /.well-known/jwks.json` | RFC 8037 Ed25519 public key for signed policy bundles and gateway run tokens |
| `GET /.well-known/yunta-oidc` | Public OIDC issuer and client discovery metadata for `yunta login` |
| `GET /auth/login`, `/auth/callback`, `POST /auth/logout` | Interactive browser OIDC PKCE login/logout issuing `HttpOnly; SameSite=Lax` cookies (unauthenticated browser traffic redirects to `/auth/login` when OIDC is enabled) |
| `POST /gateway/v1/*` | Optional streaming model gateway (`/gateway/v1/messages`, `/responses`, `/chat/completions`) enabled with `--gateway-upstream` |

### Persistence, rate limits, and reverse proxies

- **Control-plane state:** Hashed tokens, audit logs, registered projects, schedules, webhooks, public events, signed policies, web sessions, draft workflow PRs, rate-limit windows, and what each project spends in a day and a month persist in SQLite locally or PostgreSQL in clustered deployments (where `LISTEN/NOTIFY` fans out live updates across pods).
- **Signing key:** Remote and PostgreSQL daemons persist their Ed25519 seed at `<data_dir>/signing.key` (`0600`) unless overridden by `YUNTA_SIGNING_KEY` or `YUNTA_SIGNING_KEY_FILE`.
- **Rate limiting.** Each person and bridge has its own `policy.rate_limit_per_minute` allowance. A bridge polls 30 times a minute and makes additional requests for each update. A limit near that rate delays its messages. When the allowance runs out, `rate_limited` includes `retry_after_ms`. A zero limit blocks requests until an administrator changes it, so the error gives no retry time.
- REST endpoints and WebSocket handshakes return HTTP `429` with a `ProtocolError` when a request exceeds the limit. RPC methods return the error in the JSON-RPC response.
- **Reverse proxies:** When terminating TLS upstream, set `YUNTA_TRUSTED_PROXIES` to allowed proxy IPs or CIDRs (defaults to loopback `127.0.0.0/8,::1/128`, or `none` to disable). Only trusted proxies may assert `X-Forwarded-Proto: https` for `Secure` cookies and `wss://` CSP headers.

## OIDC authentication and `yunta login`

Pass `--oidc-issuer <url>` (plus optional `--oidc-audience`, `--oidc-client-id`, `--oidc-groups-claim`, and `--oidc-role-map`, or `YUNTA_OIDC_*` variables) with `--listen` to verify external `RS256`, `ES256`, and `EdDSA` JWTs against OIDC discovery and JWKS. Group claims map to the highest configured Yunta role.

Sign in from macOS, Linux, or Windows:

```bash
yunta --server https://yunta.internal:8443 login
yunta --server https://yunta.internal:8443 login --device
```

`yunta login` runs PKCE Authorization Code Flow over a loopback callback (or Device Authorization Grant with `--device`) and stores the short-lived bearer token in `<YUNTA_HOME or ~/.yunta>/credentials.json` (`0600` on Unix). Subsequent commands targeting `--server` or `YUNTA_SERVER` reuse that credential automatically.

## Bearer tokens and RBAC

Tokens draw 256 bits of OS randomness, persist strictly as SHA-256 hashes, are printed once on creation, and register with the secret redactor so raw values never leak into logs or diagnostic bundles:

```bash
yunta token create ci-reader --role viewer
yunta token list
yunta token revoke tok-1
```

| Role | Typical scope |
| --- | --- |
| `viewer` | Read-only inspection of runs, receipts, and health metrics |
| `runner` | Start, steer, stop, and resume runs within permitted projects |
| `approver` | Leave review notes and resolve human decision gates |
| `admin` | Manage tokens, projects, policies, schedules, webhooks, and project config |
| `worker` | Scoped strictly to its own `worker_id` for leased execution (`worker_id_mismatch` otherwise) |
| `bridge_relay` | Be the [bridge](bridges.md) that the token is named after: bring work items, and act for the people whose accounts are linked, or as itself where a workspace gives it access |
| `deployer` | Report deployment outcomes for adoption checks |

The last three roles are for programs, so a token of theirs opens no browser session (`token_role`). Project-scoped tokens fail closed (`project_scope_denied`) outside their bound project across RPCs and live subscriptions. Remote callers cannot inspect personal host config (`scope: "person"`), arbitrary host paths, or global personal packs.

## Connect from remote hosts and Windows

Pass `--server` and `--token` (or set `YUNTA_SERVER` and `YUNTA_TOKEN`). Set `YUNTA_CA_CERT` for a private enterprise CA, trusted on top of the system's roots by every client-side process (these commands, `yunta login`, `yunta worker`, and the bridges), and `YUNTA_CLIENT_IDENTITY_PEM` for mTLS:

```bash
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" list --runs
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" tui
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" mcp
```

## Remote workflow edits

Remote servers refuse edits to the personal workflow layer. Saving to `project` checks the expected revision and opens or updates a draft pull request against the repository's default branch. The draft and its Git branch belong to the selected connector, repository and project. If you switch connectors or repositories, reload the workflow before saving. Restore the original selection to resume its draft.

## Schedules, webhooks, proxies, and diagnostics

- **Idempotent cron schedules:** `yunta schedule set <name> <workflow> <cron>` (and `.yunta/schedules.yaml`) evaluates five-field UTC cron expressions on the active leader, persists claimed `(name, fire_at_ms)` slots to avoid double-firing across restarts, and enforces `catchup` (`skip`, `once`) and `overlap` (`skip`, `queue`, `allow`). A firing starts its run and does not wait for it, so a long run delays no other schedule.
- **Signed webhooks and SSRF guards:** `yunta webhook set <name> <url> <secret>` atomically enqueues outward public events, redacts secrets while keeping JSON valid, signs requests with HMAC-SHA256 (`X-Yunta-Timestamp`, `X-Yunta-Signature`), blocks cloud-metadata and private/loopback IPs by default (override with `YUNTA_WEBHOOK_ALLOW_PRIVATE=1` on internal networks), retries with exponential backoff, and tracks exhausted deliveries in `/healthz`. OIDC fetches apply the same private-IP guard (`YUNTA_OIDC_ALLOW_PRIVATE=1`).
- **Corporate outbound proxies:** Set `network.upstream_proxy` in `machine`, `organization`, or `person` layers (rejected in project YAML) to chain confined session traffic through an enterprise proxy while keeping private-IP and metadata SSRF guards active. Behind TLS inspection, `network.ca_bundle` in the `machine` or `organization` layer gives webhook delivery, OIDC discovery and JWKS, the model gateway's upstream, knowledge search, the price list, the S3 blob store, and the PostgreSQL control store the same roots as every launched session; the daemon reads it at start (see [Corporate TLS root CAs](configure.md#corporate-tls-root-cas-and-upstream-proxies)).
- **Multi-repository local daemons:** A single local daemon serves multiple local repositories via the Unix-socket handshake, pins each repository under a stable project slug, binds its loopback web UI to a deterministic port in `49152..60000`, exits after `15m` idle when auto-started, and automatically hands off to a rebuilt binary when idle.
- **Rolling logs and redacted diagnostics:** Daemon logs write JSON lines to `<data_dir>/logs/daemon.log*` (daily rotation, 7-day retention, filtered by `YUNTA_LOG`). Remote callers receive `[REDACTED]` for host paths in errors, and unexpected `internal` faults return a scrubbed message with a unique `fault_id` logged via `tracing::error!` so operators can correlate failures in `daemon.log*`. Run `yunta diagnose [run-id] --output diagnose.tar.gz` to export a redacted diagnostic bundle.

[Manage shared storage](metrics-rag-and-learning.md) · [Backups and recovery](recovery.md) · [Scale with workers](cluster-and-initiatives.md)
