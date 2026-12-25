//! What the run wrote down: its events, its receipt, what it spent, its steps and where it works.
//! The thread is one reading of this. Here is all of it, for whoever checks one against the other.

use surco_tokens::Tone;
use yunta_domain::config::ReadMode;
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::id::Timestamp;
use yunta_protocol::views::{
    DecisionSummaryView, NodeRouteView, RunTargetView, RunView, SessionAccounting, SessionView,
};
use yunta_render::method_views::format_utc_timestamp_ms;
use yunta_render::run_window::WritingBox;
use yunta_render::views::session_model;

use super::super::render_canonical_dag_lines;
use super::evidence::{short_commit, Around, Tells};
use crate::state::run::evidence::{ItemAct, Recorded, Section};
use crate::state::run::laid::Stop;

/// What the record opens with, whatever its section.
const INTRO: &str = "The run's own record, in order. The thread is drawn from it. Side chat \
                     questions never enter it.";

/// What a receipt that does not match its log is worth, and what to look at first.
const KEEP_AS_UNVERIFIED: &str = "Keep it as unverified. A change of the format of the events \
                                  also breaks the match, so compare what it recorded, and the \
                                  version that issued it, before you conclude anything.";

/// The cells of the names of what a section lists: the longest is `Weighted tokens`.
const NAMES: usize = 17;

/// The cells what an event says starts at, after its number.
const EVENT_NUMBER: usize = 6;

/// What a million weighted tokens is said to cost, in cents: the price the workspace's metrics
/// count with.
const CENTS_PER_MILLION: u64 = 300;

/// The tokens that price is for.
const A_MILLION: u64 = 1_000_000;

/// Milliseconds in a second: the record tells its moments to the second.
const SECOND_MS: i64 = 1_000;

pub(super) fn tell(tells: &mut Tells<'_>, section: Section, around: Around<'_>) {
    tells.quiet(INTRO);
    tells.space();
    tells.sections(section);
    tells.space();
    let Some(run) = tells.screen.window.run() else {
        tells.quiet("Reading the run…");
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

/// `1234567` as `1,234,567`.
pub(super) fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut said = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            said.push(',');
        }
        said.push(digit);
    }
    said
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
    fn facts(&mut self, facts: &[(&str, String)]) {
        for (name, value) in facts {
            if value.is_empty() {
                continue;
            }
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
            let says = format!("Could not read the events. {}", error.fix);
            self.toned(&says, Tone::Danger);
            self.act("Try again", ItemAct::TryAgain);
        } else if events.held.is_empty() {
            self.quiet("Reading the events…");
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
            self.quiet("No events match these filters.");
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
            self.lines(self.pen.bold("No receipt yet"), None);
            self.say("The run issues one when it delivers.");
            return;
        }
        let reads = &self.screen.reads;
        let check = &reads.check;
        let verified = check.here.as_ref();
        let (words, tone) = match verified {
            _ if check.is_reading() => ("Verifying the receipt…", Tone::Accent),
            _ if check.problem.is_some() => ("Could not verify the receipt", Tone::Danger),
            None => ("Not verified on this machine yet", Tone::Muted),
            Some(report) if report.ok => ("Verified receipt", Tone::Success),
            Some(_) => ("The receipt does not verify", Tone::Danger),
        };
        self.toned(words, tone);
        let held = self.read(Some(&reads.receipt), "the receipt");
        if let Some(receipt) = held {
            let commit = receipt.delivered_commit.as_ref();
            let commit = commit
                .map(|commit| format!("Commit {commit} · "))
                .unwrap_or_default();
            self.say(&format!(
                "{commit}through event {} · {}",
                receipt.through.get(),
                moment(receipt.created_at)
            ));
        }
        self.quiet(
            "Verifying compares what it recorded with the history of the run up to that event.",
        );
        let mut diagnostic = None;
        if let Some(error) = &check.problem {
            self.toned(&error.fix, Tone::Danger);
            self.quiet("Check the connection and verify it again.");
            diagnostic = Some(error.fix.clone());
        } else if let Some(report) = verified.filter(|report| !report.ok) {
            self.space();
            self.toned(KEEP_AS_UNVERIFIED, Tone::Danger);
            let reasons = report.reasons.join("\n");
            self.lines(self.pen.verbatim(&reasons, self.pen.theme.body()), None);
            diagnostic = Some(reasons);
        }
        self.space();
        if !check.is_reading() && !verified.is_some_and(|report| report.ok) {
            let again = verified.is_some() || check.problem.is_some();
            self.act(
                if again { "Verify again" } else { "Verify" },
                ItemAct::Verify,
            );
        }
        if let Some(reason) = diagnostic {
            let words = format!("Run {} · receipt\n{reason}", run.id);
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
        let accepted: Vec<String> = (receipt.accepted_without_evidence.iter())
            .map(|one| {
                let says = [
                    one.node.as_str(),
                    &one.criterion,
                    &one.reason,
                    &one.accepted_by,
                ];
                says.join(" · ")
            })
            .collect();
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
        let (live, reserved) = run.pending_tokens();
        let spent = run.usage.weighted_tokens;
        let limit = match run.available_tokens() {
            Some(left) => format!("{}, {} left", grouped(run.usage.cap), grouped(left)),
            None => "None".to_string(),
        };
        let some = |count: u64| match count {
            0 => String::new(),
            _ => grouped(count),
        };
        let passed = run
            .tasks
            .iter()
            .filter(|task| task.status == "passed")
            .count();
        let tasks = match run.tasks.len() {
            0 => String::new(),
            all => format!("{passed} of {all} passed"),
        };
        let reports = match run.review_progress() {
            (_, 0) => String::new(),
            (done, reports) => format!("{done} of {reports} on this candidate"),
        };
        self.facts(&[
            ("Weighted tokens", grouped(spent)),
            ("Limit", limit),
            ("In progress", some(live)),
            ("Reserved", some(reserved)),
            ("Cost", cost_says(prices, spent)),
            ("Tasks", tasks),
            ("Review reports", reports),
        ]);
        let measured: Vec<(&SessionView, &SessionAccounting)> = (run.sessions.iter())
            .filter_map(|session| Some((session, session.accounting.as_ref()?)))
            .collect();
        if measured.iter().any(|(_, counts)| counts.uncertain) {
            self.toned(
                "A provider did not say what one of its turns spent, so the count can be higher.",
                Tone::Warning,
            );
        }
        self.space();
        self.act("Compare in Health", ItemAct::CompareInHealth);
        if measured.is_empty() {
            return;
        }
        self.heading("By session");
        self.quiet("The output of a finished turn counts its reasoning too.");
        for (session, counts) in measured {
            self.space();
            self.session(run, session, counts);
        }
    }

    /// The counts of one session, under its name, in lines: a table of so many columns would not
    /// fit beside a thread.
    fn session(&mut self, run: &RunView, session: &SessionView, counts: &SessionAccounting) {
        let about = (counts.task.clone())
            .or_else(|| counts.review_role.clone())
            .unwrap_or_else(|| session.node.to_string());
        let reviewed = counts.reviewed_commit.as_ref() == Some(&run.head_commit);
        let title = [
            Some(about),
            Some(session_model(session)),
            Some(format!("visit {}", session.visit)),
            reviewed.then(|| "reviewed".to_string()),
            counts.uncertain.then(|| "uncertain".to_string()),
        ];
        let title: Vec<String> = title.into_iter().flatten().collect();
        self.lines(self.pen.bold(&title.join(" · ")), None);
        let tokens = &counts.tokens;
        let reasoning = (counts.reasoning).map_or_else(|| "not reported".to_string(), grouped);
        let lines = [
            vec![
                ("Weighted", grouped(tokens.weighted_tokens)),
                ("in progress", grouped(counts.in_flight_weighted)),
                ("reserved", grouped(counts.reserved_weighted)),
            ],
            vec![
                ("New input", grouped(tokens.uncached_input)),
                ("cache read", grouped(tokens.cache_read)),
                ("cache write", grouped(tokens.cache_write)),
                ("output", grouped(tokens.output)),
                ("reasoning", reasoning),
            ],
            vec![
                ("Turns", grouped(counts.turns)),
                ("repairs", grouped(counts.repair_turns)),
                ("tools", grouped(counts.tool_calls)),
                ("tool errors", grouped(counts.tool_errors)),
            ],
        ];
        for line in lines {
            let says: Vec<String> = (line.into_iter())
                .map(|(name, count)| format!("{name} {count}"))
                .collect();
            self.quiet(&says.join(" · "));
        }
        let parts: Vec<String> = (counts.prompt_parts.iter())
            .map(|(part, bytes)| format!("{part} {}", grouped(*bytes)))
            .collect();
        let parts = if parts.is_empty() {
            String::new()
        } else {
            format!(": {}", parts.join(", "))
        };
        self.quiet(&format!(
            "Prompt {} bytes{parts}",
            grouped(counts.prompt_bytes)
        ));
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
            self.quiet("Reading the map of the workflow…");
            self.space();
        }
        // As the rail has them, and the ones it leaves out after. When each began is no order: a
        // check that delivery runs has no beginning of its own, and old events are read on request.
        let stops = &run.route.stops;
        let on_the_rail = |node: &&NodeRouteView| {
            let stop = (stops.iter()).position(|stop| stop.node.as_ref() == Some(&node.path));
            stop.unwrap_or(stops.len())
        };
        let mut nodes: Vec<&NodeRouteView> = run.route.nodes.iter().collect();
        nodes.sort_by_key(on_the_rail);
        for node in nodes {
            self.one_step(run, node);
        }
        for (at, task) in run.tasks.iter().enumerate() {
            if at == 0 {
                self.heading(&format!("Tasks {}", run.tasks.len()));
            }
            self.say(&task.title);
            let commit = task.commit.as_deref().map(short_commit);
            let says = [Some(task.id.clone()), Some(task.status.clone()), commit];
            let says: Vec<String> = says.into_iter().flatten().collect();
            self.quiet(&says.join(" · "));
        }
        for (at, failure) in run.failures.iter().enumerate() {
            if at == 0 {
                self.heading(&format!("Failed attempts {}", run.failures.len()));
            }
            self.say(&format!("{} · attempt {}", failure.node, failure.visit));
            let kind = failure.kind.as_str().replace('_', " ");
            let exit = failure.exit_code.map(|code| format!(" · exit {code}"));
            let exit = exit.unwrap_or_default();
            self.quiet(&format!("{} · {kind}{exit}", moment(failure.at)));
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
        let visits = (node.visits > 1).then(|| format!("{} visits", node.visits));
        let reason = node.excluded_reason.clone();
        let says = [Some(state_says(run, node)), visits, reason];
        let says: Vec<String> = says.into_iter().flatten().collect();
        let name = self.pen.end(self.pen.row().say(path, style)).line;
        match entry {
            Some(entry) => self.press(vec![name], ItemAct::Entry(entry)),
            None => self.lines(vec![name], None),
        }
        self.quiet(&says.join(" · "));
        for model in models_of(run, node) {
            self.quiet(&model);
        }
        let events = &self.screen.reads.events.held;
        let began: Vec<String> = (events.iter())
            .filter(|event| {
                event.kind == "node_started" && event.node.as_deref() == Some(node.path.as_str())
            })
            .map(|event| format!("Visit {} at event {}", event.visit.unwrap_or(1), event.seq))
            .collect();
        if began.len() > 1 {
            self.quiet(&began.join(" · "));
        }
        for decision in run.decisions.iter().filter(|held| held.node == node.path) {
            self.one_decision(decision);
        }
    }

    fn one_decision(&mut self, decision: &DecisionSummaryView) {
        let label = match &decision.resolved_option {
            _ if decision.open => "Open decision".to_string(),
            Some(option) => format!("Decided: {option}"),
            None => "Decided: closed".to_string(),
        };
        let events = &self.screen.reads.events.held;
        let resolved = events.iter().find(|event| {
            event.kind == "decision_resolved"
                && event.decision.as_deref() == Some(decision.id.as_str())
        });
        let at = resolved.map(|event| format!(" at event {}", event.seq));
        let words = format!("{label}{}", at.unwrap_or_default());
        if decision.open {
            self.act(&words, ItemAct::Press(Stop::Answer(decision.id.clone())));
        } else {
            self.quiet(&words);
        }
    }

    // Where it works.

    fn details(&mut self, run: &RunView) {
        let target = run.target.as_ref();
        let of_target = |value: fn(&RunTargetView) -> Option<String>| {
            target.and_then(value).unwrap_or_default()
        };
        let project = of_target(|target| Some(target.project_id.clone()));
        let project = if project.is_empty() {
            run.project.clone().unwrap_or_default()
        } else {
            project
        };
        let writes = !matches!(self.screen.desk, WritingBox::ReadOnly(_));
        let control = if writes {
            "You can control this run"
        } else {
            "You can read this run"
        };
        let answers = |held: &&DecisionSummaryView| held.open && held.can_resolve != Some(false);
        let signs = if writes && run.decisions.iter().any(|held| answers(&held)) {
            "You can answer the ones that wait"
        } else {
            "An approver of the project signs them"
        };
        self.facts(&[
            ("Project", project),
            ("Workspace", of_target(|target| target.workspace.clone())),
            (
                "Repository",
                of_target(|target| {
                    let named = target.repository.clone();
                    Some(named.unwrap_or_else(|| target.repository_id.to_string()))
                }),
            ),
            ("Work item", of_target(|target| target.work_item.clone())),
            ("Workflow", run.workflow.clone()),
            ("Branch", run.branch.clone().unwrap_or_default()),
            ("Base", run.base_sha.clone()),
            ("Commit", run.head_commit.clone()),
            ("Run", run.id.to_string()),
            ("Revision", run.revision.to_string()),
            ("Control", control.to_string()),
            ("Decisions", signs.to_string()),
            ("Reads", of_target(|target| Some(reads_say(target)))),
            ("Writes", of_target(|target| Some(writes_say(target)))),
        ]);
        self.space();
        let copy = ItemAct::Copy {
            what: "the run id",
            words: run.id.to_string(),
        };
        self.act("Copy run id", copy);
        if let Some(target) = target {
            self.list("Protected paths", &target.protected_paths, None);
            self.list("Delivery conditions", &target.delivery_conditions, None);
        }
        self.audited(run);
    }
}

/// The price of `tokens`, where the policy of this machine lets it show.
fn cost_says(prices: Option<bool>, tokens: u64) -> String {
    match prices {
        None => return "Reading…".to_string(),
        Some(false) => return "Not shown on this machine".to_string(),
        Some(true) => {}
    }
    if tokens == 0 {
        return "Nothing spent yet".to_string();
    }
    let cents = tokens.saturating_mul(CENTS_PER_MILLION) / A_MILLION;
    let dollars = grouped(cents / 100);
    format!(
        "About ${dollars}.{:02}, at $3 per million weighted tokens",
        cents % 100
    )
}

/// The model of each session of a step: the one that runs it, once it is open, else the one it
/// starts with. A step with several reviewers says whose each is.
fn models_of(run: &RunView, node: &NodeRouteView) -> Vec<String> {
    let last = run.sessions.iter().rev().filter(|session| {
        session.node == node.path && session.visit == node.visits && !session.model_name.is_empty()
    });
    let opened: Vec<&SessionView> = last.collect();
    let is_alone = node.seats.len() == 1;
    let seats = node.seats.iter().map(|seat| {
        let mut own = opened.iter();
        let own = own.find(|session| is_alone || session.runner == seat.role.as_str());
        let model = own.map_or_else(|| seat.model.clone(), |session| session_model(session));
        if is_alone {
            model
        } else {
            format!("{}: {model}", seat.role)
        }
    });
    seats.collect()
}

/// How a step stands, in the words the Inbox and the list of runs use for the same.
fn state_says(run: &RunView, node: &NodeRouteView) -> String {
    let decision = (run.decisions.iter()).find(|held| {
        held.open && (held.node == node.path || node.parked_by.as_ref() == Some(&held.id))
    });
    if decision.is_some_and(|held| held.kind == DecisionKind::Failure) {
        return "Failed · review".to_string();
    }
    if decision.is_some() || node.parked_by.is_some() {
        return "Awaiting review".to_string();
    }
    let failed = (run.failures.iter())
        .any(|failure| failure.node == node.path && failure.visit == node.visits);
    let ended = matches!(run.status, RunStatus::Finished | RunStatus::Closed);
    let says = if failed && node.status != "finished" {
        "Last attempt failed"
    } else if !node.in_walk && node.visits == 0 {
        "Optional"
    } else if node.visits == 0 && ended {
        "Not visited"
    } else if node.status == "stopped" {
        "Stopped"
    } else {
        return node.status.replace('_', " ");
    };
    says.to_string()
}

fn reads_say(target: &RunTargetView) -> String {
    let mut parts = target.read_paths.clone();
    if !target.knowledge_sources.is_empty() {
        parts.push(format!(
            "knowledge: {}",
            target.knowledge_sources.join(", ")
        ));
    }
    let mode = match target.read_mode {
        None => return parts.join(", "),
        Some(ReadMode::Open) => "open",
        Some(ReadMode::PrivateHome) => "private home",
        Some(ReadMode::Allowlist) => "allowlist",
    };
    let says = if parts.is_empty() {
        "The repository".to_string()
    } else {
        parts.join(", ")
    };
    format!("{says} ({mode})")
}

fn writes_say(target: &RunTargetView) -> String {
    let paths = target.writable_paths.join(", ");
    match (paths.is_empty(), target.dynamic_scope) {
        (true, true) => "Chosen as it runs".to_string(),
        (true, false) => "Nothing".to_string(),
        (false, true) => format!("{paths}, and paths chosen as it runs"),
        (false, false) => paths,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_moments_read_as_a_person_says_them() {
        let said = [0, 999, 1_000, 1_234_567].map(grouped);
        assert_eq!(said, ["0", "999", "1,000", "1,234,567"]);
        let at = Timestamp::from_millis(1_766_577_785_250);
        assert_eq!(moment(at), "2025-12-24 12:03:05 UTC");
    }

    #[test]
    fn a_price_shows_only_where_the_machine_lets_it() {
        assert_eq!(cost_says(None, 5), "Reading…");
        assert_eq!(cost_says(Some(false), 5), "Not shown on this machine");
        assert_eq!(cost_says(Some(true), 0), "Nothing spent yet");
        assert_eq!(
            cost_says(Some(true), 1_234_567),
            "About $3.70, at $3 per million weighted tokens"
        );
    }
}
