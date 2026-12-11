# Guide: Recovery, Crash Replay, and Workspace Cleanup

Every run state in Yunta is derived strictly from the append-only SQLite event log (`events` table) and content-addressed blob store. Neither process crashes nor daemon restarts lose run history or committed work.

## Restarting or recovering the local daemon

The local daemon listens on a `0600` Unix domain socket (`~/.yunta/daemon.sock` by default), acquires an exclusive `<socket>.lock` kernel lock before touching the socket or SQLite store, and starts on demand with an idle-exit window (`15m` by default) when a CLI or MCP client connects.

Inspect or manage the daemon:

```sh
yunta daemon status
yunta daemon restart
yunta daemon stop
yunta daemon install
```

`yunta daemon restart` parks active running runs cleanly, stops the previous daemon, waits for `<socket>.lock` to clear, starts the current binary, and resumes those runs. `yunta daemon install` prints a launchd plist on macOS or a systemd user unit on Linux (with idle-exit disabled) ready for service registration.

## Rebuilding projections from the event log

If a crash interrupts the daemon mid-write, all projection tables (`runs`, `run_snapshots`, `decisions`, and run `object_refs`) can be rebuilt deterministically from the immutable event log:

```sh
yunta doctor --rebuild
```

Replaying events produces the exact same `RunView`, open decisions, notes, pull request state, and receipt digest.

## Resuming stopped runs

Runs stopped by a person, cap, provider quota exhaustion, or authentication refusal remain resumable over their existing worktree:

```sh
yunta stop <run-id>
yunta grant <run-id> 500000
yunta resume <run-id>
```

When a provider hits `quota_exhausted` or `authentication`, pass `--runner <alternate-runner>` to `yunta resume` to continue on another configured runner with the Handover Digest while preserving all completed tasks and worktree changes.

## Garbage-collecting finished worktrees and unreferenced blobs

Inspect or prune stale worktree directories left by finished or closed runs along with unreferenced blobs not rooted in `object_refs` (serialized safely with `yunta backup`):

```sh
yunta gc --dry-run
yunta gc
```

## Live backups and integrity-checked restore

Back up the live SQLite database (`VACUUM INTO`, `0600`), content-addressed `objects/` tree, and `<data_dir>/signing.key` (when present for signed organization policies) while runs continue, and restore offline once the daemon is stopped:

```sh
yunta backup /path/to/backup-dir
yunta daemon stop
yunta restore /path/to/backup-dir
```

`yunta restore` checks `PRAGMA integrity_check` and required schema tables on the backup database before modifying live files, stages `yunta.db` into an owner-only (`0600`) temporary file, verifies and syncs the staged copy, removes any stale `yunta.db-wal` and `yunta.db-shm` sidecars, atomically renames the database into place, restores `signing.key` (`0600`) when present in the backup (alternatively supply `YUNTA_SIGNING_KEY` or `YUNTA_SIGNING_KEY_FILE` when migrating hosts), and writes restored object blobs with `0600` permissions.

## Probing the session sandbox directly

Run an arbitrary command inside the exact confinement profile a project session receives:

```sh
yunta doctor --box -- env
```
