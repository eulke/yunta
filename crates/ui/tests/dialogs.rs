//! What stands over a stage: every act that stops, closes, removes or spends asks to be
//! confirmed first, saying what it does and the command that does the same, and Escape
//! leaves it undone; help lists the keys of where the person is and those every stage
//! answers to, and Escape closes it.

use crate::support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use surco::doc::Block;
use surco::surface::{Markdown, Surface};
use yunta_core::events::Channel;
use yunta_core::step::{Arg, NextStep};
use yunta_core::{PackRef, PackScope, RunId};
use yunta_render::command;
use yunta_render::page::Collected;
use yunta_testkit_ui::cut::{Built, Cut, Shown};
use yunta_testkit_ui::driving::drive;
use yunta_testkit_ui::sandbox::{pack_with_an_executor, with_a_pack_installed, workspace};
use yunta_testkit_ui::screens::field;
use yunta_ui::prompt::Stroke;
use yunta_ui::{Input, Operation, Outcome, Performer, Request, State};

use support::on_the_field;

/// The run the field lists.
fn the_run() -> RunId {
    "01M7DIALOGS000000000000000".parse().expect("a run's id")
}

/// What the confirmation standing over `state` says under its question, as Markdown writes
/// it.
fn confirmation(state: &State) -> String {
    let overlay = state.screen(&Markdown.look()).overlay;
    let overlay = overlay
        .filter(|overlay| overlay.confirms)
        .unwrap_or_else(|| panic!("a confirmation stands"));
    Markdown.draw(&overlay.doc)
}

/// Whether `says` names `command` on a row of its own: nothing beside it on that row but
/// what marks it as code or as an item of a list.
fn alone_on_its_row(says: &str, command: &str) -> bool {
    says.lines().any(|row| {
        row.trim_matches(|mark: char| mark == '-' || mark == '`' || mark.is_whitespace()) == command
    })
}

/// `state`, with a confirmation standing, names the command `same` that does the same on a
/// row of its own, with no gloss beside it nor a heading over it, and Escape leaves it with
/// nothing asked.
fn confirmed_first(mut state: State, same: &NextStep) {
    let says = confirmation(&state);
    assert!(alone_on_its_row(&says, &command::line(same)), "{says}");
    assert!(!says.contains("does the same at a shell"), "{says}");
    assert!(!says.contains("**next**"), "{says}");
    let asked = state.update(Input::Stroke(Stroke::Decline));
    assert!(asked.is_empty(), "Escape asks nothing: {asked:?}");
    assert!(state.screen(&Markdown.look()).overlay.is_none());
}

/// `key` pressed on `state` asks nothing yet, and stands a confirmation that names `same`.
fn asks_first(mut state: State, key: char, same: &NextStep) {
    let asked = state.update(Input::Stroke(Stroke::Insert(key)));
    assert!(
        asked.is_empty(),
        "{key} asks nothing before it is confirmed: {asked:?}"
    );
    confirmed_first(state, same);
}

/// The field over a run asking a person at its own terminal, the pointer on it, and the run:
/// its acts offer a stop and no close, since an engine drives it.
async fn asked_at_its_terminal() -> (State, RunId) {
    let cut = Cut::of(&[Shown::at(Built::AskedElsewhere, 6).asking("ship")]).await;
    let field = field::over(cut).await;
    let kept = field.state().followed_runs().field.as_ref();
    let run = kept.and_then(|kept| kept.runs.keys().next().cloned());
    (field.state().clone(), run.expect("the field reads the run"))
}

/// Stopping a run whose acts offer its stop, and closing one whose acts offer its close, each
/// ask first.
#[tokio::test]
async fn cancelling_and_closing_a_run_ask_first() {
    let run = the_run();
    let (field, _) = on_the_field(&[&run]).await;
    asks_first(field, 'x', &NextStep::Close { run });
    let (asking, run) = asked_at_its_terminal().await;
    asks_first(asking, 'c', &NextStep::Cancel { run });
}

/// A key asks nothing of a run whose acts do not hold the act it takes: no stop of a run a
/// person stopped, no close of one an engine drives.
#[tokio::test]
async fn a_key_asks_nothing_of_a_run_whose_acts_do_not_hold_its_act() {
    let (stopped, _) = on_the_field(&[&the_run()]).await;
    let (asking, _) = asked_at_its_terminal().await;
    for (mut state, key) in [(stopped, 'c'), (asking, 'x')] {
        let asked = state.update(Input::Stroke(Stroke::Insert(key)));
        assert!(asked.is_empty(), "{key}: {asked:?}");
        let overlay = state.screen(&Markdown.look()).overlay;
        let title = overlay.map(|overlay| overlay.title);
        assert_eq!(title, None, "{key} stands nothing");
    }
}

/// Closing a run titles its box with what it asks: the act, and the run by its handle.
#[tokio::test]
async fn closing_a_run_titles_its_box_with_the_question() {
    let run = the_run();
    let (mut field, _) = on_the_field(&[&run]).await;
    field.update(Input::Stroke(Stroke::Insert('x')));
    let overlay = field.screen(&Markdown.look()).overlay;
    let title = overlay.map(|overlay| overlay.title);
    assert_eq!(title, Some(format!("close {}?", run.handle())));
}

#[tokio::test]
async fn doctors_sessions_and_collecting_ask_first() {
    let (mut state, _) = on_the_field(&[&the_run()]).await;
    let asked = state.update(Input::Stroke(Stroke::Insert('m')));
    let [Request::Perform(checks, _)] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    state.update(Input::Outcome(*checks, Outcome::Doctor(Vec::new())));
    let sessions = NextStep::Doctor {
        sessions: true,
        full: false,
    };
    asks_first(state.clone(), 's', &sessions);
    let asked = state.update(Input::Stroke(Stroke::Insert('u')));
    let [Request::Perform(dry, _)] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    let would = Outcome::Collected(Box::new(Collected::new(true)));
    state.update(Input::Outcome(*dry, would));
    asks_first(state, 'c', &NextStep::Gc { dry_run: false });
}

/// A repository set up for Yunta under `root`, no pack installed.
fn set_up(root: &Path) -> PathBuf {
    let repo = root.join("project");
    std::fs::create_dir_all(repo.join(".yunta")).expect("its .yunta");
    yunta_testkit::init_repo(&repo);
    let config = "defaults:\n  isolation: none\n";
    std::fs::write(repo.join(".yunta/config.yaml"), config).expect("its config");
    repo
}

#[tokio::test]
async fn removing_a_pack_and_running_its_executors_ask_first() {
    let root = tempfile::tempdir().expect("a temporary root");
    let repo = with_a_pack_installed(root.path()).await;
    let performer = Arc::new(Performer::new(workspace(&repo, root.path()), Channel::Tty));
    let (field, _) = on_the_field(&[&the_run()]).await;
    let to_the_packs = [Stroke::Insert('w'), Stroke::Insert('p')];
    let (packs, _) = drive(field.clone(), Vec::new(), &performer, &to_the_packs).await;
    let demo: PackRef = "acme/demo".parse().expect("a pack's reference");
    let scope = PackScope::Project;
    asks_first(packs, 'x', &NextStep::PackRemove { pack: demo, scope });
    // A pack that ships an executor, fetched and its inventory read, asks first too.
    let (upstream, _) = pack_with_an_executor(root.path());
    let fresh = set_up(&root.path().join("fresh"));
    let performer = Arc::new(Performer::new(workspace(&fresh, root.path()), Channel::Tty));
    let source = upstream.to_str().expect("a path that reads").to_string();
    let mut strokes = vec![
        Stroke::Insert('w'),
        Stroke::Insert('p'),
        Stroke::Insert('i'),
    ];
    strokes.extend(source.chars().map(Stroke::Insert));
    strokes.extend([Stroke::Enter, Stroke::Enter]);
    let (installing, _) = drive(field, Vec::new(), &performer, &strokes).await;
    let added = NextStep::PackAdd {
        source: Arg::Given(source),
        scope,
    };
    confirmed_first(installing, &added);
}

#[tokio::test]
async fn help_lists_the_keys_where_the_person_is_and_escape_closes_it() {
    let (mut state, _) = on_the_field(&[&the_run()]).await;
    let keys = state.screen(&Markdown.look()).legend;
    let asked = state.update(Input::Stroke(Stroke::Insert('?')));
    assert!(asked.is_empty(), "{asked:?}");
    let overlay = state.screen(&Markdown.look()).overlay;
    let overlay = overlay
        .filter(|overlay| overlay.title == yunta_render::screen::HELP)
        .expect("help stands");
    let listed = Markdown.draw(&overlay.doc);
    let helped: Vec<&str> = overlay
        .doc
        .blocks()
        .iter()
        .find_map(|block| match block {
            Block::KeyList(list) => Some(&list.keys.0),
            _ => None,
        })
        .expect("help lists its keys")
        .iter()
        .map(|binding| binding.keys.named())
        .collect();
    for binding in &keys.0 {
        let key = binding.keys.named();
        assert!(helped.contains(&key), "{key} in {listed}");
    }
    assert!(
        listed.contains("every run keeps going without this window"),
        "{listed}"
    );
    let asked = state.update(Input::Stroke(Stroke::Decline));
    assert!(asked.is_empty(), "{asked:?}");
    assert!(state.screen(&Markdown.look()).overlay.is_none());
}

/// No work is asked by any of these keys before it is confirmed.
#[tokio::test]
async fn a_stroke_never_asks_what_stops_closes_removes_or_spends() {
    let (stopped, _) = on_the_field(&[&the_run()]).await;
    let (asking, _) = asked_at_its_terminal().await;
    for (mut state, key) in [(stopped, 'x'), (asking.clone(), 'c')] {
        let asked = state.update(Input::Stroke(Stroke::Insert(key)));
        let unconfirmed = asked.iter().any(|request| {
            matches!(request, Request::Perform(_, operation) if operation.needs_confirming())
        });
        assert!(!unconfirmed, "{asked:?}");
    }
    let mut state = asking;
    let confirmed = state.update(Input::Stroke(Stroke::Insert('c')));
    assert!(confirmed.is_empty());
    let asked = state.update(Input::Stroke(Stroke::Enter));
    assert!(
        asked.iter().any(|request| matches!(
            request,
            Request::Perform(_, operation @ Operation::Cancel { .. }) if operation.needs_confirming()
        )),
        "{asked:?}"
    );
}

#[tokio::test]
async fn help_taller_than_its_box_scrolls() {
    let (mut state, _) = on_the_field(&[&the_run()]).await;
    state.update(Input::Stroke(Stroke::Insert('?')));
    let look = surco::look::Look::plain();
    let laid_out = |state: &State| {
        let overlay = state.screen(&look).overlay.expect("help stands");
        let terminal = surco::surface::Terminal::on(look);
        let (_, laid) = terminal.scrolled(&overlay.doc, overlay.sight, 4);
        surco::components::ScreenLaid {
            overlay: Some(laid),
            ..Default::default()
        }
    };
    let laid = laid_out(&state);
    assert!(laid.overlay.is_some_and(|laid| laid.scrolls()), "{laid:?}");
    state.update(Input::Laid(laid));
    state.update(Input::Stroke(Stroke::PageDown));
    let overlay = state.screen(&look).overlay.expect("help stands");
    assert_eq!(
        overlay.sight.top, 3,
        "a page down, less the row that counts the rest"
    );
}
