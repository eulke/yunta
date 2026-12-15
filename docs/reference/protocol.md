# Protocol Reference

Every Yunta interface (CLI, control MCP, and interactive hosts) talks to the daemon over the same versioned JSON-RPC 2.0 protocol (`protocol_version: 1`). The machine-readable method catalog lives in [methods.json](../../crates/protocol/schemas/methods.json) and is kept synchronized by `cargo xtask schema --check`.

## Handshake and surfaces

Connections open with `initialize`, supplying `protocol_version`, `client_name`, `client_version`, `surface` (`cli`, `tui`, `mcp`, `web`, `desktop`, `bridge`), and optional absolute `project_root` on local Unix-socket connections. Incompatible protocol versions fail immediately with `incompatible`. On remote HTTP and WebSocket transports, supplying `project_root` fails closed with `forbidden` (`remote_project_root_forbidden`). On local Unix connections from an unregistered non-git directory, project-scoped methods refuse with `refused` (`unregistered_project_root`) until initialized as a git repository or registered with `project.add`.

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
| Daemon & Sandbox | `daemon.status`, `daemon.restart`, `daemon.stop`, `daemon.gc`, `daemon.rebuild`, `daemon.backup`, `daemon.diagnose`, `migration.plan`, `migration.apply`, `box.run` |
| Auth & Schedules | `token.create`, `token.list`, `token.revoke`, `schedule.list`, `schedule.set`, `schedule.remove`, `schedule.fire` |
| Public Events & Webhooks | `events.since`, `events.ack`, `webhook.list`, `webhook.set`, `webhook.remove` |
| Organization Policy & Audit | `policy.status`, `policy.save`, `audit.export` |
| Workspace & Knowledge | `workspace.preview`, `knowledge.sources`, `knowledge.resolve`, `knowledge.search`, `knowledge.get`, `knowledge.sync` |
| Ingestion & Adoption | `ingestion.submit`, `adoption.status`, `adoption.promote` |
| Metrics & Learning | `metrics.summary`, `metrics.flaky`, `metrics.export`, `learning.signals`, `learning.proposals`, `learning.dismiss`, `learning.trigger`, `learning.purge_run`, `learning.purge_actor` |
| PR-Only Merge Queue | `merge_queue.enqueue`, `merge_queue.status`, `merge_queue.pause`, `merge_queue.resume`, `merge_queue.evict`, `merge_queue.verify` |
| Initiatives & Deployment | `initiative.define`, `initiative.check`, `initiative.start`, `initiative.get`, `initiative.list`, `initiative.pause`, `initiative.resume`, `initiative.abort`, `deployment.status` |

### Readiness, initialization, and provider model catalogs

- `project.init` accepts `{ force, dry_run }` (`ProjectInitParams`) and returns a typed `ProjectInitView` describing detected providers, test command, toolchain read paths, and generated YAML. Setting `dry_run: true` performs zero disk writes. `project.init` refuses `/` and the user's home directory (`unsafe_project_root`, even when `$HOME/.git` exists) so project initialization never overwrites `~/.yunta/config.yaml`. `project.add` defaults its `path` to the caller's bound local repository when omitted. On remote calls, `project_root` is redacted to the logical project name.
- `run.preflight` returns a `PreflightReport` containing both `errors` strings and structured `issues` (`PreflightIssue` with `PreflightIssueKind` and optional `RemediationAction`) alongside `project_initialized`. Invalid configuration layers and uninitialized repositories fail closed on both `run.preflight` and `run.start`; remote responses redact project paths to `.yunta/config.yaml` and collapse server-side (`machine` / `person`) errors to scope `server` and path `<redacted>`.
- `config.check` returns `WorkflowCheckView` (`ok: false` with diagnostics including `project_not_initialized` or remote-redacted layer errors) rather than throwing transport errors. Remote callers cannot pass host `path` arguments or inspect `scope: "person"`, local `config.check` rejects `..` or relative symlink paths escaping the project root (`config_path_escape`), and `config.save` requires the `admin` role (rejecting `scope: "person"` on remote servers). Project-scope configuration rejects all `secrets:` source bindings (`env`, `file`, and `exec`) and `forge.token` (`config_project_secret_source`, `config_project_forge_token`), monotonically intersects `env.pass` against upper trusted layers (never establishing a fresh ceiling from project scope alone), cannot override an upper-layer `network.upstream_proxy`, cannot loosen `permissions.read.mode`, `permissions.scope_requests`, `defaults.loads`, or upper-layer and built-in resource ceilings, restricts un-ceilinged project `permissions.read.allow` to the closed toolchain allowlist (`KNOWN_PROJECT_TOOLCHAIN_READ_DIRS`), and enforces symlink-free containment (`path_symlink`, with `O_NOFOLLOW | O_NONBLOCK` on project prompts, `context:` files, skills, schedules, pack manifests, and maintenance diagnose) while preserving symlinked personal prompts and `~/.yunta/skills` locally.
- `provider.models` returns `Vec<ProviderModelCatalogView>` tagged with `source` (`live`, `observed`, `rolling_aliases`, `unavailable`), `supports_auto`, `default_model`, `models`, and `note`. Claude reports rolling aliases with passively observed defaults, ACP providers report passively observed models from confined sessions without spawning probes, and Codex runs confined `model/list` discovery inside the OS sandbox (cached with binary-fingerprint invalidation; remote non-admin or project-scoped callers receive cached or passive results only).
- `migration.plan` and `migration.apply` expose advisory lossless configuration upgrades (`config.project.auto_models` and local-only `config.person.auto_models`) under per-path configuration write locks with compare-and-swap `expected_revisions`, removing starter pinned model strings while preserving comments, formatting, and deliberate user pins.
- `run.events` accepts `{ run_id, cursor?, limit? }` (`RunEventsParams`). Supplying `limit` returns a paginated slice and `next_cursor` when more events follow; omitting `limit` returns the full event stream with `next_cursor: null`. `events.since` and `audit.export` clamp page limits to at most 1,000 rows per call, and project-scoped `events.since`/`events.ack` persist reader cursors in per-project stream namespaces.
- `merge_queue.enqueue` resolves `project_id` from explicit input, the run's owning project (treating older runs without a recorded project as `default`), `auth.project`, or the local bound repository, rejecting cross-project mismatches with `invalid` (`run_project_mismatch`) and unregistered explicit projects with `not_found`. `merge_queue.status` defaults omitted `project_id` to a project-scoped token's project. Project-scoped tokens enforce `forbidden` (`project_scope_denied`) uniformly across project, workflow, run (including short run-ID suffix resolution), decision, session, token, schedule, outbox (`events.since` and `events.ack`), ingestion, knowledge, metrics (`GET /metrics` and `metrics.*`), learning, merge-queue, initiative, adoption, deployment, worker, blob, and live subscription operations, while reserving the closed set of organization-wide control-plane RPCs defined by `Method::requires_unscoped_operator` for unscoped operator tokens.
- `blob.presign_put` requires `max_bytes` to equal the exact payload byte length for S3 uploads (signing `content-length` in SigV4; `0` is accepted strictly for the empty SHA-256 digest) and enforces it as a hard upper bound on local `/blobs/{digest}` uploads.
- `decision.note` batches require uniform `run_id`, `decision_id`, and `delegated_actor` across every item in the batch (`mixed_run_id`, `mixed_decision_id`, `mixed_delegated_actor`). Delegated bridge approvals validate caller identity, project scope, approver policy, target run/decision state, note anchors, cap/policy rules, and option validity before consuming `webhook_event_id`.

### Decision note batches and revision checks

- `decision.note` accepts either a single note object (`run_id`, `decision_id`, `part`, optional `passage`, `text`) or an atomic `batch` array of note objects (`{ "batch": [...] }`). Every item in `batch` is validated against the live decision before any event appends; if any item fails validation, zero notes are persisted.
- `decision.resolve` accepts an optional `expected_revision` integer (optimistic compare-and-swap against the run's current event sequence). When supplied and lower than the live revision, the daemon rejects the resolution with `conflict` (`stale_review_revision`) even if the chosen option matches an already-resolved decision.

## Structured errors

Errors never carry free-form prose from the daemon; `yunta-render` turns structured `ProtocolError` values (`code`, `rule`, `data`, `fix`) into human-readable output across every surface.

Closed error codes: `invalid`, `not_found`, `conflict`, `refused`, `forbidden`, `unauthenticated`, `incompatible`, `unavailable`, `internal`.

## Live subscriptions

Clients call `subscribe` and `unsubscribe` over a local socket or authenticated remote WebSocket (`/ws`) to receive real-time push updates. Every server-pushed notification uses the single JSON-RPC 2.0 notification method `subscription.event` carrying a tagged `SubscriptionEvent` payload (`kind`: `run_changed`, `run_voice`, `decisions_changed`, `merge_queue_changed`, or `initiatives_changed`).

Public subscription topics:

- `runs` — run lifecycle changes across projects.
- `run:<run_id>` — state transitions for a specific run.
- `run:<run_id>/voice` — streaming agent voice lines for a specific run.
- `decisions` — open decision updates (emitting an empty `decisions: []` frame when the final open decision resolves).
- `merge_queue` — merge queue status snapshots.
- `initiatives` — multi-repository initiative state changes.

## TypeScript SDK

`cargo xtask sdk` generates the strict TypeScript client definitions at [generated.ts](../../web/src/protocol/generated.ts) directly from [methods.json](../../crates/protocol/schemas/methods.json), including `PROTOCOL_METHODS`, `PROTOCOL_ERROR_CODES`, `ConfigGetResult`, `SubscriptionTopic`, and `SubscriptionEvent`. `cargo xtask sdk --check` verifies byte-for-byte freshness in CI.

## Control MCP parity

`yunta mcp` exposes every non-internal method in the catalog as an MCP tool named `<group>_<action>` (for example `run_start`, `decision_note`, `decision_resolve`, `workflow_graph`). Every tool advertises its generated JSON Schema parameter contract in `tools/list`, validates argument types strictly without coercion, and shares a single persistent daemon connection across invocations. Each successful call returns:

- `structuredContent` — the exact protocol JSON view.
- `content` — Markdown prose rendered from the same `yunta-render` `Doc` via `surco-markdown` (or canonical Mermaid syntax when `workflow_graph` receives `format: "mermaid"`).

Hardened MCP safeguards and JSON-RPC 2.0 error codes:

- `-32601` — unknown tool name.
- `-32602` — invalid parameter types, partial note anchors, non-boolean `execute` on `run_prune`, conflicting flags, or workflow/run mismatch on `workflow_graph`.
- `-32001` — refused note anchor, out-of-bounds passage, unknown document part, or empty note body.
- `-32002` — step-1 confirmation required or stale `confirmation_token` on `decision_resolve` (returns consequences, live `review_rev`, and a single-use `confirmation_token` for step 2).
- `-32003` — policy, RBAC, or authentication refusal.
- `-32004` — missing run, decision, workflow, or file.
- `-32005` — unavailable or conflicting live daemon action.

## CLI output modes and exit codes

The CLI supports four deterministic output modes: TTY ANSI (with shortest unique run suffix highlighted), live TTY (`--follow` using an ANSI stderr live region), headerless tab-separated machine output (`--tsv`, zero ANSI escapes), and typed JSON (`--json`). Process exit codes are:

- `0` — success.
- `1` — policy, retention, verification, doctor readiness, blocked preflight, or runtime refusal (`doctor --box -- <cmd>` propagates the confined command's non-zero exit code).
- `2` — invalid arguments, validation failure, ambiguous run ID, unknown workflow/file, or non-interactive `prune` without `--dry-run`/`--apply`.
- `3` — attached run or `status --follow` settled on a waiting gate.
- `130` — interrupted by `SIGINT`.
