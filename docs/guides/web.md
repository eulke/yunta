# Web app and Workflow Studio

Open the browser workspace to see waiting decisions, follow live agent sessions, leave line-anchored review notes, and edit workflow YAML visually. The packaged `yunta` binary bundles the static web app directly.

```sh
yunta open
yunta open <run-id>
```

## Navigate the workspace

Use the header to [create a workspace](workspace-and-knowledge.md), change its projects, or switch to another product. Choose **Workspace** in the navigation bar (or **Overview** inside the workspace picker) to open the workspace hub for the active product:

- **Overview & Projects:** Inspect the linked organization, delegated workspace administrators, team project ownership (for visibility only; effective access comes from workspace grants), your effective project access (`read`, `run`, or `approve`), and installed workflows per project with links to Workflow Studio.
- **Knowledge & Members:** Review attached knowledge sources (with a link to **Knowledge** for search and learning proposals), delegated workspace administrators, and project grants for users, teams (`team:<id>`), and identity groups (`group:<name>`). Delegated workspace administrators update only members and Slack channels; they cannot elevate their own access, view or edit automations, or remove the workspace.
- **Operations & Automations:** View published operations with declared input/output contracts and operations shared by other workspaces. Unscoped server administrators and owners of the workspace's organization view and edit Slack, GitHub, and Jira [workspace automations](bridges.md#route-work-with-workspace-automations); automations stay hidden from delegated workspace administrators and regular members.
- **Organizations & Teams:** Open **Settings → Organization** (or **Organizations & teams** in the workspace picker) to manage [organizations and teams](organizations.md). Solo and local use does not require them. Unscoped server administrators create or remove organizations and assign registered projects. Saving the first organization or workspace activates workspace project grants server-wide while the server-wide signed policy stays in effect. Organization owners update their organization's name and owners and manage its teams and workspaces.
- **Today:** Lists every open decision waiting on a human. Choose **Start run** to [start a run](#start-a-run) from a form.
- **Project switcher:** On multi-repository daemons, use the header selector to scope runs, workflows, settings, packs, merge queue, knowledge, and Health metrics to one project.
- **Work → Runs & Work items:** Inspect active and past runs, submit standalone or local-continuation requests (including declared operation inputs), open any work item's **History** drawer for revisions, linked runs, and delivery receipts, continue an existing request into a defined initiative, or run read-only **Diagnose request** before confirming any destination (diagnosis never starts a run automatically). Owning teams inspect requester-submitted operation inputs read-only in the **History** drawer and in the review dialog before choosing **Accept and run**.
- **Work → Initiatives:** Define and validate multi-repository [initiatives](cluster-and-initiatives.md#published-operations-as-initiative-dag-stages) combining workflow and published operation stages, wire declared `${stages.<id>.outputs.<name>}` values into downstream inputs, start standalone or from an existing work item, and inspect stage deliveries and outputs.

## Start a run

Choose **Start run** and pick a workflow. The form holds the request and a text for each input you set to something other than its default. Leaving a field trims its text, and a text left empty or equal to the default holds nothing: the field shows the default again and the workflow applies it. Leaving a field whose text changed, or picking a choice, runs the readiness check again with what the form holds; typing alone does not.

- The status reads `Status: ready for inputs` when nothing blocks filling the form in, `Status: blocked` when something stops the run, and `Checking workflow readiness…` while the check runs. The readiness check leaves required inputs to the start: a required input left empty makes the daemon refuse the start, and the form names the field.
- Inputs that need a value are marked required and come first; the rest stay grouped under **Workflow inputs**. A missing or invalid input shows under its field in the engine's words, such as ``input `count` expects an integer``. Other blockers show under **Resolve preflight blockers before starting this run** with their fix, and with an action where one helps, such as **Open Providers**, **Open Workflow Studio**, or **Initialize project config**.
- **Start run** is offered only when the last report found nothing to fix in what the form holds. Otherwise it stays in the Tab order, marked unavailable, and the line beside it says why; a screen reader announces that line each time it changes. When the daemon refuses a start, its report replaces the form's and focus moves to the first field it names, or stays on **Start run** when it names none.
- While a start is in flight the form holds still until the daemon answers: its fields, choices, workflow and **Pause at every human gate** take nothing, it sends no check, and it stays open. A start form opened from another page meanwhile holds still the same way. The daemon answers once the run exists or the start is refused, not when the run ends: a started run opens its page while it runs, and the page follows it.
- A `bool` input shows `true` and `false` side by side. With a default, that one starts chosen; with none, neither is, and one click answers either.
- What you set stays while the app runs, apart for each workspace and project: closing the form, with **Escape** too, or switching workflow and back shows it again, a field you were still typing in included. The request is one text across workflows, and each workflow keeps its own inputs. A started run clears the request and the inputs of the workflow it started. When workspace run access is unavailable, the form withholds **Start run** and hides drafts until access is available.
- A launch the organization's policy refuses shows the policy's fix and offers no provider check.

## Review changes in Decision Desk

Decision Desk places changed files and proof artifacts under **Places** on the left, the selected diff in the center, and available workflow options pinned along the bottom bar.

![Decision Desk displays changed files, inline line-anchored review notes, and the pinned Approve and Adjust decision bar.](../assets/decision.png)

1. Select a file under **Places** and click a line (or **Shift+click** for a range).
2. Write concrete revision feedback—for example, *“Cap backoff at 30 seconds and cover attempt 64 overflow.”*—and choose **Keep note**. Saving a note keeps the decision open.
3. Inspect each option's destination before clicking (here, **Adjust** routes to `revise` while **Approve** continues to `ship`).
4. Review the confirmation sheet and confirm. If another actor resolves or updates the decision while you read, reload to inspect the live revision.

When a decision asks an owning team to authorize a published operation, **The change** and the confirmation sheet display the requester-submitted operation inputs read-only with control characters escaped.

Use **Copy link** to share a deep link preserving `?place=` and `?lines=` (recipients still authenticate with their own permissions).

## Failure and cap decisions

A failure or cap decision reads in the engine's words, the same as `yunta decide <run-id>` prints them. **The change** shows the question and, when your configuration changed since the run started, what changed:

```text
builder failed: the provider account's quota is exhausted

Your .yunta/config.yaml changed since this run started:
  runners.builder  claude / opus -> codex / gpt-5.3-codex
```

Each option's button carries the engine's label, such as **apply the new runner from here…**, and the confirmation and its **Sign** button say the same words. Once the decision is resolved, the page names the option it recorded by the same label. An option the decision withholds shows why beside its label.

- The page reads an open decision again when the browser window regains focus. Edit your configuration in another window, come back, and the change shows without a reload. Choosing an option the decision withholds, such as `rebind` before anything changed, reads the decision again; if the fresh decision offers it, the confirmation opens. If a fresh read shows a different configuration change, or changes the option you are confirming, the confirmation closes and you choose again from what the page now shows. A note you typed stays.
- A cap decision's `grant` opens with the proposed amount in its field, such as `7m 30s` under **grant this node 7m 30s more**. Sign to grant it, or replace it with another amount in the same notation as `yunta grant` takes. An empty field grants the proposal. The amount belongs to the grant's confirmation: choose **Back** and open **Stop**, and its note field holds only what you wrote there.
- When the engine refuses your answer, such as an amount it cannot read or a runner the organization forbids, its words show under the field, your text stays in the field and the decision stays open.
- After `rebind`, the page says what the engine applied, which is what your configuration gave when you signed: `applied runners.builder  claude / opus -> codex / gpt-5.3-codex`. After `grant`, it says what the engine granted: `granted node sort 7m 30s more of wall time`.

To raise a stopped run's cap without a decision, choose **Grant cap…** on its row under **Work → Runs**. Pick any cap, and for a cap a node holds pick a node of the run or leave **the whole run**; the token budget is the run's alone, so it asks for no node. Type the amount in the cap's notation, such as `10m` or `20,000`. The engine's refusal shows under the field, and after a grant the page shows the engine's answer beside the run's short id, such as `granted node sort 10m more of wall time`, until you open the dialog again or leave the page.

## Edit a workflow in Studio

Choose **Studio** and open a workflow. Gray edges represent `after` ordering; royal-blue branches show revision routes to standby steps.

![Workflow Studio shows the workflow graph, standby revision branch, and live Properties, YAML, and Run inspector.](../assets/studio.png)

- Select any node to inspect **Properties**, switch to **YAML** to edit text directly, or use **Overlay run** to compare a live execution against the graph.
- Studio checks the workflow instantly in the browser via `yunta-domain-wasm` and confirms with the daemon before showing **Valid**.
- Canvas edits and YAML text edits share one undo/redo stack and preserve YAML comments and key ordering. Pack-provided workflows open read-only; project saves enforce compare-and-swap revisions so concurrent edits never overwrite silently.

[Write a workflow from scratch](writing-workflows.md) · [Share a workflow pack](writing-packs.md)

## Where to go next in the UI

| Goal | Destination |
| --- | --- |
| Check rework, waiting runs, and spend | [Health](metrics-rag-and-learning.md) |
| Inspect sources or review learning proposals | [Knowledge](knowledge-sources.md) or [Learning](learning.md) |
| Edit project settings or apply migrations | [Settings](configure.md) or [Daemon](recovery.md) |
| Inspect providers, gateway status, or installed packs | Command palette (`Cmd+K` / `Ctrl+K`) → **Providers** (shows gateway origin, access class, and policy state; unreachable gateways link directly from readiness checks) |
| Follow queued PRs or multi-repo rollouts | **Work → Merge Queue** or **Work → Initiatives** |

## Local loopback access and troubleshooting

`yunta open` mints a single-use login URL over the local Unix socket, starts a loopback HTTP listener, exchanges the token for an `HttpOnly` session cookie, strips the token from the URL, streams live updates over WebSocket, and closes after 10 minutes without browser connections.

> [!NOTE]
> Treat the initial `yunta open` URL as a short-lived credential. Pass `YUNTA_NO_BROWSER=1` or `--json` for headless sessions. In a source checkout, run `cargo xtask web` (or set `YUNTA_WEB_DIST`) if a development binary reports a missing bundle.

[Connect a remote server](server.md) · [Use the terminal UI](tui.md) · [Use the desktop app](desktop.md)
