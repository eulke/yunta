//! What a person does with a part of a plan: the links of its card leave a note in the box, take it
//! out again, and send it with the answer beside everything else the reader said. What they read
//! or quote of a round that another one replaced never passes for the round that waits for them.

// The recorded runs build on Unix alone.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic)]

use yunta_domain::document::{Part, Passage};
use yunta_domain::id::{Digest, TaskId, Timestamp};
use yunta_protocol::methods::{DecisionResolveResult, PartNote, Role};
use yunta_protocol::thread::{DecisionState, ThreadEntryBody};
use yunta_protocol::views::{DecisionView, NoteState, NoteView};
use yunta_render::run_window::ARMED_AFTER_MS;
use yunta_render::run_window::{
    Action, Call, NoteOn, NoteStanding, Press, Quoted, Reaction, RunWindow, Ticket, Writing,
    WritingBox,
};
use yunta_testkit::run_thread::RecordedRun;

const PREFER: &str = "Prefer: a setting per customer";

/// Somebody at a run, and a daemon that answers what the window reads.
struct Reader {
    window: RunWindow,
    run: RecordedRun,
    now: Timestamp,
}

impl Reader {
    fn of(state: &str) -> Self {
        Self::at(RecordedRun::in_state(state).expect("the run is recorded"))
    }

    fn at(run: RecordedRun) -> Self {
        let window = RunWindow::new(run.run.id.clone(), Role::Approver, "window".to_string());
        let now = run.thread.entries.last().expect("the run did something").at;
        let mut reader = Self { window, run, now };
        reader.does(Action::Open);
        reader
    }

    /// Does `action`, answers what it reads, and gives back the rest.
    fn does(&mut self, action: Action) -> Vec<Call> {
        let reaction = self.window.act(action, self.now);
        self.answers(reaction)
    }

    fn answers(&mut self, reaction: Reaction) -> Vec<Call> {
        let mut left = Vec::new();
        let mut calls = reaction.send;
        while !calls.is_empty() {
            let call = calls.remove(0);
            let next = match call {
                Call::ReadRun(_) => self.window.run_read(self.run.run.clone(), self.now),
                Call::ReadThread(_) => self.window.thread_read(self.run.thread.clone()),
                Call::ReadDecision(ticket, ref asked) if asked.notes.is_empty() => {
                    let held = self.gate().clone();
                    self.window.decision_read(ticket, held, self.now)
                }
                call => {
                    left.push(call);
                    continue;
                }
            };
            calls.extend(next.send);
        }
        left
    }

    fn gate(&mut self) -> &mut DecisionView {
        self.run
            .decision
            .as_mut()
            .expect("the run waits for its gate")
    }

    /// The plans of the run, the first round first.
    fn documents(&self) -> Vec<Digest> {
        let entries = self.run.thread.entries.iter();
        let documents = entries.filter_map(|entry| match &entry.body {
            ThreadEntryBody::Plan { document, .. } => Some(document.clone()),
            _ => None,
        });
        documents.collect()
    }

    fn document(&self) -> Digest {
        self.documents().pop().expect("the run has a plan")
    }

    fn choice(&self) -> Quoted {
        Quoted {
            part: Part::Choice {
                id: TaskId::parse("limit").expect("a name of a choice"),
            },
            passage: None,
            document: Some(self.document()),
            removed: false,
            words: "A constant in the code".to_string(),
        }
    }

    fn risk(&self) -> Quoted {
        Quoted {
            part: Part::Risks,
            passage: Passage::new(1, 1).ok(),
            words: "Retries pile up".to_string(),
            ..self.choice()
        }
    }

    fn step(&self) -> Quoted {
        Quoted {
            part: Part::Step {
                step: TaskId::parse("cap").expect("a name of a step"),
            },
            words: "Cap the wait".to_string(),
            ..self.choice()
        }
    }

    /// `place` in the round before the last one.
    fn before(&self, place: Quoted) -> Quoted {
        let [first, _] = self.documents().try_into().expect("the run has two rounds");
        Quoted {
            document: Some(first),
            ..place
        }
    }

    /// The places of the last gate that the window tells the daemon somebody opened.
    fn opens(&mut self, place: Quoted) -> Vec<String> {
        let Quoted { part, document, .. } = place;
        let sent = self.does(Action::Opened { part, document });
        let marks = sent.into_iter().filter_map(|call| match call {
            Call::MarkOpened(mark) => Some(mark.place),
            _ => None,
        });
        marks.collect()
    }

    fn leaves(&mut self, place: Quoted, text: &str) {
        let text = text.to_string();
        self.does(Action::Note { place, text });
    }

    fn the_box(&self) -> Writing {
        match self.window.writing_box(self.now) {
            WritingBox::Writing(writing) => *writing,
            other => panic!("nobody writes in {other:?}"),
        }
    }

    /// The notes above the text, with the ones a link left marked by a star.
    fn notes(&self) -> Vec<String> {
        let notes = self.the_box().notes.into_iter();
        let notes = notes.map(|note| match note.standing {
            NoteStanding::Marked => format!("* {}", note.words),
            _ => note.words,
        });
        notes.collect()
    }

    /// Presses the button that sends the plan back. Gives the ticket of what the window asks
    /// before it is signed, and the notes the answer would carry.
    fn goes(&mut self) -> (Ticket, Vec<PartNote>) {
        let writing = self.the_box();
        let main = writing.main().expect("one button goes first").press.clone();
        let sent = self.does(Action::Press(main));
        match sent.as_slice() {
            [Call::ReadDecision(ticket, asked)] => (*ticket, asked.notes.clone()),
            other => panic!("the window asked {other:?}"),
        }
    }

    /// The run a moment later, in `state`.
    fn moves_to(&mut self, state: &str) {
        let mut run = RecordedRun::in_state(state).expect("the run is recorded");
        run.run.revision = self.run.run.revision + 1;
        run.thread.revision = run.run.revision;
        run.run.id = self.run.run.id.clone();
        self.run = run;
    }

    /// The words that did not arrive.
    fn unsent(&self) -> Vec<String> {
        let unsent = self.window.outgoing().into_iter();
        unsent.map(|message| message.text).collect()
    }
}

fn note(place: &Quoted, text: &str) -> PartNote {
    PartNote {
        part: place.part.clone(),
        passage: place.passage,
        text: text.to_string(),
    }
}

#[test]
fn a_link_leaves_a_note_and_a_second_press_takes_it_out() {
    let mut reader = Reader::of("plan_gate");
    let choice = reader.choice();
    assert_eq!(
        reader.window.note_on(&choice, PREFER),
        Some(NoteOn::Offered)
    );
    reader.leaves(choice.clone(), PREFER);
    assert_eq!(reader.window.note_on(&choice, PREFER), Some(NoteOn::Held));
    assert_eq!(reader.notes(), [format!("* {PREFER}")]);
    let main = reader.the_box().main().map(|main| main.label.clone());
    assert_eq!(main.as_deref(), Some("Request changes"));

    // Another option of the same choice takes its place: a person prefers one.
    reader.leaves(choice.clone(), "Prefer: no limit");
    assert_eq!(reader.notes(), ["* Prefer: no limit"]);
    assert_eq!(
        reader.window.note_on(&choice, PREFER),
        Some(NoteOn::Offered)
    );

    reader.leaves(choice.clone(), "Prefer: no limit");
    assert_eq!(reader.notes(), [""; 0]);
}

#[test]
fn several_ways_to_send_a_plan_back_keep_their_names_with_a_note() {
    let mut run = RecordedRun::in_state("plan_gate").expect("the run is recorded");
    let menu = &mut run.decision.as_mut().expect("the plan waits").menu;
    let back = menu
        .iter()
        .find(|entry| entry.to_node.is_some())
        .expect("a way back");
    let mut again = back.clone();
    again.option = "restart".parse().expect("an option");
    again.label = "Start over".to_string();
    menu.push(again);
    let mut reader = Reader::at(run);
    reader.leaves(reader.choice(), PREFER);
    let writing = reader.the_box();
    let labels: Vec<_> = writing
        .buttons
        .iter()
        .map(|button| button.label.as_str())
        .collect();
    assert!(labels.contains(&"Ask for changes with this note"));
    assert!(labels.contains(&"Start over with this note"));
}

#[test]
fn an_answer_carries_what_the_links_left_and_what_the_reader_wrote() {
    let mut reader = Reader::of("plan_gate");
    let (choice, risk) = (reader.choice(), reader.risk());
    let step = reader.step();
    let held = |place: &Quoted, mine, text: &str| NoteView {
        index: 0,
        author: "ada".to_string(),
        mine,
        part: place.part.clone(),
        passage: place.passage,
        quoted_lines: Vec::new(),
        text: text.to_string(),
        state: NoteState::Pending,
        answers: Vec::new(),
        passage_status: None,
    };
    let kept = [
        held(&risk, true, "Say it in the guide."),
        held(&step, false, "Somebody else's."),
    ];
    reader.gate().notes.extend(kept);
    let mut reader = Reader::at(reader.run);
    reader.leaves(choice.clone(), PREFER);
    reader.leaves(risk.clone(), "Check it first");
    reader.leaves(step.clone(), "Leave it out");
    reader.does(Action::Quote(choice.clone()));
    reader.does(Action::Write("Ask me first.".to_string()));
    assert_eq!(
        reader.goes().1,
        [
            note(&choice, &format!("{PREFER}\nAsk me first.")),
            note(&risk, "Say it in the guide.\nCheck it first"),
            note(&step, "Leave it out"),
        ]
    );
}

#[test]
fn a_note_of_a_link_opens_in_the_box_and_its_link_still_takes_it_out() {
    let mut reader = Reader::of("plan_gate");
    let choice = reader.choice();
    reader.leaves(choice.clone(), PREFER);
    let row = reader.the_box().notes.remove(0);
    reader.does(Action::OpenNote(row));
    let writing = reader.the_box();
    assert_eq!((writing.text.as_str(), writing.notes.len()), (PREFER, 0));
    assert_eq!(reader.window.note_on(&choice, PREFER), Some(NoteOn::Held));

    reader.does(Action::Write(format!("{PREFER}\nAnd say why.")));
    reader.leaves(choice.clone(), PREFER);
    let writing = reader.the_box();
    assert_eq!(writing.text, "And say why.");
    assert!(
        writing.quote.is_some(),
        "what is left is about the same place"
    );

    reader.does(Action::Write(PREFER.to_string()));
    reader.leaves(choice, PREFER);
    let writing = reader.the_box();
    assert_eq!((writing.text.as_str(), writing.quote), ("", None));
}

#[test]
fn a_note_nobody_sent_outlives_the_gate_it_was_for() {
    let mut reader = Reader::of("plan_gate");
    let choice = reader.choice();
    reader.leaves(choice.clone(), PREFER);
    reader.moves_to("building");
    let moved = reader.window.run_read(reader.run.run.clone(), reader.now);
    reader.answers(moved);
    assert_eq!(
        reader.unsent(),
        [format!("> choice limit  A constant in the code\n{PREFER}")]
    );
}

#[test]
fn a_note_that_went_with_the_answer_is_not_left_to_send() {
    let mut reader = Reader::of("plan_gate");
    let choice = reader.choice();
    reader.leaves(choice.clone(), PREFER);
    let (asked, notes) = reader.goes();
    assert_eq!(notes, [note(&choice, PREFER)]);
    let shown = reader.gate().clone();
    let shows = reader.window.decision_read(asked, shown, reader.now);
    reader.answers(shows);
    reader.does(Action::Accept(true));
    reader.now = reader.now.saturating_add_millis(ARMED_AFTER_MS);
    let signed = reader.does(Action::Confirm);
    let [Call::Resolve(ticket, _)] = signed.as_slice() else {
        panic!("the window asked {signed:?}");
    };
    reader.moves_to("building");
    let result = DecisionResolveResult {
        run: reader.run.run.clone(),
        rebound: Vec::new(),
        granted: None,
        picked: None,
        warnings: Vec::new(),
    };
    let taken = reader.window.answered(*ticket, result, reader.now);
    reader.answers(taken);
    assert_eq!(reader.unsent(), [""; 0]);
}

#[test]
fn a_plan_nobody_answers_for_takes_no_note() {
    let reader = Reader::of("building");
    let decided = reader.run.thread.entries.iter().any(|entry| {
        matches!(
            &entry.body,
            ThreadEntryBody::Decision {
                state: DecisionState::Answered { .. },
                ..
            }
        )
    });
    assert!(decided, "the plan of this run was answered");
    assert_eq!(reader.window.note_on(&reader.choice(), PREFER), None);

    let mut other = Reader::of("plan_gate").choice();
    other.document = None;
    let reader = Reader::of("plan_gate");
    assert_eq!(reader.window.note_on(&other, PREFER), None);
    assert!(
        matches!(reader.the_box().buttons.first(), Some(button) if button.press != Press::Send)
    );
}

#[test]
fn a_part_of_a_replaced_round_is_quoted_as_words_that_name_the_round() {
    let mut reader = Reader::of("plan_gate_round_2");
    let choice = reader.before(reader.choice());
    let words = reader
        .window
        .quoting()
        .map(|quoting| quoting.words(&choice));
    assert_eq!(words.as_deref(), Some("Quote in note"));
    reader.does(Action::Quote(choice));
    let writing = reader.the_box();
    assert_eq!(writing.quote, None, "the new round takes no note on it");
    assert_eq!(
        writing.text,
        "> round 1, choice limit  A constant in the code\n"
    );

    // The same choice of the round that waits takes the note.
    let choice = reader.choice();
    reader.does(Action::Quote(choice.clone()));
    let quoting = reader.window.quoting().expect("a gate takes notes");
    assert_eq!(quoting.words(&choice), "Quoted in note");
    assert_eq!(
        quoting.words(&reader.before(choice.clone())),
        "Quote in note"
    );
    let (_, notes) = reader.goes();
    let places: Vec<&Part> = notes.iter().map(|note| &note.part).collect();
    assert_eq!(places, [&choice.part]);
}

#[test]
fn a_step_of_a_replaced_round_opens_without_reading_the_new_one() {
    let mut reader = Reader::of("plan_gate_round_2");
    let step = reader.step();
    assert_eq!(reader.opens(reader.before(step.clone())), [""; 0]);
    assert_eq!(reader.opens(step), ["step:cap"]);
}

#[test]
fn a_note_shows_on_the_round_it_is_about() {
    let mut reader = Reader::of("plan_gate_round_2");
    let step = reader.step();
    reader.leaves(step.clone(), "Say it in the guide.");
    let on = |place: Quoted| reader.window.notes(place.document.as_ref()).len();
    assert_eq!(on(step.clone()), 1);
    assert_eq!(on(reader.before(step)), 0);
}
