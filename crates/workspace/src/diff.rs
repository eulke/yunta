//! Canonical unified git diff parser backed by `unidiff` and `gix-quote`.
//!
//! Handles filenames containing spaces, quotes, renames, binary markers, and
//! Git ANSI-C octal-escaped UTF-8 paths (`"b/caf\303\251.rs"`) without breaking
//! on whitespace-split `diff --git` headers.

use std::collections::BTreeMap;

use unidiff::PatchSet;

/// Unquotes an optional Git ANSI-C quoted path (for example `"caf\303\251.rs"`)
/// via `gix-quote` without stripping leading directory segments.
pub(crate) fn unquote_diff_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches('\r');
    if trimmed.is_empty() || trimmed == "/dev/null" {
        return None;
    }
    let unquoted = if trimmed.starts_with('"') {
        match gix_quote::ansi_c::undo(trimmed.as_bytes().into()) {
            Ok((cow, _)) => String::from_utf8_lossy(cow.as_ref()).into_owned(),
            Err(_) => trimmed.trim_matches('"').to_string(),
        }
    } else {
        trimmed.to_string()
    };
    if unquoted.is_empty() || unquoted == "/dev/null" {
        None
    } else {
        Some(unquoted)
    }
}

/// Unquotes an optional Git ANSI-C quoted path (for example `"b/caf\303\251.rs"`)
/// via `gix-quote` and strips the standard `a/` or `b/` diff prefix.
pub(crate) fn clean_diff_path(raw: &str) -> Option<String> {
    let unquoted = unquote_diff_path(raw)?;
    let stripped = unquoted
        .strip_prefix("b/")
        .or_else(|| unquoted.strip_prefix("a/"))
        .unwrap_or(&unquoted);
    if stripped.is_empty() || stripped == "/dev/null" {
        None
    } else {
        Some(stripped.to_string())
    }
}

/// Returns `true` iff `line` satisfies `unidiff`'s `RE_SOURCE_FILENAME` regex
/// (`^--- (?P<filename>[^\t\n]+)(?:\t...)?`), guaranteeing `source_file` is set.
fn is_valid_unidiff_source_header(line: &str) -> bool {
    line.strip_prefix("--- ")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('\t'))
}

/// Parses one file-scoped unified diff section with `unidiff::PatchSet` while
/// ensuring malformed inputs lacking a valid preceding `--- <filename>` header
/// cannot trigger panics inside `unidiff`.
fn parse_section_patchset(section: &str) -> Option<PatchSet> {
    let has_source = section.lines().any(is_valid_unidiff_source_header);
    if !has_source {
        return None;
    }
    // Strip any stray `+++ ` line appearing before the first valid `--- <filename>`
    // line so `unidiff::PatchSet::parse` never panics on missing `source_file`.
    let mut seen_source = false;
    let mut sanitized = String::with_capacity(section.len());
    for line in section.lines() {
        if is_valid_unidiff_source_header(line) {
            seen_source = true;
        } else if !seen_source && line.starts_with("+++ ") {
            continue;
        }
        sanitized.push_str(line);
        sanitized.push('\n');
    }
    let mut patch = PatchSet::new();
    patch.parse(&sanitized).ok()?;
    Some(patch)
}

/// Splits a multi-file `git diff` string at top-level `diff --git ` boundaries
/// (ignoring lines inside hunks). If the input contains no `diff --git ` headers
/// (plain unified diff), returns the whole input as a single section.
fn split_git_diff_sections(unified: &str) -> Vec<String> {
    let mut sections: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut saw_git_header = false;

    for line in unified.lines() {
        if line.starts_with("diff --git ") {
            if saw_git_header && !current.is_empty() {
                sections.push(std::mem::take(&mut current));
            }
            saw_git_header = true;
        }
        if saw_git_header {
            current.push_str(line);
            current.push('\n');
        }
    }
    if saw_git_header {
        if !current.is_empty() {
            sections.push(current);
        }
        sections
    } else if unified.trim().is_empty() {
        Vec::new()
    } else {
        vec![unified.to_string()]
    }
}

/// Extracts the path of a header-only git diff section (pure rename, mode-only
/// change, empty new/deleted file, or binary diff) when no text hunks exist.
fn extract_hunkless_section_path(section: &str) -> Option<String> {
    for line in section.lines() {
        // `rename to` / `copy to` carry repo-relative paths without `a/` or `b/` prefixes.
        if let Some(rest) = line.strip_prefix("rename to ") {
            return unquote_diff_path(rest);
        }
        if let Some(rest) = line.strip_prefix("copy to ") {
            return unquote_diff_path(rest);
        }
    }
    for line in section.lines() {
        if let Some(rest) = line.strip_prefix("Binary files ") {
            if let Some(before_differ) = rest.strip_suffix(" differ") {
                if let Some(path) = extract_binary_diff_path(before_differ) {
                    return Some(path);
                }
            }
        }
    }
    // Fallback for empty new/deleted files, deleted binaries, or mode-only changes:
    // parse `diff --git <a_path> <b_path>`.
    let first = section.lines().next()?;
    let rest = first.strip_prefix("diff --git ")?;
    extract_b_path_from_git_header(rest)
}

/// Extracts the target path from `<lhs> and <rhs>` inside `Binary files <lhs> and <rhs> differ`,
/// handling new/deleted binaries and filenames containing `" and "`.
fn extract_binary_diff_path(before_differ: &str) -> Option<String> {
    if let Some(rhs) = before_differ.strip_prefix("/dev/null and ") {
        return clean_diff_path(rhs);
    }
    if before_differ.ends_with(" and /dev/null") {
        // Deleted binary: fall through to `diff --git` header for the path.
        return None;
    }
    // Identical path on both sides (`a/<p> and b/<p>`): split at the exact midpoint.
    let sep = " and ";
    let sep_len = sep.len();
    if before_differ.len() > sep_len && (before_differ.len() - sep_len).is_multiple_of(2) {
        let half = (before_differ.len() - sep_len) / 2;
        if before_differ.get(half..half + sep_len) == Some(sep) {
            if let (Some(lhs), Some(rhs)) = (
                before_differ.get(..half).and_then(clean_diff_path),
                before_differ
                    .get(half + sep_len..)
                    .and_then(clean_diff_path),
            ) {
                if lhs == rhs {
                    return Some(rhs);
                }
            }
        }
    }
    before_differ
        .rsplit_once(sep)
        .and_then(|(_, rhs)| clean_diff_path(rhs))
}

/// Extracts the second (`b/...`) path from the payload after `diff --git `,
/// handling both C-quoted paths (`"a/..." "b/..."`) and unquoted paths with spaces
/// (including paths containing `" b/"`).
fn extract_b_path_from_git_header(rest: &str) -> Option<String> {
    if rest.starts_with('"') {
        if let Ok((_, consumed)) = gix_quote::ansi_c::undo(rest.as_bytes().into()) {
            let tail = rest.get(consumed..)?.trim_start();
            return clean_diff_path(tail);
        }
    }
    // Test identical-path midpoint split (`a/<p> b/<p>`) before `rsplit_once(" b/")`
    // so directory segments like `src/sub b/file.txt` are not truncated.
    let bytes = rest.as_bytes();
    if bytes.len() % 2 == 1 {
        let mid = bytes.len() / 2;
        if bytes.get(mid) == Some(&b' ') {
            if let (Some(lhs), Some(rhs)) = (
                rest.get(..mid).and_then(|s| s.strip_prefix("a/")),
                rest.get(mid + 1..).and_then(|s| s.strip_prefix("b/")),
            ) {
                if !lhs.is_empty() && lhs == rhs {
                    return Some(rhs.to_string());
                }
            }
        }
    }
    if let Some((_, rhs)) = rest.rsplit_once(" b/") {
        return clean_diff_path(&format!("b/{rhs}"));
    }
    rest.split_whitespace().nth(1).and_then(clean_diff_path)
}

/// Splits a unified git diff into per-file `(path, file_diff)` entries, preserving
/// filenames with spaces, quotes, and UTF-8 characters.
pub fn parse_unified_diff_files(unified: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for section in split_git_diff_sections(unified) {
        if let Some(patch) = parse_section_patchset(&section) {
            if !patch.files().is_empty() {
                if patch.files().len() == 1 {
                    if let Some(file) = patch.files().first() {
                        let path = clean_diff_path(&file.target_file)
                            .or_else(|| clean_diff_path(&file.source_file));
                        if let Some(p) = path {
                            out.push((p, section));
                        }
                    }
                } else {
                    // Plain multi-file unified diff without `diff --git` headers.
                    for file in patch.files() {
                        let path = clean_diff_path(&file.target_file)
                            .or_else(|| clean_diff_path(&file.source_file));
                        if let Some(p) = path {
                            out.push((p, file.to_string()));
                        }
                    }
                }
                continue;
            }
        }
        if let Some(path) = extract_hunkless_section_path(&section) {
            out.push((path, section));
        }
    }
    out
}

/// Parses a standard unified git diff into per-file `(new_line_number, line_text)`
/// entries for all context and added lines shown in each hunk.
pub fn parse_unified_diff_lines(unified: &str) -> BTreeMap<String, Vec<(usize, String)>> {
    let mut files: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    for section in split_git_diff_sections(unified) {
        let Some(patch) = parse_section_patchset(&section) else {
            continue;
        };
        for file in patch.files() {
            let Some(path) = clean_diff_path(&file.target_file) else {
                continue;
            };
            let entry = files.entry(path).or_default();
            for hunk in file.hunks() {
                for line in hunk.lines() {
                    if line.is_added() || line.is_context() {
                        if let Some(line_no) = line.target_line_no {
                            entry.push((line_no, line.value.clone()));
                        }
                    }
                }
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paths_with_spaces_quotes_and_c_quoted_utf8() {
        let diff = concat!(
            "diff --git a/my dir/hello world.rs b/my dir/hello world.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/my dir/hello world.rs\n",
            "+++ b/my dir/hello world.rs\n",
            "@@ -1,2 +1,3 @@\n",
            " fn main() {\n",
            "+    println!(\"hi\");\n",
            " }\n",
            "diff --git \"a/src/caf\\303\\251 \\\"quote\\\".rs\" \"b/src/caf\\303\\251 \\\"quote\\\".rs\"\n",
            "new file mode 100644\n",
            "index 0000000..3333333\n",
            "--- /dev/null\n",
            "+++ \"b/src/caf\\303\\251 \\\"quote\\\".rs\"\n",
            "@@ -0,0 +1,2 @@\n",
            "+pub const A: u32 = 1;\n",
            "+pub const B: u32 = 2;\n",
        );

        let files = parse_unified_diff_files(diff);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].0, "my dir/hello world.rs");
        assert!(files[0].1.contains("+    println!(\"hi\");"));
        assert_eq!(files[1].0, "src/café \"quote\".rs");
        assert!(files[1].1.contains("+pub const A: u32 = 1;"));

        let lines = parse_unified_diff_lines(diff);
        assert_eq!(
            lines.get("my dir/hello world.rs"),
            Some(&vec![
                (1, "fn main() {".to_string()),
                (2, "    println!(\"hi\");".to_string()),
                (3, "}".to_string()),
            ])
        );
        assert_eq!(
            lines.get("src/café \"quote\".rs"),
            Some(&vec![
                (1, "pub const A: u32 = 1;".to_string()),
                (2, "pub const B: u32 = 2;".to_string()),
            ])
        );
    }

    #[test]
    fn handles_hunkless_rename_binary_and_malformed_diff_without_panicking() {
        let rename_diff = concat!(
            "diff --git a/old dir/a b.txt b/new dir/c d.txt\n",
            "similarity index 100%\n",
            "rename from old dir/a b.txt\n",
            "rename to new dir/c d.txt\n",
        );
        let files = parse_unified_diff_files(rename_diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "new dir/c d.txt");

        // `rename to` / `copy to` targeting top-level `a/` or `b/` directories must keep prefix.
        let rename_to_b = concat!(
            "diff --git a/src/old.rs b/b/mod.rs\n",
            "similarity index 100%\n",
            "rename from src/old.rs\n",
            "rename to b/mod.rs\n",
            "diff --git a/src/x.rs b/a/lib.rs\n",
            "similarity index 100%\n",
            "copy from src/x.rs\n",
            "copy to a/lib.rs\n",
        );
        let renamed = parse_unified_diff_files(rename_to_b);
        assert_eq!(renamed.len(), 2);
        assert_eq!(renamed[0].0, "b/mod.rs");
        assert_eq!(renamed[1].0, "a/lib.rs");

        // Mode-only/empty file whose directory contains `" b/"` and binary containing `" and "`.
        let tricky = concat!(
            "diff --git a/src/sub b/file.txt b/src/sub b/file.txt\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "diff --git a/assets/foo and bar.png b/assets/foo and bar.png\n",
            "index 1111111..2222222 100644\n",
            "Binary files a/assets/foo and bar.png and b/assets/foo and bar.png differ\n",
            "diff --git a/assets/deleted.png b/assets/deleted.png\n",
            "deleted file mode 100644\n",
            "Binary files a/assets/deleted.png and /dev/null differ\n",
        );
        let parsed_tricky = parse_unified_diff_files(tricky);
        assert_eq!(parsed_tricky.len(), 3);
        assert_eq!(parsed_tricky[0].0, "src/sub b/file.txt");
        assert_eq!(parsed_tricky[1].0, "assets/foo and bar.png");
        assert_eq!(parsed_tricky[2].0, "assets/deleted.png");

        // Malformed headers that previously triggered `unidiff` source_file unwrap panics.
        for malformed in [
            "+++ b/orphan.rs\n@@ -0,0 +1,1 @@\n+hello\n",
            "--- \n+++ b/orphan.rs\n@@ -0,0 +1,1 @@\n+hello\n",
            "--- \t2026-01-01\n+++ b/orphan.rs\n@@ -0,0 +1,1 @@\n+hello\n",
        ] {
            assert!(
                parse_unified_diff_lines(malformed).is_empty(),
                "malformed diff must not panic: {malformed:?}"
            );
            assert!(
                parse_unified_diff_files(malformed).is_empty(),
                "malformed diff must not panic: {malformed:?}"
            );
        }
    }
}
