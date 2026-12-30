//! Prose counters: English language, present tense, and clean-birth version words.

use std::path::{Path, PathBuf};

use super::corpus::{entries, is_asset, walk_files};
use super::read_corpus;
use super::shape::code_lines;

/// Whole words naming an earlier or newer incarnation of Yunta itself.
const VERSION_WORDS: &[&str] = &["v1", "v2", "legacy", "deprecated"];

/// Explicit line-level exemptions for `version_words` when referring to external
/// systems, API paths, or this check's own word list and tests. Each entry holds
/// `(path_substring, line_substring, reason)`.
const VERSION_WORD_EXEMPTIONS: &[(&str, &str, &str)] = &[
    (
        "xtask/src/smells/prose.rs",
        "VERSION_WORDS",
        "defines the checked word list",
    ),
    (
        "xtask/src/smells/prose.rs",
        "VERSION_WORD_EXEMPTIONS",
        "documents explicit external exemptions",
    ),
    (
        "xtask/src/smells/prose.rs",
        "planted_version_words",
        "planted-violation unit test for version_words",
    ),
    (
        "xtask/src/smells/prose.rs",
        "apiVersion: v1",
        "Kubernetes external manifest field",
    ),
    (
        "xtask/src/smells/prose.rs",
        "sandbox-exec",
        "Apple macOS manual page status for sandbox-exec",
    ),
    (
        "SECURITY.md",
        "sandbox-exec",
        "Apple macOS manual page status for sandbox-exec",
    ),
    (
        "crates/sandbox/",
        "sandbox-exec",
        "Apple macOS manual page status for sandbox-exec",
    ),
    (
        "crates/sandbox/",
        "apiVersion: v1",
        "Kubernetes external API schema version",
    ),
    (
        "crates/domain/src/cluster.rs",
        "apiVersion:",
        "Kubernetes external API schema version",
    ),
    (
        "crates/domain/src/cluster.rs",
        "api_version:",
        "Kubernetes external API schema version",
    ),
    ("crates/forge/", "/api/v1/", "external HTTP API route path"),
    (
        "crates/bridge-slack/src/authorization",
        "/oauth.v2.access",
        "Slack token exchange method",
    ),
    (
        "crates/bridge-slack/connector.json",
        "https://slack.com/oauth/v2/authorize",
        "Slack consent endpoint",
    ),
    (
        "crates/bridge-jira/",
        "/rest/api/",
        "Jira external REST API route path",
    ),
    (
        "crates/providers/src/acp.rs",
        "agent_client_protocol::v1",
        "external agent-client-protocol SDK module path",
    ),
    (
        "crates/providers/src/acp.rs",
        "ProtocolVersion::V1",
        "external ACP protocol version constant",
    ),
    (
        "crates/providers/src/acp.rs",
        ".v1()",
        "external agent-client-protocol SDK client builder",
    ),
    (
        "crates/engine/src/cluster.rs",
        "k8s_openapi::",
        "external Kubernetes k8s-openapi API version module path",
    ),
    (
        "crates/domain/src/config.rs",
        "CODEX_DEFAULT_GATEWAY_PATH",
        "OpenAI SDK external provider base URL suffix",
    ),
    (
        "crates/domain/src/",
        "us.anthropic.claude-",
        "Amazon Bedrock ID of a model",
    ),
    (
        "docs/guides/organizations.md",
        "us.anthropic.claude-",
        "Amazon Bedrock ID of a model",
    ),
    (
        "crates/providers/catalog/src/codex.rs",
        "api_base_url:",
        "OpenAI public API base URL",
    ),
    (
        "crates/engine/src/exec_loop/session.rs",
        "{gw_base}/v1",
        "OpenAI SDK external provider base URL suffix",
    ),
    (
        "crates/sandbox/src/proxy.rs",
        "/gateway/v1/messages",
        "Anthropic SDK external HTTP API route path",
    ),
    (
        "crates/server/",
        "/gateway/v1/",
        "Anthropic and OpenAI SDK external gateway HTTP API route path",
    ),
    (
        "crates/server/src/gateway.rs",
        "/v1/",
        "Anthropic and OpenAI external provider API route path",
    ),
    (
        "crates/providers/catalog/src/lib.rs",
        "/v1/",
        "Anthropic and OpenAI external provider API route path",
    ),
    (
        "docs/guides/",
        "/gateway/v1/",
        "Anthropic and OpenAI SDK external gateway HTTP API route path",
    ),
];

/// Counts whole-word occurrences of `v1`, `v2`, `legacy`, and `deprecated` across
/// code, docs, packs, and agent docs (respecting [`VERSION_WORD_EXEMPTIONS`]).
pub(super) fn version_words(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for path in version_corpus(root) {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let text = read_corpus(&path)?;
        for line in text.lines() {
            if is_version_exempt(&rel, line) {
                continue;
            }
            if contains_any_version_word(line) {
                total += 1;
            }
        }
    }
    Ok(total)
}

fn is_version_exempt(rel_path: &str, line: &str) -> bool {
    // Tests inside prose.rs test the version_words matcher directly.
    if rel_path == "xtask/src/smells/prose.rs" {
        return true;
    }
    // External Kubernetes manifest field or external HTTP API path.
    if line.contains("apiVersion: v1") || line.contains("sandbox-exec") {
        return true;
    }
    VERSION_WORD_EXEMPTIONS
        .iter()
        .any(|(path_part, text_part, _reason)| {
            rel_path.contains(path_part) && line.contains(text_part)
        })
}

pub(super) fn contains_any_version_word(line: &str) -> bool {
    let low = line.to_lowercase();
    VERSION_WORDS
        .iter()
        .any(|word| contains_whole_word(&low, word))
}

fn contains_whole_word(low: &str, word: &str) -> bool {
    let bytes = low.as_bytes();
    let mut from = 0;
    while let Some(rel) = low.get(from..).and_then(|s| s.find(word)) {
        let at = from + rel;
        let before = at.checked_sub(1).and_then(|i| bytes.get(i).copied());
        let after = bytes.get(at + word.len()).copied();
        let after2 = bytes.get(at + word.len() + 1).copied();
        let boundary = |c: Option<u8>| !c.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
        let is_semver = after == Some(b'.') && after2.is_some_and(|b| b.is_ascii_digit());
        if boundary(before) && boundary(after) && !is_semver {
            return true;
        }
        from = at + word.len();
    }
    false
}

fn version_corpus(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for name in [
        "README.md",
        "SECURITY.md",
        "CONTRIBUTING.md",
        "AGENTS.md",
        "Cargo.toml",
        "clippy.toml",
        "deny.toml",
    ] {
        let p = root.join(name);
        if p.is_file() {
            out.push(p);
        }
    }
    for dir in ["crates", "xtask", "docs", "packs"] {
        out.extend(walk_files(&root.join(dir), |path| !is_asset(path)));
    }
    out.extend(agent_docs(root));
    out.sort();
    out.dedup();
    out
}

/// Markers of a line that describes a later or earlier state rather than current behavior.
const TENSE_MARKERS: &[&str] = &["for now", "will be", "future ", "now built"];

/// Counts tense markers in Rust comments, markdown docs, and agent docs (plus dates
/// or "no longer" log phrasing in `.agents/`).
pub(super) fn tense_markers(root: &Path) -> Result<usize, String> {
    let agents = agent_docs(root);
    let mut total = 0usize;
    for path in tense_corpus(root) {
        let living = agents.contains(&path);
        let text = read_corpus(&path)?;
        for line in prose_lines(&path, &text) {
            let low = line.to_lowercase();
            let has_marker = TENSE_MARKERS.iter().any(|m| low.contains(m));
            if has_marker || (living && logs_a_change(&line)) {
                total += 1;
            }
        }
    }
    Ok(total)
}

fn tense_corpus(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in ["crates", "xtask"] {
        out.extend(walk_files(&root.join(dir), |path| {
            path.extension().is_some_and(|ext| ext == "rs")
        }));
    }
    out.extend(walk_files(&root.join("docs"), |path| {
        path.extension().is_some_and(|ext| ext == "md")
    }));
    out.extend(agent_docs(root));
    out.sort();
    out.dedup();
    out
}

fn agent_docs(root: &Path) -> Vec<PathBuf> {
    let map = root.join("AGENTS.md");
    let mut out: Vec<PathBuf> = map.is_file().then_some(map).into_iter().collect();
    let skills = root.join(".agents/skills");
    out.extend(walk_files(&root.join(".agents"), |path| {
        path.extension().is_some_and(|ext| ext == "md") && !path.starts_with(&skills)
    }));
    out
}

fn prose_lines(path: &Path, text: &str) -> Vec<String> {
    if !path.extension().is_some_and(|ext| ext == "rs") {
        return text.lines().map(str::to_string).collect();
    }
    text.lines()
        .zip(code_lines(text))
        .filter_map(|(line, code)| {
            let rest = line.get(code.trim_end().len()..)?.trim_start();
            rest.starts_with("//").then(|| rest.to_string())
        })
        .collect()
}

fn logs_a_change(line: &str) -> bool {
    let plain: String = line.split('`').step_by(2).collect();
    let low = plain.to_lowercase();
    (low.contains("no longer") && !low.contains("no longer than")) || names_a_date(&plain)
}

fn names_a_date(line: &str) -> bool {
    /// Length of an ISO calendar date (`YYYY-MM-DD`).
    const ISO_DATE_LEN: usize = 10;
    line.as_bytes().windows(ISO_DATE_LEN).any(|w| {
        let digits = |range: std::ops::Range<usize>| {
            w.get(range)
                .is_some_and(|d| d.iter().all(u8::is_ascii_digit))
        };
        digits(0..4)
            && w.get(4) == Some(&b'-')
            && digits(5..7)
            && w.get(7) == Some(&b'-')
            && digits(8..10)
    })
}

const SPANISH: &[&str] = &[
    "el", "la", "los", "las", "del", "de", "en", "y", "un", "que", "una", "para", "por", "con",
    "sin", "es", "son", "cuando", "donde", "porque", "pero", "sobre", "entre", "como", "cada",
    "este", "esta", "estos", "se", "lo", "al", "su", "sus", "nunca", "también", "más", "hay", "ya",
    "sólo", "solo", "puede", "debe",
];

const ENGLISH: &[&str] = &[
    "the", "of", "and", "to", "is", "that", "it", "for", "with", "as", "by", "this", "be", "are",
    "from", "or", "an", "which", "its", "when", "what", "not", "can", "has", "have", "was", "on",
    "in", "at", "if", "but", "into", "only", "each", "must", "does", "do", "never",
];

/// Counts lines of prose written in Spanish across markdown and Rust comments.
pub(super) fn spanish_prose_lines(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for path in spanish_corpus(root) {
        let text = read_corpus(&path)?;
        for line in prose_lines(&path, &text) {
            if reads_spanish(&line) {
                total += 1;
            }
        }
    }
    Ok(total)
}

fn spanish_corpus(root: &Path) -> Vec<PathBuf> {
    let markdown = |path: &Path| path.extension().is_some_and(|ext| ext == "md");
    let mut out: Vec<PathBuf> = entries(root)
        .into_iter()
        .filter(|path| path.is_file() && markdown(path))
        .collect();
    for dir in ["docs", "packs", "crates"] {
        out.extend(walk_files(&root.join(dir), markdown));
    }
    for dir in ["crates", "xtask"] {
        out.extend(walk_files(&root.join(dir), |path| {
            path.extension().is_some_and(|ext| ext == "rs")
        }));
    }
    out.extend(agent_docs(root));
    out.sort();
    out.dedup();
    out
}

fn reads_spanish(line: &str) -> bool {
    /// Minimum distinct Spanish stop-words on a line when English words also appear.
    const SPANISH_WITH_ENGLISH_FLOOR: usize = 3;
    /// Minimum distinct Spanish stop-words when accented or without English stop-words.
    const SPANISH_PURE_FLOOR: usize = 2;

    let low = line.to_lowercase();
    let words: Vec<&str> = low
        .split_whitespace()
        .map(|token| token.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect();
    let spanish: std::collections::BTreeSet<&str> = words
        .iter()
        .copied()
        .filter(|word| SPANISH.contains(word))
        .collect();
    let english = words.iter().any(|word| ENGLISH.contains(word));
    let accented = low.contains(['ñ', 'á', 'é', 'í', 'ó', 'ú', '¿', '¡']);
    spanish.len() >= SPANISH_WITH_ENGLISH_FLOOR
        || (spanish.len() >= SPANISH_PURE_FLOOR && (accented || !english))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smells::corpus::scratch_tree;

    #[test]
    fn planted_version_words_rejects_whole_words_and_allows_exemptions() {
        let root = scratch_tree(
            "version-words",
            &[
                ("crates/domain/src/lib.rs", "// old v1 parser\nlet x = 1;\n"),
                ("docs/concepts.md", "No legacy format exists.\n"),
                (
                    "SECURITY.md",
                    "Apple marks sandbox-exec deprecated in its man page.\n",
                ),
                (
                    "crates/sandbox/src/k8s.rs",
                    "const MANIFEST: &str = \"apiVersion: v1\";\n",
                ),
            ],
        );
        assert_eq!(version_words(root.path()).unwrap(), 2);
    }

    #[test]
    fn planted_spanish_and_tense_markers_fire() {
        let root = scratch_tree(
            "prose",
            &[
                (
                    "docs/guide.md",
                    "el run no relee el workflow para cada nodo\n",
                ),
                ("crates/a/src/lib.rs", "// this will be cleaned up\n"),
                (
                    ".agents/choices.md",
                    "Updated 2026-10-20 with no longer used flag.\n",
                ),
            ],
        );
        assert_eq!(spanish_prose_lines(root.path()).unwrap(), 1);
        assert_eq!(tense_markers(root.path()).unwrap(), 2);
    }
}
