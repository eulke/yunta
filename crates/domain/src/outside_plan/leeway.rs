//! What the choices in force give for the files of one request: [`Leeway`].
//!
//! Two kinds of files are not for a choice to give. What nobody opens, the proofs of the plan
//! among them, is [`Verdict::Closed`]. The settings of a person's tools ([`crate::protected`]) run
//! later as the person, so a step takes one by itself only in a place that somebody named to go on
//! in, and asks for the others. A box does not change once a session is in it, so
//! [`Leeway::goes_on_in`] is also what a box has open from the start.

use std::collections::BTreeSet;

use super::{Cases, Choice, Floor, InForce, OutsidePlan, Whose, ONLY_STRICTER};
use crate::config::{AskPolicy, RunConfig};
use crate::fold::RunState;
use crate::id::{NodeId, Seq};
use crate::path_pattern::{path_matches_pattern_list, Places};
use crate::protected::{is_closed_to_all, is_rule_of_a_run, OpenedSettings};
use crate::workflow::{NodeKind, Workflow};

/// What a step does with the files it needs, from loose to strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verdict {
    /// Takes them, goes on and says so.
    LetIn,
    /// Asks a person first.
    Ask,
    /// Does without them and says so. Nobody is asked.
    DoWithout,
    /// No step writes them, whoever says yes.
    Closed,
}

impl OutsidePlan {
    /// What this choice alone answers for `files`, when the step already took `taken` of its own
    /// accord. Each one is a name, and a folder ends in `/`.
    fn verdict(&self, files: &[&str], taken: &BTreeSet<String>) -> Verdict {
        match self {
            Self::GoOn => Verdict::LetIn,
            Self::AskSome(cases) => {
                let many = files.iter().any(|file| file.ends_with('/'));
                let placed = files
                    .iter()
                    .any(|file| path_matches_pattern_list(file, &cases.ask_in));
                let after = cases.ask_after_files.is_some_and(|most| {
                    let new = files.iter().filter(|file| !taken.contains(**file));
                    let count = taken.len() + new.collect::<BTreeSet<_>>().len();
                    u32::try_from(count).map_or(true, |count| count > most.get())
                });
                if many || placed || after {
                    Verdict::Ask
                } else {
                    Verdict::LetIn
                }
            }
            Self::Ask { go_on_in } => {
                let places = Places::read(go_on_in);
                if files.iter().all(|file| places.hold_named(file)) {
                    Verdict::LetIn
                } else {
                    Verdict::Ask
                }
            }
            Self::Never => Verdict::DoWithout,
        }
    }
}

impl InForce {
    fn verdict(&self, files: &[&str], taken: &BTreeSet<String>) -> Verdict {
        self.0
            .iter()
            .map(|(_, said)| said.verdict(files, taken))
            .max()
            .unwrap_or(Verdict::LetIn)
    }
}

/// What a step of this run never takes, whoever says yes: what [`is_closed_to_all`] says, the paths
/// the configuration denies, the judges, and the proofs of the plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Closed(pub(super) Vec<String>);

impl Closed {
    fn of(config: &RunConfig, proofs: &[String]) -> Self {
        let permissions = &config.permissions;
        let lists = [
            &permissions.paths_deny,
            &permissions.org_paths_deny,
            &config.judges,
        ];
        let lists = lists.into_iter().flatten().chain(proofs);
        Self(lists.cloned().collect())
    }

    fn holds(&self, file: &str, is_given: bool) -> bool {
        let to_all = if is_given {
            is_rule_of_a_run(file)
        } else {
            is_closed_to_all(file)
        };
        to_all || path_matches_pattern_list(file, &self.0)
    }
}

/// Places a step may write, read once to be asked about many files.
#[derive(Debug)]
pub(super) struct OpenPlaces {
    places: Places,
    opened: OpenedSettings,
}

impl OpenPlaces {
    pub(super) fn read(places: &[String]) -> Self {
        Self {
            places: Places::read(places),
            opened: OpenedSettings::by(places),
        }
    }

    /// Whether `file` is in one of them. A setting of a person's tools is only where one names it.
    pub(super) fn hold(&self, file: &str) -> bool {
        self.places.hold_named(file) && !self.opened.are_widened_by(file)
    }
}

/// What one step may do by itself outside its plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Leeway {
    pub(super) closed: Closed,
    /// Who says `ask: always`, when somebody does.
    pub(super) asks_always: Option<AsksAlways>,
    pub(super) in_force: InForce,
}

/// Where a step is told to ask before anything it decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AsksAlways {
    /// The step, or the workflow's `defaults`.
    Workflow,
    Settings,
}

impl AsksAlways {
    /// What it is for whoever picks a choice for one plan.
    fn says(self) -> String {
        let whose = match self {
            Self::Workflow => "This workflow always asks first",
            Self::Settings => "Your settings always ask first",
        };
        format!("{whose}. {ONLY_STRICTER}")
    }
}

impl Leeway {
    /// For the node `step` of `workflow`. `plan` is the sequence of the `DocumentAccepted` the
    /// step's plan came in, `None` for a step that builds no plan; `proofs` are the files that
    /// judge the plan.
    #[must_use]
    pub fn of(
        state: &RunState,
        workflow: &Workflow,
        step: &NodeId,
        plan: Option<Seq>,
        proofs: &[String],
    ) -> Self {
        let picked = plan.and_then(|plan| state.outside_plan.get(&plan));
        Self::with(&state.config, workflow, step, picked, proofs)
    }

    /// For a step whose run nobody started yet, so that nobody said yes to its plan either.
    #[must_use]
    pub fn before_a_run(config: &RunConfig, workflow: &Workflow, step: &NodeId) -> Self {
        Self::with(config, workflow, step, None, &[])
    }

    fn with(
        config: &RunConfig,
        workflow: &Workflow,
        step: &NodeId,
        picked: Option<&OutsidePlan>,
        proofs: &[String],
    ) -> Self {
        let (ask, own) = match workflow.nodes.get(step).map(|step| &step.kind) {
            Some(NodeKind::Agent(agent)) => (agent.ask, agent.outside_plan.as_ref()),
            Some(NodeKind::Tasks(tasks)) => (None, tasks.outside_plan.as_ref()),
            _ => (None, None),
        };
        let always = Some(AskPolicy::Always);
        let asks_always = if [ask, workflow.defaults.ask].contains(&always) {
            Some(AsksAlways::Workflow)
        } else {
            (Some(config.default_ask) == always).then_some(AsksAlways::Settings)
        };
        Self {
            closed: Closed::of(config, proofs),
            asks_always,
            in_force: InForce::of(
                &config.permissions.outside_plan,
                workflow.defaults.outside_plan.as_ref(),
                own,
                picked,
            ),
        }
    }

    /// The choice a person reads as the one in force.
    #[must_use]
    pub fn as_one(&self) -> OutsidePlan {
        let as_one = self.in_force.together().as_one();
        if self.asks_always.is_some() && as_one.choice() <= Choice::Ask {
            OutsidePlan::Ask {
                go_on_in: Vec::new(),
            }
        } else {
            as_one
        }
    }

    /// The cases somebody asks first in, whatever is in force.
    #[must_use]
    pub fn cases(&self) -> Option<Cases> {
        self.in_force.together().cases()
    }

    /// Why nobody can pick `picked` with the yes to a plan, or `None`. Everywhere that refuses one
    /// asks here, so what a screen greys out is what the answer refuses.
    #[must_use]
    pub fn refusal(&self, picked: &OutsidePlan) -> Option<String> {
        let floor = Floor::among(self.in_force.said(), |floor| picked.is_looser_than(floor));
        let always = OutsidePlan::Ask {
            go_on_in: Vec::new(),
        };
        let asks = self.asks_always.filter(|_| picked.is_looser_than(&always));
        floor
            .map(|floor| floor.says())
            .or_else(|| asks.map(AsksAlways::says))
    }

    /// The same step once whoever says yes to its plan picked `picked`.
    #[must_use]
    pub fn picking(&self, picked: OutsidePlan) -> Self {
        let floors = self.in_force.floors();
        let floors = floors.map(|(whose, floor)| (whose, floor.clone()));
        Self {
            in_force: floors.chain([(Whose::Approval, picked)]).collect(),
            ..self.clone()
        }
    }

    /// What the machine and the organization say, which stands over any choice.
    #[must_use]
    pub fn floors(&self) -> Vec<OutsidePlan> {
        self.in_force
            .floors()
            .map(|(_, floor)| floor.clone())
            .collect()
    }

    /// The paths of a request that stay closed whoever says yes. `is_given` says which ones the
    /// scope of the workflow lets the step write: only there can a person open the instructions for
    /// agents of a folder.
    pub fn closed<'a>(&self, files: &'a [String], is_given: impl Fn(&str) -> bool) -> Vec<&'a str> {
        let files = files.iter().map(String::as_str);
        files
            .filter(|file| self.closed.holds(file, is_given(file)))
            .collect()
    }

    /// The places that somebody named for the step to go on in by itself, without the ones that
    /// another choice asks about. Of the settings of a person's tools it takes those that these
    /// name and no other.
    #[must_use]
    pub fn goes_on_in(&self) -> Vec<String> {
        if self.asks_always.is_some() {
            return Vec::new();
        }
        let places = self.in_force.together().goes_on_in();
        places.iter().map(ToString::to_string).collect()
    }

    /// What the step does with `files`, none of which it may write yet: the strictest answer over
    /// all of them.
    ///
    /// `taken` are the files it took of its own accord. `ask: always` asks for what the step would
    /// take, and does not open what somebody said to do without: a workflow would loosen its
    /// organization.
    #[must_use]
    pub fn verdict(&self, files: &[String], taken: &BTreeSet<String>) -> Verdict {
        if !self.closed(files, |_| false).is_empty() {
            return Verdict::Closed;
        }
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let opened = OpenedSettings::by(&self.goes_on_in());
        let least =
            if self.asks_always.is_some() || files.iter().any(|file| opened.are_widened_by(file)) {
                Verdict::Ask
            } else {
                Verdict::LetIn
            };
        self.in_force.verdict(&files, taken).max(least)
    }

    /// Whether a person is asked for `files`, none of which the step may write yet, only because
    /// one is a setting of their tools: every choice in force goes on.
    #[must_use]
    pub fn asks_only_for_a_setting(&self, files: &[String], taken: &BTreeSet<String>) -> bool {
        let paths: Vec<&str> = files.iter().map(String::as_str).collect();
        self.asks_always.is_none()
            && self.in_force.verdict(&paths, taken) == Verdict::LetIn
            && self.verdict(files, taken) == Verdict::Ask
    }
}
