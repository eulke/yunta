# Traps

### macOS Seatbelt loopback syntax requires `localhost`, not `127.0.0.1`
Paths: `xtask/src/deps.rs`, `SECURITY.md`
Wrong: Writing `(allow network-outbound (remote ip "127.0.0.1:<port>"))` in a Seatbelt profile; macOS `sandbox-exec` rejects literal IPv4 loopback addresses with exit code 65 (`host must be * or localhost`).
Right: Write `(allow network-outbound (remote ip "localhost:<port>"))`, which permits only that loopback port and denies other loopback ports and external IPs with `EPERM`.

### `saphyr` marker indices are Unicode character offsets, not UTF-8 byte offsets
Paths: `xtask/src/schema.rs`
Wrong: Slicing a YAML `&str` directly with `Marker::index()` from `saphyr-parser`, which panics or corrupts edits whenever comments or strings contain multi-byte UTF-8 characters such as em-dashes.
Right: Convert `Marker::index()` through a character-to-byte offset table before slicing or patching YAML source text.

### `cargo xtask docs --check` checks tracked git paths
Paths: `xtask/src/docs/checks.rs`
Wrong: Backticking workspace paths under crates or packs inside `AGENTS.md` or `.agents/` before those paths exist in the repository, causing pointer verification to fail.
Right: Only backtick repository paths that currently exist in git, and name planned crates by package identifier without a path prefix until they land.

### The start form drops an `Enter` pressed while its check is in flight
Paths: `crates/tui/src/views/start_form.rs`, `crates/cli/tests/tui_pty_gate.rs`
Wrong: A PTY script presses `Enter` as soon as the start form paints the workflow; on a busy machine the readiness check is still in flight, nothing starts, and the script waits for a run that never comes.
Right: Wait for `Status: ready for inputs` on the screen before pressing `Enter`.
