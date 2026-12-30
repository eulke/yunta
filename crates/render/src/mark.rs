//! How a screen that this crate words paints a [`Mark`]: its tone, and who must answer while it
//! asks. The CLI, the terminal and the desktop read it here. The web has the same tones in its
//! stylesheet.
//!
//! The drawing is each screen's own, because a terminal has glyphs and a window has strokes. The one
//! of a text is [`sign_of`], which a command, a tool and a comment have in common.

use surco_tokens::Tone;
use yunta_domain::id::{NodePath, TaskId};
use yunta_domain::mark::{Answerer, Mark};
use yunta_domain::outline::StepStanding;
use yunta_domain::plan::card::PlanStepState;
use yunta_protocol::thread::VisitState;
use yunta_protocol::views::{DecisionSummaryView, RunView};

/// Red is for what failed and yellow for what needs a person, so nothing else has them: what
/// stopped or was not needed asks for nothing and stays muted.
#[must_use]
pub const fn tone_of(mark: Mark) -> Tone {
    // by hand: the one tone of each mark
    match mark {
        Mark::FailedNeedsYou | Mark::Failed => Tone::Danger,
        Mark::NeedsYou => Tone::Warning,
        Mark::Running => Tone::Accent,
        Mark::Done => Tone::Success,
        Mark::Stopped | Mark::NotStarted | Mark::NotNeeded | Mark::SentBack | Mark::Asked => {
            Tone::Muted
        }
    }
}

/// The sign of `mark` in a text, for a thing that came out one way or the other. Any other says its
/// word: a text has no solid sign, and a terminal with no color tells the rest apart by nothing.
#[must_use]
pub const fn sign_of(mark: Mark) -> Option<&'static str> {
    // by hand: the one sign of each mark in a text
    match mark {
        Mark::Done => Some("✓"),
        Mark::FailedNeedsYou | Mark::Failed => Some("✕"),
        Mark::NeedsYou
        | Mark::Running
        | Mark::Stopped
        | Mark::NotStarted
        | Mark::NotNeeded
        | Mark::SentBack
        | Mark::Asked => None,
    }
}

/// How the step at `node` stands, in the word its reader needs: one that waits says who must
/// answer. The decisions of a step inside a workflow that another step calls are of both. A step can
/// also wait for one that is somewhere else, such as a gate that its agent asks to answer again.
#[must_use]
pub fn step_word(run: &RunView, node: &NodePath, standing: StepStanding) -> &'static str {
    let is_of_it =
        |held: &DecisionSummaryView| held.node == *node || held.node.strip_prefix(node).is_some();
    let is_waited =
        |held: &DecisionSummaryView| standing == StepStanding::Waiting { on: held.kind };
    let answerer = who_answers(run, is_of_it).or_else(|| who_answers(run, is_waited));
    answerer.unwrap_or(Answerer::Reader).word_of(&standing)
}

/// How the visit to the step at `node` that a row tells stands, in the same way. It waits for one
/// decision, while its step may wait for others too. `task` is the step of a plan that it builds.
#[must_use]
pub fn visit_word(
    run: Option<&RunView>,
    node: &NodePath,
    task: Option<&TaskId>,
    state: VisitState,
) -> &'static str {
    let is_waited = |held: &DecisionSummaryView| state == VisitState::Waiting { on: held.kind };
    let is_of_it = |held: &DecisionSummaryView| held.node == *node && is_waited(held);
    let answerer = run
        .and_then(|run| who_answers_it(run, is_of_it).or_else(|| who_answers_it(run, is_waited)));
    word_of_a_visit(answerer.unwrap_or(Answerer::Reader), task, state)
}

/// What a row calls the state of a visit. One that builds a step of a plan has the word of that
/// step, so the same work goes by one name in the plan, in the list of steps and in the thread.
#[must_use]
pub fn word_of_a_visit(
    answerer: Answerer,
    task: Option<&TaskId>,
    state: VisitState,
) -> &'static str {
    match (state, task) {
        (VisitState::Running, Some(_)) => answerer.word_of(&PlanStepState::Running),
        (state, _) => answerer.word_of(&state),
    }
}

/// The tone of what the line of a step of a plan ends with. Of one that is done it is how long it
/// took, and its sign says how it came out.
#[must_use]
pub const fn tone_of_a_step(mark: Mark) -> Tone {
    // by hand: the time of a done step is no state
    match mark {
        Mark::Done => Tone::Muted,
        mark => tone_of(mark),
    }
}

/// How a step of a plan goes, in the same way.
#[must_use]
pub fn task_word(run: &RunView, state: PlanStepState) -> &'static str {
    who_answers_a_task(Some(run), state).word_of(&state)
}

/// Who must answer what a step of a plan waits for. It does not say which step it is: whoever may
/// answer about one step of a plan may answer about any other, so the kind of the decision is
/// enough. Until `run` is here, its reader is the one.
#[must_use]
pub fn who_answers_a_task(run: Option<&RunView>, state: PlanStepState) -> Answerer {
    let is_waited = |held: &DecisionSummaryView| state == PlanStepState::Waiting { on: held.kind };
    let answerer = run.and_then(|run| who_answers_it(run, is_waited));
    answerer.unwrap_or(Answerer::Reader)
}

/// The reader, when one of the open decisions that `is_it` takes is theirs.
fn who_answers(run: &RunView, is_it: impl Fn(&DecisionSummaryView) -> bool) -> Option<Answerer> {
    answerers_of(run, is_it).min_by_key(|answerer| *answerer != Answerer::Reader)
}

/// Who answers the one decision that something waits for, which is one of the open ones that `is_it`
/// takes. Nobody knows who when they are for different people.
fn who_answers_it(run: &RunView, is_it: impl Fn(&DecisionSummaryView) -> bool) -> Option<Answerer> {
    answerers_of(run, is_it).reduce(|all, one| match all == one {
        true => all,
        false => Answerer::Unknown,
    })
}

fn answerers_of<'r>(
    run: &'r RunView,
    is_it: impl Fn(&DecisionSummaryView) -> bool + 'r,
) -> impl Iterator<Item = Answerer> + 'r {
    let open = run
        .decisions
        .iter()
        .filter(move |held| held.open && is_it(held));
    open.map(|held| Answerer::of(held.can_resolve))
}

yunta_domain::marks! {
    crate::run_window::Standing {
        Running => Running,
        NeedsYou => NeedsYou,
        WaitingForApprover => NeedsYou as "waiting for an approver",
        WatchingPullRequest => Running as "watching the pull request",
        ResumesLater => Running as "resumes later",
        Stopped => Stopped,
        Delivered => Done as "delivered",
        FinishedWithoutChanges => NotNeeded as "finished without changes",
        Closed => NotNeeded as "closed",
    }
    // Nothing is asked of a run that stands still, and the box says so in its heading.
    crate::run_window::Asks {
        Nothing => Stopped,
        Decision => NeedsYou,
        Questions => NeedsYou,
        Failure => FailedNeedsYou,
    }
    crate::run_window::record::ReceiptStanding {
        NotVerified => NotStarted,
        Checking => Running,
        Verified => Done,
        Unavailable => NotNeeded,
        Failed => Failed,
    }
    crate::run_window::MessageState {
        Sending => Running as "sending",
        Accepted => Done as "accepted by Yunta",
        NotSent => Failed as "not sent",
    }
    crate::run_window::NoteStanding {
        Kept => Done,
        Marked => Done,
        Keeping => Running,
        NotKept => Failed,
        Private => NotNeeded,
    }
    crate::voice::CallStatus {
        Running => Running,
        Finished => Done,
        Failed => Failed,
        Incomplete => Stopped as "incomplete",
    }
}

#[cfg(all(test, unix))]
mod tests {
    use yunta_domain::event::DecisionKind;
    use yunta_testkit::run_thread::RecordedRun;

    use super::*;

    /// A step waits for all of its decisions, and a visit of it or a step of its plan for one of
    /// them, which its state names only by its kind.
    ///
    /// Reached by: `web/src/features/runs/runView.ts`, which says the same
    #[test]
    fn a_visit_and_a_task_say_who_answers_the_one_decision_they_wait_for() {
        let mut run = RecordedRun::in_state("repaired").unwrap().run;
        let [decision] = run.decisions.as_slice() else {
            panic!("{:?}", run.decisions);
        };
        let decision = decision.clone();
        let asks = |node: &str, kind: DecisionKind, may_answer: bool| DecisionSummaryView {
            node: NodePath::parse(node).unwrap(),
            kind,
            can_resolve: Some(may_answer),
            ..decision.clone()
        };
        let (reopen, questions) = (DecisionKind::Reopen, DecisionKind::Questions);
        let visit = |run: &RunView, node: &str, on: DecisionKind| {
            let node = NodePath::parse(node).unwrap();
            visit_word(Some(run), &node, None, VisitState::Waiting { on })
        };
        let task = |run: &RunView, on: DecisionKind| task_word(run, PlanStepState::Waiting { on });
        let build = NodePath::parse("build").unwrap();

        run.decisions = vec![asks("plan", reopen, false), asks("build", questions, true)];
        for (on, word) in [
            (reopen, "waiting for an approver"),
            (questions, "needs you"),
        ] {
            assert_eq!([visit(&run, "build", on), task(&run, on)], [word; 2]);
        }
        let waits = StepStanding::Waiting { on: questions };
        assert_eq!(step_word(&run, &build, waits), "needs you");
        let failed = VisitState::Failed;
        assert_eq!(visit_word(Some(&run), &build, None, failed), "failed");

        run.decisions = vec![asks("plan", reopen, true), asks("scope", reopen, false)];
        let nobody_knows = "waiting for an answer";
        assert_eq!(
            [visit(&run, "build", reopen), task(&run, reopen)],
            [nobody_knows; 2]
        );
        assert_eq!(visit(&run, "scope", reopen), "waiting for an approver");

        run.decisions = vec![asks("plan", reopen, true), asks("scope", reopen, true)];
        assert_eq!(
            [visit(&run, "build", reopen), task(&run, reopen)],
            ["needs you"; 2]
        );
    }

    /// Reached by: `web/src/features/runs/runView.ts`, which says the same
    #[test]
    fn the_work_on_a_step_of_a_plan_has_the_word_of_the_plan_in_its_row() {
        let run = RecordedRun::in_state("repaired").unwrap().run;
        let build = NodePath::parse("build").unwrap();
        let code = TaskId::parse("code").unwrap();
        let says = |task| visit_word(Some(&run), &build, task, VisitState::Running);
        assert_eq!(says(Some(&code)), task_word(&run, PlanStepState::Running));
        assert_eq!(says(None), "running");
    }
}
