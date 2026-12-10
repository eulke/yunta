//! Verifies that every `yunta ...` CLI command shown in `README.md` and
//! `docs/**/*.md` fenced shell blocks parses cleanly through `clap` (and validates
//! `--note` addresses through `parse_note_address`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};

use clap::Parser;
use yunta::cli::{Cli, Command};
use yunta::commands::parse_note_address;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn collect_markdown_files(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.join("README.md")];
    let docs_dir = root.join("docs");
    if docs_dir.is_dir() {
        walk_md(&docs_dir, &mut out);
    }
    out.sort();
    out
}

fn walk_md(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_md(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

fn is_shell_fence(lang: &str) -> bool {
    matches!(
        lang.trim().to_ascii_lowercase().as_str(),
        "sh" | "bash" | "shell" | "zsh" | "console"
    )
}

/// Splits a single shell command line into tokens, respecting single/double quotes
/// and stopping at an unquoted `#` comment or unquoted `|` pipeline operator.
fn split_shell_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in line.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            has_token = true;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            has_token = true;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                has_token = true;
            }
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            '#' if !has_token => break,
            '|' => break,
            c if c.is_whitespace() => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            _ => {
                current.push(ch);
                has_token = true;
            }
        }
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

/// Replaces `<placeholder>` tokens, `--flag=<placeholder>`, and `$ENV_VAR` references
/// with valid synthetic values matching the placeholder type.
fn substitute_placeholder(token: &str) -> String {
    if let Some((flag, rest)) = token.split_once('=') {
        if flag.starts_with('-') {
            return format!("{flag}={}", substitute_placeholder(rest));
        }
    }
    if token.starts_with('$') {
        return "synthetic-env-val".to_string();
    }
    if token.starts_with('<') && token.ends_with('>') {
        let inner = token[1..token.len() - 1].to_ascii_lowercase();
        if inner.contains("ms")
            || inner.contains("num")
            || inner.contains("seq")
            || inner.contains("cursor")
            || inner.contains("level")
            || inner.contains("amount")
            || inner.contains("limit")
            || inner.contains("line")
            || inner.contains("port")
        {
            return "1".to_string();
        }
        if inner.contains("url") {
            return "https://example.invalid/hook".to_string();
        }
        if inner.contains("addr") || inner.contains("host") {
            return "127.0.0.1:8443".to_string();
        }
        if inner.contains("sha") {
            return "0123456789abcdef".to_string();
        }
        if inner.contains("path") || inner.contains("file") || inner.contains("dir") {
            return "demo.yaml".to_string();
        }
        return "sample-id".to_string();
    }
    token.to_string()
}

/// Drops leading shell environment assignments (`KEY=VALUE`) before the command name.
fn strip_leading_env_assignments(tokens: Vec<String>) -> Vec<String> {
    let mut iter = tokens.into_iter().peekable();
    while let Some(tok) = iter.peek() {
        let is_env = tok.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if is_env {
            iter.next();
        } else {
            break;
        }
    }
    iter.collect()
}

#[test]
fn every_documented_yunta_cli_example_parses_with_clap() {
    let root = workspace_root();
    let files = collect_markdown_files(&root);
    let mut checked_commands = 0usize;
    let mut failures = Vec::new();

    for path in files {
        let rel = path.strip_prefix(&root).unwrap_or(&path).display();
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };

        let mut in_shell_block = false;
        let mut pending = String::new();
        let mut pending_line = 0usize;

        for (idx, raw_line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if let Some(fence) = trimmed.strip_prefix("```") {
                if in_shell_block {
                    in_shell_block = false;
                    pending.clear();
                } else if is_shell_fence(fence) {
                    in_shell_block = true;
                }
                continue;
            }
            if !in_shell_block {
                continue;
            }

            if let Some(cont) = trimmed.strip_suffix('\\') {
                if pending.is_empty() {
                    pending_line = line_no;
                }
                pending.push_str(cont);
                pending.push(' ');
                continue;
            }

            let effective_line = if pending.is_empty() {
                pending_line = line_no;
                trimmed.to_string()
            } else {
                pending.push_str(trimmed);
                std::mem::take(&mut pending)
            };

            let stripped = effective_line
                .strip_prefix("$ ")
                .unwrap_or(&effective_line)
                .trim();
            if stripped.is_empty() || stripped.starts_with('#') {
                continue;
            }

            let tokens = strip_leading_env_assignments(split_shell_tokens(stripped));
            if tokens.first().map(String::as_str) != Some("yunta") {
                continue;
            }
            let substituted: Vec<String> = tokens
                .into_iter()
                .map(|t| substitute_placeholder(&t))
                .collect();

            checked_commands += 1;
            match Cli::try_parse_from(&substituted) {
                Ok(parsed) => {
                    if let Some(Command::Decide(decide)) = parsed.command {
                        let (pairs, _) = decide.notes.as_chunks::<2>();
                        for [addr, _body] in pairs {
                            if let Err(err) = parse_note_address(addr) {
                                failures.push(format!(
                                    "{rel}:{pending_line}: invalid `--note` address `{addr}` in `{stripped}` -> {err}"
                                ));
                            }
                        }
                    }
                }
                Err(err) => {
                    failures.push(format!("{rel}:{pending_line}: `{stripped}` -> {err}"));
                }
            }
        }
    }

    assert!(
        checked_commands >= 30,
        "expected at least 30 documented yunta commands, only found {checked_commands}"
    );
    assert!(
        failures.is_empty(),
        "documented CLI examples failed `clap` parsing:\n{}",
        failures.join("\n")
    );
}
