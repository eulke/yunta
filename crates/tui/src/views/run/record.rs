//! What the run wrote down: its events, its receipt, what it spent, its steps and where it works.
//! The thread is one reading of this. Here is all of it, for whoever checks one against the other.

use surco_tokens::Tone;
use yunta_domain::id::Timestamp;
use yunta_protocol::views::{DecisionSummaryView, NodeRouteView, RunView};
use yunta_render::method_views::format_utc_timestamp_ms;
use yunta_render::relay::{step_agents, StepAgent};
use yunta_render::run_window::record::{
    accepted_says, at_event, decision_came, details_facts, diagnostic_of, failed_attempt,
    failed_attempts_title, how_it_failed, receipt_covers, spent_by_session, step_says,
    steps_in_order, task_says, tasks_title, usage_facts, visits_say, Fact, ReceiptStanding,
    NO_EVENTS, NO_RECEIPT, OUTPUT_COUNTS_REASONING, RECEIPT_COMES, RECORD, UNCERTAIN, VERIFYING,
};
use yunta_render::run_window::{reading_says, unread_says, WritingBox};

use super::super::render_canonical_dag_lines;
use super::evidence::{Around, Tells};
use super::writing_box::line_tone;
use crate::state::run::evidence::{ItemAct, Recorded, Section};
use crate::state::run::laid::Stop;

/// The cells of the names of what a section lists: the longest is `Weighted tokens`.
const NAMES: usize = 17;

/// The cells what an event says starts at, after its number.
const EVENT_NUMBER: usize = 6;

/// Milliseconds in a second: the record tells its moments to the second.
const SECOND_MS: i64 = 1_000;

pub(super) fn tell(tells: &mut Tells<'_>, section: Section, around: Around<'_>) {
    tells.quiet(RECORD);
    tells.space();
    tells.sections(section);
    tells.space();
    let Some(run) = tells.screen.window.run() else {
        tells.quiet(&reading_says("the run"));
        return;
    };
    match section {
        Section::Events => tells.events(),
        Section::Receipt => tells.receipt(run),
        Section::Usage => tells.usage(run, around.prices),
        Section::Steps => tells.steps(run, around),
        Section::Details => tells.details(run),
    }
}

/// A moment, to the second: `2026-12-24 14:03:05 UTC`.
fn moment(at: Timestamp) -> String {
    let second = at.as_millis().div_euclid(SECOND_MS) * SECOND_MS;
    format_utc_timestamp_ms(second)
        .replace('T', " ")
        .replace('Z', " UTC")
}

impl Tells<'_> {
    /// The sections, with the one on display in bold.
    fn sections(&mut self, on: Section) {
        let theme = self.pen.theme;
        let mut row = self.pen.row();
        for section in Section::ALL {
            let style = if section == on {
                theme.primary()
            } else {
                theme.muted()
            };
            let gap = if row.used == 0 { 0 } else { 2 };
            row = row.gap(gap);
            row = if section == on && theme.is_plain() {
                row.say(format!("[{}]", section.words()), style)
            } else {
                row.say(section.words(), style)
            };
        }
        let line = self.pen.end(row).line;
        self.still(line);
    }

    /// Names with what each says, under one another.
    fn facts(&mut self, facts: &[Fact]) {
        for Fact { name, value, .. } in facts {
            let theme = self.pen.theme;
            let name = ratatui::text::Span::styled(format!("{name:NAMES$}"), theme.muted());
            let lines = self.pen.narrower(NAMES).body(value);
            let rows = super::pen::after(name, lines);
            self.lines(rows.into_iter().map(|row| row.line).collect(), None);
        }
    }

    // The events.

    fn events(&mut self) {
        let events = &self.screen.reads.events;
        if let Some(error) = &events.problem {
            self.toned(&unread_says("the events", error), Tone::Danger);
            self.act("Try again", ItemAct::TryAgain);
        } else if events.held.is_empty() {
            self.quiet(&reading_says("the events"));
        }
        if events.held.is_empty() {
            return;
        }
        let every = |narrowed: &Option<String>, all: &str| {
            narrowed.clone().unwrap_or_else(|| all.to_string())
        };
        let step = every(&self.open.step, "every step");
        let kind = every(&self.open.kind, "every kind");
        let opens = self.pen.theme.opens_glyph();
        self.act(&format!("Of {step} {opens}"), ItemAct::NextStep);
        self.act(&format!("Of {kind} {opens}"), ItemAct::NextKind);
        self.space();
        if events.goes_further_back() {
            if events.is_reading() {
                self.quiet("Reading further back…");
            } else {
                self.act("Show earlier events", ItemAct::EventsFurtherBack);
            }
        }
        let mut any = false;
        for event in &events.held {
            let step = self.screen.step_of(event);
            let of_the_step = self.open.step.is_none() || self.open.step == step;
            let of_the_kind = self
                .open
                .kind
                .as_ref()
                .is_none_or(|kind| *kind == event.kind);
            if of_the_step && of_the_kind {
                any = true;
                self.event(event, step.as_deref());
            }
        }
        if !any {
            self.quiet(NO_EVENTS);
        }
    }

    fn event(&mut self, event: &Recorded, step: Option<&str>) {
        let theme = self.pen.theme;
        let name = event.seq.to_string();
        let open = self.open.unfolded.contains(&name);
        let left = (self.pen.row())
            .say(format!("{name:<EVENT_NUMBER$}"), theme.muted())
            .say(self.pen.clean(&event.title), theme.body());
        let right = self
            .pen
            .row()
            .say(self.pen.clean(step.unwrap_or_default()), theme.muted());
        let at = moment(Timestamp::from_millis(event.at));
        let by = format!("{} · {at}", event.actor);
        let mut rows = vec![self.pen.between(left, right).line];
        let pen = self.pen.narrower(EVENT_NUMBER);
        rows.extend(
            super::pen::indented(EVENT_NUMBER, pen.muted(&by))
                .into_iter()
                .map(|row| row.line),
        );
        self.press(rows, ItemAct::Fold(name));
        if open {
            let json = pen.verbatim(&event.json, theme.body());
            let json = super::pen::indented(EVENT_NUMBER, json);
            self.lines(json.into_iter().map(|row| row.line).collect(), None);
        }
    }

    // The receipt.

    fn receipt(&mut self, run: &RunView) {
        if run.receipt.is_none() {
            self.lines(self.pen.bold(NO_RECEIPT), None);
            self.say(RECEIPT_COMES);
            return;
        }
        let reads = &self.screen.reads;
        let check = &reads.check;
        let verified = check.here.as_ref();
        let standing = match verified {
            _ if check.is_reading() => ReceiptStanding::Checking,
            _ if check.problem.is_some() => ReceiptStanding::Unavailable,
            None => ReceiptStanding::NotVerified,
            Some(report) if report.ok => ReceiptStanding::Verified,
            Some(_) => ReceiptStanding::Failed,
        };
        self.toned(standing.says(), tone_of(standing));
        let held = self.read(Some(&reads.receipt), "the receipt");
        if let Some(receipt) = held {
            let covers = receipt_covers(receipt);
            self.say(&format!("{covers} · {}", moment(receipt.created_at)));
        }
        self.quiet(VERIFYING);
        let mut diagnostic = None;
        if standing == ReceiptStanding::Failed {
            self.space();
        } else if let Some(error) = &check.problem {
            self.toned(&error.fix, Tone::Danger);
            diagnostic = Some(error.fix.clone());
        }
        if let Some(explains) = standing.explains() {
            self.toned(&explains.text, line_tone(explains.tone));
        }
        if let (ReceiptStanding::Failed, Some(report)) = (standing, verified) {
            let reasons = report.reasons.join("\n");
            self.lines(self.pen.verbatim(&reasons, self.pen.theme.body()), None);
            diagnostic = Some(reasons);
        }
        self.space();
        if let Some(words) = standing.button() {
            self.act(words, ItemAct::Verify);
        }
        if let Some(reasons) = diagnostic {
            let words = diagnostic_of(run, &reasons);
            let what = "the diagnostic";
            self.act("Copy diagnostic", ItemAct::Copy { what, words });
        }
        let Some(receipt) = held else {
            return;
        };
        // best-effort: what the daemon sent as JSON is written as JSON again.
        let json = serde_json::to_string_pretty(receipt).unwrap_or_default();
        let digest = ItemAct::Copy {
            what: "the digest",
            words: receipt.log_digest.to_string(),
        };
        self.act("Copy digest", digest);
        let copy = ItemAct::Copy {
            what: "the receipt",
            words: json.clone(),
        };
        self.act("Copy JSON", copy);
        self.act("Save it in this folder", ItemAct::SaveReceipt);
        let accepted = receipt.accepted_without_evidence.iter();
        let accepted: Vec<String> = accepted.map(accepted_says).collect();
        self.list("Accepted without evidence", &accepted, None);
        self.audited(run);
        self.heading("Its digest and its JSON");
        let theme = self.pen.theme;
        let digest = receipt.log_digest.to_string();
        self.lines(self.pen.verbatim(&digest, theme.muted()), None);
        self.lines(self.pen.verbatim(&json, theme.body()), None);
    }

    /// What the run changed and what it was refused, as the audit saw it.
    fn audited(&mut self, run: &RunView) {
        if let Some(target) = &run.target {
            self.list("Paths it audited", &target.changed_paths, None);
            self.list("Attempts it rejected", &target.rejected_paths, None);
        }
    }

    // What it spent.

    fn usage(&mut self, run: &RunView, prices: Option<bool>) {
        self.facts(&usage_facts(run, prices));
        let spent = spent_by_session(run);
        if spent.iter().any(|spent| spent.is_uncertain()) {
            self.toned(UNCERTAIN, Tone::Warning);
        }
        self.space();
        self.act("Compare in Health", ItemAct::CompareInHealth);
        if spent.is_empty() {
            return;
        }
        self.heading("By session");
        self.quiet(OUTPUT_COUNTS_REASONING);
        // In lines: a table of so many columns would not fit beside a thread.
        for session in spent {
            self.space();
            self.lines(self.pen.bold(&session.title()), None);
            for line in session.lines() {
                self.quiet(&line);
            }
        }
    }

    // Its steps.

    fn steps(&mut self, run: &RunView, around: Around<'_>) {
        if let Some(graph) = around.graph {
            let width = u16::try_from(self.pen.cells).unwrap_or(u16::MAX);
            let theme = self.pen.theme;
            for line in render_canonical_dag_lines(graph, width, theme) {
                self.lines(self.pen.verbatim(&line, theme.body()), None);
            }
            self.space();
        } else {
            self.quiet(&reading_says("the map of the workflow"));
            self.space();
        }
        for node in steps_in_order(run) {
            self.one_step(run, node);
        }
        if let Some(title) = tasks_title(run) {
            self.heading(&title);
        }
        for task in &run.tasks {
            self.say(&task.title);
            self.quiet(&task_says(task));
        }
        if let Some(title) = failed_attempts_title(run) {
            self.heading(&title);
        }
        for failure in &run.failures {
            self.say(&failed_attempt(failure));
            let how = how_it_failed(failure);
            self.quiet(&format!("{} · {how}", moment(failure.at)));
        }
    }

    fn one_step(&mut self, run: &RunView, node: &NodeRouteView) {
        let theme = self.pen.theme;
        let path = self.pen.clean(node.path.as_str());
        let entry = self.screen.window.entry_of(&node.path).map(str::to_string);
        let style = match entry {
            Some(_) => theme.tone(Tone::Accent),
            None => theme.primary(),
        };
        let name = self.pen.end(self.pen.row().say(path, style)).line;
        match entry {
            Some(entry) => self.press(vec![name], ItemAct::Entry(entry)),
            None => self.lines(vec![name], None),
        }
        self.quiet(&step_says(run, node));
        for StepAgent { role, figure } in step_agents(&run.sessions, node) {
            let role = role.map(|role| format!("{role}: "));
            self.quiet(&format!("{}{figure}", role.unwrap_or_default()));
        }
        let events = &self.screen.reads.events.held;
        let began: Vec<(u64, u64)> = (events.iter())
            .filter(|event| {
                event.kind == "node_started" && event.node.as_deref() == Some(node.path.as_str())
            })
            .map(|event| (event.visit.unwrap_or(1), event.seq))
            .collect();
        if let Some(visits) = visits_say(&began) {
            self.quiet(&visits);
        }
        for decision in run.decisions.iter().filter(|held| held.node == node.path) {
            self.one_decision(decision);
        }
    }

    fn one_decision(&mut self, decision: &DecisionSummaryView) {
        let came = decision_came(decision, self.screen.entries());
        let events = &self.screen.reads.events.held;
        let resolved = events.iter().find(|event| {
            event.kind == "decision_resolved"
                && event.decision.as_deref() == Some(decision.id.as_str())
        });
        let at = resolved.map(|event| format!(" {}", at_event(event.seq)));
        let words = format!("{came}{}", at.unwrap_or_default());
        if decision.open {
            self.act(&words, ItemAct::Press(Stop::Answer(decision.id.clone())));
        } else {
            self.quiet(&words);
        }
    }

    // Where it works.

    fn details(&mut self, run: &RunView) {
        let only_reads = matches!(self.screen.desk, WritingBox::ReadOnly(_));
        self.facts(&details_facts(run, only_reads));
        self.space();
        let copy = ItemAct::Copy {
            what: "the run id",
            words: run.id.to_string(),
        };
        self.act("Copy run id", copy);
        if let Some(target) = &run.target {
            self.list("Protected paths", &target.protected_paths, None);
            self.list("Delivery conditions", &target.delivery_conditions, None);
        }
        self.audited(run);
    }
}

const fn tone_of(standing: ReceiptStanding) -> Tone {
    match standing {
        ReceiptStanding::NotVerified => Tone::Muted,
        ReceiptStanding::Checking => Tone::Accent,
        ReceiptStanding::Verified => Tone::Success,
        ReceiptStanding::Unavailable | ReceiptStanding::Failed => Tone::Danger,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_reads_to_the_second() {
        let at = Timestamp::from_millis(1_766_577_785_250);
        assert_eq!(moment(at), "2025-12-24 12:03:05 UTC");
    }
}
