//! Exact terminal display-cell geometry powered by `unicode-width` and
//! `unicode-segmentation`.
//!
//! Guarantees that every rendered row matches its target terminal column width
//! across ASCII, Unicode, East Asian wide/CJK characters, emoji, and combining
//! marks without border drift, mid-grapheme splits, or terminal escape injection.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Neutralizes untrusted daemon, agent profile, or file-path text before terminal rendering
/// by stripping CSI, OSC, DCS/APC/PM/SOS, 8-bit C1 escape payloads, C0/C1 control
/// bytes, and Unicode bidirectional override characters while expanding tabs to spaces.
#[must_use]
pub fn sanitize_terminal_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    skip_csi_payload(&mut chars);
                }
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    chars.next();
                    skip_st_payload(&mut chars);
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\u{009B}' {
            skip_csi_payload(&mut chars);
            continue;
        }
        if matches!(
            ch,
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}'
        ) {
            skip_st_payload(&mut chars);
            continue;
        }
        if ch == '\t' {
            out.push(' ');
            continue;
        }
        if ch.is_control() || is_bidi_control(ch) {
            continue;
        }
        out.push(ch);
    }
    out
}

fn skip_csi_payload(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for next in chars.by_ref() {
        if ('@'..='~').contains(&next) {
            break;
        }
    }
}

fn skip_st_payload(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(next) = chars.next() {
        if next == '\x07' || next == '\u{009C}' {
            break;
        }
        if next == '\x1b' && chars.peek() == Some(&'\\') {
            chars.next();
            break;
        }
    }
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{061C}'
    )
}

/// Returns the terminal display-cell width of a single extended grapheme cluster.
#[must_use]
pub fn grapheme_cells(grapheme: &str) -> usize {
    UnicodeWidthStr::width(grapheme)
}

/// Returns the exact terminal display-cell width of `text` after sanitizing control escapes.
#[must_use]
pub fn display_width(text: &str) -> usize {
    if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return text.len();
    }
    let clean = sanitize_terminal_text(text);
    clean.graphemes(true).map(grapheme_cells).sum()
}

/// Truncates `text` to at most `max_cols` display cells, appending `ellipsis` when
/// content is omitted, without ever splitting a grapheme cluster or overflowing
/// by a 2-cell wide glyph.
#[must_use]
pub fn truncate_to_width(text: &str, max_cols: usize, ellipsis: &str) -> String {
    let clean = sanitize_terminal_text(text);
    if max_cols == 0 {
        return String::new();
    }
    if display_width(&clean) <= max_cols {
        return clean;
    }
    let ell_width = display_width(ellipsis);
    if ell_width >= max_cols {
        let mut out = String::new();
        let mut used = 0usize;
        for g in ellipsis.graphemes(true) {
            let w = grapheme_cells(g);
            if used + w > max_cols {
                break;
            }
            out.push_str(g);
            used += w;
        }
        return out;
    }

    let budget = max_cols - ell_width;
    let mut out = String::with_capacity(clean.len());
    let mut used = 0usize;
    for g in clean.graphemes(true) {
        let w = grapheme_cells(g);
        if used + w > budget {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

/// `text` in at most `max_cols` cells, with its start left out behind `ellipsis` when it does not
/// fit. For the names a gateway gives its models, which differ in how they end:
/// `…aude-opus-5-6-eu-west`.
#[must_use]
pub fn keep_end(text: &str, max_cols: usize, ellipsis: &str) -> String {
    let clean = sanitize_terminal_text(text);
    if display_width(&clean) <= max_cols {
        return clean;
    }
    let Some(room) = max_cols.checked_sub(display_width(ellipsis)) else {
        return truncate_to_width(ellipsis, max_cols, "");
    };
    let mut used = 0;
    let end = clean.graphemes(true).rev().take_while(|grapheme| {
        used += grapheme_cells(grapheme);
        used <= room
    });
    let end: Vec<&str> = end.collect();
    let end = end.into_iter().rev();
    std::iter::once(ellipsis).chain(end).collect()
}

/// Truncates and right-pads `text` with ASCII spaces so the result occupies
/// exactly `exact_cols` display cells (or `exact_cols - 1` + space if a wide
/// glyph would overshoot, always guaranteeing `display_width(out) == exact_cols`).
#[must_use]
pub fn pad_to_width(text: &str, exact_cols: usize, ellipsis: &str) -> String {
    let mut out = truncate_to_width(text, exact_cols, ellipsis);
    let used = display_width(&out);
    if used < exact_cols {
        out.push_str(&" ".repeat(exact_cols - used));
    }
    out
}

/// Wraps `text` into display lines no wider than `max_cols` cells, preserving
/// consecutive printable spaces and hard-wrapping unbroken tokens (such as long
/// URLs, identifiers, or CJK strings) across lines so 100% of note and
/// disclosure characters are preserved with zero loss.
#[must_use]
pub fn hard_wrap_tokens(text: &str, max_cols: usize) -> Vec<String> {
    if max_cols == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        let clean = sanitize_terminal_text(raw_line);
        if clean.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_w = 0usize;

        for chunk in split_preserving_runs(&clean) {
            let chunk_w = display_width(&chunk);
            let is_spaces = chunk.chars().all(|c| c == ' ');
            if current.is_empty() {
                push_hard_wrapped_segment(
                    &chunk,
                    max_cols,
                    &mut current,
                    &mut current_w,
                    &mut lines,
                );
            } else if current_w + chunk_w <= max_cols {
                current.push_str(&chunk);
                current_w += chunk_w;
            } else if is_spaces {
                // Keep exact spaces that fit on the current line and wrap any overflow cleanly.
                let fit = max_cols.saturating_sub(current_w);
                if fit > 0 {
                    current.push_str(&" ".repeat(fit));
                }
                lines.push(std::mem::take(&mut current));
                current_w = 0;
                let rem = chunk_w.saturating_sub(fit);
                if rem > 0 {
                    push_hard_wrapped_segment(
                        &" ".repeat(rem),
                        max_cols,
                        &mut current,
                        &mut current_w,
                        &mut lines,
                    );
                }
            } else {
                lines.push(std::mem::take(&mut current));
                current_w = 0;
                push_hard_wrapped_segment(
                    &chunk,
                    max_cols,
                    &mut current,
                    &mut current_w,
                    &mut lines,
                );
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn split_preserving_runs(clean: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut token = String::new();
    let mut in_spaces: Option<bool> = None;
    for ch in clean.chars() {
        let is_sp = ch == ' ';
        match in_spaces {
            Some(prev) if prev == is_sp => token.push(ch),
            Some(_) => {
                runs.push(std::mem::take(&mut token));
                token.push(ch);
                in_spaces = Some(is_sp);
            }
            None => {
                token.push(ch);
                in_spaces = Some(is_sp);
            }
        }
    }
    if !token.is_empty() {
        runs.push(token);
    }
    runs
}

fn push_hard_wrapped_segment(
    word: &str,
    max_cols: usize,
    current: &mut String,
    current_w: &mut usize,
    lines: &mut Vec<String>,
) {
    let word_w = display_width(word);
    if word_w <= max_cols {
        current.push_str(word);
        *current_w = word_w;
        return;
    }
    for g in word.graphemes(true) {
        let gw = grapheme_cells(g);
        if *current_w > 0 && *current_w + gw > max_cols {
            lines.push(std::mem::take(current));
            *current_w = 0;
        }
        if gw > max_cols {
            // Single wide glyph wider than 1-column viewport: emit on its own line rather than dropping.
            lines.push(g.to_string());
            continue;
        }
        current.push_str(g);
        *current_w += gw;
    }
}

/// Extracts a horizontal slice of `text` starting at display column `pan_cols`
/// and fitting strictly within `max_cols` display cells for diff line panning.
#[must_use]
pub fn slice_horizontal_pan(text: &str, pan_cols: usize, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let clean = sanitize_terminal_text(text);
    let mut col = 0usize;
    let mut out = String::new();
    let mut emitted = 0usize;
    for g in clean.graphemes(true) {
        let gw = grapheme_cells(g);
        let next_col = col + gw;
        if next_col <= pan_cols {
            col = next_col;
            continue;
        }
        if col < pan_cols && next_col > pan_cols {
            // Pan offset landed on the trailing half of a wide glyph: emit a single space filler.
            if emitted < max_cols {
                out.push(' ');
                emitted += 1;
            }
            col = next_col;
            continue;
        }
        if emitted + gw > max_cols {
            break;
        }
        out.push_str(g);
        emitted += gw;
        col = next_col;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_ansi_csi_osc_dcs_apc_c1_and_bidi_controls() {
        let dirty = "\x1b[31mred\x1b[0m\x1b]8;;https://evil\x07link\x1bPtmux;payload\x1b\\\x1b_G=kitty\x1b\\\u{009B}32mgreen\u{009D}0;title\u{009C}\u{202E}ok\tnow";
        assert_eq!(sanitize_terminal_text(dirty), "redlinkgreenok now");
        assert_eq!(display_width(dirty), "redlinkgreenok now".len());
    }

    #[test]
    fn a_long_name_keeps_its_end_in_the_cells_it_has() {
        let name = "corp/anthropic-claude-opus-5-6-eu-west";
        assert_eq!(keep_end(name, 38, "…"), name);
        assert_eq!(keep_end(name, 22, "…"), "…aude-opus-5-6-eu-west");
        assert_eq!(keep_end(name, 12, "..."), "...6-eu-west");
        for (cells, kept) in [(3, "..."), (2, ".."), (0, "")] {
            assert_eq!(keep_end(name, cells, "..."), kept);
        }
        assert_eq!(keep_end("日本語", 4, "…"), "…語", "half a glyph is none");
    }

    #[test]
    fn cjk_and_combining_truncation_never_exceeds_max_cols() {
        let text = "日本語のテストe\u{0301}tail";
        for width in 0..=20 {
            let cut = truncate_to_width(text, width, "...");
            assert!(
                display_width(&cut) <= width,
                "width={width} overflowed with `{cut}` ({})",
                display_width(&cut)
            );
            let padded = pad_to_width(text, width, "...");
            assert_eq!(
                display_width(&padded),
                width,
                "padded width={width} drifted on `{padded}`"
            );
        }
    }

    #[test]
    fn hard_wrap_preserves_every_character_of_unbroken_tokens_including_cjk() {
        let token = "https://example.invalid/very_long_unbroken_identifier_0123456789_日本語テスト";
        let wrapped = hard_wrap_tokens(token, 12);
        assert!(wrapped.len() > 4);
        for line in &wrapped {
            assert!(
                display_width(line) <= 12,
                "wrapped line exceeded 12 cells: `{line}` ({})",
                display_width(line)
            );
        }
        assert_eq!(wrapped.concat(), token);
    }

    #[test]
    fn horizontal_pan_handles_ascii_and_wide_glyph_boundaries() {
        assert_eq!(slice_horizontal_pan("abcdefghij", 3, 4), "defg");
        // "日本" occupies columns 0..2 and 2..4; panning to column 1 yields filler space + "本".
        assert_eq!(slice_horizontal_pan("日本abc", 1, 4), " 本a");
        assert_eq!(display_width(&slice_horizontal_pan("日本abc", 1, 4)), 4);
    }
}
