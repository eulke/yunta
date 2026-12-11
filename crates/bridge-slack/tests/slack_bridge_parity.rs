//! Slack bridge `Parity` test: verifies `/yunta note` writes the exact same
//! `decision_noted` event as CLI (differing only in `actor.via`), interactive
//! cards carry option buttons within Slack's budget, button clicks resolve
//! decisions, and unauthorized Slack users are rejected with `Forbidden`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tempfile::TempDir;
use yunta_bridge_slack::{format_decision_card, SlackBridge, SlackInboundEvent, SLACK_TEXT_LIMIT};
use yunta_client::http::HttpClient;
use yunta_domain::document::Part;
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::{OptionId, Timestamp};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    DecisionGetParams, DecisionNoteParams, Role, RunRequest, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;

const SLACK_CFG: &str = r#"version: 1
runners:
  builder:
    provider: codex
    model: gpt-5.3-codex
"#;

const SLACK_WF: &str = r#"version: 1
description: Plan gate for Slack bridge parity
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Draft implementation plan.
    outputs: { tasks: tasks }
  approve:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - { id: approve, label: Approve }
      - { id: revise, label: Revise, to: plan, max: 2 }
"#;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn setup_repo() -> (TempDir, Arc<Dispatcher>) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "hello\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), SLACK_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/review.yaml"), SLACK_WF).unwrap();

    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@yunta.invalid"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = std::process::Command::new("git")
            .current_dir(&project)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }

    let forge = Arc::new(InMemoryForge::new());
    let engine =
        Arc::new(Engine::open(project, person, data.clone(), forge, fixed_clock(), true).unwrap());
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let disp = Arc::new(Dispatcher::new(
        engine,
        data.join("daemon.sock"),
        "admin".into(),
    ));
    (tmp, disp)
}

#[tokio::test]
async fn slack_bridge_note_matches_cli_and_enforces_user_allowlist() {
    let (_tmp_a, disp_a) = setup_repo();
    let (_tmp_b, disp_b) = setup_repo();

    let srv_a = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp_a.clone())
        .await
        .unwrap();
    let srv_b = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp_b.clone())
        .await
        .unwrap();

    let tok_a = disp_a
        .tokens()
        .create(&TokenCreateParams {
            name: "alice".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let tok_b = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "alice".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let req = RunRequest {
        workflow: "review".into(),
        request: Some("Add feature".into()),
        inputs: BTreeMap::new(),
        gates: BTreeMap::new(),
        ask_always: false,
        base: None,
        with_changes: false,
        runners: BTreeMap::new(),
        idempotency_key: Some("slack-parity-1".into()),
    };

    // Run A: CLI note.
    let mut cli_a = HttpClient::connect(
        &srv_a.local_addr().to_string(),
        &tok_a,
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();
    let run_a: RunView = cli_a.call("run.start", &req).await.unwrap();
    let dec_a = run_a.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let _: DecisionView = cli_a
        .call(
            "decision.note",
            &DecisionNoteParams {
                run_id: run_a.id.clone(),
                decision_id: dec_a,
                part: Part::Plan,
                passage: None,
                text: "Tighter scope.".into(),
            },
        )
        .await
        .unwrap();

    // Run B: Slack card + unauthorized rejection + `/yunta note` + button click.
    let mut cli_b = HttpClient::connect(
        &srv_b.local_addr().to_string(),
        &tok_b,
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();
    let run_b: RunView = cli_b.call("run.start", &req).await.unwrap();
    let dec_b = run_b.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let dec_view: DecisionView = cli_b
        .call(
            "decision.get",
            &DecisionGetParams {
                run_id: run_b.id.clone(),
                decision_id: dec_b.clone(),
            },
        )
        .await
        .unwrap();

    let card = format_decision_card(&dec_view);
    assert!(card.markdown_body.len() <= SLACK_TEXT_LIMIT);
    assert_eq!(card.buttons.len(), 2);

    let mut slack = SlackBridge::connect(
        &srv_b.local_addr().to_string(),
        &tok_b,
        ["U_ALICE".to_string()],
    )
    .await
    .unwrap();

    // Unauthorized user must be rejected with Forbidden.
    let denied = slack
        .handle_inbound(SlackInboundEvent::BlockAction {
            slack_user: "U_INTRUDER".into(),
            run_id: run_b.id.clone(),
            decision_id: dec_b.clone(),
            option: OptionId::parse("approve").unwrap(),
        })
        .await
        .unwrap_err();
    assert_eq!(denied.code, ErrorCode::Forbidden);

    // Authorized user posts `/yunta note 1-2@plan Tighter scope.`.
    slack
        .handle_inbound(SlackInboundEvent::SlashCommand {
            slack_user: "U_ALICE".into(),
            run_id: run_b.id.clone(),
            decision_id: None,
            text: "/yunta note plan Tighter scope.".into(),
        })
        .await
        .unwrap();

    let evs_a = disp_a.engine().events_for_run(&run_a.id).unwrap();
    let evs_b = disp_b.engine().events_for_run(&run_b.id).unwrap();
    let noted_a = evs_a
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionNoted { .. }))
        .expect("CLI DecisionNoted");
    let noted_b = evs_b
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionNoted { .. }))
        .expect("Slack DecisionNoted");
    assert_eq!(noted_a.actor.via, Surface::Cli);
    assert_eq!(noted_b.actor.via, Surface::Bridge);
    match (&noted_a.body, &noted_b.body) {
        (
            EventBody::DecisionNoted {
                part: pa,
                passage: psa,
                text: ta,
                ..
            },
            EventBody::DecisionNoted {
                part: pb,
                passage: psb,
                text: tb,
                ..
            },
        ) => {
            assert_eq!(pa, pb);
            assert_eq!(psa, psb);
            assert_eq!(ta, tb);
        }
        other => panic!("unexpected bodies: {other:?}"),
    }

    // Authorized user clicks Approve button -> run finishes.
    slack
        .handle_inbound(SlackInboundEvent::BlockAction {
            slack_user: "U_ALICE".into(),
            run_id: run_b.id.clone(),
            decision_id: dec_b,
            option: OptionId::parse("approve").unwrap(),
        })
        .await
        .unwrap();
    let finished = disp_b.engine().get_run(&run_b.id).unwrap();
    assert_eq!(finished.status, yunta_domain::event::RunStatus::Finished);

    srv_a.stop().await;
    srv_b.stop().await;
}
