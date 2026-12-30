//! What a window does that the script every screen runs cannot say: where things stand, what moves
//! under the person who reads, which of several windows answers, and what each run keeps.

use std::cmp::Ordering;
use std::time::Duration;

use gpui::px;
use serde_json::json;
use yunta_desktop::run_window::Evidence;
use yunta_desktop::workspace::StatusNotice;
use yunta_desktop::WindowOrigin;
use yunta_domain::config::{AgentProfileIcon, KnownCli};
use yunta_domain::document::Receipt;
use yunta_domain::id::{Digest, RunId, SessionId, Timestamp};
use yunta_domain::launch::SessionLaunch;
use yunta_domain::outline::{RouteStop, RouteStopKind, StepStanding};
use yunta_domain::session_model::{RelayCause, TookOverView};
use yunta_protocol::methods::{Method, Role};
use yunta_protocol::thread::{
    AddresseeKind, DecisionState, NotInThePlan, ThreadEntry, ThreadEntryBody, VisitState,
};
use yunta_protocol::views::{
    NodeRouteView, Page, RunView, SessionAccounting, SessionView, VoiceMessage,
};
use yunta_render::run_window::{Action, Press};
use yunta_testkit::run_thread::RecordedRun;
use yunta_testkit::run_window::RunWindowScript;

use crate::daemon::{ScriptDaemon, Sent, HOME};
use crate::desk::{primary, Desk, Outcome, Painted, SHORT, TALL, WIDE};

/// The smallest window the app has, in the width and the height a person can drag it to.
pub const SMALLEST: (f32, f32) = (728., 520.);

/// Longer than what a confirmation waits before it can be signed.
const ARMED: i64 = 500;

/// Enough lines for the thread to be several windows long.
const MANY: usize = 80;

/// Enough steps for the route to be several times as wide as the window.
const STEPS: usize = 60;

/// The run, in front of the person, at `moment` of the script.
pub struct Seen {
    pub desk: Desk,
    pub run: RunId,
}

impl Seen {
    pub fn at(moment: &str, height: f32) -> Outcome<Self> {
        Self::after(moment, height, |_| {})
    }

    /// The same, once `prepares` changed what the daemon has.
    pub fn after(moment: &str, height: f32, prepares: impl FnOnce(&ScriptDaemon)) -> Outcome<Self> {
        let mut seen = Self::away(moment, height, prepares)?;
        seen.goes_to_the_run(&seen.run.clone())?;
        Ok(seen)
    }

    /// The same, with the person still in the Inbox.
    fn away(moment: &str, height: f32, prepares: impl FnOnce(&ScriptDaemon)) -> Outcome<Self> {
        Self::away_as(Role::Approver, moment, height, prepares)
    }

    /// The same, for somebody of another `role`.
    pub fn away_as(
        role: Role,
        moment: &str,
        height: f32,
        prepares: impl FnOnce(&ScriptDaemon),
    ) -> Outcome<Self> {
        let script = RunWindowScript::load().map_err(|error| error.to_string())?;
        let daemon = ScriptDaemon::new(script, moment, role)?;
        prepares(&daemon);
        let run = daemon.served().at.run.id.clone();
        let desk = Desk::open(daemon, height)?;
        Ok(Self { desk, run })
    }

    pub fn goes_to_the_run(&mut self, run: &RunId) -> Outcome {
        self.desk.goes_to_the_run(run)?;
        self.desk.daemon.chat_is_read();
        self.desk.settle()
    }

    /// The run moved, and its thread says one thing more at the end.
    fn something_happens(&mut self, id: &str) -> Outcome {
        self.goes_on(|daemon| {
            let entry = line(id, "Something happened");
            daemon.served().at.thread.entries.push(entry);
        })
    }

    /// The run moved, and the daemon has what `changes` leaves it with.
    pub fn goes_on(&mut self, changes: impl FnOnce(&ScriptDaemon)) -> Outcome {
        changes(&self.desk.daemon);
        let run = {
            let mut served = self.desk.daemon.served();
            served.at.run.revision += 1;
            served.at.thread.revision += 1;
            served.at.run.clone()
        };
        self.desk.daemon.push_run(&run)?;
        self.desk.settle()
    }

    /// Where the row of `entry` starts, and how tall it is.
    pub fn row(&mut self, entry: &str) -> Option<(f32, f32)> {
        let row = self.desk.bounds(&format!("row:{entry}"))?;
        Some((f32::from(row.top()), f32::from(row.size.height)))
    }

    /// Whether the end of the row of `entry` shows over the box.
    fn sees(&mut self, entry: &str) -> bool {
        let Some((top, tall)) = self.row(entry) else {
            return false;
        };
        let thread = self.desk.bounds("run-thread").expect("the thread shows");
        top + tall > f32::from(thread.top()) && top + tall <= f32::from(thread.bottom()) + 1.
    }

    pub fn text(&mut self) -> Painted {
        self.desk
            .find(|at| at.role == "MultilineTextInput" && at.is_under("run-box"))
            .expect("the box has a text")
    }

    pub fn sent(&self) -> Vec<Sent> {
        self.desk.daemon.served().sent.drain(..).collect()
    }
}

pub fn line(id: &str, text: &str) -> ThreadEntry {
    serde_json::from_value(json!({
        "id": id,
        "at": 1_766_569_500_000_i64,
        "body": { "kind": "fact", "text": text, "tone": "neutral" },
    }))
    .expect("a line of the thread reads")
}

/// Puts [`MANY`] lines before what the thread says: `line-0` first.
fn many_lines(daemon: &ScriptDaemon) {
    let mut served = daemon.served();
    let lines = (0..MANY).map(|at| line(&format!("line-{at}"), &format!("Line {at}")));
    served.at.thread.entries.splice(0..0, lines);
}

/// While the person is at the end of the thread they see what comes. Once they go up to read,
/// nothing moves under them: what comes is counted, and one press goes there.
#[test]
fn what_comes_shows_at_the_end_and_waits_for_who_reads() -> Outcome {
    let mut seen = Seen::after("checking", SHORT, many_lines)?;
    seen.something_happens("first")?;
    assert!(seen.sees("first"), "the end of the thread follows");
    assert!(!seen.desk.shows("run-fresh"));

    seen.desk.turns_the_wheel("run-thread", 600.)?;
    let read = (0..MANY)
        .rev()
        .map(|at| format!("line-{at}"))
        .find(|line| seen.sees(line))
        .expect("the person reads a line");
    let stood = seen.row(&read);
    seen.something_happens("second")?;
    seen.something_happens("third")?;
    assert_eq!(seen.row(&read), stood, "`{read}` stays under the eyes");
    assert!(!seen.sees("third"));
    assert_eq!(seen.desk.label("run-fresh"), "2 new");

    seen.desk.click("run-fresh")?;
    assert!(seen.sees("third"));
    assert!(!seen.desk.shows("run-fresh"));
    seen.something_happens("fourth")?;
    assert!(seen.sees("fourth"), "the person is at the end again");
    Ok(())
}

/// The step the run comes back to, and the row of its first visit, which failed.
const CHECK: &str = "step:check:";
const FAILED: &str = "step:check:1";

/// Longer than the thread is.
const TO_THE_END: f32 = -10_000.;

/// The recorded run once `check` ended its visit number `visit`, under more lines than fit.
fn repaired_as_of(daemon: &ScriptDaemon, visit: u32) {
    let now = RecordedRun::repaired_as_of(visit).expect("the run is recorded");
    let mut served = daemon.served();
    (served.at.run, served.at.thread) = (now.run, now.thread);
    drop(served);
    many_lines(daemon);
}

impl Seen {
    fn comes_back_to_the_step(&mut self, visit: u32) -> Outcome {
        repaired_as_of(&self.desk.daemon, visit);
        let run = self.desk.daemon.served().at.run.clone();
        self.desk.daemon.push_run(&run)?;
        self.desk.settle()
    }

    /// The daemon has the step at work as done, and tells nobody yet. Returns the id of its row.
    fn ends_the_step_at_work(&self) -> String {
        let mut served = self.desk.daemon.served();
        let ended = served.at.thread.entries.iter_mut().find_map(|entry| {
            let ThreadEntryBody::Step {
                state, ended_at, ..
            } = &mut entry.body
            else {
                return None;
            };
            let works = *state == VisitState::Running;
            works.then(|| (*state, *ended_at) = (VisitState::Done, Some(entry.at)))?;
            Some(entry.id.clone())
        });
        ended.expect("an agent works")
    }

    /// The connection drops and comes back, with the run as it was.
    fn reconnects(&mut self) -> Outcome {
        self.desk.daemon.goes_away();
        self.desk.settle()?;
        self.desk.daemon.served().is_there = true;
        self.desk.daemon.returns();
        self.desk.passes(1_000)
    }

    /// The visits of the step that have a row of their own, by their numbers.
    fn visits_apart(&self) -> Vec<u32> {
        self.desk.store.read_with(&self.desk.cx, |s, _| {
            let thread = s.run_screen(&self.run).and_then(|it| it.window.thread());
            let rows = &thread.expect("the thread is read").entries;
            let visits = rows.iter().filter_map(|row| row.id.strip_prefix(CHECK));
            visits.map(|visit| visit.parse().unwrap()).collect()
        })
    }

    fn goes_with_the_keyboard_to(&mut self, id: &str) -> Outcome {
        for _ in 0..MANY {
            if self.desk.focused().is_ok_and(|at| at.id == id) {
                return Ok(());
            }
            self.desk.press("tab")?;
        }
        Err(format!("Tab never comes to `{id}`"))
    }
}

/// Somebody reads a failure over the end of the thread, with the keyboard on it or with the wheel
/// alone, while the run comes back to the step. What they see stays where it is, open as it was,
/// and each visit comes under the ones before it until they are back at the end.
///
/// Reached by: `crates/render/src/run_window/rows_kept.rs`, `crates/engine/src/thread/repeats.rs`
#[test]
fn nothing_that_is_read_over_the_end_moves() -> Outcome {
    for (has_the_keyboard, stands) in [(true, vec![1, 4]), (false, vec![4])] {
        let mut seen = Seen::after("building", SHORT, |daemon| repaired_as_of(daemon, 1))?;
        if has_the_keyboard {
            seen.goes_with_the_keyboard_to(FAILED)?;
        }
        seen.desk.turns_the_wheel("run-thread", 40.)?;
        assert!(seen.desk.at(FAILED)?.open, "a failure opens by itself");
        let stood = seen.desk.bounds(FAILED);
        for visit in 2..=4 {
            seen.comes_back_to_the_step(visit)?;
            assert_eq!(seen.desk.bounds(FAILED), stood, "visit {visit}");
            assert!(seen.desk.at(FAILED)?.open, "it is still open");
            assert_eq!(seen.visits_apart(), Vec::from_iter(1..=visit));
        }
        assert_eq!(seen.desk.label("run-fresh"), "3 new");

        seen.desk.turns_the_wheel("run-thread", TO_THE_END)?;
        assert!(!seen.desk.shows("run-fresh"), "they are at the end again");
        seen.reconnects()?;
        assert_eq!(seen.visits_apart(), [1, 2, 3, 4], "nothing came yet");
        seen.something_happens("later")?;
        assert_eq!(seen.visits_apart(), stands);
    }
    Ok(())
}

/// At the end of the thread a visit takes in the ones before it, all but the row that somebody has
/// the keyboard on or opened something in.
///
/// Reached by: `crates/render/src/run_window/rows_kept.rs`
#[test]
fn at_the_end_a_row_in_use_stays_by_itself() -> Outcome {
    let cases: [(&str, &[&str], &[u32]); 4] = [
        ("the keyboard is on it", &["enter", "enter"], &[1, 2]),
        ("it was opened by hand", &["enter", "enter", "c"], &[1, 2]),
        ("it was closed by hand", &["enter", "c"], &[2]),
        ("the keyboard went by", &["c"], &[2]),
    ];
    for (case, keys, stands) in cases {
        let mut seen = Seen::after("building", SHORT, |daemon| repaired_as_of(daemon, 1))?;
        seen.goes_with_the_keyboard_to(FAILED)?;
        for key in keys {
            seen.desk.press(key)?;
        }
        seen.desk.turns_the_wheel("run-thread", TO_THE_END)?;
        seen.comes_back_to_the_step(2)?;
        assert_eq!(seen.visits_apart(), stands, "{case}");
        assert!(!seen.desk.shows("run-fresh"), "{case}");
    }
    Ok(())
}

/// A step at work is open, and folds when it ends. For somebody who reads over the end it stays
/// open until they are back there and something comes.
///
/// Reached by: `crates/render/src/run_window/rows_kept.rs`
#[test]
fn a_step_that_ends_folds_once_nobody_reads_it() -> Outcome {
    let ends = |goes_up: f32| -> Outcome<(Seen, String)> {
        let mut seen = Seen::after("building", SHORT, many_lines)?;
        seen.desk.turns_the_wheel("run-thread", goes_up)?;
        let step = seen.ends_the_step_at_work();
        assert!(seen.desk.at(&step)?.open, "an agent works in it");
        seen.something_happens("first")?;
        Ok((seen, step))
    };
    let (mut follows, step) = ends(0.)?;
    assert!(!follows.desk.at(&step)?.open, "nobody reads it");

    let (mut reads, step) = ends(40.)?;
    assert!(reads.desk.at(&step)?.open, "somebody reads it");
    reads.desk.turns_the_wheel("run-thread", TO_THE_END)?;
    reads.reconnects()?;
    assert!(reads.desk.at(&step)?.open, "nothing came yet");
    reads.something_happens("second")?;
    assert!(!reads.desk.at(&step)?.open, "they are at the end again");
    Ok(())
}

/// Choosing the recipient keeps the words, even when they end in a question mark.
/// Reached by: `crates/render/src/run_window/writing.rs`, `crates/desktop/src/views/run_window/writing.rs`, `crates/desktop/src/run_window.rs`, `crates/desktop/src/windows/main_window.rs`
#[test]
fn a_question_can_go_to_the_agent_by_choice() -> Outcome {
    let mut seen = Seen::at("planning", SHORT)?;
    let recipient = seen.desk.at("run-recipient")?.value;
    let question = "Does this cover retries?";
    seen.desk.write("run-text", question)?;
    assert_eq!(seen.desk.at("run-recipient")?.value, "Side chat");
    assert!(!seen.desk.shows("run-send"));
    seen.desk.press(&primary("."))?;
    assert!(!seen.desk.shows("run-confirmation"));
    assert!(seen.sent().is_empty());
    seen.desk.pick("run-recipient", &recipient)?;
    assert_eq!(seen.text().value, question);
    assert_eq!(seen.desk.label("run-send"), "Send to plan · builder");
    assert!(!seen.desk.shows("run-ask-in-side-chat"));
    seen.desk.press(&primary("enter"))?;
    let sent = seen.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::SessionSteer);
    assert_eq!(sent[0].params["message"], question);
    Ok(())
}

/// An explicit private recipient applies to one message, including words without a question mark.
/// Reached by: `crates/render/src/run_window/asking.rs`, `crates/desktop/src/views/run_window/writing.rs`
#[test]
fn a_private_message_never_steers_the_agent() -> Outcome {
    let mut seen = Seen::at("planning", SHORT)?;
    let recipient = seen.desk.at("run-recipient")?.value;
    seen.desk.pick("run-recipient", "Side chat")?;
    assert_eq!(seen.text().placeholder, "Ask in side chat…");
    let words = "Explain how the limit works.";
    seen.desk.write("run-text", words)?;
    assert_eq!(seen.desk.at("run-recipient")?.value, "Side chat");
    assert!(!seen.desk.shows("run-send"));
    seen.desk.click("run-ask-in-side-chat")?;
    let sent = seen.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::SideChatAsk);
    assert_eq!(sent[0].params["question"], words);
    assert_eq!(seen.desk.at("run-recipient")?.value, recipient);
    Ok(())
}

/// Clearing and replacing all the words keeps the recipient the writer chose.
/// Reached by: `crates/render/src/run_window/writing.rs`
#[test]
fn a_private_draft_stays_private_while_the_writer_replaces_every_word() -> Outcome {
    let mut seen = Seen::at("planning", SHORT)?;
    seen.desk.write("run-text", "Explain the change.")?;
    seen.desk.pick("run-recipient", "Side chat")?;
    seen.desk.write("run-text", "")?;
    let words = "Describe the risk.";
    seen.desk.write("run-text", words)?;
    assert!(seen.sent().is_empty());
    seen.desk.press(&primary("enter"))?;
    let sent = seen.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::SideChatAsk);
    assert_eq!(sent[0].params["question"], words);
    Ok(())
}

/// Choosing the current agent makes the next question a message to that agent.
/// Reached by: `crates/render/src/run_window/writing.rs`, `crates/desktop/src/views/run_window/writing.rs`
#[test]
fn a_question_goes_to_the_agent_chosen_before_writing() -> Outcome {
    let mut seen = Seen::at("planning", SHORT)?;
    let recipient = seen.desk.at("run-recipient")?.value;
    seen.desk.pick("run-recipient", &recipient)?;
    let words = "Can you add a test?";
    seen.desk.write("run-text", words)?;
    seen.desk.press(&primary("enter"))?;
    let sent = seen.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::SessionSteer);
    assert_eq!(sent[0].params["message"], words);
    seen.desk.write("run-text", "What changed?")?;
    assert_eq!(seen.desk.at("run-recipient")?.value, "Side chat");
    Ok(())
}

/// A decision waits outside a box addressed to the side chat before the agent starts.
/// Reached by: `crates/render/src/run_window/writing.rs`
#[test]
fn a_private_recipient_stays_when_a_decision_opens_before_the_first_word() -> Outcome {
    let mut seen = Seen::at("before_building", SHORT)?;
    seen.desk.pick("run-recipient", "Side chat")?;
    seen.desk.daemon.goes_to("scope_asked")?;
    let run = seen.desk.daemon.served().at.run.clone();
    seen.desk.daemon.push_run(&run)?;
    seen.desk.settle()?;
    assert_eq!(seen.desk.at("run-recipient")?.value, "Side chat");
    seen.desk.write("run-text", "Explain the risk.")?;
    seen.desk.press(&primary("enter"))?;
    let sent = seen.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::SideChatAsk);
    Ok(())
}

/// Two agents on one model keep their session agent profiles in the thread and the recipient list.
/// A private question names neither agent profile.
///
/// Reached by: `crates/render/src/run_window/writing.rs`, `crates/desktop/src/views/run_window/writing.rs`,
/// `crates/desktop/src/views/run_window/thread/step.rs`
#[test]
fn the_recipient_and_its_step_name_the_same_agent_profile() -> Outcome {
    let mut seen = Seen::after("building", TALL, |daemon| {
        let mut served = daemon.served();
        let sessions = &mut served.at.run.sessions;
        sessions.reverse();
        for session in sessions {
            if session.id.as_str() == "01J000000000000000000S0VER" {
                session.agent_profile = "reviewer".into();
                session.icon = Some(AgentProfileIcon::Owl);
            } else {
                session.icon = Some(AgentProfileIcon::Helmet);
            }
        }
    })?;
    let desk = &mut seen.desk;
    let reviewer = |desk: &mut Desk, id: &str| -> Outcome {
        let face = desk.bounds(id).ok_or("the reviewer has a face")?;
        assert_eq!(desk.label(id), "Agent profile: reviewer");
        desk.cx
            .simulate_mouse_move(face.center(), None, gpui::Modifiers::none());
        desk.passes(600)?;
        assert_eq!(desk.label("tip"), "Agent profile: reviewer");
        Ok(())
    };
    assert_eq!(
        desk.label("step:build:cap/agent-profile"),
        "Agent profile: builder"
    );
    reviewer(desk, "step:build:overflow/agent-profile")?;
    let recipient = "run-recipient";
    assert_eq!(desk.at(recipient)?.description, "Agent profile: builder");
    desk.click(recipient)?;
    reviewer(desk, "run-recipient-value-1/agent-profile")?;
    desk.pick(recipient, "To overflow · builder")?;
    assert_eq!(desk.at(recipient)?.description, "Agent profile: reviewer");
    desk.pick(recipient, "Side chat")?;
    let private = desk.at(recipient)?;
    assert_eq!(private.value, "Side chat");
    assert_eq!(private.description, "Only you can see this question.");
    Ok(())
}

/// Switching agents addresses the new message and leaves the other draft private.
/// Reached by: `crates/render/src/run_window/writing.rs`, `crates/desktop/src/views/run_window/writing.rs`
#[test]
fn a_question_goes_to_another_agent_without_redirecting_the_first_draft() -> Outcome {
    let mut seen = Seen::at("building", SHORT)?;
    seen.desk.pick("run-recipient", "Side chat")?;
    seen.desk.write("run-text", "Explain the change.")?;
    seen.desk.pick("run-recipient", "To overflow · builder")?;
    seen.desk.write("run-text", "Can you add a test?")?;
    seen.desk.press(&primary("enter"))?;
    let sent = seen.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::SessionSteer);
    assert_eq!(sent[0].params["session_id"], "01J000000000000000000S0VER");
    seen.desk.pick("run-recipient", "To cap · builder")?;
    assert_eq!(seen.text().value, "Explain the change.");
    assert_eq!(seen.desk.at("run-recipient")?.value, "Side chat");
    Ok(())
}

/// The agent starting its step cannot take over a draft addressed to the side chat.
/// Reached by: `crates/render/src/run_window/writing.rs`
#[test]
fn a_private_draft_stays_private_when_the_agent_starts() -> Outcome {
    let mut seen = Seen::at("before_building", SHORT)?;
    let words = "Explain what this check covers.";
    seen.desk.write("run-text", words)?;
    seen.desk.pick("run-recipient", "Side chat")?;
    seen.desk.daemon.goes_to("building")?;
    let run = seen.desk.daemon.served().at.run.clone();
    seen.desk.daemon.push_run(&run)?;
    seen.desk.settle()?;
    assert_eq!(seen.text().value, words);
    assert_eq!(seen.desk.at("run-recipient")?.value, "Side chat");
    seen.desk.press(&primary("enter"))?;
    let sent = seen.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::SideChatAsk);
    assert_eq!(sent[0].params["question"], words);
    Ok(())
}

/// A question already addressed to the side chat waits there when it loses its agent profile.
/// Reached by: `crates/render/src/run_window/asking.rs`, `crates/render/src/run_window/writing.rs`
#[test]
fn a_private_question_waits_when_the_chat_becomes_unavailable() -> Outcome {
    let mut seen = Seen::at("building", TALL)?;
    let question = "What did it cost?";
    seen.desk.write("run-text", question)?;
    seen.desk.click("run-side-chat")?;
    assert!(seen.desk.daemon.chat_is("unavailable")?);
    seen.desk.settle()?;
    assert_eq!(seen.desk.at("run-recipient")?.value, "Side chat");
    seen.desk.click("run-text")?;
    seen.desk.press(&primary("enter"))?;
    assert!(seen.sent().is_empty());
    assert_eq!(seen.desk.focused()?.value, question);
    Ok(())
}

/// What a person sends shows at the end of the thread, with what comes of it, so they go there also
/// from what they were reading above it.
#[test]
fn what_a_person_sends_takes_them_to_the_end() -> Outcome {
    let mut seen = Seen::after("building", SHORT, many_lines)?;
    seen.desk.turns_the_wheel("run-thread", 600.)?;
    seen.something_happens("before")?;
    assert!(!seen.sees("before"), "the person reads above the end");
    seen.desk.write("run-text", "Keep the constant private.")?;
    assert!(!seen.sees("before"), "to write moves nothing");
    seen.desk.click("run-send")?;
    assert!(seen.sees("before"));
    assert!(!seen.desk.shows("run-fresh"));
    seen.something_happens("after")?;
    assert!(seen.sees("after"));
    Ok(())
}

/// What the agent assumed is the answer until the person gives theirs. Emptying it to write another
/// does not bring it back under their hand, and leaving it empty does.
#[test]
fn what_was_assumed_stays_out_of_an_answer_being_written() -> Outcome {
    let mut seen = Seen::at("questions", TALL)?;
    let limit = |desk: &mut Desk| {
        let field = desk.find(|at| at.is_text() && at.label == "What is the limit?");
        let field = field.ok_or("the question is asked")?;
        Ok::<_, String>((field.value, field.placeholder))
    };
    let assumed = limit(&mut seen.desk)?;
    assert_eq!(assumed, ("one minute".into(), "Assumed".into()));
    let another = seen.desk.find(|at| at.id.contains("/question:"));
    let another = another.ok_or("another question has its choices")?.id;
    let (card, _) = another.split_once("/question:").unwrap_or_default();
    let selector = format!("{card}/question:limit/0");
    seen.desk.write(&selector, "")?;
    assert_eq!(limit(&mut seen.desk)?, (String::new(), assumed.0.clone()));
    seen.desk.cx.simulate_input("two minutes");
    seen.desk.settle()?;
    assert_eq!(limit(&mut seen.desk)?.0, "two minutes");
    seen.desk.write(&selector, "")?;
    seen.desk.press("tab")?;
    assert_eq!(limit(&mut seen.desk)?, assumed);
    Ok(())
}

/// The box grows with what a person writes in it, and what they read over it stays where it is.
#[test]
fn a_box_that_grows_moves_nothing_read() -> Outcome {
    let mut seen = Seen::after("building", SHORT, many_lines)?;
    seen.desk.turns_the_wheel("run-thread", 900.)?;
    let read = (0..MANY)
        .map(|at| format!("line-{at}"))
        .find(|line| seen.sees(line))
        .expect("the person reads a line");
    let stood = seen.row(&read);
    let before = seen.desk.bounds("run-box").expect("there is a box");
    seen.desk.write("run-text", "one\ntwo\nthree\nfour")?;
    let after = seen.desk.bounds("run-box").expect("there is a box");
    assert!(after.size.height > before.size.height, "the box grew");
    assert_eq!(after.bottom(), before.bottom(), "it grows up");
    assert_eq!(seen.row(&read), stood, "`{read}` stays under the eyes");
    Ok(())
}

/// A route that is wider than the window stays one row, so the thread does not move when the run
/// takes a step nobody knew of. The step the run is at shows, whether it is further on or back.
#[test]
fn the_route_is_one_row_that_shows_where_the_run_is() -> Outcome {
    let goes_to = |at: usize| {
        let stops = (0..STEPS).map(|step| RouteStop {
            kind: RouteStopKind::Command,
            node: None,
            label: format!("step-{step}"),
            sign: None,
            standing: match step.cmp(&at) {
                Ordering::Less => StepStanding::Done,
                Ordering::Equal => StepStanding::Running,
                Ordering::Greater => StepStanding::Ahead,
            },
            roles: Vec::new(),
        });
        stops.collect::<Vec<_>>()
    };
    let mut seen = Seen::after("plan_gate", TALL, |daemon| {
        daemon.served().at.run.route.stops = goes_to(0);
    })?;
    let thread = seen.desk.bounds("run-thread").expect("the thread shows");
    for at in [40, STEPS - 1, 20] {
        seen.desk.daemon.served().at.run.route.stops = goes_to(at);
        seen.something_happens(&format!("step-{at}"))?;
        assert_eq!(seen.desk.bounds("run-thread"), Some(thread), "at step {at}");
        let rail = seen.desk.bounds("run-steps").expect("the route shows");
        for step in [at - 1, at] {
            let stop = seen.desk.bounds(&format!("run-stop-{step}"));
            let stop = stop.ok_or(format!("step {step} is not there"))?;
            let whole = stop.left() >= rail.left() && stop.right() <= rail.right();
            assert!(whole, "step {step} of {at}: {stop:?} of {rail:?}");
        }
    }

    // What opens beside the thread leaves it less room, and the step stays in it.
    seen.desk.press("[")?;
    let rail = seen.desk.bounds("run-steps").expect("the route shows");
    let stop = seen.desk.bounds("run-stop-20").expect("the step shows");
    assert!(rail.right() < thread.right(), "the record is beside it");
    assert!(stop.left() >= rail.left() && stop.right() <= rail.right());
    Ok(())
}

/// A run whose steps nobody can tell any more says so where its thread goes. There is nothing to
/// write about, and its record and its menu stay at hand.
#[test]
fn a_run_nobody_can_tell_says_why() -> Outcome {
    let mut seen = Seen::after("building", TALL, |daemon| daemon.served().holds = true)?;
    seen.desk.daemon.fail_reads("Its workflow is gone.");
    seen.desk.settle()?;
    let says = seen.desk.at("run-line-0")?;
    assert_eq!(says.label, "Could not read the run. Its workflow is gone.");
    let under = |desk: &mut Desk, id: &str| desk.bounds(id).ok_or(format!("no `{id}`"));
    let status = under(&mut seen.desk, "run-status")?;
    let line = under(&mut seen.desk, "run-line-0")?;
    assert!(line.top() > status.bottom(), "it is under the header");
    assert!(!seen.desk.shows("run-box"));
    assert!(seen.desk.shows("run-title"));
    let offers = seen.desk.offers("run-menu")?;
    assert_eq!(offers[0].label, "Record");
    assert_eq!(offers[0].shortcut, "[");
    Ok(())
}

/// When reading a run's thread fails, the window shows a Retry button that reloads the thread
/// cleanly once the daemon responds.
/// Reached by: `crates/desktop/src/views/run_window/header.rs`
#[test]
fn a_failed_thread_read_offers_a_retry_button_that_recovers() -> Outcome {
    let mut seen = Seen::after("building", TALL, |daemon| daemon.served().holds = true)?;
    seen.desk.daemon.fail_reads("Its workflow is gone.");
    seen.desk.settle()?;
    assert!(
        seen.desk.shows("run-thread-retry"),
        "thread load failure must render a Retry button"
    );
    seen.desk.daemon.served().holds = false;
    seen.desk.click("run-thread-retry")?;
    seen.desk.settle()?;
    assert!(
        !seen.desk.shows("run-thread-retry"),
        "Retry button clears once the thread recovers"
    );
    assert!(seen.desk.shows("run-box"), "composer returns on recovery");
    Ok(())
}

/// Each section of the record shows when its tab is pressed. The person stays at the tab, so the
/// keyboard goes on to the next one, and closing the record goes back to what opened it.
#[test]
fn a_tab_of_the_record_shows_its_section() -> Outcome {
    let sections = ["events", "receipt", "usage", "steps", "details"];
    let mut seen = Seen::at("plan_gate", TALL)?;
    seen.desk.pick("run-menu", "Record")?;
    let on_show = |desk: &mut Desk| -> Vec<&str> {
        let shows = |section: &&str| {
            let tab = desk.find_id(&format!("run-record-{section}"));
            tab.is_some_and(|tab| tab.on)
        };
        sections.into_iter().filter(shows).collect()
    };
    let opens_the_workflow = |at: &Painted| at.label == "Open the workflow";
    assert_eq!(on_show(&mut seen.desk), ["events"]);
    for section in sections.into_iter().rev() {
        let tab = format!("run-record-{section}");
        seen.desk.click(&tab)?;
        assert_eq!(on_show(&mut seen.desk), [section]);
        assert_eq!(seen.desk.focused()?.id, tab);
        let is_there = seen.desk.find(opens_the_workflow).is_some();
        assert_eq!(is_there, section == "steps", "in {section}");
    }
    for section in &sections[1..] {
        seen.desk.press("tab")?;
        assert_eq!(seen.desk.focused()?.id, format!("run-record-{section}"));
        seen.desk.press("enter")?;
        assert_eq!(on_show(&mut seen.desk), [*section]);
    }
    for (key, section) in [
        ("right", "details"),
        ("left", "steps"),
        ("right", "details"),
    ] {
        seen.desk.press(key)?;
        assert_eq!(on_show(&mut seen.desk), [section]);
        assert_eq!(seen.desk.focused()?.id, format!("run-record-{section}"));
    }
    seen.desk.press("escape")?;
    assert!(!seen.desk.shows("run-record-steps"));
    assert_eq!(seen.desk.focused()?.id, "run-menu");
    Ok(())
}

/// The space bar presses the control that has the focus, and what the person reads stays there. It
/// goes down a page where no control has it.
#[test]
fn the_space_bar_presses_or_scrolls_and_never_both() -> Outcome {
    let mut seen = Seen::after("building", SHORT, |daemon| {
        let mut served = daemon.served();
        let lines = (0..MANY).map(|at| line(&format!("line-{at}"), "Something happened"));
        served.at.thread.entries.extend(lines);
    })?;
    seen.desk.press("home")?;
    let thread = seen.desk.bounds("run-thread").ok_or("the thread shows")?;
    let request = |seen: &mut Seen| seen.row("request").map(|(top, _)| top);
    assert!(request(&mut seen) >= Some(f32::from(thread.top())));
    seen.desk.press("space")?;
    assert!(request(&mut seen) < Some(f32::from(thread.top())), "a page");
    seen.desk.press("home")?;

    let mut row = Painted::default();
    for _ in 0..40 {
        if row.is_under("run-thread") && !row.id.is_empty() {
            break;
        }
        seen.desk.press("tab")?;
        row = seen.desk.focused()?;
    }
    assert!(row.is_under("run-thread"), "Tab comes to the thread");
    let stood = seen.desk.bounds(&row.id).ok_or("the control shows")?;
    seen.desk.press("space")?;
    assert_ne!(seen.desk.at(&row.id)?.open, row.open, "it is pressed");
    let stands = seen.desk.bounds(&row.id).ok_or("the control stays")?;
    assert_eq!(stands.top(), stood.top(), "nothing scrolls");
    Ok(())
}

/// Where there is room, what a person opens lies beside the thread. Where there is none it covers
/// it, and closing it goes back to the control that opened it.
#[test]
fn evidence_lies_beside_the_thread_or_over_it() -> Outcome {
    let mut seen = Seen::at("plan_gate", TALL)?;
    let step = seen
        .desk
        .find(|at| at.id.ends_with("/step:cap#open") && at.is_under("run-thread"))
        .expect("the plan has its steps")
        .id;
    seen.desk.click(&step)?;
    let thread = seen.desk.bounds("run-thread").expect("the thread stays");
    let evidence = seen.desk.bounds("run-evidence").expect("the step shows");
    assert!(thread.right() <= evidence.left(), "one beside the other");
    seen.desk.press("escape")?;
    assert!(!seen.desk.shows("run-evidence"));
    assert_eq!(seen.desk.focused()?.id, step);

    seen.desk.is_this_big(850., TALL)?;
    seen.desk.click(&step)?;
    assert!(seen.desk.shows("run-evidence"));
    assert!(!seen.desk.shows("run-thread"), "the evidence covers it");
    assert!(seen.desk.shows("run-box"), "the answer stays at hand");
    seen.desk.click("run-close-evidence")?;
    assert!(seen.desk.shows("run-thread"));
    assert_eq!(seen.desk.focused()?.id, step);
    Ok(())
}

/// In the smallest window there is height for one thing at a time: what opens has room to be read,
/// and what the run asks stays whole, buttons included.
#[test]
fn the_smallest_window_shows_whole_what_it_shows() -> Outcome {
    /// Nine lines: enough to read a step and choose a line of it.
    const READS: f32 = 190.;
    let mut seen = Seen::at("plan_gate", SMALLEST.1)?;
    seen.desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
    let whole = |desk: &mut Desk, id: &str| {
        let at = desk.bounds(id).ok_or(format!("`{id}` does not show"))?;
        let fits = f32::from(at.bottom()) <= SMALLEST.1 && f32::from(at.right()) <= SMALLEST.0;
        fits.then_some(f32::from(at.size.height))
            .ok_or(format!("`{id}` goes past the window: {at:?}"))
    };
    whole(&mut seen.desk, "run-option-approve")?;

    seen.desk.press("j")?;
    let tall = whole(&mut seen.desk, "run-evidence")?;
    assert!(tall >= READS, "{tall} of evidence");
    whole(&mut seen.desk, "run-option-approve")?;
    seen.desk.press("escape")?;

    seen.desk.press("a")?;
    assert!(whole(&mut seen.desk, "run-side-chat-pane")? >= READS);
    whole(&mut seen.desk, "run-chat-text")?;
    seen.desk.press("escape")?;
    whole(&mut seen.desk, "run-option-approve")?;
    assert!(seen.desk.shows("run-title"));

    // Words enough for the text of the confirmation to be taller than the window.
    seen.desk
        .write("run-text", &["A line of the note"; 30].join("\n"))?;
    for part in ["run-text", "run-option-approve"] {
        whole(&mut seen.desk, part)?;
    }
    seen.desk.press(&primary("enter"))?;
    assert!(seen.desk.shows("run-confirmation"));
    for part in ["run-title", "run-to-sign", "run-back", "run-confirm"] {
        whole(&mut seen.desk, part)?;
    }
    Ok(())
}

/// In the smallest window the thread keeps room for a question, which is answered in it, and gives
/// it up to a box that has a value to fill in.
#[test]
fn the_smallest_window_shows_what_the_run_asks_for() -> Outcome {
    /// A question and its answers.
    const ASKS: f32 = 96.;
    let mut seen = Seen::at("questions", SMALLEST.1)?;
    seen.desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
    let thread = seen.desk.bounds("run-thread").ok_or("the thread shows")?;
    assert!(f32::from(thread.size.height) >= ASKS, "{thread:?}");

    let mut seen = Seen::at("capped", SMALLEST.1)?;
    seen.desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
    let amount = seen.desk.bounds("run-amount").ok_or("it asks how much")?;
    let around = seen.desk.bounds("run-box").ok_or("there is a box")?;
    let words = seen
        .desk
        .bounds("run-text")
        .ok_or("there are words to write")?;
    assert!(amount.top() >= around.top(), "{amount:?} in {around:?}");
    assert!(amount.bottom() <= words.top(), "{amount:?} over {words:?}");
    Ok(())
}

/// A key that is held down is one press: it does not sign the confirmation it just opened, and
/// neither does the same key from outside the confirmation's window.
#[test]
fn a_key_held_down_signs_nothing() -> Outcome {
    let mut seen = Seen::at("plan_gate", TALL)?;
    let enter = primary("enter");
    seen.desk.press(&enter)?;
    assert!(seen.desk.shows("run-confirmation"), "it asks once more");
    seen.desk.holds(&enter)?;
    seen.desk.holds(&enter)?;
    assert!(seen.sent().is_empty(), "a held key signs nothing");
    if seen.desk.shows("run-accept") {
        seen.desk.click("run-accept")?;
    }
    seen.desk.passes(ARMED)?;
    seen.desk.press(&enter)?;
    let sent = seen.sent();
    let methods: Vec<Method> = sent.iter().map(|sent| sent.method).collect();
    assert_eq!(methods, [Method::DecisionResolve]);
    Ok(())
}

/// The chat icon tells the reader what it opens and which key opens it.
///
/// Reached by: `crates/desktop/src/views/components.rs`, `crates/render/src/run_window/asking.rs`
#[test]
fn the_chat_icon_names_its_shortcut() -> Outcome {
    let mut seen = Seen::at("plan_gate", TALL)?;
    let chat = seen.desk.at("run-side-chat")?;
    assert_eq!(chat.label, "Side chat");
    assert_eq!(chat.shortcut, "a");
    seen.desk.points_at("run-side-chat")?;
    seen.desk.passes(600)?;
    let tip = seen.desk.find(|at| at.role == "Tooltip");
    assert_eq!(tip.map(|at| at.label).as_deref(), Some("Side chat (A)"));
    seen.desk.click("run-side-chat")?;
    assert!(!seen.desk.shows("run-side-chat"));
    assert!(seen.desk.shows("run-side-chat-pane"));
    Ok(())
}

/// The key that answers the run sends the question of who is in the side chat, and answers nothing.
#[test]
fn the_key_that_sends_asks_in_the_side_chat() -> Outcome {
    let mut seen = Seen::at("plan_gate", TALL)?;
    seen.desk.press("a")?;
    seen.desk.write("run-chat-text", "Why one constant?")?;
    seen.desk.press(&primary("enter"))?;
    assert!(!seen.desk.shows("run-confirmation"));
    let sent = seen.sent();
    let methods: Vec<Method> = sent.iter().map(|sent| sent.method).collect();
    assert_eq!(methods, [Method::SideChatAsk]);
    Ok(())
}

/// In a narrow window the side chat covers the box, and the key that signs does nothing to what
/// nobody can read. It signs again once the chat is closed.
#[test]
fn the_key_that_signs_leaves_what_the_side_chat_covers() -> Outcome {
    let mut seen = Seen::at("plan_gate", TALL)?;
    seen.desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
    let enter = primary("enter");
    seen.desk.press(&enter)?;
    seen.desk.click("run-accept")?;
    seen.desk.passes(ARMED)?;
    seen.desk.press("a")?;
    assert!(!seen.desk.shows("run-confirmation"), "the chat covers it");
    seen.desk.click("run-chat-cost")?;
    seen.sent();
    seen.desk.press(&enter)?;
    let sent = seen.sent();
    assert!(sent.is_empty(), "nobody saw what this signs: {sent:?}");
    seen.desk.click("run-close-chat")?;
    assert!(seen.desk.shows("run-confirmation"));
    seen.desk.press(&enter)?;
    let methods: Vec<Method> = seen.sent().iter().map(|sent| sent.method).collect();
    assert_eq!(methods, [Method::DecisionResolve]);
    Ok(())
}

/// A run in a window of its own is answered there. The main window neither shows its confirmation
/// nor takes it away, and closing the window brings the run back with what was written.
#[test]
fn a_run_torn_off_is_answered_in_its_own_window() -> Outcome {
    let mut seen = Seen::at("plan_gate", TALL)?;
    let main = seen.desk.window;
    seen.desk.write("run-text", "Shorter, please")?;
    seen.desk.press(&primary("shift-o"))?;
    let own = seen.desk.store.read_with(&seen.desk.cx, |s, _| {
        let mut torn = s.torn_off_tabs.iter();
        torn.next()
            .and_then(|(id, torn)| Some((*id, torn.window_handle?)))
    });
    let (id, own) = own.ok_or("the run has no window of its own")?;
    assert!(!seen.desk.shows("run-window"), "the main window let it go");

    seen.desk.look_at(own)?;
    assert_eq!(seen.text().value, "Shorter, please");
    seen.desk.click("run-option-adjust")?;
    assert!(seen.desk.shows("run-confirmation"));
    let asks = seen.sent();
    let only_reads = asks.iter().all(|sent| sent.method == Method::DecisionGet);
    assert!(only_reads, "it asks what these words would do: {asks:?}");

    seen.desk.look_at(main)?;
    assert!(!seen.desk.shows("run-confirmation"));
    seen.desk.press("escape")?;
    seen.desk.press(&primary("enter"))?;
    let sent = seen.sent();
    assert!(sent.is_empty(), "the main window answers nothing: {sent:?}");

    seen.desk.look_at(own)?;
    assert!(seen.desk.shows("run-confirmation"), "it still asks");
    seen.desk.press("escape")?;
    assert!(!seen.desk.shows("run-confirmation"));
    assert_eq!(seen.text().value, "Shorter, please");
    seen.desk.press(&primary("shift-o"))?;
    seen.desk.look_at(main)?;
    let shown = seen.desk.store.read_with(&seen.desk.cx, |s, _| {
        assert!(!s.torn_off_tabs.contains_key(&id));
        s.runs_shown_in(WindowOrigin::Main)
    });
    assert_eq!(shown, [seen.run.clone()]);
    assert_eq!(seen.text().value, "Shorter, please");
    Ok(())
}

/// A daemon that goes away says nothing. The window says so at once and keeps what was written, and
/// when the daemon is there again the window is back by itself.
///
/// Reached by: `crates/desktop/src/connection/link.rs`
#[test]
fn a_daemon_that_goes_away_is_looked_for_until_it_is_back() -> Outcome {
    let is_told =
        |desk: &mut Desk| (desk.find(|at| at.label.starts_with("Disconnected."))).is_some();
    let mut seen = Seen::at("plan_gate", TALL)?;
    seen.desk.write("run-text", "Shorter, please")?;
    assert!(!is_told(&mut seen.desk));

    seen.desk.daemon.goes_away();
    seen.desk.settle()?;
    assert!(is_told(&mut seen.desk), "the window says it at once");
    seen.desk.passes(5_000)?;
    assert!(is_told(&mut seen.desk), "nobody is there yet");
    assert_eq!(seen.text().value, "Shorter, please");

    seen.desk.daemon.served().is_there = true;
    seen.desk.daemon.returns();
    seen.desk.passes(1_000)?;
    assert!(!is_told(&mut seen.desk), "it is back by itself");
    assert_eq!(seen.text().value, "Shorter, please");
    seen.something_happens("after")?;
    assert!(seen.sees("after"), "and it goes on with the run");
    Ok(())
}

/// A deleted run does not come back while its daemon is there. The daemon that comes after may
/// have it, when an older store was restored, and then the app shows it.
///
/// Reached by: `crates/desktop/src/connection/link.rs`
#[test]
fn a_run_deleted_before_the_daemon_went_away_shows_once_the_next_one_has_it() -> Outcome {
    let is_listed = |seen: &Seen| {
        let is_it = |run: &RunView| run.id == seen.run;
        let store = &seen.desk.store;
        store.read_with(&seen.desk.cx, |s, _| s.runs.iter().any(is_it))
    };
    let mut seen = Seen::at("plan_gate", TALL)?;
    let run = seen.desk.daemon.served().at.run.clone();
    seen.desk.daemon.push_deletion()?;
    seen.desk.daemon.push_run(&run)?;
    seen.desk.settle()?;
    assert!(!is_listed(&seen));

    seen.desk.daemon.goes_away();
    seen.desk.settle()?;
    seen.desk.daemon.served().is_there = true;
    seen.desk.passes(1_000)?;
    assert!(is_listed(&seen));
    Ok(())
}

/// A lost connection holds the whole window. The title says that it is lost, and what becomes of
/// the words is said once, where a person writes or signs, which may be all there is in sight.
#[test]
fn a_lost_connection_says_once_what_becomes_of_the_words() -> Outcome {
    let is_lost = |seen: &mut Seen| {
        seen.desk.daemon.goes_away();
        seen.desk.settle()
    };
    let mut seen = Seen::at("plan_gate", TALL)?;
    is_lost(&mut seen)?;
    assert_eq!(seen.desk.label("run-line-0"), "Disconnected");
    assert_eq!(seen.desk.times_told("Disconnected."), 1, "over the text");
    let send = seen.desk.at("run-option-approve")?;
    assert!(send.description.starts_with("Disconnected."), "{send:?}");

    let mut seen = Seen::at("plan_gate", TALL)?;
    seen.desk.click("run-option-approve")?;
    seen.desk.passes(ARMED)?;
    is_lost(&mut seen)?;
    assert_eq!(
        seen.desk.times_told("Disconnected."),
        1,
        "over what is to sign"
    );
    let confirm = seen.desk.at("run-confirm")?;
    assert!(
        confirm.description.starts_with("Disconnected."),
        "{confirm:?}"
    );

    let mut seen = Seen::at("plan_gate", TALL)?;
    seen.desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
    seen.desk.press("j")?;
    assert!(!seen.desk.shows("run-title"), "the plan takes its place");
    is_lost(&mut seen)?;
    assert_eq!(seen.desk.times_told("Disconnected."), 1, "with no title");
    seen.desk.click("run-option-approve")?;
    assert_eq!(seen.desk.times_told("Disconnected."), 1, "with no title");
    Ok(())
}

/// The questions of a decision that waits outside the box are its card, with no other row that
/// says it waits.
#[test]
fn the_questions_of_a_second_decision_are_one_card() -> Outcome {
    let mut seen = Seen::after("failed", TALL, |daemon| {
        let script = daemon.script();
        let asks = script.moment("questions").expect("the run asks questions");
        let mut served = daemon.served();
        served.at.decisions.extend(asks.decisions);
        let asked = asks.run.decisions.into_iter().filter(|held| held.open);
        served.at.run.decisions.extend(asked);
        let entries = asks.thread.entries.into_iter();
        let entries =
            entries.filter(|entry| matches!(entry.body, ThreadEntryBody::Decision { .. }));
        served.at.thread.entries.extend(entries);
        served.at.thread.addressees.extend(asks.thread.addressees);
    })?;
    assert_eq!(
        seen.desk.label("run-asks"),
        "tests failed. How should the run go on?"
    );
    let painted = seen.desk.painted();
    let cards = painted.iter().filter(|at| at.label == "Questions");
    assert_eq!(cards.count(), 1, "the questions are asked in the thread");
    let waits = painted.iter().find(|at| at.id.ends_with("/waits"));
    let waits = waits.ok_or("nothing leads to the questions")?;
    let to_the_box = waits.id.clone();
    seen.desk.click(&to_the_box)?;
    assert_eq!(seen.desk.label("run-asks"), "builder asks 3 questions");
    Ok(())
}

/// Each run keeps what was written for it, while the person writes in another and while both move.
#[test]
fn each_run_keeps_what_was_written_for_it() -> Outcome {
    let mut seen = Seen::at("building", TALL)?;
    let first = seen.run.clone();
    let second = RunId::parse("01J00000000000000000SEC0ND").map_err(|error| error.to_string())?;
    let mut other = seen.desk.daemon.served().at.run.clone();
    other.id = second.clone();
    seen.desk.daemon.push_run(&other)?;
    seen.desk.settle()?;

    seen.desk.write("run-text", "For the first")?;
    seen.goes_to_the_run(&second)?;
    assert_eq!(seen.text().value, "", "no words of another run");
    seen.desk.write("run-text", "For the second")?;
    seen.something_happens("meanwhile")?;
    seen.goes_to_the_run(&first)?;
    assert_eq!(seen.text().value, "For the first");
    seen.goes_to_the_run(&second)?;
    assert_eq!(seen.text().value, "For the second");
    assert!(seen.sent().is_empty());
    Ok(())
}

/// The keys alone go through the whole window: into the thread, the box and the side chat, and
/// out of each, and every control they stop at has a name.
#[test]
fn the_keys_reach_everything() -> Outcome {
    let mut seen = Seen::at("plan_gate", TALL)?;
    seen.desk.press("c")?;
    assert!(seen.text().focused, "`c` goes to the box");
    seen.desk.press("escape")?;

    let first = seen.desk.focused()?.id;
    let mut stops: Vec<Painted> = Vec::new();
    for _ in 0..200 {
        seen.desk.press("tab")?;
        let stop = seen.desk.focused()?;
        if stops
            .iter()
            .any(|held| held.id == stop.id && !stop.id.is_empty())
        {
            break;
        }
        stops.push(stop);
    }
    let nameless: Vec<_> = stops
        .iter()
        .filter(|stop| stop.label.is_empty() && stop.value.is_empty())
        .collect();
    assert!(nameless.is_empty(), "from `{first}`: {nameless:#?}");
    let reached = |id: &str| stops.iter().any(|stop| stop.id == id);
    let ids: Vec<&str> = stops.iter().map(|stop| stop.id.as_str()).collect();
    for id in ["run-side-chat", "run-menu", "run-option-approve"] {
        assert!(reached(id), "Tab never stops at `{id}`: {ids:?}");
    }
    assert!(!stops.iter().any(|stop| stop.label == "Record"));
    assert!(
        stops.iter().any(|stop| stop.id.ends_with("/step:cap#open")),
        "Tab never stops at a step: {ids:?}"
    );
    assert!(
        stops.iter().any(Painted::is_text),
        "nor at the text: {ids:?}"
    );
    seen.desk.tabs_to("run-menu")?;
    seen.desk.press("down")?;
    seen.desk.press("enter")?;
    assert!(seen.desk.at("run-record-events")?.on);
    seen.desk.press("[")?;
    assert!(!seen.desk.shows("run-record-events"));
    assert_eq!(seen.desk.focused()?.id, "run-menu");
    Ok(())
}

const PILL: &str = "run-model-pill";

/// The panel it opens, and the list in it.
const PICKER: &str = "run-model";
const MODELS: &str = "model-list";

/// The picker opens over the window and moves nothing of it, and stays put while what it is on
/// changes the words of its control. Escape closes it before anything else that is open and goes
/// back to the control. A press elsewhere closes it and does what it does.
#[test]
fn the_picker_of_models_opens_over_the_window() -> Outcome {
    let mut seen = Seen::at("stopped", 900.)?;
    seen.desk.press("[")?;
    let parts = ["run-box", "run-thread", "run-evidence", PILL, "run-resume"];
    let stand = |desk: &mut Desk| parts.map(|part| desk.bounds(part));
    let stood = stand(&mut seen.desk);
    assert!(stood.iter().all(Option::is_some), "{stood:?}");

    seen.desk.click(PILL)?;
    assert!(seen.desk.shows(MODELS));
    assert_eq!(stand(&mut seen.desk), stood, "nothing moves");
    let opened = seen.desk.bounds(PICKER).ok_or("the panel shows")?;
    seen.desk.press("down")?;
    assert!(seen.desk.shows("run-continue"), "another model is picked");
    let goes_on = seen.desk.bounds(PICKER).ok_or("the panel stays")?;
    assert_eq!(goes_on.left(), opened.left(), "it stays under the hand");
    assert_eq!(goes_on.bottom(), opened.bottom(), "it stays under the hand");

    seen.desk.press("escape")?;
    assert!(!seen.desk.shows(MODELS));
    assert_eq!(seen.desk.focused()?.id, PILL);
    assert!(
        seen.desk.shows("run-evidence"),
        "one thing closes at a time"
    );

    seen.desk.press("enter")?;
    assert!(seen.desk.shows(MODELS), "a key opens it");
    seen.desk.click(PILL)?;
    assert!(!seen.desk.shows(MODELS), "the same press closes it");

    seen.desk.click(PILL)?;
    seen.desk.click("run-text")?;
    assert!(!seen.desk.shows(MODELS));
    assert!(seen.text().focused, "the person writes");
    Ok(())
}

/// The letters a person types in the picker are of its search and never the keys of the window, and
/// the key that sends goes on with the model it shows.
#[test]
fn the_picker_of_models_keeps_its_letters() -> Outcome {
    let mut seen = Seen::at("stopped", TALL)?;
    seen.desk.click(PILL)?;
    for key in ["a", "[", "j", "c"] {
        seen.desk.press(key)?;
        assert!(seen.desk.shows(MODELS), "`{key}` leaves the picker open");
        for opens in ["run-side-chat-pane", "run-evidence"] {
            assert!(!seen.desk.shows(opens), "`{key}` opens `{opens}`");
        }
    }
    seen.desk.press("down")?;
    seen.desk.press(&primary("enter"))?;
    let title = seen.desk.label("run-confirmation-title");
    assert!(title.starts_with("Continue with "), "{title}");
    for part in [MODELS, PICKER, PILL] {
        assert!(!seen.desk.shows(part), "`{part}` shows over what is signed");
    }
    seen.desk.press("escape")?;
    assert!(seen.desk.shows(PILL));
    assert!(!seen.desk.shows(MODELS), "it stays closed");
    Ok(())
}

/// Changing the model leaves the workflow role that receives the retry beside the pick.
///
/// Reached by: `crates/render/src/next_model.rs`, `crates/desktop/src/views/run_window/going_on.rs`
#[test]
fn choosing_another_model_keeps_the_stopped_role() -> Outcome {
    let mut seen = Seen::after("stopped", SMALLEST.1, |daemon| {
        let mut served = daemon.served();
        let stopped = served
            .at
            .run
            .stopped_on
            .as_mut()
            .expect("the stopped session");
        stopped.icon = Some(AgentProfileIcon::Cat);
    })?;
    let desk = &mut seen.desk;
    desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
    let model = desk.label(PILL);
    let agent_profile = "run-model-pill/agent-profile";
    assert_eq!(desk.label(agent_profile), "Workflow role: builder");
    desk.click(PILL)?;
    desk.press("down escape")?;
    assert_ne!(desk.label(PILL), model);
    assert_eq!(desk.label(agent_profile), "Workflow role: builder");
    assert!(
        desk.bounds(agent_profile).ok_or("agent_profile")?.right()
            < desk.bounds(PILL).ok_or("model")?.left()
    );
    Ok(())
}

/// In the smallest window the model and its button stand whole, and so does the picker.
#[test]
fn the_smallest_window_shows_the_way_on() -> Outcome {
    for moment in ["stopped", "out_of_quota"] {
        let mut seen = Seen::at(moment, SMALLEST.1)?;
        seen.desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
        let whole = |desk: &mut Desk, id: &str| {
            let at = desk.bounds(id).ok_or(format!("`{id}` does not show"))?;
            let fits = at.top() >= px(0.)
                && f32::from(at.bottom()) <= SMALLEST.1
                && f32::from(at.right()) <= SMALLEST.0;
            fits.then_some(at)
                .ok_or(format!("`{id}` goes past the window: {at:?}"))
        };
        let pill = whole(&mut seen.desk, PILL)?;
        let button = match moment {
            "stopped" => "run-resume",
            _ => "run-continue",
        };
        let button = whole(&mut seen.desk, button)?;
        assert!(pill.right() < button.left(), "{pill:?} before {button:?}");
        assert_eq!(pill.center().y, button.center().y, "in one row");
        seen.desk.click(PILL)?;
        whole(&mut seen.desk, PICKER)?;
        whole(&mut seen.desk, MODELS)?;
        whole(&mut seen.desk, "model-effort")?;
    }
    Ok(())
}

/// What a list asks of a stopped run waits until its window knows which models can run, and what
/// the person does meanwhile takes its place.
#[test]
fn a_list_resumes_a_run_once_its_window_offers_it() -> Outcome {
    let resumes = |seen: &mut Seen| {
        let run = seen.run.clone();
        seen.desk.daemon.served().holds = true;
        let connection = seen.desk.connection.clone();
        connection.update(&mut seen.desk.cx, |connection, cx| {
            let resume = Action::Press(Press::Resume);
            connection.ask_in_run(&run, resume, cx);
        });
        seen.desk.settle()
    };
    let answers = |seen: &mut Seen| {
        for _ in 0..4 {
            seen.desk.daemon.answer_reads();
            seen.desk.settle()?;
        }
        Ok::<_, String>(())
    };
    let mut seen = Seen::away("stopped", TALL, |_| {})?;
    resumes(&mut seen)?;
    assert!(!seen.desk.shows("run-confirmation"));
    answers(&mut seen)?;
    let title = seen.desk.label("run-confirmation-title");
    assert!(title.starts_with("Resume"), "{title}");

    let mut seen = Seen::away("stopped", TALL, |_| {})?;
    resumes(&mut seen)?;
    seen.desk.daemon.answer_reads();
    seen.desk.settle()?;
    seen.desk.write("run-text", "Shorter, please")?;
    answers(&mut seen)?;
    assert!(!seen.desk.shows("run-confirmation"), "they went on writing");
    Ok(())
}

/// Record › Steps says the models of each step: the ones it starts with, then the one its agents
/// run, after the one it took over from.
///
/// Reached by: `crates/protocol/src/views.rs`, `crates/render/src/relay.rs`,
/// `crates/desktop/src/views/run_window/record/steps.rs`
#[test]
fn the_record_says_the_models_of_the_steps() -> Outcome {
    let seats = json!([
        {"role": "reviewer", "agent_profile": "reviewer", "icon": "owl", "cli": "claude",
            "model": "Opus 5.6 · High", "picked": false},
        {"role": "reviewer-alt", "agent_profile": "reviewer-alt", "cli": "antigravity",
            "model": "Antigravity default", "picked": true},
    ]);
    let is_reviewed = |node: &NodeRouteView| node.path.as_str() == "review";
    let mut seen = Seen::after("building", TALL, |daemon| {
        let mut served = daemon.served();
        let nodes = &mut served.at.run.route.nodes;
        nodes.retain(|node| !is_reviewed(node));
        let review = json!({
            "path": "review", "kind": "agent", "in_walk": true, "standing": {"kind": "ahead"},
            "visits": 0, "seats": seats,
        });
        nodes.push(serde_json::from_value(review).expect("a step reads"));
    })?;
    seen.desk.press("[")?;
    seen.desk.click("run-record-steps")?;
    let models = |desk: &mut Desk| {
        let painted = desk.painted().into_iter();
        let models =
            painted.filter(|at| at.role == "Label" && at.id.contains("step:review/model/"));
        models.map(|at| at.label).collect::<Vec<_>>()
    };
    let starts = [
        "reviewer: Opus 5.6 · High",
        "reviewer-alt: Antigravity default",
    ];
    assert_eq!(models(&mut seen.desk), starts);
    let mark = "page/step:review/model/0/agent-profile";
    assert_eq!(seen.desk.label(mark), "Agent profile: reviewer");
    assert!(!seen.desk.shows("page/step:review/model/1/agent-profile"));

    let run = {
        let mut served = seen.desk.daemon.served();
        let run = &mut served.at.run;
        let mut stopped = run.sessions[0].clone();
        stopped.id = SessionId::from_parts(7, 1);
        stopped.node = "review".parse().map_err(|_| "a path")?;
        stopped.visit = 1;
        stopped.model_name = "Opus 5.6".to_string();
        let goes_on = SessionView {
            id: SessionId::from_parts(7, 2),
            goes_on_from: Some(stopped.id.clone()),
            agent_profile: "backup".to_owned(),
            icon: Some(AgentProfileIcon::Fox),
            provider: "codex".to_string(),
            cli: Some(KnownCli::Codex),
            model_name: "GPT 6.2 Sol".to_string(),
            took_over: Some(TookOverView {
                from: stopped.model_name.clone(),
                because: RelayCause::OutOfQuota,
            }),
            ..stopped.clone()
        };
        run.sessions.extend([stopped, goes_on]);
        let mut nodes = run.route.nodes.iter_mut();
        let review = nodes.find(|node| is_reviewed(node));
        let review = review.expect("the step is there");
        review.visits = 1;
        review.seats.truncate(1);
        run.revision += 1;
        run.clone()
    };
    seen.desk.daemon.push_run(&run)?;
    seen.desk.settle()?;
    let runs = "Opus 5.6 then GPT 6.2 Sol, out of quota";
    assert_eq!(models(&mut seen.desk), [runs]);
    assert_eq!(seen.desk.label(mark), "Agent profile: backup");
    Ok(())
}

/// Record › Usage says of each session the model it ran and the one that answered there, and
/// Record › Receipt says each figure of the run once.
///
/// Reached by: `crates/render/src/run_window/record.rs`, `crates/domain/src/relay.rs`,
/// `crates/domain/src/document.rs`
#[test]
fn the_record_says_who_answered() -> Outcome {
    let receipt = {
        let launch = json!(SessionLaunch::example());
        let session = |at: u64, extra: serde_json::Value| {
            let mut session = json!({
                "id": SessionId::from_parts(9, u128::from(at)), "node": "build", "provider": "claude",
                "cli": "claude", "model": "claude-opus-5-6", "model_name": "Opus 5.6",
                "sandbox": "seatbelt", "launch": launch,
            });
            let fields = extra.as_object().cloned().unwrap_or_default();
            session.as_object_mut().expect("it is one").extend(fields);
            session
        };
        let flagged = json!({"model_name": "Opus 4.8", "from": "Opus 5.6", "because": "flagged"});
        let sessions = [
            session(1, json!({})),
            session(2, json!({"stand_in": flagged})),
            session(3, json!({})),
        ];
        let mut receipt = json!(Receipt::example());
        receipt["sessions"] = json!(sessions);
        receipt
    };
    let mut seen = Seen::after("capping_on_sol", TALL, |daemon| {
        let mut served = daemon.served();
        for session in &mut served.at.run.sessions {
            session.accounting = Some(SessionAccounting::default());
        }
        served.at.run.receipt = Some(Digest::example());
        served.receipt = receipt;
    })?;
    let says = |desk: &mut Desk, role: &str, of: &str| {
        let painted = desk.painted().into_iter();
        let models = painted.filter(|at| at.role == role && at.id.contains(of));
        models.map(|at| at.label).collect::<Vec<_>>()
    };
    seen.desk.press("[")?;
    seen.desk.click("run-record-usage")?;
    let sessions = [
        "build · Opus 5.6 · High · visit 1",
        "build · GPT 6.2 Sol · Medium · visit 1",
        "build · Opus 5.6 · High · visit 1",
    ];
    assert_eq!(says(&mut seen.desk, "Button", "page/session:"), sessions);
    seen.desk.click("run-record-receipt")?;
    let figures = ["Opus 5.6", "Opus 5.6 then Opus 4.8, flagged request"];
    assert_eq!(says(&mut seen.desk, "Label", "page/models/"), figures);
    Ok(())
}

/// In a narrow window the list at the side lies over the page and over nothing else: it starts
/// where it does beside the page, and the title and the status row stay at hand.
///
/// Reached by: `crates/desktop/src/windows/main_window/navigation.rs`
#[test]
fn the_list_at_the_side_covers_the_page_alone() -> Outcome {
    for maintained in [false, true] {
        let mut seen = Seen::at("building", SMALLEST.1)?;
        let store = seen.desk.store.clone();
        store.update(&mut seen.desk.cx, |s, cx| {
            s.maintenance_reason = maintained.then(|| "A migration waits.".to_string());
            cx.notify();
        });
        seen.desk.settle()?;
        let starts = |seen: &mut Seen| {
            let first = seen.desk.bounds("nav-inbox");
            first.map(|at| at.top()).ok_or("the list is not there")
        };
        let beside = starts(&mut seen)?;
        seen.desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
        assert!(starts(&mut seen).is_err(), "it gives its place to the page");
        seen.desk.click("titlebar-sidebar")?;
        assert_eq!(starts(&mut seen)?, beside, "maintained: {maintained}");
        seen.desk.click("titlebar-daemon-chip")?;
        let daemons = seen.desk.bounds(&format!("daemon-opt-{HOME}"));
        assert!(daemons.is_some(), "the status row answers");
    }
    Ok(())
}

/// A notice longer than the status row wraps, up to three lines, and the rest of the row stays on
/// one.
#[test]
fn a_long_notice_wraps_in_the_status_row() -> Outcome {
    let mut seen = Seen::at("building", SMALLEST.1)?;
    seen.desk.is_this_big(SMALLEST.0, SMALLEST.1)?;
    let mut heights = |words: String| -> Outcome<_> {
        let store = seen.desk.store.clone();
        store.update(&mut seen.desk.cx, |s, cx| {
            s.status_notice = Some(StatusNotice {
                message: words,
                is_error: false,
            });
            cx.notify();
        });
        seen.desk.settle()?;
        let row = seen.desk.bounds("status-row").ok_or("no status row")?;
        assert!(row.bottom() <= px(SMALLEST.1));
        let mut tall = |at: &str| {
            let at = seen.desk.bounds(at).ok_or("it is not painted")?;
            Ok::<_, String>(at.size.height)
        };
        Ok((
            tall("status-notice")?,
            tall("titlebar-daemon-chip")?,
            row.size.height,
        ))
    };
    let (line, chip, row) = heights("Saved".to_string())?;
    let (long, same_chip, taller) = heights("Claude Code does not list this model. ".repeat(4))?;
    assert!(long > line && taller > row);
    assert_eq!(chip, same_chip);
    let (most, _, tallest) = heights("Claude Code does not list this model. ".repeat(40))?;
    assert_eq!(most, line * 3.);
    assert!(tallest < row * 3.);
    Ok(())
}

/// The words that warn of what is not in the plan lead to the first of those files, from the box
/// and from the row of a question that is not in it.
///
/// Reached by: `crates/render/src/run_window/deciding.rs`, `crates/protocol/src/thread.rs`
#[test]
fn what_a_question_warns_of_opens_the_first_file() -> Outcome {
    const WARNS: &str = "Two files were not in the plan. One is an existing test.";
    const FIRST: &str = "tests/waits.sh";
    for may_answer in [true, false] {
        let mut seen = Seen::after("ship_gate", TALL, |daemon| {
            let mut served = daemon.served();
            let thread = &mut served.at.thread;
            thread
                .addressees
                .retain(|to| may_answer || !matches!(to.to, AddresseeKind::Decision { .. }));
            for entry in &mut thread.entries {
                if let ThreadEntryBody::Decision {
                    state: DecisionState::Open { .. },
                    not_in_the_plan,
                    ..
                } = &mut entry.body
                {
                    *not_in_the_plan = Some(NotInThePlan {
                        says: WARNS.into(),
                        opens: FIRST.into(),
                    });
                }
            }
        })?;
        let warns = |at: &Painted| at.label == WARNS && at.role == "Link";
        let warning = seen.desk.find(warns).ok_or("nothing warns")?;
        assert_eq!(warning.is_under("run-box"), may_answer, "{warning:?}");
        seen.desk.click(&warning.id)?;
        let run = seen.run.clone();
        let open = seen.desk.store.read_with(&seen.desk.cx, |s, _| {
            s.run_screen(&run).and_then(|it| it.evidence().cloned())
        });
        assert_eq!(open, Some(Evidence::File { path: FIRST.into() }));
    }
    Ok(())
}

/// `n` goes through what the decision is about and nobody opened yet, one place at a time, and a
/// place that was opened is told to the daemon once.
#[test]
fn a_key_goes_to_the_next_place_nobody_opened() -> Outcome {
    let mut seen = Seen::at("plan_gate", TALL)?;
    let run = seen.run.clone();
    let on_show = |seen: &Seen| -> Option<Evidence> {
        seen.desk.store.read_with(&seen.desk.cx, |s, _| {
            s.run_screen(&run)
                .and_then(|screen| screen.evidence().cloned())
        })
    };
    let mut met = Vec::new();
    for _ in 0..10 {
        seen.desk.press("n")?;
        let Some(place) = on_show(&seen) else { break };
        if met.last() == Some(&place) {
            break;
        }
        met.push(place);
    }
    assert!(met.len() > 1, "{met:?}");
    let opened = seen.desk.daemon.served().opened.clone();
    let mut once = opened.clone();
    once.sort();
    once.dedup();
    assert_eq!(once.len(), opened.len(), "told once each: {opened:?}");
    Ok(())
}

/// Every state a run can be in, as a daemon answered it, paints whole in both themes and in the
/// smallest window: its title, the first and the last thing that happened, and a place to write or
/// why there is none. Nothing in the thread is wider than the thread.
///
/// Reached by: `crates/testkit/data/run_thread.json`, `crates/protocol/src/thread.rs`,
/// `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`
#[test]
fn every_recorded_state_paints_whole() -> Outcome {
    let script = RunWindowScript::load().map_err(|error| error.to_string())?;
    let recorded = RecordedRun::all().map_err(|error| error.to_string())?;
    let daemon = ScriptDaemon::new(script, "planning", Role::Approver)?;
    let mut desk = Desk::preview(daemon, TALL)?;
    let mut wrong = Vec::new();
    for state in &recorded {
        let words = state.state.replace('_', " ");
        desk.press(&primary("k"))?;
        desk.cx.simulate_input(&format!("State: {words}"));
        desk.settle()?;
        desk.press("enter")?;
        for (width, height) in [(WIDE, TALL), (SMALLEST.0, SMALLEST.1), (WIDE, TALL)] {
            desk.is_this_big(width, height)?;
            let mut fails = |why: &str| wrong.push(format!("{words} at {width}×{height}: {why}"));
            if desk.label("run-title").is_empty() {
                fails("no title");
                continue;
            }
            if !desk.shows("run-box") && !desk.shows("run-read-only") {
                fails("nowhere to write, and no reason");
            }
            let Some(thread) = desk.bounds("run-thread") else {
                fails("no thread");
                continue;
            };
            let foot = desk.bounds("run-box").or(desk.bounds("run-read-only"));
            if foot.is_some_and(|foot| f32::from(foot.bottom()) > height) {
                fails("its box goes past the window");
            }
            let painted = desk.painted();
            let rows = painted.iter().filter(|at| at.is_under("run-thread"));
            let ids: Vec<String> = rows.map(|at| at.id.clone()).collect();
            if ids.is_empty() {
                fails("an empty thread");
            }
            for id in ids {
                let Some(row) = desk.bounds(&format!("row:{id}")) else {
                    continue;
                };
                if row.left() < thread.left() || row.right() > thread.right() {
                    fails(&format!("`{id}` is wider than the thread"));
                }
            }
        }
        desk.press(&primary("shift-t"))?;
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// The steps of a long run, and the lines its agent wrote in the one at work.
const LONG: (usize, u32) = (300, 20_000);

/// The same for a run that has just begun.
const JUST_BEGUN: (usize, u32) = (2, 40);

/// The rows a window can have in front of it beyond the ones of another: where each one breaks
/// differs.
const LEEWAY: usize = 12;

/// How many times the wheel turns while each frame is timed.
const TURNS: usize = 60;

/// What the window paints of a run with so many lines in its thread and in its step at work, and
/// how long its frames take while the wheel turns, shortest first.
fn long_run((lines, said): (usize, u32)) -> Outcome<(usize, Vec<Duration>)> {
    let mut seen = Seen::after("building", SHORT, |daemon| {
        let mut served = daemon.served();
        let before = (0..lines).map(|at| line(&format!("line-{at}"), &format!("Line {at}")));
        served.at.thread.entries.splice(0..0, before);
        let run = served.at.run.id.clone();
        let works = served
            .at
            .thread
            .entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.body {
                ThreadEntryBody::Step {
                    sessions, state, ..
                } if *state == VisitState::Running => sessions.last().cloned(),
                _ => None,
            });
        let session = works.expect("an agent works");
        let items = (0..said).map(|at| VoiceMessage {
            run_id: run.clone(),
            session_id: session.clone(),
            seq: u64::from(at) + 1,
            first_seq: u64::from(at) + 1,
            at: Timestamp::from_millis(1_766_570_380_000),
            turn: Some(at + 1),
            tool_call: None,
            kind: "voice".to_string(),
            text: format!("I read line {at} of the policy and it says what it should."),
            stand_in: None,
        });
        let page = Page {
            items: items.collect(),
            next_cursor: None,
        };
        served.said = Some((session, page));
    })?;
    let mut took = Vec::with_capacity(TURNS);
    for turn in 0..TURNS {
        let by = if turn < TURNS / 2 { 240. } else { -240. };
        seen.desk.turns_the_wheel("run-thread", by)?;
        took.push(seen.desk.frame());
    }
    took.sort();
    let painted = seen.desk.painted().into_iter();
    let rows = painted.filter(|at| at.is_under("run-thread")).count();
    Ok((rows, took))
}

/// What a run said for hours costs no more to paint than what it says in its first minute: the
/// rows on show are painted and the rest is only known to be there. The times go to the test's
/// output, and no assertion rests on them.
#[test]
fn a_long_run_paints_what_shows_and_no_more() -> Outcome {
    let (few, _) = long_run(JUST_BEGUN)?;
    let (many, took) = long_run(LONG)?;
    let at = |part: usize| {
        took.get(took.len() * part / 100)
            .copied()
            .unwrap_or_default()
    };
    println!(
        "{} lines and {} said: {many} rows painted, a frame in {:?}, 95 of 100 under {:?}",
        LONG.0,
        LONG.1,
        at(50),
        at(95)
    );
    assert!(many > 0);
    assert!(
        many <= few + LEEWAY,
        "{many} rows painted of a long run, {few} of one that has just begun"
    );
    Ok(())
}
