<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/yunta-dark.png">
  <img src="docs/assets/yunta-light.png" alt="Yunta. Agents write code. Yunta runs the workflow.">
</picture>

# Yunta

Yunta is a workflow engine for software teams working with coding agents. Declare steps, file write scopes, test invariants, and human review gates in Git YAML—Yunta runs each agent inside an OS sandbox, verifies the diff outside the model, and derives every state from an append-only event log.

[**Read the manual**](https://eulke.github.io/yunta/) · [5-minute quickstart](docs/tutorial.md)

![Yunta runs the editing agent inside an OS sandbox, lets only changes to src/** pass, runs the invariant test suite outside the agent, and opens human review only when checks pass.](docs/assets/flow.svg)

## Why Yunta

- **Confined edits:** Each agent works in an isolated Git worktree inside an OS sandbox (`sandbox-exec` on macOS, `bubblewrap` on Linux). A step passes only when all its changes are in the `scope` you declare, and the workflow rules and the tests you protect stay read-only.
- **Independent verification:** Test invariants run outside the editing agent. If a check fails, human approval stays locked and Yunta routes to recovery instead of trusting "Done".
- **One engine, every surface:** Run and review the same workflow from the CLI, terminal UI, web app with Workflow Studio, desktop app, MCP, or a [bridge you install](docs/guides/bridges.md) for GitHub, Jira, Slack or a tool of your own.
- **Deterministic replay:** Every turn, check, note, and decision appends to an event log with verifiable receipts.

## Quickstart

Install on macOS or Linux:

```sh
brew install eulke/tap/yunta
```

Or use the checksum-verified installer script:

```sh
curl -fsSL https://raw.githubusercontent.com/eulke/yunta/main/install.sh | sh
```

Initialize a Git repository and open the visual workspace:

```sh
yunta init
yunta check yunta/fix
yunta open
```

![Workflow Studio shows the workflow graph, human review gate, revision route, and node inspector.](docs/assets/studio.png)

## Learn more

- [Build your own workflow](docs/guides/writing-workflows.md#build-a-workflow-from-an-example) with `yunta/workflow-builder`. Start with a task you repeat and review the draft before you save it.
- **[Interactive manual](https://eulke.github.io/yunta/)** — Full docs, workflow gallery, and CLI reference ([Markdown](docs/index.md) · [`llms.txt`](https://eulke.github.io/yunta/llms.txt))
- **[Multi-phase walkthrough](docs/example.md)** — Trace a real fix from read-only plan through scoped edits, protected tests, and review
- **[Configure a repository](docs/guides/configure.md)** — Connect Claude Code, Codex, or Antigravity and your test command

---

[Apache 2.0](LICENSE) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Changelog](CHANGELOG.md)
