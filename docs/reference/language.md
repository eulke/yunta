# Workflow language and replay

See [Write and test a workflow](../guides/writing-workflows.md) for a complete runnable workflow. The authoritative definitions live in [workflow.rs](../../crates/domain/src/workflow.rs), [expr.rs](../../crates/domain/src/expr.rs), and [check.rs](../../crates/domain/src/check.rs).

## Workflow structure

A workflow file declares `version: 1`, optional `inputs`, optional `defaults`, and a map of named `nodes`. Project workflows live under `.yunta/workflows/`; personal workflows live under `~/.yunta/workflows/`. Unknown or duplicate keys fail static checking with exact line and column diagnostics.

| Goal | YAML key | What the checker enforces |
| --- | --- | --- |
| Order steps | `after: [node_a]` | Acyclic graph; downstream nodes wait for prerequisites. Declare `context` separately for data reads. |
| Branch conditionally | `when: '<expr>'` | Every referenced gate choice or node output must be reachable on that route. |
| Loop back for revision | Gate option `to: fix`, `max: 2` | Target node must be reachable and return loops stay bounded. |
| Restrict file writes | `permissions: edit` + `scope: ["src/**"]` | Enforced by OS confinement and `PolicyBroker`; keep protected tests outside write scope. |
| Require proof at delivery | `invariant: true` on `kind: command` | Invariants stand alone (no `after:` edge) and run automatically before delivery gates. |
| Compose another workflow | `kind: call`, `workflow: <name>` | Validates typed inputs and gates, rejects cycles, and enforces `limits.call_depth`. |
| Publish a pull request | `kind: pull_request` | Checks target base, forge credentials, and prior approval gates. |

### Minimal multi-phase workflow with typed inputs and sub-workflow call

```yaml
version: 1
inputs:
  severity: { type: enum, values: [normal, urgent], default: normal }
  target_service: { type: text, required: true }
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  diagnose:
    kind: agent
    permissions: read
    network: none
    prompt: "Analyze ${inputs.target_service} (${inputs.severity})."
    outputs: { plan: tasks }
  approve:
    kind: gate
    after: [diagnose]
    ask: always
    shows: [nodes.diagnose.plan]
    options:
      - { id: go, label: Approve plan }
      - { id: revise, label: Revise plan, to: diagnose, max: 2 }
  execute:
    kind: call
    after: [approve]
    workflow: yunta/fix
    inputs:
      request: "Apply approved fix for ${inputs.target_service}"
```

## Expressions, typed inputs, and templates

Predicates in `when`, `requires`, `fits`, and `criteria.expect` evaluate typed expressions over declared inputs and built-in roots:

- **Input types:** `text`, `bool`, `int`, `enum`, and `document`, supporting `required`, `default`, and `values`. An `enum` value or default must match `values` exactly. A `required: true` `text` input with a blank `default` fails validation (`invalid_input`) at preflight, `run.start`, and `kind: call`.
- **Built-in expression roots:** `run.changed`, `run.base`, `run.short_id`, `project.slug`, `workflow.name`, `work_item.*`, `vars.*`, `attributes.*`, `gates.<id>`, and `nodes.<id>.<output>`. Example: `gates.depth == "quick"` or `open("major") == 0`.
- **Template interpolation (`${...}`):** Validated statically by `yunta check` in inline prompts, prompt files, and PR titles. Unresolved references fail closed at runtime unless marked optional with `?` (such as `${work_item.title?}`), which renders empty when absent. When neither the workflow nor forge config sets a PR title, Yunta uses the request text literally.

### Gate conditions, approvers, and deadlines

| Field | Behavior |
| --- | --- |
| `when` | A false predicate skips the branch. An unevaluable condition after prerequisites finish offers to stop before downstream work starts. |
| `requires` | Exposes an option only when the expression is true on the current path (an earlier visit cannot satisfy a skipped approval). If no option stays available, Yunta offers to stop. |
| `fits` | Evaluates to true, false, or unknown until upstream data arrives. When a chosen option stops fitting, the gate escalates to the next viable forward option (an unconditional last option serves as ceiling). |
| `approvers` | Restricts who can resolve the gate (`gate_approver_denied` for unauthorized actors). |
| `expires` + `on_expiry` | Applies `on_expiry` at the deadline only if the option is still offered and the gate has zero outstanding notes. Any note cancels automatic expiry for that deadline, even if retracted later. If all running slots are occupied, the gate stays open until capacity frees up. |

## Sub-workflow calls (`kind: call`)

A `kind: call` node executes another workflow (`workflow: <name>`) inside the same run under a hierarchical node path (`<call>/<child>`), sharing one event log, worktree, token budget, and receipt:

- **Inputs and pre-answered gates:** `inputs:` and `gates:` accept literals or `${...}` templates evaluated in the caller's environment and validated against the child workflow's schema.
- **Outputs and nested decisions:** Declared `outputs:` map onto `nodes.<call>.<output>` for downstream `context:` and `plan:` reads. Child gates, criteria, and failure routes pause and resolve through the same `decision.*` protocol.
- **Cycles and policy:** Static checking and execution reject recursive `call` cycles and nesting past `limits.call_depth`. Organization policy (`providers_allow`, `models_allow`, `network_ceiling`, pack signatures, and `ask` floors) applies transitively across every call and resume.

## Plan revisions, proofs, and approval rules

| Situation | Engine behavior | What to declare or pass |
| --- | --- | --- |
| Revising a prior plan | Patches the prior plan output while keeping active proofs until a replacement publishes. Rejected draft edits in the same session patch the latest draft. | Call `patch_submission` with `base_digest` and either a JSON pointer or task ID. |
| Gate shows a plan or proof | Advancing locks the shown document's checks for delivery and merge-queue verification—even if a command performs the edits or entry conditions later change. | List documents in `shows:` (for example `shows: [nodes.plan.tasks, nodes.spec.spec]`). |
| Routing back for changes | Withdraws prior approval at that gate; a replacement plan requires its own approval. | Add a gate option with `to: <node>` and `max`. |
| Supplying external proofs | Checks proofs against plan task scopes before writing files; shared proof files must have identical contents across tasks (paths normalize `./tests//check.sh` to `tests/check.sh`). | Use `spec: inputs.proofs?` with a separate planner so scopes are known before editing (`plan: self` never inherits a spec through `after`). |
| Selecting among multiple plans | Separately approved proofs stay bound to the published plan selected when their author started. | Pin the plan explicitly via `context: [nodes.plan.tasks]`. |
| Base-proof verification | A base proof must fail on the base commit and pass on the candidate; missing files trigger a retry rather than counting as a failing base test. | List only proof-implementing files, or `proof: []` when the check already exists on the base. Copying all planned edits onto the base is rejected. |
| Contesting a criterion | `approve_base` waives only the base failure proof while keeping candidate verification mandatory; `approve` waives the entire criterion. | Resolve the contest decision with the matching scope option. |

> [!NOTE]
> Review notes address the original index in `shows` even when an optional conditional read is absent. A gate showing changes before another possible edit still checks invariants, project guards, and completed tasks; changes to shared instructions, integration order, or findings trigger full revalidation even on the same commit.

## Token budgets, limits, and recovery

### Check timeouts (`limits.judgment_timeout`)

Set `limits.judgment_timeout` (default `10m`, e.g. `90s` or `15m`) to bound any single criterion or guard, including clean-checkout builds. Machine and person layers set the ceiling; projects may only shorten it. A timeout yields `no_result` (never a failing base proof) and routes closing/integration failures through `on_failure.infra` without asking the agent to edit code. Command nodes use their own `timeout` field.

### Token reservations and enforcement

- **Reserve before dispatch:** Each turn reserves capacity in the event log before calling the provider. Reported usage consumes that reservation first (100 reserved, 35 reported → 65 still reserved) and final usage replaces the estimate once.
- **Interruptions and refusals:** An interrupted turn without a reliable total holds its unused reservation until a matching receipt arrives. Auth, quota, or rate-limit refusals with zero spend release the reservation immediately.
- **Strict ceilings (`limits.strict_token_budget: true`):** Requires a provider that can enforce a hard ceiling; providers that only report or interrupt fail preflight cleanly. Standard finite budgets sum active turns and request interruption when crossed.
- **Downstream reserve (`limits.downstream_tokens`):** Holds back tokens for post-task steps such as reviewers (for example, a `500000` run budget with `100000` reserved caps task workers at `400000` including planning).
- **Grants and parallel batches:** A `grant` raises only the run-level budget (leaving session, node, and org ceilings intact). Parallel batches verify enough room for full reservations before starting; an independent reviewer requires room for its entire configured session allowance.

### Multi-role reviews and task recovery

- **Independent review roles (`runners`):** Each read-only reviewer role tracks its own report against the reviewed commit and compiled context snapshot. Changing skills or compiled project knowledge invalidates cached reports. Use `independence: session` (default), `independence: provider` (distinct providers), or `independence: model` (distinct confirmed models).
- **Interrupted work:** Tasks with a saved edit on the same base can finish through normal checks before spending another model turn unless an open question, reviewer note, or queued steering message remains. Shell exit codes `126` and `127` produce inconclusive results and skip remaining commands in that phase until the binary is restored.
- **Integration repairs:** Reuse the original session allowance; exceeding it follows `on_failure.cap` rather than authorizing an unbounded session.

## Runner configuration (`model` and `effort`)

Each entry under `runners:` declares a `provider` and optional `model`, `effort`, and `fallback` list:

- Omit `model` or set `model: auto` to track the provider's default recommendation.
- With Claude, `haiku`, `sonnet`, and `opus` track the latest release in each family; supply a full model ID to pin an exact version.
- Named profiles under `providers:` override built-in names (`cli: claude` uses Claude families/efforts; `acp:` uses the declared command). Only the built-in Codex CLI runs a live model probe.
- When organization policy defines `models_allow`, automatic runners fail closed (`policy_model_pin_required`) until reachable runners, fallbacks, and called workflows pin allowed models.
- Set `effort: adaptive` on supported profiles to request low effort for narrow tasks, medium for broader tasks, and high for invariants, multi-dependency work, or integration repairs. `effort` never changes workflow routing or approvals.

Run `yunta provider status`, `yunta provider models`, and `yunta check --config` to verify effective runner settings, or `yunta migrate --apply --id config.project.auto_models` to upgrade starter model pins cleanly.

### Provider gateways (`gateways:` and `providers.<id>.gateway`)

Trusted configuration layers (`machine`, `organization`, and `person`) can declare named entries under `gateways:` and bind providers with `providers.<id>.gateway` (a gateway id string or `{ id, path }`):

```yaml
gateways:
  corp:
    url: "http://127.0.0.1:18787"
    access: private          # public (default) | private
    ca_bundle: "/etc/ssl/certs/corp-ca.pem"
    direct_egress: false     # default: false
    base_url_env: "ANTHROPIC_BASE_URL"
    auth:
      secret: CORP_GATEWAY_TOKEN
      env: "ANTHROPIC_AUTH_TOKEN"
      strip_keychain: true   # default: true when auth is set

providers:
  claude:
    cli: claude
    gateway: corp
```

- `url` accepts a literal `http://` or `https://` string or a host-resolved `{ env }`, `{ file }`, or `{ exec }` source; userinfo, query strings, and fragments are rejected.
- `access: public` forbids RFC1918, loopback, link-local, `.local`, and cloud metadata endpoints; `access: private` permits RFC1918, internal DNS, and canonical loopback (`localhost`, `127.0.0.1`, `[::1]`) while keeping cloud metadata and unspecified addresses unconditionally blocked.
- Strict four-tier precedence (`machine > organization > person > project`) locks gateway definitions, referenced upper-layer secrets, gateway-bound provider profiles, and built-in CLI bindings—project `.yunta/config.yaml` cannot define `gateways:`, bind `providers.<id>.gateway`, or override trusted gateway-bound profiles.
- When multiple non-equivalent gateway profiles for one built-in CLI exist at the highest trusted tier, runners must name an explicit profile id. `OrgPolicy.allow_personal_private_gateways` (default `true`) lets organizations disallow `person`-scoped `access: private` gateways.

## Fail-closed configuration keys

To prevent silent no-ops, Yunta rejects unwired keys at parse time with explicit diagnostics:

- `hooks:`, `mcp:`, YAML `knowledge.sources` objects, and unimplemented top-level keys (`packs`, `client`, `daemon`, `retention`, `learning`, `flaky`, `project.attributes`, and non-routing `server.*`) fail configuration parsing.
- `limits.*` (`visits`, `parallel_runs`, `object_size`, `artifact_size`, `checkpoint_size`, `contest_rounds`, `max_concurrent_runs_per_repo`, `disk`) and `permissions.commands` merge across layers and are checked by `yunta doctor --box`. Waiting runs consume no `parallel_runs` slot.

## Static checking and simulation

Use `yunta check <workflow>` and `yunta graph <workflow>` in normal repositories. From a Yunta source checkout with Rust, you can simulate full routing offline without calling any provider:

```sh
cargo run -p yunta-domain --example check -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml
cargo run -p yunta-domain --example walk -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml --gate kind=bug --gate depth=quick
cargo run -p yunta-domain --example walk -- packs/fragua/workflows/fragua-guided.yaml --config crates/domain/tests/fixtures/pack-config.yaml --input request="Cap retry backoff" --input second=false --output nodes.plan.tasks=4
```

## Event log, fold, and SQLite store

- Every transition appends to `events` ordered strictly by `(run_id, seq)` alongside outward `public_events`.
- `fold(RunState, &Event) -> RunState` handles every event variant exhaustively without wildcards; `next(&RunState, &CheckedWorkflow) -> Vec<Step>` derives deterministic next steps and stable step IDs.
- WAL-mode SQLite updates `runs`, `decisions`, and `object_refs` atomically in the same transaction as event appends, stores blobs content-addressed under `objects/<aa>/<sha256>`, refuses newer schema versions fail-closed, and rebuilds projections cleanly from events.
- Public [JSON Schemas](../../schemas) (including [event.schema.json](../../schemas/event.schema.json) and [receipt.schema.json](../../schemas/receipt.schema.json)) stay synchronized via `cargo xtask schema --check`.

[CLI and configuration reference](cli-and-config.md) · [Protocol and MCP reference](protocol.md)
