# Compatibility policy

This is the published guarantee for what changes, and what doesn't, across a
Yunta release. It exists so a team adopting Yunta can answer "will upgrading
break our workflows or our in-flight runs" without reading the changelog
line by line.

## The binary: semver

The `yunta` binary follows [semver](https://semver.org/). The library crates
of the workspace (`yunta-core`, `yunta-engine` and the rest) are parts of that
binary. None is published, and their APIs carry no promise between releases.
A version moves by what the binary does:

- **Patch** (`0.1.x`) — bug fixes, no behavior a workflow author could have
  depended on changes.
- **Minor** (`0.x.0`) — new node kinds, context sources, CLI flags, adapter
  capabilities. Additive; nothing that worked before stops working.
- **Major** (`x.0.0`) — anything that isn't additive: a removed flag, a
  changed default, a stricter `check` that now rejects something it used to
  accept.

Before `1.0.0`, minor bumps may still include breaking changes — the same
convention every pre-1.0 Rust crate uses — but the same three-tier reasoning
applies to decide which digit moves.

## The workflow schema: `yunta_schema`, versioned independently

A workflow's own format is versioned separately from the binary, via the
`yunta_schema:` field (a semver range, e.g. `yunta_schema: ">=1 <2"`) that
`yunta check` validates against the binary's own compiled schema version
(`yunta_core::YUNTA_SCHEMA`). This is deliberate: **upgrading the binary
must never retroactively invalidate a workflow a team already wrote and is
running in production.**

The engine supports the current schema version and the one immediately
before it (**N and N-1**). A schema bump (a new required field, a changed
node-kind shape) ships in a minor or major release alongside that release's
own notes on what changed and how to migrate; workflows on the outgoing
version keep working for one more schema generation before `check` starts
rejecting them, with an error that names the field and the fix.

## In-flight runs are unaffected by an upgrade, with one exception

A run's [manifest](guide.md) — workflow, config, inputs, and resolved
runners — is hashed and frozen at creation. Upgrading the `yunta` binary mid-run, or between `yunta run`
and a later `yunta resume`, changes nothing about how that run's remaining
nodes execute: `resume` replays the run's own event log against its own
frozen manifest, never against whatever the newly-installed binary would
generate today. The only thing a new binary version can change for an
existing run is how `status`/`stats`/`graph` and the live view a `run` draws
*render* information already in the log — never the log's content or the run's
outcome.

The guarantee above has one exception: a log written by a binary from before this
release, where a closed pull request failed the gate. The fold forgets that pull
request, so the gate's next publication opens a new one on the same branch, or
reuses that pull request if a person reopened it. The binary that wrote the log
polls the closed one instead, and under `on_failure` it fails the gate on it again
until the reroutes run out. So an upgrade can change how that run's remaining nodes
execute, and the run's outcome can differ. [The event log](#the-event-log) describes
the replay.

The manifest also records the repository the run was created in, as `project:
{ git_common_dir }` — the git directory its main checkout and every linked
worktree share, absolute — from manifest schema 3 on. A manifest written before
it carries none and reads as it always did.

The manifest also preserves the declaration order of `modes:` for newly
created runs, so promotion follows the authored sequence. Manifests written
before that preservation remain readable, though an order already changed
on disk cannot be reconstructed from the file.

Waking a run does verify what it holds: `resume` reads back every artifact
the run's log accepted, from the object the log names it by, and refuses to
go on when one is gone or its bytes no longer hash to their own name. That
check covers a run whose log records artifacts as `artifact_accepted` — the
current form. A log written before a run kept the bytes of its artifacts
under `objects/` records them as `artifact_written`, naming a hash with no
object behind it: those artifacts are counted and reported as ones this
binary cannot check — a `minor` finding on the run and a line in `yunta
verify` — and the run resumes. A newer binary never makes an older run
unresumable by asking of it a guarantee its own format could not give.

Waking a run also checks the worktree it works in, and checks something else
there: that a git working tree is still at the path the manifest froze, and
that the commit the run branched from is still behind that tree's HEAD. The
content of the tree is never checked against a snapshot — the tree is the
work, and changing it between a pause and a resume (new commits, a fix made
by hand, a build left behind) is the system working as intended. A tree whose
history has lost the run's base commit — a `reset --hard` behind the run's
commits, a rebase, another branch checked out — leaves the run broken with a
diagnostic; a missing checkout is an error naming the command that brings it
back, not a broken run. Neither depends on the binary's version: both are
asked of the run's own frozen manifest.

## Scope globs

A scope pattern — a node's or task's `scope`, or an entry of
`permissions.paths.deny` — reads with a literal separator: `*` never crosses a
`/`, so `src/*.rs` names the files directly under `src/` and `src/**` names
everything beneath it. A workflow that expects `*` to descend into
subdirectories writes `**`. Neither `?` nor a character class stands for a
`/`: `src[!x]main.rs` does not name `src/main.rs`.

A denied pattern covers only the paths it can select: `**/*.lock` denies
`Cargo.lock` and `crates/x/Cargo.lock`, never `src/main.rs`. Two patterns with
wildcards are taken to overlap unless their literal prefixes (the text before
the first wildcard) or their literal suffixes (the text after the last one)
contradict each other: `src/**` and `docs/**` do not overlap, while `src/**`
and `**/*.rs` do.

## Identifiers

Every identifier is checked when it is read, and a value that breaks its
rule is refused with the value, what it was meant to be and the rule:

- A node id, a runner name, a mode name, a task id, a question id, an
  adapter id and an executor name are a letter followed by letters, digits,
  `_` or `-`. `@` is reserved for the fan-out siblings Yunta generates from
  `runners:`. `yunta check` rejects an authored node id containing `@`,
  including the id of a child in a `parallel` group, before fan-out expands.
  Frozen manifests read those generated `<base>@<runner>` ids back.
- A model name and an agent name are one printable word without whitespace,
  as the adapter's CLI accepts them.
- A run id, a publisher and a pack name are one path segment: printable,
  without whitespace, `/` or `\`, and not `.` or `..`. A pack reference is
  `publisher/name`. Every run yunta creates — a `yunta run`, a child of a
  `kind: workflow` node, a promotion successor — gets a ULID as its id: 26
  Crockford base32 characters that sort by the instant of birth. The link
  between a parent and its child, and between a run and its promotion
  successor, is recorded in the log (`child_run_created`, `promoted_from`),
  never encoded in the id.
- A run's handle is the last six characters of its id: the random part of a
  ULID, which tells apart two runs made in the same millisecond. Every line a
  person reads names a run by its handle; `--json` (which carries both,
  `run_id` and `handle`), `--quiet`, the receipt, the `status` headline, a line
  naming a run's directory and the control plane name it by the whole id. A
  command that takes a run accepts the whole id, any part that starts or ends
  it in either case, `last` — the newest run of the repository it runs in —
  and `needs` — that repository's run waiting on a person. A part two runs
  share, and `needs` with two runs waiting, is refused listing each whole id.
  The control plane's tools take the whole id only.
- A finding id is any printable label; a session id is whatever the
  adapter's CLI issued, as long as it is not empty.

A pack manifest names the runners it needs under `requires.runners`. The
`runner_resolved` event names its runner under `runner`; the log reader also
accepts `role`, the field's former name, so a log written under it still
replays. `stats --json` and the JSON receipt name the same value `runner`.

## What this system writes down

Five files outlive the command that wrote them: a run's frozen manifest, the pack
lock, a run's process registry, the isolation lock and the receipt. Each carries
`schema_version`, and each is read the same way.

A file stamped with a schema this binary does not know is refused, naming what it
found and what this binary reads — a manifest interpreted under a shape its own
creator did not write is a run whose history would mean something else. A file
stamped lower, or carrying no version at all because it predates one, reads as it
is: every field this binary needs is either there or optional.

A key this binary does not know is kept rather than dropped, and written back
when the file is rewritten — so an older binary that reads a file a newer one
wrote does not silently delete what the newer one recorded. A reader that wants
to say what it did not understand can name those keys; `yunta status` does. A
key an older binary wrote and this one retired, such as a manifest's
`yunta_version`, is the other way round: the file is older, so the key is read
past, never named, and left out when the file is rewritten.

The receipt is the exception to being read back: nothing reads a `receipt.json`,
because `yunta receipt` derives it from the log every time. Its `schema_version`
is for whoever consumes the file outside yunta, who has no log to derive it from.
Nothing reads the `page.html` that `yunta open` writes back either: it is drawn anew
each time, and its markup is not a format anyone can hold on to.

Every commit a run makes ends in git trailers naming where it came from:
`Yunta-Run: <run id>` always, `Yunta-Node: <node>` when a node's work made it, and
`Yunta-Task: <task>` when a task's did. The keys and their values are stable, so
`git log --grep "Yunta-Run: <run id>"` finds a run's commits on any clone. A pull
request a run opens carries `<!-- yunta run_id: <run id> -->` in its body; the
earlier form, `run_id:` followed by the id in backticks, is still recognized.

## The event log

The engine hands storage a draft — what happened, in which run, for which
node — and storage assigns the event's position (`seq`, from 1) and its
timestamp from the injected clock; no caller invents either.

A log a newer binary wrote can carry a `kind` this binary does not know, and
this policy makes no promise about reading one. Where the binary meets such an
event, it keeps it as written — its kind, the version it was written under and
every field — and interprets the run up to what it understands: `yunta status`
and the receipt name the unknown kinds with their counts, `stats --json` lists
them under `unknown_kinds`, and `events.jsonl` carries the event back out
verbatim (with its `schema_version` beside the envelope fields). An event under
a known kind whose payload is not that kind's shape is corrupt, and reading the
run fails naming its position.

`node_failed` records what failed, not a sentence about it. Its `failure` is
either `outcome:` — one sentence the engine states, for a failure with no
artifact behind it — `exited:` — a command the node ran that exited non-zero:
its `code`, the `tail` of what it printed (stdout, then stderr, at most 20
lines, redacted like the rest of the log), the `output` object holding all of
it under the run's `objects/`, and, when the command was not the node's own
`run:`, its `origin` (`executor` with its name, or `hook` with its `phase` and
`command`) — or `artifacts:`, one entry per declared artifact that did
not close. An entry is one of four: the file itself (`artifact-missing`,
`artifact-empty`, `artifact-oversized` with both numbers, `artifact-unreadable`),
a document nobody handed over (`artifact-undelivered`), which carries the node
that declared it and the identity that node owes, its content — the path, the
kind whose shape it was read against, and every problem that document has — or
an artifact no run holds (`artifact-unheld`), which carries the run that owes it,
the node of that run it was asked of when the reference names one, and the
identity it was asked for. Only the first names a path: a document that arrives
through a submission tool and a node of composition write no file, so their
entries name none. Each content problem names
its subject in the document's own words — ``task `t1`, criterion 1`` — which is
the whole of where it is: a diagnostic carries no line and column, and
`events.json` publishes none. Every surface renders from that value — `status`
and the receipt — so none of them can disagree about the facts, and nothing has
to take a sentence apart to recover them. A log from before a closed pull
request paused its gate can carry `closed_pull_request:` in place of those forms.
The value is the pull request's reference, or `null` when the forge gave none.
The engine reads that form and never writes it. The gate paragraphs below say
how a run that holds it replays.

The later failure shapes have keys of their own too. `session_refused:` is a session
that refused the request, with its adapter, its message and a cause: final,
authentication, invalid model, transport, or a context the CLI could not hold
(`context_exhausted`). Only the transport one is re-attempted by the engine on
its own; a session whose context ran out hands its work to one fresh session, and
the failure comes here when that one runs out as well. `limit:` is an account's limit, of a
session or of the forge. When the CLI or the forge named the time it resets, the
run waits for that time (`run_paused` with `awaiting_reset`) and resumes on its
own; when it named none, a person decides. `stopped:` lists the tasks of a loop
that did not close, each with the cause of its stop. `red:` is a check that judges
the tree and came out red, in one of three forms. `coverage` is a coverage figure
under its threshold, or a coverage command that printed no figure: it names the `cmd`
and the `threshold`, and `measured` when there was a figure. `command` is a coverage
command that exited non-zero, with its `cmd`, `exit_code`, `conclusion` and `output`
when it has one. `regression` is a baseline suite that passed when the lineage measured
it and fails now, with its `cmd`, `exit_code` and the `tail` it printed last.
`child_run` names a child run that closed failed, with `child_failure` when the parent
knows that child's failure.

The fields this release adds to a kind are additive. A `blocked` task carries the
`stop` that says why it stopped, whose `type` names the cause; a result in
`criteria_checked` carries the `conclusion` its command printed; a
`promotion_signaled` that a failure asked for carries that failure as
`cause.failure`; and a `gate_waiting` carries the menu its escalation is about as
data, under one of eight keys (`gate`, `failure`, `departure`, `scope`, `budget`,
`loop_cap`, `console`, `published`), while its options carry where an author's option
leads and no words. A log written before a field existed reads without it: a
`blocked` task with no `stop` is one whose cause the log does not hold.

`retryable` on `node_failed` is read from a log that wrote it and is never written
again: what a retry can change is the failure's own cause. A binary from before
this release reads a `node_failed` without `retryable`, and a `run_paused` whose
pause is `awaiting_reset`, as corrupt, like any payload that is not its kind's
shape. This policy makes no promise about a log a newer binary wrote.

An engine claim in a `gate_waiting` summary is an object tagged by `claim`:
`needs_decision`, `approve_plan` (with the `summary` of the plan the gate shows),
`node_failed`, `awaits_review`, `forge_unreachable`, `recheck_unreachable`,
`tokens_spent`, `loop_cap_spent`, `scope_asked` or `departs`, and so is the escalation
that a `run_paused` carries when its
pause is `escalation`. A binary from before those claims reads that payload as
corrupt, as it reads the shapes above; this policy makes no promise about a log a
newer binary wrote. A log written before them carries its summary as a plain string,
and this binary reads that string as a summary a person or an agent wrote.

A gate's pull request closed without merging is a pause a person made, as `abort`
is. The log writes a `gate_resolved` with no payload field and no `node_started`
or `node_failed`. The `run_paused` that follows carries `pull_request_closed`, with
the gate's `node` and the pull request's `url`. The fold forgets the pull request
the gate kept, so
the next resume publishes the gate again, on the pull request a person reopened,
or on a new one on the same branch. A log where a closed pull request failed its gate —
`node_started`, that `gate_resolved`, and a `node_failed` carrying
`closed_pull_request` — reads as it was written, except that the fold forgets the
`external_ref` the gate kept for the closed pull request, so its next publication
opens a new pull request on the same branch instead of polling the closed one. A
pull request a person reopened is the one it reuses. A `published` menu carries
`folder`, the folder of the branch the gate put its files in, and leaves it out for
a gate whose files are at the branch's root, as every gate's are in a log written
before the field. A binary from before this release reads `approve_plan` and
`pull_request_closed` as corrupt, and passes over `folder`.

A finding's `location` is where it is: a path with the lines of it when the
finder named them (`src/lib.rs`, `src/lib.rs:142`, `src/lib.rs:142-150`). The path
is relative and never climbs out of what it is under, because a findings document
is inherited by a successor run that need not be on this host — an absolute path
is that host's, not the run's. A bare path is in the worktree, which is what every
finding an agent writes is about; the engine's own findings about the run's
bookkeeping carry the prefix `run:` and are relative to the run directory
(`run:scratch/engine.json`). A location that does not read is refused where it is
read, as a `parse` problem at its own key (`findings[0].location`).

A report names the document it is about: its `path`, and its `kind` — one of the
artifact kinds, or `workflow` for the file a run is created from. A workflow is
read the same way every other document is, so a graph that breaks its own rules —
an id declared twice, a reference that reaches nothing, two `parallel` children
that can touch the same files, a `parallel` group inside another, a mode that
leaves the graph unable to run —
reaches a reader as the same report a tasks document does. A diagnostic's subject,
under `of`, names the entry the problem is about; for a workflow that is `node`.

A problem is one of two shapes, under the key `problem`. `parse` carries `message`;
`nearest`, the name the value that stopped the read is most likely a slip from, when
it is one slip from a name the document reads; and, unless the root itself is at fault,
the `path` of the value that stopped the read (`tasks[1].scope`); its stable code is
`parse`. `rule` carries a `code` from a
closed set and the `fault` its clause is written from: the family of the rule and the
value it found, as in `{"tasks": "empty-title"}`. A reader writes the clause beside
it, when it reads the log; a `rule` an older log wrote carries its `detail`, as it was
written. A node that fails on an artifact is offered a retry only once the run's tree
has moved since the failure, which a
resume that finds the failure waiting records (`run_resumed.tree`): the failure, not
a flag stored beside it, says what a retry can change.

The rules a document can break, which is that closed set: `duplicate-id`,
`empty-title`, `empty-scope`, `no-criteria`, `all-criteria-are-guards`,
`unknown-dependency`, `unknown-key`, `unknown-kind`, `dependency-cycle`,
`overlapping-scope`, `duplicate-shape`, `duplicate-decision`,
`unknown-shape-owner`, `shape-outside-owner-scope`, `unknown-shape`,
`shape-used-before-its-owner`, `change-outside-scope`,
`duplicate-spec`, `no-spec-test`, `unexplained-test`, `test-file-escapes`,
`duplicate-test-file`, `unknown-spec-task`, `test-file-exists`, `other-spec-changed`, `departed-spec-unchanged`, `criterion-cannot-run`, `criterion-already-passes`, `guard-already-red`, `proposed-criterion-already-passes`, `no-summary`,
`no-description`, `unexplained-criterion`, `no-outcome`, `no-changes`,
`unexplained-decision`, `change-without-code`, `change-code-misses-a-name`,
`change-code-is-a-comment`, `criterion-checks-presence`,
`shared-criterion`, `outside-the-suite`, `uses-its-own-shape`, `task-writes-its-test`,
`changes-a-spec-test`, `unknown-answer`, `unrun-spec-file`,
`spec-test-runs-no-spec-file`, `empty-text`,
`empty-detail`, `unknown-id`, `withdrawn-id`, `empty-reason`, `missing-values`,
`unstated-assumption`, `missing-answer`, `mismatched-answer`, `incoherent-mode`,
`invariant-in-parallel` and `incoherent-optional`. Together with
`parse` and the six an artifact fails under, they are every stable code this
system reports: a receipt counts by one, `status --json` publishes one, and a log
is grepped by one.

A log whose `node_failed` events carry `outcome:` on its own — every log written
before `artifacts:` existed — reads back as exactly that one-sentence failure:
no migration, nothing inferred. That tolerance is the rule for everything the
engine persists and reads again. The other direction is the general rule above:
a payload a binary does not recognize as that kind's shape is corrupt to it.

Because each document travels with its own problems, a count says which document
each came from: the receipt counts a problem by its code together with the kind of
document it was found in, and a failure of the file itself, which has no document,
counts by code alone.

`task_status_changed` carries `commit` on a `done`: the commit the run's tree
stood at once that task's work was in it. No other status carries one, and a log
whose `done` events name none — every log written before the field existed —
reads back as exactly that. The field is what lets another run tell whether its
own tree has the work, so a `done` that names no commit crosses to no run: that
run registers the task and does it again, rather than assuming a tree it cannot
ask about.

An artifact kind is read under its current name and under the one it had. The
tasks document is `tasks`; a log — `artifact_accepted`, `artifact_written`,
`artifact_submitted` — or
a frozen manifest that spells it `task-ledger` reads as `tasks`, and so does a
workflow's `kind: task-ledger` or a `ledger: {}` context source. What the binary
writes is always the current spelling.

## Documents a session hands over, and findings it reports

`artifact_submitted` records a whole document a session offered and what the engine
answered: `name` (the document's view name, `<kind>.yaml` — the node declared the
kind, so the call names nothing), `artifact_kind` (named in full so it does not
collide with the envelope's own `kind`), and `outcome` — either `accepted` with the
`content_hash` of the canonical bytes the run stored, or `refused` with the whole
`report`. Both are kept: how often a run gets a document wrong is a fact about the
run, not something only the session saw.

Findings carry three accepted forms and one refusal. `finding_posted` carries the
whole `finding`; `finding_updated` carries the whole finding again, under the same
id, as its new state; `finding_withdrawn` carries the `id` and the `reason` its node
gave. `finding_refused` carries the `operation` (`post`, `update` or `withdraw`), the
`report`, and the `id` the call named when it named one that parses — the field is
absent otherwise. Another node's answer is `finding_answered`: the `node` and `id` of
the finding answered, `answer` (`fixed` or `declined`) and `why`, with the answering
node in the envelope; `finding_proved` carries the same `node` and `id` and the
`result` of the criterion the finding proposes, run on the tree the answering node
left; `finding_settled` carries the `node` (absent for the engine's own finding) and
`id` a person went on past at the gate in the envelope, and `caused_by`, the
decision's `gate_resolved`. A run tool a newer binary serves can reach a log as
`run_tool_failed.tool`, which an older binary reads as corrupt.

Which findings a run holds is the last state of each `(node, id)` pair, minus the
withdrawn ones, in the order each was first posted. A log that carries only
`finding_posted` folds to every finding it posted, in posting order: a fold with no
update and no withdrawal to apply has nothing to change. The same fold ignores a sequence the engine never writes: an
update or a withdrawal for an id its node never posted, or a post on an id it
withdrew. A log that carries one came from somewhere else, and the honest reading of
it is the state it can account for.

`yunta list --runs` orders runs by the timestamp of their first event.

A run a person closed with `yunta close` ends in `run_finished` with
`terminal_state: cancelled` and `closed_by`, the responder who closed it; a run
the engine drove to its end carries no `closed_by`.

`yunta list --runs` lists the runs of the repository it is run in — the ones
whose manifest names its git directory, and the ones that name none and have
their own branch in it — and ends with how many runs on the machine belong to
other projects; `--all`, or running it outside a repository, lists every run.

`yunta list --runs` groups runs by what can be done about them — what needs a
person, what stalled, what a person stopped, what is running, what has closed,
and last the runs whose log or manifest does not read back. Under `--json` each
row names its `group` (`needs_you`, `stalled`, `stopped`, `running`, `closed`),
the `word` the run is called by, and, from 8 on, `said` (what holds the run, as its
row says it, empty for a finished run), `furrow` (the word of each node, in declaration
order) and `asking` (whether its engine is asking a person at a terminal now). A run is stalled when its log says it is
moving and the engine its registry (`scratch/engine.json`) names is gone: a
process that exited, or a pid the host has since given to a process that started
later. Nothing else is called stalled — a run with no registry at all may be
between two processes. A run needs someone, too, when its log says it is moving
and its live engine is asking a person at its terminal: the registry records
`asking: {node?, since}` while the question is open, and the row says which node
is asking, at which process's terminal, and for how long. Each row says what the run is called, its handle, its
workflow and mode, what holds it, and at its edge how long it has been where it
is; the commands that move the runs on stand under the groups, in `next`. The
groups before the closed one are ordered by how long a run has been where
it is, longest first; two runs that have been there equally long are ordered by run
id, which for a minted one is the order they were created in. `--full` lists closed
runs newest first; a glance says how long ago the newest closed. A run in the last group
has no derived state
to have been in, so that group is ordered by run id alone.

## What a session says

While an engine drives a run, a program can hear what the run's sessions say as
they say it. The run's registry, `scratch/engine.json`, names a Unix socket in
`words` for as long as that engine lives: `scratch/live.sock` when that path fits
in a socket's address, and otherwise `<run id>.sock` in `/tmp/yunta-<uid>/`, a
directory only that user may open. The socket admits only processes of the user
the engine runs as. A registry with no `words` has nothing to hear: no engine
drives the run, an older binary does, or neither path fits. The socket goes away
when its engine stops; one a killed engine left refuses connections, and the
engine that resumes the run replaces it, so a reader that reads the registry
again finds the live one.

A reader that connects gets up to the last 64 things the run's sessions said,
within 256 KiB, and then each new one as it is said. Each is one JSON object on
its own line, `v` first:

```json
{"v":1,"run_id":"01M6QC8ZZ2XTH59J16A90RFK3T","node_id":"build","session_id":"01M6QCA3B7N2K8F0R4W9YQ5D1E","task_id":"T001","seq":118,"at":"2026-11-05T14:02:31.412Z","text":"First I read the parser."}
```

`text` is the whole of what was said, up to 16 KiB; a longer one is cut at a
character boundary and carries `"cut": true`. A declared secret, and every token
minted for the session, reads `[redacted]` in it. A session's reasoning is never
sent. `task_id` is there when the session works a task, and `seq` is the seq of
the note's digest on the log, which places the words among the run's events. A
reader that falls behind loses lines rather than slowing the run: the next line
it gets carries `missed`, how many it lost. A line whose `v` the reader does not
know is skipped, and the next one read; a change to what a line means takes a
new `v`.

A line is never evidence. Nothing a run decides reads it, the log keeps only
each note's size and digest, and nothing writes the words to a file. The summary a
session ends with is the one thing said that the log also keeps: it is its node's
outcome, as it always was.

## Exit codes

`yunta run` and `yunta resume` — with or without `--json` and `--quiet` — exit
with what the run reached, so a script that starts one reads the outcome without
parsing what it printed:

| Code | The run |
|---|---|
| 0 | finished |
| 1 | failed, was stopped by a person, promoted, stalled or broke — or the command itself failed |
| 2 | was never started: the command line did not parse |
| 3 | needs you: it stopped on a person — a decision, a question, a budget, a scope |
| 4 | reported: it finished holding findings that block it |
| 5 | waiting: it is parked until a limit resets, and resumes on its own then — nothing is asked of a person |
| 130 | was interrupted by a person in this invocation (Ctrl-C) |

`yunta run --detach` exits 0 once the run is handed off, since the command returns
before the run finishes: the outcome is what `yunta status --follow` waits for, or
what `yunta status` reads later. A refusal exits 1 with or without `--json`; under
`--json` its document is on stdout.

`yunta status` and `yunta close` exit 0 whatever the run says: they report a
run, they do not drive it. `yunta status <run> --follow` exits with what the run's
stop gives, in the codes above, as `yunta run` would: at once on a run that is not
moving, and once it stops on one that moves. A run whose engine is gone while its
log says it moves is stalled, which exits 1. Ctrl-C stops the follower alone and
exits 130; the run goes on in the process that drives it. `yunta test` reads a case's `final_state` in the same
words: `finished`, `needs you`, `waiting`, `stopped`, `reported`, `failed`,
`promoted`; a case written with `paused` or `cancelled` is refused, naming the word
that replaced it. A case's `expect.nodes` is written in the words a node's row
prints, and a node expected `waiting` that stands at `needs you` is told that a
node waiting on a person is `needs you` now.

## Color

Every command takes `--color auto|always|never`, decided for each stream on its
own: stdout and stderr can be a terminal and a pipe at once. Under `auto`, in
order, `YUNTA_LOOK=plain` turns color off, `NO_COLOR` (set and not empty) turns
it off, `CLICOLOR_FORCE` (set, not `0`) turns it on even for a pipe, `CLICOLOR=0`
turns it off, and otherwise a stream gets color when it is a terminal and `TERM`
is not `dumb`. The help, and a command line refused before it runs, follow the
same rule.

A stream with color is drawn in one of two layers. The sixteen ANSI colors are
drawn in the terminal's own palette. 24-bit colors are tuned to the terminal's
ground, and also draw a background behind what has to stand apart: the decision
that waits on you, code, the words a change adds and removes, and the word that
says where a run stands. `YUNTA_LOOK=16` or `YUNTA_LOOK=24` names the layer;
otherwise a terminal whose `COLORTERM` is `truecolor` or `24bit` gets 24 bits,
and any other the sixteen. The ground is read from `COLORFGBG`, whose last field
is the background's color number: 7 and 9 to 15 are light, anything else dark,
and so is a terminal that sets no `COLORFGBG`. Nothing is asked of the terminal.

A painted line reads the same once its color is taken out, in every layer:
color and backgrounds repeat the words, they never replace them, and a
background reaches the edge of its line by erasing to it, never by writing
spaces. `NO_COLOR` changes nothing but color — the live view is drawn on a
terminal either way.

A stream with color also gets links where a path names a file a reader opens —
the whole output of a failed command — when its terminal announces it opens them:
`TERM_PROGRAM` of `iTerm.app`, `WezTerm` or `vscode`, a `VTE_VERSION` of 5000 or
later, `KITTY_WINDOW_ID` or `WT_SESSION` set. `YUNTA_HYPERLINKS=1` turns them on
wherever there is color, and `YUNTA_HYPERLINKS=0` off. A link is an OSC 8 sequence
around the path's own text, which a terminal without links shows as that text.

## Glyphs

Yunta draws its marks, bars and rules in one of two sets of glyphs: Unicode, or
ASCII. `YUNTA_GLYPHS=unicode` or `YUNTA_GLYPHS=ascii` names the set; otherwise a
locale that names no UTF-8 (`LC_ALL`, else `LC_CTYPE`, else `LANG`, none set
reading as `C`) takes ASCII, and so does `TERM=dumb`. Anything else takes Unicode.
Nothing is asked of the terminal.

Under ASCII the application at a terminal shows ASCII alone: every text a screen
shows, what a session said, what a pack wrote, a path, takes its ASCII form before
its row is laid out, so each row ends at the screen's edge. A character Yunta draws
a glyph with takes what Yunta draws in its place (`·` `;`, `…` `...`, `›` `::`,
`→` `->`, `—` `--`), an en dash `-` and a curved quote a straight one; a Latin
letter with a mark takes its letter (`ñ` `n`) and a ligature its two (`ß` `ss`,
`æ` `ae`); any other character is `?`, one cell whatever it took. A page a command
prints is never folded, nor are Markdown and HTML: they keep every character of
what was recorded, since a log or a pipe is often read later where UTF-8 shows.

## Line width

A line is laid out to the width of the stream it is written to: a terminal's
own width, held between 60 and 120 cells. `COLUMNS`, set to a positive number,
is the width asked for and wins over the measured one, on a terminal or a pipe;
with neither, a line is 80 cells. A row the live view or a prompt redraws in
place never passes the terminal's edge, whatever the floor says.

## The JSON surfaces

`stats --json`, `status --json` and `run --json` carry `schema_version: 9`. The
three share one stamp, so all of them carry the new number even when a change
touched only one of them: from 6 on, a run stopped on a person is `needs you` rather
than `paused`, and a run that finished holding blocking findings is `reported` rather
than `finished`. From 7 on, `tokens` is the spend in one shape in each of the three when it names one run:
`input`, `output`, `cached` when the adapter reports it, `total`, and `in_flight` for
the usage an open attempt has reported. A run paused on a limit's reset is `waiting`
rather than `needs you`, and its document carries `awaiting_reset`. From 8 on, a run
and a node are called by one vocabulary: a run a person stopped is `stopped` rather
than `cancelled` or `needs you`, a node waiting on a person is `needs you` rather than
`waiting`, a node whose attempt stopped with its run is `stopped` rather than
`paused`, and a failed node a reroute is correcting is `rerouted`. From 9 on, a run
stopped on its token cap carries a `decision` that belongs to the run, so `decision.node`
is absent there, and a reader that took it to be always present has to read it again. A
session cut at its share of the cap offers `continue` where it offered `retry`.

Under `--json`, `list --runs`, `verify`, `close`, `cancel`, `resolve-gate` and `doctor`
print one document each: the answer the command gives, with the fields its human view
draws. From 8 on, `doctor` carries no `steps`: each row of `checks` carries `fix`
(`said`, and `paste` when there are lines to paste) and `so` when the check has them. `resolve-gate --json` takes an option, since the menu it would otherwise show is
for a terminal, so one without an option is refused. Each of these documents carries
the same stamp. From 8 on, `verify` and `doctor` carry `word`, the word their headline
says: `intact` or `broken` for `verify`, `ready` or `not ready` for `doctor`. `cancel`
carries `standing` when the run was stopped already, as the word it is called by.

A refusal under `--json` is one document as well, on stdout, and the refusal writes
nothing to stderr: `{"schema_version": 9, "error": {"said", "detail", "next"}}`. `said`
is the refusal as an agent reads it, with the whole run id where it names a run;
`detail` is `null` when there is nothing to add; `next` lists the commands that go on
from here as `{"command", "why"}` objects, and is empty when there are none. A command
line that does not parse has no such document: the argument parser refuses it on
stderr, with exit code 2.

`cautions` is on the run document when there is something to say. `run --json` and
`run --detach --json` carry what was found before the run started: the budget caution,
and each `files:` path a node reads that the commit the run starts from does not hold
and an earlier node may write. `status --json` carries what a run parked on its token
budget says about its cap against its history, and `resume --json` carries the same
caution for the same run, since one run has one document. The control plane's
`workflow_status` carries the caution its run's history gives. Each caution is an object tagged by `kind` in snake case.
`budget_warning` and `context_warnings` keep their names and carry the words of the same
cautions, on the documents that carry them.

`tokens` in these documents is the figure the closing block and `status --full` print: the
settled spend plus the usage an open attempt has reported, so the three readings agree.

`run --json`, `resume --json`, `status --json` and the control plane's
`workflow_status` all emit one document. It names the run by its whole `run_id`
and by the `handle` every line a person reads calls it. It is derived from the run's own event
log, so the command that drove a run to its stop and the command that reads that
run afterwards publish the same answer, field for field, except the cautions above. `outcome` is the word
every text surface prints for the run — `created`, `running`, `waiting`, `stalled`,
`needs you`, `finished`, `reported`, `failed`, `stopped`, `promoted`, `broken` — so a reader who greps a
terminal for what `status` said finds the same word in the document. From 8 on the document
also says what the run is and how far it has come: `workflow` and `mode`, the frozen
workflow's name and the mode it runs in; `said`, the sentence under the headline of the
run's page, absent where the word says it all; `counts`, `{nodes: {total, by, skipped,
left_out}, tasks?}`, where `by` holds the nodes at each word and `tasks` is absent for a
run with no tasks; `exit_code`, what the invocation that drove it to this word exits with;
`elapsed_secs`, its wall-clock, absent for an empty log; `time`, where that time went, by
the shares `stats --json` names; `changed`, what it changed from its base to its newest
tree, where that was counted; `branch`, `{name?, base}`, where `name` is absent for a run in
a person's own checkout; `pull_requests`, `[{number, url}]`, absent when it opened none;
`artifacts`, how many artifacts its nodes wrote; and `next`, `[{command, why}]`, the
commands a program reads at the end of the page, each naming the run it acts on by its
whole id. They
arrive with version 8. A failed or
broken run carries `reason`; a parked one carries `waiting_on` and, when its
pause reconstructs a menu, `decision`. `yunta run --detach --json` publishes that
same document for the run it just handed off, which its log calls `created` or
`running`: no surface reports an outcome of `detached`, because detaching is
something an invocation did and not a state a run is in.

`status --json` carries `shapes_read`, as does every surface that emits that
document: what the tree held of the shapes of each plan the run holds, as the
engine read it when the plan was registered, one entry per plan in the order the
run first accepted them. Each entry is `{plan, at, shapes}`, the plan by its content
hash and the commit the tree was read at, and each shape is
`{name, owner, file, in_tree}`. `in_tree` is tagged by `type`: `new`, or `there`
with an optional `code`, what the shape's file holds of the items it declares, and
an `outside`, itself tagged by `type`: `files` with the `paths` beyond the plan
whose code names the shape, or `common` with the number of `files` that carry its
name when they are too many to follow. The key is absent when the run read none.
It is an addition at version 8, and the stamp does not move for it.

`stats --json` publishes what a run handed over and what it found beside what it
spent: `submissions` (`{accepted, refused}`) counts every document offered,
`findings` (`{posted, updated, withdrawn, refused}`) counts every finding call the
log carries, and `findings_standing` counts the findings that stand now — the
fold over the whole log, where an update replaces and a withdrawal removes. Each
node row carries its own `submissions` and `findings`, zeroed for a node the log
carries none from, and `models`: the models its sessions ran on, as each CLI
reported them, never the model the run asked for. `stats --workflow X --json` for a
workflow with no history prints the
same document with `runs` empty and `estimation` and `verification_findings` null, where
the human view says there are no runs.

In `status --json`, `diagnostics` maps a failed node to the artifacts its failure
names — `{"<node>": [{code?, path?, kind?, file?, run?, producer?, artifact?,
diagnostics?}, ...]}`, one entry per artifact. Every field is absent when the
failure has nothing to put there, so no consumer meets an invented path: only a
failure the close opened a file for carries `path`. `code` is the stable name of
what is wrong with the artifact itself — `artifact-missing`, `artifact-empty`,
`artifact-oversized`, `artifact-unreadable`, `artifact-undelivered`,
`artifact-unheld` — and is absent for a content failure, whose problems each carry
a code of their own. A content failure carries `kind`, the artifact kind whose
shape the content was read against, and `diagnostics`, every problem that document
has in document order. A problem read from the file's text carries `at`
(`{line, col, len}`, counted from one, `len` in characters): where the parser
stopped, or where the entry the problem names is written. A document a session
handed over as a value has no text, and its problems carry no `at`. A file-level failure carries `file` instead, naming what
went wrong with the file itself: never written, empty, past
`limits.max_artifact_bytes`, or refused by the filesystem. A document a node ended
owing carries `producer`, the node that owes it, and `artifact`, the identity it
owes. One no run holds carries `artifact` too, plus `run` — the run that was asked
— and `producer` when the reference named a node of that run. A node whose most
recent failure is a plain message has no entry at all, so what the field shows is
always the state the node is in now.

Version 7 of `status --json` reads a parked run's decision as its log holds the
escalation, with the words a person reads written beside it. `decision` carries the
escalation's menu under one of the eight keys `gate`, `failure`, `departure`, `scope`,
`budget`, `loop_cap`, `console` and `published`, and that key holds the data its words
are written from. `decision.evidence` lists the facts a person is shown, written from
the menu and from the options it withholds, so a failure, departure or scope menu
lists its facts there too. `decision.failure.failure` is the failure as the log keeps
it: `engine_error` and `denied_rule` are objects rather than sentences, and
`release_failed` sits beside `session_not_stopped` when taking back what the session
set up failed too. An owed scope request carries `reason` only when its session gave
one.

Each problem of an artifact's `diagnostics` that is a broken rule carries `fault`, the
value its clause is written from, and beside it `detail`, the clause a reader sees,
written when the document is read. A rule an older log wrote carries its `detail` as it
was written and gets no second clause; a parse problem carries its `message` and no
`detail`. A problem something helps fix carries `help`, a list of sentences, the most
direct first: the name a slip most likely meant, or what took the place of a retired
key.

A findings document the run holds may carry an entry with `cause` in place of `title`
and `detail`. Those are the documents a node's close derives, a gate shows, a child run
hands up, and a promotion's successor inherits. An entry with a `cause` is a finding the
engine reported: its cause is what the engine found, as data, and the words a reader
sees are written from it. A document a session hands over has no such entry and reads
as it did, with a `title` and a `detail` on each entry. A gate that shows an engine
finding this binary wrote shows its `cause` in `artifacts/findings.yaml`, so that file,
and the hash the gate records for it, change with it.

A log an earlier binary wrote reads, shows and exports with its words. This binary
writes no words into a log of its own. It reads the words an older log stored and
writes each one back as it was read, so an export of an older run loses none: an
option's `label`, `tradeoff` and `asks`; the facts of `evidence`; the sentence a
withheld option's `because` holds; a finding's `title` and `detail`; a diagnostic's
`detail`; a note's `text`; and `engine_error`, `denied_rule` and `session_not_stopped`
as sentences.

## The MCP servers

Yunta serves MCP in two places: the per-session tool server the engine starts on
loopback HTTP for one node's session, and the control plane `yunta mcp` serves over
stdio. They are named apart. The per-session server is always `yunta-run`, which is
the name a CLI writes it under and the prefix its tools carry; the control plane is
registered by whoever uses it, under whatever name they choose. A CLI merges both
entries into one table by key, so one name for both would be one server configured
twice. Both announce every protocol revision the SDK implements — `2024-11-05`
through `2026-07-28` — and both serve all of them from one set of handlers.

Every result either server builds satisfies the newest revision it announces. A
list result carries the cache hints `2026-07-28` makes mandatory (`ttlMs: 0`,
`cacheScope: "private"`) and the `resultType` discriminator; a client of an earlier
revision ignores the fields it does not know, which is what lets one result answer
both eras. `ttlMs: 0` is not a placeholder: a session's tool list is built per
session and per node, so it is stale the moment it is read and a client that caches
must ask again.

The two lifecycles both work. A client of `2026-07-28` sends `server/discover` and
then calls straight away, carrying its protocol version, client info and client
capabilities in each request's `_meta`; a client of an earlier revision opens with
`initialize`, and against the HTTP server carries the `Mcp-Session-Id` it is given
on every later request. Which tools a per-session server lists depends on that
session — its node, its task and the documents it declares — never on the revision
the client speaks.

A call to a tool the server does not serve is refused by the protocol, with
`-32602` (invalid params), on both servers: no tool ran. Every text a per-session
tool answers with opens on its verdict, numbers what stands in the way, and ends
on a line opening `Next:` when there is something to call or do next; what a tool
answers as data is JSON.

`run --json` carries `budget_warning` when the declared cap sits under the
workflow's historical p90 — the same sentence that goes to stderr, undecorated,
because how a caution looks is the terminal's word and not the document's.
Absent otherwise. A resumed run carries it too, read off the same history `status` reads,
so the estimation belongs to the run, and each invocation that reports the run says it.

`status --json` carries `waiting_on` for a parked run, tagged by `on`:
`{"on": "gate", "node", "external_ref"?, "reason"?}` when a node is parked on a
gate, `{"on": "questions", "node", "asked": [...], "reason"?}` when it is parked
on questions nobody answered, and `{"on": "run", "reason"}` when the run itself is
paused, a limit's reset included. A run that is moving while its live engine asks a
person at its terminal carries `{"on": "prompt", "node"?, "since", "pid"}`: a question asked live is on
no log until it is answered, and the only place it takes an answer is the
terminal of process `pid`. Its `outcome` is `"needs you"` then, as a parked run's
is. `summary` says the same thing inside a sentence that also carries the run's
counters; this is the pause on its own.

`status --json` carries `awaiting_reset` for a run paused on a limit's reset:
`{node, at}`, the node the limit stopped and the moment, as an RFC 3339 time in
UTC, at which the run resumes by itself. A person has nothing to answer before
then. The key is absent for every other run.

`status --json` carries `nodes` as a **list**, in the order the run's frozen
workflow declares them, each `parallel` group followed by its own children —
the same list, in the same order, that `status` prints and that `graph --run`
draws. Every declared node is in it, the ones this run's mode leaves out
included and marked `skipped`; a node the log never mentioned is in it too,
because a document that left it out could not say whether the run is still on
its way there or never going. Each entry is `{id, state, detail?, group?,
waiting_on?, session_death?, command_exit?, stop?, last_tool_failure?}`:
`state` is the word every text surface prints for a node — `running`, `waiting`,
`needs you`, `finished`, `failed`, `rerouted`, `stopped`, `skipped`, `never ran` —
`detail` is what qualifies it, `group` names the enclosing `parallel` group, and `waiting_on`
carries the wait in the same shape the run-level one uses.
`command_exit` is how the command a node ran ended, for a node that failed
because one exited non-zero: its `code`, the `tail`, the last lines it printed, and
the `output` object holding all of it, with `origin` when the command was not the
node's own `run:`. `stop` is, for a node that failed because its loop's tasks did,
each stopped task as `{task_id, cause}`, in task order.
`tasks` and `diagnostics` stay maps: a reader indexes those by id, and they
carry no order of their own.

`last_tool_failure`, when present, is `{session_id, tool, cause}` for the
last failed `yunta-run` call of that node's current or most recently closed
attempt. `cause` is `approval_blocked` or `call_failed`. A new attempt clears
it. The field gives context and does not claim that the call caused the
node's terminal outcome. The event log keeps every `run_tool_failed`; this
status field keeps only the latest for the attempt.

A node that failed because its session ended without ever reporting a terminal
event carries `session_death`: the `adapter` whose session it was and, when that
session had a process of its own, its `exit` — `end`, tagged `code`, `signal` or
`unknown`, and `stderr_tail`, the last lines the process wrote, with every declared
secret and every session token replaced by `[redacted]`. `detail` says the same
thing in a sentence. `diagnostics` gains no entry for it: a dead session names no
document, the same as a failure stated in one sentence.

A parked run's `decision.evidence` is a list of the facts a reader is shown, each
`{label?, value}`, written from the escalation's menu and from the options it
withholds, and from the facts an older log attached. A fact that names itself, like a
failing command's `exit 1`, carries no `label`.

In `status --json`, `decision` carries what a parked run is waiting on:
`{node?, summary, evidence, options: [{id, label, tradeoff?, asks?}], external_ref?,
shows?, withheld?, <menu>, resolve_with, commands}`: the node it belongs to, absent for a
decision the run owns, the claim
and the options in the words a reader sees, the evidence and the withheld options as
shown, the escalation's menu under the key its `gate_waiting` event writes it with, the
command that answers it with the option left as `<option>`, and `commands`, the command
that chooses each option keyed by its id. `withheld` lists each option the gate does
not offer, as `{option, because}`, and is absent when it withholds none. An option a workflow declares on a gate is
labelled with where it leads — ``Back to `fix` ``, ``On to `deploy` `` — rather
than with its own id. Three pauses reconstruct one: a failed node, whose
reroutes are exhausted or that has none; an unresolved internal gate; and, from 9 on, a
run stopped on its token cap, whose `decision` has no `node` and carries `budget: {spent,
cap}`. Every other pause — a scope expansion, an unanswered questions artifact, an
external gate with no reachable forge, a parent waiting on its child — carries no
`decision` at all, and `summary` says what the run is waiting on instead. The `decision` field itself is additive; the
stamp moved to `3` for the shape of `decision.evidence`, described above.

A failed node's menu is `decision.failure`: `{attempt, failure, remedies, stuck?,
reroute?}`, where `failure` is the failure the node's `node_failed` carries.
Each remedy is `{option, precondition}`: the option's id, and the input a
`retry` waits for (`null` for an option that waits for none), as a snake_case
word such as `tree_changed`,
`outside_tree_changed` or `limit_lifted`, or as `{command_runnable: {cmd}}` for a
command that has to run. A capped loop's `retry` waits for none, and `cap_lifted` is a
word only older logs hold. The menu's `options` name each option once, so `retry` is
listed there once even when `remedies` holds a `retry` for each input a stop waits
for. `stuck` says why no remedy is offered, as a word such as
`frozen_config`, `tree_unchanged` or `criteria_wrong`, and `reroute` is the
reroute the failure exhausted: its `goto`, `max_reroutes` and `next_mode`. A
departure's menu is `decision.departure`: the `deviations` declared, the `waived`
commands, the `rewritten_by` node when accepting rewrites a test, and
`accept_offered`, which is `false` when no node of the run writes that test again.

## Message wording

The block that reports what is wrong with a document counts in whole words —
`1 error`, `2 errors`. Every surface that prints it says it the same way: an
interpreted artifact that could not be read, a workflow that fails `yunta check`
(``the workflow fails `yunta check`: 2 errors``), `yunta new`, `yunta pack new`.

`yunta run` and `yunta resume` refuse an unhealthy adapter with ``adapter health
check failed (run `yunta doctor` for detail): 2 errors`` — the advice sits inside
the parenthesis so the count lands directly after the heading.

`yunta run`'s live view needs a terminal, and where there isn't one it says so on
its first line and prints one line per event instead: `live view off (<reason>):
one line per event`, the reason being `stderr is not a terminal` or `TERM=dumb`.
`NO_COLOR` is not one: it takes the color away and leaves the region, whose
words already say everything its color does. The same shape as the line above — what is off, why in the
parenthesis, what happens instead after the colon. `--quiet` writes no `live view off`
line, because it has no view to stand down. On `yunta run` and `yunta resume` it prints
the run's whole id on stdout and nothing else there; a warning that asks for a decision
goes to stderr in every mode.

The `document_shape` tool refuses an unknown kind with the same sentence
`yunta schema` prints, byte for byte.

A run tool that refuses something a session offered opens with what was not accepted
and which call to make again, then lists the problems numbered from 1, one per
paragraph. The heading names the document by the noun of its kind — `tasks document`,
`spec document`, `findings artifact`, `questions artifact`:

```text
The tasks document `tasks.yaml` was not accepted. Fix these and submit again:
The finding was not accepted. Fix these and post it again:
The finding update was not accepted. Fix these and update it again:
The withdrawal was not accepted. Fix these and withdraw it again:
```

A call the engine cannot read as a call at all is answered by naming what that tool
takes instead:

```text
invalid submission: requires `document` (an object), the `tasks` document this node declares: `document` is missing or is not an object
`notes.md` is not an artifact this node declares; it declares `tasks`
node `plan` declares no artifacts, so there is nothing to check
```

A run the binary could only interpret in part counts the same way on both surfaces
that report it: ``2 event kinds this binary does not know, interpreted partially:
`<kind>` <count> times, …``, and `1 event kind` for one. `yunta status` gives it a row of its own,
`unread`, and so does `yunta stats`; the one line a listing's row and the JSON
`summary` have fold it in, `·`-separated.

`yunta test` gives each case a row — its mark, its name, and what it found:
`failed: 2 errors`, `could not run: 1 error`, or `ok` — with each problem on the
lines under it. The tally
under them counts cases — `4 cases, 1 failed`, `1 case, 1 failed` — and carries no
error count, unlike every other heading that introduces problems: `failed` counts
cases while the lines beneath it count problems, and one failing case contributes
several, so a count there would put two different totals on one line. Each count
stays with what it counts.

`yunta pack add --run-tests` and `yunta pack audit` report that same tally in their
`tests` row: `4 cases, 1 failed`, or `4 cases shipped, not run (pass --run-tests)`
when nothing ran, or `none shipped` when the pack ships no cases. Each case that
failed is a row under it, with every problem it had on the lines beneath, as
`yunta test` lists them.

`yunta pack audit` prints a node's `prompt:` block even when the prompt file is
empty: a blank line under the heading, an empty block that shows it is empty.

A quantity carries its unit and only the digits it has to say, the same on every
surface and in the receipt. A count of tokens is exact below a thousand and in
three significant digits above — `999`, `20.2k`, `1.86M` — and exact where it
stands beside a configured limit (``its token budget is spent (200431 tokens with
`limits.max_tokens_per_run: 200000`)``). A ratio up to one reads as whole percent and
one past it as a multiple: `35%`, `120×`. A duration past a day names days and
hours: `5d13h`. `--json` keeps every number as the integer or float it is.

## The schemas as files

`crates/core/schemas/` holds `workflow.json`, `config.json`, `pack.json`,
`tasks.json`, `spec.json`, `findings.json`, `questions.json`, `answers.json`,
`withdrawal.json` and `events.json`: the JSON Schema (draft 2020-12) of a
workflow file, a config layer, a pack manifest, the five artifacts the engine
interprets, the withdrawal that retires a finding, and one event of the log —
the shape of a line of `events.jsonl`. They are generated from the types that
read those documents: `cargo xtask schema` writes them and CI fails when a
committed file differs from what the types emit, so any change to a format is a
visible diff in the pull request that makes it. They live inside the crate whose
types produce them, which is also the crate that ships them: the binary embeds those exact
files, so `yunta schema <document> --json` prints the bytes CI checked rather than
deriving a schema of its own at run time. An editor or a validator can use the
files as they are, with or without a checkout.

`tasks.json` is the schema of the tasks document; `yunta schema task-ledger`
still answers with it, as an alias of `yunta schema tasks`, and the JSON Schema
itself lists `tasks` alone as the kind's spelling.

## Platforms

Yunta builds and is published for Linux and macOS. The engine's process
layer — every subprocess in its own process group, interrupted and killed
with its whole tree, lock liveness checked by signal — is POSIX, and
`yunta-engine` refuses to compile for any other target rather than ship a
binary that would leave processes behind on cancellation. Windows becomes a
target when a process layer with the same guarantees exists and its
cancellation tests pass on a Windows runner.

At every end of a session, nothing its CLI started is left running if it
still hangs from the CLI, in any process group, or if it carries the
session's mark, `YUNTA_SESSION_MARK`, wherever its parent is. The same holds
when `yunta cancel` or `yunta close` settles a run whose engine died. Linux
shows the mark of every process of the user. macOS can hide the environment
of its own platform binaries (`/bin/sleep`, `sh`, `zsh`, `perl`, `ruby`) from
every other process, and where it does, a process running one of them is
found only while it hangs from the CLI. Out of reach on both: a process that cleared its
environment and left the CLI's tree, and one the system starts at an agent's
request, such as a service. Nothing ties either to the session.

A lock's holder is asked about by signal on every platform, and a holder
that cannot be asked about — a process of another user — keeps its lock.
On Linux the holder's start time, read from `/proc`, also tells a reused
pid from the holder, so a newcomer that got a dead holder's pid cannot keep
its lock. macOS publishes no `/proc`: there liveness alone decides, and a
pid reused while the lock stands keeps it until that process ends.

## What isn't covered here

Individual adapters (CLI integrations like `claude-code`, `codex`) have
their own version compatibility against the coding-agent CLI they wrap; see
`yunta doctor`, which checks the installed binary's version against what the
adapter supports — and `yunta doctor --session`, which goes further and opens one
real session per binding, because a version check never touches the configuration
a run writes the CLI and so cannot say whether a session opens at all. Pack compatibility (a pack's own `declares:`/`requires:`
against a given Yunta version) is the pack author's responsibility, checked
statically at `pack add`/`check` time — this document covers the engine
itself, not third-party content distributed through it.
