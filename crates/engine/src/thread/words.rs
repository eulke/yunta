//! The sentences of a thread: what a failure was, who answered, how many of what.
//!
//! Each takes facts and returns words, with no log and no state behind it. A sentence that says
//! a person's act takes [`Reads`], so the same act reads `you` to its author and a name to
//! everybody else.

use yunta_domain::breakdown::counted;
use yunta_domain::document::{FindingSeverity, Part, Passage};
use yunta_domain::event::{
    Actor, ActorKind, CriterionJudgment, DecisionKind, DecisionResolutionHow, Failure,
    SessionFailureCause,
};
use yunta_domain::grant::at_cap;
use yunta_domain::model::{capital, ExactModel, ModelPick};
use yunta_domain::outline::{self, step_name};
use yunta_domain::outside_plan::OutsideAnswer;
use yunta_domain::plan::PlanDocument;
use yunta_domain::spend::Prices;

use crate::tools::session_handler::{JUDGE_CHANGE_APPROVE_PREFIX, REOPEN_PREFIX};

/// Longest summary taken from an agent's own words: past it a row stops being one line.
const SENTENCE_CHARS: usize = 160;

/// Lines of a failed command's output a person reads before opening the whole of it. A test
/// agent profile puts its verdict and the failing assertion in its last few dozen lines.
const OUTPUT_LINES: usize = 40;

/// Bytes of the same output, for a command that prints one endless line.
const OUTPUT_BYTES: usize = 4 * 1024;

/// Whose eyes a sentence is for: one person of the run, or everybody else.
#[derive(Clone, Copy)]
pub(super) struct Reads<'a>(pub(super) Option<&'a str>);

impl Reads<'_> {
    pub(super) fn is(self, id: &str) -> bool {
        self.0 == Some(id)
    }

    pub(super) fn name(self, actor: &Actor) -> String {
        match actor.kind {
            _ if self.is(&actor.id) => "you".to_owned(),
            ActorKind::Schedule => actor.id.replacen("schedule:", "schedule ", 1),
            ActorKind::Engine | ActorKind::System => "Yunta".to_owned(),
            ActorKind::Person | ActorKind::Bridge | ActorKind::Agent => actor.id.clone(),
        }
    }

    /// [`Self::name`] at the start of a sentence, where a person's name stays as they write it.
    pub(super) fn opens(self, actor: &Actor) -> String {
        let name = self.name(actor);
        match actor.kind {
            ActorKind::Person if !self.is(&actor.id) => name,
            _ => capital(&name),
        }
    }

    pub(super) fn whose(self, id: &str) -> String {
        if self.is(id) {
            "your".to_owned()
        } else {
            format!("{id}'s")
        }
    }
}

pub(super) fn sentence(words: &str) -> String {
    let words = capital(words.trim());
    if words.is_empty() || words.ends_with(['.', '?', '!']) {
        words
    } else {
        format!("{words}.")
    }
}

pub(crate) fn option_name(kind: DecisionKind, label: &str) -> String {
    outline::option_name(option_label(kind, label).0)
}

/// What the engine wrote after the name of an option of its own, which the detail of the
/// decision says: the files an agent asks to change, why it asks, why a step cannot run again.
pub(super) fn said_after(kind: DecisionKind, label: &str) -> Option<&str> {
    option_label(kind, label).1
}

/// The label of an option as the log holds it: its name, and what goes after it. A workflow
/// writes names only, whatever is in them.
fn option_label(kind: DecisionKind, label: &str) -> (&str, Option<&str>) {
    let ends = match kind {
        DecisionKind::JudgeChange if label.starts_with(JUDGE_CHANGE_APPROVE_PREFIX) => ": ",
        DecisionKind::Reopen if label.starts_with(REOPEN_PREFIX) => ": ",
        DecisionKind::Failure => ". ",
        _ => return (label, None),
    };
    match label.split_once(ends) {
        Some((name, more)) => (name, Some(more)),
        None => (label, None),
    }
}

/// `a, b and 3 more`: enough to recognize the case without filling the line.
fn some_of(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [one, two] => format!("{one}, {two}"),
        [one, two, rest @ ..] => format!("{one}, {two} and {} more", rest.len()),
    }
}

/// What each answer about `files` came to. `Allow all in this run` says it whole by itself.
pub(super) fn once_answered_about(files: &[String]) -> Vec<(&'static str, String)> {
    let files = some_of(files);
    vec![
        (OutsideAnswer::Allow.as_str(), format!("Allowed {files}")),
        (
            OutsideAnswer::Without.as_str(),
            format!("Did without {files}"),
        ),
    ]
}

/// The first sentence of what an agent said, on one line and without the marks of its Markdown.
pub(super) fn first_sentence(said: &str) -> String {
    let line = said
        .lines()
        .map(|line| {
            line.trim()
                .trim_start_matches(['#', '>', '-', '*', ' '])
                .replace("**", "")
        })
        .find(|line| !line.is_empty() && !line.starts_with("```"))
        .unwrap_or_default();
    let ends = line
        .char_indices()
        .zip(line.chars().skip(1).chain(std::iter::once(' ')))
        .find(|((_, end), after)| matches!(end, '.' | '!' | '?') && after.is_whitespace())
        .map(|((at, end), _)| at + end.len_utf8());
    let sentence = ends.and_then(|ends| line.get(..ends)).unwrap_or(&line);
    if sentence.chars().count() <= SENTENCE_CHARS {
        return sentence.to_owned();
    }
    let cut: String = sentence.chars().take(SENTENCE_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

pub(super) fn tail(output: &str) -> String {
    // A command that printed only to one of its outputs leaves the other as an empty line.
    let printed = output.trim_end().trim_start_matches(['\r', '\n']);
    let lines: Vec<&str> = printed.lines().collect();
    let mut kept = Vec::new();
    let mut bytes = 0;
    for line in lines.iter().rev().take(OUTPUT_LINES) {
        bytes += line.len() + 1;
        if bytes > OUTPUT_BYTES {
            break;
        }
        kept.push(*line);
    }
    if let (true, Some(last)) = (kept.is_empty(), lines.last()) {
        let from = last.len().saturating_sub(OUTPUT_BYTES);
        let from = (from..last.len()).find(|at| last.is_char_boundary(*at));
        return from
            .and_then(|from| last.get(from..))
            .unwrap_or_default()
            .to_owned();
    }
    kept.reverse();
    kept.join("\n")
}

/// `No major findings, 1 minor`, `2 major findings, 1 minor`, `No findings`.
pub(super) fn findings(severities: impl IntoIterator<Item = FindingSeverity>) -> String {
    let mut by_severity = std::collections::BTreeMap::new();
    for severity in severities {
        *by_severity.entry(severity).or_insert(0_usize) += 1;
    }
    let grave = by_severity.keys().any(|severity| is_grave(*severity));
    let mut counts = by_severity.iter().rev();
    let mut words = if grave {
        counts.next().map_or_else(String::new, |(severity, n)| {
            let of = severity_name(*severity);
            counted(*n, &format!("{of} finding"), &format!("{of} findings"))
        })
    } else if by_severity.is_empty() {
        return "No findings".to_owned();
    } else {
        "No major findings".to_owned()
    };
    for (severity, n) in counts {
        words.push_str(&format!(", {n} {}", severity_name(*severity)));
    }
    words
}

/// Whether a finding is reason enough not to go on while it is open.
pub(super) fn is_grave(severity: FindingSeverity) -> bool {
    severity >= FindingSeverity::Major
}

/// `1 minor finding is still open.`, `3 findings are still open, 1 of them major.`
pub(super) fn open_findings(severities: &[FindingSeverity]) -> String {
    let mut open = severities.to_vec();
    open.sort_unstable();
    let Some(worst) = open.last().copied() else {
        return String::new();
    };
    let of_the_worst = open.iter().filter(|severity| **severity == worst).count();
    if of_the_worst == open.len() {
        return format!("{}.", still_open(of_the_worst, worst));
    }
    let all = counted(open.len(), "finding", "findings");
    let worst = severity_name(worst);
    format!("{all} are still open, {of_the_worst} of them {worst}.")
}

/// `1 major finding is still open`, `2 major findings are still open`.
fn still_open(count: usize, severity: FindingSeverity) -> String {
    let of = severity_name(severity);
    let findings = counted(
        count,
        &format!("{of} finding is"),
        &format!("{of} findings are"),
    );
    format!("{findings} still open")
}

const fn severity_name(severity: FindingSeverity) -> &'static str {
    match severity {
        FindingSeverity::Blocking => "blocking",
        FindingSeverity::Major => "major",
        FindingSeverity::Minor => "minor",
        FindingSeverity::Note => "note",
    }
}

/// A remote reader is not told what only this machine may see, and one who may not see `prices`
/// reads no dollars.
pub(super) fn failure(failure: &Failure, remote: bool, prices: Prices) -> String {
    match failure {
        Failure::Command {
            exit_code: Some(code),
            ..
        } => format!("exit {code}"),
        Failure::Command {
            exit_code: None, ..
        } => "ended by a signal".to_owned(),
        Failure::Criteria { red } => {
            format!(
                "{} failed: {}",
                counted(red.len(), "check", "checks"),
                some_of(red)
            )
        }
        Failure::Guards { red } => format!(
            "{} that passed before failed: {}",
            counted(red.len(), "check", "checks"),
            some_of(red)
        ),
        Failure::Scope { paths } => format!("Changed files out of its reach: {}", some_of(paths)),
        Failure::Protected { paths } => {
            let paths: Vec<String> = paths.iter().map(|(path, _)| path.clone()).collect();
            format!("Changed protected files: {}", some_of(&paths))
        }
        Failure::Silenced { lines } => format!("Silenced a check: {}", some_of(lines)),
        Failure::Document { output, problems } => match problems.first() {
            Some(problem) => format!("Its `{output}` was not accepted: {problem}"),
            None => format!("Ended without its `{output}`"),
        },
        Failure::Findings {
            severity,
            open_count,
        } => still_open(*open_count as usize, *severity),
        Failure::Notes { unanswered } => {
            format!(
                "Left {} without an answer",
                counted(unanswered.len(), "note", "notes")
            )
        }
        Failure::TestsOwed { paths } => {
            format!("Said nothing of {} that changed", some_of(paths))
        }
        Failure::Merge {
            conflicts,
            broken_criteria,
        } => match (conflicts.as_slice(), broken_criteria.as_slice()) {
            ([], broken) => format!(
                "Joined, {} failed",
                counted(broken.len(), "check", "checks")
            ),
            (conflicts, _) => format!("Does not join the rest: {}", some_of(conflicts)),
        },
        Failure::Forge {
            action,
            target,
            response,
            no_changes,
        } => {
            if *no_changes {
                format!(
                    "Could not {}: {response}",
                    action.describe(target.as_deref())
                )
            } else {
                let first_line = response
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or(response.as_str());
                format!(
                    "The forge refused to {}: {first_line}",
                    action.describe(target.as_deref())
                )
            }
        }
        Failure::Session { cause } => session_failure(cause, remote),
        Failure::Independence { reason } => reason.clone(),
        Failure::Contested { criterion, reason } => format!("Contests {criterion}: {reason}"),
        Failure::Cap(stop) => at_cap(stop, prices),
        Failure::Checkout { expected, found } => {
            format!("Expected commit {expected} and found {found}")
        }
        Failure::Interrupted { .. } => {
            "Interrupted in the middle of a step that cannot run twice by itself".to_owned()
        }
        Failure::Infra { cause, .. } => cause.message(),
        Failure::LaunchRefused { issues } => issues.first().map_or_else(
            || "Could not start".to_owned(),
            |issue| format!("Could not start: {}", issue.message(remote)),
        ),
    }
}

pub(super) fn session_failure(cause: &SessionFailureCause, remote: bool) -> String {
    capital(&cause.message(remote))
}

/// What a person does about it, when the cause knows, after [`failure`] said the first one. A
/// launch can be refused for several reasons at once, and mending one of them starts nothing.
pub(super) fn fix(failure: &Failure, remote: bool) -> Option<String> {
    match failure {
        Failure::Session { cause } => cause.fix(remote).map(|fix| sentence(&fix)),
        Failure::Infra { cause, .. } => cause.fix().map(|fix| sentence(&fix)),
        Failure::LaunchRefused { issues } => {
            let (first, others) = issues.split_first()?;
            let others = others
                .iter()
                .flat_map(|issue| [issue.message(remote), issue.fix(remote)]);
            let said = std::iter::once(first.fix(remote)).chain(others);
            Some(
                said.map(|said| sentence(&said))
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        }
        _ => None,
    }
}

pub(crate) fn failure_asks(what: &str) -> String {
    how_to_go_on(&format!("{what} failed"))
}

pub(super) fn how_to_go_on(happened: &str) -> String {
    format!("{happened}. How should the run go on?")
}

/// The model a person picked for a run to go on, and whom for when they said it:
/// `GPT 6.2 Sol · Medium for review · security`.
pub(super) fn picked(model: &ExactModel, asked: &ModelPick) -> String {
    let role = asked.role.as_ref().map(ToString::to_string);
    let whom: Vec<String> = asked.step.iter().map(step_name).chain(role).collect();
    if whom.is_empty() {
        model.to_string()
    } else {
        format!("{model} for {}", whom.join(" · "))
    }
}

/// What the run's own checks over a commit go by: the invariant, when only one failed or only
/// one is there, else all of them.
pub(crate) fn checks_label(results: &[CriterionJudgment]) -> String {
    fn invariant(result: &CriterionJudgment) -> Option<&str> {
        result.name.strip_prefix("invariant:")
    }
    let mut named: Vec<Option<&str>> = failed(results).map(invariant).collect();
    if named.is_empty() {
        named = results
            .iter()
            .map(invariant)
            .filter(Option::is_some)
            .collect();
    }
    match named.as_slice() {
        [Some(one)] => (*one).to_owned(),
        _ => "Checks".to_owned(),
    }
}

pub(super) fn failed(results: &[CriterionJudgment]) -> impl Iterator<Item = &CriterionJudgment> {
    results.iter().filter(|result| !result.verdict.passed())
}

/// Who answered a decision, after the option they took: `you signed`, `triage recommended it`.
pub(super) fn answered_by(
    how: DecisionResolutionHow,
    kind: DecisionKind,
    sends_back: bool,
    actor: &Actor,
    recommender: Option<&str>,
    reads: Reads<'_>,
) -> String {
    match how {
        DecisionResolutionHow::Person => {
            // by hand: what the person did, by the decision they took
            let did = match kind {
                DecisionKind::Questions => "answered",
                DecisionKind::Gate if !sends_back => "signed",
                // Of something that happened already, nobody chooses.
                DecisionKind::StepDone => "said so",
                _ => "chose it",
            };
            format!("{} {did}", reads.name(actor))
        }
        DecisionResolutionHow::Recommendation => {
            format!("{} recommended it", recommender.unwrap_or("the run"))
        }
        DecisionResolutionHow::Fit => "its condition holds".to_owned(),
        DecisionResolutionHow::Start => "given at the start".to_owned(),
        DecisionResolutionHow::Forge => "the forge answered".to_owned(),
        DecisionResolutionHow::Rule => "a rule answered".to_owned(),
        DecisionResolutionHow::Expiry => "nobody answered in time".to_owned(),
    }
}

/// Where a note is, as a person says it: `src/retry.rs:8`, `step cap`, `the plan`.
pub(super) fn place(part: &Part, passage: Option<Passage>, plan: Option<&PlanDocument>) -> String {
    let lines = passage.map_or_else(String::new, |passage| {
        if passage.start == passage.end {
            format!(":{}", passage.start)
        } else {
            format!(":{}-{}", passage.start, passage.end)
        }
    });
    let nth = |list: &str| match passage {
        Some(passage) => format!("{list} {}", passage.start),
        None => format!("the {list}s"),
    };
    match part {
        Part::Decision => "the decision".to_owned(),
        Part::Plan => "the plan".to_owned(),
        Part::Claim => "what the plan claims".to_owned(),
        Part::Why => "why the plan is needed".to_owned(),
        Part::Picture => "the picture".to_owned(),
        Part::LookFirst => nth("warning"),
        Part::Outcomes => nth("outcome"),
        Part::How => "how it works".to_owned(),
        Part::Money => "the money".to_owned(),
        Part::Step { step } => format!("step {step}"),
        Part::Change { path, .. } | Part::ProofFile { path, .. } | Part::ChangedFile { path } => {
            format!("{path}{lines}")
        }
        Part::Shape { name } => format!("{name}{lines}"),
        Part::Proof { step } => format!("the proof of {step}"),
        Part::Choices => "the choices".to_owned(),
        Part::Choice { id } => plan
            .and_then(|plan| plan.choices.iter().find(|choice| choice.id == *id))
            .map_or_else(|| format!("choice {id}"), |choice| choice.question.clone()),
        Part::LeftOut => "what is left out".to_owned(),
        Part::Risks => nth("risk"),
        Part::Same => "what stays the same".to_owned(),
        Part::Unchecked => "what nobody checked".to_owned(),
        Part::Findings => "the findings".to_owned(),
        Part::Finding { id } => format!("finding {id}"),
        Part::Shown { index } => format!("document {index}"),
        Part::QualifiedShown { inner, .. } => place(inner, passage, plan),
    }
}

pub(super) fn own_check(name: &str) -> &str {
    let kind = ["invariant:", "guard:"];
    let named = kind.iter().find_map(|kind| name.strip_prefix(kind));
    named.unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_sentence_of_what_an_agent_said_fits_a_row() {
        for (said, reads) in [
            ("The cap holds. I ran the suite twice.", "The cap holds."),
            ("## Done\n\nThe wait stops at 30 seconds", "Done"),
            (
                "Uses `retry.rs` v1.2 and stops",
                "Uses `retry.rs` v1.2 and stops",
            ),
            ("- **Capped** at 30 s", "Capped at 30 s"),
            ("", ""),
        ] {
            assert_eq!(first_sentence(said), reads, "{said:?}");
        }
        let long = first_sentence(&"palabra ñandú ".repeat(40));
        assert_eq!(long.chars().last(), Some('…'));
        assert!(long.chars().count() <= SENTENCE_CHARS);
    }

    #[test]
    fn an_option_is_called_by_its_name_and_not_by_what_the_engine_wrote_after_it() {
        for (kind, label, name, after) in [
            (
                DecisionKind::Gate,
                "ship: the `fast` way. Now",
                "Ship: the fast way. Now",
                None,
            ),
            (
                DecisionKind::JudgeChange,
                "Approve judge changes: ci/test.sh, tests/judge.sh",
                "Approve judge changes",
                Some("ci/test.sh, tests/judge.sh"),
            ),
            (
                DecisionKind::Reopen,
                "Reopen to `thorough`: it grew: twice",
                "Reopen to thorough",
                Some("it grew: twice"),
            ),
            (
                DecisionKind::Reopen,
                "Deep: all of it",
                "Deep: all of it",
                None,
            ),
            (
                DecisionKind::Failure,
                "Stop run. Cannot evaluate `when` for `tell`. Check it.",
                "Stop run",
                Some("Cannot evaluate `when` for `tell`. Check it."),
            ),
            (
                DecisionKind::Cap,
                "grant 1 more visit",
                "Grant 1 more visit",
                None,
            ),
        ] {
            assert_eq!(option_name(kind, label), name);
            assert_eq!(said_after(kind, label), after, "{label}");
        }
    }

    #[test]
    fn a_failed_output_keeps_its_end_by_whole_lines() {
        let printed: String = (1..=100).map(|n| format!("line {n}\n")).collect();
        let kept = tail(&printed);
        assert_eq!(kept.lines().next(), Some("line 61"));
        assert_eq!(kept.lines().last(), Some("line 100"));

        let wide: String = (1..=30)
            .map(|n| format!("{n} {}\n", "x".repeat(400)))
            .collect();
        assert!(tail(&wide).len() <= OUTPUT_BYTES);
        assert!(tail(&wide).ends_with('x'));

        let endless = "ñ".repeat(OUTPUT_BYTES);
        assert!(tail(&endless).len() <= OUTPUT_BYTES);
        assert!(!tail(&endless).is_empty());
    }

    #[test]
    fn an_answer_says_who_gave_it_or_what_did() {
        use DecisionResolutionHow::{Expiry, Fit, Forge, Person, Recommendation, Rule, Start};
        let ana = Actor::person("ana", yunta_domain::event::Surface::Web);
        for (how, to_ana, to_others) in [
            (Person, "you signed", "ana signed"),
            (
                Recommendation,
                "triage recommended it",
                "triage recommended it",
            ),
            (Fit, "its condition holds", "its condition holds"),
            (Rule, "a rule answered", "a rule answered"),
            (Start, "given at the start", "given at the start"),
            (Forge, "the forge answered", "the forge answered"),
            (Expiry, "nobody answered in time", "nobody answered in time"),
        ] {
            let read = |reads| {
                let by = Some("triage");
                answered_by(how, DecisionKind::Gate, false, &ana, by, reads)
            };
            assert_eq!(read(Reads(Some("ana"))), to_ana);
            assert_eq!(read(Reads(None)), to_others);
        }
        let sends_back = |kind| answered_by(Person, kind, true, &ana, None, Reads(None));
        assert_eq!(sends_back(DecisionKind::Gate), "ana chose it");
        assert_eq!(sends_back(DecisionKind::Questions), "ana answered");
        assert_eq!(sends_back(DecisionKind::StepDone), "ana said so");
    }

    #[test]
    fn an_answer_about_files_says_which() {
        let files = ["docs/limits.md", "docs/api.md", "README.md", "ci/test.sh"].map(String::from);
        for (many, allowed, without) in [
            (1, "Allowed docs/limits.md", "Did without docs/limits.md"),
            (
                4,
                "Allowed docs/limits.md, docs/api.md and 2 more",
                "Did without docs/limits.md, docs/api.md and 2 more",
            ),
        ] {
            let says = [("allow", allowed), ("without", without)];
            let says = says.map(|(option, said)| (option, said.to_owned()));
            assert_eq!(once_answered_about(&files[..many]), says);
        }
    }

    #[test]
    fn a_reader_on_another_machine_does_not_learn_what_only_this_one_may_see() {
        use yunta_domain::launch::{LaunchIssue, NetworkCeilingIssue};
        let refused = Failure::LaunchRefused {
            issues: vec![LaunchIssue::NetworkCeiling {
                issue: NetworkCeilingIssue::ProviderHost {
                    host: "models.internal".to_owned(),
                },
            }],
        };
        assert!(failure(&refused, false, Prices::Shown).contains("models.internal"));
        assert!(!failure(&refused, true, Prices::Shown).contains("models.internal"));
    }

    #[test]
    fn a_launch_refused_for_two_reasons_says_how_to_mend_both() {
        use yunta_domain::launch::{LaunchIssue, NetworkCeilingIssue};
        let host = |host: &str| LaunchIssue::NetworkCeiling {
            issue: NetworkCeilingIssue::ProviderHost {
                host: host.to_owned(),
            },
        };
        let (one, other) = (host("models.one"), host("models.other"));
        let refused = Failure::LaunchRefused {
            issues: vec![one.clone(), other.clone()],
        };
        assert_eq!(
            failure(&refused, false, Prices::Shown),
            format!("Could not start: {}", one.message(false))
        );
        let said = [one.fix(false), other.message(false), other.fix(false)];
        assert_eq!(
            fix(&refused, false),
            Some(said.map(|said| sentence(&said)).join(" "))
        );
    }

    #[test]
    fn findings_read_by_the_gravest_first() {
        use FindingSeverity::{Blocking, Major, Minor, Note};
        for (found, reads, open) in [
            (vec![], "No findings", ""),
            (
                vec![Minor],
                "No major findings, 1 minor",
                "1 minor finding is still open.",
            ),
            (
                vec![Minor, Major, Major],
                "2 major findings, 1 minor",
                "3 findings are still open, 2 of them major.",
            ),
            (
                vec![Note, Blocking],
                "1 blocking finding, 1 note",
                "2 findings are still open, 1 of them blocking.",
            ),
        ] {
            assert_eq!(findings(found.clone()), reads);
            assert_eq!(open_findings(&found), open);
        }
    }

    #[test]
    fn infra_variants_render_distinct_messages_and_fixes() {
        use yunta_domain::event::{ForgeAction, InfraCause};

        let mismatch = Failure::Infra {
            cause: InfraCause::CheckoutMismatch {
                detail: "dirty checkout".into(),
            },
            retries: 0,
        };
        let headline = failure(&mismatch, false, Prices::Shown);
        assert_eq!(headline, "Review checkout does not match the run candidate");
        assert!(!headline.contains("Its checks could not run"));
        assert_eq!(
            fix(&mismatch, false).as_deref(),
            Some("Restore the checkout to the candidate commit before retrying.")
        );

        let workspace = Failure::Infra {
            cause: InfraCause::WorkspacePrepFailed {
                detail: "Cannot resolve workspace sources".into(),
            },
            retries: 0,
        };
        assert!(!failure(&workspace, false, Prices::Shown).contains("Its checks could not run"));

        let forge = Failure::Forge {
            action: ForgeAction::PushBranch,
            target: Some("yunta/1".into()),
            response: "protected branch\nremote hook failed".into(),
            no_changes: false,
        };
        assert_eq!(
            failure(&forge, false, Prices::Shown),
            "The forge refused to push `yunta/1`: protected branch"
        );
    }
}
