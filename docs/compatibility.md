# Compatibility Guarantees and Version Matrix

Before upgrading, compare the client and daemon protocol, check the provider CLI on the execution host and [back up the store](guides/recovery.md). Use the platform matrix to choose a [release artifact](https://github.com/eulke/yunta/releases).

## Compatibility promises

Every compatibility promise is enforced by an automated test suite in CI:

| Promise | Automated check |
|---|---|
| An append-only event log is read by every later release, each event kept as written, and replays deterministically in a release that reads every event shape it holds. A release that stops reading a shape names it under **What you change** in [CHANGELOG.md](../CHANGELOG.md), and a run that holds such an event opens for inspection and is never driven. | `crates/engine/tests/replay_corpus.rs` (canonical JSONL event-log corpus and SQLite projection rebuilds) and `crates/store/tests/postgres_s3_contract.rs` (an event the binary does not decode is kept as written, and its run is never driven) |
| A client and a daemon using the same integer `protocol_version` interoperate cleanly, ignoring unknown additive fields and surfacing explicit `incompatible` errors when versions differ. | `TransportContract` across Unix socket, HTTP, and browser client framing (`crates/client`, `crates/server`) |
| Workflow and configuration YAML documents declaring `version: 1` remain valid and statically checkable. | Bundled pack and `version: 1` workflow corpus (`crates/engine/tests/replay_corpus.rs`, `cargo xtask packs`) |
| SQLite and PostgreSQL stores migrate forward cleanly without losing events or projections. | Forward migration suites in `crates/store` |
| Every provider CLI has an explicit supported version range checked at preflight. | `ProviderDeclaration` version ranges (`crates/providers`) |
| Command-line flags and subcommands preserve their meaning across patch releases, and across minor releases from `1.0.0` on. | CLI `--help` stability checks (`crates/cli`) |

## Protocol and schema versioning

- **JSON-RPC protocol:** `protocol_version` is an unsigned integer checked by strict equality during `initialize`; any mismatch fails immediately with `incompatible`. Additive methods and optional JSON fields preserve compatibility within one `protocol_version`, while breaking wire changes increment the integer version.
- **Public schemas:** Document schemas live under `schemas/` and the complete JSON-RPC method catalog lives at `crates/protocol/schemas/methods.json`. Both are generated directly from Rust domain and protocol types and checked in CI via `cargo xtask schema --check`.
- **Event log forward compatibility:** Event records, snapshots, receipts, and persisted configuration layers ignore unknown additive JSON fields during deserialization while YAML parsers continue rejecting unknown keys in authored files. `fold` processes every known variant explicitly and preserves `has_unknown_event` if an event kind or shape this binary does not read is encountered during read-only inspection, whether a newer release wrote it or an earlier one, so a binary never silently corrupts state and never drives that run. Stale or unreadable `run_snapshots` rows automatically fall back to replaying `events_for_run` from sequence 1.
- **Database migrations:** Both `SqliteStore` (WAL mode, locked by `<data_dir>/yunta.db.lock`) and `PostgresStore` execute checksummed forward-only migrations, verify physical schema contracts and `meta.projection_version` before sealing checksums, and fail closed on tampered checksums or newer database versions. Local SQLite daemons can boot into Maintenance Mode for explicit operator recovery via `yunta migrate --apply`, while PostgreSQL deployments run explicit operator migrations via `yunta migrate --apply --postgres-url <DSN>`.

## Provider CLI version matrix

Preflight checks verify the installed provider CLI version before opening a confined session. Versions below the supported floor fail preflight with an actionable upgrade message; versions above the tested range log a warning while continuing.

The [canary workflow](../.github/workflows/canary.yml) installs the newest Claude Code and Codex from their authors' own installers, nightly and before every release, and launches each through the built `yunta` on Linux and macOS with one turn (`yunta provider probe <id> --turn`). A release publishes only when every provider whose API key the repository holds answers ready; [CONTRIBUTING](../CONTRIBUTING.md#ci-and-releases) says when it runs and which secrets it needs.

| Provider | Binary | Supported range | Transport | Confinement |
|---|---|---|---|---|
| Claude Code | `claude` | `>=2.1.0` | Persistent JSON stream + session MCP bridge | macOS Seatbelt / Linux `bwrap` + egress proxy |
| OpenAI Codex | `codex` | `>=0.115.0` | Persistent `app-server` JSON-RPC + session MCP bridge | macOS Seatbelt / Linux `bwrap` + egress proxy |
| Antigravity | `agy` / `antigravity` | `>=1.0.0` | Persistent ACP JSON-RPC + session MCP bridge | macOS Seatbelt / Linux `bwrap` + egress proxy |

## Platform and artifact matrix

| Artifact | Platforms | Capabilities |
|---|---|---|
| `yunta` | macOS (arm64, x64), Linux musl (arm64, x64) | Full CLI, local Unix daemon, remote HTTP server, TUI, embedded web assets, and MCP server |
| `yunta` (Windows client) | Windows (x64) | CLI, TUI, and MCP server connected over HTTPS to a remote Unix team server (no local daemon or engine) |
| `yunta-bridge-github`, `yunta-bridge-jira`, `yunta-bridge-slack` | macOS (arm64, x64), Linux musl (arm64, x64) | Install a [connector](guides/bridges.md) on the host running Yunta in **Settings → Connectors** or manage a standalone program with `yunta bridge install` |
| `yunta-worker` | macOS (arm64, x64), Linux musl (arm64, x64) | Standalone execution worker over `yunta-exec`, fenced by `lease_epoch`, with zero database, forge, or engine links |
| `yunta-desktop` | macOS (arm64), Linux (x64), Windows (x64) | Native desktop app built with GPUI |
| Container images (`ghcr.io/eulke/yunta`, `ghcr.io/eulke/yunta-worker`) | Linux (`amd64`, `arm64`) | Rootless images with `bubblewrap` for team server and cluster worker deployments |
| Protocol schemas & CycloneDX SBOM | Platform-independent | `schemas/` archive, `methods.json`, and CycloneDX SBOM attached to every GitHub Release |

## Retirement policy

- An incompatible change to workflows, the protocol, the event log, or the CLI comes with a minor version while the version starts with `0`, and with a major version from `1.0.0` on. **What you change** in [CHANGELOG.md](../CHANGELOG.md) names each one and what to do about it.
- A release that stops reading an event shape names the shape there. Finish or close the runs that hold it before you upgrade, because the next release opens them for reading only.
- Security advisories are audited daily in CI and before every release publication via `cargo deny check advisories`.

[Install Yunta](guides/configure.md) · [Inspect a protocol response](reference/protocol.md)
