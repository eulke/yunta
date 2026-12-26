//! Plan review and decision rendering on top of pure [`surco_core::Document`]
//! blocks, proof-file helper folding, exact task finding matching, and shared
//! confirmation prose formatters.
//!
//! Keeps 1-based line numbers and item numbers identical in terminal cells and
//! Markdown, folds helper functions in proof files (Rust, Go, JS/TS, Python)
//! while preserving original file line numbers after every fold, opens any
//! folded helper covered by a note, and extends the code cut of a long task
//! change past any line referenced by a note.

use std::collections::{BTreeMap, BTreeSet};

use surco_core::{Block, CodeLine, CodeLineRole, Document, ListItem, RichText};
use surco_tokens::Tone;
use syn::visit::{self, Visit};
use yunta_domain::document::{
    FindingSeverity, Part, Passage, QuestionType, QuestionsDocument, TaskCriterion, TaskItem,
    TasksDocument,
};
use yunta_domain::model::ExactModel;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{Applied, DecisionResolveResult};
use yunta_protocol::views::{
    ConfigDriftView, DecisionMenuEntry, DecisionView, FindingView, LaunchIssueView, NoteState,
    NoteView, PartDiffState, PreflightReport, RoundComparisonView, RunnerChangeView,
};

use crate::blocks::{
    fix_line, kv, kv_block, list_block, note, prose, section, section_toned, subsection, titled_doc,
};
use crate::method_views::truncate_preview;
use crate::model_picker::ModelChoice;
use crate::views::{decision_kind_label, error_title};

/// Active note mark highlighted while composing an inline passage note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoteHighlight<'a> {
    pub part: &'a Part,
    pub passage: Option<Passage>,
}

/// One row inside a numbered code block: either a real 1-based source line or a
/// collapsed helper summary preserving original line numbering after the fold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeRow {
    Source {
        number: usize,
        text: String,
        marked: bool,
    },
    Folded {
        summary: String,
    },
}

/// Inline note anchored immediately beneath a 1-based source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineNote {
    pub after_line: usize,
    pub author_label: String,
    pub text: String,
}

/// Structured numbered code block with original line numbers, optional cut notice,
/// and anchored inline notes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberedCode {
    pub path: String,
    pub caption: Option<String>,
    pub rows: Vec<CodeRow>,
    pub total_lines: usize,
    pub cut_note: Option<String>,
    pub inline_notes: Vec<InlineNote>,
}

/// Default line cut for long change code snippets on a task card before note expansion.
pub const DEFAULT_CHANGE_CUT: usize = 20;

/// Minimum body lines required before folding a helper function in a proof file.
const MIN_FOLDED_HELPER_LINES: usize = 2;

/// Recognized source language for proof-file helper folding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProofLang {
    Rust,
    Go,
    Python,
    Script,
}

impl ProofLang {
    fn of(path: &str) -> Option<Self> {
        let ext = path.rsplit('.').next()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "go" => Some(Self::Go),
            "py" => Some(Self::Python),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Some(Self::Script),
            _ => None,
        }
    }

    fn fence_tag(path: &str) -> Option<String> {
        let ext = path.rsplit('.').next()?.to_ascii_lowercase();
        let tag = match ext.as_str() {
            "rs" => "rust",
            "go" => "go",
            "py" => "python",
            "ts" | "tsx" | "mts" | "cts" => "typescript",
            "js" | "jsx" | "mjs" | "cjs" => "javascript",
            "yaml" | "yml" => "yaml",
            "json" => "json",
            "toml" => "toml",
            "sh" | "bash" => "bash",
            _ => return None,
        };
        Some(tag.to_string())
    }
}

/// Returns `true` when `finding.location` specifically targets `task` by exact
/// `task:<id>`, `proof:<id>`, `proof_file:<id>`, `change:<id>`, or one of
/// `task.changes`'s file paths (`path` or `path:<line>`) rather than loose
/// substring matching or cross-task path collisions.
#[must_use]
pub fn finding_relates_to_task(finding: &FindingView, task: &TaskItem) -> bool {
    let Some(loc) = finding.location.as_deref() else {
        return false;
    };
    let id = task.id.as_str();
    let matches_prefix = |prefix: &str| {
        loc.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
    };
    if loc.starts_with("task:")
        || loc.starts_with("proof:")
        || loc.starts_with("proof_file:")
        || loc.starts_with("change:")
    {
        return matches_prefix(&format!("task:{id}"))
            || matches_prefix(&format!("proof:{id}"))
            || matches_prefix(&format!("proof_file:{id}"))
            || matches_prefix(&format!("change:{id}"));
    }
    if loc == id {
        return true;
    }
    task.changes.iter().any(|ch| {
        loc == ch.at
            || loc
                .strip_prefix(&format!("{}:", ch.at))
                .is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                })
    })
}

/// Folds non-test helper functions in a proof file while preserving exact 1-based
/// original file line numbers on every shown line.
#[must_use]
pub fn fold_proof_file(path: &str, source: &str, open_lines: &BTreeSet<usize>) -> Vec<CodeRow> {
    let raw_lines: Vec<&str> = source.lines().collect();
    if raw_lines.is_empty() {
        return Vec::new();
    }
    let Some(lang) = ProofLang::of(path) else {
        return whole_rows(&raw_lines, open_lines);
    };

    if lang == ProofLang::Rust {
        if let Some(spans) = collect_rust_helper_spans(source, raw_lines.len()) {
            return apply_fold_spans(&raw_lines, &spans, open_lines);
        }
    }

    let mut rows = Vec::new();
    let mut idx = 0usize;
    while idx < raw_lines.len() {
        if let Some((end_idx, hidden, summary)) =
            detect_foldable_helper_lexed(&raw_lines, idx, lang, open_lines)
        {
            if hidden >= MIN_FOLDED_HELPER_LINES {
                rows.push(CodeRow::Folded { summary });
                idx = end_idx + 1;
                continue;
            }
        }
        if let Some(text) = raw_lines.get(idx) {
            let number = idx + 1;
            rows.push(CodeRow::Source {
                number,
                text: (*text).to_string(),
                marked: open_lines.contains(&number),
            });
        }
        idx += 1;
    }
    rows
}

fn whole_rows(raw_lines: &[&str], open_lines: &BTreeSet<usize>) -> Vec<CodeRow> {
    raw_lines
        .iter()
        .enumerate()
        .map(|(i, text)| CodeRow::Source {
            number: i + 1,
            text: (*text).to_string(),
            marked: open_lines.contains(&(i + 1)),
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FoldSpan {
    start_idx: usize,
    end_idx: usize,
}

fn collect_rust_helper_spans(source: &str, line_count: usize) -> Option<Vec<FoldSpan>> {
    let file = syn::parse_file(source).ok()?;
    let mut visitor = RustHelperVisitor {
        line_count,
        spans: Vec::new(),
    };
    visitor.visit_file(&file);
    visitor.spans.sort_by_key(|s| (s.start_idx, s.end_idx));
    let mut filtered: Vec<FoldSpan> = Vec::with_capacity(visitor.spans.len());
    for span in visitor.spans {
        if filtered
            .last()
            .is_some_and(|prev| span.start_idx <= prev.end_idx)
        {
            continue;
        }
        filtered.push(span);
    }
    Some(filtered)
}

struct RustHelperVisitor {
    line_count: usize,
    spans: Vec<FoldSpan>,
}

impl RustHelperVisitor {
    fn is_test_attr(attr: &syn::Attribute) -> bool {
        attr.path().segments.last().is_some_and(|seg| {
            let ident = seg.ident.to_string();
            ident == "test" || ident.ends_with("_test") || ident == "rstest" || ident == "bench"
        })
    }
}

impl<'ast> Visit<'ast> for RustHelperVisitor {
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if node.attrs.iter().any(Self::is_test_attr) {
            return;
        }
        let mut start_line = node.sig.fn_token.span.start().line;
        if let Some(tok) = &node.sig.constness {
            start_line = start_line.min(tok.span.start().line);
        }
        if let Some(tok) = &node.sig.asyncness {
            start_line = start_line.min(tok.span.start().line);
        }
        if let Some(tok) = &node.sig.unsafety {
            start_line = start_line.min(tok.span.start().line);
        }
        if let Some(abi) = &node.sig.abi {
            start_line = start_line.min(abi.extern_token.span.start().line);
        }
        match &node.vis {
            syn::Visibility::Public(tok) => {
                start_line = start_line.min(tok.span.start().line);
            }
            syn::Visibility::Restricted(res) => {
                start_line = start_line.min(res.pub_token.span.start().line);
            }
            syn::Visibility::Inherited => {}
        }
        let end_line = node.block.brace_token.span.close().end().line;
        if start_line >= 1 && end_line >= start_line && end_line <= self.line_count {
            let start_idx = start_line - 1;
            let end_idx = end_line - 1;
            if end_idx.saturating_sub(start_idx) >= MIN_FOLDED_HELPER_LINES {
                self.spans.push(FoldSpan { start_idx, end_idx });
                return;
            }
        }
        visit::visit_item_fn(self, node);
    }
}

fn apply_fold_spans(
    raw_lines: &[&str],
    spans: &[FoldSpan],
    open_lines: &BTreeSet<usize>,
) -> Vec<CodeRow> {
    let mut rows = Vec::new();
    let mut idx = 0usize;
    let mut span_cursor = 0usize;
    while idx < raw_lines.len() {
        while spans.get(span_cursor).is_some_and(|s| s.start_idx < idx) {
            span_cursor += 1;
        }
        if let Some(&span) = spans.get(span_cursor).filter(|s| s.start_idx == idx) {
            let note_inside =
                ((span.start_idx + 1)..=(span.end_idx + 1)).any(|ln| open_lines.contains(&ln));
            let hidden = span.end_idx.saturating_sub(span.start_idx);
            if !note_inside && hidden >= MIN_FOLDED_HELPER_LINES {
                let first = raw_lines.get(idx).copied().unwrap_or_default();
                let head = first.trim_end().trim_end_matches('{').trim_end();
                rows.push(CodeRow::Folded {
                    summary: format!("{head} {{ ... {hidden} lines }}"),
                });
                idx = span.end_idx + 1;
                span_cursor += 1;
                continue;
            }
            span_cursor += 1;
        }
        if let Some(text) = raw_lines.get(idx) {
            let number = idx + 1;
            rows.push(CodeRow::Source {
                number,
                text: (*text).to_string(),
                marked: open_lines.contains(&number),
            });
        }
        idx += 1;
    }
    rows
}

fn detect_foldable_helper_lexed(
    lines: &[&str],
    idx: usize,
    lang: ProofLang,
    open_lines: &BTreeSet<usize>,
) -> Option<(usize, usize, String)> {
    let line = lines.get(idx)?;
    let trimmed = line.trim_start();
    if is_test_fn(lines, idx, lang) {
        return None;
    }

    match lang {
        ProofLang::Python => {
            if !(trimmed.starts_with("def ") || trimmed.starts_with("async def ")) {
                return None;
            }
            let header_end = find_python_header_end(lines, idx)?;
            let base_indent = line.len().saturating_sub(trimmed.len());
            let end = find_python_body_end(lines, header_end, base_indent);
            let hidden = end.saturating_sub(idx);
            let note_inside = ((idx + 1)..=(end + 1)).any(|ln| open_lines.contains(&ln));
            if note_inside || hidden < MIN_FOLDED_HELPER_LINES {
                return None;
            }
            Some((
                end,
                hidden,
                format!("{} ... {hidden} lines", line.trim_end()),
            ))
        }
        ProofLang::Rust | ProofLang::Go | ProofLang::Script => {
            let is_fn_start = match lang {
                ProofLang::Rust => {
                    trimmed.starts_with("fn ")
                        || trimmed.starts_with("pub fn ")
                        || trimmed.starts_with("pub(crate) fn ")
                        || trimmed.starts_with("pub(super) fn ")
                        || trimmed.starts_with("async fn ")
                        || trimmed.starts_with("pub async fn ")
                }
                ProofLang::Go => trimmed.starts_with("func "),
                ProofLang::Script => {
                    trimmed.starts_with("function ")
                        || trimmed.starts_with("async function ")
                        || trimmed.starts_with("export function ")
                        || trimmed.starts_with("export async function ")
                        || trimmed.starts_with("export default function ")
                }
                ProofLang::Python => false,
            };
            if !is_fn_start {
                return None;
            }
            let end_idx = find_brace_block_end_lexed(lines, idx, lang)?;
            let hidden = end_idx.saturating_sub(idx);
            let note_inside = ((idx + 1)..=(end_idx + 1)).any(|ln| open_lines.contains(&ln));
            if note_inside || hidden < MIN_FOLDED_HELPER_LINES {
                return None;
            }
            let head = line.trim_end().trim_end_matches('{').trim_end();
            Some((end_idx, hidden, format!("{head} {{ ... {hidden} lines }}")))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexState {
    Code,
    DoubleQuote,
    SingleQuote,
    Backtick { js_template: bool },
    RawRust { hashes: usize },
    BlockComment { depth: usize },
}

fn find_brace_block_end_lexed(lines: &[&str], start_idx: usize, lang: ProofLang) -> Option<usize> {
    let mut state = LexState::Code;
    let mut template_brace_stack: Vec<usize> = Vec::new();
    let mut brace_depth: usize = 0;
    let mut paren_depth: usize = 0;
    let mut saw_body_open = false;

    for (line_idx, raw) in lines.iter().enumerate().skip(start_idx) {
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while let Some(&b) = bytes.get(i) {
            match state {
                LexState::Code => {
                    if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                        break;
                    }
                    if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        state = LexState::BlockComment { depth: 1 };
                        i += 2;
                        continue;
                    }
                    if lang == ProofLang::Rust && b == b'r' {
                        if let Some((hashes, next_i)) = try_rust_raw_string_start(bytes, i) {
                            state = LexState::RawRust { hashes };
                            i = next_i;
                            continue;
                        }
                    }
                    if b == b'"' {
                        state = LexState::DoubleQuote;
                        i += 1;
                        continue;
                    }
                    if b == b'\'' {
                        if lang == ProofLang::Rust {
                            if let Some(next_i) = try_rust_char_literal_end(bytes, i) {
                                i = next_i;
                                continue;
                            }
                            i += 1;
                            continue;
                        }
                        state = LexState::SingleQuote;
                        i += 1;
                        continue;
                    }
                    if b == b'`' && matches!(lang, ProofLang::Go | ProofLang::Script) {
                        state = LexState::Backtick {
                            js_template: lang == ProofLang::Script,
                        };
                        i += 1;
                        continue;
                    }
                    match b {
                        b'(' => paren_depth = paren_depth.saturating_add(1),
                        b')' => paren_depth = paren_depth.saturating_sub(1),
                        b';' if !saw_body_open && paren_depth == 0 => return None,
                        b'{' => {
                            if let Some(top) = template_brace_stack.last_mut() {
                                *top = top.saturating_add(1);
                            } else if saw_body_open || paren_depth == 0 {
                                saw_body_open = true;
                                brace_depth = brace_depth.saturating_add(1);
                            }
                        }
                        b'}' => {
                            if let Some(top) = template_brace_stack.last_mut() {
                                if *top == 0 {
                                    template_brace_stack.pop();
                                    state = LexState::Backtick { js_template: true };
                                } else {
                                    *top -= 1;
                                }
                            } else if saw_body_open {
                                brace_depth = brace_depth.saturating_sub(1);
                                if brace_depth == 0 {
                                    return Some(line_idx);
                                }
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                LexState::DoubleQuote => {
                    if b == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if b == b'"' {
                        state = LexState::Code;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                LexState::SingleQuote => {
                    if b == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if b == b'\'' {
                        state = LexState::Code;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                LexState::Backtick { js_template } => {
                    if js_template && b == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if js_template && b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                        template_brace_stack.push(0);
                        state = LexState::Code;
                        i += 2;
                    } else if b == b'`' {
                        state = LexState::Code;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                LexState::RawRust { hashes } => {
                    if b == b'"'
                        && bytes
                            .get(i + 1..i + 1 + hashes)
                            .is_some_and(|slice| slice.iter().all(|&c| c == b'#'))
                    {
                        state = LexState::Code;
                        i += 1 + hashes;
                    } else {
                        i += 1;
                    }
                }
                LexState::BlockComment { depth } => {
                    if lang == ProofLang::Rust && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        state = LexState::BlockComment {
                            depth: depth.saturating_add(1),
                        };
                        i += 2;
                    } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        if depth <= 1 {
                            state = LexState::Code;
                        } else {
                            state = LexState::BlockComment { depth: depth - 1 };
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
        }
    }
    None
}

fn try_rust_raw_string_start(bytes: &[u8], idx: usize) -> Option<(usize, usize)> {
    if let Some(&prev) = idx.checked_sub(1).and_then(|p| bytes.get(p)) {
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return None;
        }
    }
    let mut j = idx + 1;
    let mut hashes = 0usize;
    while bytes.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) == Some(&b'"') {
        Some((hashes, j + 1))
    } else {
        None
    }
}

fn try_rust_char_literal_end(bytes: &[u8], idx: usize) -> Option<usize> {
    let next = *bytes.get(idx + 1)?;
    if next == b'\\' {
        let mut j = idx + 2;
        while let Some(&ch) = bytes.get(j) {
            if ch == b'\'' {
                return Some(j + 1);
            }
            if ch == b'\\' {
                j += 2;
            } else {
                j += 1;
            }
        }
        None
    } else if bytes.get(idx + 2) == Some(&b'\'') {
        Some(idx + 3)
    } else {
        None
    }
}

fn find_python_header_end(lines: &[&str], start_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<(u8, bool)> = None;
    for (line_idx, raw) in lines.iter().enumerate().skip(start_idx) {
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while let Some(&b) = bytes.get(i) {
            if let Some((q, triple)) = quote {
                if b == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if triple {
                    if b == q && bytes.get(i + 1) == Some(&q) && bytes.get(i + 2) == Some(&q) {
                        quote = None;
                        i += 3;
                        continue;
                    }
                } else if b == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match b {
                b'#' => break,
                b'"' | b'\'' => {
                    let triple = bytes.get(i + 1) == Some(&b) && bytes.get(i + 2) == Some(&b);
                    quote = Some((b, triple));
                    i += if triple { 3 } else { 1 };
                }
                b'(' | b'[' | b'{' => {
                    depth = depth.saturating_add(1);
                    i += 1;
                }
                b')' | b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                b':' if depth == 0 => {
                    let rest = raw.get(i + 1..).unwrap_or_default().trim();
                    if rest.is_empty() || rest.starts_with('#') {
                        return Some(line_idx);
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
    }
    None
}

fn find_python_body_end(lines: &[&str], header_end: usize, base_indent: usize) -> usize {
    let mut end = header_end;
    let mut triple_quote: Option<u8> = None;

    for (j, next) in lines.iter().enumerate().skip(header_end + 1) {
        if let Some(q) = triple_quote {
            end = j;
            let bytes = next.as_bytes();
            let mut i = 0usize;
            while let Some(&b) = bytes.get(i) {
                if b == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if b == q && bytes.get(i + 1) == Some(&q) && bytes.get(i + 2) == Some(&q) {
                    triple_quote = None;
                    break;
                }
                i += 1;
            }
            continue;
        }

        let trimmed = next.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = next.len().saturating_sub(next.trim_start().len());
        if indent <= base_indent {
            break;
        }
        end = j;

        let bytes = next.as_bytes();
        let mut i = 0usize;
        let mut single_quote: Option<u8> = None;
        while let Some(&b) = bytes.get(i) {
            if let Some(q) = single_quote {
                if b == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if b == q {
                    single_quote = None;
                }
                i += 1;
                continue;
            }
            if let Some(q) = triple_quote {
                if b == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if b == q && bytes.get(i + 1) == Some(&q) && bytes.get(i + 2) == Some(&q) {
                    triple_quote = None;
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }
            if b == b'#' {
                break;
            }
            if b == b'"' || b == b'\'' {
                if bytes.get(i + 1) == Some(&b) && bytes.get(i + 2) == Some(&b) {
                    triple_quote = Some(b);
                    i += 3;
                    continue;
                }
                single_quote = Some(b);
            }
            i += 1;
        }
    }
    end
}

fn is_test_fn(lines: &[&str], idx: usize, lang: ProofLang) -> bool {
    let cur = lines.get(idx).copied().unwrap_or_default().trim_start();
    match lang {
        ProofLang::Rust => {
            if cur.starts_with("#[test]") || cur.contains("::test]") {
                return true;
            }
            let start = idx.saturating_sub(3);
            (start..idx).any(|i| {
                lines
                    .get(i)
                    .is_some_and(|l| l.contains("#[test]") || l.contains("::test]"))
            })
        }
        ProofLang::Python => cur.starts_with("def test_") || cur.starts_with("async def test_"),
        ProofLang::Go => cur.starts_with("func Test") || cur.starts_with("func Benchmark"),
        ProofLang::Script => cur.contains("test(") || cur.contains("it("),
    }
}

/// Builds a [`NumberedCode`] block for a task change snippet, extending the
/// cut past the highest line referenced by any note on that part.
#[must_use]
pub fn build_change_code(
    path: &str,
    caption: Option<String>,
    source: &str,
    part: &Part,
    notes: &[NoteView],
) -> NumberedCode {
    build_change_code_highlighted(path, caption, source, part, notes, None)
}

/// Builds a [`NumberedCode`] block for a task change snippet, also marking and
/// expanding past any active interactive [`NoteHighlight`].
#[must_use]
pub fn build_change_code_highlighted(
    path: &str,
    caption: Option<String>,
    source: &str,
    part: &Part,
    notes: &[NoteView],
    highlight: Option<NoteHighlight<'_>>,
) -> NumberedCode {
    let all_lines: Vec<&str> = source.lines().collect();
    let total_lines = all_lines.len();
    let (mut marked_lines, inline_notes, mut max_noted_line) = collect_code_notes(part, notes);
    if let Some(hl) = highlight.filter(|h| h.part == part) {
        if let Some(passage) = hl.passage {
            let start = usize::try_from(passage.start).unwrap_or(1);
            let end = usize::try_from(passage.end).unwrap_or(start);
            for ln in start..=end {
                marked_lines.insert(ln);
            }
            max_noted_line = max_noted_line.max(end);
        }
    }
    let shown = if total_lines <= DEFAULT_CHANGE_CUT {
        total_lines
    } else {
        DEFAULT_CHANGE_CUT.max(max_noted_line).min(total_lines)
    };
    let rows = all_lines
        .iter()
        .take(shown)
        .enumerate()
        .map(|(i, text)| CodeRow::Source {
            number: i + 1,
            text: (*text).to_string(),
            marked: marked_lines.contains(&(i + 1)),
        })
        .collect();
    let cut_note = (shown < total_lines).then(|| {
        format!(
            "showing lines 1..{shown} of {total_lines} ({} more lines)",
            total_lines.saturating_sub(shown)
        )
    });
    NumberedCode {
        path: path.to_string(),
        caption,
        rows,
        total_lines,
        cut_note,
        inline_notes,
    }
}

/// Builds a [`NumberedCode`] block for a proof file, folding helper functions
/// unless a saved note or active [`NoteHighlight`] points inside them, and
/// keeping exact original line numbers.
#[must_use]
pub fn build_proof_code_highlighted(
    path: &str,
    source: &str,
    part: &Part,
    notes: &[NoteView],
    highlight: Option<NoteHighlight<'_>>,
) -> NumberedCode {
    let (mut marked_lines, inline_notes, _max_noted_line) = collect_code_notes(part, notes);
    if let Some(hl) = highlight.filter(|h| h.part == part) {
        if let Some(passage) = hl.passage {
            let start = usize::try_from(passage.start).unwrap_or(1);
            let end = usize::try_from(passage.end).unwrap_or(start);
            for ln in start..=end {
                marked_lines.insert(ln);
            }
        }
    }
    let total_lines = source.lines().count();
    let rows = fold_proof_file(path, source, &marked_lines);
    NumberedCode {
        path: path.to_string(),
        caption: Some("proof file".to_string()),
        rows,
        total_lines,
        cut_note: None,
        inline_notes,
    }
}

fn collect_code_notes(
    part: &Part,
    notes: &[NoteView],
) -> (BTreeSet<usize>, Vec<InlineNote>, usize) {
    let mut marked = BTreeSet::new();
    let mut inline = Vec::new();
    let mut max_line = 0usize;
    for note_view in notes.iter().filter(|n| &n.part == part) {
        if let Some(passage) = &note_view.passage {
            let start = usize::try_from(passage.start).unwrap_or(1);
            let end = usize::try_from(passage.end).unwrap_or(start);
            for ln in start..=end {
                marked.insert(ln);
            }
            max_line = max_line.max(end);
            inline.push(InlineNote {
                after_line: end,
                author_label: author_note_label(&note_view.author),
                text: note_view.text.clone(),
            });
        }
    }
    (marked, inline, max_line)
}

/// Formats a human-facing author label for a note.
#[must_use]
pub fn author_note_label(author: &str) -> String {
    if author.is_empty() || author == "person" || author == "local" {
        "your note".to_string()
    } else {
        format!("{author}'s note")
    }
}

fn numbered_code_to_block(code: &NumberedCode) -> Block {
    let mut notes_by_line: BTreeMap<usize, Vec<&InlineNote>> = BTreeMap::new();
    for inline in &code.inline_notes {
        notes_by_line
            .entry(inline.after_line)
            .or_default()
            .push(inline);
    }

    let mut lines = Vec::with_capacity(code.rows.len());
    for row in &code.rows {
        match row {
            CodeRow::Source {
                number,
                text,
                marked,
            } => {
                let mut line = CodeLine::new(RichText::plain(text))
                    .number(u32::try_from(*number).unwrap_or(u32::MAX));
                if *marked {
                    line = line.marked();
                }
                if let Some(anchored) = notes_by_line.get(number) {
                    let combined = anchored
                        .iter()
                        .map(|n| format!("[{}] {}", n.author_label, n.text))
                        .collect::<Vec<_>>()
                        .join(" | ");
                    line = line.note(RichText::toned(Tone::Warning, combined));
                }
                lines.push(line);
            }
            CodeRow::Folded { summary } => {
                lines.push(CodeLine::new(RichText::plain(summary)).role(CodeLineRole::Folded));
            }
        }
    }

    let caption = match (&code.caption, &code.cut_note) {
        (Some(cap), Some(cut)) => Some(format!("{cap} ({cut})")),
        (Some(cap), None) => Some(cap.clone()),
        (None, Some(cut)) => Some(cut.clone()),
        (None, None) => None,
    };

    Block::CodeBlock {
        title: Some(code.path.clone()),
        caption,
        language: ProofLang::fence_tag(&code.path),
        lines,
    }
}

fn is_unsafe_operation_input_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// Safely quotes an untrusted published-operation input string as a single-line
/// literal so operators can inspect exact values including quotes, whitespace,
/// control characters, ANSI escapes, and bidi overrides without terminal spoofing.
#[must_use]
pub fn quote_operation_input(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().saturating_add(2));
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c if c.is_control() || is_unsafe_operation_input_format_char(c) => {
                out.push_str(&format!("\\u{{{:x}}}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Formats an operation input key verbatim when it is a plain identifier token
/// or safely quoted when it is empty or contains whitespace or special characters.
#[must_use]
pub fn format_operation_input_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        key.to_string()
    } else {
        quote_operation_input(key)
    }
}

/// Formats one exact operation input key/value pair (`key = "value"`).
#[must_use]
pub fn format_operation_input_entry(key: &str, value: &str) -> String {
    format!(
        "{} = {}",
        format_operation_input_key(key),
        quote_operation_input(value)
    )
}

#[must_use]
pub(crate) fn build_operation_inputs_block(inputs: &BTreeMap<String, String>) -> Block {
    let items = inputs
        .iter()
        .map(|(key, value)| {
            ListItem::new(
                RichText::new()
                    .push_code(format_operation_input_key(key))
                    .push_plain(" = ")
                    .push_code(quote_operation_input(value)),
            )
        })
        .collect();
    section(
        "Operation inputs",
        vec![
            note("Untrusted inputs supplied by the caller; review exact values before approving."),
            Block::List {
                ordered: false,
                items,
            },
        ],
    )
}

/// Facts a person needs before opening the full review. The summary omits note text,
/// operation inputs, command output, diff contents and answers from the linked account.
pub struct ReviewBrief {
    pub question: String,
    pub attention: Vec<String>,
    pub choices: Vec<String>,
    pub needs_answers: bool,
}

impl ReviewBrief {
    /// A compact review keeps the choices next to the evidence in a conversation.
    pub fn document(&self, decision: &DecisionView) -> Document {
        let mut doc = titled_doc(format!("{} · {}", decision.node, decision.run.short_id()))
            .with(prose(&self.question));
        for line in self.attention.iter().chain(&self.choices) {
            doc = doc.with(prose(line));
        }
        doc
    }
}

/// Limits a preview to a few lines while leaving room for choices in narrow clients.
const BRIEF_LINE_CHARS: usize = 240;

fn brief_line(raw: &str) -> String {
    let mut text: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = text.char_indices().nth(BRIEF_LINE_CHARS) {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// Summarizes the risk before the choices. An approval and an observed check are
/// independent facts, even when the reviewer asks for the same outcome as a check.
#[must_use]
pub fn review_brief(view: &DecisionView) -> ReviewBrief {
    let failure = view.kind == yunta_domain::event::DecisionKind::Failure;
    let question = if !view.operation_inputs.is_empty() && !failure {
        "Review the submitted operation inputs privately in Yunta.".into()
    } else if failure {
        "Check the failed step in Yunta before choosing how to recover.".into()
    } else if view.question.trim().is_empty() {
        format!("Review {} in Yunta.", view.node)
    } else {
        brief_line(&view.question)
    };
    let mut attention = Vec::new();
    let open = view.findings.iter().filter(|f| !f.settled);
    let total = open.clone().count();
    if total > 0 || !view.notes.is_empty() {
        attention.push(format!(
            "Open findings: {total} · Notes recorded: {}",
            view.notes.len()
        ));
    }
    if !failure && view.operation_inputs.is_empty() {
        if let Some(finding) = open.max_by_key(|f| f.severity) {
            attention.push(format!("Check first · {}", brief_line(&finding.summary)));
            attention.push("Review the open findings and the candidate before approving.".into());
        }
    }
    let required = view
        .questions
        .iter()
        .flat_map(|q| &q.questions)
        .filter(|q| q.required)
        .count();
    if required > 0 {
        attention.push(format!(
            "Required answers: {required}. Open this decision in Yunta to answer."
        ));
    }
    if !failure
        && (view.plan.is_some()
            || required > 0
            || !view.diff_files.is_empty()
            || !view.proof_files.is_empty())
    {
        attention.push(
            "Compare the requested change with its proof. Approval alone does not verify it."
                .into(),
        );
    }
    let choices = view
        .menu
        .iter()
        .filter(|e| view.open && e.offered)
        .enumerate()
        .map(|(index, entry)| {
            let mut choice = entry.clone();
            if total > 0 {
                choice.recommended = false;
            }
            let mut line = format_menu_entry(index + 1, &choice, view, ChosenBy::Id);
            if failure {
                match entry.option.as_str() {
                    "retry" => line.push_str(" · Retry on the same base"),
                    "stop" => line.push_str(" · Stop this attempt"),
                    _ => {}
                }
            }
            line
        })
        .collect();
    ReviewBrief {
        question,
        attention,
        choices,
        needs_answers: required > 0,
    }
}

/// Renders a [`DecisionView`] as a complete semantic [`Document`] following the
/// Plan Review order (`the change`, numbered tasks, `decided for you`, `out of
/// scope`, `risks`, `findings`, `your notes`, and `options`).
#[must_use]
pub fn render_decision(view: &DecisionView) -> Document {
    let state_label = if view.open { "open" } else { "resolved" };
    let mut doc = titled_doc(format!(
        "Decision {} ({}, {}, node {})",
        view.id.as_str(),
        decision_kind_label(view.kind),
        state_label,
        view.node.as_str()
    ))
    .with(prose(&view.question));

    if !view.operation_inputs.is_empty() {
        doc = doc.with(build_operation_inputs_block(&view.operation_inputs));
    }

    if !view.launch_issues.is_empty() {
        doc = doc.with(build_launch_issues_block(&view.launch_issues));
    }

    if let Some(drift) = &view.config_drift {
        doc = doc.with(build_config_drift_block(drift));
    }

    for proposed in view
        .base_criteria
        .iter()
        .filter(|c| c.base_status == "pending")
    {
        doc = doc.with(section(
            format!("Proposed check {}", proposed.criterion_id),
            vec![
                prose(&proposed.proves),
                kv_block(vec![kv("command", &proposed.command)]),
            ],
        ));
    }

    if let Some(prior) = &view.previous_round {
        doc = doc.with(build_prior_round_block(prior));
    }

    if let Some(plan) = &view.plan {
        doc = append_plan_places(doc, view, plan);
    }

    if let Some(qdoc) = &view.questions {
        doc = doc.with(build_questions_block(qdoc, &BTreeMap::new()));
    }

    if !view.findings.is_empty() {
        doc = doc.with(build_findings_block(view));
    }

    if !view.notes.is_empty() {
        doc = doc.with(build_notes_block(&view.notes));
    }

    doc.with(build_decision_foot_block(view))
}

/// What the configuration says now that differs from what the run froze, in the engine's words:
/// its heading, each runner `rebind` would apply, `from -> to`, and what a live run keeps.
fn build_config_drift_block(drift: &ConfigDriftView) -> Block {
    let mut lines: Vec<Block> = drift
        .runners
        .iter()
        .map(|change| note(runner_change_line(change)))
        .collect();
    if let Some(kept) = &drift.kept {
        lines.push(prose(kept));
    }
    section(drift.heading.clone(), lines)
}

/// One runner `rebind` applies, as the decision shows it:
/// `runners.builder  Latest Opus on Claude Code -> Gemini Neon on Antigravity`.
#[must_use]
pub fn runner_change_line(change: &RunnerChangeView) -> String {
    format!(
        "runners.{}  {} -> {}",
        change.runner,
        change.from.as_deref().unwrap_or("(not in this run)"),
        change.to
    )
}

/// The lines every surface says after a resolution, in order: `applied runners.builder  Latest
/// Opus on Claude Code -> Gemini Neon on Antigravity` for each runner `rebind` applied, then the
/// sentence of what `grant` raised, then the [`goes_on_lines`] of a `retry` or a `rebind`. They
/// are the result's rows, never the rows the decision showed, because `rebind` applies the
/// configuration as it stands when the answer is recorded. Empty when the answer applied none of
/// them.
#[must_use]
pub fn applied_lines(resolved: &DecisionResolveResult) -> Vec<String> {
    let DecisionResolveResult {
        rebound,
        granted,
        picked,
        warnings,
        ..
    } = resolved;
    lines_of_applied(rebound, granted.as_deref(), picked.as_ref(), warnings)
}

/// The most characters of a command that its refusal repeats: room for every option of one, and
/// not for a message somebody pasted after it.
const NAMED_COMMAND_CHARS: usize = 120;

/// What a bridge says to the person who wrote `command`, one line each: what it applied, as
/// [`applied_lines`] says it, or that it is refused and why. Empty when it applied nothing there
/// is to tell.
///
/// Only a refusal names the command. What a command applied says by itself which one it answers,
/// and a refusal says what is wrong, which can be true of several.
#[must_use]
pub fn lines_after_command(
    command: &str,
    outcome: Result<&Applied, &ProtocolError>,
) -> Vec<String> {
    match outcome {
        Ok(applied) => lines_of_applied(
            &applied.rebound,
            applied.granted.as_deref(),
            applied.picked.as_ref(),
            &applied.warnings,
        ),
        Err(refused) => refused_lines(command, refused),
    }
}

/// `refused [parallel_runs]: /yunta resume`, then `fix: wait for an active run ...`: the words of
/// [`render_error`](crate::views::render_error), and for a start its issues, each with its fix.
fn refused_lines(command: &str, refused: &ProtocolError) -> Vec<String> {
    let named = truncate_preview(command, NAMED_COMMAND_CHARS);
    let title = format!("{}: {named}", error_title(refused));
    let why: Vec<String> = match PreflightReport::of_refusal(refused) {
        Some(report) => {
            let issues = report.issues.into_iter();
            issues
                .flat_map(|issue| [Some(issue.message), fix_line(&issue.fix)])
                .flatten()
                .collect()
        }
        None => fix_line(&refused.fix).into_iter().collect(),
    };
    let lines = why.iter().flat_map(|said| said.lines()).map(str::trim);
    let lines = lines.filter(|line| !line.is_empty()).map(str::to_owned);
    std::iter::once(title).chain(lines).collect()
}

fn lines_of_applied(
    rebound: &[RunnerChangeView],
    granted: Option<&str>,
    picked: Option<&ExactModel>,
    warnings: &[String],
) -> Vec<String> {
    let changes = rebound.iter().map(runner_change_line);
    changes
        .map(|change| format!("applied {change}"))
        .chain(granted.map(str::to_owned))
        .chain(goes_on_lines(picked, warnings))
        .collect()
}

/// The lines every surface says of a run that goes on: `goes on with GPT 6.3 Astra · Low` for the
/// model a person picked, then each warning of what they gave it. Empty when it goes on as it was.
#[must_use]
pub fn goes_on_lines(picked: Option<&ExactModel>, warnings: &[String]) -> Vec<String> {
    let picked = picked.map(ModelChoice::from);
    let goes_on = picked.map(|model| format!("goes on with {model}"));
    let warnings = warnings.iter().map(|warning| warning_line(warning));
    goes_on.into_iter().chain(warnings).collect()
}

/// `warning: Claude Code does not list ...`, as every surface that speaks in lines says one.
#[must_use]
pub fn warning_line(warning: &str) -> String {
    format!("warning: {warning}")
}

/// What stopped a launch, each issue with its fix, as the server wrote them for this reader.
fn build_launch_issues_block(issues: &[LaunchIssueView]) -> Block {
    let children = issues
        .iter()
        .map(|issue| {
            kv_block(vec![
                kv("issue", format!("{} ({})", issue.message, issue.code)),
                kv("fix", &issue.fix),
            ])
        })
        .collect();
    section_toned(Tone::Warning, "launch refused", children)
}

fn build_prior_round_block(prior: &RoundComparisonView) -> Block {
    let mut children = Vec::new();
    let mut rows = vec![kv("previous option", prior.option_taken.as_str())];
    if let Some(text) = &prior.answer_text {
        rows.push(kv("previous answer", text));
    }
    children.push(kv_block(rows));
    for n in &prior.notes {
        let caution = matches!(n.state, NoteState::ReachedNoSession)
            || n.answers.iter().any(|a| !a.followed || a.work_not_kept);
        let prefix = if caution { "caution:" } else { "ok:" };
        children.push(note(format!(
            "{prefix} {} -> {}: {}",
            n.part,
            note_state_label(n.state),
            n.text
        )));
    }
    for (part_key, state) in &prior.part_changes {
        let label = match state {
            PartDiffState::New => "new",
            PartDiffState::Changed => "changed",
            PartDiffState::Gone => "gone",
            PartDiffState::Stands => "stands",
            PartDiffState::Settled => "settled",
        };
        children.push(note(format!("part {part_key}: {label}")));
    }
    section("Since previous round", children)
}

fn append_plan_places(mut doc: Document, view: &DecisionView, plan: &TasksDocument) -> Document {
    doc = doc.with(build_the_change_block(view, plan));

    for (idx, task) in plan.tasks.iter().enumerate() {
        doc = doc.with(build_task_full_block(view, idx, task));
    }

    if !plan.choices.is_empty() {
        doc = doc.with(build_choices_block(view, plan));
    }
    if !plan.out_of_scope.is_empty() {
        doc = doc.with(build_out_of_scope_block(view, plan));
    }
    if !plan.risks.is_empty() {
        doc = doc.with(build_risks_block(view, plan));
    }

    doc
}

fn build_the_change_block(view: &DecisionView, plan: &TasksDocument) -> Block {
    let mut children = Vec::new();
    let overview = plan.description.as_deref().unwrap_or(&plan.summary);
    children.push(prose(overview));

    let mut look_first = Vec::new();
    for f in &view.findings {
        if matches!(
            f.severity,
            FindingSeverity::Major | FindingSeverity::Blocking
        ) {
            let loc = f.location.as_deref().unwrap_or("plan");
            let status = if f.settled { " (settled)" } else { "" };
            look_first.push(note(format!(
                "[{}] {loc}: {}{status}",
                finding_severity_label(f.severity),
                f.summary
            )));
        }
    }
    for t in &plan.tasks {
        if let Some(reason) = &t.unproven {
            look_first.push(note(format!(
                "task {} without proof: {reason}",
                t.id.as_str()
            )));
        }
    }
    if !plan.choices.is_empty() {
        look_first.push(note(format!(
            "{} choices decided for you",
            plan.choices.len()
        )));
    }
    if !look_first.is_empty() {
        children.push(subsection(Tone::Warning, "look at these first", look_first));
    }

    if let Some(rec) = &view.recommendation {
        children.push(note(format!(
            "recommended by {}: {} ({})",
            rec.by,
            rec.option.as_str(),
            rec.reason
        )));
    }

    if let Some(design) = plan.design.as_deref().filter(|d| !d.trim().is_empty()) {
        children.push(prose(design));
    }

    if !plan.tasks.is_empty() {
        let order_rows = plan
            .tasks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let deps = if t.depends_on.is_empty() {
                    "independent".to_string()
                } else {
                    let ids: Vec<&str> = t.depends_on.iter().map(|d| d.as_str()).collect();
                    format!("after {}", ids.join(", "))
                };
                kv(format!("{}. {}", i + 1, t.id.as_str()), deps)
            })
            .collect();
        children.push(subsection(
            Tone::Strong,
            "order of work",
            vec![kv_block(order_rows)],
        ));
    }

    let red_base = view
        .base_criteria
        .iter()
        .filter(|c| !c.is_guard && c.base_status == "red")
        .count();
    let green_guards = view
        .base_criteria
        .iter()
        .filter(|c| c.is_guard && c.base_status == "green")
        .count();
    let mut meta = vec![
        kv(
            "base judgment",
            format!("{red_base} criteria red on base, {green_guards} guards green"),
        ),
        kv("tasks", plan.tasks.len().to_string()),
    ];
    for (doc_name, deliverer) in &view.document_deliverers {
        let who = match (&deliverer.runner, &deliverer.model) {
            (Some(r), Some(m)) => format!("{r} ({m})"),
            (Some(r), None) => r.clone(),
            _ => deliverer.node.as_str().to_string(),
        };
        meta.push(kv(format!("delivered {doc_name}"), who));
    }
    children.push(kv_block(meta));

    for n in view.notes.iter().filter(|n| matches!(n.part, Part::Plan)) {
        children.push(note(format!(
            "[{}] {}",
            author_note_label(&n.author),
            n.text
        )));
    }

    section("the change", children)
}

/// Summarizes a task's base proof state as plain prose.
#[must_use]
pub fn task_proof_summary_text(view: &DecisionView, task: &TaskItem) -> String {
    if let Some(reason) = &task.unproven {
        return format!("unproven: {reason}");
    }
    let task_base: Vec<_> = view
        .base_criteria
        .iter()
        .filter(|c| c.task_id == task.id.as_str())
        .collect();
    let red = task_base
        .iter()
        .filter(|c| !c.is_guard && c.base_status == "red")
        .count();
    let guards = task_base
        .iter()
        .filter(|c| c.is_guard && c.base_status == "green")
        .count();
    if task_base.is_empty() {
        format!("{} criteria", task.criteria.len())
    } else {
        format!("{red} red on base, {guards} guards green")
    }
}

fn build_task_full_block(view: &DecisionView, idx: usize, task: &TaskItem) -> Block {
    let mut children = Vec::new();
    for f in view
        .findings
        .iter()
        .filter(|f| finding_relates_to_task(f, task))
    {
        children.push(note(format!(
            "[{}] {}: {}",
            finding_severity_label(f.severity),
            f.id,
            f.summary
        )));
    }

    let mut meta = vec![kv("proof", task_proof_summary_text(view, task))];
    if !task.depends_on.is_empty() {
        let deps: Vec<&str> = task.depends_on.iter().map(|d| d.as_str()).collect();
        meta.push(kv("depends on", deps.join(", ")));
    }
    if !task.uses.is_empty() {
        meta.push(kv("uses", task.uses.join(", ")));
    }
    children.push(kv_block(meta));

    for n in view
        .notes
        .iter()
        .filter(|n| matches!(&n.part, Part::Task { task: t } if t == &task.id))
    {
        children.push(note(format!(
            "[{}] {}",
            author_note_label(&n.author),
            n.text
        )));
    }

    if !task.criteria.is_empty() {
        let items: Vec<String> = task
            .criteria
            .iter()
            .map(|c| match c {
                TaskCriterion::Cmd { cmd, proves, .. } => format!("{proves} [{cmd}]"),
                TaskCriterion::Run { run, proves, .. } => format!("{proves} [{}]", run.as_str()),
                TaskCriterion::Gone { gone, proves, .. } => format!("{proves} [gone: {gone}]"),
            })
            .collect();
        children.push(subsection(
            Tone::Strong,
            "criteria",
            vec![list_block(true, items)],
        ));
    } else if let Some(reason) = &task.unproven {
        children.push(note(format!("unproven: {reason}")));
    }

    let mut task_proof_paths = BTreeSet::new();
    for c in &task.criteria {
        let proofs: &[String] = match c {
            TaskCriterion::Cmd { proof, .. } | TaskCriterion::Run { proof, .. } => proof,
            TaskCriterion::Gone { .. } => &[],
        };
        for p in proofs {
            task_proof_paths.insert(p.clone());
        }
    }
    if task_proof_paths.is_empty() {
        for p in view.proof_files.keys() {
            task_proof_paths.insert(p.clone());
        }
    }
    for proof_path in task_proof_paths {
        if let Some(content) = view.proof_files.get(&proof_path) {
            let part = Part::ProofFile {
                task: task.id.clone(),
                path: proof_path.clone(),
            };
            let code = build_proof_code_highlighted(&proof_path, content, &part, &view.notes, None);
            children.push(numbered_code_to_block(&code));
        }
    }

    for change in &task.changes {
        let part = Part::Change {
            task: task.id.clone(),
            path: change.at.clone(),
        };
        let code_str = change.code.as_deref().unwrap_or_default();
        let code = build_change_code_highlighted(
            &change.at,
            Some(change.what.clone()),
            code_str,
            &part,
            &view.notes,
            None,
        );
        children.push(numbered_code_to_block(&code));
    }

    let mut detail_rows = Vec::new();
    if let Some(planner_notes) = &task.notes {
        detail_rows.push(kv("planner says", planner_notes));
    }
    if !task.invariants.is_empty() {
        detail_rows.push(kv("invariants", task.invariants.join("; ")));
    }
    if !task.scope.is_empty() {
        detail_rows.push(kv("scope", task.scope.join(", ")));
    }
    if !detail_rows.is_empty() {
        children.push(subsection(
            Tone::Muted,
            format!("task {} notes", idx + 1),
            vec![kv_block(detail_rows)],
        ));
    }

    section(
        format!("{}. {} ({})", idx + 1, task.title, task.id.as_str()),
        children,
    )
}

fn build_choices_block(view: &DecisionView, plan: &TasksDocument) -> Block {
    let mut children = Vec::new();
    for c in &plan.choices {
        let part = Part::Choice { id: c.id.clone() };
        let mut rows = vec![kv("question", &c.question), kv("picked", &c.choice)];
        if !c.alternatives.is_empty() {
            rows.push(kv("alternatives", c.alternatives.join(", ")));
        }
        rows.push(kv("why", &c.why));
        if !c.answers.is_empty() {
            rows.push(kv("answers", c.answers.join("; ")));
        }
        children.push(kv_block(rows));
        for n in view.notes.iter().filter(|n| n.part == part) {
            children.push(note(format!(
                "[{}] {}",
                author_note_label(&n.author),
                n.text
            )));
        }
    }
    section("decided for you", children)
}

fn build_out_of_scope_block(view: &DecisionView, plan: &TasksDocument) -> Block {
    let mut children = vec![list_block(true, plan.out_of_scope.clone())];
    for n in view
        .notes
        .iter()
        .filter(|n| matches!(n.part, Part::OutOfScope))
    {
        children.push(note(format!(
            "[{}] {}",
            author_note_label(&n.author),
            n.text
        )));
    }
    section("out of scope", children)
}

fn build_risks_block(view: &DecisionView, plan: &TasksDocument) -> Block {
    let mut children = vec![list_block(true, plan.risks.clone())];
    for n in view.notes.iter().filter(|n| matches!(n.part, Part::Risks)) {
        children.push(note(format!(
            "[{}] {}",
            author_note_label(&n.author),
            n.text
        )));
    }
    section("risks", children)
}

fn build_questions_block(qdoc: &QuestionsDocument, answers: &BTreeMap<String, String>) -> Block {
    let mut children = Vec::new();
    for (idx, q) in qdoc.questions.iter().enumerate() {
        let kind_label = match q.kind {
            QuestionType::Text => "text",
            QuestionType::Choice => "choice",
            QuestionType::Bool => "bool",
        };
        let current = answers
            .get(q.id.as_str())
            .filter(|v| !v.is_empty())
            .map(String::as_str)
            .unwrap_or("(unanswered)");
        let mut rows = vec![
            kv(
                format!("{}. {} ({kind_label})", idx + 1, q.id.as_str()),
                &q.text,
            ),
            kv("answer", current),
        ];
        if !q.values.is_empty() {
            rows.push(kv("choices", q.values.join(" | ")));
        }
        if let Some(assumes) = &q.assumes {
            rows.push(kv("assumes", assumes));
        }
        children.push(kv_block(rows));
    }
    section("questions", children)
}

fn build_findings_block(view: &DecisionView) -> Block {
    let mut children = Vec::new();
    for f in &view.findings {
        let loc = f.location.as_deref().unwrap_or("plan");
        let mut text = format!(
            "[{}] {} ({loc}): {}",
            finding_severity_label(f.severity),
            f.id,
            f.summary
        );
        if let Some(crit) = &f.proposed_criterion {
            text.push_str(&format!(" | proposed criterion: {crit}"));
        }
        if let Some(ans) = &f.answer {
            text.push_str(&format!(" -> {ans}"));
        }
        children.push(note(text));
        for n in view
            .notes
            .iter()
            .filter(|n| matches!(&n.part, Part::Finding { id } if id.as_str() == f.id))
        {
            children.push(note(format!(
                "  [{}] {}",
                author_note_label(&n.author),
                n.text
            )));
        }
    }
    section("findings", children)
}

fn build_notes_block(notes: &[NoteView]) -> Block {
    let mut children = Vec::new();
    for n in notes {
        let header = match &n.passage {
            Some(p) => format!("{} (lines {}..{}): {}", n.part, p.start, p.end, n.text),
            None => format!("{}: {}", n.part, n.text),
        };
        children.push(kv_block(vec![
            kv(author_note_label(&n.author), header),
            kv("state", note_state_label(n.state)),
        ]));
        for (ln, text) in &n.quoted_lines {
            children.push(note(format!("  {ln}: {text}")));
        }
        for ans in &n.answers {
            let status = if ans.work_not_kept {
                "work not kept"
            } else if ans.followed {
                "followed"
            } else {
                "not followed"
            };
            children.push(note(format!(
                "answer ({status}, {}): {}",
                ans.session_id.as_str(),
                ans.text
            )));
        }
    }
    section("your notes", children)
}

fn build_decision_foot_block(view: &DecisionView) -> Block {
    let mut children = Vec::new();
    for (idx, entry) in view.menu.iter().enumerate() {
        children.push(note(format_menu_entry(idx + 1, entry, view, ChosenBy::Id)));
    }
    if let Some(resolved) = &view.resolved_option {
        let mut rows = vec![kv("chosen", resolved.as_str())];
        if let Some(text) = &view.resolved_text {
            rows.push(kv("answer", text));
        }
        children.push(kv_block(rows));
    }
    section_toned(Tone::Strong, "options", children)
}

/// How a person picks an option where its line is printed, which decides whether the line names
/// the option's id beside the engine's label. Not the option's words: those are
/// [`option_label`] on every surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChosenBy {
    /// The person types the id (`yunta decide <run> rebind`): `1. retry as it was (retry)`.
    Id,
    /// The person presses the line's digit: `1. retry as it was`.
    Digit,
}

/// The words an option reads with: the engine's label when the view gives one, else its id.
#[must_use]
pub fn option_label(entry: &DecisionMenuEntry) -> &str {
    entry.label.as_deref().unwrap_or(entry.option.as_str())
}

/// Formats one option line from [`DecisionMenuEntry`] stating where it leads,
/// where notes go, which findings it settles, or why it is unavailable.
#[must_use]
pub fn format_menu_entry(
    ordinal: usize,
    entry: &DecisionMenuEntry,
    view: &DecisionView,
    chosen_by: ChosenBy,
) -> String {
    let words = option_label(entry);
    let mut parts = vec![match chosen_by {
        ChosenBy::Id if entry.label.is_some() => {
            format!("{ordinal}. {words} ({})", entry.option.as_str())
        }
        ChosenBy::Id | ChosenBy::Digit => format!("{ordinal}. {words}"),
    }];
    if !entry.offered {
        if let Some(reason) = &entry.not_offered_reason {
            parts.push(format!("[unavailable: {reason}]"));
        } else {
            parts.push("[unavailable]".to_string());
        }
        return parts.join(" ");
    }

    if let Some(target) = &entry.to_node {
        let round_text = match (entry.next_round, entry.max_rounds) {
            (Some(r), Some(m)) => format!("round {r} of {m}"),
            (Some(r), None) => format!("round {r}"),
            _ => "next round".to_string(),
        };
        parts.push(format!("sends to `{}` ({round_text})", target.as_str()));
    } else if !entry.next_nodes.is_empty() {
        let nexts: Vec<&str> = entry.next_nodes.iter().map(|n| n.as_str()).collect();
        let mut detail = format!("runs next: {}", nexts.join(", "));
        if let Some(count) = entry.next_task_count {
            let unit = if count == 1 { "task" } else { "tasks" };
            detail.push_str(&format!(" ({count} {unit})"));
        }
        parts.push(detail);
    }

    if !entry.note_routing.is_empty() {
        let carried = entry
            .note_routing
            .iter()
            .filter(|r| r.target_kind != "no_session" && r.target_kind != "none")
            .count();
        let unreached = entry.note_routing.len().saturating_sub(carried);
        if carried > 0 {
            let unit = if carried == 1 { "note" } else { "notes" };
            parts.push(format!("forwards {carried} {unit}"));
        }
        match unreached {
            0 => {}
            1 => parts.push("1 note stays in this review".into()),
            n => parts.push(format!("{n} notes stay in this review")),
        }
    }

    if !entry.settles_findings.is_empty() {
        let settled: Vec<String> = entry
            .settles_findings
            .iter()
            .map(|(sev, n)| format!("{n} {sev}"))
            .collect();
        parts.push(format!("settles: {}", settled.join(", ")));
    }

    if entry.recommended {
        if let Some(rec) = &view.recommendation {
            parts.push(format!("(recommended by {})", rec.by));
        } else {
            parts.push("(recommended)".to_string());
        }
    }

    parts.join(" - ")
}

/// Inline validation and disarm messages owned by `yunta-render` for Plan Review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanReviewMessage<'a> {
    AnchorChangedOnRefresh,
    AnchorShrankOnRefresh,
    TargetChangedOnRefresh,
    EmptyNoteText,
    DecisionAlreadyResolved,
    /// A withheld option was pressed; `option` is the words the menu shows it with.
    OptionUnavailable {
        option: &'a str,
        reason: Option<&'a str>,
    },
    TerminalUnfocused,
    TerminalTooSmall {
        min_cols: u16,
        min_rows: u16,
    },
    DaemonOfflineDisarmed,
    DaemonDisconnectedDisarmed,
    ResyncingDisarmed,
    ReviewChangedDisarmed,
    ReviewUnverifiedRevision,
    ReviewUnverifiedPressRefresh,
    ReviewSnapshotLagsLive,
    NoteSaved,
    ResyncIncomplete,
    GateResolvedExternally,
    SuspendedDisarmed,
    /// Enter pressed before every consequence was read; `keys` are the keys that scroll them in
    /// the state the field is in.
    ReadRemainingConsequences {
        keys: &'a str,
    },
    QuestionChoiceOutOfRange(usize),
}

/// Formats a user-facing Plan Review validation or disarm message.
#[must_use]
pub fn format_plan_review_message(msg: PlanReviewMessage<'_>) -> String {
    match msg {
        PlanReviewMessage::AnchorChangedOnRefresh => {
            "Quoted line range changed on refresh; reselect passage before saving.".to_string()
        }
        PlanReviewMessage::AnchorShrankOnRefresh => {
            "Quoted line range shrank on refresh; reselect passage before saving.".to_string()
        }
        PlanReviewMessage::TargetChangedOnRefresh => {
            "Note target changed on refresh; reselect passage before saving.".to_string()
        }
        PlanReviewMessage::EmptyNoteText => "Enter note text before saving.".to_string(),
        PlanReviewMessage::DecisionAlreadyResolved => {
            "This decision is already resolved.".to_string()
        }
        PlanReviewMessage::OptionUnavailable { option, reason } => {
            let detail = reason.unwrap_or("option is unavailable");
            format!("{option} is unavailable: {detail}")
        }
        PlanReviewMessage::TerminalUnfocused => {
            "Terminal is unfocused; focus the window before confirming.".to_string()
        }
        PlanReviewMessage::TerminalTooSmall { min_cols, min_rows } => {
            format!(
                "Terminal too small; resize to at least {min_cols}x{min_rows} before confirming."
            )
        }
        PlanReviewMessage::DaemonOfflineDisarmed => {
            "Daemon offline; confirmation disarmed until connection recovers.".to_string()
        }
        PlanReviewMessage::DaemonDisconnectedDisarmed => {
            "Daemon disconnected; confirmation disarmed.".to_string()
        }
        PlanReviewMessage::ResyncingDisarmed => {
            "Resyncing live stream; confirmation disarmed until snapshot catches up.".to_string()
        }
        PlanReviewMessage::ReviewChangedDisarmed => {
            "Review changed since confirmation was armed; review again before confirming."
                .to_string()
        }
        PlanReviewMessage::ReviewUnverifiedRevision => {
            "Review revision is unverified; refreshing latest decision before confirming."
                .to_string()
        }
        PlanReviewMessage::ReviewUnverifiedPressRefresh => {
            "Review revision could not be verified; press r to refresh before confirming."
                .to_string()
        }
        PlanReviewMessage::ReviewSnapshotLagsLive => {
            "Review snapshot lags live run; refreshing latest decision.".to_string()
        }
        PlanReviewMessage::NoteSaved => "Note saved.".to_string(),
        PlanReviewMessage::ResyncIncomplete => "Resync incomplete; press r to retry.".to_string(),
        PlanReviewMessage::GateResolvedExternally => {
            "Gate resolved externally; review is now read-only.".to_string()
        }
        PlanReviewMessage::SuspendedDisarmed => {
            "Suspended; re-arm confirmation after returning.".to_string()
        }
        PlanReviewMessage::ReadRemainingConsequences { keys } => {
            format!("Read remaining consequences ({keys})")
        }
        PlanReviewMessage::QuestionChoiceOutOfRange(digit) => {
            format!(
                "Choice {digit} is out of range for this question (press d to switch digits to decision options)."
            )
        }
    }
}

/// Gate state displayed at the bottom of the Plan Review 2-step confirmation footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmFooterStatus<'a> {
    DaemonOffline,
    Resyncing,
    TerminalUnfocused,
    RevisionUnverified,
    /// Unread consequences remain; `keys` scroll them in the state the field is in.
    ReadRemaining {
        remaining: usize,
        sep: &'a str,
        keys: &'a str,
    },
    Ready,
}

/// Formats the title banner of the Plan Review 2-step confirmation footer.
#[must_use]
pub fn format_confirm_footer_title(ordinal: usize, option: &str) -> String {
    format!(" Confirm [{ordinal}] {option} ")
}

/// Formats the optional note input line inside the Plan Review 2-step confirmation footer.
#[must_use]
pub fn format_confirm_note_prompt(before: &str, after: &str) -> String {
    format!("Note (optional): {before}|{after}")
}

/// Formats the amount input line of a `grant` inside the Plan Review 2-step confirmation footer:
/// the option's words, so the person confirms what they read, then the amount as typed.
#[must_use]
pub fn format_confirm_amount_prompt(
    entry: &DecisionMenuEntry,
    before: &str,
    after: &str,
) -> String {
    format!("{}: {before}|{after}", option_label(entry))
}

/// Formats the bottom gate status prompt of the Plan Review 2-step confirmation footer.
#[must_use]
pub fn format_confirm_footer_status(status: ConfirmFooterStatus<'_>) -> String {
    match status {
        ConfirmFooterStatus::DaemonOffline => "Daemon offline: confirmation blocked.".to_string(),
        ConfirmFooterStatus::Resyncing => {
            "Resyncing live stream: wait for catch-up before confirming.".to_string()
        }
        ConfirmFooterStatus::TerminalUnfocused => {
            "Terminal unfocused: focus window before confirming.".to_string()
        }
        ConfirmFooterStatus::RevisionUnverified => {
            "Review revision unverified: wait for refresh before confirming.".to_string()
        }
        ConfirmFooterStatus::ReadRemaining {
            remaining,
            sep,
            keys,
        } => {
            format!("Read remaining consequences {sep} {keys} ({remaining} more)")
        }
        ConfirmFooterStatus::Ready => "Enter confirm decision | Esc cancel".to_string(),
    }
}

/// Formats the validation refusal message when required decision questions remain unanswered.
#[must_use]
pub fn format_missing_required_questions(missing_ids: &[String]) -> String {
    let noun = if missing_ids.len() == 1 {
        "required question"
    } else {
        "required questions"
    };
    format!(
        "Answer {noun} before confirming: {}",
        missing_ids.join(", ")
    )
}

/// Builds the full list of consequence disclosure lines shown in a Plan Review
/// 2-step confirmation footer so routing, proof restrictions, accepted major
/// findings, and unopened places stay owned by `yunta-render`.
#[must_use]
pub fn format_confirm_consequences(
    ordinal: usize,
    entry: &DecisionMenuEntry,
    view: &DecisionView,
    unopened_places: &[String],
) -> Vec<String> {
    format_confirm_consequences_with_answers(
        ordinal,
        entry,
        view,
        unopened_places,
        None,
        ChosenBy::Id,
    )
}

/// Builds the full list of consequence disclosure lines shown in a Plan Review
/// 2-step confirmation footer, including answered structured question counts when present.
#[must_use]
pub fn format_confirm_consequences_with_answers(
    ordinal: usize,
    entry: &DecisionMenuEntry,
    view: &DecisionView,
    unopened_places: &[String],
    answered_questions: Option<(usize, usize)>,
    chosen_by: ChosenBy,
) -> Vec<String> {
    let mut lines = vec![format_menu_entry(ordinal, entry, view, chosen_by)];
    if view.kind == yunta_domain::event::DecisionKind::Failure {
        match entry.option.as_str() {
            "retry" => lines.push(format!(
                "Repeat {} on the same commit. It can fail again.",
                view.node
            )),
            "stop" => lines.push("Stop this run and keep the failure in its history.".into()),
            _ => {}
        }
    }
    if let Some((answered, total)) = answered_questions {
        if total > 0 {
            let noun = if total == 1 { "question" } else { "questions" };
            lines.push(format!("Answered {answered} of {total} {noun}."));
        }
    }
    for dest in &entry.note_routing {
        let anchor = match dest.passage {
            Some(p) => format!("{} (lines {}..{})", dest.part, p.start, p.end),
            None => dest.part.to_string(),
        };
        let target = match (&dest.target_kind[..], dest.target_name.as_deref()) {
            ("no_session" | "none", _) => "reaches no session".to_string(),
            (kind, Some(name)) => format!("{kind} `{name}`"),
            (kind, None) => kind.to_string(),
        };
        lines.push(format!("Note {anchor} -> {target}."));
        if dest.builder_cannot_edit_proof {
            lines.push(format!(
                "Warning: builder cannot edit proof files for {anchor}; adjust the plan to change proofs."
            ));
        }
    }
    let open_majors: Vec<&FindingView> = view
        .findings
        .iter()
        .filter(|f| {
            !f.settled
                && matches!(
                    f.severity,
                    FindingSeverity::Major | FindingSeverity::Blocking
                )
        })
        .collect();
    if entry.to_node.is_none() && !open_majors.is_empty() {
        for f in open_majors {
            lines.push(format!(
                "Accepts {}: {} ({}).",
                finding_severity_label(f.severity),
                f.summary,
                f.id
            ));
        }
    }
    if !view.operation_inputs.is_empty() {
        for (key, value) in &view.operation_inputs {
            lines.push(format!(
                "Operation input: {}",
                format_operation_input_entry(key, value)
            ));
        }
    }
    if !unopened_places.is_empty() {
        let label = if unopened_places.len() == 1 {
            "Unopened place"
        } else {
            "Unopened places"
        };
        lines.push(format!("{label}: {}.", unopened_places.join(", ")));
    }
    lines
}

/// Human-facing label for [`NoteState`].
#[must_use]
pub const fn note_state_label(state: NoteState) -> &'static str {
    match state {
        NoteState::Pending => "pending",
        NoteState::WaitingForTask => "waiting for task",
        NoteState::Carried => "carried",
        NoteState::ReachedNoSession => "reached no session",
    }
}

/// Human-facing label for [`FindingSeverity`].
#[must_use]
pub const fn finding_severity_label(sev: FindingSeverity) -> &'static str {
    match sev {
        FindingSeverity::Note => "note",
        FindingSeverity::Minor => "minor",
        FindingSeverity::Major => "major",
        FindingSeverity::Blocking => "blocking",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::TaskChange;
    use yunta_domain::id::TaskId;
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::PreflightMode;
    use yunta_protocol::views::{ExecutionPlan, PreflightIssue, PreflightIssueKind, RunOutline};

    fn told(command: &str, refused: &ProtocolError) -> Vec<String> {
        lines_after_command(command, Err(refused))
    }

    #[test]
    fn a_refusal_names_its_command_and_says_each_line_of_its_fix() {
        let busy = ProtocolError::refused("parallel_runs", "wait for an active run to finish");
        assert_eq!(
            told("/yunta resume", &busy),
            [
                "refused [parallel_runs]: /yunta resume",
                "fix: wait for an active run to finish",
            ]
        );

        let usage = "unexpected argument '--now' found\n\n  Usage: /yunta stop\n";
        let unread = ProtocolError::new(ErrorCode::Invalid, Some("command_parse"), usage);
        assert_eq!(
            told("/yunta stop --now", &unread),
            [
                "invalid [command_parse]: /yunta stop --now",
                "fix: unexpected argument '--now' found",
                "Usage: /yunta stop",
            ]
        );

        let bare = ProtocolError::new(ErrorCode::Conflict, None, "");
        assert_eq!(told("/yunta stop", &bare), ["conflict: /yunta stop"]);
    }

    #[test]
    fn a_refusal_repeats_the_start_of_a_long_command() {
        let refused = ProtocolError::refused("parallel_runs", "");
        let fits = format!("/yunta say {}", "a".repeat(109));
        assert_eq!(
            told(&fits, &refused),
            [format!("refused [parallel_runs]: {fits}")]
        );
        assert_eq!(
            told(&format!("{fits}b"), &refused),
            [format!("refused [parallel_runs]: {fits}...")]
        );
    }

    #[test]
    fn a_refused_start_says_every_issue_with_its_fix() {
        let issue = |message: &str, fix: &str| PreflightIssue {
            kind: PreflightIssueKind::BaseRefInvalid,
            message: message.into(),
            fix: fix.into(),
            remediation: None,
        };
        let report = PreflightReport {
            outline: RunOutline::default(),
            execution: ExecutionPlan::default(),
            mode: PreflightMode::Launch,
            target: None,
            workflow: "fix".into(),
            base_sha: None,
            warnings: Vec::new(),
            issues: vec![
                issue("no commit is named `nope`", "name a branch"),
                issue("the workflow asks for `request`", ""),
            ],
            project_initialized: true,
            inputs: Vec::new(),
        };
        assert_eq!(
            told("/yunta run fix", &report.refusal().unwrap()),
            [
                "refused [preflight_blocked]: /yunta run fix",
                "no commit is named `nope`",
                "fix: name a branch",
                "the workflow asks for `request`",
            ]
        );
    }

    #[test]
    fn a_command_that_applied_nothing_to_tell_says_nothing() {
        let nothing = Applied::default();
        assert!(lines_after_command("/yunta stop", Ok(&nothing)).is_empty());
    }

    #[test]
    fn brief_distinguishes_forwarded_notes_and_skips_withheld_choices() {
        let mut view = crate::stories::sample_plan_review_decision();
        let brief = review_brief(&view);
        assert!(brief.choices[0].contains("1 task)"));
        assert!(brief.choices[0].contains("forwards 1 note"));
        assert!(!brief.choices[0].contains("no session"));

        view.menu[0].note_routing[0].target_kind = "no_session".into();
        view.menu[1].offered = false;
        let restricted = review_brief(&view);
        assert_eq!(restricted.choices.len(), 1);
        assert!(restricted.choices[0].contains("1 note stays in this review"));
        view.open = false;
        assert!(review_brief(&view).choices.is_empty());
    }

    #[test]
    fn finding_relates_to_task_matches_exact_id_and_change_path_without_substring_false_positives()
    {
        let task = TaskItem {
            id: TaskId::parse("auth").unwrap(),
            title: "Auth".into(),
            depends_on: Vec::new(),
            criteria: Vec::new(),
            unproven: None,
            uses: Vec::new(),
            changes: vec![TaskChange {
                at: "src/auth.rs".into(),
                what: "Fix auth".into(),
                code: None,
            }],
            notes: None,
            invariants: Vec::new(),
            scope: Vec::new(),
        };
        let make_finding = |loc: &str| FindingView {
            id: "F-1".into(),
            severity: FindingSeverity::Major,
            summary: "check".into(),
            location: Some(loc.into()),
            settled: false,
            proposed_criterion: None,
            answer: None,
        };
        assert!(finding_relates_to_task(&make_finding("task:auth"), &task));
        assert!(finding_relates_to_task(
            &make_finding("proof:auth:1"),
            &task
        ));
        assert!(finding_relates_to_task(&make_finding("src/auth.rs"), &task));
        assert!(!finding_relates_to_task(
            &make_finding("task:auth-refresh"),
            &task
        ));
        assert!(!finding_relates_to_task(
            &make_finding("src/oauth.rs"),
            &task
        ));
    }

    #[test]
    fn rust_syn_folding_handles_braces_in_strings_raw_strings_chars_comments_and_multiline_sig() {
        let source = "\
pub fn helper_with_braces(
    input: &str,
) -> String {
    let a = \"}\";
    let b = r#\"} not end\"#;
    let c = '}';
    // } line comment
    /* } nested /* { */ */
    format!(\"{input}{a}{b}{c}\")
}

#[tokio::test]
async fn verifies_helper() {
    assert!(!helper_with_braces(\"ok\").is_empty());
}
";
        let rows = fold_proof_file("tests/proof.rs", source, &BTreeSet::new());
        assert!(
            rows.iter()
                .any(|r| matches!(r, CodeRow::Folded { summary } if summary.contains("pub fn helper_with_braces(") && summary.contains("9 lines"))),
            "expected entire 10-line helper folded accurately: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| matches!(r, CodeRow::Source { number: 12, text, .. } if text == "#[tokio::test]")),
            "test attribute after helper must keep original line 12: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| matches!(r, CodeRow::Source { number: 14, text, .. } if text.contains("assert!"))),
            "test body must remain unfolded at line 14: {rows:?}"
        );
    }

    #[test]
    fn go_and_script_folding_ignores_braces_in_raw_strings_templates_and_comments() {
        let go_src = "\
func makeFixture(
    name string,
) string {
    raw := `}`
    quoted := \"}\"
    // }
    return raw + quoted + name
}

func TestFixture(t *testing.T) {
    _ = makeFixture(\"x\")
}
";
        let go_rows = fold_proof_file("pkg/proof_test.go", go_src, &BTreeSet::new());
        assert!(
            go_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Folded { summary } if summary.contains("7 lines"))),
            "expected Go helper with raw backtick brace to fold cleanly: {go_rows:?}"
        );
        assert!(
            go_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Source { number: 10, text, .. } if text.starts_with("func TestFixture"))),
            "Go test function must stay unfolded at line 10: {go_rows:?}"
        );

        let ts_src = "\
export function buildFixture(
    label: string,
): string {
    const tpl = `} ${label} {`;
    /* } */
    return tpl;
}

test('works', () => {
    buildFixture('ok');
});
";
        let ts_rows = fold_proof_file("tests/proof.test.ts", ts_src, &BTreeSet::new());
        assert!(
            ts_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Folded { summary } if summary.contains("6 lines"))),
            "expected TS helper with template literal braces to fold cleanly: {ts_rows:?}"
        );
        assert!(
            ts_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Source { number: 9, text, .. } if text.starts_with("test("))),
            "TS test block must stay unfolded at line 9: {ts_rows:?}"
        );
    }

    #[test]
    fn python_folding_handles_multiline_signature_and_column_zero_triple_quoted_strings() {
        let py_src = "\
def build_payload(
    name: str,
) -> str:
    doc = \"\"\"line one
column zero inside docstring
\"\"\"
    return doc + name

def test_payload():
    assert build_payload('x')
";
        let py_rows = fold_proof_file("tests/test_proof.py", py_src, &BTreeSet::new());
        assert!(
            py_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Folded { summary } if summary.contains("6 lines"))),
            "expected Python helper with column-0 triple-quoted string to fold completely: {py_rows:?}"
        );
        assert!(
            py_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Source { number: 9, text, .. } if text.starts_with("def test_payload"))),
            "Python test_ function must stay unfolded at line 9: {py_rows:?}"
        );
    }

    #[test]
    fn finding_relates_to_task_matches_exact_task_prefixes_and_file_line_without_cross_task_collision(
    ) {
        use yunta_domain::document::TaskChange;
        use yunta_domain::id::TaskId;

        let task1 = TaskItem {
            id: TaskId::parse("t1").unwrap(),
            title: "Task 1".into(),
            scope: vec!["src/auth.rs".into()],
            criteria: Vec::new(),
            changes: vec![TaskChange {
                at: "src/auth.rs".into(),
                what: "update auth".into(),
                code: None,
            }],
            uses: Vec::new(),
            depends_on: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
        };
        let mk = |loc: &str| FindingView {
            id: "f1".into(),
            severity: FindingSeverity::Major,
            summary: "check".into(),
            location: Some(loc.into()),
            settled: false,
            proposed_criterion: None,
            answer: None,
        };

        assert!(finding_relates_to_task(&mk("task:t1"), &task1));
        assert!(finding_relates_to_task(
            &mk("change:t1:src/auth.rs"),
            &task1
        ));
        assert!(finding_relates_to_task(&mk("src/auth.rs:42"), &task1));
        assert!(finding_relates_to_task(&mk("src/auth.rs:10-20"), &task1));
        assert!(!finding_relates_to_task(&mk("task:t10"), &task1));
        assert!(
            !finding_relates_to_task(&mk("change:t2:src/auth.rs"), &task1),
            "must not false-positive when location explicitly targets another task id"
        );
    }

    #[test]
    fn quote_operation_input_escapes_control_ansi_bidi_and_preserves_boundaries() {
        assert_eq!(quote_operation_input("42"), "\"42\"");
        assert_eq!(quote_operation_input(""), "\"\"");
        assert_eq!(quote_operation_input(" 42 "), "\" 42 \"");
        assert_eq!(quote_operation_input("a\"b\\c"), "\"a\\\"b\\\\c\"");

        let untrusted = "ok\n\r\t\0\x08\x1b[31mFAKE\x1b[0m\u{202e}spoof\u{2066}";
        let quoted = quote_operation_input(untrusted);
        assert_eq!(
            quoted,
            "\"ok\\n\\r\\t\\0\\u{8}\\u{1b}[31mFAKE\\u{1b}[0m\\u{202e}spoof\\u{2066}\""
        );
        assert!(!quoted.chars().any(|c| c.is_control()));
        assert!(!quoted.contains('\x1b'));
        assert!(!quoted.contains('\u{202e}'));

        assert_eq!(format_operation_input_key("order-id"), "order-id");
        assert_eq!(format_operation_input_key("bad\nkey"), "\"bad\\nkey\"");
        assert_eq!(format_operation_input_key(""), "\"\"");
    }

    #[test]
    fn render_decision_shows_unclipped_quoted_operation_inputs_when_present_and_omits_when_absent()
    {
        use surco_cli::{ColorDepth, GlyphSet, Terminal};
        use surco_tokens::Theme;
        use yunta_domain::event::DecisionKind;
        use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId};

        let long_tail = "END_SENTINEL_987654321";
        let long_value = format!("START_{}_{long_tail}", "x".repeat(180));
        let mut inputs = BTreeMap::new();
        inputs.insert("order-id".to_string(), "42".to_string());
        inputs.insert(
            "note".to_string(),
            "check\n\x1b[31mFAKE\x1b[0m\u{202e}tail".to_string(),
        );
        inputs.insert("payload".to_string(), long_value.clone());

        let view = DecisionView {
            id: DecisionId::example(),
            run: RunId::example(),
            kind: DecisionKind::Gate,
            node: NodePath::parse("untrusted-entry").unwrap(),
            open: true,
            question: "Approve untrusted external input before opening any agent session?".into(),
            menu: vec![DecisionMenuEntry {
                option: OptionId::parse("approve").unwrap(),
                offered: true,
                not_offered_reason: None,
                to_node: None,
                next_round: None,
                max_rounds: None,
                next_nodes: Vec::new(),
                next_task_count: None,
                settles_findings: BTreeMap::new(),
                note_routing: Vec::new(),
                recommended: false,
                label: None,
                grant: None,
            }],
            recommendation: None,
            plan: None,
            questions: None,
            document_deliverers: BTreeMap::new(),
            base_criteria: Vec::new(),
            proof_files: BTreeMap::new(),
            diff_files: BTreeMap::new(),
            findings: Vec::new(),
            notes: Vec::new(),
            previous_round: None,
            resolved_option: None,
            resolved_text: None,
            operation_inputs: inputs,
            launch_issues: Vec::new(),
            config_drift: None,
            stopped_on: None,
        };

        let doc = render_decision(&view);
        let term =
            Terminal::new(80, Theme::dark(), ColorDepth::Plain, GlyphSet::Ascii, false).draw(&doc);
        let md = surco_markdown::page(&doc);

        let inputs_pos = term
            .find("Operation inputs")
            .expect("Operation inputs heading must render");
        let options_pos = term.find("options").expect("options heading must render");
        assert!(
            inputs_pos < options_pos,
            "Operation inputs must appear before approval options:\n{term}"
        );
        assert!(!term.contains('\x1b'), "raw ESC must not appear:\n{term}");
        assert!(
            !term.contains('\u{202e}'),
            "raw bidi RLO must not appear:\n{term}"
        );
        assert!(!md.contains('\x1b'), "raw ESC must not appear in md:\n{md}");

        let term_joined: String = term.lines().map(str::trim).collect();
        for needle in [
            "order-id = \"42\"",
            "note = \"check\\n\\u{1b}[31mFAKE\\u{1b}[0m\\u{202e}tail\"",
            long_tail,
            &format!("\"{long_value}\""),
        ] {
            assert!(
                term_joined.contains(needle),
                "missing `{needle}` in wrapped terminal output:\n{term}"
            );
        }
        for md_needle in [
            "`order-id` = `\"42\"`",
            "`note` = `\"check\\n\\u{1b}[31mFAKE\\u{1b}[0m\\u{202e}tail\"`",
            &format!("`payload` = `\"{long_value}\"`"),
        ] {
            assert!(
                md.contains(md_needle),
                "missing `{md_needle}` in markdown output:\n{md}"
            );
        }

        let consequences = format_confirm_consequences_with_answers(
            1,
            &view.menu[0],
            &view,
            &[],
            None,
            ChosenBy::Id,
        );
        assert!(consequences
            .iter()
            .any(|line| line.contains("order-id = \"42\"")));
        assert!(consequences
            .iter()
            .any(|line| line.contains("\\u{1b}[31mFAKE\\u{1b}[0m")));
        assert!(consequences.iter().any(|line| line.contains(long_tail)));

        let mut empty_view = view;
        empty_view.operation_inputs.clear();
        let empty_doc = render_decision(&empty_view);
        let empty_term =
            Terminal::new(80, Theme::dark(), ColorDepth::Plain, GlyphSet::Ascii, false)
                .draw(&empty_doc);
        let empty_md = surco_markdown::page(&empty_doc);
        assert!(
            !empty_term.contains("Operation inputs"),
            "empty operation_inputs must not render section:\n{empty_term}"
        );
        assert!(!empty_md.contains("Operation inputs"), "{empty_md}");
        let empty_consequences = format_confirm_consequences_with_answers(
            1,
            &empty_view.menu[0],
            &empty_view,
            &[],
            None,
            ChosenBy::Id,
        );
        assert!(
            !empty_consequences
                .iter()
                .any(|line| line.contains("Operation input:")),
            "{empty_consequences:?}"
        );
    }
}
