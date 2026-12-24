//! What the daemon would answer a New run screen, for the sample project of `--preview`.
//!
//! The workflows cover what the screen can ask for: one text, several models and early decisions,
//! fields of the workflow's own, options, nothing at all, and a model this machine cannot launch.
//! A pick or an answer shows in the report as the daemon's does.

use std::collections::BTreeMap;

use yunta_domain::config::LoadsPolicy;
use yunta_domain::id::{NodePath, ProjectId, RunnerName};
use yunta_domain::outline::{
    EarlyAnswer, EarlyDecision, RouteStop, RouteStopKind as Kind, RouteStopMark as Mark, RunOutline,
};
use yunta_protocol::methods::{PreflightMode, RunPreflightParams, RunRequest};
use yunta_protocol::views::{
    ExecutionPlan, ExecutionRunner, ExecutionStep, LaunchIssueView, PreflightIssue,
    PreflightIssueKind, PreflightReport, ProjectView, RunTargetView, WorkflowInputKind,
    WorkflowInputView, WorkflowPlace, WorkflowSummaryView,
};

/// The sample project.
pub(crate) const PROJECT: &str = "payments-api";

pub(crate) fn project() -> ProjectView {
    ProjectView {
        name: PROJECT.to_string(),
        path: Some("/tmp/yunta-preview/payments-api".to_string()),
        has_config: true,
        base: "main".to_string(),
        checked_out: Some("feature/retries".to_string()),
        branches: ["feature/retries", "main", "release/2.4"]
            .map(str::to_string)
            .to_vec(),
        uncommitted_files: 3,
    }
}

pub(crate) fn workflows() -> Vec<WorkflowSummaryView> {
    vec![
        listed(
            "yunta/fix",
            "Fixes a bug or makes a small change with red-to-green proof and a pull request.",
            vec![request("What needs to be fixed")],
        ),
        listed(
            "yunta/fragua",
            "Fixes a bug or builds a feature across quick, direct, and thorough depths, with proof.",
            vec![request("What do you want to build")],
        ),
        listed(
            "yunta/fragua-guided",
            "Plan a verified change with separate consultation, proof and review requirements.",
            vec![
                request("What do you want to build"),
                option("consult", "Request a plan decision before editing"),
                option("proof", "Prepare a separate proof document"),
                option("second-review", "Request an additional review"),
            ],
        ),
        listed(
            "yunta/review",
            "Reviews changes and reports findings for a person to settle.",
            vec![request("What should be reviewed")],
        ),
        listed(
            "yunta/merge-repair",
            "Repairs merge conflicts or guard regressions, and asks for a fresh approval.",
            vec![
                field("guard-baseline-sha", "Commit the guard compares against"),
                field("branch-name", "Branch to repair"),
            ],
        ),
        listed(
            "intro",
            "Checks the project introduction and asks you to accept it.",
            Vec::new(),
        ),
        listed(
            "fragua",
            "Plan, gate review, task implementation, and independent verification.",
            vec![request("What do you want to build")],
        ),
    ]
}

/// What `run.preflight` would answer `params`.
pub(crate) fn report(params: &RunPreflightParams) -> PreflightReport {
    let RunPreflightParams { mode, run, .. } = params;
    let inputs = workflows()
        .into_iter()
        .find(|workflow| workflow.name == run.workflow)
        .map(|workflow| workflow.inputs)
        .unwrap_or_default();
    let execution = execution(run);
    PreflightReport {
        outline: outline(run, &execution),
        issues: issues(run, *mode, &inputs, &execution),
        mode: *mode,
        target: Some(target(run)),
        workflow: run.workflow.clone(),
        base_sha: Some("4a91c8e".to_string()),
        follows: None,
        warnings: Vec::new(),
        project_initialized: true,
        execution,
        inputs,
    }
}

fn listed(name: &str, description: &str, inputs: Vec<WorkflowInputView>) -> WorkflowSummaryView {
    WorkflowSummaryView {
        name: name.to_string(),
        place: WorkflowPlace::Project,
        description: description.to_string(),
        node_count: steps_of(name).len(),
        inputs,
        has_agents: name != "intro",
    }
}

fn request(description: &str) -> WorkflowInputView {
    WorkflowInputView {
        is_request: true,
        ..field("request", description)
    }
}

fn field(name: &str, description: &str) -> WorkflowInputView {
    WorkflowInputView {
        name: name.to_string(),
        kind: WorkflowInputKind::Text,
        required: true,
        default: None,
        description: Some(description.to_string()),
        values: Vec::new(),
        is_request: false,
    }
}

fn option(name: &str, description: &str) -> WorkflowInputView {
    WorkflowInputView {
        kind: WorkflowInputKind::Bool,
        required: false,
        default: Some("true".to_string()),
        ..field(name, description)
    }
}

/// The models of the sample project. Antigravity is the one this machine lacks.
fn models() -> Vec<ExecutionRunner> {
    let model =
        |name: &str, provider: &str, called: &str, model: &str, effort: &str| ExecutionRunner {
            name: name.to_string(),
            provider: provider.to_string(),
            provider_name: called.to_string(),
            model: Some(model.to_string()),
            effort: (!effort.is_empty()).then(|| effort.to_string()),
            fallback: Vec::new(),
            blocked: BTreeMap::new(),
            warning: None,
        };
    let not_installed = LaunchIssueView {
        code: "provider_binary_not_found".to_string(),
        message: "`agy` is not on PATH.".to_string(),
        fix: "Install Antigravity or pick another model.".to_string(),
    };
    let absent = ExecutionRunner {
        blocked: BTreeMap::from([(LoadsPolicy::Run, not_installed)]),
        ..model(
            "reviewer-alt",
            "antigravity",
            "Antigravity",
            "gemini-4-neon",
            "",
        )
    };
    let relieved = ExecutionRunner {
        fallback: vec!["builder".to_string()],
        ..model("reviewer", "claude", "Claude Code", "opus", "high")
    };
    vec![
        model("builder", "codex", "Codex", "gpt-6.2-sol", "medium"),
        relieved,
        model("fixer", "codex", "Codex", "gpt-6.2-sol", "low"),
        model("triage", "claude", "Claude Code", "haiku", ""),
        absent,
    ]
}

/// The steps of each sample workflow, the runner an agent's step starts on beside its name.
fn steps_of(workflow: &str) -> &'static [(Kind, &'static str, &'static str)] {
    match workflow {
        "yunta/fix" => &[
            (Kind::Agent, "fix", "builder"),
            (Kind::Command, "tests", ""),
            (Kind::Gate, "ship", ""),
            (Kind::PullRequest, "pr", ""),
        ],
        "yunta/fragua" => &[
            (Kind::Agent, "sort", "triage"),
            (Kind::Gate, "kind", ""),
            (Kind::Gate, "depth", ""),
            (Kind::Agent, "change", "builder"),
            (Kind::Agent, "plan", "builder"),
            (Kind::Agent, "spec", "builder"),
            (Kind::Gate, "approve-plan", ""),
            (Kind::Agent, "implement", "builder"),
            (Kind::Agent, "review-direct", "reviewer"),
            (Kind::Agent, "review-thorough", "reviewer"),
            (Kind::Agent, "fix-findings", "fixer"),
            (Kind::Command, "tests", ""),
            (Kind::Gate, "ship", ""),
            (Kind::PullRequest, "pr", ""),
        ],
        "fragua" => &[
            (Kind::Agent, "plan", "builder"),
            (Kind::Gate, "plan-gate", ""),
            (Kind::Agent, "implement", "builder"),
            (Kind::Command, "verify", ""),
        ],
        "yunta/fragua-guided" => &[
            (Kind::Agent, "plan", "builder"),
            (Kind::Agent, "coordination", "reviewer"),
            (Kind::Agent, "spec", "builder"),
            (Kind::Gate, "approve-plan", ""),
            (Kind::Agent, "implement", "builder"),
            (Kind::Agent, "review", "reviewer"),
            (Kind::Agent, "second-review", "fixer"),
            (Kind::Command, "tests", ""),
            (Kind::Gate, "ship", ""),
            (Kind::PullRequest, "pr", ""),
        ],
        "yunta/review" => &[
            (Kind::Agent, "review", "reviewer-alt"),
            (Kind::Gate, "settle", ""),
        ],
        "yunta/merge-repair" => &[
            (Kind::Agent, "diagnose", "builder"),
            (Kind::Agent, "repair", "builder"),
            (Kind::Gate, "approve-repair", ""),
        ],
        "intro" => &[(Kind::Command, "check", ""), (Kind::Gate, "review", "")],
        _ => &[],
    }
}

/// The steps of `yunta/fragua` that only run at some depths, and at which.
const BY_DEPTH: [(&str, &[&str]); 8] = [
    ("change", &["quick"]),
    ("plan", &["direct", "thorough"]),
    ("spec", &["thorough"]),
    ("approve-plan", &["thorough"]),
    ("implement", &["direct", "thorough"]),
    ("review-direct", &["direct"]),
    ("review-thorough", &["thorough"]),
    ("fix-findings", &["direct", "thorough"]),
];

/// The steps that run with what `run` answers so far. The ones that hang from an answer nobody
/// gave are one stop together.
fn stops_of(run: &RunRequest) -> Vec<(Kind, &'static str)> {
    let depth = answer(run, "depth");
    let local = answer(run, "ship").as_deref() == Some("local");
    let mut stops = Vec::new();
    for (kind, label, _) in steps_of(&run.workflow) {
        let hangs = (run.workflow == "yunta/fragua")
            .then(|| BY_DEPTH.iter().find(|(step, _)| step == label))
            .flatten();
        let stop = match (hangs, &depth) {
            (Some((_, depths)), Some(depth)) if !depths.contains(&depth.as_str()) => continue,
            (Some(_), None) => (Kind::Undecided, "steps depend on depth"),
            _ if *kind == Kind::PullRequest && local => continue,
            _ => (*kind, *label),
        };
        if stops.last() != Some(&stop) {
            stops.push(stop);
        }
    }
    stops
}

fn decisions_of(workflow: &str) -> Vec<EarlyDecision> {
    let decision =
        |gate: &str, question: &str, recommended, answers: &[(&str, &str)]| EarlyDecision {
            gate: gate.to_string(),
            question: question.to_string(),
            answers: answers
                .iter()
                .map(|(id, label)| EarlyAnswer {
                    id: (*id).to_string(),
                    label: (*label).to_string(),
                })
                .collect(),
            recommended,
        };
    let ship = |question: &str| {
        let answers = [
            ("ship", "Ship pull request"),
            ("local", "Keep on local branch"),
        ];
        decision("ship", question, false, &answers)
    };
    match workflow {
        "yunta/fix" => vec![ship("Ship the verified fix as a pull request?")],
        "yunta/fragua" => vec![
            decision(
                "kind",
                "What kind of change is this?",
                true,
                &[
                    ("bug", "Bug fix"),
                    ("feature", "Feature"),
                    ("cleanup", "Cleanup or refactor"),
                ],
            ),
            decision(
                "depth",
                "Choose workflow depth.",
                true,
                &[
                    ("quick", "Quick"),
                    ("direct", "Direct"),
                    ("thorough", "Thorough"),
                ],
            ),
            decision(
                "approve-plan",
                "Approve the plan before implementation.",
                false,
                &[("approve", "Approve plan")],
            ),
            ship("Ship the verified changes as a pull request?"),
        ],
        "yunta/review" => vec![decision(
            "settle",
            "Settle the reported findings.",
            false,
            &[("accept", "Accept if there are none")],
        )],
        _ => Vec::new(),
    }
}

fn answer(run: &RunRequest, gate: &str) -> Option<String> {
    if run.ask_always {
        return None;
    }
    let mut answers = run.gates.iter();
    answers
        .find(|(at, _)| at.as_str() == gate)
        .map(|(_, answer)| answer.to_string())
}

fn outline(run: &RunRequest, execution: &ExecutionPlan) -> RunOutline {
    let runners = |label: &str| {
        let mut steps = execution.steps.iter();
        let step = steps.find(|step| step.path == label).into_iter();
        step.flat_map(|step| &step.runners)
            .filter_map(|runner| RunnerName::parse(runner).ok())
            .collect()
    };
    let decisions = decisions_of(&run.workflow);
    let ship = answer(run, "ship");
    let stops = stops_of(run)
        .into_iter()
        .map(|(kind, label)| {
            let decision = decisions.iter().find(|decision| decision.gate == label);
            let given = decision.and_then(|decision| {
                let picked = answer(run, label)?;
                decision.answers.iter().find(|answer| answer.id == picked)
            });
            let recommended = decision.is_some_and(|decision| decision.recommended);
            RouteStop {
                kind,
                label: match given {
                    Some(answer) => format!("{label}: {}", answer.label),
                    None => label.to_string(),
                },
                node: NodePath::parse(label).ok(),
                mark: match (kind, given) {
                    (Kind::Gate, Some(_)) => Mark::Answered,
                    (Kind::Gate, None) if run.ask_always || !recommended => Mark::Asks,
                    _ => Mark::Ahead,
                },
                runners: runners(label),
            }
        })
        .collect();
    RunOutline {
        summary: summary(run, ship.as_deref()),
        stops,
        decisions,
    }
}

fn summary(run: &RunRequest, ship: Option<&str>) -> String {
    let ends = match ship {
        _ if run.ask_always => "asks you at every gate",
        Some("ship") => "opens a PR to main without asking",
        Some(_) => "keeps the result on a local branch",
        None => "asks you before opening a PR to main",
    };
    match run.workflow.as_str() {
        "yunta/fix" | "yunta/fragua" => {
            format!("Edits in its own worktree, runs tests and {ends}.")
        }
        "yunta/fragua-guided" => "Edits in its own worktree, runs tests and asks you to approve \
                                  the plan and again before opening a PR to main."
            .to_string(),
        "yunta/review" => "Reads only and asks you to settle the findings.".to_string(),
        "yunta/merge-repair" => {
            "Edits in its own worktree and asks you to approve the repair.".to_string()
        }
        "fragua" => "Edits in its own worktree and asks you to approve the plan.".to_string(),
        "intro" => "Reads only, runs one command and asks you to accept the result.".to_string(),
        _ => String::new(),
    }
}

fn execution(run: &RunRequest) -> ExecutionPlan {
    let steps: Vec<ExecutionStep> = steps_of(&run.workflow)
        .iter()
        .filter(|(kind, _, _)| *kind == Kind::Agent)
        .map(|(_, path, runner)| {
            let own = vec![(*runner).to_string()];
            let picked = run.runners.get(*path);
            ExecutionStep {
                path: (*path).to_string(),
                runners: picked.map_or_else(|| own.clone(), |picked| vec![picked.to_string()]),
                replaces: picked.map(|_| own).unwrap_or_default(),
                locked: None,
                loads: LoadsPolicy::Run,
            }
        })
        .collect();
    ExecutionPlan {
        choices: if steps.is_empty() {
            Vec::new()
        } else {
            models()
        },
        steps,
        truncated: false,
    }
}

fn issues(
    run: &RunRequest,
    mode: PreflightMode,
    inputs: &[WorkflowInputView],
    execution: &ExecutionPlan,
) -> Vec<PreflightIssue> {
    let absent = execution.choices.iter().find_map(|model| {
        let mut steps = execution.steps.iter();
        let starts = |step: &&ExecutionStep| step.runners.contains(&model.name);
        let why = model.cannot_launch_in(steps.find(starts)?)?;
        Some(PreflightIssue {
            kind: PreflightIssueKind::Provider {
                provider: model.provider.clone(),
                issue: why.code.clone(),
                binary: Some("agy".to_string()),
            },
            message: why.message.clone(),
            fix: why.fix.clone(),
            remediation: None,
        })
    });
    let given = |input: &WorkflowInputView| {
        let text = if input.is_request {
            run.request.as_ref()
        } else {
            run.inputs.get(&input.name)
        };
        text.is_some_and(|text| !text.trim().is_empty())
    };
    let missing = inputs
        .iter()
        .filter(|input| mode.is_launch() && input.required && !given(input))
        .map(|input| PreflightIssue {
            kind: PreflightIssueKind::InputMissing {
                input: input.name.clone(),
            },
            message: format!("`{}` has no value.", input.name),
            fix: format!("Give `{}` a value.", input.name),
            remediation: None,
        });
    missing.chain(absent).collect()
}

fn target(run: &RunRequest) -> RunTargetView {
    let writes = !matches!(run.workflow.as_str(), "yunta/review" | "intro");
    let paths = |paths: &[&str]| paths.iter().map(ToString::to_string).collect();
    RunTargetView {
        project_id: PROJECT.to_string(),
        repository_id: ProjectId::example(),
        repository: None,
        workspace: run.workspace.clone(),
        work_item: None,
        read_mode: None,
        read_paths: Vec::new(),
        knowledge_sources: Vec::new(),
        writable_paths: if writes { paths(&["**"]) } else { Vec::new() },
        dynamic_scope: false,
        protected_paths: if writes {
            paths(&[".git", ".yunta", "AGENTS.md", "CLAUDE.md"])
        } else {
            Vec::new()
        },
        delivery_conditions: Vec::new(),
        changed_paths: Vec::new(),
        rejected_paths: Vec::new(),
    }
}
