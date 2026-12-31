//! Foreground `$VISUAL`/`$EDITOR` controller for the text a person writes to a run, the files of
//! its working copy, and lossless YAML edits.
//!
//! This module is the sole subprocess-spawning boundary inside `yunta-tui`.
//! It stages a text into an owner-only temporary file, splits
//! `$VISUAL`/`$EDITOR` without invoking a shell, runs the editor directly while
//! [`surco_tty::RawTerminal::with_released_terminal`] holds the paused reader
//! and cooked terminal, and reads edited bytes back verbatim so comments,
//! blank lines, line endings, and key ordering survive roundtrips intact.

use std::io::Write;
use std::path::Path;
use std::process::Command;

use yunta_domain::check::{check_workflow, CheckContext};
use yunta_domain::config::{parse_config, Config, ConfigScope};
use yunta_domain::workflow::parse_workflow;
use yunta_domain::yaml::SourceSpan;
use yunta_protocol::views::WorkflowPlace;

use crate::intent::SettingsScope;

/// Tab stop width in display cells used when expanding tabs for caret alignment.
const TAB_STOP_WIDTH: usize = 4;

/// Target source document edited in an external `$VISUAL`/`$EDITOR` session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorTarget {
    Workflow { name: String, place: WorkflowPlace },
    Config { scope: SettingsScope },
}

/// Request queued by [`crate::state::TuiApp`] and executed on the foreground TTY
/// by [`crate::runtime`] via `surco_tty::RawTerminal::with_released_terminal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorRequest {
    pub target: EditorTarget,
    pub label: String,
    pub initial_source: String,
    pub expected_revision: Option<String>,
    pub jump_line: Option<usize>,
    /// When `true` (e.g. retrying a preserved recovery buffer after `r` refreshed
    /// `expected_revision`), exiting `$EDITOR` with status 0 still submits the buffer
    /// even if the user made no additional byte changes.
    pub save_unchanged: bool,
}

/// Span-accurate source diagnostic extracted locally from exact edited YAML bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorSpanDiagnostic {
    pub rule: String,
    pub message: String,
    pub fix: String,
    pub line: usize,
    pub column: usize,
    pub length: usize,
}

/// Result returned after the foreground external editor process exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorOutcome {
    /// Operator exited cleanly without modifying the staged YAML bytes.
    Unchanged { label: String },
    /// Operator saved modified YAML bytes (comments and formatting preserved verbatim).
    Edited {
        target: EditorTarget,
        label: String,
        source: String,
        expected_revision: Option<String>,
        local_diagnostics: Vec<EditorSpanDiagnostic>,
    },
    /// Editor failed to spawn or exited non-zero; any modified buffer is retained for recovery.
    Failed {
        target: EditorTarget,
        label: String,
        source: String,
        expected_revision: Option<String>,
        message: String,
    },
}

/// Resolves the foreground editor argv from `$VISUAL`, `$EDITOR`, or a platform
/// default without invoking a shell.
#[must_use]
pub fn resolve_editor_argv(visual: Option<&str>, editor: Option<&str>) -> Vec<String> {
    for raw in [visual, editor].into_iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(parts) = shlex::split(trimmed) {
            if !parts.is_empty() {
                return parts;
            }
        }
    }
    #[cfg(windows)]
    {
        vec!["notepad".to_string()]
    }
    #[cfg(not(windows))]
    {
        vec!["vi".to_string()]
    }
}

/// Appends optional line-jump arguments and the staged file path for known editors.
pub fn append_editor_target_args(cmd: &mut Vec<String>, path: &Path, jump_line: Option<usize>) {
    let path_str = path.to_string_lossy().to_string();
    let bin = cmd
        .first()
        .and_then(|p| Path::new(p).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bin_stem = bin.strip_suffix(".exe").unwrap_or(&bin);
    let line_opt = jump_line.filter(|&l| l > 0);
    match bin_stem {
        "code" | "code-insiders" | "cursor" | "codium" => {
            if !cmd.iter().any(|arg| arg == "--wait" || arg == "-w") {
                cmd.push("--wait".to_string());
            }
            if let Some(line) = line_opt {
                cmd.push("--goto".to_string());
                cmd.push(format!("{path_str}:{line}:1"));
            } else {
                cmd.push(path_str);
            }
        }
        "zed" | "subl" | "sublime_text" => {
            if !cmd.iter().any(|arg| arg == "--wait" || arg == "-w") {
                cmd.push("--wait".to_string());
            }
            if let Some(line) = line_opt {
                cmd.push(format!("{path_str}:{line}"));
            } else {
                cmd.push(path_str);
            }
        }
        "hx" | "helix" => {
            if let Some(line) = line_opt {
                cmd.push(format!("{path_str}:{line}"));
            } else {
                cmd.push(path_str);
            }
        }
        "vi" | "vim" | "nvim" | "nano" | "emacs" | "emacsclient" | "kak" | "less" | "micro"
        | "joe" | "jed" => {
            if let Some(line) = line_opt {
                cmd.push(format!("+{line}"));
            }
            cmd.push(path_str);
        }
        _ => {
            cmd.push(path_str);
        }
    }
}

/// Stages `req.initial_source` in an owner-only temp file, executes `$VISUAL`/`$EDITOR`
/// directly (no shell), reads back the exact bytes, and extracts span diagnostics.
#[must_use]
pub fn run_external_editor(req: &EditorRequest) -> EditorOutcome {
    run_external_editor_with_argv(req, &editor_argv())
}

fn editor_argv() -> Vec<String> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    resolve_editor_argv(visual.as_deref(), editor.as_deref())
}

/// Edits a text no file holds. An error comes with what the text was when it happened.
pub(crate) fn edit_text(initial: &str) -> Result<String, (String, String)> {
    edit_staged(initial, ".txt", None, &editor_argv())
}

/// Summarizes an `io::Error` by kind without exposing raw OS error codes.
pub(crate) fn describe_io_error(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "file or command was not found",
        std::io::ErrorKind::PermissionDenied => "permission denied",
        std::io::ErrorKind::AlreadyExists => "file already exists",
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => {
            "invalid file content or path"
        }
        std::io::ErrorKind::TimedOut => "operation timed out",
        std::io::ErrorKind::Interrupted => "operation was interrupted",
        std::io::ErrorKind::WouldBlock => "resource is temporarily busy",
        std::io::ErrorKind::BrokenPipe => "pipe closed unexpectedly",
        std::io::ErrorKind::UnexpectedEof => "unexpected end of file",
        std::io::ErrorKind::Unsupported => "unsupported operation",
        _ => "I/O error",
    }
}

/// Opens a file where it is, at `line` when the editor takes one.
pub(crate) fn open_file(path: &Path, line: Option<u32>) -> Result<(), String> {
    let mut argv = editor_argv();
    let line = line.and_then(|line| usize::try_from(line).ok());
    append_editor_target_args(&mut argv, path, line);
    let (program, args) = argv
        .split_first()
        .ok_or("No editor command configured ($VISUAL or $EDITOR).")?;
    let status = Command::new(program).args(args).status();
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(format!("Editor `{program}` did not end well.")),
        Err(error) => Err(format!(
            "Could not launch editor `{program}` ({}). Check $VISUAL or $EDITOR.",
            describe_io_error(&error)
        )),
    }
}

fn edit_staged(
    initial: &str,
    suffix: &str,
    jump_line: Option<usize>,
    argv: &[String],
) -> Result<String, (String, String)> {
    let unchanged = |message: String| (initial.to_string(), message);
    let mut staged = tempfile::Builder::new()
        .prefix("yunta-edit-")
        .suffix(suffix)
        .tempfile()
        .map_err(|err| {
            unchanged(format!(
                "Could not create recovery buffer ({}). Check temporary directory permissions.",
                describe_io_error(&err)
            ))
        })?;
    staged
        .as_file_mut()
        .write_all(initial.as_bytes())
        .and_then(|()| staged.as_file_mut().flush())
        .map_err(|err| {
            unchanged(format!(
                "Could not write the draft ({}). Check available disk space and permissions.",
                describe_io_error(&err)
            ))
        })?;
    let mut full_argv = argv.to_vec();
    append_editor_target_args(&mut full_argv, staged.path(), jump_line);
    let (program, args) = full_argv
        .split_first()
        .ok_or_else(|| unchanged("No editor command configured ($VISUAL or $EDITOR).".into()))?;
    let status = Command::new(program).args(args).status().map_err(|err| {
        unchanged(format!(
            "Could not launch editor `{program}` ({}). Check $VISUAL or $EDITOR.",
            describe_io_error(&err)
        ))
    })?;
    let edited = std::fs::read_to_string(staged.path()).map_err(|err| {
        unchanged(format!(
            "Could not read the edited draft ({}).",
            describe_io_error(&err)
        ))
    })?;
    if status.success() {
        return Ok(edited);
    }
    let code = status
        .code()
        .map_or_else(|| "signal".to_string(), |c| c.to_string());
    Err((
        edited,
        format!("Editor `{program}` exited with status {code}. Edited buffer retained."),
    ))
}

/// Executes an explicit pre-split `argv` against a staged temporary file.
#[must_use]
pub fn run_external_editor_with_argv(req: &EditorRequest, base_argv: &[String]) -> EditorOutcome {
    let edited = match edit_staged(&req.initial_source, ".yaml", req.jump_line, base_argv) {
        Ok(text) => text,
        Err((source, message)) => {
            return EditorOutcome::Failed {
                target: req.target.clone(),
                label: req.label.clone(),
                source,
                expected_revision: req.expected_revision.clone(),
                message,
            }
        }
    };
    if edited == req.initial_source && !req.save_unchanged {
        return EditorOutcome::Unchanged {
            label: req.label.clone(),
        };
    }

    let local_diagnostics = match &req.target {
        EditorTarget::Workflow { .. } => extract_workflow_syntax_diagnostics(&edited),
        EditorTarget::Config { scope } => extract_config_span_diagnostics(&edited, *scope),
    };

    EditorOutcome::Edited {
        target: req.target.clone(),
        label: req.label.clone(),
        source: edited,
        expected_revision: req.expected_revision.clone(),
        local_diagnostics,
    }
}

/// Parses workflow YAML locally for syntax and schema errors only, avoiding
/// false-positive `KnownNames` errors against an empty default config before
/// daemon `workflow.check` runs with the real merged project/person config.
#[must_use]
pub fn extract_workflow_syntax_diagnostics(source: &str) -> Vec<EditorSpanDiagnostic> {
    match parse_workflow(source) {
        Ok(_) => Vec::new(),
        Err(err) => {
            let (line, column, length) = span_to_caret(source, *err.span);
            vec![EditorSpanDiagnostic {
                rule: err.rule.to_string(),
                message: err.message,
                fix: err
                    .fix
                    .unwrap_or_else(|| "fix the workflow YAML syntax at this line".to_string()),
                line,
                column,
                length,
            }]
        }
    }
}

/// Enriches daemon-reported workflow check diagnostics with 1-based `(line, column, length)`
/// spans derived from `source`, preserving every daemon diagnostic without injecting
/// config-dependent false positives from `Config::default()`.
#[must_use]
pub fn enrich_workflow_daemon_diagnostics(
    source: &str,
    daemon_diags: &[yunta_protocol::views::WorkflowDiagnosticView],
) -> Vec<EditorSpanDiagnostic> {
    if daemon_diags.is_empty() {
        return Vec::new();
    }
    let syntax = extract_workflow_syntax_diagnostics(source);
    let local_spans = if syntax.is_empty() {
        extract_workflow_span_diagnostics(source)
    } else {
        syntax
    };
    merge_daemon_and_local_diagnostics(source, daemon_diags, &local_spans)
}

/// Enriches daemon-reported config check diagnostics with 1-based `(line, column, length)`
/// spans derived from `source`, preserving every daemon diagnostic without dropping
/// server-only findings or misaligning indices.
#[must_use]
pub fn enrich_config_daemon_diagnostics(
    source: &str,
    scope: SettingsScope,
    daemon_diags: &[yunta_protocol::views::WorkflowDiagnosticView],
) -> Vec<EditorSpanDiagnostic> {
    if daemon_diags.is_empty() {
        return Vec::new();
    }
    let local_spans = extract_config_span_diagnostics(source, scope);
    merge_daemon_and_local_diagnostics(source, daemon_diags, &local_spans)
}

fn merge_daemon_and_local_diagnostics(
    source: &str,
    daemon_diags: &[yunta_protocol::views::WorkflowDiagnosticView],
    local_spans: &[EditorSpanDiagnostic],
) -> Vec<EditorSpanDiagnostic> {
    let mut used = vec![false; local_spans.len()];
    // Reserve local spans that already match positioned daemon diagnostics so repeated
    // rule/message pairs do not reuse the first span.
    for d in daemon_diags {
        if let (Some(line), Some(column)) = (d.line, d.column) {
            if let Some((idx, _)) = local_spans.iter().enumerate().find(|(idx, l)| {
                !used.get(*idx).copied().unwrap_or(false)
                    && l.rule == d.rule
                    && l.line == line.max(1)
                    && l.column == column.max(1)
            }) {
                if let Some(slot) = used.get_mut(idx) {
                    *slot = true;
                }
            }
        }
    }
    let mut out = Vec::with_capacity(daemon_diags.len());
    for d in daemon_diags {
        if let (Some(line), Some(column)) = (d.line, d.column) {
            out.push(EditorSpanDiagnostic {
                rule: d.rule.clone(),
                message: d.message.clone(),
                fix: d.fix.clone(),
                line: line.max(1),
                column: column.max(1),
                length: d.length.unwrap_or(1).max(1),
            });
            continue;
        }
        let matched = local_spans
            .iter()
            .enumerate()
            .find(|(idx, l)| {
                !used.get(*idx).copied().unwrap_or(false)
                    && l.rule == d.rule
                    && l.message == d.message
            })
            .or_else(|| {
                local_spans
                    .iter()
                    .enumerate()
                    .find(|(idx, l)| !used.get(*idx).copied().unwrap_or(false) && l.rule == d.rule)
            });
        if let Some((idx, l)) = matched {
            if let Some(slot) = used.get_mut(idx) {
                *slot = true;
            }
            out.push(EditorSpanDiagnostic {
                rule: d.rule.clone(),
                message: d.message.clone(),
                fix: d.fix.clone(),
                line: l.line,
                column: l.column,
                length: l.length,
            });
        } else {
            let (line, column, length) = locate_fallback_span(source, &d.message);
            out.push(EditorSpanDiagnostic {
                rule: d.rule.clone(),
                message: d.message.clone(),
                fix: d.fix.clone(),
                line,
                column,
                length,
            });
        }
    }
    out
}

fn locate_fallback_span(source: &str, message: &str) -> (usize, usize, usize) {
    // Extract first backtick-quoted token (e.g. agent profile/node/command name) to locate its line cleanly.
    if let Some(start) = message.find('`') {
        if let Some(rest) = message.get(start + 1..) {
            if let Some(end) = rest.find('`') {
                let needle = rest.get(..end).unwrap_or("");
                if !needle.is_empty() {
                    for (idx, raw_line) in source.lines().enumerate() {
                        if let Some(col_byte) = raw_line.find(needle) {
                            let col = raw_line
                                .get(..col_byte)
                                .map_or(0, |prefix| prefix.chars().count())
                                + 1;
                            let len = needle.chars().count().max(1);
                            return (idx + 1, col, len);
                        }
                    }
                }
            }
        }
    }
    (1, 1, 1)
}

/// Parses and validates workflow YAML locally against `Config::default()`, returning
/// 1-based `(line, column, length)` spans for structural/cycle/reference diagnostics.
#[must_use]
pub fn extract_workflow_span_diagnostics(source: &str) -> Vec<EditorSpanDiagnostic> {
    let wf = match parse_workflow(source) {
        Ok(wf) => wf,
        Err(err) => {
            let (line, column, length) = span_to_caret(source, *err.span);
            return vec![EditorSpanDiagnostic {
                rule: err.rule.to_string(),
                message: err.message,
                fix: err
                    .fix
                    .unwrap_or_else(|| "fix the workflow YAML syntax at this line".to_string()),
                line,
                column,
                length,
            }];
        }
    };
    let config = Config::default();
    let ctx = CheckContext::default();
    match check_workflow(wf, &config, &ctx) {
        Ok(_) => Vec::new(),
        Err(diags) => diags
            .into_iter()
            .map(|d| {
                let (line, column, length) = span_to_caret(source, d.span);
                EditorSpanDiagnostic {
                    rule: d.rule.as_str().to_string(),
                    message: d.message,
                    fix: d.fix,
                    line,
                    column,
                    length,
                }
            })
            .collect(),
    }
}

/// Parses a layered config YAML file locally, returning any 1-based `(line, column, length)` error span.
#[must_use]
pub fn extract_config_span_diagnostics(
    source: &str,
    scope: SettingsScope,
) -> Vec<EditorSpanDiagnostic> {
    let cfg_scope = match scope {
        SettingsScope::Project | SettingsScope::Registration => ConfigScope::Project,
        SettingsScope::Shared => ConfigScope::Shared,
        SettingsScope::Person => ConfigScope::Person,
        SettingsScope::Organization => ConfigScope::Organization,
    };
    match parse_config(source, cfg_scope) {
        Ok(_) => Vec::new(),
        Err(err) => {
            let (line, column, length) = span_to_caret(source, *err.span);
            vec![EditorSpanDiagnostic {
                rule: err.rule.to_string(),
                message: err.message,
                fix: err
                    .fix
                    .unwrap_or_else(|| "fix the configuration YAML at this line".to_string()),
                line,
                column,
                length,
            }]
        }
    }
}

/// Converts a [`SourceSpan`] against `source` into 1-based `(line, column, length)`.
#[must_use]
pub fn span_to_caret(source: &str, span: SourceSpan) -> (usize, usize, usize) {
    let line = span.start_line.max(1);
    let column = span.start_col.max(1);
    let line_text = source.lines().nth(line.saturating_sub(1)).unwrap_or("");
    let line_chars = line_text.chars().count();
    let length = if span.end_line == span.start_line && span.end_col > span.start_col {
        span.end_col.saturating_sub(span.start_col).max(1)
    } else if span.end_byte > span.start_byte {
        source
            .get(span.start_byte..span.end_byte)
            .and_then(|slice| slice.lines().next())
            .map_or(1, |first| first.chars().count().max(1))
    } else {
        line_chars
            .saturating_sub(column.saturating_sub(1))
            .clamp(1, 16)
    };
    (line, column, length)
}

/// Renders one diagnostic with Rustc-style surrounding numbered source lines and aligned carets.
#[must_use]
pub fn format_diagnostic_snippet(
    path_label: &str,
    source: &str,
    diag: &EditorSpanDiagnostic,
) -> Vec<String> {
    let mut out = Vec::new();
    out.push(format!("error[{}]: {}", diag.rule, diag.message));
    out.push(format!("  --> {path_label}:{}:{}", diag.line, diag.column));
    let lines: Vec<&str> = source.lines().collect();
    if let Some(target_idx) = diag.line.checked_sub(1) {
        if target_idx < lines.len() {
            let start = target_idx.saturating_sub(1);
            let end = (target_idx + 1).min(lines.len().saturating_sub(1));
            let gutter_w = (end + 1).to_string().len().max(2);
            out.push(format!("{} |", " ".repeat(gutter_w)));
            for idx in start..=end {
                let raw = lines.get(idx).copied().unwrap_or("");
                let expanded = expand_tabs(raw);
                out.push(format!("{:>gutter_w$} | {expanded}", idx + 1));
                if idx == target_idx {
                    let prefix_chars: String =
                        raw.chars().take(diag.column.saturating_sub(1)).collect();
                    let col_offset = expand_tabs(&prefix_chars).chars().count();
                    let caret_len = diag.length.max(1);
                    out.push(format!(
                        "{} | {}{}",
                        " ".repeat(gutter_w),
                        " ".repeat(col_offset),
                        "^".repeat(caret_len)
                    ));
                }
            }
            out.push(format!("{} |", " ".repeat(gutter_w)));
        }
    }
    if !diag.fix.trim().is_empty() {
        out.push(format!("help: {}", diag.fix.trim()));
    }
    out
}

fn expand_tabs(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut col = 0usize;
    for ch in line.chars() {
        if ch == '\t' {
            let spaces = TAB_STOP_WIDTH - (col % TAB_STOP_WIDTH);
            for _ in 0..spaces {
                out.push(' ');
            }
            col += spaces;
        } else {
            out.push(ch);
            col += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_editor_argv_prefers_visual_and_splits_without_shell() {
        let argv = resolve_editor_argv(Some("code --wait --reuse-window"), Some("vim"));
        assert_eq!(argv, vec!["code", "--wait", "--reuse-window"]);

        let fallback = resolve_editor_argv(Some("   "), Some("nvim -u NONE"));
        assert_eq!(fallback, vec!["nvim", "-u", "NONE"]);
    }

    #[test]
    fn append_editor_target_args_formats_line_jump_for_supported_editors() {
        let mut vim = vec!["nvim".to_string()];
        append_editor_target_args(&mut vim, Path::new("/tmp/a.yaml"), Some(18));
        assert_eq!(vim, vec!["nvim", "+18", "/tmp/a.yaml"]);

        let mut code = vec!["code".to_string()];
        append_editor_target_args(&mut code, Path::new("/tmp/a.yaml"), Some(18));
        assert_eq!(code, vec!["code", "--wait", "--goto", "/tmp/a.yaml:18:1"]);
    }

    #[test]
    fn workflow_span_diagnostics_pinpoint_unknown_node_kind() {
        let yaml = "\
# keep comment
version: 1
description: check span
nodes:
  plan-gate:
    kind: gta
    options:
      approve:
        label: Approve
";
        let diags = extract_workflow_span_diagnostics(yaml);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].rule, "unknown-node-kind");
        assert_eq!(diags[0].line, 6);
        assert_eq!(diags[0].column, 11);
        assert_eq!(diags[0].length, 3);
        let snippet = format_diagnostic_snippet(".yunta/workflows/sample.yaml", yaml, &diags[0]);
        assert!(snippet.iter().any(|l| l.contains("^^^")), "{snippet:?}");
    }

    #[cfg(unix)]
    #[test]
    fn external_editor_roundtrip_preserves_comments_and_retains_buffer_on_nonzero_exit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("edit.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nfile=\"$1\"\nprintf '# preserved comment\\n' > \"$file.tmp\"\ncat \"$file\" >> \"$file.tmp\"\nmv \"$file.tmp\" \"$file\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let req = EditorRequest {
            target: EditorTarget::Workflow {
                name: "demo".to_string(),
                place: WorkflowPlace::Project,
            },
            label: "demo.yaml".to_string(),
            initial_source: "version: 1\ndescription: demo\nnodes:\n  step:\n    kind: command\n    script: echo ok\n    on_failure:\n      \"*\": ask\n"
                .to_string(),
            expected_revision: Some("rev-1".to_string()),
            jump_line: None,
            save_unchanged: false,
        };
        let outcome = run_external_editor_with_argv(&req, &[script.to_string_lossy().to_string()]);
        match outcome {
            EditorOutcome::Edited {
                source,
                local_diagnostics,
                ..
            } => {
                assert!(source.starts_with("# preserved comment\n"));
                assert!(local_diagnostics.is_empty(), "{local_diagnostics:?}");
            }
            other => panic!("expected Edited, got {other:?}"),
        }

        // Non-zero exit retains edited content for recovery instead of discarding.
        let fail_script = dir.path().join("fail_edit.sh");
        std::fs::write(
            &fail_script,
            "#!/bin/sh\necho '# partial edit' >> \"$1\"\nexit 7\n",
        )
        .unwrap();
        std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let failed =
            run_external_editor_with_argv(&req, &[fail_script.to_string_lossy().to_string()]);
        match failed {
            EditorOutcome::Failed {
                source, message, ..
            } => {
                assert!(source.contains("# partial edit"));
                assert!(message.contains("status 7"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }
}
