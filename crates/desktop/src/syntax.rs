//! Tree-sitter syntax highlighter and unified/split diff alignment engine.
//!
//! Uses `tree-sitter` and `tree-sitter-highlight` with MIT-licensed grammars
//! (Rust, TypeScript/TSX, YAML, JSON, Python, Go, Bash, TOML) mapped 1:1 to
//! `surco_tokens::SyntaxPalette` roles.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::OnceLock;

use surco_tokens::Syntax;
use tree_sitter::Language;
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

/// Maximum source bytes highlighted in a single pass (`512 KiB`) so huge generated files stay responsive.
const MAX_HIGHLIGHT_BYTES: usize = 512 * 1024;

/// Maximum cached tree-sitter highlight results retained per UI thread (`64` buffers).
const MAX_HIGHLIGHT_CACHE_ENTRIES: usize = 64;

/// Maximum lines aligned by the LCS matrix before falling back to linear hunk diff (`1,200` lines).
const MAX_LCS_DIFF_LINES: usize = 1_200;

/// Canonical tree-sitter highlight capture names ordered to map 1:1 onto [`Syntax`] roles.
const HIGHLIGHT_NAMES: &[&str] = &[
    "attribute",
    "comment",
    "constant",
    "constant.builtin",
    "constructor",
    "embedded",
    "escape",
    "function",
    "function.builtin",
    "function.macro",
    "function.method",
    "keyword",
    "number",
    "operator",
    "property",
    "punctuation.bracket",
    "punctuation.delimiter",
    "string",
    "string.special",
    "tag",
    "type",
    "type.builtin",
    "variable",
    "variable.builtin",
    "variable.parameter",
];

/// Supported syntax highlighting languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanguageId {
    Rust,
    TypeScript,
    Tsx,
    Yaml,
    Json,
    Python,
    Go,
    Bash,
    Toml,
    Plain,
}

impl LanguageId {
    /// Detects the [`LanguageId`] for a repository file path from its extension or filename.
    #[must_use]
    pub fn from_path(path: &str) -> Self {
        let p = Path::new(path);
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("rs") => Self::Rust,
            Some("ts" | "mts" | "cts" | "js" | "mjs" | "cjs") => Self::TypeScript,
            Some("tsx" | "jsx") => Self::Tsx,
            Some("yaml" | "yml") => Self::Yaml,
            Some("json" | "jsonc") => Self::Json,
            Some("py" | "pyi") => Self::Python,
            Some("go") => Self::Go,
            Some("sh" | "bash" | "zsh") => Self::Bash,
            Some("toml") => Self::Toml,
            _ => {
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if name == "cargo.lock" || name == "rust-toolchain" {
                    Self::Toml
                } else if matches!(
                    name.as_str(),
                    "makefile" | "justfile" | ".bashrc" | ".zshrc"
                ) {
                    Self::Bash
                } else {
                    Self::Plain
                }
            }
        }
    }

    /// Short display label shown in editor and diff headers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::TypeScript => "TypeScript",
            Self::Tsx => "TSX",
            Self::Yaml => "YAML",
            Self::Json => "JSON",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::Bash => "Shell",
            Self::Toml => "TOML",
            Self::Plain => "Text",
        }
    }
}

/// One styled text run inside a syntax-highlighted source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxSpan {
    pub text: String,
    pub role: Option<Syntax>,
}

/// Maps a tree-sitter highlight capture index in [`HIGHLIGHT_NAMES`] onto a `surco_tokens::Syntax` role.
#[must_use]
pub fn highlight_index_to_syntax(idx: usize) -> Option<Syntax> {
    let name = HIGHLIGHT_NAMES.get(idx).copied()?;
    match name {
        "keyword" | "operator" => Some(Syntax::Keyword),
        "type" | "type.builtin" | "constructor" | "tag" => Some(Syntax::Type),
        "function" | "function.builtin" | "function.method" => Some(Syntax::Function),
        "function.macro" => Some(Syntax::Macro),
        "string" | "string.special" | "escape" => Some(Syntax::String),
        "number" | "constant" | "constant.builtin" => Some(Syntax::Number),
        "comment" => Some(Syntax::Comment),
        "attribute" | "property" => Some(Syntax::Attribute),
        _ => None,
    }
}

fn build_config(
    language: Language,
    name: &str,
    highlights: &str,
) -> Option<HighlightConfiguration> {
    let mut cfg = HighlightConfiguration::new(language, name, highlights, "", "").ok()?;
    cfg.configure(HIGHLIGHT_NAMES);
    Some(cfg)
}

fn config_for(lang: LanguageId) -> Option<&'static HighlightConfiguration> {
    static RUST: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
    static TS: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
    static TSX: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
    static YAML: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
    static JSON: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
    static PYTHON: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
    static GO: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
    static BASH: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
    static TOML: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();

    match lang {
        LanguageId::Rust => RUST
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_rust::LANGUAGE),
                    "rust",
                    tree_sitter_rust::HIGHLIGHTS_QUERY,
                )
            })
            .as_ref(),
        LanguageId::TypeScript => TS
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
                    "typescript",
                    tree_sitter_typescript::HIGHLIGHTS_QUERY,
                )
            })
            .as_ref(),
        LanguageId::Tsx => TSX
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_typescript::LANGUAGE_TSX),
                    "tsx",
                    tree_sitter_typescript::HIGHLIGHTS_QUERY,
                )
            })
            .as_ref(),
        LanguageId::Yaml => YAML
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_yaml::LANGUAGE),
                    "yaml",
                    tree_sitter_yaml::HIGHLIGHTS_QUERY,
                )
            })
            .as_ref(),
        LanguageId::Json => JSON
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_json::LANGUAGE),
                    "json",
                    tree_sitter_json::HIGHLIGHTS_QUERY,
                )
            })
            .as_ref(),
        LanguageId::Python => PYTHON
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_python::LANGUAGE),
                    "python",
                    tree_sitter_python::HIGHLIGHTS_QUERY,
                )
            })
            .as_ref(),
        LanguageId::Go => GO
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_go::LANGUAGE),
                    "go",
                    tree_sitter_go::HIGHLIGHTS_QUERY,
                )
            })
            .as_ref(),
        LanguageId::Bash => BASH
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_bash::LANGUAGE),
                    "bash",
                    tree_sitter_bash::HIGHLIGHT_QUERY,
                )
            })
            .as_ref(),
        LanguageId::Toml => TOML
            .get_or_init(|| {
                build_config(
                    Language::new(tree_sitter_toml_ng::LANGUAGE),
                    "toml",
                    tree_sitter_toml_ng::HIGHLIGHTS_QUERY,
                )
            })
            .as_ref(),
        LanguageId::Plain => None,
    }
}

/// Highlights `source` for `path`, returning one `Vec<SyntaxSpan>` per visual line.
#[must_use]
pub fn highlight_lines(path: &str, source: &str) -> Vec<Vec<SyntaxSpan>> {
    let lang = LanguageId::from_path(path);
    highlight_lines_for_language(lang, source)
}

/// Highlights `source` using an explicit [`LanguageId`], returning per-line styled runs.
///
/// Results are cached per UI thread keyed by `(lang, content_hash, byte_len)` so 120Hz
/// hover, pan, and zoom frames never re-parse unchanged buffers.
#[must_use]
pub fn highlight_lines_for_language(lang: LanguageId, source: &str) -> Vec<Vec<SyntaxSpan>> {
    if source.is_empty() {
        return vec![Vec::new()];
    }
    type HighlightCacheEntry = ((LanguageId, u64, usize), Vec<Vec<SyntaxSpan>>);

    let cache_key = (lang, hash_source(source), source.len());
    thread_local! {
        static CACHE: RefCell<Vec<HighlightCacheEntry>> = const { RefCell::new(Vec::new()) };
    }
    if let Some(hit) = CACHE.with(|c| {
        c.borrow()
            .iter()
            .find(|(k, _)| *k == cache_key)
            .map(|(_, v)| v.clone())
    }) {
        return hit;
    }

    let Some(cfg) = config_for(lang).filter(|_| source.len() <= MAX_HIGHLIGHT_BYTES) else {
        return plain_lines(source);
    };

    let mut highlighter = Highlighter::new();
    let Ok(events) = highlighter.highlight(cfg, source.as_bytes(), None, |_| None) else {
        return plain_lines(source);
    };

    let mut lines: Vec<Vec<SyntaxSpan>> = vec![Vec::new()];
    let mut role_stack: Vec<Option<Syntax>> = Vec::new();

    for event in events {
        match event {
            Ok(HighlightEvent::HighlightStart(h)) => {
                role_stack.push(highlight_index_to_syntax(h.0));
            }
            Ok(HighlightEvent::HighlightEnd) => {
                role_stack.pop();
            }
            Ok(HighlightEvent::Source { start, end }) => {
                let Some(chunk) = source.get(start..end) else {
                    continue;
                };
                let active_role = role_stack.iter().rev().copied().flatten().next();
                push_chunk_by_lines(&mut lines, chunk, active_role);
            }
            Err(_) => return plain_lines(source),
        }
    }

    if source.ends_with('\n') && lines.len() > 1 && lines.last().is_some_and(Vec::is_empty) {
        lines.pop();
    }
    CACHE.with(|c| {
        let mut guard = c.borrow_mut();
        if guard.len() >= MAX_HIGHLIGHT_CACHE_ENTRIES {
            guard.remove(0);
        }
        guard.push((cache_key, lines.clone()));
    });
    lines
}

fn hash_source(source: &str) -> u64 {
    let mut h = DefaultHasher::new();
    source.hash(&mut h);
    h.finish()
}

fn plain_lines(source: &str) -> Vec<Vec<SyntaxSpan>> {
    source
        .lines()
        .map(|line| {
            if line.is_empty() {
                Vec::new()
            } else {
                vec![SyntaxSpan {
                    text: line.to_string(),
                    role: None,
                }]
            }
        })
        .collect()
}

fn push_chunk_by_lines(lines: &mut Vec<Vec<SyntaxSpan>>, chunk: &str, role: Option<Syntax>) {
    let mut first = true;
    for part in chunk.split('\n') {
        if !first {
            lines.push(Vec::new());
        }
        first = false;
        let clean = part.strip_suffix('\r').unwrap_or(part);
        if clean.is_empty() {
            continue;
        }
        if let Some(current_line) = lines.last_mut() {
            if let Some(last_span) = current_line.last_mut().filter(|s| s.role == role) {
                last_span.text.push_str(clean);
            } else {
                current_line.push(SyntaxSpan {
                    text: clean.to_string(),
                    role,
                });
            }
        }
    }
}

/// Kind of row in a unified or split code diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
    HunkHeader,
}

/// One virtualizable row in a unified diff buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRow {
    pub kind: DiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub raw_text: String,
    pub spans: Vec<SyntaxSpan>,
}

/// One paired cell in a side-by-side split diff row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitDiffCell {
    pub kind: DiffLineKind,
    pub line_no: Option<usize>,
    pub raw_text: String,
    pub spans: Vec<SyntaxSpan>,
}

/// One virtualizable row in a side-by-side split diff buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitDiffRow {
    pub left: Option<SplitDiffCell>,
    pub right: Option<SplitDiffCell>,
    pub header: Option<String>,
}

/// Converts protocol `diff_files` `(line_no, line_text)` entries into syntax-highlighted [`DiffRow`]s.
///
/// Automatically distinguishes unified-diff streams (containing `@@` hunk headers) from raw
/// daemon `(target_line_no, source_line)` streams so raw lines beginning with `-` or `+`
/// (such as YAML lists, Markdown bullets, or SQL comments) are preserved verbatim.
#[must_use]
pub fn build_diff_rows_from_decision_lines(
    path: &str,
    entries: &[(usize, String)],
) -> Vec<DiffRow> {
    let lang = LanguageId::from_path(path);
    let mut cleaned_code = String::new();
    let mut meta: Vec<(DiffLineKind, Option<usize>, Option<usize>, String)> =
        Vec::with_capacity(entries.len());

    let looks_unified = entries.iter().any(|(_, raw)| raw.starts_with("@@"));

    if !looks_unified {
        for (line_no, raw) in entries {
            let n = Some(*line_no);
            meta.push((DiffLineKind::Context, n, n, raw.clone()));
            cleaned_code.push_str(raw);
            cleaned_code.push('\n');
        }
    } else {
        let mut old_cursor = 1usize;
        let mut new_cursor = 1usize;

        for (line_no, raw) in entries {
            if raw.starts_with("@@") {
                if let Some((o, n)) = parse_hunk_header_starts(raw) {
                    old_cursor = o;
                    new_cursor = n;
                }
                meta.push((DiffLineKind::HunkHeader, None, None, raw.clone()));
                cleaned_code.push('\n');
            } else if let Some(rest) = raw.strip_prefix('+') {
                let n = if *line_no > 0 { *line_no } else { new_cursor };
                new_cursor = n.saturating_add(1);
                meta.push((DiffLineKind::Added, None, Some(n), rest.to_string()));
                cleaned_code.push_str(rest);
                cleaned_code.push('\n');
            } else if let Some(rest) = raw.strip_prefix('-') {
                let o = if *line_no > 0 { *line_no } else { old_cursor };
                old_cursor = o.saturating_add(1);
                meta.push((DiffLineKind::Removed, Some(o), None, rest.to_string()));
                cleaned_code.push_str(rest);
                cleaned_code.push('\n');
            } else {
                let rest = raw.strip_prefix(' ').unwrap_or(raw);
                let n = if *line_no > 0 { *line_no } else { new_cursor };
                let o = old_cursor;
                old_cursor = o.saturating_add(1);
                new_cursor = n.saturating_add(1);
                meta.push((DiffLineKind::Context, Some(o), Some(n), rest.to_string()));
                cleaned_code.push_str(rest);
                cleaned_code.push('\n');
            }
        }
    }

    let highlighted = highlight_lines_for_language(lang, &cleaned_code);
    meta.into_iter()
        .enumerate()
        .map(|(idx, (kind, old_line, new_line, raw_text))| {
            let spans = if kind == DiffLineKind::HunkHeader {
                vec![SyntaxSpan {
                    text: raw_text.clone(),
                    role: Some(Syntax::Comment),
                }]
            } else {
                highlighted.get(idx).cloned().unwrap_or_else(|| {
                    vec![SyntaxSpan {
                        text: raw_text.clone(),
                        role: None,
                    }]
                })
            };
            DiffRow {
                kind,
                old_line,
                new_line,
                raw_text,
                spans,
            }
        })
        .collect()
}

/// Computes a syntax-highlighted unified diff between `before` and `after` strings (used for
/// live YAML / config diff previews and local edits).
#[must_use]
pub fn build_unified_diff(path: &str, before: &str, after: &str) -> Vec<DiffRow> {
    let lang = LanguageId::from_path(path);
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let old_hl = highlight_lines_for_language(lang, before);
    let new_hl = highlight_lines_for_language(lang, after);

    if old_lines.len().saturating_add(new_lines.len()) > MAX_LCS_DIFF_LINES {
        return linear_diff_rows(&old_lines, &new_lines, &old_hl, &new_hl);
    }

    let m = old_lines.len();
    let n = new_lines.len();
    let stride = n + 1;
    let mut dp = vec![0u32; (m + 1).saturating_mul(stride)];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            let same = old_lines.get(i) == new_lines.get(j);
            let val = if same {
                dp.get((i + 1) * stride + (j + 1))
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1)
            } else {
                let down = dp.get((i + 1) * stride + j).copied().unwrap_or(0);
                let right = dp.get(i * stride + (j + 1)).copied().unwrap_or(0);
                down.max(right)
            };
            if let Some(cell) = dp.get_mut(i * stride + j) {
                *cell = val;
            }
        }
    }

    let mut rows = Vec::new();
    let mut i = 0usize;
    let mut j = 0usize;
    while i < m && j < n {
        if old_lines.get(i) == new_lines.get(j) {
            let raw = old_lines.get(i).copied().unwrap_or("").to_string();
            let spans = new_hl.get(j).cloned().unwrap_or_default();
            rows.push(DiffRow {
                kind: DiffLineKind::Context,
                old_line: Some(i + 1),
                new_line: Some(j + 1),
                raw_text: raw,
                spans,
            });
            i += 1;
            j += 1;
        } else {
            let down = dp.get((i + 1) * stride + j).copied().unwrap_or(0);
            let right = dp.get(i * stride + (j + 1)).copied().unwrap_or(0);
            if down >= right {
                let raw = old_lines.get(i).copied().unwrap_or("").to_string();
                let spans = old_hl.get(i).cloned().unwrap_or_default();
                rows.push(DiffRow {
                    kind: DiffLineKind::Removed,
                    old_line: Some(i + 1),
                    new_line: None,
                    raw_text: raw,
                    spans,
                });
                i += 1;
            } else {
                let raw = new_lines.get(j).copied().unwrap_or("").to_string();
                let spans = new_hl.get(j).cloned().unwrap_or_default();
                rows.push(DiffRow {
                    kind: DiffLineKind::Added,
                    old_line: None,
                    new_line: Some(j + 1),
                    raw_text: raw,
                    spans,
                });
                j += 1;
            }
        }
    }
    while i < m {
        let raw = old_lines.get(i).copied().unwrap_or("").to_string();
        let spans = old_hl.get(i).cloned().unwrap_or_default();
        rows.push(DiffRow {
            kind: DiffLineKind::Removed,
            old_line: Some(i + 1),
            new_line: None,
            raw_text: raw,
            spans,
        });
        i += 1;
    }
    while j < n {
        let raw = new_lines.get(j).copied().unwrap_or("").to_string();
        let spans = new_hl.get(j).cloned().unwrap_or_default();
        rows.push(DiffRow {
            kind: DiffLineKind::Added,
            old_line: None,
            new_line: Some(j + 1),
            raw_text: raw,
            spans,
        });
        j += 1;
    }
    rows
}

fn linear_diff_rows(
    old_lines: &[&str],
    new_lines: &[&str],
    old_hl: &[Vec<SyntaxSpan>],
    new_hl: &[Vec<SyntaxSpan>],
) -> Vec<DiffRow> {
    let max_len = old_lines.len().max(new_lines.len());
    let mut rows = Vec::with_capacity(max_len);
    for idx in 0..max_len {
        match (old_lines.get(idx), new_lines.get(idx)) {
            (Some(a), Some(b)) if a == b => rows.push(DiffRow {
                kind: DiffLineKind::Context,
                old_line: Some(idx + 1),
                new_line: Some(idx + 1),
                raw_text: (*b).to_string(),
                spans: new_hl.get(idx).cloned().unwrap_or_default(),
            }),
            (Some(a), Some(b)) => {
                rows.push(DiffRow {
                    kind: DiffLineKind::Removed,
                    old_line: Some(idx + 1),
                    new_line: None,
                    raw_text: (*a).to_string(),
                    spans: old_hl.get(idx).cloned().unwrap_or_default(),
                });
                rows.push(DiffRow {
                    kind: DiffLineKind::Added,
                    old_line: None,
                    new_line: Some(idx + 1),
                    raw_text: (*b).to_string(),
                    spans: new_hl.get(idx).cloned().unwrap_or_default(),
                });
            }
            (Some(a), None) => rows.push(DiffRow {
                kind: DiffLineKind::Removed,
                old_line: Some(idx + 1),
                new_line: None,
                raw_text: (*a).to_string(),
                spans: old_hl.get(idx).cloned().unwrap_or_default(),
            }),
            (None, Some(b)) => rows.push(DiffRow {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(idx + 1),
                raw_text: (*b).to_string(),
                spans: new_hl.get(idx).cloned().unwrap_or_default(),
            }),
            (None, None) => {}
        }
    }
    rows
}

/// Converts unified [`DiffRow`]s into paired side-by-side [`SplitDiffRow`]s, aligning adjacent
/// removed/added blocks onto matching horizontal rows.
#[must_use]
pub fn to_split_rows(rows: &[DiffRow]) -> Vec<SplitDiffRow> {
    let mut out = Vec::with_capacity(rows.len());
    let mut idx = 0usize;
    while idx < rows.len() {
        let Some(row) = rows.get(idx) else {
            break;
        };
        match row.kind {
            DiffLineKind::HunkHeader => {
                out.push(SplitDiffRow {
                    left: None,
                    right: None,
                    header: Some(row.raw_text.clone()),
                });
                idx += 1;
            }
            DiffLineKind::Context => {
                out.push(SplitDiffRow {
                    left: Some(SplitDiffCell {
                        kind: DiffLineKind::Context,
                        line_no: row.old_line,
                        raw_text: row.raw_text.clone(),
                        spans: row.spans.clone(),
                    }),
                    right: Some(SplitDiffCell {
                        kind: DiffLineKind::Context,
                        line_no: row.new_line,
                        raw_text: row.raw_text.clone(),
                        spans: row.spans.clone(),
                    }),
                    header: None,
                });
                idx += 1;
            }
            DiffLineKind::Removed | DiffLineKind::Added => {
                let mut removed = Vec::new();
                let mut added = Vec::new();
                while let Some(cur) = rows.get(idx) {
                    match cur.kind {
                        DiffLineKind::Removed => {
                            removed.push(SplitDiffCell {
                                kind: DiffLineKind::Removed,
                                line_no: cur.old_line,
                                raw_text: cur.raw_text.clone(),
                                spans: cur.spans.clone(),
                            });
                            idx += 1;
                        }
                        DiffLineKind::Added => {
                            added.push(SplitDiffCell {
                                kind: DiffLineKind::Added,
                                line_no: cur.new_line,
                                raw_text: cur.raw_text.clone(),
                                spans: cur.spans.clone(),
                            });
                            idx += 1;
                        }
                        _ => break,
                    }
                }
                let pairs = removed.len().max(added.len());
                for p in 0..pairs {
                    out.push(SplitDiffRow {
                        left: removed.get(p).cloned(),
                        right: added.get(p).cloned(),
                        header: None,
                    });
                }
            }
        }
    }
    out
}

fn parse_hunk_header_starts(header: &str) -> Option<(usize, usize)> {
    let mut old_start = None;
    let mut new_start = None;
    for token in header.split_whitespace() {
        if let Some(rest) = token.strip_prefix('-') {
            let num = rest.split(',').next()?;
            old_start = num.parse::<usize>().ok();
        } else if let Some(rest) = token.strip_prefix('+') {
            let num = rest.split(',').next()?;
            new_start = num.parse::<usize>().ok();
        }
    }
    Some((old_start?, new_start?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_sitter_highlights_all_eight_languages_to_surco_syntax_roles() {
        let samples = [
            (
                "src/lib.rs",
                "pub fn retry(n: u32) -> u32 { /* ok */ n + 1 }",
            ),
            ("web/app.ts", "export const cap: number = 30; // sec"),
            (
                "web/view.tsx",
                "export function Badge() { return <span />; }",
            ),
            ("wf.yaml", "# comment\nname: impl\nnodes:\n  plan: {}"),
            ("cfg.json", "{\"retries\": 3, \"enabled\": true}"),
            ("run.py", "def backoff(n):\n    return \"ok\"\n"),
            ("srv.go", "package main\nfunc main() { _ = 42 }\n"),
            ("build.sh", "#!/bin/sh\necho \"hello\"\n"),
            ("Cargo.toml", "[package]\nname = \"yunta\"\n"),
        ];

        for (path, src) in samples {
            let lines = highlight_lines(path, src);
            assert!(!lines.is_empty(), "expected highlighted lines for {path}");
            let has_role = lines
                .iter()
                .flat_map(|l| l.iter())
                .any(|s| s.role.is_some());
            assert!(
                has_role,
                "expected at least one surco Syntax role for {path}"
            );
        }
    }

    #[test]
    fn unified_and_split_diff_align_removed_and_added_hunks() {
        let before = "fn cap() -> u64 {\n    60\n}\n";
        let after = "fn cap() -> u64 {\n    // bounded\n    30\n}\n";
        let unified = build_unified_diff("src/retry.rs", before, after);
        assert!(unified.iter().any(|r| r.kind == DiffLineKind::Removed));
        assert!(unified.iter().any(|r| r.kind == DiffLineKind::Added));

        let split = to_split_rows(&unified);
        let paired = split.iter().any(|row| {
            row.left
                .as_ref()
                .is_some_and(|c| c.kind == DiffLineKind::Removed)
                && row
                    .right
                    .as_ref()
                    .is_some_and(|c| c.kind == DiffLineKind::Added)
        });
        assert!(paired, "adjacent remove/add block should pair side-by-side");
    }
}
