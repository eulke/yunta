# Compatibility Guarantees and Version Matrix

Yunta treats persisted event logs, workflow documents, protocol contracts, database schemas, and command-line interfaces as durable contracts across releases.

## Compatibility promises

Every compatibility promise is enforced by an automated test suite in CI:

| Promise | Automated check |
|---|---|
| An append-only event log written by a published release can always be read and replayed deterministically. | `crates/engine/tests/replay_corpus.rs` (canonical JSONL event-log corpus and SQLite projection rebuilds) |
| A client and a daemon sharing the same protocol major version (`1`) interoperate cleanly, ignoring unknown additive fields and surfacing explicit version mismatches across major boundaries. | `TransportContract` across Unix socket, HTTP, and browser client framing (`crates/client`, `crates/server`) |
| Workflow and configuration YAML documents declaring `version: 1` remain valid and statically checkable. | Bundled pack and `version: 1` workflow corpus (`crates/engine/tests/replay_corpus.rs`, `cargo xtask packs`) |
| SQLite and PostgreSQL stores migrate forward cleanly without losing events or projections. | Forward migration suites in `crates/store` |
| Every provider CLI has an explicit supported version range checked at preflight. | `ProviderDeclaration` version ranges (`crates/providers`) and `cargo xtask canary` |
| Command-line flags and subcommands preserve their meaning across minor and patch releases. | CLI `--help` stability checks (`crates/cli`) |

## Protocol and schema versioning

- **JSON-RPC protocol:** `protocol_version` uses `major.minor` (currently `1.0`). Clients and daemons negotiate versions during `initialize`. Additive methods and optional fields increment the minor number; incompatible wire changes increment the major number.
- **Public schemas:** Document schemas live under `schemas/` and the complete JSON-RPC method catalog lives at `crates/protocol/schemas/methods.json`. Both are generated directly from Rust domain and protocol types and checked in CI via `cargo xtask schema --check`.
- **Event log forward compatibility:** Event records serialize as JSON envelopes carrying `(run, seq, at, actor, body)`. `fold` processes every known variant explicitly and preserves `has_unknown_event` if a newer event kind is encountered during read-only inspection so older binaries never silently corrupt state.
- **Database migrations:** Both `SqliteStore` (WAL mode) and `PostgresStore` execute numbered forward-only migrations and verify schema compatibility at startup.

## Provider CLI version matrix

Preflight checks verify the installed provider CLI version before opening a confined session. Versions below the supported floor fail preflight with an actionable upgrade message; versions above the tested range log a warning while continuing.

| Provider | Binary | Supported range | Transport | Confinement |
|---|---|---|---|---|
| Claude Code | `claude` | `>=2.1.0` | Persistent JSON stream + session MCP bridge | macOS Seatbelt / Linux `bwrap` + egress proxy |
| OpenAI Codex | `codex` | `>=0.115.0` | Persistent `app-server` JSON-RPC + session MCP bridge | macOS Seatbelt / Linux `bwrap` + egress proxy |
| Antigravity | `agy` / `antigravity` | `>=1.0.0` | Persistent ACP JSON-RPC + session MCP bridge | macOS Seatbelt / Linux `bwrap` + egress proxy |

## Platform and artifact matrix

| Artifact | Platforms | Capabilities |
|---|---|---|
| `yunta` | macOS (arm64, x64), Linux musl (arm64, x64) | Full CLI, local Unix daemon, remote HTTP server, TUI, embedded web assets, MCP server, and bridges |
| `yunta` (Windows client) | Windows (x64) | CLI, TUI, and MCP server connected over HTTPS to a remote Unix team server (no local daemon or engine) |
| `yunta-worker` | macOS (arm64, x64), Linux musl (arm64, x64) | Standalone execution worker over `yunta-exec`, fenced by `lease_epoch`, with zero database, forge, or engine links |
| `yunta-desktop` | macOS (arm64, x64), Linux (x64), Windows (x64) | Native hardware-accelerated desktop application over `surco-desktop` |
| Container images (`ghcr.io/eulke/yunta`, `ghcr.io/eulke/yunta-worker`) | Linux (`amd64`, `arm64`) | Rootless images with `bubblewrap` for team server and cluster worker deployments |
| Protocol schemas & CycloneDX SBOM | Platform-independent | `schemas/` archive, `methods.json`, and CycloneDX SBOM attached to every GitHub Release |

## Retirement policy

- Incompatible workflow, protocol, or CLI changes only occur on a major version increment and include an explicit migration path in [CHANGELOG.md](../CHANGELOG.md).
- Security advisories are audited daily in CI and before every release publication via `cargo deny check advisories`.
