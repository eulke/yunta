//! The model a stopped run goes on with, on its window: the cases of [`ModelPickerScript`] whose
//! place is a run that stopped, and the keys of the pill and of its picker that no step names.
//!
//! How the steps map:
//!
//! - The run is the recorded one that a person stopped, with the session of the case.
//! - `goes_on_with` reads the model on the pill. The picker always shows the provider, and a
//!   marked agent profile also has it on the pill where it fits. The open picker can cover the pill, so
//!   it is read from a copy of the terminal that closes the picker.
//! - `pick_sent` presses the button after the pill and signs, on a copy too, and reads the model of
//!   the `run.resume` it sends.

use std::collections::{BTreeMap, VecDeque};

use yunta_domain::config::AgentProfileIcon;
use yunta_domain::event::{RunStatus, StopReason};
use yunta_domain::id::SessionId;
use yunta_domain::model::ModelPick;
use yunta_protocol::methods::{Refresh, Role};
use yunta_protocol::views::StoppedSessionView;
use yunta_render::model_picker::CHOOSE_A_MODEL;
use yunta_render::run_window::{Button, Call, Press, WritingBox};
use yunta_testkit::model_picker::{ListChange, ModelPickerScript, Place, ScriptCase, Step};
use yunta_testkit::run_thread::RecordedRun;

use super::answering::{reads_on, waits};
use super::recorded::Watched;
use super::*;
use crate::intent::News;
use crate::run_calls::RunCall;
use crate::state::{InitialView, ScreenId};
use crate::views::tests::painted::PressesPicker;

/// A run that stopped on Haiku 5.5, with every list.
const STOPPED: &str = "a_failure_of_another_kind_starts_on_the_model_it_had";

/// The same, where Claude Code ran out of quota.
const WITHOUT_QUOTA: &str = "out_of_quota_starts_on_another_provider";

fn load() -> ModelPickerScript {
    ModelPickerScript::load().expect("the model picker script parses")
}

/// Every case of a run that stopped holds on its window, at both sizes and without the glyphs of a
/// rich terminal; a failure names each one that fails, not only the first.
///
/// Reached by: `crates/render/src/model_picker.rs`, `crates/render/src/next_model.rs`, `crates/render/src/run_window/going_on.rs`, `crates/testkit/data/model_picker_script.json`, `crates/testkit/src/model_picker.rs`
#[test]
fn a_stopped_run_runs_every_case_of_the_picker_on_its_window() {
    let script = load();
    let stopped = RecordedRun::in_state("stopped").expect("the run is recorded");
    let is_ours = |case: &&ScriptCase| matches!(case.place, Place::StoppedRun { .. });
    let cases: Vec<&ScriptCase> = script.cases.iter().filter(is_ours).collect();
    assert!(!cases.is_empty(), "no case is a run that stopped");
    let terminals = [
        (WIDE, TuiTheme::plain_unicode()),
        (SMALL, TuiTheme::plain_unicode()),
        (SMALL, TuiTheme::plain_ascii()),
    ];
    let failed: Vec<String> = std::thread::scope(|scope| {
        let (script, cases, stopped) = (&script, &cases, &stopped);
        let running = terminals.each_ref().map(|(size, theme)| {
            scope.spawn(move || {
                let failed = cases.iter().filter_map(|case| {
                    let why = run(script, case, stopped, *size, theme).err()?;
                    Some(format!("{} at {size:?}: {why}", case.name))
                });
                failed.collect::<Vec<_>>()
            })
        });
        let ended = running.into_iter();
        ended
            .flat_map(|one| one.join().expect("the cases end"))
            .collect()
    });
    assert!(
        failed.is_empty(),
        "{} fail:\n{}",
        failed.len(),
        failed.join("\n\n")
    );
}

fn run(
    script: &ModelPickerScript,
    case: &ScriptCase,
    stopped: &RecordedRun,
    size: (u16, u16),
    theme: &TuiTheme,
) -> Outcome {
    let mut driver = Stopped::new(script, case, stopped.clone(), size, theme);
    for (at, step) in case.steps.iter().enumerate() {
        driver.take(step).map_err(|why| {
            let grid = driver.at.at.look().grid();
            format!("step {}, {step:?}: {why}\n{grid}", at + 1)
        })?;
    }
    same(
        &(driver.asked, driver.listing),
        &(VecDeque::new(), None::<Refresh>),
    )
    .map_err(|why| format!("at the end, not taken: {why}"))
}

/// Somebody with the window of a run that stopped, and what the daemon says of the models.
#[derive(Clone)]
struct Stopped<'a> {
    script: &'a ModelPickerScript,
    case: &'a ScriptCase,
    at: Watched,
    /// The `provider.models` no `models_asked` step took yet, oldest first.
    asked: VecDeque<Refresh>,
    /// The newest one, until it is answered.
    listing: Option<Refresh>,
}

impl<'a> Stopped<'a> {
    fn new(
        script: &'a ModelPickerScript,
        case: &'a ScriptCase,
        mut run: RecordedRun,
        size: (u16, u16),
        theme: &TuiTheme,
    ) -> Self {
        let Place::StoppedRun { stopped_on, stops } = &case.place else {
            panic!("{} is no run that stopped", case.name);
        };
        run.run.stopped_on = Some(stopped_on.clone());
        let view = InitialView::Run(run.run.id.clone());
        let mut at = Watched::at_a_terminal(run, view, size, theme);
        at.at.app.now = script.now;
        let answers = !case.lists.by_step;
        at.models = answers.then(|| script.listed(&case.lists, &BTreeMap::new()));
        at.providers = script.statuses(stops);
        at.starts();
        let mut driver = Self {
            script,
            case,
            at,
            asked: VecDeque::new(),
            listing: None,
        };
        driver.takes_what_it_asked();
        driver
    }

    /// Takes the `provider.models` nobody answered out of what the window sent.
    fn takes_what_it_asked(&mut self) {
        let (asked, listing) = (&mut self.asked, &mut self.listing);
        self.at.asked.retain(|call| match call {
            RunCall::Window(call) => match **call {
                Call::ReadModels(refresh) => {
                    asked.push_back(refresh);
                    *listing = Some(refresh);
                    false
                }
                _ => true,
            },
            _ => true,
        });
    }

    fn lists(&mut self, changes: &BTreeMap<String, ListChange>) -> Outcome {
        let refresh = self.listing.take().ok_or("no provider.models to answer")?;
        let lists = self.script.listed(&self.case.lists, changes);
        self.at
            .tell_answer(Call::ReadModels(refresh).into(), Ok(value(lists)));
        self.takes_what_it_asked();
        Ok(())
    }

    fn open(&mut self) {
        self.at.walk("the pill", &|stop| *stop == Stop::Model);
        self.press(KeyCode::Enter);
    }

    fn is_open(&self) -> bool {
        self.at.at.models().is_some()
    }

    /// The same terminal with the picker closed.
    fn closed(&self) -> Self {
        let mut other = self.clone();
        for _ in 0..MOST_KEYS {
            if !other.is_open() {
                break;
            }
            other.press(KeyCode::Esc);
        }
        other
    }

    fn way_on(&self) -> Button {
        way_on(&self.at)
    }

    /// What the pill says of the model, as the grid has it.
    fn goes_on(&self) -> Result<String, String> {
        let mut closed = self.closed();
        let model = closed.way_on().model.expect("it has the pill").label;
        let seen = closed.at.at.look();
        let opens = seen.theme.opens_glyph();
        seen.says(&seen.the_box(), &format!("{model} {opens}"))?;
        Ok(model)
    }

    /// The model of the request that the button after the pill sends.
    fn sends(&self) -> Result<Option<ModelPick>, String> {
        let mut closed = self.closed();
        let press = closed.way_on().press;
        let is = |stop: &Stop| *stop == Stop::Button(press.clone());
        closed.at.walk("the way on", &is);
        closed.press(KeyCode::Enter);
        waits(&mut closed.at);
        reads_on(&mut closed.at);
        closed.press(KeyCode::Enter);
        let mut sent = closed.at.asked.iter().filter_map(|call| match call {
            RunCall::Window(call) => match &**call {
                Call::Resume(asked) => Some(asked.resume.model.clone()),
                _ => None,
            },
            _ => None,
        });
        let sent = sent.next();
        sent.ok_or_else(|| format!("it sent no run.resume: {:?}", closed.at.asked))
    }

    fn take(&mut self, step: &Step) -> Outcome {
        let theme = self.at.at.theme.clone();
        if self.take_in_picker(step, &theme)? {
            return Ok(());
        }
        match step {
            Step::OpenModels {
                agent_profile: None,
            } => self.open(),
            Step::CloseModels {} => {
                same(&self.is_open(), &true)?;
                *self = self.closed();
                same(&self.at.screen().on, &Some(Stop::Model))?;
            }
            Step::TakeOwnEffort {} => self.take_own_effort(KeyCode::Tab)?,
            Step::ModelsListed { changes } => self.lists(changes)?,
            Step::ModelsAsked { refresh } => {
                same(&self.asked.pop_front(), &Some(*refresh))?;
            }
            Step::GoesOnWith { provider, model } => {
                let model = model.clone().unwrap_or_else(|| CHOOSE_A_MODEL.to_string());
                same(&self.goes_on()?, &model)?;
                let pill = self.closed().way_on().model;
                same(&pill.and_then(|pill| pill.provider), provider)?;
            }
            Step::PickSent { pick } => same(&self.sends()?, pick)?,
            other => return Err(format!("the window does not run {other:?}")),
        }
        Ok(())
    }
}

impl PressesPicker for Stopped<'_> {
    fn give(&mut self, key: KeyEvent) {
        self.at.key(key);
        self.takes_what_it_asked();
    }

    fn is_writing(&mut self) -> bool {
        self.at.at.look().cursor.is_some()
    }

    fn seen_picker(&mut self) -> Option<PaintedPicker> {
        self.at.at.models()
    }

    fn whole_picker(&mut self) -> Option<PaintedPicker> {
        self.at.at.every_model()
    }
}

/// The button of the box after the pill.
fn way_on(at: &Watched) -> Button {
    let WritingBox::Writing(writing) = &at.screen().desk else {
        panic!("the box has {:?}", at.screen().desk);
    };
    let mut buttons = writing.buttons.iter();
    let way_on = buttons.find(|button| button.model.is_some());
    way_on.expect("a button has the pill").clone()
}

/// The window of the run that stopped, on the place and the lists of the case called `name`.
fn on<'a>(script: &'a ModelPickerScript, name: &str, size: (u16, u16)) -> Stopped<'a> {
    let mut cases = script.cases.iter();
    let case = cases.find(|case| case.name == name);
    let case = case.expect("the script has the case");
    let run = RecordedRun::in_state("stopped").expect("the run is recorded");
    Stopped::new(script, case, run, size, &TuiTheme::plain_unicode())
}

impl Stopped<'_> {
    fn letter(&mut self, letter: char) {
        self.press(KeyCode::Char(letter));
    }

    fn picked(&mut self) -> String {
        let picked = PressesPicker::models(self).expect("the models are open");
        picked.picked().expect("a model is picked").1
    }

    fn says(&self) -> String {
        self.goes_on().expect("the grid has the pill")
    }

    fn keys(&mut self) -> String {
        self.at.at.look().keys().to_string()
    }

    fn moves(&mut self, change: impl FnOnce(&mut RecordedRun)) {
        let mut run = self.at.run.clone();
        run.run.revision += 1;
        run.thread.revision += 1;
        change(&mut run);
        self.at.run = run;
        self.at.tell(News::RunUpdated(self.at.run.run.clone()));
    }
}

#[test]
fn the_ends_of_the_list_are_one_key_away() {
    let script = load();
    let mut driver = on(&script, STOPPED, WIDE);
    driver.letter('o');
    assert_eq!(driver.picked(), "Haiku 5.5");
    for (key, model) in [
        (KeyCode::End, "Gemini Carbon"),
        (KeyCode::Home, "Opus 5.6"),
        (KeyCode::PageDown, "Gemini Carbon"),
        (KeyCode::PageUp, "Opus 5.6"),
    ] {
        driver.press(key);
        assert_eq!(driver.picked(), model, "{key:?}");
    }
    driver.press(KeyCode::Up);
    assert_eq!(driver.picked(), "Opus 5.6", "the list does not go around");
}

/// Enter and Space do what the keys are on: they open a fold, and are done on a model or a level.
#[test]
fn enter_and_space_are_done_on_a_model_or_a_level_and_open_a_fold() {
    let script = load();
    for done in [KeyCode::Enter, KeyCode::Char(' ')] {
        let mut driver = on(&script, STOPPED, WIDE);
        driver.letter('o');
        driver.press(KeyCode::Down);
        let older = |driver: &mut Stopped<'_>| {
            let seen = PressesPicker::models(driver).expect("the models are open");
            assert_eq!(seen.on_fold.as_deref(), Some("Claude Code"));
            let older = seen.sections.first().and_then(|first| first.older.clone());
            older.map_or(0, |older| older.rows.len())
        };
        assert_eq!(older(&mut driver), 0);
        driver.press(done);
        assert_eq!(older(&mut driver), 2);
        driver.press(done);
        assert_eq!(older(&mut driver), 0);
        assert_eq!(driver.picked(), "Haiku 5.5", "a fold picks nothing");

        driver.press(KeyCode::Up);
        driver.press(KeyCode::Up);
        driver.press(done);
        assert!(!driver.is_open(), "{done:?} on a model is done");
        assert_eq!(driver.says(), "Sonnet 5.6 · Low");

        driver.letter('o');
        driver.press(KeyCode::Tab);
        driver.press(KeyCode::Right);
        driver.press(done);
        assert!(!driver.is_open(), "{done:?} on a level is done");
        assert_eq!(driver.says(), "Sonnet 5.6 · Medium");
    }
}

#[test]
fn tab_walks_the_parts_of_a_picker_both_ways() {
    let script = load();
    let mut driver = on(&script, STOPPED, WIDE);
    driver.letter('o');
    driver.press(KeyCode::Up);
    let own = "Model default is High";
    let looks = "Look for new models";
    let place = |driver: &mut Stopped<'_>| {
        let writes = driver.is_writing();
        let seen = PressesPicker::models(driver).expect("it is open");
        (writes, seen.on_action)
    };
    let list = (false, None);
    let action = |words: &str| (false, Some(words.to_string()));
    let mut walked = Vec::new();
    for _ in 0..5 {
        driver.press(KeyCode::Tab);
        walked.push(place(&mut driver));
    }
    // The effort has no mark of its own beside the level in force.
    let around = [
        list.clone(),
        action(own),
        action(looks),
        (true, None),
        list.clone(),
    ];
    assert_eq!(walked, around);
    let mut back = Vec::new();
    for _ in 0..4 {
        driver.press(KeyCode::BackTab);
        back.push(place(&mut driver));
    }
    assert_eq!(back, [(true, None), action(looks), action(own), list]);
    assert_eq!(driver.picked(), "Sonnet 5.6", "walking picks nothing");

    for _ in 0..3 {
        driver.press(KeyCode::BackTab);
    }
    assert_eq!(place(&mut driver), action(looks));
    driver.at.models = None;
    driver.press(KeyCode::Enter);
    assert_eq!(driver.asked, [Refresh::Now]);
}

#[test]
fn the_search_takes_text_until_a_key_leaves_it() {
    let script = load();
    let mut driver = on(&script, STOPPED, WIDE);
    driver.letter('o');
    driver.letter('/');
    // The keys of the list, and the ones of the window, are letters here.
    for letter in "ru".chars() {
        driver.letter(letter);
    }
    let searched = |driver: &mut Stopped<'_>| {
        let seen = PressesPicker::models(driver).expect("it is open");
        seen.search.expect("it has a search")
    };
    assert_eq!(searched(&mut driver), "ru");
    driver.press(KeyCode::Backspace);
    driver.press(KeyCode::Backspace);
    let pasted = driver.at.at.app.handle_paste("6.2 sol\n").effects;
    driver.at.gets(pasted);
    assert_eq!(searched(&mut driver), "6.2 sol");
    let seen = PressesPicker::models(&mut driver).expect("it is open");
    assert_eq!(seen.models().len(), 1);
    assert_eq!(driver.says(), "Haiku 5.5 · Low", "a search picks nothing");

    driver.press(KeyCode::Down);
    assert!(!driver.is_writing());
    assert_eq!(driver.picked(), "GPT 6.2 Sol");
    // Back in the search, the picked model is in the list, so ↓ stays on it.
    driver.letter('/');
    driver.press(KeyCode::Down);
    assert_eq!(driver.picked(), "GPT 6.2 Sol");

    driver.letter('/');
    driver.press(KeyCode::Esc);
    let seen = PressesPicker::models(&mut driver).expect("Esc clears the search first");
    assert_eq!(seen.search.as_deref(), Some("Search models"));
    assert_eq!(seen.sections.len(), 3);
    driver.press(KeyCode::Esc);
    assert!(!driver.is_open());
    assert_eq!(driver.says(), "GPT 6.2 Sol · Low");
}

/// The picker opens over the window and moves nothing of it, from the pill or with `o` wherever
/// the person reads, and the way back is the pill.
#[test]
fn the_picker_opens_over_the_window_and_gives_the_keys_back_to_the_pill() {
    let script = load();
    for size in [WIDE, SMALL] {
        let mut driver = on(&script, STOPPED, size);
        driver.press(KeyCode::PageUp);
        for from_the_pill in [false, true] {
            let before = driver.at.at.look();
            if from_the_pill {
                driver.open();
            } else {
                driver.letter('o');
            }
            assert!(driver.is_open());
            let seen = driver.at.at.look();
            assert!(seen.keys().contains("Esc close"), "{}", seen.keys());
            let covered = |row: &str| row.contains(['│', '┌', '└', '─']);
            let rows = before.rows.iter().zip(&seen.rows);
            let last = before.rows.len() - 1;
            for (was, is) in rows.take(last).filter(|(_, is)| !covered(is)) {
                assert_eq!(was, is, "it moved:\n{}", seen.grid());
            }
            driver.press(KeyCode::Esc);
            assert!(!driver.is_open());
            assert_eq!(driver.at.screen().on, Some(Stop::Model));
            let after = driver.at.at.look();
            assert!(after.lit.contains("Haiku 5.5 · Low"), "{:?}", after.lit);
        }
    }
}

/// A key that is still down from what opened the picker, or from the pick before, neither picks nor
/// is done.
#[test]
fn a_held_key_does_nothing_in_the_picker() {
    let script = load();
    let mut driver = on(&script, STOPPED, WIDE);
    driver.open();
    let enter = KeyEvent::plain(KeyCode::Enter);
    let held = driver.at.at.app.handle_key(enter, true);
    assert!(held.effects.is_empty());
    assert!(driver.is_open(), "Enter was still down");
}

/// The key that goes on is called what its button does: resume a run that was cut, try again what
/// ran out of quota, or continue with another model than it had.
#[test]
fn the_key_that_goes_on_has_the_words_of_its_button() {
    let script = load();
    let mut driver = on(&script, STOPPED, WIDE);
    assert!(driver.keys().contains("u Resume  o Model"));
    let come_back_at = script.now;
    driver.moves(|run| {
        run.run.stop_reason = Some(StopReason::ProviderLimit { come_back_at });
    });
    assert!(driver.keys().contains("u Retry  o Model"));

    driver.letter('o');
    driver.press(KeyCode::Up);
    driver.press(KeyCode::Enter);
    assert!(driver.keys().contains("u Continue  o Model"));
    driver.letter('u');
    let asks = driver.at.screen().confirmation().expect("it asks first");
    assert_eq!(asks.title, "Continue with Sonnet 5.6 · Low?");
    assert!(!driver.keys().contains("o Model"));
}

/// `u` presses the button that leads. Words in the box lead to another run, and `u` still goes on
/// with this one.
#[test]
fn the_key_that_goes_on_takes_the_way_that_leads() {
    let script = load();
    let mut driver = on(&script, WITHOUT_QUOTA, WIDE);
    let presses = |driver: &Stopped<'_>| {
        let mut other = driver.clone();
        other.letter('u');
        let asks = other.at.screen().confirmation().expect("it asks first");
        asks.title.clone()
    };
    assert!(driver.keys().contains("u Continue  o Model"));
    assert_eq!(presses(&driver), "Continue with GPT 6.3 Astra · Low?");
    driver.letter('m');
    driver.at.types("Cap it");
    driver.press(KeyCode::Esc);
    assert_eq!(presses(&driver), "Continue with GPT 6.3 Astra · Low?");
}

/// The pill and `o` are there while a person can go on with the run, and nowhere else.
#[test]
fn a_run_offers_another_model_only_where_it_can_go_on() {
    let script = load();
    let offers = |driver: &mut Stopped<'_>| {
        let named = driver.keys().contains("o Model");
        driver.letter('o');
        let opens = seen_glyph(&driver.at.at.look());
        (named, opens, driver.is_open())
    };
    let mut stopped = on(&script, STOPPED, WIDE);
    assert_eq!(offers(&mut stopped), (true, true, true));

    let mut watched = on(&script, STOPPED, WIDE);
    let view = InitialView::Run(watched.at.run.run.id.clone());
    let theme = TuiTheme::plain_unicode();
    watched.at = Watched::at_a_terminal(watched.at.run.clone(), view, WIDE, &theme);
    watched.at.at.app.connected_role = Some(Role::Viewer);
    watched.at.starts();
    assert_eq!(offers(&mut watched), (false, false, false));

    let mut running = on(&script, STOPPED, WIDE);
    running.moves(|run| {
        run.run.status = RunStatus::Running;
        run.run.stopped_on = None;
    });
    assert_eq!(offers(&mut running), (false, false, false));
}

/// Whether the box paints the sign of something that opens.
fn seen_glyph(seen: &Seen) -> bool {
    seen.the_box().contains(seen.theme.opens_glyph())
}

/// What the retry offers is the agent profile that owns the choice, even after a fallback.
///
/// Reached by: `crates/render/src/next_model.rs`, `crates/render/src/run_window/writing.rs`
#[test]
fn agent_profile_icons_tell_the_stopped_run_from_its_retry() {
    let mut run = RecordedRun::in_state("stopped").unwrap();
    run.run.stopped_on.as_mut().unwrap().icon = Some(AgentProfileIcon::Owl);
    let previous = run.run.sessions.last_mut().unwrap();
    let mut start = previous.clone();
    start.id = SessionId::from_parts(1_900_000_000_000, 1);
    previous.goes_on_from = Some(start.id.clone());
    previous.agent_profile = "rescue".into();
    previous.icon = Some(AgentProfileIcon::Fox);
    run.run.sessions.insert(0, start);
    let mut watched = Watched::open_run(run, SMALL, &TuiTheme::plain_ascii());
    let grid = watched.at.look().grid();
    assert!(grid.contains("[Fox] rescue"), "{grid}");
    assert!(
        grid.contains("[Owl] builder - Opus 5.6 - High - Claude Code"),
        "{grid}"
    );
    watched.letter('o');
    let picker = watched.at.look().grid();
    assert!(picker.contains("Model for [Owl] builder"), "{picker}");
    watched.press(KeyCode::End);
    watched.press(KeyCode::Enter);
    let picked = watched.at.look().grid();
    assert!(
        picked.contains("[Owl] builder - Gemini Carbon - High - Antigravity"),
        "{picked}"
    );
}

/// A model picked for one stopped run is not carried to another, and waits where it was picked.
#[test]
fn a_picked_model_stays_with_its_run() {
    let script = load();
    let mut driver = on(&script, STOPPED, WIDE);
    driver.letter('o');
    driver.press(KeyCode::End);
    driver.press(KeyCode::Enter);
    assert_eq!(driver.says(), "Gemini Carbon · Low");
    let first = driver.at.run.clone();

    let mut second = first.clone();
    second.run.id = yunta_domain::id::RunId::from_parts(1_900_000_000_000, 7);
    second.thread.run = second.run.id.clone();
    for (run, says) in [(second, "Haiku 5.5 · Low"), (first, "Gemini Carbon · Low")] {
        driver.press(KeyCode::Esc);
        assert_eq!(driver.at.at.app.screen, ScreenId::Runs);
        driver.at.run = run.clone();
        driver.at.opens_from_the_list(&run.run);
        assert_eq!(driver.says(), says);
    }
}

/// A step that failed asks how to go on: the way forward is the last button, after the pill, and
/// the digits stay with the options of the question.
#[test]
fn a_failed_step_is_asked_about_with_the_way_forward_last() {
    let script = load();
    let mut run = RecordedRun::in_state("checks_failed").expect("the run is recorded");
    let case = on(&script, WITHOUT_QUOTA, WIDE).case;
    let Place::StoppedRun { stopped_on, .. } = &case.place else {
        panic!("the case is a run that stopped");
    };
    let decision = run.decision.as_mut().expect("it waits for an answer");
    decision.stopped_on = Some(StoppedSessionView::clone(stopped_on));
    let view = InitialView::Run(run.run.id.clone());
    let mut at = Watched::at_a_terminal(run, view, WIDE, &TuiTheme::plain_unicode());
    at.models = Some(script.listed(&case.lists, &BTreeMap::new()));
    at.starts();
    let seen = at.at.look();
    let ways = [
        "2 [Stop run]",
        "1 [Retry the checks → ship]",
        "GPT 6.3 Astra · Low ▾",
        "[Continue]",
    ];
    if let Err(why) = seen.says_in_order(&seen.the_box(), ways) {
        panic!("{why}");
    }
    assert!(
        seen.keys().contains("u Continue  o Model"),
        "{}",
        seen.keys()
    );
    assert_eq!(way_on(&at).press, Press::Continue);
    at.letter('1');
    let asks = at.screen().confirmation().expect("it asks first");
    assert_eq!(asks.title, "Confirm: Retry the checks");
}
