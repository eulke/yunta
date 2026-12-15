# Agents write code. Yunta runs the workflow.

Yunta is a workflow engine for software teams. Keep the steps, checks and human decisions in Git. Give a model one job at a time. When it hands back a change, Yunta runs the checks that decide what happens next.

## What does “done” mean?

A shopper spends **$50**. Shipping should be free. The agent reports **“Done”** in both runs.

| Patch | Condition | Shipping at $50 | Test | Available decision |
| --- | --- | --- | --- | --- |
| First patch | `total > 50` | $5 | Fails | Retry or stop |
| Corrected patch | `total >= 50` | $0 | Passes | Accept or revise |

[Follow the two runs](example.md) · [Try a workflow without a model](tutorial.md)

## Start with a request

On a GitHub issue or Jira ticket, a single comment can start the work with the description already attached. A Slack command can start a run and bring the review back to the conversation.

![A bridge takes the request to Yunta and sends decisions back to the source.](assets/bridge.svg)

- [Why the engine owns the workflow](concepts.md) explains what stays predictable when you change models.
- [Start in GitHub, Jira or Slack](guides/bridges.md) shows how a ticket becomes a run and where the answer goes.
- [From a failed check to review](example.md) follows the shipping change through both outcomes.
- [Your first local run](tutorial.md) takes you from an empty project to a verified receipt.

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

- [Review in the browser](guides/web.md) takes you through a diff and the visual workflow editor.
- [Work in the terminal](guides/tui.md) covers keyboard navigation and review notes.
- [Use the desktop app](guides/desktop.md) connects local and remote workspaces.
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
