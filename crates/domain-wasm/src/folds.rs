//! [`yunta_domain::code_folds`] for the browser, so that a proof and a change fold there as they
//! do in the terminal and in the desktop app.
//!
//! The lines a page holds are counted from 1, as a fold counts them. What each function gives is
//! JSON: a list of [`code_folds::Fold`]s, or of the lines of a plan's code.

use serde::Serialize;
use wasm_bindgen::prelude::wasm_bindgen;
use yunta_domain::code_folds::{self, LineKind};

/// What rests folded of a proof. No fold hides a line of `in_sight`.
#[wasm_bindgen]
#[must_use]
pub fn folds_of_proof(path: &str, source: &str, in_sight: &[usize]) -> String {
    json(&code_folds::of_proof(path, source, in_sight))
}

/// What rests folded of `lines` lines, of which `changed` are the ones a change touched.
#[wasm_bindgen]
#[must_use]
pub fn folds_of_change(lines: usize, changed: &[usize], in_sight: &[usize]) -> String {
    let mut kinds = vec![LineKind::Context; lines];
    for at in changed.iter().filter_map(|number| number.checked_sub(1)) {
        if let Some(kind) = kinds.get_mut(at) {
            // Whatever moved it, it ends a stretch.
            *kind = LineKind::Added;
        }
    }
    json(&code_folds::of_change(&kinds, in_sight))
}

/// The lines of the code a plan proposes, with what a patch does to each.
#[wasm_bindgen]
#[must_use]
pub fn planned_lines(code: &str) -> String {
    json(&code_folds::planned_lines(code))
}

fn json<T: Serialize>(list: &[T]) -> String {
    // best-effort: numbers, words and names always serialize, and code with no folds is whole.
    serde_json::to_string(list).unwrap_or_else(|_| "[]".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROOF: &str = "fn world() -> World {\n    let one = 1;\n    World { one }\n}\n\n\
                         #[test]\nfn it_holds() {\n    world();\n}\n";

    #[test]
    fn a_page_reads_folds_and_lines_as_json() {
        assert_eq!(
            folds_of_proof("tests/world.rs", PROOF, &[]),
            r#"[{"first":1,"last":4,"says":"fn world() -> World · 4 lines"}]"#
        );
        assert_eq!(folds_of_proof("tests/world.rs", PROOF, &[2]), "[]");
        assert_eq!(
            folds_of_change(10, &[10], &[]),
            r#"[{"first":1,"last":6,"says":"6 unchanged lines"}]"#
        );
        assert_eq!(folds_of_change(10, &[10], &[6]), "[]");
        assert_eq!(
            planned_lines("@@ -1 +1 @@\n-old\n+new"),
            r#"[{"kind":"hunk","text":"@@ -1 +1 @@"},{"kind":"removed","text":"old"},{"kind":"added","text":"new"}]"#
        );
    }
}
