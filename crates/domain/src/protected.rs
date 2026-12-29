//! The files that a step does not change just because its scope is as wide as the tree.
//!
//! [`RULES_OF_A_RUN`] say what the run may do and what its agents read first. Nothing opens them.
//! Nobody gives a step the instructions of a folder beneath the root either
//! ([`is_closed_to_all`]), because a CLI reads those too.
//!
//! [`SETTINGS_OF_TOOLS`] start programs on the person's computer: an editor runs the tasks of the
//! folder that it opens, an agent its hooks and its servers, a shell its variables. What a step
//! writes there runs later as the person, outside any box and before anybody reads the change. So
//! a step changes them only when its scope names them, as the scope of a task about them does.
//! [`OpenedSettings`] says which ones a scope names, and where.
//! `.husky` and other scripts of a project are not among them: they run when the person commits or
//! builds, with the change in sight.
//!
//! Neither depends on letter case. The disk of a Mac gives `.VSCode` to the editor that looks for
//! `.vscode`, also when the step ran on Linux.
//!
//! What a project protects besides, `judges` and `permissions.paths.deny`, is in its configuration.

#[cfg(feature = "full")]
use std::collections::{BTreeMap, BTreeSet};

/// What holds the rules of a run and of its agents. No scope, approval or setting opens it.
pub const RULES_OF_A_RUN: [&str; 4] = [".git", ".yunta", "AGENTS.md", "CLAUDE.md"];

/// The settings that a person's tools take from a folder when they open it. A `/` at the end says
/// that it is a folder.
pub const SETTINGS_OF_TOOLS: [&str; 11] = [
    ".claude/",
    ".codex/",
    ".cursor/",
    ".envrc",
    ".gemini/",
    ".gitconfig",
    ".gitmodules",
    ".idea/",
    ".mcp.json",
    ".vscode/",
    ".zed/",
];

/// `name` as the disk of a Mac compares it, which takes `ſ` for an `s` too.
fn folded(name: &str) -> String {
    let upper = name.chars().flat_map(char::to_uppercase);
    upper.flat_map(char::to_lowercase).collect()
}

/// Whether `path` of the tree is one of [`RULES_OF_A_RUN`] or is inside it.
#[must_use]
pub fn is_rule_of_a_run(path: &str) -> bool {
    let first = folded(path.split('/').next().unwrap_or_default());
    RULES_OF_A_RUN.iter().any(|rules| first == folded(rules))
}

/// Whether no plan names `path`, no request asks for it and nobody can say yes to it: it is one of
/// [`RULES_OF_A_RUN`], or the instructions for agents of a folder at any depth.
#[must_use]
pub fn is_closed_to_all(path: &str) -> bool {
    let clean = path.trim().trim_start_matches("./").trim_end_matches('/');
    let name = folded(clean.rsplit('/').next().unwrap_or_default());
    let mut instructions = RULES_OF_A_RUN.iter().filter(|rules| rules.ends_with(".md"));
    is_rule_of_a_run(clean) || instructions.any(|rules| name == folded(rules))
}

/// Whether `path` of the tree is one of [`SETTINGS_OF_TOOLS`] or is inside it, at any depth.
#[must_use]
pub fn is_a_setting_of_a_tool(path: &str) -> bool {
    let is_one = |part: &str| SETTINGS_OF_TOOLS.iter().any(|tool| part == name_of(tool));
    folded(path).split('/').any(is_one)
}

/// The [`SETTINGS_OF_TOOLS`] that the patterns of a scope open: those that a pattern names, in the
/// places that it matches. `web/.vscode/**` opens those of `web` and leaves those of the root
/// closed, and `**` opens none.
#[cfg(feature = "full")]
#[derive(Debug, Default)]
pub struct OpenedSettings {
    /// For each of the settings, the patterns that name it.
    named: BTreeMap<&'static str, globset::GlobSet>,
    at_the_root: BTreeSet<&'static str>,
}

#[cfg(feature = "full")]
impl OpenedSettings {
    #[must_use]
    pub fn by<'a>(scope: impl IntoIterator<Item = &'a String>) -> Self {
        let mut opened = Self::default();
        let mut naming = BTreeMap::<_, Vec<String>>::new();
        for pattern in scope {
            let pattern = folded(pattern.trim());
            // A scope can also spell out a file with the marks of a pattern in its name: `[id].json`.
            let itself = globset::escape(&pattern);
            for pattern in alternatives(pattern).chain([itself]) {
                let pattern = pattern.trim_start_matches("./");
                let first = pattern.split('/').find(|part| *part != "**");
                for settings in SETTINGS_OF_TOOLS {
                    let name = name_of(settings);
                    if pattern.split('/').any(|part| part == name) {
                        naming.entry(settings).or_default().push(pattern.into());
                    }
                    if first == Some(name) {
                        opened.at_the_root.insert(settings);
                    }
                }
            }
        }
        for (settings, naming) in naming {
            let naming = crate::config::compile_protected_globs_best_effort(&naming);
            opened.named.extend(naming.map(|naming| (settings, naming)));
        }
        opened
    }

    /// Whether `path` of the tree is, or is inside, a setting that stays closed.
    #[must_use]
    pub fn leave_closed(&self, path: &str) -> bool {
        let path = folded(path);
        let is_open = |settings| {
            let naming = self.named.get(settings);
            naming.is_some_and(|naming| naming.is_match(&path))
        };
        path.split('/').any(|part| {
            let mut settings = SETTINGS_OF_TOOLS.into_iter();
            settings.any(|settings| part == name_of(settings) && !is_open(settings))
        })
    }

    /// Whether a scope that took `pattern` too would open a setting that these leave closed.
    #[must_use]
    pub fn are_widened_by(&self, pattern: &str) -> bool {
        alternatives(pattern.trim().into()).any(|path| self.leave_closed(&path))
    }

    /// The settings that stay closed at the root of the tree, where a box holds them whole.
    #[must_use]
    pub fn closed_at_the_root(&self) -> Vec<&'static str> {
        let settings = SETTINGS_OF_TOOLS.into_iter();
        settings
            .filter(|settings| !self.at_the_root.contains(settings))
            .collect()
    }
}

/// One of [`SETTINGS_OF_TOOLS`] without the `/` of a folder.
fn name_of(settings: &str) -> &str {
    settings.trim_end_matches('/')
}

/// The patterns that `pattern` stands for, one for each choice in its braces, because a setting that
/// one choice names stays closed in the others: `{web/.vscode,src}/**` gives `web/.vscode/**` and
/// `src/**`.
#[cfg(feature = "full")]
fn alternatives(pattern: String) -> impl Iterator<Item = String> {
    /// How many are looked at. A person writes a handful, and an agent can write in one line more
    /// than fit in memory. What the rest name stays closed.
    const LOOKED_AT: usize = 1000;
    let mut pending = vec![pattern];
    let next = move || loop {
        let pattern = pending.pop()?;
        // The first pair of braces that closes has no other inside.
        let choices = pattern.split_once('}').and_then(|(open, after)| {
            let (before, choices) = open.rsplit_once('{')?;
            Some((before, choices, after))
        });
        let Some((before, choices, after)) = choices else {
            return Some(pattern);
        };
        let choices = choices.split(',');
        pending.extend(choices.map(|choice| format!("{before}{choice}{after}")));
    };
    std::iter::from_fn(next).take(LOOKED_AT)
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;

    fn opened_by(scope: &[&str]) -> OpenedSettings {
        OpenedSettings::by(&scope.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn a_scope_opens_the_settings_that_it_names_and_no_other() {
        let (closed, open) = (true, false);
        for (scope, path, expected) in [
            (&["**"][..], "src/main.rs", open),
            (&["**"], ".vscode/tasks.json", closed),
            (&["**"], "web/.envrc", closed),
            // A Mac reads these as `web/.vscode/tasks.json`.
            (&["**"], "web/.VSCode/tasks.json", closed),
            (&["**"], "web/.v\u{17f}code/tasks.json", closed),
            (&["web/.VSCode/**"], "web/.vscode/tasks.json", open),
            (&["web/.vscode/**"], "web/.VSCode/tasks.json", open),
            (&[".v*/**", "docs/vscode/**"], ".vscode/tasks.json", closed),
            (&[".vscode/**"], ".vscode/tasks.json", open),
            (&[".vscode"], ".vscode/tasks.json", open),
            (&["**/.vscode/**"], "web/.vscode/tasks.json", open),
            (&["{.vscode,src}/**"], ".vscode/tasks.json", open),
            (&["{.vscode,src}/**"], "src/.vscode/tasks.json", closed),
            (&["{docs/.vscode,*}/**"], ".vscode/tasks.json", closed),
            (&["a/{b,{c,.vscode}}/**"], "a/.vscode/tasks.json", open),
            (&["a/{b,{c,.vscode}}/**"], "a/b/.vscode/tasks.json", closed),
            (&["**", "docs/.vscode/**"], "docs/.vscode/tasks.json", open),
            (&["**", "docs/.vscode/**"], ".vscode/tasks.json", closed),
            (&["**", ".vscode/launch.json"], ".vscode/tasks.json", closed),
            (&[".vscode/**"], ".vscode/.envrc", closed),
            (&[".vscode/{a}[.json"], ".vscode/{a}[.json", open),
            (&[".vscode/{a}[.json"], ".vscode/tasks.json", closed),
        ] {
            assert_eq!(
                opened_by(scope).leave_closed(path),
                expected,
                "{scope:?}: {path}"
            );
        }
    }

    /// Reached by: `crates/domain/src/outside_plan/leeway.rs`
    #[test]
    fn a_pattern_that_names_a_closed_setting_would_widen_a_scope() {
        for (scope, pattern, widens) in [
            (&["**"][..], "src/**", false),
            (&["**"], ".vscode/tasks.json", true),
            (&["**"], "web/.vscode/", true),
            (&["src/**"], "{src,.vscode}/**", true),
            (&[".vscode/**"], "{src,.vscode}/**", false),
            (&[".vscode/**"], ".vscode/*.json", false),
            (&[".vscode/launch.json"], ".vscode/**", true),
            // It names none, so a scope with it leaves them closed too.
            (&["src/**"], ".v*/**", false),
        ] {
            assert_eq!(
                opened_by(scope).are_widened_by(pattern),
                widens,
                "{scope:?}: {pattern}"
            );
        }
    }

    /// One line can stand for more patterns than fit in memory, and what it names stays closed.
    #[test]
    fn a_pattern_with_endless_alternatives_opens_nothing_and_takes_no_time() {
        let endless = "{a,b}".repeat(64) + "/.vscode/**";
        let opened = opened_by(&[&endless]);
        assert!(opened.leave_closed(".vscode/tasks.json"));
        assert_eq!(opened.closed_at_the_root(), SETTINGS_OF_TOOLS);
    }

    #[test]
    fn a_box_holds_the_settings_of_the_root_that_no_pattern_reaches() {
        assert_eq!(opened_by(&["**"]).closed_at_the_root(), SETTINGS_OF_TOOLS);
        let (closed, open) = (true, false);
        for (pattern, expected) in [
            (".vscode/launch.json", open),
            (" ./.vscode/**", open),
            (".VSCode/**", open),
            ("**/.vscode/**", open),
            ("{.vscode,src}/**", open),
            ("{src,.vscode/launch.json}", open),
            ("{src,./.vscode}/**", open),
            (".vscode/[.json", open),
            ("docs/.vscode/**", closed),
            ("*/.vscode/**", closed),
            ("{docs,web}/.vscode/**", closed),
            ("{docs/.vscode,src}/**", closed),
        ] {
            let held = opened_by(&[pattern]).closed_at_the_root();
            assert_eq!(held.contains(&".vscode/"), expected, "{pattern}");
            assert!(held.contains(&".envrc"), "{pattern}");
        }
    }

    #[test]
    fn the_rules_of_a_run_are_at_the_root_in_any_letter_case() {
        for rules in [
            ".git",
            ".yunta/config.yaml",
            ".Yunta/config.yaml",
            "Claude.md",
        ] {
            assert!(is_rule_of_a_run(rules), "{rules}");
        }
        for other in [
            "docs/AGENTS.md",
            ".gitignore",
            "AGENTS.mdx",
            "yunta/config.yaml",
        ] {
            assert!(!is_rule_of_a_run(other), "{other}");
        }
    }

    #[test]
    fn the_instructions_for_agents_are_closed_in_every_folder() {
        for closed in [
            ".git",
            "./.git/hooks/x",
            ".Yunta/config.yaml",
            "AGENTS.md",
            "docs/deep/AGENTS.md",
            "docs/AGENTS.md/",
            "web/Claude.md",
        ] {
            assert!(is_closed_to_all(closed), "{closed}");
        }
        for other in [
            ".github/x.yml",
            ".gitignore",
            "docs/.git/x",
            "MY_AGENTS.md",
            "x/.yunta.md",
        ] {
            assert!(!is_closed_to_all(other), "{other}");
        }
    }
}
