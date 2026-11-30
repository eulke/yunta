//! Every test of `yunta-api`, built and linked as one binary. Each file
//! under `tests/` is a module here, so a test's name starts with its file's
//! name (`<file>::<test>`). Cargo's default, a binary per file, links the
//! crate and every dependency once for each file; `autotests = false` in
//! the crate's manifest turns it off.
//!
//! `bench_project` is what several files share: a file reaches it
//! with `use crate::bench_project;`.
//!
//! A new test file gets a `mod` line below. Cargo builds nothing else from
//! `tests/`, so a file without one never runs, and
//! `every_test_file_is_a_module_of_the_suite` fails until it has one.

mod bench_project;
mod following;
mod packs;
mod public_items;
mod pull_request;
mod run_page;
mod setup_pack;
mod waiting_questions;

/// Every file under `tests/` is a module of this binary.
#[test]
fn every_test_file_is_a_module_of_the_suite() {
    yunta_testkit_core::suite::assert_names_every_file(env!("CARGO_MANIFEST_DIR"));
}
