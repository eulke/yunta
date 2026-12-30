//! What the daemon would answer a New run screen, for the sample project of `--preview`.
//!
//! The workflows cover what the screen can ask for: one text, several models and early decisions,
//! fields of the workflow's own, options, nothing at all, and a model this machine cannot launch.
//! A pick, an answer or a limit shows in the report as the daemon's does.

use std::collections::BTreeMap;

use yunta_domain::config::{AgentProfile, HostConfig, LoadsPolicy};
use yunta_domain::event::RunStatus;
use yunta_domain::id::{AgentName, NodePath, ProjectId, ProviderId, RunId, Timestamp};
use yunta_domain::model::{ExactModel, Fallback, ModelPick};
use yunta_domain::outline::{
    EarlyAnswer, EarlyDecision, RouteStop, RouteStopKind as Kind, RunOutline, StepStanding,
};
use yunta_domain::quota::QuotaWindow;
use yunta_domain::spend::{ChosenLimit, LimitChoice, Measure, SpendLimit, WrittenLimit};
use yunta_protocol::methods::{PreflightMode, RunPreflightParams, RunRequest};
use yunta_protocol::usage::{LimitOrigin, LowQuotaView, PastRunUsage, WorkflowUsageView};
use yunta_protocol::views::{
    Distinct, ExecutionAgentProfile, ExecutionFallback, ExecutionPlan, ExecutionProvider,
    ExecutionSeat, ExecutionStep, PreflightIssue, PreflightIssueKind, PreflightReport, ProjectView,
    RunTargetView, WorkflowInputKind, WorkflowInputView, WorkflowPlace, WorkflowSummaryView,
};

use super::{models, usage as spending};

/// The sample project.
pub(crate) const PROJECT: &str = "payments-api";

/// What the configuration of the sample project lets a run use: enough for all but the largest of
/// its last runs.
const CONFIGURED: SpendLimit = spending::dollars(25);

/// A day, to say how long ago a run was.
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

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
            "Plan, gate review, implementation, and independent verification.",
            vec![request("What do you want to build")],
        ),
    ]
}

/// What `workflow.usage` would answer about `workflow` at `now`: more runs than have a name each
/// on the axis for the one people use most, a few for another, and none for the rest.
pub(crate) fn usage(workflow: &str, now: Timestamp) -> WorkflowUsageView {
    let cents: &[u64] = match workflow {
        "yunta/fragua" => &[1_675, 1_240, 2_810, 980, 1_430, 2_120],
        "yunta/fix" => &[310, 1_120, 355],
        _ => &[],
    };
    let runs = cents.iter().zip(1..).map(|(cents, days)| PastRunUsage {
        run: RunId::example(),
        started_at: Timestamp(now.as_millis() - days * DAY_MS),
        status: RunStatus::Finished,
        meter: spending::of_an_ended_run(*cents),
    });
    WorkflowUsageView {
        runs: runs.collect(),
        steps: Vec::new(),
    }
}

/// What `run.preflight` would answer `params` at `now`.
pub(crate) fn report(params: &RunPreflightParams, now: Timestamp) -> PreflightReport {
    let RunPreflightParams { mode, run, .. } = params;
    let inputs = workflows()
        .into_iter()
        .find(|workflow| workflow.name == run.workflow)
        .map(|workflow| workflow.inputs)
        .unwrap_or_default();
    let execution = execution(run, now);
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

/// The steps of each sample workflow, the agent profiles an agent's step takes beside its name.
fn steps_of(workflow: &str) -> &'static [(Kind, &'static str, &'static [&'static str])] {
    match workflow {
        "yunta/fix" => &[
            (Kind::Agent, "fix", &["builder"]),
            (Kind::Command, "tests", &[]),
            (Kind::Gate, "ship", &[]),
            (Kind::PullRequest, "pr", &[]),
        ],
        "yunta/fragua" => &[
            (Kind::Agent, "sort", &["triage"]),
            (Kind::Gate, "kind", &[]),
            (Kind::Gate, "depth", &[]),
            (Kind::Agent, "change", &["builder"]),
            (Kind::Agent, "plan", &["builder"]),
            (Kind::Agent, "spec", &["builder"]),
            (Kind::Gate, "approve-plan", &[]),
            (Kind::Agent, "implement", &["builder"]),
            (Kind::Agent, "review-direct", &["reviewer"]),
            (
                Kind::Agent,
                "review-thorough",
                &["reviewer", "reviewer-alt"],
            ),
            (Kind::Agent, "fix-findings", &["fixer"]),
            (Kind::Command, "tests", &[]),
            (Kind::Gate, "ship", &[]),
            (Kind::PullRequest, "pr", &[]),
        ],
        "fragua" => &[
            (Kind::Agent, "plan", &["builder"]),
            (Kind::Gate, "plan-gate", &[]),
            (Kind::Agent, "implement", &["builder"]),
            (Kind::Command, "verify", &[]),
        ],
        "yunta/fragua-guided" => &[
            (Kind::Agent, "plan", &["builder"]),
            (Kind::Agent, "coordination", &["reviewer"]),
            (Kind::Agent, "spec", &["builder"]),
            (Kind::Gate, "approve-plan", &[]),
            (Kind::Agent, "implement", &["builder"]),
            (Kind::Agent, "review", &["reviewer"]),
            (Kind::Agent, "second-review", &["fixer"]),
            (Kind::Command, "tests", &[]),
            (Kind::Gate, "ship", &[]),
            (Kind::PullRequest, "pr", &[]),
        ],
        "yunta/review" => &[
            (Kind::Agent, "review", &["auditor"]),
            (Kind::Gate, "settle", &[]),
        ],
        "yunta/merge-repair" => &[
            (Kind::Agent, "diagnose", &["builder"]),
            (Kind::Agent, "repair", &["builder"]),
            (Kind::Gate, "approve-repair", &[]),
        ],
        "intro" => &[(Kind::Command, "check", &[]), (Kind::Gate, "review", &[])],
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
    let roles = |label: &str| {
        let mut steps = execution.steps.iter();
        let step = steps.find(|step| step.path.as_str() == label).into_iter();
        step.flat_map(|step| &step.seats)
            .map(|seat| seat.requested().clone())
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
                sign: None,
                standing: match (kind, given) {
                    (Kind::Gate, Some(_)) => StepStanding::Answered,
                    (Kind::Gate, None) if run.ask_always || !recommended => StepStanding::Asks,
                    _ => StepStanding::Ahead,
                },
                roles: roles(label),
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

/// What a run may use with what `written` says of it. An amount nobody can read changes nothing.
fn limit_with(written: &WrittenLimit) -> (SpendLimit, BTreeMap<Measure, LimitOrigin>) {
    let chosen: ChosenLimit = written.read().unwrap_or_default();
    let origin = |measure: Measure| match chosen.of(measure) {
        LimitChoice::NoLimit | LimitChoice::Allowed(_) => Some(LimitOrigin::Person),
        LimitChoice::Kept => (CONFIGURED.of(measure)).map(|_| LimitOrigin::Configuration),
    };
    let origins = Measure::ALL.into_iter();
    let origins = origins.filter_map(|measure| Some((measure, origin(measure)?)));
    (chosen.over(CONFIGURED), origins.collect())
}

/// The windows of the sample plans that are nearly used and limit a model of a session of `steps`.
fn low_quotas(steps: &[ExecutionStep], now: Timestamp) -> Vec<LowQuotaView> {
    let configured = models::agent_profiles();
    let seats = steps.iter().flat_map(|step| &step.seats);
    let models = seats.filter_map(|seat| {
        let configured = || models::today(configured.get(&seat.agent_profile)?);
        seat.picked.clone().or_else(configured)
    });
    let models: Vec<ExactModel> = models.collect();
    let mut low = Vec::new();
    for plan in spending::quotas(now).providers {
        for window in plan.windows.into_iter().filter(QuotaWindow::is_low) {
            let mut runs = models
                .iter()
                .filter(|model| model.provider == plan.provider);
            if runs.any(|model| window.limits(plan.cli, &model.id)) {
                low.push(LowQuotaView {
                    provider: plan.provider.clone(),
                    provider_name: plan.provider_name.clone(),
                    cli: plan.cli,
                    window,
                });
            }
        }
    }
    low
}

fn execution(run: &RunRequest, now: Timestamp) -> ExecutionPlan {
    let configured = models::agent_profiles();
    let steps: Vec<ExecutionStep> = steps_of(&run.workflow)
        .iter()
        .filter(|(kind, _, _)| *kind == Kind::Agent)
        .filter_map(|(_, path, agent_profiles)| {
            let path = NodePath::parse(path).ok()?;
            let agent_profiles = agent_profiles
                .iter()
                .filter_map(|name| AgentName::parse(name).ok());
            let seats = agent_profiles.map(|agent_profile| ExecutionSeat {
                binding: None,
                role: agent_profile.clone(),
                picked: (configured.get(&agent_profile)).and_then(|config| {
                    models::picked(pick_for(run, &path, &agent_profile)?, config)
                }),
                agent_profile,
            });
            let seats: Vec<_> = seats.collect();
            Some(ExecutionStep {
                distinct: (seats.len() > 1).then_some(Distinct::Provider),
                loads: LoadsPolicy::Run,
                seats,
                path,
            })
        })
        .collect();
    if steps.is_empty() {
        return ExecutionPlan::default();
    }
    let blocked = |provider: &ProviderId| {
        let stop = models::stop_of(provider);
        stop.map(|why| (LoadsPolicy::Run, why))
            .into_iter()
            .collect()
    };
    let takes_over = |agent_profile: &AgentProfile| {
        let next = |each: &Fallback| match each {
            Fallback::AgentProfile(name) => ExecutionFallback::AgentProfile { name: name.clone() },
            Fallback::Model(model) => {
                let runs = model.in_place_of(agent_profile, &HostConfig::default());
                ExecutionFallback::Model {
                    rule: models::rule_of(&runs),
                    model: models::today(&runs),
                    provider: runs.provider,
                    effort: runs.effort,
                }
            }
        };
        agent_profile.fallback.iter().map(next).collect()
    };
    let providers = models::lists(now).into_iter();
    let (limit, limit_from) = limit_with(&run.limit);
    let agent_profiles = configured
        .into_iter()
        .map(|(name, config)| ExecutionAgentProfile {
            workflow_role: None,
            name,
            icon: config.icon,
            rule: models::rule_of(&config),
            model: models::today(&config),
            blocked: blocked(&config.provider),
            fallback: takes_over(&config),
            provider: config.provider,
            effort: config.effort,
        });
    ExecutionPlan {
        low_quotas: low_quotas(&steps, now),
        limit,
        limit_from,
        steps,
        agent_profiles: agent_profiles.collect(),
        providers: providers
            .map(|list| ExecutionProvider {
                blocked: blocked(&list.provider),
                id: list.provider,
                name: list.provider_name,
                cli: list.cli,
                out_of_quota_at: None,
            })
            .collect(),
        truncated: false,
    }
}

/// The closest pick of `run` for the session of `role` in `step`.
fn pick_for<'a>(run: &'a RunRequest, step: &NodePath, role: &AgentName) -> Option<&'a ModelPick> {
    let names = |pick: &&ModelPick| {
        pick.step.as_ref().is_none_or(|at| at == step)
            && pick.role.as_ref().is_none_or(|of| of == role)
    };
    let closeness = |pick: &&ModelPick| (pick.step.is_some(), pick.role.is_some());
    run.models.iter().filter(names).max_by_key(closeness)
}

fn issues(
    run: &RunRequest,
    mode: PreflightMode,
    inputs: &[WorkflowInputView],
    execution: &ExecutionPlan,
) -> Vec<PreflightIssue> {
    let absent = execution.agent_profiles.iter().find_map(|agent_profile| {
        let starts = |step: &&ExecutionStep| {
            let mut seats = step.seats.iter();
            seats.any(|seat| seat.agent_profile == agent_profile.name && seat.picked.is_none())
        };
        let why = agent_profile.cannot_launch_in(execution.steps.iter().find(starts)?)?;
        Some(PreflightIssue {
            kind: PreflightIssueKind::Provider {
                provider: agent_profile.provider.to_string(),
                issue: why.code.clone(),
                binary: Some(agent_profile.provider.to_string()),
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
    let refused = run.limit.read().err().unwrap_or_default();
    let refused = refused.into_iter().map(PreflightIssue::from);
    missing.chain(absent).chain(refused).collect()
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
            paths(&yunta_domain::protected::RULES_OF_A_RUN)
        } else {
            Vec::new()
        },
        delivery_conditions: Vec::new(),
        changed_paths: Vec::new(),
        rejected_paths: Vec::new(),
    }
}
