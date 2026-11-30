//! Every test of `yunta-tui` but the walks, built and linked as one binary.
//! Each other file under `tests/` is a module here, so a test's name starts
//! with its file's name (`<file>::<test>`). Cargo's default, a binary per
//! file, links the crate and every dependency once for each file;
//! `autotests = false` in the crate's manifest turns it off.
//!
//! `covered` is what several files share: a file reaches it with
//! `use crate::covered;`.
//!
//! The walks, `walk_never_set_up`, `walk_outside` and `walk_set_up`, are test
//! binaries of their own, declared beside this one in the manifest, with
//! `walked`, the helper only they declare.
//!
//! A new test file gets a `mod` line below, or a `[[test]]` of its own in the
//! manifest. Cargo builds nothing else from `tests/`, so a file with neither
//! never runs, and `every_test_file_is_a_module_of_the_suite` fails until it
//! has one.

mod covered;
mod manifest;
mod screens;

/// Every file under `tests/` is a module of this binary, or a test binary of
/// its own.
#[test]
fn every_test_file_is_a_module_of_the_suite() {
    yunta_testkit_core::suite::assert_names_every_file(env!("CARGO_MANIFEST_DIR"));
}
