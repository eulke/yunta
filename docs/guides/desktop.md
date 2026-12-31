# Use the desktop app

Open `yunta-desktop` to see **Inbox**. The badge counts decisions you can answer and unexpected stops you can address. A decision that covers a stop counts once. Opening or dismissing an alert leaves the count unchanged.

**Inbox** covers all projects you can see on the connected daemon. Items that need intervention appear first. The first one shows its steps, its question and the evidence it has. Select **What changed**, a finding or the note count to open the run at that evidence. Reading the summary does not count as opening it. Decisions you can only read stay available without increasing the badge.

Use **In progress** to follow a run and **Recent history** for completed runs and receipts. On a small screen, scroll past the active runs to reach history and help. **Runs** includes runs you close in the sidebar. **Delivery** keeps its own tab for the merge queue, work items and initiatives. Opening **Runs** leaves your place in **Delivery** intact. Choosing a workspace filters **Open runs** and **Sessions and files** and sets the destination for new work. **Record › Details** in a run names its project. Choose **Workspaces** to check access.

## Get started

**Getting started** opens automatically when Inbox is empty. With runs in the Inbox, use the **Getting started** link beside history.

- For a first local run, use **Practice locally**. Copy `yunta practice --dry-run` into a terminal, inspect the destination, then run `yunta practice` and confirm. Use the same local daemon as the app. Refresh **Inbox**, open the README check and try **Check again**. Accept the decision that replaces it, then verify the receipt on the outcome. Use `yunta practice --failure` to try recovery. The [practice guide](../tutorial.md#practice-in-a-new-folder) also shows how to use an explicit destination.
- To use your own local repository, choose **Connect repository**. Enter the path or drop the Git folder on the sidebar. Choose **New run** to write the first request.
- To use a team server, choose **Join a team**, then **Connect Remote Server**. You can also select a server at launch.

For an offline walkthrough, use `yunta-desktop --preview`. Press **Cmd+K** (**Ctrl+K** on Linux and Windows), type `State`, and choose a moment of a run, such as its plan or a failed check.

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

## Follow and answer a run

A run opens in one window, with the same thread, box and side chat as [in the browser](web.md#follow-a-run), and the same [signs](web.md#what-each-sign-means) for how each thing stands. It opens at what it asks. **Stop**, **Resume** and **Delete** on a row of **Runs** open the run and ask there.

1. Press **Cmd+I** or choose **Inbox** from the tray. Use **↑** and **↓** to select a case and **Enter** to open its run. Desktop alerts, where supported, open the run only when you select them.
2. Read what the run asks. A step of the [plan](web.md#read-a-plan), a file or a finding opens beside the thread, or over it in a narrow window.
3. Choose a line and then **Quote in note** to comment on it. **Shift+click** takes in the lines between.
4. Choose an option. **↩** points back to a step and **→** shows where the run goes next. Read the confirmation to its last line. Choose its button or press **Cmd+Enter**. Plain **Enter** signs nothing, and neither does a key that you hold down.
5. Press **Cmd+Shift+I** to return to the tab you left.

To send a plan back, write a note and choose **Request changes**. Review the note and choose **Request changes** again to send it. If the workflow has several ways back, each keeps its own name.

The box shows how much the run uses. If the run has a limit, the ring shows the share used and the amount sits beside the limit. Select the amount to see the breakdown. Press **Esc** to return to the box. When another tab covers the run, the status bar shows its usage.

The name below your message shows who receives it. If you let Yunta choose, a question can select **Side chat**. To send it to the agent, select **Side chat** and choose the agent. Your choice stays with the draft until you send it or choose again, even if you erase all the text.

To end an agent's turn, select its name and choose **Interrupt turn…**.

You can also open [Side chat](web.md#ask-about-a-run) from the question bubble beside **⋯**. Choose **⋯ › Record** or press **[** to open the record.

[Answer a decision](web.md#answer-a-decision), [a failure or a limit](web.md#answer-a-failure-or-a-limit), [go on with another model](web.md#go-on-with-another-model), and [read a change of model](web.md#when-another-model-answers) explain the other actions. Desktop also keeps track of your work across windows.

- What you write stays while the app is open. Quitting the app drops it.
- When you come back to the window from another one, it reads the open decision again. A change to your configuration shows without a restart.
- **Choose who takes over** opens **Settings** in the main window, also from a run in a window of its own. To return, choose the run in the sidebar. The window is as you left it, with the same rows open.
- **⋯ › Copy link** is there when you are connected to a server. A local daemon has no address to share.
- If a start over is refused, choose **Set it up in New run** to open the full form with your words. **Continue correction** in **Inbox** returns to that form.
- Typed connection banners (`Offline`, `Unauthenticated`, `Forbidden`, `Incompatible`, `Maintenance`, and `RequestFailed`) surface recovery actions directly, and bottom status notices dismiss explicitly. Thread load failures in a run window offer **Retry**, and terminal failures show an actionable fallback.

Press **Cmd+Shift+O** to move the active tab to its own window. Closing that window returns the tab. What you wrote stays.

### Shortcuts in a run

Use **Cmd** on macOS and **Ctrl** on Linux and Windows. Single letters work while you are not writing.

| Key | What it does |
| --- | --- |
| **Cmd+Enter** | Press the main button |
| **C** or **Cmd+L** | Write in the box |
| **A** | Ask in the side chat |
| **J** and **K** | Open the next or the previous thing to read |
| **N** | Open the next thing you have not opened |
| **[** | Open the record |
| **Cmd+Shift+D** | Change how a diff is laid out |
| **Cmd+.** | Interrupt the agent's turn, after asking |
| **Cmd+Shift+V** | Verify the receipt |
| **Esc** | Close what is open |

## Verify a receipt

**Finished** describes the run. The receipt has its own status.

Open a finished run, choose **Receipt** on its outcome and then **Verify**. **Verify receipt** in **Recent history** does the same without opening the run.

- When the app cannot verify the receipt, check the connection and try again.
- When the receipt does not verify, keep the original and the log. A change in the event format can cause a mismatch even when the saved events are intact. The section shows the recorded and the recomputed digest when the daemon gives both. Choose **Copy diagnostic** to send the reason and the run ID to the owner of the project.

## Browse sessions and files

Toggle navigation with **Cmd+B** or **Ctrl+B**. Choose **Sessions and files** to browse projects and worktree files. **Cmd+1** focuses sessions and **Cmd+2** focuses files. Choose **Main navigation** to return. The focus button in the title bar temporarily hides the docks and tab strip. **Esc** exits focus mode.

On a local macOS or Linux worktree, open a login shell with **Ctrl+backtick** or use **Open in $EDITOR** (terminal editors such as `vim`, `nvim`, `nano`, `hx`, and `emacs -nw` open directly inside the embedded terminal dock). A Windows or remote connection offers a read-only file inspector. Select the connection in the status bar or your role in Inbox to change servers.

## Start or edit work

Choose **New run** or press **Cmd+N** or **Ctrl+N**. Select the project in the title to choose another checkout, then choose its branch. To add a local project, drop a Git repository folder into the window. With workspaces, the project list groups projects and leads to **Manage workspaces**. Describe the work, then choose **Start run** or press **Cmd+Enter** or **Ctrl+Enter**.

The buttons under the text hold the rest. Each one shows when there is something to choose:

- **Workflow** lists what is installed, what this project defines and your own. Type to find one. Some workflows ask for other values instead of a request, and their fields take its place. Text they do not ask for stays as a note for the agents.
- **Model** says the exact version the run starts with, such as `Opus 5.6 · High`. Open it to [choose another](#choose-the-models-of-a-run) for this run only.
- **Decisions** answers a gate before the run reaches it. With **Ask at every gate**, nothing passes without you. That includes the workflows the run calls, whose gates the list does not show.
- **Options** holds the values the workflow does not require. A value left at its default is not sent, so the workflow applies its own.
- The button beside **Start run** shows the current limit or **No limit**. Open it to set a cost, a token limit, or both. You can also see what recent runs of the workflow used. Once the run starts, the thread shows usage in the same place. [How limits work](costs-and-limits.md#set-a-limit)

The line under the box says what the run does and when it asks you. The steps below it show the same path, and **Details** lists the paths it writes, the protected ones and the repository. A warning under the steps does not stop the run. It says, for example, that the provider of a model in use ran out of quota in the last hour, or how much of your plan is used when it is 80% or more. Until you write, **Start from a recent run** offers the request and workflow of an earlier one.

- **Start run** waits for no check. When a value is missing, the screen names it and moves you to its field.
- When a model or one of its fallbacks cannot launch on the daemon’s machine, a notice says why and offers a model that can. After you fix the provider, choose **Check again**. A warning beside a model describes a past refusal and cannot confirm the current balance. **System** opens **Providers**, which lists the models of each one by family, its default and the agent profiles that use it, with your plans and [what each model costs](costs-and-limits.md#where-the-price-comes-from). There, **Probe** checks a provider's setup and **Test with one turn** sends it one paid turn after you confirm.
- If a role lacks a profile or its assignment is invalid, choose **Open agent settings**. When the notice offers separate actions, choose the project or personal layer. After saving, choose **Back to New run** to return to the request and check it again.
- The run opens as soon as the daemon accepts the request, ready for you to write to its agent. You can leave the screen or switch daemons meanwhile. If the connection drops, check your runs on the original daemon before retrying. Retrying the same draft reuses its request key. A different daemon or a restart can give you a second run.
- A start checks everything again, and can find what the screen had not said, such as a model its provider does not list. The run says it over the box.
- While the app runs, each daemon, workspace and project keeps its own text and choices. A start clears the text and the choices for its workflow. Without run access, the text stays and a notice says what is missing.

### Choose the models of a run

Open **Model** under the text. Each provider lists the newest version of each family, and **older versions** opens the rest. Type in **Search models** to find one by its name, its ID or its provider. Under the list, **Effort** offers the levels that model has. **Model default is Medium** goes back to the level the model comes with.

- When the steps use different roles, the panel shows **All steps** and a row for each role. Two roles that share an agent profile still have separate rows. Open **All steps** to pick one model for the whole run, or a row to change only its steps. **Choose by step** splits a row that covers several steps.
- Reviewers that must differ keep their own rows, even if other steps use the same role. Choose a different model or provider for each, as the workflow requires.
- A provider that cannot start says why under its name, such as **Not signed in**, and its models cannot be picked. The last line of a provider counts the models your organization does not allow, and a search finds each one with that reason.
- **Ran out of quota** beside a provider describes a past refusal, and its models can still be picked. The warning under the box says which steps would go on with another model and where the run would stop.
- **Workflow default** marks what the workflow runs without a choice. **Back to the defaults** undoes every choice.
- With the keyboard, **↑** and **↓** pick a model, **←** and **→** its effort, and **/** goes to the search. **Esc** goes one level back.
- The last line says when the lists were checked. Opening the panel asks again for an old list, and **Look for new models** asks every CLI now.

### Change settings

Open **Settings** with **Cmd+,** or **Ctrl+,**. Under **Agents & Delivery**, choose the owner to set defaults for its projects. **Projects** lets you choose a checkout under **Project exceptions** without changing the target in **New run**. **Personal host** is private to this computer. **Policy** is read-only.

To publish pull requests, choose **Delivery** under **Agents & Delivery**, then **Pull requests…**. Review the projects and open pull requests before you confirm the provider. Under **Projects**, choose the project and open **Pull requests…** to review its repository and account. Confirm access or request approval. These actions leave your draft intact. Connect a missing account in Yunta Web under **Settings → Connectors**.

1. Move between tabs with the left and right arrows. Open **Settings section** beside search, move with the up and down arrows and press **Enter**. Search finds fields across sections. Choosing a section clears the search. Drafts stay with their owner or project.
2. A switch shows the effective value. Clear the box beside it to keep the value here and unlock the switch. Check it again to follow the default. When a rule locks the switch, the box appears only if you have a saved exception to remove. For other fields, pick a value or choose **Edit**. Use **Reset** to remove an exception. For a time or size, type an amount and choose a unit, or enter the full value such as `1h 30m` or `16MiB`.
3. Choose **Apply to draft** to keep a field edit. **Other** shows additional properties in the file. **Advanced YAML** opens the same draft for direct edits or repairs. Return to **Fields** to see the result.
4. **Review changes** compares the draft with the saved layer. **Save** validates the source and checks its revision. If another writer changes the file, the draft stays available. Copy any edits you need before discarding the draft and reloading.

Under **Limits**, each limit of cost and tokens is one line with two amounts, such as `$25` and `40M`. **Edit** opens both. An empty amount is no limit. [How limits work](costs-and-limits.md#set-a-limit)

Under **Agent profiles**, each row shows a profile’s model rule, the current version and what takes over **If it can't run**.

- Select the icon beside a profile to edit its [identity](../reference/language.md#agent-profile-identity). Choose an icon and write how it should work in **Personality**. **Done** keeps the edit in the draft. **Escape** cancels it. Choose **Default** and clear the text to reset both. **Review changes** and **Save** include the edit while it is open.
- Open a profile’s model to change it. **Latest version** holds the rules: **Default** leaves the choice to the CLI, and a family such as **Opus** moves to each new version your organization allows. **Fixed version** stays on one version until you change it, and takes an ID you type when the provider does not list it. **Effort** offers the levels of the model the rule stands for. The last line of the panel shows what is written in the file.
- Open **If it can't run** to choose who takes over, in order. Add other agent profiles or a model from any provider. **Another model** opens the models, with a search. Pick one to add it at the end of the list, at the [profile’s effort level](../reference/language.md#fallbacks-and-picks). From two on, the arrows of a row move it. They take over when a provider refuses the account, out of quota for example, and when a request is flagged. With an empty list, the run stops and waits for you, and on a flagged request Claude Code and Codex go on with a model they choose.
- **Add agent profile** asks for a name and a model. The **×** of a row removes a profile from this layer and asks first when another profile falls back to it.
- A row says when a newer version than its fixed one is out.

Under **Workflow roles**, choose **Add role assignment**. Enter the [role](../reference/language.md#workflow-roles-and-agent-profiles) that the workflow asks for, such as `reviewer`, and select an agent profile, such as `auditor`. In **Advanced YAML**, the same choice reads `assignments: { reviewer: auditor }`. **Reset** clears just this layer’s assignment.

Under **Permissions**, choose what a step does [when it needs something outside its plan](web.md#when-a-step-needs-something-outside-the-plan).

Under **Commands**, enter a script with its line breaks. Select an environment and add secret names only. To run a command as a guard, add its name under **Guards**. For a provider or local MCP server, enter the executable separately and use **Add argument** once for each argument, including arguments that contain spaces. A provider's override executable takes precedence over its CLI or ACP program.

### Edit workflows

Choose **Workflows** to search by name or description. **Recent** keeps the most recently opened definitions at the top of the catalog for this daemon. Choose **New workflow** to name a project draft if you have access. Choose **Open in Studio** to review the starting node and the save destination. A draft stays out of the launch list until the daemon lists the saved workflow.

Select a workflow to open it in **Workflow Studio**. Use **← Workflows** above the canvas to return to the catalog. The editor tab keeps unsaved changes. You can also use **Cmd+K** or **Ctrl+K** and select a workflow YAML file. Use the arrows to select a node. **F** toggles **Focus connections** to show just the selected node’s links. The layout and source stay in place. Press **C**, select another node and press **Enter** to link them or **Backspace** to disconnect them. Choose a dependency to reroute it.

Select a gate and press the number next to an option. Change its label, destination or limit. Choose **Apply** or press **Cmd+Enter** or **Ctrl+Enter**. Review the YAML, undo any unwanted change, then choose **Check** and **Save**. If a property is still open, apply or cancel it first. See [the same workflow in Studio](web.md#edit-a-workflow-in-studio).

Select an agent or task step to choose its role. A read-only agent can have several reviewers. With no node selected, the inspector shows the default role that other steps inherit. To see which profile a role selects, [preview the run](#choose-the-models-of-a-run). **Open Settings** takes you to the project’s agent profiles.

[Find a desktop build](../compatibility.md#platform-and-artifact-matrix) · [Connect a team server](server.md) · [Open the same run in a browser](web.md)
