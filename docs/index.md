# Yunta Manual

This manual documents Yunta from product overview down to technical guarantees. It evolves in lockstep with the codebase so every page reflects current behavior.

## 1. Product overview

- [Core Concepts](concepts.md) — workflows, runs, gates, evidence, operating-system confinement, hermetic workspaces, and deployment profiles.
- [Public Roadmap](roadmap.md) — live capability status (`Available`, `In progress`, `Planned`).

## 2. Security and operation

- [Security Model](../SECURITY.md) — threat model, macOS Seatbelt and Linux bubblewrap confinement, egress proxy policy, honest credential-reachability tables, and security disclosure.
- [Confinement and Provider Sessions](explanation/security-and-sessions.md) — OS sandbox architecture, authenticated egress proxy, session MCP bridge, persistent Claude Code, Codex, and Antigravity drivers, and canary verification.
- [Contributing](../CONTRIBUTING.md) — local toolchain, compiler cache setup, tiered verification commands (`quick`, `phase`, `ci`), and code quality standards.

## 3. Technical reference

- [Workflow Language, Contracts, and Event Store](reference/language.md) — workflow YAML structure, node kinds, typed expressions, static check rules, bundled packs (`starter`, `fragua`), event fold, and SQLite store.
- Public JSON Schemas live under `schemas/` (`event`, `public-event`, `failure`, `tasks-document`, `spec-document`, `pack-manifest`, `packs-lock`, `receipt`, `rejudgment-receipt`).
