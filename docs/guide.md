# Workflow guide

The [README quickstart](../README.md#quickstart-a-three-node-workflow-from-scratch)
gets a `bash` → `prompt` → `bash` chain running. This is the reference for
everything past that: the other node kinds, context, permissions, gates, modes, and
two authoring patterns worth using from the start — criteria granularity and shared
build caches across worktrees.

Nothing here needs a pack installed. Packs (`yunta pack add`) are a
distribution mechanism for sharing workflows and knowledge across projects — every
mechanism below works the same in a single, pack-free repo. See [packs.md](packs.md)
for installing, creating, or publishing one.

## Node kinds

Every node has an `id`, an optional `depends_on: [ids]`, and one `kind`. An `id`
is a letter followed by letters, digits, `_` or `-` — the same rule names runners,
modes, tasks and questions. Every key is checked: a key the schema does not know —
a typo, or a key that belongs to another kind — is refused by `yunta check` and by
every command that reads the file, with the key, where it sits and the keys that
are valid there. A mistyped key never silently becomes a default.

- **`bash`** — `run: "<command>"`, or `run: { command: <name> }` to run one of the
  project's own commands (see [Project commands](#project-commands)). Exit code is
  the verdict; no session, no agent.
- **`prompt`** — `prompt: "<text>"` (or `prompt: { file: path/to/prompt.md }` for
  longer ones). Opens one agent session. `runner:` picks which role from `runners:`
  in config resolves it; `permissions: read-only|edit|full` caps what that session's
  adapter profile allows.
- **`loop`** — drives a tasks document (`until: all_tasks_complete`, plus a `prompt:`
  each dispatched task session gets). One mechanically-verified session per `ready`
  task; `concurrency: N` runs up to `N` tasks from the current batch at once (default
  `1`, sequential). `yunta schema tasks` prints what a task looks like, each field
  annotated — an earlier `prompt` node produces it as a `kind: tasks` artifact, or
  you write one by hand while you're still designing the workflow. The loop works
  from whichever tasks document the run holds, however it came by one: produced
  by a node, given as a `type: document` input, mounted in from a parent, or
  inherited from the run this one succeeds.
- **`check`** — automatic verification against data the engine already has: `builtin:
  baseline_compare` (did a passing suite start failing), `builtin: coverage_gate`
  (threshold), `builtin: findings_gate` (fails while a finding no proof or person
  settled is at or above a declared `max_severity`). No
  session opens; these read state the engine already derived.
- **`gate`** — a human decision. `assignee:`, `options: [...]`, and `on: {option:
  target}` to reroute on a choice exactly like `on_failure.goto` does; every node
  between the target and the gate runs again, in order, before the gate asks
  again, so it never asks about a plan beside work made from the one it sent back.
  A gate between a reroute's target and the node it rerouted asks again in its
  turn, about what was made again, before that node retries. Renders
  through the console when attended, or as the same structured escalation object via
  `yunta mcp` / `yunta resolve-gate` when it isn't — no surface-specific logic. `external: { kind: pull_request, artifacts: [...], branch: "..." }` turns it
  into a forge round-trip instead: `artifacts:` names artifacts of this run the same
  way `produces:` does — a kind, or an opaque file name — and the engine commits the
  bytes the run holds for each to `branch` and opens a PR for review there, under the
  name that artifact's identity gives it. A run that holds none of one fails the node
  instead of publishing a partial review. The PR is titled by the change it asks about
  — `Approve: <summary>` when it publishes a plan, its question otherwise — and its
  description is the gate's page, as a terminal shows it: each document it publishes as
  a review reads it, with the order of a plan's steps in Mermaid and a task's card and
  the proof folded; then the decision under its question: the files it carries, what
  weighs on it, with the plan's risks in an alert, and a table of the answers a review
  gives — approving or merging lets the run go on, requesting changes sends each
  comment to the node `on_failure` names as a finding, closing pauses the run as
  `abort` does — with the commands of the machine that holds the run after it. A
  description longer than GitHub keeps leaves out the lines of each code block first,
  and says so at its top. The files go in `.yunta/gates/<run>/<gate>/` on the branch:
  each document drawn to read — `tasks.md`, the whole plan — beside the bytes the run
  holds, `tasks.yaml`. After changes are requested, the corrected lap commits what
  changed to the same PR, draws its title and description again, and waits for a
  review of it; a review of an earlier commit decides nothing. A closed PR stops the
  run with the decision open: the next resume, yours or a scheduled job's, publishes
  the gate again, on the PR if someone reopened it or on a new one, and
  `yunta close <run>` ends the run. The run reads the review the next time it wakes on
  the machine that holds it (`yunta resume <run>`).
- **`parallel`** — a named group of child nodes run at once, with `join: all` (any
  child failing fails the group) or `join: any` (first success wins, the rest are
  interrupted). With `coordination: blackboard` the children post to a blackboard of
  the group's own, and a sibling's posts are read only once the group joins, so no
  child's judgment anchors another's while they work — see [MCP per-run tools](#mcp)
  below. A child starts with its group and its failure is the group's, so `depends_on`
  and `on_failure` go on the group: `yunta check` refuses them on a child.
- **`executor`** — the extension point for anything `bash`'s bare exit code and
  `check`'s closed builtin list don't cover: `executor: <name>` (declared in
  `skills.executors:`) gets `with:` as JSON on stdin and returns a verdict as JSON on
  stdout.
- **`workflow`** — runs another workflow as a full, independent sub-run (`use:
  <name>`, `inputs: {...}`). `isolation: worktree` (default) gives it its own tree;
  `isolation: none` shares the tree the node works in, for tightly related phases,
  and siblings doing that must declare disjoint `scope`.
- **`pull_request`** — pushes the run's own branch and opens a pull request of it into
  `project.base_branch` (or the branch the run started from), through the forge the
  project configures: `title:` and an optional `body:`, both templates. The body then
  carries the run's [receipt](#the-verified-work-receipt) as it stands when the pull
  request opens — `receipt: false` leaves only what the author wrote. Running again
  pushes the same branch and finds the pull request it opened, by a marker in an HTML
  comment at the end of its body, so a rerun never opens a second one. It needs `forge.github` in the config — `yunta check` refuses it
  otherwise, unless the node is [optional](#optional-nodes) — and a run with a
  worktree of its own, since `isolation: none` gives the run no branch. `yunta run`
  refuses to start when the variable holding the forge's token is not set, and
  `yunta doctor` says whether the token reaches the repository and may push there.

```yaml
forge:
  github:
    repo: acme/web
    token_env: GITHUB_TOKEN
    remote: origin              # where the run's branch is pushed; `origin` when absent
```

## `depends_on` and rerouting

`depends_on: [a, b]` means "wait for `a` and `b` to reach a terminal state." A node
with none and no `on_failure.goto` pointing at it runs as soon as the DAG lets it
(the toplevel, or whatever it depends on).

`on_failure: { goto: <id>, max_reroutes: N }` on a failing node redirects control to
`<id>` instead of failing the run. Once `<id>`'s own subgraph completes, control
returns and the original node runs again. `max_reroutes` bounds how many times this
happens before the run pauses on a gate instead — a correction loop is not allowed to
retry forever unattended. A failure the run's frozen config causes — a key it
leaves unset — is never rerouted: the correction reads the same config, so the
failure goes straight to the run's `defaults.on_failure`.

## Scope and permissions

`scope: [globs]` on a `prompt` or `loop` node bounds what its sessions may write, at
two moments. While a session works, its fence refuses a file-tool write outside
`scope` before it happens: the CLI's hook asks the run's engine about each write, and
the agent is told why and what to do instead — ask for more scope, or report a
finding (see [What a session may write](adapters.md#what-a-session-may-write)). After
the session closes, the engine diffs what actually changed against those globs, and
an edit outside `scope` fails the node — not a warning, not something the agent can
talk its way past. That diff is the guarantee: the fence judges the CLI's file tools,
while a session's commands are confined by directory, so a command of an `edit`
session can still write outside `scope` inside its checkout, and the node fails
afterward for it.

`scope: run` declares a node's reach without naming a path: it may change what the
run has changed since its base, as that stands when the node starts. It is the scope
for a node that corrects the run's own work — the fix a failing lint reroutes to —
in a repository whose layout the workflow never saw, which is why a pack reaches for
it. The engine resolves the paths when the attempt starts and records them on its
`node_started`, so its close is audited against what it was given. A write elsewhere
fails the node like any scope violation, and a person may grant it. A node scoped to
a run that has changed nothing may change nothing.

A node that declares no `scope:` works in the run's own tree, and what it leaves
there is committed on the run's branch when it closes — finished or failed — so what a
later node pushes is what the run did, and removing the run's worktree loses nothing.
Two such nodes running at once are committed together by whichever closes last, and a
`parallel` group commits what its children left when it closes. What you edit in the
run's tree while it is paused is committed when the next node starts, as found there,
so that node and everything after it builds on your edit. What git ignores is
never committed; anything else a node writes is, so keep build output and secrets in
`.gitignore`. A run with `isolation: none` works in your own checkout and commits
nothing: what its nodes write stays uncommitted for you. What a node leaves in the
run's tree is committed without running your git hooks, so the commit holds exactly
the tree the log names; a node or task that works in a checkout of its own commits
there with `git commit`, and so does distilling knowledge at the end of a run — your
hooks run for those. Every commit ends in trailers that name the run, and the node and
task whose work it holds (`Yunta-Run:`, `Yunta-Node:`, `Yunta-Task:`), so
`git log --grep "Yunta-Run: <run id>"` lists a run's commits. A commit's subject says what
it holds: a task's commit says its title, and a node's commit says its `description`, or
what it changed when it declares none (`node fix-lint: changes crates/cli/src/pack.rs`).
A subject is one line of at most 72 characters; a longer one stops at a word, and is said
whole under it.

`permissions: read-only | edit | full` is a separate, coarser ceiling, mapped onto the
adapter's own session profile: it governs which *tools* the agent may use at all — a
`read-only` node is handed no editing tools — not which files `scope` allows.

Config-level `permissions:` (in `.yunta/config.yaml`, and any org/user layer above
it) works the other way from every other config key: layers only ever *narrow*, never
re-widen, what's above them. A repo can't un-deny a command pattern its org layer
denied.

`permissions.paths.deny` names what no run may write, whatever a workflow or a pack
declares — the project's CI, the configuration of its own checks:

```yaml
permissions:
  paths:
    deny: [".github/**", "eslint.config.*"]
```

Every layer's denies stand together. A session's write fence refuses those paths
where its adapter enforces one; a node with a checkout of its own that wrote one
fails without landing, and a task that wrote one is not integrated. A failure over a
denied path never offers `grant`, a task's scope-expansion request for one is
refused in the tool's reply, at once, without asking anyone, and a node's request
for one is never put to a person. The list is empty unless the project writes
one, so no workflow fails for lacking it.
Once a run holds a [spec](#artifacts-the-engine-reads), every file of it is denied the same way to
every session of the run — the tests a person approved stay as approved through
the pull request. A lint command that rewrites files fails over one of them like
over any denied path. The trees an agent's CLI loads its own settings, hooks,
skills and MCP servers from — `.claude/**` and `.mcp.json` for Claude Code,
`.codex/**` and `.agents/skills/**` for Codex — are denied the same way to every
run, whichever CLI it uses: a checkout outlives the session that writes one, and
the next session to open there would run what it says outside its sandbox. The
rest of `.agents/` is your project's: a run writes it when a task's scope names
it. `AGENTS.md` and `CLAUDE.md`, at any depth, are denied to every session too,
because an agent reads them as its instructions. A person can grant those two,
for the scope they are asked for, unless they sit inside one of the trees above,
and nothing else that is protected. A link the project commits at
one of these paths protects what it points to inside the checkout the same way,
since the CLI reads through it. Git-ignored files under these
trees, or an instruction file, count as written: a `.gitignore` entry does not
hide one from the check. The check does not enter a directory your project ignores
whole, such as a build output or a dependency tree, to look for an instruction
file: what lies there is the build's or the dependency's own.

A session that needs more scope asks with `yunta_request_scope_expansion`; it never
widens its own. When the project refuses a task's request whatever the work — `deny` as
the `scope_expansion` mode, or a path no person may grant — the tool's reply refuses it at
once, with the reason, and the log records the request and its refusal then. Any other
request is judged when its attempt, or its node, closes: a `rules` request that names no
criterion is still granted there when a red criterion's output locates every path it asks
for. A request still waiting when its
task closes is withdrawn, and nobody is asked for it; a task that does not close has its
request put to a person.

`cli_config: inherit | isolated`, on a node or in `node_defaults`, says whose
configuration of the agent's CLI its sessions load. `inherit`, the default, loads
yours — your settings, extensions, MCP servers and hooks — with the run's added on
top. `isolated` loads only what the run mounts, so the session behaves the same on
any machine; your CLI's login is used either way.

```yaml
node_defaults:
  cli_config: isolated
```

## Config layers and state

Yunta merges its configuration from three layers, key by key, most specific
winning:

- **repo** — `.yunta/config.yaml` in the project. Committed with the code; the
  place a team's own runners and defaults live.
- **user** — `config.yaml` under the user state root (`$YUNTA_HOME` when set,
  otherwise `~/.yunta`). Per-person overrides that never belong in the repo.
- **org** — `/etc/yunta/config.yaml`, or the path `YUNTA_ORG_CONFIG` names. A
  shared baseline an administrator sets once for every project on a machine.

Repo beats user beats org for every key — with the single deliberate exception
of `permissions:` above, which layers only ever narrow. The org layer is also
where shared *knowledge* comes from, distributed as packs rather than as this
one file — see [Knowledge layers](#knowledge-layers).

Two environment variables move all of this:

- **`YUNTA_HOME`** relocates the user state root as a whole — the user config
  layer *and* every byte of execution state (runs, worktrees, the event-log
  database) live under it together. Unset, it is `~/.yunta`. Point it at a
  scratch directory to give a CI or otherwise ephemeral environment its own
  isolated state. The roots a run freezes at creation are absolute, so
  `status`, `resume` and `gc` find that run from any directory — as long as
  `YUNTA_HOME` points at the state root it was created under.
- **`YUNTA_ORG_CONFIG`** overrides where the org layer is read from, for a
  machine that keeps its shared baseline somewhere other than
  `/etc/yunta/config.yaml`.

On the live view, when a run asks its person something, the terminal window's title
says so, and comes back when they have answered. `terminal: { bell: true }` rings the
bell as well: any layer may set it, and the user layer is where a person sets their
own. `--quiet` and the lines off a terminal draw no region and tell no window. Separately,
`YUNTA_MOTION=off` keeps the live view still: a running node's mark stops turning, and
every word stays.

## Project commands

A workflow says *what* it needs run; the project says *how*. `commands:` in the
config names what this project runs for each capability:

```yaml
commands:
  lint: "pnpm lint"
  typecheck: "pnpm typecheck"
```

and a `bash` node or a hook step runs one by name:

```yaml
name: checked
nodes:
  - id: lint
    kind: bash
    run: { command: lint }
```

The name is the workflow's and the text the project's, so a workflow — a pack's
above all — never has to know which tool a repository lints with. A project's
command runs exactly as the project wrote it: no `{{...}}` template is rendered
into it, and `permissions.commands` governs it like any other command.
`commands:` merges key by key across config layers, so a repo can name its own
`lint` and keep the `test` its user or org layer declares.

A node that names a command the config does not declare cannot run, and no
attempt of the run can change that — the run's config is frozen when it is
created. `yunta check` refuses such a workflow before the first token, naming the
node and the command, and a run that meets one anyway fails the node without
offering a retry or spending its `on_failure` reroute.

### Formatting what a session writes

`format:` names, for a set of files, the project command that formats them,
and the run formats each such file the moment a session writes it:

```yaml
commands:
  format: "rustfmt --edition 2021"
format:
  - { paths: ["**/*.rs"], run: format }
```

The first rule whose globs cover a file formats it; its command receives the
files of one write as arguments and must be one `commands:` declares, which
`yunta check` verifies. The formatters of one write share a bound of 5 seconds: a
formatter still running when the bound ends is stopped, and its `write_formatted`
records exit code `-2` and `timed_out: true`. When the command changes a file, the
session is told to read it again before editing it; when it fails, what it
printed. Otherwise the session hears nothing. Each format is on the log as
`write_formatted`, with its duration and the output it printed, redacted and
stored under its content hash. `yunta stats` shows the time sessions waited for
formatting as `rails`, and the p50 and p95 of each moment's answers, read from
each session's `rail_summary`.

A write's hooks give the engine 7 seconds from the start of their own process to
answer. A before-write that is not answered in time is refused, with the reason;
an after-write that is not answered tells the session nothing. Either way the log
records `rail_failed` with the cause `timeout`.

`yunta init` writes `commands:` for what it finds in the repository: the
scripts a `package.json` declares for `lint`, `typecheck`, `test`, `format` and
`build`, run by the package manager its lockfile names (`pnpm lint`,
`npm run lint`, `npm test`); the usual tools of a Rust, Go or Python project
otherwise. It also writes the suite a run measures (`baseline.suite`) and, when
`origin` is on GitHub, a `forge:` for it. Detection only proposes: nothing reads
a detected value but the config a person commits. Where a workflow names a
command the config lacks and the repository answers for it, `yunta check`,
`yunta doctor` and `yunta pack add` say what to declare:

```text
node `lint`: the project declares no command `lint`; a run is refused until it does
  detected here: declare `commands: { lint: "pnpm lint" }`
```

## Context

`context:` on a `prompt` or `loop` node assembles what that session sees, beyond the
prompt text itself: `files: [paths]` (literal paths from the top of the run's tree;
an entry written `{ path: <path>, optional: true }` is one the node can do without —
when it's missing the session reads a marker in its place instead of the node
failing), `command: "<cmd>"` (stdout), `artifact: {node,
kind}` or `artifact: {node, name}` (another node's declared output, named the way
that node declares it — this also creates the implicit dependency edge, no
separate `depends_on` needed), `mcp: {server, query}`, `run-events: {filter}`
(a read-only query into this run's own log — the whole of it, or only its
`failed` nodes, its `findings`, or its `deviations`: the departures from the
plan task sessions declared and the answers they got), `tasks: {}` (the tasks document's current
state), `knowledge: {layers: [...]}` (repo/user-scoped project knowledge — see
[knowledge layers](#knowledge-layers) below), and `node-output: {node}` (a prior
node's own captured output, e.g. what a `parallel` group's blackboard consolidated
into after `join`).

Every source materializes what it actually saw — not just a hash of it — so
reconstructing a past session's context never needs to re-run the command, re-call
the MCP server, or re-read a file outside what was captured at the time.

### Artifacts the engine reads

A node declares what it produces as a list of bare strings —
`produces: [tasks, notes.md]`.
`tasks`, `spec`, `findings` and `questions` name the documents a node produces
and the engine reads, validates and turns into events. `answers` names a fifth the
engine writes itself, when a person replies to a `questions` document; a node
cannot declare it, and a node that follows the one that asked reads it with
`context: [{ artifact: { node: <the node that asked>, kind: answers } }]`. Every
other string is the name of a file the engine only carries: it records that the
file exists and what it hashes to, and its structure is whatever the session
decided. Those five names are therefore not available as file names, and
`yunta check` says so when a reference spells one as a `name:`.

A node produces at most one document of each kind, so the kind is the whole
identity: `(node, kind)` is what the run answers by, and declaring the same kind
twice is a check error because there is no second one. Nothing names a file —
the engine writes the view itself, at `artifacts/<node>/<kind>.yaml`. A fan-out
that runs the same node once per runner needs no template for that: each sibling
is a node of its own and holds its own document.

The node declares, the engine publishes the shape and names the tool that takes
the document, the session hands the document over, and the engine takes it into
the run. A node with `produces: [tasks]` opens its session with the shape already in
context — annotated field by field, followed by the rules the document has to
satisfy — and with a `yunta_submit_tasks` run tool whose one argument,
`document`, is that same schema. A `questions` artifact arrives the same way,
through `yunta_submit_questions`. No session writes an interpreted file itself.

A `spec` is the tests a plan's tasks are held to, written before any task is
built and by someone other than whoever builds it: per task, the files its tests
live in, whole, and the commands that run them, each saying what it proves. It
arrives through `yunta_submit_spec` and is proven against the run the moment it
does: every task it names is the plan's, every file is new to the run's tree — one
that is not would replace what the project holds and deny it to the work — and in
a checkout of the run's tree with that task's files written in, each of a task's
tests runs and fails: a test that already passes holds the work to nothing, and the
session hears which in the same call. That checkout is the tree the task's work
starts from, so the loop's first check of the task takes those answers instead of
running the tests again. An accepted spec is answered with how each test fails
now — its exit and the last line it printed — so a test failing for anything but
the missing behavior shows before anyone approves it.

A loop holds each task to the spec the run holds. The task's files are written into
the tree its work starts from and its tests join its criteria, so it closes only
when they pass; the suite the run measured answers for that tree before the tests
are in it. Its work may never change those files: its session is told which they
are, its fence refuses the write, `yunta_task` lists them as denied, and a change
the audit finds keeps the task open. Neither may any other session of the run — another task, a node after
the loop, one scoped to what the run changed: every file of the spec is denied to
all of them, as the project's own denies are. A test the implementer believes is
wrong is a departure from the plan — `yunta_declare_deviation` with `kind: departure`
on that criterion —
for a person to settle. Accepted, the test is written again by the node that wrote
the spec, never by whoever builds the task: the loop sends the run back to that
node, which is told the departure and what the person said and may change only
that task's tests — its handover refuses a spec that changes another task's, or
gives the task the tests it had; every node between it and the loop runs again, so a gate that
approved the tests asks about the new ones; and the task goes on from the work it
left, held to them. A spec the run was given, which no node of it writes, offers no
acceptance for such a departure — only sending it back. The files reach the run's
tree with the task's own commit.
Nothing else to declare, and an opaque artifact mounts nothing because it has no
shape to demand.

A departure is answered where the person is: on the question the loop asks, or,
when no terminal was there to ask it and the loop ended owing it, from that failure's
menu (`yunta status`, `yunta resolve-gate`). Sending it back asks the same thing on
both, what the session should do instead, and the session that departed picks its
work back up with those words.

A criterion no work of the plan can pass is not a departure. The task's session declares
it with `yunta_declare_deviation` and `kind: unpassable`, naming the criterion and why, and
the task stays blocked without another session. Once the loop has nothing else to run, its
implementation node fails with `PlanUnpassable`, which lists each task with its criterion
and reason; that node's `on_failure.goto` sends the run back to the planner, which writes
the plan again. If the same task declares the same criterion again after that, the repeat
is not routed a second time and the run pauses for a person.

The tool answers in the same call, with the verdict the node's close reaches: the
engine reads the object into the same type and runs the same rules. An acceptance
reports what the engine understood — `tasks.yaml — accepted. 6 tasks
registered: ...` — and puts the canonical document into the run: the bytes under
`objects/`, the acceptance on the log. A refusal lists every
rule the document breaks, all at once — or, when the
object does not read into its kind at all, that one problem and the path where it
sits (`tasks[1].scope`), because a value of the wrong type stops the read
before any rule can hold. Either way the session fixes it and submits again: a
refused document costs a call, not a session. The document the node holds is the
last one it got accepted, and the node's close asks the log for it — no file
stands in for one that never arrived.

Findings are reported one at a time instead. A session calls `yunta_post_finding`
the moment it sees one — validated on its own, so a refusal names what to fix in
that finding and everything already reported stands. A finding that proposes a
criterion has it run on the run's tree as it is reported: one that already passes
proves no fix, and one that cannot run proves nothing, so both are refused. `yunta_update_finding` replaces
one by id with its whole new content, and `yunta_withdraw_finding` takes one back
with a reason; a withdrawal is final, and a finding that comes back is a new id.
Any session reads the findings standing in the run, each with the node that reported
it and its answers, with `yunta_findings`. Another node answers a finding with
`yunta_answer_finding` — `fixed` when its work
fixed it, `declined` when it is wrong or its fix belongs to another change, always
with why — and the answer stands beside the finding, never in it: only the node that
reported a finding changes or withdraws it. An answer is a node's word; evidence
settles a finding. Answered `fixed`, the criterion it proposes runs on the tree the
answering node leaves as that node closes, and passing settles it: it still stands,
and no longer keeps the run from succeeding, trips `findings_gate` or reaches a
successor run. A failing one is kept, for a person to read. A
`prompt` or `loop` node that declares `produces: [findings]` gets that document
derived at its close, from every finding it reported that still stands,
in the order it first reported them — a node that reports nothing gets a document
with an empty list. A finding outlives the session that found it, so a session
that dies after reporting loses nothing.

A document nobody submits fails the node, named by the node that owes it and the
document it owes rather than by a file — there was never going to be one — and
there is no second session to instruct. A file a command node declared and never
wrote fails the node too, named by the path the close went looking at, as does one
that is empty, past `limits.max_artifact_bytes`, or refused by the filesystem. An adapter that
mounts no run tools fails a node that declares an interpreted artifact before the
session is dispatched — the document has no way in.

A `bash`, `check`, `gate` or `executor` node can declare an interpreted artifact
too. It writes the file itself, under `{{node.artifacts}}`, and the close reads it
with the same code and holds it to the same rules. When such a file does not read
back, the node fails with every
rule problem in it named at once — by task and field, in the document's own words —
and a node that declares several interpreted artifacts gets each file reported under
its own path.

An opaque artifact is a file its session writes: a node that declares one gets a
directory of its own added to what its session may write, and can call
`yunta_check_artifact` to confirm the file is there before the session ends. That
directory is `{{node.artifacts}}` in the node's own templates — which is how a
`bash`, `check` or `executor` node names it too. It belongs to that node alone, so
two nodes that declare the same name never write over each other. The directory
belongs to the session rather than to the attempt: a node picking a session back
up under `on_interrupt: resume_session` keeps what that session wrote there,
because it is work that session did, and every other attempt — a command node, or
a fresh session replacing an interrupted one — opens on an empty directory, so no
earlier attempt's file closes this one as work it never did. A node that declares
only interpreted artifacts is granted nothing outside its worktree.
`yunta_check_artifact` also reads back the document the run already holds for that
node, so a session can see its meaning survived the parse.

The same shape is available anywhere else you need it:

```bash
yunta schema                    # the documents
yunta schema tasks              # the shape of the document
yunta schema findings --json    # JSON Schema, for an editor to validate against
yunta schema workflow           # every key a workflow and each kind of node read
```

and through the `document_shape` tool on `yunta mcp`, so an agent connected to
the control plane finds it without anyone passing the format along. With no
arguments it lists what each document is for:

```console
$ yunta schema
documents Yunta reads and validates
  tasks        the plan: one task per independently verifiable unit of work
  spec         the tests a plan's tasks are held to, written before any task is
               built
  findings     what a review found, as data the engine counts and carries
               forward
  questions    what a node needs a person to decide
  answers      what a person replied, as the engine records it
  workflow     the nodes a run executes, and how they connect

next
  yunta schema <document>          a document's shape
  yunta schema <document> --json   the JSON Schema an editor validates against
```

### Knowledge layers

`knowledge: { layers: [repo, user, org] }` resolves with local precedence: on a
filename conflict, repo beats user beats org. Omit `layers` to pull every layer.
The layers are read when the run is created and frozen with it, so a knowledge
file edited while the run is parked or running reaches no session that follows.
The `org` layer is knowledge distributed as packs — the union of every installed
pack whose `pack.yaml` declares `contents.knowledge`, read from the project's
vendored `.yunta/packs/`, then from the user's packs under `~/.yunta/packs/` (see
[packs for every project](packs.md#packs-for-every-project)): a user's pack the
project installs too is read from the project alone, and a file a user's pack
ships under a name a project pack ships is left out. Between packs of one store
there is no precedence: two of them shipping the same filename is an error
naming both — shadow the file with the repo's own copy, or remove one of the
packs. A knowledge path that leaves its
pack is refused when the run is created, naming the path. An org layer with no
knowledge packs installed simply contributes nothing, same as a user layer with
an empty `~/.yunta/knowledge/`.

## Skills

`skills:` on a node (or under `node_defaults`, and `skills.always` in the config for
every session) names skills by their directory under `skills.paths`, which is
`.yunta/skills` unless the config says otherwise. A run freezes each skill it names
when it is created, and every session mounts that frozen copy where its CLI loads
skills — `.claude/skills/` for Claude Code, `.agents/skills/` for Codex — so each
session of the run reads the same skill. No run writes those mount roots: they are
what the CLIs load as their own configuration.

### Iterating a skill

A workflow can improve a skill. Its source under `.yunta/skills/<name>/` is the
project's, so a task whose `scope` names `.yunta/skills/<name>/**` edits it, and its
`criteria` run the skill's own checks against the file in the task's checkout. A
later task of the same run reads the revision as a file, from the tree its checkout
is born from. As a mounted skill, the revision reaches the next run: one created
from a checkout that holds it mounts it, while every session of this run keeps the
copy frozen when the run was created.

## Hooks

`hooks: { before: [...], after: [...] }` on a node (or `node_defaults.hooks` for the
whole workflow) runs shell steps immediately before or after the node's own work,
each as `{ run: "<cmd>", timeout_seconds?, on_failure: fail|warn }` — `run` takes a
project command by name here too. A failed
`before` hook stops the node before any session opens; `after` hooks run before
verification, so their own edits are subject to the node's `scope` like anything
else. Hooks never reroute — that's `on_failure.goto`'s job, not a hook's.

## Modes

`modes:` is an open, ordered map — `quick: {include: [...]}`, `standard: {...}`,
`full: { include: all }`, or any names you choose. `--mode <name>` on `yunta run`
selects one; promotion only ever moves forward through declaration order (a run
already in `standard` can't drop back to `quick`). A successor starts with its
predecessor's tasks, the ones already done still done — it picks the work up
where that run left it rather than repeating what is already in the tree. A node marked `invariant: true`
must appear in every declared mode regardless of name or count — a mode narrows how
much deliberation happens, never how much verification does.

An invariant that runs a command on the tree — a `bash` node, or a `baseline_compare`
or `coverage_gate` check — verifies the tree it left, not the run forever. When a
later node changes the tree (a `fix-findings` after the checks, a corrective node, a
person between two attempts), the run runs that invariant again before it starts
anything else, asks a gate or finishes. A workflow does not need to repeat `lint`
and `tests` after every node that edits code; it declares them once, as invariants.
An invariant is declared on a top-level node: modes name a `parallel` group rather
than its children, and a child only ever runs with its group, so `yunta check`
refuses `invariant: true` on a child and says to move it out.

The run freezes that declaration order in its manifest. For a new run with
`quick`, `standard`, then `full`, a promotion from `standard` can select `full`.
Older manifests remain readable; if an older writer saved their modes in a
different order, the original order cannot be recovered from that file alone.

`include:` only ever names top-level node ids. A `parallel` group is atomic from a
mode's point of view — it's included or excluded whole, never by naming one of its
children; naming a child directly is a `check` error, not a way to reach inside the
group.

### Which questions stop a run

A node that produces `questions` stops the run until a person answers them. `ask:`
says which rounds do: with `always`, the default, every round that asks something
waits; with `required`, only a round holding a `required` question waits, and a
round of optional ones goes on with what each question `assumes`. A mode can say
it for every node that asks — `quick: { include: [...], ask: required }` — and a
node's own `ask:` beats its mode's. `yunta check` refuses `ask:` on a node that
asks nothing.

At a terminal a round is one card that stays where it opened: what was answered, the
question being answered with its field or its list under it, and what is to come. `enter`
answers and moves on, `shift-tab` goes back with what was said held in place, and what the
engine refuses is said under the answer, in its words. A question that may be left says what
is assumed without an answer. Nothing is recorded until the last one is answered: `esc`
leaves the round with nothing recorded, and when it ends the card comes off and each question
stays in the history with its answer whole.

Under the default `defaults.on_failure: pause`, a run also stops for a person when a node
fails in a way only a person can settle. A usage limit that names the time it resets is
not a question: the run pauses with `awaiting_reset` and resumes by itself at that time.
A limit that names no time, and a session the CLI refuses for an invalid credential or
model, stop the run the same way: the failure's menu offers a retry, and says what must
change before the retry can end differently.

### Optional nodes

`optional: true` on a top-level node says the run can do without it when the project
lacks what it needs — a [project command](#project-commands) the config does not
declare, or a forge. Such a node is left out of the run the way a mode leaves a node
out: it never runs, and what waits on it waits on what it waited on. A node that only
the optional one leads to — the reroute that fixes what a failing lint reports — goes
with it. Where the project does declare what the node needs, it runs like any other.

```yaml
name: linted
nodes:
  - { id: build, kind: bash, run: "true" }
  - id: lint
    kind: bash
    run: { command: lint }
    optional: true
    invariant: true
    depends_on: [build]
    on_failure: { goto: fix-lint, max_reroutes: 1 }
  - id: fix-lint
    kind: prompt
    runner: mechanical
    prompt: "Fix exclusively the errors in the report."
    context: [{ node-output: { node: lint } }]
```

The run decides this once, when it is created, and records it: `yunta status` shows
the node as `skipped — not in this run: the project declares no command `lint``, and
counts it apart from the work (`· 1 left out`). A node that is not optional and needs
something the project lacks is refused before the run instead. An `invariant` may be
optional: no mode drops it, but a project may have nothing to run for it. `yunta
check` refuses `optional` on a child of a `parallel` group, and on a node another
node the run keeps reroutes to or reads from.

## The application at a terminal

`yunta` alone, at a terminal that draws, opens Yunta's application. Through a pipe, or
with `TERM=dumb`, it prints the field as `yunta list --runs` does. In a repository it opens
on the field of the repository's runs, the run that needs you first; in a repository Yunta
was never set up in, on its setup; in one set up with no run yet, on the first request,
which asks what to build. Outside a repository it says that Yunta works in one, `e`
opens the runs on this machine, and `p` the user's packs, which belong to no repository:
the packs' page on them alone, as `yunta pack list --global` lists them there, with no `g`
to turn to a project's and no `n`, and `esc` back.

Every screen stands in one frame. The top row names where you are and, at its right, how
many of the runs followed need you and how many stalled. The last row says the keys of the
screen, and the row above it names the run that needs you, `a` going there; right after a
key that acts, that row says once what the act came to. `?` lists every key the screen
takes, those the last row leaves out among them, each with what it does, and `/` opens the
palette: what can be done from here, each row what it does, the key that does it there
where one does, and the command that does the same at a shell, narrowed by what is typed,
`enter` taking a row. On a screen where a line is typed every key types, `/` and `?` among
them.

The application follows runs and never runs one: a run it starts is handed to an engine
of its own, as `yunta run --detach` hands it, and the application reads its log as
`yunta status <run> --follow` does. The field and a run's screen move as their runs do,
with no key to press, and a run stays followed under every screen opened over it. Leaving
leaves every run where it stands.

The field lists the runs by what you can do about them: one asking at its terminal now,
those that need you, the oldest first, the stalled, the ones you stopped, the ones still
moving, and those whose log or manifest does not read back. A run's row says its handle,
its mode, a furrow of its nodes, what holds it and how long it has stood there. From 102
columns the run pointed at stands at a glance beside the list: its workflow, its mode and
how it stands, how far it has come, what it spent, its slowest nodes, its branch, and what
you can do about it, a key each; on a narrower terminal what you can do stands under the
list. `j` and `k` move along the runs, and `enter` opens the one pointed at. `space` marks
a run, and `x` closes the marked runs, or the one pointed at, after one confirmation that
names each, and each it leaves open with why; `r` resumes the run pointed at where it can
be resumed, `c` stops it where it moves, once you confirm, and `s` opens what it cost. `d`
lists the closed runs too, and `e` the runs of the whole machine; each again goes back.
Outside a repository the field stands at the machine's reach alone. `w` opens the
workflows and `m` the machine. `esc` does nothing there, and `q` leaves.

`n` opens a new run wherever nothing is typed and no prompt stands, in a repository Yunta
was set up in, and the field's first row says so; elsewhere nothing names a new run.

The first request asks what you want to build over the box you type in, which shows what a
request reads like while it is empty, and lists under it the workflows this repository can
run, each with what it does. Every key types there: `enter` goes on to a new run with what
is typed, and `esc` goes to the field, which takes the first request's place. With no run
yet the field holds its first row alone, and `n` there asks the same question for a new
run. A run started elsewhere meanwhile shows in the counts at the top and in the row over
the keys, and what is typed stays.

A new run is one screen with a row for the request, the workflow, each other input the
workflow takes, its mode and the adapter, which open on what `yunta run` takes when none is
named, and under them what the chosen workflow runs in the chosen mode and where it stops
for you. `tab` and `shift-tab` move from row to row; on a row that is typed every key
types, `↑` and `↓` move along the workflows, and `←` and `→` change the mode or the adapter.
The adapter row offers the adapters the runners in `config.yaml` name, so where they name
none it holds only the runners' own choice. The workflows that ran most here stand first.
From 102 columns, beside the rows, stand what the chosen workflow usually took here and
what this machine answers for; on a narrower terminal, what of the machine stands in the
way of the run stays under the rows. `enter` starts the run `yunta run --detach` would
start with the same choices, and its screen takes the new run's place; what `yunta run`
would refuse, an input left empty, is said under that input's row. `esc` goes back with
what was typed kept: in the first request's line, or for the next new run.

A setup is one screen of what the repository was found to be, a fact a row, who would do
its work, a role a row with its adapters in order, and the row that writes it all, where
the pointer starts. `j` and `k` move along the rows that change: `enter` on the name or the
base opens a line typed under it, where an empty line keeps what stands, and on a role the
adapters this machine answers for, `←` and `→` choosing one, `enter` taking it and then a
line for its model, which an empty line leaves to the adapter's CLI; `esc` gives the row
back. A role keeps the other adapters after the one taken, in the order they were found.
The `workflow` row says whether `yunta/fragua` is still being fetched, whether
the setup fetched it from the Yunta repository at the tag of this binary's
version, or why it could not (with a `recover` row and `enter` opening full
error details and mirror, archive, or local directory guidance), or that the
repository or the user's packs hold it already, in which case nothing is fetched.
Where it can go either way, `enter` on that row offers where it goes, `this
project` or `every project`, `←` and `→` choosing one and `enter` taking it:
where no store holds it, this project stands, and every project installs it
among the user's packs, as `yunta pack add --global` does; where the user's
packs hold it, every project stands, which installs nothing, and this project
copies and promotes a copy locally from the user's packs with no network clone. `enter` on the last row writes what
`yunta init -i` writes with the same answers. Where the write installs the pack it first
shows the pack's audit, as `yunta pack add` shows it before it installs, which the arrows
scroll and `esc` leaves for the rows; `enter` there asks once, naming what is written,
where the pack goes and the commands that do the same at a shell, and `enter` installs the
pack and writes the setup, where `esc` writes the setup without it. What was written
stands then, with what the installed pack still needs of the project, and `enter` goes on
to the first request.
`q` leaves with nothing written, and `a` opens the run the row above the keys names over
the setup, which `q` comes back to.

A run's screen says across its top how the run stands and how far it has come; from 102
columns its nodes stand beside what is shown, and its foot says what the run has spent.
What is shown follows the run as it moves: the node at work and what it does as it
happens, the newest last; a loop's board of tasks; or the findings reviewers post and the
answers they get, where `j` and `k` move along the findings and `tab` hands them to the
nodes and back. Scrolled back, what a node does stays where you left it, counting what
comes under it, until `End`, `f` or scrolling to its last row takes it to its end again. A
run that stands still says why: a pause nothing here answers, no room left on the disk,
nodes left half done, a stop, or no process driving it. A run that waits on its pull
request shows how the forge's review of it stands, and `o` opens it.

`j` and `k` move along the run's nodes, the node pointed at shown as it stands, with what
it handed over and what it does, and the trail names it; `f` gives the pointer back to the
run. The arrows, `PgUp`, `PgDn`, `Home`, `End` and the space bar move through what is shown.
`a` goes where the row above the keys says: to what the run waits on you for, or to the run
it names, in place of this one. `r` continues the run from its log and `x` closes it where
the last row names them; elsewhere the palette takes them where the run offers them. On a
run with no room left on the disk, `u` opens upkeep over it, which makes room once you
confirm it. `s` and `g` open its numbers and its graph, and `o` its page in a browser. `c`
stops the run, `e` writes the receipt of a run that finished, and `v` verifies the evidence
of a run that finished or whose log broke: the palette lists them with their keys. The
palette also opens the run's whole chronicle, every moment of it as
`yunta status <run> --follow` says each, the newest last, which keeps to its end the same
way. `q` and `esc` leave the run for the field, which says until the next key whether the
run keeps going, waits on someone or ended.

A run that finished shows its receipt: its criteria, its baseline, its scope, its review and
its event chain, each checked, then what it cost, what it changed and its pull request, and,
for a run that reports, the findings that block it. Showing it verifies the event chain once
and writes nothing; `e` writes `receipt.md`. A run that failed shows how, at the node that
failed, and one whose log broke shows where the log stops making sense. A run promoted to
another mode names its successor, which takes the screen as it comes while the pointer is
the run's; where you point at a node, the screen stays on the run until `f` gives the
pointer back, and the successor takes it then.

A run that waits on you shows what it asks in place, and `esc` puts it aside with nothing
recorded, pointing at the node that asks; `a` or `f` brings it back as you left it, and
`esc` again leaves the run. A round of questions stands in place of the nodes and what is
shown: every key types there or chooses with the arrows, `enter` answers and `shift-tab`
goes back. A gate that shows its plan, where the plan's work has changed no file yet, shows
the plan's desk between the rule and the row above the keys, on the plan's first task, its
keys as the next section says. Any other decision shows its card at the foot of what is
shown, under what the decision rests on, which the arrows scroll: `j`, `k`, `tab` or a
number choose an option, `enter` answers and `n` adds a note. An option that asks for
words, or a note, asks for them under the options, and `esc` there goes back to the
options. Where the card offers the plan, `r` turns it to the plan's desk in its place, and
`esc` there brings the card back. A decision answered elsewhere meanwhile, at a shell or by
a session, takes its prompt away, and what was typed on it with it: the row above the keys
says who answered. A run parked on a child run it started shows the child in its place, the
trail naming the run and the node that started the child before it: there `esc` goes up to
the run, pointed at that node, and `f` shows the child again.

The workflows, which `w` opens, list what this repository can run, the most run here first,
with what the one pointed at does beside them: `enter` opens a new run of it, `c` checks it
as `yunta check` does, `g` draws its graph and `h` reads its past runs; `n` asks for a new
workflow, `t` runs the repository's cases, `p` opens the packs and `s` the shapes of the
documents Yunta reads. On the packs, `a` audits the one pointed at, `u` updates it, `x`
removes it, `i` installs one and `n` writes a new one; `g` turns to the user's packs, which
every project reads, and back, and what the keys do there they do to the user's packs, as
`--global` does at a shell; the trail names them, and a pack this project holds a copy of
its own of says that this project reads its own copy. The machine, which `m` opens, shows
what `yunta doctor` checks, `f` every check on its own row and `s` a session per binding
once you confirm what it spends; there `u` opens upkeep, whose `c` removes what `yunta gc`
removes once you confirm it. A run's numbers, its graph, its whole chronicle, its receipt,
its verification and its page for a browser are pages too. A page stands in the frame of
the screen it was opened over, its counts and the row above the keys included: `esc` goes
back where you came from, and `q` goes down to the field under it, or back to the screen
the application opened on where no field stands under it. `n` and `a` act on a page as
anywhere, but where the page takes the key for an act of its own, as the workflows and the
packs do.

`q` leaves the application from the field and a setup; outside a repository `q` and `esc`
leave. Ctrl-C leaves from anywhere, with the code an interrupt exits with, and Ctrl-Z
stops it as any program, `fg` bringing it back.

It needs 60 columns by 14 rows, and says so under them. It never takes the mouse:
selecting and copying text works as at the shell. Where the glyphs are ASCII
([compatibility](compatibility.md#glyphs)), every text a screen shows takes its ASCII
form, so each row ends at the terminal's edge; a page a command prints keeps every
character it holds.

## Reviewing what a gate approves

A gate can put what it asks about in front of you. `shows:` names artifacts the
way a `context:` source does, and the gate waits for them:

```yaml
name: reviewed-plan
nodes:
  - id: plan
    kind: prompt
    runner: planner
    permissions: read-only
    prompt: "Break the work into tasks."
    artifacts:
      produces: [tasks]
  - id: approve-plan
    kind: gate
    assignee: lead
    options: [approve, adjust]
    on: { adjust: plan }
    shows: [{ node: plan, kind: tasks }]
```

At the decision you read what was asked first — fragua's plan gate shows the
brief, titled by its own first heading — then the plan as the change it makes. It
opens on what it is: how many tasks in how many steps, what it decided for you, what
it risks and leaves out, what keeps it from being proven when anything does, and
what you asked the run for, quoted from the input the workflow declares as the
request. Then the change: its description whole, with each diagram its author drew —
in boxes on a terminal, as the Mermaid itself on a forge and in a file; every choice
the plan made for you, in its order, what it chose instead of what and why, and
beside a choice that restates what you answered when the run asked, your answer,
after the question as you were asked it where the plan words the question
otherwise; what it leaves out and its design; its risks are said once, beside the
decision. Then the
steps, each task under the step it runs in and the order they wait on each other in,
drawn; and task by task a card: what you will see once it is done, the files it
changes, the shapes of another task it builds on, what it keeps, what it implies and
what tests it — a line a test, in the spec's words, with its command — then the code
the task writes, each shape and each change once. What a card implies, and what it
says under its code, come from what the tree held of the plan's shapes when the
plan was registered: the engine reads it then, from the top of the repository, and
records it again only when a later registration of the plan reads something else;
every surface draws that same reading. The search reads every file of a shape's
language, whatever git's attributes say of it, so a `.ts` shape's `.tsx` callers
count; it never enters a submodule, and a file with a NUL byte in its first 8000
bytes is not code. A shape its file already holds implies the files beyond the plan
whose code names it and no task changes, a line each after
`Theme is named in 2 files no task changes:`, or says how many files carry its name
when they are too many to follow. A shape its card calls `unchanged` implies
nothing, and one whose code the engine does not compare, `exists, not compared`,
always implies its files. The task that builds the shape may write each file
listed. Under every block of code a line
says its size and, before it, for a shape the engine read, what the code is to the
tree: `new`; `modified`, with the words it puts in marked `{+…+}` and the words it
takes out `[-…-]`; `unchanged`; `exists, not compared`; or
`modified, too long to mark` — `modified · 1 line`, say. The proof comes last: how
many tests the spec wrote and the command that shows them whole — on a forge's page
the proof names no such command, since the whole plan is a file of the pull request —
then the suite every task keeps passing, each guard that checks what a task keeps,
and how many promises no guard checks. No test's code is part of the plan at the
decision; `yunta status <run> --node plan` prints the whole plan, each file the spec
wrote whole after the cards, before its proof. The log records the exact version you
saw by its hash, so an approval is an approval of those bytes.
A gate after the work that shows the same plan — before a pull request, say —
reads first every departure from it a person accepted while its tasks were built:
what the plan said, what was built instead and why, and what they said accepting
it. A gate that shows a `spec` reads it task by task — what each test proves, then
the files the tests live in, whole — and one that shows a `findings` document
reads it the most severe finding first, each with where it is and what goes wrong.
A gate that shows `{ kind: findings }` without naming a node shows the run's
findings: every finding standing in it — each reviewer's, the engine's own, those a
node reported without declaring a findings document — with the node that found it
and every answer another node gave it. It is a view the log derives, pinned by the
hash of its bytes like any document, so a decision recorded from another process
names the same findings, and it needs no node to produce it. Going on past it — an
option that neither aborts nor sends the run back — settles every finding it showed,
which the option says: a person read each one with its answers and went on.

A plan a gate shows has to say those things. Next to `tasks:` it carries a
`summary`, a Markdown `description` (code blocks and `mermaid` diagrams welcome), a
`design` with the types, interfaces or schemas it creates or changes, and `risks`
and `out_of_scope` when there are any; every task has its own `description`, every
change shows its `code` — the declarations it adds or changes, each type with its
fields and each signature whole, every symbol its `at` names, and code rather than a
comment about it, unless the task declares a shape in that file — and every
criterion says what it `proves`. Each shape a task builds is drawn whole in its
card. A
decision that restates what a person answered names the question it `answers`. The
engine refuses a plan it will show without the summary, the descriptions, the code
and the `proves`, and tells the planner what is missing in the same answer.

A gate with no `message:`, or a blank one, that shows a plan asks to approve the change
its summary names — `Approve the plan: <summary>?`. At a terminal a card stays where the
decision opened: the question, the node and the run at its far edge, what the plan is
about and how big it is, what the run changed, each option with what it does, and under
them what follows the one pointed at. Arrows move, `enter` chooses, `n` adds a note, `r`
reads the plan and `esc` leaves it for later, with the run parked on it. What was typed
before the question answers nothing, and neither does a paste. Above the card stands only
what weighs on the decision, and the documents of a decision that shows no plan. On a
forge the page ends on the question, what weighs on it and each option with what it does.

`abort` reads `Pause here`: nothing runs, and the decision stays open, so the next resume
asks again.

`r` opens the plan on the terminal's other screen, and `yunta review <run>` opens the
run's screen in the application on it, the plan's desk in place, for a run parked on the
decision: `esc` there puts the plan aside on the run, and `esc` again, or `q`, goes to the
field. The desk reads the plan alone: what it says of itself, then each task; what else
the gate shows is on the printed page. `j`, `k` and `tab` go from task to task, the arrows,
`PgUp`, `PgDn` and `space` move what is being read, and the mouse's wheel does too, with
selecting text still working. `p` turns a task's card over to what proves it, each test
with what it proves and the command that runs it, and `d` shows every decision the plan
made, with what it chose and why; the rail counts what the plan risks and what it leaves
out, which its printed page says whole. A number chooses an option and `enter` confirms
it, since a person reading has their hands on the keyboard;
an option that asks for words then asks for them at the desk's foot, in place of the
options, the plan still above: `enter` sends them, an empty line is refused, and `esc`
goes back to the options, as it goes back from the desk itself. Under 90 columns the rail
goes and the pane says which task it is; under 12 rows or 40 columns `r` prints the plan
above the card instead.

What weighs on the decision is said last on the page, right above the card, or between
the question and its options on a forge: on a terminal the last lines printed are the
first ones read. Under "before you
decide" come what the gate does not offer and why, how the planner got the plan
accepted when that took more than one handover, how many changes show no code, and
each risk the plan names. `yunta status` prints the same block above the options of
a parked run, and a gate's pull request says it under its question, above the table
of answers.

The spec governs. A plan that cannot be proven as it is written is refused when it
is handed over: a criterion that passes once a name is written in a file its task
changes, two tasks judged by one command, a task that `uses` a shape it builds
itself, a decision that `answers` a question nobody asked — and, when the workflow
writes a spec, a task that changes the test its criterion runs or a test the spec
already wrote. A spec is refused when a file it writes is run by none of its tests,
or a test runs none of its files. A flaw only both documents together reveal can
still reach the gate, and the gate does not offer to go on with it: it withholds
the options that would, says why, and keeps the ones that send the plan back, and
`abort`. A withheld option is refused on every surface it is chosen from. A gate on
a forge publishes no such plan: it posts what keeps it from being proven as
findings, and sends it back the way a request for changes does.

An option that sends the run back to a node with a session, like `adjust` above,
asks what should change and doesn't take an empty answer: those words are what the
planner picks its work back up with, in the same session, instead of planning again
from the brief. From another process, say them with `yunta resolve-gate <run>
adjust --text "…"`.

To skip the review altogether, run a mode that leaves the gate out: fragua's
`quick` goes from the plan straight to the work.

## Gates from the outside

A paused run doesn't need anything watching it: `yunta status <run>` shows what
it's waiting on and the exact option ids available, `yunta resolve-gate <run>
<option>` answers it from a completely separate process (or `yunta mcp`'s
`resolve_gate` tool, for an agent doing it programmatically), and the run picks the
decision up on its own next resume. Nothing about answering a gate requires the
process that hit it to still be alive.

A question asked live is the exception that proves it. A run whose engine is
asking at its terminal — a gate's menu, a set of questions — has nothing on its log
until the question is answered, so its registry says so instead: `yunta status`,
`yunta list --runs`, `status --json` (`waiting_on.on` is `prompt`) and MCP's
`workflow_status` say it needs you, which node is asking, at which process's
terminal and for how long. Answer it there.

The live view `yunta run` draws changes nothing about that. It reads the run; it is
never part of it. A gate waits on the event log, so one raised by a run whose view is
gone — piped, detached, or in a terminal that closed — is answered exactly the
same way, from anywhere.

`yunta status <run> --follow` draws that view in any other terminal, read from the
run's log: a run started with `--detach`, or one another terminal drives. It shows
the run asking at its terminal when it does, follows a promotion onto the run that
succeeds it, and ends where `yunta run` would, with the same closing block and exit
code. A follower only reads, so any number of them change nothing, and Ctrl-C stops
the follower alone.

While a node works, its row in the live view carries the first sentence of what its
session said last, `says: First I read the parser.`, or `T001 says:` when the
session works a task; it changes each time the session says something new and goes
when the node stops working. `yunta status <run> --follow` draws the same row, heard
off the run's socket, which the run's registry names while an engine drives it. A
secret the run declares, and every token minted for the session, read `[redacted]`.
The row is for a person at a terminal and nowhere else: nothing a session says
while it works reaches a pipe, CI, `TERM=dumb`, a detached run's `detached.log`,
`--json` or a file. The log keeps what it always did: the size and digest of each
note, and the summary a session ends with as its node's outcome, which `yunta status
--full` shows. What a session says while it works is never evidence of anything.

## The Verified Work Receipt

`yunta receipt <run>` closes a finished run out as a certificate: markdown for a
PR, JSON for tooling, both derived entirely from the event log — criteria with exit
codes, baseline regressions, scope, which runners reviewed (and whether that was a
fan-out of independent ones), cost and CPTV, reroutes, and the event chain's own
integrity. Nothing in it is agent-written prose; every line traces back to a specific
event kind. It refuses a run that hasn't reached a terminal state yet — there's no
metrics to certify until `run_finished` lands.

Each check is marked by what it found: `✓` it holds, `✗` it failed, `▲` worth a
look though nothing failed (a baseline that was already red, an event kind this
binary does not read), and `◌` nothing to check — a workflow that declared no
criteria is never crossed out for it. A run that did not finish names each node
that stands failed, with the sentence its failure is told in, the end of what it
printed and the `yunta status <run> --node <node>` that shows the rest — in
`receipt.json` as `failed`, each `{node, failure}`. On a terminal the receipt is laid out for the
screen; `receipt.md` holds the same document as Markdown, and `receipt.json` the
same data for a program. Both files are written to the run's own directory,
alongside `manifest.yaml`. A `pull_request` node puts the same document in the pull
request it opens, read as the run's last step begins: what the run held its work to
and found so far, under the word `running`.

## A run's page in a browser

`yunta open <run>` writes the run's page into its folder as `page.html` and opens
it: one file, which asks nothing of the network, and no server behind it. It reads
as `yunta status <run> --full` does. Where the run waits on a decision, each document
the decision is about stands whole on the page, its tests included, with the decision
beside it. A page runs nothing: what moves the run is a command, on a button that
copies it. From a script it opens nothing and says where the page is; `--json` gives
`{"page": "<path>"}`. A page is what the run held when it was drawn, and says when
that was: `yunta open <run>` draws it again.

## MCP

Two distinct surfaces, both stdio/HTTP MCP, neither a daemon:

- **Control plane** (`yunta mcp`): `document_shape`, `list_workflows`,
  `run_workflow`, `workflow_status`, `resume_run`, `resolve_gate`,
  `answer_questions` — for an outer agent (e.g. Claude Code itself) driving Yunta as
  a tool. `run_workflow` always returns immediately; the run keeps going independent
  of the MCP session that started it.
- **Per-run tools**: a loopback HTTP MCP endpoint opened for the duration of a single
  agent session that declared `run_tools` capability — `yunta_post_finding`,
  `yunta_update_finding`, `yunta_withdraw_finding`, `yunta_findings`,
  `yunta_answer_finding`, `yunta_check_artifact` and
  `yunta_task_status` for every such session; `yunta_task`, `yunta_check_task`,
  `yunta_request_scope_expansion` and `yunta_declare_deviation` for a loop's task
  sessions, which read their task and the plan it belongs to, judge their work, and
  say where it departs from the plan through them (`kind: departure`), or declare
  with `kind: unpassable` a criterion no work of the plan can pass, which sends the
  plan back to its planner — a departure keeps the task open
  until a person accepts it or sends it back; accepting a departure from a criterion
  its plan declares, and nothing else supplies, stops that criterion holding the
  task, and no task departs from the suite the run measured, which holds every one
  (a loop therefore needs a runner that
  can hold these tools); `yunta_check_scope` for the session of a node that declares
  `scope:` and writes the checkout, which audits its work against that scope, and
  `yunta_request_scope_expansion` for that session when a person may widen the scope
  on this run, which asks for it rather than writing outside it;
  a `yunta_submit_<kind>` tool for each submittable kind the node declares under
  `artifacts.produces` (see [artifacts the engine reads](#artifacts-the-engine-reads));
  and `yunta_get_blackboard` for a `coordination: blackboard` parallel group's own
  children (scoped to that group: while the group runs, a member reads only its own
  posts, and the whole board reaches the nodes after the `join`, ordered by what was
  posted rather than when, so the outcome never depends on which session posted first).

## Authoring patterns

Two patterns worth adopting from the first workflow you write for real, not
retrofitting once wall-clock or noisy criteria become a problem.

### Criteria granularity

A task's `criteria` (`yunta schema tasks` annotates each field) run
red-before-green: the pre-check proves the criterion *can* fail before the task
starts. Keep each task's own criteria narrow and cheap — the specific test or check
that task's change is supposed to flip. A narrow criterion says *what* the task did;
a broad suite failing doesn't.

The suite-wide, no-regression concern is the run's, not the planner's. When your
config declares `baseline.suite` and the suite passed when the run measured it,
every task of a loop is held to that suite as a `guard`: its pre-check, the checks
its session runs through `yunta_check_task`, its close and its integration all run
it, and `yunta_task` lists it among the task's guards with what it is there to show.
A check runs the task's own criteria first and the guards only once they all pass,
in order, stopping at the first red one: while a criterion is red the task cannot
close whatever a later guard says, so those guards wait, the check's event names
them under `waiting`, and `yunta_check_task` under `guards_waiting`. A suite the run
is still measuring goes after every other guard, and the check waits for that
measurement only once they pass.
A change that breaks what passed keeps the task that made it open, while its session
can still answer for it — instead of surfacing after every task closed, at a
`baseline_compare` node nobody who made the change is left to fix. Don't repeat the
suite in a task's criteria; a task that declares it is judged by its own
declaration. A suite that was already red when measured holds no task to it.

The same holds for any project command `baseline.held` names — the project's lint,
for one:

```yaml
commands:
  lint: "cargo clippy --workspace --all-targets -- -D warnings"
baseline:
  suite: "cargo test --workspace"
  held: [lint]
```

Each is measured beside the suite, on the same tree, and one that passed there holds
every task as a guard, ahead of the suite; one already red holds none. A planner
then declares no lint guard of its own, and a lint that a task breaks is fixed by
the session that broke it.

Narrow, but through the suite's own command: a criterion that runs the project's
tests extends `baseline.suite` — `cargo test --workspace --test pool` under a suite of
`cargo test --workspace` — and the engine refuses one that runs them another way,
`cargo test -p engine` say, when the plan is handed over. A test runner settles what
it builds for each invocation, so the same test run differently builds the project
again beside the suite's build, which costs the run its time and the disk its space.
A spec's tests are held to the same rule, and the session writing a plan or a spec
is told the suite it extends.

The price is the suite's duration per check. Each task works in its own checkout,
so a build tool that keeps its output inside the tree builds from scratch there
once per task; a shared directory (below) keeps later builds warm. A
`baseline_compare` node at the workflow's close still earns its place: it covers
what nodes after the loop change.

A criterion runs under `sh` with the run's own `PATH`, not in the shell of the
agent that wrote it — an agent's CLI can put tools on its own `PATH` (a bundled
`rg`, say) that the engine's commands never see. When a planner submits a tasks
document, the engine runs every criterion there before accepting it and refuses one
that cannot run, quoting what the shell said. In a run that writes a spec, the tests
a plan's criteria run are the spec's to write, so the plan is not run: the engine
only checks that each program its criteria start is on that `PATH`. A criterion that calls a file the task
itself will create checks for it first, so it fails before the work instead of not
running at all:

```yaml
tasks:
  - id: verify-script
    title: Add the verification script
    scope: ["scripts/verify.sh"]
    criteria:
      - cmd: "test -f scripts/verify.sh && sh scripts/verify.sh"
```

### Warm builds across worktrees

Isolation-by-worktree (the engine's default) gives every run — and, under
`concurrency > 1`, every task within a run — a working tree of its own. Those trees
are checkouts of the project's pool, under the worktrees root: a run or a task takes a
free one, put back to the commit it starts from, and what git ignores — a build's
output, `target/`, `node_modules/` — stays where the last run left it. The first build
in a checkout is cold; every later one rebuilds only what changed, the same as in your
own checkout after a pull.

A build is the weight of a checkout — gigabytes, where its source is megabytes — so
the pool keeps its builds within a budget and always leaves part of the disk free:

```yaml
storage:
  pool:
    budget: 60G        # what the checkouts' builds may take together
    keep_free: 10%     # what of the disk always stays free
```

Unset, the budget is the smaller of a fifth of the disk and three times the largest
build the pool measured, and the floor the larger of 5% of the disk and 10 GB. Before
a checkout is taken, the builds of free checkouts past the budget are emptied — what
git ignores goes, the source stays — the least recently used first. A run that would
still leave the disk under its floor stops and says how to make room; `yunta run`
refuses to start one. `yunta gc` empties the builds nobody used within
`storage.retention_days`, removes free checkouts that hold no build, and says what the
pool keeps; `yunta doctor` says it too when it is worth a look, and `yunta doctor
--full` always.

Do not point several checkouts at one build directory. A build is right only at the
path that made it: build tools name a project's own output the same way in any
checkout and judge it fresh by time, so a shared directory hands one task the code
another task built, and output that names the directory that built it (Cargo's
`CARGO_MANIFEST_DIR`, `CARGO_BIN_EXE_*`) runs another checkout's files.

`shared_dirs:` is for caches whose content does not depend on the checkout —
downloads such as Cargo's registry or pip's `PIP_CACHE_DIR`:

```yaml
shared_dirs:
  PIP_CACHE_DIR: ~/.cache/yunta/pip
```

Every command the run spawns — bash nodes, hooks, criteria, the suite — sees the
variable, and so does every agent session. The engine creates the directory when the
run wakes, and every session that may write keeps it writable inside its sandbox. A
read-only session is given nothing to write. The path is written in full or from
`~`, never relative to a checkout, and the variable is never `PATH`.

## Packs

Covered on its own page: [packs.md](packs.md) — installing one, and creating
and publishing your own.

## Where the rest lives

This guide covers what's needed to write and reason about a workflow. See
[the documentation index](README.md) for adapters, troubleshooting, and the
compatibility policy. Every key of the config and the workflow language, each
with a value, is in [the reference](reference.md); `yunta schema <document>` prints
each document a session hands over, and `yunta check` says which rule a
workflow breaks.
