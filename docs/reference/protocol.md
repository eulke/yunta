# Protocol Reference

Every Yunta interface (CLI, control MCP, and interactive hosts) talks to the daemon over the same versioned JSON-RPC 2.0 protocol (`protocol_version: 1`). The machine-readable method catalog lives in [methods.json](../../crates/protocol/schemas/methods.json) and is kept synchronized by `cargo xtask schema --check`.

## Handshake and surfaces

Connections open with `initialize`, supplying `protocol_version`, `client_name`, `client_version`, and `surface` (`cli`, `tui`, `mcp`, `web`, `desktop`, `bridge`). Incompatible protocol versions fail immediately with `incompatible`.

Every event recorded by the daemon carries the originating `surface` in `actor.via`. Running the same workflow sequence through CLI and through MCP yields identical event logs apart from `actor.via`.

## Method groups

| Group | Methods |
|---|---|
| Transport (internal) | `initialize`, `subscribe`, `unsubscribe`, `worker.register`, `worker.claim`, `worker.heartbeat`, `worker.append_events`, `worker.voice_stream`, `worker.control_stream`, `worker.release`, `blob.presign_put`, `blob.presign_get` |
| Project | `project.init`, `project.list`, `project.add`, `project.remove`, `project.get` |
| Workflows & Schemas | `workflow.list`, `workflow.get`, `workflow.check`, `workflow.graph`, `workflow.save`, `document.shape` |
| Runs | `run.preflight`, `run.start`, `run.get`, `run.list`, `run.stop`, `run.resume`, `run.close`, `run.delete`, `run.prune`, `run.grant`, `run.sync`, `run.events`, `run.receipt`, `run.stats`, `run.verify` |
| Decisions & Notes | `decision.list`, `decision.get`, `decision.note`, `decision.resolve` |
| Sessions | `session.steer`, `session.interrupt` |
| Packs | `pack.add`, `pack.update`, `pack.remove`, `pack.list`, `pack.audit`, `pack.new` |
| Providers & Config | `provider.list`, `provider.models`, `provider.status`, `config.get`, `config.check`, `config.save` |
| Daemon & Sandbox | `daemon.status`, `daemon.restart`, `daemon.stop`, `daemon.gc`, `daemon.rebuild`, `daemon.backup`, `daemon.diagnose`, `box.run` |
| Auth & Schedules | `token.create`, `token.list`, `token.revoke`, `schedule.list`, `schedule.set`, `schedule.remove`, `schedule.fire` |
| Public Events & Webhooks | `events.since`, `events.ack`, `webhook.list`, `webhook.set`, `webhook.remove` |
| Organization Policy & Audit | `policy.status`, `policy.save`, `audit.export` |
| Workspace & Knowledge | `workspace.preview`, `knowledge.sources`, `knowledge.resolve`, `knowledge.search`, `knowledge.get`, `knowledge.sync` |
| Ingestion & Adoption | `ingestion.submit`, `adoption.status`, `adoption.promote` |
| Metrics & Learning | `metrics.summary`, `metrics.flaky`, `metrics.export`, `learning.signals`, `learning.proposals`, `learning.dismiss`, `learning.trigger`, `learning.purge_run`, `learning.purge_actor` |
| PR-Only Merge Queue | `merge_queue.enqueue`, `merge_queue.status`, `merge_queue.pause`, `merge_queue.resume`, `merge_queue.evict`, `merge_queue.verify` |
| Initiatives & Deployment | `initiative.define`, `initiative.check`, `initiative.start`, `initiative.get`, `initiative.list`, `initiative.pause`, `initiative.resume`, `initiative.abort`, `deployment.status` |

## Structured errors

Errors never carry free-form prose from the daemon; `yunta-render` turns structured `ProtocolError` values (`code`, `rule`, `data`, `fix`) into human-readable output across every surface.

Closed error codes: `invalid`, `not_found`, `conflict`, `refused`, `forbidden`, `unauthenticated`, `incompatible`, `unavailable`, `internal`.

## Control MCP parity

`yunta mcp` exposes every non-internal method in the catalog as an MCP tool named `<group>_<action>` (for example `run_start`, `decision_note`, `decision_resolve`). Every tool advertises its generated JSON Schema parameter contract in `tools/list`, and calls share a single persistent daemon connection across invocations. Each call returns:

- `structuredContent` — the exact protocol JSON view.
- `content` — Markdown prose rendered from the same `yunta-render` `Doc` via `surco-markdown`.
