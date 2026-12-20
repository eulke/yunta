# Security Policy

## Reporting a vulnerability

If you discover a security vulnerability in Yunta, please report it privately through GitHub Security Advisories on this repository instead of opening a public issue. Include reproduction steps, affected operating system and version, and impact assessment.

## Threat model

An agent session executes unreviewed code guided by a model that may have read untrusted input. Yunta treats every agent session as an untrusted process.

| Protected asset | Threat |
|---|---|
| Yunta state | A session answering its own gate, reading or modifying the event log, or speaking directly to the daemon. |
| User secrets | A session reading SSH keys, cloud credentials, `.env` files, or tokens belonging to other tools. |
| Repository integrity | A session mutating `.git`, workflow instructions, protected tests, or files outside its assigned worktree. |
| Network egress | A session exfiltrating source code or credentials to unapproved hosts. |
| Host resources | A session leaving surviving background processes, exhausting memory, or filling disk space. |

## Core security invariants

1. **No tool execution in the daemon:** Yunta runs every agent tool inside the session's operating-system box, never in the daemon process.
2. **One OS box per session:** Every provider CLI and all of its child processes run under one Seatbelt profile (macOS) or `bwrap` namespace (Linux). On macOS, nested sandboxes fail inside an outer profile, so the CLI's inner sandbox is disabled inside Yunta's outer box.
3. **No box, no run:** If the host cannot enforce confinement, preflight refuses to start the run and prints the remediation. Operators running inside an outer VM or container boundary may opt into `sandbox: external` only in the machine layer; that fact is recorded in every session and receipt.
4. **Proxy-only network egress:** Direct network access is blocked inside the box. Allowed traffic routes through a per-session authenticated egress proxy that resolves DNS outside the box and rejects private, loopback, and link-local destinations unless explicitly marked `private: true`.
5. **Fresh environment:** Every child process receives an explicitly constructed environment rather than inheriting the caller's or daemon's environment variables.
6. **Hostile-repository trust boundaries:** Repository-level `.yunta/config.yaml` is treated as untrusted input. Project configuration cannot declare `providers.<id>.gateway`, `secrets:` bindings (`env`, `file`, or `exec`), `forge.token`, `network.upstream_proxy`, `network.ca_bundle`, or `sandbox: external`; secret sources, provider gateways, and host-level settings are permitted strictly in machine, organization, or personal configuration layers. `network.ca_bundle` is the one trust store: every process Yunta launches and every HTTP client the daemon builds trust the system's roots plus its roots, while client-side processes add roots through `YUNTA_CA_CERT`. Four-tier gateway precedence (`machine > organization > person > project`) prevents lower layers from overwriting upper-tier gateway-bound providers, secrets named in their `secrets`, or built-in CLI gateway bindings via aliases or unknown provider ids (organizations requiring zero arbitrary custom `acp:` executables pair provider gateways with `OrgPolicy.providers_allow`). Lower configuration layers can only narrow (never widen) upper-layer `env.pass` allowlists (project `env.pass` cannot establish a fresh allowlist when no upper trusted layer sets one), cannot override an upper-layer `network.upstream_proxy` or `network.ca_bundle`, cannot loosen `permissions.read.mode`, `permissions.scope_requests.mode`, `defaults.loads`, or upper-layer and built-in resource ceilings (including passing `0` on unbounded-zero limits), and cannot add non-repository `skills.paths` or arbitrary `permissions.read.allow` paths (without a trusted upper `read.allow` ceiling, project `read.allow` admits only the closed toolchain allowlist in `KNOWN_PROJECT_TOOLCHAIN_READ_DIRS`). Built-in credential directories (`KNOWN_CREDENTIAL_DIRS`, including `~/.yunta` and `~/Library/Keychains`) and credential files (`KNOWN_CREDENTIAL_FILES`) stay unreadable across every read mode, except where a provider declaration explicitly requires a local subscription login path (such as `~/Library/Keychains` for non-gateway macOS Claude, Codex, or Antigravity, stripped in key-through-gateway mode and whenever the provider's secrets carry its credential, and always overridable via `permissions.read.deny`). Sandbox-owned environment and proxy variables are always written last, `NO_PROXY` is stripped case-insensitively, dynamic-linker injection variables (`LD_*`, `DYLD_*`) and confinement-owned variables (`CODEX_HOME`, `CLAUDE_CODE_TMPDIR`, `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`, and TLS CA trust-store variables) are rejected from `env.pass`, `providers.<id>.env`, `secrets`, and cache bindings, and `/usr/bin/bwrap` runs with a minimal outer environment. Project `.yunta/` configuration, workflow, and pack operations reject symlinks and escaping paths before reading or mutating files, and project prompt, `context:` file, skill, schedule, pack-manifest, corporate CA bundle, and maintenance diagnose reads enforce `O_NOFOLLOW | O_NONBLOCK` on Unix.
7. **Multi-tenant project isolation and worker identity binding:** Project-scoped bearer tokens are confined strictly to their bound project across RPCs, short run-ID suffix resolution, worker claims, blob transfers, metrics (`GET /metrics` and `metrics.*`), learning signals, outbox cursors, knowledge sources, and live subscriptions; organization-wide control-plane RPCs (the closed set defined by `Method::requires_unscoped_operator`) require an unscoped operator token in both ready and maintenance modes. Standalone `worker` tokens can operate only on the exact `worker_id` bound to their token identity and on blobs scoped to their actively leased run. Local Unix sockets are created atomically with `0600` permissions inside a private `0700` directory before being moved into place.

## Confinement backends

### macOS (`sandbox-exec`)

Yunta compiles a per-session Seatbelt profile denying network and writes by default, allowing only the session's proxy loopback port (`localhost:<port>`), declared Unix sockets, declared writable paths, and declared readable paths inside the denied home directory. Read and metadata access (`file-read-data` and `file-read-metadata`) are ordered by canonical path depth so deeper allowed worktrees and session directories remain reachable while deeper credential denies override enclosing paths and metadata probing under unreadable `$HOME` stays denied. Providers requiring `loopback_ipc` stay blocked from external destinations, undeclared Unix sockets, well-known host ports, daemon HTTP listeners, and other runs' active Compose forwarders.

Apple marks `sandbox-exec` deprecated in its manual page; it remains functional on current macOS releases and is verified by preflight probes before every run. If a macOS release removes it, preflight refuses runs rather than falling back unconfined.

### Linux (`bwrap`)

Yunta launches one bubblewrap instance per session with `--ro-bind / /`, explicit `--bind` for writable paths, `--ro-bind` overlays (with pinned parent directories) for protected paths, `--tmpfs` covers over `$HOME`, `/run`, `/tmp`, `/var/tmp`, and `/dev/shm` with `--ro-bind` for listed `readable` paths, `--unshare-net` with an authenticated proxy bridge socket, and `--unshare-pid` with `--die-with-parent`.

Documented Linux socket limit: covering `$HOME`, Yunta's data directory, `/run`, and `/tmp` blocks both pre-existing sockets and sockets created after session start in those directories. A host service that creates a new Unix domain socket after session startup in an uncovered system path remains reachable.

## Honest credential reachability

### Provider credentials by driver and login mode

| Driver and login | Provider credential reachable by a session tool | Why | How it is closed |
|---|---|---|---|
| Claude Code, subscription | Yes (measured: 590 bytes from macOS Keychain) | The CLI reads its login from the same path, and one profile covers the CLI and its children. | Key-through-gateway mode. |
| Codex, subscription | Yes (measured: 3,981 bytes from `~/.codex/auth.json` and `~/Library/Keychains` on macOS) | Denying reads of `auth.json` or Keychain prevents the CLI from authenticating. | Key-through-gateway mode (strips `~/Library/Keychains`). |
| Antigravity, Google login | Yes (measured: requires `~/Library/Keychains` readable on macOS) | One profile covers the CLI and its children. | Key-through-gateway mode (`GEMINI_API_KEY` + gateway base URL; zero Keychain access). |
| Any provider, API key in environment | Yes | The API key lives in the CLI process environment. | Key-through-gateway mode. |
| Any provider, key through gateway | No | The CLI receives a short-lived run token; the off-machine gateway injects the real upstream key. | Closed by design. |
| All providers | Forge token: No | Only the daemon uses forge tokens, strictly outside the box. | Closed by design. |

### Other user secrets by location

| Secret location | Reachable by a session tool | Why |
|---|---|---|
| File in `$HOME` outside `readable` | No (in `private-home` and `allowlist` modes) | The entire home directory is unreadable by default without relying on a denylist. |
| File inside a `readable` path | Yes | The path was explicitly listed; `yunta init` warns if a proposed path contains credential-shaped files. |
| File anywhere under `mode: open` | Yes (except known credential directories) | `mode: open` relaxes home isolation and is recorded in the run receipt. |
| Ambient environment of daemon caller | No | Session environments are built from scratch. |
| macOS Keychain when the provider stores login there | Open items (`-A`): Yes (measured); ACL-restricted items (`-T`): Blocked (measured, interactive prompt required) | The CLI must read `~/Library/Keychains` to sign in. |
| macOS Keychain with another provider or key through gateway | No (measured: exit 44, item not found, for both open and ACL items) | `~/Library/Keychains` is unconditionally listed in `KNOWN_CREDENTIAL_DIRS` across every read mode and stripped from provider declarations in key-through-gateway mode. |

The full guarantee that a session cannot read any user secret holds under `private-home` or `allowlist` combined with key-through-gateway mode.

### External provider gateways

- **Precedence:** When `yunta-server`'s built-in key-through-gateway is enabled and serves a provider kind, it takes full precedence over external `providers.<id>.gateway` settings.
- **Vendor host suppression:** A gateway-bound provider's built-in vendor hostnames are added to the egress proxy's deny list even under `network: open`, unless the provider's trusted `hosts:` lists them. Organizations that also prohibit raw IP-literal egress under `network: open` pair this with `OrgPolicy.network_ceiling: allowlist` or `none`.
- **Gateways without a credential secret:** When no declared secret lands in one of the CLI's credential variables, the agent authenticates with its existing login and sends that credential to the configured gateway (Codex sends its ChatGPT access token; Claude sends its stored `~/.claude.json`, Keychain, or `apiKeyHelper` credential). Use this only with trusted enterprise gateways, or put the gateway token in the provider's `secrets` under a credential variable (for example `ANTHROPIC_AUTH_TOKEN: CORP_TOKEN`) to withhold the login. With a gateway, Codex cannot refresh a ChatGPT login against `auth.openai.com` unless the trusted `providers.<id>.hosts` lists that host; a provider whose secrets carry its credential needs no refresh.

### Codex `CODEX_HOME` isolation and rotating OAuth credentials

- Under default `loads: run`, Codex runs inside an isolated per-bucket `CODEX_HOME` with 11 pre-created read-only sentinels while keeping host `~/.codex` (`history.jsonl`, `sessions/`, `config.toml`, `.env`, SQLite state) and `~/.agents/skills` unreadable and unwritable under OS confinement (only `~/.codex/packages` stays readable when present).
- For host ChatGPT OAuth logins (`~/.codex/auth.json` with a rotating refresh token), live sessions share a daemon-owned OAuth pool (`<data_dir>/codex-auth/<hash>`) coordinated via non-following file locks and bidirectional host reconciliation. Host `auth.json` content can still be updated via validated write-back whose anti-swap check compares JSON `account_id` or JWT `sub` equality without cryptographic signature verification; an unsandboxed host Codex process refreshing mid-turn can still race a single-use refresh token, and a `0400` read-only fallback copy (used on lock timeout or missing account identity) cannot persist rotated refresh tokens back to the host. Environments requiring zero host credential modification or unattended parallel isolation should use API keys or Yunta gateways whose provider `secrets` carry the credential.
