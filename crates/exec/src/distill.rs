//! Deterministic tool/command output distillation and line-sliced reading.
//!
//! Keeps prompt and tool responses strictly within `limits.tool_output_inline`
//! (8 KiB by default) while preserving the first lines, failure lines, and
//! tail summary so agents diagnose failures without blowing the context window.

use yunta_domain::breakdown::counted;
use yunta_domain::document::split_lines;

/// Default inline tool output cap in bytes (8 KiB).
pub const DEFAULT_TOOL_OUTPUT_INLINE_BYTES: usize = 8 * 1024;

/// Number of leading lines retained verbatim during deterministic distillation.
const DISTILL_HEAD_LINES: usize = 20;

/// Number of trailing lines retained verbatim during deterministic distillation.
const DISTILL_TAIL_LINES: usize = 40;

/// Distills arbitrary command output into at most `max_bytes` deterministically,
/// always preserving the leading context, middle error diagnostics, and the tail.
pub fn distill_output(raw: &str, max_bytes: usize) -> String {
    let limit = max_bytes.max(256);
    if raw.len() <= limit {
        return raw.to_string();
    }
    let lines = split_lines(raw);
    let total = lines.len();

    let head_budget = limit / 4;
    let error_budget = limit / 4;
    let tail_budget = limit.saturating_sub(head_budget + error_budget + 96);

    let mut head_part = String::new();
    let mut head_end = 0usize;
    for line in lines.iter().take(DISTILL_HEAD_LINES) {
        if head_part.len() + line.len() + 1 > head_budget && head_end > 0 {
            break;
        }
        head_part.push_str(line);
        head_part.push('\n');
        head_end += 1;
    }

    let mut tail_lines_rev = Vec::new();
    let mut tail_bytes = 0usize;
    let mut tail_start = total;
    for line in lines.iter().skip(head_end).rev().take(DISTILL_TAIL_LINES) {
        if tail_bytes + line.len() + 1 > tail_budget && !tail_lines_rev.is_empty() {
            break;
        }
        tail_bytes += line.len() + 1;
        tail_lines_rev.push(*line);
        tail_start = tail_start.saturating_sub(1);
    }
    tail_lines_rev.reverse();

    let mut error_part = String::new();
    let mut match_count = 0usize;
    for (idx, line) in lines.iter().enumerate().take(tail_start).skip(head_end) {
        let low = line.to_ascii_lowercase();
        if low.contains("error")
            || low.contains("failed")
            || low.contains("panic")
            || low.contains("assertion")
        {
            match_count += 1;
            let entry = format!("L{}: {line}\n", idx + 1);
            if error_part.len() + entry.len() <= error_budget {
                error_part.push_str(&entry);
            }
        }
    }

    let mut out = head_part;
    if tail_start > head_end {
        out.push_str(&format!(
            "\n... [distilled: {} omitted; {}] ...\n",
            counted(tail_start - head_end, "line", "lines"),
            counted(match_count, "diagnostic match", "diagnostic matches")
        ));
        out.push_str(&error_part);
        out.push('\n');
    }
    for line in tail_lines_rev {
        out.push_str(line);
        out.push('\n');
    }

    truncate_utf8(&out, limit)
}

/// Reads a bounded line slice (1-based `start_line`, `max_lines`, optional substring `grep`)
/// capped strictly at `max_bytes`.
pub fn slice_text(
    raw: &str,
    start_line: usize,
    max_lines: usize,
    grep: Option<&str>,
    max_bytes: usize,
) -> String {
    let lines = split_lines(raw);
    let start_idx = start_line.saturating_sub(1);
    let take_count = if max_lines == 0 { 200 } else { max_lines };
    let mut out = String::new();
    let mut emitted = 0usize;

    for (idx, line) in lines.iter().enumerate().skip(start_idx) {
        if let Some(needle) = grep {
            if !line.contains(needle) {
                continue;
            }
        }
        out.push_str(&format!("{}: {}\n", idx + 1, line));
        emitted += 1;
        if emitted >= take_count || out.len() >= max_bytes {
            break;
        }
    }

    truncate_utf8(&out, max_bytes.max(128))
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s.get(..end).unwrap_or("").to_string();
    out.push_str("\n[truncated]\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distills_large_log_within_cap_keeping_errors_and_tail() {
        let mut raw = String::new();
        for i in 1..=400 {
            if i == 150 {
                raw.push_str("error[E0308]: mismatched types in foo.rs\n");
            } else {
                raw.push_str(&format!("line {i}: ordinary build output padding text\n"));
            }
        }
        let d = distill_output(&raw, 2048);
        assert!(d.len() <= 2048 + 32);
        assert!(d.contains("line 1:"));
        assert!(d.contains("error[E0308]"));
        assert!(d.contains("line 400:"));
    }

    #[test]
    fn slice_text_numbers_lines_and_filters_grep() {
        let raw = "alpha\nbeta error\ngamma\ndelta error\n";
        let s = slice_text(raw, 1, 10, Some("error"), 1024);
        assert!(s.contains("2: beta error"));
        assert!(s.contains("4: delta error"));
        assert!(!s.contains("alpha"));
    }
}
