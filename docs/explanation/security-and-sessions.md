# Sandbox and provider sessions

Yunta runs every coding agent CLI inside an operating-system sandbox (`sandbox-exec` on macOS and `bubblewrap` on Linux) unless a machine administrator explicitly configures `sandbox: external` inside an outer VM or container. There is no silent fallback to unconfined execution.

## How write confinement protects tests

In the [backoff workflow](../guides/writing-workflows.md), the `fix` agent can edit only `src/**`. Protected files—including `tests/retry.sh`, `.git`, and `.yunta/`—remain read-only at the OS layer, and Yunta evaluates `retry-tests` in a separate confined command process.

## Confinement model

Every confined session receives a declarative confinement specification enforced across six layers:

| Layer | Guarantee |
| --- | --- |
| **Filesystem writes** | Deny-by-default outside the session worktree, scratch directory, and pre-created provider state paths. Protected paths (`.git`, `.yunta/`, judges, specs, provider configs/skills) are carved back out read-only, ancestor directories resist `rename` bypasses, absent protected paths use ephemeral read-only placeholders (`<data_dir>/bwrap-markers`), and pre-session audits reject protected hardlinks (`nlink > 1`) and escaping symlinks. |
| **Private home** | `$HOME` is unreadable by default (including `file-read-metadata` on macOS Seatbelt). Only minimal declared `readable` paths (provider binaries, detected toolchains like `~/.cargo`, `~/go`, `~/.npm`, `~/.cache/uv`, `~/.local/bin`, and macOS Keychain when not in gateway mode) are allowed back in, ordered by path depth so deeper credential denies (`~/.m2/settings.xml`, `~/.gradle/gradle.properties`) always win. |
| **Egress proxy & loopback gateways** | Direct outbound network access is blocked. HTTP/HTTPS traffic flows through an authenticated per-session proxy (`403` unlisted hosts, `407` unauthenticated, `:443`/`:80` for public destinations unless explicitly allowed, and cloud metadata/unspecified IP ranges unconditionally denied even on private endpoints). Local loopback provider gateways (`localhost`, `127.0.0.1`, `[::1]`) pin to their exact port on macOS Seatbelt and bridge into Linux `--unshare-net` via a `0600` Unix socket (`yunta sandbox-helper --loopback-forward <PORT>=<SOCK>`), while external private gateways cannot DNS-rebind to host loopback. |
| **Socket isolation** | Only explicitly allowlisted Unix sockets (such as the per-session MCP bridge socket and Compose service forwarders) are reachable; shared socket directories (`/run`, `/tmp`, `/var/tmp`, `/dev/shm`) are covered on Linux. |
| **Fresh environment & redaction** | Child processes start with a minimal environment, hermetic Git config (`commit.gpgsign=false`), non-secret `env.pass`, and proxy credentials. Streaming redaction scrubs configured secrets, `forge.token`, gateway keys, worker tokens, proxy passwords, and policy regexes across voice output, stderr tails, tool activity, and JUnit XML reports. |
| **Watchdogs & cleanup** | Each child runs in its own process group under idle timeout, wall-clock timeout, RSS ceiling, and process-count limits. On timeout or drop, Yunta sends `SIGTERM`, escalates to `SIGKILL`, sweeps surviving `YUNTA_SESSION=<id>` processes, and closes the egress proxy. |

## Private tool caches

Operators can seed dependency caches under `<data_dir>/cache-templates`, where each child directory names an environment variable (for example `PIP_CACHE_DIR`, `XDG_CACHE_HOME`, or `CARGO_HOME`):

- Each agent and command gets a fresh writable copy in its scratch directory (consecutive commands on the same checkout preserve path and timestamps for incremental builds; concurrent commands get isolated copies) and cleans up on release.
- Delivery and proof checks run on clean checkouts and never inherit files from an agent's working directory.

> [!WARNING]
> Every project served by a daemon can read `<data_dir>/cache-templates`. Store only public dependency data there—never credentials, private source code, or executable hooks. Yunta rejects symlinked template roots, hardlinks, and special files.

## Persistent provider drivers

Yunta communicates with three persistent bidirectional provider CLIs over stdio through a single runtime interface:

| Provider | Wire protocol | Minimal API hosts | Native skill delivery | Loopback IPC |
| --- | --- | --- | --- | --- |
| Claude Code (`claude`) | `stream-json` (`--permission-prompt-tool stdio`) | `api.anthropic.com`, `console.anthropic.com`, `platform.claude.com` | `--plugin-dir` | `false` |
| OpenAI Codex (`codex`) | JSON-RPC 2.0 `app-server --stdio` | `chatgpt.com`, `api.openai.com`, `auth.openai.com` | `skills/extraRoots/set` | `false` |
| Antigravity (`agy`) | ACP JSON-RPC 2.0 (`agy acp --include-default-customizations=false`) | `daily-cloudcode-pa.googleapis.com`, `oauth2.googleapis.com`, `cloudcode-pa.googleapis.com` | `--add-dir` (`.agents/skills/`) | `true` |

### Shared driver invariants

- **Closed-on-doubt permission gating:** Write and command tool requests pass through canonical path validation, glob scope checks, protected-path denials, and rejection of sandbox escalations. `permissions.commands.allow` enforces a strict single-command allowlist (rejecting chaining, pipes, redirections, substitutions, and untrusted local wrappers); `permissions.commands.deny` provides fail-closed defense-in-depth alongside OS confinement.
- **Confirmed write evidence:** File write records append only after a clean, non-error tool completion.
- **Zero ACP escape surface:** The ACP driver advertises empty client capabilities (`fs` and `terminal` disabled) and refuses server-initiated filesystem or terminal calls.
- **Session MCP bridge:** `yunta session-bridge --socket <path>` bridges confined stdio MCP calls over one allowlisted Unix socket.
- **Failure classification & interruption:** Account quota exhaustion, transient rate limits, and auth refusals are classified separately so fallback chains act accurately; interrupting a turn cancels only that turn and leaves the session usable.
- **Provider gateway isolation:** Gateway-bound Claude sessions strip `CLAUDE_CODE_USE_*` cloud switches, pin `--setting-sources` (`""` under `loads: run`, `"user"` under `loads: person` to exclude repository `.claude/` overrides), isolate `.claude.json`/`.claude/backups` when gateway auth is active, and remove ephemeral `0600` `--settings` files on exit. Gateway-bound Codex sessions pin TOML-escaped `-c model_provider` overrides after `extra_args`, verify `modelProvider` on `thread/resume`, and isolate `~/.codex` during confined model discovery.

## Automated contract suites

- `SandboxContract` ([sandbox_contract.rs](../../crates/sandbox/tests/sandbox_contract.rs)) tests filesystem, private-home, hardlink, egress-proxy, socket, and cleanup guarantees with negative controls on macOS Seatbelt, Linux `bubblewrap`, and unprivileged containers.
- `DriverContract` ([driver_contract.rs](../../crates/testkit/tests/driver_contract.rs)) exercises all three drivers inside the real OS sandbox against compiled doubles (`fake-claude`, `fake-codex`, `fake-acp`).
- `cargo xtask canary --provider <claude|codex|antigravity>` verifies live multi-turn sessions, bridge tools, and proxy traffic against installed CLIs.

[Read the threat model](../../SECURITY.md) · [Troubleshoot a blocked session](../guides/recovery.md)
