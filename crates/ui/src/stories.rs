//! Screen stories covering every interactive screen and Plan Review moment in
//! [`crate::app::YuntaApp`].

use std::collections::BTreeMap;

use surco_core::{App, Glyphs, Motion, Posture, Screen, Stroke, View};
use yunta_domain::document::TokenTotals;
use yunta_domain::event::RunStatus;
use yunta_domain::id::{DecisionId, NodePath, RunId, SessionId};
use yunta_domain::knowledge::{KnowledgeMode, KnowledgeSourceKind, KnowledgeSourceSpec};
use yunta_protocol::views::{
    DaemonStatusView, NodeRouteView, ProviderStatusView, RouteView, RunView, UsageView,
    VoiceMessage, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};
use yunta_render::stories::sample_plan_review_decision;

use crate::app::{ScreenId, YuntaApp};
use crate::editor::WorkflowEditorState;
use crate::plan_review::PlanReviewState;
use crate::workspace_views::SettingsScope;

/// One named interactive UI screen story with its seeded [`YuntaApp`].
pub struct ScreenStory {
    pub name: &'static str,
    pub app: YuntaApp,
}

/// Builds a seeded [`YuntaApp`] containing representative runs, workflows,
/// providers, daemon status, voice activity, and a hydrated Plan Review gate.
#[must_use]
pub fn seeded_app() -> YuntaApp {
    let mut app = YuntaApp::new();
    app.bootstrapped = true;
    app.project_config_source = "version: 1\n".into();
    app.project_config_loaded = true;
    app.person_config_source = "version: 1\n".into();
    app.person_config_loaded = true;
    let run = RunView {
        id: RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap_or_else(|_| RunId::example()),
        revision: 4,
        workflow: "fragua".into(),
        status: RunStatus::Waiting,
        stop_reason: None,
        outcome: None,
        request: Some("Support global flag for workflow packs".into()),
        base_sha: "abc1234".into(),
        head_commit: "def5678".into(),
        branch: Some("feature/packs-global-flag".into()),
        route: RouteView {
            nodes: vec![
                NodeRouteView {
                    path: NodePath::parse("plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "agent".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "done".into(),
                    visits: 1,
                    parked_by: None,
                },
                NodeRouteView {
                    path: NodePath::parse("approve-plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "gate".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "waiting".into(),
                    visits: 1,
                    parked_by: Some(DecisionId::example()),
                },
            ],
        },
        tasks: Vec::new(),
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView {
            tokens: TokenTotals {
                uncached_input: 1200,
                cache_write: 400,
                cache_read: 8000,
                output: 350,
                weighted_tokens: 4100,
            },
            weighted_tokens: 4100,
            cap: 2_000_000,
            cache_hit_rate: 0.87,
        },
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
    };

    app.runs = vec![run.clone()];
    app.active_run = Some(run.clone());
    app.knowledge_sources = vec![KnowledgeSourceSpec {
        source_id: "org-standards".into(),
        kind: KnowledgeSourceKind::Git,
        location: "https://git.example.com/platform/standards.git".into(),
        git_ref: Some("main".into()),
        precedence: 950,
        mode: KnowledgeMode::Both,
        required: true,
        allowed_projects: Vec::new(),
        allowed_groups: Vec::new(),
        pinned_sha: Some("9f86d081884c7d659a2feaa0c55ad015a3bf4f1b".into()),
    }];
    app.workflows = vec![WorkflowSummaryView {
        name: "fragua".into(),
        place: WorkflowPlace::Project,
        description: "Adaptive software delivery workflow with proof.".into(),
        node_count: 11,
    }];
    let mut gates = BTreeMap::new();
    gates.insert(
        "kind".into(),
        vec!["bug".into(), "feature".into(), "cleanup".into()],
    );
    gates.insert(
        "depth".into(),
        vec!["quick".into(), "direct".into(), "thorough".into()],
    );
    app.workflow_details.insert(
        "fragua".into(),
        WorkflowSourceView {
            name: "fragua".into(),
            place: WorkflowPlace::Project,
            source: "version: 1\n".into(),
            revision: "sha256:0000".into(),
            inputs: vec!["request".into()],
            gates,
        },
    );
    let mut sample_dec = sample_plan_review_decision();
    sample_dec.run = run.id.clone();
    app.plan_review = Some(PlanReviewState::open(sample_dec));
    app.voice.push_back(VoiceMessage {
        run_id: run.id,
        session_id: SessionId::example(),
        seq: 1,
        kind: "voice".into(),
        text: "Drafting plan and checking base criteria.".into(),
    });
    app.daemon_status = Some(DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 120,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 1,
        socket_path: "/tmp/yunta.sock".into(),
        build_id: None,
        exe_path: None,
        active_clients: 1,
        failed_deliveries: 0,
    });
    app.providers = vec![ProviderStatusView {
        id: "codex".into(),
        binary: "codex".into(),
        available: true,
        hosts: vec!["api.openai.com".into()],
        loopback_ipc: false,
    }];
    app.metrics_summary = Some(yunta_domain::metrics::MetricsSummaryView {
        flow: Some(yunta_domain::metrics::FlowMetrics {
            total_runs: 12,
            running_runs: 2,
            waiting_runs: 1,
            finished_runs: 9,
            delivered_runs: 8,
            median_duration_ms: 42_000,
        }),
        quality_rework: Some(yunta_domain::metrics::QualityReworkMetrics {
            total_reroutes: 2,
            open_findings: 1,
            quarantined_flaky_tests: 0,
            clean_delivery_rate_bps: 8800,
        }),
        harness_health: Some(yunta_domain::metrics::HarnessHealthMetrics {
            confined_runs: 12,
            untrusted_gated_runs: 1,
            policy_refusals: 0,
            engine_faults: 0,
        }),
        economics: Some(yunta_domain::metrics::EconomicsMetrics {
            total_weighted_tokens: 180_000,
            total_cache_read_tokens: 640_000,
            avg_weighted_tokens_per_run: 15_000,
            estimated_cost_cents: 245,
        }),
    });
    app
}

/// Returns stories for all six screens plus Plan Review note and confirm moments.
#[must_use]
pub fn all_screen_stories() -> Vec<ScreenStory> {
    let base = seeded_app();

    let mut runs = base.clone();
    runs.screen = ScreenId::Runs;

    let mut start_form = base.clone();
    start_form.screen = ScreenId::StartForm;

    let mut run_map = base.clone();
    run_map.screen = ScreenId::RunMap;

    let mut plan_review = base.clone();
    plan_review.screen = ScreenId::PlanReview;

    let mut plan_note = base.clone();
    plan_note.screen = ScreenId::PlanReview;
    drop(plan_note.update(surco_core::Input::Key(Stroke::Char('n'))));

    let mut plan_confirm = base.clone();
    plan_confirm.screen = ScreenId::PlanReview;
    drop(plan_confirm.update(surco_core::Input::Key(Stroke::Char('1'))));

    let mut live_session = base.clone();
    live_session.screen = ScreenId::LiveSession;

    let mut daemon_status = base.clone();
    daemon_status.screen = ScreenId::DaemonStatus;

    let mut today = base.clone();
    today.screen = ScreenId::Today;
    today.posture = Posture::Web;

    let mut work = base.clone();
    work.screen = ScreenId::Work;
    work.posture = Posture::Web;

    let mut health = base.clone();
    health.screen = ScreenId::Health;
    health.posture = Posture::Web;

    let mut knowledge = base.clone();
    knowledge.screen = ScreenId::Knowledge;
    knowledge.posture = Posture::Web;

    let mut settings = base.clone();
    settings.screen = ScreenId::Settings;
    settings.settings_scope = SettingsScope::Project;
    settings.posture = Posture::Web;

    let mut editor = base;
    editor.screen = ScreenId::WorkflowEditor;
    editor.workflow_editor = Some(WorkflowEditorState::from_source(
        "fragua",
        include_str!("../../../packs/fragua/workflows/fragua.yaml"),
    ));

    vec![
        ScreenStory {
            name: "screen/runs",
            app: runs,
        },
        ScreenStory {
            name: "screen/start-form",
            app: start_form,
        },
        ScreenStory {
            name: "screen/run-map",
            app: run_map,
        },
        ScreenStory {
            name: "screen/plan-review",
            app: plan_review,
        },
        ScreenStory {
            name: "screen/plan-review-note",
            app: plan_note,
        },
        ScreenStory {
            name: "screen/plan-review-confirm",
            app: plan_confirm,
        },
        ScreenStory {
            name: "screen/live-session",
            app: live_session,
        },
        ScreenStory {
            name: "screen/daemon-status",
            app: daemon_status,
        },
        ScreenStory {
            name: "screen/today",
            app: today,
        },
        ScreenStory {
            name: "screen/work",
            app: work,
        },
        ScreenStory {
            name: "screen/health",
            app: health,
        },
        ScreenStory {
            name: "screen/knowledge",
            app: knowledge,
        },
        ScreenStory {
            name: "screen/settings",
            app: settings,
        },
        ScreenStory {
            name: "screen/workflow-editor",
            app: editor,
        },
    ]
}

/// Renders one story's [`Screen`] for a given host [`View`].
#[must_use]
pub fn render_story_screen(story: &ScreenStory, beside: bool, glyphs: Glyphs) -> Screen {
    let view = View {
        glyphs,
        motion: Motion::Still,
        posture: Posture::Terminal,
        beside,
    };
    story.app.view(&view)
}
