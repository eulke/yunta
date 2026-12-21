# Recover a run or clean up a workspace

Keep the run ID. Check `yunta status <run-id> --json` before you change anything. A waiting run needs a decision. A stopped run can usually continue in its existing worktree. A closed run keeps its history and gives up that workspace.

| Symptom | First step |
| --- | --- |
| Cannot connect locally | Check `yunta daemon status` and read the startup error. |
| A schema blocks work | Preview migrations and back up the store before applying changes. |
| The preflight, `yunta provider status`, or a failure decision reports `protected_symlink_escape` | A file the provider must not change (such as `~/.claude/settings.json`) is a symbolic link inside a directory the CLI writes, which the sandbox cannot keep read-only. Replace the link with a regular copy of the file it points to. |
| A session fails on a symlinked protected path in the repository | Replace symlinked protected files (such as `CLAUDE.md`) with a regular copy, or move the link outside the writable root. |
| The preflight, `yunta check --config`, or a failure decision reports `read_deny_hides_provider_path` | Remove or narrow the `permissions.read.deny` entry hiding the provider's binary, toolchain directory, or the login it uses. |
| The preflight, `yunta provider status`, or a failure decision reports `login_file_outside_cli_home`, `login_file_hard_linked`, or `login_file_not_writable` | `~/.codex/auth.json` must be Codex's own writable file with one name, directly in `~/.codex`. Replace a link to a file elsewhere with the file itself (or link `~/.codex` as a whole), remove the file's other hard links, or make it writable by the account Yunta runs as. Or give the provider a secret in `OPENAI_API_KEY`, which links no login. |
| The preflight, `yunta provider status`, or a failure decision reports `login_lock_not_regular` | Remove the lock the issue names (`~/.codex/auth.lock` or `~/.codex/auth.json.lock`); Codex creates it again as a regular file. |
| The preflight, `yunta provider status`, or a failure decision reports `codex_config_unreadable` | Make `~/.codex/config.toml` a readable UTF-8 TOML file within the size Yunta reads, or remove it, which means Codex's default login store. |
| The preflight, a provider probe, or a failure decision reports `machine_base_url_unusable` | This machine's managed settings impose a base URL Yunta cannot open. Ask the administrator to set it to an `http://` or `https://` URL with no user name, password, or query, then declare a gateway that opens it. |
| The provider runs out of quota | Restore access or select an allowed runner, then resume. |
| A gate waits on a reviewer | Open `yunta decide <run-id>`. Resuming does not answer a gate. |
| Old runs occupy disk space | Preview cleanup and check what must remain available for audit. |

## Restarting or recovering the local daemon

The local daemon listens on a `0600` Unix domain socket (`~/.yunta/daemon.sock` by default), acquires exclusive `<socket>.lock` and `<data_dir>/yunta.db.lock` (`0600`) kernel locks before touching the socket or SQLite store, and starts on demand (coordinated through `<socket>.spawn.lock`) with an idle-exit window (`15m` by default) when a CLI or MCP client connects. On shutdown, `yunta.db.lock` releases before `<socket>.lock` so handoff restarts never contend on the database lock.

Inspect or manage the daemon:

```sh
yunta daemon status
yunta daemon restart
yunta daemon stop
yunta daemon install
yunta daemon install --apply
yunta daemon install --uninstall
```

`yunta daemon restart` stops the running daemon gracefully (interrupting live sessions, releasing active Compose and Kubernetes environments, and checkpointing SQLite WAL) without emitting `run_stopped` events, waits for `<socket>.lock` to clear, and starts the current binary, which sweeps orphaned `com.yunta.stack` Compose containers or networks owned by this data directory and automatically resumes each interrupted running run on its owning project engine and forge. `yunta daemon install` prints an XML-escaped launchd plist on macOS or a systemd-escaped user unit on Linux (capturing your `HOME` and `PATH`, exporting `YUNTA_SUPERVISED=1`, setting `WorkingDirectory` to `$HOME`, logging stdout and stderr to `<data_dir>/logs/service.log`, preferring a stable symlinked binary path such as `/opt/homebrew/bin/yunta`, and aligning `KeepAlive` / `Restart=always` with supervisor-aware upgrades). It honors `--json` and refuses `--server`. Pass `--apply` to stop any idle local daemon on the socket, unload any existing user service registration cleanly, register the updated service with the native user service manager, and start the unit immediately; pass `--uninstall` to stop and remove it. Starting a supervised, remote, or shared-storage server (`YUNTA_SUPERVISED=1`, `--listen ...`, `--postgres-url ...`, or `--s3-bucket ...`) while another daemon holds `<socket>.lock` exits non-zero (`1`) instead of silently succeeding, whereas plain local `yunta daemon start` stays idempotent.

## Storage evolution, local Maintenance Mode, and `yunta migrate`

Both `SqliteStore` and `PostgresStore` execute checksummed forward-only migrations and verify physical schema contracts and `meta.projection_version` before sealing checksums or serving runs. Tampered migration checksums and newer database schema or projection versions always fail closed.

Inspect or apply pending migrations with `yunta migrate`:

```sh
yunta migrate --check
yunta migrate --apply
yunta migrate --offline --check
yunta migrate --offline --apply
yunta migrate --postgres-url "$YUNTA_POSTGRES_URL" --check
yunta migrate --postgres-url "$YUNTA_POSTGRES_URL" --apply
```

- When a local-only daemon encounters repairable SQLite schema drift, a large pending projection rebuild, or an orphaned `policy_state` row after local `signing.key` loss or rotation (never on a same-key tampered signature or on remote `--listen`/PostgreSQL servers), it enters local **Maintenance Mode** holding zero open SQLite connections.
- During Maintenance Mode, `yunta doctor`, `yunta diagnose`, `yunta open`, `yunta migrate --check`, and `yunta migrate --apply` stay available while run-starting methods return `unavailable` (`migration_required`). Applying pending migrations writes a `0600` `VACUUM INTO` backup, verifies schema contract and `PRAGMA integrity_check` (rolling back cleanly and removing `-wal`/`-shm`/`-journal` sidecars on error), spawns background workers, and transitions atomically to normal operation without disconnecting active clients or browser sessions.
- Offline `yunta migrate --check` inspects `yunta.db` strictly read-only without starting a daemon or creating files; offline `yunta migrate --apply` acquires `<data_dir>/yunta.db.lock` exclusively before mutating the database.
- On PostgreSQL, `yunta migrate --apply --postgres-url <DSN>` runs forward migrations and derived projection rebuilds under `pg_advisory_lock` during a planned maintenance window so multi-replica rolling deployments never execute destructive projection resets on connect.

## Rebuilding projections from the event log

If a crash interrupts the daemon mid-write, all projection tables (`runs`, `run_snapshots`, `decisions`, and run `object_refs`) can be rebuilt deterministically from the immutable event log:

```sh
yunta doctor --rebuild
```

Replaying events produces the exact same `RunView`, open decisions, notes, pull request state, and receipt digest.

## Resuming, closing, deleting, and pruning runs

Every command that takes a run identifier accepts either a full 26-character ULID or a unique trailing suffix of 4 to 26 characters (such as the 6-character short ID shown in run lists). Ambiguous suffixes fail closed with all matching full ULIDs.

Runs stopped by a person, cap, provider quota exhaustion, or authentication refusal remain resumable over their existing worktree and local branch:

```sh
yunta stop <run-id>
yunta grant <run-id> 500000
yunta resume <run-id>
```

When a provider hits `quota_exhausted` or `authentication`, pass `--runner <alternate-runner>` to `yunta resume` to continue on another configured runner with the Handover Digest while preserving all completed tasks and worktree changes.

### Waiting for more than one decision

One reply resolves one request. If another request stays open, follow the next decision link on the Web decision page. Check the task, affected paths or criterion, and reason before signing. The budget warning uses recorded token usage per started task to estimate the cost of tasks that have yet to start. It excludes further work on active tasks and later review.

A parallel task keeps its isolated worktree while it waits. Other completed tasks can integrate independently. A path grant applies only to the requesting task in the current plan. If the saved tree is missing or its base changes, Yunta records the reply and stops. Restore the original detached worktree at its recorded base, then run `yunta resume <run-id>`. The reply stays signed. Closing or deleting the run also removes its saved task worktrees.

When Git cannot mark a conflict in the file itself, such as two different binary additions or an edit against a deletion, Yunta keeps the unresolved Git index. In the named task worktree under `<data_dir>/worktrees`, inspect `git status`, resolve each path and stage the result with `git add` or `git rm`. Leave the commit to Yunta and run `yunta resume <run-id>`.

### Parked-session native resume and Handover Digest degradation

When an agent session pauses on an open decision (for example an `ask` questions pause or a reopened gate while holding its worktree lease), resolving the decision resumes the same provider and model natively through the recorded `resume_handle`. The engine delivers a concise follow-up turn containing the resolved option, text, and structured answers (including default `assumes` values) without requiring the agent to resubmit already accepted outputs.

If native resume is unavailable or fails before making progress — because the parked session recorded no `resume_handle`, the provider advertises `capabilities.resume: false`, resuming the session returns an error, or the resumed session fails immediately on its first turn — the engine records a `capability_degraded` (`capability: "resume"`) event, starts a fresh session over the intact worktree, and injects a deterministic Handover Digest along with every resolved decision answer and accepted output. Resuming with `--runner <alternate-runner>` on a different provider or model follows the same Handover Digest path directly over the existing worktree.

To end a run without finishing (terminating live sessions and removing its worktree and local branch while keeping the audit record under `yunta list --runs --all`):

```sh
yunta close <run-id>
```

To permanently delete a finalized run (or a stopped run with `--force`) or bulk-prune closed runs (and optionally finished runs) along with orphaned worktrees, local branches, and unreferenced blobs:

```sh
yunta delete <run-id>
yunta delete <run-id> --force
yunta prune --dry-run
yunta prune --finished --apply
```

Project-scoped pruning only reclaims worktrees, branches, and unshared blobs belonging to eligible runs in that project. Only unscoped pruning sweeps unowned worktrees and blobs. If filesystem cleanup fails after deletion, the run stays deleted and subscribers receive the deletion notice. Use `yunta gc` to reclaim leftover worktrees and blobs.

On remote servers, `yunta delete` and `yunta prune` require the `admin` role, record a durable audit entry, and are refused when organization policy sets `immutable_run_retention: true`.

## Garbage-collecting finished worktrees and unreferenced blobs

Inspect or prune stale worktree directories left by finished or closed runs along with unreferenced blobs not rooted in `object_refs` (serialized safely with `yunta backup`). Garbage collection protects worktrees holding an active lease, preserves `judge-*` worktrees belonging to active runs, and skips any worktree whose `git status` check fails instead of assuming it is clean:

```sh
yunta gc --dry-run
yunta gc
```

## Live backups, diagnostics, and integrity-checked restore

Back up the live SQLite database (`VACUUM INTO`, `0600`), content-addressed `objects/` tree, `<data_dir>/signing.key` (when present for signed organization policies), and a SHA-256 `manifest.json` while runs continue, and restore offline once the daemon is stopped. Passing a `.tar.gz` or `.tgz` destination writes an atomic compressed owner-only archive; omitting an archive suffix writes a checksummed directory backup:

```sh
yunta backup /path/to/backup.tar.gz
yunta daemon stop
yunta restore /path/to/backup.tar.gz
```

`yunta restore` acquires both `<socket>.lock` and `<data_dir>/yunta.db.lock`, extracts archives into a private same-filesystem staging directory (rejecting path traversal, symlinks, non-regular entries, and unlisted files), verifies every SHA-256 checksum in `manifest.json` along with `PRAGMA integrity_check`, recorded migration checksums, and the version-aware physical schema contract before modifying live files, removes stale `signing.key` when the backup carries none and removes stale `yunta.db-wal` and `yunta.db-shm` sidecars, atomically renames `yunta.db` and `signing.key` (`0600`) into place (alternatively supply `YUNTA_SIGNING_KEY` or `YUNTA_SIGNING_KEY_FILE` when migrating hosts), and atomically swaps `objects/` so stale blobs are purged cleanly.

To export a redacted, checksummed diagnostic archive for bug reports or incident triage:

```sh
yunta diagnose --output /path/to/diagnose.tar.gz
```

## Probing a provider's launch

See how one provider would launch on this machine and prove each step without spending tokens or changing host state:

```sh
yunta provider probe codex
yunta provider probe claude --loads person
```

The answer names the CLI and its version, what this machine's managed settings impose on it, the plan part by part (home, credential, route, trust), and the proof: the CLI starts inside the sandbox, the login is found or the organization's credential helper works in the box a session gets, with the session's network, the CLI's handshake answers, and each host it reaches answers through the session's exit with a trusted certificate. Each problem and each failed step carries its fix. The command exits 0 when the provider is ready and 1 when it is not. `--turn` also sends one turn, which spends tokens. `yunta doctor` gives one line per provider and points here.

Run an arbitrary command inside the exact confinement profile a project session receives:

```sh
yunta doctor --box -- env
```

[Understand replay](../concepts.md) · [Check server storage](metrics-rag-and-learning.md) · [Inspect a session boundary](../explanation/security-and-sessions.md)
