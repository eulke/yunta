//! Presentation layer for Yunta: single prose glossary, canonical workflow
//! graph topology conversion, proof-file helper folding, and pure
//! [`surco_core::Document`] builders shared by CLI, MCP, receipts, and bridges.
//!
//! `yunta-render` never touches I/O, never knows which medium draws it, and
//! compiles cleanly for `wasm32-unknown-unknown`.
//!
//! Its map:
//! - `blocks`: Ergonomic `surco-core` [`surco_core::Document`] and [`surco_core::Block`] helper builders.
//! - `plan`: Plan review `Document` builder, proof-file helper folding, exact task finding matching, and confirmation prose formatters.
//! - `views`: Human prose glossary, canonical `WorkflowGraphView` to `GraphSpec` topology converter, and `Document` builders for core protocol views and errors.
//! - `method_views`: Protocol-wide `Document` dispatch covering every non-internal RPC method.
//! - `stories`: Named `Stories` catalog exercising rendered pages in terminal cells and Markdown.

pub(crate) mod blocks;
pub mod method_views;
pub mod plan;
pub mod stories;
pub mod views;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;
    use yunta_domain::document::{Part, Passage};
    use yunta_domain::id::TaskId;
    use yunta_protocol::views::{NoteState, NoteView};

    use crate::plan::{
        build_change_code, fold_proof_file, render_decision, CodeRow, DEFAULT_CHANGE_CUT,
    };
    use crate::stories::{all_stories, sample_plan_review_decision};

    fn plain_terminal(width: u16, glyphs: GlyphSet) -> Terminal {
        Terminal::new(width, Theme::dark(), ColorDepth::Plain, glyphs, false)
    }

    #[test]
    fn every_story_renders_in_cells_and_markdown() {
        let term = plain_terminal(100, GlyphSet::Unicode);
        let term_ascii = plain_terminal(80, GlyphSet::Ascii);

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
    fn approval_shows_pending_proof_commands_even_without_a_plan_or_files() {
        let mut view = sample_plan_review_decision();
        view.plan = None;
        view.proof_files.clear();
        let criterion = &mut view.base_criteria[0];
        criterion.base_status = "pending".into();
        criterion.criterion_id = "spec:global-flag:t1".into();
        criterion.command = "test -f required".into();
        criterion.proof_files.clear();
        let doc = render_decision(&view);
        let output = plain_terminal(120, GlyphSet::Unicode).draw(&doc);
        assert!(output.contains("test -f required"));
        assert!(output.contains("spec:global-flag:t1"));
    }

    #[test]
    fn decision_page_keeps_identical_line_and_item_numbers_in_cells_and_markdown() {
        let decision = sample_plan_review_decision();
        let doc = render_decision(&decision);

        let cells_out = plain_terminal(120, GlyphSet::Unicode).draw(&doc);
        let md_out = surco_markdown::page(&doc);

        for needle in [
            "25",
            "let step_25 = 25;",
            "[your note] Use a named constant here.",
            "10",
            "assert_eq!(make_fixture(), 3);",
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
