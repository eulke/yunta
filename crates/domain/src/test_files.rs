//! Which files of a tree are tests: [`is_test`].
//!
//! The path says it, so it holds for a project of any language. A test written inside a source
//! file, as Rust has them, no path can tell.

use crate::path_pattern::path_matches_pattern_list;

/// The directories a project keeps its tests in, where it does not say others.
const USUAL_DIRS: [&str; 4] = ["tests", "test", "spec", "__tests__"];

/// Whether `path` is a test. `patterns` are the places the project keeps them in
/// (`workspace.test_paths`). With none, the names that most projects use stand in.
#[must_use]
pub fn is_test(path: &str, patterns: &[String]) -> bool {
    let path = path.trim().trim_start_matches("./");
    if !patterns.is_empty() {
        return path_matches_pattern_list(path, patterns);
    }
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path));
    let in_a_usual_dir = dirs.split('/').any(|dir| USUAL_DIRS.contains(&dir));
    let marks = ["_test.", ".test.", ".spec."];
    in_a_usual_dir || name.starts_with("test_") || marks.iter().any(|mark| name.contains(mark))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_a_test_by_the_names_most_projects_use_when_the_project_says_none() {
        for path in [
            "tests/limits.rs",
            "./crates/app/tests/data/limits.json",
            "src/test/java/LimitTest.java",
            "spec/limit_spec.rb",
            "web/src/__tests__/limit.ts",
            "limits/limit_test.go",
            "web/limit.test.tsx",
            "web/limit.spec.ts",
            "test_limit.py",
        ] {
            assert!(is_test(path, &[]), "{path}");
        }
        for path in [
            "src/limit.rs",
            "docs/tests.md",
            "src/contest/limit.rs",
            "src/latest_limit.rs",
            "tests",
            "",
        ] {
            assert!(!is_test(path, &[]), "{path}");
        }
    }

    #[test]
    fn what_the_project_says_replaces_the_usual_names() {
        let says = ["checks/**".to_string(), "**/*.feature".to_string()];
        assert!(is_test("checks/limit.sh", &says));
        assert!(is_test("docs/limit.feature", &says));
        assert!(!is_test("tests/limits.rs", &says));
    }
}
