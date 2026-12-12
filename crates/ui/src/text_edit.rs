//! Grapheme-safe interactive text editing helpers backed by `unicode-segmentation`.
//!
//! Ensures backspace and single-line paste operate on Unicode UAX #29 extended
//! grapheme cluster boundaries (never splitting ZWJ emoji, regional indicator flags,
//! or combining diacritical marks).

use unicode_segmentation::UnicodeSegmentation;

/// Removes the final Unicode extended grapheme cluster from `buf`.
///
/// Returns `true` when a grapheme cluster was removed, or `false` if `buf` was empty.
pub fn pop_last_grapheme(buf: &mut String) -> bool {
    let Some((byte_idx, _)) = buf.grapheme_indices(true).next_back() else {
        return false;
    };
    buf.truncate(byte_idx);
    true
}

/// Sanitizes pasted text for single-line interactive prompts, collapsing CR/LF/tabs to spaces
/// and stripping control characters.
#[must_use]
pub fn sanitize_single_line_paste(raw: &str) -> String {
    let normalized = raw.replace("\r\n", " ").replace(['\r', '\n', '\t'], " ");
    normalized.chars().filter(|c| !c.is_control()).collect()
}

/// Appends sanitized pasted text to `buf`.
pub fn push_pasted_line(buf: &mut String, raw: &str) {
    buf.push_str(&sanitize_single_line_paste(raw));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pop_last_grapheme_removes_whole_zwj_emoji_combining_marks_and_flags() {
        // Combining acute accent: "cafe\u{0301}" -> backspace removes "e\u{0301}" atomically.
        let mut combining = "cafe\u{0301}".to_string();
        assert!(pop_last_grapheme(&mut combining));
        assert_eq!(combining, "caf");

        // Family ZWJ emoji (25 UTF-8 bytes) removed in a single backspace.
        let mut emoji =
            "ok \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}".to_string();
        assert!(pop_last_grapheme(&mut emoji));
        assert_eq!(emoji, "ok ");

        // Regional indicator flag ("🇦🇷") removed in a single backspace.
        let mut flag = "go \u{1F1E6}\u{1F1F7}".to_string();
        assert!(pop_last_grapheme(&mut flag));
        assert_eq!(flag, "go ");

        let mut empty = String::new();
        assert!(!pop_last_grapheme(&mut empty));

        let mut pasted = "hello".to_string();
        push_pasted_line(&mut pasted, " line1\r\nline2\t!\x07");
        assert_eq!(pasted, "hello line1 line2 !");
    }
}
