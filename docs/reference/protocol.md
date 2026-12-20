# Protocol Reference

Every Yunta interface (CLI, control MCP, and interactive hosts) talks to the daemon over the same versioned JSON-RPC 2.0 protocol (`protocol_version: 1`). The machine-readable method catalog lives in [methods.json](../../crates/protocol/schemas/methods.json) and is kept synchronized by `cargo xtask schema --check`.

![Workspace clients, integrations and bridges talk to one daemon through JSON-RPC.](../assets/architecture.svg)

## Handshake and surfaces

Connections open with `initialize`, supplying `protocol_version`, `client_name`, `client_version`, `surface` (`cli`, `tui`, `mcp`, `web`, `desktop`, `bridge`), and optional absolute `project_root` on local Unix-socket connections. Incompatible protocol versions fail immediately with `incompatible`. On remote HTTP and WebSocket transports, supplying `project_root` fails closed with `forbidden` (`remote_project_root_forbidden`). On local Unix connections from an unregistered non-git directory, project-scoped methods refuse with `refused` (`unregistered_project_root`) until initialized as a git repository or registered with `project.add`.

For an integration that follows a review, keep the run ID and decision ID together. The event actor records the originating surface. Different clients can inspect the same run.

## Follow a run

| Intent | Call | Keep for the next step |
| --- | --- | --- |
| Check readiness | `run.preflight` | Any blocking diagnostic and suggested action |
| Submit work | `run.start` or [`ingestion.submit`](../guides/ingestion-and-adoption.md) | The run ID |
| Follow progress | `run.get` and `run.events` | The next cursor and open decision IDs |
| Inspect and answer | `decision.get`, optionally `decision.note`, then `decision.resolve` | A current revision and a choice the gate offers |
| Inspect the result | `run.receipt` and `run.verify` | The evidence and verification result |

Use the [generated method catalog](../../crates/protocol/schemas/methods.json) for request and response shapes. [Bridge consumers](../guides/bridges.md#check-the-round-trip) use a separate cursor for public events.

A task session identifies its task in `session_opened`. During integration repair, `task_started.repair` identifies the previous checkout base and task commit so a restart can finish switching to `base_commit` with the task edits intact. A human scope request or criterion contest carries its decision ID so simultaneous requests can resolve in any order. For a contest, supply one exact ID from `task`’s `contestable_criteria` and put the explanation in `reason`. After a reply, inspect the remaining open decisions on the returned run. A parked session can have several outstanding requests even after its process exits.

Task names belong to their document. When two executing nodes use the same task name, `run.get` qualifies those task rows with the node, for example `build/edit` and `verify/edit`. Delivery uses the same prefix for colliding criterion names. The task ID inside each document stays unchanged. A waiver or proof applies only to its owner and source documents. Later editing agents check completed tasks with those same decisions. A base waiver keeps the check mandatory on the edited tree.

### Readiness, initialization, and provider model catalogs

- `project.init` accepts `{ force, dry_run }` (`ProjectInitParams`) and returns a typed `ProjectInitView` describing detected providers, test command, toolchain read paths, and generated YAML. Setting `dry_run: true` performs zero disk writes. `project.init` refuses `/` and the user's home directory (`unsafe_project_root`, even when `$HOME/.git` exists) so project initialization never overwrites `~/.yunta/config.yaml`. `project.add` defaults its `path` to the caller's bound local repository when omitted. On remote calls, `project_root` is redacted to the logical project name.
- `run.preflight` accepts `RunPreflightParams` (flattening `RunRequest` with an optional `mode`: `"launch"` by default to validate all required inputs, or `"readiness"` to validate environment, configuration, workflow definition, static input defaults, and any already-supplied values while deferring unsupplied required user inputs to interactive launch forms). It returns a `PreflightReport` containing `errors` strings, structured `issues` (`PreflightIssue` with `PreflightIssueKind`, including `input_invalid` for missing required or malformed caller-supplied inputs separate from `workflow_invalid`, `gateway_unavailable` when a configured gateway URL fails resolution or a local loopback gateway refuses connections, and optional `RemediationAction`), declared `inputs` (`WorkflowInputView`), and `project_initialized`. Preflight probes gateway URLs and loopback reachability without running any secret source. In `readiness` mode, `ok: true` means the environment and workflow definition are ready, not that required form inputs have been supplied for `run.start`. Invalid configuration layers and uninitialized repositories fail closed on both `run.preflight` and `run.start`; remote responses redact project paths to `.yunta/config.yaml` and collapse server-side (`machine` / `person`) errors to scope `server` and path `<redacted>`.
- `config.check` returns `WorkflowCheckView` (`ok: false` with diagnostics including `project_not_initialized` or remote-redacted layer errors) rather than throwing transport errors. Remote callers cannot pass host `path` arguments or inspect `scope: "person"`, local `config.check` rejects `..` or relative symlink paths escaping the project root (`config_path_escape`), and `config.save` requires the `admin` role (rejecting `scope: "person"` on remote servers) while preserving standard repository file permissions (`0644`) on project `.yunta/config.yaml` and enforcing `0600` on personal configuration. Project-scope configuration rejects `pricing:`, all `secrets:` source bindings (`env`, `file`, and `exec`), and `forge.token` (`config_project_pricing`, `config_project_secret_source`, `config_project_forge_token`), monotonically intersects `env.pass` against upper trusted layers (never establishing a fresh ceiling from project scope alone), narrows `network.hosts` with wildcard support (for example `index.crates.io` under `*.crates.io`), cannot override an upper-layer `network.upstream_proxy`, cannot loosen `permissions.read.mode`, `permissions.scope_requests`, `defaults.loads`, or upper-layer and built-in resource ceilings, restricts un-ceilinged project `permissions.read.allow` to the closed toolchain allowlist (`KNOWN_PROJECT_TOOLCHAIN_READ_DIRS`), and enforces symlink-free containment (`path_symlink`, with `O_NOFOLLOW | O_NONBLOCK` on project prompts, `context:` files, skills, schedules, pack manifests, and maintenance diagnose) while preserving symlinked personal prompts and `~/.yunta/skills` locally.
- Project-scoped methods (`workflow.list`, `workflow.check`, `workflow.graph`, `run.preflight`, `run.start`, `run.list`, `decision.list`, `schedule.list`, `schedule.set`, `schedule.remove`, `schedule.fire`, `config.get`, `config.check`, `config.save`, `pack.*`, and `metrics.summary`) accept an optional `project` parameter on remote multi-repository servers, validated against the caller's token project scope (`project_scope_denied`). `RunView` carries `project` and `work_item_fingerprint`, `run.list` supports cursor pagination (`cursor` / `next_cursor`), `workflow.check` rejects unknown `profile` values (`invalid_profile`), and `metrics.summary` accepts optional `since_ms` and `project` filters.
- `decision.mark_opened` persists the review places an actor inspects in the control store across daemon restarts, collapsing local non-remote surfaces (`cli`, `tui`, `desktop`, and local loopback web sessions) onto one canonical local actor key while isolating remote principals. `GET /internal/opened-places` returns structured JSON `400` responses on missing or invalid query parameters.
- `provider.status` returns `Vec<ProviderStatusView>` with an optional `gateway` summary (`ProviderGatewayStatusView`: `builtin`, true for the server's built-in `yunta-server` gateway and false for the provider's own `gateway`, static `origin`, `access`, static `state` in `configured` / `dynamic` / `invalid` / `policy_denied`, and optional sanitized `detail`). Status computation is strictly static and non-blocking for `viewer` callers, omits bare built-in entries superseded by a gateway binding, and strips a gateway-bound provider's built-in hosts unless its `hosts:` lists them.
- `provider.probe` (`admin` role, `yunta doctor --provider <id> [--loads run|person]`) accepts `ProviderProbeParams` (`{ provider, project?, loads? }`) and returns `ProviderProbeResult` (`{ provider, canonical_provider, kind, loads, sandbox_backend, ok, checks }`). It executes strictly offline (`Network::None`, `allow_writeback = false`, zero token spend, read-only host credentials, zero host Codex auth locks) inside an ephemeral `<data_dir>/b/p<nonce>` directory, validating binary availability and minimum version, confinement and CA bundles, gateway reachability (when configured), confined CLI startup (`codex app-server` ephemeral `thread/start`, `claude auth status --json` or gateway `--settings --version`, or ACP `initialize`), and offline/secret-source authentication. Remote callers cannot pass `loads: "person"` (`remote_loads_person_forbidden`).
- `box.run` accepts `BoxRunParams` (`{ command, provider? }`). Passing `provider` applies that provider's network gateway confinement, pinned loopback endpoint, gateway base URL, and staged session-local CA bundle without running or injecting the provider's secrets or host credential directories.
- `box.run`, `provider.probe`, and `provider.models` resolve the host configuration from the live layers at each call and refuse with the layer's diagnostic and fix (`config_invalid`) when a layer does not parse; `provider.models` then lists every built-in CLI as `unavailable` with that diagnostic as its note.
- `provider.models` returns `Vec<ProviderModelCatalogView>` tagged with `source` (`live`, `observed`, `rolling_aliases`, `unavailable`), `supports_auto`, `default_model`, `models`, and `note`. Claude reports rolling aliases with passively observed defaults, ACP providers report passively observed models from confined sessions without spawning probes, and Codex runs confined `model/list` discovery inside the OS sandbox (cached with binary-fingerprint, policy-generation, and static gateway-config invalidation; remote non-admin or project-scoped callers receive cached or passive results only).
- Remote `config.get` and `provider.status` (built-in `yunta-server` origin) redact the `network.ca_bundle` path, dynamic `env`/`file`/`exec` gateway URLs and origins, and built-in loopback gateway origins. Remote `run.events` (`SessionOpened.gateway`), `run.receipt` (`sessions[].gateway`), and `run.verify` (`receipt.sessions[].gateway`) keep each session gateway's name (the provider, or `yunta-server`) and access and drop its origin, because a run records no gateway configuration that could tell a literal origin from a resolved one. `RunCreated.config` holds no host value. Durable logs stay intact.
- `migration.plan` and `migration.apply` expose advisory lossless configuration upgrades (`config.project.auto_models` and local-only `config.person.auto_models`) under per-path configuration write locks with compare-and-swap `expected_revisions`, removing starter pinned model strings while preserving comments, formatting, and deliberate user pins.
- `run.events` accepts `{ run_id, cursor?, limit? }` (`RunEventsParams`). Supplying `limit` returns a paginated slice and `next_cursor` when more events follow; omitting `limit` returns the full event stream with `next_cursor: null`. `events.since` and `audit.export` clamp page limits to at most 1,000 rows per call, and project-scoped `events.since`/`events.ack` persist reader cursors in per-project stream namespaces.
- `merge_queue.enqueue` resolves `project_id` from explicit input, the run's owning project (treating older runs without a recorded project as `default`), `auth.project`, or the local bound repository, rejecting cross-project mismatches with `invalid` (`run_project_mismatch`) and unregistered explicit projects with `not_found`. `merge_queue.status` defaults omitted `project_id` to a project-scoped token's project. Project-scoped tokens enforce `forbidden` (`project_scope_denied`) uniformly across project, workflow, run (including short run-ID suffix resolution), decision, session, token, schedule, outbox (`events.since` and `events.ack`), ingestion, knowledge, metrics (`GET /metrics` and `metrics.*`), learning, merge-queue, initiative, adoption, deployment, worker, blob, and live subscription operations, while reserving the closed set of organization-wide control-plane RPCs defined by `Method::requires_unscoped_operator` for unscoped operator tokens.
- `blob.presign_put` requires `max_bytes` to equal the exact payload byte length for S3 uploads (signing `content-length` in SigV4; `0` is accepted strictly for the empty SHA-256 digest) and enforces it as a hard upper bound on local `/blobs/{digest}` uploads.
- `decision.note` batches require uniform `run_id`, `decision_id`, and `delegated_actor` across every item in the batch (`mixed_run_id`, `mixed_decision_id`, `mixed_delegated_actor`). Delegated bridge approvals validate caller identity, project scope, approver policy, target run/decision state, note anchors, cap/policy rules, and option validity before consuming `webhook_event_id`.

### Decision note batches and revision checks

- `decision.note` accepts either a single note object (`run_id`, `decision_id`, `part`, optional `passage`, `text`) or an atomic `batch` array of note objects (`{ "batch": [...] }`). Every item in `batch` is validated against the live decision before any event appends; if any item fails validation, zero notes are persisted.
- `decision.get` includes each test from a displayed proof document in `base_criteria` with `base_status` set to `pending`. The entry identifies its task, purpose, command and any proof files. It describes a proposed obligation, which requires a separate judgment.
- `decision.resolve` accepts `expected_revision`. A stale decision conflicts. An identical retry by the same actor against the same recorded revision returns the current run without repeating the effect. The answer and its effect share a single transaction. A different reply or a different reviewed revision requires a refresh.
- `initialize` advertises `supports_criterion_scopes`. Clients that present `approve_base` as a waiver of the base proof and `approve` as a waiver of the entire criterion send `supports_criterion_scopes: true` with `decision.resolve`. When both choices are available, the server refuses either approval without this capability. Declining remains available. A command worker lease cannot start provider turns or settle their token reservations.
- With `return_after_commit: true`, a connected client can receive the committed revision before execution continues. The response acknowledges the decision. Use run notifications or `run.get` to follow subsequent work, outstanding decisions and any new failure. A client that omits the option waits for the normal drive.
- `session_opened.review_role` identifies the owner of an instruction sent before the first turn. A provider refusal before dispatch leaves it pending for the same role.
- `turn_started.allocation` identifies a reserved attempt. A matching `turn_finished.metrics.start` attributes usage to that start sequence. An unsettled receipt leaves capacity pending. Before each request the gateway checks the raw tokens reported so far, including partial usage. A late receipt updates this total without releasing capacity held by other requests. A final receipt settles the attempt once. Older entries without start sequences retain their recorded totals. Independent `review_completed` events retain per-role evidence even when the combined node output has a shared name.

## Structured errors

Errors never carry free-form prose from the daemon; `yunta-render` turns structured `ProtocolError` values (`code`, `rule`, `data`, `fix`) into human-readable output across every surface.

Use the [protocol error type](../../crates/protocol/src/error.rs) to distinguish an invalid request from a policy refusal or a stale revision.

## Live subscriptions

Clients call `subscribe` and `unsubscribe` over a local socket or authenticated remote WebSocket (`/ws`) to receive real-time push updates. Every server-pushed notification uses the single JSON-RPC 2.0 notification method `subscription.event` carrying a tagged `SubscriptionEvent` payload (`kind`: `run_changed`, `run_deleted`, `run_voice`, `decisions_changed`, `merge_queue_changed`, `initiatives_changed`, or `resync_required`). High-volume `run_voice` frames travel on an isolated broadcast channel so voice bursts never evict state transitions; if a subscriber lags on the state channel, the daemon emits `resync_required` (`topic: "*"`, `reason: "broadcast_lagged"`) so clients refresh cached state immediately. Deleting or pruning runs broadcasts tenant-scoped `run_deleted` frames on `runs` and `run:<run_id>`. Unknown topics fail closed with `unknown_topic`.

Public subscription topics:

- `runs` — run lifecycle changes across projects.
- `run:<run_id>` — state transitions for a specific run.
- `run:<run_id>/voice` — live agent text and tool activity. Clients join consecutive `voice` fragments from the same session and turn, preserving spaces, line breaks and lists as the text arrives. A tool, a gap in `seq`, or a change of session or `turn` starts a new row. If the sender omits `turn`, adjacent fragments without a turn still join.
- `decisions` — open decision updates (emitting an empty `decisions: []` frame when the final open decision resolves).
- `merge_queue` — merge queue status snapshots.
- `initiatives` — multi-repository initiative state changes.

## TypeScript SDK

`cargo xtask sdk` generates the strict TypeScript client definitions at [generated.ts](../../web/src/protocol/generated.ts) directly from [methods.json](../../crates/protocol/schemas/methods.json), including `PROTOCOL_METHODS`, `PROTOCOL_ERROR_CODES`, `ConfigGetResult`, `SubscriptionTopic`, and `SubscriptionEvent`. `cargo xtask sdk --check` verifies byte-for-byte freshness in CI.

## Control MCP parity

The control server lets an [MCP client such as Claude Code or Codex](../guides/mcp.md) start and manage runs. An agent inside a run receives a separate set of [session tools](../explanation/security-and-sessions.md).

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
- `1` — policy, retention, verification, doctor readiness, blocked preflight from environment, configuration, policy, or workflow definition blockers, or runtime refusal (`doctor --box -- <cmd>` propagates the confined command's non-zero exit code).
- `2` — invalid arguments, validation failure, ambiguous run ID, unknown workflow/file, blocked preflight (`yunta run` or direct `run.preflight`) from `input_invalid`, `workflow_not_found`, or invalid caller `--gate`/`--runner` overrides, or non-interactive `prune` without `--dry-run`/`--apply`.
- `3` — attached run or `status --follow` settled on a waiting gate.
- `130` — interrupted by `SIGINT`.

[Connect a server](../guides/server.md) · [Understand replay](language.md)
