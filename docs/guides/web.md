# Review a change in the browser

Open the local workspace to see what needs a decision. You can follow an agent, leave a note on a line of code and inspect the workflow that brings the change to review. The packaged app includes the browser bundle.

```sh
yunta open
yunta open <run-id>
```

## Find the next decision

**Today** shows waiting decisions. Choose **Start run** to check workflow readiness and fill declared workflow inputs. Readiness preflight validates repository configuration, providers, and workflow defaults without blocking on unsupplied form fields, then displays required inputs directly and optional inputs under a collapsible **Workflow inputs** section while keeping drafts isolated per project and workflow. When multiple repositories are registered, use the project selector in the header to scope runs, workflows, project settings, adoption status, packs, merge queue entries, knowledge queries and health metrics to one project (workspace-wide operations such as run cleanup and default-workspace config migrations remain available under the default workspace). **Work → Runs** lists active and past work. Open a run to see its map, follow a live session, send a steering message, verify a receipt or inspect the events behind a decision.

## Leave a note and choose a route

This example shows a change to a retry delay. The file list sits on the left, the selected diff in the center and the available choices at the bottom.

![A reviewer selects line one of app.rs and opens a note. The decision bar offers Approve or Adjust.](../assets/decision.png)

1. Open the change and select a file under **Places**. Select a line or use **Shift+click** to mark a range.
2. Write the specific correction you want and choose **Keep note**. For example, “Check the delay at the retry limit.” Saving the note leaves the decision open.
3. Read the option and its destination. Here, **Adjust** sends the run to `revise`. **Approve** continues to `ship`. The workflow defines what these names mean.
4. Review the confirmation, then confirm. If the decision changes while you read it, reload and check the current diff and options.

**Copy link** preserves the location in the review. The recipient still needs access. On a phone the places and review content stack vertically.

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

Choose **Studio**, then open a workflow. In the example, the gray connection specifies ordering. The blue branch routes the request for an adjustment to a standby step.

![Studio shows prepare, review, ship and the standby revise step. The inspector includes Properties, YAML and Run.](../assets/studio.png)

Select a node to inspect **Properties**. Switch to **YAML** to see the same definition as text. Try changing the review message and inspect the result before you save. Use **Overlay run** to compare a particular execution with its definition.

Studio parses and checks the workflow in the browser against the effective project configuration using the domain checker compiled to WebAssembly, and confirms the result with the daemon checker before reporting **Valid**. Canvas edits and YAML text edits share one undo and redo stack, and switching inspector tabs keeps editor state intact. Structural edits preserve comments. Pack-provided workflows open read-only. A save uses the file revision and workflow place you open. If the file changes elsewhere, reload the latest text or confirm an explicit overwrite.

[Build a workflow from scratch](writing-workflows.md) · [Share it as a pack](writing-packs.md)

## Where to look next

| You want to… | Open |
| --- | --- |
| See repairs, waiting runs and cost | [Health](metrics-rag-and-learning.md) |
| Inspect a source or a proposed rule | [Knowledge](knowledge-sources.md) or [Learning proposals](learning.md) |
| Change a project setting or preview a migration | [Settings](configure.md) or [Daemon](recovery.md) |
| Inspect provider availability, gateway status, or installed packs | The command palette with **Cmd+K** or **Ctrl+K** (Providers shows each profile's gateway origin, access class, and static policy state, and readiness blockers link directly to Providers when a gateway is unreachable) |
| Follow a queued change or a multi-repository rollout | **Work → Merge Queue** or **Work → Initiatives** |

## Local access and troubleshooting

`yunta open` requests a single-use login URL over the local socket. The daemon starts a loopback HTTP listener, exchanges the token for an HTTP-only session cookie and removes the token from the URL. Treat that initial URL as a credential. The listener checks host and origin, streams updates over WebSocket and closes after ten minutes without browser connections.

Use `YUNTA_NO_BROWSER=1` or `--json` for a headless launch. If the URL expires, request a new one. If a development binary reports that its bundle is missing, run `cargo xtask web` from a source checkout or point `YUNTA_WEB_DIST` at a built bundle when starting the daemon.

[Connect a remote server](server.md) · [Use the terminal](tui.md) · [Open the desktop app](desktop.md)
