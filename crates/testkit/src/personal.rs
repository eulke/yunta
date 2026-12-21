//! What a compiled double loads of the person's own content, read from where the real CLI reads
//! it, so a test can plant a decoy there and see whether a confined session loaded it. Each
//! double answers [`crate::script::TurnAction::ReportPersonalContent`] with [`personal_report`].
//!
//! The places and switches follow each real CLI, not the provider catalog: a test that read the
//! catalog's own list would agree with whatever the catalog says. A file the sandbox hides cannot
//! be opened, so it is not loaded, as with the real CLI.
//!
//! - Claude Code loads `~/.claude/CLAUDE.md`, `~/.claude/settings.json` and
//!   `~/.claude/skills/<name>/SKILL.md` unless `--setting-sources` is given without `user`.
//! - Codex loads `AGENTS.md`, `config.toml` and `skills/<name>/SKILL.md` from `$CODEX_HOME`
//!   (`~/.codex` when unset), and `~/.agents/skills/<name>/SKILL.md`.
//! - Antigravity loads `~/.gemini/GEMINI.md` and `~/.gemini/settings.json` unless
//!   `--include-default-customizations=false` is given, and
//!   `~/.gemini/antigravity-cli/skills/<name>/SKILL.md` always.

use std::path::{Path, PathBuf};

/// The CLI a double stands in for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonalCli {
    ClaudeCode,
    Codex,
    Antigravity,
}

/// The first line of each personal file `cli`, started with `args` in this process's environment,
/// would load and could open.
#[must_use]
fn loaded_personal_content(cli: PersonalCli, args: &[String]) -> Vec<String> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    match cli {
        PersonalCli::ClaudeCode => {
            let sources = args
                .windows(2)
                .find(|w| w.first().map(String::as_str) == Some("--setting-sources"))
                .and_then(|w| w.get(1));
            let user = sources.is_none_or(|list| list.split(',').any(|s| s.trim() == "user"));
            if user {
                let claude = home.join(".claude");
                files.push(claude.join("CLAUDE.md"));
                files.push(claude.join("settings.json"));
                files.extend(skill_files(&claude.join("skills")));
            }
        }
        PersonalCli::Codex => {
            let codex_home =
                std::env::var_os("CODEX_HOME").map_or_else(|| home.join(".codex"), PathBuf::from);
            files.push(codex_home.join("AGENTS.md"));
            files.push(codex_home.join("config.toml"));
            files.extend(skill_files(&codex_home.join("skills")));
            files.extend(skill_files(&home.join(".agents/skills")));
        }
        PersonalCli::Antigravity => {
            let gemini = home.join(".gemini");
            if !args
                .iter()
                .any(|a| a == "--include-default-customizations=false")
            {
                files.push(gemini.join("GEMINI.md"));
                files.push(gemini.join("settings.json"));
            }
            files.extend(skill_files(&gemini.join("antigravity-cli/skills")));
        }
    }
    files
        .iter()
        .filter_map(|file| std::fs::read_to_string(file).ok())
        .filter_map(|text| text.lines().next().map(|line| line.trim().to_string()))
        .filter(|line| !line.is_empty())
        .collect()
}

/// The voice line a double answers with: what it loaded, or `none`.
#[must_use]
pub fn personal_report(cli: PersonalCli, args: &[String]) -> String {
    let loaded = loaded_personal_content(cli, args);
    if loaded.is_empty() {
        "personal content loaded: none".to_string()
    } else {
        format!("personal content loaded: {}", loaded.join(", "))
    }
}

/// `<dir>/<name>/SKILL.md` for each skill directory `dir` lists, when it can be listed.
fn skill_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("SKILL.md"))
        .collect();
    files.sort();
    files
}
