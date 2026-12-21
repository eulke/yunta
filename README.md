<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/yunta-dark.png">
  <img src="docs/assets/yunta-light.png" alt="Yunta. Agents write code. Yunta runs the workflow.">
</picture>

# Give a coding agent a task. Keep the workflow in Git.

Yunta is a workflow engine for software teams working with coding agents. You declare the steps, file write scopes, tests, and human decision gates in Git YAML. Yunta runs each agent inside an operating-system sandbox, judges the change outside the model, and records every event in an append-only log.

Say a webhook retry helper overflows after attempt 10 and needs a 30-second cap. In an unstructured chat, an agent can declare “Done” while missing high retry counts or weakening the test file. With Yunta, a read-only step plans the fix, a scoped agent edits only `src/**`, the engine runs the protected suite under `tests/**`, and a reviewer accepts or sends the diff back with inline line notes.

![Yunta confines the editing agent inside an OS sandbox scoped to src/**, runs the invariant test suite outside the agent, and opens human review only when checks pass.](docs/assets/flow.svg)

[**Open the interactive manual**](https://eulke.github.io/yunta/) · [5-minute quickstart](docs/tutorial.md) · [Multi-phase walkthrough](docs/example.md) · [Workflow gallery](docs/gallery.md) · [`llms.txt`](https://eulke.github.io/yunta/llms.txt)

To read offline, download **yunta-manual** from a successful [CI run](https://github.com/eulke/yunta/actions/workflows/ci.yml), unzip it, and open `index.html`. You can also [browse the Markdown](docs/index.md) or [build the manual locally](CONTRIBUTING.md#build-and-check-the-manual).

## Choose how to start

Run the same workflow from the [command line](docs/tutorial.md), the [interactive terminal](docs/guides/tui.md), the [web app](docs/guides/web.md), or the [desktop app](docs/guides/desktop.md). You can also [ask Claude Code or Codex to start a run through MCP](docs/guides/mcp.md), then review the diff in your browser.

![The CLI, TUI, web app, desktop app, and MCP connect directly to one Yunta daemon over JSON-RPC. GitHub, Jira, and Slack connect through optional bridges.](docs/assets/entry-points.svg)

If the request already lives in a ticket or thread, [connect an optional bridge](docs/guides/bridges.md). Comment `/yunta run yunta/fix` on a GitHub issue or Jira ticket to carry its description into a run, or pass a brief in Slack. Decisions and review links return to the same conversation.

## Try it locally

Install on macOS or Linux with [Homebrew or the installer](docs/guides/configure.md#install-yunta). In a Git repository with an initial commit, preview the setup and inspect the starter workflows:

```sh
yunta init --dry-run
yunta init
yunta list
yunta check yunta/fix
```

The [5-minute quickstart](docs/tutorial.md) uses only a shell check and a human gate—no model or GitHub account required. For real changes, [connect a provider and your test command](docs/guides/configure.md).

## Inspect and edit visually

Run `yunta open` and choose **Studio**. Approving a verified change advances to handoff; requesting an adjustment follows the blue branch back to a revision step while preserving YAML comments.

![Workflow Studio shows the workflow graph, human review gate, revision route, and node inspector.](docs/assets/studio.png)

[Build a workflow](docs/guides/writing-workflows.md) · [How Yunta works](docs/concepts.md) · [Connect a team server](docs/guides/server.md)

## Improve the next run

When reviewers keep catching the same class of mistake, Yunta groups recorded outcome signals and can open a draft pull request. A person investigates the root cause and decides which rule, prompt, or executable check belongs in the project.

![Authorized knowledge informs runs; outcome signals feed a learning check that opens a draft PR for human review.](docs/assets/cycle.svg)

[Trace knowledge sources](docs/guides/knowledge-sources.md) · [Learn from repeated work](docs/guides/learning.md) · [Track metrics and storage](docs/guides/metrics-rag-and-learning.md)

## Project

[Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Code of Conduct](CODE_OF_CONDUCT.md) · [Changelog](CHANGELOG.md) · [Apache 2.0 license](LICENSE) · [Notice](NOTICE)
