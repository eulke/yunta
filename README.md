<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/yunta-dark.png">
  <img src="docs/assets/yunta-light.png" alt="Yunta. Agents write code. Yunta runs the workflow.">
</picture>

# Give a coding agent a task. Keep the workflow in Git.

Yunta is a workflow engine for software teams. You decide which steps run, what an agent can change, which tests count and where a person has a say. Yunta enforces those decisions outside the model and records the result of each run.

Say the rule is “Free shipping on orders of $50 or more.” Two agents can both say “Done.” One writes `> 50`. The other writes `>= 50`. A test at **exactly $50** catches the difference before a reviewer accepts the change.

![Yunta runs the check outside the editing agent. Failure offers retry or stop. A passing check opens review.](docs/assets/flow.svg)

[**Open the interactive manual**](https://eulke.github.io/yunta/) · [Run your first workflow](docs/tutorial.md) · [See the shipping example](docs/example.md) · [Choose a workflow](docs/gallery.md)

To read offline, download **yunta-manual** from a successful [CI run](https://github.com/eulke/yunta/actions/workflows/ci.yml), unzip it and open `index.html`. You can also [browse the Markdown](docs/index.md) or [build the manual locally](CONTRIBUTING.md#build-and-check-the-manual).

## Start where the request lives

On a connected GitHub issue or Jira ticket, comment `/yunta run yunta/fix`. The bridge carries the request into a run and brings decisions back. In Slack, give the command a short brief and continue in the linked thread. You can also launch a run in the terminal, browser, desktop app or an MCP client.

[See what each bridge carries](docs/guides/bridges.md) · [Review a change in the browser](docs/guides/web.md)

## Try it locally

Install on macOS or Linux with [Homebrew or the installer](docs/guides/configure.md#install-yunta). In a Git repository with an initial commit, preview the setup and inspect the starter workflows.

```sh
yunta init --dry-run
yunta init
yunta list
yunta check yunta/fix
```

The [first run](docs/tutorial.md) uses a shell check and a human decision. It needs no model or GitHub account. For a real change, [connect a provider and your test command](docs/guides/configure.md).

## See the workflow you run

Run `yunta open` and choose **Studio**. In this example, approving the change continues to a handoff. Asking for an adjustment takes the blue route to a revision step.

![Workflow Studio shows the prepare command, the review decision and two routes to ship or revise.](docs/assets/studio.png)

[Build a workflow](docs/guides/writing-workflows.md) · [Understand the engine](docs/concepts.md) · [Connect a team server](docs/guides/server.md)

## Improve the next run

When a team keeps fixing the same problem after review, the history gives it a place to look. Yunta groups outcome signals and can open a draft pull request. A reviewer investigates the pattern and decides which instruction, example or check belongs in the project.

![Sources feed runs. Repeated outcomes can lead to a reviewed change and a new round of checks.](docs/assets/cycle.svg)

[Trace the sources](docs/guides/knowledge-sources.md) · [Walk through a learning proposal](docs/guides/learning.md) · [Inspect the evidence](docs/guides/metrics-rag-and-learning.md)

## Project

[Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Code of Conduct](CODE_OF_CONDUCT.md) · [Changelog](CHANGELOG.md) · [Apache 2.0 license](LICENSE) · [Notice](NOTICE)
