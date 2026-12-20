# Open Work

- No event records how a launch was confined, so the `runs.confined` projection (`crates/store/src/sqlite.rs`, `crates/store/src/postgres/mod.rs`) keeps its default and the `confined_runs` metric counts every run as confined, also on a machine declaring `sandbox: external`. The metric becomes exact once each launch records its confinement in the log.
- No event records whether a session's gateway origin was literal or resolved by a host command, so remote `run.events`, `run.receipt`, and `run.verify` drop every session gateway origin (`crates/server/src/dispatch.rs`), literal ones included.
