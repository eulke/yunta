# Web app and Workflow Studio

Open the browser workspace to see waiting decisions, follow live agent sessions, leave line-anchored review notes, and edit workflow YAML visually. The packaged `yunta` binary bundles the static web app directly.

```sh
yunta open
yunta open <run-id>
```

## Navigate the workspace

- **Inbox** shows decisions you can resolve, cases for another operator, stopped runs and receipts. Choose **Getting started** for [local practice](../tutorial.md#practice-in-a-new-folder), an existing repository or a team connection. **Start run** checks prerequisites and keeps input drafts separate for each workflow and project.
- **Project switcher:** On multi-repository daemons, use the header selector to scope runs, workflows, settings, packs, merge queue, knowledge, and Health metrics to one project.
- **Work → Runs:** Inspect active and past runs, follow live voice output, send steering messages, verify receipts, and read the event trail behind any decision.

## Review changes in Decision Desk

Decision Desk places changed files and proof artifacts under **Places** on the left, the selected diff in the center, and available workflow options pinned along the bottom bar.

![Decision Desk displays changed files, inline line-anchored review notes, and the pinned Approve and Adjust decision bar.](../assets/decision.png)

1. Select a file under **Places** and tap a line number. To select a range, choose **Extend selection** and tap the other line. A keyboard also supports **Shift+click**.
2. Write concrete revision feedback—for example, *“Cap backoff at 30 seconds and cover attempt 64 overflow.”*—and choose **Keep note**. Saving a note keeps the decision open.
3. Inspect each option's destination before clicking (here, **Adjust** routes to `revise` while **Approve** continues to `ship`).
4. Review the confirmation sheet and confirm. If another actor resolves or updates the decision while you read, reload to inspect the live revision.

Use **Copy link** to share a deep link preserving `?place=` and `?lines=` (recipients still authenticate with their own permissions).

Signing pauses if the browser loses its connection. After you reconnect, review any changes before confirming. If another person replies first, the decision shows their recorded choice.

Inbox offers **Resume private note** when you leave a draft on a passage. It restores the passage and selection in the same tab. Signing sends your answers. Any unsent notes stay private under **Private notes** in the closed decision. You can copy the text or discard each note.

If you leave the start dialog to fix a prerequisite, choose **Recheck and continue** to check the same inputs again. In **Work**, confirm the run and revision before you stop or resume it. If the connection drops, wait for the run list to refresh. If another client changes the run, close the dialog and review the new state before you try again. A budget grant increases the chosen limit. Resume a stopped run separately.

## Handle a failure during a review

1. Choose **Review failures** when a different run needs help. The alert leaves your current editor open.
2. Check the project, workflow, step, attempts and exit code. If details are missing, refresh them before you confirm.
3. **Retry step** uses the same base. **Stop run** ends this attempt. To check a new commit, stop the run, commit the fix and choose **Prepare correction**.
4. Review the inputs and start the correction. When it finishes, choose **Verify receipt**. The original run keeps its history.
5. Choose **Back to my work** to return to the open review and its text selection.

[Practice with a missing file](../tutorial.md#recover-from-a-failed-command)

## Compare periods in Health

Select a project and a period. Health compares runs that start in adjacent periods of equal length. Each boundary belongs to the later period. Open **Inspect** to check the current runs. The delivery rate and median duration use finished runs. Cost per run includes all starts. A change in pricing basis, limited history or missing permissions can leave a comparison unavailable.

## Edit a workflow in Studio

Choose **Studio** and open a workflow. Gray edges represent `after` ordering; royal-blue branches show revision routes to standby steps.

![Workflow Studio shows the workflow graph, standby revision branch, and live Properties, YAML, and Run inspector.](../assets/studio.png)

- Select any node to inspect **Properties**, switch to **YAML** to edit text directly, or use **Overlay run** to compare a live execution against the graph.
- Select **Connect** to link steps. In **Properties**, check **Runs after** and **Runs before**. Use **Edit option** for gate choices and **Add failure route** for recovery.
- Turn on **Focus connections** to emphasize the selected step and its neighbors. Turn it off to see the entire graph again.
- **Apply** keeps pending changes in your draft. **Cancel** discards the pending edit. If the saved revision changes, use **Download YAML** before you reconcile the two copies.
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
