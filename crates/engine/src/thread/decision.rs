//! The entry of a decision: what it asks, and what came of it.

use yunta_domain::document::{GateRecommendation, QuestionsDocument};
use yunta_domain::event::{Actor, DecisionKind, DecisionOption, DecisionResolutionHow, Failure};
use yunta_domain::fold::RunState;
use yunta_domain::id::{DecisionId, Digest, NodePath, OptionId, Timestamp};
use yunta_domain::outline::step_name;
use yunta_protocol::thread::{DecisionDeadline, DecisionState, ThreadEntryBody, ThreadNote};

use super::plan::Written;
use super::words::{self, Reads};
use super::{Place, Sources};
use crate::answers;

pub(super) struct Asked {
    pub(super) place: Place,
    pub(super) at: Timestamp,
    pub(super) decision: DecisionId,
    pub(super) kind: DecisionKind,
    pub(super) node: NodePath,
    pub(super) menu: Vec<DecisionOption>,
    pub(super) about: About,
    /// The step that recommends an answer to it.
    pub(super) recommender: Option<String>,
    pub(super) answer: Option<Answer>,
}

/// What a decision is about, which gives its question and the words under it.
pub(super) enum About {
    /// A gate of the workflow, with its own question.
    Gate {
        question: String,
        /// The plan it shows, by its place among those of the run.
        plan: Option<usize>,
        /// It shows what the run changed.
        changes: bool,
        /// Who recommends what, when nobody took it by itself.
        recommended: Option<GateRecommendation>,
        /// What a person should know besides, already worded.
        besides: String,
    },
    Questions(Option<QuestionsDocument>),
    Asks {
        question: String,
        detail: String,
    },
    /// A step that failed, or the run's own checks.
    Failure {
        what: String,
        cause: Option<Failure>,
        /// Which try of the step failed.
        attempt: u32,
    },
}

pub(super) struct Answer {
    pub(super) actor: Actor,
    pub(super) how: DecisionResolutionHow,
    pub(super) option: OptionId,
    pub(super) text: Option<Digest>,
    /// What the engine did with it, when the option says less: `granted sort 3 more node visits`.
    pub(super) applied: Option<String>,
}

impl Asked {
    /// What waits for the answer: the step, or the checks that failed.
    pub(super) fn whom(&self) -> String {
        match &self.about {
            About::Failure { what, .. } => what.clone(),
            _ => step_name(&self.node),
        }
    }

    /// What a person writes with an answer that sends work back, by what they look at.
    pub(super) fn prompt(&self) -> &'static str {
        let sends_back = self.menu.iter().any(|option| option.to.is_some());
        match &self.about {
            About::Gate { plan: Some(_), .. } if sends_back => "What should change in the plan?",
            About::Gate { changes: true, .. } if sends_back => {
                "What should change before it ships?"
            }
            About::Gate { .. } if sends_back => "What should change?",
            _ => "Add a note to your answer…",
        }
    }

    pub(super) fn entry(
        &self,
        run: &RunState,
        plan: Option<&Written>,
        notes: &[ThreadNote],
        takes: Option<&str>,
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> ThreadEntryBody {
        ThreadEntryBody::Decision {
            decision: self.decision.clone(),
            decision_kind: self.kind,
            node: self.node.clone(),
            question: from.clean(&self.question()),
            detail: from.clean(&self.detail(plan, from, reads)),
            state: match (&self.answer, run.open_decisions.get(&self.decision)) {
                (Some(answer), _) => self.answered(answer, notes, from, reads),
                (None, Some(open)) if !run.status.is_final() => DecisionState::Open {
                    deadline: open.expires_at.map(|at| DecisionDeadline {
                        at,
                        takes: takes.map(str::to_owned),
                    }),
                },
                (None, _) => DecisionState::Closed,
            },
        }
    }

    fn question(&self) -> String {
        let step = step_name(&self.node);
        match &self.about {
            About::Gate { question, .. } | About::Asks { question, .. } => question.clone(),
            About::Questions(asked) => {
                match asked.as_ref().map(|asked| asked.questions.as_slice()) {
                    Some([one]) => one.text.clone(),
                    Some(many) => format!("{step} asks {}", words::count(many.len(), "question")),
                    None => format!("{step} has a question"),
                }
            }
            About::Failure { what, .. } => format!("{what} failed. How should the run go on?"),
        }
    }

    fn detail(&self, plan: Option<&Written>, from: &Sources<'_>, reads: Reads<'_>) -> String {
        let of_plan = plan.map(|plan| plan.at_the_gate(reads));
        match &self.about {
            About::Gate {
                recommended,
                besides,
                ..
            } => {
                let recommended = recommended.as_ref().map(|recommended| {
                    let option = self
                        .menu
                        .iter()
                        .find(|entry| entry.id == recommended.option)
                        .map_or(recommended.option.as_str(), |entry| &entry.label);
                    let who = self.recommender.as_deref().unwrap_or("The run");
                    words::sentence(&format!("{who} recommends {option}: {}", recommended.why))
                });
                let said = [of_plan, recommended, Some(besides.clone())];
                let said: Vec<String> = said.into_iter().flatten().collect();
                let said: Vec<&str> = said.iter().map(|part| part.trim()).collect();
                said.join(" ").trim().to_owned()
            }
            About::Questions(_) => {
                format!("{} waits for the answer.", step_name(&self.node))
            }
            About::Asks { detail, .. } => detail.clone(),
            About::Failure { cause, attempt, .. } => {
                let mut said = Vec::new();
                if let Some(cause) = cause {
                    said.push(words::sentence(&words::failure(
                        cause,
                        *attempt,
                        from.remote,
                    )));
                    said.extend(words::fix(cause, from.remote).map(|fix| words::sentence(&fix)));
                }
                // The menu of a step nobody can run again holds only the way out, and its
                // label is where the reason is.
                match self.menu.as_slice() {
                    [stop] if cause.is_none() => said.push(words::sentence(&stop.label)),
                    menu if menu.iter().any(|option| option.id.as_str() == "retry") => {
                        said.push("Retry runs the same step again on the same commit.".to_owned())
                    }
                    _ => {}
                }
                said.join(" ")
            }
        }
    }

    fn answered(
        &self,
        answer: &Answer,
        notes: &[ThreadNote],
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> DecisionState {
        let option = self.menu.iter().find(|option| option.id == answer.option);
        let written = answer.text.as_ref().and_then(|text| from.text(text));
        let (label, text) = match (&self.about, written) {
            (About::Questions(asked), Some(payload)) => answers::as_said(&payload, asked.as_ref()),
            (_, written) => (None, written),
        };
        let label = label
            .or_else(|| answer.applied.as_deref().map(words::capitalized))
            .or_else(|| option.map(|option| words::capitalized(&option.label.replace('`', ""))))
            .unwrap_or_else(|| words::capitalized(answer.option.as_str()));
        // A cap's text is the amount granted, which the answer already says.
        let text = text.filter(|_| self.kind != DecisionKind::Cap);
        DecisionState::Answered {
            answer: from.clean(&label),
            by: words::answered_by(
                answer.how,
                self.kind,
                option.is_some_and(|option| option.to.is_some()),
                &answer.actor,
                self.recommender.as_deref(),
                reads,
            ),
            text: text.map(|text| from.clean(&text)),
            notes: notes
                .iter()
                .map(|note| ThreadNote {
                    place: note.place.clone(),
                    text: from.clean(&note.text),
                })
                .collect(),
        }
    }
}
