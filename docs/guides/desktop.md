# Desktop application

The native desktop application (`yunta-desktop`) is a GPUI workstation built directly on `gpui`, `surco-tokens`, `tree-sitter`, and `yunta-client` across macOS, Linux, and Windows. It connects to local Unix daemons and remote HTTPS/WSS team servers through `yunta-protocol`.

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
- `YUNTA_DESKTOP_DISABLE_TRAY`: set to `1` or `true` to skip OS system tray creation in headless environments.

## Workstation layout and continuity

- **Five-dock hairline layout:** custom transparent titlebar holding session tabs, quiet pending-decision pill, multi-daemon switcher, and tear-off trigger; left dock (`Cmd+B` / `Ctrl+B`) with Sessions, Files, and quick-jump control-plane pills plus local folder drag-and-drop; center pane group with tabs, right split (`Cmd+\` / `Ctrl+\`), and breadcrumb; right Agent dock (`Alt+Cmd+B` / `Alt+Ctrl+B`) with virtualized voice stream and Steer Composer (`Cmd+L` / `Ctrl+L`); bottom embedded worktree terminal (`Ctrl+\``); and bottom status bar.
- **Continuity switcher (`Cmd+K` / `Ctrl+K`):** fuzzy-matches sessions, pending decisions, control-plane views, worktree files, workflows, and commands with a live right-hand preview pane and nested Action Panel. Switching sessions preserves open tabs, open file, scroll offset, cursor position, steer drafts, and passage-keyed note drafts across live daemon pushes.
- **Multi-window tear-off (`Cmd+Shift+O` / `Ctrl+Shift+O`):** tears the active tab into its own native OS window subscribed to the shared daemon connection and store. Closing the torn-off window returns the tab and immediately disarms any pending confirmation opened inside it.
- **Embedded worktree terminal (`Ctrl+\``):** spawns the user's shell inside the active run's local git worktree on macOS and Linux. On remote server connections or Windows, it displays a read-only worktree notice with a one-click jump to the in-window file inspector.
- **Multi-daemon switching and `$EDITOR` handoff:** click the daemon chip in the titlebar to switch between local and remote servers with epoch fencing, or click `Open in $EDITOR` (`Alt+Cmd+O` / `Alt+Ctrl+O`) to open local worktree files in `$VISUAL` / `$EDITOR`.

## Plan Review Desk, Workflow Canvas, and control-plane views

- **Seven-place Plan Review Desk and GPU diff:** navigates `Summary`, `Design`, `Tasks`, `Code Diff`, `Proof`, `Questions`, and `Findings & Notes`. The virtualized diff and file viewers use `tree-sitter` syntax highlighting mapped to `surco-tokens` across Rust, TypeScript/TSX, YAML, JSON, Python, Go, Bash, and TOML. Toggle unified and side-by-side split diffs (`Cmd+Shift+D` / `Ctrl+Shift+D`), toggle proof visibility (`Cmd+Shift+P` / `Ctrl+Shift+P`), click or `Shift+click` diff lines to attach passage-keyed inline notes, and answer structured `choice`, `bool`, and `text` questions directly inside the desk.
- **Two-step decision confirmation:** pending decisions never approve in one click. Submitting requires active focus inside the originating window's confirmation sheet, a non-repeat `Cmd+Enter` / `Ctrl+Enter` or explicit Confirm click after the 400 ms safety lock, explicit acknowledgment of any unopened places, and answers for any required questions without defaults.
- **GPU Workflow Canvas and synced YAML editor:** lays out workflows in a wrapped multi-row DAG with smooth zoom-to-cursor, background pan, port-to-port wiring, live validation diagnostics, all twelve lossless comment-preserving structural edits (`AddNode`, `RemoveNode`, `RenameNode`, `SetKey`, `RemoveKey`, `Connect`, `Disconnect`, `AddOption`, `RemoveOption`, `MoveOption`, `SetRoute`, `RemoveRoute`), undo/redo, and compare-and-swap saving with conflict recovery.
- **On-demand control-plane views (`Cmd+K`, `Cmd+N`, or `Cmd+,`):**
  - **Start Run (`Cmd+N` / `Ctrl+N`):** runs `run.preflight` on open, on workflow chip selection, and on `Enter` or **Recheck Preflight** (clearing stale readiness whenever the workflow field is edited), guarding launch until readiness passes. When a repository lacks `.yunta/config.yaml`, administrators see an inline `project.init` dry-run preview (`detected_providers`, `test_command`, and collapsible YAML) with one-click **Initialize Project** that reloads workflows, configuration, and preflight in place; non-administrators (including `Runner` and read-only roles) see a read-only Admin-required notice and **View Project Settings**. Invalid configuration, maintenance requirements, and missing providers link straight to the relevant control-plane view, and raced `run.start` errors surface matching typed remediation actions.
  - **Migrations (`Cmd+K` -> `Migrations`):** detects live `daemon.status` maintenance mode before listing runs, keeping the workstation connected without query floods and displaying a top-of-window Maintenance Mode banner. Lists every pending storage schema, projection, policy, and configuration migration with target, `backup_path`, and diff or SQL preview. Administrators apply blocking or advisory migrations through the Layer 2 confirmation sheet (sending compare-and-swap `expected_revisions` for YAML migrations) and automatically reload the full workspace once maintenance clears; non-administrators see read-only status and the exact `yunta migrate --apply` command.
  - **Settings (`Cmd+,` / `Ctrl+,`):** three-scope Person, Project, and read-only Organization (`policy.status`) configuration viewer and editor with live unified diff preview and compare-and-swap saving. Editing, saving, and initializing starter project configuration require the `Admin` role (non-administrators view read-only configuration). When advisory configuration migrations exist, Settings surfaces a highlighted diff banner routed through Layer 2 confirmation.
  - **Providers:** combines `provider.status` with `provider.models` to display `Auto (provider default)` badges, discovery source pills (`Live`, `Observed`, `Rolling aliases`, `Unavailable`), default model, discovered model chips, and discovery notes.
  - **Work, Health, Knowledge, and Packs:** manage Runs, Merge Queue, and Initiatives (`Work`), four-quadrant GPU telemetry charts with an accessible Table toggle and calm policy-disabled notices (`Health`), authorized knowledge sources, full-text search, mirror sync, and learning Draft PR proposals (`Knowledge`), and installed packs (`Packs`).
- **System tray and OS notifications:** initializes a monochrome status-bar tray icon on the main UI thread (degrading gracefully in headless sessions) and sends non-destructive desktop notifications when decisions arrive. Tray and notification interactions focus the workstation and route to Layer 2 confirmation rather than approving directly.
