//! The files that a step does not change just because its scope is as wide as the tree.
//!
//! [`RULES_OF_A_RUN`] say what the run may do and what its agents read first. Nothing opens them.
//!
//! [`SETTINGS_OF_TOOLS`] start programs on the person's computer: an editor runs the tasks of the
//! folder that it opens, an agent its hooks and its servers, a shell its variables. What a step
//! writes there runs later as the person, outside any box and before anybody reads the change. So
//! a step changes them only when its scope names them, as the scope of a task about them does.
//! `.husky` and other scripts of a project are not among them: they run when the person commits or
//! builds, with the change in sight.
//!
//! What a project protects besides, `judges` and `permissions.paths.deny`, is in its configuration.

use std::collections::BTreeSet;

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

/// The [`SETTINGS_OF_TOOLS`] that no pattern of `scope` names. `.vscode/launch.json` and
/// `web/.vscode/**` name `.vscode/`, and `**` names none.
#[must_use]
pub fn settings_closed_to<'a>(scope: impl IntoIterator<Item = &'a String>) -> Vec<&'static str> {
    let named: BTreeSet<&str> = scope
        .into_iter()
        .flat_map(|pattern| pattern.trim().split('/'))
        .collect();
    let is_named = |settings: &&str| named.contains(settings.trim_end_matches('/'));
    SETTINGS_OF_TOOLS
        .into_iter()
        .filter(|settings| !is_named(settings))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_opens_the_settings_of_a_tool_only_when_it_names_them() {
        let closed = |scope: &[&str]| {
            let scope: Vec<String> = scope.iter().map(ToString::to_string).collect();
            settings_closed_to(&scope)
        };
        for wide in [
            &[][..],
            &["**"],
            &["*", "src/**", ".v*/**", "docs/vscode/**"],
        ] {
            assert_eq!(closed(wide), SETTINGS_OF_TOOLS, "{wide:?}");
        }
        let named = closed(&["./.vscode/launch.json", "web/.claude/**", " .mcp.json"]);
        for opened in [".vscode/", ".claude/", ".mcp.json"] {
            assert!(!named.contains(&opened), "{opened} in {named:?}");
        }
        assert_eq!(named.len(), SETTINGS_OF_TOOLS.len() - 3);
    }
}
