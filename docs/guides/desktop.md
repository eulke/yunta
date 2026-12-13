# Desktop application

The native desktop application (`yunta-desktop`) is a GPUI workstation built directly on `gpui`, `surco-tokens`, and `yunta-client` across macOS, Linux, and Windows. It connects to local Unix daemons and remote HTTPS/WSS team servers through `yunta-protocol`.

## Launching

```bash
# Default on macOS and Linux: connects to the local Unix daemon (auto-starting it with --idle-exit 15m)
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
- `YUNTA_DESKTOP_QUIT_AFTER_MS`: optional millisecond timer that exits cleanly after printing frame timing percentiles.

## Workstation layout and continuity

- **Five-dock hairline layout:** custom transparent titlebar holding session tabs, quiet pending-decision pill, multi-daemon switcher, and tear-off trigger; left dock (`Cmd+B` / `Ctrl+B`) with Sessions and Files trees plus local folder drag-and-drop; center pane group with tabs, right split (`Cmd+\` / `Ctrl+\`), and breadcrumb; right Agent dock (`Alt+Cmd+B` / `Alt+Ctrl+B`) with virtualized voice stream and Steer Composer (`Cmd+L` / `Ctrl+L`); bottom embedded worktree terminal (`Ctrl+\``); and bottom status bar.
- **Continuity switcher (`Cmd+K` / `Ctrl+K`):** fuzzy-matches sessions, pending decisions, worktree files, workflows, and commands with a live right-hand preview pane and nested Action Panel. Switching sessions preserves open tabs, open file, scroll offset, cursor position, steer drafts, and passage-keyed note drafts across live daemon pushes.
- **Multi-window tear-off (`Cmd+Shift+O` / `Ctrl+Shift+O`):** tears the active tab into its own native OS window subscribed to the shared daemon connection and store. Closing the torn-off window returns the tab and immediately disarms any pending confirmation opened inside it.
- **Embedded worktree terminal (`Ctrl+\``):** spawns the user's shell inside the active run's local git worktree on macOS and Linux. On remote server connections or Windows, it displays a read-only worktree notice with a one-click jump to the in-window file inspector.
- **Two-step decision confirmation:** pending decisions never approve in one click. Submitting requires active focus inside the originating window's confirmation sheet, a non-repeat `Cmd+Enter` / `Ctrl+Enter` or explicit Confirm click after the 400 ms safety lock, and explicit acknowledgment of any unopened places.
- **Multi-daemon switching and `$EDITOR` handoff:** click the daemon chip in the titlebar to switch between local and remote servers with epoch fencing, or click `Open in $EDITOR` (`Alt+Cmd+O` / `Alt+Ctrl+O`) to open local worktree files in `$VISUAL` / `$EDITOR`.
