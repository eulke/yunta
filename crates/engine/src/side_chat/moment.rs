//! Where a run is, in a few words, and the questions worth asking there.
//!
//! The words head a stretch of the chat, so two questions asked at the same moment read under
//! one heading. The questions come by rule from the moment, never from a model: they cost
//! nothing, and each is one the brief of that moment can answer.

use yunta_domain::document::{DocumentKind, TasksDocument};
use yunta_domain::event::{DecisionKind, RunOutcome, RunStatus};
use yunta_domain::id::NodePath;
use yunta_domain::outline::RouteStopMark;
use yunta_domain::workflow::{Node, NodeKind, OutputType};
use yunta_protocol::views::{DecisionView, RunView};

use super::entries::step_label;

/// 3 questions: they fit in two lines under the box of a narrow window.
const SUGGESTED: usize = 3;

/// 40 characters: a choice longer than this makes a question that reads as a paragraph.
const LONGEST_CHOICE: usize = 40;

/// What the run waits for, or what it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Stage {
    Planning,
    /// Builds a plan, or does any other work.
    Working {
        agents: usize,
    },
    /// Waits at a gate that shows a plan.
    PlanGate {
        /// What the plan chose for the person, the first it lists.
        choice: Option<String>,
        /// An answer sends the plan back to be written again.
        takes_changes: bool,
    },
    /// Waits at a gate that shows the change.
    ChangeGate,
    Asks,
    Failed,
    Stopped,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Moment {
    pub(super) stage: Stage,
    pub(super) words: String,
}

impl Moment {
    /// The moment of `run`. `open` is the first decision it waits on, and `node` finds a step in
    /// the workflow that declares it, also inside a call.
    pub(super) fn of(
        run: &RunView,
        open: Option<&DecisionView>,
        node: &dyn Fn(&NodePath) -> Option<Node>,
    ) -> Self {
        let at = |stage, words: &str| Self {
            stage,
            words: words.to_string(),
        };
        match (run.status, run.outcome) {
            (_, Some(RunOutcome::Delivered)) => return at(Stage::Ended, "Delivered"),
            (_, Some(RunOutcome::NoChanges)) => {
                return at(Stage::Ended, "Finished without changes")
            }
            (RunStatus::Closed | RunStatus::Finished, None) => return at(Stage::Ended, "Closed"),
            (RunStatus::Stopped, None) => return at(Stage::Stopped, "Stopped"),
            (RunStatus::Running | RunStatus::Waiting, None) => {}
        }
        match open {
            Some(decision) => Self::waiting(run, decision),
            None => Self::working(run, node),
        }
    }

    fn waiting(run: &RunView, decision: &DecisionView) -> Self {
        let label = step_label(&decision.node);
        if decision.kind == DecisionKind::Failure {
            return Self {
                stage: Stage::Failed,
                words: format!("{label} failed"),
            };
        }
        if let Some(plan) = &decision.plan {
            // The rounds of a gate are its decisions so far, this one the last.
            let round = run
                .decisions
                .iter()
                .filter(|other| other.node == decision.node && other.kind == decision.kind)
                .count();
            return Self {
                stage: Stage::PlanGate {
                    choice: first_choice(plan),
                    takes_changes: decision
                        .menu
                        .iter()
                        .any(|option| option.offered && option.to_node.is_some()),
                },
                words: if round > 1 {
                    format!("Round {round} is ready for you")
                } else {
                    "The plan is ready for you".to_string()
                },
            };
        }
        if !decision.diff_files.is_empty() {
            return Self {
                stage: Stage::ChangeGate,
                words: "The change is ready for you".to_string(),
            };
        }
        Self {
            stage: Stage::Asks,
            words: format!("{label} asks you"),
        }
    }

    fn working(run: &RunView, node: &dyn Fn(&NodePath) -> Option<Node>) -> Self {
        let at_work: Vec<_> = run.sessions.iter().filter(|s| s.active).collect();
        // Between two steps nobody works, and the step to come says where the run is.
        let stop = |mark| {
            let mut stops = run.route.stops.iter();
            stops.find_map(move |stop| (stop.mark == mark).then(|| stop.node.clone()).flatten())
        };
        let path = at_work
            .first()
            .map(|session| session.node.clone())
            .or_else(|| stop(RouteStopMark::Running))
            .or_else(|| stop(RouteStopMark::Ahead));
        let working = Stage::Working {
            agents: at_work.len(),
        };
        let Some(path) = path else {
            return Self {
                stage: working,
                words: "Under way".to_string(),
            };
        };
        match node(&path).map(|node| node.kind) {
            Some(NodeKind::Agent(agent))
                if agent
                    .outputs
                    .values()
                    .any(|output| *output == OutputType::Document(DocumentKind::Tasks)) =>
            {
                let again = run
                    .route
                    .nodes
                    .iter()
                    .any(|step| step.path == path && step.visits > 1);
                Self {
                    stage: Stage::Planning,
                    words: if again {
                        "Planning again with your note".to_string()
                    } else {
                        "Planning".to_string()
                    },
                }
            }
            Some(NodeKind::Tasks(_)) => Self {
                stage: working,
                words: "Building the plan".to_string(),
            },
            _ => Self {
                stage: working,
                words: format!("At {}", step_label(&path)),
            },
        }
    }

    /// Up to three questions worth asking here, none of `asked`.
    pub(super) fn suggestions<'a>(&self, asked: impl Iterator<Item = &'a str>) -> Vec<String> {
        let asked: Vec<&str> = asked.collect();
        let mut questions = self.questions();
        questions.retain(|question| !asked.contains(&question.as_str()));
        questions.truncate(SUGGESTED);
        questions
    }

    fn questions(&self) -> Vec<String> {
        let fixed = |questions: &[&str]| questions.iter().map(ToString::to_string).collect();
        match &self.stage {
            Stage::Planning => fixed(&[
                "What is it doing right now?",
                "Why is it taking this long?",
                "When will it need me?",
                "Can it break anything?",
            ]),
            Stage::Working { agents } => {
                let mut questions = vec!["Is it on track?".to_string()];
                match agents {
                    0 | 1 => {}
                    2 => questions.push("Why two agents at once?".to_string()),
                    many => questions.push(format!("Why {many} agents at once?")),
                }
                questions.extend([
                    "When will it need me?".to_string(),
                    "Can it break anything?".to_string(),
                ]);
                questions
            }
            Stage::PlanGate {
                choice,
                takes_changes,
            } => {
                let mut questions = vec![
                    "What isn’t covered by a test?".to_string(),
                    "What am I approving?".to_string(),
                ];
                questions.extend(choice.as_ref().map(|choice| format!("Why “{choice}”?")));
                questions.push("Can it break anything?".to_string());
                if *takes_changes {
                    questions.push("What if I ask for changes?".to_string());
                }
                questions
            }
            Stage::ChangeGate => fixed(&[
                "What should I look at first?",
                "What did I miss?",
                "What isn’t covered by a test?",
                "What happens when I ship?",
                "What did it cost?",
            ]),
            Stage::Asks => fixed(&[
                "What did I miss?",
                "Can it break anything?",
                "What did it cost?",
            ]),
            Stage::Failed => fixed(&[
                "Is it my code or the environment?",
                "What happens if I retry?",
                "Did I lose anything?",
                "What did I miss?",
            ]),
            Stage::Stopped => fixed(&[
                "Did I lose anything?",
                "What did I miss?",
                "What did it cost?",
            ]),
            Stage::Ended => fixed(&[
                "Write a summary for the team",
                "Explain it in plain words",
                "What did it cost?",
                "How long did it take?",
            ]),
        }
    }
}

/// What the plan chose first, when it is short enough to ask about by its words.
fn first_choice(plan: &TasksDocument) -> Option<String> {
    let choice = plan.choices.first()?.choice.trim().trim_end_matches('.');
    let one_line = !choice.is_empty() && !choice.contains('\n');
    (one_line && choice.chars().count() <= LONGEST_CHOICE).then(|| choice.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn moment(stage: Stage) -> Moment {
        Moment {
            stage,
            words: String::new(),
        }
    }

    #[test]
    fn a_question_already_asked_here_gives_its_place_to_the_next() {
        let failed = moment(Stage::Failed);
        let fresh = failed.suggestions([].into_iter());
        assert_eq!(
            fresh,
            [
                "Is it my code or the environment?",
                "What happens if I retry?",
                "Did I lose anything?"
            ]
        );
        assert_eq!(
            failed.suggestions([fresh[0].as_str(), "Another one"].into_iter()),
            [
                "What happens if I retry?",
                "Did I lose anything?",
                "What did I miss?"
            ]
        );
        assert!(failed
            .suggestions(failed.questions().iter().map(String::as_str))
            .is_empty());
    }

    #[test]
    fn a_suggestion_asks_only_about_what_is_there() {
        let questions = |stage| moment(stage).questions().join("|");
        assert!(!questions(Stage::Working { agents: 1 }).contains("at once"));
        assert!(questions(Stage::Working { agents: 2 }).contains("Why two agents at once?"));
        let gate = |choice: Option<&str>, takes_changes| {
            questions(Stage::PlanGate {
                choice: choice.map(str::to_string),
                takes_changes,
            })
        };
        assert!(gate(Some("A constant"), true).contains("Why “A constant”?|"));
        assert!(gate(None, true).contains("What if I ask for changes?"));
        assert!(!gate(None, false).contains("What if I ask for changes?"));
    }

    #[test]
    fn a_long_choice_is_not_quoted_in_a_question() {
        let plan = |choice: &str| {
            let mut plan = TasksDocument::example();
            plan.choices = vec![yunta_domain::document::PlanChoice {
                id: yunta_domain::id::TaskId::example(),
                question: "Where does the cap live?".to_string(),
                choice: choice.to_string(),
                alternatives: Vec::new(),
                why: "One value".to_string(),
                answers: Vec::new(),
            }];
            plan
        };
        assert_eq!(
            first_choice(&plan("A constant in retry.rs.")).as_deref(),
            Some("A constant in retry.rs")
        );
        assert_eq!(first_choice(&plan(&"long ".repeat(20))), None);
        assert_eq!(first_choice(&plan("  ")), None);
    }
}
