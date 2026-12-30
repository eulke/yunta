//! What the script every screen runs leaves out: the words of each pill at its limits, of each
//! notice and of the pickers, a run that follows another, the recent runs, and answers that
//! arrive out of step. The project, lists, agent profiles and workflows are the script's, changed where a
//! test says so.

use yunta_domain::config::LoadsPolicy;
use yunta_domain::event::RunFollows;
use yunta_domain::model::ExactModel;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::views::{LaunchIssueView, RouteStopKind, RunTargetView};
use yunta_testkit::model_picker::CaseLists;
use yunta_testkit::new_run::{NewRunScript, ScriptWorkflow, Verdict};

use super::*;

/// The model open on one workflow, with the last question it asked and the last start it sent.
struct Screen {
    script: NewRunScript,
    model: NewRun,
    asked: Option<(Question, RunRequest)>,
    start: Option<RunStartParams>,
    focus: Option<Focus>,
}

impl Screen {
    /// On the script's `workflow`, with no report yet.
    fn on(workflow: &str) -> Self {
        Self::changed(workflow, |_| {})
    }

    /// On the script's `workflow` with `change` made to it.
    fn changed(workflow: &str, change: impl FnOnce(&mut ScriptWorkflow)) -> Self {
        Self::with(workflow, |script| {
            let mut workflows = script.workflows.iter_mut();
            let offered = workflows.find(|offered| offered.listed.name == workflow);
            change(offered.expect("the script has the workflow"));
        })
    }

    /// On `workflow` with `change` made to the script.
    fn with(workflow: &str, change: impl FnOnce(&mut NewRunScript)) -> Self {
        let mut script = script();
        change(&mut script);
        let target = Target {
            project: Some(script.project.name.clone()),
            workspace: None,
        };
        let mut screen = Self::of(script, NewRun::new(target));
        screen.act(Action::PickWorkflow(workflow.to_string()));
        screen
    }

    /// `model`, open, with everything the script's daemon says but a report.
    fn of(script: NewRunScript, mut model: NewRun) -> Self {
        model.project_read(script.project.clone());
        model.runs_listed(&script.recent_runs);
        let listed = model.workflows_listed(script.summaries());
        let mut screen = Self {
            script,
            model,
            asked: None,
            start: None,
            focus: None,
        };
        screen.react(listed);
        screen.act(Action::Open);
        screen
    }

    fn act(&mut self, action: Action) {
        let reaction = self.model.act(action);
        self.react(reaction);
    }

    fn react(&mut self, reaction: Reaction) {
        self.focus = reaction.focus.or(self.focus.take());
        for call in reaction.send {
            match call {
                Call::Preflight { question, params } => self.asked = Some((question, params.run)),
                Call::Start(params) => self.start = Some(*params),
                Call::ListModels(params) => {
                    let lists = (self.script).listed(&CaseLists::default(), &BTreeMap::new());
                    let listed = self.model.models_listed(params.refresh, lists);
                    self.react(listed);
                }
                Call::ReadUsage(params) => {
                    let workflow = self.script.workflow(&params.workflow);
                    if let Some(usage) = workflow.and_then(|workflow| workflow.usage.clone()) {
                        self.model.usage_read(&params.workflow, usage);
                    }
                }
            }
        }
    }

    /// Answers the last question with `issues`, on a machine where no session starts on the
    /// providers `blocked`.
    fn report(&mut self, issues: Vec<PreflightIssue>, blocked: &[&str]) {
        self.answer(verdict(issues, blocked), |_| {});
    }

    /// Answers the last question with a report that finds nothing wrong, from the commit `base`.
    fn report_at(&mut self, base: &str) {
        self.answer(Verdict::default(), |report| {
            report.base_sha = Some(base.into())
        });
    }

    /// Answers the last question of a run that follows another one: whose change it would start
    /// from.
    fn says_it_includes(&mut self, includes: Option<RunId>) {
        let run = self.model.followed().expect("it follows a run").run.clone();
        self.answer(Verdict::default(), |report| {
            report.follows = Some(RunFollows { run, includes });
        });
    }

    /// Answers the last question with the report of a branch that names no commit.
    fn report_no_commit(&mut self) {
        let verdict = verdict(vec![issue(PreflightIssueKind::BaseRefInvalid)], &[]);
        self.answer(verdict, |report| report.base_sha = None);
    }

    /// Answers the last question with the report of `verdict`, as `change` leaves it.
    fn answer(&mut self, verdict: Verdict, change: impl FnOnce(&mut PreflightReport)) {
        let (question, run) = self.asked.as_ref().expect("a question was asked");
        let mut report = self.script.report(run, PreflightMode::Readiness, verdict);
        change(&mut report);
        let reaction = self.model.checked(*question, report);
        self.react(reaction);
    }

    fn write(&mut self, field: Field, text: &str) {
        self.act(Action::Type {
            field,
            text: text.to_string(),
        });
        self.act(Action::LeaveField);
    }

    fn choose(&mut self, input: &str, value: &str) {
        self.act(Action::Choose {
            input: input.to_string(),
            value: value.to_string(),
        });
    }

    fn models(&mut self, action: ModelsAction) {
        self.act(Action::Models(action));
    }

    /// Opens the model picker on the row that reads `row`, or on the only one there is.
    fn open_row(&mut self, row: Option<&str>) {
        self.models(ModelsAction::Open);
        if let Some(row) = row {
            let steps = self.step_models();
            let mut rows = steps.all.iter().chain(&steps.rows);
            let found = rows.find(|each| each.label == row).expect("the row");
            self.models(ModelsAction::Enter(found.sessions.clone()));
        }
    }

    /// Picks the model that reads `model` for `row`, and closes the picker.
    fn pick_model(&mut self, row: Option<&str>, model: &str) {
        self.open_row(row);
        let models = self.row_models().models;
        let mut rows = models.sections.iter().flat_map(|section| section.shown());
        let found = rows.find(|each| each.label == model).expect("the model");
        self.models(ModelsAction::Picker(PickerAction::Pick(
            found.picks.clone(),
        )));
        self.models(ModelsAction::Close);
    }

    fn step_models(&self) -> StepModels {
        match self.model.model_picker(self.script.now) {
            Some(ModelPicker::Steps(steps)) => *steps,
            other => panic!("the picker lists the steps: {other:?}"),
        }
    }

    fn row_models(&self) -> RowModels {
        match self.model.model_picker(self.script.now) {
            Some(ModelPicker::Models(row)) => *row,
            other => panic!("the picker lists models: {other:?}"),
        }
    }

    /// What the last question picks, as `step role: model effort`.
    fn picks(&self) -> Vec<String> {
        let read = |pick: &ModelPick| {
            let step = pick.step.as_ref().map(|step| format!("{step} "));
            let role = pick.role.as_ref().map(|role| format!("{role}"));
            let effort = pick.effort.as_ref().map(|effort| format!(" {effort}"));
            format!(
                "{}{}: {}{}",
                step.unwrap_or_default(),
                role.unwrap_or_default(),
                pick.model,
                effort.unwrap_or_default()
            )
        };
        self.asked().models.iter().map(read).collect()
    }

    fn decide(&mut self, gate: &str, answer: Option<&str>) {
        self.act(Action::Decide {
            gate: gate.to_string(),
            answer: answer.map(str::to_string),
        });
    }

    /// What the last question asked about.
    fn asked(&self) -> &RunRequest {
        &self.asked.as_ref().expect("a question was asked").1
    }

    fn pill(&self, kind: PillKind) -> Option<(String, PillState)> {
        let mut pills = self.model.pills().into_iter();
        let pill = pills.find(|pill| pill.kind == kind)?;
        Some((pill.label, pill.state))
    }

    /// Each sentence pair of the notice, and its ways out as they read.
    fn notice(&self) -> (Vec<(String, String)>, Vec<String>) {
        let notice = self.model.notice().expect("a notice shows");
        let says = notice.says.into_iter().map(|said| (said.lead, said.text));
        let ways_out = notice
            .ways_out
            .iter()
            .map(|way| way.label_in(&notice.ways_out));
        (says.collect(), ways_out.collect())
    }

    /// The rows of the model picker, as their steps, what they run with and why they cannot start.
    fn step_rows(&mut self) -> Vec<(String, String)> {
        self.models(ModelsAction::Open);
        let read = |row: StepRow| {
            let changed = if row.changed { ", changed" } else { "" };
            let stop = row.stop.map(|stop| format!(": {stop}"));
            let words = format!("{}{changed}{}", row.reads, stop.unwrap_or_default());
            (row.label, words)
        };
        let rows = self.step_models().rows.into_iter().map(read).collect();
        self.models(ModelsAction::Close);
        rows
    }
}

fn script() -> NewRunScript {
    NewRunScript::load().expect("the New run script parses")
}

fn verdict(issues: Vec<PreflightIssue>, blocked: &[&str]) -> Verdict {
    let not_found = |provider: &&str| {
        let issue = LaunchIssueView {
            code: "provider_binary_not_found".into(),
            message: "its program is not on `PATH`".into(),
            fix: "install it".into(),
        };
        (provider.to_string(), [(LoadsPolicy::Run, issue)].into())
    };
    Verdict {
        issues,
        cannot_launch: blocked.iter().map(not_found).collect(),
        ..Verdict::default()
    }
}

fn issue(kind: PreflightIssueKind) -> PreflightIssue {
    PreflightIssue {
        kind,
        message: "this is wrong".into(),
        fix: "do that".into(),
        remediation: None,
    }
}

fn no_gateway() -> PreflightIssue {
    issue(PreflightIssueKind::GatewayUnavailable {
        provider: "claude".into(),
    })
}

fn no_claude() -> PreflightIssue {
    issue(PreflightIssueKind::Provider {
        provider: "claude".into(),
        issue: "provider_binary_not_found".into(),
        binary: Some("claude".into()),
    })
}

fn input(name: &str) -> Field {
    Field::Input(name.to_string())
}

fn state(label: &str, state: PillState) -> Option<(String, PillState)> {
    Some((label.to_string(), state))
}

fn pair(lead: &str, text: &str) -> (String, String) {
    (lead.to_string(), text.to_string())
}

fn stopped_run() -> RunView {
    let runs = script().recent_runs;
    let mut asked = runs.into_iter().filter(|run| run.workflow == "tidy");
    RunView {
        status: RunStatus::Stopped,
        ..asked.next().expect("the script has a run of tidy")
    }
}

fn correction() -> Screen {
    let script = script();
    let target = Target {
        project: Some(script.project.name.clone()),
        workspace: None,
    };
    let model = NewRun::following(target, &stopped_run(), "one-correction".into());
    Screen::of(script, model)
}

// The pills.

/// A shared target does not merge two roles, and the key a workflow uses inside the
/// run never appears in a pick, a launch summary or a preflight.
/// Reached by: `crates/render/src/views.rs`, `crates/protocol/src/views.rs`
#[test]
fn a_model_pick_names_the_role_and_the_report_says_who_fills_it() {
    use yunta_domain::config::ConfigScope;
    use yunta_domain::roles::{RoleBinding, RoleSource};
    for (source, label) in [
        (RoleSource::Workflow, "builder, workflow default"),
        (
            RoleSource::Assignment(ConfigScope::Person),
            "builder → fixer, personal assignment",
        ),
    ] {
        let mut screen = Screen::on("deep");
        screen.answer(Verdict::default(), |report| {
            let plan = &mut report.execution;
            let builder = AgentName::parse("builder").unwrap();
            let mut key = AgentName::parse("fixer").unwrap();
            if source == RoleSource::Workflow {
                let mut own = plan
                    .agent_profiles
                    .iter()
                    .find(|agent_profile| agent_profile.name == builder)
                    .unwrap()
                    .clone();
                key = AgentName::parse("workflow-role-1").unwrap();
                own.name = key.clone();
                own.workflow_role = Some(builder.clone());
                plan.agent_profiles.push(own);
            }
            for seat in plan.steps.iter_mut().flat_map(|step| &mut step.seats) {
                if seat.agent_profile == builder {
                    seat.binding = Some(RoleBinding {
                        source,
                        role: builder.clone(),
                    });
                    seat.agent_profile = key.clone();
                }
            }
            for doc in [
                crate::views::render_launch_plan(report),
                crate::views::render_preflight(report),
            ] {
                let page = surco_markdown::page(&doc);
                assert!(page.contains(label), "{page}");
                assert!(!page.contains("workflow-role-1"), "{page}");
            }
        });
        let label = format!("plan, implement · {label}");
        screen.open_row(Some(&label));
        let models = screen.row_models();
        let mut offered = models
            .models
            .sections
            .iter()
            .flat_map(|section| section.shown());
        let tag = offered
            .find(|row| row.picked)
            .and_then(|row| row.tag.as_deref());
        assert_eq!(
            tag,
            Some(match source {
                RoleSource::Workflow => WORKFLOW_DEFAULT,
                RoleSource::Assignment(_) => "Assigned model",
            })
        );
        screen.models(ModelsAction::Close);
        screen.pick_model(Some(&label), "Sonnet 5.6");
        let asked = screen.asked();
        assert_eq!(asked.models.len(), 1);
        assert_eq!(asked.models[0].role.as_ref().unwrap().as_str(), "builder");
    }
}

/// Picking one model for two agent profiles keeps the owner of each row and its open picker.
///
/// Reached by: `crates/protocol/src/views.rs`
#[test]
fn picking_the_same_model_keeps_each_agent_profiles_identity() {
    let mut screen = Screen::with("deep", |script| {
        for agent_profile in &mut script.agent_profiles {
            agent_profile.icon = match agent_profile.name.as_str() {
                "builder" => Some(AgentProfileIcon::Helmet),
                "fixer" => Some(AgentProfileIcon::Owl),
                _ => None,
            };
        }
        script.agent_profiles.reverse();
    });
    screen.report(vec![], &[]);
    screen.pick_model(Some("All steps"), "Sonnet 5.6");
    screen.models(ModelsAction::Open);
    let steps = screen.step_models();
    let all = steps.all.expect("a choice for every step");
    assert_eq!((all.role, all.icon), (None, None));
    for (label, name, icon) in [
        ("plan, implement", "builder", AgentProfileIcon::Helmet),
        ("fix", "fixer", AgentProfileIcon::Owl),
    ] {
        let row = steps.rows.iter().find(|row| row.label == label).unwrap();
        assert_eq!(row.reads, "Sonnet 5.6 · Medium");
        assert_eq!(row.role.as_ref().map(AgentName::as_str), Some(name));
        assert_eq!(row.icon, Some(icon));
        screen.models(ModelsAction::Enter(row.sessions.clone()));
        let models = screen.row_models();
        assert_eq!(models.role, row.role);
        assert_eq!(models.icon, row.icon);
        screen.models(ModelsAction::Back);
    }
}

/// A provider that has not said which version a rule stands for leaves the words of the rule.
#[test]
fn a_model_whose_version_nobody_knows_reads_as_its_rule() {
    for (rule, effort, label) in [
        ("Latest Opus", Some("high"), "Latest Opus · High"),
        ("Latest Opus", None, "Latest Opus"),
        (
            "Claude Code default",
            Some("xhigh"),
            "Claude Code default · Extra high",
        ),
        ("Claude Code default", None, "Claude Code default"),
    ] {
        let mut screen = Screen::on("tidy");
        let mut agent_profiles = screen.script.agent_profiles.iter_mut();
        let reviewer =
            agent_profiles.find(|agent_profile| agent_profile.name.as_str() == "reviewer");
        let reviewer = reviewer.expect("the script has a reviewer");
        reviewer.rule = rule.into();
        reviewer.model = None;
        reviewer.effort = effort.map(str::to_string);
        screen.report(vec![], &[]);
        assert_eq!(
            screen.pill(PillKind::Model),
            state(label, PillState::Default)
        );
    }
}

/// A review changes nothing in the project, so its steps do not make its model the main one, nor
/// do they when they are more than the others.
#[test]
fn the_model_pill_names_the_model_of_most_steps_with_one_session() {
    let mut screen = Screen::changed("acme/build", |workflow| {
        let review = workflow.steps[2].clone();
        let implement = workflow.steps[1].clone();
        let step = |path: &str, like: &ExecutionStep| ExecutionStep {
            path: path.parse().expect("a path"),
            ..like.clone()
        };
        workflow.steps.extend([
            step("review-again", &review),
            step("review-more", &review),
            step("document", &implement),
        ]);
    });
    screen.report(vec![], &[]);
    let label = "GPT 6.2 Sol and 2 more";
    assert_eq!(
        screen.pill(PillKind::Model),
        state(label, PillState::Default)
    );
    screen.pick_model(Some("implement, document"), "Gemini 4 Neon");
    let label = "Gemini 4 Neon and 2 more";
    assert_eq!(
        screen.pill(PillKind::Model),
        state(label, PillState::Changed)
    );
}

#[test]
fn a_run_with_no_agent_has_no_model_pill_and_no_picker() {
    let mut screen = Screen::on("tidy");
    assert_eq!(screen.pill(PillKind::Model), None, "no report says yet");
    screen.act(Action::PickWorkflow("check".into()));
    screen.report(vec![], &[]);
    assert_eq!(screen.pill(PillKind::Model), None);
    screen.models(ModelsAction::Open);
    assert_eq!(screen.model.model_picker(screen.script.now), None);
}

#[test]
fn an_answer_names_itself_on_the_pill_only_under_24_characters() {
    for (answer, label) in [
        ("Ship pull request", "Ship: Ship pull request"),
        ("Ship pull requests", "1 decided"),
    ] {
        let named = format!("Ship: {answer}").chars().count();
        assert_eq!(named < 24, label != "1 decided", "{named} characters");
        let mut screen = Screen::changed("acme/build", |workflow| {
            workflow.outline.decisions[1].answers[0].label = answer.into();
        });
        screen.report(vec![], &[]);
        screen.decide("ship", Some("ship"));
        assert_eq!(
            screen.pill(PillKind::Decisions),
            state(label, PillState::Changed)
        );
    }
}

#[test]
fn a_workflow_with_no_early_decision_has_the_pill_only_to_stop_asking_at_every_gate() {
    let mut screen = Screen::on("check");
    screen.report(vec![], &[]);
    assert_eq!(screen.pill(PillKind::Decisions), None);
    screen.act(Action::AskAtEveryGate(true));
    assert_eq!(
        screen.pill(PillKind::Decisions),
        state("Asks at every gate", PillState::Changed)
    );
}

/// No report lists the gates of a called workflow, and an agent of its own may settle them unless
/// the run asks at every gate. The route folds that call with the steps that wait on the same one.
#[test]
fn a_run_that_calls_a_workflow_with_agents_can_be_asked_at_every_gate() {
    for folded in [false, true] {
        let mut screen = Screen::changed("release", |workflow| {
            if folded {
                let call = &mut workflow.outline.stops[1];
                call.kind = RouteStopKind::Undecided;
                call.label = "steps depend on notes".into();
            }
        });
        screen.report(vec![], &[]);
        assert_eq!(
            screen.pill(PillKind::Decisions),
            state("Asks when needed", PillState::Default),
            "folded: {folded}"
        );
    }
    let mut screen = Screen::on("tidy");
    let too_long_to_list = Verdict {
        truncated: true,
        ..Verdict::default()
    };
    screen.answer(too_long_to_list, |_| {});
    let asks = state("Asks when needed", PillState::Default);
    assert_eq!(screen.pill(PillKind::Decisions), asks, "the rest may call");
}

#[test]
fn the_options_pill_counts_what_is_off_and_what_changed() {
    let mut screen = Screen::changed("tidy", |workflow| {
        let mut dry = workflow.listed.inputs[2].clone();
        dry.name = "careful".into();
        workflow.listed.inputs.push(dry);
    });
    screen.report(vec![], &[]);
    let options = |screen: &Screen| screen.pill(PillKind::Options);
    let changed = |label| state(label, PillState::Changed);
    assert_eq!(options(&screen), state("Options", PillState::Default));
    screen.choose("dry", "false");
    assert_eq!(options(&screen), changed("1 option off"));
    screen.choose("careful", "false");
    assert_eq!(options(&screen), changed("2 options off"));
    screen.write(input("scope"), "docs");
    assert_eq!(options(&screen), changed("3 options changed"));
}

#[test]
fn a_boolean_option_turned_on_is_changed_and_not_off() {
    let mut screen = Screen::changed("tidy", |workflow| {
        workflow.listed.inputs[2].default = None;
    });
    screen.report(vec![], &[]);
    screen.choose("dry", "true");
    assert_eq!(
        screen.pill(PillKind::Options),
        state("1 option changed", PillState::Changed)
    );
}

// The notice.

#[test]
fn agent_settings_name_the_layer_only_when_both_layers_can_help() {
    let missing = |scope: &str| {
        let mut missing = issue(PreflightIssueKind::MissingAgentProfiles {
            agent_profiles: vec!["builder".into()],
        });
        missing.remediation = Some(RemediationAction::EditExecution {
            scope: scope.into(),
        });
        missing
    };
    let mut screen = Screen::on("tidy");
    screen.report(vec![missing("organization"), missing("person")], &[]);
    assert_eq!(screen.notice().1, ["Open agent settings"]);
    let mut screen = Screen::on("tidy");
    screen.report(vec![missing("project"), missing("person")], &[]);
    assert_eq!(
        screen.notice().1,
        [
            "Open project agent settings",
            "Open personal agent settings"
        ]
    );
}

#[test]
fn a_binding_error_without_a_preflight_report_opens_agent_settings_and_keeps_the_start() {
    let mut screen = Screen::on("check");
    screen.report(vec![], &[]);
    screen.act(Action::Start);
    let first = screen.start.take();
    let error = ProtocolError::invalid("agent_profile_binding", "The role needs an agent profile.");
    let failed = screen.model.start_failed(error);
    screen.react(failed);
    assert_eq!(screen.notice().1, ["Open agent settings", "Try again"]);
    assert_eq!(
        screen.focus,
        Some(Focus::WayOut(WayOut::Elsewhere(
            RemediationAction::EditExecution {
                scope: "project".into()
            }
        )))
    );
    screen.act(Action::Take(Remedy::TryAgain));
    assert_eq!(screen.start, first);
}

/// Every kind of issue that names no field says the engine's words as sentences and offers the
/// place its remediation names, when a screen can take the person there.
#[test]
fn an_issue_with_no_remedy_here_says_the_engines_words_and_where_to_settle_it() {
    use PreflightIssueKind as Kind;
    use RemediationAction as Place;
    let config = |scope: &str| {
        let kind = Kind::ConfigInvalid {
            scope: scope.into(),
            path: "config.yaml".into(),
            line: None,
            column: None,
        };
        (
            kind,
            Some(Place::EditConfig {
                scope: scope.into(),
            }),
        )
    };
    let studio = || {
        Some(Place::InspectWorkflow {
            workflow: "tidy".into(),
        })
    };
    let agent_profiles = || Kind::MissingAgentProfiles {
        agent_profiles: vec!["fixer".into()],
    };
    let cap = Kind::ParallelRunsCap {
        active: 4,
        limit: 4,
    };
    for ((kind, remediation), way_out) in [
        (
            (Kind::ProjectNotInitialized, Some(Place::InitProject)),
            Some("Initialize project config"),
        ),
        (config("project"), Some("Open Project Settings")),
        (config("person"), Some("Open Person Settings")),
        (config("organization"), None),
        (
            (agent_profiles(), Some(Place::CheckProviders)),
            Some("Open Providers"),
        ),
        (
            (agent_profiles(), Some(Place::RunMigrate)),
            Some("Open Migration panel"),
        ),
        (
            (
                Kind::MissingCommands {
                    commands: vec!["test".into()],
                },
                None,
            ),
            None,
        ),
        (
            (
                Kind::WorkflowNotFound {
                    workflow: "tidy".into(),
                },
                studio(),
            ),
            Some("Open Workflow Studio"),
        ),
        (
            (
                Kind::WorkflowInvalid {
                    rule: "cycle".into(),
                },
                studio(),
            ),
            Some("Open Workflow Studio"),
        ),
        ((cap, None), None),
        ((Kind::BaseRefInvalid, None), None),
    ] {
        let mut screen = Screen::on("tidy");
        let said = format!("{kind:?}");
        let issue = PreflightIssue {
            remediation,
            ..issue(kind)
        };
        screen.report(vec![issue], &[]);
        let (says, ways_out) = screen.notice();
        assert_eq!(says, [pair("This is wrong.", "Do that.")], "{said}");
        assert_eq!(ways_out, Vec::from_iter(way_out), "{said}");
    }
}

/// The engine opens some sentences with a name of the code, whose case is part of the name.
#[test]
fn a_sentence_keeps_the_case_of_the_name_it_opens_with() {
    for (message, said) in [
        ("parallel_runs cap reached", "parallel_runs cap reached."),
        ("commands.test is missing", "commands.test is missing."),
        ("workflow: not a name", "Workflow: not a name."),
    ] {
        let mut screen = Screen::on("tidy");
        let mut cap = issue(PreflightIssueKind::BaseRefInvalid);
        cap.message = message.into();
        screen.report(vec![cap], &[]);
        assert_eq!(screen.notice().0, [pair(said, "Do that.")]);
    }
}

#[test]
fn a_provider_that_did_not_run_says_why_in_the_engines_words() {
    let mut screen = Screen::on("tidy");
    let signed_out = issue(PreflightIssueKind::Provider {
        provider: "claude".into(),
        issue: "provider_not_signed_in".into(),
        binary: None,
    });
    screen.report(vec![signed_out], &["claude"]);
    let (says, ways_out) = screen.notice();
    assert_eq!(
        says,
        [pair(
            "Claude Code is not available here.",
            "This is wrong. Do that."
        )]
    );
    assert_eq!(ways_out, ["Use GPT 6.2 Sol", "Check again"]);
}

/// A gateway that does not answer stops the models behind it alone, as a program that is not
/// installed does.
#[test]
fn a_gateway_that_does_not_answer_offers_another_model_and_to_check_again() {
    let mut screen = Screen::on("tidy");
    screen.report(vec![no_gateway()], &["claude"]);
    let (says, ways_out) = screen.notice();
    assert_eq!(says, [pair("This is wrong.", "Do that.")]);
    assert_eq!(ways_out, ["Use GPT 6.2 Sol", "Check again"]);
}

/// Nothing is offered that a pick would not settle: no provider launches, or what stops a step is
/// a fallback of its agent profile.
#[test]
fn no_other_model_is_offered_when_none_starts_the_run() {
    let alone = pair(
        "Claude Code is not available here.",
        "`claude` is not on PATH. Install it.",
    );
    let mut none_launches = Screen::on("tidy");
    let all = ["claude", "codex", "antigravity"];
    none_launches.report(vec![no_claude()], &all);
    let mut by_fallback = Screen::on("acme/build");
    by_fallback.report(vec![no_claude()], &["claude"]);
    for screen in [none_launches, by_fallback] {
        let (says, ways_out) = screen.notice();
        assert_eq!(says, std::slice::from_ref(&alone));
        assert_eq!(ways_out, ["Check again"]);
        let pill = screen.pill(PillKind::Model).expect("a model pill");
        assert_eq!(pill.1, PillState::Problem);
    }
}

/// The first agent profile of the project that launches gives its model. When none does, the first
/// provider that can gives its default, or the next one the organization allows.
#[test]
fn the_model_offered_is_the_one_of_an_agent_profile_else_the_first_of_a_provider() {
    for (agent_profiles, refused, offered) in [
        (vec!["fixer", "reviewer", "builder"], "", "Use GPT 6.2 Sol"),
        (vec!["reviewer"], "", "Use GPT 6.3 Astra"),
        (vec!["reviewer"], "gpt-6.3-astra", "Use GPT 6.2 Sol"),
    ] {
        let mut screen = Screen::with("tidy", |script| {
            let declared = |name: &AgentName| agent_profiles.contains(&name.as_str());
            script
                .agent_profiles
                .retain(|agent_profile| declared(&agent_profile.name));
            script.lists[1].refused = vec![refused.into()];
        });
        screen.report(vec![no_claude()], &["claude"]);
        assert_eq!(screen.notice().1, [offered, "Check again"]);
    }
}

#[test]
fn choices_the_daemon_refuses_are_cleared_at_once_and_the_options_stay() {
    let mut screen = Screen::on("tidy");
    screen.report(vec![], &[]);
    screen.write(input("scope"), "docs");
    screen.pick_model(None, "GPT 6.2 Sol");
    screen.act(Action::AskAtEveryGate(true));
    let rule = "unknown_gate".to_string();
    screen.report(
        vec![issue(PreflightIssueKind::OverrideInvalid { rule })],
        &[],
    );
    let (says, ways_out) = screen.notice();
    assert_eq!(says, [pair("This is wrong.", "Do that.")]);
    assert_eq!(ways_out, ["Clear models and decisions"]);
    screen.act(Action::Take(Remedy::ClearModelsAndDecisions));
    let asked = screen.asked();
    assert!(asked.models.is_empty() && !asked.ask_always);
    assert_eq!(asked.inputs["scope"], "docs");
    assert_eq!(screen.model.notice(), None);
}

/// Reviewers the configuration gives one model are wrong before a person picks any. What the
/// person writes in a field stays when the models are cleared, so it gives nothing to clear.
#[test]
fn nothing_is_offered_to_clear_while_a_person_chose_nothing() {
    let mut screen = Screen::on("tidy");
    screen.write(input("scope"), "docs");
    let rule = "reviewers_share_model".to_string();
    screen.report(
        vec![issue(PreflightIssueKind::OverrideInvalid { rule })],
        &[],
    );
    assert_eq!(
        screen.notice(),
        (vec![pair("This is wrong.", "Do that.")], vec![])
    );
}

#[test]
fn several_issues_are_all_said_in_order_with_each_way_out_once() {
    let mut screen = Screen::on("ship");
    let base = issue(PreflightIssueKind::BaseRefInvalid);
    let missing = issue(PreflightIssueKind::InputMissing {
        input: "ticket".into(),
    });
    let codex = issue(PreflightIssueKind::Provider {
        provider: "codex".into(),
        issue: "provider_binary_not_found".into(),
        binary: Some("codex".into()),
    });
    screen.report(vec![base, missing, codex, no_claude()], &["codex"]);
    let (says, ways_out) = screen.notice();
    let leads: Vec<&str> = says.iter().map(|(lead, _)| lead.as_str()).collect();
    assert_eq!(
        leads,
        [
            "This is wrong.",
            "Codex is not available here.",
            "Claude Code is not available here."
        ]
    );
    assert_eq!(ways_out, ["Use Opus 5.6", "Check again"]);
    let ticket = &screen.model.fields()[0];
    assert_eq!(ticket.words.as_deref(), Some("Fill in ticket to start."));
}

#[test]
fn the_words_about_a_branch_go_when_another_is_picked() {
    let mut screen = Screen::on("tidy");
    screen.report(vec![issue(PreflightIssueKind::BaseRefInvalid)], &[]);
    assert!(screen.model.notice().is_some());
    screen.act(Action::StartFrom("release/2.4".into()));
    assert_eq!(screen.model.notice(), None);
}

/// An error that is no refusal says nothing of the request, so the way out is to send it again;
/// once the person changes the request the words are about something else.
#[test]
fn a_start_that_failed_says_so_and_can_be_sent_again() {
    let mut screen = Screen::on("check");
    screen.report(vec![], &[]);
    screen.act(Action::Start);
    let first = screen.start.take();
    let error = ProtocolError::internal("the daemon lost its store; start it again");
    let failed = screen.model.start_failed(error.clone());
    screen.react(failed);
    let (says, ways_out) = screen.notice();
    assert_eq!(
        says,
        [pair(
            "The daemon lost its store; start it again.",
            "Inspect daemon logs or run `yunta doctor`."
        )]
    );
    assert_eq!(ways_out, ["Try again"]);
    let try_again = WayOut::Here(Remedy::TryAgain);
    assert_eq!(screen.focus, Some(Focus::WayOut(try_again)));
    screen.act(Action::Take(Remedy::TryAgain));
    assert_eq!(screen.start, first, "the same start goes out");
    assert_eq!(screen.model.notice(), None);
    let _ = screen.model.start_failed(error);
    screen.act(Action::IncludeUncommitted(true));
    assert_eq!(screen.model.notice(), None);
}

/// What failed the start may be over: checking again asks, and the old words go.
#[test]
fn checking_again_drops_what_the_last_start_failed_with() {
    let mut screen = Screen::on("check");
    screen.act(Action::Start);
    let maintenance = ProtocolError::internal("the daemon is in maintenance");
    let _ = screen.model.start_failed(maintenance);
    assert!(screen.model.notice().is_some());
    screen.act(Action::Take(Remedy::CheckAgain));
    assert_eq!(screen.model.notice(), None);
}

#[test]
fn a_project_with_no_workflow_says_so_and_sends_nothing() {
    let mut script = script();
    script.workflows.clear();
    let mut screen = Screen::of(script, NewRun::new(Target::default()));
    screen.act(Action::Start);
    assert!(screen.asked.is_none() && screen.start.is_none());
    let (says, ways_out) = screen.notice();
    assert_eq!(
        says,
        [pair(
            "No workflows are available in this repository yet.",
            ""
        )]
    );
    assert_eq!(ways_out, ["Open Workflow Studio"]);
    assert!(matches!(screen.focus, Some(Focus::WayOut(_))));
}

/// A check names a workflow, so where there is none only the project can say nobody set it up.
#[test]
fn a_project_with_no_workflow_and_no_configuration_offers_to_set_it_up() {
    let mut script = script();
    script.workflows.clear();
    script.project.has_config = false;
    let mut screen = Screen::of(script, NewRun::new(Target::default()));
    screen.act(Action::Start);
    assert!(screen.asked.is_none() && screen.start.is_none());
    let (says, ways_out) = screen.notice();
    assert_eq!(
        says,
        [pair(
            "Repository is not initialized",
            "(missing `.yunta/config.yaml` and no starter workflows installed)."
        )]
    );
    assert_eq!(ways_out, ["Initialize project config"]);
    assert!(matches!(screen.focus, Some(Focus::WayOut(_))));
}

// The box.

#[test]
fn a_declared_input_shows_the_control_its_kind_takes() {
    let mut screen = Screen::changed("ship", |workflow| {
        workflow.listed.inputs[3].required = true;
        workflow.listed.inputs[3].default = None;
    });
    screen.report(vec![], &[]);
    let read = |views: Vec<FieldView>| -> Vec<(String, Option<String>, Control)> {
        let read = |view: FieldView| (view.label, view.description, view.control);
        views.into_iter().map(read).collect()
    };
    let named = |name: &str| (name.to_string(), None::<String>);
    let with = |(label, description), control| (label, description, control);
    assert_eq!(
        read(screen.model.fields()),
        [
            (
                "ticket".to_string(),
                Some("The ticket the change answers".to_string()),
                Control::ShortText
            ),
            with(
                named("confirm"),
                Control::Choice(vec![
                    Choice::of("", "Select…"),
                    Choice::of("true", "Yes"),
                    Choice::of("false", "No"),
                ])
            ),
            with(
                named("speed"),
                Control::Choice(vec![
                    Choice::of("", "Select…"),
                    Choice::of("slow", "slow"),
                    Choice::of("fast", "fast"),
                ])
            ),
        ]
    );
    assert_eq!(
        read(screen.model.options()),
        [
            with(named("branch"), Control::ShortText),
            with(named("count"), Control::ShortText),
            with(named("plan"), Control::LongText),
        ]
    );
    screen.act(Action::PickWorkflow("tidy".into()));
    let [_, dry] = screen.model.options().try_into().expect("two options");
    assert_eq!(dry.label, "Only say what would change");
    assert_eq!((dry.description, dry.control), (None, Control::Checkbox));
}

/// Choosing none is choosing the default, so a choice offers it only where there is no default.
#[test]
fn a_choice_with_a_default_offers_no_way_to_choose_none() {
    for default in [None, Some("slow".to_string())] {
        let mut screen = Screen::changed("ship", |workflow| {
            workflow.listed.inputs[3].default.clone_from(&default);
        });
        screen.report(vec![], &[]);
        let options = screen.model.options();
        let speed = options.iter().find(|option| option.input == "speed");
        let Some(Control::Choice(choices)) = speed.map(|speed| &speed.control) else {
            panic!("speed is a choice the workflow can do without: {options:?}");
        };
        let offers_none = choices.iter().any(|choice| choice.value.is_empty());
        assert_eq!(offers_none, default.is_none());
    }
}

#[test]
fn an_enum_that_needs_a_value_is_chosen_and_not_filled_in() {
    let mut screen = Screen::changed("ship", |workflow| {
        let mut speed = workflow.listed.inputs[3].clone();
        speed.required = true;
        speed.default = None;
        workflow.listed.inputs = vec![speed];
    });
    screen.act(Action::Start);
    let words = screen.model.fields()[0].words.clone();
    assert_eq!(words.as_deref(), Some("Choose speed to start."));
}

/// The role of the text follows the workflow: what it asks for, else a note where agents read
/// one, else the run's name.
#[test]
fn the_text_says_what_the_workflow_uses_it_for() {
    let shown = |screen: &Screen| match screen.model.text_box() {
        BoxText::Shown(text) => (text.label, text.placeholder),
        BoxText::Offered(words) => (words, String::new()),
    };
    let mut screen = Screen::on("tidy");
    assert_eq!(shown(&screen), ("Request", "What to tidy".to_string()));
    for (workflow, offer, label, placeholder) in [
        (
            "ship",
            "Add a note for the agents",
            "Note for the agents",
            "Anything they should know",
        ),
        (
            "check",
            "Name this run",
            "Run name",
            "How it appears in your runs",
        ),
    ] {
        screen.act(Action::PickWorkflow(workflow.into()));
        assert_eq!(shown(&screen), (offer, String::new()), "before a report");
        screen.report(vec![], &[]);
        assert_eq!(shown(&screen), (offer, String::new()));
        screen.act(Action::OpenText);
        assert_eq!(shown(&screen), (label, placeholder.to_string()));
        assert_eq!(screen.focus, Some(Focus::Field(Field::Text)));
    }
    let undescribed = Screen::changed("tidy", |workflow| {
        workflow.listed.inputs[0].description = None;
    });
    assert_eq!(
        shown(&undescribed).1,
        "Describe the change or issue for this run…"
    );
}

#[test]
fn a_workflow_that_asks_for_a_field_goes_to_it_and_says_nothing_of_needing_nothing() {
    let screen = Screen::on("ship");
    assert_eq!(screen.focus, Some(Focus::Field(input("ticket"))));
    assert_eq!(screen.model.needs_nothing(), None);
}

// The pickers.

#[test]
fn the_workflow_picker_groups_what_a_search_finds() {
    let mut screen = Screen::on("tidy");
    let mut listed = screen.script.summaries();
    listed[3].place = WorkflowPlace::Person;
    let _ = screen.model.workflows_listed(listed);
    let read = |search: &str| -> Vec<(&str, Vec<String>)> {
        let line = |row: WorkflowRow| {
            let picked = if row.picked { ", picked" } else { "" };
            format!("{}: {}{picked}", row.name, row.shape)
        };
        let groups = screen.model.workflow_picker(search).into_iter();
        groups
            .map(|at| (at.heading, at.rows.into_iter().map(line).collect()))
            .collect()
    };
    let [build, ship, tidy, check, release, deep, twins] = [
        "acme/build: 9 steps",
        "ship: 2 steps · 2 fields",
        "tidy: 1 step, picked",
        "check: 2 steps · no request",
        "release: 2 steps · no request",
        "deep: 4 steps · no request",
        "twins: 2 steps · no request",
    ]
    .map(str::to_string);
    let installed = ("Installed", vec![build]);
    let yours = ("Yours", vec![check]);
    let all = [
        installed.clone(),
        (
            "This project",
            vec![ship.clone(), tidy, release, deep.clone(), twins.clone()],
        ),
        yours.clone(),
    ];
    assert_eq!(read(""), all);
    let changes = vec![ship, deep, twins];
    assert_eq!(read(" CHANGE "), [installed, ("This project", changes)]);
    assert_eq!(read("Accept it"), [yours]);
    assert_eq!(read("nothing like it"), []);
}

/// Enter takes the first row, so a person who types the name of a workflow gets that one,
/// whatever the names and the descriptions before it hold.
#[test]
fn a_search_puts_the_closest_workflow_first() {
    let mut screen = Screen::on("tidy");
    let listed = screen.script.summaries().remove(0);
    let listed = [
        ("acme/release", "Cut a release of the pack"),
        ("acme/release-notes", "Write the notes"),
        ("acme/ship", "Tag a release"),
        ("announce", "Publish the notes of a release"),
        ("prerelease", "Cut a candidate"),
        ("release", "Publish a version"),
    ]
    .map(|(name, description)| WorkflowSummaryView {
        name: name.into(),
        description: description.into(),
        ..listed.clone()
    });
    let _ = screen.model.workflows_listed(listed.into());
    let found = |search: &str| -> Vec<String> {
        let groups = screen.model.workflow_picker(search).into_iter();
        groups.flat_map(|at| at.rows).map(|row| row.name).collect()
    };
    let by_closeness = [
        "release",
        "prerelease",
        "announce",
        "acme/release",
        "acme/release-notes",
        "acme/ship",
    ];
    assert_eq!(found("release"), by_closeness);
    assert_eq!(found("Ship"), ["acme/ship"]);
    assert_eq!(found("acme/release")[0], "acme/release");
    assert_eq!(found("rel")[0], "acme/release", "both names open so");
}

#[test]
fn a_workflow_not_offered_is_not_picked() {
    let mut screen = Screen::on("tidy");
    screen.act(Action::PickWorkflow("retired".into()));
    assert_eq!(screen.model.workflow(), Some("tidy"));
}

#[test]
fn a_step_that_cannot_start_says_why_in_a_few_words() {
    for (code, words) in [
        ("provider_binary_not_found", "Not installed"),
        ("provider_login_missing", "Not signed in"),
        ("policy_provider_denied", "Not allowed by your organization"),
        ("fallback_cannot_launch", "Fallback not available"),
        ("person_loads_from_remote", "Its program is not on `PATH`."),
    ] {
        let mut screen = Screen::on("acme/build");
        let mut verdict = verdict(vec![], &["codex"]);
        let stops = verdict.cannot_launch.values_mut();
        let mut issues = stops.flat_map(BTreeMap::values_mut);
        issues.next().expect("one provider").code = code.into();
        screen.answer(verdict, |_| {});
        let stopped = format!("GPT 6.2 Sol · Medium: {words}");
        assert_eq!(screen.step_rows()[1], pair("implement", &stopped));
    }
}

/// A picked model takes the place of the agent profile's and leaves its fallbacks, which the daemon
/// still has to launch.
#[test]
fn a_model_picked_for_a_step_does_not_settle_its_fallback() {
    let mut screen = Screen::on("deep");
    let no_codex = verdict(vec![], &["codex"]);
    screen.answer(no_codex.clone(), |_| {});
    screen.pick_model(Some("plan, implement"), "Sonnet 5.6");
    screen.pick_model(Some("fix"), "Sonnet 5.6");
    screen.answer(no_codex, |_| {});
    let rows = screen.step_rows();
    let sonnet = "Sonnet 5.6 · Medium, changed";
    assert_eq!(rows[0], pair("plan, implement", sonnet));
    let stopped = format!("{sonnet}: Fallback not available");
    assert_eq!(rows[1], pair("fix", &stopped));
}

/// An agent profile can be the first reviewer of one step and the second of another.
#[test]
fn a_row_says_which_reviewer_it_is_in_each_step() {
    let mut screen = Screen::changed("acme/build", |workflow| {
        let mut again = workflow.steps[2].clone();
        again.path = "review-again".parse().expect("a path");
        again.seats.reverse();
        workflow.steps.push(again);
    });
    screen.report(vec![], &[]);
    let rows = screen.step_rows();
    let labels: Vec<&str> = rows.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "plan, review, review-again (second reviewer)",
            "implement",
            "review (second reviewer), review-again",
        ]
    );
}

#[test]
fn reviewers_that_must_differ_in_provider_say_so() {
    let mut screen = Screen::changed("deep", |workflow| {
        workflow.steps[3].distinct = Some(Distinct::Provider);
        let mut again = workflow.steps[3].clone();
        again.path = "audit-again".parse().expect("a path");
        workflow.steps.push(again);
    });
    screen.report(vec![], &[]);
    screen.models(ModelsAction::Open);
    assert_eq!(
        screen.step_models().keep.as_deref(),
        Some(
            "audit and audit-again keep their own models: their reviewers must not share a provider."
        )
    );
    screen.open_row(Some("audit, audit-again, second reviewer"));
    let sections = screen.row_models().models.sections;
    let claude = sections[0].rows.iter();
    let reasons: Vec<_> = claude.filter_map(|row| row.forbidden.as_deref()).collect();
    let uses = "reviewer runs on Claude Code, and this step asks for different providers";
    assert_eq!(reasons, [uses; 3]);
    assert!(sections[1].rows.iter().all(|row| row.forbidden.is_none()));
}

/// A model for all steps reaches the work of an agent profile that also reviews beside others that must
/// differ, so that review has a row of its own. A pick for the rest leaves it as it was.
#[test]
fn an_agent_profile_that_works_and_reviews_has_a_row_for_the_review() {
    let mut screen = Screen::changed("deep", |workflow| {
        workflow.steps[3].seats[0].agent_profile = "builder".parse().expect("an agent profile");
        workflow.steps[3].seats[0].role = "builder".parse().expect("a role");
    });
    screen.report(vec![], &[]);
    screen.pick_model(Some("All steps"), "Sonnet 5.6");
    let sonnet = "Sonnet 5.6 · Medium, changed";
    assert_eq!(
        screen.step_rows(),
        [
            pair("plan, implement", sonnet),
            pair("audit", "GPT 6.2 Sol · Medium"),
            pair("fix", sonnet),
            pair("audit, second reviewer", "Antigravity default"),
        ]
    );
    assert_eq!(screen.picks(), [": claude-sonnet-5-6"]);

    screen.pick_model(Some("fix"), "Haiku 5.5");
    let apart = [
        "plan builder: claude-sonnet-5-6",
        "implement builder: claude-sonnet-5-6",
        "fixer: claude-haiku-5-5",
    ];
    assert_eq!(screen.picks(), apart);
    screen.pick_model(Some("audit"), "Opus 5.6");
    assert_eq!(
        screen.picks(),
        [
            "builder: claude-sonnet-5-6",
            "fixer: claude-haiku-5-5",
            "audit builder: claude-opus-5-6",
        ]
    );
}

/// What a person set for a workflow goes out with the first question about it, before a report
/// says which steps it has.
#[test]
fn the_models_of_a_workflow_come_back_with_it() {
    let mut screen = Screen::on("acme/build");
    screen.report(vec![], &[]);
    screen.pick_model(Some("plan, review"), "Sonnet 5.6");
    let picked = ["reviewer: claude-sonnet-5-6"];
    assert_eq!(screen.picks(), picked);
    screen.act(Action::PickWorkflow("tidy".into()));
    assert!(screen.picks().is_empty(), "tidy has none of its own");
    screen.act(Action::PickWorkflow("acme/build".into()));
    assert_eq!(screen.picks(), picked);
}

/// Each session is named by itself where a pick for the agent profile would reach the reviewer in
/// another row.
#[test]
fn a_pick_leaves_the_second_reviewer_of_a_step_apart_as_it_was() {
    let mut screen = Screen::changed("twins", |workflow| {
        let mut tidy = workflow.steps[0].clone();
        tidy.path = "tidy".parse().expect("a path");
        tidy.seats[0].agent_profile = "reviewer".parse().expect("an agent profile");
        tidy.seats[0].role = "reviewer".parse().expect("a role");
        workflow.steps.push(tidy);
    });
    screen.report(vec![], &[]);
    screen.pick_model(Some("review, tidy"), "Sonnet 5.6");
    assert_eq!(
        screen.picks(),
        [
            "review review-1: claude-sonnet-5-6",
            "tidy reviewer: claude-sonnet-5-6"
        ]
    );
    screen.pick_model(Some("review, second reviewer"), "Haiku 5.5");
    assert_eq!(
        screen.picks(),
        [
            "reviewer: claude-sonnet-5-6",
            "review review-2: claude-haiku-5-5"
        ]
    );
}

/// What takes over is the first of the list, an agent profile or a model, on another account that has
/// quota.
#[test]
fn a_spent_quota_names_the_fallback_that_still_has_some() {
    let mut screen = Screen::on("tidy");
    let gpt = |model: Option<ExactModel>| ExecutionFallback::Model {
        provider: "codex".parse().expect("a provider"),
        rule: "Latest GPT Astra".to_owned(),
        model,
        effort: None,
    };
    let exact = ExactModel {
        provider: "codex".parse().expect("a provider"),
        cli: Some(KnownCli::Codex),
        id: "gpt-6.3-astra".to_owned(),
        name: "GPT 6.3 Astra".to_owned(),
        effort: None,
    };
    let entry = |each: &&str| match *each {
        "a model" => gpt(Some(exact.clone())),
        "a model nobody listed" => gpt(None),
        name => ExecutionFallback::AgentProfile {
            name: name.parse().expect("an agent profile"),
        },
    };
    let after = |next: &str| {
        let ran_out = "Claude Code ran out of quota just now. If it still has none,";
        format!("{ran_out} {next}.")
    };
    let stops = "the run stops and asks you";
    for (names, spent, next) in [
        (vec![], vec!["claude"], stops),
        (vec!["fixer"], vec!["claude"], stops),
        (
            vec!["fixer", "builder"],
            vec!["claude"],
            "tidy goes on with GPT 6.2 Sol",
        ),
        (vec!["builder"], vec!["claude", "codex"], stops),
        (
            vec!["builder", "reviewer-alt"],
            vec!["claude", "codex"],
            "tidy goes on with Antigravity default",
        ),
        (
            vec!["fixer", "a model", "builder"],
            vec!["claude"],
            "tidy goes on with GPT 6.3 Astra",
        ),
        (
            vec!["a model nobody listed"],
            vec!["claude"],
            "tidy goes on with Latest GPT Astra",
        ),
        (vec!["a model"], vec!["claude", "codex"], stops),
    ] {
        screen.script.agent_profiles[1].fallback = names.iter().map(entry).collect();
        let ran_out_ms_ago = spent.iter().map(|id| (id.to_string(), 0)).collect();
        let verdict = Verdict {
            ran_out_ms_ago,
            ..Verdict::default()
        };
        screen.answer(verdict, |_| {});
        assert_eq!(screen.model.warnings(screen.script.now), [after(next)]);
    }
}

/// Coming back asks again, and until then the picker works with what the report says.
#[test]
fn a_question_about_the_models_that_fails_leaves_the_picker_as_it_was() {
    let script = script();
    let target = Target {
        project: Some(script.project.name.clone()),
        workspace: None,
    };
    let mut model = NewRun::new(target);
    let lists = |reaction: Reaction| -> Vec<Refresh> {
        let calls = reaction.send.into_iter();
        let asked = calls.filter_map(|call| match call {
            Call::ListModels(params) => Some(params.refresh),
            Call::Preflight { .. } | Call::Start(_) | Call::ReadUsage(_) => None,
        });
        asked.collect()
    };
    let _ = model.workflows_listed(script.summaries());
    assert_eq!(lists(model.act(Action::Open)), [Refresh::Never]);
    model.models_unlisted(Refresh::Never);
    let _ = model.act(Action::Leave);
    assert_eq!(lists(model.act(Action::Open)), [Refresh::Never]);
    let listed = model.models_listed(Refresh::Never, script.lists.clone());
    assert_eq!(lists(listed), [Refresh::WhenOld]);
    model.models_unlisted(Refresh::WhenOld);
    let _ = model.act(Action::Leave);
    assert_eq!(lists(model.act(Action::Open)), [Refresh::WhenOld]);
}

#[test]
fn the_decision_rows_say_who_answers_and_turn_off_under_every_gate() {
    let mut screen = Screen::on("acme/build");
    screen.report(vec![], &[]);
    screen.decide("ship", Some("local"));
    let read = |screen: &Screen| -> Vec<(String, &str, Option<String>, bool)> {
        let rows = screen.model.decision_picker().early.into_iter();
        rows.map(|row| (row.gate, row.unanswered, row.answer, row.off))
            .collect()
    };
    let when = |screen: &Screen| {
        let [needed, every] = screen.model.decision_picker().when_to_ask;
        (needed.detail, needed.picked, every.picked)
    };
    let settles = "The agent settles what it can. You decide the rest.";
    assert_eq!(when(&screen), (settles, true, false));
    assert_eq!(
        read(&screen),
        [
            ("depth".into(), "Agent decides", None, false),
            ("ship".into(), "Ask me", Some("local".into()), false),
        ]
    );
    screen.act(Action::AskAtEveryGate(true));
    assert_eq!(when(&screen), (settles, false, true));
    assert_eq!(
        read(&screen),
        [
            ("depth".into(), "Ask me", None, true),
            ("ship".into(), "Ask me", None, true),
        ]
    );
    screen.decide("depth", Some("quick"));
    screen.act(Action::AskAtEveryGate(false));
    assert_eq!(read(&screen)[0].2, None, "no answer is taken meanwhile");
}

#[test]
fn asking_when_needed_says_when_the_agent_settles_nothing() {
    let mut screen = Screen::changed("acme/build", |workflow| {
        workflow.outline.decisions.remove(0);
    });
    screen.report(vec![], &[]);
    let [needed, _] = screen.model.decision_picker().when_to_ask;
    assert_eq!(needed.detail, "Asks what you have not decided below.");
}

#[test]
fn an_answer_the_gate_does_not_offer_is_not_taken() {
    let mut screen = Screen::on("acme/build");
    screen.report(vec![], &[]);
    screen.decide("depth", Some("endless"));
    screen.decide("retired", Some("quick"));
    assert!(screen.asked().gates.is_empty());
}

#[test]
fn the_branches_start_with_the_projects_own_and_the_one_checked_out() {
    let mut screen = Screen::on("tidy");
    let picker = |screen: &Screen| screen.model.start_from_picker().expect("a picker");
    let rows = |picker: StartFromPicker| -> Vec<(String, Option<&str>, bool)> {
        let rows = picker.branches.into_iter();
        rows.map(|row| (row.branch, row.note, row.picked)).collect()
    };
    let [main, retries] = [
        ("main".to_string(), Some("Project default"), true),
        ("feature/retries".to_string(), Some("Checked out"), false),
    ];
    let release = ("release/2.4".to_string(), None, false);
    assert_eq!(
        rows(picker(&screen)),
        [main.clone(), retries, release.clone()]
    );

    let mut project = screen.script.project.clone();
    project.checked_out = Some("main".into());
    project.branches.remove(0);
    project.uncommitted_files = 1;
    screen.model.project_read(project.clone());
    assert_eq!(rows(picker(&screen)), [main, release]);
    let detail = |screen: &Screen| picker(screen).uncommitted.map(|row| row.detail);
    let one = "1 file in your checkout. Left out unless you say so.";
    assert_eq!(detail(&screen).as_deref(), Some(one));

    project.uncommitted_files = 0;
    screen.model.project_read(project);
    assert_eq!(detail(&screen), None);
    screen.act(Action::IncludeUncommitted(true));
    let none = "0 files in your checkout. Left out unless you say so.";
    assert_eq!(
        detail(&screen).as_deref(),
        Some(none),
        "it can be taken back"
    );
}

#[test]
fn the_title_marks_what_differs_from_the_project() {
    let mut screen = Screen::on("tidy");
    let changed = |screen: &Screen| screen.model.title().from_changed;
    assert!(!changed(&screen));
    screen.act(Action::StartFrom("release/2.4".into()));
    assert!(changed(&screen));
    screen.act(Action::StartFrom("main".into()));
    assert!(!changed(&screen));
    screen.act(Action::IncludeUncommitted(true));
    assert!(changed(&screen));
}

/// The daemon calls the directory it was started in `default`: a name for a program.
#[test]
fn the_project_of_the_daemon_goes_by_its_directory() {
    let mut screen = Screen::on("tidy");
    let mut project = screen.script.project.clone();
    let mut titled = |name: &str, path: Option<&str>| {
        project.name = name.into();
        project.path = path.map(Into::into);
        screen.model.project_read(project.clone());
        screen.model.title().project.unwrap()
    };
    assert_eq!(
        titled("default", Some("/code/payments-api/")),
        "payments-api"
    );
    assert_eq!(titled("payments", Some("/code/payments-api")), "payments");
    assert_eq!(titled("default", None), "default project");
}

/// Each registration chooses its own defaults, even for the checkout the daemon opened.
/// Reached by: `crates/tui/src/state/new_run.rs`
#[test]
fn a_registration_is_offered_once_even_with_same_directory_aliases() {
    let offered = |entries: &[&str], in_use: &str| -> Vec<(String, String)> {
        let listed = entries.iter().map(|entry| ListedProject::parse(entry));
        let projects = projects_to_pick(listed.collect(), in_use);
        let read = |project: &ListedProject| pair(&project.name, project.picker_label(&projects));
        projects.iter().map(read).collect()
    };
    let [own, api, web, partner] = [
        "default=/code/api",
        "api=/code/api",
        "web=/code/web",
        "partner=/code/api",
    ];
    for selected in ["default", "api", "web", "partner"] {
        assert_eq!(
            offered(&[own, api, web, partner, web, own], selected),
            [
                pair("default", "default"),
                pair("api", "api"),
                pair("web", "web"),
                pair("partner", "partner")
            ],
            "{selected}"
        );
    }
    assert_eq!(
        offered(&[own, web], "web"),
        [pair("default", "api"), pair("web", "web")]
    );
    assert_eq!(
        offered(&["default=", "api=", "web=", "api="], "web").len(),
        3,
        "a reader who learns no path is offered them all"
    );
}

// A correction.

#[test]
fn a_correction_opens_on_the_stopped_runs_request_and_workflow() {
    let mut screen = correction();
    screen.act(Action::PickWorkflow("check".into()));
    let title = screen.model.title();
    assert_eq!(
        title.to_string(),
        "Run a correction in payments-api from main"
    );
    assert_eq!(
        title.note,
        Some("Commit the correction before starting. The stopped run stays as it is.")
    );
    assert_eq!(screen.asked().workflow, "tidy");
    let request = Some("Tidy the payment docs");
    assert_eq!(screen.asked().request.as_deref(), request);
    let workflow = &screen.model.pills()[0];
    assert_eq!((workflow.label.as_str(), workflow.opens), ("tidy", false));
    screen.write(Field::Text, "");
    assert!(screen.model.recent_runs().is_empty());
}

#[test]
fn a_correction_of_the_same_commit_starts_only_when_the_person_repeats_it() {
    let mut screen = correction();
    screen.report(vec![], &[]);
    let same = [pair(
        "The commit has not changed.",
        "Commit your fix first or explicitly repeat this commit.",
    )];
    let ways_out = ["Repeat on the same commit", "Check again"];
    assert_eq!(
        screen.notice(),
        (same.to_vec(), ways_out.map(str::to_string).to_vec())
    );
    screen.act(Action::Start);
    screen.report(vec![], &[]);
    assert_eq!(screen.start, None);
    let repeat = WayOut::Here(Remedy::RepeatCommit);
    assert_eq!(screen.focus, Some(Focus::WayOut(repeat)));
    screen.act(Action::Take(Remedy::RepeatCommit));
    assert_eq!(screen.model.notice(), None);
    let start = screen.start.expect("repeating it is starting it");
    assert_eq!(start.follows, Some(stopped_run().id));
    assert_eq!(
        start.run.idempotency_key.as_deref(),
        Some("one-correction-0")
    );
}

fn finished_run() -> RunView {
    RunView {
        status: RunStatus::Finished,
        branch: Some("yunta/round-refunds".into()),
        ..stopped_run()
    }
}

/// The run whose change [`finished_run`] or [`stopped_run`] started from.
fn first_run() -> RunId {
    RunId::parse("01JX4VQ8R1NTZQ7B9M3H5K2C9X").expect("a run id")
}

/// The screen that follows `earlier`, before a report says where it starts.
fn following(earlier: &RunView) -> Screen {
    let script = script();
    let target = Target {
        project: Some(script.project.name.clone()),
        workspace: None,
    };
    let model = NewRun::following(target, earlier, "one-follow-up".into());
    Screen::of(script, model)
}

/// The screen that follows [`finished_run`], where the daemon starts a run that names no branch
/// from the change of `includes`.
fn follow_up(includes: Option<RunId>) -> Screen {
    let mut screen = following(&finished_run());
    screen.says_it_includes(includes);
    screen
}

/// A finished run is followed by the next request, so its own is not written again, and its
/// commit needs no fix: the start goes out at once.
/// Reached by: `crates/engine/src/follow.rs`
#[test]
fn a_run_that_follows_a_finished_one_starts_where_the_daemon_says() {
    let mut screen = follow_up(Some(finished_run().id));
    let title = screen.model.title();
    assert_eq!(
        (title.to_string().as_str(), title.from_changed, title.note),
        (
            "Follow-up run in payments-api from yunta/round-refunds",
            false,
            Some("Starts from the change of the finished run and delivers it as well."),
        )
    );
    assert_eq!(screen.model.notice(), None);
    screen.act(Action::Type {
        field: Field::Text,
        text: "Round credits too".into(),
    });
    screen.act(Action::Start);
    let start = screen.start.take().expect("the start is sent");
    assert_eq!(start.follows, Some(finished_run().id));
    assert_eq!(start.run.base, None);
    assert_eq!(start.run.request.as_deref(), Some("Round credits too"));
    let key = start.run.idempotency_key;
    assert_eq!(key.as_deref(), Some("one-follow-up-0"));
}

/// The daemon answers a key it knows with the run it has, whatever the request says by then.
#[test]
fn each_request_that_follows_a_run_keeps_a_key_of_its_own() {
    let mut screen = follow_up(Some(finished_run().id));
    let mut key_of = |text: &str| {
        screen.act(Action::Type {
            field: Field::Text,
            text: text.into(),
        });
        screen.act(Action::Start);
        let start = screen.start.take().expect("the start is sent");
        let error = ProtocolError::new(ErrorCode::Unavailable, None, "The connection dropped.");
        let _ = screen.model.start_failed(error);
        start.run.idempotency_key.expect("the start has a key")
    };
    let first = key_of("Round credits too");
    assert_ne!(key_of("Round debits too"), first);
    assert_eq!(key_of("Round credits too"), first);
}

/// Once the project's branch has the change of the finished run, the title names that branch, and
/// the picker does not offer the other one.
#[test]
fn a_run_that_follows_a_merged_change_starts_from_the_project_branch() {
    let screen = follow_up(None);
    let title = screen.model.title();
    assert_eq!(
        (title.to_string().as_str(), title.note),
        (
            "Follow-up run in payments-api from main",
            Some("Your project's branch has everything the finished run delivered."),
        )
    );
    let picker = screen
        .model
        .start_from_picker()
        .expect("the project is read");
    assert_eq!(picker.branches[0].branch, "main");
    assert!(picker.branches[0].picked);
}

/// A run that stopped or changed nothing leaves the change it started from. Neither of its own
/// names leads there, so the screen names the run that made it.
/// Reached by: `crates/engine/src/follow.rs`
#[test]
fn a_run_that_made_no_change_leaves_the_one_it_started_from() {
    let after = |run: RunView| RunView {
        follows: Some(RunFollows {
            run: first_run(),
            includes: Some(first_run()),
        }),
        ..run
    };
    let changed_nothing = RunView {
        outcome: Some(RunOutcome::NoChanges),
        ..finished_run()
    };
    for (earlier, title, note) in [
        (
            changed_nothing,
            "Follow-up run in payments-api from run 5K2C9X",
            "Starts from the change of that run and delivers it as well.",
        ),
        (
            stopped_run(),
            "Run a correction in payments-api from run 5K2C9X",
            "Starts from the change of that run, like the stopped one, and delivers it as well.",
        ),
    ] {
        let mut screen = following(&after(earlier));
        assert_eq!(screen.model.title().from, None, "no report says where yet");
        screen.says_it_includes(Some(first_run()));
        let read = screen.model.title();
        assert_eq!((read.to_string().as_str(), read.note), (title, Some(note)));
        let picker = screen.model.start_from_picker().unwrap();
        let first = &picker.branches[0];
        assert_eq!((first.note, first.picked), (Some("Finished run"), true));
    }
}

/// A change that is no longer in the repository starts nothing, and the way out is a branch, so
/// the title still names the place and the picker opens from it.
#[test]
fn a_follow_up_whose_change_is_gone_can_start_from_a_branch() {
    let stopped = RunView {
        follows: Some(RunFollows {
            run: first_run(),
            includes: Some(first_run()),
        }),
        ..stopped_run()
    };
    for (earlier, place) in [
        (finished_run(), "yunta/round-refunds"),
        (stopped, "run 5K2C9X"),
    ] {
        let mut screen = following(&earlier);
        assert_eq!(screen.model.title().from, None, "no report says where yet");
        screen.report_no_commit();
        assert!(screen.model.notice().is_some());
        assert_eq!(screen.model.title().from.as_deref(), Some(place));
        screen.act(Action::StartFrom("main".into()));
        assert_eq!(screen.asked().base.as_deref(), Some("main"));
        assert_eq!(screen.model.notice(), None);
    }
}

#[test]
fn a_follow_up_can_leave_the_change_of_the_finished_run_and_take_it_back() {
    let mut screen = follow_up(Some(finished_run().id));
    let offered = |screen: &Screen| {
        let picker = screen
            .model
            .start_from_picker()
            .expect("the project is read");
        let rows = picker.branches.into_iter().take(2);
        rows.map(|row| (row.branch, row.note, row.picked))
            .collect::<Vec<_>>()
    };
    let rows = |change: bool| {
        vec![
            (
                "yunta/round-refunds".to_string(),
                Some("Finished run"),
                change,
            ),
            ("main".to_string(), Some("Project default"), !change),
        ]
    };
    assert_eq!(offered(&screen), rows(true));
    screen.act(Action::StartFrom("main".into()));
    screen.says_it_includes(None);
    assert_eq!(offered(&screen), rows(false));
    let title = "Follow-up run in payments-api from main";
    assert_eq!(screen.model.title().to_string(), title);
    screen.act(Action::StartFrom("yunta/round-refunds".into()));
    screen.act(Action::Type {
        field: Field::Text,
        text: "Round credits too".into(),
    });
    screen.act(Action::Start);
    let start = screen.start.take().expect("the start is sent");
    assert_eq!(start.run.base, None);
}

/// The project's branch can move between the question and the press, so what repeats a commit
/// names it. It is one more place to start from: the title says it, and a branch takes it back.
#[test]
fn repeating_a_commit_starts_from_it_until_a_branch_is_picked() {
    let mut screen = correction();
    screen.report(vec![], &[]);
    screen.act(Action::Take(Remedy::RepeatCommit));
    let start = screen.start.take().expect("repeating it is starting it");
    assert_eq!(start.run.base, Some(stopped_run().base_sha));
    let refused = ProtocolError::internal("try again later");
    let _ = screen.model.start_failed(refused);
    let title = screen.model.title();
    let same = "Run a correction in payments-api from the same commit";
    assert_eq!(
        (title.to_string().as_str(), title.from_changed),
        (same, true)
    );
    screen.act(Action::Take(Remedy::TryAgain));
    assert_eq!(screen.start.take(), Some(start), "the same start goes out");
    let _ = screen.model.start_failed(ProtocolError::internal("no"));
    screen.act(Action::StartFrom("main".into()));
    screen.act(Action::Start);
    screen.report(vec![], &[]);
    assert_eq!(screen.start, None, "it asks before it repeats it again");
    assert!(screen.model.notice().is_some());
}

/// Only an answer says whether the fix is in the commit, and one from before the start may be old:
/// a correction that goes out without it can repeat the run that failed, step by step. The start
/// names the commit of that answer, since the branch can move before the daemon has it, and the
/// title goes on naming the branch.
#[test]
fn a_correction_asks_which_commit_it_starts_from_before_it_goes_out() {
    for answered_before in [false, true] {
        let mut screen = correction();
        if answered_before {
            screen.report(vec![], &[]);
            assert!(screen.model.notice().is_some(), "the fix is not in yet");
        }
        let before = screen.asked.clone();
        screen.act(Action::Start);
        assert_eq!(screen.start, None);
        assert_ne!(screen.asked, before, "the start asks");
        assert!(screen.model.is_starting());
        assert_eq!(screen.model.start_label(), "Starting…");
        screen.report_at("fed9876");
        let start = screen.start.take().expect("the start is sent");
        assert_eq!(start.follows, Some(stopped_run().id));
        assert_eq!(screen.model.notice(), None);
        assert_eq!(start.run.base.as_deref(), Some("fed9876"));
        let _ = screen.model.start_failed(ProtocolError::internal("no"));
        let title = "Run a correction in payments-api from main";
        assert_eq!(screen.model.title().to_string(), title);
    }
}

/// A new run names its branch in the start, also one that is gone, which the daemon refuses: with
/// no base at all it would start from the project's.
#[test]
fn a_start_from_a_branch_that_is_gone_names_it() {
    let mut screen = Screen::on("release");
    screen.act(Action::StartFrom("fix".into()));
    screen.report_no_commit();
    screen.act(Action::Start);
    let start = screen.start.expect("the daemon judges the start");
    assert_eq!(start.run.base.as_deref(), Some("fix"));
}

/// A correction starts from a commit the screen compared with the stopped run's. A branch that is
/// gone has none, and it can come back at that very commit, so the correction stays until a check
/// finds one.
#[test]
fn a_correction_waits_for_its_branch_to_have_a_commit() {
    let mut screen = correction();
    screen.act(Action::StartFrom("fix".into()));
    screen.report_no_commit();
    screen.act(Action::Start);
    screen.report_no_commit();
    assert!(screen.start.is_none());
    assert_eq!(screen.notice().0, [pair("This is wrong.", "Do that.")]);
    screen.act(Action::Start);
    screen.report_at("fed9876");
    let start = screen.start.expect("the start is sent");
    assert_eq!(start.run.base.as_deref(), Some("fed9876"));
}

/// The fix is in what no commit has, so the run starts from another tree than the stopped one.
#[test]
fn a_correction_with_uncommitted_changes_starts_from_the_same_commit() {
    let mut screen = correction();
    screen.report(vec![], &[]);
    screen.act(Action::IncludeUncommitted(true));
    assert_eq!(screen.model.notice(), None);
    screen.act(Action::Start);
    let start = screen.start.expect("the start is sent");
    assert!(start.run.with_changes);
}

#[test]
fn a_correction_that_cannot_learn_its_commit_says_why_and_can_be_sent_again() {
    let mut screen = correction();
    screen.act(Action::Start);
    let (question, _) = screen.asked.clone().expect("the start asks");
    let error = ProtocolError::internal("the daemon lost its store; start it again");
    let failed = screen.model.check_failed(question, error);
    screen.react(failed);
    let says = vec![pair(
        "The daemon lost its store; start it again.",
        "Inspect daemon logs or run `yunta doctor`.",
    )];
    assert_eq!(screen.notice(), (says, vec!["Try again".to_string()]));
    let try_again = WayOut::Here(Remedy::TryAgain);
    assert_eq!(screen.focus, Some(Focus::WayOut(try_again.clone())));
    assert_eq!(screen.start, None);
    screen.act(Action::Take(Remedy::TryAgain));
    screen.report_at("fed9876");
    assert!(screen.start.is_some());
}

/// A person who leaves meanwhile finds the run started, or the words that stopped it.
#[test]
fn a_correction_goes_on_to_start_after_the_person_leaves() {
    let mut screen = correction();
    screen.act(Action::Start);
    screen.act(Action::Leave);
    screen.report_at("fed9876");
    assert!(screen.start.is_some());

    let mut screen = correction();
    screen.act(Action::Start);
    screen.act(Action::Leave);
    screen.report(vec![], &[]);
    assert_eq!(screen.start, None);
    screen.act(Action::Open);
    assert!(screen.model.notice().is_some());
}

/// The daemon refuses such a correction, in words that name no way back to it. The screen says it
/// before anybody starts one.
#[test]
fn a_correction_in_another_repository_does_not_start() {
    let repository = |origin: &str| RunTargetView {
        project_id: "payments-api".into(),
        repository_id: ProjectId::from_origin(origin),
        repository: None,
        workspace: None,
        work_item: None,
        read_mode: None,
        read_paths: vec![],
        knowledge_sources: vec![],
        writable_paths: vec![],
        dynamic_scope: false,
        protected_paths: vec![],
        delivery_conditions: vec![],
        changed_paths: vec![],
        rejected_paths: vec![],
    };
    let stopped = RunView {
        target: Some(repository("github.com/shop/payments")),
        ..stopped_run()
    };
    let model = NewRun::following(Target::default(), &stopped, "one-correction".into());
    let mut screen = Screen::of(script(), model);
    let answer = |screen: &mut Screen, origin: &str| {
        screen.answer(Verdict::default(), |report| {
            report.base_sha = Some("fed9876".into());
            report.target = Some(repository(origin));
        });
    };
    answer(&mut screen, "github.com/shop/storefront");
    let differs = pair(
        "This project is not the repository of the stopped run.",
        "Register that repository again, then check again.",
    );
    let ways_out = vec!["Check again".to_string()];
    assert_eq!(screen.notice(), (vec![differs], ways_out));
    screen.act(Action::Start);
    answer(&mut screen, "github.com/shop/storefront");
    assert_eq!(screen.start, None);
    let again = WayOut::Here(Remedy::CheckAgain);
    assert_eq!(screen.focus, Some(Focus::WayOut(again)));
    screen.act(Action::Start);
    answer(&mut screen, "github.com/shop/payments");
    assert_eq!(screen.model.notice(), None);
    assert!(screen.start.is_some());
}

// The recent runs.

#[test]
fn the_recent_runs_are_the_three_newest_that_can_start_again() {
    let mut screen = Screen::on("tidy");
    let one = stopped_run();
    let run = |n: usize, workflow: &str, request: Option<&str>| RunView {
        id: RunId::parse(format!("01J0000000000000000000000{n}")).expect("a run id"),
        workflow: workflow.into(),
        request: request.map(str::to_string),
        ..one.clone()
    };
    screen.model.runs_listed(&[
        run(1, "check", Some("The oldest")),
        run(2, "check", Some("Same words")),
        run(3, "tidy", Some("Same words")),
        run(4, "ship", Some("  Padded  ")),
        run(5, "ship", Some("Padded")),
        run(6, "retired", Some("Not offered")),
        run(7, "check", Some("  ")),
        run(8, "check", None),
    ]);
    let shown: Vec<(&str, &str)> = (screen.model.recent_runs().into_iter())
        .map(|run| (run.request.as_str(), run.workflow.as_str()))
        .collect();
    assert_eq!(
        shown,
        [
            ("Padded", "ship"),
            ("Same words", "tidy"),
            ("Same words", "check")
        ]
    );
}

#[test]
fn the_recent_runs_leave_once_a_field_holds_something_and_stay_for_an_option() {
    let mut screen = Screen::on("ship");
    screen.report(vec![], &[]);
    let shows = |screen: &Screen| !screen.model.recent_runs().is_empty();
    screen.write(input("count"), "3");
    assert!(shows(&screen), "an option is not written in the box");
    screen.act(Action::Type {
        field: input("ticket"),
        text: "T".into(),
    });
    assert!(!shows(&screen));
}

#[test]
fn the_recent_runs_leave_while_a_start_is_in_flight() {
    let mut screen = Screen::on("check");
    assert!(!screen.model.recent_runs().is_empty());
    screen.act(Action::Start);
    assert!(screen.model.is_starting());
    assert!(screen.model.recent_runs().is_empty());
}

// Answers out of step.

#[test]
fn workflows_that_arrive_after_the_screen_opens_ask_the_first_question() {
    let script = script();
    let mut model = NewRun::new(Target::default());
    let opened = model.act(Action::Open);
    assert_eq!(opened.send, [list_models(Refresh::Never)]);
    assert_eq!(opened.focus, Some(Focus::Field(Field::Text)));
    let listed = model.workflows_listed(script.summaries());
    let [Call::Preflight { params, .. }] = listed.send.as_slice() else {
        panic!("the list is asked about: {listed:?}");
    };
    assert_eq!(params.run.workflow, "acme/build");
}

/// A person who writes before the list arrives has seen no workflow, so no press starts one for
/// them. A correction knows its own.
#[test]
fn nothing_starts_before_the_workflows_are_listed() {
    let mut model = NewRun::new(Target::default());
    let _ = model.act(Action::Open);
    let _ = model.act(Action::Type {
        field: Field::Text,
        text: "Round refunds".into(),
    });
    assert!(model.awaits_workflows());
    assert_eq!(model.act(Action::Start), Reaction::default());
    let _ = model.workflows_listed(script().summaries());
    assert!(!model.awaits_workflows());
    let start = model.act(Action::Start);
    assert!(
        matches!(start.send.as_slice(), [Call::Start(_)]),
        "{start:?}"
    );
    let correction = NewRun::following(Target::default(), &stopped_run(), "key".into());
    assert!(!correction.awaits_workflows());
}

/// A list read again may come in another order: the workflow a person is looking at stays, and
/// only one that is gone gives way to the first.
#[test]
fn a_list_read_again_keeps_the_workflow_on_screen() {
    let mut script = script();
    let mut screen = Screen::of(script.clone(), NewRun::new(Target::default()));
    script.workflows.reverse();
    let again = screen.model.workflows_listed(script.summaries());
    assert_eq!(again, Reaction::default());
    assert_eq!(screen.model.workflow(), Some("acme/build"));
    script.workflows.pop();
    let gone = screen.model.workflows_listed(script.summaries());
    screen.react(gone);
    assert_eq!(screen.asked().workflow, "twins");
}

#[test]
fn a_check_that_failed_is_silent_and_the_next_step_asks_again() {
    let mut screen = Screen::on("check");
    let (failed, run) = screen.asked.clone().expect("a question was asked");
    let error = ProtocolError::internal("the daemon lost its store; start it again");
    let silent = screen.model.check_failed(failed, error.clone());
    assert_eq!(silent, Reaction::default());
    assert_eq!(screen.model.notice(), None);
    screen.act(Action::LeaveField);
    let (again, same) = screen.asked.clone().expect("a question was asked");
    assert!(again != failed && same == run);
    let _ = screen.model.check_failed(failed, error);
    screen.act(Action::LeaveField);
    assert_eq!(screen.asked, Some((again, same)), "an old failure is late");
}

/// What stopped the start may be settled where a way out took the person.
#[test]
fn coming_back_to_the_screen_asks_again() {
    let mut screen = Screen::on("check");
    let (before, run) = screen.asked.clone().expect("a question was asked");
    screen.act(Action::Leave);
    screen.report(vec![issue(PreflightIssueKind::BaseRefInvalid)], &[]);
    assert_eq!(screen.model.notice(), None, "nobody waits for it");
    screen.act(Action::Open);
    let (after, same) = screen.asked.clone().expect("a question was asked");
    assert!(after != before && same == run);
}

/// A refusal that lands with nobody on the screen judged what may be settled by the time they
/// come back.
#[test]
fn coming_back_after_a_refusal_asks_again() {
    let mut screen = Screen::on("check");
    screen.act(Action::Start);
    let run = screen.start.take().expect("the start is sent").run;
    screen.act(Action::Leave);
    let base = issue(PreflightIssueKind::BaseRefInvalid);
    let refusal = screen.script.refusal(&run, verdict(vec![base], &[]));
    let _ = screen.model.start_failed(refusal.expect("it is refused"));
    let (before, _) = screen.asked.clone().expect("a question was asked");
    screen.act(Action::Open);
    let (after, _) = screen.asked.clone().expect("a question was asked");
    assert_ne!(after, before);
}

#[test]
fn a_check_answered_after_a_refusal_does_not_take_its_place() {
    let mut screen = Screen::on("check");
    screen.act(Action::Start);
    let run = screen.start.take().expect("the start is sent").run;
    let base = issue(PreflightIssueKind::BaseRefInvalid);
    let refusal = screen.script.refusal(&run, verdict(vec![base], &[]));
    let _ = screen.model.start_failed(refusal.expect("it is refused"));
    screen.report(vec![], &[]);
    assert!(screen.model.notice().is_some());
}

#[test]
fn a_screen_of_a_workspace_names_it_in_what_it_sends() {
    let target = Target {
        project: Some("storefront".into()),
        workspace: Some("payments".into()),
    };
    let mut screen = Screen::of(script(), NewRun::new(target));
    screen.write(Field::Text, "Fix the crash");
    screen.act(Action::Start);
    let started = &screen.start.as_ref().expect("the start is sent").run;
    for run in [screen.asked(), started] {
        assert_eq!(run.project.as_deref(), Some("storefront"));
        assert_eq!(run.workspace.as_deref(), Some("payments"));
    }
}

#[test]
fn an_answer_with_no_start_in_flight_changes_nothing() {
    let mut screen = Screen::on("tidy");
    screen.write(Field::Text, "Fix the crash");
    screen.model.started();
    assert_eq!(screen.asked().request.as_deref(), Some("Fix the crash"));
    assert!(screen.model.is_open());
    let late = screen.model.start_failed(ProtocolError::internal("late"));
    assert_eq!(late, Reaction::default());
    assert_eq!(screen.model.notice(), None);
}

#[test]
fn draft_starts_retain_per_intent_idempotency_key_and_reset_on_edit_or_completion() {
    let mut screen = Screen::on("tidy");
    screen.write(Field::Text, "Fix the crash");
    screen.act(Action::LeaveField);
    screen.act(Action::Start);
    let first = screen.start.take().expect("first draft start");
    let first_key = first
        .run
        .idempotency_key
        .clone()
        .expect("draft start carries idempotency_key");
    assert!(!first_key.is_empty());

    // Retrying the same failed intent reuses the exact same key.
    let pre_send = ProtocolError::new(
        ErrorCode::Unavailable,
        Some(yunta_protocol::error::rule::DAEMON_UNREACHABLE),
        "Local daemon is not running.",
    )
    .with_fix("Start it with `yunta daemon start`.");
    let failed = screen.model.start_failed(pre_send);
    screen.react(failed);
    assert_eq!(
        screen.notice(),
        (
            vec![pair(
                "Local daemon is not running.",
                "Start it with `yunta daemon start`."
            )],
            vec!["Try again".to_string()],
        )
    );
    screen.act(Action::Take(Remedy::TryAgain));
    let retried = screen.start.take().expect("retried start");
    assert_eq!(retried.run.idempotency_key.as_ref(), Some(&first_key));

    // Editing the request away and back resets the intent so a fresh key is minted.
    let failed = screen.model.start_failed(ProtocolError::internal("retry"));
    screen.react(failed);
    screen.write(Field::Text, "Fix another crash");
    screen.act(Action::LeaveField);
    screen.write(Field::Text, "Fix the crash");
    screen.act(Action::LeaveField);
    screen.act(Action::Start);
    let edited = screen.start.take().expect("edited start");
    assert_ne!(edited.run.idempotency_key.unwrap(), first_key);

    // Completing a run resets the retained key even if the next run has an identical request.
    screen.model.started();
    screen.act(Action::Open);
    screen.act(Action::PickWorkflow("check".into()));
    screen.act(Action::Start);
    let check_1 = screen.start.take().expect("first check start");
    screen.model.started();
    screen.act(Action::Open);
    screen.act(Action::Start);
    let check_2 = screen.start.take().expect("second check start");
    assert_ne!(
        check_1.run.idempotency_key.unwrap(),
        check_2.run.idempotency_key.unwrap()
    );
}

#[test]
fn draft_start_distinguishes_lost_response_after_send_from_pre_send_and_preflight_errors() {
    use yunta_protocol::error::rule;

    for lost_rule in [
        rule::DAEMON_DISCONNECTED,
        rule::REQUEST_TIMEOUT,
        rule::HTTP_BODY,
    ] {
        let mut screen = Screen::on("tidy");
        screen.write(Field::Text, "Fix the crash");
        screen.act(Action::Start);
        let first = screen.start.take().expect("start sent");
        let err = ProtocolError::new(
            ErrorCode::Unavailable,
            Some(lost_rule),
            "Connection dropped.",
        )
        .with_fault_id("flt_lost_1")
        .with_data(serde_json::json!({ "secret": "hidden" }));
        let failed = screen.model.start_failed(err);
        screen.react(failed);
        assert_eq!(
            screen.notice(),
            (
                vec![pair(
                    "Yunta lost the connection before confirming whether the run started.",
                    "Check runs.",
                )],
                vec!["Try again".to_string()],
            )
        );
        let presented = screen
            .model
            .failed_error()
            .expect("failed_error exposes allowlisted technical metadata");
        assert_eq!(presented.technical.rule.as_deref(), Some(lost_rule));
        assert_eq!(presented.fix.as_deref(), Some("Check runs."));
        assert_eq!(presented.technical.fault_id.as_deref(), Some("flt_lost_1"));
        assert!(!presented.technical.copy_text().contains("hidden"));

        screen.act(Action::Take(Remedy::TryAgain));
        let retry = screen.start.take().expect("retry sent");
        assert_eq!(retry.run.idempotency_key, first.run.idempotency_key);
    }

    for pre_send_rule in [
        rule::DAEMON_UNREACHABLE,
        rule::DAEMON_START_TIMEOUT,
        rule::SERVER_UNREACHABLE,
        rule::TLS_UNTRUSTED,
        rule::NETWORK_UNREACHABLE,
        rule::DAEMON_CLOSED,
    ] {
        let mut screen = Screen::on("tidy");
        screen.write(Field::Text, "Fix the crash");
        screen.act(Action::Start);
        let _ = screen.start.take().expect("start sent");
        let err = ProtocolError::new(
            ErrorCode::Unavailable,
            Some(pre_send_rule),
            "could not reach daemon",
        )
        .with_fix("check daemon status");
        let failed = screen.model.start_failed(err);
        screen.react(failed);
        assert_eq!(
            screen.notice(),
            (
                vec![pair("Could not reach daemon.", "Check daemon status.")],
                vec!["Try again".to_string()],
            )
        );
    }

    // A preflight check failure during a correction never claims a run may have started.
    let mut screen = correction();
    screen.act(Action::Start);
    let (question, _) = screen.asked.clone().expect("preflight asked");
    let err = ProtocolError::new(
        ErrorCode::Unavailable,
        Some(rule::DAEMON_DISCONNECTED),
        "connection dropped during preflight",
    );
    let failed = screen.model.check_failed(question, err);
    screen.react(failed);
    assert_eq!(
        screen.notice(),
        (
            vec![pair("Connection dropped during preflight.", "")],
            vec!["Try again".to_string()],
        )
    );
}
