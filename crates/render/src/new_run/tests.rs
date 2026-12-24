//! What the script every screen runs leaves out: the words of each pill at its limits, of each
//! notice and of the pickers, a run that follows another, the recent runs, and answers that
//! arrive out of step. The project, models and workflows are the script's, changed where a test says so.

use yunta_domain::config::LoadsPolicy;
use yunta_domain::event::RunFollows;
use yunta_protocol::views::{LaunchIssueView, RouteStopKind, RunTargetView};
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
        let mut script = script();
        let mut workflows = script.workflows.iter_mut();
        change(
            workflows
                .find(|offered| offered.listed.name == workflow)
                .expect("the script has the workflow"),
        );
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
        match reaction.send {
            Some(Call::Preflight { question, params }) => self.asked = Some((question, params.run)),
            Some(Call::Start(params)) => self.start = Some(*params),
            None => {}
        }
        self.focus = reaction.focus.or(self.focus.take());
    }

    /// Answers the last question with `issues`, on a machine where `blocked` cannot launch.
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

    fn pick_model(&mut self, step: Option<&str>, runner: Option<&str>) {
        self.act(Action::PickModel {
            step: step.map(str::to_string),
            runner: runner.map(str::to_string),
        });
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
        let ways_out = notice.ways_out.iter().map(ToString::to_string);
        (says.collect(), ways_out.collect())
    }

    /// The step rows of the model picker, as `step: models` and what is picked or why not.
    fn step_rows(&self) -> Vec<(String, String)> {
        let Some(ModelPicker::Steps { steps, .. }) = self.model.model_picker() else {
            panic!("the picker lists the steps");
        };
        let read = |models: Models| match models {
            Models::Open {
                rows,
                changed,
                words,
            } => {
                let picked = rows.into_iter().find(|row| row.picked);
                let mut read = picked.expect("a row is picked").label;
                if changed {
                    read.push_str(", changed");
                }
                if !words.is_empty() {
                    read.push_str(&format!(": {words}"));
                }
                read
            }
            Models::Locked { label, words } => format!("{label}: {words}"),
        };
        let rows = steps.into_iter().map(|at| (at.step, read(at.models)));
        rows.collect()
    }
}

fn script() -> NewRunScript {
    NewRunScript::load().expect("the New run script parses")
}

fn verdict(issues: Vec<PreflightIssue>, blocked: &[&str]) -> Verdict {
    let not_found = |runner: &&str| {
        let issue = LaunchIssueView {
            code: "provider_binary_not_found".into(),
            message: "its program is not on `PATH`".into(),
            fix: "install it".into(),
        };
        (runner.to_string(), [(LoadsPolicy::Run, issue)].into())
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

/// The setup of a new project names no model, so a runner is told from another by its effort.
#[test]
fn a_model_reads_without_the_parts_its_runner_does_not_name() {
    for (model, effort, label) in [
        (Some("opus"), Some("high"), "opus · high"),
        (Some("opus"), None, "opus"),
        (None, Some("high"), "Claude Code default · high"),
        (None, None, "Claude Code default"),
    ] {
        let mut screen = Screen::on("tidy");
        let mut models = screen.script.models.iter_mut();
        let reviewer = models.find(|model| model.name == "reviewer");
        let reviewer = reviewer.expect("the script has a reviewer");
        reviewer.model = model.map(str::to_string);
        reviewer.effort = effort.map(str::to_string);
        screen.report(vec![], &[]);
        assert_eq!(
            screen.pill(PillKind::Model),
            state(label, PillState::Default)
        );
    }
}

#[test]
fn the_model_pill_counts_the_steps_whose_model_changed() {
    let mut screen = Screen::changed("acme/build", |workflow| {
        let implement = workflow.steps[1].clone();
        workflow.steps.push(ExecutionStep {
            path: "document".into(),
            ..implement
        });
    });
    screen.report(vec![], &[]);
    let pill = |label| state(label, PillState::Changed);
    assert_eq!(
        screen.pill(PillKind::Model),
        state("Default models", PillState::Default)
    );
    screen.pick_model(Some("plan"), Some("reviewer-alt"));
    assert_eq!(screen.pill(PillKind::Model), pill("1 model changed"));
    screen.pick_model(Some("implement"), Some("reviewer-alt"));
    assert_eq!(screen.pill(PillKind::Model), pill("2 models changed"));
    screen.pick_model(Some("document"), Some("reviewer-alt"));
    assert_eq!(screen.pill(PillKind::Model), pill("gemini-4-neon"));
}

#[test]
fn a_workflow_with_no_step_to_pick_for_has_no_model_pill_and_no_picker() {
    let mut screen = Screen::changed("tidy", |workflow| {
        workflow.steps[0].locked = Some("This step keeps its own.".into());
    });
    assert_eq!(screen.pill(PillKind::Model), None, "no report says yet");
    screen.report(vec![], &[]);
    assert_eq!(screen.pill(PillKind::Model), None);
    assert_eq!(screen.model.model_picker(), None);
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
    let runners = || Kind::MissingRunners {
        runners: vec!["fixer".into()],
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
            (runners(), Some(Place::CheckProviders)),
            Some("Open Providers"),
        ),
        (
            (runners(), Some(Place::RunMigrate)),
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
    screen.report(vec![signed_out], &["reviewer"]);
    let (says, ways_out) = screen.notice();
    assert_eq!(
        says,
        [pair(
            "Claude Code is not available here.",
            "This is wrong. Do that."
        )]
    );
    assert_eq!(ways_out, ["Use gpt-6.2-sol · medium", "Check again"]);
}

/// A gateway that does not answer stops the models behind it alone, as a program that is not
/// installed does.
#[test]
fn a_gateway_that_does_not_answer_offers_another_model_and_to_check_again() {
    let mut screen = Screen::on("tidy");
    screen.report(vec![no_gateway()], &["reviewer"]);
    let (says, ways_out) = screen.notice();
    assert_eq!(says, [pair("This is wrong.", "Do that.")]);
    assert_eq!(ways_out, ["Use gpt-6.2-sol · medium", "Check again"]);
}

#[test]
fn no_other_model_is_offered_when_none_launches_or_a_locked_step_is_stopped() {
    let alone = pair(
        "Claude Code is not available here.",
        "`claude` is not on PATH. Install it.",
    );
    let mut none_launches = Screen::on("tidy");
    let all = ["builder", "reviewer", "reviewer-alt"];
    none_launches.report(vec![no_claude()], &all);
    let mut locked = Screen::on("acme/build");
    locked.report(vec![no_claude()], &["reviewer"]);
    for screen in [none_launches, locked] {
        let (says, ways_out) = screen.notice();
        assert_eq!(says, std::slice::from_ref(&alone));
        assert_eq!(ways_out, ["Check again"]);
        let pill = screen.pill(PillKind::Model).expect("a model pill");
        assert_eq!(pill.1, PillState::Problem);
    }
}

#[test]
fn the_model_offered_is_one_the_run_already_uses_and_goes_to_the_stopped_steps_alone() {
    let mut screen = Screen::changed("acme/build", |workflow| {
        workflow.steps[1].runners = vec!["reviewer-alt".into()];
        workflow.steps.pop();
    });
    screen.report(vec![no_claude()], &["reviewer"]);
    let ways_out = screen.model.notice().expect("a notice shows").ways_out;
    let [WayOut::Here(remedy @ Remedy::UseModel { runner, .. }), _] = ways_out.as_slice() else {
        panic!("another model comes first: {ways_out:?}");
    };
    assert_eq!(runner, "reviewer-alt");
    screen.act(Action::Take(remedy.clone()));
    let picked: Vec<&str> = screen.asked().runners.keys().map(String::as_str).collect();
    assert_eq!(picked, ["plan"]);
    assert_eq!(screen.model.notice(), None, "the words go with the fix");
}

#[test]
fn choices_the_daemon_refuses_are_cleared_at_once_and_the_options_stay() {
    let mut screen = Screen::on("tidy");
    screen.report(vec![], &[]);
    screen.write(input("scope"), "docs");
    screen.pick_model(Some("tidy"), Some("builder"));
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
    assert!(asked.runners.is_empty() && !asked.ask_always);
    assert_eq!(asked.inputs["scope"], "docs");
    assert_eq!(screen.model.notice(), None);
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
    screen.report(vec![base, missing, codex, no_claude()], &["builder"]);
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
    assert_eq!(ways_out, ["Use opus · high", "Check again"]);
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
        [pair("The daemon lost its store; start it again.", "")]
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
    let [build, ship, tidy, check, release] = [
        "acme/build: 9 steps",
        "ship: 2 steps · 2 fields",
        "tidy: 1 step, picked",
        "check: 2 steps · no request",
        "release: 2 steps · no request",
    ]
    .map(str::to_string);
    let installed = ("Installed", vec![build]);
    let yours = ("Yours", vec![check]);
    let all = [
        installed.clone(),
        ("This project", vec![ship.clone(), tidy, release]),
        yours.clone(),
    ];
    assert_eq!(read(""), all);
    assert_eq!(read(" CHANGE "), [installed, ("This project", vec![ship])]);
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
fn the_models_of_the_only_step_say_which_is_its_own_and_which_cannot_launch() {
    let mut screen = Screen::on("tidy");
    screen.report(vec![], &["reviewer-alt"]);
    let read = |screen: &Screen| -> Vec<(String, String, Option<&str>, bool)> {
        let picker = screen.model.model_picker().expect("a picker");
        assert_eq!(picker.heading(), "Model");
        let ModelPicker::Step { step, rows } = picker else {
            panic!("tidy has one step");
        };
        assert_eq!(step, "tidy");
        let read = |row: ModelRow| {
            let note = row.note.as_ref().map(ModelNote::words);
            (row.label, row.detail, note, row.picked)
        };
        rows.into_iter().map(read).collect()
    };
    let row = |label: &str, detail: &str, note, picked| {
        (label.to_string(), detail.to_string(), note, picked)
    };
    let rows = |builder, reviewer| {
        [
            row("gpt-6.2-sol · medium", "builder · Codex", None, builder),
            row(
                "opus · high",
                "reviewer · Claude Code",
                Some("Default"),
                reviewer,
            ),
            row(
                "gemini-4-neon",
                "reviewer-alt · Antigravity",
                Some("Not installed"),
                false,
            ),
        ]
    };
    assert_eq!(read(&screen), rows(false, true));
    screen.pick_model(Some("tidy"), Some("reviewer-alt"));
    assert_eq!(read(&screen), rows(false, true), "it cannot launch");
    screen.pick_model(Some("tidy"), Some("builder"));
    screen.report(vec![], &["reviewer-alt"]);
    assert_eq!(read(&screen), rows(true, false));
}

#[test]
fn a_model_that_cannot_launch_says_why_in_full() {
    for (code, words) in [
        ("provider_binary_not_found", "Not installed"),
        ("policy_provider_denied", "Not available"),
        ("fallback_cannot_launch", "Fallback not available"),
    ] {
        let mut screen = Screen::on("tidy");
        let mut verdict = verdict(vec![], &["builder"]);
        let stops = verdict.cannot_launch.values_mut();
        let mut issues = stops.flat_map(BTreeMap::values_mut);
        issues.next().expect("one runner").code = code.into();
        screen.answer(verdict, |_| {});
        let Some(ModelPicker::Step { rows, .. }) = screen.model.model_picker() else {
            panic!("tidy has one step");
        };
        let why = "Its program is not on `PATH`.".to_string();
        assert_eq!(rows[0].note, Some(ModelNote::CannotLaunch { words, why }));
    }
}

/// A list that opens from a control has no room for the detail of a row, and its control shows
/// the one in force.
#[test]
fn in_a_short_list_a_model_says_its_mark_and_what_tells_it_from_the_rest() {
    let mut screen = Screen::on("release");
    let mut fixer = screen.script.models[0].clone();
    fixer.name = "fixer".into();
    screen.script.models.push(fixer);
    screen.report(vec![], &[]);
    screen.pick_model(Some("publish/announce"), Some("builder"));
    let mut verdict = verdict(vec![], &["reviewer-alt"]);
    verdict.ran_out = [("reviewer".to_string(), "Claude Code ran out".to_string())].into();
    screen.answer(verdict, |_| {});
    let Some(ModelPicker::Steps { all, steps, .. }) = screen.model.model_picker() else {
        panic!("release has several steps");
    };
    let names = |rows: &[ModelRow]| -> Vec<String> {
        rows.iter().map(|row| row.name_among(rows)).collect()
    };
    let in_step = |step: &StepModels| match &step.models {
        Models::Open { rows, .. } => names(rows),
        Models::Locked { .. } => panic!("no step of release is locked"),
    };
    let marked = "opus · high · Quota warning";
    let missing = "gemini-4-neon · Not installed";
    let missing_in_one = "gemini-4-neon · Not in every step";
    let (builder, fixer) = (
        "gpt-6.2-sol · medium · builder",
        "gpt-6.2-sol · medium · fixer",
    );
    assert_eq!(
        steps.iter().map(in_step).collect::<Vec<_>>(),
        [
            [builder, "opus · high", missing, fixer],
            ["gpt-6.2-sol · medium", marked, "gemini-4-neon", fixer],
        ]
    );
    assert_eq!(
        names(&all),
        ["Workflow default", builder, marked, missing_in_one, fixer]
    );
    let under = "gpt-6.2-sol · medium, changed: builder · Codex";
    assert_eq!(screen.step_rows()[1], pair("publish/announce", under));
}

/// A fallback names a runner, or a provider for its own default model.
#[test]
fn a_model_says_what_takes_over_when_its_provider_refuses_the_account() {
    let mut screen = Screen::on("tidy");
    for (fallback, detail) in [
        (vec![], "builder · Codex"),
        (
            vec!["reviewer"],
            "builder · Codex. Falls back to opus · high",
        ),
        (
            vec!["reviewer", "claude"],
            "builder · Codex. Falls back to opus · high, then claude",
        ),
    ] {
        screen.script.models[0].fallback = fallback.into_iter().map(str::to_string).collect();
        screen.report(vec![], &[]);
        let Some(ModelPicker::Step { rows, .. }) = screen.model.model_picker() else {
            panic!("tidy has one step");
        };
        assert_eq!(rows[0].detail, detail);
    }
}

#[test]
fn a_model_whose_provider_refused_lately_says_so_and_can_be_picked() {
    let mut screen = Screen::on("tidy");
    let refused = |runner: &str| (runner.to_string(), format!("{runner} ran out"));
    let mut verdict = verdict(vec![], &["reviewer-alt"]);
    verdict.ran_out = ["builder", "reviewer", "reviewer-alt"].map(refused).into();
    screen.answer(verdict, |_| {});
    let Some(ModelPicker::Step { rows, .. }) = screen.model.model_picker() else {
        panic!("tidy has one step");
    };
    let notes: Vec<_> = rows.iter().filter_map(|row| row.note.as_ref()).collect();
    let [ModelNote::RanOut { why }, ModelNote::RanOut { .. }, cannot] = notes.as_slice() else {
        panic!("one that cannot launch says that first: {notes:?}");
    };
    assert_eq!(why, "builder ran out");
    assert_eq!(notes[0].words(), "Quota warning");
    assert_eq!(cannot.words(), "Not installed");
    assert_eq!(screen.model.warnings(), ["reviewer ran out"]);
    screen.pick_model(Some("tidy"), Some("builder"));
    assert_eq!(
        screen.pill(PillKind::Model),
        state("gpt-6.2-sol · medium", PillState::Changed)
    );
    assert_eq!(screen.model.warnings(), ["builder ran out"]);
}

/// The control of a step has room for its model alone. Nothing takes over from a model that
/// cannot launch, because its start is refused.
#[test]
fn under_a_step_stands_what_a_person_should_know_of_its_model() {
    let mut screen = Screen::on("release");
    let after = "Falls back to opus · high, then gpt-6.2-sol · medium";
    screen.report(vec![], &[]);
    screen.pick_model(Some("notes"), Some("reviewer-alt"));
    for (verdict, words) in [
        (Verdict::default(), format!(": {after}")),
        (
            Verdict {
                ran_out: [("reviewer-alt".to_string(), "It ran out".to_string())].into(),
                ..Verdict::default()
            },
            format!(": Quota warning. {after}"),
        ),
        (
            verdict(vec![], &["reviewer-alt"]),
            ": Not installed".to_string(),
        ),
    ] {
        screen.answer(verdict, |_| {});
        let words = format!("gemini-4-neon, changed{words}");
        assert_eq!(screen.step_rows()[0], pair("notes", &words));
    }
}

/// Each step names the runner it lacks, and a model picked there starts the run. A step locked on
/// one takes no pick, so nothing here starts that run.
#[test]
fn a_step_names_the_runner_nobody_declared_and_takes_a_model_in_its_place() {
    let lacks = |runner: &str| Verdict {
        issues: vec![issue(PreflightIssueKind::MissingRunners {
            runners: vec![runner.into()],
        })],
        not_declared: vec![runner.into()],
        ..Verdict::default()
    };
    let mut screen = Screen::on("release");
    screen.answer(lacks("reviewer"), |_| {});
    let lacking = "reviewer: Not declared";
    let each = [pair("notes", lacking), pair("publish/announce", lacking)];
    assert_eq!(screen.step_rows(), each);
    screen.pick_model(Some("notes"), Some("reviewer"));
    assert_eq!(screen.step_rows(), each, "it cannot be picked");
    let Some(ModelPicker::Steps { steps, .. }) = screen.model.model_picker() else {
        panic!("release has several steps");
    };
    let Models::Open { rows, .. } = &steps[0].models else {
        panic!("a person picks the model of notes");
    };
    let words = "Not declared";
    let why = "The configuration declares no runner `reviewer`.".to_string();
    assert_eq!(rows[0].note, Some(ModelNote::CannotLaunch { words, why }));
    screen.pick_model(Some("notes"), Some("builder"));
    let picked = pair("notes", "gpt-6.2-sol · medium, changed");
    assert_eq!(screen.step_rows()[0], picked);

    let mut screen = Screen::on("acme/build");
    screen.answer(lacks("reviewer-alt"), |_| {});
    let design = "opus · high and reviewer-alt, by design of this step.";
    let locked = format!("2 reviewers: {design} reviewer-alt: Not declared");
    assert_eq!(screen.step_rows()[2], pair("review", &locked));
    assert_eq!(screen.model.notice().expect("a notice").ways_out, []);
}

#[test]
fn what_a_provider_refused_is_said_once_however_many_steps_use_it() {
    let mut screen = Screen::on("acme/build");
    let refused = |runner: &str| (runner.to_string(), "Claude Code ran out".to_string());
    let verdict = Verdict {
        ran_out: ["reviewer", "reviewer-alt"].map(refused).into(),
        ..Verdict::default()
    };
    screen.answer(verdict, |_| {});
    assert_eq!(screen.model.warnings(), ["Claude Code ran out"]);
}

/// Whether a model launches depends on whose settings the step loads. For all steps at once it is
/// on offer while one of them can have it, and says which ones it leaves as they are.
#[test]
fn each_step_marks_the_models_that_cannot_launch_in_it() {
    let mut screen = Screen::on("release");
    let mut verdict = verdict(vec![], &["reviewer", "reviewer-alt", "builder"]);
    for runner in ["reviewer", "reviewer-alt"] {
        let stops = verdict.cannot_launch.get_mut(runner).expect("a verdict");
        let issue = stops.remove(&LoadsPolicy::Run).expect("an issue");
        stops.insert(LoadsPolicy::Person, issue.clone());
        if runner == "reviewer-alt" {
            stops.insert(LoadsPolicy::Run, issue);
        }
    }
    screen.answer(verdict, |_| {});
    let Some(ModelPicker::Steps { all, steps, .. }) = screen.model.model_picker() else {
        panic!("release has several steps");
    };
    let blocked = |rows: &[ModelRow]| -> Vec<String> {
        let cannot = |row: &&ModelRow| matches!(row.note, Some(ModelNote::CannotLaunch { .. }));
        let rows = rows.iter().filter(cannot);
        rows.filter_map(|row| row.runner.clone()).collect()
    };
    let in_step = |step: &StepModels| match &step.models {
        Models::Open { rows, .. } => (step.step.clone(), blocked(rows)),
        Models::Locked { .. } => panic!("no step of release is locked"),
    };
    let named = |step: &str, runners: &[&str]| {
        let runners = runners.iter().map(ToString::to_string).collect::<Vec<_>>();
        (step.to_string(), runners)
    };
    assert_eq!(
        steps.iter().map(in_step).collect::<Vec<_>>(),
        [
            named("notes", &["builder", "reviewer-alt"]),
            named("publish/announce", &["reviewer", "reviewer-alt"]),
        ]
    );
    assert_eq!(blocked(&all), ["reviewer-alt"]);
    let some = |row: &ModelRow| match &row.note {
        Some(ModelNote::SomeSteps { why }) => Some((row.label.clone(), why.clone())),
        _ => None,
    };
    let keeps = |step: &str| format!("Its program is not on `PATH`. `{step}` keeps its model.");
    assert_eq!(
        all.iter().filter_map(some).collect::<Vec<_>>(),
        [
            pair("gpt-6.2-sol · medium", &keeps("notes")),
            pair("opus · high", &keeps("publish/announce")),
        ]
    );
    screen.pick_model(None, Some("builder"));
    let rows = screen.step_rows();
    let models = rows.iter().map(|(_, models)| models.as_str());
    assert_eq!(
        models.collect::<Vec<_>>(),
        ["opus · high", "gpt-6.2-sol · medium, changed"]
    );
}

#[test]
fn a_model_for_all_steps_counts_the_ones_it_leaves_as_they_are() {
    let mut screen = Screen::changed("release", |workflow| {
        let notes = workflow.steps[0].clone();
        workflow.steps.push(ExecutionStep {
            path: "index".into(),
            ..notes
        });
    });
    screen.report(vec![], &["builder"]);
    let Some(ModelPicker::Steps { all, .. }) = screen.model.model_picker() else {
        panic!("release has several steps");
    };
    let why = "Its program is not on `PATH`. 2 steps keep their models.";
    assert_eq!(all[1].note.as_ref().and_then(ModelNote::why), Some(why));
}

#[test]
fn the_models_of_several_steps_read_together_and_by_step() {
    let mut screen = Screen::on("acme/build");
    screen.report(vec![], &[]);
    let all = |screen: &Screen| -> (Option<String>, bool) {
        let picker = screen.model.model_picker().expect("a picker");
        assert_eq!(picker.heading(), "Models");
        let ModelPicker::Steps { all, by_step, .. } = picker else {
            panic!("acme/build has several steps");
        };
        assert_eq!(all.len(), 4, "the workflow's own and three models");
        let mut picked = all.into_iter().filter(|row| row.picked);
        (picked.next().map(|row| row.label), by_step)
    };
    let review = (
        "review".to_string(),
        "2 reviewers: opus · high and gemini-4-neon, by design of this step. \
         gemini-4-neon: Falls back to opus · high, then gpt-6.2-sol · medium"
            .to_string(),
    );
    assert_eq!(all(&screen), (Some("Workflow default".into()), false));
    assert_eq!(
        screen.step_rows(),
        [
            pair("plan", "opus · high"),
            pair("implement", "gpt-6.2-sol · medium"),
            review.clone()
        ]
    );
    screen.pick_model(Some("plan"), Some("reviewer-alt"));
    assert_eq!(all(&screen), (None, true));
    assert_eq!(
        screen.step_rows()[0],
        pair(
            "plan",
            "gemini-4-neon, changed: Falls back to opus · high, then gpt-6.2-sol · medium"
        )
    );
    screen.pick_model(None, Some("reviewer-alt"));
    assert_eq!(all(&screen), (Some("gemini-4-neon".into()), false));
    screen.pick_model(Some("review"), Some("builder"));
    assert_eq!(screen.step_rows()[2], review, "a locked step keeps its own");
}

/// A locked step has no list to open, so what a list would say of its models stands under it.
#[test]
fn a_locked_step_says_what_a_person_should_know_of_each_of_its_models() {
    let mut screen = Screen::on("acme/build");
    let refused = |runner: &str| (runner.to_string(), "It ran out".to_string());
    let after = "Falls back to opus · high, then gpt-6.2-sol · medium";
    for (verdict, says) in [
        (
            Verdict {
                ran_out: ["reviewer", "reviewer-alt"].map(refused).into(),
                ..Verdict::default()
            },
            format!("opus · high: Quota warning. gemini-4-neon: Quota warning. {after}"),
        ),
        (
            verdict(vec![], &["reviewer-alt"]),
            "gemini-4-neon: Not installed".to_string(),
        ),
    ] {
        screen.answer(verdict, |_| {});
        let design = "2 reviewers: opus · high and gemini-4-neon, by design of this step.";
        assert_eq!(
            screen.step_rows()[2],
            pair("review", &format!("{design} {says}"))
        );
    }
}

/// Two runners of one model read the same, so each says its name.
#[test]
fn a_locked_step_tells_two_runners_of_one_model_apart() {
    let mut screen = Screen::on("acme/build");
    let [_, reviewer, alt] = screen.script.models.as_mut_slice() else {
        panic!("the script has three models");
    };
    (alt.model, alt.effort) = (reviewer.model.clone(), reviewer.effort.clone());
    screen.report(vec![], &[]);
    let (one, other) = ("opus · high · reviewer", "opus · high · reviewer-alt");
    let after = "Falls back to opus · high, then gpt-6.2-sol · medium";
    let words = format!("2 reviewers: {one} and {other}, by design of this step. {other}: {after}");
    assert_eq!(screen.step_rows()[2], pair("review", &words));
}

#[test]
fn a_locked_step_with_one_model_says_its_own_reason() {
    for (runner, words) in [
        ("reviewer", "opus · high: This step keeps its own model."),
        (
            "reviewer-alt",
            "gemini-4-neon: This step keeps its own model. Falls back to opus · high, \
             then gpt-6.2-sol · medium",
        ),
    ] {
        let mut screen = Screen::changed("acme/build", |workflow| {
            workflow.steps[2].runners = vec![runner.into()];
            workflow.steps[2].locked = Some("This step keeps its own model.".into());
        });
        screen.report(vec![], &[]);
        assert_eq!(screen.step_rows()[2], pair("review", words));
    }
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

#[test]
fn a_directory_is_offered_once() {
    let [own, api, web] = ["default=/code/api", "api=/code/api", "web=/code/web"];
    let offered = |entries: &[&str], in_use: &str| -> Vec<(String, String)> {
        let listed = entries.iter().map(|entry| ListedProject::parse(entry));
        let projects = projects_to_pick(listed.collect(), in_use);
        let read = |project: &ListedProject| pair(&project.name, project.label());
        projects.iter().map(read).collect()
    };
    let (mine, other) = (pair("default", "api"), pair("web", "web"));
    for (entries, in_use, first) in [
        (vec![own, api, web], "default", mine.clone()),
        (vec![own, api, web], "api", pair("api", "api")),
        (vec![own, api, web], "web", pair("api", "api")),
        (vec![own, web], "web", mine),
    ] {
        assert_eq!(
            offered(&entries, in_use),
            [first, other.clone()],
            "{in_use}"
        );
    }
    assert_eq!(
        offered(&["default=", "api=", "web="], "web").len(),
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
    assert_eq!(start.run.idempotency_key.as_deref(), Some("one-correction"));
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
/// commit needs no fix: the start goes out at once. It names no commit, so the daemon looks where
/// the change is when it has the start.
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
    assert_eq!(start.run.idempotency_key.as_deref(), Some("one-follow-up"));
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

/// The project's branch is a place of its own beside the change of the finished run: picking it
/// names it, and picking the change again takes that back.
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
    let says = vec![pair("The daemon lost its store; start it again.", "")];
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
    assert_eq!(opened.send, None);
    assert_eq!(opened.focus, Some(Focus::Field(Field::Text)));
    let listed = model.workflows_listed(script.summaries());
    let Some(Call::Preflight { params, .. }) = listed.send else {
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
    assert!(matches!(start.send, Some(Call::Start(_))), "{start:?}");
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
    assert_eq!(screen.asked().workflow, "release");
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
