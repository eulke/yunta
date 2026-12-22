# Web app and Workflow Studio

Open the browser workspace to see waiting decisions, follow live agent sessions, leave line-anchored review notes, and edit workflow YAML visually. The packaged `yunta` binary bundles the static web app directly.

```sh
yunta open
yunta open <run-id>
```

## Navigate the workspace

Use the header to [create a workspace](workspace-and-knowledge.md), change its projects or switch to another product. In **Work → Work items**, select a destination, inspect the preview and confirm the request. Open a run to compare the declared write scope with the files that actually change.

- **Today:** Lists every open decision waiting on a human. Choose **Start run** to check workflow readiness (config, providers, and defaults) and fill declared inputs—required inputs appear directly while optional inputs stay grouped under **Workflow inputs**, with drafts isolated per project and workflow.
- **Project switcher:** On multi-repository daemons, use the header selector to scope runs, workflows, settings, packs, merge queue, knowledge, and Health metrics to one project.
- **Work → Runs:** Inspect active and past runs, follow live voice output, send steering messages, verify receipts, and read the event trail behind any decision.

## Review changes in Decision Desk

Decision Desk places changed files and proof artifacts under **Places** on the left, the selected diff in the center, and available workflow options pinned along the bottom bar.

![Decision Desk displays changed files, inline line-anchored review notes, and the pinned Approve and Adjust decision bar.](../assets/decision.png)

1. Select a file under **Places** and click a line (or **Shift+click** for a range).
2. Write concrete revision feedback—for example, *“Cap backoff at 30 seconds and cover attempt 64 overflow.”*—and choose **Keep note**. Saving a note keeps the decision open.
3. Inspect each option's destination before clicking (here, **Adjust** routes to `revise` while **Approve** continues to `ship`).
4. Review the confirmation sheet and confirm. If another actor resolves or updates the decision while you read, reload to inspect the live revision.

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
