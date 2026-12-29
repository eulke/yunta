//! Somebody at a terminal with one of the runs the engine recorded, and a daemon that has that
//! run: it answers what the window reads at once, and leaves unanswered what the window asks it
//! to do, for a test to answer as it wants.

use std::collections::{BTreeMap, VecDeque};
use std::sync::LazyLock;

use jiff::tz::TimeZone;
use yunta_domain::id::Timestamp;
use yunta_domain::spend::{Spend, Usd, Used};
use yunta_protocol::side_chat::{
    ExchangeState, ReferenceTarget, RunReference, SideChat, SideChatExchange,
};
use yunta_protocol::thread::{RunChanges, ThreadEntry, ThreadEntryBody};
use yunta_protocol::views::{Page, ProviderModelsView, ProviderStatusView, RunView};
use yunta_render::run_window::Call;
use yunta_testkit::model_picker::{CaseLists, ModelPickerScript};
use yunta_testkit::run_thread::RecordedRun;

use super::*;
use crate::intent::{Effect, News};
use crate::run_calls::RunCall;
use crate::state::{InitialView, ScreenId};

/// How long after the last thing the run did the person looks, in milliseconds: long enough for
/// a clock to say something.
const LOOKS_AFTER: i64 = 5_000;

/// More reads than one act needs: a window that sends as many never stops.
const MOST_READS: usize = 100;

/// How many of the last revisions of a run are events that nobody reads, so that what the daemon
/// gives ends before the run does.
const NOT_READ: u64 = 1;

/// The models of every provider, which no recording of a run has.
static MODELS: LazyLock<Vec<ProviderModelsView>> = LazyLock::new(|| {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    script.listed(&CaseLists::default(), &BTreeMap::new())
});

#[derive(Clone)]
pub(super) struct Watched {
    pub(super) at: Terminal,
    pub(super) run: RecordedRun,
    pub(super) chat: SideChat,
    /// What the window asked the daemon to do, oldest first.
    pub(super) asked: Vec<RunCall>,
    /// The daemon answers nothing.
    pub(super) is_silent: bool,
    /// What `provider.models` answers, or `None` where the test answers it.
    pub(super) models: Option<Vec<ProviderModelsView>>,
    pub(super) providers: Vec<ProviderStatusView>,
}

impl Watched {
    pub(super) fn open(state: &str, size: (u16, u16), theme: &TuiTheme) -> Self {
        let run = RecordedRun::in_state(state).expect("the run is recorded");
        Self::open_run(run, size, theme)
    }

    pub(super) fn open_run(run: RecordedRun, size: (u16, u16), theme: &TuiTheme) -> Self {
        let view = InitialView::Run(run.run.id.clone());
        let mut watched = Self::at_a_terminal(run, view, size, theme);
        watched.starts();
        watched
    }

    /// A terminal that has yet to start at `view`.
    pub(super) fn at_a_terminal(
        run: RecordedRun,
        view: InitialView,
        size: (u16, u16),
        theme: &TuiTheme,
    ) -> Self {
        let mut app = TuiApp::with_initial_view(view);
        app.connected_role = Some(yunta_protocol::methods::Role::Approver);
        app.connection.connected = true;
        // What a grid says of a day is the same on every computer.
        app.zone = TimeZone::UTC;
        app.on_resize(size.0, size.1);
        let _ = app.on_focus(true);
        let theme = theme.clone();
        let mut watched = Self {
            at: Terminal { app, size, theme },
            chat: nothing_asked(&run),
            run,
            asked: Vec::new(),
            is_silent: false,
            models: Some(MODELS.clone()),
            providers: Vec::new(),
        };
        watched.at.app.now = watched.looks_at();
        watched
    }

    pub(super) fn starts(&mut self) {
        let effects = self.at.app.bootstrap();
        self.gets(effects);
    }

    /// Opens `run` from the list of runs, where the person is.
    pub(super) fn opens_from_the_list(&mut self, run: &RunView) {
        assert_eq!(self.at.app.screen, ScreenId::Runs);
        self.at.app.runs = vec![run.clone()];
        let _ = self.at.paint();
        self.press(KeyCode::Enter);
        assert_eq!(self.screen().id, run.id);
    }

    fn looks_at(&self) -> Timestamp {
        let last = self.run.thread.entries.last();
        let last = last.map_or(Timestamp::from_millis(0), |entry| entry.at);
        last.saturating_add_millis(LOOKS_AFTER)
    }

    pub(super) fn moves_to(&mut self, run: RecordedRun) {
        self.run = run;
        self.at.app.now = self.looks_at();
        self.tell(News::RunUpdated(self.run.run.clone()));
    }

    /// The run has one more entry at its end, and its revision says so.
    pub(super) fn adds(&mut self, entry: ThreadEntry) {
        let mut run = self.run.clone();
        run.run.revision += 1;
        run.thread.revision += 1;
        run.thread.entries.push(entry);
        self.moves_to(run);
    }

    pub(super) fn tell(&mut self, news: News) {
        let effects = self.at.app.apply_news(news);
        self.gets(effects);
    }

    /// The connection drops and comes back, with the run as it was.
    pub(super) fn reconnects(&mut self) {
        for connected in [false, true] {
            self.tell(News::ConnectionChanged {
                connected,
                resyncing: false,
                detail: None,
            });
        }
    }

    pub(super) fn tell_answer(&mut self, call: RunCall, answer: Result<Value, ProtocolError>) {
        self.tell(News::RunAnswered {
            run_id: self.run.run.id.clone(),
            call,
            answer,
        });
    }

    pub(super) fn key(&mut self, key: KeyEvent) {
        let outcome = self.at.app.handle_key(key, false);
        self.gets(outcome.effects);
    }

    pub(super) fn press(&mut self, code: KeyCode) {
        self.key(KeyEvent::plain(code));
    }

    pub(super) fn letter(&mut self, letter: char) {
        self.press(KeyCode::Char(letter));
    }

    pub(super) fn types(&mut self, words: &str) {
        for letter in words.chars() {
            self.letter(letter);
        }
    }

    pub(super) fn screen(&self) -> &RunScreen {
        self.at.screen().expect("the run is on display")
    }

    /// Presses Tab until the keys are on what `sought` finds.
    pub(super) fn walk(&mut self, what: &str, sought: Sought<'_>) {
        for _ in 0..MOST_KEYS {
            if self.screen().on.as_ref().is_some_and(sought) {
                return;
            }
            self.press(KeyCode::Tab);
        }
        panic!("Tab does not reach {what}:\n{}", self.at.look().grid());
    }

    /// Takes the last thing the window asked for that `is` one, for the test to answer.
    pub(super) fn takes(&mut self, what: &str, is: impl Fn(&Call) -> bool) -> RunCall {
        let window = |call: &RunCall| matches!(call, RunCall::Window(call) if is(call));
        let at = self.asked.iter().rposition(window);
        let at = at.unwrap_or_else(|| panic!("nobody asked {what}: {:?}", self.asked));
        self.asked.remove(at)
    }

    /// The effects of the app reach the daemon, and so do those of what it answers. Then the
    /// window is painted, and its clock beats once: what the paint put in front of the person is
    /// told then.
    pub(super) fn gets(&mut self, effects: Vec<Effect>) {
        self.reaches_the_daemon(effects);
        let _ = self.at.paint();
        let told = self.at.app.tick();
        if !told.is_empty() {
            self.reaches_the_daemon(told);
            let _ = self.at.paint();
        }
    }

    fn reaches_the_daemon(&mut self, effects: Vec<Effect>) {
        let mut answered = 0;
        let mut effects = VecDeque::from(effects);
        while let Some(effect) = effects.pop_front() {
            let Effect::Run { run_id, call } = effect else {
                continue;
            };
            let answers = run_id == self.run.run.id && !self.is_silent;
            match answers.then(|| self.reads(&call)).flatten() {
                Some(answer) => {
                    let news = News::RunAnswered {
                        run_id,
                        call,
                        answer,
                    };
                    effects.extend(self.at.app.apply_news(news));
                    answered += 1;
                    assert!(
                        answered < MOST_READS,
                        "the window asks on and on: {effects:?}"
                    );
                }
                None => self.asked.push(call),
            }
        }
    }

    /// The answer to a read, or `None` when `call` asks for something to be done.
    fn reads(&self, call: &RunCall) -> Option<Result<Value, ProtocolError>> {
        let none = |what: &str| Err(refusal(ErrorCode::NotFound, what));
        let answer = match call {
            RunCall::Window(call) => match &**call {
                Call::ReadRun(_) => Ok(value(&self.run.run)),
                Call::ReadThread(_) => Ok(value(&self.run.thread)),
                Call::ReadDecision(_, asked) => {
                    let held = self.run.decision.as_ref();
                    // Only the first one is recorded: the next is still being read.
                    let held = held.filter(|held| held.id == asked.decision_id)?;
                    Ok(value(held))
                }
                Call::ReadVoice(asked) => {
                    let said = self.run.voice.get(&asked.session_id).cloned();
                    Ok(value(Page {
                        items: said.unwrap_or_default(),
                        next_cursor: None,
                    }))
                }
                Call::ReadChat(asked) if asked.after.is_none() => Ok(value(&self.chat)),
                Call::ReadModels(_) => Ok(value(self.models.as_ref()?)),
                Call::ReadProviders => Ok(value(&self.providers)),
                _ => return None,
            },
            RunCall::Plan(_) => match &self.run.plan {
                Some(plan) => Ok(value(plan)),
                None => none("The run has no plan."),
            },
            RunCall::Changes(asked) => match &self.run.changes {
                Some(changes) => Ok(value(RunChanges {
                    files: (changes.files.iter())
                        .filter(|file| Some(&file.path) == asked.path.as_ref())
                        .cloned()
                        .collect(),
                    ..changes.clone()
                })),
                None => none("The run changed no file."),
            },
            RunCall::Receipt(_) | RunCall::Verify(_) if self.run.run.receipt.is_none() => {
                none("The run has no receipt until it ends.")
            }
            RunCall::Receipt(_) => Ok(receipt_of(&self.run)),
            RunCall::Verify(_) => Ok(json!({
                "run_id": self.run.run.id,
                "ok": true,
                "receipt_digest": self.run.run.receipt,
                "reasons": [],
            })),
            RunCall::Events(asked) => {
                let after = asked.cursor.as_ref().and_then(|seq| seq.parse().ok());
                let after: u64 = after.unwrap_or(0);
                let events = events_of(&self.run).into_iter();
                Ok(value(Page {
                    items: events
                        .filter(|(seq, _)| *seq > after)
                        .map(|(_, event)| event)
                        .collect(),
                    next_cursor: None,
                }))
            }
        };
        Some(answer)
    }
}

/// The last events of `run`: one for each row of its thread, as the daemon sends them.
fn events_of(run: &RecordedRun) -> Vec<(u64, Value)> {
    let entries = &run.thread.entries;
    let first = run
        .run
        .revision
        .saturating_sub(entries.len() as u64 + NOT_READ)
        + 1;
    let events = (first..).zip(entries).map(|(seq, entry)| {
        let body = match &entry.body {
            ThreadEntryBody::Request { .. } => json!({ "kind": "run_created" }),
            ThreadEntryBody::Step { node, visit, .. } => {
                json!({ "kind": "node_started", "node": node, "visit": visit })
            }
            ThreadEntryBody::Decision { decision, .. } => {
                json!({ "kind": "decision_requested", "decision": decision })
            }
            _ => json!({ "kind": "evidence_added" }),
        };
        let event = json!({
            "seq": seq,
            "at": entry.at,
            "actor": { "kind": "engine", "id": "engine" },
            "body": body,
        });
        (seq, event)
    });
    events.collect()
}

/// The receipt of `run`, which the recording names by its digest alone.
fn receipt_of(run: &RecordedRun) -> Value {
    json!({
        "run": run.run.id,
        "through": run.run.revision,
        "log_digest": run.run.receipt,
        "delivered_commit": run.run.head_commit,
        "spent": Spend::default(),
        "created_at": run.thread.entries.last().map(|last| last.at),
    })
}

/// The side chat of `run` before anybody asks.
fn nothing_asked(run: &RecordedRun) -> SideChat {
    SideChat {
        run: run.run.id.clone(),
        answered_by: Some("haiku".to_string()),
        exchanges: Vec::new(),
        suggestions: vec![
            "What did it decide on its own?".to_string(),
            "What should I look at first?".to_string(),
        ],
        spent: Used::default(),
        day: None,
        unavailable: None,
        mark: "0".to_string(),
    }
}

/// The side chat of `run` after one question, whose answer cites a file and drafts a note.
pub(super) fn one_answer(run: &RecordedRun) -> SideChat {
    let file = "src/retry.rs";
    SideChat {
        exchanges: vec![SideChatExchange {
            id: 1,
            asked_at: run
                .thread
                .entries
                .last()
                .map_or(Timestamp::from_millis(0), |last| last.at),
            moment: run.thread.moment.clone(),
            question: "Why 30 seconds and not 60?".to_string(),
            about: None,
            state: ExchangeState::Answered,
            model_name: None,
            stand_in: None,
            answer: "The request says so. Nothing in the repository asks for another limit, and \
                     the provider gives up after a minute."
                .to_string(),
            cites: vec![RunReference {
                label: file.to_string(),
                to: ReferenceTarget::File {
                    path: file.to_string(),
                },
            }],
            draft: Some("Say in the guide why the cap is 30 seconds.".to_string()),
        }],
        spent: Used {
            cost: Usd::from_micros(10_000),
            tokens: 21_000,
            unpriced_tokens: 0,
        },
        mark: "1".to_string(),
        ..nothing_asked(run)
    }
}
