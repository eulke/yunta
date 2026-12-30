# What do you want to do?

Find a guide or try a working example.

1. [Run without an AI model](tutorial.md#practice-in-a-new-folder) — Start with a file check and a decision.
2. [Connect my project](guides/configure.md#initialize-the-project) — Prepare a Git repository and check prerequisites.
3. [Review a change](guides/web.md#answer-a-decision) — Read the plan or the changes, leave notes on their lines, and answer.
4. [Answer a failure](guides/web.md#answer-a-failure-or-a-limit) — Retry a step, update its agent profile, raise a limit, or stop.
5. [Recover from a failed file check](tutorial.md#recover-from-a-failed-command) — Retry after a command fails.
6. [Verify a receipt](tutorial.md#verify-the-receipt) — Check the recorded outcome against the event log.

## Agents write code. Yunta runs the workflow.

Yunta is a workflow engine for software teams working with coding agents. Keep steps, file scopes, checks, and human decision gates in Git. Give a model one confined job at a time—Yunta evaluates the tests and policies that decide what happens next.

![A workflow in Git runs an editing agent inside an OS sandbox, lets only changes to src/** pass, runs invariant tests outside the agent, and opens human review only on passing checks.](assets/flow.svg)

## The mental model in four pieces

| Concept | What it is | Why it matters |
| --- | --- | --- |
| **Workflow** | A checked YAML graph in `.yunta/workflows/` or a locked pack | Turns ad-hoc prompts into versioned steps, scopes, and routes |
| **Run** | One execution against a Git base commit in an isolated worktree | Confines every agent CLI inside an OS sandbox and egress proxy |
| **Invariant & criteria** | Shell commands and assertions evaluated outside the editing agent | Prevents an agent from marking work done by skipping or editing tests |
| **Gate & receipt** | A named human decision plus an append-only event log | Produces deterministic replay and a cryptographically verifiable receipt |

### How Yunta fits with your agents and CI

| Layer | Owns | Examples |
| --- | --- | --- |
| **Coding agent CLI** | Code analysis, planning, and edits inside one confined session | Claude Code, Codex, Antigravity |
| **Yunta** | Multi-phase routing, OS sandboxes, write scopes, external checks, human gates, and replay | `yunta run`, Studio, the run's thread, MCP |
| **Forge & CI** | Repository hosting, branch protection, and post-PR integration checks | GitHub Actions, GitHub PRs, Jira, Slack |

## See the engine judge three candidates

An issue asks to cap exponential webhook retry delays at **30 seconds (`30000 ms`)** without altering earlier attempts. The agent reports **“Done”** in every run. Compare what the engine allows:

| Candidate | Agent change | Engine check | Invariant | Available decision |
| --- | --- | --- | --- | --- |
| Uncapped shift | `1000 * 2^attempt` | Attempt 10 returns `1024000 ms` | Fails | Retry or stop |
| Weakened test attempt | Edits `tests/retry.sh` | Denied by `scope: ["src/**"]` | Blocked | Retry or stop |
| Bounded 30s cap | `min(1000 * 2^attempt, 30000)` | Attempts 0, 3, 5, and 10 match | Passes | Accept or revise |

## Start here

- [5-minute quickstart (no model)](tutorial.md) — Create a repository, run a shell check, answer a gate, and verify a receipt without an API key.
- [How Yunta works](concepts.md) — Understand phase permissions, deterministic replay, and the single-daemon architecture.
- [Multi-phase walkthrough: webhook retry cap](example.md) — Follow a real bug from read-only plan through protected tests, scoped edit, and review.

## Build workflows

- [Configure a repository](guides/configure.md) — Install Yunta, connect a provider CLI, wire your real test suite, and ship a pull request.
- [See what a run costs and limit it](guides/costs-and-limits.md) — Read the cost of a run, set your prices, and limit dollars, tokens, or both.
- [Workflow gallery and recipes](gallery.md) — Compare starter workflows, explore Fragua's three depths, and reuse proven patterns.
- [Write and test a workflow](guides/writing-workflows.md) — Start with `yunta/workflow-builder` or write the YAML yourself. Trace each step and check the workflow in your project.
- [Share workflow packs](guides/writing-packs.md) — Bundle workflows, prompts, and skills with capability manifests and lockfile audits.
- [Organize projects in a workspace](guides/workspace-and-knowledge.md) — Grant team access, confirm requests and preview Git names.

## Clients and integrations

You can start, follow, and answer the same run from any client, or from a tool your team uses, with a bridge you install.

![The CLI, TUI, web app, desktop app, and MCP connect directly to the Yunta daemon. Optional bridges connect GitHub, Jira, and Slack.](assets/entry-points.svg)

- [Command line (CLI)](guides/cli.md) — Check launch conditions, start a run, and act on a decision from the shell.
- [Interactive terminal (TUI)](guides/tui.md) — Start a run, follow it, answer it, and ask about it from the keyboard.
- [Web app and Studio](guides/web.md) — Follow a run, answer it, ask about it, and edit workflow YAML visually in Studio.
- [Desktop app](guides/desktop.md) — Manage multiple daemons, native notifications, and embedded terminals.
- [Claude Code and Codex (MCP)](guides/mcp.md) — Trigger and monitor Yunta workflows directly from your coding assistant.
- [Connect GitHub, Jira, and Slack](guides/bridges.md) in Settings. Choose the projects you work on from each tool and get updates there.
- [Run connectors on a shared host](guides/connector-administration.md). Verify releases, choose credential stores and delegate access.
- [Add your own connector to Settings](guides/writing-connectors.md). Try a working example and define a card, fields and preferences.
- [Write your own bridge](guides/writing-bridges.md) — Connect any other tool with a program in any language.

## Knowledge and team operations

![Knowledge informs runs; recorded outcomes cluster into draft pull requests that a person reviews before updating guidance.](assets/cycle.svg)

- [Give agents the right knowledge](guides/knowledge-sources.md) — Resolve local playbooks, pinned Git mirrors, and authorized remote search.
- [Learn from repeated work](guides/learning.md) — Turn recurring review findings into draft pull requests and permanent checks.
- [Track metrics and manage storage](guides/metrics-rag-and-learning.md) — Read Health quadrants, configure access ceilings, and run PostgreSQL + S3 storage.
- [Connect a team server](guides/server.md) — Run a shared TLS/OIDC daemon with RBAC tokens, schedules, and signed webhooks.
- [Set organization policy](guides/organizations.md) — Set the providers, models, networks, limits of cost and approvals every repository follows.
- [Route incoming work safely](guides/ingestion-and-adoption.md) — Deduplicate webhooks, guard untrusted inputs, and promote adoption levels.
- [Test and queue a pull request](guides/environments-and-merge-queue.md) — Provision ephemeral environments, diagnose flaky tests, and run the PR-only merge queue.
- [Coordinate workers and initiatives](guides/cluster-and-initiatives.md) — Scale isolated `yunta-worker` pools and orchestrate multi-repository rollouts.
- [Recover a run or workspace](guides/recovery.md) — Restart daemons, run storage migrations, resume interrupted runs, and restore backups.

## Technical reference

- [Workflow language and replay](reference/language.md) — YAML schema, typed inputs, expressions, sub-workflow calls, limits of cost and tokens, and fold replay.
- [CLI and configuration reference](reference/cli-and-config.md) — Complete `yunta` command map, global flags, environment variables, and configuration layers.
- [Protocol and MCP reference](reference/protocol.md) — JSON-RPC 2.0 methods, live subscriptions, structured errors, MCP tools, and exit codes.
- [Sandbox and provider sessions](explanation/security-and-sessions.md) — OS confinement, egress proxy, secret redaction, and persistent provider drivers.
- [Compatibility guarantees](compatibility.md) — Protocol and schema versioning, supported provider CLI ranges, and release artifacts.
- [Capabilities and scope](roadmap.md) — Operational modes, shared responsibilities, and clear boundaries to plan for.

[Security policy](../SECURITY.md) · [Contribute and build the manual](../CONTRIBUTING.md) · [Changelog](../CHANGELOG.md) · [Code of conduct](../CODE_OF_CONDUCT.md)
