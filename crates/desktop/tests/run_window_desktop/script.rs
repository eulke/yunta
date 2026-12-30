//! Runs every case of [`RunWindowScript`] on the window: each step of a person as the clicks and
//! keys they make, each step of the daemon as what it answers or pushes, and each observation
//! from what the window tells a screen reader.
//!
//! What a window does that the model alone does not, and how a step reads here:
//! - The row of an agent at work opens by itself, so its session is read with no step for it. A
//!   step that opens a row closes it first, and only the sessions a step opened count as reads.
//! - A decision and the next run are alone in the box, whose own words say whom they are for. The
//!   window repeats it for an agent only, or where there are several to choose from.
//! - An answer the daemon gives late reaches a window as the run it pushes: no thread comes
//!   unasked.

use std::collections::BTreeMap;
use std::fmt::Debug;

use gpui::Pixels;
use serde_json::{json, Value};
use yunta_desktop::run_window::{Evidence, Pointed};
use yunta_desktop::workspace::{ConnectionState, FactorySection, TabKind};
use yunta_desktop::workspaces_model::format_operation_inputs_for_display;
use yunta_desktop::DaemonProblem;
use yunta_domain::document::Part;
use yunta_domain::event::CapKind;
use yunta_domain::id::{DecisionId, RunId, SessionId};
use yunta_domain::model::ModelPick;
use yunta_domain::spend::MeterLevel;
use yunta_protocol::methods::{DecisionGetParams, DecisionNoteParams, Method, PartNote};
use yunta_protocol::thread::ThreadEntryBody;
use yunta_render::relay::CHOOSE_WHO_TAKES_OVER;
use yunta_render::run_window::{
    Said, TalkLine, ANSWER, RESUME_FROM_CHECKPOINT, SEND_AGAIN, TAKE_BACK,
};
use yunta_testkit::run_window::{
    RunWindowScript, ScriptCase, ScriptLink, ScriptPlace, SentAnswer, ShownAlong, ShownAsks,
    ShownBox, ShownButton, ShownCall, ShownChatBox, ShownChatRow, ShownConfirmation, ShownFocus,
    ShownGoing, ShownHeader, ShownLeeway, ShownLimit, ShownMessage, ShownMeter, ShownNewLimit,
    ShownNote, ShownOpens, ShownPlanFit, ShownQuestion, ShownSaid, ShownUsageCard, Step,
};

use crate::daemon::{refusal, ScriptDaemon, Sent};
use crate::desk::{primary, Desk, Outcome, Painted, SHORT, TALL, WIDE};

/// The options of how far the run goes by itself, before the name of each.
const A_WAY: &str = "run-way-";

/// Every case of the script holds on the window. Four tests share the cases out: one after another
/// they take minutes, and tests run at once.
///
/// Reached by: `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`,
/// `crates/testkit/data/run_window_script.json`, `crates/testkit/src/run_window.rs`,
/// `crates/protocol/src/thread.rs`, `crates/protocol/src/side_chat.rs`
#[test]
fn the_window_runs_the_whole_script_1_of_4() {
    runs_one_case_in_four(0);
}

#[test]
fn the_window_runs_the_whole_script_2_of_4() {
    runs_one_case_in_four(1);
}

#[test]
fn the_window_runs_the_whole_script_3_of_4() {
    runs_one_case_in_four(2);
}

#[test]
fn the_window_runs_the_whole_script_4_of_4() {
    runs_one_case_in_four(3);
}

fn runs_one_case_in_four(from: usize) {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    // One case at a time: `RUN_WINDOW_CASE=name cargo test …`.
    let only = std::env::var("RUN_WINDOW_CASE").ok();
    let cases = script.cases.iter();
    let cases: Vec<_> = cases
        .filter(|case| only.as_ref().is_none_or(|only| case.name.contains(only)))
        .skip(from)
        .step_by(4)
        .collect();
    let failed: Vec<String> = cases
        .iter()
        .filter_map(|case| Some(format!("{}: {}", case.name, run(&script, case).err()?)))
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} cases fail:\n{}",
        failed.len(),
        cases.len(),
        failed.join("\n")
    );
}

fn run(script: &RunWindowScript, case: &ScriptCase) -> Outcome {
    let mut driver = Driver::new(script, case)?;
    for (at, step) in case.steps.iter().enumerate() {
        driver
            .take(step)
            .map_err(|why| format!("step {}, {step:?}: {why}", at + 1))?;
    }
    driver
        .nothing_sent()
        .map_err(|why| format!("at the end: {why}"))
}

fn same<T: PartialEq + Debug>(seen: &T, stated: &T) -> Outcome {
    if seen == stated {
        Ok(())
    } else {
        Err(format!("the window has {seen:?}"))
    }
}

/// A field a step states. One it leaves out may read anything.
fn stated<T: PartialEq + Debug>(name: &str, seen: T, stated: Option<&T>) -> Outcome {
    match stated {
        Some(stated) if seen != *stated => Err(format!("{name}: the window has {seen:?}")),
        _ => Ok(()),
    }
}

/// Lines as somebody hears them: what is between backticks is in the letters of code, and the
/// marks are not read.
fn heard(lines: &[String]) -> Vec<String> {
    lines.iter().map(|line| line.replace('`', "")).collect()
}

fn labels(painted: Vec<Painted>) -> Vec<String> {
    painted.into_iter().map(|at| at.label).collect()
}

/// `Note on cap: Keep it.` in its two parts.
fn note_of(label: &str) -> Outcome<(String, String)> {
    let said = label
        .strip_prefix("Note on ")
        .and_then(|said| said.split_once(": "));
    let (place, words) = said.ok_or_else(|| format!("`{label}` is no note"))?;
    Ok((place.to_string(), words.to_string()))
}

/// What a list of inputs reads, for the ones a step states.
fn inputs(given: &BTreeMap<String, String>) -> Vec<String> {
    let rows = format_operation_inputs_for_display(given).into_iter();
    rows.map(|row| match row.value.as_str() {
        "" => format!("{}: (empty)", row.key),
        value => format!("{}: {value}", row.key),
    })
    .collect()
}

fn model_of(params: &Value) -> Outcome<Option<ModelPick>> {
    serde_json::from_value(params["model"].clone()).map_err(|error| error.to_string())
}

/// The words of the select for each limit, and back.
const CAPS: [(CapKind, &str); 9] = [
    (CapKind::Cost, "Cost of the run"),
    (CapKind::Tokens, "Tokens of the run"),
    (CapKind::SessionCost, "Cost of one session"),
    (CapKind::SessionTokens, "Tokens in one session"),
    (CapKind::WallTime, "Wall time"),
    (CapKind::Visits, "Visits of the run"),
    (CapKind::Memory, "Memory"),
    (CapKind::Processes, "Processes"),
    (CapKind::Disk, "Disk space"),
];

/// What the text beside the amounts to tap reads while it is empty, in place of an example.
const ANOTHER_AMOUNT: &str = "Another amount";

/// What a whole dollar counts in the unit of a bar.
const DOLLAR: f32 = 1_000_000.;

/// What a meter reads aloud, after what it measures.
fn read_aloud(meter: &Painted) -> &str {
    let says = if meter.role == "Meter" {
        &meter.value
    } else {
        &meter.label
    };
    says.strip_prefix("Used ").unwrap_or(says)
}

/// The limit in dollars `says` measures against, in the unit of its bar: `$22.31 of $25`.
fn limit_in(says: &str) -> Outcome<f32> {
    let limit = says.split_once(" of $").map(|(_, limit)| limit);
    let limit = limit.ok_or_else(|| format!("`{says}` is of no limit"))?;
    let ends = limit.find(|c: char| !c.is_ascii_digit() && c != '.');
    let dollars = limit[..ends.unwrap_or(limit.len())].parse::<f32>();
    let dollars = dollars.map_err(|_| format!("`{says}` has no limit in dollars"))?;
    Ok(dollars * DOLLAR)
}

/// `says`, or what a step states of it when that is how it starts.
fn the_start(says: String, stated: Option<&str>) -> String {
    match stated {
        Some(stated) if !stated.is_empty() && starts_with(&says, stated) => stated.to_string(),
        _ => says,
    }
}

/// Whether `says` is `start`, alone or before what else it says.
fn starts_with(says: &str, start: &str) -> bool {
    let rest = says.strip_prefix(start);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(", "))
}

/// The buttons in the bar of the box, among everything a person can press in it.
fn is_of_the_bar(at: &Painted) -> bool {
    const BAR: [&str; 8] = [
        "run-send",
        "run-interrupt",
        "run-ask-in-side-chat",
        "run-start-over",
        "run-resume",
        "run-continue",
        "run-start-follow-up",
        "run-set-up-follow-up",
    ];
    BAR.contains(&at.id.as_str()) || at.id.starts_with("run-option-")
}

fn shown_button(at: &Painted) -> ShownButton {
    let name = if at.id == "run-send" && at.label.starts_with("Send to ") {
        "Send"
    } else {
        at.label.as_str()
    };
    let (label, recommended) = match name.strip_suffix(", recommended") {
        Some(label) => (label, true),
        None => (name, false),
    };
    let destination = label
        .split_once(", goes to ")
        .or_else(|| label.split_once(", returns to "));
    let (label, to) = match destination {
        Some((label, to)) => (label, Some(to.to_string())),
        None => (label, None),
    };
    ShownButton {
        label: label.to_string(),
        to,
        main: !at.shortcut.is_empty(),
        recommended,
        off: Some(at.description.clone()).filter(|off| !off.is_empty()),
        model: None,
    }
}

/// The buttons of the bar among all that is `painted`, each with the model of the pill that
/// stands right before it.
fn shown_buttons(painted: &[Painted]) -> Vec<ShownButton> {
    let mut buttons = Vec::new();
    let mut model = None;
    for at in painted {
        if at.id == "run-model-reads" {
            model = Some(at.says().to_string());
        } else if is_of_the_bar(at) {
            buttons.push(ShownButton {
                model: model.take(),
                ..shown_button(at)
            });
        }
    }
    buttons
}

struct Driver<'a> {
    script: &'a RunWindowScript,
    desk: Desk,
    run: RunId,
    /// The person has the run in front of them.
    is_here: bool,
    /// The daemon is back and holds the run the window reads again.
    catches_up: bool,
    start_key: Option<String>,
}

impl<'a> Driver<'a> {
    fn new(script: &'a RunWindowScript, case: &ScriptCase) -> Outcome<Self> {
        // What shows of a card is read, so a place nobody opened is out of sight.
        let needs_a_long_thread = |step: &Step| match step {
            Step::ThreadStartsAt { .. } => true,
            Step::ConfirmationShows(shown) => {
                (shown.unopened.as_ref()).is_some_and(|places| !places.is_empty())
            }
            _ => false,
        };
        let height = if case.steps.iter().any(needs_a_long_thread) {
            SHORT
        } else {
            TALL
        };
        let daemon = ScriptDaemon::new(script.clone(), &case.at, case.role)?;
        let run = daemon.served().at.run.id.clone();
        Ok(Self {
            script,
            desk: Desk::open(daemon, height)?,
            run,
            is_here: false,
            catches_up: false,
            start_key: None,
        })
    }

    // What is in the window.

    /// The ones whose id is `prefix` and a number, in order.
    fn numbered(&mut self, prefix: &str) -> Vec<Painted> {
        let numbered = |at: &Painted| {
            at.id
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        };
        self.desk.painted().into_iter().filter(numbered).collect()
    }

    /// The field of the box for the message, or for an amount.
    fn text(&mut self, is_message: bool) -> Option<Painted> {
        let role = if is_message {
            "MultilineTextInput"
        } else {
            "TextInput"
        };
        self.desk
            .find(|at| at.role == role && at.is_under("run-box"))
    }

    fn chat_text(&mut self) -> Outcome<Painted> {
        self.desk
            .find(|at| at.is_text() && at.label == "Question about this run")
            .ok_or_else(|| "the side chat has no text".to_string())
    }

    fn entry(&self, what: &str, is: impl Fn(&ThreadEntryBody) -> bool) -> Outcome<String> {
        let served = self.desk.daemon.served();
        let mut entries = served.at.thread.entries.iter();
        let entry = entries.find(|entry| is(&entry.body));
        entry
            .map(|entry| entry.id.to_string())
            .ok_or_else(|| format!("the thread has no {what}"))
    }

    fn entry_of_session(&self, session: &SessionId) -> Outcome<String> {
        self.entry("step of that session", |body| {
            matches!(body, ThreadEntryBody::Step { sessions, .. } if sessions.contains(session))
        })
    }

    fn entry_of_decision(&self, decision: &DecisionId) -> Outcome<String> {
        self.entry(
            "such decision",
            |body| matches!(body, ThreadEntryBody::Decision { decision: of, .. } if of == decision),
        )
    }

    // What the person does.

    fn opens_the_run(&mut self) -> Outcome {
        if self.is_here {
            // The person comes back to a window that was there all along.
            self.desk.goes_to_the_back()?;
            return self.desk.comes_to_the_front();
        }
        self.is_here = true;
        self.desk.goes_to_the_run(&self.run.clone())
    }

    /// Starts the run from New run, which takes the person to its window.
    fn starts_the_run(&mut self, warnings: &[String]) -> Outcome {
        self.desk.press(&primary("n"))?;
        self.desk
            .write("new-run-text", "Cap the delay between retries")?;
        self.desk.click("new-run-start")?;
        let mut started = json!(self.desk.daemon.served().at.run);
        started["warnings"] = json!(warnings);
        (self.desk.daemon).answer(&[Method::RunStart], |_| Ok(started))?;
        self.taken(Method::RunStart)?;
        self.is_here = true;
        self.desk.settle()
    }

    fn uncovers(&mut self) -> Outcome {
        if !self.desk.shows("run-thread") && self.desk.shows("run-close-evidence") {
            self.desk.click("run-close-evidence")?;
        }
        Ok(())
    }

    /// What the row of `part` has to press, once the thread went down to it.
    fn row_of(&mut self, part: &Part) -> Outcome<String> {
        let name = match part {
            Part::Step { step } => format!("/step:{step}#open"),
            Part::Choice { .. } => format!("/place:{part}#acts"),
            other => return Err(format!("the driver opens no {other:?}")),
        };
        self.desk
            .goes_down_to("run-thread", |at| at.id.ends_with(&name))
            .map(|row| row.id)
            .map_err(|why| format!("no plan has {name}: {why}"))
    }

    /// Opens the evidence of `place`, or what the thread shows of it.
    fn opens_place(&mut self, place: &ScriptPlace) -> Outcome {
        match &place.part {
            Part::Step { .. } => {
                self.uncovers()?;
                let row = self.row_of(&place.part)?;
                self.desk.click_in("run-thread", &row)
            }
            // The card of the plan shows it whole, and what to do with it once somebody points
            // at it.
            Part::Choice { .. } => {
                self.uncovers()?;
                let acts = self.row_of(&place.part)?;
                let row = acts.trim_end_matches("#acts");
                self.desk.points_at(&format!("row:{row}"))
            }
            Part::ChangedFile { path } => {
                let evidence = Evidence::File { path: path.clone() };
                let at = place.passage.map(|passage| Pointed {
                    part: place.part.clone(),
                    passage: Some(passage),
                    removed: place.removed,
                });
                let run = self.run.clone();
                let connection = self.desk.connection.clone();
                connection.update(&mut self.desk.cx, |connection, cx| {
                    connection.show_run_evidence(&run, Some(evidence), at, cx);
                });
                self.desk.settle()
            }
            other => Err(format!("the driver opens no {other:?}")),
        }
    }

    /// Presses what can be done with the place that is open: `Quote in note`, `Ask about this`.
    /// Presses it, where the window offers it.
    fn does_with_the_place(&mut self, place: &ScriptPlace, does: &str) -> Outcome {
        match self.act_on_the_place(place, does)? {
            Some(act) => self.desk.click(&act.id),
            None => Ok(()),
        }
    }

    /// The button under `place`, open, that starts with `does`.
    fn act_on_the_place(&mut self, place: &ScriptPlace, does: &str) -> Outcome<Option<Painted>> {
        self.opens_place(place)?;
        let holds = match &place.part {
            Part::Choice { .. } => format!("/place:{}#", place.part),
            _ => "acts/".to_string(),
        };
        let in_the_thread = matches!(place.part, Part::Choice { .. });
        let acts = self.desk.painted().into_iter();
        let acts: Vec<_> = acts
            .filter(|at| at.id.contains(&holds) && at.label.starts_with(does))
            .filter(|at| at.is_under("run-thread") == in_the_thread)
            .collect();
        // Under the chosen lines there are some of their own.
        let mut acts = acts.into_iter();
        Ok(if place.passage.is_some() {
            acts.next_back()
        } else {
            acts.next()
        })
    }

    fn answers(&mut self, decision: &DecisionId, question: &str, answer: Option<&str>) -> Outcome {
        let row = format!("{}/question:{question}", self.entry_of_decision(decision)?);
        let values = self.numbered(&format!("{row}/"));
        if values.is_empty() {
            return self
                .desk
                .write(&format!("{row}/0"), answer.unwrap_or_default());
        }
        let label = match answer {
            Some("true") => Some("Yes"),
            Some("false") => Some("No"),
            answer => answer,
        };
        let is = |value: &&Painted| label.map_or(value.on, |label| value.label == label);
        let value = values.iter().find(is);
        let value = value.ok_or_else(|| format!("the question offers {values:?}"))?;
        self.desk.click(&value.id.clone())
    }

    fn does_with_the_note(&mut self, place: &str, words: &str, act: &str) -> Outcome {
        for note in self.numbered("run-note-") {
            let (on, says) = note_of(&note.label)?;
            if on == place && says == words {
                return self.desk.click(&format!("{}-{act}", note.id));
            }
        }
        Err(format!("no note on {place} says `{words}`"))
    }

    /// The start of the ids of the message on its way that says `text`.
    fn message(&mut self, text: &str) -> Outcome<String> {
        let found = self.desk.find(|at| {
            at.id.starts_with("on-its-way/") && at.id.ends_with("#0") && at.label == text
        });
        let found = found.ok_or("the thread shows no such message on its way")?;
        Ok(found.id.trim_end_matches("#0").to_string())
    }

    fn presses_under_the_message(&mut self, text: &str, label: &str) -> Outcome {
        let message = self.message(text)?;
        let presses = self.numbered(&format!("{message}/under/"));
        let press = presses.into_iter().find(|press| press.label == label);
        let press = press.ok_or_else(|| format!("under it nothing says `{label}`"))?;
        self.desk.click(&press.id)
    }

    /// Picks the row that reads `model` under the heading of `provider`.
    fn picks_the_model(&mut self, provider: &str, model: &str) -> Outcome {
        let mut under = String::new();
        let mut rows = self.desk.painted().into_iter().filter(|at| {
            if at.id.starts_with("model-provider-") {
                under.clone_from(&at.label);
            }
            at.role == "RadioButton" && under == provider && at.label == model
        });
        let row = rows.next();
        drop(rows);
        let row = row.ok_or_else(|| format!("the picker has no {model} of {provider}"))?;
        self.desk.click_in("model-list", &row.id)
    }

    /// The start of the ids of the exchange that asked `question` and has `button`.
    fn presses_in_the_chat(
        &mut self,
        question: Option<&str>,
        is: impl Fn(&str) -> bool,
    ) -> Outcome {
        for exchange in self.exchanges() {
            let asked = self.desk.label(&format!("{exchange}/question#0"));
            if question.is_some_and(|question| question != asked) {
                continue;
            }
            let buttons = self.numbered(&format!("{exchange}/does/"));
            if let Some(button) = buttons.iter().find(|button| is(&button.label)) {
                return self.desk.click(&button.id.clone());
            }
        }
        Err("no exchange offers it".to_string())
    }

    /// The start of the ids of each exchange, oldest first.
    fn exchanges(&mut self) -> Vec<String> {
        let painted = self.desk.painted().into_iter();
        painted
            .filter(|at| at.id.starts_with("chat-"))
            .filter_map(|at| at.id.strip_suffix("/question#0").map(str::to_string))
            .collect()
    }

    fn take(&mut self, step: &Step) -> Outcome {
        if !matches!(step, Step::ChatIs { .. }) {
            self.desk.daemon.chat_is_read();
            self.desk.settle()?;
        }
        match step {
            Step::BeganWith { warnings } => self.starts_the_run(warnings),
            Step::Open {} => self.opens_the_run(),
            Step::Leave {} => {
                self.is_here = false;
                self.desk.press(&primary("i"))
            }
            Step::GoTo { decision } => {
                self.uncovers()?;
                let row = format!("{}/waits", self.entry_of_decision(decision)?);
                self.desk.click(&row)
            }
            Step::WriteTo { to } => self.desk.pick("run-recipient", to),
            Step::Write { text } => {
                if self.desk.shows("run-confirmation") {
                    // The text is behind what is to sign.
                    return Ok(());
                }
                self.desk.write("run-text", text)
            }
            Step::Quote(place) => self.does_with_the_place(place, "Quote in "),
            Step::AskAbout(place) => self.does_with_the_place(place, "Ask about this"),
            Step::DropQuote {} => self.desk.click("run-drop-quote"),
            Step::KeepNote {} => self.desk.click("run-keep-note"),
            Step::OpenNote { place, words } => self.does_with_the_note(place, words, "open"),
            Step::RemoveNote { place, words } => self.does_with_the_note(place, words, "remove"),
            Step::AnswerQuestion {
                decision,
                question,
                answer,
            } => {
                self.uncovers()?;
                self.answers(decision, question, answer.as_deref())
            }
            Step::SetAmount { amount } => self.desk.write("run-amount", amount),
            Step::ShowLeeway { open } => self.shows_the_ways(*open),
            Step::PickLeeway { option } => {
                self.shows_the_ways(true)?;
                let is = |way: &Painted| way.id.starts_with(A_WAY) && way.label == *option;
                let way = self.desk.find(is).ok_or("the box offers no such way")?;
                self.desk.click(&way.id)?;
                // The mouse closes them with the pick, and the step looks at them still.
                self.shows_the_ways(true)
            }
            Step::TapAmount { amount } => {
                let amounts = self.numbered("run-amount-");
                let tapped = amounts.iter().find(|tap| tap.label == *amount);
                let tapped = tapped.ok_or_else(|| format!("the box has {amounts:?}"))?;
                self.desk.click(&tapped.id.clone())
            }
            Step::OpenUsage {} => {
                self.desk.click("run-usage-button")?;
                same(&self.desk.focused()?.id.as_str(), &"run-usage-body")
            }
            Step::CloseUsage {} => {
                self.desk.press("escape")?;
                same(&self.desk.focused()?.id.as_str(), &"run-usage-button")
            }
            Step::RaiseTheLimit {} => self.desk.click("run-raise-the-limit"),
            Step::OpenUsageInTheRecord {} => self.desk.click("run-open-usage"),
            Step::Press { button } if button == "Interrupt turn…" => {
                self.desk.pick("run-recipient", button)
            }
            Step::Press { button } => {
                let is = |at: &Painted| is_of_the_bar(at) && shown_button(at).label == *button;
                let found = self.desk.find(is).ok_or("the box has no such button")?;
                self.desk.click(&found.id)
            }
            Step::Pick { item } => self.desk.pick("run-menu", item),
            Step::OpenModels {} => self.desk.click("run-model-pill"),
            Step::PickModel { provider, model } => self.picks_the_model(provider, model),
            Step::CloseModels {} => self.desk.press("escape"),
            Step::ResumeFromCheckpoint {} => {
                let id = "run-resume-from-checkpoint";
                same(&self.desk.label(id).as_str(), &RESUME_FROM_CHECKPOINT)?;
                self.desk.click(id)
            }
            Step::SetLimit { cap, node } => {
                let named = CAPS.iter().find(|(kind, _)| kind == cap);
                let (_, label) = named.ok_or("the form has no such limit")?;
                self.desk.pick("run-limit-cap", label)?;
                if !self.desk.shows("run-limit-node") {
                    // A limit of the whole run offers no step to choose.
                    return Ok(());
                }
                let node = node.as_ref().map(ToString::to_string);
                let node = node.as_deref().unwrap_or("The whole run");
                self.desk.pick("run-limit-node", node)
            }
            Step::Accept { on } => self.accepts(*on),
            Step::Confirm {} => {
                // A confirmation the run left behind has nothing to press but the way to read it
                // again.
                if self.desk.shows("run-read-again") {
                    return Ok(());
                }
                self.desk.click("run-confirm")
            }
            Step::Back {} => self.desk.click("run-back"),
            Step::ReadAgain {} => {
                if self.desk.shows("run-read-again") {
                    return self.desk.click("run-read-again");
                }
                // One on its way cannot be read again, and what the case states next says nothing
                // changed.
                let confirm = self.desk.at("run-confirm")?;
                same(&confirm.description.as_str(), &"Sending…")
            }
            Step::SendAgain { text } => self.presses_under_the_message(text, SEND_AGAIN),
            Step::TakeBack { text } => self.presses_under_the_message(text, TAKE_BACK),
            Step::OpenPlace { part } => self.opens_place(&ScriptPlace {
                part: part.clone(),
                passage: None,
                document: None,
                removed: false,
                words: String::new(),
            }),
            Step::OpenRow { session } => {
                self.uncovers()?;
                let row = self.entry_of_session(session)?;
                if self.desk.at(&row)?.open {
                    self.desk.click(&row)?;
                }
                self.desk.daemon.served().counted.insert(session.clone());
                self.desk.click(&row)
            }
            Step::CloseRow { session } => {
                let row = self.entry_of_session(session)?;
                same(&self.desk.at(&row)?.open, &true)?;
                self.desk.click(&row)
            }
            Step::ReadFurtherBack { session } => {
                let row = self.entry_of_session(session)?;
                self.desk.click(&format!("{row}/{session}/before"))
            }
            Step::OpenChat {} => self.desk.click("run-side-chat"),
            Step::CloseChat {} => self.desk.click("run-close-chat"),
            Step::WriteInChat { text } => self.desk.write("run-chat-text", text),
            Step::Ask {} => {
                self.desk.click("run-chat-text")?;
                self.desk.press("enter")
            }
            Step::Suggest { question } => {
                let suggested = self.numbered("run-suggestion-");
                let suggested = suggested.iter().find(|one| one.label == *question);
                let suggested = suggested.ok_or("the side chat does not suggest it")?;
                self.desk.click(&suggested.id.clone())
            }
            Step::StopChat {} => self.presses_in_the_chat(None, |label| label == "Stop"),
            Step::AskAgain { question } => {
                self.presses_in_the_chat(Some(question), |label| label == "Ask again")
            }
            Step::UseDraft { question } => self.presses_in_the_chat(Some(question), is_a_draft),
            Step::Wait { ms } => self.desk.passes(*ms),
            _ => self.its_daemon(step),
        }
    }

    fn accepts(&mut self, on: bool) -> Outcome {
        let Some(accept) = self.desk.find_id("run-accept") else {
            // Nothing is accepted where nothing is asked.
            return if on {
                Err("nothing asks to be accepted".to_string())
            } else {
                Ok(())
            };
        };
        if accept.on != on {
            self.desk.click("run-accept")?;
        }
        same(&self.desk.at("run-accept")?.on, &on)
    }

    // What the daemon answers or says by itself.

    fn its_daemon(&mut self, step: &Step) -> Outcome {
        let daemon = std::sync::Arc::clone(&self.desk.daemon);
        match step {
            Step::RunMoves { to } => {
                daemon.goes_to(to)?;
                let run = daemon.served().at.run.clone();
                daemon.push_run(&run)?;
            }
            Step::LateAnswer { of } => daemon.push_run(&self.script.moment(of)?.run)?,
            Step::HoldReads {} => daemon.served().holds = true,
            Step::AnswerReads { as_at } => {
                let now = daemon.served().at.clone();
                if let Some(then) = as_at {
                    daemon.goes_to(then)?;
                }
                daemon.answer_reads();
                daemon.served().at = now;
            }
            Step::FailReads { fix } => daemon.fail_reads(fix),
            Step::Link { state, reason } => return self.links(*state, reason),
            Step::WordsWouldGo(words) => {
                daemon.answer(&[Method::DecisionGet], |params| {
                    let asked: DecisionGetParams = serde_json::from_value(params.clone())
                        .map_err(|error| error.to_string())?;
                    let served = daemon.served();
                    let view = served.at.read_with_words(&asked.decision_id, words)?;
                    Ok(json!(view))
                })?;
            }
            Step::GrantWouldDo { preview } => {
                let preview = daemon.script().preview(preview)?;
                daemon.answer(&[Method::RunGrantPreview], |_| Ok(json!(preview)))?;
            }
            Step::AcceptMessage {} => {
                daemon.answer(&[Method::SessionSteer], |_| Ok(json!({ "ok": true })))?;
            }
            Step::NoteKept { to } => {
                daemon.goes_to(to)?;
                daemon.answer(&[Method::DecisionNote], |params| {
                    let noted: DecisionNoteParams = serde_json::from_value(params.clone())
                        .map_err(|error| error.to_string())?;
                    let served = daemon.served();
                    Ok(json!(served.at.decision(&noted.decision_id)?))
                })?;
            }
            Step::Refuse { code, fix } => daemon.refuse(refusal(*code, fix))?,
            Step::Answered {
                to,
                granted,
                picked,
                warnings,
            } => {
                let run = daemon.goes_to(to)?;
                daemon.answer(&[Method::DecisionResolve], |_| {
                    Ok(json!({
                        "run": run,
                        "rebound": [],
                        "granted": granted,
                        "picked": picked,
                        "warnings": warnings,
                    }))
                })?;
            }
            Step::Resumed {
                to,
                model,
                warnings,
            } => {
                let run = daemon.goes_to(to)?;
                daemon.answer(&[Method::RunResume], |_| {
                    Ok(json!({ "run": run, "model": model, "warnings": warnings }))
                })?;
            }
            Step::Acted { to } => {
                let run = daemon.goes_to(to)?;
                let acts = [Method::RunStop, Method::RunClose, Method::RunSync];
                daemon.answer(&acts, |_| Ok(run))?;
            }
            Step::Granted { to, granted } => {
                let run = daemon.goes_to(to)?;
                daemon.answer(&[Method::RunGrant], |_| {
                    Ok(json!({ "run": run, "granted": granted }))
                })?;
            }
            Step::Interrupted {} => {
                daemon.answer(&[Method::SessionInterrupt], |_| Ok(json!({ "ok": true })))?;
            }
            Step::Deleted {} => {
                daemon.answer(&[Method::RunDelete], |params| {
                    Ok(json!({
                        "deleted": true,
                        "run_id": params["run_id"],
                        "removed_trees": [],
                        "removed_blobs": 0,
                        "reclaimed_bytes": 0,
                    }))
                })?;
            }
            Step::Started { run, warnings } => {
                let mut started = json!(daemon.served().at.run);
                started["id"] = json!(run);
                started["warnings"] = json!(warnings);
                daemon.answer(&[Method::RunStart], |_| Ok(started))?;
            }
            Step::Keeps { session, voice } => {
                (daemon.served().voices).insert(session.clone(), voice.clone());
            }
            Step::Hears { frames } => {
                for frame in frames {
                    daemon.push_voice(frame.clone())?;
                }
            }
            Step::Lags {} => daemon.push_lag()?,
            Step::ChatIs { chat } => {
                if !daemon.chat_is(chat)? && self.desk.shows("run-close-chat") {
                    // Nobody here asked for it, and a window reads its chat again at each moment of
                    // the run. This one passes, and leaves the run where the case has it.
                    let moment = daemon.moves_to("A moment that passes")?;
                    self.desk.settle()?;
                    daemon.chat_is_read();
                    self.desk.settle()?;
                    daemon.moves_to(&moment)?;
                }
            }
            Step::ChatRefuses { code, fix } => {
                daemon.refuse_the_question(refusal(*code, fix))?;
            }
            _ => return self.observe(step),
        }
        self.desk.settle()
    }

    fn links(&mut self, state: ScriptLink, reason: &str) -> Outcome {
        let maintenance = (state == ScriptLink::Maintenance).then(|| reason.to_string());
        let daemon = std::sync::Arc::clone(&self.desk.daemon);
        let caught_up = std::mem::take(&mut self.catches_up) && state == ScriptLink::Online;
        if state == ScriptLink::Resyncing {
            // Only a window that lost the daemon catches up when it is back.
            self.links(ScriptLink::Offline, "")?;
            daemon.served().holds = true;
            self.catches_up = true;
        }
        daemon.served().maintenance.clone_from(&maintenance);
        if state == ScriptLink::Online && !caught_up {
            daemon.returns();
        }
        let reaches = match state {
            ScriptLink::Offline => {
                ConnectionState::Disconnected(DaemonProblem::offline("The connection dropped."))
            }
            ScriptLink::Online | ScriptLink::Maintenance | ScriptLink::Resyncing => {
                ConnectionState::Connected
            }
        };
        let store = self.desk.store.clone();
        store.update(&mut self.desk.cx, |s, cx| {
            s.connection_state = reaches;
            s.maintenance_reason = maintenance;
            cx.notify();
        });
        self.desk.settle()?;
        if caught_up {
            daemon.served().holds = false;
            daemon.answer_reads();
        }
        if matches!(state, ScriptLink::Offline | ScriptLink::Maintenance) {
            daemon.drops();
        }
        self.desk.settle()
    }

    // What the window asked for.

    fn taken(&self, method: Method) -> Outcome<Value> {
        let sent = self.desk.daemon.served().sent.pop_front();
        match sent {
            Some(Sent { method: of, params }) if of == method => Ok(params),
            Some(other) => Err(format!("the window sent {other:?}")),
            None => Err("the window sent nothing".to_string()),
        }
    }

    /// Whether `params` send `text` to an agent once more, under the key it had before.
    fn went(&self, text: &str, params: &Value) -> Outcome<bool> {
        let key = params["idempotency_key"].as_str();
        let key = key.ok_or("it has no key")?;
        let mut served = self.desk.daemon.served();
        let at = served.at.clone();
        Ok(served.words.went(text, key, &at))
    }

    fn nothing_sent(&self) -> Outcome {
        let sent = self.desk.daemon.served().sent.clone();
        if sent.is_empty() {
            Ok(())
        } else {
            Err(format!("the window sent {sent:?}"))
        }
    }

    fn observe(&mut self, step: &Step) -> Outcome {
        let said = |of: &Value| of.as_str().map(str::to_string);
        let notes = |of: &Value| -> Outcome<Vec<PartNote>> {
            if of.is_null() {
                return Ok(Vec::new());
            }
            serde_json::from_value(of.clone()).map_err(|error| error.to_string())
        };
        match step {
            Step::ReadsSent { methods } => {
                let mut reads = std::mem::take(&mut self.desk.daemon.served().reads);
                let mut methods = methods.clone();
                reads.sort();
                methods.sort();
                same(&reads, &methods)
            }
            Step::WordsRead {
                text,
                notes: stated,
            } => {
                let params = self.taken(Method::DecisionGet)?;
                same(&said(&params["text"]), text)?;
                same(&notes(&params["notes"])?, stated)
            }
            Step::MessageSent {
                session,
                text,
                again,
            } => {
                let params = self.taken(Method::SessionSteer)?;
                same(&params["session_id"], &json!(session))?;
                same(&params["message"], &json!(text))?;
                same(&self.went(text, &params)?, again)
            }
            Step::NoteSent {
                part,
                passage,
                text,
            } => {
                let params = self.taken(Method::DecisionNote)?;
                same(&params["part"], &json!(part))?;
                same(&params["passage"], &json!(passage))?;
                same(&params["text"], &json!(text))
            }
            Step::AnswerSent(answer) => {
                let params = self.taken(Method::DecisionResolve)?;
                let read = |error: serde_json::Error| error.to_string();
                let answers = match &params["answers"] {
                    Value::Null => BTreeMap::new(),
                    given => serde_json::from_value(given.clone()).map_err(read)?,
                };
                let sent = SentAnswer {
                    decision: serde_json::from_value(params["decision_id"].clone())
                        .map_err(read)?,
                    option: said(&params["option"]).unwrap_or_default(),
                    text: said(&params["text"]),
                    notes: notes(&params["notes"])?,
                    answers,
                    model: model_of(&params)?,
                    outside_plan: serde_json::from_value(params["outside_plan"].clone())
                        .map_err(read)?,
                    revision: params["expected_revision"].as_u64().unwrap_or_default(),
                };
                same(&sent, answer)
            }
            Step::InterruptSent { session, text } => {
                let params = self.taken(Method::SessionInterrupt)?;
                same(&params["session_id"], &json!(session))?;
                same(&said(&params["message"]), text)?;
                match text {
                    Some(text) => self.went(text, &params).map(drop),
                    None => same(&said(&params["idempotency_key"]), &None),
                }
            }
            Step::ActSent {
                method,
                model,
                force,
            } => {
                let sent = self.desk.daemon.served().sent.pop_front();
                let sent = sent.ok_or("the window sent nothing")?;
                same(&sent.method.name(), &method.as_str())?;
                same(&model_of(&sent.params)?, model)?;
                same(&(sent.params["force"] == true), force)
            }
            Step::GrantRead { cap, node, text } => {
                // A person writes an amount letter by letter, and picks a limit before its step.
                self.desk.daemon.lets_go(Method::RunGrantPreview, |params| {
                    let (written, whole) = (said(&params["text"]), text.as_deref());
                    let written = written.as_deref().unwrap_or_default();
                    let is_begun =
                        whole.is_some_and(|whole| written != whole && whole.starts_with(written));
                    is_begun || (node.is_some() && params["node"].is_null())
                });
                let params = self.taken(Method::RunGrantPreview)?;
                same(&params["cap"], &json!(cap))?;
                same(&params["node"], &json!(node))?;
                same(&said(&params["text"]), text)
            }
            Step::GrantSent { cap, amount, node } => {
                let params = self.taken(Method::RunGrant)?;
                same(&params["cap"], &json!(cap))?;
                same(&params["amount"], &json!(amount))?;
                same(&params["node"], &json!(node))
            }
            Step::StartSent { request, again } => {
                let params = self.taken(Method::RunStart)?;
                {
                    let run = &self.desk.daemon.served().at.run;
                    same(&params["follows"], &json!(run.id))?;
                    same(&params["workflow"], &json!(run.workflow))?;
                    same(&params["project"], &json!(run.project))?;
                }
                same(&params["request"], &json!(request))?;
                let key = said(&params["idempotency_key"]);
                if key.is_none() {
                    return Err("the start has no key".to_string());
                }
                same(&(key == self.start_key), again)?;
                self.start_key = key;
                Ok(())
            }
            Step::QuestionSent { question, about } => {
                let params = self.taken(Method::SideChatAsk)?;
                same(&params["question"], &json!(question))?;
                same(&said(&params["about"]["label"]), about)
            }
            Step::StopChatSent {} => self.taken(Method::SideChatStop).map(drop),
            Step::NothingSent {} => self.nothing_sent(),
            Step::ChatWaits { waits } => same(&self.desk.daemon.chat_waits(), waits),
            Step::MarkedOpened { places } => {
                let mut opened = self.desk.daemon.served().opened.clone();
                let mut places = places.clone();
                opened.sort();
                places.sort();
                same(&opened, &places)
            }
            Step::FocusOn { at } => self.focus_is_on(*at),
            Step::ScreenOpens { opens } => self.opens(opens),
            _ => self.shows(step),
        }
    }

    fn focus_is_on(&mut self, at: ShownFocus) -> Outcome {
        let focused = self.desk.focused()?;
        let is_there = match at {
            ShownFocus::Text => focused.role == "MultilineTextInput" && focused.is_under("run-box"),
            ShownFocus::Confirmation => focused.id == "run-confirmation",
            ShownFocus::ChatText => focused.is_text() && focused.is_under("run-side-chat-pane"),
        };
        if is_there {
            Ok(())
        } else {
            Err(format!("the focus is on {focused:?}"))
        }
    }

    fn opens(&mut self, opens: &ShownOpens) -> Outcome {
        match opens {
            ShownOpens::Run { id: run, warnings } => {
                let active = |s: &yunta_desktop::DesktopStore| s.active_session_id.clone();
                let shown = self.desk.store.read_with(&self.desk.cx, |s, _| active(s));
                same(&shown.as_str(), &run.as_str())?;
                let done = labels(self.numbered("run-done-"));
                stated("warnings", done, Some(&heard(warnings)))?;
                // What follows is about the run this one started from.
                self.desk.goes_to_the_run(&self.run.clone())
            }
            ShownOpens::NewRun(request) => {
                self.is_here = false;
                self.desk.at("new-run-title")?;
                let holds = |at: &Painted| at.is_text() && at.value == *request;
                self.desk
                    .find(holds)
                    .map(drop)
                    .ok_or_else(|| "no text of New run holds what the person wrote".to_string())
            }
            ShownOpens::Runs => {
                self.is_here = false;
                let runs = self.desk.store.read_with(&self.desk.cx, |s, _| {
                    let tab = s.active_session().and_then(|session| session.active_tab());
                    let section = tab.map(|tab| &tab.kind);
                    matches!(
                        section,
                        Some(TabKind::FactoryView {
                            section: FactorySection::Runs
                        })
                    )
                });
                same(&runs, &true)
            }
            ShownOpens::Usage => same(&self.desk.at("run-record-usage")?.on, &true),
        }
    }

    // What the window shows.

    fn shows(&mut self, step: &Step) -> Outcome {
        match step {
            Step::HeaderShows(header) => self.header_shows(header),
            Step::MeterShows(stated) => self.meter_shows("run-usage-button", stated),
            Step::NoMeter {} => same(&self.desk.shows("run-usage-button"), &false),
            Step::UsageCardShows(stated) => self.usage_card_shows(stated),
            Step::NoUsageCard {} => same(&self.desk.shows("run-usage-card"), &false),
            Step::StepAmount { entry, says, level } => self.step_amount(entry, says, *level),
            Step::QuoteOffers(offer) => {
                let act = self.act_on_the_place(&offer.place(), "Quote")?;
                let label = act.map(|act| act.label);
                same(&label.unwrap_or_default(), &offer.says)
            }
            Step::BoxShows(stated) => self.box_shows(stated),
            Step::NoBox { words } => {
                if let Some(text) = self.text(true) {
                    // The run is on its way: a text nobody can write in yet, with nothing to say.
                    same(&text.value.as_str(), &"")?;
                    let bar = self.desk.find(is_of_the_bar);
                    if let Some(button) = bar {
                        return Err(format!("the box offers {button:?}"));
                    }
                }
                same(&self.desk.label("run-read-only"), words)
            }
            Step::ModelsOpen { open } => same(&self.desk.shows("model-list"), open),
            Step::ConfirmationShows(stated) => self.confirmation_shows(stated),
            Step::WaitingShows { decisions } => {
                self.uncovers()?;
                let painted = self.desk.painted().into_iter();
                let waiting: Vec<Painted> =
                    painted.filter(|at| at.id.ends_with("/waits")).collect();
                let told = decisions.iter().map(|waits| {
                    let says = [waits.detail.as_str(), waits.caution.as_str()];
                    let says = says.into_iter().filter(|says| !says.is_empty());
                    let (role, label) = if waits.answerable {
                        ("Button", format!("{ANSWER}: {}", waits.question))
                    } else {
                        ("Note", waits.question.clone())
                    };
                    (role.to_string(), label, says.collect::<Vec<_>>().join("\n"))
                });
                let shown = waiting
                    .into_iter()
                    .map(|at| (at.role, at.label, at.description));
                same(&shown.collect::<Vec<_>>(), &told.collect())
            }
            Step::QuestionsShow {
                decision,
                answered,
                rows,
            } => self.questions_show(decision, answered, rows),
            Step::OutgoingShows { messages } => {
                self.uncovers()?;
                let painted = self.desk.painted().into_iter();
                let texts = painted.filter(|at| at.id.starts_with("on-its-way/"));
                let texts: Vec<Painted> = texts.filter(|at| at.id.ends_with("#0")).collect();
                let mut shown = Vec::new();
                for text in texts {
                    let under = format!("{}/under/", text.id.trim_end_matches("#0"));
                    let presses = labels(self.numbered(&under));
                    shown.push(ShownMessage {
                        text: text.label,
                        says: self.desk.label(&format!("{under}words/0")),
                        sends_again: presses.iter().any(|label| label == SEND_AGAIN),
                    });
                }
                same(&shown, messages)
            }
            Step::ThreadStartsAt { entry } => self.thread_starts_at(entry),
            Step::EntrySays { entry, lines } => self.entry_says(entry, lines),
            Step::SessionSays {
                session,
                said,
                further_back,
            } => {
                let entry = self.entry_of_session(session)?;
                same(&self.said(&entry, session, said)?, said)?;
                let row = format!("{entry}/{session}");
                same(&self.desk.shows(&format!("{row}/before")), further_back)
            }
            Step::LiveLineSays {
                session,
                does,
                beat,
            } => {
                let row = format!("{}/{session}", self.entry_of_session(session)?);
                let live = self.desk.at(&format!("{row}/live"))?;
                let does = if does.is_empty() { "Working" } else { does };
                same(
                    &(live.label.as_str(), live.description.as_str()),
                    &(does, beat),
                )
            }
            Step::ChatShows { rows } => {
                let shown = self.chat();
                same(&shown, rows)
            }
            Step::ChatBoxShows(stated) => self.chat_box_shows(stated),
            other => Err(format!("the driver does not run {other:?}")),
        }
    }

    fn header_shows(&mut self, header: &ShownHeader) -> Outcome {
        let status = self.desk.at("run-status")?;
        // The step the run is in is told after it, or alone when the standing says it all.
        let calm = status.description.rsplit_once(". ");
        let calm = calm.map_or("", |(calm, _)| calm).to_string();
        stated("title", self.desk.label("run-title"), header.title.as_ref())?;
        stated("standing", status.label, header.standing.as_ref())?;
        stated("calm", calm, header.calm.as_ref())?;
        let lines = labels(self.numbered("run-line-"));
        stated("lines", lines, header.lines.as_ref())?;
        if let Some(menu) = &header.menu {
            let mut expected = vec!["Record".to_string()];
            expected.extend_from_slice(menu);
            same(&self.desk.reads_offers("run-menu")?, &expected)?;
        }
        Ok(())
    }

    // What the run uses.

    fn meter_shows(&mut self, whose: &str, stated: &ShownMeter) -> Outcome {
        same(&self.desk.level_of(whose), &stated.level)?;
        let meter = self.desk.at(whose)?;
        let says = read_aloud(&meter);
        let beside = stated.aside.iter().filter(|aside| !aside.is_empty());
        let seen = beside.fold(stated.amount.clone(), |seen, aside| {
            format!("{seen} {aside}")
        });
        let holds = |left: &String| {
            if left.is_empty() {
                !says.ends_with(" left") && !says.ends_with(" over")
            } else {
                says.ends_with(left)
            }
        };
        let reads = stated.reader.as_ref().is_none_or(|reader| reader == says);
        if starts_with(says, &seen) && stated.left.as_ref().is_none_or(holds) && reads {
            Ok(())
        } else {
            Err(format!("the meter says `{says}`"))
        }
    }

    fn usage_card_shows(&mut self, it: &ShownUsageCard) -> Outcome {
        const PARTS: [&str; 5] = ["Spent", "In progress", "Reserved", "Left", "Limit"];
        self.desk.at("run-usage-card")?;
        if let Some(meter) = &it.meter {
            self.meter_shows("run-usage-meter", meter)?;
        }
        let parts = self.desk.painted().into_iter();
        let parts = parts.filter(|at| at.is_under("run-usage-body"));
        let parts = parts.filter(|at| PARTS.contains(&at.id.as_str()));
        stated("parts", labels(parts.collect()), it.parts.as_ref())?;
        let models = it.models.as_ref().map(|models| {
            let heard = models.iter().map(|used| {
                let open = Some(&used.in_progress).filter(|open| !open.is_empty());
                let open = open.map(|open| format!(", {open}")).unwrap_or_default();
                format!("{} {}{open}, {}", used.provider, used.model, used.used)
            });
            heard.collect::<Vec<_>>()
        });
        let shown = labels(self.numbered("run-usage-model-"));
        stated("models", shown, models.as_ref())?;
        if let Some(plans) = &it.plans {
            let shown = self.numbered("run-usage-plan-");
            same(&shown.len(), &plans.len())?;
            for (at, plan) in shown.iter().zip(plans) {
                same(&at.label, &format!("{}, {}", plan.provider, plan.name))?;
                let (used, resets) = match at.value.split_once(". Resets ") {
                    Some((used, when)) => (used, !when.is_empty()),
                    None => (at.value.as_str(), false),
                };
                same(&used, &plan.used.as_str())?;
                same(&resets, &plan.resets_at.is_some())?;
                same(&self.desk.level_of(&at.id), &plan.level)?;
            }
        }
        let who_pays = self.desk.label("run-who-pays");
        stated("who pays", who_pays, it.who_pays.as_ref())?;
        let raises = self.desk.shows("run-raise-the-limit");
        stated("raises the limit", raises, it.raises_the_limit.as_ref())
    }

    fn step_amount(&mut self, entry: &str, says: &str, level: Option<MeterLevel>) -> Outcome {
        self.uncovers()?;
        let row = self.desk.at(entry)?;
        let used = format!("{entry}/used");
        same(&self.desk.bounds(&used).is_some(), &!says.is_empty())?;
        let mut told = row.description.split(", ");
        if !says.is_empty() && !told.any(|told| told == says) {
            return Err(format!("the row says `{}`", row.description));
        }
        let clear = self.desk.bounds(&format!("{used}/clear")).is_some();
        let shown =
            Some(self.desk.level_of(&used)).filter(|level| clear || *level != MeterLevel::Clear);
        same(&shown, &level)
    }

    /// How much of the bar of `meter` goes from `from` to `to`, in the unit of its limit: `stated`
    /// when it is within a pixel of that.
    fn on_the_bar(&mut self, meter: &str, from: Pixels, to: Pixels, stated: u64) -> Outcome<u64> {
        let bar = self.desk.bounds(meter);
        let bar = bar.ok_or_else(|| format!("`{meter}` has no bar"))?;
        let limit = limit_in(read_aloud(&self.desk.at(meter)?))?;
        // Past the limit the whole bar is what was used, and a mark says where the limit is.
        let mark = self.desk.bounds("meter-limit").map(|mark| mark.center());
        let mark = mark.filter(|mark| bar.contains(mark));
        let ends = mark.map_or(bar.right(), |mark| mark.x);
        let pixel = limit / f32::from(ends - bar.left());
        let shown = f32::from(to - from) * pixel;
        Ok(if (shown - stated as f32).abs() <= pixel {
            stated
        } else {
            shown as u64
        })
    }

    /// Where the amount leaves the limit. What `stated` leaves out is read whole.
    fn new_limit(&mut self, stated: Option<&ShownNewLimit>) -> Outcome<ShownNewLimit> {
        const METER: &str = "run-granted-meter";
        let line = self.desk.label("run-granted-line");
        if line.is_empty() {
            return Ok(ShownNewLimit::default());
        }
        let meter = self.desk.find_id(METER);
        let amount = meter.map(|meter| read_aloud(&meter).to_string());
        let mut was = None;
        if let Some(mark) = self.desk.bounds("meter-was") {
            let bar = self.desk.bounds(METER).ok_or("the mark is on no bar")?;
            let stated = stated.and_then(|stated| stated.was).unwrap_or_default();
            was = Some(self.on_the_bar(METER, bar.left(), mark.center().x, stated)?);
        }
        let stated = stated.map(|stated| stated.amount.as_str());
        Ok(ShownNewLimit {
            line,
            amount: the_start(amount.unwrap_or_default(), stated),
            was,
        })
    }

    fn plan_fit(&mut self, stated: &ShownPlanFit) -> Outcome<ShownPlanFit> {
        const METER: &str = "run-fit-meter";
        let title = self.desk.label("run-may-not-fit");
        if title.is_empty() {
            return Ok(ShownPlanFit::default());
        }
        let meter = self.desk.at(METER)?;
        let part = self.desk.bounds("meter-part-expected");
        let part = part.ok_or("the bar has no part that is an estimate")?;
        let expected = self.on_the_bar(METER, part.left(), part.right(), stated.expected)?;
        Ok(ShownPlanFit {
            title,
            line: self.desk.label("run-fit-line"),
            amount: the_start(read_aloud(&meter).to_string(), Some(&stated.amount)),
            expected,
        })
    }

    /// The amount the box or the form has, with the ones to tap and the one that is on.
    fn amounts(&mut self) -> (String, Vec<String>, String) {
        let taps = self.numbered("run-amount-");
        let chosen = taps.iter().find(|tap| tap.on);
        let chosen = chosen.map(|tap| tap.label.clone()).unwrap_or_default();
        let written = self.text(false).map(|text| text.value);
        let written = written.filter(|written| !written.is_empty());
        (
            written.unwrap_or_else(|| chosen.clone()),
            labels(taps),
            chosen,
        )
    }

    fn box_shows(&mut self, it: &ShownBox) -> Outcome {
        if self.desk.shows("run-confirmation") {
            return Err("the box confirms".to_string());
        }
        let text = self.text(true).ok_or("no box is there to write in")?;
        let heading = self.desk.label("run-asks");
        let is_a_choice = self.desk.shows("run-recipient");
        let to = if is_a_choice {
            self.desk.at("run-recipient")?.value
        } else {
            self.desk.label("run-to")
        };
        let says_it_above = |to: &String| {
            !heading.is_empty() && (to.starts_with("Answer ") || to.starts_with("Start "))
        };
        // What the box asks says whom the answer is for, so nothing repeats it.
        if !(to.is_empty() && it.to.as_ref().is_some_and(says_it_above)) {
            stated("to", to.clone(), it.to.as_ref())?;
        }
        let buttons = it.buttons.as_deref().unwrap_or_default();
        let sending = buttons.iter().any(|button| button.label == "Send");
        if it.recipients.is_some() || sending {
            let mut listed = if is_a_choice {
                self.desk.reads_offers("run-recipient")?
            } else {
                Some(to.clone())
                    .filter(|to| !to.is_empty())
                    .into_iter()
                    .collect()
            };
            if sending {
                let asks = buttons
                    .iter()
                    .find(|button| button.label == "Ask in side chat");
                let private = asks.is_some_and(|button| button.main);
                same(&(to == "Side chat"), &private)?;
                if asks.is_some() {
                    same(&listed.iter().any(|word| word == "Side chat"), &true)?;
                }
                let interrupts = buttons
                    .iter()
                    .any(|button| button.label == "Interrupt turn…");
                same(
                    &listed.iter().any(|word| word == "Interrupt turn…"),
                    &(interrupts && !private),
                )?;
            }
            listed.retain(|label| !matches!(label.as_str(), "Side chat" | "Interrupt turn…"));
            stated("recipients", listed, it.recipients.as_ref())?;
        }
        let done = labels(self.numbered("run-done-"));
        stated("done", done, it.done.as_deref().map(heard).as_ref())?;
        stated("heading", heading, it.heading.as_ref())?;
        let leeway = self.desk.label("run-leeway");
        stated("leeway", leeway, it.leeway.as_ref())?;
        stated("leeway_options", self.ways(), it.leeway_options.as_ref())?;
        stated("asks", self.asks(), it.asks.as_ref())?;
        let details = labels(self.numbered("run-asks-more-"));
        stated(
            "details",
            details,
            it.details.as_deref().map(heard).as_ref(),
        )?;
        let unchecked = labels(self.numbered("run-asks-inputs-"));
        let given = it.unchecked_inputs.as_ref().map(inputs);
        stated("unchecked inputs", unchecked, given.as_ref())?;
        let which = self.desk.label("run-which-decision");
        stated("which", which, it.which.as_ref())?;
        let (amount, amounts, chosen) = self.amounts();
        stated("amount", amount, it.amount.as_ref())?;
        stated("amounts", amounts, it.amounts.as_ref())?;
        stated("chosen", chosen, it.chosen.as_ref())?;
        let new_limit = self.new_limit(it.new_limit.as_ref())?;
        stated("new limit", new_limit, it.new_limit.as_ref())?;
        if let Some(fit) = &it.may_not_fit {
            same(&self.plan_fit(fit)?, fit)?;
        }
        let notes = self.notes()?;
        stated("notes", notes, it.notes.as_ref())?;
        let quote = self.desk.label("run-quote");
        stated("quote", quote, it.quote.as_ref())?;
        stated("text", text.value, it.text.as_ref())?;
        stated("placeholder", text.placeholder, it.placeholder.as_ref())?;
        let note = self.desk.label("run-from");
        stated("note", note, it.note.as_ref())?;
        let bar = shown_buttons(&self.desk.painted());
        if let Some(off) = &it.off {
            self.box_is_off(off, &bar)?;
        }
        let expected = it.buttons.as_ref().map(|buttons| {
            buttons
                .iter()
                .filter(|button| !sending || button.main)
                .cloned()
                .collect()
        });
        stated("buttons", bar, expected.as_ref())?;
        let mut why = labels(self.numbered("run-why-"));
        // The reason that holds the whole box stands in the same place.
        why.retain(|why| Some(why) != it.off.as_ref());
        stated("why off", why, it.why_off.as_deref().map(heard).as_ref())
    }

    /// Presses the words of the box that open the ways the run can go, unless they are so already.
    fn shows_the_ways(&mut self, open: bool) -> Outcome {
        const WORDS: &str = "run-leeway-opens";
        if self.desk.at(WORDS)?.open != open {
            self.desk.click(WORDS)?;
        }
        same(&self.desk.at(WORDS)?.open, &open)
    }

    /// The ways the run can go, while they are open. What an option says and why it is blocked are
    /// heard one after the other.
    fn ways(&mut self) -> Vec<ShownLeeway> {
        let ways = self.desk.painted().into_iter();
        let ways = ways.filter(|at| at.id.starts_with(A_WAY));
        let shown = |way: Painted| {
            let mut heard = way.description.lines().map(str::to_string);
            ShownLeeway {
                name: way.label,
                says: heard.next().unwrap_or_default(),
                picked: way.on,
                blocked: heard.next(),
            }
        };
        ways.map(shown).collect()
    }

    /// The sign beside what the box asks, or nothing while it asks nothing.
    fn asks(&mut self) -> ShownAsks {
        let signs = [
            ("run-asks-decision", ShownAsks::Decision),
            ("run-asks-questions", ShownAsks::Questions),
            ("run-asks-failure", ShownAsks::Failure),
        ];
        let sign = signs
            .into_iter()
            .find(|(sign, _)| self.desk.bounds(sign).is_some());
        sign.map_or(ShownAsks::Nothing, |(_, asks)| asks)
    }

    /// Whether every button is off by one reason, which the window says once.
    fn box_is_off(&mut self, off: &str, bar: &[ShownButton]) -> Outcome {
        let says = self.desk.label("run-why-0");
        let all = |why: &str| bar.iter().all(|button| button.off.as_deref() == Some(why));
        let is_off = match off {
            // One button that is off by itself is what the case says of that button.
            "" => bar.len() < 2 || says.is_empty() || !all(&says),
            off => all(off),
        };
        if !is_off {
            return Err(format!("off: the box says `{says}` over {bar:?}"));
        }
        if off.is_empty() {
            return Ok(());
        }
        // The title can say the same of a connection that is back, over its own row.
        let mut why = labels(self.numbered("run-why-"));
        why.retain(|why| why == off);
        same(&why.len(), &1)
    }

    fn notes(&mut self) -> Outcome<Vec<ShownNote>> {
        let mut notes = Vec::new();
        for note in self.numbered("run-note-") {
            let (place, words) = note_of(&note.label)?;
            notes.push(ShownNote {
                place,
                words,
                says: self.desk.label(&format!("{}-says-0", note.id)),
                editable: self.desk.shows(&format!("{}-remove", note.id)),
            });
        }
        Ok(notes)
    }

    fn confirmation_shows(&mut self, it: &ShownConfirmation) -> Outcome {
        self.desk.at("run-confirmation")?;
        let title = self.desk.label("run-confirmation-title");
        stated("title", title, it.title.as_ref())?;
        let lines = labels(self.numbered("run-confirms-"));
        stated("lines", lines, it.lines.as_ref())?;
        let unchecked = labels(self.numbered("run-confirms-inputs-"));
        let given = it.unchecked_inputs.as_ref().map(inputs);
        stated("unchecked inputs", unchecked, given.as_ref())?;
        let answers = labels(self.numbered("run-confirms-answer-"));
        stated("answers", answers, it.answers.as_ref())?;
        let mut notes = Vec::new();
        for note in self.numbered("run-going-") {
            let (place, words) = note_of(&note.label)?;
            let warning = self.desk.label(&format!("{}-1", note.id));
            notes.push(ShownGoing {
                place,
                words,
                goes: self.desk.label(&format!("{}-0", note.id)),
                warning: Some(warning).filter(|warning| !warning.is_empty()),
            });
        }
        stated("notes", notes, it.notes.as_ref())?;
        let unopened = labels(self.numbered("run-unopened-"));
        stated("unopened", unopened, it.unopened.as_ref())?;
        let accepted = self.desk.find_id("run-accept");
        let accepted = accepted.is_some_and(|accept| accept.on);
        stated("accepted", accepted, it.accepted.as_ref())?;
        let new_limit = self.new_limit(it.new_limit.as_ref())?;
        stated("new limit", new_limit, it.new_limit.as_ref())?;
        if let Some(limit) = &it.limit {
            same(&self.limit(limit)?, limit)?;
        }
        let signs = self.desk.label("run-signs");
        stated("signs", signs, it.signs.as_ref())?;
        let reads_again = self.desk.shows("run-read-again");
        stated("reads again", reads_again, it.reads_again.as_ref())?;
        let refused = self.desk.label("run-refused");
        stated("refused", refused, it.refused.as_ref())?;
        if reads_again {
            let again = self.desk.at("run-read-again")?;
            stated("confirm", again.label, it.confirm.as_ref())?;
            return stated("blocked", again.description, it.blocked.as_ref());
        }
        let confirm = self.desk.at("run-confirm")?;
        stated("confirm", confirm.label, it.confirm.as_ref())?;
        stated("blocked", confirm.description, it.blocked.as_ref())
    }

    fn limit(&mut self, it: &ShownLimit) -> Outcome<ShownLimit> {
        let cap = self.desk.at("run-limit-cap")?.value;
        let named = CAPS.iter().find(|(_, label)| *label == cap);
        let (cap, _) = named.ok_or_else(|| format!("no limit is called `{cap}`"))?;
        let caps = match &it.caps {
            Some(_) => Some(self.desk.reads_offers("run-limit-cap")?),
            None => None,
        };
        let field = self.text(false).ok_or("no amount is asked for")?;
        let (amount, amounts, chosen) = self.amounts();
        let example = if field.placeholder == ANOTHER_AMOUNT {
            it.placeholder.clone()
        } else {
            field.placeholder
        };
        let nodes = if self.desk.shows("run-limit-node") {
            let whole = 1;
            let nodes = self.desk.reads_offers("run-limit-node")?;
            nodes.iter().skip(whole).map(|node| node.parse()).collect()
        } else {
            Ok(Vec::new())
        };
        Ok(ShownLimit {
            cap: *cap,
            caps,
            amount,
            amounts,
            chosen,
            new_limit: self.new_limit(Some(&it.new_limit))?,
            placeholder: example,
            nodes: nodes.map_err(|_| "a step has no such name")?,
        })
    }

    fn questions_show(
        &mut self,
        decision: &DecisionId,
        answered: &str,
        rows: &[ShownQuestion],
    ) -> Outcome {
        self.uncovers()?;
        let entry = self.entry_of_decision(decision)?;
        let count = self.desk.at(&format!("{entry}/title/filled"))?;
        let painted = count.label.split(' ').next().unwrap_or_default();
        same(&painted, &answered)?;
        let of_card = format!("{entry}/question:");
        let painted = self.desk.painted();
        let mut shown = Vec::new();
        for at in &painted {
            if at.is_text() && at.is_under("run-thread") {
                shown.push(ShownQuestion {
                    text: at.label.clone(),
                    answer: at.value.clone(),
                    says: at.placeholder.clone(),
                });
            } else if at.role == "RadioGroup" && at.id.starts_with(&of_card) {
                let mut values = painted.iter().filter(|value| value.is_under(&at.id));
                let answer = values.find(|value| value.on);
                shown.push(ShownQuestion {
                    text: at.label.clone(),
                    answer: answer.map(|value| value.label.clone()).unwrap_or_default(),
                    says: at.description.clone(),
                });
            }
        }
        same(&shown.as_slice(), &rows)
    }

    fn thread_starts_at(&mut self, entry: &str) -> Outcome {
        let thread = self.desk.bounds("run-thread").ok_or("no thread is there")?;
        let painted = self.desk.painted().into_iter();
        let is_of_it = |id: &str| {
            let rest = id.strip_prefix(entry);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '#']))
        };
        let first = painted
            .filter(|at| at.is_under("run-thread"))
            .find(|at| is_of_it(&at.id));
        let first = first.ok_or("the entry is not in sight")?;
        // What is painted in a row has the name of the row, and its own after it.
        let row_of = |at: &Painted| format!("row:{}", at.id.split('#').next().unwrap_or_default());
        let row = self
            .desk
            .bounds(&row_of(&first))
            .ok_or("its first row has no place")?;
        let under = f32::from(row.top() - thread.top());
        // Nothing comes after the end: what fits whole over it stands where it can.
        let rows = self.desk.painted().into_iter();
        let rows = rows.filter(|at| at.is_under("run-thread"));
        let rows: Vec<String> = rows.map(|at| row_of(&at)).collect();
        let ends = rows
            .iter()
            .filter_map(|row| self.desk.bounds(row))
            .all(|row| row.bottom() <= thread.bottom());
        if !(0.0..20.0).contains(&under) && !(ends && under > 0.) {
            return Err(format!("the entry starts {under} pixels under the top"));
        }
        // What follows reads every row.
        self.desk.is_this_big(WIDE, TALL)
    }

    fn entry_says(&mut self, entry: &str, lines: &[String]) -> Outcome {
        self.uncovers()?;
        let is_of_it = |id: &str| {
            let rest = id.strip_prefix(entry);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '#']))
        };
        let painted = self.desk.painted().into_iter();
        let of_it: Vec<Painted> = painted.filter(|at| is_of_it(&at.id)).collect();
        if of_it.is_empty() {
            return Err("the entry is not painted".to_string());
        }
        if lines.is_empty() {
            let under = of_it.iter().find(|at| at.id.contains("/under/"));
            return under.map_or(Ok(()), |under| Err(format!("under it is {under:?}")));
        }
        let values = format!("{entry}/facts/value/");
        let is_a_value = |at: &&Painted| at.id.starts_with(&values);
        let facts = of_it.iter().filter(is_a_value);
        let facts: Vec<String> = facts.map(|at| at.label.replacen(": ", " ", 1)).collect();
        let ends = matches!(
            (self.desk.daemon.served().at.thread.entries.iter())
                .find(|held| held.id == entry)
                .map(|held| &held.body),
            Some(ThreadEntryBody::Outcome { .. })
        );
        if ends {
            return same(&facts.as_slice(), &lines);
        }
        let said: Vec<String> = (of_it.iter())
            .map(|at| format!("{} {}", at.label, at.description))
            .collect();
        for line in lines {
            if !said.iter().any(|it| it.contains(line)) {
                return Err(format!("nothing says `{line}` in {said:?}"));
            }
        }
        Ok(())
    }

    /// What a session said, as `expected` tells it. A group of calls that rests folded opens to
    /// be read and closes again, and one of an agent at work leaves to its live line what it runs.
    fn said(
        &mut self,
        entry: &str,
        session: &SessionId,
        expected: &[ShownSaid],
    ) -> Outcome<Vec<ShownSaid>> {
        let row = format!("{entry}/{session}");
        let talk = format!("{row}/talk#");
        let tools = format!("{row}/tools:");
        let things = self.things(entry, session);
        let is_a_relay = |id: &str| things.iter().any(|(name, relay)| *relay && name == id);
        let mut said: Vec<ShownSaid> = Vec::new();
        let mut last_group = String::new();
        for at in self.desk.painted() {
            if is_a_relay(&at.id) {
                said.push(self.relay(&at)?);
                continue;
            }
            if at.id.starts_with(&row) && at.id.ends_with("/by") {
                match said.last_mut() {
                    Some(ShownSaid::Prose { by, .. }) => *by = Some(at.label),
                    other => return Err(format!("`{}` is after {other:?}", at.label)),
                }
                continue;
            }
            if at.id.starts_with(&talk) {
                // What it said and what a command printed are told apart by the eye.
                let printed = matches!(expected.get(said.len()), Some(ShownSaid::Output { .. }));
                let text = at.label.trim().to_string();
                said.push(if printed {
                    ShownSaid::Output { text, along: None }
                } else {
                    ShownSaid::Prose {
                        text,
                        by: None,
                        along: None,
                    }
                });
                continue;
            }
            let Some(rest) = at.id.strip_prefix(&tools) else {
                continue;
            };
            let seq = rest.split('/').next().unwrap_or_default().to_string();
            if seq == last_group {
                continue;
            }
            let told = match expected.get(said.len()) {
                Some(ShownSaid::Tools { calls, .. }) => calls.clone(),
                _ => Vec::new(),
            };
            said.push(self.tools(&row, &format!("{tools}{seq}"), &told)?);
            last_group = seq;
        }
        // A group of an agent at work whose only call is the one its live line says has no row.
        if let Some(ShownSaid::Tools { summary, calls, .. }) = expected.get(said.len()) {
            if summary.is_empty() && calls.iter().all(|call| call.status == "running") {
                let group = self.tools(&row, "nothing", calls)?;
                said.push(group);
            }
        }
        let lines = self.lines(&row, &things)?;
        for (said, line) in said.iter_mut().zip(lines) {
            match said {
                ShownSaid::Relay { along, .. } => {
                    *along = line.ok_or("a relay has no line")?;
                }
                ShownSaid::Prose { along, .. }
                | ShownSaid::Tools { along, .. }
                | ShownSaid::Output { along, .. } => *along = line,
            }
        }
        Ok(said)
    }

    /// The relay `at`, opened to be read. The list its link leads to is read in Settings, and the
    /// person comes back.
    fn relay(&mut self, at: &Painted) -> Outcome<ShownSaid> {
        same(&at.open, &false)?;
        let (models, label) = at.label.rsplit_once(", ").ok_or("a relay says no reason")?;
        self.desk.click(&at.id)?;
        let sentence = self.desk.label(&format!("{}/why", at.id));
        let link = format!("{}/choose", at.id);
        let choose = if self.desk.shows(&link) {
            same(&self.desk.at(&link)?.label.as_str(), &CHOOSE_WHO_TAKES_OVER)?;
            self.desk.click(&link)?;
            let list = self.desk.at("agent-profile-fallbacks")?.label;
            let agent_profile = list
                .strip_prefix("If ")
                .and_then(|list| list.strip_suffix(" can't run"));
            let agent_profile =
                agent_profile.ok_or_else(|| format!("`{list}` is no list of an agent profile"))?;
            self.desk.press("escape")?;
            self.desk.click(&format!("sidebar-run-{}", self.run))?;
            Some(agent_profile.to_string())
        } else {
            None
        };
        self.desk.click(&at.id)?;
        Ok(ShownSaid::Relay {
            models: signs(models),
            label: label.to_string(),
            sentence,
            choose,
            // Read with the lines of what follows.
            along: ShownAlong::Ends,
        })
    }

    /// The rows that begin each thing `session` said in the step `entry`, and which are relays.
    fn things(&self, entry: &str, session: &SessionId) -> Vec<(String, bool)> {
        let row = format!("{entry}/{session}");
        let talk = self.desk.store.read_with(&self.desk.cx, |s, _| {
            let window = &s.run_screen(&self.run)?.window;
            let mut entries = window.thread()?.entries.iter();
            let step = entries.find(|held| held.id == entry)?;
            let ThreadEntryBody::Step { sessions, .. } = &step.body else {
                return None;
            };
            Some(window.talk(sessions, session))
        });
        let mut told = 0;
        let mut names = Vec::new();
        for line in talk.unwrap_or_default() {
            let said = match line {
                TalkLine::Relay(relay, _) => {
                    let name = format!("{entry}/{}/relay:{}", relay.session, relay.nth);
                    names.push((name, true));
                    continue;
                }
                TalkLine::Said { said, .. } => said,
            };
            let name = match said {
                Said::Prose { seq, .. } => format!("{row}/say:{seq}:0"),
                Said::Output { seq, .. } => format!("{row}/out:{seq}:0"),
                Said::Tools(_) => format!("{row}/tools:{told}"),
            };
            names.push((name, false));
            told += 1;
        }
        names
    }

    /// How far the line of its stretch goes beside each of `things`, by where the eye finds it: it
    /// goes on to the next thing when one line starts where the other ends, and it fades where
    /// nothing says yet what follows.
    fn lines(&mut self, row: &str, things: &[(String, bool)]) -> Outcome<Vec<Option<ShownAlong>>> {
        // From the first to the last pixel of the line beside each thing, and whether it fades.
        let mut beside = Vec::new();
        for (name, is_relay) in things {
            let over = is_relay.then(|| self.desk.bounds(&format!("line-over:{name}")));
            let mut runs: Option<(Pixels, Pixels, bool)> = None;
            let calls = self.numbered(&format!("{name}/"));
            let calls = calls.into_iter().map(|call| call.id);
            for name in std::iter::once(name.clone()).chain(calls) {
                let line = self.desk.bounds(&format!("line:{name}"));
                let fades = self.desk.bounds(&format!("line-fades:{name}"));
                let Some(line) = line.or(fades) else {
                    continue;
                };
                let top = runs.map_or(line.top(), |(top, ..)| top);
                runs = Some((top, line.bottom(), fades.is_some()));
            }
            let top = over.flatten().map(|over| over.top());
            beside.push(runs.map(|(from, to, fades)| (top.unwrap_or(from), to, fades)));
        }
        let live = self.desk.bounds(&format!("line-fades:{row}/live"));
        let after = live.map(|live| (live.top(), live.bottom(), true));
        let next = beside.iter().skip(1).copied().chain([None]);
        let mut lines = Vec::new();
        for (at, (line, next)) in beside.iter().zip(next).enumerate() {
            let is_last = at + 1 == beside.len();
            let goes_to = if is_last { after } else { next };
            let joins = |to: Pixels| goes_to.is_some_and(|(from, ..)| from == to);
            lines.push(line.map(|(_, to, fades)| match (fades, joins(to)) {
                (true, _) => ShownAlong::GoesOn,
                (false, true) if is_last => ShownAlong::GoesOn,
                (false, true) => ShownAlong::Through,
                (false, false) => ShownAlong::Ends,
            }));
        }
        Ok(lines)
    }

    fn tools(&mut self, row: &str, group: &str, told: &[ShownCall]) -> Outcome<ShownSaid> {
        let summary = self.desk.find_id(group);
        let folded = summary.as_ref().is_some_and(|summary| !summary.open);
        if folded {
            self.desk.click(group)?;
        }
        let rows = self.numbered(&format!("{group}/"));
        let mut calls = Vec::new();
        for call in &rows {
            calls.push(shown_call(call)?);
        }
        if folded {
            self.desk.click(group)?;
        }
        let live = self.desk.label(&format!("{row}/live"));
        let is_live = |call: &ShownCall| {
            call.status == "running"
                && live.contains(&call.about)
                && !calls.iter().any(|shown| shown.about == call.about)
        };
        let mut shown = calls.iter().cloned();
        let mut read = Vec::new();
        for call in told {
            if is_live(call) {
                read.push(call.clone());
            } else {
                read.extend(shown.next());
            }
        }
        read.extend(shown);
        Ok(ShownSaid::Tools {
            summary: summary.map(|summary| summary.label).unwrap_or_default(),
            folded,
            calls: read,
            along: None,
        })
    }

    fn chat(&mut self) -> Vec<ShownChatRow> {
        let painted = self.desk.painted();
        let word = |id: String| {
            let found = painted.iter().find(|at| at.id == id);
            found.map(|at| at.label.clone())
        };
        let mut rows = Vec::new();
        for at in 0.. {
            let row = format!("chat-{at}");
            if let Some(words) = word(row.clone()) {
                rows.push(ShownChatRow::Moment { words });
                continue;
            }
            let Some(question) = word(format!("{row}/question#0")) else {
                break;
            };
            let does = format!("{row}/does/");
            let buttons = painted.iter().filter(|at| at.id.starts_with(&does));
            let buttons: Vec<&str> = buttons.map(|at| at.label.as_str()).collect();
            let draft = buttons.iter().find(|label| is_a_draft(label));
            let offers = OFFERS.iter().filter(|offer| buttons.contains(offer));
            rows.push(ShownChatRow::Exchange {
                question,
                about: word(format!("{row}/question/place")),
                reading: word(format!("{row}/reading")),
                answer: word(format!("{row}/answer#0")).unwrap_or_default(),
                by: word(format!("{row}/by")).map(|by| signs(&by)),
                draft: draft.map(ToString::to_string),
                used: word(format!("{row}/used")),
                problem: word(format!("{row}/problem#0")),
                offers: offers.map(ToString::to_string).collect(),
            });
        }
        rows
    }

    fn chat_box_shows(&mut self, it: &ShownChatBox) -> Outcome {
        let about = self.desk.label("run-chat-about");
        stated("about", about, it.about.as_ref())?;
        let text = self.chat_text()?.value;
        stated("text", text, it.text.as_ref())?;
        let suggestions = labels(self.numbered("run-suggestion-"));
        stated("suggestions", suggestions, it.suggestions.as_ref())?;
        // One line says why nothing can be asked, or else who answers and what it cost.
        let says = self.desk.find_id("run-chat-cost").unwrap_or_default();
        let (off, cost) = if says.role == "Alert" {
            (says.label, String::new())
        } else {
            (String::new(), says.label)
        };
        stated("off", off, it.off.as_ref())?;
        let can_ask = self.desk.at("run-chat-ask")?.description.is_empty();
        stated("can_ask", can_ask, it.can_ask.as_ref())?;
        let Some(stated) = &it.cost else {
            return Ok(());
        };
        same(&self.desk.level_of("run-chat-cost"), &stated.level)?;
        let (used, of_a_day) = match stated.amount.strip_suffix(" today") {
            Some(used) => (used, true),
            None => (stated.amount.as_str(), false),
        };
        let parts = [stated.answered_by.as_str(), used];
        let parts: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
        let starts = starts_with(&cost, &parts.join(", "));
        if starts && cost.ends_with(" today") == of_a_day {
            Ok(())
        } else {
            Err(format!("the side chat says it cost `{cost}`"))
        }
    }
}

/// The models of a relay in the signs the eye reads: `Opus 5.6 → Opus 4.8`.
fn signs(spoken: &str) -> String {
    spoken.replace(" then ", " → ").replace(" and ", " + ")
}

/// What an exchange offers whatever its answer is.
const OFFERS: [&str; 3] = ["Stop", "Ask again", "Copy"];

/// Whether a button of an exchange takes its draft: its words say what that does here.
fn is_a_draft(label: &str) -> bool {
    !OFFERS.contains(&label)
}

/// `crates/a, failed, 3 s` in its parts.
fn shown_call(call: &Painted) -> Outcome<ShownCall> {
    const STATUSES: [&str; 4] = ["running", "failed", "done", "incomplete"];
    let parts: Vec<&str> = call.description.split(", ").collect();
    let at = parts.iter().rposition(|part| STATUSES.contains(part));
    let at = at.ok_or_else(|| format!("`{}` has no status", call.description))?;
    let took = parts[at + 1..].join(", ");
    Ok(ShownCall {
        about: parts[..at].join(", "),
        status: parts[at].to_string(),
        took: Some(took).filter(|took| !took.is_empty()),
    })
}
