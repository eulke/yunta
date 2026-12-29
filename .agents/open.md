# Open Work

### A command a worker runs reads no grant
Paths: `crates/worker/src/executor.rs`, `crates/domain/src/fold.rs`

Its box takes memory, processes and wall time from the workspace's configuration and the worker defaults, so a grant of one of them raises the limit of a step the daemon runs and not of a command a worker runs. The worker box honors grants once the lease carries the run's grants for the node it runs.

### Runs the daemon starts itself skip the launch report
Paths: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`

A schedule (`admit_scheduled_run`), a merge-queue repair and an initiative stage are admitted with no launch report, so a provider that cannot launch fails the first step instead of refusing the start, and a base that does not resolve starts at a zero commit. An ingested work item builds none either, though it refuses a base that does not resolve. They build it once one start path serves them all.

### A start reads its files again after its launch report passes
Paths: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`

`run.start` builds the launch report and `admit_run` then loads the configuration and the workflow again, so a fault that only the launch check sees, in a file edited between the two, fails its node with `launch_refused` instead of refusing the start. One read decides a start once both take what it loaded.

### Two control planes can drive one run
Paths: `crates/server/src/cluster_runtime.rs`, `crates/engine/src/engine.rs`

`run_drivers` says who drives a run inside one process. A control plane that loses the lead keeps the drives it has while the next one resumes the same runs at work (`resume_interrupted_runs`), and any of them drives a run it is asked to resume, so two agents can work on one step. A drive ends with the lead once the store fences its events by the term of the leader, as `lease_epoch` fences those of a worker.

### A retried start key lives only in memory
Paths: `crates/engine/src/engine.rs`, `crates/engine/src/merge_queue.rs`, `crates/server/src/dispatch/initiative_ops.rs`

The `idempotency` map starts empty with each daemon, so a key retried after a restart starts a second run. So does a daemon that ended between creating the run of a stage or of a merge repair and binding the two. The key outlives the daemon once a store keeps it with its run.

### Quota, credential and rate-limit causes come from the CLI's text
Paths: `crates/providers/src/port.rs`, `crates/domain/src/event.rs`

`classify_provider_error` reads those causes from the words of the CLI's error, and `SessionFailureCause::ContextExhausted` has no producer. They come from each CLI's own protocol, as a refused model and a flagged request do, once its driver reads them; the variant no driver produces is deleted.

### A stop leaves the command of a step running
Paths: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/judge.rs`

`stop_run` closes the run's live sessions, and nothing tells `execute_run_command`, so the command of a `command` step goes on to its end while the run reads `stopped`, and a resume waits for it. The command ends with its run once a stop reaches whatever a drive is running.

### A run resumed right after its stop can fail a step
Paths: `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/fold.rs`

A drive learns of a stop by reading `stopped` in the folded state. When the run is resumed before the stopped drive reads it, that drive takes the session the stop closed for a broken one, and its step waits for an answer with an `infra` failure; `Retry` goes on. It tells the two apart once the state counts the stops and it compares that count with the one it began with.

### A run stopped by a provider's rate limit waits for a person
Paths: `crates/domain/src/fold.rs`, `crates/engine/src/engine.rs`

`run_stopped` records when the limit lifts and the fold keeps it as a `come_back` deadline, but nothing appends `deadline_reached` for it, so the run goes on only when somebody resumes it. The daemon resumes it once its tick covers that deadline as it covers the expiry of a gate.

### `ProxyConfig::private_hosts` is always empty
Paths: `crates/sandbox/src/proxy.rs`, `crates/engine/src/exec_loop/confinement.rs`

The session proxy builds it empty, and private gateways pass as pinned endpoints instead. The field and its branch are deleted, with the proxy tests that fill it.

### pnpm does not change a `node_modules` that another box installed
Paths: `crates/sandbox/src/tools_home.rs`

pnpm writes the path of its store in `node_modules`, and on macOS each box has its home at another path. So `pnpm add` stops with `ERR_PNPM_UNEXPECTED_STORE`, and `pnpm install` starts over, with `CI=true`. It works once the boxes of a tree share the path of the store, and what one leaves there reaches no other.

### A command of an agent can read the credential of its CLI
Paths: `crates/sandbox/src/proxy.rs`, `crates/providers/src/launch/resolve.rs`

They share one box, so what the CLI reads to sign in, its commands read too. The box holds no credential once the proxy adds it to the requests, which takes a proxy that opens the TLS of the provider and a CLI that signs in with a word of no worth.

### A box shares the kernel of its machine
Paths: `crates/sandbox/src/confinement.rs`

A fault in the kernel opens every box. A small virtual machine for each is a third form of `Confinement`, once somebody measures what it costs a command.

### A box shows the main checkout of a project outside the home
Paths: `crates/engine/src/exec_loop/confinement.rs`

There a box hides the project's folder alone. It hides the checkout a linked worktree comes from too.

### `bwrap` is found on the daemon's own `PATH`
Paths: `crates/sandbox/src/bwrap.rs`

`find_bwrap` falls back to `which::which` over the process's `PATH`, not the one `HostPaths` resolves. It takes the `PATH` of `HostPaths`.

### `on_failure` keys are not checked
Paths: `crates/domain/src/workflow.rs`

`parse_on_failure` takes any key, so a misspelled failure kind routes nothing and no check says so. The parser refuses a key that is neither a failure kind nor `*`.

### The forge token loader skips the organization layer
Paths: `crates/cli/src/main.rs`, `crates/engine/src/engine.rs`

`forge.token` is read from the machine and person layers only (`load_trusted_machine_person_config`), so an organization that sets it is ignored. It reads every trusted layer as the daemon does.

### A fallback whose name sorts first takes the default seat
Paths: `crates/domain/src/drift.rs`, `crates/engine/src/reach.rs`

The runner of a node that names none is the first runner by name. A fallback that `rebind` adds under a name that sorts first becomes that runner. The default runner is a declared choice, frozen with the run.

### The shared scripts skip Windows
Paths: `crates/tui/src/views/new_run.rs`, `crates/tui/src/views/model_picker.rs`, `crates/tui/src/views/run.rs`, `crates/desktop/tests/desktop_contract.rs`, `crates/testkit/Cargo.toml`

The terminal and Desktop run them on Unix only, because `yunta-testkit`, which reads them, depends on crates that build there alone. Both run them on every target they ship for.

### No second layer of the organization's policy exists
Paths: `crates/server/src/policy.rs`, `crates/domain/src/policy.rs`

Nothing calls `set_ceiling_policy`, so a policy has one layer and `OrgPolicy::clamp_lower` runs in tests alone. The method, its field and the clamp are deleted, unless a trusted layer comes to hold a ceiling.

### A crashed daemon leaves its processes and a panicked drive tells no one
Paths: `crates/sandbox/src/process.rs`, `crates/server/src/dispatch.rs`

`sweep_marked_processes` runs only when a launch ends, so those of a daemon that crashed keep running on macOS. A panic in `drive_detached` records nothing in the run's log. A daemon sweeps the marks it finds at start, and a panicked drive records the run's stop.

### A secret a document quotes is hidden in some answers only
Paths: `crates/server/src/dispatch.rs`, `crates/engine/src/projection.rs`

`run.thread`, `run.plan`, `run.changes` and `run.voice` replace the secrets the daemon knows. `decision.get` and `run.events` return a plan, a proof file or a diff as its author wrote it, so a secret quoted there reaches whoever may read the run. It is replaced once, when the document enters the log.

### `read.allow` under `read.mode: open` is dropped without a word
Paths: `crates/engine/src/exec_loop/confinement.rs`, `crates/providers/src/launch/resolve.rs`

The box ignores the entries in that mode and no check reports them. `yunta check --config` warns that they add nothing.

### An upstream proxy that does not parse reaches a command box
Paths: `crates/providers/src/launch/resolve.rs`, `crates/engine/src/exec_loop/confinement.rs`

`upstream_proxy_invalid` refuses a provider's launch, while a command box takes the raw `network.upstream_proxy` string. A command's launch refuses it too.

### The checks at the end of a called workflow fail as its call
Paths: `crates/domain/src/visits.rs`, `crates/engine/src/exec_loop/judge.rs`

The question names the call and not the checks that failed, and a retry after a judgment that cannot launch runs every step of the call again. Both end once the question opens at that end, as the run's own opens at `delivery`.

### A receipt can fail verification when the stored event format changes
Paths: `crates/domain/src/event.rs`, `crates/engine/src/projection.rs`

`verify_run_receipt` computes the log digest by serializing typed events again, so an event the current types write in another way changes the digest of a log nobody touched. It needs to keep the recorded form and still reject modified events. SQLite keeps the recorded text; PostgreSQL keeps JSONB, which orders the keys anew, so there the digest needs its own definition.

### A rule on a path holds only in the letters Git has
Paths: `crates/domain/src/path_pattern.rs`

A judge or a `permissions.paths.deny` written in other letters protects nothing, and where the disk opens the file all the same the judge runs. The check of the configuration says so once it looks for them in the tree.
