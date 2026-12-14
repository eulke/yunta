# Guide: Recovery, Crash Replay, and Workspace Cleanup

Every run state in Yunta is derived strictly from the append-only SQLite event log (`events` table) and content-addressed blob store. Neither process crashes nor daemon restarts lose run history or committed work.

## Restarting or recovering the local daemon

The local daemon listens on a `0600` Unix domain socket (`~/.yunta/daemon.sock` by default), acquires an exclusive `<socket>.lock` kernel lock before touching the socket or SQLite store, and starts on demand (coordinated through `<socket>.spawn.lock`) with an idle-exit window (`15m` by default) when a CLI or MCP client connects.

Inspect or manage the daemon:

```sh
yunta daemon status
yunta daemon restart
yunta daemon stop
yunta daemon install
yunta daemon install --apply
yunta daemon install --uninstall
```

`yunta daemon restart` parks active running runs cleanly, stops the previous daemon, waits for `<socket>.lock` to clear, starts the current binary, and resumes those runs. `yunta daemon install` prints an XML-escaped launchd plist on macOS or a systemd-escaped user unit on Linux (with idle-exit disabled); pass `--apply` to register it with the native user service manager or `--uninstall` to remove it.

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
yunta prune --finished
```

On remote servers, `yunta delete` and `yunta prune` require the `admin` role, record a durable audit entry, and are refused when organization policy sets `immutable_run_retention: true`.

## Garbage-collecting finished worktrees and unreferenced blobs

Inspect or prune stale worktree directories left by finished or closed runs along with unreferenced blobs not rooted in `object_refs` (serialized safely with `yunta backup`):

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

`yunta restore` extracts archives into a private same-filesystem staging directory (rejecting path traversal, symlinks, non-regular entries, and unlisted files), verifies every SHA-256 checksum in `manifest.json` along with `PRAGMA integrity_check` and required schema tables before modifying live files, removes any stale `yunta.db-wal` and `yunta.db-shm` sidecars, atomically renames `yunta.db` and `signing.key` (`0600`) into place (alternatively supply `YUNTA_SIGNING_KEY` or `YUNTA_SIGNING_KEY_FILE` when migrating hosts), and atomically swaps `objects/` so stale blobs are purged cleanly.

To export a redacted, checksummed diagnostic archive for bug reports or incident triage:

```sh
yunta diagnose --output /path/to/diagnose.tar.gz
```

## Probing the session sandbox directly

Run an arbitrary command inside the exact confinement profile a project session receives:

```sh
yunta doctor --box -- env
```
