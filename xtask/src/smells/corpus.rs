//! Collecting the source files that the smell counters inspect via `walkdir`.

use std::path::{Path, PathBuf};

use walkdir::{DirEntry, WalkDir};

use super::read_corpus;
use super::shape::production_only;

/// Production source texts paired with their paths.
pub(super) struct Corpus {
    pub(super) prod: Vec<(PathBuf, String)>,
}

impl Corpus {
    pub(super) fn of(root: &Path) -> Result<Self, String> {
        let mut prod = Vec::new();
        for dir in crate_src_dirs(root)
            .into_iter()
            .chain(std::iter::once(root.join("xtask/src")))
        {
            for path in rs_files(&dir) {
                if !is_test_source(&path) {
                    let text = read_corpus(&path)?;
                    syn::parse_file(&text).map_err(|err| {
                        format!("cannot parse `{}` as Rust: {err}", path.display())
                    })?;
                    prod.push((path, production_only(&text)));
                }
            }
        }
        Ok(Self { prod })
    }
}

/// Direct entries of `dir`, sorted for determinism; empty if `dir` does not exist.
pub(super) fn entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = read
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    out.sort();
    out
}

/// Every `crates/<name>/src` directory in the workspace.
pub(super) fn crate_src_dirs(root: &Path) -> Vec<PathBuf> {
    entries(&root.join("crates"))
        .into_iter()
        .map(|crate_dir| crate_dir.join("src"))
        .filter(|src| src.is_dir())
        .collect()
}

fn is_not_skipped_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return true;
    }
    !matches!(
        entry.file_name().to_str(),
        Some("target" | ".git" | "node_modules")
    )
}

/// Recursively collects regular files under `dir` matching `keep`, skipping
/// `target/`, `.git/`, and `node_modules/`, sorted for determinism.
pub(super) fn walk_files(dir: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(is_not_skipped_dir)
        .flatten()
        .filter(|entry| entry.file_type().is_file() && keep(entry.path()))
        .map(DirEntry::into_path)
        .collect();
    out.sort();
    out
}

/// Every `.rs` file under `dir`, skipping `target/` and `.git/`.
pub(super) fn rs_files(dir: &Path) -> Vec<PathBuf> {
    walk_files(dir, |path| path.extension().is_some_and(|ext| ext == "rs"))
}

/// Whether `path` is a unit test module file (`tests.rs` or under `tests/`).
pub(super) fn is_test_source(path: &Path) -> bool {
    let shown = path.to_string_lossy().replace('\\', "/");
    shown.ends_with("/tests.rs") || shown.contains("/tests/")
}

/// Whether `path` is a binary or non-text asset.
pub(super) fn is_asset(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        matches!(
            ext.to_str(),
            Some("png" | "jpg" | "jpeg" | "gif" | "ico" | "woff" | "woff2" | "wasm" | "bundle")
        )
    })
}

/// Creates a scoped temporary directory populated with `files` for unit tests.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(super) fn scratch_tree(name: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix(&format!("yunta-smell-{name}-"))
        .tempdir()
        .unwrap();
    for (rel, content) in files {
        let full = dir.path().join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
    }
    dir
}
