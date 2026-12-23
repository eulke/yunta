# Use the desktop app

Open `yunta-desktop` to see **Inbox**. The badge counts decisions you can answer and unexpected stops you can address. A decision that covers a stop counts once. Opening or dismissing an alert leaves the count unchanged.

**Inbox** covers all projects you can see on the connected daemon. Items that need intervention appear first. The featured review shows its workflow stages, question and available evidence. Select **What changed**, a finding or the note count to open that part of the review. Reading the Inbox summary leaves the evidence unacknowledged. Reviews you can only read stay available without increasing the badge.

Choose **Runs** to open a run or jump directly to a decision. **Review** opens the decision for an eligible approver. **View** opens it for inspection. Confirm **Resume** after checking the base and revision.

Use **In progress** to follow a run and **Recent history** for completed runs and receipts. On a small screen, scroll past the active runs to reach history and help. **Runs** includes runs you close in the sidebar. **Delivery** keeps its own tab for the merge queue, work items and initiatives. Opening **Runs** leaves your place in **Delivery** intact. Choosing a workspace filters **Open runs** and **Sessions and files** and sets the destination for new work. Check the project on the review and confirmation sheet. Choose **Workspaces** to check access.

Open a completed run and choose **Verify receipt**. **Finished** describes the run. The receipt has its own status.

- **Verification unavailable** means the app lacks a result for this receipt. Check the connection, refresh the run and try again.
- **Verification failed** means the daemon reports a problem with this receipt. A change in the event format can cause a log digest mismatch even when the saved events remain intact. Keep the original receipt and log. Open **Receipt details** to compare the recorded and recomputed log digests when the daemon provides both. **Copy receipt digest** copies the full receipt identifier without display spaces. Use **Copy diagnostic** to share the full reason and run ID with the project owner before relying on the result.

## Get started

**Getting started** opens automatically when Inbox is empty. With runs in the Inbox, use the **Getting started** link beside history.

- For a first local run, use **Practice locally**. Copy `yunta practice --dry-run` into a terminal, inspect the destination, then run `yunta practice` and confirm. Use the same local daemon as the app. Refresh **Inbox**, open the README check and try **Check again**. Open the replacement decision, accept it, then choose **Verify receipt** on the finished run. Use `yunta practice --failure` to try recovery. The [practice guide](../tutorial.md#practice-in-a-new-folder) also shows how to use an explicit destination.
- To use your own local repository, choose **Connect repository**. Enter the path or drop the Git folder on the sidebar. Choose **New run** to check a workflow.
- To use a team server, choose **Join a team**, then **Connect Remote Server**. You can also select a server at launch.

For an offline walkthrough, use `yunta-desktop --preview`. Open **Review changes** and compare the Retry-After question with the proof for the 30-second cap.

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

On a wide review with questions, **Hide decision** gives the evidence more room. **Show decision** restores the questions and actions beside it. In a narrow window, open **Questions** and use the action bar below the evidence. **Run map** shows the full route, visits, tasks and usage.

An **unsent draft** link opens **Notes**. Choose **Continue writing** to restore the file and line range. The note stays private until you attach it. If your access changes or the review goes stale, you can still read the draft.

1. Press **Cmd+I** or choose **Inbox** from the tray. Use **↑** and **↓** to select a case and **Enter** to open it. Desktop alerts, where supported, open the case only when you select them. **Cmd+Shift+I** takes you back to the interrupted tab and its draft.
2. With focus on the review, use **←** and **→** to move between sections, **D** for the diff and **Q** for questions. In the diff, move between lines with **↑** and **↓** and press **N** to draft a note. Toggle the diff layout with **Cmd+Shift+D**.
3. Answer required questions and press the number beside an available option. Read the proposed action. **Space** acknowledges unopened items and **Tab** focuses adjustment instructions when available. Choose **Confirm** or press **Cmd+Enter** in the focused sheet. Plain **Enter** leaves the decision open.
4. If the run changes, a stale confirmation closes. Review the current revision before choosing again. During a disconnect, the app keeps the last known count and your drafts. Reconnect before signing.
5. Press **Cmd+Shift+O** to move the active tab to its own window. Closing that window returns the tab and cancels any pending confirmation there.

A failed check shows the recorded attempts and available exit codes. **Retry** and **Resume** use the same base commit. To [check a fix on a new commit](../tutorial.md#recover-from-a-failed-command), stop the original run and commit your changes. Open the stopped run and choose **Prepare correction**. Review the inputs and choose **Start correction**. The new run links to the original and keeps its workflow, project and workspace. You need run access in that workspace.

**Back to new run** restores your ordinary draft. To return to the correction draft, choose **Prepare correction** on the same stopped run. A successful start clears only the submitted draft. Select a finished run and press **Cmd+Shift+V** to [verify its receipt](../tutorial.md#verify-the-receipt) against the connected daemon.

## Failure and cap decisions

For a failed step, check the workflow path and base commit in the summary. **Open current workflow** opens the current definition in the default project. Return to **Review** to decide.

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

Toggle navigation with **Cmd+B** or **Ctrl+B**. Choose **Sessions and files** to browse projects and worktree files. **Cmd+1** focuses sessions and **Cmd+2** focuses files. Choose **Main navigation** to return. The focus button in the title bar temporarily hides the docks and tab strip. **Esc** exits focus mode.

Choose **Agent** on a run or press **Alt+Cmd+B** or **Alt+Ctrl+B** to follow live activity and send guidance. Choose **Live** beside a step in the run map to target that visit. Copy or clear a draft before switching agents. If a send fails after you change visits or start another draft, the message stays in Live with a failure notice. Select a tool to inspect its command, arguments, exit code and result when available. The open row updates as the tool runs. Select the group summary to fold consecutive calls or review them individually. The summary keeps failures visible. An incomplete call has no confirmed outcome. Previews are redacted, length-limited and temporary.

On a local macOS or Linux worktree, open a login shell with **Ctrl+backtick** or use **Open in $EDITOR** (terminal editors such as `vim`, `nvim`, `nano`, `hx`, and `emacs -nw` open directly inside the embedded terminal dock). A Windows or remote connection offers a read-only file inspector. Select the connection in the status bar or your role in Inbox to change servers.

## Start or edit work

Choose **New run** or press **Cmd+N** or **Ctrl+N**. If you use workspaces, choose the workspace and target project first. The form loads that project's workflows and checks readiness there. Choose a workflow or type its name. Required inputs show directly below **Request**, and optional ones group under **Workflow Inputs**, which you can show or hide.

For workflows with agent steps, **Runner** shows which runner each step uses. Check the provider, model, reasoning effort, and fallback order under the runner name. **Automatic** leaves the model choice to the provider.

- Use **Choose runner** for one step. For several steps, use **Change eligible steps** to select a runner for the group or **Review steps** to change individual steps. Search a long list by runner, provider, or model. Locked steps explain why their runners stay fixed.
- Changes apply to this run only. **Use workflow defaults** removes the selection. Each change runs a fresh readiness check. When an administrator adds a missing runner through **Configure runners**, **Back to New run** restores the request and checks the saved configuration.
- The setup check shows how the provider launches on the daemon. **Test with tokens** asks for confirmation before sending one turn, which may cost money. Neither check guarantees remaining credits or model quota.

The form holds the request and one text for each input you set to something other than its default. When you leave a field or pick a choice, its text is trimmed. A text that is then empty, or equal to the input's default, holds nothing: the field shows the default again and no request carries it, so the workflow applies its default as written. Closing the form or switching daemon leaves the field you are in the same way. Leaving a field whose text changed, or picking a choice, runs the readiness check again with what the form holds; typing alone does not. When a report shows that the form holds something other than what it asked with, such as a text that turns out to be the input's default, the check runs again by itself, unless you are typing in a field.

- The status reads `ready for inputs` when nothing blocks filling the form in, `blocked` when something stops the run, and `checking` while the check runs. The readiness check does not look at required inputs left empty: those are checked when the run starts, where the daemon refuses the start and the form names the field.
- The status reads `not checked` when the form holds no check for its workflow: while you type a workflow name, until you leave the field; after a check the daemon could not answer; and on a daemon you come back to while its start is still in flight. The line beside **Start Run** says what to do, such as **Check readiness**.
- A missing or invalid input shows under its field in the engine's words, such as ``input `count` expects an integer``. Other blockers show as cards with their fix. An unreachable provider gateway links to **Providers**, which displays each profile's gateway origin, access class, and status badge. A launch the organization's policy refuses shows the policy's fix and offers no provider check.
- **Start Run** is enabled only when the last check found nothing to fix in what the form holds and nothing is in flight; the line beside it says why it waits.
- The form pauses while the daemon checks and records the start. You can close the form or switch daemons. If you stay on the same destination, a successful start opens the run as soon as it exists. If the daemon refuses the start, the form shows the reason and focuses the first field that needs attention.
- A `bool` input shows `true` and `false` side by side. With a default, that one starts chosen; with none, neither is, and one click answers either. With a choice focused, the Left and Right arrows pick the value before or after.
- While the app runs, each daemon, workspace and project has a separate draft. Switching destinations and back restores the request and each workflow's inputs, then checks readiness again. A successful start clears the request, inputs and runner selections for the submitted workflow at that destination.

Choose **Check readiness** before launch and **Check again** after resolving a reported problem.

### Change settings

Open **Settings** with **Cmd+,** or **Ctrl+,**. **Project** follows the project in New run. **Person** applies to the local host. A remote server keeps personal configuration private. **Organization** shows the policy in read-only mode. Editing requires administrator access.

1. Find a setting by name or choose a section. With a scope tab focused, use the left and right arrows to switch layers. Unapplied fields stay with their project and scope.
2. Pick a value or choose **Edit**. Check the inherited value, the effective result, and any restrictions the daemon reports. **Reset** or **Inherit** removes an override. Clearing a number keeps the editor open. For a time or size, type an amount and choose a unit, or enter the full value such as `1h 30m` or `16MiB`.
3. Choose **Apply to draft** to keep a field edit. **Other** shows additional properties in the file. **Advanced YAML** opens the same draft for direct edits or repairs. Return to **Fields** to see the result.
4. **Review changes** compares the draft with the saved layer. **Save** validates the source and checks its revision. If another writer changes the file, the draft stays available. Copy any edits you need before discarding the draft and reloading.

Under **Runners**, choose **Add runner** or edit an existing runner. Select a provider, then choose **Automatic**, pick a suggested model, or enter a model ID. If you change the provider, review the pinned model and choose an effort the provider supports. **Provider default** clears the effort. Custom ACP providers accept their own effort names.

Under **Fallback order**, find a runner or provider and select it to add it. Use **Up**, **Down**, and **Remove** to change the order. You can also enter a name and choose **Add name**. Check unverified references before launch. A runner takes precedence over a provider with the same name.

Under **Commands**, enter a script with its line breaks. Select an environment and add secret names only. To run a command as a guard, add its name under **Guards**. For a provider or local MCP server, enter the executable separately and use **Add argument** once for each argument, including arguments that contain spaces. A provider's override executable takes precedence over its CLI or ACP program.

### Edit workflows

Choose **Workflows** to search by name or description. **Recent** keeps the most recently opened definitions at the top of the catalog for this daemon. Choose **New workflow** to name a project draft if you have access. Choose **Open in Studio** to review the starting node and the save destination. A draft stays out of the launch list until the daemon lists the saved workflow.

Select a workflow to open it in **Workflow Studio**. Use **← Workflows** above the canvas to return to the catalog. The editor tab keeps unsaved changes. You can also use **Cmd+K** or **Ctrl+K** and select a workflow YAML file. Use the arrows to select a node. **F** toggles **Focus connections** to show just the selected node’s links. The layout and source stay in place. Press **C**, select another node and press **Enter** to link them or **Backspace** to disconnect them. Choose a dependency to reroute it.

Select a gate and press the number next to an option. Change its label, destination or limit. Choose **Apply** or press **Cmd+Enter** or **Ctrl+Enter**. Review the YAML, undo any unwanted change, then choose **Check** and **Save**. If a property is still open, apply or cancel it first. See [the same workflow in Studio](web.md#edit-a-workflow-in-studio).

[Find a desktop build](../compatibility.md#platform-and-artifact-matrix) · [Connect a team server](server.md) · [Review the same run in a browser](web.md)
