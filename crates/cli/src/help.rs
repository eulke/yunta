//! Grouped root help, Surco-styled `clap` parsing, and per-stream color
//! handling for the `yunta` CLI.

use std::ffi::OsString;

use clap::{Command, CommandFactory, FromArgMatches};
use surco_cli::{clap_styles, ColorDepth};
use surco_term::{resolve_cell_style, CellStyle};
use surco_tokens::{Theme, Tone};
use surco_tty::{sgr_sequence, SGR_RESET};

use crate::cli::Cli;

/// Per-stream color depth and Surco theme applied to CLI help and usage output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelpStyle {
    pub theme: Theme,
    pub depth: ColorDepth,
}

impl HelpStyle {
    /// Monochrome plain styling emitting zero ANSI escape sequences.
    #[must_use]
    pub const fn plain() -> Self {
        Self {
            theme: Theme::dark(),
            depth: ColorDepth::Plain,
        }
    }

    /// Creates a stream style for `theme` quantized at `depth`.
    #[must_use]
    pub const fn new(theme: Theme, depth: ColorDepth) -> Self {
        Self { theme, depth }
    }

    /// Styles `text` in `tone` for this stream, returning plain text when `depth` is `Plain`.
    #[must_use]
    pub fn word(self, tone: Tone, text: &str) -> String {
        if self.depth == ColorDepth::Plain || text.is_empty() {
            return text.to_string();
        }
        let style = match tone {
            Tone::Strong => CellStyle::plain().tone(Tone::Strong).bold(),
            other => CellStyle::plain().tone(other),
        };
        let resolved = resolve_cell_style(style, &self.theme, self.depth);
        let seq = sgr_sequence(resolved, self.depth);
        if seq.is_empty() {
            text.to_string()
        } else {
            format!("{seq}{text}{SGR_RESET}")
        }
    }
}

/// Leading indentation before each command or example row in root help.
const HELP_INDENT: &str = "  ";

/// Horizontal gap between the command column and its summary in root help.
const HELP_GAP: &str = "  ";

/// Visible subcommands grouped in the order a person meets them.
/// Every visible subcommand belongs to exactly one group.
pub(crate) const GROUPS: [(&str, &[&str]); 6] = [
    (
        "Start",
        &[
            #[cfg(unix)]
            "practice",
            "init",
            "doctor",
            "login",
            "logout",
        ],
    ),
    (
        "Workflows",
        &["new", "show", "check", "graph", "workflow", "schema"],
    ),
    (
        "Runs and decisions",
        &[
            "run", "list", "status", "read", "changes", "ask", "decide", "say", "stop", "resume",
            "grant", "close", "delete", "prune", "sync", "open", "tui",
        ],
    ),
    (
        "Evidence and audit",
        &["receipt", "verify", "stats", "events", "audit"],
    ),
    (
        "Platform",
        &[
            "organization",
            "team",
            "workspace",
            "work",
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
            "settings",
            "config",
            "project",
            "schedule",
            "webhook",
            "policy",
            "token",
            "identity",
            "daemon",
            "gc",
            "diagnose",
            "backup",
            #[cfg(unix)]
            "restore",
            "migrate",
            "mcp",
            "bridge",
            "completions",
        ],
    ),
];

/// Representative first-step examples printed at the bottom of `yunta --help`.
pub(crate) const EXAMPLES: &[(&str, &str)] = &[
    #[cfg(unix)]
    (
        "yunta practice --dry-run",
        "preview a local example without a provider",
    ),
    ("yunta init --dry-run", "inspect setup before writing files"),
    ("yunta init", "prepare the repository for yunta"),
    ("yunta list", "show discoverable workflows"),
    (
        "yunta run yunta/fix \"Fix flaky test\" --preflight",
        "check launch without starting",
    ),
    (
        "yunta run yunta/fix \"Fix flaky test\"",
        "start a verified run",
    ),
    ("yunta list --runs", "show this repository's runs"),
    ("yunta tui", "review decisions and verify receipts"),
    ("yunta mcp", "connect an assistant via stdio"),
];

/// Builds the root `clap::Command` styled in `style` with grouped subcommand help.
#[must_use]
pub fn build_command(style: HelpStyle) -> Command {
    let base = Cli::command();
    let tmpl = root_help_template(&base, style);
    base.styles(clap_styles(&style.theme, style.depth))
        .help_template(tmpl)
}

fn root_help_template(command: &Command, style: HelpStyle) -> String {
    let heading = |title: &str| style.word(Tone::Muted, &format!("{title}:"));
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
            out.push_str(&format_row(name, col, &about, style));
        }
    }
    out.push_str(&format!(
        "\n{}\n{{options}}\n\n{}\n",
        heading("Options"),
        heading("Examples")
    ));
    let example_col = EXAMPLES.iter().map(|(cmd, _)| cmd.len()).max().unwrap_or(0);
    for (example, desc) in EXAMPLES {
        out.push_str(&format_row(example, example_col, desc, style));
    }
    out
}

fn format_row(typed: &str, column: usize, desc: &str, style: HelpStyle) -> String {
    let pad = " ".repeat(column.saturating_sub(typed.len()));
    format!(
        "{HELP_INDENT}{}{pad}{HELP_GAP}{desc}\n",
        style.word(Tone::Strong, typed)
    )
}

/// Parses `args` (including `argv[0]`) using `stdout_style` for help/version and
/// `stderr_style` for usage refusals.
pub fn parse_cli(
    args: &[OsString],
    stdout_style: HelpStyle,
    stderr_style: HelpStyle,
) -> Result<Cli, clap::Error> {
    let matches = build_command(stdout_style)
        .try_get_matches_from(args.iter().cloned())
        .map_err(|err| {
            if err.use_stderr() {
                build_command(stderr_style)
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
    use surco_tokens::{Theme, Tone};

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
            let tokens = shlex::split(example).expect("valid shell example");
            assert!(
                Cli::try_parse_from(&tokens).is_ok(),
                "example `{example}` failed to parse"
            );
        }
    }

    #[test]
    fn refusal_and_help_take_the_paint_of_their_own_stream() {
        let plain = HelpStyle::plain();
        let ansi = HelpStyle::new(Theme::dark(), ColorDepth::Ansi16);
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
