//! Who runs a step, in the inspector of a workflow: the roles of the project the app is on, and
//! what each edit leaves in the draft.

use yunta_domain::config::{parse_config, ConfigScope};
use yunta_domain::settings::form;
use yunta_protocol::views::{ConfigGetResult, ConfigSourceView, WorkflowPlace, WorkflowSourceView};

use super::*;

const WORKFLOW: &str = "flow";

const SOURCE: &str = "version: 1
defaults:
  role: builder
nodes:
  change:
    kind: agent
    permissions: edit
    prompt: Change it
  look:
    kind: agent
    after: [change]
    prompt: Look at it
  sort:
    kind: agent
    role: sorter
    after: [look]
    prompt: Sort it
";

const PROJECT: &str = "version: 1
agent_profiles:
  builder: { provider: claude, model: opus }
  reviewer: { provider: codex, model: gpt-6.2-sol, effort: high }
  triage: { provider: claude, model: haiku }
";

/// The window on [`SOURCE`], in a project with the agent profiles of [`PROJECT`].
fn studio(cx: &mut TestAppContext) -> Desk {
    studio_with(cx, SOURCE, PROJECT.to_string())
}

fn studio_with(cx: &mut TestAppContext, source: &str, settings: String) -> Desk {
    let project = parse_config(&settings, ConfigScope::Project)
        .unwrap()
        .config;
    let workflow = WorkflowSourceView {
        name: WORKFLOW.to_string(),
        place: WorkflowPlace::Project,
        source: source.to_string(),
        revision: "rev-1".to_string(),
        inputs: Vec::new(),
        gates: BTreeMap::default(),
    };
    let mut daemon = ScriptDaemon::new(script());
    daemon.config = Some(Box::new(move |method, params| match method {
        Method::ConfigGet if params["scope"].is_null() => {
            Some(json!(ConfigGetResult::Resolved(Box::new(project.clone()))))
        }
        Method::ConfigGet => Some(json!(ConfigGetResult::Source(ConfigSourceView {
            scope: params["scope"].as_str()?.to_string(),
            source: settings.clone(),
            revision: Some("rev-1".to_string()),
        }))),
        Method::ConfigEdit => Some(json!(form(&settings, ConfigScope::Project, &[], None).ok()?)),
        Method::WorkflowGet => Some(json!(workflow)),
        _ => None,
    }));
    let mut desk = Desk::on(cx, daemon);
    desk.connection.update(&mut desk.cx, |connection, cx| {
        connection.open_workflow(WORKFLOW.to_string(), cx);
    });
    desk.settle();
    desk
}

impl Desk {
    /// Goes to the inspector of `step`.
    fn select(&mut self, step: &str) {
        self.store.update(&mut self.cx, |s, cx| {
            let editor = s.workflow_editors.get_mut(WORKFLOW);
            editor.expect("the workflow is open").selected_node = Some(step.to_string());
            cx.notify();
        });
        self.settle();
    }

    /// What the draft says of `step`, its prompt apart, or of the workflow for no step.
    fn says_in_yaml(&self, step: Option<&str>) -> Vec<String> {
        let source = self.store.read_with(&self.cx, |s, _| {
            s.workflow_editors[WORKFLOW].draft_source.clone()
        });
        let head = step.map_or_else(|| "defaults:".to_string(), |step| format!("  {step}:"));
        let depth = head.len() - head.trim_start().len();
        let lines = source.lines().skip_while(|line| *line != head).skip(1);
        let lines = lines.take_while(|line| line.len() - line.trim_start().len() > depth);
        let about = ["role", "independence"];
        let lines = lines.map(str::trim);
        lines
            .filter(|line| about.iter().any(|key| line.starts_with(key)))
            .map(ToString::to_string)
            .collect()
    }

    /// The rows of the open list, and the one picked.
    fn offers(&mut self) -> (Vec<String>, Option<String>) {
        let painted = self.painted().into_iter();
        let rows: Vec<_> = painted
            .filter(|at| at.role == "RadioButton" && at.id.starts_with("wf-pick-"))
            .collect();
        let picked = rows.iter().find(|row| row.on);
        let picked = picked.map(|row| row.label.clone());
        (rows.into_iter().map(|row| row.label).collect(), picked)
    }

    fn hint(&mut self) -> Option<String> {
        self.find("wf-role-hint").map(|at| at.says().to_string())
    }
}

fn hint(runs: &str) -> Option<String> {
    Some(format!(
        "In payments-api {runs}. Another project can use other models without touching \
         this workflow."
    ))
}

/// A step says the role in force and what it runs in this project, and its list offers the
/// roles of the project by the keys alone. Going back to the default of the workflow takes the
/// name out of the step.
///
/// Reached by: `crates/desktop/src/views/canvas/roles.rs`,
/// `crates/render/src/project_agent_profiles.rs`, `crates/domain/src/edit.rs`
#[gpui::test]
fn a_step_picks_among_the_roles_of_the_project(cx: &mut TestAppContext) {
    let mut desk = studio(cx);
    let control = desk.at("wf-default-role");
    assert_eq!(
        control.label,
        "Default role: builder, Opus 5.6 · High, Claude Code"
    );
    assert_eq!(desk.hint(), hint("it runs Opus 5.6"));

    desk.select("change");
    assert_eq!(
        desk.at("wf-role").label,
        "Role: builder, the workflow's default, Opus 5.6 · High, Claude Code"
    );
    assert!(
        desk.find("wf-add-reviewer").is_none(),
        "a step that writes has no reviewers"
    );
    desk.click("wf-role");
    let (rows, picked) = desk.offers();
    assert_eq!(
        rows,
        [
            "Workflow default",
            "builder, Latest Opus · High, Claude Code",
            "reviewer, GPT 6.2 Sol · High, Codex",
            "triage, Latest Haiku · Medium, Claude Code",
        ]
    );
    assert_eq!(picked.as_deref(), Some("Workflow default"));
    assert_eq!(desk.focused().id, "wf-pick-none");
    desk.press("down down enter");
    assert_eq!(desk.says_in_yaml(Some("change")), ["role: reviewer"]);
    let control = desk.focused();
    assert_eq!(control.label, "Role: reviewer, GPT 6.2 Sol · High, Codex");
    assert_eq!(desk.hint(), hint("it runs GPT 6.2 Sol"));
    desk.click("wf-role");
    desk.click("wf-pick-none");
    assert!(desk.says_in_yaml(Some("change")).is_empty());

    desk.store.update(&mut desk.cx, |s, cx| {
        s.workflow_editors.get_mut(WORKFLOW).unwrap().selected_node = None;
        cx.notify();
    });
    desk.settle();
    desk.click("wf-default-role");
    desk.click("wf-pick-triage");
    assert_eq!(desk.says_in_yaml(None), ["role: triage"]);
    assert_eq!(desk.hint(), hint("it runs Haiku 5.5"));
}

/// A step that only reads takes reviewers. Two of them are a list in place of the role, which
/// one undo takes back, and one of them is the role again.
///
/// Reached by: `crates/desktop/src/views/canvas/roles.rs`,
/// `crates/render/src/project_agent_profiles.rs`, `crates/domain/src/edit.rs`
#[gpui::test]
fn a_step_that_reads_takes_reviewers(cx: &mut TestAppContext) {
    let mut desk = studio(cx);
    desk.select("look");
    desk.click("wf-role");
    desk.click("wf-pick-triage");
    desk.click("wf-add-reviewer");
    desk.click("wf-pick-reviewer");
    let two = ["roles: [\"triage\", \"reviewer\"]"];
    assert_eq!(desk.says_in_yaml(Some("look")), two);
    assert_eq!(desk.hint(), hint("they run Haiku 5.5 and GPT 6.2 Sol"));
    let reviewers = [0, 1].map(|at| desk.at(&format!("wf-reviewer-{at}")).label);
    assert_eq!(
        reviewers,
        [
            "Reviewer: triage, Haiku 5.5 · Medium, Claude Code",
            "Reviewer: reviewer, GPT 6.2 Sol · High, Codex",
        ]
    );
    desk.store.update(&mut desk.cx, |s, cx| {
        s.workflow_editors.get_mut(WORKFLOW).unwrap().undo();
        cx.notify();
    });
    desk.settle();
    assert_eq!(desk.says_in_yaml(Some("look")), ["role: triage"]);

    desk.click("wf-add-reviewer");
    desk.click("wf-pick-reviewer");
    desk.click("wf-remove-reviewer-0");
    assert_eq!(desk.says_in_yaml(Some("look")), ["role: reviewer"]);
}

/// A role the project lacks stays in the step as it is written, marked, since the workflow can
/// be right for another project. The list goes to the agent profiles in Settings.
///
/// Reached by: `crates/desktop/src/views/canvas/roles.rs`,
/// `crates/render/src/project_agent_profiles.rs`
#[gpui::test]
fn a_role_the_project_lacks_stays_marked(cx: &mut TestAppContext) {
    let mut desk = studio(cx);
    desk.select("sort");
    assert_eq!(
        desk.at("wf-role").label,
        "Role: sorter. Not in this project"
    );
    assert_eq!(desk.hint(), None);
    desk.click("wf-role");
    let picked = desk.offers().1;
    assert_eq!(picked.as_deref(), Some("sorter. Not in this project"));
    desk.press("escape");
    assert_eq!(desk.focused().id, "wf-role", "Escape goes back");
    assert_eq!(desk.says_in_yaml(Some("sort")), ["role: sorter"]);
    desk.click("wf-role");
    desk.click("wf-open-settings");
    desk.at("agent-profiles-lead");
}

/// The picker shows what fills each role in this project and records the role in the workflow.
/// Reached by: `crates/desktop/src/views/canvas/roles.rs`, `crates/render/src/project_agent_profiles.rs`, `crates/domain/src/roles.rs`
#[gpui::test]
fn an_assignment_takes_priority_over_a_workflow_default(cx: &mut TestAppContext) {
    let source = SOURCE.replace("role: builder",
        "role: writer\n  roles:\n    writer: {cli: codex, model: gpt-6.2-sol}\n    looker: {cli: codex, model: gpt-6.2-sol}");
    let mut desk = studio_with(
        cx,
        &source,
        format!("{PROJECT}assignments:\n  writer: triage\n"),
    );
    assert!(desk.at("wf-default-role").label.contains("Haiku 5.5"));
    assert_eq!(
        desk.hint().as_deref(),
        Some("writer → triage, project assignment")
    );
    desk.click("wf-default-role");
    desk.click("wf-pick-looker");
    assert!(desk
        .says_in_yaml(None)
        .contains(&"role: looker".to_string()));
    assert_eq!(desk.hint().as_deref(), Some("looker, workflow default"));
}
