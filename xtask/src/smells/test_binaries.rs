//! The counter over how a crate's tests build. Cargo makes each file under
//! `tests/` a binary of its own unless the crate's manifest sets
//! `autotests = false`, and each such binary compiles its own copy of the
//! generic code it uses and links the crate and every dependency again. A
//! crate's tests build as one binary, `tests/suite.rs`, each file a module of
//! it; a binary kept apart is a `[[test]]` its manifest declares by name.

use std::path::Path;

use super::corpus::entries;
use super::read_corpus;

/// A test file Cargo builds as a binary of its own because its crate's
/// manifest leaves `autotests` on: each `tests/<file>.rs` and
/// `tests/<dir>/main.rs` of such a crate, under `crates/` or in `xtask`.
pub(super) fn count_test_binary_per_file(root: &Path) -> usize {
    entries(&root.join("crates"))
        .into_iter()
        .chain([root.join("xtask")])
        .filter(|krate| krate.join("Cargo.toml").is_file())
        .filter(|krate| {
            !read_corpus(&krate.join("Cargo.toml"))
                .lines()
                .any(|line| line.trim() == "autotests = false")
        })
        .map(|krate| {
            entries(&krate.join("tests"))
                .iter()
                .filter(|path| {
                    (path.is_file() && path.extension().is_some_and(|ext| ext == "rs"))
                        || path.join("main.rs").is_file()
                })
                .count()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smells::corpus::scratch_tree;

    #[test]
    fn each_test_file_cargo_finds_counts_and_a_crate_that_declares_its_suite_counts_none() {
        let root = scratch_tree(
            "test-binaries",
            &[
                ("crates/found/Cargo.toml", "[package]\nname = \"found\"\n"),
                ("crates/found/tests/one.rs", "#[test]\nfn one() {}\n"),
                ("crates/found/tests/two/main.rs", "#[test]\nfn two() {}\n"),
                ("crates/found/tests/shared/mod.rs", "pub fn shared() {}\n"),
                ("crates/found/tests/fixtures/log.jsonl", "{}\n"),
                (
                    "crates/declared/Cargo.toml",
                    "[package]\nname = \"declared\"\nautotests = false\n\n\
                     [[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n",
                ),
                ("crates/declared/tests/suite.rs", "mod three;\n"),
                ("crates/declared/tests/three.rs", "#[test]\nfn three() {}\n"),
                (
                    "crates/untested/Cargo.toml",
                    "[package]\nname = \"untested\"\n",
                ),
                ("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n"),
                ("xtask/tests/four.rs", "#[test]\nfn four() {}\n"),
            ],
        );
        // `one`, `two` and xtask's `four` are each a binary Cargo found; a
        // helper and fixtures are none, and a crate that turns discovery off
        // builds what its manifest declares.
        assert_eq!(count_test_binary_per_file(&root), 3);
    }
}
