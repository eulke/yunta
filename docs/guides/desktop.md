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
- To use your own local repository, choose **Connect repository**. Enter the path or drop the Git folder on the sidebar. Choose **New run** to write the first request.
- To use a team server, choose **Join a team**, then **Connect Remote Server**. You can also select a server at launch.

For an offline walkthrough, use `yunta-desktop --preview`. Open **Review changes** and compare the Retry-After question with the proof for the 30-second cap. The run about the CSV export shows [what a change of model looks like](#when-another-model-answers).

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

A failed check shows the recorded attempts and available exit codes. **Retry** and **Resume** use the same base commit. To [check a fix on a new commit](../tutorial.md#recover-from-a-failed-command), stop the original run and commit your changes. Open the stopped run and choose **Prepare correction**. Check the request and choose **Start run**. If the commit has not changed, nothing starts. Commit your fix and choose **Start run** again, or choose **Repeat on the same commit** to test the same base. The new run links to the original and keeps its workflow, project and workspace. You need run access in that workspace.

**Back to new run** restores your ordinary draft. To return to the correction draft, choose **Prepare correction** on the same stopped run. A successful start clears only the submitted draft. Select a finished run and press **Cmd+Shift+V** to [verify its receipt](../tutorial.md#verify-the-receipt) against the connected daemon.

## Failure and cap decisions

For a failed step, check the workflow path and base commit in the summary. **Open current workflow** opens the current definition in the default project. Return to **Review** to decide.

A failure or cap decision reads in the engine's words, the same as `yunta decide <run-id>` prints them. The summary shows the question and, when your configuration changed since the run started, what changed:

```text
Claude Code ran out of quota
The builder step was using Opus 5.6, and builder has no fallback. Wait and retry, or go on with another model.

Your .yunta/config.yaml changed since this run started:
  runners.builder  Latest Opus on Claude Code -> GPT 6.3 Astra on Codex
```

Each option's button carries the engine's label, such as **apply the new runner from here...**. An option the decision withholds says why beside its label.

What the app says about a decision shows on the decision itself, in a line above its buttons, in whichever window holds it: the main window or a window you tore it off into. Each thing said takes its own row.

- The review reads the decision again when its window regains focus. Edit your configuration in another window, come back, and the change shows without a restart. Choosing an option the decision withholds, such as `rebind` before anything changed, says why on the decision and reads the decision again; if the fresh decision offers it and no other confirmation is open, the confirmation sheet opens.
- The confirmation sheet names the option by its label. A cap decision's `grant` opens with the proposed amount in its field, such as `7m 30s` under `grant this node 7m 30s more`. Confirm to grant it, or replace it with another amount in the same notation as `yunta grant` takes. An empty field grants the proposal.
- When the engine refuses your answer, such as an amount it cannot read or a runner the organization forbids, its words show in the sheet under the field, your text stays in the field and the decision stays open. The app reads the decision again: if the decision changed, such as the option no longer being on offer, the sheet closes and the engine's words show on the decision. A refusal that arrives after you closed the sheet shows on the decision too.
- After `rebind`, the decision says what the engine applied, which is what your configuration gave when you confirmed, one row per runner: `applied runners.builder  Latest Opus on Claude Code -> GPT 6.3 Astra on Codex`. After `grant`, it says what the engine granted: `granted node sort 7m 30s more of wall time`. An answer that applied neither says that it was signed, naming the option by its label.

### Go on with another model

When a session cannot go on, because its account is out of quota or its provider refuses the model, the run waits and keeps what is done. Its page and its failure decision name the step, the model it used and what refused it. A run you stop in the middle of a session offers the same.

1. Check the model beside **Continue**. Yunta suggests one that can start, from another provider when the account ran out.
2. Open it to pick another model or effort. **Was in use** marks the one the run stopped with.
3. Choose **Continue** and confirm the model. It applies from this step on, in this run. Steps that are done keep what they ran.

To go on with the same model instead, choose the button beside it: **Retry** when the step failed, **Resume** when the stop cut its work.

### Grant more

The desktop app grants more only through a decision's `grant`. To raise a run's token budget without a decision, use `yunta grant` or the terminal UI.

## Inspect files and steer the agent

Toggle navigation with **Cmd+B** or **Ctrl+B**. Choose **Sessions and files** to browse projects and worktree files. **Cmd+1** focuses sessions and **Cmd+2** focuses files. Choose **Main navigation** to return. The focus button in the title bar temporarily hides the docks and tab strip. **Esc** exits focus mode.

Choose **Agent** on a run or press **Alt+Cmd+B** or **Alt+Ctrl+B** to follow live activity. The box at the foot of a run's page, or of the Agent dock while that page is not on screen, writes to its agent. **Enter** adds a line and **Cmd+Enter** or **Ctrl+Enter** sends. What you write before an agent starts stays in the box until one does. Choose **Live** beside a step in the run map to target that visit. Copy or clear a draft before switching agents. If a send fails after you change visits or start another draft, the message stays in Live with a failure notice. Select a tool to inspect its command, arguments, exit code and result when available. The open row updates as the tool runs. Select the group summary to fold consecutive calls or review them individually. The summary keeps failures visible. An incomplete call has no confirmed outcome. Previews are redacted, length-limited and temporary.

On a local macOS or Linux worktree, open a login shell with **Ctrl+backtick** or use **Open in $EDITOR** (terminal editors such as `vim`, `nvim`, `nano`, `hx`, and `emacs -nw` open directly inside the embedded terminal dock). A Windows or remote connection offers a read-only file inspector. Select the connection in the status bar or your role in Inbox to change servers.

### When another model answers

Above each answer stand its role, its step and the model that wrote it, such as `builder  implement · Opus 5.6`. That model can change in the middle of the work. The runner's `fallback` takes over when an account runs out of quota or a request is flagged, and with nobody left there a CLI can go on with another model by itself.

The conversation shows the change in a line of its own, `Opus 5.6 → Opus 4.8  flagged request`, on the page of the run, in the Agent dock and in a window of its own. A dashed line runs beside everything the other model writes and ends where the first one is back.

- Open the line to read what happened: `Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Opus 4.8.`
- After a flagged request, **Choose who takes over** opens the list of that runner in **Settings**, for the project of the run. Whoever you put there takes the next one, before the CLI chooses. The link does not show for a reviewer that must differ from the others, whom nobody takes over from, or when you cannot change the project's configuration.

## Start or edit work

Choose **New run** or press **Cmd+N** or **Ctrl+N**. Write what the run is for, then choose **Start run** or press **Cmd+Enter** or **Ctrl+Enter**. The title names the project the run works in and the branch it starts from. Choose either one to change it. With workspaces, the project list shows the projects of each one and leads to **Manage workspaces**.

The buttons under the text hold the rest. Each one shows when there is something to choose:

- **Workflow** lists what is installed, what this project defines and your own. Type to find one. Some workflows ask for other values instead of a request, and their fields take its place. Text they do not ask for stays as a note for the agents.
- **Model** says the exact version the run starts with, such as `Opus 5.6 · High`. Open it to [choose another](#choose-the-models-of-a-run) for this run only.
- **Decisions** answers a gate before the run reaches it. With **Ask at every gate**, nothing passes without you. That includes the workflows the run calls, whose gates the list does not show.
- **Options** holds the values the workflow does not require. A value left at its default is not sent, so the workflow applies its own.

The line under the box says what the run does and when it asks you. The steps below it show the same path, and **Details** lists the paths it writes, the protected ones and the repository. A warning under the steps does not stop the run. It says, for example, that the provider of a model in use ran out of quota in the last hour. Until you write, **Start from a recent run** offers the request and workflow of an earlier one.

- **Start run** waits for no check. When a value is missing, the screen names it and moves you to its field.
- When a model, or one it falls back to, cannot launch on the daemon's machine, or a step names a runner the configuration does not declare, a notice says why and offers a model that can. After you fix the provider, choose **Check again**. A warning beside a model describes a past refusal and cannot confirm the current balance. **System** opens **Providers**, which lists the models of each one by family, its default and the runners that use it. There, **Probe** checks a provider's setup and **Test with one turn** sends it one paid turn after you confirm.
- When an administrator adds a runner in Settings, **Back to New run** returns to the request and checks it again.
- The run takes the place of the screen as soon as the daemon accepts the request, with a box to write to its agent. You can leave the screen or switch daemons meanwhile.
- A start checks everything again, and can find what the screen had not said, such as a model its provider does not list. The status bar of the run's page says it, on up to three lines.
- While the app runs, each daemon, workspace and project keeps its own text and choices. A start clears the text and the choices for its workflow. Without run access, the text stays and a notice says what is missing.

### Choose the models of a run

Open **Model** under the text. Each provider lists the newest version of each family, and **older versions** opens the rest. Type in **Search models** to find one by its name, its ID or its provider. Under the list, **Effort** offers the levels that model has. **Model default is Medium** goes back to the level the model comes with.

- When the steps use different runners, the panel starts with **All steps** and a row for each runner, with the steps that share it. Open **All steps** to pick one model for the whole run, or a row to change only its steps. **Choose by step** splits a row that covers several steps.
- Reviewers that must differ keep their own rows, even when their runner also works in other steps. A model another reviewer uses cannot be picked for them.
- A provider that cannot start says why under its name, such as **Not signed in**, and its models cannot be picked. The last line of a provider counts the models your organization does not allow, and a search finds each one with that reason.
- **Ran out of quota** beside a provider describes a past refusal, and its models can still be picked. The warning under the box says which steps would go on with another model and where the run would stop.
- **Workflow default** marks what the workflow runs without a choice. **Back to the defaults** undoes every choice.
- With the keyboard, **↑** and **↓** pick a model, **←** and **→** its effort, and **/** goes to the search. **Esc** goes one level back.
- The last line says when the lists were checked. Opening the panel asks again for an old list, and **Look for new models** asks every CLI now.

### Change settings

Open **Settings** with **Cmd+,** or **Ctrl+,**. **Project** follows the project in New run. **Person** applies to the local host. A remote server keeps personal configuration private. **Organization** shows the policy in read-only mode. Editing requires administrator access.

1. Find a setting by name or choose a section. With a scope tab focused, use the left and right arrows to switch layers. Unapplied fields stay with their project and scope.
2. Pick a value or choose **Edit**. Check the inherited value, the effective result, and any restrictions the daemon reports. **Reset** or **Inherit** removes an override. Clearing a number keeps the editor open. For a time or size, type an amount and choose a unit, or enter the full value such as `1h 30m` or `16MiB`.
3. Choose **Apply to draft** to keep a field edit. **Other** shows additional properties in the file. **Advanced YAML** opens the same draft for direct edits or repairs. Return to **Fields** to see the result.
4. **Review changes** compares the draft with the saved layer. **Save** validates the source and checks its revision. If another writer changes the file, the draft stays available. Copy any edits you need before discarding the draft and reloading.

Under **Runners**, each row says what a runner uses, the version it stands for and what takes over **If it can't run**. A workflow asks for a runner by name, so this is where a project decides its models.

- Open the model of a runner to change it. **Latest version** holds the rules: **Default** leaves the choice to the CLI, and a family such as **Opus** moves to each new version your organization allows. **Fixed version** stays on one version until you change it, and takes an ID you type when the provider does not list it. **Effort** offers the levels of the model the rule stands for. The last line of the panel shows what is written in the file.
- Open **If it can't run** to choose who takes over, in order: other runners, or a model of any provider. **Another model** opens the models, with a search. Pick one to add it at the end of the list, at the [level of the runner](../reference/language.md#fallbacks-and-picks). From two on, the arrows of a row move it. They take over when a provider refuses the account, out of quota for example, and when a request is flagged. With an empty list, the run stops and waits for you, and on a flagged request Claude Code and Codex go on with a model they choose.
- **Add runner** asks for a name and a model. The **×** of a row removes a runner of this layer, and asks first when another runner falls back to it.
- A row says when a newer version than its fixed one is out.

Under **Commands**, enter a script with its line breaks. Select an environment and add secret names only. To run a command as a guard, add its name under **Guards**. For a provider or local MCP server, enter the executable separately and use **Add argument** once for each argument, including arguments that contain spaces. A provider's override executable takes precedence over its CLI or ACP program.

### Edit workflows

Choose **Workflows** to search by name or description. **Recent** keeps the most recently opened definitions at the top of the catalog for this daemon. Choose **New workflow** to name a project draft if you have access. Choose **Open in Studio** to review the starting node and the save destination. A draft stays out of the launch list until the daemon lists the saved workflow.

Select a workflow to open it in **Workflow Studio**. Use **← Workflows** above the canvas to return to the catalog. The editor tab keeps unsaved changes. You can also use **Cmd+K** or **Ctrl+K** and select a workflow YAML file. Use the arrows to select a node. **F** toggles **Focus connections** to show just the selected node’s links. The layout and source stay in place. Press **C**, select another node and press **Enter** to link them or **Backspace** to disconnect them. Choose a dependency to reroute it.

Select a gate and press the number next to an option. Change its label, destination or limit. Choose **Apply** or press **Cmd+Enter** or **Ctrl+Enter**. Review the YAML, undo any unwanted change, then choose **Check** and **Save**. If a property is still open, apply or cancel it first. See [the same workflow in Studio](web.md#edit-a-workflow-in-studio).

Select a step to choose its runner among the ones of the project, each with the model it runs. A workflow names a runner and never a model, so each project runs it with its own models. A step that does not write can have several reviewers. With no node selected, the inspector shows the runner of every step that names none. A runner the project does not have stays marked, and **Open Settings** goes to the runners of the project.

[Find a desktop build](../compatibility.md#platform-and-artifact-matrix) · [Connect a team server](server.md) · [Review the same run in a browser](web.md)
