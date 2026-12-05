use super::tests::{stroke_widths, three_step_form, two_said_section_region};
use crate::components::{
    Card, CardBody, Desk, DeskFoot, Fold, FootRow, Form, FormFoot, FormRow, FormValue, Horizon,
    Legend, Measure, Overlay, Pane, Region, RoundRow, RoundStanding, Section, Sight, Stretch,
    TypedRow,
};
use crate::doc::{Block, Doc};
use crate::glyphs::{Glyphs, Plow};
use crate::line::{Line, Tone};
use crate::look::{Look, Width};
use crate::surface::Terminal;
use crate::width::cell_width;
use crate::words::Standing;

fn many_said_lines(count: usize) -> Vec<Line> {
    (1..=count)
        .map(|at| Line::new().plain(format!("said {at}")))
        .collect()
}

fn is_stroke_char(ch: char) -> bool {
    [Glyphs::Ascii, Glyphs::Unicode].into_iter().any(|glyphs| {
        [Plow::Plowed, Plow::Ahead, Plow::Skipped]
            .into_iter()
            .any(|plow| ch == glyphs.furrow(plow))
    }) || ch == ' '
}

fn find_stroke_row(lines: &[Line]) -> (usize, usize) {
    lines
        .iter()
        .enumerate()
        .find_map(|(idx, line)| {
            let trimmed = line.text();
            let trimmed = trimmed.trim();
            let has_stroke_tone = line
                .spans()
                .iter()
                .any(|span| matches!(span.tone, Tone::Done | Tone::Running));
            if trimmed.is_empty() || !has_stroke_tone || !trimmed.chars().all(is_stroke_char) {
                return None;
            }
            let skip = line
                .spans()
                .iter()
                .take_while(|span| span.text.trim().is_empty())
                .count();
            Some((idx, skip))
        })
        .unwrap_or_else(|| {
            let texts: Vec<String> = lines.iter().map(Line::text).collect();
            panic!("expected a furrow stroke row in:\n{}", texts.join("\n"));
        })
}

/// Narrow scrolled ASCII and Unicode regions where `scrolled_lines` cuts the overflow indicator
/// still round foot strokes by midpoint shares.
#[test]
fn narrow_and_measured_cut_overflow_regions_round_strokes() {
    for width in [14, 15, 16] {
        let terminal = Terminal::on(Look {
            width: Width::exact(width),
            ..Look::plain()
        });
        let region = two_said_section_region(many_said_lines(12));
        let paned = terminal.pane(&region, 9);
        let (row, skip) = find_stroke_row(&paned.lines);
        assert_eq!(
            stroke_widths(&paned.lines[row], skip),
            [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)],
            "ASCII width={width}"
        );
    }

    for width in [12, 13] {
        let terminal = Terminal::on(Look {
            glyphs: Glyphs::Unicode,
            width: Width::exact(width),
            ..Look::plain()
        });
        let region = two_said_section_region(many_said_lines(12));
        let paned = terminal.pane(&region, 9);
        let (row, skip) = find_stroke_row(&paned.lines);
        assert_eq!(
            stroke_widths(&paned.lines[row], skip),
            [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)],
            "Unicode width={width}"
        );
    }

    let terminal = Terminal::on(Look {
        width: Width::exact(30),
        ..Look::plain()
    });
    let mut measured = two_said_section_region(many_said_lines(12));
    measured.measure = Some(Measure {
        cells: 14,
        centred: true,
        lowered: false,
    });
    let paned = terminal.pane(&measured, 9);
    let (row, skip) = find_stroke_row(&paned.lines);
    assert_eq!(
        stroke_widths(&paned.lines[row], skip),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// Forms above a horizon—both top-level and nested inside a section, with or without a measure,
/// scrolled or unscrolled—round foot strokes by midpoint shares.
#[test]
fn form_in_horizon_region_rounds_strokes_across_layouts() {
    let terminal = Terminal::on(Look {
        width: Width::exact(30),
        ..Look::plain()
    });
    let top_form = three_step_form(Some("ask"), None, Line::new().plain("foot"));
    let top_region = Region::new(Doc::new().with(top_form).with(Horizon::faint()));
    let top_paned = terminal.pane(&top_region, 14);
    let (row, skip) = find_stroke_row(&top_paned.lines);
    assert_eq!(
        stroke_widths(&top_paned.lines[row], skip),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );

    let make_section = || Section {
        lead: None,
        title: Line::new().plain("sec"),
        blocks: vec![Block::Form(three_step_form(
            Some("ask"),
            None,
            Line::new().plain("foot"),
        ))],
    };
    let mut measured = Region::new(Doc::new().with(make_section()).with(Horizon::faint()));
    measured.measure = Some(Measure {
        cells: 20,
        centred: true,
        lowered: false,
    });
    let measured_paned = terminal.pane(&measured, 14);
    let (row, skip) = find_stroke_row(&measured_paned.lines);
    assert_eq!(
        stroke_widths(&measured_paned.lines[row], skip),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );

    let mut scrolled = Region::new(Doc::new().with(make_section()).with(Horizon::faint()));
    scrolled.sight = Sight::from_line(6);
    let scrolled_paned = terminal.pane(&scrolled, 5);
    let (row, skip) = find_stroke_row(&scrolled_paned.lines);
    assert_eq!(
        stroke_widths(&scrolled_paned.lines[row], skip),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

fn round_card() -> Card {
    Card {
        question: "pick".to_string(),
        edge: None,
        about: Vec::new(),
        body: CardBody::Round(vec![RoundRow {
            asked: "step".to_string(),
            note: None,
            stands: RoundStanding::Answered("ok".to_string()),
        }]),
        legend: Legend::new(),
    }
}

/// A form paired with a `CardBody::Round` prompt at a width wider than the round card limit uses
/// the full pane width when the form is the active prompt and the bounded width when it follows
/// the card.
#[test]
fn form_with_round_card_at_wide_pane_matches_container_width() {
    let terminal = Terminal::on(Look {
        width: Width::exact(140),
        ..Look::plain()
    });
    let make_wide_form = || Form {
        asked: Some(Line::new().plain("ask")),
        hint: None,
        rows: vec![FormRow {
            label: None,
            value: FormValue::Typed {
                typed: TypedRow {
                    prompt: "> ".to_string(),
                    before: "x".to_string(),
                    after: String::new(),
                },
                placeholder: None,
            },
            description: None,
            refusal: None,
        }],
        focus: Some(0),
        foot: Some(FormFoot {
            heading: Line::new().plain("foot"),
            strokes: (0..60)
                .map(|i| Stretch::new(format!("s{i}"), Standing::Finished))
                .collect(),
            said: vec![Line::new().plain("done")],
        }),
    };

    let form_first = Region::new(Doc::new().with(make_wide_form()).with(round_card()));
    let paned_first = terminal.pane(&form_first, 30);
    let (row, _) = find_stroke_row(&paned_first.lines);
    // Width 140 => inside = 138 >= 120 => 60 spaced strokes take 120 cells + 2 indent = 122.
    assert_eq!(cell_width(&paned_first.lines[row].text()), 122);

    let card_first = Region::new(Doc::new().with(round_card()).with(make_wide_form()));
    let paned_after = terminal.pane(&card_first, 30);
    let (row, _) = find_stroke_row(&paned_after.lines);
    // CardBody::Round clamps to 110 => inside = 108 < 120 => compact 60 strokes share 108 cells + 2 indent = 110.
    assert_eq!(cell_width(&paned_after.lines[row].text()), 110);
}

/// A form inside an overlay renders its foot strokes with midpoint shares in both `boxed` and
/// `box_size`.
#[test]
fn form_inside_overlay_rounds_strokes_in_boxed_and_box_size() {
    let terminal = Terminal::on(Look {
        width: Width::exact(40),
        ..Look::plain()
    });
    let overlay = Overlay {
        title: "form".to_string(),
        doc: Doc::new().with(three_step_form(
            Some("ask"),
            None,
            Line::new().plain("foot"),
        )),
        legend: Legend::new(),
        sight: Sight::default(),
        confirms: true,
    };
    let size = terminal.box_size(&overlay, 30);
    let paned = terminal.boxed(&overlay, 30, 20);
    assert!(size.rows > 0 && size.cells <= 30);
    let stroke_line = paned
        .lines
        .iter()
        .find(|line| line.text().contains("= == ."))
        .expect("overlay should render midpoint-rounded furrow strokes");
    assert!(stroke_line.text().starts_with('|'));
}

/// A form inside a `Desk` pane renders its foot strokes at the desk's pane width with midpoint
/// shares.
#[test]
fn form_inside_desk_pane_rounds_strokes() {
    let look = Look {
        width: Width::exact(80),
        ..Look::plain()
    };
    let desk = Desk {
        title: vec!["plan".to_string()],
        edge: None,
        gist: None,
        asked: None,
        rail: Vec::new(),
        pane: Pane {
            title: "check".to_string(),
            edge: None,
            place: None,
            doc: Doc::new().with(three_step_form(
                Some("ask"),
                None,
                Line::new().plain("foot"),
            )),
            sight: Sight::default(),
        },
        foot: DeskFoot {
            question: "ok?".to_string(),
            row: FootRow::Options {
                named: vec!["ok".to_string()],
                more: 0,
            },
            legend: Legend::new(),
        },
    };
    let drawn = desk.drawn(&look, 20);
    let (row, skip) = find_stroke_row(&drawn.lines);
    assert_eq!(
        stroke_widths(&drawn.lines[row], skip),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );

    let held = Terminal::on(look).held(&Block::from(desk), 80, 20);
    let (row, skip) = find_stroke_row(&held.lines);
    assert_eq!(
        stroke_widths(&held.lines[row], skip),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A form inside nested and scrolled `Fold` blocks indents and rounds foot strokes by midpoint
/// shares.
#[test]
fn form_inside_nested_and_scrolled_fold_rounds_strokes() {
    let terminal = Terminal::on(Look {
        width: Width::exact(24),
        ..Look::plain()
    });
    let mut form = three_step_form(Some("ask"), None, Line::new().plain("foot"));
    if let Some(foot) = form.foot.as_mut() {
        foot.said = many_said_lines(5);
    }
    let nested = Fold(Section {
        lead: None,
        title: Line::new().plain("outer"),
        blocks: vec![Block::Fold(Fold(Section {
            lead: None,
            title: Line::new().plain("inner"),
            blocks: vec![Block::Form(form)],
        }))],
    });
    let mut region = Region::new(Doc::new().with(nested));
    region.sight = Sight::from_line(8);
    let paned = terminal.pane(&region, 4);
    let (row, skip) = find_stroke_row(&paned.lines);
    assert_eq!(
        stroke_widths(&paned.lines[row], skip),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
    assert!(paned.lines[row].text().starts_with("      "));
}

/// Extreme narrow widths `0..=3` never panic, emit no stroke line for `0..=2`, and emit one
/// stroke cell for width `3`.
#[test]
fn narrow_widths_zero_through_three_emit_expected_strokes_without_panicking() {
    for cells in 0..=2 {
        let terminal = Terminal::on(Look {
            width: Width::exact(cells),
            ..Look::plain()
        });
        let form = three_step_form(Some("ask"), None, Line::new().plain("foot"));
        let lines = terminal.block(&Block::Form(form));
        let texts: Vec<String> = lines.iter().map(Line::text).collect();
        assert!(
            lines.iter().all(|line| {
                !line
                    .spans()
                    .iter()
                    .any(|span| matches!(span.tone, Tone::Done | Tone::Running))
            }),
            "cells={cells} should not emit furrow strokes:\n{}",
            texts.join("\n")
        );
    }

    let terminal = Terminal::on(Look {
        width: Width::exact(3),
        ..Look::plain()
    });
    let form = three_step_form(Some("ask"), None, Line::new().plain("foot"));
    let lines = terminal.block(&Block::Form(form));
    let (row, skip) = find_stroke_row(&lines);
    assert_eq!(lines[row].text(), "  =");
    assert_eq!(cell_width(lines[row].text().trim()), 1);
    assert_eq!(stroke_widths(&lines[row], skip), [(Tone::Running, 1)]);
}
