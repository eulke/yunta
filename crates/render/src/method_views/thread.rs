//! A run as a person reads it from top to bottom, for `yunta read`: every row of its thread as
//! text. The daemon words each line, and this puts a heading on it and says when.

use surco_core::{Block, Document, KeyValueRow, ListItem, RichText, TextRun};
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::document::PlanChoice;
use yunta_domain::grant::Notation;
use yunta_domain::id::{NodePath, Timestamp};
use yunta_domain::mark::{Answerer, Mark, Marked};
use yunta_domain::visits::{ordinal, VisitsSign};
use yunta_protocol::thread::{
    ChangedFile, CheckFailure, DecisionState, PlanStanding, RunThread, ThreadEntry,
    ThreadEntryBody, ThreadTask,
};
use yunta_protocol::views::{DeliveryView, FindingView, NodeRouteView, RunView};

use super::core::format_utc_timestamp_ms;
use super::reading::files_table;
use crate::blocks::{
    code_block, headline_doc, kv, kv_block, kv_code, list_block, note, prose, section,
    section_toned, titled_doc,
};
use crate::mark::tone_of;
use crate::plan::finding_severity_label;
use crate::run_window::evidence::short_commit;
use crate::run_window::record::step_says;
use crate::run_window::{checks_say, plan_says};
use crate::views::{checks_came_to, whose_change};
use crate::words::capital;

/// Renders the thread of a run: where it is, every row in order, and who takes the reader's
/// words. Text opens nothing, so what a screen keeps inside a row stands before it.
#[must_use]
pub fn render_run_thread(thread: &RunThread) -> Document {
    let title = format!("run {}", thread.run.short_id());
    let mut doc = headline_doc(Tone::Info, None, title, &thread.moment);
    if thread.outlook.text != thread.moment {
        let when = thread.outlook.at.map(|at| format!(" {}", time(at)));
        let when = when.unwrap_or_default();
        doc = doc.with(prose(format!("{}{when}", thread.outlook.text)));
    }
    doc = thread.every_row().map(row).fold(doc, Document::with);
    if thread.addressees.is_empty() {
        return doc;
    }
    let takes = thread
        .addressees
        .iter()
        .map(|addressee| match &addressee.note {
            Some(note) => format!("{}. {note}", addressee.label),
            None => addressee.label.clone(),
        })
        .collect();
    doc.with(section(
        "Who takes your words",
        vec![list_block(false, takes)],
    ))
}

/// Renders a visit of a step where no agent worked: how it ended and what it printed.
#[must_use]
pub fn render_run_visit(thread: &RunThread, step: &NodePath, visit: u32) -> Document {
    let doc = titled_doc(format!("{step}, {} visit", ordinal(visit)));
    let is_it = |entry: &&ThreadEntry| matches!(&entry.body, ThreadEntryBody::Step { node, visit: nth, .. } if node == step && *nth == visit);
    let told: Vec<Block> = thread.every_row().filter(is_it).map(row).collect();
    if told.is_empty() {
        return doc.with(prose("Nothing was said here."));
    }
    told.into_iter().fold(doc, Document::with)
}

/// Renders a step that no visit has: whether the run has yet to come to it, or why it does not.
#[must_use]
pub fn render_step_with_no_visit(run: &RunView, step: &NodeRouteView) -> Document {
    titled_doc(step.path.as_str()).with(prose(capital(&step_says(run, step))))
}

fn time(at: Timestamp) -> String {
    format_utc_timestamp_ms(at.as_millis())
}

fn line<const N: usize>(parts: [&str; N]) -> String {
    let said: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    said.join(" · ")
}

fn prose_of(text: &str) -> impl Iterator<Item = Block> + '_ {
    text.split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty())
        .map(prose)
}

fn row(entry: &ThreadEntry) -> Block {
    let at = time(entry.at);
    match &entry.body {
        ThreadEntryBody::Request { text, by, follows } => {
            let mut says: Vec<Block> = prose_of(text).collect();
            if let Some(follows) = follows {
                says.push(note(format!("Follows {}", follows.run.short_id())));
                says.extend(whose_change(follows).map(|change| note(format!("Includes {change}"))));
            }
            says.push(note(at));
            section(line(["Request", by]), says)
        }
        ThreadEntryBody::Step {
            label,
            by,
            state,
            summary,
            output,
            findings,
            cost,
            sign,
            ..
        } => {
            let mut says: Vec<Block> = prose_of(summary).collect();
            says.extend(
                output
                    .as_deref()
                    .map(|output| code_block("Output", None, output)),
            );
            if !findings.is_empty() {
                says.push(list_block(false, findings.iter().map(finding).collect()));
            }
            let by = by.as_deref().unwrap_or_default();
            let cost = cost.as_deref().unwrap_or_default();
            says.push(note(line([by, cost, &visits(sign.as_ref()), &at])));
            let word = Answerer::Unknown.word_of(state);
            section_toned(tone_of(state.mark()), line([label, word]), says)
        }
        ThreadEntryBody::Message {
            to,
            by,
            text,
            interrupts,
            ..
        } => {
            let mut says: Vec<Block> = prose_of(text).collect();
            let interrupted = if *interrupts {
                "Interrupted its turn"
            } else {
                ""
            };
            says.push(note(line([interrupted, &at])));
            section(format!("{by} to {to}"), says)
        }
        ThreadEntryBody::Plan {
            round,
            standing,
            headline,
            summary,
            tasks,
            choices,
            ..
        } => {
            let title = plan_says(*standing, *round);
            let mut says = Vec::new();
            // The title of one that was replaced says so, and nothing else is said of it.
            let mut headline = headline.as_str();
            if *standing == PlanStanding::Replaced {
                headline = "";
            } else {
                says.extend(prose_of(summary));
                says.push(tasks_list(tasks));
                if !choices.is_empty() {
                    let choices = choices.iter().map(choice).collect();
                    says.push(section(
                        "Choices made for you",
                        vec![list_block(false, choices)],
                    ));
                }
            }
            says.push(note(at));
            section(line([title.as_str(), headline]), says)
        }
        ThreadEntryBody::Checks {
            commit,
            label,
            state,
            passed,
            failed,
            failures,
            sign,
            ..
        } => {
            let mut says: Vec<Block> = failures.iter().map(failure).collect();
            says.push(note(line([
                &format!("commit {}", short_commit(commit)),
                &visits(sign.as_ref()),
                &at,
            ])));
            let title = checks_say(label, *state, *passed, *failed);
            section_toned(tone_of(state.mark()), title, says)
        }
        ThreadEntryBody::Decision {
            question,
            detail,
            caution,
            state,
            ..
        } => decision(question, detail, caution.as_deref(), state, &at),
        ThreadEntryBody::Changes { files, .. } => {
            let counts = files.iter().map(|file| {
                (
                    file.previous_path.as_deref(),
                    file.path.as_str(),
                    file.added,
                    file.removed,
                )
            });
            let mut says = vec![files_table(counts)];
            says.push(note(at));
            let count = |of: fn(&ChangedFile) -> usize| files.iter().map(of).sum::<usize>();
            let (added, removed) = (count(|file| file.added), count(|file| file.removed));
            let changed = counted(files.len(), "file", "files");
            section(
                line(["Changes", &changed, &format!("+{added} -{removed}")]),
                says,
            )
        }
        ThreadEntryBody::Fact { text, mark } => {
            section_toned(mark.map_or(Tone::Muted, tone_of), text, vec![note(at)])
        }
        ThreadEntryBody::Outcome { headline, .. } => {
            let mut says = vec![kv_block(outcome(&entry.body))];
            says.push(note(at));
            section(headline, says)
        }
        ThreadEntryBody::FollowedBy { run } => {
            section(format!("Followed by {}", run.short_id()), vec![note(at)])
        }
    }
}

fn visits(sign: Option<&VisitsSign>) -> String {
    sign.map(VisitsSign::clause).unwrap_or_default()
}

fn finding(finding: &FindingView) -> String {
    let severity = finding_severity_label(finding.severity);
    let answer = finding.answer.as_ref();
    let answer = answer.map(|answer| format!("Answer: {answer}"));
    let says = line([
        &finding.summary,
        finding.detail.as_deref().unwrap_or_default(),
        &answer.unwrap_or_default(),
    ]);
    format!("{severity}: {says}")
}

/// Two lines for each task: which it is and how it goes, then what proves it, who does it and the
/// files it changes. A table would cut the second one short on a narrow screen.
fn tasks_list(tasks: &[ThreadTask]) -> Block {
    let items = tasks.iter().map(|task| {
        let word = Answerer::Unknown.word_of(&task.state);
        let says = RichText::new()
            .push_run(TextRun::plain(task.id.as_str()).strong())
            .push_plain(format!(" · {} · ", task.title))
            .push_tone(tone_of(task.state.mark()), word);
        let commit = task.commit.as_deref().map(short_commit);
        ListItem::new(says).child(note(line([
            task.proof.words(),
            task.change.as_deref().unwrap_or_default(),
            task.by.as_deref().unwrap_or_default(),
            &commit.unwrap_or_default(),
            &task.paths.join(", "),
        ])))
    });
    Block::List {
        ordered: false,
        items: items.collect(),
    }
}

fn choice(choice: &PlanChoice) -> String {
    let mut said = format!("{} {}. {}", choice.question, choice.choice, choice.why);
    if !choice.alternatives.is_empty() {
        let others = choice.alternatives.join(", ");
        said.push_str(&format!(" Alternatives considered: {others}."));
    }
    said
}

fn failure(failure: &CheckFailure) -> Block {
    let exit = failure.exit_code.map(|code| format!("exit {code}"));
    let title = line([&failure.name, exit.as_deref().unwrap_or_default()]);
    code_block(title, None, &failure.output)
}

fn decision(
    question: &str,
    detail: &str,
    caution: Option<&str>,
    state: &DecisionState,
    at: &str,
) -> Block {
    let mut says: Vec<Block> = prose_of(detail).collect();
    says.extend(caution.into_iter().flat_map(prose_of));
    // by hand: the title is the question, and what somebody answered goes under it
    let title = match state {
        DecisionState::Open { deadline, .. } => {
            if let Some(deadline) = deadline {
                let due = time(deadline.at);
                says.push(note(match &deadline.takes {
                    Some(option) => format!("Answers itself with {option} at {due}"),
                    None => format!("Due at {due}"),
                }));
            }
            // Text has no solid sign, so an open question says that it waits, also one about a
            // failure.
            line([question, Answerer::Unknown.word(Mark::NeedsYou)])
        }
        DecisionState::Answered {
            answer,
            by,
            text,
            notes,
        } => {
            says.push(prose(line([answer, by])));
            says.extend(text.as_deref().into_iter().flat_map(prose_of));
            if !notes.is_empty() {
                let notes = notes.iter().map(|n| format!("{}: {}", n.place, n.text));
                says.push(list_block(false, notes.collect()));
            }
            question.to_owned()
        }
        DecisionState::Closed => line([question, state.word()]),
    };
    says.push(note(at));
    section(title, says)
}

fn outcome(body: &ThreadEntryBody) -> Vec<KeyValueRow> {
    let ThreadEntryBody::Outcome {
        delivery,
        took_ms,
        decisions_by_reader,
        branch,
        pull_request,
        receipt,
        cost,
        ..
    } = body
    else {
        return Vec::new();
    };
    let mut facts = Vec::new();
    if let Some(known) = pull_request {
        let said = format!("#{} ({}) {}", known.number, known.state, known.url);
        facts.push(kv("pull request", said));
    }
    facts.extend(branch.as_ref().map(|branch| kv_code("branch", branch)));
    if let Some(DeliveryView {
        commit,
        passed_checks,
        failed_checks,
        ..
    }) = delivery
    {
        facts.push(kv_code("commit", commit));
        facts.push(kv("checks", checks_came_to(*passed_checks, *failed_checks)));
    }
    facts.push(kv("took", Notation::Duration.write(*took_ms)));
    facts.extend(cost.as_ref().map(|cost| kv("cost", cost)));
    facts.push(kv("decisions by you", decisions_by_reader.to_string()));
    facts.extend(
        receipt
            .as_ref()
            .map(|receipt| kv_code("receipt", receipt.as_str())),
    );
    facts
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;
    use yunta_testkit::run_thread::RecordedRun;

    use super::*;

    fn counted_visits(sign: &VisitsSign) -> impl Iterator<Item = &str> {
        let count = sign.title.split_once(' ').map(|(_, count)| count);
        count
            .into_iter()
            .chain(sign.parts.iter().map(|part| part.said.as_str()))
    }

    /// What a person must find of an entry in the text.
    fn words(entry: &ThreadEntry) -> Vec<&str> {
        match &entry.body {
            ThreadEntryBody::Request { text, by, .. } => vec![text, by],
            ThreadEntryBody::Step {
                label,
                by,
                summary,
                output,
                findings,
                sign,
                ..
            } => {
                let mut words = vec![label.as_str(), summary];
                words.extend(by.as_deref());
                words.extend(sign.iter().flat_map(counted_visits));
                words.extend(output.iter().flat_map(|output| output.lines()));
                words.extend(findings.iter().map(|finding| finding.summary.as_str()));
                words.extend(
                    findings
                        .iter()
                        .filter_map(|finding| finding.detail.as_deref()),
                );
                words
            }
            ThreadEntryBody::Message { to, by, text, .. } => vec![to, by, text],
            ThreadEntryBody::Plan {
                headline,
                summary,
                tasks,
                choices,
                standing,
                ..
            } => {
                let mut words = vec![headline.as_str()];
                if *standing != PlanStanding::Replaced {
                    words.push(summary);
                    for task in tasks {
                        words.extend([task.id.as_str(), &task.title, task.proof.words()]);
                        words.extend(task.change.as_deref());
                        words.extend(task.paths.iter().map(String::as_str));
                    }
                    for choice in choices {
                        words.extend([choice.question.as_str(), &choice.choice, &choice.why]);
                    }
                }
                words
            }
            ThreadEntryBody::Checks {
                label,
                failures,
                sign,
                ..
            } => {
                let mut words = vec![label.as_str()];
                words.extend(sign.iter().flat_map(counted_visits));
                for failure in failures {
                    words.push(&failure.name);
                    words.extend(failure.output.lines());
                }
                words
            }
            ThreadEntryBody::Decision {
                question,
                detail,
                caution,
                state,
                ..
            } => {
                let mut words = vec![question.as_str(), detail];
                words.extend(caution.as_deref());
                match state {
                    DecisionState::Open { deadline, .. } => {
                        words.push("waiting for an answer");
                        words.extend(deadline.iter().filter_map(|due| due.takes.as_deref()));
                    }
                    DecisionState::Answered {
                        answer,
                        by,
                        text,
                        notes,
                    } => {
                        words.extend([answer.as_str(), by]);
                        words.extend(text.as_deref());
                        for note in notes {
                            words.extend([note.place.as_str(), &note.text]);
                        }
                    }
                    DecisionState::Closed => words.push("closed"),
                }
                words
            }
            ThreadEntryBody::Changes { files, .. } => {
                files.iter().map(|file| file.path.as_str()).collect()
            }
            ThreadEntryBody::Fact { text, .. } => vec![text],
            ThreadEntryBody::Outcome {
                headline, branch, ..
            } => {
                let mut words = vec![headline.as_str()];
                words.extend(branch.as_deref());
                words
            }
            ThreadEntryBody::FollowedBy { run } => vec![run.short_id()],
        }
    }

    /// Reached by: `crates/engine/src/thread.rs`, `crates/testkit/data/run_thread.json`
    #[test]
    fn the_text_of_a_run_says_every_line_of_its_thread_in_order() {
        // Wide enough that no line of these runs wraps.
        let screen = Terminal::new(
            400,
            Theme::dark(),
            ColorDepth::Plain,
            GlyphSet::Unicode,
            false,
        );
        let recorded = RecordedRun::all().unwrap();
        assert!(!recorded.is_empty());
        for RecordedRun { state, thread, .. } in recorded {
            let text = screen.draw(&render_run_thread(&thread));
            for said in [&thread.moment, &thread.outlook.text] {
                assert!(text.contains(said), "{state}: {said:?} is missing:\n{text}");
            }
            let mut rest = text.as_str();
            for entry in thread.every_row() {
                let first = words(entry).into_iter().next().unwrap_or_default();
                let at = rest.find(first);
                assert!(
                    at.is_some(),
                    "{state}: {first:?} is missing or out of order:\n{text}"
                );
                rest = &rest[at.unwrap()..];
                for word in words(entry) {
                    let word = word.trim();
                    assert!(rest.contains(word), "{state}: {word:?} is missing:\n{text}");
                }
            }
            for takes in &thread.addressees {
                assert!(
                    text.contains(&takes.label),
                    "{state}: {}:\n{text}",
                    takes.label
                );
            }
        }
    }
}
