//! The New run screen's script: a project, the workflows and models it offers, and the cases
//! every screen runs, read from `data/new_run_script.json`. The web suite reads that file from
//! disk; the Rust suites read it through [`NewRunScript::load`].
//!
//! A case is a list of steps in order: something a person does, an answer the daemon gives, or
//! something the screen must have sent or must show. Each suite has one driver that maps every
//! [`Step`] to its own helpers and runs every case on a fresh screen. A step a driver cannot run
//! is that driver's failure, never a skip.
//!
//! The driver records the `run.preflight` and `run.start` requests the screen sends, in order. A
//! `*_sent` step takes the oldest one not yet taken, and a case ends with none left, so every
//! request a case causes is one it states. A daemon step answers the newest request of its
//! method, except [`Step::LateReport`]. The driver answers every other request the screen makes
//! from [`NewRunScript`], the way the daemon would, and no step mentions them. `provider.models`
//! is one of those, answered at once, except in a case that says [`CaseLists::by_step`].
//!
//! A model goes by the words a person reads: its provider's name and its own. The screen paints at
//! the moment [`NewRunScript::now`].
//!
//! A step a person does is what the person does, whether or not the screen takes it: while a
//! `run.start` is in flight the screen holds still, and a case says so by doing the step and then
//! stating that nothing was sent and nothing shown changed.
//!
//! Not a fake daemon: nothing here judges a value. Each report a case gives is one the engine
//! gives for what the screen sent, in the engine's own words, and an outline does not follow the
//! answers a request gives early.

use std::collections::BTreeMap;

use serde::Deserialize;
use yunta_domain::config::{KnownCli, LoadsPolicy};
use yunta_domain::id::{AgentName, GateId, OptionId, ProviderId, Timestamp};
use yunta_domain::model::{ExactModel, ModelPick};
use yunta_domain::spend::{Measure, SpendLimit, WrittenLimit};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{PreflightMode, Refresh, RunRequest};
use yunta_protocol::usage::{LimitOrigin, LowQuotaView, WorkflowUsageView};
use yunta_protocol::views::{
    ExecutionAgentProfile, ExecutionFallback, ExecutionPlan, ExecutionProvider, ExecutionStep,
    LaunchIssueView, PreflightIssue, PreflightReport, ProjectView, ProviderModelsView, RunOutline,
    RunView, WorkflowSummaryView,
};

use crate::model_picker::{CaseLists, ListChange, ShownDock, ShownSection};

/// The field name a step uses for the text of the run. Only the input the request fills has it
/// for its own name.
pub const REQUEST_FIELD: &str = "request";

/// The field names a step uses for the two amounts of the limit. An input's name has no space.
pub const COST_LIMIT_FIELD: &str = "cost limit";
pub const TOKEN_LIMIT_FIELD: &str = "token limit";

/// The base commit every report the script gives names.
const BASE_SHA: &str = "abc1234";

/// What the screen has to offer and the cases it runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewRunScript {
    /// What `project.get` answers. Every request the screen sends names this project.
    pub project: ProjectView,
    /// The moment every case happens at.
    pub now: Timestamp,
    /// What `provider.models` answers, in the order the daemon gives the providers.
    pub lists: Vec<ProviderModelsView>,
    /// The agent profiles the project declares, all of which launch unless a [`Verdict`] says otherwise.
    pub agent_profiles: Vec<ExecutionAgentProfile>,
    /// What `run.list` answers.
    pub recent_runs: Vec<RunView>,
    /// In the order `workflow.list` gives them; the first is the one a screen opens on.
    pub workflows: Vec<ScriptWorkflow>,
    pub cases: Vec<ScriptCase>,
}

/// One workflow the screen offers.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptWorkflow {
    /// What `workflow.list` says of it.
    pub listed: WorkflowSummaryView,
    /// What a report says of it for a request that picks no model.
    pub steps: Vec<ExecutionStep>,
    pub outline: RunOutline,
    /// What `workflow.usage` answers. An error while the script gives none.
    #[serde(default)]
    pub usage: Option<WorkflowUsageView>,
}

/// One case: the rule it proves, in a sentence, and its steps.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptCase {
    pub name: String,
    pub rule: String,
    #[serde(default)]
    pub lists: CaseLists,
    pub steps: Vec<Step>,
}

/// One step of a case. A `field` is a declared input's name, [`REQUEST_FIELD`] for the text of the
/// run, or one of [`COST_LIMIT_FIELD`] and [`TOKEN_LIMIT_FIELD`]. Backticks in the words a step gives mark code: a screen that paints code its own
/// way is read without them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    // What the person does.
    /// Opens the screen for the first time, on the first workflow.
    Open {},
    /// Makes `field`'s text `text`, typing, and stays in the field. A text the workflow does not
    /// ask for is reached through the words that offer it.
    Type {
        field: String,
        text: String,
    },
    /// Leaves `field`, the field they typed into, with nothing else done.
    LeaveField {
        field: String,
    },
    /// Picks `value` for the input `field`, with one key or one click: a choice, or `true` and
    /// `false` for the checkbox of a boolean option.
    Choose {
        field: String,
        value: String,
    },
    PickWorkflow {
        workflow: String,
    },
    /// Opens the model picker from its pill.
    OpenModels {},
    /// Goes into the models of the row that reads `row`, in the list of steps.
    EnterModels {
        row: String,
    },
    /// Goes back from the models to the list of steps.
    BackToSteps {},
    /// Splits the row on screen into one for each of its steps.
    ChooseByStep {},
    BackToDefaults {},
    /// Picks the row that reads `model` under `provider`.
    PickModel {
        provider: String,
        model: String,
    },
    /// Steps to the next model of the list, as its arrow key does.
    NextModel {},
    PreviousModel {},
    /// Makes the text of the search `text`.
    SearchModels {
        text: String,
    },
    /// Presses Enter in the search, which takes its first match and closes the picker.
    EnterInSearch {},
    /// Opens the older versions of `provider`, or closes them.
    FoldOlder {
        provider: String,
    },
    /// Takes the effort level that reads `level`.
    TakeEffort {
        level: String,
    },
    /// Steps to the next effort level, as its arrow key does.
    RaiseEffort {},
    LowerEffort {},
    /// Takes the action beside the levels that gives the model's own back.
    TakeOwnEffort {},
    LookForModels {},
    CloseModels {},
    /// Gives `gate` the answer with id `answer`, or takes it back when it names none.
    Decide {
        gate: String,
        answer: Option<String>,
    },
    AskAtEveryGate {
        on: bool,
    },
    /// Opens the limit from its pill.
    OpenLimit {},
    StartFrom {
        branch: String,
    },
    IncludeUncommitted {
        on: bool,
    },
    /// Picks the recent run that asked for `request`.
    PickRecent {
        request: String,
    },
    /// Asks to start the run, with the screen's start key or button. Leaving a field to reach the
    /// button is part of this step, so it sends nothing of its own.
    Start {},
    /// Takes the way out that reads `label`.
    TakeWayOut {
        label: String,
    },
    /// Goes to another screen.
    Leave {},
    /// Comes back to the screen.
    ComeBack {},

    // What the daemon answers.
    /// Answers the newest `run.preflight`.
    Report(Verdict),
    /// Answers, late, the `run.preflight` sent before the newest one: an answer to a question the
    /// screen does not ask any more.
    LateReport(Verdict),
    /// Refuses the newest `run.start` with [`NewRunScript::refusal`].
    RefuseStart(Verdict),
    /// Answers the newest `run.start` with the run it started and what that start warns of.
    RunStarted {
        #[serde(default)]
        warnings: Vec<String>,
        /// What the page of the run says of them: the ones the screen had not.
        #[serde(default)]
        says: Vec<String>,
    },
    /// Answers the newest `provider.models` with [`NewRunScript::lists`], as the case changes them
    /// and then as `changes` does.
    ModelsListed {
        #[serde(default)]
        changes: BTreeMap<String, ListChange>,
    },

    // What the screen sent and shows.
    /// The oldest request not yet taken is a `run.preflight` in readiness mode for exactly this.
    /// Each driver checks the mode where it takes one.
    PreflightSent(Sent),
    /// The oldest request not yet taken is a `run.start` for exactly this, asking for
    /// `return_after_commit`, the answer as soon as the run exists. Each driver checks that param
    /// where it takes a `run.start`, so a screen that asks for the answer at the run's end fails
    /// every case that starts a run.
    StartSent(Sent),
    /// The oldest `provider.models` not yet taken asks with `refresh`. Only in a case whose lists
    /// come by step.
    ModelsAsked {
        refresh: Refresh,
    },
    /// Every request the screen sent is taken.
    NothingSent {},
    /// `field` shows `text`: its text, its default while the person has not set it, the value
    /// chosen of a choice, or `""` for nothing.
    FieldShows {
        field: String,
        text: String,
    },
    /// The words painted at `field`, or `None` when none are.
    FieldSays {
        field: String,
        words: Option<String>,
    },
    /// The field the person is on.
    FieldFocused {
        field: String,
    },
    /// The way out the person is on.
    WayOutFocused {
        label: String,
    },
    /// The label of the text of the run, or `None` while the screen paints no field for it.
    TextReadsAs {
        label: Option<String>,
    },
    /// The box paints `words`, which belong to no field and to no notice.
    BoxSays {
        words: String,
    },
    /// The whole title.
    TitleSays {
        words: String,
    },
    /// The pills, all of them and in order.
    PillsShow {
        pills: Vec<ShownPill>,
    },
    /// All of the model pill: what [`Self::PillsShow`] leaves out too.
    ModelPillShows(ShownModelPill),
    /// What a reader who sees no mark is told of the pill of the limit.
    LimitReads {
        spoken: String,
    },
    /// Who set the amount in each field of the limit, beside it. `None` where nobody else did.
    LimitSetBy {
        #[serde(default)]
        cost: Option<String>,
        #[serde(default)]
        tokens: Option<String>,
    },
    /// What the last runs used, beside the fields of the limit. `None` when nothing is there.
    PastRunsShow {
        #[serde(default)]
        past: Option<ShownPastRuns>,
    },
    /// The plans that are nearly used, all of them and in order, and what the notice says of them.
    /// None when there is no notice.
    LowPlansShow {
        #[serde(default)]
        plans: Vec<ShownLowPlan>,
        #[serde(default)]
        text: Option<String>,
    },
    /// The model picker is open, or closed.
    ModelsOpen {
        open: bool,
    },
    /// The model picker lists the steps, with exactly this.
    StepModelsShow(ShownStepModels),
    /// The model picker lists the models of a row, with exactly this.
    ModelsShow(ShownModels),
    /// The one row picked in the models on screen.
    PickedModelIs {
        provider: String,
        model: String,
    },
    /// What stands under the models.
    DockShows(ShownDock),
    /// The last line of the model picker: how far a pick reaches, and when the lists came.
    ModelsFooterSays {
        scope: String,
        checked: String,
    },
    /// The sentence that says what the run does.
    SummarySays {
        words: String,
    },
    /// The labels of the route's stops, all of them and in order.
    StopsShow {
        stops: Vec<String>,
    },
    /// What the screen warns of without stopping the start, all of it and in order.
    WarningsShow {
        words: Vec<String>,
    },
    /// All the words of the notice, its sentences joined by a space, or `None` when there is no
    /// notice.
    NoticeSays {
        words: Option<String>,
    },
    /// The labels of the notice's ways out, all of them and in order.
    WaysOut {
        labels: Vec<String>,
    },
    /// The recent runs, all of them and in order.
    RecentsShow {
        runs: Vec<ShownRun>,
    },
    /// What the start control reads, without the key it names.
    StartSays {
        words: String,
    },
    /// Whether the person is on the screen. A run that starts takes its place.
    ScreenOpen {
        open: bool,
    },
}

/// What the daemon says of a request.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Verdict {
    /// What stops it: none when it can start.
    pub issues: Vec<PreflightIssue>,
    /// The providers no session starts on, each with why under the `loads` of a step. It stops
    /// the agent profiles of the provider, and the ones that fall back to one of those.
    pub cannot_launch: BTreeMap<String, BTreeMap<LoadsPolicy, LaunchIssueView>>,
    /// The agent profiles the configuration does not declare.
    pub not_declared: Vec<String>,
    /// The version an agent profile stands for, where it is not the one of [`NewRunScript::agent_profiles`].
    /// None when the daemon does not know it yet.
    pub stands_for: BTreeMap<String, Option<ExactModel>>,
    /// How many milliseconds ago each provider ran out of quota.
    pub ran_out_ms_ago: BTreeMap<String, i64>,
    /// The run has more steps than the report lists.
    pub truncated: bool,
    pub warnings: Vec<String>,
    /// What the run may use, and who set it.
    pub limit: SpendLimit,
    pub limit_from: BTreeMap<Measure, LimitOrigin>,
    pub low_quotas: Vec<LowQuotaView>,
}

/// Every value a request carries. One a step leaves out is one the request does not hold.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sent {
    pub workflow: String,
    pub request: Option<String>,
    pub inputs: BTreeMap<String, String>,
    pub models: Vec<ModelPick>,
    pub gates: BTreeMap<GateId, OptionId>,
    pub ask_always: bool,
    pub base: Option<String>,
    pub with_changes: bool,
    pub limit: WrittenLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownPill {
    pub name: String,
    pub label: String,
    pub state: ShownPillState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShownPillState {
    Default,
    Changed,
    Problem,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownModelPill {
    /// `Opus 5.6 · High`.
    pub label: String,
    /// The provider's name, apart from the label.
    #[serde(default)]
    pub provider: Option<String>,
    /// The CLIs whose marks it draws, in order. A screen that draws none is not asked.
    pub marks: Vec<KnownCli>,
    /// What a screen reader says.
    pub spoken: String,
    pub state: ShownPillState,
}

/// The model picker on the steps of the run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownStepModels {
    /// What the row for all steps reads, when there is one.
    #[serde(default)]
    pub all: Option<String>,
    /// The other rows, all of them and in order.
    pub rows: Vec<ShownStepRow>,
    /// Which steps the row for all of them leaves as they are.
    #[serde(default)]
    pub keep: Option<String>,
    /// Whether going back to the defaults is offered.
    #[serde(default)]
    pub back_to_defaults: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownStepRow {
    /// `plan, implement`.
    pub steps: String,
    /// `Opus 5.6 · High`.
    pub model: String,
    #[serde(default)]
    pub changed: bool,
    /// Why it cannot start.
    #[serde(default)]
    pub stop: Option<String>,
}

/// The model picker on the models of one row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownModels {
    pub title: String,
    /// Whether going back to the steps is offered.
    #[serde(default)]
    pub goes_back: bool,
    /// Whether splitting the row by step is offered.
    #[serde(default)]
    pub by_step: bool,
    /// The providers, all of them and in order.
    #[serde(default)]
    pub sections: Vec<ShownSection>,
    /// What it says in their place when the search finds nothing.
    #[serde(default)]
    pub no_match: Option<String>,
}

/// The past runs on their line, from the one that used least.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownPastRuns {
    pub says: String,
    pub runs: Vec<ShownOnLine>,
    #[serde(default)]
    pub limit: Option<ShownOnLine>,
    /// What the whole line stands for, in millionths of a dollar or in tokens.
    pub of: u64,
    /// What a screen reader says.
    pub reader: String,
}

/// An amount on the line of [`ShownPastRuns`], where `at` is and with the words it has.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownOnLine {
    pub at: u64,
    pub says: String,
}

/// A plan that is nearly used. The screen says when it starts again by its own clock.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownLowPlan {
    pub says: String,
    #[serde(default)]
    pub resets_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownRun {
    pub request: String,
    pub workflow: String,
}

impl NewRunScript {
    /// The script every New run screen runs.
    ///
    /// # Errors
    ///
    /// Returns the parse error when the file does not hold a script.
    pub fn load() -> Result<Self, serde_json::Error> {
        serde_json::from_str(include_str!("../data/new_run_script.json"))
    }

    #[must_use]
    pub fn workflow(&self, name: &str) -> Option<&ScriptWorkflow> {
        self.workflows
            .iter()
            .find(|workflow| workflow.listed.name == name)
    }

    /// What `workflow.list` answers.
    #[must_use]
    pub fn summaries(&self) -> Vec<WorkflowSummaryView> {
        self.workflows
            .iter()
            .map(|workflow| workflow.listed.clone())
            .collect()
    }

    /// The request the daemon receives when a screen sends exactly `sent`.
    #[must_use]
    pub fn request(&self, sent: &Sent) -> RunRequest {
        let sent = sent.clone();
        RunRequest {
            workflow: sent.workflow,
            request: sent.request,
            inputs: sent.inputs,
            agent_profiles: BTreeMap::new(),
            models: sent.models,
            gates: sent.gates,
            ask_always: sent.ask_always,
            base: sent.base,
            with_changes: sent.with_changes,
            limit: sent.limit,
            project: Some(self.project.name.clone()),
            workspace: None,
            work_item: None,
            idempotency_key: None,
        }
    }

    /// What `provider.models` answers in `case`, with `changes` on top of its own.
    #[must_use]
    pub fn listed(
        &self,
        case: &CaseLists,
        changes: &BTreeMap<String, ListChange>,
    ) -> Vec<ProviderModelsView> {
        case.answer(&self.lists, changes, self.now)
    }

    /// The report the daemon answers `run` with in `mode`: `verdict`, and what the workflow
    /// declares, does and starts its steps on. It says nothing of the models `run` picks, which a
    /// screen holds itself.
    #[must_use]
    pub fn report(
        &self,
        run: &RunRequest,
        mode: PreflightMode,
        verdict: Verdict,
    ) -> PreflightReport {
        let workflow = self.workflow(&run.workflow);
        let steps = workflow.map_or_else(Vec::new, |workflow| workflow.steps.clone());
        let (agent_profiles, providers) = if steps.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            (
                self.reported_agent_profiles(&verdict),
                self.providers(&verdict),
            )
        };
        PreflightReport {
            outline: workflow
                .map(|found| found.outline.clone())
                .unwrap_or_default(),
            execution: ExecutionPlan {
                steps,
                agent_profiles,
                providers,
                truncated: verdict.truncated,
                limit: verdict.limit,
                limit_from: verdict.limit_from,
                low_quotas: verdict.low_quotas,
            },
            mode,
            target: None,
            workflow: run.workflow.clone(),
            base_sha: Some(BASE_SHA.to_string()),
            follows: None,
            warnings: verdict.warnings,
            issues: verdict.issues,
            project_initialized: true,
            inputs: workflow
                .map(|found| found.listed.inputs.clone())
                .unwrap_or_default(),
        }
    }

    fn reported_agent_profiles(&self, verdict: &Verdict) -> Vec<ExecutionAgentProfile> {
        let blocked = |provider: &ProviderId| {
            let blocked = verdict.cannot_launch.get(provider.as_str());
            blocked.cloned().unwrap_or_default()
        };
        let agent_profile_of =
            |name: &AgentName| self.agent_profiles.iter().find(|each| each.name == *name);
        let mut agent_profiles = self.agent_profiles.clone();
        for agent_profile in &mut agent_profiles {
            agent_profile.blocked = blocked(&agent_profile.provider);
            for next in &agent_profile.fallback {
                let provider = match next {
                    ExecutionFallback::AgentProfile { name } => {
                        agent_profile_of(name).map(|it| &it.provider)
                    }
                    ExecutionFallback::Model { provider, .. } => Some(provider),
                };
                for (loads, issue) in provider.map(blocked).unwrap_or_default() {
                    let through = LaunchIssueView {
                        code: "fallback_cannot_launch".into(),
                        message: format!("its fallback cannot launch: {}", issue.message),
                        fix: issue.fix,
                    };
                    agent_profile.blocked.entry(loads).or_insert(through);
                }
            }
            if let Some(model) = verdict.stands_for.get(agent_profile.name.as_str()) {
                agent_profile.model.clone_from(model);
            }
        }
        let declared = |agent_profile: &ExecutionAgentProfile| {
            let mut missing = verdict.not_declared.iter();
            !missing.any(|name| name == agent_profile.name.as_str())
        };
        agent_profiles.retain(declared);
        agent_profiles
    }

    fn providers(&self, verdict: &Verdict) -> Vec<ExecutionProvider> {
        let provider = |list: &ProviderModelsView| {
            let id = list.provider.as_str();
            let ran_out = verdict.ran_out_ms_ago.get(id);
            ExecutionProvider {
                id: list.provider.clone(),
                name: list.provider_name.clone(),
                cli: list.cli,
                blocked: verdict.cannot_launch.get(id).cloned().unwrap_or_default(),
                out_of_quota_at: ran_out.map(|ago| self.now.saturating_add_millis(-ago)),
            }
        };
        self.lists.iter().map(provider).collect()
    }

    /// The error the daemon refuses a start of `run` with: `None` when `verdict` has no issue,
    /// since nothing then refuses it.
    #[must_use]
    pub fn refusal(&self, run: &RunRequest, verdict: Verdict) -> Option<ProtocolError> {
        self.report(run, PreflightMode::Launch, verdict).refusal()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name a step gives is one the script declares, on the workflow the screen is on: a
    /// misspelled one is a step no screen can take, or an observation that holds by accident.
    #[test]
    fn the_script_names_only_what_it_declares() {
        let script = NewRunScript::load().expect("the New run script parses");
        assert!(!script.cases.is_empty());
        let agent_profile = |name: &str| {
            script
                .agent_profiles
                .iter()
                .any(|each| each.name.as_str() == name)
        };
        let provider = |id: &String| script.lists.iter().any(|list| list.provider.as_str() == id);
        let known = |verdict: &Verdict| {
            let mut agent_profiles = verdict.not_declared.iter().chain(verdict.stands_for.keys());
            let mut providers = (verdict.cannot_launch.keys()).chain(verdict.ran_out_ms_ago.keys());
            agent_profiles.all(|name| agent_profile(name)) && providers.all(provider)
        };
        for each in &script.agent_profiles {
            assert!(provider(&each.provider.to_string()), "{}", each.name);
            for next in &each.fallback {
                let known = match next {
                    ExecutionFallback::AgentProfile { name } => agent_profile(name.as_str()),
                    ExecutionFallback::Model { provider: id, .. } => provider(&id.to_string()),
                };
                assert!(known, "{}: nothing is `{next:?}`", each.name);
            }
        }
        for workflow in &script.workflows {
            let name = &workflow.listed.name;
            for input in &workflow.listed.inputs {
                assert!(
                    input.name != REQUEST_FIELD || input.is_request,
                    "{name}: `{REQUEST_FIELD}` names the text of the run, so no other input does"
                );
                assert!(
                    !input.name.contains(' '),
                    "{name}: a name with a space is one of the limit's fields"
                );
            }
            for seat in workflow.steps.iter().flat_map(|step| &step.seats) {
                let asked = &seat.agent_profile;
                assert!(
                    agent_profile(asked.as_str()),
                    "{name}: no agent profile `{asked}`"
                );
            }
        }
        for case in &script.cases {
            assert!(case.lists.changes.keys().all(provider), "{}", case.name);
            let listed = script.listed(&case.lists, &BTreeMap::new());
            let mut on = script.workflows.first();
            let mut start_in_flight = false;
            for step in &case.steps {
                let at = format!("{}: {step:?}", case.name);
                let declared = on.expect("the script has a workflow");
                match step {
                    Step::PickWorkflow { workflow } => {
                        let picked = script.workflow(workflow);
                        assert!(picked.is_some(), "{at}");
                        if !start_in_flight {
                            on = picked;
                        }
                    }
                    Step::PickRecent { request } => {
                        let run = script
                            .recent_runs
                            .iter()
                            .find(|run| run.request.as_ref() == Some(request));
                        on = script.workflow(&run.expect(&at).workflow);
                        assert!(on.is_some(), "{at}");
                    }
                    Step::StartSent(_) => start_in_flight = true,
                    Step::RunStarted { .. } => start_in_flight = false,
                    Step::RefuseStart(verdict) => {
                        start_in_flight = false;
                        assert!(known(verdict), "{at}");
                    }
                    Step::Type { field, .. }
                    | Step::LeaveField { field }
                    | Step::Choose { field, .. }
                    | Step::FieldShows { field, .. }
                    | Step::FieldSays { field, .. }
                    | Step::FieldFocused { field } => assert!(
                        [REQUEST_FIELD, COST_LIMIT_FIELD, TOKEN_LIMIT_FIELD]
                            .contains(&field.as_str())
                            || declared.listed.inputs.iter().any(|i| &i.name == field),
                        "{at}"
                    ),
                    Step::PickModel { provider, .. }
                    | Step::PickedModelIs { provider, .. }
                    | Step::FoldOlder { provider } => assert!(
                        listed.iter().any(|list| list.provider_name == *provider),
                        "{at}"
                    ),
                    Step::ModelsAsked { .. } => assert!(case.lists.by_step, "{at}"),
                    Step::ModelsListed { changes } => {
                        assert!(case.lists.by_step && changes.keys().all(provider), "{at}");
                    }
                    Step::Decide { gate, answer } => {
                        let mut decisions = declared.outline.decisions.iter();
                        let decision = decisions.find(|d| &d.gate == gate).expect(&at);
                        assert!(
                            answer.is_none()
                                || decision
                                    .answers
                                    .iter()
                                    .any(|a| Some(&a.id) == answer.as_ref()),
                            "{at}"
                        );
                    }
                    Step::StartFrom { branch } => {
                        assert!(script.project.branches.contains(branch), "{at}");
                    }
                    Step::Report(verdict) | Step::LateReport(verdict) => {
                        assert!(known(verdict), "{at}");
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn a_step_with_a_field_its_kind_does_not_have_does_not_read() {
        for refused in [
            r#"{"step": "start", "field": "ticket"}"#,
            r#"{"step": "report", "ok": true}"#,
            r#"{"step": "start_sent", "workflow": "ship", "mode": "launch"}"#,
        ] {
            assert!(serde_json::from_str::<Step>(refused).is_err(), "{refused}");
        }
        let read: Step = serde_json::from_str(r#"{"step": "start_sent", "workflow": "ship"}"#)
            .expect("a start_sent step reads");
        let sent = Sent {
            workflow: "ship".into(),
            ..Sent::default()
        };
        assert_eq!(read, Step::StartSent(sent));
    }
}
