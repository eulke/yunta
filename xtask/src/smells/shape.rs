//! Reading the AST and string shape of Rust source files via `syn` and a
//! local Rust lexical masker.

use syn::meta::ParseNestedMeta;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprAsync, ExprCall, ExprClosure, ExprMethodCall, ExprPath, ImplItemFn,
    ItemFn, ItemImpl, ItemMod, Meta, TraitItemFn,
};

/// Returns `true` when `attrs` carries a test-only `#[cfg(...)]` predicate
/// (`#[cfg(test)]` or `#[cfg(all(..., test, ...))]`, excluding `not(...)` and `any(...)`).
pub(super) fn is_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let Meta::List(ref list) = attr.meta else {
            return false;
        };
        let mut found_test = false;
        // best-effort: non-standard cfg meta syntax simply does not match `#[cfg(test)]`.
        let _ = list.parse_nested_meta(|meta| {
            if cfg_meta_requires_test(&meta) {
                found_test = true;
            }
            Ok(())
        });
        found_test
    })
}

fn cfg_meta_requires_test(meta: &ParseNestedMeta<'_>) -> bool {
    if meta.path.is_ident("test") {
        return true;
    }
    if meta.path.is_ident("all") {
        let mut inner_test = false;
        // best-effort: inspect all predicates inside `all(...)`.
        let _ = meta.parse_nested_meta(|nested| {
            if cfg_meta_requires_test(&nested) {
                inner_test = true;
            }
            Ok(())
        });
        return inner_test;
    }
    // Consume nested token groups or `= value` on other predicates (such as `not(...)`,
    // `any(...)`, `feature = "..."`) so `parse_nested_meta` advances cleanly without
    // treating non-test predicates as test-only.
    if meta.input.peek(syn::token::Paren) {
        // best-effort: consume nested meta group on non-`all` predicates.
        let _ = meta.parse_nested_meta(|nested| {
            cfg_meta_skip(&nested);
            Ok(())
        });
    } else if meta.input.peek(syn::Token![=]) {
        // best-effort: consume `= expr` on key-value cfg predicates.
        let _ = meta.value().and_then(|v| v.parse::<syn::Lit>());
    }
    false
}

fn cfg_meta_skip(meta: &ParseNestedMeta<'_>) {
    if meta.input.peek(syn::token::Paren) {
        // best-effort: advance over nested meta tokens.
        let _ = meta.parse_nested_meta(|nested| {
            cfg_meta_skip(&nested);
            Ok(())
        });
    } else if meta.input.peek(syn::Token![=]) {
        // best-effort: advance over key-value cfg literal.
        let _ = meta.value().and_then(|v| v.parse::<syn::Lit>());
    }
}

/// A source file with inline `#[cfg(test)]` modules blanked so production
/// counters inspect only production code while preserving 1-based line numbers.
pub(super) fn production_only(text: &str) -> String {
    let mask = test_mod_mask(text);
    text.lines()
        .zip(mask)
        .map(|(line, in_test)| {
            if in_test {
                String::new()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every line of `source`, read as Rust, with comments and literals turned to spaces.
pub(super) fn code_lines(source: &str) -> Vec<String> {
    mask_rust_comments_and_literals(source)
        .lines()
        .map(str::to_string)
        .collect()
}

/// Replaces Rust comments, string literals, raw strings, and character/byte
/// literals with ASCII spaces while preserving newlines and Rust lifetimes.
pub(super) fn mask_rust_comments_and_literals(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;

    while let Some(&b) = bytes.get(i) {
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while let Some(&c) = bytes.get(i) {
                if c == b'\n' {
                    break;
                }
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            out.push_str("  ");
            i += 2;
            let mut depth = 1usize;
            while depth > 0 {
                let Some(&c) = bytes.get(i) else {
                    break;
                };
                if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    out.push_str("  ");
                    i += 2;
                    depth = depth.saturating_add(1);
                } else if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    out.push_str("  ");
                    i += 2;
                    depth -= 1;
                } else if c == b'\n' {
                    out.push('\n');
                    i += 1;
                } else {
                    out.push(' ');
                    i += 1;
                }
            }
            continue;
        }
        if let Some((hashes, body_start)) = try_raw_string_start(bytes, i) {
            for _ in i..body_start {
                out.push(' ');
            }
            i = body_start;
            while let Some(&c) = bytes.get(i) {
                if c == b'"'
                    && bytes
                        .get(i + 1..i + 1 + hashes)
                        .is_some_and(|slice| slice.iter().all(|&h| h == b'#'))
                {
                    for _ in 0..=hashes {
                        out.push(' ');
                    }
                    i += 1 + hashes;
                    break;
                }
                if c == b'\n' {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                i += 1;
            }
            continue;
        }
        if (b == b'b' || b == b'c')
            && bytes.get(i + 1) == Some(&b'"')
            && !is_ident_continue_before(bytes, i)
        {
            out.push(' ');
            i += 1;
            i = mask_quoted_string(bytes, i, &mut out);
            continue;
        }
        if b == b'"' {
            i = mask_quoted_string(bytes, i, &mut out);
            continue;
        }
        if b == b'b' && bytes.get(i + 1) == Some(&b'\'') && !is_ident_continue_before(bytes, i) {
            if let Some(end_idx) = try_char_literal_end(bytes, i + 1) {
                for &c in bytes.get(i..end_idx).unwrap_or_default() {
                    out.push(if c == b'\n' { '\n' } else { ' ' });
                }
                i = end_idx;
                continue;
            }
        }
        if b == b'\'' {
            if let Some(end_idx) = try_char_literal_end(bytes, i) {
                for &c in bytes.get(i..end_idx).unwrap_or_default() {
                    out.push(if c == b'\n' { '\n' } else { ' ' });
                }
                i = end_idx;
                continue;
            }
        }
        if let Some(ch) = source.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn is_ident_continue_before(bytes: &[u8], idx: usize) -> bool {
    idx.checked_sub(1)
        .and_then(|prev| bytes.get(prev))
        .is_some_and(|&p| p.is_ascii_alphanumeric() || p == b'_')
}

fn try_raw_string_start(bytes: &[u8], idx: usize) -> Option<(usize, usize)> {
    if is_ident_continue_before(bytes, idx) {
        return None;
    }
    let first = *bytes.get(idx)?;
    let r_pos = match first {
        b'r' => idx,
        b'b' | b'c' if bytes.get(idx + 1) == Some(&b'r') => idx + 1,
        _ => return None,
    };
    let mut j = r_pos + 1;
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

fn mask_quoted_string(bytes: &[u8], start: usize, out: &mut String) -> usize {
    out.push(' ');
    let mut i = start + 1;
    while let Some(&c) = bytes.get(i) {
        if c == b'\\' {
            out.push(' ');
            i += 1;
            if let Some(&esc) = bytes.get(i) {
                out.push(if esc == b'\n' { '\n' } else { ' ' });
                i += 1;
            }
        } else if c == b'"' {
            out.push(' ');
            i += 1;
            break;
        } else {
            out.push(if c == b'\n' { '\n' } else { ' ' });
            i += 1;
        }
    }
    i
}

fn try_char_literal_end(bytes: &[u8], quote_idx: usize) -> Option<usize> {
    let next = *bytes.get(quote_idx + 1)?;
    if next == b'\\' {
        let mut j = quote_idx + 2;
        while let Some(&ch) = bytes.get(j) {
            if ch == b'\'' {
                return Some(j + 1);
            }
            if ch == b'\n' {
                return None;
            }
            if ch == b'\\' {
                j += 2;
            } else {
                j += 1;
            }
        }
        None
    } else if next == b'\'' || next == b'\n' {
        None
    } else {
        // Handle single ASCII or UTF-8 scalar char literal.
        let rest = std::str::from_utf8(bytes.get(quote_idx + 1..)?).ok()?;
        let ch = rest.chars().next()?;
        let close = quote_idx + 1 + ch.len_utf8();
        if bytes.get(close) == Some(&b'\'') {
            Some(close + 1)
        } else {
            None
        }
    }
}

/// One flag per line: whether it sits inside a `#[cfg(test)] mod ... { ... }` block,
/// located via `syn` AST spans.
pub(super) fn test_mod_mask(text: &str) -> Vec<bool> {
    let line_count = text.lines().count();
    let mut mask = vec![false; line_count];
    let Ok(file) = syn::parse_file(text) else {
        return mask;
    };

    struct TestModMasker<'a> {
        mask: &'a mut [bool],
    }

    impl<'ast> Visit<'ast> for TestModMasker<'_> {
        fn visit_item_mod(&mut self, node: &'ast ItemMod) {
            if is_cfg_test(&node.attrs) && node.content.is_some() {
                let start = node.span().start().line.saturating_sub(1);
                let end = node.span().end().line.saturating_sub(1);
                for flag in self.mask.iter_mut().take(end + 1).skip(start) {
                    *flag = true;
                }
                return;
            }
            visit::visit_item_mod(self, node);
        }
    }

    let mut masker = TestModMasker { mask: &mut mask };
    masker.visit_file(&file);
    mask
}

/// Counts `std::fs::` calls inside `async fn` / `async` blocks without a
/// `// blocking:` line directly above or an enclosing `spawn_blocking(...)` call,
/// evaluated on the `syn` AST.
pub(super) fn sync_fs_in_async(source: &str) -> usize {
    let Ok(file) = syn::parse_file(source) else {
        return 0;
    };
    let lines: Vec<&str> = source.lines().collect();

    struct SyncFsVisitor<'a> {
        lines: &'a [&'a str],
        async_depth: usize,
        spawn_blocking_depth: usize,
        violations: usize,
    }

    impl<'a> SyncFsVisitor<'a> {
        fn has_blocking_justification(&self, one_based_line: usize) -> bool {
            let idx = one_based_line.saturating_sub(1);
            idx > 0
                && self
                    .lines
                    .get(idx - 1)
                    .is_some_and(|prev| prev.trim_start().starts_with("// blocking:"))
        }
    }

    impl<'ast> Visit<'ast> for SyncFsVisitor<'_> {
        fn visit_item_mod(&mut self, node: &'ast ItemMod) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            visit::visit_item_mod(self, node);
        }

        fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            visit::visit_item_impl(self, node);
        }

        fn visit_item_fn(&mut self, node: &'ast ItemFn) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            let is_async = node.sig.asyncness.is_some();
            if is_async {
                self.async_depth += 1;
            }
            visit::visit_item_fn(self, node);
            if is_async {
                self.async_depth -= 1;
            }
        }

        fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            let is_async = node.sig.asyncness.is_some();
            if is_async {
                self.async_depth += 1;
            }
            visit::visit_impl_item_fn(self, node);
            if is_async {
                self.async_depth -= 1;
            }
        }

        fn visit_trait_item_fn(&mut self, node: &'ast TraitItemFn) {
            if is_cfg_test(&node.attrs) || node.default.is_none() {
                return;
            }
            let is_async = node.sig.asyncness.is_some();
            if is_async {
                self.async_depth += 1;
            }
            visit::visit_trait_item_fn(self, node);
            if is_async {
                self.async_depth -= 1;
            }
        }

        fn visit_expr_async(&mut self, node: &'ast ExprAsync) {
            self.async_depth += 1;
            visit::visit_expr_async(self, node);
            self.async_depth -= 1;
        }

        fn visit_expr_closure(&mut self, node: &'ast ExprClosure) {
            let is_async = node.asyncness.is_some();
            if is_async {
                self.async_depth += 1;
            }
            visit::visit_expr_closure(self, node);
            if is_async {
                self.async_depth -= 1;
            }
        }

        fn visit_expr_call(&mut self, node: &'ast ExprCall) {
            let is_spawn_blocking = matches!(
                node.func.as_ref(),
                Expr::Path(p)
                    if p.path
                        .segments
                        .last()
                        .is_some_and(|seg| seg.ident == "spawn_blocking")
            );
            if is_spawn_blocking {
                self.spawn_blocking_depth += 1;
                visit::visit_expr_call(self, node);
                self.spawn_blocking_depth -= 1;
                return;
            }
            visit::visit_expr_call(self, node);
        }

        fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
            if node.method == "spawn_blocking" {
                self.spawn_blocking_depth += 1;
                visit::visit_expr_method_call(self, node);
                self.spawn_blocking_depth -= 1;
                return;
            }
            visit::visit_expr_method_call(self, node);
        }

        fn visit_expr_path(&mut self, node: &'ast ExprPath) {
            if self.async_depth > 0 && self.spawn_blocking_depth == 0 {
                let segs: Vec<String> = node
                    .path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect();
                let is_std_fs = segs.windows(2).any(|pair| pair == ["std", "fs"]);
                if is_std_fs && !self.has_blocking_justification(node.span().start().line) {
                    self.violations += 1;
                }
            }
            visit::visit_expr_path(self, node);
        }
    }

    let mut visitor = SyncFsVisitor {
        lines: &lines,
        async_depth: 0,
        spawn_blocking_depth: 0,
        violations: 0,
    };
    visitor.visit_file(&file);
    visitor.violations
}

/// Minimum consecutive spaces inside a string literal that indicate a lost `\`
/// line continuation rather than intentional column spacing.
const LOST_CONTINUATION_SPACES: usize = 8;

/// Whether `line` carries a string literal with eight or more interior spaces.
pub(super) fn has_inner_space_run(line: &str) -> bool {
    if line.trim_start().starts_with("//") {
        return false;
    }
    let Some(open) = line.find('"') else {
        return false;
    };
    let bytes = line.as_bytes();
    let mut i = open + 1;
    while let Some(&byte) = bytes.get(i) {
        if byte != b' ' {
            i += 1;
            continue;
        }
        let start = i;
        while bytes.get(i) == Some(&b' ') {
            i += 1;
        }
        let before = start.checked_sub(1).and_then(|j| bytes.get(j));
        let after_escape = start >= 2 && bytes.get(start - 2..start) == Some(b"\\n".as_slice());
        let visible_before = before.is_some_and(|&b| b != b'"' && b != b'\\');
        let visible_after = bytes.get(i).is_some_and(|&b| b != b'"');
        if i - start >= LOST_CONTINUATION_SPACES && visible_before && !after_escape && visible_after
        {
            return true;
        }
    }
    false
}

/// Whether `line` contains an em or en dash outside a comment.
pub(super) fn has_dash(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") {
        return false;
    }
    let code = trimmed.split(" // ").next().unwrap_or(trimmed);
    code.contains(['\u{2014}', '\u{2013}'])
}

/// Whether `line` is a doc comment carrying an em or en dash (rendered as CLI help).
pub(super) fn has_doc_dash(line: &str) -> bool {
    line.trim_start().starts_with("///") && line.contains(['\u{2014}', '\u{2013}'])
}

/// Whether `line` hedges a count with a parenthesized plural (`file(s)`, `child(ren)`).
pub(super) fn has_parenthesized_plural(line: &str) -> bool {
    if line.trim_start().starts_with("//") {
        return false;
    }
    line.match_indices('(').any(|(at, _)| {
        let after = line.get(at + 1..).unwrap_or("");
        let plural = ["s)", "es)", "ies)", "ren)"]
            .iter()
            .any(|ending| after.starts_with(ending));
        if !plural {
            return false;
        }
        let before = line.get(..at).unwrap_or("");
        let word = before
            .trim_end_matches(|c: char| c.is_ascii_lowercase() || c == '-')
            .len();
        word < at
            && before
                .get(..word)
                .and_then(|prefix| prefix.chars().last())
                .is_none_or(char::is_whitespace)
    })
}

/// Whether `line` uses `{:?}` or `{:#?}` in text reaching a person or an agent.
pub(super) fn has_debug_format(line: &str) -> bool {
    let code = line.trim_start();
    if code.starts_with("//")
        || !(code.contains(concat!(":", "?", "}")) || code.contains(concat!(":#", "?", "}")))
    {
        return false;
    }
    ![
        "assert",
        "panic!",
        "unreachable!",
        "debug!",
        "trace!",
        "tracing::",
        "todo!",
    ]
    .iter()
    .any(|developer| code.contains(developer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planted_sync_fs_in_async_detects_unjustified_call_and_respects_strings() {
        let bad = "\
async fn load() -> &'static str {
    let text = \"} not a brace {\";
    let _ = std::fs::read(text);
    text
}
trait T { async fn m(&self); }
fn sync_reader() {
    let _ = std::fs::read(\"a\");
}
";
        assert_eq!(sync_fs_in_async(bad), 1);

        let good = "\
async fn load(handle: &tokio::runtime::Handle) {
    // blocking: tiny config file
    let _ = std::fs::read(\"a\");
    let _ = tokio::task::spawn_blocking(|| std::fs::read(\"b\")).await;
    let _ = handle.spawn_blocking(|| std::fs::read(\"c\")).await;
}
";
        assert_eq!(sync_fs_in_async(good), 0);
    }

    #[test]
    fn is_cfg_test_handles_all_and_excludes_not_and_any() {
        let parse_attrs = |src: &str| {
            let file = syn::parse_file(src).unwrap();
            match &file.items[0] {
                syn::Item::Mod(m) => m.attrs.clone(),
                _ => panic!("expected mod"),
            }
        };
        assert!(is_cfg_test(&parse_attrs("#[cfg(test)] mod t {}")));
        assert!(is_cfg_test(&parse_attrs(
            "#[cfg(all(test, unix))] mod t {}"
        )));
        assert!(is_cfg_test(&parse_attrs(
            "#[cfg(all(unix, test))] mod t {}"
        )));
        assert!(!is_cfg_test(&parse_attrs("#[cfg(not(test))] mod t {}")));
        assert!(!is_cfg_test(&parse_attrs(
            "#[cfg(any(test, feature = \"foo\"))] mod t {}"
        )));
    }

    #[test]
    fn planted_string_smells_fire_on_violations() {
        assert!(has_inner_space_run(r#"    "lost        continuation""#));
        assert!(!has_inner_space_run(r#"    "normal spacing""#));
        assert!(has_dash("    \"failed \u{2014} exit 1\","));
        assert!(!has_dash("    \"failed: exit 1\","));
        assert!(has_doc_dash("    /// Runs a check \u{2014} fast."));
        assert!(has_parenthesized_plural(r#"    "found {} file(s)""#));
        assert!(!has_parenthesized_plural(r#"    let x = Some(s);"#));
        assert!(has_debug_format(r#"    format!("status: {status:?}")"#));
        assert!(!has_debug_format(
            r#"    tracing::debug!("status: {status:?}");"#
        ));
    }

    #[test]
    fn rust_lexical_masker_masks_comments_and_strings_preserving_lines_and_lifetimes() {
        let src = "\
fn demo<'a>(x: &'a str) -> usize {
    // comment with 42 and \"quote\"
    /* nested /* comment */ still comment */
    let a = \"hello \\\"world\\\" 123\";
    let b = r#\"raw \"456\"
line2\"#;
    let c = 'x';
    let d = b'\\n';
    7
}
";
        let masked = mask_rust_comments_and_literals(src);
        let lines: Vec<&str> = masked.lines().collect();
        assert_eq!(lines.len(), src.lines().count());
        assert!(lines[0].contains("fn demo<'a>(x: &'a str)"));
        assert!(lines[1].trim().is_empty());
        assert!(lines[2].trim().is_empty());
        assert!(!lines[3].contains("hello") && !lines[3].contains("123"));
        assert!(!lines[4].contains("raw") && !lines[4].contains("456"));
        assert!(!lines[5].contains("line2"));
        assert!(!lines[6].contains("'x'"));
        assert!(!lines[7].contains("b'"));
        assert_eq!(lines[8].trim(), "7");
    }
}
