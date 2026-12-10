//! Counts lines of code, YAML, or CI that cite documentation by decision id,
//! section sign, or doc filename instead of stating behavior and reason directly.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use super::corpus::{entries, is_asset};
use super::read_corpus;

/// Files whose own subject is checking documentation references or agent docs.
const EXEMPT: &[&str] = &[
    "xtask/src/docs.rs",
    "xtask/src/docs/",
    "xtask/src/smells/references.rs",
    "xtask/src/smells/prose.rs",
];

const AGENT_DOCS: &str =
    r"\.agents/(README|architecture|choices|open|traps)\.md|\b(choices|open|traps)\.md\b";

fn fixed() -> Result<&'static Regex, String> {
    static FIXED: OnceLock<Result<Regex, String>> = OnceLock::new();
    FIXED
        .get_or_init(|| {
            Regex::new(r"\bD[0-9]{1,3}\b|§|\bADRs?\b|\bRFC-[0-9]{4}\b|\bM[0-9]{2}\b|\bA-[0-9]{1,2}\b|\bI[0-9]{1,2}\b|\bP[0-9]{1,2}\b|docs/design")
                .map_err(|e| format!("invalid doc_reference regex: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn agent_docs_re() -> Result<&'static Regex, String> {
    static AGENTS: OnceLock<Result<Regex, String>> = OnceLock::new();
    AGENTS
        .get_or_init(|| {
            Regex::new(AGENT_DOCS).map_err(|e| format!("invalid agent docs regex: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Whether `line` names an agent doc by filename.
pub(crate) fn names_an_agent_doc(line: &str) -> bool {
    agent_docs_re().is_ok_and(|re| re.is_match(line))
}

/// Whether `line` cites a document by fixed pattern, agent doc name, or filename under `docs/`.
pub(super) fn names_a_document(line: &str, names: &[String]) -> Result<bool, String> {
    Ok(fixed()?.is_match(line)
        || agent_docs_re()?.is_match(line)
        || names.iter().any(|name| line.contains(name.as_str())))
}

/// Counts code, YAML, and CI lines citing documentation outside exempt files.
pub(super) fn count_doc_references(root: &Path) -> Result<usize, String> {
    let names = document_names(&root.join("docs"));
    let mut total = 0usize;
    for path in code_files(root) {
        if exempt(&path) {
            continue;
        }
        let text = read_corpus(&path)?;
        for line in text.lines() {
            if names_a_document(line, &names)? {
                total += 1;
            }
        }
    }
    Ok(total)
}

fn code_files(root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = ["crates", "packs", "xtask", "scripts"]
        .iter()
        .flat_map(|dir| every_file(&root.join(dir)))
        .collect();
    files.extend(
        every_file(&root.join(".github"))
            .into_iter()
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext == "yml" || ext == "yaml")
            }),
    );
    for name in [
        "Cargo.toml",
        "deny.toml",
        "clippy.toml",
        "rust-toolchain.toml",
        ".cargo/config.toml",
    ] {
        let p = root.join(name);
        if p.is_file() {
            files.push(p);
        }
    }
    files
        .into_iter()
        .filter(|path| !is_asset(path))
        .filter(|path| {
            let inside = path.strip_prefix(root).unwrap_or(path);
            !inside.components().any(|part| part.as_os_str() == "target")
        })
        .collect()
}

fn exempt(path: &Path) -> bool {
    let shown = path.to_string_lossy().replace('\\', "/");
    EXEMPT.iter().any(|marker| match marker.strip_suffix('/') {
        Some(dir) => shown.contains(&format!("{dir}/")),
        None => shown.ends_with(marker),
    })
}

fn document_names(docs: &Path) -> Vec<String> {
    every_file(docs)
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .filter_map(|path| path.file_name()?.to_str().map(str::to_string))
        .filter(|name| name != "README.md" && name != "index.md")
        .collect()
}

fn every_file(dir: &Path) -> Vec<PathBuf> {
    entries(dir)
        .into_iter()
        .flat_map(|path| {
            if path.is_dir() {
                every_file(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smells::corpus::scratch_tree;

    #[test]
    fn planted_doc_reference_catches_ids_sections_and_doc_names() {
        let root = scratch_tree(
            "doc-ref",
            &[
                ("docs/concepts.md", "# Concepts\n"),
                ("crates/a/src/lib.rs", "// See D12 and §4 and concepts.md\n"),
                (
                    "crates/b/src/lib.rs",
                    "// Retries once on transient error.\n",
                ),
            ],
        );
        assert_eq!(count_doc_references(&root).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
