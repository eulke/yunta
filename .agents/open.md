# Open Work

### A command a worker runs reads no grant
Paths: `crates/worker/src/executor.rs`, `crates/domain/src/fold.rs`

Its box takes memory, processes and wall time from the workspace's configuration and the worker defaults, so a grant of `memory`, `processes` or `wall_time` raises the limit of a step the daemon runs and not of a command a worker runs. The worker box honors grants once the lease carries the run's grants for the node it runs.

### Runs the daemon starts itself skip the launch report
Paths: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`

A schedule (`start_scheduled_run_with_reserved_id`), a merge-queue repair and an initiative stage reach `start_run_internal`, which builds no launch report, so a provider that cannot launch fails the first step instead of refusing the start, and a base that does not resolve starts at a zero commit. An ingested work item builds none either, though it refuses a base that does not resolve. They take the report a person's start takes once one start path serves all of them.

### A start reads its files again after its launch report passes
Paths: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`

`run.start` builds the launch report and `admit_run` then loads the configuration and the workflow again, so a file edited between the two is judged by the start's own checks alone: a fault only the launch check sees fails its node with `launch_refused` when it launches, instead of refusing the start. One read decides a start once the report and the admission take the same loaded configuration and workflow.

### A retried start key lives only in memory
Paths: `crates/engine/src/engine.rs`

The `idempotency` map starts empty with each daemon, so a key retried after a restart starts a second run. The key outlives the daemon once a store keeps it with its run.

### Quota, credential and rate-limit causes come from the CLI's text
Paths: `crates/providers/src/port.rs`, `crates/domain/src/event.rs`

`classify_provider_error` reads those causes from the words of the CLI's error, and `SessionFailureCause::RefusedModel` and `ContextExhausted` have no producer. Each cause comes from the CLI's structured protocol once its driver reads one; the variants no driver produces are deleted.

### `ProxyConfig::private_hosts` is always empty
Paths: `crates/sandbox/src/proxy.rs`, `crates/engine/src/exec_loop/confinement.rs`

The session proxy builds it empty, and private gateways pass as pinned endpoints instead. The field and its branch are deleted, with the proxy tests that fill it.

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
Paths: `crates/domain/src/drift.rs`, `crates/engine/src/launch_check.rs`

The runner of a node that names none is the first runner by name. A fallback that `rebind` adds under a name that sorts first becomes that runner. The default runner is a declared choice, frozen with the run.

### Screens offer different answers
Paths: `crates/tui/src/state.rs`, `crates/bridge-slack/src/lib.rs`, `web/src/features/work/WorkPage.tsx`

A grant outside a decision takes any cap in the CLI and the web app, only the token budget in the terminal UI, and nothing in the desktop app. Gate answers are offered in the terminal UI only, and the ask toggle in the web app only. A bridge's answer to a decision does not say what `rebind` or `grant` applied. Every screen offers the same answers and reports what the engine applied.

### The start-form script skips two paths
Paths: `crates/tui/src/views/start_form.rs`, `crates/desktop/tests/desktop_contract.rs`

The terminal UI runs the script on Unix only, and the desktop driver reads `start_form_lines` and calls `switch_daemon` instead of pressing what a person presses. Both drive the form the way a person does on every target.

### A crashed daemon leaves its processes and a panicked drive tells no one
Paths: `crates/sandbox/src/process.rs`, `crates/server/src/dispatch.rs`

`sweep_marked_processes` runs only when a launch ends, so the processes of a daemon that crashed keep running on macOS. A panic in `drive_detached` records nothing in the run's log. A daemon sweeps the marks it finds at start, and a panicked drive records the run's stop.

### `read.allow` under `read.mode: open` is dropped without a word
Paths: `crates/engine/src/exec_loop/confinement.rs`, `crates/providers/src/launch/resolve.rs`

The box ignores the entries in that mode and no check reports them. `yunta check --config` warns that they add nothing.

### An upstream proxy that does not parse reaches a command box
Paths: `crates/providers/src/launch/resolve.rs`, `crates/engine/src/exec_loop/confinement.rs`

`upstream_proxy_invalid` refuses a provider's launch, while a command box takes the raw `network.upstream_proxy` string. A command's launch refuses it too.

### A receipt can fail verification when the stored event format changes
Paths: `crates/domain/src/event.rs`, `crates/engine/src/projection.rs`

`verify_run_receipt` computes the log digest by serializing typed events again. A stored `RunCreated` with the full project configuration can read back with a narrower `RunConfig`. A practice log reproduces the mismatch even though its original event prefix matches the receipt. Verification needs to preserve the recorded representation and still reject modified events.
