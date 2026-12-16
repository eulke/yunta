# Operating-System Confinement and Provider Sessions

Yunta runs every coding agent CLI inside a real operating-system sandbox (`sandbox-exec` on macOS and `bubblewrap` on Linux) unless the machine administrator explicitly declares `sandbox: external` inside an outer VM or container. There is no silent fallback to unconfined execution.

## Trace a write

In the [shipping workflow](../guides/writing-workflows.md), an agent can change the implementation under `src/`. The test stays under `tests/`. The engine runs that test as a separate command. When designing your own workflow, keep the proof outside the writer's scope and check which credentials and network hosts the provider needs.

## Private tool caches

The daemon operator can provide a directory of cache templates at `<data_dir>/cache-templates`. Each child directory names one environment variable. For example, empty `PIP_CACHE_DIR` and `XDG_CACHE_HOME` directories give both tools fresh writable caches. A tool that uses `CARGO_HOME` can start with a seed of its dependency databases and a link to an immutable package registry. No project markers or language detection are involved.

Each agent gets a fresh copy in its scratch directory. Each command also gets a fresh copy. Consecutive commands in the same checkout reuse the directory name and the original file timestamps so tools that track dependency paths can recognize unchanged inputs. Concurrent commands and commands that encounter an occupied path get separate directories. The child can update locks, indexes and files there. The daemon removes the copy when it releases the child process.

Proof and delivery checks use independent checkouts. Yunta never seeds them with files from an agent's working directory. Absolute symbolic links stay links, so the sandbox still controls access to their targets. A template never grants access to the host cache. An existing environment binding takes precedence.

Only the daemon operator should write templates. **Every project served by this daemon can read the seed files.** Use public dependency data only. Keep credentials, personal settings, executable hooks and private source code out of templates. Yunta rejects linked template roots, hard-linked files and special files.

## Confinement model

Every session receives a declarative `Confinement` specification enforced by `yunta-sandbox`:

- **Filesystem writes:** All writes are denied by default except explicitly declared writable roots (the session worktree, the session scratch directory, and the provider's state paths, which are pre-created before Linux `bwrap` launch). Protected paths (`.git`, `.yunta/`, judge definitions, specs, and provider config/skill directories) are carved back out read-only. Intermediate ancestor directories are pinned against `rename` bypasses, absent protected files and directories inside writable roots are blocked via ephemeral read-only file or empty-directory placeholders stored in daemon-private `<data_dir>/bwrap-markers` without creating `000` host files (with stale crash markers swept at Linux daemon start), and pre-session hardlink and symlink checks reject any protected file with `nlink > 1` (excluding `.git/objects`), any symlink escaping its writable root, and any protected leaf symlink inside a writable root on Linux `bwrap`.
- **Private home:** The user's home directory is unreadable by default, including `file-read-metadata` on macOS Seatbelt so sibling files under `$HOME` cannot be probed. Only minimal declared `readable` paths (such as provider binaries, auto-detected user language toolchains like `~/.cargo`, `~/go`, `~/.npm`, `~/.pnpm-store`, `~/.cache/uv`, `~/.cache/pip`, `~/.local/bin`, `~/.m2`, `~/.gradle`, `~/.rbenv`, and macOS Keychain for subscription auth, stripped in gateway mode) are mounted or allowed back in, ordered by canonical path depth so deeper denies (including credential files such as `~/.m2/settings.xml`, `~/.gradle/gradle.properties`, `~/.gradle/init.gradle`, `~/.gradle/init.gradle.kts`, and `~/.gradle/init.d`) always override enclosing allows.
- **Per-session egress proxy:** Direct outbound network connections are blocked. Every HTTP/HTTPS request flows through an in-process authenticated proxy requiring a per-session `Proxy-Authorization` token, bounded by a concurrency semaphore, upstream connect and idle timeouts, multi-address IPv6-to-IPv4 fallback, incremental `CONNECT` byte accounting, and capped host-map cardinality. Requests to unlisted hosts return `403 Forbidden`, unauthenticated requests return `407 Proxy Authentication Required`, public destinations are restricted to `CONNECT :443` and plain HTTP `:80` (non-standard ports require `private_hosts`), and destinations resolving to loopback, RFC1918, link-local, or CGNAT IP ranges are rejected unless explicitly marked private. On Linux `--unshare-net`, `yunta sandbox-helper` bridges a namespace-local loopback port to a host Unix domain socket before launching the provider CLI and forwards `SIGTERM` and `SIGINT` to the confined child.
- **Socket isolation:** Only explicitly allowlisted Unix domain sockets (such as the per-session MCP bridge socket and Linux Compose service sockets) are reachable from inside the sandbox. Shared socket directories (`/run`, `/tmp`, `/var/tmp`, `/dev/shm`) are covered on Linux so late-born host sockets stay unreachable.
- **Fresh environment and redaction:** Child processes start with a cleared environment built strictly from safe base keys, hermetic `GIT_CONFIG_NOSYSTEM=1` + session `GIT_CONFIG_GLOBAL` (with `commit.gpgsign=false` and `tag.gpgsign=false` enforced via `GIT_CONFIG_COUNT` so repository-local GPG signing configs never block confined commits), non-secret `env.pass` variables (blocking credential-shaped names), proxy URLs (never setting `NO_PROXY`), `YUNTA_SESSION` marks, and declared secrets. `SecretRedactor` incorporates configured secrets, `forge.token`, gateway keys, worker tokens, and organization policy regexes, using a sliding-window overlap redactor for streaming voice chunks and scrubbing stderr tails, permission targets, tool activity, and bounded JUnit `$YUNTA_REPORT` XML reports. Each proxy uses a random password. Command logs mask that password and its Basic authorization value. Yunta rejects structured command outputs containing either value before publishing documents or events.
- **Process watchdogs and cleanup:** Each confined child runs in its own process group under a lock-free process-group killer and background watchdog enforcing configured idle timeout, wall-clock timeout, RSS memory ceiling, and process-count limit. On violation, close, or drop, Yunta signals `SIGTERM`, waits briefly, escalates to `SIGKILL`, sweeps any surviving processes carrying `YUNTA_SESSION=<id>` before draining stderr with a bounded timeout, and closes the egress proxy.

## Persistent provider drivers

`yunta-providers` speaks three persistent bidirectional stdio protocols through a unified `ProviderRuntime` / `Session` port:

| Provider | Wire protocol | Minimal API host | Native skill delivery | Loopback IPC |
|---|---|---|---|---|
| Claude Code (`claude`) | `stream-json` control protocol (`--permission-prompt-tool stdio`) | `api.anthropic.com`, `console.anthropic.com`, `platform.claude.com` | `--plugin-dir` | `false` |
| Codex (`codex`) | JSON-RPC 2.0 `app-server --stdio` | `chatgpt.com`, `api.openai.com`, `auth.openai.com` | `skills/extraRoots/set` | `false` |
| Antigravity (`agy`) | ACP JSON-RPC 2.0 (`agy acp --include-default-customizations=false`) | `daily-cloudcode-pa.googleapis.com`, `oauth2.googleapis.com`, `cloudcode-pa.googleapis.com` | `--add-dir` (`.agents/skills/`) | `true` |

Key driver invariants enforced across all three protocols:

- **Closed-on-doubt permission gating:** Write and command requests pass through `PolicyBroker`, which canonicalizes targets against the session tree, blocks symlink escapes, enforces `literal_separator(true)` writable globs, blocks protected paths, refuses `dangerouslyDisableSandbox` or sandbox escalations, and denies unrecognized tools or approval methods. For shell commands, `permissions.commands.allow` is the strict allowlist boundary (rejecting chaining, pipes, redirections, substitutions, ANSI-C `$'...'` and locale `$"..."` quoting, prefix env overrides, mutating `env` wrappers, and untrusted local wrapper paths such as `./sh` or `./env`), while `permissions.commands.deny` acts as a best-effort defense-in-depth guardrail alongside OS confinement (failing closed on cross-shell dialect-ambiguous ANSI-C escapes, `$'...'` in POSIX shell `-c` or `eval` wrappers, and unparseable `eval` or `-c` scripts when command policies are active).
- **Confirmed write evidence:** `PolicyBroker::on_file_written` is recorded only after the provider reports a clean, non-error tool completion.
- **Zero ACP client escape surface:** The ACP driver advertises empty `clientCapabilities` (zero `fs` and zero `terminal` methods) and refuses any server-initiated `fs/*` or `terminal/*` call.
- **Session MCP bridge:** `yunta session-bridge --socket <path>` bridges provider stdio MCP JSON-RPC frames over the single allowlisted Unix domain socket to the daemon or test tool server.
- **Quota vs. transient rate-limit classification:** `SessionFailureCause` separates account quota exhaustion (`QuotaExhausted`) from transient rate limits (`Limit`) and authentication failures (`RefusedAuthentication`), enabling immediate fallback without masking billing exhaustion as a brief retry.
- **Advisory notices and interruption:** Non-fatal provider notices stream as `SessionEvent::Notice` without terminating the session. Interrupting an in-flight turn cancels only that turn and leaves the session usable for subsequent turns.

## Verification

- `SandboxContract` (`crates/sandbox/tests/sandbox_contract.rs`) verifies every filesystem, private-home, hardlink, egress-proxy, socket-isolation, process-cleanup, and environment guarantee with negative controls on macOS Seatbelt, Linux `bubblewrap`, and inside unprivileged Linux containers.
- `DriverContract` (`crates/testkit/tests/driver_contract.rs`) runs all three drivers inside the real OS sandbox against compiled Rust doubles (`fake-claude`, `fake-codex`, `fake-acp`) and a Unix-socket MCP `TestToolServer`.
- `cargo xtask canary --provider <claude|codex|antigravity>` opens a real confined session against the installed CLI, verifies multi-turn exchange and bridge tool calls, reports allowed and denied proxy traffic, and measures startup latency (`--bench <N>`).

[Read the threat model](../../SECURITY.md) · [Troubleshoot a blocked session](../guides/recovery.md)
