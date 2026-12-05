use crate::components::{
    AtAGlance, ChoiceRow, Code, Desk, DeskFoot, Edge, Fold, FootRow, Form, FormFoot, FormRow,
    FormValue, Furrow, Legend, NodeRow, NodeTable, Overlay, Pane, Prose, RailGroup, RailRow,
    Region, Ribbon, RunLine, Runs, Screen, Section, Side, Sight, Stretch, Tally, TypedRow,
};
use crate::doc::{Block, Doc};
use crate::glyphs::Mark;
use crate::line::Line;
use crate::surface::{Description, Leaves, Markdown, Surface};
use crate::words::Standing;

fn form_with_strokes() -> Form {
    Form {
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
            strokes: vec![
                Stretch::new("a", Standing::Finished),
                Stretch::new("b", Standing::Running),
                Stretch::new("c", Standing::NeverRan),
            ],
            said: vec![Line::new().plain("stops here")],
        }),
    }
}

fn desk_with_doc(doc: Doc) -> Desk {
    Desk {
        title: vec!["plan".to_string()],
        edge: None,
        gist: None,
        asked: None,
        rail: Vec::new(),
        pane: Pane {
            title: "check".to_string(),
            edge: None,
            place: None,
            doc,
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
    }
}

fn domain_blocks_doc() -> Doc {
    let runs = Runs {
        rows: vec![RunLine {
            standing: Standing::Running,
            handle: "R1".to_string(),
            workflow: "build".to_string(),
            mode: "fast".to_string(),
            furrow: vec![Standing::Finished, Standing::Running],
            said: "step b".to_string(),
            edge: Edge::Age("2m".to_string()),
            pointed: true,
            marked: false,
        }],
    };
    let glance = AtAGlance {
        facts: vec![("state", "running".to_string())],
        acts: None,
    };
    let ribbon = Ribbon::new([
        Stretch::new("plan", Standing::Finished),
        Stretch::new("build", Standing::Running),
    ]);
    let furrow = Furrow(vec![Standing::Finished, Standing::Running]);
    let nodes = NodeTable {
        rows: vec![NodeRow {
            mark: Mark::Done,
            word: Standing::Finished.word(),
            id: "plan".to_string(),
            branch: None,
            returns: None,
            note: "ok".to_string(),
            took: String::new(),
            took_by_person: false,
            spent: String::new(),
        }],
    };
    Doc::new()
        .with(furrow)
        .with(ribbon)
        .with(runs)
        .with(glance)
        .with(nodes)
}

fn assert_no_terminal_furrow(output: &str) {
    assert!(!output.contains('━'), "unexpected unicode furrow: {output}");
    assert!(!output.contains('┄'), "unexpected unicode furrow: {output}");
    assert!(
        !output.contains("= == ."),
        "unexpected ascii furrow: {output}"
    );
}

#[test]
fn desk_containing_form_emits_strokes_and_no_terminal_furrow_in_markdown_and_description() {
    let doc = Doc::new().with(desk_with_doc(Doc::new().with(form_with_strokes())));
    for rendered in [Markdown.draw(&doc), Description::default().draw(&doc)] {
        assert_no_terminal_furrow(&rendered);
        assert!(
            rendered.contains("a finished · b running · c never ran"),
            "missing step standings: {rendered}"
        );
        assert!(
            rendered.contains("foot"),
            "missing foot heading: {rendered}"
        );
        assert!(
            rendered.contains("stops here"),
            "missing foot said: {rendered}"
        );
    }
}

#[test]
fn desk_containing_yunta_domain_blocks_renders_yunta_markdown_natively() {
    let doc = Doc::new().with(desk_with_doc(domain_blocks_doc()));
    let rendered = Markdown.draw(&doc);
    assert_no_terminal_furrow(&rendered);
    assert!(rendered.contains("plan finished · build running"));
    assert!(rendered.contains("| | run | workflow | where it stands | |"));
    assert!(rendered.contains("- state: running"));
    assert!(rendered.contains("| ✓ finished | `plan` | ok |"));
}

#[test]
fn desk_nested_in_fold_and_description_with_leaves_renders_cleanly() {
    let desk = desk_with_doc(
        Doc::new()
            .with(Code::whole("a.rs", Some("what".to_string()), "fn a() {}"))
            .with(form_with_strokes()),
    );
    let doc = Doc::new().with(Fold(Section {
        lead: None,
        title: Line::new().plain("wrapped"),
        blocks: vec![Block::from(desk)],
    }));
    let leaned = Description {
        leaves: Leaves::CodeLines,
    }
    .draw(&doc);
    assert_no_terminal_furrow(&leaned);
    assert!(
        leaned.contains("_1 line_"),
        "leaves not respected: {leaned}"
    );
    assert!(leaned.contains("a finished · b running · c never ran"));
}

#[test]
fn screen_with_desk_and_form_in_main_side_and_overlay_emits_no_terminal_furrow() {
    let region = |title: &str| Region {
        title: vec![title.to_string()],
        ..Region::new(Doc::new().with(desk_with_doc(Doc::new().with(form_with_strokes()))))
    };
    let screen = Screen {
        trail: vec!["yunta".to_string()],
        tally: Tally::Uncounted,
        about: None,
        main: region("main"),
        side: Some(Side {
            region: region("side"),
            at: crate::components::SideAt::Left,
            focused: false,
            instead: Vec::new(),
        }),
        meter: None,
        attention: None,
        noted: None,
        legend: Legend::new(),
        anywhere: Legend::new(),
        typed: false,
        overlay: Some(Overlay {
            title: "overlay".to_string(),
            doc: Doc::new().with(desk_with_doc(Doc::new().with(form_with_strokes()))),
            legend: Legend::new(),
            sight: Sight::default(),
            confirms: false,
        }),
        title: None,
    };
    for rendered in [
        Markdown.screen(&screen),
        Description::default().screen(&screen),
    ] {
        assert_no_terminal_furrow(&rendered);
        assert_eq!(
            rendered
                .matches("a finished · b running · c never ran")
                .count(),
            3
        );
    }
}

fn universal_yunta_rail() -> Vec<RailGroup> {
    vec![
        RailGroup {
            title: None,
            rows: vec![RailRow::Stop {
                lead: "1".to_string(),
                name: "T1".to_string(),
                pointed: true,
            }],
        },
        RailGroup {
            title: Some("counts".to_string()),
            rows: vec![
                RailRow::Tally {
                    what: "notes".to_string(),
                    count: 2,
                    key: Some('n'),
                },
                RailRow::Weighs("note".to_string()),
            ],
        },
    ]
}

fn universal_yunta_desk() -> Desk {
    Desk {
        title: vec!["plan".to_string(), "A1".to_string()],
        edge: Some("needs you".to_string()),
        gist: Some("Summary".to_string()),
        asked: Some("changes".to_string()),
        rail: universal_yunta_rail(),
        pane: Pane {
            title: "detail".to_string(),
            edge: Some("step 1".to_string()),
            place: Some("T1".to_string()),
            doc: Doc::new().with(Prose("body text".to_string())),
            sight: Sight::default(),
        },
        foot: DeskFoot {
            question: "Proceed?".to_string(),
            row: FootRow::Saying {
                chosen: ChoiceRow {
                    name: "adjust".to_string(),
                    said: Some("re-plan".to_string()),
                    cost: Some("1 turn".to_string()),
                    key: None,
                },
                asks: "why".to_string(),
                typed: TypedRow {
                    prompt: ">".to_string(),
                    before: "fix".to_string(),
                    after: String::new(),
                },
                refused: Some("too short".to_string()),
            },
            legend: Legend::new().key("enter", "send"),
        },
    }
}

fn universal_surco_rail() -> Vec<surco_core::components::RailGroup> {
    use surco_core::components as sc;
    vec![
        sc::RailGroup {
            title: None,
            rows: vec![sc::RailRow::Stop {
                lead: "1".to_string(),
                name: "T1".to_string(),
                pointed: true,
            }],
        },
        sc::RailGroup {
            title: Some("counts".to_string()),
            rows: vec![
                sc::RailRow::Tally {
                    what: "notes".to_string(),
                    count: 2,
                    key: Some('n'),
                },
                sc::RailRow::Weighs("note".to_string()),
            ],
        },
    ]
}

fn universal_surco_desk() -> surco_core::components::Desk {
    use surco_core::components as sc;
    sc::Desk {
        title: vec!["plan".to_string(), "A1".to_string()],
        edge: Some("needs you".to_string()),
        gist: Some("Summary".to_string()),
        asked: Some("changes".to_string()),
        rail: universal_surco_rail(),
        pane: sc::Pane {
            title: "detail".to_string(),
            edge: Some("step 1".to_string()),
            place: Some("T1".to_string()),
            doc: surco_core::Doc::new().with(sc::Prose("body text".to_string())),
            sight: Sight::default(),
        },
        foot: sc::DeskFoot {
            question: "Proceed?".to_string(),
            row: sc::FootRow::Saying {
                chosen: ChoiceRow {
                    name: "adjust".to_string(),
                    said: Some("re-plan".to_string()),
                    cost: Some("1 turn".to_string()),
                    key: None,
                },
                asks: "why".to_string(),
                typed: TypedRow {
                    prompt: ">".to_string(),
                    before: "fix".to_string(),
                    after: String::new(),
                },
                refused: Some("too short".to_string()),
            },
            legend: Legend::new().key("enter", "send"),
        },
    }
}

#[test]
fn desk_with_universal_blocks_matches_surco_markdown() {
    use surco_markdown::Surface as _;
    let yunta_md = Markdown.draw(&Doc::new().with(universal_yunta_desk()));
    let surco_md =
        surco_markdown::Markdown::new().draw(&surco_core::Doc::new().with(universal_surco_desk()));
    assert_eq!(yunta_md, surco_md);
}
