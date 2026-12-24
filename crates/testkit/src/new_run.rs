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
//! from [`NewRunScript`], the way the daemon would, and no step mentions them.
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
use yunta_domain::config::LoadsPolicy;
use yunta_domain::id::{GateId, OptionId, RunnerName};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{PreflightMode, RunRequest};
use yunta_protocol::views::{
    ExecutionPlan, ExecutionRunner, ExecutionStep, LaunchIssueView, PreflightIssue,
    PreflightReport, ProjectView, RunOutline, RunView, WorkflowSummaryView,
};

/// The field name a step uses for the text of the run. Only the input the request fills has it
/// for its own name.
pub const REQUEST_FIELD: &str = "request";

/// The base commit every report the script gives names.
const BASE_SHA: &str = "abc1234";

/// What the screen has to offer and the cases it runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewRunScript {
    /// What `project.get` answers. Every request the screen sends names this project.
    pub project: ProjectView,
    /// The models every report offers, all of which launch unless a [`Verdict`] says otherwise.
    pub models: Vec<ExecutionRunner>,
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
}

/// One case: the rule it proves, in a sentence, and its steps.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptCase {
    pub name: String,
    pub rule: String,
    pub steps: Vec<Step>,
}

/// One step of a case. A `field` is a declared input's name, or [`REQUEST_FIELD`] for the text
/// of the run. Backticks in the words a step gives mark code: a screen that paints code its own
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
    /// Picks `runner` for the step at `path`, or for all steps at once when it names none. No
    /// runner is the workflow's default.
    PickModel {
        path: Option<String>,
        runner: Option<String>,
    },
    /// Gives `gate` the answer with id `answer`, or takes it back when it names none.
    Decide {
        gate: String,
        answer: Option<String>,
    },
    AskAtEveryGate {
        on: bool,
    },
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
    /// Answers the newest `run.start` with the run it started.
    RunStarted {},

    // What the screen sent and shows.
    /// The oldest request not yet taken is a `run.preflight` in readiness mode for exactly this.
    /// Each driver checks the mode where it takes one.
    PreflightSent(Sent),
    /// The oldest request not yet taken is a `run.start` for exactly this, asking for
    /// `return_after_commit`, the answer as soon as the run exists. Each driver checks that param
    /// where it takes a `run.start`, so a screen that asks for the answer at the run's end fails
    /// every case that starts a run.
    StartSent(Sent),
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
    /// The runners that cannot launch, each with why under the `loads` of a step.
    pub cannot_launch: BTreeMap<String, BTreeMap<LoadsPolicy, LaunchIssueView>>,
    /// The runners the configuration does not declare, which leaves them out of the choices.
    pub not_declared: Vec<String>,
    /// The runners whose provider ran out of quota lately, each with what is said of it.
    pub ran_out: BTreeMap<String, String>,
    /// The run has more steps than the report lists.
    pub truncated: bool,
    pub warnings: Vec<String>,
}

/// Every value a request carries. One a step leaves out is one the request does not hold.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sent {
    pub workflow: String,
    pub request: Option<String>,
    pub inputs: BTreeMap<String, String>,
    pub runners: BTreeMap<String, RunnerName>,
    pub gates: BTreeMap<GateId, OptionId>,
    pub ask_always: bool,
    pub base: Option<String>,
    pub with_changes: bool,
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
            runners: sent.runners,
            gates: sent.gates,
            ask_always: sent.ask_always,
            base: sent.base,
            with_changes: sent.with_changes,
            project: Some(self.project.name.clone()),
            workspace: None,
            work_item: None,
            idempotency_key: None,
        }
    }

    /// The report the daemon answers `run` with in `mode`: `verdict`, and what the workflow
    /// declares, does and starts its steps on, with the models `run` picks.
    #[must_use]
    pub fn report(
        &self,
        run: &RunRequest,
        mode: PreflightMode,
        verdict: Verdict,
    ) -> PreflightReport {
        let workflow = self.workflow(&run.workflow);
        let steps: Vec<ExecutionStep> = workflow
            .into_iter()
            .flat_map(|workflow| workflow.steps.iter().cloned())
            .map(|step| match run.runners.get(&step.path) {
                Some(picked) => ExecutionStep {
                    replaces: step.runners,
                    runners: vec![picked.to_string()],
                    ..step
                },
                None => step,
            })
            .collect();
        let choices = if steps.is_empty() {
            Vec::new()
        } else {
            let mut choices = self.models.clone();
            choices.retain(|choice| !verdict.not_declared.contains(&choice.name));
            for choice in &mut choices {
                let blocked = verdict.cannot_launch.get(&choice.name);
                choice.blocked = blocked.cloned().unwrap_or_default();
                choice.warning = verdict.ran_out.get(&choice.name).cloned();
            }
            choices
        };
        PreflightReport {
            outline: workflow
                .map(|found| found.outline.clone())
                .unwrap_or_default(),
            execution: ExecutionPlan {
                steps,
                choices,
                truncated: verdict.truncated,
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
        let model = |name: &str| script.models.iter().any(|model| model.name == name);
        let models_of = |verdict: &Verdict| {
            let mut named = (verdict.cannot_launch.keys())
                .chain(verdict.ran_out.keys())
                .chain(&verdict.not_declared);
            named.all(|name| model(name))
        };
        for workflow in &script.workflows {
            let name = &workflow.listed.name;
            for input in &workflow.listed.inputs {
                assert!(
                    input.name != REQUEST_FIELD || input.is_request,
                    "{name}: `{REQUEST_FIELD}` names the text of the run, so no other input does"
                );
            }
            let started = workflow.steps.iter().flat_map(|step| &step.runners);
            let taking_over = script.models.iter().flat_map(|model| &model.fallback);
            for runner in started.chain(taking_over) {
                assert!(model(runner), "{name}: no model `{runner}`");
            }
        }
        for case in &script.cases {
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
                    Step::RunStarted {} => start_in_flight = false,
                    Step::RefuseStart(verdict) => {
                        start_in_flight = false;
                        assert!(models_of(verdict), "{at}");
                    }
                    Step::Type { field, .. }
                    | Step::LeaveField { field }
                    | Step::Choose { field, .. }
                    | Step::FieldShows { field, .. }
                    | Step::FieldSays { field, .. }
                    | Step::FieldFocused { field } => assert!(
                        field == REQUEST_FIELD
                            || declared.listed.inputs.iter().any(|i| &i.name == field),
                        "{at}"
                    ),
                    Step::PickModel { path, runner } => {
                        assert!(runner.as_deref().is_none_or(model), "{at}");
                        assert!(
                            path.is_none()
                                || declared
                                    .steps
                                    .iter()
                                    .any(|s| Some(&s.path) == path.as_ref()),
                            "{at}"
                        );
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
                        assert!(models_of(verdict), "{at}");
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

    /// A report says of a step both the model a request picks and the workflow's own, so a
    /// screen can offer the default back.
    #[test]
    fn a_report_says_the_pick_of_a_step_and_what_it_replaces() {
        let script = NewRunScript::load().expect("the New run script parses");
        let run = script.request(&Sent {
            workflow: "tidy".into(),
            runners: BTreeMap::from([(
                "tidy".to_string(),
                RunnerName::parse("builder").expect("a runner name"),
            )]),
            ..Sent::default()
        });
        let report = script.report(&run, PreflightMode::Readiness, Verdict::default());
        let [step] = report.execution.steps.as_slice() else {
            panic!("tidy has one step");
        };
        assert_eq!(step.runners, ["builder"]);
        assert_eq!(step.replaces, ["reviewer"]);
        assert!(report.ok());
    }
}
