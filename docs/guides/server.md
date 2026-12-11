# Running a Team Server and Remote Clients

Yunta runs both as a local Unix-socket daemon (`0600`) and as an authenticated remote HTTP JSON-RPC 2.0 team server serving CLI, MCP, TUI, and bridge clients across macOS, Linux, and Windows.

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
- `GET /healthz` — JSON readiness check reporting server version and dead-lettered webhook deliveries.
- `GET /metrics` — OpenMetrics 0.0.4 telemetry covering RPC totals, active/waiting runs, and failed webhook deliveries.
- `GET /.well-known/jwks.json` — RFC 8037 Ed25519 public key for verifying signed policy bundles and gateway run tokens.
- `POST /gateway/messages` — optional streaming model gateway endpoint (enabled with `--gateway-upstream` or `YUNTA_GATEWAY_UPSTREAM`).

The daemon persists its Ed25519 signing seed at `<data_dir>/signing.key` (`0600`) on first startup unless overridden by `YUNTA_SIGNING_KEY` or `YUNTA_SIGNING_KEY_FILE`.

## Bearer tokens and role-based access control

Tokens draw 256 bits of OS cryptographic randomness and are stored strictly as SHA-256 hashes; raw token values are shown only once on creation and registered with the secret redactor so they never appear in logs or diagnostic bundles.

```bash
yunta token create ci-reader --role viewer
yunta token list
yunta token revoke tok-1
```

Every remote RPC call enforces the closed role matrix (`viewer`, `runner`, `approver`, `admin`, `worker`, `bridge_relay`, `deployer`). Service tokens require `admin`, `bridge_relay` may only mint single-use viewer-scoped `gate_link` tokens (`15m` max lifetime), and single-use `web` and `gate_link` tokens cannot authenticate as persistent Bearer API tokens.

## Connecting from remote hosts and Windows

On macOS, Linux, and Windows, pass `--server https://<host:port>` and `--token <tok>` (or set `YUNTA_SERVER` and `YUNTA_TOKEN`) to use CLI, `yunta mcp`, or `yunta tui` over the cross-platform HTTPS/TLS 1.3 transport. Set `YUNTA_CA_CERT` to trust a private enterprise CA bundle and `YUNTA_CLIENT_IDENTITY_PEM` when connecting to an mTLS listener:

```bash
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" list --runs
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" tui
yunta --server https://yunta.internal:8443 --token "$YUNTA_TOKEN" mcp
```

## Remote workflow edits

Remote servers do not maintain a personal workflow layer. Saving a workflow to the `person` place over a remote connection fails with `refused`. Saving a valid workflow to `project` opens (or updates) a draft pull request through the configured forge rather than writing directly to the default branch.

## Schedules, backups, restore, and diagnostics

- **Restart-idempotent schedules:** `yunta schedule set <name> <workflow> <cron>`, `schedule list`, `schedule fire <name>`, and `schedule remove <name>` persist claimed `(name, fire_at_ms)` slots so daemon restarts never double-fire a scheduled slot.
- **Live backups and safe restore:** `yunta backup <dir>` runs SQLite `VACUUM INTO` and copies the content-addressed `objects/` tree while runs are active. `yunta restore <dir>` restores the database and objects on Unix hosts and refuses to run while a daemon holds the socket lock.
- **Local daemon lifecycle:** `yunta daemon start` holds an exclusive kernel lock on `<socket>.lock` (`0600`), watches its bound socket inode, handles `SIGINT` and `SIGTERM` cleanly with SQLite WAL checkpointing, and accepts `--idle-exit <duration>` (used automatically with `15m` when CLI, TUI, or MCP auto-starts a local daemon, disabled for explicit foreground starts and service units, and rejected when combined with `--listen`). When a rebuilt binary connects to an idle local daemon at the same executable path with no other clients or active runs, it hands off automatically; otherwise it warns and leaves the running daemon untouched until `yunta daemon restart`.
- **Redacted diagnostics:** `yunta diagnose [run-id]` collects daemon version, sandbox backend, redacted config, redacted daemon log tail, and run event kinds without leaking registered secrets.
