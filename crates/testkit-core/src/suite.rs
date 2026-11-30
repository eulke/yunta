//! A crate whose tests build as one binary: `tests/suite.rs` declares each
//! file under `tests/` as a module, and the crate's manifest sets
//! `autotests = false`, so Cargo builds nothing else from the directory.
//! A file the root leaves out compiles into nothing and its tests never
//! run; [`assert_names_every_file`] is the test that says so.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// The file under `tests/` every test of such a crate is a module of.
const ROOT: &str = "suite.rs";

/// The suite root of the crate at `manifest_dir` declares every module
/// `tests/` holds: each `<name>.rs`, and each directory with a `main.rs`
/// or a `mod.rs`. A directory with neither is reached from the file of its
/// name, or holds fixtures.
///
/// # Panics
///
/// When a module is left out, naming the lines to add; or when `tests/`
/// cannot be read.
#[allow(clippy::panic, clippy::expect_used)]
pub fn assert_names_every_file(manifest_dir: &str) {
    let tests = Path::new(manifest_dir).join("tests");
    let root = fs::read_to_string(tests.join(ROOT)).expect("the suite root reads");
    let declared: BTreeSet<&str> = root
        .lines()
        .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
        .collect();
    let mut missing: Vec<String> = fs::read_dir(&tests)
        .expect("`tests/` reads")
        .map(|entry| entry.expect("an entry of `tests/` reads").path())
        .filter_map(|path| {
            let name = path.file_stem()?.to_str()?.to_string();
            let declaration = if path.join("main.rs").is_file() {
                format!("#[path = \"{name}/main.rs\"]\nmod {name};")
            } else if path.join("mod.rs").is_file()
                || (path.extension()? == "rs" && path.file_name()? != ROOT)
            {
                format!("mod {name};")
            } else {
                return None;
            };
            (!declared.contains(name.as_str())).then_some(declaration)
        })
        .collect();
    missing.sort();
    assert!(
        missing.is_empty(),
        "`tests/{ROOT}` leaves out what `tests/` holds, so its tests never run; add:\n{}",
        missing.join("\n")
    );
}
