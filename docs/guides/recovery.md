# Recover a run or workspace

Check `yunta status <run-id> --json` before taking recovery actions. A **waiting** run needs a decision, a **stopped** run can usually resume over its intact worktree, and a **closed** run retains its audit history while releasing its worktree.

## Quick symptom table

| Symptom | First step |
| --- | --- |
| Cannot connect locally | Run `yunta daemon status` and inspect `<data_dir>/logs/daemon.log*`. |
| Schema or projection blocks startup | Run `yunta migrate --check`, back up the store, then `yunta migrate --apply`. |
| Session fails on a symlinked protected path | Replace symlinked protected files or provider dotfiles (`~/.codex/config.toml`, `CLAUDE.md`) with regular copies or move them outside the writable root. |
| Provider quota or auth failure | Restore access or resume on an alternate runner with `yunta resume <run-id> --runner <name>`. |
| Gate waits on review | Run `yunta decide <run-id>` (resuming does not answer an open gate). |
| Old runs consume disk space | Preview cleanup with `yunta prune --dry-run` and `yunta gc --dry-run`. |

## Restart or install the local daemon

The local daemon listens on a `0600` Unix socket (`~/.yunta/daemon.sock` by default), coordinates exclusive kernel locks (`<socket>.lock`, `<data_dir>/yunta.db.lock`), and auto-starts on demand with a `15m` idle-exit window when a client connects.

```sh
yunta daemon status
yunta daemon restart
yunta daemon stop
yunta daemon install
yunta daemon install --apply
yunta daemon install --uninstall
```

- **`yunta daemon restart`** stops live sessions gracefully, releases active Compose/Kubernetes stacks, checkpoints SQLite WAL without emitting `run_stopped`, sweeps orphaned Compose resources, and resumes interrupted runs on their owning projects.
- **`yunta daemon install`** generates a `launchd` plist (macOS) or `systemd` user unit (Linux) setting `YUNTA_SUPERVISED=1` and logging to `<data_dir>/logs/service.log`. Use `--apply` to install and start immediately, or `--uninstall` to remove it.
- Supervised, remote (`--listen`), or shared-storage starts exit non-zero (`1`) if another daemon holds `<socket>.lock`; plain local `yunta daemon start` stays idempotent.

## Storage migrations and Maintenance Mode

Both SQLite and PostgreSQL run checksummed forward-only migrations and fail closed on tampered checksums or newer schema versions:

```sh
yunta migrate --check
yunta migrate --apply
yunta migrate --offline --check
yunta migrate --offline --apply
yunta migrate --postgres-url "$YUNTA_POSTGRES_URL" --check
yunta migrate --postgres-url "$YUNTA_POSTGRES_URL" --apply
```

- **Local Maintenance Mode:** If a local SQLite daemon detects repairable schema drift, a large pending projection rebuild, or an orphaned `policy_state` row after key rotation, it enters Maintenance Mode with zero open SQLite handles. Diagnostic and migration commands (`yunta doctor`, `yunta diagnose`, `yunta open`, `yunta migrate`) stay available while new runs return `unavailable` (`migration_required`).
- **Safe apply:** `yunta migrate --apply` creates a `0600` `VACUUM INTO` backup, verifies `PRAGMA integrity_check` (rolling back on error), and transitions back to normal operation without dropping active browser sessions.
- **Offline & PostgreSQL:** `--offline --check` reads strictly read-only without starting a daemon; PostgreSQL migrations serialize under `pg_advisory_lock`.

## Rebuild projections from the event log

If a crash interrupts writes, rebuild derived tables (`runs`, `run_snapshots`, `decisions`, and run `object_refs`) deterministically from the immutable event log:

```sh
yunta doctor --rebuild
```

## Resume, close, delete, and prune runs

Every run command accepts either a full 26-character ULID or any unique trailing suffix of 4–26 characters (ambiguous suffixes fail closed listing all matches).

```sh
yunta stop <run-id>
yunta grant <run-id> 500000
yunta resume <run-id>
```

Pass `--runner <alternate-runner>` to `yunta resume` after `quota_exhausted` or `authentication` failures to continue over the intact worktree with a deterministic Handover Digest.

### Multiple open decisions and binary Git conflicts

- **Multiple open decisions:** Each reply resolves one decision; follow the next decision link in Decision Desk or inspect remaining open decisions with `yunta decide <run-id> --json`. Parallel tasks keep isolated worktrees while waiting.
- **Unresolved Git index conflicts:** When Git cannot write inline conflict markers (such as binary additions or edit/delete conflicts), inspect `git status` inside the task worktree under `<data_dir>/worktrees`, resolve and stage with `git add` or `git rm`, leave the commit to Yunta, and run `yunta resume <run-id>`.

### Native session resume vs. Handover Digest

When a parked agent session resumes after a decision, Yunta resumes the provider natively through its `resume_handle` and delivers a concise turn with the resolved answer. If native resume is unavailable or fails on the first turn (or when switching runners via `--runner`), Yunta records `capability_degraded` (`capability: "resume"`), opens a fresh confined session over the intact worktree, and injects a deterministic Handover Digest containing all resolved answers and accepted outputs.

### Ending and reclaiming runs

```sh
yunta close <run-id>
yunta delete <run-id>
yunta delete <run-id> --force
yunta prune --dry-run
yunta prune --finished --apply
yunta gc --dry-run
yunta gc
```

- `close` stops active sessions and drops the worktree while keeping the audit record (`yunta list --runs --all`).
- `delete` and `prune` remove finalized/closed runs (or stopped runs with `--force`); on remote servers they require `admin`, write a protocol audit entry, and are refused if `immutable_run_retention: true` is active.
- `gc` sweeps unreferenced worktrees and blobs while protecting leased worktrees, active `judge-*` trees, and any worktree where `git status` fails.

## Live backups, restore, and diagnostics

Take a live backup (`VACUUM INTO` on SQLite or `pg_dump --format=custom` on PostgreSQL, plus `objects/`, optional `signing.key`, and SHA-256 `manifest.json`) while runs continue, then restore offline once the daemon stops:

```sh
yunta backup /path/to/backup.tar.gz
yunta daemon stop
yunta restore /path/to/backup.tar.gz
```

> [!WARNING]
> Always stop the daemon before running `yunta restore`. Restore acquires exclusive socket and database locks, validates every SHA-256 checksum and `PRAGMA integrity_check` inside a private staging directory (rejecting path traversal, symlinks, and unlisted entries), cleans stale `-wal`/`-shm` sidecars, and atomically swaps `yunta.db`, `signing.key`, and `objects/`.

Export a redacted diagnostic bundle for bug reports or incident triage:

```sh
yunta diagnose --output /path/to/diagnose.tar.gz
```

## Probe the OS confinement box directly

Run any command inside the exact sandbox profile a project session receives:

```sh
yunta doctor --box -- env
```

[How replay works](../concepts.md#deterministic-replay-and-receipts) · [Shared storage](metrics-rag-and-learning.md) · [OS confinement details](../explanation/security-and-sessions.md)
