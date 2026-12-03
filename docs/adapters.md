# Adapters

An adapter is the integration with one coding-agent CLI. Yunta ships three:

| Adapter | What it does | Requires |
|---|---|---|
| `claude-code` | Runs a persistent `claude --print --input-format stream-json --output-format stream-json` control session across turns, mediating tool approvals in-process. | `claude` on `PATH`, authenticated. |
| `codex` | Runs a persistent `codex app-server --stdio` JSON-RPC session across turns, mediating approvals and token updates in-process. | `codex` on `PATH` (>= 0.157.0), authenticated. |
| `mock` | Replays a scripted YAML fixture — no process spawned, no network, no LLM. | Nothing. |

A workflow node never names one of these directly — it names a **role**
(`runner: reviewer`), and your config resolves that role to a real adapter
binding. See [concepts](concepts.md#adapters-and-runners-who-actually-runs-a-session)
for why, and the [workflow guide](guide.md) for the node-level side of it.

## Configuring `runners:`

In `.yunta/config.yaml`:

```yaml
runners:
  executor:
    - { provider: claude-code, model: claude-sonnet-4-6 }
  reviewer:
    - { provider: codex, model: gpt-5-codex }
```

A role can list more than one candidate. The engine takes the first whose
provider this binary builds, and probes that provider before the run starts: an
unhealthy one refuses the run, naming what the probe found, rather than
passing the role to its next candidate. The order is no fallback: a candidate
after the first serves a run pinned to its provider, and a binary that builds
no provider of those before it. A candidate may leave its `model:` out, and
its provider's CLI runs on its own default ([reference](reference.md)).

`yunta run --provider <id>` (aliased as `--adapter`) pins the run to one provider:
each role resolves to its candidate on that provider, and the log records the
candidates it passes over. The pin is frozen with the run, so a resume, a detached
child, a successor and a child workflow all take the same one. A role with no candidate
on the pinned provider refuses the run before it is created, naming the node and
the role. A provider this binary does not build refuses it the same way, and the
refusal lists the providers the config names that this binary builds.

A candidate can say how long its model reasons with `effort:` — `low`,
`medium`, `high` or `xhigh`, the levels both CLIs accept — and a node can say
its own, which wins. `claude-code` receives it as `--effort` and `codex` via
`model_reasoning_effort` in `thread/start`/`thread/resume` and `effort` in
`turn/start`; absent, each CLI reasons as it would on its own. Each session's
level is on the log, in `agent_session_opened`.

```yaml
runners:
  planner:
    - { provider: claude-code, model: claude-opus-4-8, effort: high }
    - { provider: codex, model: gpt-5-codex, effort: high }
```

## Agents

`agent:` on a candidate, or on the node itself (which wins), names an agent:
instructions the session works under, added to its CLI's own. The definition
is Yunta's, so the same agent runs on every adapter — a Markdown file at
`.yunta/agents/<name>.md` in the project, or one a pack ships and a workflow
names as `publisher/agent`:

```markdown
---
name: security-auditor
description: Reviews a change for security issues.
---
Read the diff before the code around it. Report each issue as a finding
with the file and line it is on.
```

The front matter holds `name`, which matches the file, and `description`, for
people; the body is the instructions. The model is the runner's, because a
model belongs to one provider, and the tools are the permission profile's —
a definition that names either is refused. `claude-code` hands the
instructions to the CLI with `--append-system-prompt-file`, and `codex` passes
them over JSON-RPC as `developerInstructions` on `thread/start` and
`thread/resume`. Keep secrets out of a definition so sensitive values never
reach prompts or command lines. An agent that resolves to no definition refuses
the run before it is created, naming where it looked.

A run freezes each definition it uses when it is created. Yunta reads the
definition from the working tree the run is created in, committed or not: under
`isolation: worktree` the run's own checkout may lack an uncommitted definition,
and the run still gets it. Every session that follows gets the text the run was
born with, even if the file changes while the run is parked or running.

To move an agent from `.claude/agents/<name>.md`, copy it to
`.yunta/agents/<name>.md` and drop every front matter key but `name` and
`description`: its `model` goes on the runner, and its `tools` follow from
the node's `permissions:`.

## What a session may write

A node declares a `scope:`, and every session runs behind a **fence**: the
globs its tools may write under the worktree. The run's own directories sit
beside it: the artifact directory is writable in every session, and the shared
directories in every session that is not `read-only`. One function decides
whether a tool's write is inside the fence, and every adapter asks that same
function — what differs is how much of the fence each CLI can be made to
enforce, and each session's opening says which:

| Adapter | How it fences | What it covers |
|---|---|---|
| `claude-code` | Asks the engine's in-memory `PolicyBroker` before each file write or command execution via `can_use_tool` (`--permission-mode default --permission-prompt-tool stdio`, `FenceLevel::ToolCalls`), while `--settings` confines shell commands on the OS side. | File tools and commands checked against `scope:`, protected paths, symlinks, and command permissions in-process; commands additionally confined by `--settings` `sandbox` (`allowWrite`/`denyWrite`/`network`). |
| `codex` | Asks the engine's in-memory `PolicyBroker` before each file change and command execution (`FenceLevel::ToolCalls`), while the thread profile/sandbox confines shell commands on the OS side. | File changes and commands checked against `scope:`, protected paths, symlinks, and command permissions in-process; commands additionally confined under `yunta-session` (`:workspace` / `:read-only`) or `danger-full-access`. |
| `mock` | Asks the engine's in-memory `PolicyBroker` before each scripted write when configured with tool-call fencing; narrowed to a filesystem fence, it skips denied writes and reports nothing, as a sandbox does. | Tool calls when fenced per tool; directory sandbox otherwise. |

Every session also loads its person's own configuration of the CLI — settings,
extensions, MCP servers, hooks — unless its node says `cli_config: isolated`, which
leaves it with only what the run mounts (`--setting-sources ""` and
`--strict-mcp-config` without overriding `CLAUDE_CONFIG_DIR` for `claude-code`,
preserving OAuth credentials, and an isolated `CODEX_HOME` inside the
session's scratch directory for `codex`, copying `auth.json` from `$HOME/.codex`
when present while keeping `$HOME` intact so toolchains remain functional; host
`$HOME/.agents/skills` discovery lies outside `CODEX_HOME` isolation). A tool of an MCP server the session loads that way is not formatted
per write: the close judges what it wrote like any other write. The trees a CLI
loads that configuration from inside a checkout — `.claude/**` and `.mcp.json` for
`claude-code`, `.codex/**` and `.agents/skills/**` for `codex`, plus any
`protected_paths:` declared on a provider in `providers:` — are never written by
any session of any run; the rest of `.agents/` is the project's, since no CLI
loads it. The instruction files, `AGENTS.md` and `CLAUDE.md`, are written only
when a person grants them. A link committed at one of these paths holds what it
points to inside the checkout to the same rule, since the CLI reads through it.
The close judges what each session wrote against these trees and files,
git-ignored files included, so a write the fence let through is still refused. No
CLI sandbox covers a protected file, a pattern that covers part of a directory, or
a glob that names no directory of its own, such as `**/AGENTS.md` or
`**/CLAUDE.md`: the sandbox settings take only whole trees, `dir/**`.
`claude-code`'s sandbox also refuses a command that creates a missing directory
above a tree it denies, such as `.agents` above `.agents/skills`; the session's
file tools create it, and a command writes under it once it exists. The close
finds them through git: a pattern that names its directory, such as
`config/secrets.yaml`, is looked for inside that directory even when the project
ignores it; a pattern that names no directory is not looked for inside a directory
the project ignores whole, such as a build output or a dependency tree, since what
lies there belongs to the build or the dependency. A run never commits what git
ignores. No session's commands write the run's git register, the repository's
common git directory, wherever it lies — under a temporary directory too, which the
sandbox otherwise leaves writable — so every commit on a run's branch is the
engine's, with its trailers.

A refusal reaches the session with the reason and the way out — ask for more
scope, or report the need as a finding — and reaches the log as
`write_refused`. The fence is what keeps a write outside the scope from
happening; the diff Yunta takes after the session is still the guarantee. A
write that reaches that diff is a violation: the node fails with the list of
paths. It is also filed as the engine finding `engine-fence-breach`, beside that
failure and against the adapter, when the session's recorded confinement leaves
the checkout to the fence alone: its commands are confined and write nothing of
the checkout, which is a `read-only` profile, or an `edit` profile under the
`read-only` sandbox. Only the fence could have stopped such a write. Under any
other confinement a command may write the checkout, so the violation is all that
is filed. The coverage a session reports does not decide this: a confined
session names the temporary directories among its roots, so its coverage is
never `exact`.

Drivers that mediate file tools through the engine's in-memory `PolicyBroker`
(`claude-code`, `codex`, and `acp`) record each refusal as `write_refused`
directly inside the engine process, with no external hook subprocess, socket, or
hook timeout. When the project's `format:` covers paths modified during a
session, each confirmed written path is formatted in-process (`write_formatted`).
Close-time checks judge the final diff against `scope:` and protected paths.

Whatever the adapter, the session's prompt reaches the CLI on its standard
input, never as a command-line argument, so it is not readable from the
process list; and the values of the secrets a config declares live only in
the CLI's own environment — the engine hands them over wrapped, prints them
as `[redacted]` in every diagnostic, and never writes them to the event log.

`providers:` (a sibling of `runners:`) configures named providers — whether a
built-in name (`claude-code`, `codex`, `mock`) or any Agent Client Protocol
(ACP) or custom provider backed by one of the supported protocols
(`protocol: acp | claude_control | codex_app_server | mock`):

```yaml
providers:
  claude-code:
    protocol: claude_control
    command: /opt/claude/bin/claude
  codex:
    protocol: codex_app_server
    command: /usr/local/bin/codex
    args: ["--no-alt-screen"]
    env: { CODEX_QUIET_MODE: "1" }
    protected_paths: [".codex/**"]
    settings:
      sandbox: read-only
  kimi:
    protocol: acp
    command: kimi
    args: ["acp"]
    env: { KIMI_NO_BANNER: "1" }
    protected_paths: [".kimi/**"]
    settings:
      sandbox: workspace-write
  opencode:
    protocol: acp
    command: opencode
    args: ["acp"]
    protected_paths: [".opencode/**"]
```

`command:` overrides the binary path (with `~` expansion), `args:` and `env:`
append arguments and environment variables on launch, `protected_paths:` adds to
the built-in protected agent-config globs, and `settings:` carries what has no
portable expression — model, agent, permissions and budget are typed fields a
node or runner sets, never settings. Each provider reads its own settings, and
`yunta doctor` (and every `run`, before opening a session) refuses a key it does
not read, naming the keys it does. `claude-code`, `codex`, and `acp` providers
read `sandbox`: the mode the `edit` profile's commands run under
(`workspace-write` by default; `read-only` narrows it, and `danger-full-access`
widens it, which needs the session's network open). An `acp` provider also
accepts `tool_naming` (`bare`, `mcp_prefixed`, or `mcp_prefixed_underscored`)
when its agent prefixes `yunta-run` MCP tools differently. The setting is one
input to the resolution of what a session may write and reach, and the session's
log entry records its effect.

An `acp` provider speaks JSON-RPC 2.0 over stdio: it negotiates ACP v2 with
automatic fallback to v1 when the agent returns `-32022` or `-32602`, opens
sessions via `session/new` (forwarding `cwd` and the per-run `yunta-run` HTTP
MCP server), supports `session/resume` and `session/load`, streams turns via
`session/prompt` and `session/cancel`, and routes `session/request_permission`,
`fs/read_text_file`, `fs/write_text_file`, and `terminal/*` requests directly
through the engine's in-memory `PolicyBroker`.

The three permission profiles map onto the same confinement on both CLIs. A
session's commands run in its CLI's own sandbox, enforced by the operating
system: under `read-only` they write nothing of the checkout, under `edit` they
write the checkout and the run's directories (under the `read-only` sandbox, only
the run's directories), and under `full` nothing confines them. Under every
profile the commands may also write the temporary directories, `$TMPDIR` and
`/tmp`. Codex receives a confined session's permissions through a named profile
`yunta-session` in `thread/start`/`thread/resume` (`config.permissions.yunta-session`);
an unconfined session sets `sandbox: "danger-full-access"` without a profile.
Claude Code takes the same permissions through the `sandbox` setting of its
session, and an unconfined session has none. The Codex profile's keys require
Codex 0.157.0 or newer, so `yunta doctor` reports an older Codex, or one whose
version it cannot read, as unhealthy. Whether a session's commands reach the
network — loopback included — is the node's `network:`, else the project's
`permissions.network.default`, else open, and only a session that writes its
worktree can have one. A session that writes nothing of the checkout — a
`read-only` one, or an `edit` one under the `read-only` sandbox — never has
network, and `check` refuses `network: true` on a prompt or loop node that writes
nothing of the checkout. A closed network keeps a test suite from listening on
`127.0.0.1`, so leave it open where one does. An unconfined session refuses a
closed network: `check` refuses one on a prompt or loop node whose session nothing
confines — a `full` node, or an `edit` node on an adapter whose `sandbox` is
`danger-full-access` — and the run refuses such a session when it opens. Both
refusals judge prompt and loop nodes only: a `bash` node opens no session, so
`check` judges neither network. The engine's own timeout and token budget bound
every session, whichever CLI runs it. The timeout counts time the host is awake:
a machine that sleeps spends none of it, and the run's log records the suspension.
After a suspension, no session opens until the host has been awake for two
minutes, so a session is not lost to a laptop that wakes briefly and sleeps
again.

A session ends with nothing its CLI started left running. One that finishes its
turn is killed once its session completes, with no interrupt; one the engine
ends before its own end, on a cancel, at its timeout or at its budget
(including mid-turn token caps via `thread/tokenUsage/updated` for `codex` and
streaming `assistant.message.usage` for `claude-code`), sends
`turn/interrupt` (`codex`) or control `interrupt` (`claude-code`), interrupts
with `SIGINT`, and then kills. A
Codex turn ends on `turn/completed`, as Codex decides: an `error` notification
with `willRetry: true` that Codex emits while it retries a lost connection ends
nothing, and the run does not record it.

Every end, the interrupt included, closes three things in order. First, the
process groups under the CLI's own, found by following parent links while the
CLI still lives: both CLIs start each tool command in a group of its own, which
a signal to the CLI's group never reaches. Then the CLI's own group. Last, every
process of yours that carries the session's mark: `YUNTA_SESSION_MARK`, a value
in the CLI's environment that names the run and is unique to the session. Every
command the CLI starts inherits it, so a command whose parent left is closed
too. The mark is not a secret; it opens nothing. Codex also receives it through
`shell_environment_policy.set`, which it applies after its own filters. A
`shell_environment_policy.include_only` of your own drops every variable it does
not name, the mark included, so name `YUNTA_SESSION_MARK` there. On macOS, the
system can hide the environment of its own binaries — `/bin/sleep`, `sh`, `zsh`,
`perl`, `ruby` — from every other process: a Mac with System Integrity Protection on was
measured hiding them. Where it does, a command running one of them whose parent left before the
end is not found; one still hanging from the CLI is. Linux shows every process
of the user.

If the adapter's `kill` fails — the CLI's group, or anything under it or
carrying its mark, would not close — the engine cannot tell the session
stopped, and those processes may still run. The node then fails with
`session_not_stopped` and runs no close: nothing of its tree is judged, landed
or committed, because the session may still be writing it. The failure records
the tokens the session reported, and a run cancelled from outside records it
too. Each group the kill named stays in the run's `scratch/engine.json` beside
the CLI's, for as long as it runs, past the engine that kept it. `yunta close`
settles them once that engine is gone, and `yunta cancel` closes them while the
run is still open. Both close what a dead engine's sessions left in the same
order: the groups under each registered group, the registered groups, then
whatever carries a mark of the run's sessions.

## `mock`: not a test helper, a first-class adapter

`mock` reproduces an agent session from a YAML fixture — a scripted sequence
of events and filesystem effects, with injectable failures and latency. It
exists so the entire engine — tasks, degradation, cancellation, resume,
parallelism — is testable without ever calling a real model. This is why
`cargo test --workspace` and CI never touch a real LLM: every engine test
runs against `mock`.

You'll use it directly too: `yunta run <workflow> --provider mock --fixture
<path>` runs a workflow against a fixture instead of a real session, and `yunta test` (cases
under `.yunta/tests/`) always uses it — see the [workflow
guide](guide.md#authoring-patterns) for writing workflows, and
[packs](packs.md#testing-a-pack-before-sharing-it) for using it to test a
pack you're authoring.

A mock run keeps its fixture. `yunta run --provider mock --fixture <path>` reads
the fixture when the run is created and freezes its text with the run, so
`yunta resume` plays the rest of the run on that fixture and never opens a real
CLI. A mock run written before runs froze their provider does not resume:
`yunta resume` refuses it, naming the mock, before it takes the run's checkout
and before it opens a session. Such a run that paused before its first session
has no mock session on its log to tell it apart, so it resumes like a run
without `--provider`, on the CLIs its config names.

The mock keeps its claims in the run's `mock-claims.json`: the scripts its
sessions have taken, and the number the next fresh session id takes. A resumed
run takes only the scripts its earlier sessions did not, and each session it
opens takes the next fresh id. A session continued from an earlier one keeps
that one's id.

A fixture's session can script `kill: refuse`. Its `kill` then fails, and the
session keeps running for as long as the script still plays; once the script
has ended, `kill` answers as it does for any session. That is how a session the
engine cannot stop is reproduced without a real CLI. `kill: leave_behind` ends
the session, but a process of the mock's own runs on in a group of its own, and
`kill` fails naming that group: a finished session whose end is refused.

A fixture's session can end on the account's limit:
`outcome: { type: limited, resets_at: <Unix seconds> }`. `resets_at` is
optional and records the reset timestamp when supplied. That is how a run that
waits for the account's reset is reproduced without a real CLI.

## `yunta doctor`

```bash
yunta doctor
```

Runs the exact same health probe `yunta run`/`yunta resume` run before
spending anything — the binary is there and answers `--version` (for `codex`,
with a version it supports), and the adapter reads every setting it is given —
for every adapter your `runners:` names, and reports every one of them as a
check of its own instead of refusing. Each check is marked `✓` when it holds, `▲` when
it is worth a look and stops nothing, `✗` when a run would stop on it — and
`doctor` exits non-zero only for a `✗`. The checks that hold fold into one row
that names each; every other check has a row of its own, with what its finding
means (`so`) and how to make it hold (`fix`) when the check knows. `--full`
gives every check its own row:

```text
✗ yunta doctor · not ready · 1 problem · 1 thing worth a look
┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄

  ✓ 3 healthy  claude-code 2.1.305 · git · checkouts

  ✗ codex      unhealthy: `codex` is not on PATH
  ▲ first run  a new binary's first run takes 307 ms here, its next 1 ms
    so         macOS assesses each new executable before its first run, and a
               suite pays that for every test binary it links again
    fix        add the terminal that runs yunta under System Settings > Privacy
               & Security > Developer Tools, then open it again

next
  yunta doctor --session   open a session on each agent binding
```

A config whose `runners:` names no adapter has nothing to probe, and `doctor`
says so with the runner to declare as its fix, on the first adapter CLI this
machine answers for, naming every one that answers, its model left to the
adapter's CLI until you name one:

```text
  ✗ runners    none declared, and `lint-fix` needs one
    fix        declare a runner in .yunta/config.yaml; this machine answers for
               `claude-code`:
                 runners:
                   implementer:
                     - { provider: claude-code }
                 defaults:
                   runner: implementer
```

That is a `✗` only when a workflow in the catalog has an agent node that would
stop on it; with none, it is a `▲`. The same holds for a forge whose
token variable is not set: `doctor` fails for it only when a workflow in the
catalog opens a pull request, since a gate published to the forge asks on the
console without one. `yunta check` adds the same runner step under a workflow
that names a runner the config lacks. `yunta init` declares the runners itself,
each one the repository's workflows name on every adapter CLI this machine
answers for, in the order it found them, the model left to each, and makes the
first the default runner where a node names none. Where the workflows name no
runner it declares `implementer` and makes it the default runner, so a
workflow added later whose nodes name none runs on it. The page it prints names
each runner with its adapters, `(the default)` beside the default one. Only
where no adapter CLI answers does it write the runners commented and end with
the runner step. `yunta init -i` asks
each runner's adapter, among those that answer, and its model, or none, which
leaves the model to that adapter's CLI: the adapter picked stands first, with
that model, and every other adapter that answers follows it with none, so a
run pinned to any of them finds the runner there.

It also validates every installed pack's own `requires:` against your merged
config: a `runners:` entry the merged `runners:` doesn't define (or defines with zero
candidates), an `mcp_servers:` name nothing declares, and a `programs:`
binary missing from `PATH` are each reported with what to add, naming the
pack that needs it. None of this blocks anything by itself — a pack can be
installed and configured later, the same way an adapter that isn't set up
yet doesn't stop `yunta init`. Run `yunta doctor` after adding a pack, or
whenever a run fails in a way that looks like a missing binary or an
unresolved role.

### `--session`: opening one for real

A probe asks the CLI for its version. That tells you the binary is there and
answers; it does not tell you its credentials hold or a session opens, because
`--version` reaches no service and never touches the configuration a run writes
the CLI. A CLI that refuses that configuration says so on stderr and exits
before its first line — from the outside, a node that failed with no exit and
no tokens.

```bash
yunta doctor --session
```

opens the smallest run there is — one `kind: prompt` node that declares a
`questions` document, with run tools mounted, driven through the same
machinery a workflow is — once per *binding*: an adapter, with the model and
the agent some runner names on it. The binding and not the runner name,
because a session exercises a binding: two runners naming the same one are
not two things to check, and a candidate after a runner's first is checked
too, since a run pinned to its adapter runs on it; the row names such a
runner with the candidate's place (`planner's 2nd candidate`). A binding whose
session ended well folds into the row of what holds, named alone; with
`--full`, each one has a row:

```text
  ✓ claude-code/claude-sonnet-5 (executor, reviewer)  ok: 812 tokens
  ✗ codex/gpt-5-codex (planner's 2nd candidate)       session died: session `codex` exited with code 2 before any terminal event: url is not supported for stdio
```

The prompt asks the session to call `yunta_submit_questions` with
`{"document":{"questions":[]}}`. `ok` means the run recorded acceptance of
that document, finished the node and finished the run. A session that opens
but does not submit it reports `session opened, no questions document`;
a CLI that exits before completing the session reports `session died`.
The empty document requires no human answer.

It spends one prompt per binding, which is why it is opt-in. It runs in a
sandbox of its own — nothing of your tree is touched, and your
`baseline:` suite is never measured, because the question is whether a
session can deliver a document, not what the tree measures.

## The two MCP servers

Two different servers carry the name of this system, and they are not the
same thing:

- **The control plane**, `yunta mcp`, which you register in your own
  CLI's configuration, under whatever name you give it. It talks over
  stdio and offers `list_workflows`, `run_workflow`, `workflow_status`
  and the rest.
- **The per-run server**, which the engine mounts into each session
  itself and always calls `yunta-run`. It talks over streamable HTTP on
  loopback, lives as long as the session it serves — each session, a
  resumed one included, gets a listener and a token of its own — and
  carries the tools a node uses to post findings and submit documents.

When Codex receives that per-run endpoint, Yunta passes
`config.mcp_servers.yunta-run` on `thread/start` and `thread/resume` with
`default_tools_approval_mode = "approve"` so its run tools can be called. The
bearer token is passed through the process environment; RPC parameters carry
only `bearer_token_env_var = "YUNTA_RUN_TOOLS_TOKEN"`. Claude Code allows the
run tools through its `--allowedTools` list, and the mock adapter calls the
server directly.

A CLI merges both entries into one table by key, so the per-run server
carries a name of its own: registering the control plane as `yunta` — the
natural thing to call it — leaves both intact.

Each CLI hands the server's tools to its model under a name of its own:
Claude Code as `mcp__yunta-run__yunta_task`, Codex as
`mcp__yunta_run__yunta_task`. An adapter declares that rule as its
`tool_naming` capability, and every text the engine shows a session names a
run tool by it, so a session calls the name its CLI has on the first try
rather than the bare `yunta_task`, which reaches nothing.

The event log names a run tool by its canonical name, such as
`yunta_check_artifact`, whichever CLI called it. Each adapter reads a run tool
call back to that name, so a CLI-specific name such as
`mcp__yunta-run__yunta_check_artifact` never reaches the log, and neither does
the generic `mcp_tool_call` for a run tool. A log written earlier, with those
names, still reads.
