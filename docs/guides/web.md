# Web app and Workflow Studio

Open the browser workspace to follow a run, answer what it asks, ask about it, and edit workflows visually. The packaged `yunta` binary bundles the static web app directly.

```sh
yunta open
yunta open <run-id>
```

## Navigate the workspace

The first visit to an empty local Inbox offers three starting points. **Try an example** previews the file check and shows the commands to run it in a terminal. **My repository** leads to **New run**, which says what setup is missing. **Join a team** helps you check the connected identity and project. Reopen the guide with **Getting started**.

**Inbox** puts the current review first. Its progress strip follows the workflow. Choose **What changed** to inspect the patch or select an open finding. In a narrow window, the shortcuts and recent receipts follow the work.

The bottom bar opens **Inbox**, **Runs**, **Workflows**, **Delivery** and **More**. Choose **More → Health** for trends. When a run or Studio fills the screen, **More** in the header holds the main destinations. On a wide screen, the header keeps all five sections visible, including **Health**. In a short window, a run hides the navigation bars to keep the history and decision controls in view. Use the back arrow beside the run title to leave.

Use **Workflows** to browse installed packs and local definitions, create a workflow or open a definition in Studio. Use **Runs** to follow executions and **Delivery** to manage the merge queue, requests and initiatives.

In **More → Settings**, choose **Connection & access** to check the account or **Appearance** to change the theme. On a small screen, the **Settings** button opens the section list. **Knowledge** shows sources in the selected project and highlights the most recent open learning draft for a listed source.

Use the header to [create a workspace](workspace-and-knowledge.md), change its projects, or switch to another product. Choose **More → Workspace overview** (or **Overview** inside the workspace picker) to open the workspace hub for the active product:

- **Overview & Projects:** Inspect the linked organization, delegated workspace administrators, team project ownership (for visibility only; effective access comes from workspace grants), your effective project access (`read`, `run`, or `approve`), and installed workflows per project with links to Workflow Studio.
- **Knowledge & Members:** Review attached knowledge sources (with a link to **Knowledge** for search and learning proposals), delegated workspace administrators, and project grants for users, teams (`team:<id>`), and identity groups (`group:<name>`). Delegated workspace administrators update only members and defaults; they cannot elevate their own access, view or edit the rules that start work, or remove the workspace.
- **Operations & Automations:** View published operations with declared input/output contracts and operations shared by other workspaces. Unscoped server administrators and owners of the workspace's organization view and edit [workspace automations](bridges.md#route-work-with-workspace-automations), with the labels and facts of each bridge the server knows; automations stay hidden from delegated workspace administrators and regular members.
- **Organizations & Teams** appear in **Settings → Organization** when you manage an existing organization. To create the first one as a server administrator, open the workspace picker and choose **Create organization**. [Saving the first organization or workspace](organizations.md#organizations-teams-and-delegated-workspace-administration) activates workspace access checks across the server. Solo use requires neither. Owners manage their organization’s name, owners, teams and workspaces. Server administrators assign registered projects.
- **Integrations** in **Settings** gives you [Connectors](bridges.md#install-a-connector-in-settings) for apps and [Linked accounts](bridges.md#link-the-accounts-of-people) for the people who use them. The program runs on the host. Each connected account belongs to the selected scope. Administrators set [connector policy](connector-administration.md#control-and-audit-access) under **Settings → Server policy**.
- **Inbox** counts decisions, unexpected stops and team requests that need your action in the selected workspace and project, and says beside the total how many of them failed. A run that a person stopped stands apart. Choose **Review request** to inspect the exact inputs and destination before accepting. Use **History** to check an earlier answer. Cases that need someone else's approval stay under **Waiting for an operator**. Choose **Getting started** for [local practice](../tutorial.md#practice-in-a-new-folder), an existing repository or a team connection. **New run** keeps a separate draft for each person, workspace and project.
- **Switch project** opens a searchable list in the header. Each project points to a checkout on the computer running Yunta. A workspace groups projects and controls access. The same project can appear in several workspaces. Choose the project in the workspace you want to use.
- **Add project** shows how to register a checkout. For example, run `yunta project add shop /srv/shop` on the server, choose **Refresh** and select **shop**. A remote session uses the checkout on the server.
- **Delivery → Work items** Submit standalone or local-continuation requests (including declared operation inputs), open any work item's **History** drawer for revisions, linked runs, and delivery receipts, continue an existing request into a defined initiative, or run read-only **Diagnose request** before confirming any destination (diagnosis never starts a run automatically). Owning teams inspect requester-submitted operation inputs read-only in the **History** drawer and in the review dialog before choosing **Accept and run**.
- **Delivery → Initiatives** Define and validate multi-repository [initiatives](cluster-and-initiatives.md#published-operations-as-initiative-dag-stages) combining workflow and published operation stages, wire declared `${stages.<id>.outputs.<name>}` values into downstream inputs, start standalone or from an existing work item, and inspect stage deliveries and outputs.

## Edit settings

Open **More → Settings**. Choose **Personal**, **Server** or an organization once. **Agents** and **Delivery** use that choice across pages. Check the scope above the fields before saving. A change for Acme applies to its projects, including any you add. The server default covers projects outside organizations.

Open **Projects** and choose a checkout to see its settings or make an exception. Changing settings here leaves the project in your work area alone. If several project names point to the same checkout, they share its configuration file. Review the names before saving. A link to a project that changes owners asks you to open its current settings.

In the project's **General** section, use **Incoming requests** to choose [repositories and issue trackers](bridges.md#install-a-connector-in-settings) that can send work here. **Connect an account** opens **Connectors** for the same owner. You can also reach the project from the **Projects** tab in a workspace.

In **Delivery**, [choose the pull request provider](../reference/cli-and-config.md#select-a-pull-request-connector) and set Git and merge defaults. **Manage project access** takes you to **Projects**. Open a project, check its detected repository and confirm the account under **Pull requests**. A matching account alone never enables publication.

**This computer** opens private settings for a local administrator. **Appearance** changes immediately in this browser.

Search for a setting, agent profile, role or model ID. Tabs keep your draft as you move between sections. On a narrow screen, use the section menu. Press **Escape** to clear the search. If you leave with edits, you can cancel and keep working.

A switch shows the value that applies. The checkbox names its source when one is available. When **Use Acme’s setting** or **Use default** is checked, the switch follows that value and stays locked. Clear the box to keep the current value here, then change it if needed. Check the box again to follow changes to the default. For other fields, use the reset action beside the value. A disabled choice explains which restriction applies.

- In **Settings → Agents**, [choose agent profiles and assign workflow roles](#choose-agent-profiles-and-assign-workflow-roles).
- In **Commands**, enter the command on one or more lines. Select available environment and secret names when the daemon lists them. Keep secret values out of the draft. For **Guards**, choose the names of configured commands.
- In **Limits**, the first lines say what a run, a session and the side chat may use, and what a plan leaves for what comes after it. Each has a cost and tokens, and an empty field is no limit ([how limits work](costs-and-limits.md#set-a-limit)). For the others, check what zero means and enter a whole number for a count. For timeouts and sizes, choose an amount and unit. Use **Advanced value** for a compound duration such as `1h 30m`.
- In a project's **Environment** section, open **Branches and worktrees** to edit naming templates. Sample values show how the names resolve. Only the templates go into the configuration.
- Each project's **YAML** and **Fields** views share a draft. If the form cannot read your configuration, repair the source in **YAML**. If a field fails validation, use **Fix** to return to it or **Undo pending edits** to return to the last valid draft. Clearing a count keeps the field unfinished until you enter a value or reset it.

Yunta checks your draft as you edit. **Save** checks it again before writing anything. If a value needs attention, correct it in the same draft. **Review changes** shows the settings you edit and the items you add or remove. Choose **Show YAML changes** for the exact lines. If you edit YAML directly, the comparison opens on those lines. If someone else edits the file, choose **Review conflict** before reloading or confirming an overwrite.

### Choose agent profiles and assign workflow roles

Open **Settings → Agents** to reuse profiles and role assignments across the selected owner's projects. For an exception, open **Settings → Projects**, choose the checkout and select **Agents**.

**Side chat** controls questions about a run. To set how Yunta starts a custom provider, open **Providers** in the project's **Agents** section or on **This computer**.

Under **Agent profiles**, each row shows a profile’s model rule, the current version and what takes over **If it can't run**.

- Select a profile’s name or icon to edit its [identity](../reference/language.md#agent-profile-identity). Choose an icon with the arrow keys and describe how the agent should work in **Personality**. **Done** keeps your changes in the draft. **Cancel** or **Escape** discards this edit. To reset the identity, select **Use default** and clear the text. Save the draft to apply it.
- Open a profile’s model to change it. **Latest version** holds the rules: **Default** leaves the choice to the CLI, and a family such as **Opus** moves to each new version your organization allows. **Fixed version** stays on one version until you change it, and takes an ID you type when the provider does not list it. **Effort** offers the levels of the model the rule stands for.
- Open **If it can't run** to choose who takes over, in order, when a provider refuses the account, out of quota for example, or a request it flags. Add another profile or open **Another model** and pick a model from any provider. It uses the profile’s effort when available unless the [file](../reference/language.md#fallbacks-and-picks) specifies another level. Each entry can be moved and removed. With an empty list, the run stops and waits for you, and on a flagged request Claude Code and Codex go on with a model they choose.
- **Add agent profile** asks for a name and a model. The bin of a row removes a profile from this layer and asks first when another profile falls back to it.
- A row says when a newer version than its fixed one is out.

Under **Workflow roles**, choose **Assign role**. Enter the name the workflow asks for, such as `reviewer`, select an **Agent profile** such as `auditor`, then choose **Add assignment**. To make a project exception, select another profile on that role's row in the project. **Reset** removes the assignment here. Review the scope and save.

The row shows where each assignment comes from. Without an assignment, a role uses its [workflow default or a profile with the same name](../reference/language.md#workflow-roles-and-agent-profiles). If a profile is unavailable, repair the assignment or reset it before starting work.

### Set the organization's limits

In **Settings → Server policy**, choose the highest adoption level projects can use. Under **Limits**, write what each run, each day and each month of a project may use, as a cost, tokens, or both. An empty field is no limit. The bar shows the project closest to it ([what happens at the limit](organizations.md#limit-what-projects-spend)). Under **Allowed models**, choose **All**, **Some** or **None** for each provider. **Some** lists its versions, so a new one stays off until you check it ([how a policy names models](organizations.md#allow-models)). Review the policy before you choose **Save signed policy** and confirm activation.

## Start a run

Choose **New run** in the header or in **Runs**. Select the project name in the title to search your checkouts. The current folder gives you a starting point. Switching projects loads the target's branches, workflows and draft. To register a project as an administrator, choose **Add project** and enter the absolute path of an existing Git checkout on the computer running Yunta. Choose the branch in the title, describe the work and select **Start run** or press **Cmd+Enter** (**Ctrl+Enter** on Windows and Linux).

The buttons under the text hold the rest. Each one shows when there is something to choose:

- **Workflow** lists what is installed, what this project defines and your own. Type to find one. Some workflows ask for other values instead of a request, and their fields take its place. Text they do not ask for stays as a note for the agents.
- **Model** says the exact version the run starts with, such as `Opus 5.6 · High`. Open it to [choose another](#choose-the-models-of-a-run) for this run only.
- **Decisions** answers a gate before the run reaches it. With **Ask at every gate**, nothing passes without you. That includes the workflows the run calls, whose gates the list does not show.
- **Options** holds the values the workflow does not require. A value left at its default is not sent, so the workflow applies its own.
- The button beside **Start run** shows the current limit or **No limit**. Open it to set a cost, a token limit, or both. You can also see what recent runs of the workflow used. Once the run starts, the thread shows usage in the same place. [How limits work](costs-and-limits.md#set-a-limit)

The line under the box says what the run does and when it asks you. The steps below it show the same path, and **Details** lists the paths it writes, the protected ones and the repository. A warning under the steps does not stop the run. It says, for example, that the provider of a model in use ran out of quota in the last hour, or how much of your plan is used when it is 80% or more. The start checks again, and the page of the run says any warning this screen had not shown. Until you write, **Start from a recent run** offers the request and workflow of an earlier one.

- **Start run** waits for no check. When a value is missing, the screen names it and moves you to its field.
- When a model or one of its fallbacks cannot launch on this machine, a notice says why and offers a model that can. After you fix the provider, choose **Check again**. A warning beside a model describes a past refusal and cannot confirm the current balance. In **Providers**, administrators use **Probe** to check a provider's setup and **Test with one turn** to send it one paid turn.
- If a role lacks an agent profile or its assignment is invalid, choose **Open agent settings** to [fix the assignment](#choose-agent-profiles-and-assign-workflow-roles). If both layers need attention, choose **Open project agent settings** or **Open personal agent settings**.
- When a notice takes you to Settings, Providers or Workflow Studio, the request waits as you left it. Choose **Recheck and continue** to return to it, or **Discard setup** to drop it.
- The run opens as soon as the daemon accepts it. If confirmation never arrives, check **Runs** first. **Try again** on the same draft lets the daemon return the run it already started. Editing the request or restarting the daemon can start a second run on retry.
- While the app stays open, leaving the screen keeps the text and what you chose for each workflow. A start clears the text and the choices for its workflow. Without run access, the text stays and a notice says what is missing.

### Choose the models of a run

Open **Model** under the text. Each provider lists the newest version of each family, and **older versions** opens the rest. Type in **Search models** to find one by its name, its ID or its provider. Under the list, **Effort** offers the levels that model has. **Model default is Medium** goes back to the level the model comes with.

- When the steps use different roles, the panel shows **All steps** and a row for each role. Two roles that share an agent profile still have separate rows. Open **All steps** to pick one model for the whole run, or a row to change only its steps. **Choose by step** splits a row that covers several steps.
- Reviewers that must differ keep their own rows, even if other steps use the same role. Choose a different model or provider for each, as the workflow requires.
- A provider that cannot start says why under its name, such as **Not signed in**, and its models cannot be picked. The last line of a provider counts the models your organization does not allow, and a search finds each one with that reason.
- **Ran out of quota** beside a provider describes a past refusal, and its models can still be picked. The warning under the box says which steps would go on with another model and where the run would stop.
- **Workflow default** marks what the workflow runs without a choice. **Back to the defaults** undoes every choice.
- With the keyboard, **↑** and **↓** pick a model, **←** and **→** its effort, **/** goes to the search and **Enter** closes the panel.
- The last line says when the lists were checked. Opening the panel asks again for an old list, and **Look for new models** asks every CLI now.

## Follow a run

In **Runs**, choose **Running** for work in progress or **History** for completed and closed runs. Filter by workflow, step, run ID or work item, then open a run. The arrow beside its title returns to the same filters and row.

A run reads as one thread. Your request comes first, and each step is a row under it. The step at work is open and shows what its agent says and the commands it runs. A step that failed is open too. Press any other row to open it.

![A run waiting at its plan: the steps under the title, the plan with what it brings, its picture and its four facts, and the box with what your yes starts, the two answers and where each one leads.](../assets/decision.png)

- The line under the title says what the run is doing and whether it needs you. When it waits for a day, it says when it goes on, in your time. Press a step in the line below it to go to its row.
- The thread opens at the question, the failure or the outcome when there is one, and at the last line when there is none. While you read above, nothing moves and nothing closes. A button such as **2 new** counts what arrived below and takes you to the last line. So does a message or an answer you send.
- Usage stays beside the actions at the bottom of the message box, even when you confirm a decision. The total includes work in progress as the provider reports it. A ring fills as the run approaches its limit. If the run has no limit or ends, **Used** shows the total. Press the amount to see usage by model, work in progress, your plans, and **Raise the limit**. Each step shows its cost beside its time.
- Press a step of the plan, a file or a finding to open it beside the thread, or over it in a narrow window.
- Open a tool to read its command, output and exit code. Long output is cut, and secrets that Yunta knows are hidden. **Incomplete** means that nobody recorded how the tool ended.
- When a tool fails, the agent can still recover. The row of the step says how the step ended.

The words of the agents stay with the run, so an earlier visit to a step still opens after you restart Yunta.

### What each sign means

Every run, step of the workflow, step of a plan and check has one sign for how it stands. The sign is the same in the line of steps, the thread, the plan, the lists, the map and the counts. A solid sign waits for a person's answer, and every other sign is an outline.

| Sign | State |
| --- | --- |
| Solid **?** | It **needs you**. When you cannot answer it, it is **waiting for an approver**. |
| Solid **✕** | It **failed**, and somebody must say how to go on. |
| **✕** in a ring | It **failed**, and nobody is asked: the run takes care of it, or it is over. |
| An arc that turns | It is **running**. |
| **■** in a ring | It **stopped** before its work was done. |
| Dashed ring | It has **not started**. |
| **−** in a ring | It is **not needed** in this run. |
| **✓** in a ring | It is **done**. |

Two more signs belong to a visit that is over. **←** says that a decision sent its work back. **?** in a ring says that its agent asked something and the next visit has the answer.

- A step that has not started shows the icon of its kind in the line of steps, such as the diamond of a gate.
- A step of a plan shows its number until it ends, and then its sign. The arc turns around the number while somebody works on it, and the number is on a solid ground while the step needs you.
- A count says its total first and then only what is wrong or waits: **7 tools · ✕ 1 failed**. The steps of a plan and the checks fill up instead: **✓ 2/3** says that two of three are done. Point at a count, reach it with **Tab** or tap it to read every part.
- What goes on now has color. What is over is grey, such as a check that failed before a repair.

### When a run comes back to a step

An arrow and a number beside the name of a step, such as **↻ 4**, say that the run had to come back to it: an earlier visit failed, or a decision sent the work back. The number counts every visit to the step. Point at it, reach it with **Tab** or tap it to read how they ended, as in **Visited 4 times: failed 3 times, then done**. A step that ran again for another reason, such as an answered question, has no number.

Open the row of the step and press that line to list the earlier visits, with the repair that followed each one. Each opens what it printed or what its agent said. When somebody answered in between, the earlier rows stay in their place in the thread, closed and grey. A visit that comes while you read above the last line has a row of its own, so nothing you read moves. The rows join again once you are back there and the run goes on.

`limits.visits` counts the visits to all the steps of the run. [Grant more](#answer-a-failure-or-a-limit) when the run reaches it.

### Read a plan

A plan is one card in the thread, in the order a person asks about it. The card is the same on the web, in Desktop and in the terminal, and `yunta read <run-id> --plan` and your assistant say it in the same words.

1. What is true when it is done, and why, with what the agent read to say so.
2. A picture of the change, such as the words before and after, the screens, the days or a route.
3. Four facts: how long it takes, what it costs, what it touches and how far it can be undone.
4. **Look at this first**, with what only you can weigh and the tests from before the run that the plan changes.
5. What changes, how it works, the steps, what was chosen for you, what could go wrong and the limits. A part with nothing to say is not there.

- Press a step to read what it does, the lines it changes and how it is checked. A link in the card opens the step, the choice or the evidence it names.
- The bars beside the steps say when each one happens. Bars that start together are built at the same time. A dark bar decides when the plan ends, a light one has time to spare, and a diamond is a moment that needs you.
- **Time and cost** come from the last 20 runs of the same workflow that built their plan, from the third one on. Until then the agent estimates them, and they say **estimated**. A plan with dates always keeps the ones its author gave. They inform you, and nothing stops when they pass. A plan that spends money on something, such as a trip, says that cost, and what its agents cost beside it.
- **Touches** opens the list of every file and place the plan names, with the step that goes there. Once the plan is built, the list says what came of each file: added, changed, removed or not changed.
- **Undo** says how far there is a way back. A line across the steps marks where going back starts to cost something or stops being possible. You are asked right before the first step that cannot be undone.
- **Limits** says what stays the same, what was left out and what nobody checked.

Write what you want to change and choose **Request changes**. Review your note and choose **Request changes** again to send it. If the workflow offers several ways to send the plan back, each keeps its own name. The next plan opens with **What your note changed**. The old words stay beside the new ones, struck through.

While its steps are built, the card is **Plan in progress**, with how many are done beside its title, and shows where each one is. When they are done it stays as the receipt. It opens with **What differs from the plan you approved**, when something does, and compares the time and the cost with the ones it had planned. If the run ends before, the card is **Plan stopped** and says which steps stopped and which ones did not start.

### When a step needs something outside the plan

A step works on its own. When it needs a file its plan does not name, it takes it, goes on and says so. The file stands under the step, and in **What differs from the plan you approved**, with the reason the step gave and a link to the change. A test that was there before the run comes first, with what it expected, what it expects now and what the review thinks of it. When the run asks whether to deliver, it says how many of these files there are, and the text of the pull request lists them.

You can be asked first instead. **More → Settings › Permissions** has the same four options for you and for the project. An organization can set its own in [its layer](../reference/cli-and-config.md#configuration-layers-and-merge-order), and the strictest one wins. When you approve a plan, press the underlined words in the box, such as **on its own**, to choose one for that plan alone.

| Option | What a step does |
| --- | --- |
| **Go on and say so** | Takes the file and tells you. Yunta comes with this one. |
| **Ask first in some cases** | Asks before it touches the places you list, or once it is past the number of files you give. It goes on in the rest. |
| **Always ask first** | Waits for your answer, except in the places you list. Steps that do not depend on it go on. |
| **Stay inside the plan** | Does without the file and says so. |

The question says which file, why, and which steps go on meanwhile. Choose **Allow it**, **Allow all in this run** or **Do without it**. What you write with the answer goes to that step.

Whatever you pick, no step can change the proofs of the plan or what your project lists in `judges`, and a person decides what cannot be undone. A step also asks you for one of the [settings of your tools](../explanation/security-and-sessions.md#the-settings-of-your-tools), such as `.vscode` or `.claude`, unless a place you list says its name or the step has to stay inside the plan.

### When the plan needs a person

A plan can have a step you decide, a step somebody else does, or a day to wait for. Before you approve it, the box names the steps that will ask you something. The run does everything else in the meantime.

- **A step that asks first** opens a question with what happens when you say yes. Choose **Leave it out** to go on without it. The steps that wait for it are left out too, and the question names them.
- **A step somebody else does** asks whether it is done. No answer means not yet.
- **A day to wait for** needs nobody. The run says until when it waits, and goes on by itself when the day comes, also if the daemon was closed.

### When another model answers

The row of a step says the model that works in it. That model can change in the middle of the work. The agent profile’s `fallback` takes over when an account runs out of quota or a request is flagged, and with nobody left there a CLI can go on with another model by itself.

The row then says both, `builder · Opus 5.6 → Opus 4.8`. Inside it, a line says where the other model came in and why, and a dashed line runs beside what that model does until yours is back. Everything it writes ends with its name. When the step is over and its row says what came of it, a sign with two arrows stays beside the time. Point at it to read who worked.

- Press that line to read what happened: `Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Opus 4.8.`
- After a flagged request, **Choose who takes over** opens that profile’s fallback list in the run project's **Agents** section. Whoever you put there takes the next one, before the CLI chooses. Go back in the browser to return to the run. The link stays hidden for independent reviewers, profiles with no replacement or a project you cannot edit.
- **Record** says it for the whole run: who ran each step in **Steps**, each session in **Usage**, and every model that answered in **Receipt**.
- An answer of the side chat says under it who wrote it, when that is not the model that answers there now.

### Write to an agent

The name under your message shows who receives it. When several agents work at once, the box starts with the first one in the thread. Press the name to choose another agent. Check the recipient, then press the send arrow. **Accepted by Yunta** means that Yunta has the message. The agent's reply appears in its row.

- When the next agent has not started, your words wait in the box until it does.
- To end the agent's turn and keep the run open, press its name and choose **Interrupt turn…**. What you wrote goes with it.
- Each agent, each decision and the side chat keep their own text. It is there when you leave the run, come back or reload the page. A message that was not sent also stays, at the end of the thread. Choose **Edit** to put it back in the box.

## Answer a decision

When a run needs an answer, the box shows the question and one button for each option. An arrow and a step name show where the answer leads. A bent arrow sends the work back. You can write a note above the buttons.

1. Read what the question is about. The [plan](#read-a-plan) and the changes are cards in the thread, and each step or file opens beside it.
2. Choose a line number to comment on a passage. For a range, choose **Extend selection** and then the last line, or use **Shift+click**.
3. Choose **Quote in note**, write what should change, and choose **Keep note**. For example, *“Cap the wait at 30 seconds and cover attempt 64.”* Keeping a note does not answer the decision.
4. Choose an option. The box shows what follows from it: the step the run goes to, how many more times you can send the work back, where each note goes, and what you have not opened. Notes from other people go with your answer too, and each one says who wrote it.
5. Read to the end and confirm. When some steps of the plan already ran and the rest may not fit in what the run has left, the box says so. It is an estimate from the average of the steps that ran. If you left something unopened, open it or check that you go on without it.

If the run changes while you read, nothing is signed. Choose **Read again** to see what the answer does now. If another person answers first, the thread shows their answer, and what you had written stays at its end as not sent.

- **An agent's questions** come in the same box, one below the other. Choose or write each answer, then choose **Send answers**. An answer marked **Assumed** is the agent's own guess, and it stands unless you change it.
- **Several decisions** can be open in one run. The box shows one, and the others wait in the thread with an **Answer** button.
- **A note you do not send** stays under the box, marked **Only here. It does not go with your answer.** Open it, remove it or send it later.
- **A published operation** that waits for your team shows the values the requester submitted. Nobody checked them, so read them before you confirm.
- **⋯ › Copy link** copies the address of what you are reading, with the lines you chose. Whoever opens it signs in with their own access.
- **Without a connection**, nothing can be signed. The run catches up when you reconnect.

### Answer a failure or a limit

A step that failed stays open in the thread with its output, its exit code and [how many times the run came to it](#when-a-run-comes-back-to-a-step). The box says why it failed and asks how the run goes on. Once you answer, the last line of the step keeps saying why. The buttons are the engine's own options, so `yunta decide` and the other apps show the same words:

| Option | What it does |
| --- | --- |
| **Retry step** or **Retry as it was** | Runs the step again from the same commit. |
| **Apply the new agent profile from here** | Applies your edits to the failed step’s agent profile and retries the step. This option appears when an updated profile is available. |
| **Grant the run $7 more** or **Grant the run 1 more visit** | Raises the limit that stopped the run or the step, and goes on. |
| **Stop run** | Stops the run and keeps its branch and its record. |

- An option that is not available says why beside its name. Edit the configuration in another window and come back: the box reads it again.
- When your configuration changed since the run started, the box lists what changed, such as `agent_profiles.builder  Latest Opus on Claude Code -> GPT 6.3 Astra on Codex`.
- A limit of cost or tokens offers several amounts, and the bar shows where the chosen one leaves the run. You can also write another amount, such as `$12`, `10M` or `10m`. The button says what it grants, or the box says why the amount is refused. A grant carries only the amount, so a note stays in the box.
- When the project reached its limit of a day or a month, there is no amount to grant. The box says when the project can go on, and you resume the run then.
- What you write with a retry goes to the agent that runs the step again.
- When the engine refuses an answer, its reason shows in the box and your text stays.

While you work somewhere else, a bell in the header says how many runs wait on a failure, such as **3 failed**, and how many of them a limit or a provider stopped. Press it to open the run, or to choose one when there are several. What you wrote in the first run waits in its box.

### Go on with another model

When a session cannot go on, because its account is out of quota or its provider refuses the model, the run waits and keeps what is done. The box names the step and the model it was using. A run you stop in the middle of a session offers the same.

1. Check the model beside **Continue**. Yunta suggests one that can start, from another provider when the account ran out.
2. Open it to pick another model or effort. **Was in use** marks the one the run stopped with.
3. Choose **Continue** and confirm. The model applies from this step on, in this run. Steps that are done keep what they ran.

To go on with the same model instead, choose the button beside it: **Retry** when the step failed, **Resume** when the stop cut its work. While the model in the box is the one the step had, **Continue** is not there.

[Practice with a missing file](../tutorial.md#recover-from-a-failed-command)

## Ask about a run

Press the question bubble beside **⋯** or press **a** to open **Side chat**. Ask what a run is doing, why it did something or what comes next. A light model reads the run and answers beside the thread. It cannot change the run, and the agents never see it.

1. Write a question, or choose one of those it suggests.
2. Press **Enter** to ask. **Shift+Enter** adds a line.
3. Choose a reference in the answer to go to that step, or to open the evidence it names.

- To ask about a passage, choose its lines and then **Ask about this**.
- The chat can draft a note, a message to an agent or a follow-up request. A button such as **Add to my note** puts the draft in the box. You send it.
- If you let Yunta choose the recipient, a question can select **Side chat**. The lock marks a private question. To send it to the agent, press **Side chat** and choose the agent. Your choice stays with the draft until you send it or choose again, even if you erase all the text.
- Only you see your questions. The line under an answer says which model wrote it and what it cost. That cost is yours and never counts for the run. When you have a limit for the day, the chat shows how much of it you used.

[Choose who answers and how much a day can cost](configure.md#set-up-the-side-chat) · [What a question can read](../explanation/security-and-sessions.md#questions-about-a-run)

## Stop, resume and start over

**⋯** in the header of a run holds the acts that no question asks for. Each one says what it does before you confirm.

- **Stop run…** interrupts the work. A decision that is open stays open. You can answer it with **Answer** in the thread, and the run goes on when you resume it.
- **Raise a limit…** adds to a limit of a step or of the whole run. A stopped run stays stopped after a grant. For the cost or tokens of the run, you can also press the amount in the box and choose **Raise the limit**.
- **Close run…** ends its sessions and removes its worktree and the local branch that is only its own. The record stays.
- **Delete run…** also removes the record. It needs administrator access.

The box of a stopped run says why it stopped and offers the ways to go on:

- **Resume** goes on with the same run, on the commit it started from. If one of the run's own limits stopped it, raise that limit first. If a provider's limit stopped it, resume when the limit lifts. The run does not resume by itself.
- **Continue** goes on with another model. [Pick it](#go-on-with-another-model) beside the button.
- **Start over** begins another run with what you write. Commit your fix first. The box says where the new run starts, such as **From a fresh base**, and the stopped run stays as it is.

The rows under **Runs** offer the same acts without opening the run. There, **Raise a limit…** raises a limit of a stopped run. Choose the limit, a step or **The whole run**, and the amount. If you focus the amount before a suggestion arrives, the field stays empty until you type or choose a suggestion.

If the process that runs the steps is lost, the header offers **Resume from checkpoint**.

## Start what comes next

A finished run ends with its outcome: the pull request or the commit, the checks, the branch and how long it took. To go on from there, write what should change next in the box and choose **Start follow-up**. The box says where the next run starts, such as **From this run's branch**. Each run links to the other.

[Which change a follow-up starts from](cli.md#follow-a-finished-run)

## Read the record

Choose **⋯ › Record** or press **[** for everything the run records. Questions in the side chat stay private.

- **Events** lists each recorded event. Filter it by step or type, and open an event to read it whole.
- **Receipt** checks the evidence when you open it, and lets you download it. A mismatch can also mean that another version of Yunta wrote the run. Keep the original and choose **Copy diagnostic** for the owner of the project.
- **Usage** shows what the run cost, by model, by step and by session, with the tokens of each kind: read from the cache, written to it, new input and output.
- **Steps** lists every step, including those the run left out, with its decisions and one line for each visit: how it ended, why the run came, when, and its event. **Show the map** draws them.
- **Details** says where the run works, what it can read and write, and which commit it started from.

## Use the keyboard in a run

Single letters work while you are not writing. Press **?** for this list on the screen.

| Key | What it does |
| --- | --- |
| **Cmd+Enter** or **Ctrl+Enter** | Press the main button |
| **c** | Write in the box |
| **a** | Ask in the side chat |
| **j** and **k** | Open the next or the previous thing to read |
| **n** | Open the next thing you have not opened |
| **[** | Open the record |
| **Shift+↑** and **Shift+↓** | Choose several lines |
| **Esc** | Close what is open |

## Compare periods in Health

Choose a project and period. Open a contributing run and use the browser Back button to return to the report, workflow and selected row. Health compares runs that start in adjacent periods of equal length. Each boundary belongs to the later period. Dates label the ends of rolling 24-hour intervals in UTC. Project metrics cover all accessible workspaces. Opening a project in **Runs** keeps it filtered to the selected workspace.

Choose a workflow and select a metric to chart it. In **Volume**, switch between daily and weekly counts for longer periods. Use the arrow keys on the chart or choose **Table**, then open a date to inspect the runs behind the value. **Previous period** toggles the comparison. **Needs intervention** narrows the list to waiting and stopped runs.

Delivery rate and median duration use finished runs. The daemon reports median duration for a whole project period. **Repeat visits** counts the times that a run came back to a step or to a delivery check, after a failure or because the work was sent back. **Runs with rework** counts the runs with one or more. Cost is what the tokens are worth [at API prices](costs-and-limits.md#where-the-price-comes-from). It leaves out the tokens of models with no price, and says how many they are. Cost per delivery includes every run. **System snapshot** shows the daemon’s totals for all workflows, with how much of the input came from a cache, along with safety and flaky test data. Retention, permissions and missing run details can limit trends.

## Edit a workflow in Studio

Open the workflow from a run to inspect its trace. Studio selects the step that needs attention when the current definition contains it. If you choose a step or the workflow overview while the trace loads, Studio keeps your choice. Subsequent updates leave your selection in place.

In **Workflows**, search by name or description and filter by source. Select a workflow to preview its map or YAML, then choose **Open in Studio**. Choose **← Workflows** to return to the catalog with your search and selection. **Recent** shows up to eight definitions you open in the current workspace and project while they remain in the local cache. Press **Cmd+K** or **Ctrl+K** and search for a workflow name to open it directly. Check the source beside the name when a personal and a project copy coexist.

**Workspace → Projects** opens the selected project's copy. Pack workflows and projects with read access open read-only. Within a workspace the save menu offers projects where you have run access. If access changes during editing, your unsaved work stays in the tab.

![Workflow Studio shows the workflow graph, standby revision branch and inspector.](../assets/studio.png)

- Select a step on the canvas or in the node menu. Gray edges show `after` ordering. Blue branches show revision routes to standby steps. Turn on **Focus connections** and choose **Fit related** to frame the step and its neighbors. Open the link count to follow a connection. **Canvas only** and **Expand inspector** give either pane more space.
- Use **Add node** to insert a step. In **Properties**, choose **Runs after** or **Runs before**, select another step and choose **Connect**. Edit gate options and failure routes on the same panel.
- In the workflow’s **Properties**, choose a **Default role** for steps that omit one. Under **Workflow roles**, choose **Add role** to save a built-in CLI, a fixed model ID and an optional effort. Removing a default leaves the role name on its steps.
- In a step’s **Properties**, choose its **Role** or select **Workflow default**. A read-only agent can take several **Reviewers**. The inspector shows the model the workflow supplies or the profile the project assigns. Use **Manage roles** to change workflow defaults and **Settings → Agents** to change the project’s assignments.
- **Cost limit** and **Tokens limit** say what each session of the step may use, or one run of the workflow when no step is selected. The dots show what the last ones used, so you can see if a limit is reasonable.
- **Apply** writes a pending field to the draft. **Cancel** drops that edit. Switch to **YAML** for direct edits. Both views share undo and redo. Canvas edits preserve comments and key ordering.
- **Changes** compares the draft with the last load or save. **Download YAML** keeps a local copy of the applied draft. When you leave with unsaved edits, choose **Cancel** to stay in Studio or **Discard and leave** to drop them. If the saved revision changes, download your work before reloading and reconciling the two copies.
- If the workflow map cannot load, your draft stays open in **YAML**. Choose **Retry** to load the map without discarding your edits.
- Studio checks the workflow in the browser using `yunta-domain-wasm` and confirms with the daemon before showing **Valid**. **Trace** overlays a matching run on the graph and links to its details.

[Write a workflow from scratch](writing-workflows.md) · [Share a workflow pack](writing-packs.md)

## Where to go next in the UI

| Goal | Destination |
| --- | --- |
| Check rework, waiting runs, and spend | [Health](metrics-rag-and-learning.md) |
| Inspect sources or review learning proposals | [Knowledge](knowledge-sources.md) or [Learning](learning.md) |
| Edit project settings or apply migrations | [Settings](configure.md) or [Daemon](recovery.md) |
| See your plans and the prices of your models, or inspect providers, gateway status and installed packs | **More → Providers** for how much of each plan is used, [what each model costs](costs-and-limits.md#where-the-price-comes-from), the models of each provider, when they were checked, gateway origin, access class and policy state, or **More → Packs** for installed packs |
| Follow queued PRs or multi-repo rollouts | **Delivery → Merge Queue** or **Delivery → Initiatives** |

## Local loopback access and troubleshooting

`yunta open` mints a single-use login URL over the local Unix socket, starts a loopback HTTP listener, exchanges the token for an `HttpOnly` session cookie, strips the token from the URL, streams live updates over WebSocket, and closes after 10 minutes without browser connections.

- **Error banners and boundaries:** Failed requests show the plain-English problem and recovery hint with optional **Retry** or dismiss actions, plus a collapsible **Technical details** panel with **Copy details** (`code`, `rule`, `fault_id`, and `retry_after_ms`, never raw `data`). Route and root error boundaries recover automatically from stale lazy-loaded bundles.
- **Missing web bundle:** If a development daemon runs without an unpacked bundle, `yunta open` warns on `stderr` and browser navigation displays a self-contained HTML recovery page. Set `YUNTA_WEB_DIST` (or run `cargo xtask web` in a source checkout) to serve local web assets.

> [!NOTE]
> Treat the initial `yunta open` URL as a short-lived credential. Pass `YUNTA_NO_BROWSER=1` or `--json` for headless sessions.

[Connect a remote server](server.md) · [Use the terminal UI](tui.md) · [Use the desktop app](desktop.md)
