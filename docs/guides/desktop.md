# Use the desktop app

Open `yunta-desktop` to see **Inbox**. **Needs you** counts decisions you can answer and unexpected stops you can address. A decision that covers a stop counts once. Read-only reviews and completed runs stay available below the actionable items. Opening an alert or dismissing it leaves the count unchanged.

For a first local run, choose **Practice locally**. Copy `yunta practice --dry-run` into a terminal, inspect the destination, then run `yunta practice` and confirm. Use the same local daemon as the app. Refresh **Inbox**, open the README check and try **Check again**. Open the replacement decision, accept it, then choose **Verify receipt** on the finished run. The [practice guide](../tutorial.md#practice-in-a-new-folder) also shows how to use an explicit destination.

To use a team server, choose **Join a team** or select a server at launch. For an offline walkthrough, use `yunta-desktop --preview`. In the sample review, compare the Retry-After question with the proof for the 30-second cap.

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

Use **Cmd** on macOS and **Ctrl** on Linux and Windows for the shortcuts below.

1. Press **Cmd+I** or choose **Inbox** from the tray. Use **↑** and **↓** to select a case and **Enter** to open it. Desktop alerts, where supported, open the case only when you select them. **Cmd+Shift+I** takes you back to the interrupted tab and its draft.
2. With focus on the review, use **←** and **→** to move between sections, **D** for the diff and **Q** for questions. In the diff, move between lines with **↑** and **↓** and press **N** to draft a note. Toggle the diff layout with **Cmd+Shift+D**.
3. Answer required questions and press the number beside an available option. Read the proposed action. **Space** acknowledges unopened items and **Tab** focuses adjustment instructions when available. Choose **Confirm** or press **Cmd+Enter** in the focused sheet. Plain **Enter** leaves the decision open.
4. If the run changes, a stale confirmation closes. Review the current revision before choosing again. During a disconnect, the app keeps the last known count and your drafts. Reconnect before signing.
5. Press **Cmd+Shift+O** to move the active tab to its own window. Closing that window returns the tab and cancels any pending confirmation there.

A failed check shows the recorded attempts and available exit codes. Retry uses the same commit. If the files need to change, [stop and check the corrected commit](../tutorial.md#recover-from-a-failed-command). Select a finished run and press **Cmd+Shift+V** to [verify its receipt](../tutorial.md#verify-the-receipt) against the connected daemon.

## Inspect files and steer the agent

Open the left dock with **Cmd+B** or **Ctrl+B** for sessions and files. Open the agent dock with **Alt+Cmd+B** or **Alt+Ctrl+B** to follow live activity and send guidance.

On a local macOS or Linux worktree, open a login shell with **Ctrl+backtick** or use **Open in $EDITOR** (terminal editors such as `vim`, `nvim`, `nano`, `hx`, and `emacs -nw` open directly inside the embedded terminal dock). A Windows or remote connection offers a read-only file inspector. Use the daemon selector in the title bar to change servers.

## Start or edit work

Choose **New run** or press **Cmd+N** or **Ctrl+N**. Select a workflow, enter the request and supply required inputs. **Workflow Inputs** contains optional values. If the readiness check reports an unreachable gateway, open **Providers**, check its origin and access, then choose **Recheck Preflight**. Choose **Start Run** when ready. Use **Cmd+,** or **Ctrl+,** for Settings. Only administrators can save project configuration.

Open **Cmd+K** or **Ctrl+K** and select a workflow YAML file. Use the arrows to select a node. **F** toggles **Focus connections** to show just the selected node’s links. The layout and source stay in place. Press **C**, select another node and press **Enter** to link them or **Backspace** to disconnect them. Choose a dependency to reroute it.

Select a gate and press the number next to an option. Change its label, destination or limit. Choose **Apply** or press **Cmd+Enter** or **Ctrl+Enter**. Review the YAML, undo any unwanted change, then choose **Check** and **Save**. If a property is still open, apply or cancel it first. See [the same workflow in Studio](web.md#edit-a-workflow-in-studio).

[Find a desktop build](../compatibility.md#platform-and-artifact-matrix) · [Connect a team server](server.md) · [Review the same run in a browser](web.md)
