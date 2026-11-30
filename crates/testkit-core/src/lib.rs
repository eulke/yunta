//! Test scaffolding for the crates that depend on `yunta-core` alone.
//!
//! `yunta-core` and `yunta-adapters` sit below the run harness — there is no
//! run, no storage and no engine at their level — so what their tests need to
//! make time, identity and a session request constant lives here, once, and
//! nothing that needs a run. `yunta-testkit` builds on it with everything a
//! whole run takes — a git repository, a bench, a pty, a binary runner.
//!
//! Its map: `adapter` is what a test of an adapter needs first; `arbitrary`
//! draws the logs a property holds over; `clock` and
//! `ids` are deterministic clocks and ids; `version` is the binary version a
//! test works at in process; `capture` is a writer a test reads
//! back; `log` writes a log by hand; `persisted` states what every persisted
//! document promises; `program` writes a program a test runs; `repo` asks git
//! directly; `stubs` are the scripted
//! CLIs that stand in for a real `codex` or `claude`; and `suite` holds a
//! crate whose tests build as one binary to building every test file.
//!
//! It is a dev-dependency only: nothing here ships in a published crate.

pub mod adapter;
pub mod arbitrary;
mod capture;
mod clock;
mod ids;
mod log;
pub mod persisted;
pub mod program;
pub mod repo;
pub mod stubs;
pub mod suite;
mod version;

pub use capture::Captured;
pub use clock::{fixed_now, AtClock, FixedClock, HostClock, RushingClock, FIXED_NOW};
pub use ids::SeqIdSource;
pub use log::Log;
pub use version::FIXED_VERSION;
pub use yunta_core::events::sample_payloads as all_kinds;
