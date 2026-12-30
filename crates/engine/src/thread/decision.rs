//! The entry of a decision: what it asks, and what came of it.

use yunta_domain::breakdown::counted;
use yunta_domain::document::{FindingSeverity, GateRecommendation, QuestionsDocument};
use yunta_domain::event::{
    Actor, DecisionKind, DecisionOption, DecisionResolutionHow, Failure, RunStatus,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{DecisionId, Digest, NodePath, OptionId, Timestamp};
use yunta_domain::model::capital;
use yunta_domain::outline::step_name;
use yunta_domain::plan::card::NotInThePlan;
use yunta_protocol::thread::{DecisionDeadline, DecisionState, ThreadEntryBody, ThreadNote};

use super::plan::Written;
use super::words::{self, Reads};
use super::{Place, Sources};
use crate::answers;
use crate::model_views::NobodyLeft;
use crate::working_time::Moment;

pub(super) struct Asked {
    pub(super) place: Place,
    pub(super) at: Timestamp,
    pub(super) moment: Moment,
    pub(super) decision: DecisionId,
    pub(super) kind: DecisionKind,
    pub(super) node: NodePath,
    /// The agent that asks and waits for the answer: `check · security`, `overflow`.
    pub(super) asker: Option<String>,
    pub(super) menu: Vec<DecisionOption>,
    pub(super) about: About,
    /// What the question itself says to look at before the answer.
    pub(super) caution: Option<String>,
    /// What an answer came to, by its option, where the option's name leaves out what it was
    /// about: `Allowed docs/limits.md`, for `Allow it`.
    pub(super) once_answered: Vec<(&'static str, String)>,
    pub(super) recommender: Option<String>,
    pub(super) answer: Option<Answer>,
}

pub(super) enum About {
    Gate {
        question: String,
        /// The plan it shows, by its place among those of the run.
        plan: Option<usize>,
        /// It shows what the run changed.
        changes: bool,
        /// Who recommends what, when nobody took it by itself.
        recommended: Option<GateRecommendation>,
        /// The findings still open among those it shows.
        findings: Vec<FindingSeverity>,
        /// `Steps 7 and 8 were left out.`, when it shows a change without them.
        left_out: Option<String>,
        /// `Includes the change of a run`, for one that started from it.
        includes: Option<String>,
        /// The forge answers it, and it takes no note.
        external: bool,
    },
    Questions(Option<QuestionsDocument>),
    Asks {
        question: String,
        detail: String,
    },
    /// A step that failed.
    Failure {
        cause: Option<Failure>,
        /// `It has failed 4 times.`, when it is not the first time.
        again: Option<String>,
        nobody_left: Option<NobodyLeft>,
    },
    /// The run's own checks, by what they go by, which failed before the step started.
    RedChecks(String),
}

pub(super) struct Answer {
    pub(super) actor: Actor,
    pub(super) how: DecisionResolutionHow,
    pub(super) option: OptionId,
    pub(super) text: Option<Digest>,
    /// What the engine did with it, when the option says less: `Granted sort 3 more visits`.
    pub(super) applied: Option<String>,
}

impl Answer {
    /// Whether a person gave it, here or in the forge, and not a rule or an agent for them.
    pub(super) const fn is_a_persons(&self) -> bool {
        matches!(
            self.how,
            DecisionResolutionHow::Person | DecisionResolutionHow::Forge
        )
    }
}

impl Asked {
    /// The plan it shows, by its place among those of the run.
    pub(super) const fn plan(&self) -> Option<usize> {
        match &self.about {
            About::Gate { plan, .. } => *plan,
            _ => None,
        }
    }

    /// Whether the run waited for somebody there. One whose time ran out did.
    pub(super) fn stops_for_a_person(&self) -> bool {
        self.answer.as_ref().is_none_or(|answer| {
            answer.is_a_persons() || answer.how == DecisionResolutionHow::Expiry
        })
    }

    /// What waits for the answer: the agent that asked, the checks that failed, or the step.
    pub(super) fn whom(&self) -> String {
        match (&self.about, &self.asker) {
            (About::RedChecks(checks), _) => checks.clone(),
            (_, Some(asker)) => asker.clone(),
            (_, None) => step_name(&self.node),
        }
    }

    pub(super) fn prompt(&self) -> &'static str {
        let mut offered = self.menu.iter().filter(|option| option.offered);
        let sends_back = offered.any(|option| option.to.is_some());
        match &self.about {
            About::Gate { external: true, .. } => "Comment on the pull request, not here",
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
        (takes, differs, waiting): (Option<&str>, Option<&NotInThePlan>, Option<&str>),
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> ThreadEntryBody {
        let state = match (&self.answer, run.open_decisions.get(&self.decision)) {
            (Some(answer), _) => self.answered(answer, notes, from, reads),
            (None, Some(open)) if !run.status.is_final() => DecisionState::Open {
                on: self.kind,
                deadline: open.expires_at.map(|at| DecisionDeadline {
                    at,
                    takes: takes.map(str::to_owned),
                }),
            },
            (None, _) => DecisionState::Closed,
        };
        let waits = matches!(state, DecisionState::Open { .. });
        let differs = differs.filter(|_| waits && self.shows_changes());
        let caution = waits.then(|| self.caution(plan)).flatten();
        ThreadEntryBody::Decision {
            decision: self.decision.clone(),
            decision_kind: self.kind,
            node: self.node.clone(),
            question: from.clean(&self.question()),
            detail: from.clean(&match waiting.filter(|_| waits) {
                Some(reason) => words::sentence(reason),
                None => self.detail(run, plan, waits, from, reads),
            }),
            caution,
            not_in_the_plan: differs.cloned(),
            state,
        }
    }

    /// The texts of what it asks, when it asks several. One alone is [`Self::question`].
    pub(super) fn questions(&self) -> impl Iterator<Item = &str> {
        let asked = match &self.about {
            About::Questions(Some(asked)) if asked.questions.len() > 1 => &asked.questions[..],
            _ => &[],
        };
        asked.iter().map(|one| one.text.trim())
    }

    fn question(&self) -> String {
        let whom = self.whom();
        match &self.about {
            About::Gate { question, .. } | About::Asks { question, .. } => question.clone(),
            About::Questions(asked) => {
                match asked.as_ref().map(|asked| asked.questions.as_slice()) {
                    Some([one]) => one.text.clone(),
                    Some(many) => format!(
                        "{whom} asks {}",
                        counted(many.len(), "question", "questions")
                    ),
                    None => format!("{whom} has a question"),
                }
            }
            About::Failure {
                nobody_left: Some(left),
                ..
            } => words::how_to_go_on(&left.what),
            About::Failure { .. } | About::RedChecks(_) => words::failure_asks(&whom),
        }
    }

    fn detail(
        &self,
        run: &RunState,
        plan: Option<&Written>,
        waits: bool,
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> String {
        let of_plan = plan.map(|plan| plan.at_the_gate(reads));
        match &self.about {
            About::Gate {
                recommended,
                findings,
                left_out,
                includes,
                ..
            } => {
                let recommended = recommended.as_ref().map(|recommended| {
                    let option = self
                        .menu
                        .iter()
                        .find(|entry| entry.id == recommended.option)
                        .map_or_else(
                            || recommended.option.to_string(),
                            |entry| words::option_name(self.kind, &entry.label),
                        );
                    let who = self.recommender.as_deref().unwrap_or("The run");
                    words::sentence(&format!("{who} recommends {option}: {}", recommended.why))
                });
                // While somebody decides, a grave finding is in the caution.
                let findings = (!waits || !self.is_grave()).then(|| words::open_findings(findings));
                let includes = includes.as_deref().map(words::sentence);
                let said = [of_plan, left_out.clone(), recommended, findings, includes]
                    .into_iter()
                    .flatten();
                let said: Vec<String> = said.filter(|part| !part.is_empty()).collect();
                said.join(" ")
            }
            About::Questions(_) => format!("{} waits for the answer.", self.whom()),
            About::Asks { detail, .. } => detail.clone(),
            About::RedChecks(_) => self.way_on(run, waits, "the checks").unwrap_or_default(),
            About::Failure {
                cause,
                again,
                nobody_left,
            } => {
                let mut said = Vec::new();
                if let Some(left) = nobody_left {
                    said.push(left.step.clone());
                } else if let Some(cause) = cause {
                    said.push(words::sentence(&words::failure(
                        cause,
                        from.remote,
                        from.prices,
                    )));
                    said.extend(again.clone());
                    said.extend(words::fix(cause, from.remote));
                }
                said.extend(self.way_on(run, waits, "the same step"));
                said.join(" ")
            }
        }
    }

    /// What there is to do about a failure, where a retry runs `again`.
    fn way_on(&self, run: &RunState, waits: bool, again: &str) -> Option<String> {
        let unexplained = !matches!(&self.about, About::Failure { cause: Some(_), .. });
        match self.menu.as_slice() {
            // The menu of a step nobody can run again holds only the way out, and its label goes
            // on with the reason.
            [stop] if unexplained => words::said_after(self.kind, &stop.label).map(words::sentence),
            menu if waits && menu.iter().any(|option| option.id.as_str() == "retry") => {
                if run.status == RunStatus::Stopped {
                    let stays = "Retry records your choice. The run stays stopped until you resume on this commit.";
                    return Some(stays.to_owned());
                }
                // What the step was using already says what a retry is worth.
                let is_told = matches!(
                    &self.about,
                    About::Failure {
                        nobody_left: Some(_),
                        ..
                    }
                );
                (!is_told).then(|| format!("Retry runs {again} again on the same commit."))
            }
            _ => None,
        }
    }

    fn is_grave(&self) -> bool {
        let findings = self.open_findings().iter();
        findings.copied().any(words::is_grave)
    }

    fn open_findings(&self) -> &[FindingSeverity] {
        match &self.about {
            About::Gate { findings, .. } => findings,
            _ => &[],
        }
    }

    /// Whether it asks about what the run changed.
    pub(super) const fn shows_changes(&self) -> bool {
        matches!(self.about, About::Gate { changes: true, .. })
    }

    fn caution(&self, plan: Option<&Written>) -> Option<String> {
        let findings = self
            .is_grave()
            .then(|| words::open_findings(self.open_findings()));
        let unproven = plan.and_then(Written::unproven);
        let asked = self.caution.clone();
        let look: Vec<String> = findings.into_iter().chain(unproven).chain(asked).collect();
        (!look.is_empty()).then(|| look.join(" "))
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
        let mut told = self.once_answered.iter();
        let told = told.find(|(id, _)| *id == answer.option.as_str());
        let label = label
            .or_else(|| answer.applied.clone())
            .or_else(|| told.map(|(_, says)| says.clone()))
            .or_else(|| option.map(|option| words::option_name(self.kind, &option.label)))
            .unwrap_or_else(|| capital(answer.option.as_str()));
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
