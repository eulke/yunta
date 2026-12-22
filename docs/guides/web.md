# Web app and Workflow Studio

Open the browser workspace to see waiting decisions, follow live agent sessions, leave line-anchored review notes, and edit workflow YAML visually. The packaged `yunta` binary bundles the static web app directly.

```sh
yunta open
yunta open <run-id>
```

## Navigate the workspace

Use the header to [create a workspace](workspace-and-knowledge.md), change its projects, or switch to another product. Choose **Workspace** in the navigation bar (or **Overview** inside the workspace picker) to open the workspace hub for the active product:

- **Overview & Projects:** Inspect the linked organization, delegated workspace administrators, team project ownership (for visibility only; effective access comes from workspace grants), your effective project access (`read`, `run`, or `approve`), and installed workflows per project with links to Workflow Studio.
- **Knowledge & Members:** Review attached knowledge sources (with a link to **Knowledge** for search and learning proposals), delegated workspace administrators, and project grants for users, teams (`team:<id>`), and identity groups (`group:<name>`). Delegated workspace administrators update only members and Slack channels—they cannot elevate their own access, view or edit automations, or remove the workspace.
- **Operations & Automations:** View published operations with declared input/output contracts and operations shared by other workspaces. Unscoped server administrators and owners of the workspace's organization view and edit Slack, GitHub, and Jira [workspace automations](bridges.md#route-work-with-workspace-automations); automations stay hidden from delegated workspace administrators and regular members.
- **Organizations & Teams:** Open **Settings → Organization** (or **Organizations & teams** in the workspace picker) to manage [organizations and teams](organizations.md). Solo and local use does not require them. Unscoped server administrators create or remove organizations and assign registered projects—saving the first organization or workspace activates workspace project grants server-wide while the server-wide signed policy stays in effect. Organization owners update their organization's name and owners and manage its teams and workspaces.
- **Today:** Lists every open decision waiting on a human. Choose **Start run** to check workflow readiness (config, providers, and defaults) and fill declared inputs—required inputs appear directly while optional inputs stay grouped under **Workflow inputs**, with drafts isolated per project and workflow.
- **Project switcher:** On multi-repository daemons, use the header selector to scope runs, workflows, settings, packs, merge queue, knowledge, and Health metrics to one project.
- **Work → Runs & Work items:** Inspect active and past runs, submit standalone or local-continuation requests (including declared operation inputs), open any work item's **History** drawer for revisions, linked runs, and delivery receipts, continue an existing request into a defined initiative, or run read-only **Diagnose request** before confirming any destination (diagnosis never starts a run automatically). Owning teams inspect requester-submitted operation inputs read-only in the **History** drawer and in the review dialog before choosing **Accept and run**.
- **Work → Initiatives:** Define and validate multi-repository [initiatives](cluster-and-initiatives.md#published-operations-as-initiative-dag-stages) combining workflow and published operation stages, wire declared `${stages.<id>.outputs.<name>}` values into downstream inputs, start standalone or from an existing work item, and inspect stage deliveries and outputs.

## Review changes in Decision Desk

Decision Desk places changed files and proof artifacts under **Places** on the left, the selected diff in the center, and available workflow options pinned along the bottom bar.

![Decision Desk displays changed files, inline line-anchored review notes, and the pinned Approve and Adjust decision bar.](../assets/decision.png)

1. Select a file under **Places** and click a line (or **Shift+click** for a range).
2. Write concrete revision feedback—for example, *“Cap backoff at 30 seconds and cover attempt 64 overflow.”*—and choose **Keep note**. Saving a note keeps the decision open.
3. Inspect each option's destination before clicking (here, **Adjust** routes to `revise` while **Approve** continues to `ship`).
4. Review the confirmation sheet and confirm. If another actor resolves or updates the decision while you read, reload to inspect the live revision.

When a decision asks an owning team to authorize a published operation, **The change** and the confirmation sheet display the requester-submitted operation inputs read-only with control characters escaped.

Use **Copy link** to share a deep link preserving `?place=` and `?lines=` (recipients still authenticate with their own permissions).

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
