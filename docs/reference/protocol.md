# Protocol and MCP reference

Every Yunta surface—CLI, TUI, web app, desktop app, control MCP server, and external bridges—speaks the same versioned JSON-RPC 2.0 protocol (`protocol_version: 1`). The machine-readable method catalog lives in [methods.json](../../crates/protocol/schemas/methods.json) and is verified in CI by `cargo xtask schema --check`.

![Yunta clients, MCP clients, and optional bridges connect to one daemon over JSON-RPC 2.0.](../assets/architecture.svg)

## Handshake and connection rules

Every session starts with `initialize`, supplying `protocol_version`, `client_name`, `client_version`, `surface` (`cli`, `tui`, `mcp`, `web`, `desktop`, `bridge`), and optional absolute `project_root` on local Unix sockets:

- **Version check:** Any mismatch against `protocol_version: 1` fails immediately with `incompatible`.
- **Remote isolation:** Supplying `project_root` on HTTP or WebSocket connections fails closed with `forbidden` (`remote_project_root_forbidden`).
- **Unregistered directories:** Local Unix connections from an unregistered non-git directory fail project-scoped methods with `refused` (`unregistered_project_root`) until initialized or added with `project.add`.
- **Criterion scope capability:** Clients supporting both `approve_base` (waive base proof only) and `approve` (waive full criterion) advertise `supports_criterion_scopes: true`. When both options exist, servers refuse approval without this flag while leaving decline available.

## Core method map

| Domain | Methods | Key contract rules |
| --- | --- | --- |
| **Setup & projects** | `project.init`, `project.add`, `project.list`, `project.show` | `project.init` supports `{ force, dry_run }`, refuses `/` and `$HOME` (`unsafe_project_root`), and redacts host paths to logical names on remote calls. |
| **Readiness & runs** | `run.preflight`, `run.start`, `run.get`, `run.list`, `run.events`, `run.receipt`, `run.verify` | `run.preflight` supports `mode: "readiness"` (validates env, config, gateway reachability without executing `auth.secret`, and defaults without blocking on missing form inputs, reporting `gateway_unavailable` when unreachable) or `"launch"`. `run.list` and `run.events` support cursor pagination; `events.since` and `audit.export` clamp pages to 1,000 rows. |
| **Decisions & notes** | `decision.get`, `decision.note`, `decision.resolve`, `decision.mark_opened` | `decision.note` accepts one note or an atomic `batch` array (all items validate uniforms and anchors before appending). `decision.resolve` enforces `expected_revision` compare-and-swap in one transaction; identical retries by the same actor return the current run idempotently. Optional `return_after_commit: true` acknowledges immediately before execution resumes. |
| **Config & migrations** | `config.get`, `config.check`, `config.save`, `migration.plan`, `migration.apply` | `config.check` returns structured diagnostics (`ok: false`) rather than transport errors. `config.save` requires `admin` and preserves `0644` on project config and `0600` on personal config. Remote callers cannot access `scope: "person"` or arbitrary host paths. Migrations use compare-and-swap revisions and preserve YAML comments. |
| **Providers & box** | `provider.list`, `provider.status`, `provider.models`, `box.run` | `provider.status` includes static `ProviderGatewayStatusView` (`id`, `origin`, `access`, `direct_egress`, `state`) non-blockingly. `box.run` accepts `{ command, provider? }` to test a provider's gateway confinement without injecting secrets. `provider.models` tags `source` (`live`, `observed`, `rolling_aliases`, `unavailable`) and invalidates Codex discovery cache on binary, policy, or gateway changes. |
| **Merge queue & blobs** | `merge_queue.enqueue`, `merge_queue.status`, `blob.presign_put`, `blob.presign_get` | `merge_queue.enqueue` validates `project_id` consistency (`run_project_mismatch`). `blob.presign_put` requires exact `max_bytes` matching payload length (`content-length` signed in SigV4). |

### Scoping, isolation, and multi-task details

- **Project-scoped tokens:** Enforce `forbidden` (`project_scope_denied`) uniformly across projects, workflows, runs (including short ULID suffixes), decisions, schedules, outbox streams, ingestion, knowledge, metrics, learning, merge queue, initiatives, workers, blobs, and live subscriptions. Organization-wide control-plane RPCs require an unscoped operator token.
- **Remote gateway redaction:** Remote `config.get`, `provider.status`, `run.events`, `run.receipt`, and `run.verify` redact `ca_bundle` paths, dynamic `env`/`file`/`exec` gateway URLs, and built-in loopback gateway origins while leaving durable logs intact.
- **Delegated bridge actions:** Validate caller identity, project scope, approver policy, target decision state, note anchors, and option validity before consuming `webhook_event_id`.
- **Multi-task qualification:** When two executing nodes share a task name, `run.get` qualifies task rows as `<node>/<task>` (for example `build/edit` and `verify/edit`); delivery uses the same prefix for colliding criteria. Simultaneous human scope requests or criterion contests carry separate decision IDs and can resolve in any order.
- **Token and turn accounting:** `turn_started.allocation` binds to `turn_finished.metrics.start` so late receipts update totals without releasing capacity held by sibling turns. A command worker lease cannot start provider turns or settle token reservations.

## Structured errors

The daemon never emits unstructured error prose. Every error carries typed fields (`code`, `rule`, `data`, `fix`) defined in [error.rs](../../crates/protocol/src/error.rs) so CLI, TUI, Web, Desktop, and MCP render consistent messages and recovery hints.

## Live subscriptions

Clients call `subscribe` and `unsubscribe` over a local socket or remote WebSocket (`/ws`). Server pushes arrive as JSON-RPC notifications with method `subscription.event` and a tagged payload (`run_changed`, `run_deleted`, `run_voice`, `decisions_changed`, `merge_queue_changed`, `initiatives_changed`, or `resync_required`). Unknown topics fail closed with `unknown_topic`.

| Topic | Events delivered |
| --- | --- |
| `runs` | Run lifecycle transitions and tenant-scoped `run_deleted` notices across accessible projects |
| `run:<run_id>` | State transitions for one run |
| `run:<run_id>/voice` | Live agent output and tool activity on an isolated channel so voice bursts never evict state frames (clients join consecutive fragments sharing session and turn) |
| `decisions` | Open decision updates (emits `decisions: []` when the last decision closes) |
| `merge_queue` | Merge queue status snapshots |
| `initiatives` | Multi-repository initiative state changes |

If a client lags behind the state channel, the daemon emits `resync_required` (`topic: "*"`, `reason: "broadcast_lagged"`) so the client refreshes cached queries immediately.

## TypeScript SDK

`cargo xtask sdk` generates strict TypeScript client types at [generated.ts](../../web/src/protocol/generated.ts) directly from [methods.json](../../crates/protocol/schemas/methods.json). CI verifies byte-for-byte freshness with `cargo xtask sdk --check`.

## Control MCP server (`yunta mcp`)

`yunta mcp` exposes every non-internal RPC method as an MCP tool named `<group>_<action>` (such as `run_start`, `decision_note`, `decision_resolve`, `workflow_graph`) over a persistent daemon connection with strict JSON Schema validation and zero type coercion. (Agents running *inside* a workflow receive separate [session tools](../explanation/security-and-sessions.md).)

Each successful MCP tool call returns:

- **`structuredContent`:** exact protocol JSON payload.
- **`content`:** human-readable Markdown (or canonical Mermaid syntax for `workflow_graph` with `format: "mermaid"`).

| JSON-RPC code | Meaning |
| --- | --- |
| `-32601` | Unknown tool name |
| `-32602` | Invalid parameter types, partial note anchors, conflicting flags, or workflow/run mismatch |
| `-32001` | Refused note anchor, out-of-bounds passage, unknown part, or empty note body |
| `-32002` | Step-1 confirmation required or stale `confirmation_token` on `decision_resolve` (returns consequences, live `review_rev`, and a single-use token for step 2) |
| `-32003` | Policy, RBAC, or authentication refusal |
| `-32004` | Missing run, decision, workflow, or file |
| `-32005` | Unavailable or conflicting live daemon action |

## CLI output modes and exit codes

The CLI supports four deterministic output modes: TTY ANSI (highlighting the shortest unique run ID suffix), live TTY (`--follow`), headerless tab-separated (`--tsv`), and typed JSON (`--json`).

| Exit code | Meaning |
| --- | --- |
| `0` | Success |
| `1` | Policy, retention, verification, readiness, configuration/workflow preflight blocker, or runtime refusal (`doctor --box -- <cmd>` forwards the confined command's non-zero code) |
| `2` | Invalid arguments, ambiguous run ID, unknown workflow/file, `input_invalid` preflight blocker, invalid `--gate`/`--runner` override, or non-interactive `prune` without `--dry-run`/`--apply` |
| `3` | Attached run or `status --follow` paused cleanly on a waiting human gate |
| `130` | Interrupted by `SIGINT` |

[CLI and configuration reference](cli-and-config.md) · [Connect a team server](../guides/server.md) · [Workflow language and replay](language.md)
