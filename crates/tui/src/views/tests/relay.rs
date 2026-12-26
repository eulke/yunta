//! How the screens of a run say that its model changed, read from the painted grid: the line in
//! the conversation, the figure on the map, in the list, in the message box and in the receipt,
//! and the way from the line to who takes over.
//!
//! Who answers and why is `yunta_render::relay`'s, which its own cases hold. Here is only what a
//! terminal does with it.

use ratatui::buffer::Buffer;
use ratatui::style::Modifier;
use surco_tty::{KeyCode, KeyEvent};
use yunta_domain::config::{ConfigScope, KnownCli};
use yunta_domain::event::RunStatus;
use yunta_domain::id::SessionId;
use yunta_domain::session_model::{RelayCause, StandInView, TookOverView};
use yunta_domain::settings::{form, ConfigEdit};
use yunta_protocol::methods::Role;
use yunta_protocol::views::{Distinct, RunView, SessionView, ToolCallView, VoiceMessage};

use crate::intent::{Effect, News, SettingsScope};
use crate::state::{seeded_app, RunDetailTab, ScreenId, TuiApp};
use crate::theme::TuiTheme;
use crate::views::{buffer_to_plain_lines, render_app_to_buffer};

/// The two sizes a run is looked at in, and the narrowest terminal there is a screen for.
const LARGE: (u16, u16) = (120, 36);
const USUAL: (u16, u16) = (80, 24);
const SMALL: (u16, u16) = (60, 24);

/// The model a gateway serves under a name as long as those get.
const GATEWAY: &str = "corp/anthropic-claude-opus-5-6-eu-west";
const GATEWAY_BEFORE: &str = "corp/anthropic-claude-opus-4-8-eu-west";

fn id(number: u8) -> SessionId {
    SessionId::from_parts(17, number.into())
}

/// The session `number` of `builder` on the step `implement`, which was asked to run `model`.
fn session(number: u8, model: &str) -> SessionView {
    SessionView {
        distinct: None,
        goes_on_from: None,
        id: id(number),
        node: "implement".parse().expect("a path"),
        visit: 1,
        active: true,
        parked: false,
        accounting: None,
        runner: "builder".into(),
        provider: "claude".into(),
        cli: Some(KnownCli::Claude),
        model: "the-id-1".into(),
        model_name: model.into(),
        effort: Some("high".into()),
        took_over: None,
        stand_in: None,
        earlier_stand_ins: Vec::new(),
        backend: yunta_domain::launch::SandboxBackend::External,
    }
}

/// `next` as the one that goes on with the work of the session `before`, which ran `from`.
fn goes_on(next: SessionView, before: u8, from: &str, because: RelayCause) -> SessionView {
    SessionView {
        goes_on_from: Some(id(before)),
        took_over: Some(TookOverView {
            from: from.into(),
            because,
        }),
        ..next
    }
}

fn ended(session: SessionView) -> SessionView {
    SessionView {
        active: false,
        ..session
    }
}

fn stand_in(model: &str, from: &str, because: RelayCause) -> StandInView {
    StandInView {
        model_name: model.into(),
        effort: None,
        from: from.into(),
        because: Some(because),
    }
}

/// The conversation of a run on display, whose sessions are `sessions`.
fn talk(sessions: Vec<SessionView>) -> TuiApp {
    let mut app = seeded_app();
    app.connected_role = Some(Role::Admin);
    let mut run = app.runs[0].clone();
    run.status = RunStatus::Running;
    run.decisions.clear();
    run.route
        .nodes
        .retain(|node| node.path.as_str() == "implement");
    for node in &mut run.route.nodes {
        node.status = "running".into();
        node.visits = 1;
    }
    run.sessions = sessions;
    show(&mut app, run);
    app.screen = ScreenId::LiveSession;
    app
}

fn show(app: &mut TuiApp, run: RunView) {
    app.runs = vec![run.clone()];
    app.selected_run_id = Some(run.id.clone());
    app.active_run = Some(run);
}

fn message(app: &TuiApp, session: u8, seq: u64) -> VoiceMessage {
    let run = app.active_run.as_ref().expect("a run is on display");
    VoiceMessage {
        run_id: run.id.clone(),
        session_id: id(session),
        seq,
        turn: Some(1),
        tool_call: None,
        kind: "voice".into(),
        text: String::new(),
        stand_in: None,
    }
}

/// The session `number` answers `text`, by `other` when the CLI put another model there.
fn says(app: &mut TuiApp, number: u8, seq: u64, text: &str, other: Option<&StandInView>) {
    let said = VoiceMessage {
        text: text.into(),
        stand_in: other.cloned().map(Box::new),
        ..message(app, number, seq)
    };
    app.apply_news(News::VoiceReceived(said));
}

fn calls(app: &mut TuiApp, number: u8, seq: u64) {
    let called = VoiceMessage {
        kind: "tool_finished".into(),
        tool_call: Some(Box::new(ToolCallView {
            id: seq,
            name: "Check".into(),
            duration_ms: Some(14),
            ..ToolCallView::default()
        })),
        ..message(app, number, seq)
    };
    app.apply_news(News::VoiceReceived(called));
}

fn press(app: &mut TuiApp, key: KeyCode) -> Vec<Effect> {
    app.handle_key(KeyEvent::plain(key), false).effects
}

fn paint(app: &mut TuiApp, size: (u16, u16), theme: &TuiTheme) -> Buffer {
    render_app_to_buffer(app, size.0, size.1, theme)
}

/// The rows inside the frame whose title starts with `title`, and that title.
fn frame(grid: &Buffer, title: &str, theme: &TuiTheme) -> (String, Vec<String>) {
    let edges = theme.border_set();
    let rows = buffer_to_plain_lines(grid);
    let heading = format!("{} {title}", edges.top_left);
    let start = rows.iter().find_map(|row| {
        let (before, _) = row.split_once(&heading)?;
        Some(before.chars().count())
    });
    let left = start.unwrap_or_else(|| panic!("no frame is {title}\n{}", rows.join("\n")));
    let from_frame = |row: &String| row.chars().skip(left).collect::<String>();
    let rows = rows.iter().map(from_frame);
    let mut rows = rows.skip_while(|row| !row.starts_with(&heading));
    let heading = rows.next().unwrap_or_default();
    let inside = rows.take_while(|row| !row.starts_with(edges.bottom_left));
    let inside = inside.map(|row| {
        let row = row.strip_prefix(edges.vertical_left).unwrap_or(&row);
        let end = row.rfind(edges.vertical_right).unwrap_or(row.len());
        row[..end].trim_end().to_owned()
    });
    let mut inside: Vec<String> = inside.collect();
    while inside.last().is_some_and(String::is_empty) {
        inside.pop();
    }
    (heading, inside)
}

fn voice(app: &mut TuiApp, size: (u16, u16), theme: &TuiTheme) -> Vec<String> {
    let grid = paint(app, size, theme);
    frame(&grid, "Voice", theme).1
}

/// How the cells of `words` are painted, the same for all of them, in the first row that has them.
fn ink(grid: &Buffer, words: &str) -> Modifier {
    let width = usize::from(grid.area.width);
    let cells: Vec<_> = grid.content.iter().collect();
    let rows = cells.chunks(width);
    let count = words.chars().count();
    let mut found = rows.flat_map(|row| row.windows(count)).filter(|cells| {
        let symbols = cells.iter().map(|cell| cell.symbol());
        symbols.collect::<String>() == words
    });
    let found = found.next();
    let found = found.unwrap_or_else(|| panic!("{words} is not there"));
    let inks: Vec<Modifier> = found.iter().map(|cell| cell.modifier).collect();
    assert!(inks.iter().all(|ink| ink == &inks[0]), "{words}: {inks:?}");
    inks[0]
}

/// A session of Opus 5.6 whose CLI answers a flagged request with Opus 4.8 and goes back.
fn flagged_once() -> TuiApp {
    let opus = stand_in("Opus 4.8", "Opus 5.6", RelayCause::Flagged);
    let mut app = talk(vec![SessionView {
        earlier_stand_ins: vec![opus.clone()],
        ..session(1, "Opus 5.6")
    }]);
    says(&mut app, 1, 1, "The overflow comes ", None);
    says(&mut app, 1, 2, "from one row.", None);
    says(&mut app, 1, 3, "I changed it.", Some(&opus));
    calls(&mut app, 1, 4);
    says(&mut app, 1, 5, "The tests pass.", Some(&opus));
    says(&mut app, 1, 6, "Both paths hold.", None);
    app
}

/// Another model comes in on a line of its own, and a dashed line runs along everything of its
/// stretch: its answers and its tools. Every answer says its role, its step and who wrote it.
///
/// Reached by: `crates/render/src/relay.rs`, `crates/protocol/src/views.rs`
#[test]
fn the_conversation_draws_a_change_of_model_where_it_happened() {
    let theme = TuiTheme::plain_unicode();
    let mut app = flagged_once();
    let drawn = [
        "  builder  implement · Opus 5.6",
        "  The overflow comes from one row.",
        "⇄ Opus 5.6 → Opus 4.8 · flagged request",
        "┆ builder  implement · Opus 4.8",
        "┆ I changed it.",
        "┆ [finished · 14 ms] Check",
        "┆ builder  implement · Opus 4.8",
        "┆ The tests pass.",
        "  builder  implement · Opus 5.6",
        "  Both paths hold.",
    ];
    for size in [LARGE, USUAL, SMALL] {
        assert_eq!(voice(&mut app, size, &theme), drawn, "{size:?}");
    }

    let grid = paint(&mut app, USUAL, &theme);
    let quiet = Modifier::DIM;
    assert_eq!(ink(&grid, "Opus 5.6 →"), quiet, "who stopped steps back");
    assert_eq!(ink(&grid, "Opus 4.8"), Modifier::BOLD, "who goes on");
    assert_eq!(ink(&grid, "· flagged request"), quiet);
}

/// A terminal without rich glyphs has a sign of its own for each of them.
///
/// Reached by: `crates/tui/src/theme.rs`
#[test]
fn a_plain_terminal_draws_the_same_change_with_its_own_signs() {
    let theme = TuiTheme::plain_ascii();
    let mut app = flagged_once();
    press(&mut app, KeyCode::Char('t'));
    let rows = voice(&mut app, USUAL, &theme);
    let drawn = [
        "  builder  implement | Opus 5.6",
        "  The overflow comes from one row.",
        "~ Opus 5.6 -> Opus 4.8 | flagged request",
        ": Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Opus",
        ": 4.8 for this one.",
        ": f Choose who takes over",
        ": builder  implement | Opus 4.8",
        ": I changed it.",
        ": [finished | 14 ms] Check",
    ];
    assert_eq!(rows.get(..drawn.len()), Some(&drawn.map(String::from)[..]));
    let grid = paint(&mut app, USUAL, &theme);
    let rich = grid.content.iter().map(ratatui::buffer::Cell::symbol);
    let rich: Vec<&str> = rich.filter(|symbol| !symbol.is_ascii()).collect();
    assert_eq!(rich, Vec::<&str>::new());
}

/// The key that opens the tools opens why the model changed too, under its line, and folds both.
///
/// Reached by: `crates/render/src/relay.rs`
#[test]
fn the_key_of_the_tools_says_why_the_model_changed() {
    let theme = TuiTheme::plain_unicode();
    let mut app = flagged_once();
    let title = |app: &mut TuiApp| frame(&paint(app, USUAL, &theme), "Voice", &theme).0;
    assert!(title(&mut app).contains("t expand tools and reasons"));
    let folded = voice(&mut app, LARGE, &theme);

    press(&mut app, KeyCode::Char('t'));
    assert!(title(&mut app).contains("t fold tools and reasons"));
    let open = voice(&mut app, LARGE, &theme);
    let at = open.iter().position(|row| row.starts_with('⇄'));
    let under = &open[at.expect("the change has a line") + 1..][..2];
    assert_eq!(
        under,
        [
            "┆ Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Opus 4.8 for this one.",
            "┆ f Choose who takes over",
        ]
    );
    press(&mut app, KeyCode::Char('t'));
    assert_eq!(voice(&mut app, LARGE, &theme), folded);

    let mut quiet = talk(vec![session(1, "Opus 5.6")]);
    says(&mut quiet, 1, 1, "Nothing changed.", None);
    let title = title(&mut quiet);
    assert!(!title.contains("t expand"), "nothing opens: {title}");
}

/// Two sessions of one conversation keep its role. The CLI of the one that took over can still
/// change its model, which is a line of its own inside the same stretch.
///
/// Reached by: `crates/domain/src/relay.rs`, `crates/render/src/relay.rs`
#[test]
fn a_takeover_goes_on_under_the_name_of_the_role() {
    let theme = TuiTheme::plain_unicode();
    let sol = stand_in("GPT 6.2 Sol", "GPT 6.3 Astra", RelayCause::Flagged);
    let astra = SessionView {
        runner: "spare".into(),
        provider: "codex".into(),
        cli: Some(KnownCli::Codex),
        stand_in: Some(sol.clone()),
        ..session(2, "GPT 6.3 Astra")
    };
    let mut app = talk(vec![
        ended(session(1, "Opus 5.6")),
        goes_on(astra, 1, "Opus 5.6", RelayCause::OutOfQuota),
    ]);
    // Two sessions of one conversation repeat a `seq`.
    says(&mut app, 1, 1, "I read the parser.", None);
    says(&mut app, 2, 1, "I go on from the summary.", None);
    says(&mut app, 2, 2, "This one was flagged.", Some(&sol));
    assert_eq!(
        voice(&mut app, USUAL, &theme),
        [
            "  builder  implement · Opus 5.6",
            "  I read the parser.",
            "⇄ Opus 5.6 → GPT 6.3 Astra · out of quota",
            "┆ builder  implement · GPT 6.3 Astra",
            "┆ I go on from the summary.",
            "⇄ GPT 6.3 Astra → GPT 6.2 Sol · flagged request",
            "┆ builder  implement · GPT 6.2 Sol",
            "┆ This one was flagged.",
        ]
    );
    press(&mut app, KeyCode::Char('t'));
    let rows = voice(&mut app, LARGE, &theme);
    let why = "┆ Opus 5.6 ran out of quota. builder goes on with GPT 6.3 Astra, which gets the files as they are and a summary.";
    assert!(rows.iter().any(|row| row == why), "{rows:#?}");
}

/// A change nobody answered after yet is the last line, and one that ended says none.
///
/// Reached by: `crates/render/src/relay.rs`
#[test]
fn a_change_without_an_answer_is_the_last_line() {
    let theme = TuiTheme::plain_unicode();
    let opus = SessionView {
        stand_in: Some(stand_in("Opus 4.8", "Opus 5.6", RelayCause::Overloaded)),
        ..session(1, "Opus 5.6")
    };
    for (session, last) in [
        (opus.clone(), "⇄ Opus 5.6 → Opus 4.8 · overloaded"),
        (ended(opus.clone()), "  I read the parser."),
    ] {
        let mut app = talk(vec![session]);
        says(&mut app, 1, 1, "I read the parser.", None);
        let rows = voice(&mut app, USUAL, &theme);
        assert_eq!(rows.last().map(String::as_str), Some(last));
    }
    let mut app = talk(vec![opus]);
    let rows = voice(&mut app, USUAL, &theme);
    assert_eq!(
        rows,
        ["⇄ Opus 5.6 → Opus 4.8 · overloaded"],
        "nobody spoke yet"
    );
}

/// Steps that run at the same time share the pane, so each entry says whose it is when the one
/// before it is of another conversation, and a line runs along its own stretch alone.
///
/// Reached by: `crates/render/src/relay.rs`
#[test]
fn conversations_side_by_side_keep_their_names_and_their_lines() {
    let theme = TuiTheme::plain_unicode();
    let sol = stand_in("GPT 6.2 Sol", "GPT 6.3 Astra", RelayCause::Down);
    let audit = SessionView {
        node: "audit".parse().expect("a path"),
        visit: 2,
        runner: "reviewer".into(),
        provider: "codex".into(),
        cli: Some(KnownCli::Codex),
        stand_in: Some(sol.clone()),
        ..session(2, "GPT 6.3 Astra")
    };
    let mut app = talk(vec![session(1, "Opus 5.6"), audit]);
    says(&mut app, 2, 1, "I read the plan.", Some(&sol));
    calls(&mut app, 1, 1);
    calls(&mut app, 2, 2);
    says(&mut app, 1, 2, "I wrote the test.", None);
    calls(&mut app, 1, 3);
    assert_eq!(
        voice(&mut app, USUAL, &theme),
        [
            "⇄ GPT 6.3 Astra → GPT 6.2 Sol · no answer",
            "┆ reviewer  audit · visit 2 · GPT 6.2 Sol",
            "┆ I read the plan.",
            "  builder  implement  [finished · 14 ms] Check",
            "┆ reviewer  audit · visit 2  [finished · 14 ms] Check",
            "  builder  implement · Opus 5.6",
            "  I wrote the test.",
            "  [finished · 14 ms] Check",
        ]
    );
}

/// The figure breaks between two models. A name with no room in a row of its own starts with the
/// sign that says so and keeps its end, where two names of one gateway differ. No screen of a run
/// cuts one in another way.
///
/// Reached by: `crates/domain/src/relay.rs`, `crates/tui/src/views/runs.rs`
#[test]
fn a_long_name_breaks_after_it_or_keeps_the_end_that_tells_it() {
    let opus = stand_in(GATEWAY_BEFORE, GATEWAY, RelayCause::Flagged);
    let gateway = SessionView {
        stand_in: Some(opus.clone()),
        ..session(1, GATEWAY)
    };
    let mut app = talk(vec![gateway]);
    says(&mut app, 1, 1, "I changed it.", Some(&opus));
    let theme = TuiTheme::plain_unicode();
    let rows = voice(&mut app, USUAL, &theme);
    assert_eq!(
        rows[..4],
        [
            format!("⇄ {GATEWAY} →"),
            format!("┆ {GATEWAY_BEFORE} · flagged request"),
            format!("┆ builder  implement · {GATEWAY_BEFORE}"),
            "┆ I changed it.".to_owned(),
        ]
    );

    press(&mut app, KeyCode::Char('m'));
    for theme in [TuiTheme::plain_unicode(), TuiTheme::plain_ascii()] {
        for size in [LARGE, USUAL, SMALL, (44, 24)] {
            for (screen, tab) in [
                (ScreenId::LiveSession, RunDetailTab::Voice),
                (ScreenId::RunMap, RunDetailTab::Dag),
                (ScreenId::Runs, RunDetailTab::Dag),
            ] {
                app.screen = screen;
                app.run_detail_tab = tab;
                let rows = buffer_to_plain_lines(&paint(&mut app, size, &theme));
                let edge = theme.border_set().vertical_right;
                let words = rows.iter().flat_map(|row| row.split_whitespace());
                let words = words.map(|word| word.trim_start_matches(edge).trim_end_matches(edge));
                for name in words.filter(|word| word.contains("corp/") || word.contains("eu-w")) {
                    let end = name.strip_prefix(theme.ellipsis());
                    let whole = end.unwrap_or(name);
                    let says_which = whole.contains("5-6-") || whole.contains("4-8-");
                    assert!(
                        [GATEWAY, GATEWAY_BEFORE].contains(&name)
                            || end.is_some() && name.ends_with("-eu-west") && says_which,
                        "{screen:?} at {size:?} cuts {name}\n{}",
                        rows.join("\n")
                    );
                }
            }
        }
    }
}

/// The map says who runs each step in the row of the step where there is room for all of them,
/// and under it where there is not. The model that answers stands out from the one it came in for.
///
/// Reached by: `crates/domain/src/relay.rs`, `crates/render/src/relay.rs`
#[test]
fn the_map_says_who_answers_beside_its_step() {
    let theme = TuiTheme::plain_unicode();
    let opus = stand_in("Opus 4.8", "Opus 5.6", RelayCause::Flagged);
    let mut app = talk(vec![SessionView {
        stand_in: Some(opus),
        ..session(1, "Opus 5.6")
    }]);
    let mut run = app.active_run.clone().expect("a run is on display");
    let mut verify = run.route.nodes[0].clone();
    verify.path = "verify".parse().expect("a path");
    let of_verify = SessionView {
        node: verify.path.clone(),
        ..session(2, "Haiku 5.5")
    };
    run.route.nodes.push(verify);
    run.sessions.push(of_verify);
    show(&mut app, run);
    app.screen = ScreenId::RunMap;
    app.run_detail_tab = RunDetailTab::Dag;
    app.selected_node = 1;

    let grid = paint(&mut app, USUAL, &theme);
    let (_, rows) = frame(&grid, "Nodes", &theme);
    assert_eq!(rows.len(), 2, "{rows:#?}");
    // The visit of a step closes with a parenthesis, and who runs the step comes after it.
    let parts = |row: &str| -> Vec<String> {
        let parts = row.splitn(2, ')');
        parts.map(|part| part.trim().to_owned()).collect()
    };
    let beside = [&rows[0], &rows[1]].map(|row| parts(row));
    assert!(beside[0][0].contains("implement  running"), "{rows:#?}");
    assert!(beside[1][0].contains("verify  running"), "{rows:#?}");
    assert_eq!(beside[0][1], "Opus 5.6 → Opus 4.8");
    assert_eq!(beside[1][1], "Haiku 5.5 · High");
    let column = |row: &str, name: &str| row.find(name).map(|at| row[..at].chars().count());
    assert_eq!(column(&rows[0], "Opus 5.6"), column(&rows[1], "Haiku"));
    assert_eq!(ink(&grid, "Opus 5.6 →"), Modifier::DIM);
    assert_eq!(ink(&grid, "Opus 4.8"), Modifier::BOLD);

    let mut run = app.active_run.clone().expect("a run is on display");
    run.sessions[0].model_name = GATEWAY.into();
    run.sessions[0].stand_in = Some(stand_in(GATEWAY_BEFORE, GATEWAY, RelayCause::Flagged));
    show(&mut app, run);
    let (_, rows) = frame(&paint(&mut app, LARGE, &theme), "Nodes", &theme);
    let under: Vec<&str> = rows.iter().map(|row| row.trim()).collect();
    for step in [under[0], under[3]] {
        assert_eq!(parts(step)[1], "", "{rows:#?}");
    }
    let first = format!("{GATEWAY} →");
    assert_eq!(under[1..3], [first.as_str(), GATEWAY_BEFORE]);
    assert_eq!(under[4..], ["Haiku 5.5 · High"]);
}

/// Who took over is chosen in Settings, on the list of the role, from the line that says a flagged
/// request went to a model the CLI chose. Esc comes back to the conversation.
///
/// Reached by: `crates/render/src/relay.rs`, `crates/render/src/runner_settings.rs`
#[test]
fn a_flagged_request_leads_to_who_takes_over() {
    let theme = TuiTheme::plain_unicode();
    let mut app = flagged_once();
    assert_eq!(
        press(&mut app, KeyCode::Char('f')),
        [],
        "its words are folded"
    );
    assert_eq!(app.screen, ScreenId::LiveSession);

    press(&mut app, KeyCode::Char('t'));
    paint(&mut app, USUAL, &theme);
    let sent = press(&mut app, KeyCode::Char('f'));
    assert_eq!(app.screen, ScreenId::Settings);
    assert_eq!(app.settings_scope, SettingsScope::Project);
    let asked = sent.iter().find_map(|effect| match effect {
        Effect::GetConfig { req_id, .. } => Some(*req_id),
        _ => None,
    });
    let runners = ["builder", "reviewer"].map(|name| ConfigEdit::Set {
        path: vec!["runners".into(), name.into()],
        value: serde_json::json!({ "provider": "claude", "model": "opus" }),
    });
    let written = form("", ConfigScope::Project, &runners, None).expect("runners are a form");
    app.apply_news(News::ConfigLoaded {
        scope: Some(SettingsScope::Project),
        source: written.source,
        revision: Some("rev".into()),
        req_id: asked.expect("Settings reads its layer"),
    });
    let grid = paint(&mut app, USUAL, &theme);
    let (heading, list) = frame(&grid, "If builder can't run", &theme);
    assert!(heading.contains("If builder can't run"));
    assert!(
        list.iter().any(|row| row.contains("+ reviewer")),
        "{list:#?}"
    );

    press(&mut app, KeyCode::Esc);
    assert_eq!(app.screen, ScreenId::Settings);
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.screen, ScreenId::LiveSession);
}

/// Only who can change the list is offered it: nobody takes over from a reviewer that must differ,
/// and a person who cannot write the configuration has nothing to choose there.
///
/// Reached by: `crates/render/src/relay.rs`
#[test]
fn nobody_is_offered_a_choice_they_do_not_have() {
    let theme = TuiTheme::plain_unicode();
    for (distinct, role) in [(Some(Distinct::Model), Role::Admin), (None, Role::Viewer)] {
        let opus = stand_in("Opus 4.8", "Opus 5.6", RelayCause::Flagged);
        let mut app = talk(vec![SessionView {
            distinct,
            stand_in: Some(opus.clone()),
            ..session(1, "Opus 5.6")
        }]);
        app.connected_role = Some(role);
        says(&mut app, 1, 1, "I changed it.", Some(&opus));
        press(&mut app, KeyCode::Char('t'));
        let rows = voice(&mut app, USUAL, &theme).join("\n");
        assert!(rows.contains("does not take requests flagged"), "{rows}");
        assert!(!rows.contains("who takes over"), "{rows}");
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.screen, ScreenId::LiveSession);
    }
}
