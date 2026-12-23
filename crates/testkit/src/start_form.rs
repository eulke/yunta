//! The start form's script: the workflows a start form offers and the cases every screen's
//! start form runs, read from `data/start_form_script.json`. The web suite reads that file from
//! disk; the Rust suites read it through [`StartFormScript::load`].
//!
//! A case is a list of steps in order: something a person does, an answer the daemon gives, or
//! something the screen must have sent or must show. Each suite has one driver that maps every
//! [`Step`] to its own helpers and runs every case on a fresh form. A step a driver cannot run is
//! that driver's failure, never a skip.
//!
//! The driver records the `run.preflight` and `run.start` requests the form sends, in order. A
//! `*_sent` step takes the oldest one not yet taken, and a case ends with none left, so every
//! request a case causes is one it states. A daemon step answers the newest request of its
//! method, except [`Step::LateReport`]. The driver answers every other request the form makes
//! from [`StartFormScript`]'s workflows, the way the daemon would, and no step mentions them.
//!
//! A step a person does is what the person does, whether or not the form takes it: while a
//! `run.start` is in flight the form holds still, and a case says so by doing the step and then
//! stating that nothing was sent and nothing shown changed.
//!
//! Not a fake daemon: nothing here judges a value. Each report a case gives is one the engine
//! gives for what the form sent, in the engine's own words.

use std::collections::BTreeMap;

use serde::Deserialize;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::PreflightMode;
use yunta_protocol::views::{
    PreflightIssue, PreflightReport, WorkflowInputView, WorkflowPlace, WorkflowSourceView,
    WorkflowSummaryView,
};

/// The field name a step uses for the request text, which is no declared input's name.
pub const REQUEST_FIELD: &str = "request";

/// The base commit every report the script gives names.
const BASE_SHA: &str = "abc1234";

/// The workflows a start form offers and the cases it runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartFormScript {
    /// In the order the form lists them; the first is the one a form opens on.
    pub workflows: Vec<ScriptWorkflow>,
    pub cases: Vec<ScriptCase>,
}

/// One workflow the form offers: what `workflow.list` and `workflow.get` say of it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptWorkflow {
    pub name: String,
    pub description: String,
    pub inputs: Vec<WorkflowInputView>,
}

/// One case: the rule it proves, in a sentence, and its steps.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptCase {
    pub name: String,
    pub rule: String,
    pub steps: Vec<Step>,
}

/// One step of a case. A `field` is a declared input's name, or [`REQUEST_FIELD`] for the
/// request text.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// The person opens the form, on `workflow`.
    Open { workflow: String },
    /// The person makes `field`'s text `text`, typing, and stays in the field.
    Type { field: String, text: String },
    /// The person leaves `field`, the field they typed into.
    Commit { field: String },
    /// The person picks `value` of the choice `field`, with one key or one click.
    Choose { field: String, value: String },
    /// The person asks to start the run, with the screen's start key or button.
    Start {},
    /// The person closes the form.
    Close {},
    /// The person opens the form again, on the workflow it last showed. A screen whose form is
    /// still open closes it first.
    Reopen {},
    /// The person switches the form to `workflow`.
    SwitchWorkflow { workflow: String },
    /// The daemon answers the newest `run.preflight` with a report in `mode` holding `issues`.
    Report {
        mode: PreflightMode,
        issues: Vec<PreflightIssue>,
    },
    /// The daemon answers, late, the `run.preflight` sent before the newest one, with a report in
    /// `mode` holding `issues`: an answer to a question the form no longer asks.
    LateReport {
        mode: PreflightMode,
        issues: Vec<PreflightIssue>,
    },
    /// The daemon refuses the newest `run.start` with `preflight_blocked`, its data a report in
    /// `launch` mode holding `issues`.
    RefuseStart { issues: Vec<PreflightIssue> },
    /// The daemon answers the newest `run.start` with the run it started.
    RunStarted {},
    /// The oldest request not yet taken is a `run.preflight` carrying these values.
    PreflightSent {
        workflow: String,
        mode: PreflightMode,
        request: Option<String>,
        inputs: BTreeMap<String, String>,
    },
    /// The oldest request not yet taken is a `run.start` carrying these values and asking for
    /// `return_after_commit`, the answer as soon as the run exists. Each driver checks that
    /// param where it takes a `run.start`, so a form that asks for the answer at the run's end
    /// fails every case that starts a run.
    StartSent {
        workflow: String,
        request: Option<String>,
        inputs: BTreeMap<String, String>,
    },
    /// Every request the form sent is taken.
    NothingSent {},
    /// `field` shows `text`: its text, its default while the person has not set it, the value
    /// chosen of a choice, or `""` for nothing.
    FieldShows { field: String, text: String },
    /// The words painted at `field`, or `None` when none are.
    FieldSays {
        field: String,
        words: Option<String>,
    },
    /// The form paints `words` where it paints the issues no field names.
    BlockerSays { words: String },
    /// The status the form paints: `PreflightReport::status` of its last report.
    Status { words: String },
    /// Whether the form offers to start the run.
    StartOffered { offered: bool },
    /// Whether the form offers to check the providers.
    OffersProviderCheck { offered: bool },
    /// The field the person is on.
    Focused { field: String },
    /// Whether the form is open.
    FormOpen { open: bool },
}

impl StartFormScript {
    /// The script every screen's start form runs.
    ///
    /// # Errors
    ///
    /// Returns the parse error when the file does not hold a script.
    pub fn load() -> Result<Self, serde_json::Error> {
        serde_json::from_str(include_str!("../data/start_form_script.json"))
    }

    #[must_use]
    pub fn workflow(&self, name: &str) -> Option<&ScriptWorkflow> {
        self.workflows.iter().find(|workflow| workflow.name == name)
    }

    /// What `workflow.list` answers.
    #[must_use]
    pub fn summaries(&self) -> Vec<WorkflowSummaryView> {
        self.workflows
            .iter()
            .map(|workflow| WorkflowSummaryView {
                has_agents: true,
                inputs: Vec::new(),
                name: workflow.name.clone(),
                place: WorkflowPlace::Project,
                description: workflow.description.clone(),
                node_count: 1,
            })
            .collect()
    }

    /// What `workflow.get` answers for `name`.
    #[must_use]
    pub fn source(&self, name: &str) -> Option<WorkflowSourceView> {
        let workflow = self.workflow(name)?;
        Some(WorkflowSourceView {
            name: workflow.name.clone(),
            place: WorkflowPlace::Project,
            source: "version: 1\n".to_string(),
            revision: format!("{}-revision", workflow.name),
            inputs: workflow.inputs.clone(),
            gates: BTreeMap::new(),
        })
    }

    /// The report the daemon answers a request for `workflow` with: `issues`, in `mode`, with
    /// the inputs the workflow declares.
    #[must_use]
    pub fn report(
        &self,
        workflow: &str,
        mode: PreflightMode,
        issues: Vec<PreflightIssue>,
    ) -> PreflightReport {
        PreflightReport {
            outline: Default::default(),
            execution: Default::default(),
            mode,
            target: None,
            workflow: workflow.to_string(),
            base_sha: BASE_SHA.to_string(),
            warnings: Vec::new(),
            issues,
            project_initialized: true,
            inputs: self
                .workflow(workflow)
                .map(|found| found.inputs.clone())
                .unwrap_or_default(),
        }
    }

    /// The error the daemon refuses a start of `workflow` with: `None` when `issues` is empty,
    /// since nothing then refuses it.
    #[must_use]
    pub fn refusal(&self, workflow: &str, issues: Vec<PreflightIssue>) -> Option<ProtocolError> {
        self.report(workflow, PreflightMode::Launch, issues)
            .refusal()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every case reads and names only workflows and fields the script declares, on the
    /// workflow the form is on: a switch asked for while a `run.start` is in flight moves
    /// nothing. A report step states no `ok`: the report is ok exactly when it has no issue, and
    /// a step with a field its kind does not have does not read.
    #[test]
    fn the_script_names_only_what_it_declares() {
        let script = StartFormScript::load().expect("the start form script parses");
        assert!(!script.cases.is_empty());
        for workflow in &script.workflows {
            assert!(
                !workflow
                    .inputs
                    .iter()
                    .any(|input| input.name == REQUEST_FIELD && !input.is_request),
                "`{REQUEST_FIELD}` names the request text, so no other input takes the name"
            );
        }
        let names: Vec<&str> = script.workflows.iter().map(|w| w.name.as_str()).collect();
        for case in &script.cases {
            let mut on = script.workflows.first().map(|w| w.name.as_str());
            let mut start_in_flight = false;
            for step in &case.steps {
                match step {
                    Step::Open { workflow } | Step::SwitchWorkflow { workflow } => {
                        assert!(
                            names.contains(&workflow.as_str()),
                            "{}: {workflow}",
                            case.name
                        );
                        if !start_in_flight {
                            on = Some(workflow.as_str());
                        }
                    }
                    Step::StartSent { .. } => start_in_flight = true,
                    Step::RefuseStart { .. } | Step::RunStarted {} => start_in_flight = false,
                    Step::Type { field, .. }
                    | Step::Commit { field }
                    | Step::Choose { field, .. }
                    | Step::FieldShows { field, .. }
                    | Step::FieldSays { field, .. }
                    | Step::Focused { field } => {
                        let declared = on
                            .and_then(|name| script.workflow(name))
                            .is_some_and(|w| w.inputs.iter().any(|i| &i.name == field));
                        assert!(
                            field == REQUEST_FIELD || declared,
                            "{}: `{field}` is not a field of {on:?}",
                            case.name
                        );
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
            r#"{"step": "report", "mode": "readiness", "ok": true, "issues": []}"#,
        ] {
            assert!(serde_json::from_str::<Step>(refused).is_err(), "{refused}");
        }
        let read: Step = serde_json::from_str(r#"{"step": "commit", "field": "ticket"}"#)
            .expect("a commit step reads");
        assert_eq!(
            read,
            Step::Commit {
                field: "ticket".into()
            }
        );
    }
}
