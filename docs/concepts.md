# Core Concepts

Yunta turns multi-step coding work into explicit, repeatable workflows where agents draft and implement changes, the engine verifies proof, and people make decisions at declared gates.

## Workflows and packs

A **workflow** is a YAML file checked into the repository or installed from a **pack**. It declares:

- **Nodes:** agent sessions, task fan-outs, shell commands, guards, and human gates.
- **Routes:** deterministic transitions based on typed expressions over artifacts, criteria outcomes, and gate answers.
- **Criteria:** machine-checked proofs (tests, linters, builds, custom commands) evaluated by the engine outside the agent's write scope.

Static checking (`check`) validates syntax, types, expressions, routes, and permissions before any session launches.

## Runs and event-sourced replay

A **run** executes one workflow against a repository request. Every transition, tool call, gate decision, criterion verdict, and commit appends a structured event to an append-only log.

Folding the event log produces the complete run state. Because replay is deterministic, stopping a daemon, recovering from a crash, or opening a run from another client yields the exact same view.

## Evidence and judgments

Yunta separates authoring from verification:

- **Protected proof:** Tests, specifications, workflow definitions, and `.git` stay read-only to agent sessions where declared.
- **Closing judgment:** Before a node closes, the engine evaluates its declared criteria against the session's changes.
- **Delivery judgment:** Before shipping a pull request, the engine evaluates delivery criteria cleanly so poisoned build caches or modified fixtures cannot pass silently.

## Gates and notes

A **gate** pauses a run for a human choice (such as approving a plan, choosing depth, or requesting revisions). People can leave targeted notes on specific artifacts or tasks; the engine tracks each note until an agent answers it explicitly.

## Confinement and workspaces

Every agent session runs in an isolated git worktree inside an operating-system sandbox:

- **Filesystem confinement:** Only declared writable paths (such as the session tree and provider runtime state) accept writes; protected paths remain read-only; the user's home directory is unreadable by default (`private-home`) except for declared toolchains and provider credentials.
- **Network confinement:** Direct network access is denied; outbound traffic passes through a per-session egress proxy restricted to an explicit host allowlist.
- **Fresh environment:** Child processes never inherit the ambient environment of the daemon or caller.

See [SECURITY.md](../SECURITY.md) for the exact threat model and measured boundaries.

## Deployment profiles

Yunta scales across three operational profiles using the same workflow language and JSON-RPC protocol:

1. **Local workstation:** A single daemon manages local worktrees and confined sessions for CLI, terminal UI, web UI, desktop app, and MCP clients.
2. **Team server:** A shared Unix server exposes authenticated HTTPS/WebSocket APIs, Postgres/S3-backed storage, organization policies, and GitHub, Jira, and Slack bridges.
3. **Distributed cluster:** Control plane instances schedule confined execution onto standalone `yunta-worker` nodes with isolated ephemeral test environments and PR-only merge queues.
