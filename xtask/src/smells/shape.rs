//! Reading the shape of a Rust source file over `surco_core::code::masked`.
//!
//! Comments and string literals are blanked with Surco's lexer so braces inside
//! strings or comments never open or close a block. Function bodies are located
//! directly by brace matching over the masked text, requiring no parser crate.

/// A source file with inline `#[cfg(test)]` modules blanked so production
/// counters inspect only production code.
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
    surco_core::code::masked(source, Some(surco_core::code::Language::Rust))
        .lines()
        .map(str::to_string)
        .collect()
}

/// One flag per line: whether it sits inside a `#[cfg(test)] mod ... { ... }` block.
pub(super) fn test_mod_mask(text: &str) -> Vec<bool> {
    let lines: Vec<&str> = text.lines().collect();
    let blanked = code_lines(text);
    let mut mask = vec![false; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let line_code = blanked.get(i).map(String::as_str).unwrap_or("");
        if line_code.contains("#[cfg(test)]") {
            let mut j = i;
            let mut is_mod = false;
            while let Some(code) = blanked.get(j) {
                if code.contains(" mod ") || code.trim_start().starts_with("mod ") {
                    is_mod = true;
                }
                if code.contains('{') || code.contains(';') {
                    break;
                }
                j += 1;
            }
            if is_mod && blanked.get(j).is_some_and(|code| code.contains('{')) {
                let mut depth = 0i32;
                let mut close = lines.len().saturating_sub(1);
                for (k, line) in blanked.iter().enumerate().skip(j) {
                    depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
                    if depth <= 0 {
                        close = k;
                        break;
                    }
                }
                for flag in mask.iter_mut().take(close + 1).skip(i) {
                    *flag = true;
                }
                i = close + 1;
                continue;
            }
        }
        i += 1;
    }
    mask
}

/// The span of a function body in 0-based line numbers.
pub(super) struct Body {
    pub(super) header: usize,
    pub(super) open: usize,
    pub(super) close: usize,
}

/// Locates outermost function bodies in `source` by matching braces over the
/// lexer-masked lines.
pub(super) fn bodies(source: &str) -> Vec<Body> {
    let blanked = code_lines(source);
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(header_line) = blanked.get(i) {
        if !starts_fn_header(header_line) {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut paren = 0i32;
        let mut found_open = None;
        let mut hit_semi = false;
        while let Some(line) = blanked.get(j) {
            for ch in line.chars() {
                match ch {
                    '(' | '[' => paren += 1,
                    ')' | ']' => paren -= 1,
                    ';' if paren <= 0 => {
                        hit_semi = true;
                        break;
                    }
                    '{' if paren <= 0 => {
                        found_open = Some(j);
                        break;
                    }
                    _ => {}
                }
            }
            if hit_semi || found_open.is_some() {
                break;
            }
            j += 1;
        }
        let Some(open) = found_open else {
            i = j + 1;
            continue;
        };
        let mut depth = 0i32;
        let mut close = blanked.len().saturating_sub(1);
        for (k, line) in blanked.iter().enumerate().skip(open) {
            depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
            if depth <= 0 {
                close = k;
                break;
            }
        }
        out.push(Body {
            header: i,
            open,
            close,
        });
        i = close + 1;
    }
    out
}

fn starts_fn_header(code_line: &str) -> bool {
    let bytes = code_line.as_bytes();
    let mut from = 0;
    while let Some(rel) = code_line.get(from..).and_then(|s| s.find("fn ")) {
        let at = from + rel;
        let before_ok = at == 0
            || bytes
                .get(at - 1)
                .is_some_and(|b| !b.is_ascii_alphanumeric() && *b != b'_');
        let after = code_line.get(at + 3..).unwrap_or("").trim_start();
        let after_ident = after
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        if before_ok && after_ident {
            return true;
        }
        from = at + 3;
    }
    false
}

/// Counts `std::fs::` calls inside `async fn` bodies without a `// blocking:`
/// line directly above or an enclosing `spawn_blocking(` call.
pub(super) fn sync_fs_in_async(source: &str) -> usize {
    let lines: Vec<&str> = source.lines().collect();
    let blanked = code_lines(source);
    bodies(source)
        .iter()
        .filter(|body| {
            blanked
                .get(body.header)
                .is_some_and(|h| h.contains("async fn"))
        })
        .map(|body| {
            let mut open_parens = 0i64;
            let mut count = 0;
            let end = body.close.min(blanked.len());
            for at in (body.open + 1)..end {
                let code = blanked.get(at).map(String::as_str).unwrap_or("");
                let offload = code.find("spawn_blocking(");
                let disk = code.find("std::fs::");
                let offloaded =
                    open_parens > 0 || matches!((offload, disk), (Some(o), Some(d)) if d > o);
                let justified = at > 0
                    && lines
                        .get(at - 1)
                        .is_some_and(|prev| prev.trim_start().starts_with("// blocking:"));
                if disk.is_some() && !offloaded && !justified {
                    count += 1;
                }
                if open_parens > 0 || offload.is_some() {
                    let slice = code.get(offload.unwrap_or(0)..).unwrap_or("");
                    open_parens = (open_parens + slice.matches('(').count() as i64
                        - slice.matches(')').count() as i64)
                        .max(0);
                }
            }
            count
        })
        .sum()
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
async fn load() {
    // blocking: tiny config file
    let _ = std::fs::read(\"a\");
    let _ = tokio::task::spawn_blocking(|| std::fs::read(\"b\")).await;
}
";
        assert_eq!(sync_fs_in_async(good), 0);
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
}
