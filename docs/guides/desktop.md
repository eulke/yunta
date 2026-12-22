# Use the desktop app

Open `yunta-desktop --preview` for a sample workspace that needs no connection. For live work, select your daemon and open **Work**. Choose **Start Run**, select a workflow, and enter your request and the inputs it asks for. **Start Run** is enabled once the readiness check finds nothing to fix in what the form holds; the engine checks again when the run starts.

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

## Failure and cap decisions

A failure or cap decision reads in the engine's words, the same as `yunta decide <run-id>` prints them. The summary shows the question and, when your configuration changed since the run started, what changed:

```text
builder failed: the provider account's quota is exhausted

Your .yunta/config.yaml changed since this run started:
  runners.builder  claude / opus -> codex / gpt-5.3-codex
```

Each option's button carries the engine's label, such as **apply the new runner from here...**. An option the decision withholds says why beside its label.

What the app says about a decision shows on the decision itself, in a line above its buttons, in whichever window holds it: the main window or a window you tore it off into. Each thing said takes its own row.

- The review reads the decision again when its window regains focus. Edit your configuration in another window, come back, and the change shows without a restart. Choosing an option the decision withholds, such as `rebind` before anything changed, says why on the decision and reads the decision again; if the fresh decision offers it and no other confirmation is open, the confirmation sheet opens.
- The confirmation sheet names the option by its label. A cap decision's `grant` opens with the proposed amount in its field, such as `7m 30s` under `grant this node 7m 30s more`. Confirm to grant it, or replace it with another amount in the same notation as `yunta grant` takes. An empty field grants the proposal.
- When the engine refuses your answer, such as an amount it cannot read or a runner the organization forbids, its words show in the sheet under the field, your text stays in the field and the decision stays open. The app reads the decision again: if the decision changed, such as the option no longer being on offer, the sheet closes and the engine's words show on the decision. A refusal that arrives after you closed the sheet shows on the decision too.
- After `rebind`, the decision says what the engine applied, which is what your configuration gave when you confirmed, one row per runner: `applied runners.builder  claude / opus -> codex / gpt-5.3-codex`. After `grant`, it says what the engine granted: `granted node sort 7m 30s more of wall time`. An answer that applied neither says that it was signed, naming the option by its label.

The desktop app grants more only through a decision's `grant`. To raise a run's token budget without a decision, use `yunta grant` or the terminal UI.

## Inspect files and steer the agent

Open the left dock with **Cmd+B** or **Ctrl+B** for sessions and files. Open the agent dock with **Alt+Cmd+B** or **Alt+Ctrl+B** to follow live activity and send guidance.

On a local macOS or Linux worktree, open a login shell with **Ctrl+backtick** or use **Open in $EDITOR** (terminal editors such as `vim`, `nvim`, `nano`, `hx`, and `emacs -nw` open directly inside the embedded terminal dock). A Windows or remote connection offers a read-only file inspector. Use the daemon selector in the title bar to change servers.

## Start or edit work

Use **Cmd+N** or **Ctrl+N** to start. Choose a workflow chip or type its name. Required inputs show directly below **Request**, and optional ones group under **Workflow Inputs**, which you can show or hide.

The form holds the request and one text for each input you set to something other than its default. When you leave a field or pick a choice, its text is trimmed. A text that is then empty, or equal to the input's default, holds nothing: the field shows the default again and no request carries it, so the workflow applies its default as written. Closing the form or switching daemon leaves the field you are in the same way. Leaving a field whose text changed, or picking a choice, runs the readiness check again with what the form holds; typing alone does not. When a report shows that the form holds something other than what it asked with, such as a text that turns out to be the input's default, the check runs again by itself, unless you are typing in a field.

- The status reads `ready for inputs` when nothing blocks filling the form in, `blocked` when something stops the run, and `checking` while the check runs. The readiness check does not look at required inputs left empty: those are checked when the run starts, where the daemon refuses the start and the form names the field.
- The status reads `not checked` when the form holds no check for its workflow: while you type a workflow name, until you leave the field; after a check the daemon could not answer; and on a daemon you come back to while its start is still in flight. The line beside **Start Run** says what to do, such as **Recheck Preflight**.
- A missing or invalid input shows under its field in the engine's words, such as ``input `count` expects an integer``. Other blockers show as cards with their fix. An unreachable provider gateway links to **Providers**, which displays each profile's gateway origin, access class, and status badge. A launch the organization's policy refuses shows the policy's fix and offers no provider check.
- **Start Run** is enabled only when the last check found nothing to fix in what the form holds and nothing is in flight; the line beside it says why it waits.
- While a start is in flight the form holds still until the daemon answers: its fields, choices and workflow chips take nothing, **Recheck Preflight** sends nothing, and no check runs. You can close the form, or switch daemon, and come back to it still held. The daemon answers once the run exists or the start is refused, not when the run ends: a started run opens while it runs, follows what the daemon says of it, and clears the request and the inputs of the workflow it started, on the daemon it started on. When the daemon refuses the start, its blockers become the form's and the focus moves to the first field they name. Any other failure shows its words and frees the form. An answer counts for the daemon you are on when it arrives: back on the daemon the start went to, it does what it does had you never left. On another daemon it changes nothing there, a started run still clears its draft on the daemon it started on, and that daemon's form checks again when you are back on it.
- A `bool` input shows `true` and `false` side by side. With a default, that one starts chosen; with none, neither is, and one click answers either. With a choice focused, the Left and Right arrows pick the value before or after.
- What you set stays while the app runs, apart for each daemon: closing the form, or switching workflow or daemon and back, shows it again. The request is one text across workflows, and each workflow keeps its own inputs.

Use **Recheck Preflight** after resolving a reported readiness problem. Open Settings with **Cmd+,** or **Ctrl+,** to inspect scopes and preview project edits. Saving project configuration requires administrator access.

The workflow canvas lets you connect nodes and inspect YAML. Check the route and the save preview before applying a change. For an example, see [the same workflow in Studio](web.md#edit-a-workflow-in-studio).

[Find a desktop build](../compatibility.md#platform-and-artifact-matrix) · [Connect a team server](server.md) · [Review the same run in a browser](web.md)
