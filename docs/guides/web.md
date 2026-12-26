# Web app and Workflow Studio

Open the browser workspace to see waiting decisions, follow live agent sessions, leave line-anchored review notes, and edit workflow YAML visually. The packaged `yunta` binary bundles the static web app directly.

```sh
yunta open
yunta open <run-id>
```

## Navigate the workspace

The first visit to an empty local Inbox offers three starting points. **Try an example** previews the file check and shows the commands to run it in a terminal. **My repository** leads to **New run**, which says what setup is missing. **Join a team** helps you check the connected identity and project. Reopen the guide with **Getting started**.

**Inbox** puts the current review first. Its progress strip follows the workflow. Choose **What changed** to inspect the patch or select an open finding. In a narrow window, the shortcuts and recent receipts follow the work.

The bottom bar opens **Inbox**, **Runs**, **Workflows**, **Delivery** and **More**. Choose **More → Health** for trends. When a decision or Studio fills the screen, **More** in the header holds the main destinations. On a wide screen, the header keeps all five sections visible, including **Health**.

Use **Workflows** to browse installed packs and local definitions, create a workflow or open a definition in Studio. Use **Runs** to follow executions and **Delivery** to manage the merge queue, requests and initiatives.

In **More → Settings**, expand **Connection and access** to check the account or **Appearance & preferences** to change the theme. Configuration stays separate by scope. **Knowledge** shows sources in the selected project and highlights the most recent open learning draft for a listed source.

Use the header to [create a workspace](workspace-and-knowledge.md), change its projects, or switch to another product. Choose **More → Workspace overview** (or **Overview** inside the workspace picker) to open the workspace hub for the active product:

- **Overview & Projects:** Inspect the linked organization, delegated workspace administrators, team project ownership (for visibility only; effective access comes from workspace grants), your effective project access (`read`, `run`, or `approve`), and installed workflows per project with links to Workflow Studio.
- **Knowledge & Members:** Review attached knowledge sources (with a link to **Knowledge** for search and learning proposals), delegated workspace administrators, and project grants for users, teams (`team:<id>`), and identity groups (`group:<name>`). Delegated workspace administrators update only members and Slack channels; they cannot elevate their own access, view or edit automations, or remove the workspace.
- **Operations & Automations:** View published operations with declared input/output contracts and operations shared by other workspaces. Unscoped server administrators and owners of the workspace's organization view and edit Slack, GitHub, and Jira [workspace automations](bridges.md#route-work-with-workspace-automations); automations stay hidden from delegated workspace administrators and regular members.
- **Organizations & Teams:** Open **Settings → Organization** (or **Organizations & teams** in the workspace picker) to manage [organizations and teams](organizations.md). Solo and local use does not require them. Unscoped server administrators create or remove organizations and assign registered projects. Saving the first organization or workspace activates workspace project grants server-wide while the server-wide signed policy stays in effect. Organization owners update their organization's name and owners and manage its teams and workspaces.
- **Inbox** counts decisions, unexpected stops and team requests that need your action in the selected workspace and project. Choose **Review request** to inspect the exact inputs and destination before accepting. Use **History** to check an earlier answer. Cases that need someone else's approval stay under **Waiting for an operator**. Choose **Getting started** for [local practice](../tutorial.md#practice-in-a-new-folder), an existing repository or a team connection. **New run** keeps a separate draft for each person, workspace and project.
- **Project switcher:** On multi-repository daemons, use the header selector to scope runs, workflows, settings, packs, merge queue, knowledge, and Health metrics to one project.
- **Delivery → Work items** Submit standalone or local-continuation requests (including declared operation inputs), open any work item's **History** drawer for revisions, linked runs, and delivery receipts, continue an existing request into a defined initiative, or run read-only **Diagnose request** before confirming any destination (diagnosis never starts a run automatically). Owning teams inspect requester-submitted operation inputs read-only in the **History** drawer and in the review dialog before choosing **Accept and run**.
- **Delivery → Initiatives** Define and validate multi-repository [initiatives](cluster-and-initiatives.md#published-operations-as-initiative-dag-stages) combining workflow and published operation stages, wire declared `${stages.<id>.outputs.<name>}` values into downstream inputs, start standalone or from an existing work item, and inspect stage deliveries and outputs.

## Edit settings

In **More → Settings**, choose **Project** for the repository, **Person** for your local machine, or **Organization** for policy ceilings. Use the arrow keys to move between scopes and Enter or Space to open one. Personal configuration is available through `yunta open` on the host. Saving requires administrator access. Changes under **Appearance & preferences** take effect immediately in this browser.

In **Fields**, pick a category or search for a setting, runner name, or model ID. **Inherited** means this scope uses another layer or the default. Choose **Inherit** or **Reset to inherited** to remove an override. Check **Effective** to see what the draft permits. A disabled option explains which restriction applies.

- In **Runners**, [choose the model of each runner](#choose-the-model-of-each-runner) and what takes over when it cannot run.
- In **Commands**, enter the command on one or more lines. Select available environment and secret names when the daemon lists them. Keep secret values out of the draft. For **Guards**, choose the names of configured commands.
- In **Limits**, check what zero means for each limit. Enter a whole number for a count. For timeouts and sizes, choose an amount and unit. Use **Advanced value** for a compound duration such as `1h 30m`.
- In **Workspace**, edit the branch and worktree templates. Sample values show how the names resolve. Only the templates go into the configuration.
- **Advanced YAML** and **Fields** share a draft. If the form cannot read your configuration, repair the source in **Advanced YAML**. If a field fails validation, use **Fix** to return to it or **Undo pending edits** to return to the last valid draft. Clearing a count keeps the field unfinished until you enter a value or reset it.

Choose **Validate** to check the draft. Open **Preview diff** to compare it with the file on disk, then choose **Save** or **Back to settings**. Nothing in the draft takes effect until you save. If the file changes on disk, compare your draft with the current file before reloading or confirming an overwrite.

### Choose the model of each runner

Under **Runners**, each row says what a runner uses, the version it stands for and what takes over **If it can't run**. A workflow asks for a runner by name, so this is where a project decides its models.

- Open the model of a runner to change it. **Latest version** holds the rules: **Default** leaves the choice to the CLI, and a family such as **Opus** moves to each new version your organization allows. **Fixed version** stays on one version until you change it, and takes an ID you type when the provider does not list it. **Effort** offers the levels of the model the rule stands for.
- Open **If it can't run** to choose who takes over, in order, when a provider refuses the account, out of quota for example, or a request it flags. Add another runner, or open **Another model** and pick a model of any provider: it takes the effort of the runner unless the [file](../reference/language.md#fallbacks-and-picks) says another. Each entry can be moved and removed. With an empty list, the run stops and waits for you, and on a flagged request Claude Code and Codex go on with a model they choose.
- **Add runner** asks for a name and a model. The bin of a row removes a runner of this layer, and asks first when another runner falls back to it.
- A row says when a newer version than its fixed one is out.

### Set the organization's limits

In **Organization**, choose the highest adoption level projects can use. Enter whole numbers for weighted tokens and daily spending in cents. A daily ceiling of zero blocks new runs. Choose **Remove daily spend ceiling** to lift it. Under **Allowed models**, choose **All**, **Some** or **None** for each provider. **Some** lists its versions, so a new one stays off until you check it ([how a policy names models](organizations.md#allow-models)). Review the policy before you choose **Save signed policy** and confirm activation.

## Start a run

Choose **New run** in the header or in **Runs**. Write what the run is for, then choose **Start run** or press **Cmd+Enter** (**Ctrl+Enter** on Windows and Linux). The title names the project the run works in and the branch it starts from. Choose either one to change it.

The buttons under the text hold the rest. Each one shows when there is something to choose:

- **Workflow** lists what is installed, what this project defines and your own. Type to find one. Some workflows ask for other values instead of a request, and their fields take its place. Text they do not ask for stays as a note for the agents.
- **Model** says the exact version the run starts with, such as `Opus 5.6 · High`. Open it to [choose another](#choose-the-models-of-a-run) for this run only.
- **Decisions** answers a gate before the run reaches it. With **Ask at every gate**, nothing passes without you. That includes the workflows the run calls, whose gates the list does not show.
- **Options** holds the values the workflow does not require. A value left at its default is not sent, so the workflow applies its own.

The line under the box says what the run does and when it asks you. The steps below it show the same path, and **Details** lists the paths it writes, the protected ones and the repository. A warning under the steps does not stop the run. It says, for example, that the provider of a model in use ran out of quota in the last hour. The start checks again, and the page of the run says any warning this screen had not shown. Until you write, **Start from a recent run** offers the request and workflow of an earlier one.

- **Start run** waits for no check. When a value is missing, the screen names it and moves you to its field.
- When a model, or one it falls back to, cannot launch on this machine, or a step names a runner your configuration does not declare, a notice says why and offers a model that can. After you fix the provider, choose **Check again**. A warning beside a model describes a past refusal and cannot confirm the current balance. In **Providers**, administrators use **Probe** to check a provider's setup and **Test with one turn** to send it one paid turn.
- When a notice takes you to Settings, Providers or Workflow Studio, the request waits as you left it. Choose **Recheck and continue** to return to it, or **Discard setup** to drop it.
- The run's page opens as soon as the daemon accepts the request, with a box to write to its agent.
- While the app stays open, leaving the screen keeps the text and what you chose for each workflow. A start clears the text and the choices for its workflow. Without run access, the text stays and a notice says what is missing.

### Choose the models of a run

Open **Model** under the text. Each provider lists the newest version of each family, and **older versions** opens the rest. Type in **Search models** to find one by its name, its ID or its provider. Under the list, **Effort** offers the levels that model has. **Model default is Medium** goes back to the level the model comes with.

- When the steps use different runners, the panel starts with **All steps** and a row for each runner, with the steps that share it. Open **All steps** to pick one model for the whole run, or a row to change only its steps. **Choose by step** splits a row that covers several steps.
- Reviewers that must differ keep their own rows, even when their runner also works in other steps. A model another reviewer uses cannot be picked for them.
- A provider that cannot start says why under its name, such as **Not signed in**, and its models cannot be picked. The last line of a provider counts the models your organization does not allow, and a search finds each one with that reason.
- **Ran out of quota** beside a provider describes a past refusal, and its models can still be picked. The warning under the box says which steps would go on with another model and where the run would stop.
- **Workflow default** marks what the workflow runs without a choice. **Back to the defaults** undoes every choice.
- With the keyboard, **↑** and **↓** pick a model, **←** and **→** its effort, **/** goes to the search and **Enter** closes the panel.
- The last line says when the lists were checked. Opening the panel asks again for an old list, and **Look for new models** asks every CLI now.

## Follow a run

In **Runs**, choose **Running** for work in progress or **History** for completed and closed runs. Filter by workflow, step, run ID or work item. Open a run and choose **Runs** to return to the same filters and row. Expand **Repository and permissions** to inspect the target.

A run with an active agent opens in **Live**. A pending review takes priority. **Steps** focuses the current visit, including the attempt and exit code for a failure. **Show map** reveals the alternatives. Open **Events** on a step for the recorded history. Use the arrow keys, Home and End to move between views.

In **Live**, the control at the top says which conversation you read and write to, with the runner, the step and the visit of its agent. The model that answers is beside it. The sessions that take over from one another are one conversation, so your message goes to whichever is at work and your draft stays. Each conversation keeps its own draft while you switch. You can write the next message while the first waits for a response. **Accepted by Yunta** confirms that Yunta accepts your request. Check the conversation for the agent’s reply. Scroll up to pause automatic following. **Interrupt turn** asks the agent to end its turn and keeps the run open.

Every answer says which model wrote it. When another model goes on, because a provider refused the request or the account, or because the CLI moved by itself, the conversation shows the change where it happens: `Opus 5.6 → Opus 4.8`, with the reason beside it. A dashed line runs along what the other model does, and stops where yours is back. Open the change to read what happened. **Choose who takes over** in it opens the list of that runner in Settings, for the next time. Go back in the browser to return to the same place of the conversation.

Open a tool in **Live** to inspect the command, arguments, exit code and result the provider shares. The row updates in place and shows elapsed time when available. **Incomplete** means the final status is unknown. Select a group to expand consecutive calls or collapse them while keeping the error count visible. Three or more successful calls fold automatically unless you open a tool. Previews are redacted, length-limited and available only in recent activity. A tool error can be recoverable. Follow the agent’s reply and check **Steps** for the run outcome.

A finished run can have an unverified receipt. Choose **Receipt** to check the recorded evidence and download it. A mismatch can also indicate a difference in event formats. Keep the original and copy the diagnostic for the project owner. If the check is unavailable, reconnect and try again.

## Review changes in Decision Desk

Decision Desk keeps the workflow stage above the review. Use the section buttons to switch between the plan, changed files, proof, findings, questions and notes as they become available. **Places** opens the full index. On wide screens the right panel keeps the question, open findings and consequences beside the evidence. In a narrow window the decision controls stay at the bottom.

![Decision Desk displays changed files, inline line-anchored review notes, and the pinned Approve and Adjust decision bar.](../assets/decision.png)

1. Open **Changes** or select a file under **Places** and tap a line number. To select a range, choose **Extend selection** and tap the other line. A keyboard also supports **Shift+click**.
2. Write concrete revision feedback—for example, *“Cap backoff at 30 seconds and cover attempt 64 overflow.”*—and choose **Keep note**. Saving a note keeps the decision open.
3. Inspect each option's destination before clicking (here, **Adjust** routes to `revise` while **Approve** continues to `ship`).
4. Review the confirmation sheet and confirm. If another actor resolves or updates the decision while you read, reload to inspect the live revision.

When a decision asks an owning team to authorize a published operation, **The change** and the confirmation sheet display the requester-submitted operation inputs read-only with control characters escaped.

Use **Copy link** to share a deep link preserving `?place=` and `?lines=` (recipients still authenticate with their own permissions).

Signing pauses if the browser loses its connection. After you reconnect, review any changes before confirming. If another person replies first, the decision shows their recorded choice.

Inbox offers **Resume private note** when you leave a draft on a passage. It restores the passage and selection in the same tab. Signing sends your answers. Any unsent notes stay private under **Private notes** in the closed decision. You can copy the text or discard each note.

In **Runs**, confirm the run and revision before you stop or resume it. If the connection drops, wait for the run list to refresh. If another client changes the run, close the dialog and review the new state before you try again. A budget grant increases the chosen limit. Resume a stopped run separately.

## Handle a failure during a review

1. Choose **Review failures** when a different run needs help. The alert leaves your current editor open.
2. Check the project, workflow, step, attempts and exit code. If details are missing, refresh them before you confirm.
3. **Retry step** uses the same base. **Stop run** ends this attempt. To check a new commit, stop the run, commit the fix and choose **Prepare correction**.
4. Check the request and choose **Start run**. The original workspace, project and workflow stay fixed even when you open the run from another project. A correction gets a new work item. If the repository or workspace changes, start a separate run. The correction's page opens when it starts. Choose **Verify receipt** there when it finishes. **Delivery → Work items → History** links the correction to its source and shows delivery checks by commit.
5. Choose **Resume private note** in **Inbox** to return to the open review and its text selection. Before the correction starts, **Back to my work** does the same.

**Start run** reads the commit first. If it is still the original one, nothing starts. Commit your fix and choose **Start run** again. Choose **Repeat on the same commit** only when you intend to test the same base.

[Practice with a missing file](../tutorial.md#recover-from-a-failed-command)

### Go on with another model

When a session cannot go on, because its account is out of quota or its provider refuses the model, the run waits and keeps what is done. Its page names the step, the model it used and what refused it. A run you stop in the middle of a session offers the same.

1. Check the model beside **Continue**. Yunta suggests one that can start, from another provider when the account ran out.
2. Open it to pick another model or effort. **Was in use** marks the one the run stopped with.
3. Choose **Continue**. The model applies from this step on, in this run. Steps that are done keep what they ran.

To go on with the same model instead, choose the button beside it: **Retry** when the step failed, **Resume** when the stop cut its work. A failure decision offers the model and **Continue** under its options.

## Compare periods in Health

Choose a project and period. Open a contributing run and use the browser Back button to return to the report, workflow and selected row. Health compares runs that start in adjacent periods of equal length. Each boundary belongs to the later period. Dates label the ends of rolling 24-hour intervals in UTC. Project metrics cover all accessible workspaces. Opening a project in **Runs** keeps it filtered to the selected workspace.

Choose a workflow and select a metric to chart it. In **Volume**, switch between daily and weekly counts for longer periods. Use the arrow keys on the chart or choose **Table**, then open a date to inspect the runs behind the value. **Previous period** toggles the comparison. **Needs intervention** narrows the list to waiting and stopped runs.

Delivery rate and median duration use finished runs. The daemon reports median duration for a whole project period. Rework counts runs that visit a step more than once. Cost trends use $3 per million weighted tokens and include every start in the cost per delivery. **System snapshot** shows the daemon’s totals and pricing for all workflows, along with safety and flaky test data. Retention, permissions and missing run details can limit trends. A change in pricing basis can prevent a comparison of the daemon’s cost figures.

## Failure and cap decisions

A failure or cap decision reads in the engine's words, the same as `yunta decide <run-id>` prints them. **The change** shows the question and, when your configuration changed since the run started, what changed:

```text
Claude Code ran out of quota
The builder step was using Opus 5.6, and builder has no fallback. Wait and retry, or go on with another model.

Your .yunta/config.yaml changed since this run started:
  runners.builder  Latest Opus on Claude Code -> GPT 6.3 Astra on Codex
```

Each option's button carries the engine's label, such as **apply the new runner from here…**, and the confirmation and its **Sign** button say the same words. Once the decision is resolved, the page names the option it recorded by the same label. An option the decision withholds shows why beside its label.

- The page reads an open decision again when the browser window regains focus. Edit your configuration in another window, come back, and the change shows without a reload. Choosing an option the decision withholds, such as `rebind` before anything changed, reads the decision again; if the fresh decision offers it, the confirmation opens. If a fresh read shows a different configuration change, or changes the option you are confirming, the confirmation closes and you choose again from what the page now shows. A note you typed stays.
- A cap decision's `grant` opens with the proposed amount in its field, such as `7m 30s` under **grant this node 7m 30s more**. Sign to grant it, or replace it with another amount in the same notation as `yunta grant` takes. An empty field grants the proposal. The amount belongs to the grant's confirmation: choose **Back** and open **Stop**, and its note field holds only what you wrote there.
- When the engine refuses your answer, such as an amount it cannot read or a runner the organization forbids, its words show under the field, your text stays in the field and the decision stays open.
- After `rebind`, the page says what the engine applied, which is what your configuration gave when you signed: `applied runners.builder  Latest Opus on Claude Code -> GPT 6.3 Astra on Codex`. After `grant`, it says what the engine granted: `granted node sort 7m 30s more of wall time`.

To raise a stopped run's cap without a decision, choose **Grant cap…** on its row under **Runs**. Pick any cap, and for a cap a node holds pick a node of the run or leave **the whole run**; the token budget is the run's alone, so it asks for no node. Type the amount in the cap's notation, such as `10m` or `20,000`. The engine's refusal shows under the field, and after a grant the page shows the engine's answer beside the run's short id, such as `granted node sort 10m more of wall time`, until you open the dialog again or leave the page.

## Edit a workflow in Studio

Open the workflow from a run to inspect its trace. Studio selects the step that needs attention when the current definition contains it. If you choose a step or the workflow overview while the trace loads, Studio keeps your choice. Subsequent updates leave your selection in place.

In **Workflows**, search by name or description and filter by source. Select a workflow to preview its map or YAML, then choose **Open in Studio**. Choose **← Workflows** to return to the catalog with your search and selection. **Recent** shows up to eight definitions you open in the current workspace and project while they remain in the local cache. Press **Cmd+K** or **Ctrl+K** and search for a workflow name to open it directly. Check the source beside the name when a personal and a project copy coexist.

**Workspace → Projects** opens the selected project's copy. Pack workflows and projects with read access open read-only. Within a workspace the save menu offers projects where you have run access. If access changes during editing, your unsaved work stays in the tab.

![Workflow Studio shows the workflow graph, standby revision branch and inspector.](../assets/studio.png)

- Select a step on the canvas or in the node menu. Gray edges show `after` ordering. Blue branches show revision routes to standby steps. Turn on **Focus connections** and choose **Fit related** to frame the step and its neighbors. Open the link count to follow a connection. **Canvas only** and **Expand inspector** give either pane more space.
- Use **Add node** to insert a step. In **Properties**, choose **Runs after** or **Runs before**, select another step and choose **Connect**. Edit gate options and failure routes on the same panel.
- In an agent's **Properties**, **Runner** lists the runners of the project with what each one uses, and **Workflow default** leaves the choice to the workflow's **Default runner**. A workflow names a runner and never a model, so each project runs it with its own models. A step that does not write can take several **Reviewers**. A runner the project does not declare stays marked until you choose one or declare it.
- **Apply** writes a pending field to the draft. **Cancel** drops that edit. Switch to **YAML** for direct edits. Both views share undo and redo. Canvas edits preserve comments and key ordering.
- **Changes** compares the draft with the last load or save. **Download YAML** keeps a local copy of the applied draft. When you leave with unsaved edits, choose **Cancel** to stay in Studio or **Discard and leave** to drop them. If the saved revision changes, download your work before reloading and reconciling the two copies.
- Studio checks the workflow in the browser using `yunta-domain-wasm` and confirms with the daemon before showing **Valid**. **Trace** overlays a matching run on the graph and links to its details.

[Write a workflow from scratch](writing-workflows.md) · [Share a workflow pack](writing-packs.md)

## Where to go next in the UI

| Goal | Destination |
| --- | --- |
| Check rework, waiting runs, and spend | [Health](metrics-rag-and-learning.md) |
| Inspect sources or review learning proposals | [Knowledge](knowledge-sources.md) or [Learning](learning.md) |
| Edit project settings or apply migrations | [Settings](configure.md) or [Daemon](recovery.md) |
| Inspect providers, gateway status, or installed packs | **More → Providers** for the models of each provider, when they were checked, gateway origin, access class and policy state, or **More → Packs** for installed packs |
| Follow queued PRs or multi-repo rollouts | **Delivery → Merge Queue** or **Delivery → Initiatives** |

## Local loopback access and troubleshooting

`yunta open` mints a single-use login URL over the local Unix socket, starts a loopback HTTP listener, exchanges the token for an `HttpOnly` session cookie, strips the token from the URL, streams live updates over WebSocket, and closes after 10 minutes without browser connections.

> [!NOTE]
> Treat the initial `yunta open` URL as a short-lived credential. Pass `YUNTA_NO_BROWSER=1` or `--json` for headless sessions. In a source checkout, run `cargo xtask web` (or set `YUNTA_WEB_DIST`) if a development binary reports a missing bundle.

[Connect a remote server](server.md) · [Use the terminal UI](tui.md) · [Use the desktop app](desktop.md)
