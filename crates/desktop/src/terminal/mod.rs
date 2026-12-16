//! Embedded worktree PTY terminal dock (`Ctrl+\``).
//!
//! On Unix (`cfg(unix)`) with a local worktree, spawns the user's `$SHELL` via
//! `portable-pty` inside the active run's git worktree and parses terminal output
//! through `vt100` into GPUI-rendered styled cells mapped to `surco_tokens::Theme`.
//! On remote server connections or Windows (`cfg(not(unix))`), renders a calm
//! read-only worktree fallback with a one-click button to inspect files in-window
//! and spawns zero local processes.

use std::path::Path;

#[cfg(unix)]
pub mod pty_unix;
pub mod view;

pub use view::TerminalPane;

/// Parses a shell-style editor command string (supporting simple single/double quotes)
/// into `(program, extra_args)`.
fn split_editor_command(raw: &str) -> Option<(String, Vec<String>)> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => {
                quote = None;
            }
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(ch);
            }
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    let mut iter = parts.into_iter();
    let program = iter.next()?;
    Some((program, iter.collect()))
}

/// Detects whether the configured `$VISUAL` / `$EDITOR` command targets an interactive
/// terminal editor (`vim`, `nvim`, `vi`, `nano`, `hx`, `helix`, `kak`, `micro`, or
/// `emacs -nw`) that must run inside the embedded PTY rather than detached with `Stdio::null()`.
///
/// Returns `Some((program, args))` ready to spawn inside [`TerminalPane`], or `None` when
/// the editor is a GUI application or unset so the caller can hand off to the OS opener.
#[must_use]
pub fn detect_terminal_editor_command(
    editor_env: Option<&str>,
    canonical_path: &Path,
    line: Option<u32>,
) -> Option<(String, Vec<String>)> {
    let raw = editor_env.map(str::trim).filter(|s| !s.is_empty())?;
    let (program, mut args) = split_editor_command(raw)?;
    let basename = Path::new(&program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program.as_str())
        .to_ascii_lowercase();

    let is_terminal_emacs =
        basename == "emacs" && args.iter().any(|a| a == "-nw" || a == "--no-window-system");
    let is_terminal = matches!(
        basename.as_str(),
        "vim" | "nvim" | "vi" | "nano" | "hx" | "helix" | "kak" | "micro"
    ) || is_terminal_emacs;
    if !is_terminal {
        return None;
    }

    let path_str = canonical_path.to_string_lossy().into_owned();
    let effective_line = if canonical_path.is_dir() { None } else { line };
    match (basename.as_str(), effective_line) {
        ("hx" | "helix" | "micro", Some(ln)) => {
            args.push(format!("{path_str}:{ln}"));
        }
        ("hx" | "helix" | "micro", None) => {
            args.push(path_str);
        }
        (_, Some(ln)) => {
            args.push(format!("+{ln}"));
            args.push("--".to_string());
            args.push(path_str);
        }
        (_, None) => {
            args.push("--".to_string());
            args.push(path_str);
        }
    }
    Some((program, args))
}

/// Reads `$VISUAL` then `$EDITOR` from the process environment and checks whether it
/// targets a terminal editor.
#[must_use]
pub fn detect_env_terminal_editor(
    canonical_path: &Path,
    line: Option<u32>,
) -> Option<(String, Vec<String>)> {
    let configured = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    detect_terminal_editor_command(configured.as_deref(), canonical_path, line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_editor_detection_intercepts_tui_editors_and_skips_gui_editors() {
        let file = Path::new("/tmp/repo/src/lib.rs");
        assert_eq!(
            detect_terminal_editor_command(Some("nvim -u NONE"), file, Some(42)),
            Some((
                "nvim".to_string(),
                vec![
                    "-u".to_string(),
                    "NONE".to_string(),
                    "+42".to_string(),
                    "--".to_string(),
                    "/tmp/repo/src/lib.rs".to_string(),
                ]
            ))
        );
        assert_eq!(
            detect_terminal_editor_command(Some("/opt/homebrew/bin/hx"), file, Some(7)),
            Some((
                "/opt/homebrew/bin/hx".to_string(),
                vec!["/tmp/repo/src/lib.rs:7".to_string()]
            ))
        );
        assert!(detect_terminal_editor_command(Some("emacs -nw"), file, Some(3)).is_some());
        assert!(detect_terminal_editor_command(Some("emacs"), file, Some(3)).is_none());
        assert!(detect_terminal_editor_command(Some("code --wait"), file, Some(3)).is_none());
        assert!(detect_terminal_editor_command(Some("zed"), file, None).is_none());
    }
}
