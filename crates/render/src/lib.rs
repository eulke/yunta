//! Presentation layer for Yunta: single prose glossary, Yunta product Surco
//! pieces, and [`surco_core::Doc`] builders shared by CLI, MCP, receipts, TUI,
//! web, desktop, and bridges.
//!
//! `yunta-render` never touches I/O, never knows which medium draws it, and
//! compiles cleanly for `wasm32-unknown-unknown`.
//!
//! Its map:
//! - `pieces`: Yunta product Surco `Piece` and `LaysRegion` implementations (`AtAGlance`, `Ribbon`, `NodeRows`, `Runs`, `PlanDesk`, `NumberedCode`, `NumberedList`).
//! - `plan`: Plan review `Doc` builder, proof-file helper folding, and note-aware code cuts.
//! - `views`: Human prose glossary and `Doc` builders for every protocol view and error.
//! - `method_views`: Protocol-wide `Doc` dispatch covering every non-internal RPC method.
//! - `stories`: Named `Stories` catalog exercising every piece and rendered page.

pub mod method_views;
pub mod pieces;
pub mod plan;
pub mod stories;
pub mod views;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use surco_cli::{Paint, Terminal};
    use surco_core::{Cells, Glyphs, Letters, Motion, Width};
    use yunta_domain::document::{Part, Passage};
    use yunta_domain::id::TaskId;
    use yunta_protocol::views::{NoteState, NoteView};

    use crate::pieces::CodeRow;
    use crate::plan::{build_change_code, fold_proof_file, render_decision, DEFAULT_CHANGE_CUT};
    use crate::stories::{all_stories, sample_plan_review_decision};

    fn plain_cells(width: usize, glyphs: Glyphs) -> Cells {
        Cells {
            width: Width::exact(width),
            glyphs,
            motion: Motion::Still,
            letters: match glyphs {
                Glyphs::Ascii => Letters::Ascii,
                Glyphs::Unicode => Letters::AsWritten,
            },
        }
    }

    #[test]
    fn every_story_renders_in_cells_and_markdown() {
        let term = Terminal::new(plain_cells(100, Glyphs::Unicode), Paint::Plain);
        let term_ascii = Terminal::new(plain_cells(80, Glyphs::Ascii), Paint::Plain);

        for story in all_stories() {
            let cells_out = term.draw(&story.doc);
            let ascii_out = term_ascii.draw(&story.doc);
            let md_out = surco_markdown::page(&story.doc);
            assert!(
                !cells_out.trim().is_empty(),
                "story {} produced empty unicode cells",
                story.name
            );
            assert!(
                !ascii_out.trim().is_empty(),
                "story {} produced empty ascii cells",
                story.name
            );
            assert!(
                !md_out.trim().is_empty(),
                "story {} produced empty markdown",
                story.name
            );
        }
    }

    #[test]
    fn decision_page_keeps_identical_line_and_item_numbers_in_cells_and_markdown() {
        let decision = sample_plan_review_decision();
        let doc = render_decision(&decision);

        let cells_out = Terminal::new(plain_cells(120, Glyphs::Unicode), Paint::Plain).draw(&doc);
        let md_out = surco_markdown::page(&doc);

        // Verify key numbered lines from the long change (past DEFAULT_CHANGE_CUT = 20)
        // and the proof file after the folded helper carry the exact same numbers in both.
        for needle in [
            "25 ┃ let step_25 = 25;",
            "[your note] Use a named constant here.",
            "10 ┃     assert_eq!(make_fixture(), 3);",
            "[your note] Also assert zero side effects.",
            "1. Remote registry mirrors",
            "2. Signed third-party bundles",
            "1. Stale lockfile entries when switching branches",
            "2. Permission denied on read-only home directory",
        ] {
            assert!(
                cells_out.contains(needle),
                "cells output missing `{needle}`:\n{cells_out}"
            );
            assert!(
                md_out.contains(needle),
                "markdown output missing `{needle}`:\n{md_out}"
            );
        }
    }

    #[test]
    fn proof_file_fold_keeps_original_file_line_numbers_and_opens_on_note() {
        let source = "\
fn helper() -> i32 {
    let x = 1;
    let y = 2;
    x + y
}

#[test]
fn checks_helper() {
    assert_eq!(helper(), 3);
}
";
        let closed_rows = fold_proof_file("tests/proof.rs", source, &BTreeSet::new());
        assert!(
            closed_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Folded { summary } if summary.contains("lines"))),
            "helper function must fold when no note points into it: {closed_rows:?}"
        );
        assert!(
            closed_rows.iter().any(
                |r| matches!(r, CodeRow::Source { number: 9, text, .. } if text.contains("assert_eq!"))
            ),
            "line after folded helper must keep original 1-based line number 9: {closed_rows:?}"
        );

        // Now place a note on line 3 inside the helper body: helper must stay open!
        let mut open = BTreeSet::new();
        open.insert(3);
        let open_rows = fold_proof_file("tests/proof.rs", source, &open);
        assert!(
            !open_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Folded { .. })),
            "helper must unfold when a note points inside its body"
        );
        assert!(open_rows.iter().any(|r| matches!(
            r,
            CodeRow::Source {
                number: 3,
                marked: true,
                ..
            }
        )));
    }

    #[test]
    fn long_change_cut_extends_past_note_line() {
        let mut lines = Vec::new();
        for i in 1..=35 {
            lines.push(format!("line_{i}();"));
        }
        let source = lines.join("\n");
        let part = Part::Change {
            task: TaskId::parse("t1").unwrap(),
            path: "src/lib.rs".into(),
        };
        let target_line = DEFAULT_CHANGE_CUT + 7;
        let line_u32 = u32::try_from(target_line).unwrap();
        let note = NoteView {
            index: 1,
            author: "person".into(),
            part: part.clone(),
            passage: Some(Passage::new(line_u32, line_u32).unwrap()),
            quoted_lines: vec![(target_line, format!("line_{target_line}();"))],
            text: "Check edge case".into(),
            state: NoteState::Pending,
            answers: Vec::new(),
            passage_status: None,
        };

        let code = build_change_code("src/lib.rs", None, &source, &part, &[note]);
        assert_eq!(code.rows.len(), target_line);
        assert!(code
            .inline_notes
            .iter()
            .any(|n| n.after_line == target_line && n.text == "Check edge case"));
    }
}
