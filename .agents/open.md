# Open Work

### A command a worker runs reads no grant
Paths: `crates/worker/src/executor.rs`, `crates/domain/src/fold.rs`

Its box takes memory, processes and wall time from the workspace's configuration and the worker defaults, so a grant of `memory`, `processes` or `wall_time` raises the limit of a step the daemon runs and not of a command a worker runs. The worker box honors grants once the lease carries the run's grants for the node it runs.
