//! The questions worth asking where a run is.
//!
//! They come by rule from its thread, never from a model: they cost nothing, and each is one the
//! page about the run can answer there.

use yunta_domain::breakdown::counted;
use yunta_domain::id::DecisionId;
use yunta_domain::outline::Stage;
use yunta_domain::plan::card::PlanBlockBody;
use yunta_domain::spend::Prices;
use yunta_protocol::thread::{DecisionState, RunThread, StepDoes, ThreadEntryBody, VisitState};

/// 3 questions: they fit in two lines under the box of a narrow window.
const SUGGESTED: usize = 3;

/// 40 characters: a choice longer than this makes a question that reads as a paragraph.
const LONGEST_CHOICE: usize = 40;

/// None of `asked` comes back, and nobody is sent to ask for `prices` they may not see.
pub(super) fn suggestions<'a>(
    stage: Stage,
    thread: &RunThread,
    prices: Prices,
    asked: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    let asked: Vec<&str> = asked.collect();
    let mut questions = questions(stage, thread, prices);
    questions.retain(|question| !asked.contains(&question.as_str()));
    questions.truncate(SUGGESTED);
    questions
}

fn questions(stage: Stage, thread: &RunThread, prices: Prices) -> Vec<String> {
    let fixed = |questions: &[&str]| questions.iter().map(ToString::to_string).collect();
    let its_use = match prices {
        Prices::Shown => "What did it cost?",
        Prices::Hidden => "How much did it use?",
    };
    match stage {
        Stage::Planning => fixed(&[
            "What is it doing right now?",
            "Why is it taking this long?",
            "When will it need me?",
            "Can it break anything?",
        ]),
        Stage::Working => {
            let mut questions = vec!["Is it on track?".to_string()];
            match agents_at_work(thread) {
                0 | 1 => {}
                2 => questions.push("Why two agents at once?".to_string()),
                many => {
                    let agents = counted(many, "agent", "agents");
                    questions.push(format!("Why {agents} at once?"));
                }
            }
            questions.extend([
                "When will it need me?".to_string(),
                "Can it break anything?".to_string(),
            ]);
            questions
        }
        Stage::PlanGate { takes_changes } => {
            let mut questions = vec![
                "What isn’t covered by a test?".to_string(),
                "What am I approving?".to_string(),
            ];
            questions.extend(choice_to_ask_about(thread).map(|choice| format!("Why “{choice}”?")));
            questions.push("Can it break anything?".to_string());
            if takes_changes {
                questions.push("What if I ask for changes?".to_string());
            }
            questions
        }
        Stage::ChangeGate => fixed(&[
            "What should I look at first?",
            "What did I miss?",
            "What isn’t covered by a test?",
            "What happens when I ship?",
            its_use,
        ]),
        Stage::Asks => fixed(&["What did I miss?", "Can it break anything?", its_use]),
        Stage::Failed => fixed(&[
            "Is it my code or the environment?",
            "What happens if I retry?",
            "Did I lose anything?",
            "What did I miss?",
        ]),
        Stage::Stopped => fixed(&["Did I lose anything?", "What did I miss?", its_use]),
        Stage::Ended => fixed(&[
            "Write a summary for the team",
            "Explain it in plain words",
            its_use,
            "How long did it take?",
        ]),
    }
}

fn agents_at_work(thread: &RunThread) -> usize {
    let at_work = |body: &ThreadEntryBody| {
        matches!(
            body,
            ThreadEntryBody::Step {
                does: StepDoes::Agent,
                state: VisitState::Running,
                ..
            }
        )
    };
    let entries = thread.entries.iter();
    entries.filter(|entry| at_work(&entry.body)).count()
}

fn choice_to_ask_about(thread: &RunThread) -> Option<String> {
    let open: Vec<&DecisionId> = thread
        .entries
        .iter()
        .filter_map(|entry| match &entry.body {
            ThreadEntryBody::Decision {
                decision,
                state: DecisionState::Open { .. },
                ..
            } => Some(decision),
            _ => None,
        })
        .collect();
    let card = thread
        .entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.body {
            ThreadEntryBody::Plan {
                decision: Some(decision),
                card,
                ..
            } if open.contains(&decision) => Some(card),
            _ => None,
        })?;
    let choices = card.blocks.iter().find_map(|block| match &block.body {
        PlanBlockBody::Choices { rows } => Some(rows),
        _ => None,
    });
    let taken = choices?.first()?.options.iter().find(|one| one.picked)?;
    let choice = taken.name.trim().trim_end_matches('.');
    let one_line = !choice.is_empty() && !choice.contains('\n');
    (one_line && choice.chars().count() <= LONGEST_CHOICE).then(|| choice.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use yunta_testkit::run_thread::RecordedRun;

    fn thread(state: &str) -> RunThread {
        RecordedRun::in_state(state).unwrap().thread
    }

    #[test]
    fn a_question_already_asked_here_gives_its_place_to_the_next() {
        let failed = thread("checks_failed");
        let suggests = |asked: &[&str]| {
            let asked = asked.iter().copied();
            suggestions(Stage::Failed, &failed, Prices::Shown, asked)
        };
        assert_eq!(
            suggests(&[]),
            [
                "Is it my code or the environment?",
                "What happens if I retry?",
                "Did I lose anything?"
            ]
        );
        assert_eq!(
            suggests(&["Is it my code or the environment?", "Another one"]),
            [
                "What happens if I retry?",
                "Did I lose anything?",
                "What did I miss?"
            ]
        );
        let every_one = questions(Stage::Failed, &failed, Prices::Shown);
        let every_one: Vec<&str> = every_one.iter().map(String::as_str).collect();
        assert_eq!(suggests(&every_one), [""; 0]);
    }

    #[test]
    fn a_suggestion_asks_only_about_what_is_there() {
        let asks = |stage, state: &str| questions(stage, &thread(state), Prices::Shown).join("|");
        assert!(!asks(Stage::Working, "planning").contains("at once"));
        assert!(asks(Stage::Working, "building").contains("Why two agents at once?"));
        let gate = |takes_changes, state| asks(Stage::PlanGate { takes_changes }, state);
        assert!(gate(true, "plan_gate").contains("What if I ask for changes?"));
        assert!(!gate(false, "plan_gate").contains("What if I ask for changes?"));
        // The plan of a run that goes on was answered.
        assert!(!gate(true, "building").contains('“'));
    }

    #[test]
    fn who_may_not_see_prices_is_not_sent_to_ask_for_them() {
        let delivered = thread("delivered");
        for stage in [Stage::ChangeGate, Stage::Asks, Stage::Stopped, Stage::Ended] {
            let asks = |prices| questions(stage, &delivered, prices);
            let (shown, hidden) = (asks(Prices::Shown), asks(Prices::Hidden));
            assert!(shown.iter().any(|it| it == "What did it cost?"));
            assert!(!hidden.iter().any(|it| it.contains("cost")), "{hidden:?}");
            assert!(hidden.iter().any(|it| it == "How much did it use?"));
        }
    }

    #[test]
    fn a_long_choice_is_not_quoted_in_a_question() {
        let chooses = |words: &str| {
            let mut thread = thread("plan_gate");
            let cards = thread
                .entries
                .iter_mut()
                .filter_map(|entry| match &mut entry.body {
                    ThreadEntryBody::Plan { card, .. } => Some(card),
                    _ => None,
                });
            for block in cards.flat_map(|card| &mut card.blocks) {
                if let PlanBlockBody::Choices { rows } = &mut block.body {
                    // The one the plan takes goes first.
                    let taken = rows.first_mut().unwrap().options.first_mut();
                    taken.unwrap().name = words.to_string();
                }
            }
            choice_to_ask_about(&thread)
        };
        assert_eq!(
            chooses("A constant in retry.rs.").as_deref(),
            Some("A constant in retry.rs")
        );
        assert_eq!(chooses(&"long ".repeat(20)), None);
        assert_eq!(chooses("  "), None);
    }
}
