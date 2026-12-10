# Yunta

Yunta is a workflow engine for software teams working with coding agents. You declare the steps of a change, the criteria that prove it works, and the gates where a person decides; the engine enforces every check in confined workspaces and derives every run state from an append-only event log.

## Why Yunta

- **Evidence over trust:** Declared criteria and delivery judgments decide when work is complete. Agents do not grade their own proof or bypass failing checks.
- **Confinement by default:** Every agent session runs inside an operating-system sandbox (`sandbox-exec` on macOS, `bwrap` on Linux) with a fresh environment, a private home directory, and a per-session egress proxy allowing only declared hosts.
- **Deterministic replay:** Every run is an append-only event log. Crash recovery, inspection, receipts, and UI views derive from folding that log.
- **One daemon, calm interfaces:** The CLI, terminal UI, web UI, desktop app, MCP server, and external bridges all speak one JSON-RPC protocol. Every interface shows the same facts and records the same audit trail.
- **Workflows live in git:** YAML workflows are statically checked before a token is spent and can be edited as text or on a visual canvas that preserves comments and key order.

## Manual map

Start from product concepts and move into hands-on usage and technical reference:

- [Manual Home](docs/index.md) — navigation across overview, guides, and technical reference.
- [Tutorial](docs/tutorial.md) — hands-on walkthrough from `yunta init` through plan review notes, forge sync, receipt verification, and `yunta mcp`.
- [Core Concepts](docs/concepts.md) — plain-language guide to workflows, runs, gates, evidence, confinement, workspaces, and deployment profiles.
- [Workflow Language & Store Reference](docs/reference/language.md) — YAML workflow syntax, typed expressions, static check rules, bundled packs (`starter`, `fragua`), and SQLite event store.
- [Protocol Reference](docs/reference/protocol.md) — JSON-RPC 2.0 handshake, method catalog, structured errors, and CLI/MCP parity.
- [Confinement & Provider Sessions](docs/explanation/security-and-sessions.md) — OS sandbox backends, egress proxy, session MCP bridge, and persistent Claude Code, Codex, and Antigravity drivers.
- [Public Roadmap](docs/roadmap.md) — live capability tracker showing what is `Available`, `In progress`, and `Planned`.
- [Security Model](SECURITY.md) — threat model, operating-system confinement guarantees, measured credential reachability, and vulnerability reporting.
- [Contributing](CONTRIBUTING.md) — local setup, fast verification tiers, and pull request workflow.

## License

Apache 2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
