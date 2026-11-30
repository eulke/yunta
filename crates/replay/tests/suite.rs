//! Every test of `yunta-replay`, built and linked as one binary. Each file
//! under `tests/` is a module here, so a test's name starts with its file's
//! name (`<file>::<test>`). Cargo's default, a binary per file, links the
//! crate and every dependency once for each file; `autotests = false` in
//! the crate's manifest turns it off.
//!
//! A new test file gets a `mod` line below. Cargo builds nothing else from
//! `tests/`, so a file without one never runs, and
//! `every_test_file_is_a_module_of_the_suite` fails until it has one.

mod chronicle;
mod frame;
mod layers;
mod live_derivation;
mod logs_from_runs;
mod properties;
mod pure;
mod receipt;
mod replay;
mod stats;
mod time_spent;
mod verification_effectiveness;

/// Every file under `tests/` is a module of this binary.
#[test]
fn every_test_file_is_a_module_of_the_suite() {
    yunta_testkit_core::suite::assert_names_every_file(env!("CARGO_MANIFEST_DIR"));
}
