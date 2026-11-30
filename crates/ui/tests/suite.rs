//! Every test of `yunta-ui`, built and linked as one binary. Each file
//! under `tests/` is a module here, so a test's name starts with its file's
//! name (`<file>::<test>`). Cargo's default, a binary per file, links the
//! crate and every dependency once for each file; `autotests = false` in
//! the crate's manifest turns it off.
//!
//! `support` is what several files share: a file reaches it
//! with `use crate::support;`.
//!
//! A new test file gets a `mod` line below. Cargo builds nothing else from
//! `tests/`, so a file without one never runs, and
//! `every_test_file_is_a_module_of_the_suite` fails until it has one.

mod calling;
mod catalog;
mod chronicle;
mod dialogs;
mod doctor;
mod evidence;
mod field;
mod first_run;
mod followed;
mod frame;
mod holding;
mod in_place;
mod lead;
mod new_run;
mod no_terminal_in_the_interface;
mod over_the_field;
mod over_the_run;
mod packs;
mod palette;
mod performer;
mod room;
mod run_stage;
mod scenes;
mod scroll;
mod setup;
mod state;
mod stats_graph;
mod support;
mod upkeep_schema;

/// Every file under `tests/` is a module of this binary.
#[test]
fn every_test_file_is_a_module_of_the_suite() {
    yunta_testkit_core::suite::assert_names_every_file(env!("CARGO_MANIFEST_DIR"));
}
