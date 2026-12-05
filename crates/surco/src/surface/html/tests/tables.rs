//! HTML table cell rendering tests for insertion/removal tones and command spans.

use super::Html;
use crate::components::{Cell, Column, Holds, Row, Table};
use crate::doc::Doc;
use crate::line::Tone;

#[test]
fn table_cells_render_added_removed_tones_and_avoid_nested_code() {
    let mut cmd_around = Cell::around("run ".to_string(), "kndo check", " now".to_string());
    cmd_around.tone = Tone::Command;
    let table = Table {
        columns: vec![
            Column {
                title: "a",
                holds: Holds::Words,
            },
            Column {
                title: "b",
                holds: Holds::Id,
            },
        ],
        rows: vec![
            Row {
                mark: None,
                cells: vec![
                    Cell::toned(Tone::Added, "+added<script>"),
                    Cell::toned(Tone::Removed, "-removed"),
                ],
            },
            Row {
                mark: None,
                cells: vec![
                    Cell::toned(Tone::Command, "run `kndo check` now"),
                    cmd_around,
                ],
            },
        ],
    };
    let body = Html.body(&Doc::new().with(table));
    assert!(body.contains("<ins>+added&lt;script&gt;</ins>"), "{body}");
    assert!(body.contains("<del>-removed</del>"), "{body}");
    assert!(
        body.contains(r#"<code class="command">run `kndo check` now</code>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<code class="command">run kndo check now</code>"#),
        "{body}"
    );
    assert!(
        !body.contains("<code class=\"command\"><code") && !body.contains("<code><code"),
        "{body}"
    );
}
