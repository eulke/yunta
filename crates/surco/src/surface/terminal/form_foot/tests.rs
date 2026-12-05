use crate::components::{
    Form, FormFoot, FormRow, FormValue, Horizon, Measure, Region, Section, Sight, Stretch, TypedRow,
};
use crate::doc::{Block, Doc};
use crate::glyphs::Glyphs;
use crate::line::{Line, Tone};
use crate::look::{Look, Width};
use crate::surface::Terminal;
use crate::width::cell_width;
use crate::words::Standing;

pub(super) fn three_step_form(
    asked: Option<&str>,
    row_label: Option<&str>,
    foot_heading: Line,
) -> Form {
    Form {
        asked: asked.map(|text| Line::new().plain(text)),
        hint: None,
        rows: vec![FormRow {
            label: row_label.map(|text| Line::new().plain(text)),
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
            heading: foot_heading,
            strokes: vec![
                Stretch::new("a", Standing::Finished),
                Stretch::new("b", Standing::Running),
                Stretch::new("c", Standing::NeverRan),
            ],
            said: vec![Line::new().plain("stops here")],
        }),
    }
}

pub(super) fn stroke_widths(line: &Line, skip_spans: usize) -> Vec<(Tone, usize)> {
    line.spans()
        .iter()
        .skip(skip_spans)
        .filter(|span| !span.text.trim().is_empty())
        .map(|span| (span.tone, cell_width(&span.text)))
        .collect()
}

/// A form whose asked line and row label repeat the foot heading keeps its input box intact and
/// rounds the foot strokes by midpoint shares rather than overwriting an earlier row.
#[test]
fn a_form_with_a_foot_heading_matching_earlier_lines_rounds_only_the_real_foot() {
    let look = Look {
        width: Width::exact(20),
        ..Look::plain()
    };
    let terminal = Terminal::on(look);
    let make_form = || {
        three_step_form(
            Some("what runs"),
            Some("what runs"),
            Line::new().plain("what runs"),
        )
    };

    let block_lines = terminal.block(&Block::Form(make_form()));
    let block_texts: Vec<String> = block_lines.iter().map(Line::text).collect();
    assert_eq!(
        block_texts,
        [
            "what runs",
            "what runs",
            ".------------------.",
            "| x                |",
            "'------------------'",
            "",
            "what runs",
            "  = == .",
            "  stops here",
        ]
    );
    assert_eq!(
        stroke_widths(&block_lines[7], 1),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );

    let held = terminal.held(&Block::Form(make_form()), 20, 20);
    let held_texts: Vec<String> = held.lines.iter().map(Line::text).collect();
    assert_eq!(held_texts[0], "");
    assert_eq!(held_texts[1..], block_texts);
    assert_eq!(
        stroke_widths(&held.lines[8], 1),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A form with an empty foot heading still rounds its foot strokes without corrupting earlier
/// lines.
#[test]
fn a_form_with_an_empty_foot_heading_rounds_its_foot_strokes() {
    let look = Look {
        width: Width::exact(20),
        ..Look::plain()
    };
    let terminal = Terminal::on(look);
    let form = three_step_form(Some("ask"), None, Line::new());

    let lines = terminal.block(&Block::Form(form));
    let texts: Vec<String> = lines.iter().map(Line::text).collect();
    assert_eq!(
        texts,
        [
            "ask",
            ".------------------.",
            "| x                |",
            "'------------------'",
            "",
            "",
            "  = == .",
            "  stops here",
        ]
    );
    assert_eq!(
        stroke_widths(&lines[6], 1),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A region whose earlier heading matches a form's foot heading keeps the earlier block intact
/// and still rounds the real foot's strokes by midpoint shares.
#[test]
fn a_region_with_an_earlier_heading_matching_the_form_foot_leaves_the_earlier_block_untouched() {
    let terminal = Terminal::on(Look {
        width: Width::exact(20),
        ..Look::plain()
    });
    let region = Region::new(
        Doc::new()
            .with(Block::Heading("foot".to_string()))
            .with(Block::Rows(vec![Line::new().plain("should not change")]))
            .with(three_step_form(
                Some("ask"),
                None,
                Line::new().plain("foot"),
            )),
    );
    let paned = terminal.pane(&region, 20);
    let drawn: Vec<String> = paned.lines.iter().map(Line::text).collect();
    assert_eq!(
        drawn,
        [
            "foot",
            "should not change",
            "",
            "",
            "ask",
            ".------------------.",
            "| x                |",
            "'------------------'",
            "",
            "foot",
            "  = == .",
            "  stops here",
        ]
    );
    assert_eq!(
        stroke_widths(&paned.lines[10], 1),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A form nested inside a section in a region indents its foot strokes one step further and
/// rounds them by midpoint shares.
#[test]
fn a_form_nested_inside_a_section_in_a_region_rounds_its_foot_strokes() {
    let terminal = Terminal::on(Look {
        width: Width::exact(22),
        ..Look::plain()
    });
    let section = Section {
        lead: None,
        title: Line::new().plain("outer"),
        blocks: vec![Block::Form(three_step_form(
            Some("ask"),
            None,
            Line::new().plain("foot"),
        ))],
    };
    let region = Region::new(Doc::new().with(section));

    let paned = terminal.pane(&region, 20);
    let drawn: Vec<String> = paned.lines.iter().map(Line::text).collect();
    assert_eq!(
        drawn,
        [
            "  outer",
            "  ask",
            "  .------------------.",
            "  | x                |",
            "  '------------------'",
            "",
            "  foot",
            "    = == .",
            "    stops here",
        ]
    );
    assert_eq!(
        stroke_widths(&paned.lines[7], 2),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A form with an empty foot heading inside a section in compact mode still rounds its foot
/// strokes even after compact spacing strips the empty heading line.
#[test]
fn a_nested_form_with_an_empty_foot_heading_in_compact_pane_rounds_its_foot_strokes() {
    let terminal = Terminal::on(Look {
        width: Width::exact(22),
        ..Look::plain()
    });
    let section = Section {
        lead: None,
        title: Line::new().plain("outer"),
        blocks: vec![Block::Form(three_step_form(Some("ask"), None, Line::new()))],
    };
    let region = Region::new(Doc::new().with(section)).titled(["pane"]);

    let paned = terminal.pane_short_of_rows(&region, 20);
    let drawn: Vec<String> = paned.lines.iter().map(Line::text).collect();
    assert_eq!(
        drawn,
        [
            "  outer",
            "  ask",
            "  .------------------.",
            "  | x                |",
            "  '------------------'",
            "    = == .",
            "    stops here",
        ]
    );
    assert_eq!(
        stroke_widths(&paned.lines[5], 2),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

pub(super) fn two_said_section_region(said: Vec<Line>) -> Region {
    let mut form = three_step_form(Some("ask"), None, Line::new().plain("foot"));
    if let Some(foot) = form.foot.as_mut() {
        foot.said = said;
    }
    let section = Section {
        lead: None,
        title: Line::new().plain("sec"),
        blocks: vec![Block::Form(form)],
    };
    Region::new(Doc::new().with(section))
}

/// A scrolled section form whose `foot.said` is replaced immediately below the foot strokes by a
/// `... N more lines` overflow row still rounds the foot strokes by midpoint shares.
#[test]
fn scrolled_section_form_truncating_said_immediately_after_strokes_rounds_strokes() {
    let terminal = Terminal::on(Look {
        width: Width::exact(22),
        ..Look::plain()
    });
    let region = two_said_section_region(vec![
        Line::new().plain("first said"),
        Line::new().plain("second said"),
    ]);

    let paned = terminal.pane(&region, 9);
    let drawn: Vec<String> = paned.lines.iter().map(Line::text).collect();
    assert_eq!(
        drawn,
        [
            "  sec",
            "  ask",
            "  .------------------.",
            "  | x                |",
            "  '------------------'",
            "",
            "  foot",
            "    = == .",
            "... 2 more lines",
        ]
    );
    assert_eq!(
        stroke_widths(&paned.lines[7], 2),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A scrolled section form whose `foot.said` shows its first line before `... N more lines`
/// still rounds the foot strokes by midpoint shares.
#[test]
fn scrolled_section_form_truncating_said_after_first_line_rounds_strokes() {
    let terminal = Terminal::on(Look {
        width: Width::exact(22),
        ..Look::plain()
    });
    let region = two_said_section_region(vec![
        Line::new().plain("first said"),
        Line::new().plain("second said"),
        Line::new().plain("third said"),
    ]);

    let paned = terminal.pane(&region, 10);
    let drawn: Vec<String> = paned.lines.iter().map(Line::text).collect();
    assert_eq!(
        drawn,
        [
            "  sec",
            "  ask",
            "  .------------------.",
            "  | x                |",
            "  '------------------'",
            "",
            "  foot",
            "    = == .",
            "    first said",
            "... 2 more lines",
        ]
    );
    assert_eq!(
        stroke_widths(&paned.lines[7], 2),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A scrolled section form whose `foot.heading` is cut off above row 0 and whose `foot.said`
/// is truncated by `... N more lines` still rounds the foot strokes by midpoint shares.
#[test]
fn scrolled_section_form_cutting_heading_off_with_overflow_rounds_strokes() {
    let terminal = Terminal::on(Look {
        width: Width::exact(22),
        ..Look::plain()
    });
    let mut region = two_said_section_region(vec![
        Line::new().plain("first said"),
        Line::new().plain("second said"),
    ]);
    region.sight = Sight::from_line(7);

    let paned = terminal.pane(&region, 2);
    let drawn: Vec<String> = paned.lines.iter().map(Line::text).collect();
    assert_eq!(drawn, ["    = == .", "... 2 more lines"]);
    assert_eq!(
        stroke_widths(&paned.lines[0], 2),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A titled region scrolled past `foot.heading` places a blank spacer row at index 0 above the
/// foot strokes and still rounds them by midpoint shares, including when `foot.said` holds a
/// blank line.
#[test]
fn titled_region_scrolled_past_foot_heading_rounds_strokes() {
    let terminal = Terminal::on(Look {
        width: Width::exact(22),
        ..Look::plain()
    });
    let mut region = two_said_section_region(vec![Line::new().plain("only said")]).titled(["pane"]);
    region.sight = Sight::from_line(7);

    let paned = terminal.pane(&region, 3);
    let drawn: Vec<String> = paned.lines.iter().map(Line::text).collect();
    assert_eq!(drawn, ["", "    = == .", "    only said"]);
    assert_eq!(
        stroke_widths(&paned.lines[1], 2),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );

    let mut spaced_said = two_said_section_region(vec![
        Line::new().plain("a"),
        Line::new(),
        Line::new().plain("b"),
    ])
    .titled(["pane"]);
    spaced_said.sight = Sight::from_line(7);
    let paned_spaced = terminal.pane(&spaced_said, 5);
    assert_eq!(
        stroke_widths(&paned_spaced.lines[1], 2),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A Unicode measured region scrolled to a `… N more lines` overflow row inside `foot.said`
/// still rounds the centered foot strokes by midpoint shares.
#[test]
fn unicode_scrolled_section_form_with_measure_rounds_strokes() {
    let terminal = Terminal::on(Look {
        glyphs: Glyphs::Unicode,
        width: Width::exact(30),
        ..Look::plain()
    });
    let mut region = two_said_section_region(vec![
        Line::new().plain("first said"),
        Line::new().plain("second said"),
    ]);
    region.measure = Some(Measure {
        cells: 22,
        centred: true,
        lowered: false,
    });

    let paned = terminal.pane(&region, 9);
    let drawn: Vec<String> = paned.lines.iter().map(Line::text).collect();
    assert_eq!(
        drawn,
        [
            "      sec",
            "      ask",
            "      ╭──────────────────╮",
            "      │ x                │",
            "      ╰──────────────────╯",
            "",
            "      foot",
            "        ━ ━━ ┄",
            "    … 2 more lines",
        ]
    );
    assert_eq!(
        stroke_widths(&paned.lines[7], 3),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}

/// A measured centered region placing a form above a trailing horizon still lays the form out in
/// the measured column and rounds its foot strokes by midpoint shares.
#[test]
fn measured_region_with_form_above_trailing_horizon_rounds_strokes() {
    let terminal = Terminal::on(Look {
        width: Width::exact(30),
        ..Look::plain()
    });
    let form = three_step_form(Some("ask"), None, Line::new().plain("foot"));
    let mut region = Region::new(Doc::new().with(form).with(Horizon::faint()));
    region.measure = Some(Measure {
        cells: 20,
        centred: true,
        lowered: false,
    });

    let paned = terminal.pane(&region, 14);
    assert_eq!(paned.lines[6].text(), "     foot");
    assert_eq!(paned.lines[7].text(), "       = == .");
    assert_eq!(
        stroke_widths(&paned.lines[7], 2),
        [(Tone::Done, 1), (Tone::Running, 2), (Tone::Faint, 1)]
    );
}
