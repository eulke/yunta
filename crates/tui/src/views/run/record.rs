//! What the run wrote down: its events, its receipt, what it spent, its steps and where it works.
//! The thread is one reading of this. Here is all of it, for whoever checks one against the other.

use surco_core::{Bars, BarsPart, BarsRow};
use surco_tokens::Tone;
use yunta_domain::id::Timestamp;
use yunta_domain::mark::Marked;
use yunta_protocol::views::{DecisionSummaryView, NodeRouteView, RunView};
use yunta_render::mark::tone_of;
use yunta_render::method_views::format_utc_timestamp_ms;
use yunta_render::relay::step_agents;
use yunta_render::run_window::record::{
    accepted_says, at_event, by_session, decision_came, details_facts, diagnostic_of,
    receipt_covers, show_all, step_says, steps_facts, steps_in_order, task_says, visits_of, Fact,
    FactValue, ReceiptStanding, NOTHING_USED, NO_EVENTS, NO_RECEIPT, OUTPUT_COUNTS_REASONING,
    PLAN_STEPS, RECEIPT_COMES, RECORD, SESSIONS_SHOWN, VERIFYING,
};
use yunta_render::run_window::{reading_says, unread_says, WritingBox};
use yunta_render::usage::{
    by_model, by_step, notes, surco_row, ModelRow, StepRow, TokenKind, BY_PROVIDER, BY_SESSION,
    BY_STEP,
};
use yunta_render::views::tasks_of;

use super::super::render_canonical_dag_lines;
use super::super::usage::{self, BarColumns};
use super::evidence::{Around, Tells};
use super::pen::SIDES_GAP;
use super::writing_box::line_tone;
use crate::state::run::evidence::{ItemAct, Recorded, Section};
use crate::state::run::laid::Stop;

/// The cells of the names of what a section lists: the longest is `Steps of the plan`.
const NAMES: usize = 19;

/// The widest a row with a bar gets: in a longer one the eye loses the name on its way to the
/// figure.
const BARS_CELLS: usize = 72;

/// The cells what a row opens into starts at.
const INSIDE: usize = 2;

/// The name of the sessions after the first ones, among what a person opened.
const EVERY_SESSION: &str = "every session";

/// The cells what an event says starts at, after its number.
const EVENT_NUMBER: usize = 6;

/// The cells the time of a visit starts at where it has a line of its own: under the words that
/// follow `1st · `.
const VISIT_AT: usize = 6;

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
        Section::Usage => tells.usage(run),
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

/// The time of day of a moment, for a line with no room for its date: `14:03:05 UTC`.
fn clock(at: Timestamp) -> String {
    let moment = moment(at);
    let time = moment.split_once(' ').map(|(_, time)| time.to_string());
    time.unwrap_or(moment)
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
        for Fact { name, value } in facts {
            let theme = self.pen.theme;
            let name = ratatui::text::Span::styled(format!("{name:NAMES$}"), theme.muted());
            let pen = self.pen.narrower(NAMES);
            let rows = match value {
                FactValue::Words(words) | FactValue::Code(words) => {
                    super::pen::after(name, pen.body(words))
                }
                FactValue::Filled(total) => {
                    vec![super::pen::behind(name, pen.end(pen.filled(total)))]
                }
            };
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
        let open = self.open.is_unfolded(&name, false);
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
        self.press(rows, ItemAct::Fold { name, open: !open });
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
        self.toned(standing.says(), tone_of(standing.mark()));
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
            let presented = yunta_render::views::present_error(error);
            self.toned(&presented.problem, Tone::Danger);
            if let Some(fix) = &presented.fix {
                self.quiet(fix);
            }
            diagnostic = Some(presented.inline_text());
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
        self.list("Accepted without evidence", &accepted);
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
            self.list("Paths it audited", &target.changed_paths);
            self.list("Attempts it rejected", &target.rejected_paths);
        }
    }

    // What it spent.

    fn usage(&mut self, run: &RunView) {
        let theme = self.pen.theme;
        let cells = self.pen.cells.min(BARS_CELLS);
        match &run.usage.meter {
            Some(meter) => {
                for line in usage::whole(meter, cells, theme) {
                    self.still(line);
                }
            }
            None => self.quiet(NOTHING_USED),
        }
        for note in notes(&run.usage) {
            self.quiet(&note);
        }
        self.space();
        self.act("Compare in Health", ItemAct::CompareInHealth);
        self.by_provider(run, cells);
        self.by_step(run, cells);
        self.by_session(run);
    }

    /// What each model used, on a bar for its tokens and another for its cost. Each has a scale of
    /// its own, and one legend says what a mark is in all of them.
    fn by_provider(&mut self, run: &RunView, cells: usize) {
        let theme = self.pen.theme;
        let models = by_model(&run.usage.models);
        let Some(first) = models.first() else {
            return;
        };
        let bars_of = |model: &ModelRow| -> Vec<BarsRow> {
            let count = model.tokens.says.trim_end_matches(" tokens");
            let tokens = BarsRow {
                value: count.to_string(),
                ..surco_row("  tokens", &model.tokens)
            };
            let cost = model.cost.as_ref().map(|cost| surco_row("  cost", cost));
            [tokens].into_iter().chain(cost).collect()
        };
        let rows: Vec<Vec<BarsRow>> = models.iter().map(bars_of).collect();
        let kinds = kinds_in(rows.iter().flatten());
        let of_cost = models.iter().find_map(|model| model.cost.as_ref());
        // In the order each model has them.
        let scales = [
            Bars::new(first.tokens.of).row(kinds.clone()),
            Bars::new(of_cost.map_or(0, |cost| cost.of)).row(kinds),
        ];
        let columns = BarColumns::of(rows.iter().flatten(), cells);

        self.heading(BY_PROVIDER);
        if columns.draws_bars() {
            let [of_tokens, _] = &scales;
            for line in usage::legend(of_tokens, cells, theme) {
                self.still(line);
            }
        }
        for (model, rows) in models.iter().zip(&rows) {
            let name = format!("{}  {}", model.provider_name, model.model_name);
            let goes_on = model.in_progress.as_ref();
            let goes_on = goes_on.map_or_else(String::new, |says| format!(" · {says}"));
            let about = self.pen.clean(&format!("  {}{goes_on}", model.sessions));
            let name = (self.pen.row())
                .say(self.pen.clean(&name), theme.body())
                .say(about, theme.muted());
            self.still(self.pen.end(name).line);
            for (row, bars) in rows.iter().zip(&scales) {
                self.still(columns.line(bars, row, cells, theme));
            }
        }
    }

    /// What each step used. One the run came to more than once opens into its visits.
    fn by_step(&mut self, run: &RunView, cells: usize) {
        let theme = self.pen.theme;
        let steps = by_step(run);
        let Some(first) = steps.first() else {
            return;
        };
        let row = |step: &StepRow| surco_row(self.pen.clean(step.node.as_str()), &step.bar);
        let rows: Vec<BarsRow> = steps.iter().map(row).collect();
        let columns = BarColumns::of(&rows, cells);
        let bars = Bars::new(first.bar.of);
        self.heading(BY_STEP);
        for (step, row) in steps.iter().zip(&rows) {
            let line = columns.line(&bars, row, cells, theme);
            if step.bar.parts.len() < 2 {
                self.still(line);
                continue;
            }
            let name = format!("step {}", step.node);
            let open = self.open.is_unfolded(&name, false);
            self.press(vec![line], ItemAct::Fold { name, open: !open });
            for visit in step.bar.parts.iter().filter(|_| open) {
                self.inside(&visit.says);
            }
        }
    }

    /// The sessions that cost most, each opening into what it used and did, and the way to the
    /// rest of them.
    fn by_session(&mut self, run: &RunView) {
        let theme = self.pen.theme;
        let sessions = by_session(run);
        if sessions.is_empty() {
            return;
        }
        self.heading(BY_SESSION);
        self.quiet(OUTPUT_COUNTS_REASONING);
        let every = self.open.is_unfolded(EVERY_SESSION, false);
        let shown = if every {
            sessions.len()
        } else {
            SESSIONS_SHOWN
        };
        for spent in sessions.iter().take(shown) {
            let left = self.pen.row();
            let session = spent.session;
            let role = session
                .accounting
                .as_ref()
                .filter(|counts| counts.task.is_none())
                .and_then(|counts| counts.review_role.as_deref());
            let title = crate::theme::with_agent_profile(
                &spent.title(),
                role,
                &session.agent_profile,
                session.icon,
            );
            let left = left.say(self.pen.clean(&title), theme.body());
            let cost = self.pen.clean(&spent.cost().unwrap_or_default());
            let right = self.pen.row().say(cost, theme.tone(Tone::Strong));
            let row = self.pen.between(left, right).line;
            let name = format!("session {}", spent.session.id);
            let open = self.open.is_unfolded(&name, false);
            self.press(vec![row], ItemAct::Fold { name, open: !open });
            for line in spent.lines().iter().filter(|_| open) {
                self.inside(line);
            }
        }
        if let Some(all) = show_all(sessions.len()) {
            let words = if every { "Show fewer" } else { &all };
            let name = EVERY_SESSION.to_string();
            self.act(words, ItemAct::Fold { name, open: !every });
        }
    }

    /// What a row opens into, under it.
    fn inside(&mut self, words: &str) {
        let said = self.pen.narrower(INSIDE).muted(words);
        let said = super::pen::indented(INSIDE, said);
        self.lines(said.into_iter().map(|row| row.line).collect(), None);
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
        self.facts(&steps_facts(run));
        for node in steps_in_order(run) {
            self.one_step(run, node);
        }
        let tasks = tasks_of(run);
        if tasks.total() > 0 {
            self.space();
            let title = self
                .pen
                .row()
                .say(PLAN_STEPS, self.pen.theme.primary())
                .gap(1);
            self.still(self.pen.end(title.then(self.pen.filled(&tasks))).line);
        }
        for task in &run.tasks {
            self.say(&task.title);
            self.quiet(&task_says(run, task));
        }
    }

    fn one_step(&mut self, run: &RunView, node: &NodeRouteView) {
        let theme = self.pen.theme;
        let path = self.pen.clean(node.path.as_str());
        let entry = self.screen.window.row_of(&node.path).map(str::to_string);
        let style = match entry {
            Some(_) => theme.tone(Tone::Accent),
            None => theme.primary(),
        };
        let mut name = self.pen.row().say(path, style);
        if let Some(sign) = &node.sign {
            name = name.gap(1).say(theme.visits(sign.total), theme.body());
        }
        let name = self.pen.end(name).line;
        match entry {
            Some(entry) => self.press(vec![name], ItemAct::Entry(entry)),
            None => self.lines(vec![name], None),
        }
        self.quiet(&step_says(run, node));
        for agent in step_agents(&run.sessions, node) {
            let who = match (agent.agent_profile, agent.icon) {
                (Some(name), Some(icon)) => {
                    let role = agent.role.as_deref().unwrap_or(&name);
                    Some(crate::theme::with_agent_profile(
                        role,
                        Some(role),
                        &name,
                        Some(icon),
                    ))
                }
                _ => agent.role,
            };
            let prefix = who.map(|name| format!("{name}: ")).unwrap_or_default();
            self.quiet(&format!("{prefix}{}", agent.figure));
        }
        let thread = self.screen.window.thread();
        for visit in thread.map_or(&[][..], |thread| visits_of(thread, &node.path)) {
            let started = visit.started;
            let at = format!("{} · event {}", clock(started.at), started.seq.get());
            let line = self
                .pen
                .row()
                .say(self.pen.clean(&visit.line()), theme.muted());
            let at = self.pen.row().say(self.pen.clean(&at), theme.muted());
            if line.used + SIDES_GAP + at.used <= self.pen.cells {
                self.still(self.pen.between(line, at).line);
            } else {
                self.still(self.pen.end(line).line);
                self.still(self.pen.end(self.pen.row().gap(VISIT_AT).then(at)).line);
            }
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
            self.list("Protected paths", &target.protected_paths);
            self.list("Delivery conditions", &target.delivery_conditions);
        }
        self.audited(run);
    }
}

/// A row that shows nothing and has every kind of token of `rows`, from the cheapest to the
/// dearest, so a kind has one mark in every bar whatever the first one has.
fn kinds_in<'a>(rows: impl Iterator<Item = &'a BarsRow>) -> BarsRow {
    let mut kinds: Vec<BarsPart> = Vec::new();
    for part in rows.flat_map(|row| &row.parts) {
        if part.label.is_some() && kinds.iter().all(|kind| kind.label != part.label) {
            kinds.push(BarsPart {
                amount: 0,
                ..part.clone()
            });
        }
    }
    kinds.sort_by_key(|kind| {
        let mut all = TokenKind::ALL.into_iter();
        all.position(|it| kind.label.as_deref() == Some(it.name()))
    });
    let row = BarsRow::new("", "");
    kinds.into_iter().fold(row, BarsRow::part)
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
