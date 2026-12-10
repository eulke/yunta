//! Architectural boundary smells: process-spawning ownership, UI domain isolation,
//! Surco type shadowing, sleep in tests, discarded results, and fold wildcards.

use std::path::Path;

use super::corpus::{crate_src_dirs, entries, is_test_source, rs_files};
use super::read_corpus;
use super::shape::{code_lines, production_only};

/// Counts discarded `Result`s (`let _ =` or standalone `.ok();`) without a
/// `// best-effort:` line directly above.
pub(super) fn discarded_results(text: &str) -> usize {
    let lines: Vec<&str> = text.lines().collect();
    (0..lines.len())
        .filter(|&at| {
            let line = lines.get(at).copied().unwrap_or("").trim_start();
            line.starts_with("let _ =") || (line.ends_with(".ok();") && !line.contains(" = "))
        })
        .filter(|&at| {
            !(at > 0
                && lines
                    .get(at - 1)
                    .is_some_and(|prev| prev.trim_start().starts_with("// best-effort:")))
        })
        .count()
}

/// Enforces subprocess spawning ownership across production crates:
/// - `git` is launched only by `crates/workspace`.
/// - `sandbox-exec`, `bwrap`, `docker`, `podman`, `kubectl` are launched only by `crates/sandbox`.
/// - Agent CLIs (`claude`, `codex`, `agy`) are launched only by `crates/providers`.
/// - Generic `Command::new` outside `workspace`, `sandbox`, `providers`, `server`, `cli`,
///   `client` (daemon auto-start), `testkit`, and `xtask` is rejected.
pub(super) fn command_new_outside_owner(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for dir in crate_src_dirs(root) {
        let crate_name = dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if crate_name == "testkit" {
            continue;
        }
        for path in rs_files(&dir) {
            if is_test_source(&path) {
                continue;
            }
            let text = production_only(&read_corpus(&path)?);
            for line in text.lines() {
                if !line.contains("Command::new(") {
                    continue;
                }
                if violates_command_owner(crate_name, line) {
                    total += 1;
                }
            }
        }
    }
    Ok(total)
}

fn violates_command_owner(crate_name: &str, line: &str) -> bool {
    if line.contains("Command::new(\"git\")") {
        return crate_name != "workspace";
    }
    for box_bin in [
        "\"sandbox-exec\"",
        "\"/usr/bin/sandbox-exec\"",
        "\"bwrap\"",
        "\"/usr/bin/bwrap\"",
        "\"docker\"",
        "\"podman\"",
        "\"kubectl\"",
    ] {
        if line.contains(&format!("Command::new({box_bin})")) {
            return crate_name != "sandbox";
        }
    }
    for cli_bin in ["\"claude\"", "\"codex\"", "\"agy\""] {
        if line.contains(&format!("Command::new({cli_bin})")) {
            return crate_name != "providers";
        }
    }
    !matches!(
        crate_name,
        "workspace" | "sandbox" | "providers" | "server" | "client" | "cli" | "exec"
    )
}

/// Refuses `crates/ui` naming internal engine/domain run-state symbols (`fold`,
/// `next`, `RunState`, `RunEvent`) instead of reading protocol views.
pub(super) fn ui_names_run_state(root: &Path) -> Result<usize, String> {
    let ui_src = root.join("crates/ui/src");
    if !ui_src.is_dir() {
        return Ok(0);
    }
    let mut total = 0usize;
    for path in rs_files(&ui_src) {
        if is_test_source(&path) {
            continue;
        }
        let text = production_only(&read_corpus(&path)?);
        for code in code_lines(&text) {
            if references_domain_run_state(&code) {
                total += 1;
            }
        }
    }
    Ok(total)
}

fn references_domain_run_state(code: &str) -> bool {
    [
        "yunta_domain::fold",
        "yunta_domain::next",
        "yunta_domain::RunState",
        "yunta_domain::RunEvent",
        "yunta_domain::events",
        "RunState",
        "RunEvent",
    ]
    .iter()
    .any(|sym| code.contains(sym))
}

/// Refuses defining types named `Doc`, `Screen`, `Piece`, `Element`, `Line`,
/// `Span`, or `Cells` inside presentation crates (`render`, `ui`, `tui`, `web`,
/// `desktop`), keeping Surco as the single owner of UI primitives.
pub(super) fn surco_shadow_type(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for krate in ["render", "ui", "tui", "web", "desktop"] {
        let src = root.join("crates").join(krate).join("src");
        if !src.is_dir() {
            continue;
        }
        for path in rs_files(&src) {
            if is_test_source(&path) {
                continue;
            }
            let text = production_only(&read_corpus(&path)?);
            for code in code_lines(&text) {
                if defines_surco_shadow(&code) {
                    total += 1;
                }
            }
        }
    }
    Ok(total)
}

fn defines_surco_shadow(code: &str) -> bool {
    const FORBIDDEN: &[&str] = &["Doc", "Screen", "Piece", "Element", "Line", "Span", "Cells"];
    for kw in ["struct ", "enum ", "trait "] {
        if let Some((_, tail)) = code.split_once(kw) {
            let ident: String = tail
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if FORBIDDEN.contains(&ident.as_str()) {
                return true;
            }
        }
    }
    false
}

/// Refuses `thread::sleep` and `tokio::time::sleep` in test suites so tests use
/// an injected clock rather than wall-clock sleeps.
pub(super) fn sleep_in_tests(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for crate_dir in entries(&root.join("crates")) {
        let tests_dir = crate_dir.join("tests");
        for path in rs_files(&tests_dir) {
            let text = read_corpus(&path)?;
            for code in code_lines(&text) {
                if code.contains("thread::sleep") || code.contains("time::sleep") {
                    total += 1;
                }
            }
        }
    }
    Ok(total)
}

/// Refuses wildcard `_ =>` match arms inside `crates/domain/src/**/fold*.rs`
/// so every event variant is handled explicitly.
pub(super) fn wildcard_in_fold(root: &Path) -> Result<usize, String> {
    let domain_src = root.join("crates/domain/src");
    if !domain_src.is_dir() {
        return Ok(0);
    }
    let mut total = 0usize;
    for path in rs_files(&domain_src) {
        if is_test_source(&path) {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.starts_with("fold") {
            continue;
        }
        let text = production_only(&read_corpus(&path)?);
        for code in code_lines(&text) {
            let trimmed = code.trim_start();
            if trimmed.starts_with("_ =>") || code.contains(" _ =>") {
                total += 1;
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smells::corpus::scratch_tree;

    #[test]
    fn planted_discarded_results_fire_unless_marked_best_effort() {
        assert_eq!(discarded_results("let _ = foo();\nbar().ok();\n"), 2);
        assert_eq!(
            discarded_results("// best-effort: cleanup\nlet _ = foo();\n"),
            0
        );
    }

    #[test]
    fn planted_command_new_outside_owner_fires() {
        let root = scratch_tree(
            "cmd-owner",
            &[
                (
                    "crates/engine/src/lib.rs",
                    "fn f() { let _ = Command::new(\"git\"); }\n",
                ),
                (
                    "crates/workspace/src/lib.rs",
                    "fn f() { let _ = Command::new(\"git\"); }\n",
                ),
                (
                    "crates/providers/src/lib.rs",
                    "fn f() { let _ = Command::new(\"bwrap\"); }\n",
                ),
                (
                    "crates/sandbox/src/lib.rs",
                    "fn f() { let _ = Command::new(\"bwrap\"); }\n",
                ),
            ],
        );
        assert_eq!(command_new_outside_owner(&root).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn planted_ui_names_run_state_and_surco_shadow_type_fire() {
        let root = scratch_tree(
            "ui-bounds",
            &[
                (
                    "crates/ui/src/lib.rs",
                    "use yunta_domain::RunState;\npub struct Screen;\n",
                ),
                ("crates/render/src/lib.rs", "pub enum Doc { A }\n"),
            ],
        );
        assert_eq!(ui_names_run_state(&root).unwrap(), 1);
        assert_eq!(surco_shadow_type(&root).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn planted_sleep_in_tests_and_wildcard_in_fold_fire() {
        let root = scratch_tree(
            "sleep-fold",
            &[
                (
                    "crates/engine/tests/suite.rs",
                    "fn t() { std::thread::sleep(d); }\n",
                ),
                (
                    "crates/domain/src/fold.rs",
                    "fn apply(e: E) { match e { _ => {} } }\n",
                ),
            ],
        );
        assert_eq!(sleep_in_tests(&root).unwrap(), 1);
        assert_eq!(wildcard_in_fold(&root).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
