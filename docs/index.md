# Agents write code. Yunta runs the workflow.

Yunta is a workflow engine for software teams. Keep the steps, checks and human decisions in Git. Give a model one job at a time. When it hands back a change, Yunta runs the checks that decide what happens next.

## What does “done” mean?

A shopper spends **$50**. Shipping should be free. The agent reports **“Done”** in both runs.

| Patch | Condition | Shipping at $50 | Test | Available decision |
| --- | --- | --- | --- | --- |
| First patch | `total > 50` | $5 | Fails | Retry or stop |
| Corrected patch | `total >= 50` | $0 | Passes | Accept or revise |

- [From a failed check to review](example.md) follows the shipping change through both outcomes.
- [Why the engine owns the workflow](concepts.md) explains what stays predictable when you change models.

## Choose how to start

You can run the same workflow from a terminal, the web app, the desktop app or a coding assistant. For example, ask Claude Code or Codex to start the shipping fix through MCP, then open the run in your browser to review the diff.

![The CLI, TUI, web app, desktop app and MCP connect directly to Yunta. Optional bridges connect GitHub, Jira and Slack to the same engine.](assets/entry-points.svg)

**Bridges are optional.** If the bug report is already in a connected GitHub issue or Jira ticket, comment `/yunta run yunta/fix` to use its description. In Slack, include the request in the command. The bridge can send updates and review links back to the issue, ticket or thread.

- [Command line (CLI)](tutorial.md) — Run your first workflow without a model.
- [Interactive terminal (TUI)](guides/tui.md) — Start and review a run with the keyboard.
- [Web app](guides/web.md) — Inspect a diff or edit a workflow visually.
- [Desktop app](guides/desktop.md) — Launch a run and return to it from a notification.
- [Claude Code or Codex (MCP)](guides/mcp.md) — Connect your assistant and start a run from a conversation.
- [Start in GitHub, Jira or Slack](guides/bridges.md) — Connect a bridge and see what context it carries.

## Build your own flow

Each box in Studio is a step in the workflow file. Follow the blue line to see where a reviewer sends work that needs another pass.

![The same workflow in Studio, with review connected to ship and revise.](assets/studio.png)

- [Install and configure Yunta](guides/configure.md) connects a provider, a test command and a repository.
- [Workflow gallery](gallery.md) compares a quick fix, a review, a test-first repair and the three paths through Fragua.
- [Write and test a workflow](guides/writing-workflows.md) maps each step to the YAML that controls it.
- [Share a workflow pack](guides/writing-packs.md) covers manifests, installation and auditing.
- [Name branches and worktrees](guides/workspace-and-knowledge.md) previews a naming convention before a run.

## Review and improve

A reviewer keeps fixing the same mistake. Yunta can surface the pattern in a draft PR. The team checks the cause and decides what the next run should know or test.

![Knowledge informs a run. Outcomes inform a proposal that a person reviews before it becomes guidance.](assets/cycle.svg)

- [Give agents the right knowledge](guides/knowledge-sources.md) traces local files, Git sources and external search.
- [Learn from repeated work](guides/learning.md) follows an outcome pattern into a draft pull request and a better instruction.
- [Read metrics and manage storage](guides/metrics-rag-and-learning.md) helps you investigate rework, failures and cost.

## Run Yunta for a team

- [Connect a team server](guides/server.md) covers authentication, remote clients and schedules.
- [Set organization policy](guides/organizations.md) limits access across projects.
- [Route incoming work safely](guides/ingestion-and-adoption.md) covers duplicates, trust and gradual adoption.
- [Test and queue a pull request](guides/environments-and-merge-queue.md) covers isolated environments, flaky tests and repairs.
- [Coordinate workers and repositories](guides/cluster-and-initiatives.md) covers distributed execution and initiatives.
- [Recover a run or a workspace](guides/recovery.md) covers restarts, migrations, backups and cleanup.

## Technical reference

- [Workflow language and replay](reference/language.md) explains expressions, checks and the event log.
- [Protocol, CLI and MCP](reference/protocol.md) connects the method catalog to integrations and exit codes.
- [Sandbox and provider sessions](explanation/security-and-sessions.md) describes the operating system boundary.
- [Compatibility](compatibility.md) covers clients, providers and release artifacts.
- [Capabilities and scope](roadmap.md) maps product decisions to implementation guides.

[Security policy](../SECURITY.md) · [Contribute and build the manual](../CONTRIBUTING.md) · [Changelog](../CHANGELOG.md) · [Code of conduct](../CODE_OF_CONDUCT.md)
