# Design Choices and Non-Goals

## Durable choices

- **Single daemon, thin interfaces:** The CLI, terminal UI, web UI, desktop app, MCP server, and external bridges all speak one JSON-RPC protocol (`yunta-protocol`) over `yunta-client`. Business logic lives once in the daemon and pure domain crates.
- **Append-only event log as source of truth:** Every run state is derived deterministically by folding recorded events. Derived SQLite/Postgres tables are rebuildable indexes, never independent truth.
- **One OS box per session, proxy-only egress:** Yunta wraps the entire agent CLI and its children in one Seatbelt or bubblewrap profile with a fresh environment and a per-session egress proxy. On macOS, a nested box fails inside an outer Seatbelt profile, so the CLI's inner sandbox is disabled inside Yunta's outer box.
- **Private home by default:** Sessions read system paths plus explicit `readable` entries (provider credentials/state and project toolchains), keeping the user's home directory unreadable unless `permissions.read.mode` is explicitly relaxed.
- **Visual workflow canvas over YAML source:** The workflow files in git remain the canonical editable format. The canvas edits YAML via span-preserving AST patches so comments and key ordering stay intact without introducing a second workflow format.
- **Windows ships clients only:** The `yunta` CLI and desktop app build and test on Windows as remote clients talking to a Unix daemon or server. Engine, store, sandbox, and worker crates target Unix.
- **Single-source CI workflow:** All CI jobs live in one table in `xtask/src/ci.rs`, which both runs matching jobs locally (`cargo xtask ci`) and renders `.github/workflows/ci.yml`.
- **Shared visual tokens, native platform hosts:** Every surface consumes `surco-tokens` for color, typography, spacing, and motion while choosing its native UI stack (`ratatui` over `surco-tty` for `yunta-tui`, `gpui` directly for `yunta-desktop`, React + TypeScript for `web/`, and `surco-core` documents for CLI, MCP, and bridges).
- **Models come from the CLIs, never from a table in Yunta:** Each CLI lists its own models under the launch a session of it gets, and Yunta keeps the last answer. A table of models is out of date the day a provider publishes one. Starter configurations name no version, and the concrete model of each session is recorded into the event log, `RunView`, and `Receipt`.

## Explicit non-goals

- **No verification off switch:** Criteria and delivery judgments cannot be bypassed with a skip flag; failing criteria route back to fixing or stop for a human decision.
- **No external secret-manager integration:** Secrets enter via explicit `secrets` or `env.pass` declarations or off-machine key-through-gateway tokens, not built-in Vault/1Password/KMS clients.
- **No crates.io or npm publishing:** Yunta distributes standalone binaries, container images, desktop bundles, and generated JSON Schema protocol contracts.
- **No runtime-embedded LLM SDKs:** Yunta orchestrates existing provider CLIs (Claude Code, Codex, Antigravity) through their native structured protocols.
