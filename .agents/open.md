# Open

Work Yunta has not done yet, and questions it has not answered. An entry is deleted by the change that does it.

### A governed command's group is still seen running as its outcome is handed
Paths: `crates/engine/src/process.rs`, `crates/engine/src/process/**`, `crates/engine/tests/process.rs`, `crates/engine/tests/memo_across_wakes.rs`, `crates/testkit-core/src/adapter.rs`, `crates/core/src/process/group.rs`
Beside another build, `crates/engine/tests/process.rs` fails in about one run of two, a different test each time:
a member of the group is seen after `TimedOut` or `Cancelled`. Alone they pass. Beside busy loops, 12 to 16 of
its tests at once, it failed once in 280 runs of the file, in
`repeated_forks_during_cancellation_leave_no_running_group_members`; 240 more runs, set to list the group at a
failure and again half a second later, saw none. Either the outcome is handed before the group is gone, or the
test counts a member not yet reaped. A lead, not proven: on macOS `inspect` reads a member whose `proc_pidinfo`
answers `ESRCH` as terminated, and `force_kill_group` returns on the first look where every member reads so,
though the comment there says a later look confirms the membership.
A wait of `yunta-testkit-core` and one of `memo_across_wakes.rs` each timed out once beside the same builds.

### The setup's confirmation at 60 columns has no cell left for a longer version
Paths: `crates/surco/src/adapt/mod.rs`, `crates/surco/src/surface/terminal/boxed/**`, `crates/testkit-core/src/version.rs`
At 60 columns the link `…//packs/fragua@v0.0.5` ends on the cell before the box's far upright. `0.0.10` has
no cell there, and no test draws it: every screen is handed `FIXED_VERSION`. `surco-cli` draws the box.

### A test that waits 10 s for a run's next session misses it under load
Paths: `crates/engine/tests/criteria_order.rs`, `crates/testkit/src/wait.rs`, `crates/testkit-ui/src/small_runs/past.rs`
The resumed pre-check's test in `crates/engine/tests/criteria_order.rs` waits for a third session with
`wait_until_async`, a full read of the log at each turn of the run's own thread: it failed once in a loaded suite,
and 25 of 48 at 8 at once beside 2 busy loops, the same with the mock before and after it paced its calls. Beside
writers that fsync in a loop, the past runs' test missed its wait for a session to open in 24 of 24 runs.

### A detached engine that dies before it writes its registry leaves a run that reads as going
Paths: `crates/api/src/detach.rs`, `crates/engine/src/process_registry.rs`, `crates/replay/src/frame/mod.rs`, `crates/ui/src/followed_runs.rs`
An absent registry reads `Engine::Unrecorded` at any age, so a detached child that dies before it writes one
leaves a run that stands running for good, on every interface. The hand-off owns the child: it can return once
the child holds the run, or say the child is gone.

### A skill a run revises is not the one its later sessions load
Paths: `crates/engine/src/frozen/**`, `crates/adapters/src/mount.rs`, `crates/engine/src/run/session_plan.rs`
A run freezes each skill when it is born and mounts that copy in every session, so a node that rewrites a skill's
source under `.yunta/skills/` changes the next run, not the rest of this one. Using the revision within the run
needs the engine to own it: a revision recorded in the log, frozen and mounted from there, with each adapter
proven to load a mount that changed between sessions.

### A test case asserts where a run ends, never the path it took
Paths: `crates/api/src/cases.rs`, `crates/api/src/cases/**`
A case's `expect` names the final state and the state of each node and task. It cannot say how many times a node
ran or was rerouted, that the log holds a kind so many times, or that something never happened — a lint fixed
in two laps and one fixed in four pass alike. The shape to add: `nodes: {<id>: {runs, reroutes}}` beside the
plain state, `events: [{<kind>: {count}}]` and `never: [{<kind>: {<field>: <value>}}]`, each read off the
replayed log the case already derives.

### A Codex session meets the run's token cap only when it ends
Paths: `crates/adapters/src/codex/mod.rs`, `crates/adapters/src/codex/parse.rs`
Codex reports a turn's usage on `turn.completed` alone, so its adapter declares no `mid_session_token_cap`: the
run's token cap ends a Codex session only once it completes, where a Claude Code session is cut as it passes the
cap. Every adapter offers the same features, so this is a gap to close, which needs a usage reading Codex gives
while its turn runs.

### A composed run's stack grows with every level of composition
Paths: `crates/engine/src/run/workflow_exec/**`, `crates/testkit/src/stack.rs`
A run that composes awaits its child's run inside its own, so each level nests in the one above and the stack a
composed run takes grows with its depth; `limits.max_workflow_depth` defaults to 4, and the tests of deep
composition run on a deep stack. Not decided: whether the engine bounds its recursion (boxing each level's await,
or a limit tied to the stack rather than the depth) or the default depth is the guarantee.

### Writes with no engine race a resume
Paths: `crates/engine/src/run/escalation.rs`, `crates/engine/src/answers.rs`, `crates/engine/src/run/close.rs`,
`crates/api/src/ending.rs`
Four commands append to a run's log without its `engine.lock`: `resolve_gate`, `answer_questions`, `close` and the
closing step of `cancel`. Each first reads that the run stopped, and a `resume` that starts right after that read
can write beside them. The window is narrow and SQLite serializes the rows, so nothing has come of it yet. Closing
it means each of them takes a `RunHold` for its write.

### A parent stays parked after its child ends
Paths: `crates/engine/src/run/workflow_exec/**`, `crates/engine/src/run/escalation.rs`
A child answered on its own log ends in an engine of its own, and its parent stays parked on the child's pause
until someone runs `yunta resume <parent>`. The parent's page offers the way to the child and that resume, and
nothing hands the parent back. Going on by itself changes how any pause of a child is taken up, which is why it
waits: who resumes the parent, and what an answer does when the parent has been closed.

### How the token cap is shared among sessions
Paths: `crates/engine/src/run/budget.rs`, `docs/reference.md`
A session may spend the cap over the nodes still owed, and cached tokens count against it. No real fragua node
fits a share of the `2000000` that `docs/reference.md` gives as its example: `grill` was cut at 285734 of 200000
after 28 s, so such a run stops on a cut session long before it has spent the cap, and goes on only past the cap.
Three questions stand: whether a share should be equal across nodes, whether cached tokens should count, and what
that example should be.

### A stub can wait on a child that never reaches its rendezvous
Paths: `crates/cli/tests/session_ends.rs`, `crates/testkit-core/stubs/**`
The test `cancel_after_its_engine_died_leaves_no_command`, in `crates/cli/tests/session_ends.rs`, failed once in
four runs of the CLI's fifth batch: the run's Claude Code stub started its children and waited on one that never
wrote its pid within 30 s. The test alone, its target beside a build or from four workers at once, the target right
after a relink, and the batch itself did not show it again in 128 runs and ten batches, nor did 300 runs of the
test 8 at a time beside busy loops, or 20 of `session_ends` and `run_flow` together. The order of the fifos, the
engine's probe, a sibling's sweep and a slow `python3` are ruled out. The test now names the command it waited on,
whether the stub started it, and what the run left (`detached.log`, `engine.json`, `yunta status`), so the next miss
names its cause.

### The binary carries what the interface's performer drives
Paths: `crates/ui/src/performer.rs`, `crates/ui/src/performer/**`, `crates/api/src/**`, `crates/cli/src/application.rs`
Bare `yunta` links `yunta-ui`'s performer, which drives every API operation, and the release grew 2.1 MB with it,
of which the application's own crates are about 90 KB. The growth is the performer's own work, the engine's and
the API's async paths and the readers of tasks, questions and specs through `serde_path_to_error`. Not known: how
much of it is a second copy of what the CLI's commands already instantiate. A symbol by symbol diff of the two
builds answers that before any change.

### A Claude Code session needs what `--bare` skips
Paths: `crates/adapters/src/claude_code/mod.rs`, `crates/adapters/src/claude_code/rail.rs`
The adapter starts a session with `-p` and names no mode. Claude Code's guide to `-p` says `--bare` becomes
what it does when none is named. On 2.1.326 a bare session reads no login but `ANTHROPIC_API_KEY`, so one started
on a logged-in machine ends with `Not logged in`; its help says it runs no hook a settings file defines, and the
rail is one, and that it finds no instruction file. Not decided: what the adapter passes so a session keeps all
three whichever the CLI's default.

### The repository's checks wait on builds they do not need
Paths: `xtask/Cargo.toml`, `xtask/src/smells.rs`, `xtask/src/smells/**`, `xtask/src/docs/about.rs`
The tool is one package that depends on core and Surco, so a change to either recompiles it before
a `docs --about` prints: about 9 s against 2 s. A `smells --check` spends 18 s of CPU in unoptimized code, its
counters and Surco's lexer, where a release build spends 3. An `opt-level` of 2 for the tool and for Surco halves
the check and adds 7 s to each rebuild; measured beside other builds, so the gain is not settled. Not decided:
one read and one mask of each file for every counter, an optimized profile for the tool, or the lookup in a
package of its own.

### A pack's skill cannot be named
Paths: `crates/engine/src/skills.rs`, `crates/core/src/ids.rs`
A pack declares `contents.skills` and `skills.rs` looks them up by `publisher/skill`, but a `SkillName` takes no
`/`, so no name reaches the lookup and a pack's skill mounts in no session. Not decided: how a workflow names
one, a `publisher/skill` form of `SkillName` or a key of its own.
