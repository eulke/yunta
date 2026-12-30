//! Runs [`RunWindowScript`] on the terminal: each case in a fresh [`TuiApp`], each thing a person
//! does as the keys they press, each thing the daemon does as the [`News`] the runtime delivers,
//! and each thing the window shows read from the grid it paints.
//!
//! How the steps map:
//!
//! - The run opens by its address, before any list was read, or from New run where the case starts
//!   it. The next times it opens from the list of runs. Opened where it already is, it is the
//!   terminal that gets the focus back.
//! - A control is reached with `Tab` until the grid paints the cursor on its words, and pressed
//!   with `Enter`. An act of the header is pressed by the key `?` lists it under.
//! - A place is opened from its card, or from the confirmation that names it, and closed again
//!   with `Esc`. A choice is read on the card, so to have it in front of them is all a person
//!   does. A window that opens on them leaves no choices to open, so no confirmation names them
//!   and the daemon hears of them. A quote is taken with `n` on the line of the evidence or on the
//!   choice, and `Ask about this` with `a`.
//! - A `shows` step holds twice: what the painter was given is exactly what the step states, and
//!   the grid says it where it belongs. The question of the box, its text, its buttons and what
//!   keeps them off are read at the size of the terminal, for they never scroll. The rest is
//!   read with more rows, for a scroll shows it.
//! - A relay is read closed in its row, and then opened in a copy of the terminal, where `f` goes
//!   to who takes over if it offers that.
//! - The label of whom the box writes to is on the grid when it is an agent, or when there is
//!   somebody else to choose. An answer and the next run say it with what stands over the text.
//! - The step an agent works at is open by itself, so its voice is read with nobody asking. Those
//!   reads are answered and left out of `reads_sent`, until the case opens the row: then the
//!   driver closes it and opens it again.
//! - Live frames that were lost reach a terminal as a connection that reads everything again. The
//!   reads of the whole window that causes are left out of `reads_sent` too.
//! - The daemon answers the reads of what a terminal opens beside the thread at once, in every
//!   case. The thread has the card of the plan its decision holds, and the changed file a case
//!   quotes, as the daemon would tell them.
//! - The card of the header's meter opens with `$`, and what it offers is pressed by the key its
//!   last row names. An amount is chosen with the arrows, from the one the field holds.
//! - The ways a run can go open and close with `o`, and the arrows go to the one `Enter` sets. Why
//!   one cannot be picked is read with the cursor on it, in a copy of the terminal.
//! - The picker of models is opened from the pill, on its cursor, and read from the grid. The
//!   arrows pick each model they pass, so a pick is made on the way to its row, and it is left
//!   open: what the box shows under it is read once `Esc` closes it.
//! - An answer leaves the person reading, so `focus_on text` after one holds when `m` writes.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use surco_term::GlyphSet;
use yunta_domain::document::Part;
use yunta_domain::id::{SessionId, TaskId, Timestamp};
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::meter::Meter;
use yunta_domain::plan::telling::{Around, Telling};
use yunta_domain::plan::PlanDocument;
use yunta_domain::spend::MeterLevel;
use yunta_protocol::methods::{
    DecisionGetParams, DecisionResolveResult, DecisionSubmission, ResumeSubmission, RunGrantResult,
    RunIdParams, RunResumeResult, RunStartResult, RunSyncParams, SideChatGetParams,
};
use yunta_protocol::side_chat::SideChat;
use yunta_protocol::thread::{
    ChangedFile, ChangedLine, ChangedLineKind, FileChange, RunChanges, RunPlan, ThreadEntry,
    ThreadEntryBody,
};
use yunta_protocol::views::RunView;
use yunta_render::plan::format_operation_input_entry;
use yunta_render::relay::{Along, CHOOSE_WHO_TAKES_OVER};
use yunta_render::run_window::{
    changes_say, checks_say, decision_says, failure_says, follows_say, message_says, outcome_rows,
    AmountChoice, AmountField, Asks, Call, ChatRow, Confirmation, ExchangeView, Granted, LeewayRow,
    OutgoingMessage, QuestionControl, Said, StepAmount, TalkLine, Ticket, TonedLine, UsageCard,
    Writing, WritingBox, OPEN_USAGE, RAISE_THE_LIMIT, TOOLS,
};
use yunta_testkit::run_window::{
    Moment, RunWindowScript, ScriptCase, ScriptLink, ScriptPlace, SentAnswer, SentWords,
    ShownAlong, ShownAsks, ShownBox, ShownButton, ShownCall, ShownChatBox, ShownChatCost,
    ShownChatRow, ShownConfirmation, ShownFocus, ShownGoing, ShownHeader, ShownLeeway, ShownLimit,
    ShownMessage, ShownMeter, ShownModelUse, ShownNewLimit, ShownNote, ShownOpens, ShownPlan,
    ShownPlanFit, ShownQuestion, ShownSaid, ShownUsageCard, ShownWaiting, Step,
};

use super::states::{checks_words, plan_words};
use super::*;
use crate::intent::{Effect, NewRunId, News};
use crate::run_calls::RunCall;
use crate::state::run::evidence::{About, Section};
use crate::state::run::laid::RelayAt;
use crate::state::run::step_words;
use crate::state::{InitialView, ScreenId};
use crate::views::tests::painted::PressesPicker;

/// The keys of the acts of the header, which `?` lists each with its words.
const ACTS: [&str; 9] = ["y", "g", "x", "c", "D", "e", "l", "I", "H"];

/// More calls than one act of the script needs: a window that sends as many never stops.
const MOST_SENT: usize = 200;

/// How the choices of a plan are named on its card and among the places nobody opened.
const CHOICES: &str = "Choices made for you";

/// What the daemon calls them.
const CHOICES_PLACE: &str = "choices";

/// The line of a changed file the script quotes.
const QUOTED_LINE: usize = 8;

/// Every case of the script holds on the terminal; a failure names each one that fails, not only
/// the first.
///
/// Reached by: `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`, `crates/testkit/data/run_window_script.json`, `crates/testkit/src/run_window.rs`, `crates/protocol/src/thread.rs`, `crates/protocol/src/side_chat.rs`
#[test]
fn the_window_runs_the_whole_script() {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    run_cases(&script, |_| true, WIDE, &TuiTheme::plain_unicode());
}

/// The first case, one that follows an agent, a decision, what signs it and the model a run goes on
/// with, on the smallest terminal, without color and then without the glyphs of a rich one.
///
/// Reached by: `crates/render/src/run_window.rs`, `crates/testkit/data/run_window_script.json`
#[test]
fn a_small_plain_terminal_runs_as_much() {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    let first = script.cases.first().map(|case| case.name.clone());
    let of = |case: &ScriptCase| {
        Some(&case.name) == first.as_ref()
            || [
                "a_decision_shows_its_question_and_options",
                "an_option_is_signed_in_two_acts",
                "major_findings_are_accepted_by_name",
                "a_stopped_run_goes_on_with_another_model",
                "a_run_out_of_quota_is_offered_a_model_that_can_run",
                "another_model_is_told_where_it_answers",
                "an_answer_of_another_model_says_who_wrote_it",
            ]
            .contains(&case.name.as_str())
    };
    for theme in [TuiTheme::plain_unicode(), TuiTheme::plain_ascii()] {
        run_cases(&script, of, SMALL, &theme);
    }
}

fn run_cases(
    script: &RunWindowScript,
    of: impl Fn(&ScriptCase) -> bool,
    size: (u16, u16),
    theme: &TuiTheme,
) {
    let cases: Vec<&ScriptCase> = script.cases.iter().filter(|case| of(case)).collect();
    // One thread for each part of them: a case is many frames.
    let parts = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let failed: Vec<String> = std::thread::scope(|scope| {
        let part = cases.len().div_ceil(parts).max(1);
        let running: Vec<_> = (cases.chunks(part))
            .map(|cases| {
                scope.spawn(move || {
                    let failed = cases.iter().filter_map(|case| {
                        let why = run(script, case, size, theme).err()?;
                        Some(format!("{}: {why}", case.name))
                    });
                    failed.collect::<Vec<_>>()
                })
            })
            .collect();
        let ended = running
            .into_iter()
            .map(|part| part.join().expect("a case ends"));
        ended.flatten().collect()
    });
    assert!(
        failed.is_empty(),
        "{} of {} cases fail at {size:?}:\n{}",
        failed.len(),
        cases.len(),
        failed.join("\n\n")
    );
}

fn run(script: &RunWindowScript, case: &ScriptCase, size: (u16, u16), theme: &TuiTheme) -> Outcome {
    let mut driver = Driver::new(script, case, size, theme)?;
    for (at, step) in case.steps.iter().enumerate() {
        let held = driver.take(step).and_then(|()| driver.stands());
        driver.reads_the_card();
        held.map_err(|why| {
            let grid = driver.at.look().grid();
            format!("step {}, {step:?}: {why}\n{grid}", at + 1)
        })?;
    }
    driver
        .nothing_sent()
        .map_err(|why| format!("at the end: {why}"))
}

/// The key that takes the cursor nearer to the way the run can go of that name: an arrow, from
/// another one of them.
fn key_to_the_way(at: &Terminal, name: &str) -> Result<Option<KeyCode>, String> {
    let screen = at.screen()?;
    let ways = screen.ways();
    let place = |is: &dyn Fn(&LeewayRow) -> bool| ways.iter().position(is);
    let there = place(&|way| way.name == name).ok_or_else(|| format!("no way is {name}"))?;
    let on = place(&|way| screen.on == Some(Stop::Way(way.choice)));
    Ok(match on {
        Some(on) if on == there => None,
        Some(on) if on > there => Some(KeyCode::Up),
        Some(_) => Some(KeyCode::Down),
        None => Some(KeyCode::Tab),
    })
}

/// A field a step states. One it leaves out may read anything.
fn stated<T: PartialEq + Debug>(name: &str, seen: T, stated: Option<&T>) -> Outcome {
    match stated {
        Some(stated) if seen != *stated => Err(format!("{name}: the screen has {seen:?}")),
        _ => Ok(()),
    }
}

fn texts(lines: &[TonedLine]) -> Vec<String> {
    lines.iter().map(|line| line.text.clone()).collect()
}

pub(super) struct Driver<'a> {
    script: &'a RunWindowScript,
    pub(super) at: Terminal,
    pub(super) here: Moment,
    /// The case quotes a changed file, so the run has one.
    changed: bool,
    keeps: BTreeMap<SessionId, String>,
    words: SentWords,
    chat: SideChat,
    /// What the app asked for and the daemon has yet to take, while it `sends`.
    effects: VecDeque<Effect>,
    sends: bool,
    /// Reads wait for a step.
    holds: bool,
    waiting: VecDeque<Call>,
    /// The methods of the reads sent while they wait, not yet taken by a step.
    reads: Vec<String>,
    /// The whole window is being read again, which no step states.
    resyncs: bool,
    /// The sessions whose row the case opened.
    listens: BTreeSet<SessionId>,
    /// Not yet taken by a `*_sent` step, oldest first.
    sent: VecDeque<Call>,
    /// The same calls without an answer, oldest first.
    unanswered: VecDeque<Call>,
    waits_for_the_chat: Option<SideChatGetParams>,
    opened: Vec<String>,
    /// The choices of the plan were on the screen.
    reads_choices: bool,
    start_key: Option<String>,
    /// The warnings of the start that opens the window, in a case that starts the run.
    began_with: Option<Vec<String>>,
    /// What went wrong with the keys pressed on the picker since a step looked.
    gave: Outcome,
    /// The last thing the person did leaves them writing.
    writes: bool,
}

impl PressesPicker for Driver<'_> {
    fn give(&mut self, key: KeyEvent) {
        let given = self.key(key);
        if self.gave.is_ok() {
            self.gave = given;
        }
    }

    fn is_writing(&mut self) -> bool {
        self.at.look().cursor.is_some()
    }

    fn seen_picker(&mut self) -> Option<PaintedPicker> {
        self.at.models()
    }

    fn whole_picker(&mut self) -> Option<PaintedPicker> {
        self.at.every_model()
    }
}

impl<'a> Driver<'a> {
    pub(super) fn new(
        script: &'a RunWindowScript,
        case: &ScriptCase,
        size: (u16, u16),
        theme: &TuiTheme,
    ) -> Result<Self, String> {
        let changed = case.steps.iter().any(|step| match step {
            Step::Quote(place) | Step::AskAbout(place) => {
                matches!(place.part, Part::ChangedFile { .. })
            }
            Step::QuoteOffers(offer) => matches!(offer.place().part, Part::ChangedFile { .. }),
            _ => false,
        });
        let here = moment(script, &case.at, changed)?;
        let mut app = TuiApp::with_initial_view(InitialView::Run(here.run.id.clone()));
        app.now = script.now;
        app.connected_role = Some(case.role);
        app.connection.connected = true;
        app.project_config.source = "agent_profiles:\n  builder:\n  reviewer:\n".to_string();
        app.on_resize(size.0, size.1);
        let _ = app.on_focus(true);
        Ok(Self {
            script,
            at: Terminal {
                app,
                size,
                theme: theme.clone(),
            },
            here,
            changed,
            keeps: BTreeMap::new(),
            words: SentWords::default(),
            chat: script.chat("empty")?,
            effects: VecDeque::new(),
            sends: false,
            holds: false,
            waiting: VecDeque::new(),
            reads: Vec::new(),
            resyncs: false,
            listens: BTreeSet::new(),
            sent: VecDeque::new(),
            unanswered: VecDeque::new(),
            waits_for_the_chat: None,
            opened: Vec::new(),
            reads_choices: false,
            start_key: None,
            began_with: None,
            gave: Ok(()),
            writes: false,
        })
    }

    // The daemon.

    /// Hands `effects` to the daemon. What its answers cause waits in line behind them.
    fn send(&mut self, effects: Vec<Effect>) -> Outcome {
        self.effects.extend(effects);
        if std::mem::replace(&mut self.sends, true) {
            return Ok(());
        }
        let mut sent = Ok(());
        let mut taken = 0;
        while let Some(effect) = self.effects.pop_front() {
            taken += 1;
            sent = sent.and_then(|()| self.send_one(effect));
            if taken > MOST_SENT {
                sent = Err(format!("the window asks on and on: {:?}", self.effects));
                self.effects.clear();
            }
        }
        self.sends = false;
        sent?;
        // The runtime drops the waiting connection as soon as the pane waits for nothing.
        let screen = self.at.screen();
        if screen.is_ok_and(|screen| !screen.window.side_chat_is_open()) {
            self.waits_for_the_chat = None;
        }
        Ok(())
    }

    /// Answers what the window reads from the moment the run is at, and keeps what a case states.
    fn send_one(&mut self, effect: Effect) -> Outcome {
        let public = !effect.method().is_internal();
        let Effect::Run { run_id, call } = effect else {
            return Ok(());
        };
        if !public {
            return Err(format!("{call:?} is no call of the public API"));
        }
        if run_id != self.here.run.id {
            return Ok(());
        }
        let call = match call {
            RunCall::Window(call) => *call,
            beside => return self.answer_beside(beside),
        };
        if let Some(method) = read_method(&call) {
            let voice = match &call {
                Call::ReadVoice(params) => !self.listens.contains(&params.session_id),
                _ => false,
            };
            let by_itself = voice || (self.resyncs && method != "run.voice");
            if self.holds && !by_itself {
                self.reads.push(method.to_string());
                self.waiting.push_back(call);
                return Ok(());
            }
            return self.answer(call);
        }
        match call {
            Call::MarkOpened(params) => self.opened.push(params.place),
            Call::ReadChat(params) => {
                same(&params.after.as_ref(), &Some(&self.chat.mark))?;
                self.waits_for_the_chat = Some(params);
            }
            call => {
                self.sent.push_back(call.clone());
                self.unanswered.push_back(call);
            }
        }
        Ok(())
    }

    fn tell(&mut self, news: News) -> Outcome {
        let effects = self.at.app.apply_news(news);
        let sent = self.send(effects);
        let _ = self.at.paint();
        sent
    }

    fn tell_answer(&mut self, call: RunCall, answer: Result<Value, ProtocolError>) -> Outcome {
        self.tell(News::RunAnswered {
            run_id: self.here.run.id.clone(),
            call,
            answer,
        })
    }

    /// Answers a read from the moment the run is at.
    fn answer(&mut self, read: Call) -> Outcome {
        let answer = match &read {
            Call::ReadRun(_) => Ok(value(&self.here.run)),
            Call::ReadThread(_) => Ok(value(self.words.thread(&self.here))),
            Call::ReadDecision(_, params) => self.decision(params),
            Call::ReadModels(_) => Ok(value(&self.here.models)),
            Call::ReadProviders => Ok(json!([])),
            Call::ReadQuotas(_) => Ok(value(&self.script.quotas)),
            Call::ReadVoice(params) => {
                let kept = self.keeps.get(&params.session_id).map(String::as_str);
                let page = params.before.as_deref().or(kept).unwrap_or("nothing");
                Ok(value(self.script.voice(page)?))
            }
            Call::ReadChat(_) => Ok(value(&self.chat)),
            other => return Err(format!("{other:?} is no read")),
        };
        self.tell_answer(read.into(), answer)
    }

    fn decision(&self, asked: &DecisionGetParams) -> Result<Value, ProtocolError> {
        let mut held = self.here.decisions.iter();
        match held.find(|view| view.id == asked.decision_id) {
            Some(view) => Ok(value(view)),
            None => Err(refusal(ErrorCode::NotFound, "It is closed.")),
        }
    }

    /// Answers what the terminal reads beside the thread.
    fn answer_beside(&mut self, call: RunCall) -> Outcome {
        let answer = match &call {
            RunCall::Plan(_) => {
                let plan = plan(self.script, &self.here).ok_or("no plan is there")?;
                let telling = Telling::alone(&plan);
                let around = Around {
                    in_base: &|_| true,
                    planned_by: None,
                };
                let (card, panes) = (telling.card(), telling.panes(around));
                Ok(value(RunPlan {
                    card,
                    panes,
                    plan,
                    base_criteria: Vec::new(),
                    proof_files: BTreeMap::new(),
                }))
            }
            RunCall::Changes(_) => Ok(value(a_change())),
            _ => Err(refusal(ErrorCode::NotFound, "The script has none.")),
        };
        self.tell_answer(call, answer)
    }

    // The keys.

    fn key(&mut self, key: KeyEvent) -> Outcome {
        let outcome = self.at.app.handle_key(key, false);
        self.send(outcome.effects)?;
        let _ = self.at.paint();
        Ok(())
    }

    fn press(&mut self, code: KeyCode) -> Outcome {
        self.key(KeyEvent::plain(code))
    }

    fn press_until(
        &mut self,
        key: KeyCode,
        what: &str,
        there: impl Fn(&RunScreen) -> bool,
    ) -> Outcome {
        for _ in 0..MOST_KEYS {
            if there(self.at.screen()?) {
                return Ok(());
            }
            self.press(key)?;
        }
        Err(format!("{key:?} does not reach {what}"))
    }

    /// Goes to the run's column, with whatever is open beside it as it is.
    fn go_to_the_run(&mut self) -> Outcome {
        self.press_until(KeyCode::Tab, "the run", |screen| {
            screen.keyboard == Keyboard::Run
        })
    }

    /// Goes to where a letter is a key.
    fn go_to_reading(&mut self) -> Outcome {
        self.go_to_the_run()?;
        if self.at.screen()?.field().is_some() {
            self.press(KeyCode::Esc)?;
        }
        Ok(())
    }

    /// Closes what lies over the thread.
    fn go_to_the_thread(&mut self) -> Outcome {
        self.go_to_reading()?;
        self.press_until(KeyCode::Esc, "the thread", |screen| {
            screen.laid.covers.is_none()
        })
    }

    fn go_to_the_chat(&mut self) -> Outcome {
        if self.at.screen()?.keyboard == Keyboard::Chat {
            return Ok(());
        }
        self.go_to_reading()?;
        self.press(KeyCode::Char('a'))
    }

    /// Goes to what `sought` finds in the run's column, whose words are `words`.
    fn walk(&mut self, words: &str, sought: Sought<'_>) -> Outcome {
        self.press_until(KeyCode::Tab, words, |screen| {
            screen.on.as_ref().is_some_and(sought)
        })?;
        self.stands_on(words)
    }

    /// Goes up the side chat to what `sought` finds, whose words are `words`.
    fn walk_the_chat(&mut self, words: &str, sought: Sought<'_>) -> Outcome {
        self.go_to_the_chat()?;
        self.press_until(KeyCode::BackTab, words, |screen| {
            screen.keyboard == Keyboard::Chat && sought(&screen.chat_on)
        })?;
        self.stands_on(words)
    }

    /// The grid paints the cursor on `words`.
    fn stands_on(&mut self, words: &str) -> Outcome {
        let seen = self.at.look();
        let lit = squash(&seen.lit, &seen.theme);
        let sought = squash(words, &seen.theme);
        if lit.contains(&sought) {
            Ok(())
        } else {
            Err(format!(
                "the cursor is on {:?} and not on {words:?}",
                seen.lit
            ))
        }
    }

    /// Makes the field the cursor is in say `text`.
    fn type_whole(&mut self, text: &str) -> Outcome {
        for _ in 0..MOST_KEYS {
            let screen = self.at.screen()?;
            let texts = &screen.texts;
            let held = match screen.field().ok_or("no field takes the letters")? {
                Stop::Text => &texts.text,
                Stop::Amount => &texts.amount,
                Stop::LimitAmount => &texts.limit,
                Stop::Question { .. } => &texts.answer,
                Stop::ChatText => &texts.question,
                other => return Err(format!("{other:?} is no field")),
            };
            if held.is_empty() {
                break;
            }
            self.key(KeyEvent::plain(KeyCode::Backspace))?;
            self.key(ctrl('u'))?;
        }
        for letter in text.chars() {
            match letter {
                '\n' => self.key(ctrl('n'))?,
                letter => self.press(KeyCode::Char(letter))?,
            }
        }
        Ok(())
    }

    /// The key `?` lists `words` under.
    fn key_of(&mut self, words: &str) -> Result<char, String> {
        let listed = self.acts()?;
        let found = listed.iter().find(|(_, listed)| listed == words);
        let (key, _) = found.ok_or_else(|| format!("the list of keys has {listed:?}"))?;
        key.chars()
            .next()
            .ok_or_else(|| "it has no key".to_string())
    }

    /// The acts of the header with their keys, as `?` lists them.
    fn acts(&self) -> Result<Vec<(String, String)>, String> {
        let mut other = self.at.uncovered();
        if other.screen()?.field().is_some() {
            other.press(KeyCode::Esc);
        }
        let mut other = other.taller();
        other.press(KeyCode::Char('?'));
        let seen = other.look();
        // The thread shows on both sides of the list.
        let side = seen.theme.border_set().vertical_left;
        let parts = seen.rows.iter().flat_map(|row| row.split(side));
        let rows = parts.filter_map(|part| {
            let (key, words) = part.trim().split_once("  ")?;
            Some((key.to_string(), words.trim().to_string()))
        });
        Ok(rows
            .filter(|(key, _)| ACTS.contains(&key.as_str()))
            .collect())
    }

    // What a person does.

    /// Opens the ways the run can go with their key, or closes them. The cursor goes with them.
    fn show_the_ways(&mut self, open: bool) -> Outcome {
        self.go_to_the_thread()?;
        if self.at.screen()?.ways().is_empty() == open {
            self.press(KeyCode::Char('o'))?;
        }
        same(&self.at.screen()?.ways().is_empty(), &!open)?;
        let leeway = self.writing()?.leeway.clone();
        let leeway = leeway.ok_or("the box does not say how far the run goes")?;
        let picked = self.at.screen()?.ways().iter().find(|way| way.picked);
        let words = picked.map_or(leeway.line.opens, |way| way.name.clone());
        self.stands_on(&words)
    }

    fn pick_the_way(&mut self, name: &str) -> Outcome {
        for _ in 0..MOST_KEYS {
            let Some(key) = key_to_the_way(&self.at, name)? else {
                break;
            };
            self.press(key)?;
        }
        self.stands_on(name)?;
        self.press(KeyCode::Enter)
    }

    /// Closes the picker of models, which has every key while it is open.
    fn leave_the_picker(&mut self) -> Outcome {
        self.press_until(KeyCode::Esc, "the pill", |screen| screen.models().is_none())
    }

    pub(super) fn take(&mut self, step: &Step) -> Outcome {
        match step {
            Step::BeganWith { warnings } => self.began_with = Some(warnings.clone()),
            Step::Open {} => self.open()?,
            Step::Leave {} => self.leave()?,
            Step::GoTo { decision } => {
                self.go_to_the_thread()?;
                let is = |stop: &Stop| matches!(stop, Stop::Answer(at) if at == decision);
                self.walk("Answer", &is)?;
                self.press(KeyCode::Enter)?;
            }
            Step::WriteTo { to } => {
                self.go_to_the_run()?;
                self.walk("", &|stop| *stop == Stop::Recipient)?;
                self.press(KeyCode::Enter)?;
                self.take_from_the_list(to)?;
            }
            Step::Write { text } => {
                self.go_to_the_run()?;
                if self.at.screen()?.field() != Some(Stop::Text) {
                    self.go_to_reading()?;
                    self.press(KeyCode::Char('m'))?;
                }
                self.type_whole(text)?;
            }
            Step::Quote(place) => self.point_at(place, 'n')?,
            Step::QuoteOffers(offer) => {
                self.stand_on(&offer.place())?;
                let seen = self.at.look();
                if offer.says.is_empty() {
                    same(&seen.keys().contains("Quote"), &false)?;
                }
                seen.says(seen.keys(), &offer.says)?;
            }
            Step::DropQuote {} => {
                self.go_to_the_run()?;
                self.walk("×", &|stop| *stop == Stop::DropQuote)?;
                self.press(KeyCode::Enter)?;
            }
            Step::KeepNote {} => {
                self.go_to_the_run()?;
                self.walk("Keep note", &|stop| *stop == Stop::KeepNote)?;
                self.press(KeyCode::Enter)?;
            }
            Step::OpenNote { place, words } => {
                let at = self.note_at(place, words)?;
                self.walk(place, &|stop| *stop == Stop::OpenNote(at))?;
                self.press(KeyCode::Enter)?;
            }
            Step::RemoveNote { place, words } => {
                let at = self.note_at(place, words)?;
                self.walk("Remove", &|stop| *stop == Stop::RemoveNote(at))?;
                self.press(KeyCode::Enter)?;
            }
            Step::AnswerQuestion {
                question, answer, ..
            } => self.answer_question(question, answer.as_deref())?,
            Step::SetAmount { amount } => self.set_amount(amount)?,
            Step::ShowLeeway { open } => self.show_the_ways(*open)?,
            Step::PickLeeway { option } => self.pick_the_way(option)?,
            Step::Press { button } => {
                self.leave_the_picker()?;
                self.go_to_the_run()?;
                let buttons = &self.writing()?.buttons;
                let held = buttons.iter().find(|shown| shown.label == *button);
                let held = held.ok_or_else(|| format!("the box has {buttons:?}"))?;
                let press = held.press.clone();
                self.walk(button, &|stop| *stop == Stop::Button(press.clone()))?;
                self.press(KeyCode::Enter)?;
            }
            Step::Pick { item } => {
                self.go_to_reading()?;
                let key = self.key_of(item)?;
                self.press(KeyCode::Char(key))?;
            }
            Step::OpenModels {} => {
                self.go_to_the_run()?;
                let buttons = &self.writing()?.buttons;
                let pill = buttons.iter().find_map(|button| button.model.as_ref());
                let label = pill.ok_or("no button has a model")?.label.clone();
                self.walk(&label, &|stop| *stop == Stop::Model)?;
                self.press(KeyCode::Enter)?;
            }
            Step::PickModel { provider, model } => {
                let model = self.at.theme.words(model);
                self.pick(provider, &model)?;
                std::mem::replace(&mut self.gave, Ok(()))?;
            }
            Step::CloseModels {} => {
                same(&self.at.models().is_some(), &true)?;
                self.leave_the_picker()?;
                same(&self.at.screen()?.on, &Some(Stop::Model))?;
            }
            Step::ResumeFromCheckpoint {} => {
                self.go_to_reading()?;
                self.press(KeyCode::Char('u'))?;
            }
            Step::OpenUsage {} => {
                self.go_to_reading()?;
                self.press(KeyCode::Char('$'))?;
                same(&self.at.screen()?.usage_card().is_some(), &true)?;
            }
            Step::CloseUsage {} => {
                self.the_card()?;
                self.press(KeyCode::Esc)?;
            }
            Step::RaiseTheLimit {} => {
                self.card_offers(RAISE_THE_LIMIT, 'g')?;
                self.press(KeyCode::Char('g'))?;
            }
            Step::OpenUsageInTheRecord {} => {
                self.the_card()?;
                self.press(KeyCode::Enter)?;
            }
            Step::TapAmount { amount } => self.tap_amount(amount)?,
            Step::SetLimit { cap, node } => {
                let form = self.confirmation()?.limit.clone();
                let form = form.ok_or("no limit is raised here")?;
                let words = form.caps.iter().find(|(held, _)| held == cap);
                let words = words.ok_or("the list does not have it")?.1;
                self.choose(&Stop::Cap, words)?;
                // A limit of the whole run has no step to choose.
                let form = self.confirmation()?.limit.clone();
                if form.is_some_and(|form| !form.nodes.is_empty()) {
                    self.choose(&Stop::Node, &step_words(node.as_ref()))?;
                }
            }
            Step::Accept { on } => {
                let screen = self.at.screen()?;
                let asks = screen
                    .confirmation()
                    .and_then(|open| open.acknowledge.as_ref());
                if asks.is_some_and(|asks| asks.accepted != *on) {
                    self.press(KeyCode::Char(' '))?;
                }
            }
            Step::Confirm {} => self.confirm()?,
            Step::Back {} => {
                if self.at.screen()?.confirmation().is_some() {
                    self.press(KeyCode::Esc)?;
                }
            }
            Step::ReadAgain {} => {
                // A case also has the person want it where nothing offers it.
                if self.confirmation()?.reads_again {
                    self.walk(yunta_render::run_window::READ_AGAIN, &|stop| {
                        *stop == Stop::ReadAgain
                    })?;
                    self.press(KeyCode::Enter)?;
                }
            }
            Step::SendAgain { text } => {
                let ticket = self.message(text)?;
                self.go_to_the_thread()?;
                self.walk("Send again", &|stop| *stop == Stop::SendAgain(ticket))?;
                self.press(KeyCode::Enter)?;
            }
            Step::TakeBack { text } => {
                let ticket = self.message(text)?;
                self.go_to_the_thread()?;
                self.walk("Edit", &|stop| *stop == Stop::TakeBack(ticket))?;
                self.press(KeyCode::Enter)?;
            }
            Step::OpenPlace { part } => self.open_place(part)?,
            Step::OpenRow { session } => {
                let row = self.row_of(session)?;
                if self.is_open(&row)? {
                    self.press(KeyCode::Enter)?;
                }
                self.listens.insert(session.clone());
                self.press(KeyCode::Enter)?;
                same(&self.is_open(&row)?, &true)?;
            }
            Step::CloseRow { session } => {
                let row = self.row_of(session)?;
                self.press(KeyCode::Enter)?;
                same(&self.is_open(&row)?, &false)?;
            }
            Step::ReadFurtherBack { session } => {
                self.go_to_the_thread()?;
                let is = |stop: &Stop| matches!(stop, Stop::FurtherBack(of) if of == session);
                self.walk("Show what it said before", &is)?;
                self.press(KeyCode::Enter)?;
            }
            Step::OpenChat {} => self.go_to_the_chat()?,
            Step::CloseChat {} => {
                self.go_to_the_chat()?;
                self.press(KeyCode::Esc)?;
            }
            Step::WriteInChat { text } => {
                self.go_to_the_chat()?;
                self.type_whole(text)?;
            }
            Step::AskAbout(place) => self.point_at(place, 'a')?,
            Step::Ask {} => {
                self.walk_the_chat("", &|stop| *stop == Stop::ChatText)?;
                self.press(KeyCode::Enter)?;
            }
            Step::Suggest { question } => {
                let suggested = self.at.screen()?.window.chat_box().suggestions;
                let at = suggested.iter().position(|held| held == question);
                let at = at.ok_or_else(|| format!("it suggests {suggested:?}"))?;
                self.walk_the_chat(question, &|stop| *stop == Stop::Suggestion(at))?;
                self.press(KeyCode::Enter)?;
            }
            Step::StopChat {} => {
                self.walk_the_chat("Stop", &|stop| *stop == Stop::EndAnswer)?;
                self.press(KeyCode::Enter)?;
            }
            Step::AskAgain { question } => {
                let id = self.exchange(|it| it.asks_again && it.question == *question)?;
                self.walk_the_chat("Ask again", &|stop| *stop == Stop::AskAgain(id))?;
                self.press(KeyCode::Enter)?;
            }
            Step::UseDraft { question } => {
                let id = self.exchange(|it| it.draft.is_some() && it.question == *question)?;
                self.walk_the_chat("", &|stop| *stop == Stop::UseDraft(id))?;
                self.press(KeyCode::Enter)?;
            }
            Step::Wait { ms } => self.wait(*ms)?,
            answered => return self.daemon(answered),
        }
        self.writes = matches!(
            step,
            Step::WriteTo { .. } | Step::Quote(_) | Step::UseDraft { .. }
        );
        Ok(())
    }

    fn open(&mut self) -> Outcome {
        if let Some(warnings) = self.began_with.take() {
            self.at.app.screen = ScreenId::NewRun;
            self.tell(News::RunStarted {
                screen: NewRunId::Project(None),
                run: self.here.run.clone(),
                warnings,
            })?;
            return same(&self.at.app.screen, &ScreenId::Run);
        }
        if self.at.app.screen == ScreenId::Runs && !self.at.app.runs.is_empty() {
            return self.press(KeyCode::Enter);
        }
        if self.at.app.screen == ScreenId::Run {
            let mut effects = self.at.app.on_focus(false);
            effects.extend(self.at.app.on_focus(true));
            return self.send(effects);
        }
        let effects = self.at.app.bootstrap();
        self.send(effects)?;
        let _ = self.at.paint();
        same(&self.at.app.screen, &ScreenId::Run)
    }

    fn leave(&mut self) -> Outcome {
        for _ in 0..MOST_KEYS {
            if self.at.app.screen != ScreenId::Run {
                return Ok(());
            }
            self.press(KeyCode::Esc)?;
        }
        Err("Esc does not leave the run".to_string())
    }

    fn wait(&mut self, ms: i64) -> Outcome {
        let until = self.at.app.now.saturating_add_millis(ms);
        while self.at.app.now < until {
            let left = self
                .at
                .app
                .next_tick()
                .ok_or("the window waits for no clock")?;
            let left = i64::try_from(left.as_millis()).unwrap_or(1).max(1);
            let next: Timestamp = self.at.app.now.saturating_add_millis(left);
            self.at.app.now = next.min(until);
            let effects = self.at.app.tick();
            self.send(effects)?;
            let _ = self.at.paint();
        }
        Ok(())
    }

    fn writing(&self) -> Result<&Writing, String> {
        let screen = self.at.screen()?;
        let writing = screen.writing();
        writing.ok_or_else(|| format!("the screen has {:?}", screen.desk))
    }

    fn confirmation(&self) -> Result<&Confirmation, String> {
        let screen = self.at.screen()?;
        let open = screen.confirmation();
        open.ok_or_else(|| format!("the screen has {:?}", screen.desk))
    }

    /// Takes the row that reads `label` in the open list.
    fn take_from_the_list(&mut self, label: &str) -> Outcome {
        let picking = self.at.screen()?.picking.clone();
        let picking = picking.ok_or("no list is open")?;
        let at = picking.rows.iter().position(|row| row == label);
        let at = at.ok_or_else(|| format!("the list has {:?}", picking.rows))?;
        let key = if at < picking.at {
            KeyCode::Up
        } else {
            KeyCode::Down
        };
        self.press_until(key, label, |screen| {
            screen
                .picking
                .as_ref()
                .is_some_and(|picking| picking.at == at)
        })?;
        self.stands_on(label)?;
        self.press(KeyCode::Enter)
    }

    fn choose(&mut self, field: &Stop, label: &str) -> Outcome {
        self.walk("", &|stop| stop == field)?;
        self.press(KeyCode::Enter)?;
        self.take_from_the_list(label)
    }

    fn note_at(&mut self, place: &str, words: &str) -> Result<usize, String> {
        self.go_to_the_run()?;
        let mut notes = self.writing()?.notes.iter();
        let at = notes.position(|note| note.place == place && note.words == words);
        at.ok_or_else(|| format!("the box has {notes:?}"))
    }

    fn message(&self, text: &str) -> Result<Ticket, String> {
        let shown: Vec<OutgoingMessage> = self.at.screen()?.window.outgoing();
        let found = shown.iter().find(|message| message.text == text);
        found
            .map(|message| message.ticket)
            .ok_or_else(|| format!("the screen has {shown:?}"))
    }

    fn exchange(&self, is: impl Fn(&ExchangeView) -> bool) -> Result<u64, String> {
        let rows = self.at.screen()?.window.side_chat();
        let mut exchanges = rows.iter().filter_map(|row| match row {
            ChatRow::Exchange(exchange) => Some(exchange),
            ChatRow::Moment(_) => None,
        });
        let found = exchanges.find(|exchange| is(exchange));
        found
            .and_then(|exchange| exchange.id)
            .ok_or_else(|| format!("the side chat has {rows:?}"))
    }

    /// Puts the cursor on the row of the step `session` works at.
    fn row_of(&mut self, session: &SessionId) -> Result<String, String> {
        self.go_to_the_thread()?;
        let entries = self.at.screen()?.entries();
        let mut steps = entries.iter().filter_map(|entry| match &entry.body {
            ThreadEntryBody::Step {
                sessions, label, ..
            } if sessions.contains(session) => Some((entry.id.clone(), label.clone())),
            _ => None,
        });
        let (row, label) = steps.next().ok_or("no step has the session")?;
        self.walk(&label, &|stop| *stop == Stop::Row(row.clone()))?;
        Ok(row)
    }

    fn is_open(&self, row: &str) -> Result<bool, String> {
        let screen = self.at.screen()?;
        screen.is_row_open(row).ok_or("the row is gone".to_string())
    }

    fn open_place(&mut self, part: &Part) -> Outcome {
        if self.at.screen()?.confirmation().is_some() {
            self.walk_to_the_unopened(part)?;
            self.press(KeyCode::Enter)?;
            return self.press(KeyCode::Esc);
        }
        self.go_to_the_thread()?;
        match part {
            Part::Choice { id } => {
                self.walk_to_the_choice(id)?;
                self.wait(1)
            }
            part => {
                self.walk_to_the_card(part)?;
                self.press(KeyCode::Enter)?;
                self.press(KeyCode::Esc)
            }
        }
    }

    /// Goes to `part` among the places the confirmation says nobody opened.
    fn walk_to_the_unopened(&mut self, part: &Part) -> Outcome {
        let place = match part {
            Part::Step { step } => format!("step:{step}"),
            Part::ChangedFile { path } => format!("file:{path}"),
            _ => String::new(),
        };
        self.walk(
            "",
            &|stop| matches!(stop, Stop::Place(held) if *held == place),
        )
    }

    /// Whoever has the choices of a plan in front of them on its card has read them.
    fn reads_the_card(&mut self) {
        let seen = self.at.look();
        self.reads_choices |= seen.says(&seen.thread(), CHOICES).is_ok();
    }

    fn walk_to_the_choice(&mut self, id: &TaskId) -> Outcome {
        let is = |stop: &Stop| match stop {
            Stop::PlanPlace { place, .. } => place.part == Part::Choice { id: id.clone() },
            _ => false,
        };
        self.walk("", &is)
    }

    fn walk_to_the_card(&mut self, part: &Part) -> Outcome {
        let is = |stop: &Stop| match (stop, part) {
            (Stop::PlanPlace { place, .. }, part) => place.part == *part,
            (Stop::File { path, .. }, Part::ChangedFile { path: sought }) => path == sought,
            _ => false,
        };
        self.walk("", &is)
    }

    /// Goes to `place` and presses `key` on it.
    fn point_at(&mut self, place: &ScriptPlace, key: char) -> Outcome {
        self.stand_on(place)?;
        self.press(KeyCode::Char(key))
    }

    /// Goes to `place` in the evidence, or to a choice on its card. A confirmation leads to the
    /// places nobody opened and to no other, so there it stays.
    fn stand_on(&mut self, place: &ScriptPlace) -> Outcome {
        if let Some(open) = self.at.screen()?.confirmation() {
            if open.acknowledge.is_none() {
                return Ok(());
            }
            self.walk_to_the_unopened(&place.part)?;
            return self.open_at(place);
        }
        self.go_to_the_thread()?;
        if let Part::Choice { id } = &place.part {
            self.walk_to_the_choice(id)?;
            return self.stands_on(&place.words);
        }
        self.walk_to_the_card(&place.part)?;
        self.open_at(place)
    }

    /// Opens what the cursor is on and goes to `place` in it.
    fn open_at(&mut self, place: &ScriptPlace) -> Outcome {
        self.press(KeyCode::Enter)?;
        let is_there = |screen: &RunScreen| {
            let mark = screen.item().and_then(|item| item.mark.as_ref());
            mark.is_some_and(|mark| {
                let line = place.passage.map(|passage| passage.start);
                mark.part == place.part && mark.line == line && mark.removed == place.removed
            })
        };
        self.press_until(KeyCode::Down, "the place", is_there)?;
        let words = self.at.screen()?.item().and_then(|item| item.mark.clone());
        same(&words.map(|mark| mark.words).as_ref(), &Some(&place.words))
    }

    fn answer_question(&mut self, id: &str, answer: Option<&str>) -> Outcome {
        self.go_to_the_run()?;
        let is = |stop: &Stop| match stop {
            Stop::Question { question, .. } => question == id,
            // A choice is taken back on the one that is chosen.
            Stop::Value {
                question,
                value,
                chosen,
                ..
            } => question == id && answer.map_or(*chosen, |answer| answer == value),
            _ => false,
        };
        self.walk("", &is)?;
        let writes = matches!(self.at.screen()?.on, Some(Stop::Question { .. }));
        self.press(KeyCode::Enter)?;
        if writes {
            self.type_whole(answer.unwrap_or_default())?;
            self.press(KeyCode::Enter)?;
        }
        Ok(())
    }

    // The usage of the run.

    fn the_card(&self) -> Result<UsageCard, String> {
        let card = self.at.screen()?.usage_card();
        card.ok_or_else(|| "the card is closed".to_string())
    }

    /// The last row of the card names `key` for what `words` does, and so does the row of keys.
    fn card_offers(&self, words: &str, key: char) -> Outcome {
        self.the_card()?;
        let seen = self.at.clone().look();
        let named = format!("{key} {words}");
        seen.says(&seen.grid(), &named)?;
        seen.says(seen.keys(), &named)
    }

    /// The field of the amount, in the box or in what is confirmed.
    fn amount_field(&self) -> Result<Stop, String> {
        Ok(if self.at.screen()?.confirmation().is_some() {
            Stop::LimitAmount
        } else {
            Stop::Amount
        })
    }

    /// Moves through the amounts with the arrows until the field holds `amount`.
    fn tap_amount(&mut self, amount: &str) -> Outcome {
        self.go_to_the_run()?;
        let field = self.amount_field()?;
        self.walk("", &|stop| *stop == field)?;
        let choices = self.at.screen()?.amounts().to_vec();
        let place = |is: &dyn Fn(&AmountChoice) -> bool| choices.iter().position(is);
        let sought = place(&|choice| choice.amount == amount);
        let sought = sought.ok_or_else(|| format!("the field offers {choices:?}"))?;
        // An amount a person wrote is none of them, and the arrow for more goes to the first.
        let key = match place(&|choice| choice.chosen) {
            Some(at) if at > sought => KeyCode::Down,
            _ => KeyCode::Up,
        };
        self.press_until(key, amount, |screen| {
            let mut chosen = screen.amounts().iter().filter(|choice| choice.chosen);
            chosen.any(|choice| choice.amount == amount)
        })
    }

    fn set_amount(&mut self, amount: &str) -> Outcome {
        self.go_to_the_run()?;
        let field = self.amount_field()?;
        if self.at.screen()?.field().as_ref() != Some(&field) {
            self.walk("", &|stop| *stop == field).or_else(|why| {
                match self.at.screen()?.field() {
                    // The amount of a limit is written as soon as the cursor is there.
                    Some(_) => Ok(()),
                    None => Err(why),
                }
            })?;
        }
        if self.at.screen()?.field().is_none() {
            self.press(KeyCode::Enter)?;
        }
        self.type_whole(amount)?;
        self.press(KeyCode::Enter)
    }

    /// Presses what signs the confirmation, once it was read to its end.
    fn confirm(&mut self) -> Outcome {
        self.go_to_the_run()?;
        if self.at.screen()?.confirmation().is_none() {
            return Err("nothing asks to be confirmed".to_string());
        }
        self.press_until(KeyCode::Tab, "what signs", |screen| {
            matches!(screen.on, Some(Stop::Confirm | Stop::ReadAgain))
        })?;
        if self.at.screen()?.on == Some(Stop::ReadAgain) {
            // The run moved, so what signs is not there to press.
            return Ok(());
        }
        for _ in 0..MOST_KEYS {
            let reads = squash("Enter Read on", &self.at.theme);
            if !squash(self.at.look().keys(), &self.at.theme).contains(&reads) {
                break;
            }
            self.press(KeyCode::Enter)?;
        }
        self.press(KeyCode::Enter)
    }

    // What the daemon answers.

    fn moves(&mut self, to: &str) -> Outcome {
        self.here = moment(self.script, to, self.changed)?;
        Ok(())
    }

    fn daemon(&mut self, step: &Step) -> Outcome {
        self.writes = false;
        match step {
            Step::RunMoves { to } => {
                self.moves(to)?;
                self.tell(News::RunUpdated(self.here.run.clone()))
            }
            Step::LateAnswer { of } => {
                let late = moment(self.script, of, self.changed)?;
                let this_run = RunIdParams {
                    run_id: late.run.id.clone(),
                };
                let run = Call::ReadRun(this_run.clone());
                self.tell_answer(run.into(), Ok(value(&late.run)))?;
                let thread = Call::ReadThread(this_run);
                self.tell_answer(thread.into(), Ok(value(&late.thread)))
            }
            Step::HoldReads {} => {
                self.holds = true;
                Ok(())
            }
            Step::AnswerReads { as_at } => {
                let now = self.here.clone();
                if let Some(then) = as_at {
                    self.moves(then)?;
                }
                for read in std::mem::take(&mut self.waiting) {
                    self.answer(read)?;
                }
                self.here = now;
                Ok(())
            }
            Step::FailReads { fix } => {
                for read in std::mem::take(&mut self.waiting) {
                    self.tell_answer(read.into(), Err(refusal(ErrorCode::Unavailable, fix)))?;
                }
                Ok(())
            }
            Step::Link { state, reason } => self.link(*state, reason),
            Step::WordsWouldGo(words) => {
                let read = self.next(|call| matches!(call, Call::ReadDecision(..)))?;
                let Call::ReadDecision(_, params) = &read else {
                    return Err("no read of the words waits".to_string());
                };
                let view = self.here.read_with_words(&params.decision_id, words)?;
                self.tell_answer(read.into(), Ok(value(view)))
            }
            Step::GrantWouldDo { preview } => {
                let call = self.next(|call| matches!(call, Call::PreviewGrant(..)))?;
                let preview = self.script.preview(preview)?;
                self.tell_answer(call.into(), Ok(value(preview)))
            }
            Step::AcceptMessage {} => {
                let call = self.next(|call| matches!(call, Call::Steer(..)))?;
                self.tell_answer(call.into(), Ok(json!({})))
            }
            Step::NoteKept { to } => {
                let call = self.next(|call| matches!(call, Call::KeepNote(..)))?;
                let Call::KeepNote(_, params) = &call else {
                    return Err("no note waits".to_string());
                };
                self.moves(to)?;
                let view = value(self.here.decision(&params.decision_id)?);
                self.tell_answer(call.into(), Ok(view))
            }
            Step::Refuse { code, fix } => {
                let call = self.next(|call| !matches!(call, Call::Ask(_) | Call::StopChat(_)))?;
                self.tell_answer(call.into(), Err(refusal(*code, fix)))
            }
            Step::Answered {
                to,
                granted,
                picked,
                warnings,
            } => {
                let call = self.next(|call| matches!(call, Call::Resolve(..)))?;
                self.moves(to)?;
                let result = DecisionResolveResult {
                    run: self.here.run.clone(),
                    rebound: Vec::new(),
                    granted: granted.clone(),
                    picked: picked.clone(),
                    warnings: warnings.clone(),
                };
                self.tell_answer(call.into(), Ok(value(result)))
            }
            Step::Resumed {
                to,
                model,
                warnings,
            } => {
                let call = self.next(|call| matches!(call, Call::Resume(_)))?;
                self.moves(to)?;
                let result = RunResumeResult {
                    run: self.here.run.clone(),
                    model: model.clone(),
                    warnings: warnings.clone(),
                };
                self.tell_answer(call.into(), Ok(value(result)))
            }
            Step::Acted { to } => {
                let call = self
                    .next(|call| matches!(call, Call::Stop(_) | Call::Close(_) | Call::Sync(_)))?;
                self.moves(to)?;
                let run = value(&self.here.run);
                self.tell_answer(call.into(), Ok(run))
            }
            Step::Granted { to, granted } => {
                let call = self.next(|call| matches!(call, Call::Grant(_)))?;
                self.moves(to)?;
                let result = RunGrantResult {
                    run: self.here.run.clone(),
                    granted: granted.clone(),
                };
                self.tell_answer(call.into(), Ok(value(result)))
            }
            Step::Interrupted {} => {
                let call = self.next(|call| matches!(call, Call::Interrupt(_)))?;
                self.tell_answer(call.into(), Ok(json!({})))
            }
            Step::Deleted {} => {
                let call = self.next(|call| matches!(call, Call::Delete(_)))?;
                self.tell_answer(call.into(), Ok(json!({})))
            }
            Step::Started { run, warnings } => {
                let call = self.next(|call| matches!(call, Call::Start(_)))?;
                let started = RunStartResult {
                    run: RunView {
                        id: run.clone(),
                        revision: 1,
                        ..self.here.run.clone()
                    },
                    warnings: warnings.clone(),
                };
                self.tell_answer(call.into(), Ok(value(started)))
            }
            Step::Keeps { session, voice } => {
                self.keeps.insert(session.clone(), voice.clone());
                Ok(())
            }
            Step::Hears { frames } => {
                for frame in frames {
                    self.tell(News::VoiceReceived(frame.clone()))?;
                }
                Ok(())
            }
            Step::Lags {} => {
                self.resyncs = true;
                let resynced = [true, false].map(|resyncing| {
                    self.tell(News::ConnectionChanged {
                        connected: true,
                        resyncing,
                        detail: None,
                    })
                });
                self.resyncs = false;
                resynced.into_iter().collect()
            }
            Step::ChatIs { chat } => {
                self.chat = self.script.chat(chat)?;
                let waits = self.waits_for_the_chat.take().map(Call::ReadChat);
                let asks = |call: &Call| matches!(call, Call::Ask(_));
                let asked = self.next(asks);
                let stopped = self.next(|call| matches!(call, Call::StopChat(_)));
                self.unanswered
                    .retain(|call| !matches!(call, Call::Ask(_) | Call::StopChat(_)));
                // Somebody else may ask in the same chat, from another window.
                let read = || {
                    Call::ReadChat(SideChatGetParams {
                        run_id: self.here.run.id.clone(),
                        after: None,
                    })
                };
                let call = asked.or(stopped).ok().or(waits).unwrap_or_else(read);
                let chat = value(&self.chat);
                self.tell_answer(call.into(), Ok(chat))
            }
            Step::ChatRefuses { code, fix } => {
                let call = self.next(|call| matches!(call, Call::Ask(_)))?;
                self.tell_answer(call.into(), Err(refusal(*code, fix)))
            }
            observed => self.observe(observed),
        }
    }

    fn link(&mut self, state: ScriptLink, reason: &str) -> Outcome {
        if state != ScriptLink::Online {
            // Whatever was on its way has no answer.
            self.unanswered.clear();
            self.waiting.clear();
            self.waits_for_the_chat = None;
        }
        self.tell(News::DaemonStatus(daemon(
            (state == ScriptLink::Maintenance).then(|| reason.to_string()),
        )))?;
        self.tell(News::ConnectionChanged {
            connected: state != ScriptLink::Offline,
            resyncing: state == ScriptLink::Resyncing,
            detail: None,
        })
    }

    /// Takes the oldest request without an answer that `is` one.
    fn next(&mut self, is: impl Fn(&Call) -> bool) -> Result<Call, String> {
        let at = self.unanswered.iter().position(is);
        at.and_then(|at| self.unanswered.remove(at))
            .ok_or_else(|| "no request waits for it".to_string())
    }

    // What the screen sent.

    /// The oldest request no step took.
    fn taken(&mut self) -> Result<Call, String> {
        let taken = self.sent.pop_front();
        taken.ok_or_else(|| "the screen sent nothing".to_string())
    }

    /// The request a chain of previews ends in. Every key of an amount asks, and so does the limit
    /// before the step it belongs to, and each one takes the place of the one before it.
    fn last_preview(&mut self) -> Result<Call, String> {
        let mut last = self.taken()?;
        while matches!(self.sent.front(), Some(Call::PreviewGrant(..))) {
            let before = std::mem::replace(&mut last, self.taken()?);
            self.unanswered.retain(|call| *call != before);
        }
        Ok(last)
    }

    fn nothing_sent(&self) -> Outcome {
        same(&self.sent, &VecDeque::new())
    }

    fn observe(&mut self, step: &Step) -> Outcome {
        let took = |call: &Call| Err(format!("the screen sent {call:?}"));
        match step {
            Step::ReadsSent { methods } => {
                let mut sent = std::mem::take(&mut self.reads);
                let mut stated = methods.clone();
                sent.sort();
                stated.sort();
                same(&sent, &stated)
            }
            Step::WordsRead { text, notes } => match self.taken()? {
                Call::ReadDecision(_, params) => {
                    same(&(&params.text, &params.notes), &(text, notes))
                }
                call => took(&call),
            },
            Step::GrantRead { cap, node, text } => match self.last_preview()? {
                Call::PreviewGrant(_, params) => same(
                    &(params.cap, &params.node, &params.text),
                    &(*cap, node, text),
                ),
                call => took(&call),
            },
            Step::MessageSent {
                session,
                text,
                again,
            } => match self.taken()? {
                Call::Steer(_, params) => {
                    same(
                        &(params.session_id.as_ref(), params.message.as_ref()),
                        &(Some(session), Some(text)),
                    )?;
                    let key = params.idempotency_key.ok_or("it has no key")?;
                    same(&self.words.went(text, &key, &self.here), again)
                }
                call => took(&call),
            },
            Step::NoteSent {
                part,
                passage,
                text,
            } => match self.taken()? {
                Call::KeepNote(_, params) => same(
                    &(&params.part, &params.passage, &params.text),
                    &(part, passage, text),
                ),
                call => took(&call),
            },
            Step::AnswerSent(answer) => match self.taken()? {
                Call::Resolve(
                    _,
                    DecisionSubmission {
                        answer: params,
                        return_after_commit: true,
                        supports_criterion_scopes: true,
                    },
                ) => same(
                    &SentAnswer {
                        decision: params.decision_id,
                        option: params.option.to_string(),
                        text: params.text,
                        notes: params.notes,
                        answers: params.answers,
                        model: params.model,
                        outside_plan: params.outside_plan,
                        revision: params.expected_revision.unwrap_or_default(),
                    },
                    answer,
                ),
                call => took(&call),
            },
            Step::InterruptSent { session, text } => match self.taken()? {
                Call::Interrupt(params) => {
                    same(
                        &(params.session_id.as_ref(), &params.message),
                        &(Some(session), text),
                    )?;
                    same(&params.idempotency_key.is_some(), &text.is_some())?;
                    if let (Some(text), Some(key)) = (text, params.idempotency_key) {
                        self.words.went(text, &key, &self.here);
                    }
                    Ok(())
                }
                call => took(&call),
            },
            Step::ActSent {
                method,
                model,
                force,
            } => {
                let (sent, with, forced) = match self.taken()? {
                    Call::Stop(_) => ("run.stop", None, false),
                    Call::Close(_) => ("run.close", None, false),
                    Call::Sync(RunSyncParams {
                        return_after_commit: true,
                        ..
                    }) => ("run.sync", None, false),
                    Call::Resume(ResumeSubmission {
                        resume,
                        return_after_commit: true,
                    }) => ("run.resume", resume.model, false),
                    Call::Delete(params) => ("run.delete", None, params.force),
                    call => return took(&call),
                };
                same(&(sent, &with, forced), &(method.as_str(), model, *force))
            }
            Step::GrantSent { cap, amount, node } => match self.taken()? {
                Call::Grant(params) => same(
                    &(params.cap, &params.amount, &params.node),
                    &(*cap, amount, node),
                ),
                call => took(&call),
            },
            Step::StartSent { request, again } => match self.taken()? {
                Call::Start(params) => {
                    let run = params.run;
                    same(
                        &(params.follows.as_ref(), params.return_after_commit),
                        &(Some(&self.here.run.id), true),
                    )?;
                    same(
                        &(run.request.as_ref(), &run.workflow, &run.project),
                        &(
                            Some(request),
                            &self.here.run.workflow,
                            &self.here.run.project,
                        ),
                    )?;
                    same(&run.idempotency_key.is_some(), &true)?;
                    let same_key = run.idempotency_key == self.start_key;
                    self.start_key = run.idempotency_key;
                    same(&same_key, again)
                }
                call => took(&call),
            },
            Step::QuestionSent { question, about } => match self.taken()? {
                Call::Ask(params) => {
                    let label = params.about.map(|about| about.label);
                    same(&(&params.question, &label), &(question, about))
                }
                call => took(&call),
            },
            Step::StopChatSent {} => match self.taken()? {
                Call::StopChat(_) => Ok(()),
                call => took(&call),
            },
            Step::NothingSent {} => self.nothing_sent(),
            Step::ChatWaits { waits } => same(&self.waits_for_the_chat.is_some(), waits),
            Step::MarkedOpened { places } => {
                let mut opened = self.opened.clone();
                let mut stated = places.clone();
                if self.reads_choices && !stated.iter().any(|place| place == CHOICES_PLACE) {
                    opened.retain(|place| place != CHOICES_PLACE);
                }
                opened.sort();
                stated.sort();
                same(&opened, &stated)
            }
            Step::FocusOn { at } => self.focus_on(*at),
            Step::ScreenOpens { opens } => self.screen_opens(opens),
            shown => self.shows(shown),
        }
    }

    fn focus_on(&mut self, at: ShownFocus) -> Outcome {
        let writes = |at: &mut Terminal, field: &Stop| -> Outcome {
            let cursor = at.look().cursor;
            let there = at.screen()?.field().as_ref() == Some(field) && cursor.is_some();
            let on = at.screen()?.on.clone();
            there
                .then_some(())
                .ok_or_else(|| format!("the keys are on {on:?}"))
        };
        match at {
            ShownFocus::ChatText => writes(&mut self.at, &Stop::ChatText),
            ShownFocus::Confirmation => {
                let screen = self.at.screen()?;
                same(
                    &(screen.keyboard, screen.confirmation().is_some()),
                    &(Keyboard::Run, true),
                )
            }
            ShownFocus::Text if self.writes => writes(&mut self.at, &Stop::Text),
            ShownFocus::Text => {
                let mut other = self.at.clone();
                if other.screen()?.field() != Some(Stop::Text) {
                    other.press(KeyCode::Char('m'));
                }
                writes(&mut other, &Stop::Text)
            }
        }
    }

    fn screen_opens(&mut self, opens: &ShownOpens) -> Outcome {
        match opens {
            ShownOpens::Run { id: run, warnings } => {
                same(&self.at.app.screen, &ScreenId::Run)?;
                same(&&self.at.screen()?.id, &run)?;
                // Its box waits for the run to be read, and what it says of its start with it.
                let mut started = self.here.clone();
                started.run.id = run.clone();
                let of = RunIdParams {
                    run_id: run.clone(),
                };
                for (call, answer) in [
                    (Call::ReadRun(of.clone()), value(&started.run)),
                    (Call::ReadThread(of), value(&started.thread)),
                ] {
                    self.at.app.apply_news(News::RunAnswered {
                        run_id: run.clone(),
                        call: call.into(),
                        answer: Ok(answer),
                    });
                }
                let seen = self.at.look();
                seen.says_each(&seen.the_box(), warnings.iter().cloned())?;
                let strip = seen.rows.first().map(String::as_str).unwrap_or_default();
                seen.says(strip, &format!("yunta / Runs / {}", run.short_id()))?;
                // Back to the run of the case, which is the one the person came from.
                self.press(KeyCode::Esc)?;
                same(&self.at.screen()?.id, &self.here.run.id)
            }
            ShownOpens::NewRun(request) => {
                same(&self.at.app.screen, &ScreenId::NewRun)?;
                let seen = self.at.look();
                seen.says(&seen.grid(), request)
            }
            ShownOpens::Runs => same(&self.at.app.screen, &ScreenId::Runs),
            ShownOpens::Usage => {
                let open = self.at.screen()?.evidence.as_ref();
                let about = open.map(|open| open.about.clone());
                same(&about, &Some(About::Record(Section::Usage)))?;
                let seen = self.at.look();
                seen.says(&seen.thread(), "Usage")
            }
        }
    }

    // What the screen shows.

    /// What holds of every frame: the parts are there, and none has less than it needs.
    fn stands(&mut self) -> Outcome {
        if self.at.app.screen != ScreenId::Run {
            return Ok(());
        }
        let seen = self.at.look();
        let (cells, rows) = self.at.size;
        same(&seen.rows.len(), &usize::from(rows))?;
        let widths = seen
            .rows
            .iter()
            .map(|row| crate::geometry::display_width(row));
        let widest = widths.max().unwrap_or_default();
        if widest > usize::from(cells) {
            return Err(format!("a row has {widest} cells"));
        }
        if seen.keys().trim().is_empty() {
            return Err("no key is named".to_string());
        }
        let screen = self.at.screen()?;
        let covered = screen.laid.covers == Some(screen.keyboard);
        let frame = seen.frame().filter(|_| !covered);
        if let Some(frame) = frame {
            let thread = frame.start - seen.line - 1;
            if thread < usize::from(super::super::THREAD_ROWS) {
                return Err(format!("the thread has {thread} rows"));
            }
        }
        Ok(())
    }

    fn shows(&self, step: &Step) -> Outcome {
        match step {
            Step::HeaderShows(shown) => self.header_shows(shown),
            Step::MeterShows(shown) => {
                let header = self.at.screen()?.header().ok_or("no header shows")?;
                let meter = header.meter.ok_or("the header has no meter")?;
                meter_is(&meter, shown)?;
                let (here, _) = self.at.the_run();
                here.says(&here.header(), &amount_says(&meter))
            }
            Step::NoMeter {} => {
                let header = self.at.screen()?.header().ok_or("no header shows")?;
                same(&header.meter, &None)?;
                // Nothing opens where there is nothing to say.
                let mut other = self.at.uncovered();
                other.press(KeyCode::Esc);
                other.press(KeyCode::Char('$'));
                let shown = other.app.run_screens.shown();
                same(&shown.is_some_and(|it| it.usage_card().is_some()), &false)
            }
            Step::UsageCardShows(shown) => self.usage_card_shows(shown),
            Step::NoUsageCard {} => same(&self.at.screen()?.usage_card(), &None),
            Step::StepAmount { entry, says, level } => self.step_amount(entry, says, *level),
            Step::BoxShows(shown) => self.box_shows(shown),
            Step::ModelsOpen { open } => {
                let holds = self.at.screen()?.models().is_some();
                same(&(holds, self.at.models().is_some()), &(*open, *open))
            }
            Step::NoBox { words } => {
                match &self.at.screen()?.desk {
                    WritingBox::Reading => same(&"", &words.as_str())?,
                    WritingBox::ReadOnly(said) => same(said, &words.as_str())?,
                    other => return Err(format!("the screen has {other:?}")),
                }
                let (here, _) = self.at.the_run();
                here.says(&here.over_the_keys(), words)
                    .or_else(|_| here.says(&here.thread(), words))
            }
            Step::ConfirmationShows(shown) => self.confirmation_shows(shown),
            Step::WaitingShows { decisions } => {
                let waiting = self.at.screen()?.window.waiting().into_iter();
                let rows = waiting.map(|row| ShownWaiting {
                    question: row.question,
                    detail: row.detail,
                    caution: row.caution.unwrap_or_default(),
                    answerable: row.answerable,
                });
                same(&rows.collect(), decisions)?;
                let (_, whole) = self.at.the_run();
                let [starts, ends] = whole.theme.button_frame();
                let button = [starts, "Answer", ends].concat();
                let rows = decisions.iter().flat_map(|row| {
                    let answer = if row.answerable { button.as_str() } else { "" };
                    [&row.question, &row.detail, &row.caution, answer]
                });
                whole.says_in_order(&whole.thread(), rows)?;
                let answers = decisions.iter().filter(|row| row.answerable).count();
                same(&whole.thread().matches(&button).count(), &answers)
            }
            Step::QuestionsShow {
                decision,
                answered,
                rows,
            } => {
                let card = self.at.screen()?.window.questions(decision);
                let card = card.ok_or("it asks nothing")?;
                let fraction = format!("{}/{}", card.answered.done(), card.answered.total());
                same(&fraction, answered)?;
                let shown = card.rows.into_iter().map(|row| ShownQuestion {
                    text: row.text,
                    answer: row.answer,
                    says: row.says.to_string(),
                });
                same(&shown.collect(), rows)?;
                let (_, whole) = self.at.the_run();
                let title = match whole.theme.glyphs {
                    GlyphSet::Unicode => {
                        format!("Questions {} {answered}", whole.theme.glyph(Mark::Done))
                    }
                    GlyphSet::Ascii => format!("Questions {answered} done"),
                };
                whole.says(&whole.thread(), &title)?;
                let words = rows
                    .iter()
                    .flat_map(|row| [row.text.as_str(), row.says.as_str()]);
                whole.says_in_order(&whole.thread(), words)?;
                // What is picked from a list has its sign on the answer in force and on no other.
                let card = self.at.screen()?.window.questions(decision);
                let picks = card.into_iter().flat_map(|card| card.rows).map(|row| {
                    let sign = whole.theme.in_force_glyph();
                    let labels = match row.control {
                        QuestionControl::Text => Vec::new(),
                        QuestionControl::Choice(values) => values,
                        QuestionControl::YesOrNo => vec!["Yes".to_string(), "No".to_string()],
                    };
                    let labels = labels.into_iter().map(|label| {
                        let sign = if label == row.answer { sign } else { " " };
                        format!("({sign}) {label}")
                    });
                    labels.collect::<Vec<_>>().join("")
                });
                whole.says_each(&whole.thread(), picks)
            }
            Step::OutgoingShows { messages } => {
                let shown = self.at.screen()?.window.outgoing().into_iter();
                let shown = shown.map(|message| ShownMessage {
                    text: message.text,
                    says: message.says,
                    sends_again: message.sends_again,
                });
                same(&shown.collect(), messages)?;
                let (_, whole) = self.at.the_run();
                let rows = messages.iter().flat_map(|message| {
                    let again = message.sends_again.then_some("Send again");
                    [
                        Some(message.text.as_str()),
                        Some(message.says.as_str()),
                        again,
                    ]
                });
                whole.says_in_order(&whole.thread(), rows.flatten())
            }
            Step::ThreadStartsAt { entry } => self.thread_starts_at(entry),
            Step::EntrySays { entry, lines } => {
                let mut entries = self.at.screen()?.entries().iter();
                let entry = entries
                    .find(|held| held.id == *entry)
                    .ok_or("no row is it")?;
                same(&entry_lines(&entry.body), lines)?;
                let (_, whole) = self.at.the_run();
                let thread = whole.thread();
                let (title, rest) = match &entry.body {
                    ThreadEntryBody::Plan { card, .. } => (plan_words(card), 1),
                    body => {
                        let title = checks_words(body);
                        let is_said = usize::from(!title.is_empty());
                        (title, is_said)
                    }
                };
                let rest = lines.iter().skip(rest).cloned();
                whole.says_each(&thread, title.into_iter().chain(rest))
            }
            Step::SessionSays {
                session,
                said,
                further_back,
            } => self.session_says(session, said, *further_back),
            Step::LiveLineSays {
                session,
                does,
                beat,
            } => {
                let screen = self.at.screen()?;
                let line = screen.window.live_line(session, screen.now);
                let line = line.ok_or("the session said nothing")?;
                same(&(&line.does, &line.beat), &(does, beat))?;
                let (_, whole) = self.at.the_run();
                whole.says(&whole.thread(), &format!("{does} {beat}"))
            }
            Step::ChatShows { rows } => self.chat_shows(rows),
            Step::ChatBoxShows(shown) => self.chat_box_shows(shown),
            other => Err(format!("the driver does not run {other:?}")),
        }
    }

    fn header_shows(&self, shown: &ShownHeader) -> Outcome {
        let ShownHeader {
            title,
            standing,
            calm,
            menu,
            lines,
        } = shown;
        let screen = self.at.screen()?;
        let held = screen.header().ok_or("no header shows")?;
        stated("title", held.title.clone(), title.as_ref())?;
        let words = held.says.clone();
        stated("standing", words, standing.as_ref())?;
        stated("calm", held.calm.clone(), calm.as_ref())?;
        stated("lines", texts(&held.lines), lines.as_ref())?;
        let (here, whole) = self.at.the_run();
        whole.says(&whole.header(), &held.title)?;
        let standing = format!("{} {}", held.says, held.calm);
        whole.says(&whole.header(), &standing)?;
        here.says_in_order(
            &here.over_the_keys(),
            held.lines.iter().map(|line| line.text.as_str()),
        )?;
        if let Some(menu) = menu {
            let listed = self.acts()?.into_iter().map(|(_, words)| words);
            same(&listed.collect(), menu)?;
        }
        Ok(())
    }

    fn usage_card_shows(&self, shown: &ShownUsageCard) -> Outcome {
        let ShownUsageCard {
            meter,
            parts,
            models,
            plans,
            who_pays,
            raises_the_limit,
        } = shown;
        let held = self.the_card()?;
        let mut whole = self.at.clone();
        whole.size.1 = PICKER_ROWS;
        let seen = whole.look();
        if let Some(meter) = meter {
            meter_is(&held.meter, meter)?;
        }
        let mut words = vec!["Usage".to_string(), held.meter.amount.clone()];
        words.extend(held.meter.left.clone());
        let named = held.parts.iter();
        let named: Vec<String> = named
            .map(|part| format!("{} {}", part.name.words(), part.says))
            .collect();
        words.extend(named.iter().cloned());
        stated("parts", named, parts.as_ref())?;
        for model in &held.models {
            words.push(format!("{}{}", model.provider_name, model.model_name));
            words.push(model.tokens.says.clone());
            words.extend(model.cost.as_ref().map(|cost| cost.says.clone()));
            words.extend(model.in_progress.clone());
        }
        let used = held.models.into_iter().map(|model| ShownModelUse {
            provider: model.provider_name,
            model: model.model_name,
            used: model.used,
            in_progress: model.in_progress.unwrap_or_default(),
        });
        stated("models", used.collect(), models.as_ref())?;
        for window in &held.plans {
            words.push(format!("{}{}", window.provider_name, window.name));
            words.push(window.used.clone());
        }
        let windows = held.plans.into_iter().map(|window| ShownPlan {
            provider: window.provider_name,
            name: window.name,
            used: window.used,
            level: window.level,
            resets_at: window.resets_at,
        });
        stated("plans", windows.collect(), plans.as_ref())?;
        let pays = held.who_pays.unwrap_or_default().to_string();
        words.push(pays.clone());
        stated("who_pays", pays, who_pays.as_ref())?;
        words.push(OPEN_USAGE.to_string());
        let raises = held.raises_the_limit;
        words.extend(raises.then(|| RAISE_THE_LIMIT.to_string()));
        stated("raises_the_limit", raises, raises_the_limit.as_ref())?;
        seen.says_in_order(&seen.grid(), words.iter().map(String::as_str))
    }

    /// The row of the step `entry` has its amount after its name.
    fn step_amount(&self, entry: &str, says: &str, level: Option<MeterLevel>) -> Outcome {
        let screen = self.at.screen()?;
        let mut entries = screen.entries().iter();
        let entry = entries.find(|held| held.id == *entry);
        let body = &entry.ok_or("no row is it")?.body;
        let (seen, close) = match screen.window.step_amount(body) {
            None => ("", None),
            Some(StepAmount::Cost(cost)) => (cost, None),
            Some(StepAmount::OfItsLimit(meter)) => (meter.amount.as_str(), Some(meter.level)),
        };
        same(&(seen, close), &(says, level))?;
        let ThreadEntryBody::Step { label, .. } = body else {
            return Err("the row is no step".to_string());
        };
        let (_, whole) = self.at.uncovered().the_run();
        let thread = whole.thread();
        // In few cells it is the amount alone. The request can say the name of a step too.
        let figure = says.split(" of ").next().unwrap_or(says);
        let mut rows = thread.lines();
        let is_there = rows.any(|row| whole.says_in_order(row, [label.as_str(), figure]).is_ok());
        same(&is_there, &true).map_err(|_| format!("no row says {label} and {figure}:\n{thread}"))
    }

    /// The amounts a person can choose, the one the field holds and where it leaves the limit.
    fn amounts_show(&self, field: &AmountField) -> Outcome {
        let (here, _) = self.at.the_run();
        let amounts = field.choices.iter().map(|choice| {
            if choice.chosen {
                format!("[{}]", choice.amount)
            } else {
                choice.amount.clone()
            }
        });
        let line = field.granted.iter().map(|granted| granted.line.clone());
        let words: Vec<String> = amounts.chain(line).collect();
        here.says_in_order(&here.the_box(), words.iter().map(String::as_str))
    }

    fn box_shows(&self, shown: &ShownBox) -> Outcome {
        let ShownBox {
            to,
            recipients,
            asks,
            done,
            heading,
            leeway,
            leeway_options,
            details,
            unchecked_inputs,
            which,
            amount,
            amounts,
            chosen,
            new_limit,
            may_not_fit,
            notes,
            quote,
            text,
            placeholder,
            note,
            buttons,
            why_off,
            off,
        } = shown;
        let held = self.writing()?.clone();
        let (here, whole) = self.at.the_run();
        let (the_box, all) = (here.the_box(), whole.the_box());
        let stays = |words: &str| here.says(&the_box, words);
        let scrolls = |words: &[&str]| whole.says_in_order(&all, words.iter().copied());

        let labels = || held.recipients.iter().map(|to| to.label.clone());
        for chosen in held.recipients.iter().filter(|to| to.chosen) {
            stays(&chosen.label)?;
        }
        let window = &self.at.screen()?.window;
        let thread = window.thread().ok_or("no thread shows")?;
        let writes_to = thread.addressees.iter().find(|listed| listed.to == held.to);
        let writes_to = writes_to.map(|listed| listed.label.clone());
        stated("to", writes_to.unwrap_or_default(), to.as_ref())?;
        stated("recipients", labels().collect(), recipients.as_ref())?;
        self.lists_its_recipients()?;
        let asked = match held.asks {
            Asks::Nothing => ShownAsks::Nothing,
            Asks::Decision => ShownAsks::Decision,
            Asks::Questions => ShownAsks::Questions,
            Asks::Failure => ShownAsks::Failure,
        };
        stated("asks", asked, asks.as_ref())?;

        stated("done", texts(&held.done), done.as_ref())?;
        stated("details", texts(&held.details), details.as_ref())?;
        let lines = held.done.iter().chain(&held.details);
        scrolls(&lines.map(|line| line.text.as_str()).collect::<Vec<_>>())?;
        let title = held.heading.clone().unwrap_or_default();
        stays(&title)?;
        stated("heading", title, heading.as_ref())?;
        self.how_far_shows(&whole, leeway.as_ref(), leeway_options.as_ref())?;
        for (key, value) in &held.unchecked_inputs {
            scrolls(&[&format_operation_input_entry(key, value)])?;
        }
        let inputs = unchecked_inputs.as_ref();
        stated("unchecked_inputs", held.unchecked_inputs, inputs)?;
        let words = held.which.map(|(words, _)| words).unwrap_or_default();
        stays(&words)?;
        stated("which", words, which.as_ref())?;
        let (offered, taken) = held.amount.as_ref().map(shown_amounts).unwrap_or_default();
        stated("amounts", offered, amounts.as_ref())?;
        stated("chosen", taken, chosen.as_ref())?;
        let granted = held.amount.as_ref().and_then(|it| it.granted.as_ref());
        stated("new_limit", shown_new_limit(granted), new_limit.as_ref())?;
        if let Some(field) = &held.amount {
            self.amounts_show(field)?;
        }
        let written = held.amount.map(|amount| amount.text).unwrap_or_default();
        stays(&written)?;
        stated("amount", written, amount.as_ref())?;
        let fits = held.may_not_fit.as_ref().map(|fit| ShownPlanFit {
            title: fit.title.to_string(),
            line: fit.line.clone(),
            amount: fit.meter.amount.clone(),
            expected: fit.expected,
        });
        let fits = fits.unwrap_or_default();
        scrolls(&[&fits.title, &fits.line])?;
        stated("may_not_fit", fits, may_not_fit.as_ref())?;

        let kept = held.notes.iter().map(|note| ShownNote {
            place: note.place.clone(),
            words: note.words.clone(),
            says: note.says(),
            editable: note.editable(),
        });
        let kept: Vec<ShownNote> = kept.collect();
        for note in &kept {
            let remove = if note.editable { "Remove" } else { "" };
            scrolls(&[&note.place, remove, &note.words, &note.says])?;
        }
        stated("notes", kept, notes.as_ref())?;
        let quoted = held.quote.unwrap_or_default();
        stays(&quoted)?;
        stated("quote", quoted, quote.as_ref())?;
        let empty = held.text.is_empty();
        stays(if empty { &held.placeholder } else { &held.text })?;
        stated("text", held.text, text.as_ref())?;
        stated("placeholder", held.placeholder, placeholder.as_ref())?;
        let words = held.note.unwrap_or_default();
        stays(&words)?;
        stated("note", words, note.as_ref())?;

        for button in &held.buttons {
            let to = button.to.as_ref().map(|to| {
                let arrow = if to.is_return() { "↩" } else { "→" };
                format!(" {arrow} {}", to.node())
            });
            let more = if button.recommended {
                " · recommended"
            } else {
                ""
            };
            stays(&format!("{}{}{more}", button.label, to.unwrap_or_default()))?;
            let Some(model) = &button.model else {
                continue;
            };
            // Nothing stands between the pill and its button but the digit that presses it.
            let [starts, _] = here.theme.button_frame();
            let digit = self.at.screen()?.digit_of(&button.press);
            let digit = digit.filter(|_| held.off.is_none());
            let digit = digit.map(String::from).unwrap_or_default();
            let opens = here.theme.opens_glyph();
            stays(&[&model.label, opens, &digit, starts, &button.label].concat())?;
        }
        let offered = held.buttons.into_iter().map(|button| ShownButton {
            label: button.label,
            to: button.to.map(|to| to.node().to_string()),
            main: button.main,
            recommended: button.recommended,
            off: button.off,
            model: button.model.map(|model| model.label),
        });
        let offered: Vec<ShownButton> = offered.collect();
        // As they stand, from the left of the first row to the right of the last.
        let labels: Vec<&str> = offered.iter().map(|button| button.label.as_str()).collect();
        here.says_in_order(&the_box, labels)?;
        stated("buttons", offered, buttons.as_ref())?;
        for why in &held.why_off {
            stays(why)?;
        }
        stated("why_off", held.why_off, why_off.as_ref())?;
        let why = held.off.map(|line| line.text).unwrap_or_default();
        stays(&why)?;
        stated("off", why, off.as_ref())
    }

    /// The box says how far the run goes by itself, and under it the ways it can go while they are
    /// open. Its words are the ones of the model, with the signs of the terminal among them.
    fn how_far_shows(
        &self,
        whole: &Seen,
        says: Option<&String>,
        options: Option<&Vec<ShownLeeway>>,
    ) -> Outcome {
        let (theme, all) = (&whole.theme, whole.the_box());
        let Some(field) = self.writing()?.leeway.clone() else {
            stated("leeway", String::new(), says)?;
            return stated("leeway_options", Vec::new(), options);
        };
        stated("leeway", field.line.to_string(), says)?;
        let open = field.options.is_some();
        let sign = if open {
            theme.closes_glyph()
        } else {
            theme.opens_glyph()
        };
        let line = &field.line;
        let only_here = line.only_here.as_deref().unwrap_or_default();
        whole.says(
            &all,
            &[&line.before, &line.opens, sign, &line.after, only_here].concat(),
        )?;

        let ways = field.options.iter().flat_map(|options| &options.rows);
        let ways: Vec<ShownLeeway> = ways
            .map(|way| ShownLeeway {
                name: way.name.clone(),
                says: way.says.clone(),
                picked: way.picked,
                blocked: way.blocked.clone(),
            })
            .collect();
        let title = field.options.iter().map(|options| options.title.clone());
        let painted = ways.iter().map(|way| {
            let sign = if way.picked {
                theme.in_force_glyph()
            } else {
                theme.not_in_force_glyph()
            };
            [sign, &way.name, &way.says].concat()
        });
        let words: Vec<String> = title.chain(painted).collect();
        whole.says_in_order(&all, words.iter().map(String::as_str))?;
        for way in &ways {
            let Some(why) = &way.blocked else {
                continue;
            };
            let mut there = self.at.uncovered();
            for _ in 0..MOST_KEYS {
                let Some(key) = key_to_the_way(&there, &way.name)? else {
                    break;
                };
                there.press(key);
            }
            let seen = there.taller().look();
            seen.says(
                &seen.the_box(),
                &[&way.says, why].map(String::as_str).concat(),
            )?;
        }
        stated("leeway_options", ways, options)
    }

    /// The list of whom to write to has every one of them.
    fn lists_its_recipients(&self) -> Outcome {
        let writing = self.writing()?;
        let labels: Vec<String> = writing
            .recipients
            .iter()
            .map(|to| to.label.clone())
            .collect();
        if labels.len() < 2 {
            return Ok(());
        }
        let mut other = self.at.uncovered();
        for _ in 0..MOST_KEYS {
            if other.screen()?.on == Some(Stop::Recipient) {
                break;
            }
            other.press(KeyCode::Tab);
        }
        other.press(KeyCode::Enter);
        let seen = other.look();
        seen.says_in_order(&seen.grid(), labels.iter().map(String::as_str))
    }

    fn confirmation_shows(&self, shown: &ShownConfirmation) -> Outcome {
        let ShownConfirmation {
            title,
            lines,
            unchecked_inputs,
            answers,
            notes,
            unopened,
            accepted,
            new_limit,
            limit,
            signs,
            confirm,
            blocked,
            reads_again,
            refused,
        } = shown;
        let held = self.confirmation()?.clone();
        let (here, whole) = self.at.the_run();
        let (the_box, all) = (here.the_box(), whole.the_box());
        let stays = |words: &str| here.says(&the_box, words);
        let scrolls = |words: Vec<&str>| whole.says_in_order(&all, words);

        stays(&held.title)?;
        stated("title", held.title, title.as_ref())?;
        let said = held.lines.iter().chain(&held.answers);
        scrolls(said.map(|line| line.text.as_str()).collect())?;
        stated("lines", texts(&held.lines), lines.as_ref())?;
        stated("answers", texts(&held.answers), answers.as_ref())?;
        for (key, value) in &held.unchecked_inputs {
            scrolls(vec![&format_operation_input_entry(key, value)])?;
        }
        let inputs = unchecked_inputs.as_ref();
        stated("unchecked_inputs", held.unchecked_inputs, inputs)?;
        let going = held.notes.into_iter().map(|note| ShownGoing {
            place: note.place,
            words: note.words,
            goes: note.goes.text,
            warning: note.warning.map(str::to_string),
        });
        let going: Vec<ShownGoing> = going.collect();
        for note in &going {
            let warning = note.warning.as_deref().unwrap_or_default();
            scrolls(vec![&note.place, &note.words, &note.goes, warning])?;
        }
        stated("notes", going, notes.as_ref())?;

        let asks = held.acknowledge.as_ref();
        let places: Vec<String> = (asks.iter().flat_map(|asks| &asks.places))
            .map(|place| place.label.clone())
            .collect();
        let taken = asks.is_some_and(|asks| asks.accepted);
        if let Some(asks) = asks {
            let left = asks.places.iter().filter(|place| !place.opened);
            let mut words = vec![asks.heading.as_str()];
            words.extend(left.map(|place| place.label.as_str()));
            words.push(if taken { "[x]" } else { "[ ]" });
            words.push(asks.words);
            scrolls(words)?;
        }
        let left = unopened.clone().map(|mut left| {
            left.retain(|place| !self.reads_choices || place != CHOICES);
            left
        });
        stated("unopened", places, left.as_ref())?;
        stated("accepted", taken, accepted.as_ref())?;
        let grants = shown_new_limit(held.granted.as_ref());
        scrolls(vec![&grants.line])?;
        stated("new_limit", grants, new_limit.as_ref())?;
        let form = held.limit.map(|form| {
            let mut named = form.caps.iter().filter(|(cap, _)| *cap == form.cap);
            let cap = named.next().map(|(_, words)| *words).unwrap_or_default();
            let amount = match (&form.amount.text, &form.amount.proposed) {
                (written, _) if !written.is_empty() => written.as_str(),
                (_, proposed) if !proposed.is_empty() => proposed.as_str(),
                _ => form.placeholder,
            };
            let mut words = vec!["Limit", cap, "Add", amount];
            let choices = form.amount.choices.iter();
            words.extend(choices.map(|choice| choice.amount.as_str()));
            words.extend(form.amount.granted.iter().map(|it| it.line.as_str()));
            scrolls(words)?;
            let caps = limit.as_ref().and_then(|limit| limit.caps.as_ref());
            let named = form.caps.iter().map(|(_, name)| (*name).to_string());
            let (amounts, chosen) = shown_amounts(&form.amount);
            Ok::<_, String>(ShownLimit {
                cap: form.cap,
                caps: caps.map(|_| named.collect()),
                amounts,
                chosen,
                new_limit: shown_new_limit(form.amount.granted.as_ref()),
                amount: form.amount.text,
                placeholder: form.placeholder.to_string(),
                nodes: form.nodes,
            })
        });
        let form = form.transpose()?;
        stated("limit", form.as_ref(), limit.as_ref().map(Some).as_ref())?;

        stays(&held.signs)?;
        stated("signs", held.signs, signs.as_ref())?;
        let main = if held.reads_again {
            yunta_render::run_window::READ_AGAIN
        } else {
            &held.confirm
        };
        stays(main)?;
        stated("confirm", held.confirm.clone(), confirm.as_ref())?;
        let why = held.blocked.unwrap_or_default();
        stays(&why)?;
        stated("blocked", why, blocked.as_ref())?;
        stated("reads_again", held.reads_again, reads_again.as_ref())?;
        let why = held.refused.unwrap_or_default();
        stays(&why)?;
        stated("refused", why, refused.as_ref())
    }

    fn thread_starts_at(&self, entry: &str) -> Outcome {
        same(
            &self.at.screen()?.window.starts_at().unwrap_or_default(),
            &entry,
        )?;
        let mut here = self.at.uncovered();
        let _ = here.paint();
        let pane = &here.screen()?.laid.thread;
        let first = pane.roll.shown(pane.top, 1).next();
        let first = first.and_then(|(piece, _)| piece.id.entry());
        if entry.is_empty() || pane.ends() {
            return same(&pane.ends(), &true);
        }
        same(&first, &Some(entry))
    }

    fn session_says(&self, session: &SessionId, said: &[ShownSaid], further_back: bool) -> Outcome {
        let window = &self.at.screen()?.window;
        let (entry, row) = self.step_with(session)?;
        let held = window.talk(&row, session);
        same(
            &held.iter().cloned().map(shown_said).collect::<Vec<_>>(),
            &said.to_vec(),
        )?;
        same(&window.goes_further_back(session), &further_back)?;
        for line in &held {
            if let TalkLine::Relay(relay, _) = line {
                let choice = relay.list_of.as_deref();
                self.relay_opens(RelayAt::of(relay, &entry), &relay.sentence, choice)?;
            }
        }
        let (_, whole) = self.at.the_run();
        let thread = whole.thread();
        let mut words: Vec<String> = Vec::new();
        if further_back {
            words.push("Show what it said before".to_string());
        }
        let working = window.live_line(session, self.at.screen()?.now).is_some();
        let last = said.len();
        for (at, said) in said.iter().enumerate() {
            match said {
                ShownSaid::Relay { models, label, .. } => {
                    let sign = self.at.theme.relay_glyph();
                    words.push(format!("{sign} {models} · {label}"));
                }
                ShownSaid::Prose { text, by, .. } => {
                    words.push(text.clone());
                    words.extend(by.clone());
                }
                ShownSaid::Output { text, .. } => words.push(text.clone()),
                ShownSaid::Tools {
                    summary,
                    folded,
                    calls,
                    ..
                } => {
                    words.push(summary.clone());
                    let calls = calls.iter().filter(|_| !folded);
                    // What it runs at this time is in the line that says so.
                    let calls = calls
                        .filter(|call| !(working && at + 1 == last && call.status == "running"));
                    words.extend(calls.map(|call| call.about.clone()));
                }
            }
        }
        whole.says_in_order(&thread, words.iter().map(String::as_str))
    }

    /// The step whose row shows what `session` says, with every session of it.
    fn step_with(&self, session: &SessionId) -> Result<(String, Vec<SessionId>), String> {
        let mut rows = self.at.screen()?.entries().iter().filter_map(|entry| {
            let ThreadEntryBody::Step { sessions, .. } = &entry.body else {
                return None;
            };
            Some((entry.id.clone(), sessions.clone()))
        });
        let row = rows.find(|(_, sessions)| sessions.contains(session));
        row.ok_or_else(|| "no row has it".to_string())
    }

    /// The line `at` opens on `sentence`, and on who takes over from `agent_profile` where a person can
    /// choose it.
    fn relay_opens(&self, at: RelayAt, sentence: &str, agent_profile: Option<&str>) -> Outcome {
        let mut other = self.at.uncovered().taller();
        let line = Stop::Relay(at);
        for _ in 0..MOST_KEYS {
            if other.screen()?.on.as_ref() == Some(&line) {
                break;
            }
            other.press(KeyCode::Tab);
        }
        same(&other.screen()?.on.as_ref(), &Some(&line))?;
        other.press(KeyCode::Enter);
        let seen = other.look();
        seen.says(&seen.thread(), sentence)?;
        let offers = seen.says(&seen.thread(), CHOOSE_WHO_TAKES_OVER).is_ok();
        same(&offers, &agent_profile.is_some())?;
        other.press(KeyCode::Char('f'));
        let went = other.app.screen == ScreenId::Settings;
        same(&went, &agent_profile.is_some())
    }

    // The side chat.

    /// The side chat as a person reads it, with every row it has.
    fn the_chat(&self) -> Result<Seen, String> {
        let mut other = self.at.clone();
        for _ in 0..MOST_KEYS {
            if other.screen()?.keyboard == Keyboard::Chat {
                break;
            }
            other.press(KeyCode::Tab);
        }
        same(&other.screen()?.keyboard, &Keyboard::Chat)?;
        Ok(other.taller().look())
    }

    fn chat_shows(&self, rows: &[ShownChatRow]) -> Outcome {
        let held = self.at.screen()?.window.side_chat();
        same(
            &held.into_iter().map(shown_chat_row).collect::<Vec<_>>(),
            &rows.to_vec(),
        )?;
        let seen = self.the_chat()?;
        let mut words: Vec<&str> = Vec::new();
        for row in rows {
            match row {
                ShownChatRow::Moment { words: moment } => words.push(moment),
                ShownChatRow::Exchange {
                    question,
                    about,
                    reading,
                    answer,
                    by,
                    draft,
                    used,
                    problem,
                    offers,
                } => {
                    words.extend(about.as_deref());
                    words.push(question);
                    words.push(answer);
                    words.extend(by.as_deref());
                    words.extend(
                        [reading, problem, draft]
                            .into_iter()
                            .flat_map(Option::as_deref),
                    );
                    words.extend(offers.iter().map(String::as_str));
                    words.extend(used.as_deref());
                }
            }
        }
        seen.says_in_order(&seen.grid(), words)
    }

    fn chat_box_shows(&self, shown: &ShownChatBox) -> Outcome {
        let ShownChatBox {
            about,
            text,
            suggestions,
            off,
            can_ask,
            cost: shown_cost,
        } = shown;
        let held = self.at.screen()?.window.chat_box();
        let seen = self.the_chat()?;
        let mut words: Vec<&str> = Vec::new();
        // They give way to what a person writes.
        if held.text.is_empty() {
            words.extend(held.suggestions.iter().map(String::as_str));
        }
        words.extend(held.about.as_deref());
        words.push(if held.text.is_empty() {
            held.placeholder
        } else {
            &held.text
        });
        let cost = held.cost.map(|cost| ShownChatCost {
            answered_by: cost.answered_by,
            amount: cost.amount.unwrap_or_default(),
            level: cost.level,
        });
        let cost = cost.unwrap_or_default();
        words.extend(match &held.off {
            Some(off) => [off.as_str(), ""],
            None => [cost.answered_by.as_str(), cost.amount.as_str()],
        });
        seen.says_in_order(&seen.grid(), words)?;
        stated("about", held.about.unwrap_or_default(), about.as_ref())?;
        stated("text", held.text, text.as_ref())?;
        stated("suggestions", held.suggestions, suggestions.as_ref())?;
        stated("off", held.off.unwrap_or_default(), off.as_ref())?;
        stated("can_ask", held.can_ask, can_ask.as_ref())?;
        stated("cost", cost, shown_cost.as_ref())
    }
}

/// `meter` as the header of the grid says it.
fn amount_says(meter: &Meter) -> String {
    let sign = match meter.level {
        MeterLevel::Clear => "",
        MeterLevel::Near | MeterLevel::Reached => "! ",
    };
    format!("{sign}{}", meter.amount)
}

/// Whether `held` is what a step states. What only who hears it needs is on no terminal.
fn meter_is(held: &Meter, shown: &ShownMeter) -> Outcome {
    let ShownMeter {
        amount,
        level,
        aside,
        left,
        reader,
    } = shown;
    same(&(&held.amount, held.level), &(amount, *level))?;
    let said = |words: &Option<String>| words.clone().unwrap_or_default();
    stated("aside", said(&held.aside), aside.as_ref())?;
    stated("left", said(&held.left), left.as_ref())?;
    stated("reader", held.reader.clone(), reader.as_ref())
}

/// The amounts to choose from, and the one the field holds.
fn shown_amounts(field: &AmountField) -> (Vec<String>, String) {
    let amounts = field.choices.iter().map(|choice| choice.amount.clone());
    let chosen = field.choices.iter().find(|choice| choice.chosen);
    let chosen = chosen.map(|choice| choice.amount.clone());
    (amounts.collect(), chosen.unwrap_or_default())
}

fn shown_new_limit(granted: Option<&Granted>) -> ShownNewLimit {
    let shown = granted.map(|granted| ShownNewLimit {
        line: granted.line.clone(),
        amount: (granted.meter.as_ref()).map_or_else(String::new, |meter| meter.amount.clone()),
        was: granted.was,
    });
    shown.unwrap_or_default()
}

/// The method of a call the driver answers by itself.
fn read_method(call: &Call) -> Option<&'static str> {
    match call {
        Call::ReadRun(_) => Some("run.get"),
        Call::ReadThread(_) => Some("run.thread"),
        Call::ReadVoice(_) => Some("run.voice"),
        Call::ReadDecision(_, params) if params.text.is_none() && params.notes.is_empty() => {
            Some("decision.get")
        }
        Call::ReadChat(params) if params.after.is_none() => Some("side_chat.get"),
        Call::ReadModels(_) => Some("provider.models"),
        Call::ReadProviders => Some("provider.status"),
        Call::ReadQuotas(_) => Some("provider.quotas"),
        _ => None,
    }
}

/// The plan of the script, which the decision about it holds while it is open.
fn plan(script: &RunWindowScript, here: &Moment) -> Option<PlanDocument> {
    let of = |moment: &Moment| moment.decisions.iter().find_map(|open| open.plan.clone());
    of(here).or_else(|| of(&script.moment("plan_gate").ok()?))
}

/// The run at the moment called `name`, with what the daemon lists of its plan and its changes.
fn moment(script: &RunWindowScript, name: &str, changed: bool) -> Result<Moment, String> {
    let mut here = script.moment(name)?;
    let plan = plan(script, &here);
    for entry in &mut here.thread.entries {
        if let (ThreadEntryBody::Plan { card, .. }, Some(plan)) = (&mut entry.body, &plan) {
            card.blocks = Telling::alone(plan).card().blocks;
        }
    }
    if changed {
        let changes = ThreadEntry {
            id: "changes:quoted".to_string(),
            at: here.run.sessions.first().map_or(script.now, |_| script.now),
            body: ThreadEntryBody::Changes {
                decision: None,
                base: "5303514".to_string(),
                head: "9f3e1c7".to_string(),
                files: vec![ChangedFile {
                    path: "src/retry.rs".to_string(),
                    previous_path: None,
                    added: 1,
                    removed: 1,
                }],
            },
        };
        here.thread.entries.insert(1, changes);
    }
    Ok(here)
}

/// What the run did to the file the script quotes: one line out and the same one in.
fn a_change() -> RunChanges {
    let line = |kind, old: Option<usize>, new: Option<usize>, text: &str| ChangedLine {
        kind,
        old,
        new,
        text: text.to_string(),
    };
    let quoted = "    .min(MAX_RETRY_DELAY_MS)";
    let before = QUOTED_LINE - 1;
    RunChanges {
        base: "5303514".to_string(),
        head: "9f3e1c7".to_string(),
        files: vec![FileChange {
            path: "src/retry.rs".to_string(),
            previous_path: None,
            added: 1,
            removed: 1,
            lines: vec![
                line(
                    ChangedLineKind::Context,
                    Some(before),
                    Some(before),
                    "    base",
                ),
                line(ChangedLineKind::Removed, Some(QUOTED_LINE), None, quoted),
                line(ChangedLineKind::Added, None, Some(QUOTED_LINE), quoted),
            ],
            cut: 0,
        }],
        unavailable: None,
    }
}

/// What a row says of the facts its entry carries, one line for each.
pub(super) fn entry_lines(entry: &ThreadEntryBody) -> Vec<String> {
    match entry {
        ThreadEntryBody::Request { follows, .. } => {
            follows.as_ref().map(follows_say).unwrap_or_default()
        }
        ThreadEntryBody::Plan { card, .. } => {
            let says = card.says.as_ref().map(|says| format!(" · {says}"));
            vec![format!("{}{}", card.title, says.unwrap_or_default())]
        }
        ThreadEntryBody::Changes { files, .. } => vec![changes_say(files)],
        ThreadEntryBody::Checks {
            label,
            state,
            passed,
            failed,
            failures,
            ..
        } => {
            let mut lines = vec![checks_say(label, *state, *passed, *failed)];
            lines.extend((failures.iter()).map(|it| format!("{} {}", it.name, failure_says(it))));
            lines
        }
        ThreadEntryBody::Message { to, interrupts, .. } => vec![message_says(to, *interrupts)],
        ThreadEntryBody::Decision { state, .. } => decision_says(state).into_iter().collect(),
        ThreadEntryBody::Outcome { .. } => {
            let rows = outcome_rows(entry).into_iter();
            rows.map(|(name, value)| format!("{name} {value}"))
                .collect()
        }
        ThreadEntryBody::Step { why, .. } => why.iter().cloned().collect(),
        ThreadEntryBody::Fact { .. } | ThreadEntryBody::FollowedBy { .. } => Vec::new(),
    }
}

const fn shown_along(along: Along) -> ShownAlong {
    match along {
        Along::Through => ShownAlong::Through,
        Along::Ends => ShownAlong::Ends,
        Along::GoesOn => ShownAlong::GoesOn,
    }
}

fn shown_said(line: TalkLine) -> ShownSaid {
    let (said, by, along) = match line {
        TalkLine::Relay(relay, along) => {
            return ShownSaid::Relay {
                models: relay.figure.names(),
                label: relay.figure.label().unwrap_or_default().to_string(),
                sentence: relay.sentence,
                choose: relay.list_of,
                along: shown_along(along),
            }
        }
        TalkLine::Said { said, by, along } => (said, by, along.map(shown_along)),
    };
    match said {
        Said::Prose { text, .. } => ShownSaid::Prose { text, by, along },
        Said::Output { text, .. } => ShownSaid::Output { text, along },
        Said::Tools(group) => ShownSaid::Tools {
            along,
            summary: (group.count())
                .map(|calls| calls.total_says(TOOLS))
                .unwrap_or_default(),
            folded: group.rests_folded(),
            calls: (group.calls.into_iter())
                .map(|call| ShownCall {
                    about: call.about,
                    status: call.status.word().to_string(),
                    took: call.took,
                })
                .collect(),
        },
    }
}

fn shown_chat_row(row: ChatRow) -> ShownChatRow {
    match row {
        ChatRow::Moment(words) => ShownChatRow::Moment { words },
        ChatRow::Exchange(it) => {
            let offers = [
                (it.stops, "Stop"),
                (it.asks_again, "Ask again"),
                (it.copies, "Copy"),
            ];
            let offers = offers.into_iter().filter(|(offered, _)| *offered);
            ShownChatRow::Exchange {
                question: it.question,
                about: it.about,
                reading: it.reading,
                answer: it.answer,
                by: it.by,
                draft: it.draft,
                used: it.used.map(str::to_string),
                problem: it.problem,
                offers: offers.map(|(_, label)| label.to_string()).collect(),
            }
        }
    }
}
