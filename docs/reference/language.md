# Workflow language and replay

See [Write and test a workflow](../guides/writing-workflows.md) for a complete runnable workflow. The authoritative definitions live in [workflow.rs](../../crates/domain/src/workflow.rs), [expr.rs](../../crates/domain/src/expr.rs), and [check.rs](../../crates/domain/src/check.rs).

## Workflow structure

A workflow file declares `version: 1`, optional `inputs`, optional `defaults`, and a map of named `nodes`. Project workflows live under `.yunta/workflows/`; personal workflows live under `~/.yunta/workflows/`. Unknown or duplicate keys fail static checking with exact line and column diagnostics.

| Goal | YAML key | What the checker enforces |
| --- | --- | --- |
| Choose a [workflow role](#workflow-roles-and-agent-profiles) | `role: builder` on a step or under `defaults` | A read-only agent can use `roles: [reviewer, reviewer-alt]` for several reviews. |
| Order steps | `after: [node_a]` | Acyclic graph; downstream nodes wait for prerequisites. Declare `context` separately for data reads. |
| Branch conditionally | `when: '<expr>'` | Every referenced gate choice or node output must be reachable on that route. |
| Loop back for revision | Gate option `to: fix`, `max: 2` | Target node must be reachable and return loops stay bounded. |
| Restrict file writes | `permissions: edit` + `scope: ["src/**"]` | A file tool of the agent is refused outside `scope`, and a step that changed anything outside it does not pass. The OS sandbox opens the whole worktree except its [protected paths](../explanation/security-and-sessions.md#who-holds-what-a-step-may-write), so name in `judges` the tests that nobody should change. |
| Choose what a step does [outside its plan](#files-outside-the-plan-outside_plan) | `outside_plan: ask` on `tasks`, `agent` or `defaults` | The organization, the project and the person can only make it stricter. |
| Require proof at delivery | `invariant: true` on `kind: command` | Invariants stand alone (no `after:` edge) and run automatically before delivery gates. |
| Compose another workflow | `kind: call`, `workflow: <name>` | Validates typed inputs and gates, rejects cycles, and enforces `limits.call_depth`. |
| Publish a pull request | `kind: pull_request` | Checks the project link, target base and prior approval gates. |

### Minimal multi-phase workflow with typed inputs and sub-workflow call

```yaml
version: 1
inputs:
  severity: { type: enum, values: [normal, urgent], default: normal }
  target_service: { type: text, required: true }
defaults:
  role: builder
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
| `message` | What the gate asks, in your words. A gate that shows a plan does without one: Yunta says there what your yes starts and how far the run goes by itself. A message you write goes under that. |
| `fits` | Evaluates to true, false, or unknown until upstream data arrives. When a chosen option stops fitting, the gate escalates to the next viable forward option (an unconditional last option serves as ceiling). |
| `approvers` | Restricts who can resolve the gate (`gate_approver_denied` for unauthorized actors). |
| `expires` + `on_expiry` | Applies `on_expiry` at the deadline only if the option is still offered and the gate has zero outstanding notes. Any note cancels automatic expiry for that deadline, even if retracted later. What the forge says of the pull request once the deadline passed does not change it. If all running slots are occupied, the gate stays open until capacity frees up. |

## Follow a pull request

Add `publish` and `watch` to a workflow whose `build` step changes the repository. In this example a CI failure takes priority over feedback. A comment that arrives while CI runs still counts when CI passes. To react to a comment immediately, use `on: new_comment` on its own.

```yaml
nodes:
  publish: {kind: pull_request, after: [build]}
  watch:
    kind: gate
    after: [publish]
    external: pull_request
    expires: 2h
    on_expiry: timeout
    options:
      - {id: repair, on: ci_failed}
      - {id: discuss, on: [new_comment, ci_passed]}
      - {id: handoff, on: ready}
      - {id: merged}
      - {id: closed}
      - {id: timeout}
```

Use `gates.watch == "repair"` in a later step's `when` to select its path. A list requires every condition in the same observation. While the pull request is open the first matching option wins. Merge and closure take their own routes. Keep both options. To wait without a deadline, omit the timeout option and both deadline fields.

The [signal definitions](../../crates/domain/src/pull_request.rs) give each spelling and its meaning. `ready` means a handoff to a person. CI passes, a reviewer approves the published commit, all threads are resolved and the branch includes the current base without conflicts. The pull request is out of draft and work in progress, automatic merge is off and it is outside the merge queue. A missing permission or an unknown result cannot satisfy a condition, even a negative one. If the connector can see checks but cannot read branch rules, it can still report a failure or a pending check. CI can pass only when the connector can verify the requirements. A green check from Yunta alone is insufficient.

Each read checks the published repository, branches and commit. A webhook asks for a fresh read. The daemon also polls, and `yunta sync <run-id>` asks for a read now. The run and `yunta status <run-id>` show what each step still needs. `yunta status <run-id> --follow` stays attached while the forge is the only one that can answer. A person, a recommendation or an answer supplied at launch cannot choose a signal route. Gates without `on` keep their state-based behavior.

`new_comment` looks for a new discussion entry or review reply since the gate opens. Editing a prior entry does not make it new. Another delivery of the same comment cannot advance the next gate. To give a later agent the observed checks and feedback excerpts, add `context: [pull_request]`. Treat that text as untrusted input.

### Change an existing pull request

After `publish`, use `kind: pull_request` with `set` to change settings on the published commit. The connector skips settings that already match and checks the result after each change. If a later change fails, earlier changes can remain in effect. GitHub accepts an expected commit when enabling automatic merge. For other settings, a concurrent push can cause a conflict after GitHub applies the change. Check the current pull request before retrying. A retry applies only the remaining changes. The step leaves the branch, receipt and verification check alone.

```yaml
  submit:
    kind: pull_request
    after: [publish]
    set: {draft: false, wip: false, auto_merge: false, queued: false}
  consent:
    kind: gate
    after: [submit]
    ask: always
    message: Allow automatic merge of this commit?
    options: [{id: enable_auto_merge}, {id: decline}]
  enable:
    kind: pull_request
    when: 'gates.consent == "enable_auto_merge"'
    set: {auto_merge: true}
```

Only a person's explicit approval of this publication can enable automatic merge. Place the approval directly before the update. A new publication, a change of commit or another settings update requires fresh approval. `queued: false` removes the pull request from the forge's queue. Joining the queue uses its own approval and verification process. See [connector setup](cli-and-config.md#select-a-pull-request-connector).

## Sub-workflow calls (`kind: call`)

A `kind: call` node executes another workflow (`workflow: <name>`) inside the same run under a hierarchical node path (`<call>/<child>`), sharing one event log, worktree, limit, and receipt:

- **Inputs and pre-answered gates:** `inputs:` and `gates:` accept literals or `${...}` templates evaluated in the caller's environment and validated against the child workflow's schema.
- **Outputs and nested decisions:** Declared `outputs:` map onto `nodes.<call>.<output>` for downstream `context:` and `plan:` reads. Child gates, criteria, and failure routes pause and resolve through the same `decision.*` protocol.
- **Cycles and policy:** Static checking and execution reject recursive `call` cycles and nesting past `limits.call_depth`. Organization policy (`providers_allow`, `models_allow`, `network_ceiling`, pack signatures, and `ask` floors) applies transitively across every call and resume.

## Plan revisions, proofs, and approval rules

| Situation | Engine behavior | What to declare or pass |
| --- | --- | --- |
| Revising a prior plan | Patches the prior plan output while keeping active proofs until a replacement publishes. Rejected draft edits in the same session patch the latest draft. One that takes the shape of the document away is refused and changes nothing. | Call `patch_submission` with `base_digest` and either a JSON pointer or the id of a step. |
| What an agent hands in is wrong | Refuses it once with everything that is wrong, each thing with its field and what goes there. A plan that leaves out what a person needs is wrong too. The agent mends it in the same session, before anybody is asked to read it. | Nothing. An agent receives the shape of each document it hands in, and with a `tasks` output also how to write a plan. |
| Gate shows a plan or proof | Advancing locks the shown document's checks for delivery and merge-queue verification—even if a command performs the edits or entry conditions later change. | List documents in `shows:` (for example `shows: [nodes.plan.tasks, nodes.spec.spec]`). |
| Routing back for changes | Withdraws prior approval at that gate; a replacement plan requires its own approval. What the reviewer writes with the answer is the first note the agent of `<node>` must answer. | Add a gate option with `to: <node>` and `max`. |
| Supplying external proofs | Checks proofs against the scopes of the plan's steps before writing files; a proof file that several steps share must have the same contents in each (paths normalize `./tests//check.sh` to `tests/check.sh`). | Use `spec: inputs.proofs?` with a separate planner so scopes are known before editing (`plan: self` never inherits a spec through `after`). |
| Selecting among multiple plans | Separately approved proofs stay bound to the published plan selected when their author started. | Pin the plan explicitly via `context: [nodes.plan.tasks]`. |
| Base-proof verification | A base proof must fail on the base commit and pass on the candidate; missing files trigger a retry rather than counting as a failing base test. | List only proof-implementing files, or `proof: []` when the check already exists on the base. Copying all planned edits onto the base is rejected. |
| Contesting a criterion | `approve_base` waives only the base failure proof while keeping candidate verification mandatory; `approve` waives the entire criterion. | Resolve the contest decision with the matching scope option. |

> [!NOTE]
> Review notes address the original index in `shows` even when an optional conditional read is absent. A gate showing changes before another possible edit still checks invariants, project guards, and finished steps; changes to shared instructions, integration order, or findings trigger full revalidation even on the same commit.

### When each step of a plan starts

A step starts as soon as every step it names in `depends_on` is on the branch of the run. It waits for no other. `concurrency` on the `tasks` node says how many can be at work at once, and with fewer places than ready steps the first ones in the plan go first. Finished steps go on the branch one at a time, and each has to pass the checks of those already there.

| The plan or the run says | What waits | What goes on |
| --- | --- | --- |
| `ask_first` on a step | The step, until somebody chooses **Go ahead** or **Leave it out**. With `wait`, the question comes that long after what the step depends on is done, and with `on`, that day. | Every step that does not depend on it. |
| `who` on a step, for one that no agent does | The step, from when what it depends on is done until somebody chooses **It is done** or **Leave it out**. | The same. What they write with **It is done** reaches the agent of every step that depends on it. |
| `not_before` on a step | The step, until that day begins where Yunta runs. | The same. |
| An agent asks about its step, such as for a file its plan does not name | That step, with its work kept. | The same. The answer can come at any moment, whatever the other steps are doing. |
| A step fails | Every step that has not started. | The steps at work end and go on the branch. Then `on_failure` decides. |
| A question about the whole run, such as a gate | Every step that has not started. | The steps at work end and go on the branch. |

- No answer means not yet. A question about a step has no deadline and nothing answers it by itself.
- **Leave it out** also leaves out every step that depends on it. The run goes on without them, and its delivery does not ask for their criteria. A gate that shows the change says which steps were left out, and so does the pull request.
- With `plan: self`, one session plans and builds. When the plan has a step with `ask_first`, `who` or a day of its own, handing it in ends that session, and the run builds it step by step with the rules above. The agent has to hand such a plan in before it changes any file.
- An `agent` node that builds a whole plan does it in one go, so nothing can stop it in the middle. A plan for one has no `ask_first`, `who`, `not_before` or `starts`. One that does goes back to its author, who leaves out what needs a person or a day and says so in the limits of the plan. To have those stops, build the plan with a `tasks` node.
- When nothing can be done until somebody answers or a day comes, the run rests. One that waits only for a day has the status `held` and says when it goes on, as `Resumes Friday at 9:30`. Nobody has to do anything. A run at rest takes no place of `parallel_runs`, and needs a free one to go on. When its day comes it waits for one. An answer that finds none is refused, and you can give it again later.
- An answer to a step of a plan that was replaced since is refused (`question_ended`), and says what became of the question.

## Files outside the plan (`outside_plan`)

A step of a plan says which files it changes. `outside_plan` says what it does when it needs another one:

```yaml
nodes:
  implement:
    kind: tasks
    plan: nodes.plan.tasks
    outside_plan: { ask_in: ["migrations/**"], ask_after_files: 4 }
```

| Value | What the step does |
| --- | --- |
| `go_on` | Takes the file, goes on and says so. The default. |
| `{ ask_in: [<paths>], ask_after_files: <n> }` | Asks for a file in one of the paths, or once this step is past `n` files of its own accord. Goes on with the rest. Either key can stand alone. |
| `ask` | Asks for each file and waits. The steps that do not depend on it go on. |
| `{ go_on_in: [<paths>] }` | Asks, except in the paths. |
| `never` | Does without the file and says so. |

- **Where it goes:** `permissions.outside_plan` in the configuration of the machine, the organization, the person and the project, and `outside_plan` on a `tasks` or `agent` node or in `defaults`. The strictest one wins, and two that ask in some cases ask in the cases of both.
- **For one plan:** the option picked where the plan is approved, or `yunta decide <run-id> approve --outside-plan <value>`, takes the place of the others for that plan. It is never looser than the organization or the machine allows, nor than an `ask: always`, and the approval records it. Another round of the plan starts from the others again.
- **`ask: always`** on an `agent` node, or in the `defaults` of the workflow or of the configuration, asks here too, except under `never`, where there is nothing to ask.
- **A reason, always:** the step says why it needs the file, and for a test that was there before the run, what the test expected and what it expects now. A step that leaves a file nobody named without a reason does not close. The files of a step you left out are not in the plan any more.
- **Existing tests:** `workspace.test_paths` says which files are tests. With nothing there, Yunta takes the usual names, such as `tests/`, `*_test.*` and `*.spec.*`. A plan that changes one says it before your yes. Only the proof that a step writes itself, in a file of tests that was there, waits for the review: until it is written nobody can say whether it changes one. An agent that reads the changes of the run and cannot edit is a review: it says of each test that changed whether it had to, and does not close without that.
- **What it asks for:** files and folders by their names. A folder ends in `/` and stands for everything in it. A pattern such as `docs/*.md` is refused, and a `[` is a letter of the name.
- **Settings of your tools:** a step asks for [one of them](../explanation/security-and-sessions.md#the-settings-of-your-tools) under `go_on` too, unless a path of `go_on_in` says its name: `{ go_on_in: [.vscode/**] }`.
- **Closed under every value:** `.git`, `.yunta`, the `AGENTS.md` and `CLAUDE.md` of every folder, `permissions.paths.deny`, `judges` and the proofs of the plan. A plan cannot open them either, except for a file of `judges` that you said yes to. For the instructions of a folder beneath the root, give the step a `scope` in the workflow.

## Limits and recovery

### Check timeouts (`limits.judgment_timeout`)

Set `limits.judgment_timeout` (default `10m`, e.g. `90s` or `15m`) to bound any single criterion or guard, including clean-checkout builds. Machine and person layers set the ceiling; projects may only shorten it. A timeout yields `no_result` (never a failing base proof) and routes closing/integration failures through `on_failure.infra` without asking the agent to edit code. Command nodes use their own `timeout` field.

In Git projects, each plan criterion gets a fresh checkout of the base commit. Direct Cargo commands in the same plan can reuse compiler intermediates in a private directory. With `workspace.warm`, Yunta uses the configured paths instead.

When a plan or spec takes more than 45 seconds to check in a separate checkout, `submit` or `patch_submission` can return `accepted: false` with the command in `running`. Call `submit` with only the same `output` to keep waiting. Sending the same value also reuses the check. Sending a different value, cancelling the waiting call, or ending the turn stops it. Only a call that receives the result can accept the document.

A proposed finding runs its criterion on the files the agent edits. Plan criteria do the same in projects without Git. The call waits for each command under its usual judgment timeout. Cancelling the call stops the command. These checks have no background work to poll.

The `check` tool also runs on the live files. After 45 seconds it stops and returns `incomplete: true`. Ask for one `criterion` or end the turn for full closing judgment.

### Limits of cost and tokens

`max_cost` and `max_tokens` limit a run, or each session of a step. Write one, or both to stop at the first one reached. Without them there is no limit:

```yaml
version: 1
max_cost: $25
max_tokens: 40M
nodes:
  sort:
    kind: agent
    max_cost: $0.50
    prompt: "Say which files this request needs."
```

- **At the top of the workflow:** what one run of it may use. The lowest of this and `limits.cost_per_run` or `limits.tokens_per_run` holds, unless the person who starts the run sets another limit. A `call` ignores the one of the workflow it runs, because the whole run has one limit.
- **On an `agent` or `tasks` node:** what each session of the step may use. The lowest of this and `limits.cost_per_session` or `limits.tokens_per_session` holds, in a called workflow too.
- **When a limit is passed:** a turn under way is interrupted and its step asks. A grant raises the limit of the run (`cost`, `tokens`) or of the step (`session_cost`, `session_tokens`), and the step goes on. A turn that ends by itself keeps its work, also past the limit, and the next one does not start.
- **How far past it can go:** a provider says what a request used when the request ends. A run can pass its limit by what its open requests use.
- **Sessions that run together:** a session with a limit of its own sets that amount aside from the run's when it starts, and what it does not use goes back. An independent reviewer starts only when its whole amount is left. A step of a plan can start with less when no other is at work. A session with no limit of its own sets nothing aside, so several run together while the run has room.
- **Kept for later steps:** `limits.downstream_cost` and `limits.downstream_tokens` are what a plan leaves for the steps of the workflow after it. With a run limit of `$25` and `downstream_cost: $4`, the plan stops at `$21`, what the steps before it used included. The question then says that the run keeps `$4`, and each amount you can choose says what it leaves for the plan.
- **Models with no price:** their tokens count for a limit of tokens and add nothing to one of cost. A start warns when a model of the run has no price.
- **Exact limits:** `limits.strict_budget: true` refuses to start a run that has a limit of cost or tokens.

[What a run costs](../guides/costs-and-limits.md) · [Keys of the configuration](cli-and-config.md#limit-keys)

### Visits and attempts

- **`limits.visits`:** counts each time the run enters a step, over all its steps. A retry under `on_failure` is a visit too. A run that reaches the limit asks, and a grant of `visits` raises it for the whole run.
- **`attempts`:** on an `agent` or `tasks` node, how many times the session may hand in work that its criteria reject, inside one visit, before the step fails (default `3`).

### Multi-role reviews and interrupted steps

A read-only agent with `roles: [reviewer, reviewer-alt]` opens one session per role. The reports stay separate even when both roles use the same agent profile. If any role repeats, Yunta identifies the reviewers by position (`review-1`, `review-2`, …). Use these names to [pick a model for one reviewer](cli-and-config.md#pick-the-models-of-one-run).

- Each reviewer tracks its own report against the reviewed commit and compiled context snapshot. When a quota failure stops the review, matching reports survive a restart. Changing skills or compiled project knowledge invalidates cached reports. Use `independence: session` (default), `independence: provider` (distinct providers), or `independence: model` (distinct models, each named by its CLI, [counted when the review ends](#when-a-cli-changes-the-model)). When one reviewer asks you something, the others go on until they finish or cannot go on. Your answer is part of what every one of them reads, so each makes its review again with it.
- **Interrupted work:** A step with a saved edit on the same base can finish through its normal checks before spending another model turn, unless an open question, a reviewer's note or a queued message remains. Shell exit codes `126` and `127` produce inconclusive results and skip remaining commands in that phase until the binary is restored.
- **Integration repairs:** Share the limit of the session that did the step. One that passes it follows `on_failure.cap`.

## What a step reaches (`network`)

`network` says what a step or a command may reach, besides the provider that the session of an agent talks to:

| `network:` | What it opens |
| --- | --- |
| `none` | Nothing |
| `[crates.io, "*.npmjs.org"]` | Those hosts, over HTTP and HTTPS |
| `open` | Every public host |
| `[localhost]` | The ports of this machine, for the servers that the step starts. It goes beside hosts too: `[localhost, crates.io]` |

- **Where it goes:** on a step of kind `agent`, `tasks` or `command`, and on a command under `commands:`. `network.hosts` in the configuration speaks for all of them. Its hosts are open to every agent session, and its `localhost` to every step, command and check, except a step with `network: none` and a command with `network: []`.
- **`localhost` is for tests that start a server:** a web application, a database, a browser. Some tools talk to themselves over a port and stop without it, as Gradle does. A check that runs one of the `commands:` gets what that command declares. A check written as a shell line gets `localhost` only from `network.hosts`.
- **It opens no server of yours on macOS:** a port that a program has when the step starts stays closed, so a test never reaches the database you work with. A program that starts to listen later can be reached.
- **A server of the step needs a free port on macOS:** on one that you already use it gets `Permission denied`, and not `Address already in use`. A tool that tries the next port only after the second message stops there, so give it another port, or port `0`, which takes any that is free.
- **On Linux each step has ports of its own:** it starts servers with the word or without it, and never meets yours. Declare the word anyway, so that the workflow also runs on macOS.
- **No port and no address:** write `localhost`, not `localhost:3000` nor `127.0.0.1`. The word opens every free port.

## Workflow roles and agent profiles

A **role** names a job such as `reviewer`. An **agent profile** configures the provider, model, effort, fallbacks and [identity](#agent-profile-identity) for an agent. Several roles can use one profile.

In the workflow, set `role` on an `agent` or `tasks` step. Steps that omit it inherit `defaults.role`. To ship a tested model with a role, add an entry under `defaults.roles`.

```yaml
version: 1
defaults:
  role: builder
  roles:
    reviewer: { cli: codex, model: gpt-6.3-astra, effort: high }
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Identify the riskiest part of the change.
    outputs: { summary: text }
  check:
    kind: agent
    role: reviewer
    after: [plan]
    context: [nodes.plan.summary]
    prompt: Check whether the analysis covers error paths.
    criteria:
      - { expect: 'open("major") == 0', proves: No major finding remains open }
```

A workflow default requires a built-in `cli` and a fixed `model` ID. A family name or `auto` fails validation here. The `effort` is optional. Keep credentials, commands, provider profiles and fallbacks in the destination’s configuration. A trusted gateway for that CLI still applies. An ambiguous gateway or a different provider hiding the built-in CLI blocks the default.

In your configuration, define reusable profiles under `agent_profiles`. Assign a role to a profile by name under `assignments`. Initialization writes `starter_agent_profiles` in the project file to fill in missing names. An explicit profile in any layer takes precedence over a starter profile.

```yaml
version: 1
agent_profiles:
  builder: { provider: claude, model: opus, effort: high, fallback: [codex/gpt-astra, spare] }
  spare: { provider: codex }
  auditor: { provider: claude, model: claude-opus-5-6 }
assignments:
  reviewer: auditor
```

Yunta resolves each role in this order.

1. An explicit assignment wins. Here, `check` uses `auditor`. Other workflows that ask for `reviewer` use it too.
2. Without an assignment, the workflow’s default for that role wins. Removing `reviewer: auditor` from this example selects `gpt-6.3-astra`, even if you also have a profile named `reviewer`.
3. Without either, Yunta looks for an agent profile named after the role. Here, `plan` uses `builder`.

Assignments apply separately to each role. The nearest [configuration layer](cli-and-config.md#configuration-layers-and-merge-order) that sets the role wins. Removing the project entry restores the inherited choice. Remote servers, organization projects and relayed requests omit the private file on the host. Assignment targets and named fallbacks refer directly to profiles, so an assignment for `auditor` cannot redirect `reviewer: auditor`.

An assigned profile and its named fallbacks must exist at the assigning layer or above. A nearer layer that redefines one of them or redirects its provider must also set the assignment explicitly. An invalid assignment blocks a workflow that uses the role, even if the workflow has a working default.

A role must resolve consistently across [calls](#sub-workflow-calls-kind-call). If two workflows use the same unassigned role, give both the same default or omit it in both. To resolve a conflict, assign the role once in the destination’s configuration.

The run records its choices when it starts. A later change to a role assignment or a workflow default applies to new runs. Use [a model pick or an explicit agent profile](cli-and-config.md#pick-the-models-of-one-run) to change one run. Organization policy applies to every choice.

### Model rules

A profile can follow the provider’s default, track a family or stay on one version. A run keeps the exact version it selects at the start.

| `model:` | Yunta calls it | What a new run starts with |
| --- | --- | --- |
| Omitted, or `auto` | `Claude Code default` | The model the CLI runs when nobody asks for one |
| A family, `opus` | `Latest Opus` | The newest version of the family that the CLI lists and your organization allows |
| An ID, `claude-opus-5-6` | `Opus 5.6` | That version, until someone changes the configuration |

`yunta provider models` prints the families and the IDs each CLI lists:

- **Claude Code** has the families `haiku`, `sonnet`, `opus` and `fable`. It takes a family by its name, so a run can start with one before Yunta has the list.
- **Codex** has families such as `gpt-sol` and `gpt-astra`, and IDs such as `gpt-6.3-astra`.
- **Antigravity** has families such as `gemini-neon`, and IDs such as `gemini-4-neon`.
- **Codex and Antigravity take exact IDs only.** A start that cannot get their list refuses a family (`models_not_listed`).
- **A provider's default** is the one its CLI has under `defaults.loads`. A step with another `loads:` runs the default of that one, so the run says `Codex default` for it until the session opens and names its model.
- **A custom `acp:` agent** takes an ID as you write it. A name an agent does not list is not an error: the agent answers for it.

A provider profile under `providers:` follows the CLI it runs: `cli: claude` takes the families and the levels of Claude Code. A profile with a `gateway` also takes the place of that CLI, so an agent profile with `provider: claude` runs on it. `provider: agy`, after the program of Antigravity, is `antigravity`. Lists, sessions and organization policies have each provider by one name, the profile's or the CLI's ID, whichever name the agent profile uses. Yunta asks a CLI for its models when a screen offers them or a start needs them, and a provider with a `command:` of its own only when a person looks for new models ([how lists are kept](cli-and-config.md#model-lists)).

### Effort

- `effort` takes one of the levels of the model: `low`, `medium`, `high`, `xhigh`, `max`, and on Codex `ultra` and `persistent`. The levels differ from one model to another. Omit it for the model's own level.
- When the model a rule stands for lacks the level, the session runs at the model's own level and the launch report warns about it. So `effort: xhigh` keeps working when the newest version has no such level.
- `effort: adaptive` asks for low effort in narrow steps, medium in broader ones, and high for invariants, steps with several dependencies and integration repairs. It needs a model with those three levels.
- `effort` never changes the routes of a workflow or its approvals.

### Agent profile identity

Give an agent profile an `icon` to recognize it across screens and a `personality` to guide how it works. Both are optional. Two profiles can use the same model and work differently.

```yaml
version: 1
agent_profiles:
  reviewer:
    provider: codex
    icon: owl
    personality: |-
      Lead with the highest risk.
      For each finding, show how to reproduce it.
```

Choose a built-in icon in **Settings → Agents → Agent profiles**. The terminal shows its name in brackets. A step keeps its role when another profile takes over. The new profile brings its own icon and guidance. Switching only the model keeps the profile’s identity.

Yunta trims surrounding whitespace and accepts up to 2,000 Unicode characters. Blank text clears the personality. Yunta sends the text literally at the start of a conversation and on a fresh handoff. Resuming the same conversation keeps its context. The guidance grants no permissions and changes no workflow rules. Side chat uses its own instructions.

A run keeps the definition it starts with. A [rebind](../guides/recovery.md#rebind-an-agent-profile-after-an-account-failure) can apply a new personality. If an agent using that profile is waiting for an answer, it reads the answer in a fresh conversation with the new instructions. Agents on other profiles keep their conversations. An icon change alone takes effect on the next run.

Keep secrets out. The provider receives the guidance and the local run record stores it.

### Fallbacks and picks

`fallback` lists what takes over, in order, when an agent cannot continue because its account is out of quota, its login is refused or it has no access to the model, or the model does not take a [request flagged as unsafe](#when-a-cli-changes-the-model). Each entry is one of these:

| Entry | What goes on |
| --- | --- |
| An agent profile, `spare` | Uses that profile’s model and effort. If no profile has the name, Yunta tries the provider with that name on its default model. |
| A model, `<provider>/<model>[:<effort>]`, as `codex/gpt-6.3-astra:high` | Uses that model in place of the profile’s model. The model is an ID, a family for its newest version, or `auto` |

- A fallback model inherits the profile’s **effort** if the model supports it. Otherwise it uses its own default. Append `:default` to request the model’s default explicitly.
- **The version** stays fixed from the start under the same conditions as the profile’s model. For example, `codex/auto` respects the step’s `loads:`. A `rebind` fixes versions for the list it applies. Resuming with a different profile fills in [missing versions](../guides/recovery.md#resume-close-delete-and-prune-runs).
- Yunta tries the entire list before following the fallback lists of other profiles. A model has no list of its own. Yunta skips entries that would repeat an earlier launch.
- **A level that only a custom `acp:` agent knows** cannot be written in an entry, because an ID may hold a `:`. Define an agent profile with that `effort` and add its name to the list.
- **Checks:** a start checks each entry as it checks an agent profile. An unknown provider, a level the provider does not know or a model your organization does not allow refuses it, and a model its provider does not list is a warning. What follows the last `:` of a listed model was meant as its level, so `claude/opus:hgih` is refused (`effort_not_offered`) and not sent as an ID. `yunta check --config`, `yunta config set` and MCP say it too, once the provider has listed its models.
- **Reviewers that must differ** never fall back, because what takes over from one could be what another one runs. Their profile’s fallback list still applies to other steps.

What a person picks, and what an organization allows:

- A model pick replaces the profile’s model and keeps its `fallback` list. Reviewers under `independence: provider` or `independence: model` keep their own models unless the pick names their step.
- [`models_allow`](../guides/organizations.md#allow-models) judges the exact version, whether a rule or a person chose it. A start that needs a list to know the version asks the CLI for it, and is refused when the CLI gives none (`models_not_listed`). A provider's default is refused (`policy_model_pin_required`) when the provider does not say which model it is.

### When a CLI changes the model

A CLI can put another model in the place of the one a session was asked to run. Claude Code and Codex do it when a request is flagged as unsafe. Claude Code also does it when its settings name fallback models and the first one does not answer or is not available on the account. Yunta tells every change it can see, and one of them it decides itself:

- **A flagged request goes to the agent profile’s fallbacks.** The next one of the list takes over the work in a session of its own, with what was done and what you said. The model the CLI would put there does not answer: Claude Code starts with its own switch for it off, and where a CLI moves all the same, Yunta stops the turn and takes nothing of it. The next step starts with its own agent profile.
- **With nobody left in the list,** or no list, the model the CLI chooses goes on. That is so for a reviewer under `independence` too, which has no fallbacks. When the CLI chooses none, the step stops and [asks you for another model](../guides/recovery.md#go-on-with-another-model).
- **Every provider keeps its own controls.** Yunta turns none of them off, and the next model judges the request with those of its provider.

What holds for every change:

- **The model you picked stays.** Screens and receipts keep naming it, and say beside it which one answers, with the reason when the CLI gives one: `Fable 5.2 → Opus 4.8 (flagged request)`. Each answer has the name of the model that wrote it.
- **A retry or a resume** starts on the model you picked, not on the one that took over.
- **Spending and permission** follow the model that answers. Each turn counts for the model that ended it, and [`models_allow`](../guides/organizations.md#allow-models) judges a model the CLI moves to.
- **Reviewers under `independence: model`** must not share a model. Every model that wrote part of a review counts, not only the one it ends on. A review that a restart cuts is made again from its start, and counts for the model that makes it again. A finding of the cut one stays open until somebody settles it. When two reviews have one in common, the step fails and says which: `review failed: both logic and compatibility ran on Haiku 5.5, and this step asks for different models.` It fails too when Yunta cannot tell which model a reviewer ran on, as with a name only a gateway knows. A retry runs one of them again, the one whose CLI moved when only one did, and can take another model for it. `on_failure.independence` routes this failure. A `"*"` route leaves it alone, and with no route of its own the step asks you.
- **Behind a gateway,** Yunta neither tells nor stops a change to a name it cannot place, such as `corp-large`, unless the CLI says that it moved to it. Codex gives no reason there that Yunta can trust, so the model it moves to goes on. A request that the provider refuses outright as unsafe goes to the fallbacks there too.

Run `yunta provider status` to see the model of each agent profile, and `yunta check --config` to check the file. `yunta migrate --apply --id config.project.auto_models` takes out the versions an earlier starter configuration wrote.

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
- `access: public` forbids RFC1918, loopback, link-local, `.local`, and cloud metadata endpoints; `access: private` permits RFC1918, internal DNS, and canonical loopback (`localhost`, `127.0.0.1`, `[::1]`) while keeping cloud metadata, unspecified, multicast, and broadcast addresses unconditionally blocked.
- Yunta tells each CLI its base URL the way the CLI reads it: Claude Code through `ANTHROPIC_BASE_URL`, Codex through its model-provider override. `base_url_env` names the variable for an agent Yunta knows no setting for (a custom `acp:` agent or Antigravity); it is refused on Claude Code and Codex, and a gateway on an agent with neither is refused with the fix.
- With a gateway, the CLI's public hosts open only when the provider's `hosts:` lists them.
- Each `secrets` entry is a secret name, passed in the variable named like it, or `VARIABLE: SECRET` when the names differ. A secret that lands in one of the CLI's credential variables (Claude Code: `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`; Codex: `OPENAI_API_KEY`) makes the provider's secrets its credential, and the session is never offered the person's own login. A secret in any other variable is only passed, and the CLI's own login stays the credential. A gateway-bound provider may name only declared secrets.
- Every secret a provider names must resolve when a session launches: one that is undeclared or gives no value fails the launch with `secret_unavailable`, and an empty credential variable with `provider_credential_unavailable`.
- Before a run, the preflight reads each secret a launch of the workflow may resolve (a node's, its MCP servers', its providers', and those of each command its launches run: a command node's, an agent node's `run` criteria, the seed command of a node's environment, and the guards when a node may write the tree), and `yunta provider status` a provider's: a name no trusted layer declares or an `env` or `file` source that gives no value is reported with the issue the launch would fail with, and blocks the start. Each value read is dropped. An `exec` source runs only at a launch, and so does the read of a `file` source that is a named pipe or a device: a check reads only a regular file and never waits for a pipe's writer. A command that only a task's criterion names is not known before the run, and the judgment of a delivery to a target branch reads that branch's configuration, so both resolve their secrets when they launch.
- The preflight asks nothing of the machine for a node the request's inputs rule out for the whole run: a node whose `when:` reads only `inputs` and is false, or one that requires such a node's output, is left out of the launch report with its provider, its secrets, the read and dial of its gateway, and the workflows only it calls. A node whose `when:` waits on a gate, an output, the changed paths, or the open findings stays in the report, because the run may still launch it. What the configuration declares is checked for every node, as a start checks it: the roles and commands a node names, the agent profiles its roles select and each provider’s gateway binding, so a binding the configuration gets wrong blocks the start whatever the inputs.
- `loads: run | person` on a provider fixes what every session of that provider loads, in place of the step's `loads:`. Only a trusted layer sets it; the project layer is refused with `config_project_provider_loads`. A provider fixed to `person` cannot launch for a remote caller (`person_loads_from_remote`).
- Strict four-tier precedence (`machine > organization > person > project`) locks gateway-bound provider profiles, the secrets they name, and built-in CLI bindings—project `.yunta/config.yaml` cannot set `providers.<id>.gateway`, override a trusted gateway-bound profile, alias or shadow a gateway-bound built-in CLI, or re-point a secret a higher layer's gateway-bound provider names.
- When multiple non-equivalent gateway profiles for one built-in CLI exist at the highest trusted tier, agent profiles must name the provider profile explicitly. `OrgPolicy.allow_personal_private_gateways` (default `true`) lets organizations disallow `access: private` gateways on providers a `person` layer declares. The policy's network ceiling and denied hosts also apply to every gateway.
- A loopback gateway's exact port is the only loopback port the sandbox opens (forwarded on Linux); a gateway on the daemon's own ports, or on a privileged port under Linux confinement, is refused.

## Fail-closed configuration keys

To prevent silent no-ops, Yunta rejects unwired keys at parse time with explicit diagnostics:

- `hooks:`, `mcp:`, YAML `knowledge.sources` objects, and unimplemented top-level keys (`packs`, `client`, `daemon`, `retention`, `learning`, `flaky`, `project.attributes`, and non-routing `server.*`) fail configuration parsing.
- `limits.*` (`visits`, `parallel_runs`, `object_size`, `artifact_size`, `checkpoint_size`, `contest_rounds`, `max_concurrent_runs_per_repo`, `disk`) and `permissions.commands` merge across layers and are checked by `yunta doctor --box`. Waiting runs consume no `parallel_runs` slot. A start, a resume or an answer that sets a run going needs a free one.

## Static checking and simulation

Use `yunta check <workflow>` and `yunta graph <workflow>` in normal repositories. From a Yunta source checkout with Rust, you can simulate full routing offline without calling any provider:

```sh
cargo run -p yunta-domain --example check -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml
cargo run -p yunta-domain --example walk -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml --gate kind=bug --gate depth=quick
cargo run -p yunta-domain --example walk -- packs/fragua/workflows/fragua-guided.yaml --config crates/domain/tests/fixtures/pack-config.yaml --input request="Cap retry backoff" --input second=false --output nodes.plan.tasks=4
```

## Event log, fold, and SQLite store

- Every transition appends to `events` ordered strictly by `(run_id, seq)` alongside outward `public_events`.
- `RunCreated.config` freezes commands, guards, judges, agent profiles, role assignments, limits, network hosts, write and scope permissions and the workspace. For roles with assignments or workflow defaults, the run also keeps the provider identity needed to check later launches. Host credentials and gateway settings stay outside that configuration. The event pins the exact raw `.yunta/config.yaml` bytes as `project_config_blob` and records whether a remote caller starts the run (`remote_caller`).
- Every launch of a run (agent and task sessions, command nodes, judges, proofs, environment seeds) resolves its host configuration (gateways, provider profiles, secret sources, CA bundles, the upstream proxy, `env.pass`, and the read and system permissions) from the live trusted layers (`machine`, `organization`, and `person` unless a remote caller started the run) over that `project_config_blob`, clamped by the active organization policy. A trusted-layer change takes effect at the next launch. If the provider identity for a bound role changes, Yunta refuses to continue with that provider (`role_provider_changed`). Live edits to `.yunta/config.yaml` reach a running run only when a person applies an updated agent profile from a failure decision (`rebind`), which records it as `agent_profile_rebound`.
- When any launch of a step cannot start, the step fails before anything runs with `launch_refused` and every issue that stopped it:
  - a layer no longer parses (`config_invalid`);
  - a secret it declares is not declared or gives no value (`secret_unavailable`);
  - `network.ca_bundle` cannot be read or staged (`network_ca_bundle_*`);
  - the organization's `network_ceiling` forbids what it would reach (`policy_network_ceiling`: `network: open` under a ceiling below `open`, or extra hosts, MCP hosts, or a provider host the CLI does not name under `none`);
  - a session's provider cannot run on this machine (a missing binary, no login, and the other provider issues).
- A run's start refuses what the active ceiling forbids anywhere in the workflow. Once the run has started, the ceiling is read at each launch, so a policy lowered while the run lives fails the launches it forbids instead of stopping the run.
- The rule is the same for every launch. An agent or task session, a command node, a check or guard of a closing or integration judgment, a proof, and the seed of an environment a node needs fail that node. The delivery judgment, its proofs, and its environment seeds belong to no node: they fail on the delivery point, where a red delivery is reported (`delivery` for the judgment at the end of the run).
- A refused launch is not something the session or the command did, so a route for `session` or `command` never takes it. A workflow routes it under `on_failure.launch_refused` (or `"*"`) like any other failure; with no route, the step's failure decision asks `<node> could not launch` and shows each issue's message and fix. Retry launches again once the cause is repaired. A `retry` route runs the node's whole visit again, so a `"*"` retry of a closing check that could not launch runs the node's session again, up to the route's count. Yunta does not check the names under `on_failure`: a misspelled kind routes nothing. Yunta skips the remaining fallbacks, because the cause is this machine's, and the next visit's prompt does not present the refusal as feedback on earlier work. A base comparison of a red delivery guard that cannot launch leaves the guard red and says why in its output.
- A session that fails records its cause in `node_failed`, and the step's failure decision asks `<node> failed: <what happened>`, followed by the fix when the source of the cause knows one. For a node that runs a session, the decision offers `rebind` beside `retry` when the configuration changes the agent profile. It applies that definition, as [Change a live run](../guides/recovery.md#change-a-live-run) describes. The cause comes from the egress proxy (a host that was not allowed, a private address, an upstream proxy that failed, named with its fix), from two facts Yunta reads itself, or from the end of the CLI's process. A quota, a refused credential, and a rate limit are read from the words of the CLI's error. No other fragment of that text decides a cause, and none names a certificate or a sandbox denial; text nobody explains is shown as the CLI wrote it.
  - `untrusted_certificate`: after a session fails with no cause from the CLI or the proxy, Yunta makes a TLS handshake to each model host the session reached (the gateway's when it is `https`, the CLI's public hosts otherwise; a loopback gateway always) through the session's exit (`network.upstream_proxy` for a public host when set) and checks the certificate against the session's roots, the system's roots file plus `network.ca_bundle`. An issuer those roots lack fails the session with the host and the fix: point `network.ca_bundle` at a PEM file holding that issuer. The handshake never gates a launch and is bounded to 10 seconds. A remote reader sees no host a host command printed.
  - `login_account_changed`: a Codex session under a built home can replace the person's login file. Yunta reads the account the file names before the session, after each turn of a task session kept open for integration repair, and again after its process ends. When the account changed, or the file is gone or names no account, the session fails with the fix (log the CLI in as the account the run should use, or keep the session off the login with `providers.<id>.secrets`), whatever else the session did.
- `fold(RunState, &Event) -> RunState` handles every event variant exhaustively without wildcards; `next(&RunState, &CheckedWorkflow) -> Vec<Step>` derives deterministic next steps and stable step IDs.
- WAL-mode SQLite updates `runs`, `decisions`, and `object_refs` atomically in the same transaction as event appends, stores blobs content-addressed under `objects/<aa>/<sha256>`, refuses newer schema versions fail-closed, and rebuilds projections cleanly from events.
- Public [JSON Schemas](../../schemas) (including [event.schema.json](../../schemas/event.schema.json) and [receipt.schema.json](../../schemas/receipt.schema.json)) stay synchronized via `cargo xtask schema --check`.

[CLI and configuration reference](cli-and-config.md) · [Protocol and MCP reference](protocol.md)
