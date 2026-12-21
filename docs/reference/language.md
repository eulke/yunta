# Workflow language and replay

Use the [shipping workflow](../guides/writing-workflows.md) for a complete example. The [workflow types](../../crates/domain/src/workflow.rs), [expressions](../../crates/domain/src/expr.rs) and [static checker](../../crates/domain/src/check.rs) define the accepted language.

## Workflow structure

A workflow declares `version: 1` and a map of named nodes. A project file lives under `.yunta/workflows/`. Packs can supply workflows with their own prompts. Unknown keys and duplicate keys produce line and column diagnostics.

| If you need to… | Use | What to check |
| --- | --- | --- |
| Wait for earlier work | `after` | A dependency establishes order. Declare context separately for data the step needs. |
| Pick a path | `when` | Reference a choice or output available on that route. |
| Send work back | A gate option with `to` | Bound the return route and make the destination reachable. |
| Restrict a writer | `permissions: edit` with `scope` | Keep protected tests and specifications outside the edit scope. |
| Require proof at delivery | `invariant: true` on a command | Keep the invariant independent of ordinary step dependencies. |
| Publish a change | `kind: pull_request` | Check the base, credentials and prior approval gate. |

## Expressions, typed inputs, and templates

Predicates in `when`, `requires`, `fits` and `criteria.expect` use typed expressions over validated workflow inputs (`text`, `bool`, `int`, `enum`, `document`, with `required`, `default`, and `values` enforced at preflight and run start) and built-in expression roots (`run.changed`, `run.base`, `run.short_id`, `project.slug`, `workflow.name`, `work_item.*`, `vars.*`, and `attributes.*`). For example, `gates.depth == "quick"` selects the short route in [Fragua](../gallery.md). A reviewer can require `open("major") == 0` before leaving a review step.

For an `enum` input, the supplied value or its default must match one of the declared `values` exactly. `run.preflight` validates workflow defaults and any supplied values in both `readiness` and `launch` modes, while `launch` mode and `run.start` also require every required input. A `required: true` `text` input with a blank `default` fails validation with `invalid_input` at preflight, `run.start`, and `kind: call`.

`${...}` template spans in inline prompts, prompt files, and pull request titles are validated statically by `yunta check` and fail closed on parse or unresolved-reference errors at runtime while permitting optional `?` expressions (such as `${work_item.title?}`) to render empty when absent. If neither the workflow nor the forge configuration supplies a title, Yunta uses the request text literally.

A false `when` skips its branch. If Yunta cannot evaluate the condition after its dependencies finish, it offers to stop the run before downstream work starts.

An option with `requires` is available only when the expression evaluates to true. If a route skips the approval it depends on, a choice from an earlier visit cannot satisfy that requirement. If requirements and route limits leave no available option, Yunta offers to stop the run. Check the gate conditions and inputs before starting again.

An option's `fits` condition can be true, false or unknown until another step produces data. When a choice stops fitting, the gate moves forward to the next viable non-route option. An unconditional last option provides a ceiling. Gates can restrict who can resolve them with `approvers` (`gate_approver_denied`) and set a deadline with `expires`. At the deadline, Yunta selects `on_expiry` only when the option is still offered and the gate has no outstanding notes. An outstanding note cancels the automatic answer for that deadline, even if the author later retracts the note. If all running slots are occupied, the gate stays open until a later check can apply the answer.

## Sub-workflow calls (`kind: call`)

A `kind: call` node invokes another workflow (`workflow: <name>`) inside the same run under a hierarchical node path (`<call>/<child>`), preserving one unified event log, worktree, token budget, and receipt:

- **Typed inputs and gates:** `inputs:` and `gates:` accept literal values or `${...}` templates evaluated against the caller's environment, validated against the called workflow's declared `inputs:` and `kind: gate` options.
- **Outputs and child decisions:** Declared `outputs:` on the called workflow map back onto `nodes.<call>.<output>` (including document outputs for downstream `context:` and `plan:` reads). Gates, criteria, failure routes, and approvals inside the called workflow pause and resolve through the same `decision.*` protocol. Editing files cannot cancel an approved plan or proof, even after a call returns. Yunta uses the paths known when each document producer, call, or approval starts. A later approval keeps the checks in the document it shows even if the author's entry condition has changed. Routing decisions, findings, and replacement documents can still change which checks apply. Integrated tasks still protect subsequent edits and delivery. A missing optional proof export leaves the plan's own criteria in force.
- **Cycles, depth, and policy:** Static checking and runtime execution both reject recursive `call` cycles and nesting beyond `limits.call_depth`. Organization policy (`providers_allow`, `models_allow`, `network_ceiling`, pack signatures/publishers, and `ask` floors) applies transitively across all called workflows and on continuation after resume.

## Unsupported configuration features (fail-closed)

To prevent silent no-ops, Yunta rejects unwired configuration declarations fail-closed at parse time:

- `hooks:`, `mcp:`, YAML `knowledge.sources` objects, and unimplemented top-level keys (`packs`, `client`, `daemon`, `retention`, `learning`, `flaky`, `project.attributes`, and non-routing `server.*`) fail configuration parsing with explicit diagnostics.
- Configuration layers merge across `machine`, `organization` (`<data_dir>/org-config.yaml` or `YUNTA_ORG_CONFIG`), `person`, and `project` scopes, auto-discovering skills on disk into `available_skills`, honoring `pricing:` from trusted non-project layers, and enforcing `limits.*` (`visits`, `parallel_runs`, `object_size`, `artifact_size`, `checkpoint_size`, `contest_rounds`, `max_concurrent_runs_per_repo`, and `disk`) alongside `permissions.commands` on `yunta doctor --box`.
- Starts, resumes, new incidents, and answers that return a waiting run to execution share `limits.parallel_runs` across pods. Waiting runs use no slot. Duplicate incidents still update the occurrence count when every slot is in use.

## Time limits for checks

Set `limits.judgment_timeout` in configuration to budget time for one criterion or guard, including a build from a clean checkout. The default is `10m`. Use a positive duration such as `90s` or `15m`. Machine and personal settings establish the ceiling. A project can shorten it. Yunta records the effective value when a run starts.

The limit covers checks on the base, proof files, live work, task integration and delivery. A timeout produces `no_result`. It cannot demonstrate a failing test on the base. During closing and integration, Yunta routes inconclusive checks through `on_failure.infra` without asking the agent to repair code. A command node has its own `timeout`.

## Token budgets and task recovery

Yunta counts a completed turn once. Each turn reserves capacity in the run log before the provider receives the prompt. Reported usage consumes that reservation first. With 100 reserved and 35 reported, 65 remain reserved. Final usage replaces the estimate. A clean turn can settle reported counters even when their breakdown is uncertain. An interruption without a reliable total keeps the unused allowance reserved until the matching receipt arrives. A price alone cannot settle a token budget. A refusal for authentication, quota or rate limits releases the reservation when the provider reports no spend. A retry needs its own available allowance. The receipt separates the reported usage of each unconfirmed turn from its remaining reservation. With a finite run budget, a session without its own limit claims all remaining capacity and runs alone.

A session that reaches its own token limit stops its node with a decision that proposes a grant to that node (`session_tokens`); the retry runs under the raised limit, and Yunta checks the remaining run balance before opening another session. A grant names what it raises: the run budget (`tokens`) belongs to the run, and every other cap is raised for one node or, without a node, for every node.

An explicit `limits.strict_token_budget: true` requires an enforceable ceiling. Providers that can only report or interrupt cannot satisfy a strict finite limit. Preflight explains the incompatibility. With ordinary budgets Yunta adds usage reported by every active turn when enforcing the run limit. It asks active providers to interrupt when the total crosses that limit. A provider that reports usage only at the end can exceed the limit before Yunta can intervene.

Set `limits.downstream_tokens` to hold back part of a finite run budget for agents outside assigned tasks, such as reviewers. For example, a run limit of 500000 with 100000 held back gives task workers a cumulative ceiling of 400000, including earlier planning spend. The largest configured reserve applies. Omitting it leaves the full budget available.

The engine checks how many full reservations fit before starting a parallel batch. It uses the tighter session or node limit. A worker running alone can use the remaining unreserved allowance. An independent reviewer needs room for its whole configured session allowance. When a limit blocks work, grant the proposed amount or enter another whole number of weighted tokens; a grant of another cap takes the notation the configuration takes for that limit, such as `10m` of wall time or `512MiB` of memory. The organization ceiling still applies.

A read-only agent with `runners` records each completed report against the reviewed commit and inputs. When a quota failure stops the review, matching reports survive a restart. A change to the resolved skill instructions or compiled project knowledge requires fresh reviews from every role. Each role reads the same snapshot during the review. The workflow sets the reviewer roles even when the implementation uses a temporary runner override. A node override cannot collapse a review group into one session. When several roles share a profile, the report count tracks each role separately. The default `independence: session` requires separate sessions. Use `independence: provider` for different known providers or `independence: model` for different confirmed models. Two profiles of one provider cannot prove provider independence. An unconfirmed model blocks completion.

A restart preserves open questions and unconfirmed charges. A message that the provider explicitly declines before dispatch remains queued for the same assignment. Dependent tasks read the changes committed on their own checkout. If planning repeats after implementation, the base proof for an integrated assignment runs against the original baseline.

An integration repair uses the original session allowance. If the session reaches its limit before the repair or exceeds it during the repair, Yunta follows `on_failure.cap`. A retry configured only for merge conflicts cannot authorize a fresh session.

After a budget or infrastructure interruption, a task with a saved edit on the same base can finish through the usual checks before another model turn. An outstanding question, reviewer note or undelivered steering message requires another turn. Proofs selected when an assignment begins remain mandatory at delivery even if the edit changes the condition that selected them. A check that exits with shell status `126` or `127` supplies no proof. An inconclusive check skips the remaining commands in that phase. Restore the command and retry.

The run detail and `yunta status --json` show completed session totals separately from reported usage in progress. Reasoning counts toward output once. Providers may omit the reasoning breakdown. Prompt bytes measure text sent by Yunta, excluding the provider's own context. Tool counts measure reported activity. Older sessions can lack these details.

With a published task plan, `spec: inputs.proofs?` uses the run's `spec` input or its declared default. Omitting the optional input leaves the plan's own criteria in force. An unrelated proof output cannot replace it. Yunta checks supplied proofs against the plan and each task scope before writing files. Use a separate planner for supplied proofs so the scope is known before editing. A node with `plan: self` never inherits a specification through `after`. A specification test must fail on the base, even when it needs no additional files. Organization restrictions always apply. A protected project path requires the matching task approval even if the task has a broad scope. Tasks that share a proof file must agree on its contents. Paths such as `./tests//check.sh` and `tests/check.sh` identify the same file. Yunta verifies those contents again on the edited, integrated and delivery checkouts.

A task receives its assignment, direct dependencies and applicable shared contracts. The `task` tool returns proof paths, contestable checks and notes. Pass `include_contract: true` to request the assignment again. Session accounting attributes prompt bytes to repository instructions, knowledge, plan, assignment and explicit context where available. Formatting, instructions and follow-up turns also contribute to the total.

For a base proof, list only files that implement the check. A missing proof file gives the writer feedback to retry within the task budget. It never counts as a failing test on the base. If a command implements an approved plan without a task session, delivery runs the checks with their proof files on the original base. The merge queue repeats this comparison against the target commit. Missing or redirected files cannot establish a failing base check. When the check is already available on the base, use `proof: []`. Yunta rejects a proof list that copies every planned change onto the base, even if the file names use different relative spellings. In a contest, `approve_base` waives only the base demonstration for the named criterion. Its candidate check and all other criteria remain required. `approve` accepts the contested criterion itself.

Explicit workflow context reads still deliver their declared content. When planning repeats, the planner can revise its own prior output with `patch_submission`. Use the supplied `base_digest` for the first edit of a prior plan. It identifies that output in the current workflow invocation, even if the planner also reads another plan or submits a different output first. Choose either a JSON pointer or a task identifier. Edits of a rejected submission in the same session use the latest draft. Yunta validates the complete result, compares affected assignments at the next gate and applies the workflow's approval rules. Until the producer publishes a replacement, later edits and delivery keep the previous plan, its proof requirements and its approved exceptions. When a gate explicitly shows a plan and the selected option moves forward, its checks apply at delivery and during merge queue verification even if a command performs the edits. The gate selects visible outputs when the decision opens. A gate can show several plans and proof documents. Notes use the original position in `shows` even when a conditional read is absent. Each approved document keeps its own checks. A gate that shows changes before another possible editing step checks invariants, project guards and completed work. An excluded writer or a standby route cannot turn a final diff into a preview. A publisher on a standby route still checks every active approval, including those from standby gates. You can inspect each proposed proof command even when it has no associated file. Delivery requires all assignments under the current plan. A second approval can add proofs and trigger a fresh check of the same commit. Routing back for changes withdraws the prior approval at that gate. A replacement plan needs its own approval. A separately approved proof stays with the published plan selected when its author starts. If the same agent also submits a revised plan, its proof still refers to the incoming plan. To test the revision, publish it first and use a subsequent proof step. When multiple plans are available, select one in the proof producer's `context`, for example `context: [nodes.plan.tasks]`. If a finding changes which approvals apply, Yunta checks delivery again even on the same commit. A local edit also affects dependent assignments. Changes to shared instructions or integration order require full revalidation. Work retained on the same checkout must still pass the checks for the current candidate.

## Runner configuration (`model` and `effort`)

Each entry under `runners:` in `.yunta/config.yaml` declares a `provider`, an optional `model`, an optional `effort`, and an optional `fallback` list:

- Omit `model` or use `model: auto` for the provider default.
- With Claude, `model: haiku`, `model: sonnet` and `model: opus` follow the provider's latest recommendation in that family.
- Use a full model ID to keep a fixed version until you choose to change it.

A named profile in `providers:` takes precedence over a built-in name. A profile with `cli: claude` uses Claude's model families and effort levels. A profile with `acp:` uses the specified agent's command and permissions, even if you call it `claude`. Only the built-in Codex command runs a live model probe.

### Provider gateways and secrets (`providers.<id>.gateway`, `providers.<id>.secrets`)

A gateway is a property of the provider whose model traffic it carries. Trusted configuration layers (`machine`, `organization`, and `person`) set it on the provider, and the provider's `secrets` carry its credential:

```yaml
network:
  ca_bundle: "/etc/ssl/certs/corp-ca.pem"   # one trust store for launches and the daemon's clients; a bundle holds many roots

providers:
  claude:
    cli: claude
    gateway:
      url: "http://127.0.0.1:18787/anthropic"
      access: private          # public (default) | private
    secrets:
      - ANTHROPIC_AUTH_TOKEN: CORP_GATEWAY_TOKEN
  codex-corp:
    cli: codex
    gateway: "https://gw.corp.example"   # a bare URL is the same as `{ url: ... }`
    secrets:
      - OPENAI_API_KEY
  my-agent:
    acp: [my-agent, --acp]
    gateway:
      env: MY_AGENT_GATEWAY_URL
      base_url_env: MY_AGENT_BASE_URL
```

- `gateway` is a URL string, or a mapping with exactly one of `url`, `env`, `file`, or `exec`, plus optional `access` and `base_url_env`. A literal URL is `http://` or `https://` without userinfo, query string, or fragment; a host-resolved `env`, `file`, or `exec` source is read when a session launches and checked the same way. The URL's path is the base path the agent calls; Codex keeps its default API path when the URL has none.
- `access: public` forbids RFC1918, loopback, link-local, `.local`, and cloud metadata endpoints. `access: private` allows RFC1918, internal DNS, and canonical loopback hosts (`localhost`, `127.0.0.1`, `[::1]`) while keeping cloud metadata, unspecified, multicast, and broadcast addresses unconditionally blocked.
- Yunta tells each CLI its base URL the way the CLI reads it: Claude Code through `ANTHROPIC_BASE_URL`, Codex through its model-provider override. `base_url_env` names the variable for an agent Yunta knows no setting for (a custom `acp:` agent or Antigravity); it is refused on Claude Code and Codex, and a gateway on an agent with neither is refused with the fix.
- With a gateway, the CLI's public hosts are opened only when the provider's `hosts:` lists them.
- Every secret a provider names must resolve when a session launches: one that is undeclared or gives no value fails the launch with `secret_unavailable`, and an empty credential variable with `provider_credential_unavailable`.
- `loads: run | person` on a provider fixes what every session of that provider loads, in place of the step's `loads:`. Only a trusted layer sets it: on the project layer it is refused with `config_project_provider_loads`. A provider fixed to `person` cannot launch for a remote caller (`person_loads_from_remote`).
- Each `secrets` entry is a secret name, passed in the variable named like it, or `VARIABLE: SECRET` when the names differ. A secret that lands in one of the CLI's credential variables (Claude Code: `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`; Codex: `OPENAI_API_KEY`) makes the provider's secrets its credential, and the person's own login is never offered to the session. A secret in any other variable is just passed, and the CLI's own login stays the credential. A gateway-bound provider may name only declared secrets.
- Strict four-tier precedence (`machine > organization > person > project`) locks gateway-bound provider profiles, the secrets they name, and built-in CLI bindings. Project `.yunta/config.yaml` cannot set `providers.<id>.gateway`, override a trusted gateway-bound profile, alias or shadow a gateway-bound built-in CLI, or re-point a secret a higher layer's gateway-bound provider names.
- When multiple non-equivalent gateway profiles for the same built-in CLI exist at the highest trusted tier, runners must name an explicit profile id rather than the bare CLI name.
- `OrgPolicy.allow_personal_private_gateways` (default `true`) lets organizations forbid `access: private` gateways on providers a `person` layer declares while preserving pre-existing signed policy bundles. The policy's network ceiling and denied hosts also apply to every gateway.
- A loopback gateway's exact port is the only loopback port the sandbox opens (forwarded on Linux); a gateway on the daemon's own ports, and on a privileged port under Linux confinement, is refused.

`yunta provider status` shows each runner's selection under its provider profile. If project pins match an earlier starter template, `yunta doctor`, preflight and `yunta run` show a warning. A match can also be intentional. Review the affected runners with `yunta migrate`. To switch **all matching project pins** to automatic selection, run `yunta migrate --apply --id config.project.auto_models` or choose **Apply migration** in Settings. To keep some matches, edit only the runners you want to change instead. Starting a run leaves the file untouched.

Sessions record the concrete resolved model reported by the provider in the event log (`SessionOpened` and `SessionModelResolved`), `RunView`, and `Receipt`. When an organization policy sets a non-empty `models_allow` list, automatic runners fail closed (`policy_model_pin_required`) until an explicit allowed `model:` is pinned across all reachable runners, fallback chains, and called workflows.

Omitting `effort` keeps the provider default. An explicit supported level stays fixed. Set `effort: adaptive` to opt into task-specific effort on a supported profile. The runner requests low effort for a narrow assignment, medium for broader work and high for invariants, multiple dependencies or integration repairs when the profile declares that level. Other visits use the provider default. Custom ACP profiles keep their literal effort value, including `adaptive`. This setting never selects a workflow route or skips an approval.

Use `yunta check --config` to verify provider-specific effort values and `yunta provider models` to inspect the host's available choices.

## Static checking

A static check resolves names, permissions and expressions across possible routes. It cannot predict test results. To inspect both validation and one simulated route, use a source checkout.

```sh
cargo run -p yunta-domain --example check -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml
cargo run -p yunta-domain --example walk -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml --gate kind=bug --gate depth=quick
```

For a concrete preview, supply workflow inputs and sample outputs. A document output takes an item count. In the guided workflow, three tasks skip coordination and four require it. The other controls keep their declared defaults unless you set them. A missing predicate value or a gate answer that requires another visit stops the preview at that node.

```sh
cargo run -p yunta-domain --example walk -- packs/fragua/workflows/fragua-guided.yaml --config crates/domain/tests/fixtures/pack-config.yaml --input request="Update the guide" --input second=false --output nodes.plan.tasks=4
```

## Event log, fold, and SQLite store

- Every run transition is recorded in `events` ordered strictly by `(run_id, seq)` with a `PublicEvent` stream in `public_events`.
- `RunCreated.config` freezes what the work is (commands, guards, judges, runners, limits, network hosts, write and scope permissions, workspace) and nothing about how this machine reaches a provider, so replay never depends on a host value. The event also pins the exact raw `.yunta/config.yaml` bytes as an immutable `project_config_blob` and records whether a remote caller started the run (`remote_caller`).
- Every launch of a run (agent and task sessions, command nodes, judges, proofs, environment seeds) resolves its host configuration, such as gateways, provider profiles, secret sources, CA bundles, the upstream proxy, `env.pass` and read permissions, from the live trusted layers (`machine`, `organization`, and `person` unless a remote caller started the run) over that `project_config_blob`, clamped by the active organization policy. A trusted-layer change reaches the next launch without any event; live edits to `.yunta/config.yaml` reach a running run only when a person applies a runner's new definition from a failure decision (`rebind`), which records it as `runner_rebound`. When any launch of a step cannot start, because a layer no longer parses (`config_invalid`), a secret it declares is not declared or gives no value (`secret_unavailable`), `network.ca_bundle` cannot be read or staged (`network_ca_bundle_*`), the organization's `network_ceiling` forbids what it would reach (`policy_network_ceiling`: `network: open` under a ceiling below `open`, or extra hosts, MCP hosts or a provider host the CLI does not name under `none`), or a session's provider cannot run on this machine (a missing binary, no login, and the other provider issues), the step fails before anything runs with `launch_refused` and every such issue. A run's start refuses what the active ceiling forbids anywhere in the workflow; once the run has started, the ceiling is read at each launch, so a policy lowered while the run lives fails the launches it forbids instead of stopping the run. The rule is the same for every launch: an agent or task session, a command node, a check or guard of a closing or integration judgment, a proof, and the seed of an environment a node needs fail that node. The delivery judgment, its proofs and its environment seeds belong to no node: they fail on the delivery point, where a red delivery is reported (`delivery` for the judgment at the end of the run). A refused launch is not something the session or the command did, so a route for `session` or `command` never takes it; a workflow routes it under `on_failure.launch_refused` (or `"*"`) like any other failure, and with no route the step's failure decision asks "<node> could not launch" and shows each issue's message and fix. Retry launches again once the cause is repaired; the runners after the one that could not launch are not tried, because the cause is this machine's, and the next visit's prompt does not present the refusal as feedback on earlier work. A base comparison of a red delivery guard that cannot launch leaves the guard red and says why in its output.
- A session that fails records its cause in `node_failed`, and the step's failure decision asks "<node> failed: <what happened>", followed by the fix when the source of the cause knows one. For a node that runs a session, the decision offers `rebind` beside `retry`: it applies the runner definition the configuration gives now, as [Change a live run](../guides/recovery.md#change-a-live-run) describes. The cause comes from what knows it: the CLI's protocol (a refused credential or model, a quota, a rate limit, an exhausted context), the egress proxy (a host that was not allowed, a private address, an upstream proxy that failed, named with its fix), or two facts Yunta reads itself. No fragment of the CLI's error text names a certificate or a sandbox denial; text nobody explains is shown as the CLI wrote it.
  - `untrusted_certificate`: after a session fails with no cause from its protocol or the proxy, Yunta makes a TLS handshake to each model host the session reached (the gateway's when it is `https`, the CLI's public hosts otherwise; a loopback gateway always) through the session's exit (`network.upstream_proxy` for a public host when set) and checks the certificate against the session's roots, the system's roots file plus `network.ca_bundle`. An issuer those roots lack fails the session with the host and the fix: point `network.ca_bundle` at a PEM file holding that issuer. The handshake never gates a launch and is bounded to 10 seconds. A remote reader sees no host a host command printed.
  - `login_account_changed`: a Codex session under a built home can replace the person's login file. Yunta reads the account the file names before the session, after each turn of a task session kept open for integration repair, and again after its process ends; when it changed, or the file is gone or names no account, the session fails with the fix (log the CLI in as the account the run should use, or keep the session off the login with `providers.<id>.secrets`), whatever else the session did.
- `fold(RunState, &Event) -> RunState` handles every event variant explicitly without wildcards; `next(&RunState, &CheckedWorkflow) -> Vec<Step>` derives deterministic next steps with stable `StepId` values.
- `yunta-store` persists events in WAL-mode SQLite, updates derived `runs`, `decisions`, and `object_refs` tables in the same transaction, stores content-addressed objects under `objects/<aa>/<sha256>`, supports `VACUUM INTO` backups, refuses databases newer than the binary schema version, and rebuilds run-derived projections cleanly while preserving ingestion and merge-queue object roots.
- Public [JSON Schemas](../../schemas) include [events](../../schemas/event.schema.json) and [receipts](../../schemas/receipt.schema.json) and stay synchronized via `cargo xtask schema --check`.

[Check a workflow in Studio](../guides/web.md) · [Inspect events over the protocol](protocol.md)
