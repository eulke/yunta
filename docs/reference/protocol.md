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
| **Readiness & runs** | `run.preflight`, `run.start`, `run.get`, `run.list`, `run.events`, `run.receipt`, `run.verify` | `run.preflight` answers in `mode: "launch"` (the default: whether the request can start as it stands) or `"readiness"` (whether a person can start filling it in: env, config, each launch's gateway URL, the workflow, its defaults, and any value given are checked, and a required input with no value is not an issue yet). It dials a declared loopback gateway without running any secret source and reports `gateway_unavailable` when it refuses connections. Each issue that stops a session the run would start is a `provider` issue (`{ provider, issue }`) carrying the launch value's code as `issue` with its message and fix, the same a launch started anyway is refused with; one the organization's policy states is `policy_denied`. `run.start` takes `RunStartParams` (`RunRequest` flattened, with `return_after_commit`, the param `decision.resolve` also takes) and is refused by the `launch` report (see [Preflight reports and refused starts](#preflight-reports-and-refused-starts)). It answers once the run finishes, stops, or waits for a decision; with `return_after_commit: true` it answers as soon as the run exists, while the daemon drives the run on and tells `run:<id>` subscribers as it changes, with the run as the daemon reads it after starting its drive: usually `running`, already further on when the drive was quick. A drive that fails after that answer records the run's stop (`engine_fault`) in its log. `run.resume` answers once its drive finishes, stops, or waits, with no early answer. `run.list` and `run.events` support cursor pagination; `events.since` and `audit.export` clamp pages to 1,000 rows. |
| **Decisions & notes** | `decision.get`, `decision.note`, `decision.resolve`, `decision.mark_opened` | `decision.note` accepts one note or an atomic `batch` array (all items validate uniforms and anchors before appending). `decision.resolve` enforces `expected_revision` compare-and-swap in one transaction; identical retries by the same actor return the current run and what the recorded answer applied, without repeating the effect. The answer says what the engine applied, read from the run's log once it commits: `run` (the run after the answer), `rebound` (each runner a `rebind` applied, with the definition the run had and the one it got), and `granted` (the sentence a `grant` recorded, such as `granted node sort 7m 30s more of wall time`); an answer that applies neither carries only `run`. Optional `return_after_commit: true` acknowledges immediately before execution resumes. |
| **Config & migrations** | `config.get`, `config.check`, `config.save`, `migration.plan`, `migration.apply` | `config.check` returns structured diagnostics (`ok: false`) rather than transport errors, among them each issue the launch value finds for a configured runner's or profile's provider that an edit to a configuration layer fixes (a CA bundle that does not load, for example), once, with its code as `rule`. What the machine lacks, such as a CLI that is not installed or a login, is for `run.preflight` and `provider.status` to report, so a configuration that is right passes on a machine that is not set up. `config.save` requires `admin` and preserves `0644` on project config and `0600` on personal config. Remote callers cannot access `scope: "person"` or arbitrary host paths. Migrations use compare-and-swap revisions and preserve YAML comments. |
| **Providers & box** | `provider.list`, `provider.status`, `provider.probe`, `provider.models`, `box.run` | `provider.status` includes the `issues` that stop a session of each provider and a static `ProviderGatewayStatusView` (`builtin`, `origin`, `access`, `state`) non-blockingly. `provider.probe` proves a provider's launch part by part and step by step. `box.run` accepts `{ command, provider? }` to test the network of a provider's launch without running the provider or injecting secrets. `provider.models` tags `source` (`live`, `observed`, `rolling_aliases`, `unavailable`) and invalidates Codex discovery cache on binary, policy, or gateway changes. |
| **Merge queue & blobs** | `merge_queue.enqueue`, `merge_queue.status`, `blob.presign_put`, `blob.presign_get` | `merge_queue.enqueue` validates `project_id` consistency (`run_project_mismatch`). `blob.presign_put` requires exact `max_bytes` matching payload length (`content-length` signed in SigV4). |

### Scoping, isolation, and multi-task details

- **Project-scoped tokens:** Enforce `forbidden` (`project_scope_denied`) uniformly across projects, workflows, runs (including short ULID suffixes), decisions, schedules, outbox streams, ingestion, knowledge, metrics, learning, merge queue, initiatives, workers, blobs, and live subscriptions. Organization-wide control-plane RPCs require an unscoped operator token.
- **Remote gateway redaction:** Remote `config.get` and `provider.status` (built-in `yunta-server` origin) redact the `network.ca_bundle` path, dynamic `env`/`file`/`exec` gateway URLs and origins, and built-in loopback gateway origins. Remote `run.events` (`session_opened.launch`), `run.receipt` (`sessions[].launch`), and `run.verify` (`receipt.sessions[].launch`) keep a gateway origin written as a URL or Yunta's built-in gateway, and replace one a host variable, file, or command gave with `<redacted>`, as `session_opened.launch.gateway.source` records it. Remote `run.events`, `decision.get`, and `decision.note` carry an issue that stopped a launch only as its `code`, `message`, and `fix` written for a remote reader (`source: redacted`), with no host path, command output, or secret source detail. `RunCreated.config` holds no host value. Durable logs stay intact.
- **Delegated bridge actions:** Validate caller identity, project scope, approver policy, target decision state, note anchors, and option validity before consuming `webhook_event_id`.
- **Multi-task qualification:** When two executing nodes share a task name, `run.get` qualifies task rows as `<node>/<task>` (for example `build/edit` and `verify/edit`); delivery uses the same prefix for colliding criteria. Simultaneous human scope requests or criterion contests carry separate decision IDs and can resolve in any order.
- **Token and turn accounting:** `turn_started.allocation` binds to `turn_finished.metrics.start` so late receipts update totals without releasing capacity held by sibling turns. A command worker lease cannot start provider turns or settle token reservations.

### Preflight reports and refused starts

- **Report:** `run.preflight` accepts `RunPreflightParams` (`RunRequest` flattened, with an optional `mode`) and returns a `PreflightReport` that always says its `mode` and carries each blocker once, as a `PreflightIssue` in `issues` (its `PreflightIssueKind`, `message`, `fix`, and an optional `RemediationAction`). `ok` is true when there is none, and a report read back takes `ok` from its issues, not from the JSON, which must carry `issues`. Screens show its status as `ready to launch`, `ready for inputs`, or `blocked`. The report also carries the declared `inputs` (`WorkflowInputView`, the same list `workflow.get` returns) and `project_initialized`.
- **Input issues:** An input issue names its input: `input_missing` (`{ input }`) for a required input with no default and no value or a blank text, and `input_invalid` (`{ input, expected }`) for a value that is not of the declared type, with `expected` in the words of the engine's check. A workflow default that fails its own type is `workflow_invalid`.
- **Request issues:** `override_invalid` (`{ rule }`) is a gate the request answers, an option it picks, or a runner it overrides that the workflow or configuration does not have; a runner it overrides with whose provider's gateway a start refuses though no session would start it, under the gateway check's rule (such as `unknown_provider`); or an input or idempotency key the engine keeps for the runs it starts itself (`reserved_input`, `reserved_idempotency_key`). A name the store finds that is not a workflow name, such as `Ship` where the file system ignores case, is `workflow_not_found`.
- **Policy issues:** `policy_denied` (`{ rule }`) is what the organization's policy or the adoption level in force refuses. A launch the policy refuses (a provider it does not allow, a gateway it denies, `sandbox: external` it forbids, a network it caps) carries the launch value's code as `rule` and its message and fix, with no remediation. The report checks the workflow a start would run: the policy's ask floor and the adoption level apply before the workflow's check, so a node adoption level 0 refuses (`adoption_level_0_test_paths_required`, `adoption_level_0_scope_test_paths`) blocks the report in both modes, with the fix naming `workspace.test_paths` or `scope: test_paths`.
- **Provider issues:** A runner's fallback that names no provider is a `provider` issue.
- **Remote callers:** A remote caller's report names no path of the daemon's machine. An invalid project layer reads as `.yunta/config.yaml`, an invalid machine, organization, or person layer reads as scope `server` and path `<redacted>` with the fix to ask the server's administrator, and each launch issue carries the message and fix written for a remote reader.
- **Whose fix:** The caller fixes `workflow_not_found`, `input_missing`, `input_invalid`, and `override_invalid` by changing the request. Every other kind needs the machine, the configuration, the policy, or the workflow's definition to change.
- **Refused starts:** A launch report answers for a new start: `run.start` returns the run already started under the request's `idempotency_key` before anything is checked again, whatever the report says, so a retried start gets its run back even while that run fills `limits.parallel_runs`. Otherwise it builds the `launch` report and is refused by it: an issue the caller fixes gives `invalid`, any other `refused`, with rule `preflight_blocked`, the `fix` of the issue the refusal speaks for (the first `policy_denied`, else the first issue), and as `data` the report `run.preflight` returns in `launch` mode. A request that names the merge-repair input or an idempotency key under the internal prefix is refused first (`reserved_input`, `reserved_idempotency_key`), before the start looks for a run under that key. One start of a key at a time looks for its run, builds the report, and writes the run, so two starts of one key, however close, give one run. The daemon keeps each key in memory, so a key retried after the daemon restarts starts a second run. A start with `return_after_commit` is refused, and gets the run its key started, exactly as one without it.
- **Audit:** The protocol audit records a refused start under the rule of the issue the refusal speaks for, such as `policy_provider_denied` for a start that also lacks an input, or `input_missing`. It records a start's answer, so a drive that fails after the early answer of `return_after_commit` is in the run's log, not in the audit.

### Provider launches, probes, and failures

- **Provider status:** `provider.status` returns `Vec<ProviderStatusView>` with `issues`, each `LaunchIssueView` that stops a session of that provider under the configured `loads`: the launch value's code, message, and fix, the same a launch is refused with. `available` is false when the binary is not found. The optional `gateway` summary carries `builtin` (true for the server's built-in `yunta-server` gateway, false for the provider's own `gateway`), static `origin`, `access`, and `state` (`configured`, `dynamic`, `invalid`, or `policy_denied`), which the launch value's issues decide. Status stays static and non-blocking for `viewer` callers, omits bare built-in entries a gateway binding supersedes, and strips a gateway-bound provider's built-in hosts unless its `hosts:` lists them.
- **Provider probe:** `provider.probe` (`admin` role, `yunta provider probe <id> [--loads run|person] [--turn]`) accepts `ProviderProbeParams` (`{ provider, project?, loads?, turn? }`) and returns `ProviderProbeResult` (`{ provider, cli, machine?, plan, proof, problems, verdict }`):
  - `cli`: the CLI's `name`, the `version` it printed, and its `path` for a local reader.
  - `machine`: what this machine's managed settings impose on that CLI. It lists the files read, each setting that changes a launch (never a credential's value), the files that exist and cannot be read, and who applies them.
  - `plan`: the launch the configuration resolves to, part by part (`plan.loads` and `plan.lines`, each a `part` with its `text` and `detail`, or the `problem` that stops it as a `LaunchIssueView`). Every issue that refuses a session of that provider is a problem of `plan`, with or without `turn`, and counts once.
  - `proof`: the proof step by step, each `step` with its `state` (`passed`, `failed`, or `not_run`), its `text`, what was `seen`, and its `fix`. A plan with a problem proves nothing past the start.
  - `problems` counts the plan's problems and the failed steps, and `verdict` is `Ready.` or `Not ready: N problems.`.
- **Probe steps:** Without `turn`, the probe spends no token. The CLI starts inside the sandbox of the launch a session of that provider gets, with the CLI's state read-only, inside an ephemeral `<data_dir>/b/p<nonce>` directory. The login is found, or the credential helper the managed settings name runs inside the box a session gets, with the session's network (the egress proxy and the loopback gateway it pins); a host the launch does not open is denied and shown in `seen` as `denied   <host:port> (<reason>)` with the network fix. The CLI's handshake runs with no network (`codex app-server` `initialize` and `thread/start`, ACP `initialize`; Claude Code opens its protocol only with a turn). Each host the launch reaches answers through the session's exit with a certificate the launch's roots trust. With `turn`, one turn goes through the session's driver and spends tokens.
- **Managed base URLs:** A managed base URL no gateway declares refuses the launch value itself (`machine_base_url_undeclared` on the plan's route), so the CLI does not start and `cli` carries no version or path; every other launch of that provider, a run's session included, is refused with the same issue. A managed base URL Yunta cannot open is refused the same way with `machine_base_url_unusable`, and `machine` shows such a URL as its scheme, host, port, and path only.
- **Remote probes:** A remote caller cannot pass `loads: "person"` (`remote_loads_person_forbidden`), learns no path or managed value of the server, and never has the helper run outside the sandbox. A failed turn's `seen` is one fixed line for it instead of the CLI's error text.
- **Box runs:** `box.run` accepts `BoxRunParams` (`{ command, provider? }`). Passing `provider` applies the network of that provider's launch (its egress proxy, pinned loopback gateway endpoint, and the base URL the CLI would be pointed at) and the staged session-local CA bundle, without running the provider or injecting its secrets or host credential directories. Only what concerns that network refuses the call, with the issue and its fix: an unknown provider, one the organization policy does not allow, its gateway, and the policy over them. A missing binary or login does not, since no CLI runs.
- **Live host configuration:** `box.run`, `provider.probe`, and `provider.models` resolve the host configuration from the live layers at each call and refuse with the layer's diagnostic and fix (`config_invalid`) when a layer does not parse; `provider.models` then lists every built-in CLI as `unavailable` with that diagnostic as its note.
- **Launch records:** `session_opened.launch` records how the CLI was launched from the host configuration in force: what it loads, its home, its credential, its gateway and how the origin was obtained, the read mode, whether an upstream proxy or a CA bundle applied, the sandbox it ran in (`sandbox`, a `SandboxBackend`), and the keys this machine's managed settings set, as the CLI spells them (`managed_keys`, never their values, absent when none; a remote reader keeps them). A receipt's `sessions[].launch` copies it, `sessions[].sandbox` is labelled from it, and `SessionView.backend` is that recorded sandbox. None of them comes from the configuration or the machine of the moment they are read. The `confined_runs` metric counts a run as confined while no session it opens records an `external` sandbox.
- **Refused launches:** A step whose launch could not start fails with `node_failed.failure` `launch_refused` (`issues`), whatever it launched: a session, a command, a check, a proof, or an environment seed. Each issue is tagged by its `source` and holds its data in a field of its own (`LaunchIssue`). The failure decision's `DecisionView.launch_issues` holds each issue's `code`, `message`, and `fix` as the reader may see them.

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

`cargo xtask sdk` generates strict TypeScript client types at [generated.ts](../../web/src/protocol/generated.ts) directly from [methods.json](../../crates/protocol/schemas/methods.json). It also emits `PREFLIGHT_STATUS`, the words a screen shows as a preflight report's status by its mode and whether it is ok. CI verifies byte-for-byte freshness with `cargo xtask sdk --check`.

## Control MCP server (`yunta mcp`)

`yunta mcp` exposes every non-internal RPC method as an MCP tool named `<group>_<action>` (such as `run_start`, `decision_note`, `decision_resolve`, `workflow_graph`) over a persistent daemon connection with strict JSON Schema validation and zero type coercion. (Agents running *inside* a workflow receive separate [session tools](../explanation/security-and-sessions.md).)

Each successful MCP tool call returns:

- **`structuredContent`:** exact protocol JSON payload.
- **`content`:** human-readable Markdown (or canonical Mermaid syntax for `workflow_graph` with `format: "mermaid"`).

| JSON-RPC code | Meaning |
| --- | --- |
| `-32601` | Unknown tool name |
| `-32602` | Invalid parameter types, partial note anchors, conflicting flags, workflow/run mismatch, or a `run_start` its preflight report refuses for an issue the caller fixes |
| `-32001` | Refused note anchor, out-of-bounds passage, unknown part, or empty note body |
| `-32002` | Step-1 confirmation required or stale `confirmation_token` on `decision_resolve` (returns consequences, live `review_rev`, and a single-use token for step 2) |
| `-32003` | Policy, RBAC, or authentication refusal, or a `run_start` its preflight report refuses for any other issue |
| `-32004` | Missing run, decision, workflow, or file |
| `-32005` | Unavailable or conflicting live daemon action |

A `run_start` refused by its preflight report carries the report in the error's `data`.

## CLI output modes and exit codes

The CLI supports four deterministic output modes: TTY ANSI (highlighting the shortest unique run ID suffix), live TTY (`--follow`), headerless tab-separated (`--tsv`), and typed JSON (`--json`).

| Exit code | Meaning |
| --- | --- |
| `0` | Success |
| `1` | Policy, retention, verification, readiness, a blocked preflight or refused start (`yunta run`) whose issues only the machine, the configuration, the policy, or the workflow's definition can fix, or runtime refusal (`doctor --box -- <cmd>` forwards the confined command's non-zero code) |
| `2` | Invalid arguments, ambiguous run ID, unknown workflow/file, a blocked preflight or refused start (`yunta run`) with an issue the caller fixes by changing the request (`workflow_not_found`, `input_missing`, `input_invalid`, `override_invalid`), or non-interactive `prune` without `--dry-run`/`--apply`. A refused start prints what the blocked preflight prints. |
| `3` | Attached run or `status --follow` paused cleanly on a waiting human gate |
| `130` | Interrupted by `SIGINT` |

[CLI and configuration reference](cli-and-config.md) · [Connect a team server](../guides/server.md) · [Workflow language and replay](language.md)
