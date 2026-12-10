//! Collecting the source files that the smell counters inspect.

use std::path::{Path, PathBuf};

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

/// Every `.rs` file under `dir`, skipping `target/` and `.git/`.
pub(super) fn rs_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_rs(dir, &mut out);
    out.sort();
    out
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    for path in entries(dir) {
        if path.is_dir() {
            if path.ends_with("target") || path.ends_with(".git") {
                continue;
            }
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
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

/// Creates a deterministic temporary directory populated with `files` for unit tests.
#[cfg(test)]
pub(super) fn scratch_tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("yunta-smell-{name}-{}-{seq}", std::process::id()));
    // best-effort: clean any leftover directory from an aborted prior run.
    let _ = std::fs::remove_dir_all(&root);
    for (rel, content) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
    }
    root
}
