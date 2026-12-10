//! Grouped root help, Surco-styled `clap` parsing, and per-stream color
//! handling for the `yunta` CLI.

use std::ffi::OsString;

use clap::{Command, CommandFactory, FromArgMatches};
use surco_cli::{clap_styles, Paint};
use surco_core::Tone;

use crate::cli::Cli;

/// Leading indentation before each command or example row in root help.
const HELP_INDENT: &str = "  ";

/// Horizontal gap between the command column and its summary in root help.
const HELP_GAP: &str = "  ";

/// Visible subcommands grouped in the order a person meets them.
/// Every visible subcommand belongs to exactly one group.
#[cfg(unix)]
pub(crate) const GROUPS: [(&str, &[&str]); 6] = [
    ("Start", &["init", "doctor", "login"]),
    ("Workflows", &["new", "show", "check", "graph", "schema"]),
    (
        "Runs and decisions",
        &[
            "run", "list", "status", "decide", "say", "stop", "resume", "grant", "close", "sync",
            "open", "tui",
        ],
    ),
    (
        "Evidence and audit",
        &["receipt", "verify", "stats", "events", "audit"],
    ),
    (
        "Platform",
        &[
            "workspace",
            "knowledge",
            "ingest",
            "merge-queue",
            "initiative",
            "adoption",
            "metrics",
            "learning",
            "deployment",
        ],
    ),
    (
        "Operate and extend",
        &[
            "pack",
            "provider",
            "config",
            "project",
            "schedule",
            "webhook",
            "policy",
            "token",
            "daemon",
            "gc",
            "diagnose",
            "backup",
            "restore",
            "mcp",
            "bridge",
            "completions",
        ],
    ),
];

/// Visible subcommands on Windows (remote client only: no local daemon host commands).
#[cfg(not(unix))]
pub(crate) const GROUPS: [(&str, &[&str]); 6] = [
    ("Start", &["init", "doctor", "login"]),
    ("Workflows", &["new", "show", "check", "graph", "schema"]),
    (
        "Runs and decisions",
        &[
            "run", "list", "status", "decide", "say", "stop", "resume", "grant", "close", "sync",
            "open", "tui",
        ],
    ),
    (
        "Evidence and audit",
        &["receipt", "verify", "stats", "events", "audit"],
    ),
    (
        "Platform",
        &[
            "workspace",
            "knowledge",
            "ingest",
            "merge-queue",
            "initiative",
            "adoption",
            "metrics",
            "learning",
            "deployment",
        ],
    ),
    (
        "Operate and extend",
        &[
            "pack",
            "provider",
            "config",
            "project",
            "schedule",
            "webhook",
            "policy",
            "token",
            "daemon",
            "gc",
            "diagnose",
            "backup",
            "mcp",
            "completions",
        ],
    ),
];

/// Representative first-step examples printed at the bottom of `yunta --help`.
pub(crate) const EXAMPLES: [(&str, &str); 4] = [
    ("yunta init", "prepare the repository for yunta"),
    ("yunta list", "show discoverable workflows"),
    (
        "yunta run yunta/fix \"Fix flaky test\"",
        "start a verified run",
    ),
    ("yunta list --runs", "show this repository's runs"),
];

/// Builds the root `clap::Command` styled in `paint` with grouped subcommand help.
#[must_use]
pub fn build_command(paint: Paint) -> Command {
    let base = Cli::command();
    let tmpl = root_help_template(&base, paint);
    base.styles(clap_styles(paint)).help_template(tmpl)
}

fn root_help_template(command: &Command, paint: Paint) -> String {
    let heading = |title: &str| paint.word(Tone::Muted, &format!("{title}:"));
    let col = GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);

    let mut out = String::from("{about-with-newline}\n{usage-heading} {usage}\n");
    for (group, names) in GROUPS {
        out.push_str(&format!("\n{}\n", heading(group)));
        for name in names {
            let about = command
                .find_subcommand(name)
                .and_then(Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            out.push_str(&format_row(name, col, &about, paint));
        }
    }
    out.push_str(&format!(
        "\n{}\n{{options}}\n\n{}\n",
        heading("Options"),
        heading("Examples")
    ));
    let example_col = EXAMPLES.iter().map(|(cmd, _)| cmd.len()).max().unwrap_or(0);
    for (example, desc) in EXAMPLES {
        out.push_str(&format_row(example, example_col, desc, paint));
    }
    out
}

fn format_row(typed: &str, column: usize, desc: &str, paint: Paint) -> String {
    let pad = " ".repeat(column.saturating_sub(typed.len()));
    format!(
        "{HELP_INDENT}{}{pad}{HELP_GAP}{desc}\n",
        paint.word(Tone::Strong, typed)
    )
}

/// Parses `args` (including `argv[0]`) using `stdout_paint` for help/version and
/// `stderr_paint` for usage refusals.
pub fn parse_cli(
    args: &[OsString],
    stdout_paint: Paint,
    stderr_paint: Paint,
) -> Result<Cli, clap::Error> {
    let matches = build_command(stdout_paint)
        .try_get_matches_from(args.iter().cloned())
        .map_err(|err| {
            if err.use_stderr() {
                build_command(stderr_paint)
                    .try_get_matches_from(args.iter().cloned())
                    .err()
                    .unwrap_or(err)
            } else {
                err
            }
        })?;
    Cli::from_arg_matches(&matches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use surco_core::{Layer, Tone};

    fn visible_subcommands() -> Vec<String> {
        Cli::command()
            .get_subcommands()
            .filter(|c| !c.is_hide_set() && c.get_name() != "help")
            .map(|c| c.get_name().to_string())
            .collect()
    }

    fn argv(words: &[&str]) -> Vec<OsString> {
        words.iter().copied().map(OsString::from).collect()
    }

    #[test]
    fn clap_command_tree_passes_debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn every_visible_subcommand_is_in_exactly_one_help_group() {
        let grouped: Vec<&str> = GROUPS
            .iter()
            .flat_map(|(_, names)| names.iter().copied())
            .collect();
        let visible = visible_subcommands();
        for name in &visible {
            let count = grouped.iter().filter(|listed| **listed == name).count();
            assert_eq!(count, 1, "subcommand `{name}` appears in {count} groups");
        }
        for name in grouped {
            assert!(
                visible.iter().any(|c| c == name),
                "grouped entry `{name}` is not a visible subcommand"
            );
        }
    }

    #[test]
    fn every_summary_is_at_most_fifty_characters() {
        let cmd = Cli::command();
        for name in visible_subcommands() {
            let about = cmd
                .find_subcommand(&name)
                .and_then(Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            assert!(
                !about.is_empty() && about.chars().count() <= 50,
                "subcommand `{name}` summary `{about}` must be 1..=50 chars"
            );
        }
    }

    #[test]
    fn every_example_is_a_command_line_yunta_reads() {
        for (example, _) in EXAMPLES {
            let tokens = split_example(example);
            assert!(
                Cli::try_parse_from(&tokens).is_ok(),
                "example `{example}` failed to parse"
            );
        }
    }

    fn split_example(raw: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_quotes = false;
        for ch in raw.chars() {
            match ch {
                '"' => in_quotes = !in_quotes,
                c if c.is_whitespace() && !in_quotes => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                c => cur.push(c),
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    #[test]
    fn refusal_and_help_take_the_paint_of_their_own_stream() {
        let plain = Paint::Plain;
        let ansi = Paint::Color {
            layer: Layer::Ansi16,
            links: false,
        };
        let refused = argv(&["yunta", "--no-such-flag"]);
        let asked = argv(&["yunta", "--help"]);

        let ref_plain = parse_cli(&refused, plain, plain)
            .unwrap_err()
            .render()
            .ansi()
            .to_string();
        let ref_out_only = parse_cli(&refused, ansi, plain)
            .unwrap_err()
            .render()
            .ansi()
            .to_string();
        let ref_err_only = parse_cli(&refused, plain, ansi)
            .unwrap_err()
            .render()
            .ansi()
            .to_string();
        assert_eq!(ref_plain, ref_out_only);
        assert_ne!(ref_plain, ref_err_only);

        let help_plain = parse_cli(&asked, plain, plain)
            .unwrap_err()
            .render()
            .ansi()
            .to_string();
        let help_err_only = parse_cli(&asked, plain, ansi)
            .unwrap_err()
            .render()
            .ansi()
            .to_string();
        let help_out_only = parse_cli(&asked, ansi, plain)
            .unwrap_err()
            .render()
            .ansi()
            .to_string();
        assert_eq!(help_plain, help_err_only);
        assert_ne!(help_plain, help_out_only);
        assert!(help_out_only.contains(&ansi.word(Tone::Muted, "Start:")));
    }
}
