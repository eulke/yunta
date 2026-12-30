//! Another model in the row of a step, as a terminal draws it: its signs, who signs an answer, why
//! it changed, and the way to who takes over the next time.
//!
//! Which line goes where, and who may choose, is the script's.

use ratatui::style::Modifier;
use yunta_domain::config::{AgentProfileIcon, ConfigScope};
use yunta_domain::id::SessionId;
use yunta_domain::session_model::{RelayCause, StandInView};
use yunta_domain::settings::{form, ConfigEdit};
use yunta_protocol::methods::Role;
use yunta_protocol::thread::{ThreadEntryBody, VisitState};
use yunta_protocol::views::{SessionView, ToolCallView, VoiceMessage};
use yunta_testkit::run_thread::RecordedRun;

use super::recorded::Watched;
use super::states::{all_hold, holds};
use super::*;
use crate::intent::{Effect, News, SettingsScope};
use crate::state::{InitialView, ScreenId};
use crate::views::{buffer_to_plain_lines, render_app_to_buffer};

/// A model by its name in a cloud, as long as those get.
const IN_A_CLOUD: &str =
    "arn:aws:bedrock:eu-west-1:111122223333:inference-profile/eu.anthropic.claude-opus-5-6";
const IN_A_CLOUD_BEFORE: &str =
    "arn:aws:bedrock:eu-west-1:111122223333:inference-profile/eu.anthropic.claude-opus-4-8";

fn flagged(from: &str, model: &str) -> StandInView {
    StandInView {
        model_name: model.into(),
        effort: None,
        from: from.into(),
        because: Some(RelayCause::Flagged),
    }
}

/// A run whose only step is at work, where `other` answered a flagged request in the place of
/// `picked`, which answers again.
fn flagged_once(picked: &str, other: &str) -> RecordedRun {
    let mut run = RecordedRun::in_state("planning").expect("the run is recorded");
    let stand_in = flagged(picked, other);
    let session = run.run.sessions.pop().expect("an agent is at work");
    let id = session.id.clone();
    run.run.sessions.push(SessionView {
        model_name: picked.into(),
        earlier_stand_ins: vec![stand_in.clone()],
        ..session
    });
    let says = |seq, text: &str, by: Option<&StandInView>| VoiceMessage {
        text: text.into(),
        stand_in: by.cloned().map(Box::new),
        ..frame(&run, &id, seq)
    };
    let checks = VoiceMessage {
        kind: "tool_finished".into(),
        tool_call: Some(Box::new(ToolCallView {
            id: 3,
            name: "Check".into(),
            duration_ms: Some(14),
            ..ToolCallView::default()
        })),
        stand_in: Some(Box::new(stand_in.clone())),
        ..frame(&run, &id, 3)
    };
    let said = vec![
        says(1, "The overflow comes from one row.", None),
        says(2, "I changed it.", Some(&stand_in)),
        checks,
        says(4, "The tests pass.", Some(&stand_in)),
        says(5, "Both paths hold.", None),
    ];
    run.voice = [(id, said)].into();
    run
}

fn frame(run: &RecordedRun, session: &SessionId, seq: u64) -> VoiceMessage {
    VoiceMessage {
        run_id: run.run.id.clone(),
        session_id: session.clone(),
        seq,
        first_seq: seq,
        at: run.thread.entries.last().expect("it did something").at,
        turn: Some(1),
        tool_call: None,
        kind: "voice".into(),
        text: String::new(),
        stand_in: None,
    }
}

/// `run` on the terminal of somebody who may change its configuration.
fn watched_by_an_admin(run: RecordedRun, size: (u16, u16), theme: &TuiTheme) -> Watched {
    let view = InitialView::Run(run.run.id.clone());
    let mut watched = Watched::at_a_terminal(run, view, size, theme);
    watched.at.app.connected_role = Some(Role::Admin);
    watched.starts();
    watched
}

fn is_relay(stop: &Stop) -> bool {
    matches!(stop, Stop::Relay(_))
}

/// The two reviewers use one model. Their sessions arrive in the opposite order to the
/// addresses, and another agent profile takes the second role.
///
/// Reached by: `crates/render/src/run_window/writing.rs`, `crates/render/src/relay.rs`
#[test]
fn agent_profile_icons_follow_the_session_in_the_thread_and_the_recipient_list() {
    let mut run = RecordedRun::in_state("beside_reviewing").unwrap();
    let sessions = &mut run.run.sessions;
    let first = sessions
        .iter_mut()
        .find(|s| s.agent_profile == "reviewer")
        .unwrap();
    first.icon = Some(AgentProfileIcon::Owl);
    let model = (first.model.clone(), first.model_name.clone());
    let second = sessions
        .iter_mut()
        .find(|s| s.agent_profile == "reviewer-alt")
        .unwrap();
    (second.model, second.model_name) = model;
    second.agent_profile = "rescue".into();
    second.icon = Some(AgentProfileIcon::Fox);
    let entry = run.thread.entries.last_mut().unwrap();
    let ThreadEntryBody::Step { by, .. } = &mut entry.body else {
        panic!("the review has a row")
    };
    *by = Some("reviewer-alt · Opus 5.6 · High".into());
    sessions.reverse();

    let mut watched = Watched::open_run(run, SMALL, &TuiTheme::plain_ascii());
    let grid = watched.at.look().grid();
    assert!(grid.is_ascii(), "{grid}");
    for words in [
        "review [Owl] reviewer - Opus 5.6",
        "review [Fox] rescue - reviewer-alt - Opus 5.6",
        "[Owl] To review - reviewer",
    ] {
        assert!(grid.contains(words), "missing {words}\n{grid}");
    }
    let mut private = watched.clone();
    private.letter('a');
    let chat = private.at.look().grid();
    assert!(chat.contains("Only you see it."), "{chat}");
    assert!(!chat.contains("[Owl]") && !chat.contains("[Fox]"), "{chat}");
    watched.walk("the recipients", &|stop| matches!(stop, Stop::Recipient));
    watched.press(KeyCode::Enter);
    let list = watched.at.look().grid();
    assert!(list.contains("[Owl] To review - reviewer"), "{list}");
    assert!(
        list.contains("[Fox] rescue - To review - reviewer-alt"),
        "{list}"
    );
    watched.press(KeyCode::Down);
    watched.press(KeyCode::Enter);
    let chosen = watched.at.look().grid();
    assert!(
        chosen.contains("[Fox] rescue - To review - reviewer-alt"),
        "{chosen}"
    );
}

/// The CLI substitutes a model inside the same session. The agent's name stays with
/// the model that writes the answer and with the step in the record.
///
/// Reached by: `crates/render/src/relay.rs`, `crates/render/src/run_window/listening.rs`, `crates/engine/src/thread.rs`
#[test]
fn agent_profile_icons_stay_with_the_agent_profile_when_its_model_changes() {
    let mut run = flagged_once("Opus 5.6", "Opus 4.8");
    let agent = run.run.sessions.last_mut().unwrap();
    agent.icon = Some(AgentProfileIcon::Owl);
    let mut message = run.thread.entries.last().unwrap().clone();
    message.id = "message:2".into();
    message.body = ThreadEntryBody::Message {
        session: agent.id.clone(),
        to: "plan · builder".into(),
        by: "you".into(),
        text: "Check the tests.".into(),
        interrupts: false,
        idempotency_key: None,
    };
    run.thread.entries.push(message);
    let mut watched = Watched::open_run(run, WIDE, &TuiTheme::plain_unicode());
    let grid = watched.at.look().grid();
    assert!(
        grid.contains("To [Owl] plan · builder · Accepted by Yunta"),
        "{grid}"
    );
    assert!(grid.contains("[Owl] builder · Opus 5.6"), "{grid}");
    assert!(grid.contains("[Owl] builder · Opus 4.8"), "{grid}");
    assert!(
        grid.lines()
            .any(|s| s.contains('⇄') && s.contains("[Owl] builder")),
        "{grid}"
    );
    watched.letter('r');
    watched.types("]]");
    let usage = watched.at.look().grid();
    assert!(usage.contains("[Owl] builder"), "{usage}");
    watched.letter(']');
    let record = watched.at.look().grid();
    assert!(record.contains("[Owl] builder: Opus"), "{record}");
}

/// The same step before the model of the person came back.
fn flagged_and_at_work() -> RecordedRun {
    let mut run = flagged_once("Opus 5.6", "Opus 4.8");
    let session = run.run.sessions.last_mut().expect("an agent is at work");
    session.stand_in = session.earlier_stand_ins.pop();
    let said = run.voice.values_mut().next().expect("it said something");
    said.pop();
    run
}

/// Folded and open, at both sizes, without the glyphs of a rich terminal, and while the other
/// model is at work.
///
/// Reached by: `crates/render/src/relay.rs`, `crates/render/src/run_window/listening.rs`, `crates/domain/src/relay.rs`, `crates/tui/src/theme.rs`
#[test]
fn another_model_in_a_row_reads_as_its_grid() {
    let unicode = TuiTheme::plain_unicode();
    let run = || flagged_once("Opus 5.6", "Opus 4.8");
    let folded = |size| watched_by_an_admin(run(), size, &unicode).at.look().grid();
    let open = |size, theme: &TuiTheme| {
        let mut watched = watched_by_an_admin(run(), size, theme);
        watched.walk("the relay", &is_relay);
        watched.press(KeyCode::Enter);
        watched.at.look().grid()
    };
    let mut at_work = watched_by_an_admin(flagged_and_at_work(), SMALL, &unicode);
    let at_work = at_work.at.look().grid();
    let ascii = open(SMALL, &TuiTheme::plain_ascii());
    assert!(ascii.is_ascii(), "{ascii}");
    all_hold([
        holds("relay-110x34", &folded(WIDE)),
        holds("relay-60x24", &folded(SMALL)),
        holds("relay-open-110x34", &open(WIDE, &unicode)),
        holds("relay-open-60x24", &open(SMALL, &unicode)),
        holds("relay-open-ascii-60x24", &ascii),
        holds("relay-at-work-60x24", &at_work),
    ]);
}

/// Weight tells the model that answers where a terminal has no color.
///
/// Reached by: `crates/tui/src/theme.rs`
#[test]
fn the_model_that_answers_stands_out() {
    let theme = TuiTheme::plain_unicode();
    let run = flagged_once("Opus 5.6", "Opus 4.8");
    let mut watched = watched_by_an_admin(run, WIDE, &theme);
    let grid = render_app_to_buffer(&mut watched.at.app, WIDE.0, WIDE.1, &theme);
    let rows = buffer_to_plain_lines(&grid);
    let row = rows.iter().position(|row| row.contains('⇄'));
    let row = row.expect("the relay has a line");
    let ink = |words: &str| {
        let before = rows[row].split(words).next().expect("the line says it");
        let from = row * usize::from(WIDE.0) + before.chars().count();
        let cells = grid.content.iter().skip(from).take(words.chars().count());
        let mut inks: Vec<Modifier> = cells.map(|cell| cell.modifier).collect();
        inks.dedup();
        inks
    };
    assert_eq!(ink("Opus 5.6 →"), [Modifier::DIM], "who stopped steps back");
    assert_eq!(ink("Opus 4.8"), [Modifier::BOLD], "who goes on");
    assert_eq!(ink("· flagged request"), [Modifier::DIM]);
}

/// The line breaks between two models. A name with no room in a row of its own starts with the
/// sign that says so and keeps its end, where two names of one cloud differ.
///
/// Reached by: `crates/domain/src/relay.rs`, `crates/tui/src/views/figure.rs`
#[test]
fn a_long_name_keeps_the_end_that_tells_it() {
    for theme in [TuiTheme::plain_unicode(), TuiTheme::plain_ascii()] {
        for size in [WIDE, (80, 24), SMALL] {
            let run = flagged_once(IN_A_CLOUD, IN_A_CLOUD_BEFORE);
            let mut watched = watched_by_an_admin(run, size, &theme);
            watched.walk("the relay", &is_relay);
            let seen = watched.at.look();
            let row = (seen.rows.iter()).position(|row| row.contains(theme.relay_glyph()));
            let row = row.unwrap_or_else(|| panic!("no relay at {size:?}\n{}", seen.grid()));
            let line = &seen.rows[row..];
            let line = line.iter().take_while(|row| !row.contains("I changed it"));
            let names = line.flat_map(|row| row.split_whitespace());
            let names: Vec<&str> = names.filter(|word| word.contains("opus")).collect();
            assert_eq!(names.len(), 2, "{size:?}\n{}", seen.grid());
            for (name, whole, tells) in [
                (names[0], IN_A_CLOUD, "opus-5-6"),
                (names[1], IN_A_CLOUD_BEFORE, "opus-4-8"),
            ] {
                let cut = name.strip_prefix(theme.ellipsis());
                let is_told = cut.map_or(name == whole, |end| whole.ends_with(end));
                assert!(
                    is_told && name.ends_with(tells),
                    "{size:?} says {name}\n{}",
                    seen.grid()
                );
            }
        }
    }
}

/// The keys walk down to a line that then is the last one on screen. What it says when it opens
/// comes up with it.
///
/// Reached by: `crates/tui/src/views/run.rs`, `crates/tui/src/state/run/laid.rs`
#[test]
fn why_a_model_changed_shows_at_the_bottom_of_the_screen() {
    let theme = TuiTheme::plain_unicode();
    for size in [(80, 24), SMALL] {
        let mut run = flagged_once("Opus 5.6", "Opus 4.8");
        let said = run.voice.values_mut().next().expect("it said something");
        for message in said.iter_mut() {
            message.text = [message.text.as_str(); 20].join("\n\n");
        }
        let mut watched = watched_by_an_admin(run, size, &theme);
        watched.press(KeyCode::Home);
        watched.walk("the relay", &is_relay);
        let folded = watched.at.look().thread();
        let last = folded.lines().rfind(|row| !row.contains("more below"));
        assert!(last.is_some_and(|row| row.contains('⇄')), "{folded}");

        watched.press(KeyCode::Enter);
        let open = watched.at.look().thread();
        for words in ["⇄", "flagged as unsafe", "Choose who takes over"] {
            assert!(open.contains(words), "{size:?} hides {words}\n{open}");
        }
    }
}

/// A folded step that says what came of it has no room for who worked in it, so a sign says that
/// its model changed. One that says who works there says both models.
///
/// Reached by: `crates/engine/src/thread.rs`, `crates/engine/src/thread/**`
#[test]
fn a_folded_step_says_that_its_model_changed() {
    let theme = TuiTheme::plain_unicode();
    for (says, changed, sign) in [("It planned 3 tasks.", true, true), ("", true, false)]
        .into_iter()
        .chain([("It planned 3 tasks.", false, false)])
    {
        let mut run = flagged_once("Opus 5.6", "Opus 4.8");
        let entry = run.thread.entries.last_mut().expect("a step is at work");
        let ThreadEntryBody::Step {
            by,
            state,
            summary,
            model_changed,
            ..
        } = &mut entry.body
        else {
            panic!("the last entry is a step");
        };
        *by = Some("builder · Opus 5.6 → Opus 4.8".to_owned());
        *state = VisitState::Done;
        *summary = says.to_owned();
        *model_changed = changed;
        let mut watched = Watched::open_run(run, WIDE, &theme);
        let seen = watched.at.look();
        let row = seen.rows.iter().find(|row| row.trim_end().ends_with('▾'));
        let row = row.unwrap_or_else(|| panic!("no step is folded\n{}", seen.grid()));
        assert_eq!(row.contains('⇄'), sign, "{row}");
        assert_eq!(
            row.contains("Opus 5.6 → Opus 4.8"),
            says.is_empty(),
            "{row}"
        );
    }
}

/// Who takes over is chosen in Settings, on the list of the role, from the open line of a flagged
/// request that went to a model the CLI chose. `Esc` comes back to the window as it was.
///
/// Reached by: `crates/render/src/relay.rs`, `crates/render/src/agent_profile_settings.rs`
#[test]
fn a_flagged_request_leads_to_who_takes_over() {
    let theme = TuiTheme::plain_unicode();
    let run = flagged_once("Opus 5.6", "Opus 4.8");
    let mut project = yunta_testkit::new_run::NewRunScript::load()
        .unwrap()
        .project;
    project.name = run
        .run
        .project
        .clone()
        .expect("the run names its registration");
    let mut watched = watched_by_an_admin(run, WIDE, &theme);
    watched.tell(News::ProjectLoaded {
        project: None,
        view: project,
    });
    watched.letter('f');
    assert_eq!(watched.at.app.screen, ScreenId::Run, "its line is folded");
    watched.walk("the relay", &is_relay);
    watched.press(KeyCode::Enter);
    let before = watched.at.look();
    let offers = before.says(before.keys(), "f Choose who takes over");
    assert_eq!(offers, Ok(()));

    let sent = watched.at.press(KeyCode::Char('f'));
    assert_eq!(watched.at.app.screen, ScreenId::Settings);
    assert_eq!(watched.at.app.settings_scope, SettingsScope::Project);
    let asked = sent.iter().find_map(|effect| match effect {
        Effect::GetConfig { req_id, .. } => Some(*req_id),
        _ => None,
    });
    let agent_profiles = ["builder", "reviewer"].map(|name| ConfigEdit::Set {
        path: vec!["agent_profiles".into(), name.into()],
        value: json!({ "provider": "claude", "model": "opus" }),
    });
    let written =
        form("", ConfigScope::Project, &agent_profiles, None).expect("agent profiles are a form");
    watched.tell(News::ConfigLoaded {
        scope: Some(SettingsScope::Project),
        source: written.source,
        revision: Some("rev".into()),
        req_id: asked.expect("Settings reads its layer"),
    });
    let settings = watched.at.look();
    let list = settings.says(&settings.grid(), "If builder can't run");
    assert_eq!(list, Ok(()));
    assert_eq!(settings.says(&settings.grid(), "+ reviewer"), Ok(()));

    watched.press(KeyCode::Esc);
    assert_eq!(watched.at.app.screen, ScreenId::Settings);
    watched.press(KeyCode::Esc);
    assert_eq!(watched.at.app.screen, ScreenId::Run);
    assert_eq!(watched.at.look().thread(), before.thread());
}

/// The action in a different project opens that registration's fallback list directly.
/// Reached by: `crates/tui/src/state/settings/owners.rs`, `crates/tui/src/state/settings/agent_profiles.rs`
#[test]
fn choosing_a_fallback_in_another_project_never_edits_the_private_host() {
    use yunta_protocol::methods::Method;
    let theme = TuiTheme::plain_unicode();
    let mut run = flagged_once("Opus 5.6", "Opus 4.8");
    run.run.project = Some("partner".into());
    let mut watched = watched_by_an_admin(run, WIDE, &theme);
    watched.walk("the relay", &is_relay);
    watched.press(KeyCode::Enter);
    let sent = watched.at.press(KeyCode::Char('f'));
    let list = sent
        .iter()
        .find(|e| e.method() == Method::SettingsList)
        .expect("find the owner");
    let scoped = watched.at.app.apply_news(list.decode_response(json!({"items":[
        {"owner":{"kind":"personal"},"label":"Personal","can_manage":true,"projects":["other"]},
        {"owner":{"kind":"organization","id":"org"},"label":"Org","can_manage":false,"projects":["partner"]}
    ]})));
    let read = scoped
        .iter()
        .find(|e| e.method() == Method::ConfigGet)
        .expect("the project's settings");
    assert_eq!(
        read.to_rpc_params(),
        json!({"project":"partner","scope":"project"})
    );
    watched.tell(read.decode_response(json!({"scope":"project","source":"agent_profiles: {builder: {provider: claude}, reviewer: {provider: claude}}\n"})));
    let settings = watched.at.look();
    assert_eq!(
        settings.says(&settings.grid(), "If builder can't run"),
        Ok(())
    );
    watched.press(KeyCode::Esc);
    watched.press(KeyCode::Esc);
    assert_eq!(watched.at.app.screen, ScreenId::Run);
}
