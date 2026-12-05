use crate::components::{Cell, Column, Holds, NodeRow, NodeTable, Row, Table};
use crate::doc::Block;
use crate::glyphs::{Glyphs, Mark};
use crate::look::{Look, Width};
use crate::surface::Terminal;
use crate::width::cell_width;

fn terminal(glyphs: Glyphs, cells: usize) -> Terminal {
    Terminal::on(Look {
        glyphs,
        width: Width::exact(cells),
        ..Look::plain()
    })
}

fn asking_node_table(id: &str, spent: &str) -> NodeTable {
    NodeTable {
        rows: vec![NodeRow {
            mark: Mark::NeedsYou,
            word: "needs you",
            id: id.to_string(),
            branch: None,
            returns: None,
            note: "asked 1 question: `summary`".to_string(),
            took: "0s".to_string(),
            took_by_person: true,
            spent: spent.to_string(),
        }],
    }
}

#[test]
fn node_header_is_kept_whole_when_ids_are_shorter_than_four_cells() {
    for (glyphs, width) in [
        (Glyphs::Unicode, 80),
        (Glyphs::Ascii, 80),
        (Glyphs::Unicode, 60),
    ] {
        let lines = terminal(glyphs, width).block(&Block::Nodes(asking_node_table("ask", "")));
        let header = lines[0].text();
        let row = lines[1].text();
        assert!(
            header.starts_with("              node"),
            "width {width} ({glyphs:?}): {header:?}"
        );
        assert!(
            header.ends_with("time"),
            "width {width} ({glyphs:?}): {header:?}"
        );
        assert!(
            cell_width(&header) <= width,
            "width {width} ({glyphs:?}): {} > {width} in {header:?}",
            cell_width(&header)
        );
        let expected_prefix = format!(
            "  {} needs you ask  asked 1 question: `summary`",
            glyphs.mark(Mark::NeedsYou)
        );
        assert!(
            row.starts_with(&expected_prefix),
            "width {width} ({glyphs:?}): {row:?}"
        );
    }
}

#[test]
fn table_with_multi_figure_and_one_char_id_aligns_figures_at_right_edge() {
    for width in [80, 60] {
        let lines =
            terminal(Glyphs::Unicode, width).block(&Block::Nodes(asking_node_table("a", "1.2k")));
        let header = lines[0].text();
        let row = lines[1].text();
        assert!(header.contains("node"), "width {width}: {header:?}");
        assert!(
            !header.contains("no…") && !header.contains("..."),
            "width {width}: {header:?}"
        );
        assert!(
            cell_width(&header) <= width,
            "width {width}: {} > {width} in {header:?}",
            cell_width(&header)
        );
        let time_end = header
            .find("time")
            .map(|start| cell_width(&header[..start]) + cell_width("time"));
        let took_end = row
            .find("0s")
            .map(|start| cell_width(&row[..start]) + cell_width("0s"));
        assert_eq!(time_end, took_end, "width {width}: {header:?}\n{row:?}");

        let tokens_end = header
            .find("tokens")
            .map(|start| cell_width(&header[..start]) + cell_width("tokens"));
        let spent_end = row
            .find("1.2k")
            .map(|start| cell_width(&row[..start]) + cell_width("1.2k"));
        assert_eq!(tokens_end, spent_end, "width {width}: {header:?}\n{row:?}");
    }
}

#[test]
fn table_with_adjacent_titled_columns_keeps_at_least_one_space_gap() {
    for width in [40, 80] {
        let table = Table {
            columns: vec![
                Column {
                    title: "node",
                    holds: Holds::Id,
                },
                Column {
                    title: "count",
                    holds: Holds::Figure,
                },
            ],
            rows: vec![Row {
                mark: None,
                cells: vec![Cell::plain("a"), Cell::plain("1")],
            }],
        };
        let lines = terminal(Glyphs::Unicode, width).block(&Block::Table(table));
        let header = lines[0].text();
        assert!(
            header.contains("node ") && header.contains(" count"),
            "width {width}: {header:?}"
        );
        assert!(!header.contains("nodecount"), "width {width}: {header:?}");
        assert!(
            cell_width(&header) <= width,
            "width {width}: {} > {width} in {header:?}",
            cell_width(&header)
        );
    }
}
