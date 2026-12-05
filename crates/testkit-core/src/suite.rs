//! A crate whose tests build as one binary: `tests/suite.rs` declares each
//! file under `tests/` as a module, and the crate's manifest sets
//! `autotests = false`, so Cargo builds nothing else from the directory.
//! A file no test binary declares compiles into nothing and its tests never
//! run; [`assert_names_every_file`] is the test that says so. A binary the
//! crate keeps apart is a `[[test]]` its manifest declares by name, and what
//! that binary's root declares is built there.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The file under `tests/` every test of such a crate is a module of.
const ROOT: &str = "suite.rs";

/// Every module `tests/` holds, in the crate at `manifest_dir`, is built
/// into one of the crate's test binaries: it is the root of a `[[test]]`
/// the manifest declares, or that root declares it. A module is each
/// `<name>.rs`, and each directory with a `main.rs` or a `mod.rs`; a
/// directory with neither is reached from the file of its name, or holds
/// fixtures.
///
/// # Panics
///
/// When a module is left out, naming the lines to add; or when `tests/`, the
/// manifest or a test binary's root cannot be read.
#[allow(clippy::panic, clippy::expect_used)]
pub fn assert_names_every_file(manifest_dir: &str) {
    let crate_dir = Path::new(manifest_dir);
    let tests = crate_dir.join("tests");
    let built: BTreeSet<String> = test_roots(crate_dir)
        .iter()
        .flat_map(|root| {
            let text = fs::read_to_string(root).expect("a test binary's root reads");
            let stem = root.file_stem().and_then(|stem| stem.to_str());
            text.lines()
                .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
                .chain(stem)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    let mut missing: Vec<String> = fs::read_dir(&tests)
        .expect("`tests/` reads")
        .map(|entry| entry.expect("an entry of `tests/` reads").path())
        .filter_map(|path| {
            let name = path.file_stem()?.to_str()?.to_string();
            let declaration = if path.join("main.rs").is_file() {
                format!("#[path = \"{name}/main.rs\"]\nmod {name};")
            } else if path.join("mod.rs").is_file() || path.extension()? == "rs" {
                format!("mod {name};")
            } else {
                return None;
            };
            (!built.contains(&name)).then_some(declaration)
        })
        .collect();
    missing.sort();
    assert!(
        missing.is_empty(),
        "no test binary builds what `tests/` holds, so its tests never run; add to `tests/{ROOT}`, \
         or declare each a `[[test]]` of its own in the manifest:\n{}",
        missing.join("\n")
    );
}

/// The root file of each `[[test]]` the manifest in `crate_dir` declares: its
/// `path`, or `tests/<name>.rs` where it names none.
#[allow(clippy::expect_used)]
fn test_roots(crate_dir: &Path) -> Vec<PathBuf> {
    let manifest: toml::Table = fs::read_to_string(crate_dir.join("Cargo.toml"))
        .expect("the crate's manifest reads")
        .parse()
        .expect("the crate's manifest parses");
    manifest
        .get("test")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
        .filter_map(|target| {
            let path = target.get("path").and_then(toml::Value::as_str);
            let name = target.get("name").and_then(toml::Value::as_str);
            path.map(|path| crate_dir.join(path))
                .or_else(|| Some(crate_dir.join("tests").join(format!("{}.rs", name?))))
        })
        .collect()
}
