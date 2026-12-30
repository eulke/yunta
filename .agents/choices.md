# Design Choices and Non-Goals

## Durable choices

- **Single daemon, thin interfaces:** The CLI, terminal UI, web UI, desktop app, MCP server, and external bridges all speak one JSON-RPC protocol (`yunta-protocol`) over `yunta-client`. Business logic lives once in the daemon and pure domain crates.
- **Five things for any bridge:** The core offers a name, work with labels and facts, requests for a person, references, and events. Whether something belongs there has one test: a bridge that nobody has written, for a tool nobody has heard of, uses it as it is. Rejected: a field, a table or a rule for what only one tool has (a channel, a thread, a button), also under a neutral name.
- **Append-only event log as source of truth:** Every run state is derived deterministically by folding recorded events. Tables derived from the log are rebuildable indexes, never independent truth. Three tables of a run hold what no event says, so a rebuild leaves them alone and only a backup brings them back: `run_voice`, the words of its agents, `opened_places`, what a person opened in a review, and `side_chat`, what a person asked about it and was told. The engine reads none of them to decide what a run does.
- **A run is one thread with one box:** Every screen shows a run from top to bottom, and one box takes every message and every answer. Rejected: a tab or a screen for each kind of thing (the live output, a review, the receipt), which parts a question from what it is about and lets each screen order a run its own way.
- **One OS box per session, proxy-only egress:** Yunta wraps the entire agent CLI and its children in one Seatbelt or bubblewrap profile with a fresh environment and a per-session egress proxy. On macOS, a nested box fails inside an outer Seatbelt profile, so the CLI's inner sandbox is disabled inside Yunta's outer box.
- **The macOS box starts closed:** `(deny default)`, with an entry for each thing a common tool stops without. Rejected: an open profile with a list of denials. macOS has thousands of services, each one may act for the box from outside it, and nobody can list them all.
- **What a box hides does not exist:** It answers `No such file or directory` on both systems. Rejected: `Operation not permitted`, which stops every tool that looks for an optional file of the person, and tells which files are there.
- **The box opens the worktree, not the `scope`:** The broker holds the `scope` for the file tools of an agent, and the audit after the step holds it for everything. Rejected: a box that opens the `scope` alone, where no build or test runs, because each writes its output outside it.
- **Private home by default:** Sessions read system paths plus explicit `readable` entries (provider credentials/state and project toolchains), keeping the user's home directory unreadable unless `permissions.read.mode` is explicitly relaxed.
- **Visual workflow canvas over YAML source:** The workflow files in git remain the canonical editable format. The canvas edits YAML via span-preserving AST patches so comments and key ordering stay intact without introducing a second workflow format.
- **Windows ships clients only:** The `yunta` CLI and desktop app build and test on Windows as remote clients talking to a Unix daemon or server. Engine, store, sandbox, and worker crates target Unix.
- **Single-source CI workflow:** All CI jobs live in one table in `xtask/src/ci.rs`, which both runs matching jobs locally (`cargo xtask ci`) and renders `.github/workflows/ci.yml`.
- **Shared visual tokens, native platform hosts:** Every surface consumes `surco-tokens` for color, typography, spacing, and motion while choosing its native UI stack (`ratatui` over `surco-tty` for `yunta-tui`, `gpui` directly for `yunta-desktop`, React + TypeScript for `web/`, and `surco-core` documents for CLI, MCP, and bridges).
- **Models come from the CLIs, never from a table in Yunta:** Each CLI lists its own models under the launch a session of it gets, and Yunta keeps the last answer. A table of models is out of date the day a provider publishes one. Starter configurations name no version, and the concrete model of each session is recorded into the event log, `RunView`, and `Receipt`.

## Explicit non-goals

- **No verification off switch:** Criteria and delivery judgments cannot be bypassed with a skip flag; failing criteria route back to fixing or stop for a human decision.
- **Workflow secrets stay separate from connector credentials.** Workflows receive secrets through explicit `secrets` or `env.pass` declarations or off-machine gateway tokens. The engine does not resolve workflow secrets from the host's connector stores.
- **The connector catalog is private.** An operator decides which programs can run as the daemon user. A public marketplace needs publisher verification, a distribution channel and a way to withdraw unsafe releases.
- **No crates.io or npm publishing:** Yunta distributes standalone binaries, container images, desktop bundles, and generated JSON Schema protocol contracts.
- **No runtime-embedded LLM SDKs:** Yunta orchestrates existing provider CLIs (Claude Code, Codex, Antigravity) through their native structured protocols.
