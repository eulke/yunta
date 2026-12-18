# Use the desktop app

Open `yunta-desktop --preview` for a sample workspace that needs no connection. For live work, select your daemon and open **Work**. Choose **Start Run**, select a workflow and enter your request. Check that the workflow is ready, then choose **Start Run** to launch it.

To review an existing run, select it in **Work** or follow a desktop notification. You can switch projects or daemons and return to the same review. You still confirm the action in the app.

Look for the ox in the system tray. An amber dot means a decision needs your attention. Choose **Pending Decisions** to open the review.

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

On Windows, where there is no local Unix domain socket daemon, `yunta-desktop` connects to `--server` / `$YUNTA_SERVER` when configured and shows a remote server connect prompt otherwise (pass `--preview` or choose **Open Preview Mode** to explore sample data).

### Environment variables

- `YUNTA_SOCKET`: overrides the default local daemon Unix socket path (`~/.yunta/daemon.sock`). Explicit `--socket` always takes precedence over `YUNTA_SERVER`.
- `YUNTA_SERVER`: default remote team server URL when neither `--socket`, `--server`, nor `--preview` is passed.
- `YUNTA_TOKEN`: bearer token used when authenticating to remote servers.
- `YUNTA_BIN`: path to the `yunta` binary used when auto-starting a local daemon.
- `YUNTA_DATA_DIR`: base directory storing `desktop-geometry.json`.
- `YUNTA_DAEMON_IDLE_EXIT`: `--idle-exit` timeout passed when auto-starting a local daemon (defaults to `15m`).
- `YUNTA_DESKTOP_QUIT_AFTER_MS`: optional millisecond timer that exits cleanly after printing frame timing percentiles.
- `YUNTA_DESKTOP_DISABLE_TRAY`: set to `1` or `true` to skip OS system tray creation in headless environments.

## Pick up a review

1. Use **Cmd+K** or **Ctrl+K** to find a decision, session, file or workflow. Switching sessions preserves scroll positions and draft notes.
2. Inspect the summary, open the code diff and compare it with the proof. Toggle the diff layout with **Cmd+Shift+D** or **Ctrl+Shift+D**.
3. Answer the required questions. Choose an option, read the confirmation sheet and confirm in the focused window. A newer revision requires a fresh review.
4. To keep two tasks in view, move the active tab to its own window with **Cmd+Shift+O** or **Ctrl+Shift+O**. Closing that window returns the tab and cancels any pending confirmation there.

## Inspect files and steer the agent

Open the left dock with **Cmd+B** or **Ctrl+B** for sessions and files. Open the agent dock with **Alt+Cmd+B** or **Alt+Ctrl+B** to follow live activity and send guidance.

On a local macOS or Linux worktree, open a login shell with **Ctrl+backtick** or use **Open in $EDITOR** (terminal editors such as `vim`, `nvim`, `nano`, `hx`, and `emacs -nw` open directly inside the embedded terminal dock). A Windows or remote connection offers a read-only file inspector. Use the daemon selector in the title bar to change servers.

## Start or edit work

Use **Cmd+N** or **Ctrl+N** to start. Choose a workflow and inspect readiness. Readiness preflight checks repository configuration, providers, configured gateways, and workflow defaults without blocking on unsupplied form inputs, links unreachable gateways directly to **Providers** (which displays each profile's gateway origin, access class, and status badge), renders required inputs directly below **Request**, groups optional inputs under a collapsible **Workflow Inputs** section with typed chips and text fields, and updates launch availability immediately as you edit. Use **Recheck Preflight** after resolving a reported readiness problem. Open Settings with **Cmd+,** or **Ctrl+,** to inspect scopes and preview project edits. Saving project configuration requires administrator access.

The workflow canvas lets you connect nodes and inspect YAML. Check the route and the save preview before applying a change. For an example, see [the same workflow in Studio](web.md#edit-a-workflow-in-studio).

[Find a desktop build](../compatibility.md#platform-and-artifact-matrix) · [Connect a team server](server.md) · [Review the same run in a browser](web.md)
