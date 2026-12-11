# Desktop application

The native desktop application (`yunta-desktop`) mounts the same `yunta-ui` application used by the TUI and Web hosts over `surco-desktop` (`Posture::Desktop`), presenting a single foreground session at a time with keyboard-first focus and non-destructive notifications.

## Launching

```bash
# Default on macOS / Linux: connects to the local Unix daemon (auto-starting it with --idle-exit 15m)
yunta-desktop

# Custom local daemon socket or explicit binary without auto-start
yunta-desktop --socket /path/to/daemon.sock --no-autostart
yunta-desktop --yunta-bin /path/to/yunta

# Connect to a remote team server and register additional daemon targets for switching
yunta-desktop --server https://team.example:8443 --token "$YUNTA_TOKEN" \
  --remote https://staging.example:8443

# Offline seeded preview (no daemon required)
yunta-desktop --preview

# Custom window geometry persistence file (defaults to $YUNTA_DATA_DIR/desktop-geometry.json or ~/.yunta/desktop-geometry.json)
yunta-desktop --geometry /path/to/desktop-geometry.json
```

On Windows, where there is no local Unix domain socket daemon, `yunta-desktop` connects to `--server` / `$YUNTA_SERVER` when configured and opens in offline preview otherwise.

### Environment variables

- `YUNTA_SOCKET`: overrides the default local daemon Unix socket path (`~/.yunta/daemon.sock`). Explicit `--socket` always takes precedence over `YUNTA_SERVER`.
- `YUNTA_SERVER`: default remote team server URL when neither `--socket`, `--server`, nor `--preview` is passed.
- `YUNTA_TOKEN`: bearer token used when authenticating to remote servers.
- `YUNTA_BIN`: path to the `yunta` binary used when auto-starting a local daemon.
- `YUNTA_DATA_DIR`: base directory storing `desktop-geometry.json`.
- `YUNTA_DAEMON_IDLE_EXIT`: `--idle-exit` timeout passed when auto-starting a local daemon (defaults to `15m`).

## Focus-first workflow

- **Session switcher (`Cmd+K` on macOS, `Ctrl+K` on Linux and Windows):** switch between open worktrees, runs, and workspace destinations (`Today`, `Work`, `Health`, `Knowledge`, `Editor`, `Settings`). Switching preserves each session's open file, scroll offset, focused part, `PlanReview` draft, and unsent live-session draft even while background daemon updates arrive.
- **Command-chord navigation:** `Cmd`/`Ctrl` + `1` (`Today`), `2` (`Work`), `3` (`Health`), `4` (`Knowledge`), `,` (`Settings`), `E` (`Workflow Editor`), and `R` (`Refresh`) work across every screen without colliding with `PlanReview` option digits (`1`–`9`) or active drafts.
- **Non-destructive notifications & tray:** pending decisions show an unobtrusive pending count in the title bar and emit notifications (`Ask::Notify`) that open the evidence view for confirmation rather than approving directly. Native OS menu bar, tray widget, and window geometry hooks are configured on `surco-desktop::Window` and activate as the underlying `surco-desktop` runtime exposes them.
- **Multi-daemon switching:** click `Daemon: <label>` in the title bar to open the daemon selector popover and switch cleanly between the local daemon and configured remote servers at runtime.
- **File handoff:** clicking a file link on a local daemon opens the canonicalized path in `$VISUAL` / `$EDITOR` (or the OS opener); on a remote server, it opens a read-only file drawer inside the window and restores focus to the triggering control on close (`Esc`).
