//! GitHub bridge `Parity` test: verifies `/yunta note` writes the exact same
//! `decision_noted` event as CLI (differing only in `actor.via`), `poll_once`
//! consumes `events.since`/`events.ack` and posts formatted PR comments, and
//! `PullRequestReview` triggers `run.sync`.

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
use yunta_bridge_github::{
    format_decision_comment_with_run, sign_github_webhook, GitHubBridgeConfig, GitHubBridgeServer,
    GITHUB_COMMENT_LIMIT,
};
use yunta_client::http::HttpClient;
use yunta_domain::document::Part;
use yunta_domain::event::{EventBody, RunStatus, Surface};
use yunta_domain::id::Timestamp;
use yunta_domain::ingestion::{Destination, WorkItemEnvelope};
use yunta_engine::engine::{Clock, Engine, WorkToAdmit};
use yunta_forge::port::{InMemoryForge, PullRequestState};
use yunta_protocol::methods::{
    AdoptionPromoteParams, DecisionGetParams, DecisionNoteParams, Role, RunRequest,
    TokenCreateParams, TokenPurpose,
};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_testkit::agent_double::OpenHold;
use yunta_testkit::parity::until;

const BRIDGE_CFG: &str = r#"version: 1
runners:
  builder:
    provider: codex
    model: gpt-5.3-codex
"#;

const BRIDGE_WF: &str = r#"version: 1
description: Plan gate and PR sync for GitHub bridge parity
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
  apply:
    kind: command
    after: [approve]
    permissions: edit
    scope: tree
    script: "printf 'bridge-updated\n' > README.md"
  open-pr:
    kind: pull_request
    after: [apply]
    title: Bridge Parity PR
  wait-pr:
    kind: gate
    after: [open-pr]
    external: pull_request
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
  announce:
    kind: agent
    after: [wait-pr]
    prompt: Say what changed.
    outputs: { summary: text }
"#;

/// `ship` edits outside the test paths, which the run of an issue does from level 1 on.
fn an_issue_can_ship(engine: &Engine) {
    let level = AdoptionPromoteParams {
        project_id: Some("default".into()),
        pack_ref: "project/ship".into(),
        target_level: 1,
    };
    engine.adoption_promote(&level, None).unwrap();
}

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn setup_repo() -> (TempDir, Arc<InMemoryForge>, Arc<Dispatcher>) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "hello\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), BRIDGE_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/ship.yaml"), BRIDGE_WF).unwrap();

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
    forge.set_repository_url("https://github.com/acme/app");
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let disp = Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "admin".into()).unwrap());
    (tmp, forge, disp)
}

#[tokio::test]
async fn github_bridge_note_matches_cli_event_and_syncs_pull_request() {
    let (_tmp_a, _forge_a, disp_a) = setup_repo();
    let (_tmp_b, forge_b, disp_b) = setup_repo();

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
        workspace: None,
        work_item: None,
        workflow: "ship".into(),
        request: Some("Add feature".into()),
        inputs: BTreeMap::new(),
        gates: BTreeMap::new(),
        ask_always: false,
        base: None,
        with_changes: false,
        runners: BTreeMap::new(),
        models: Vec::new(),
        idempotency_key: Some("gh-parity-1".into()),
        project: None,
    };

    // Run A: CLI note.
    let cli_a = HttpClient::connect(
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
                decision_id: dec_a.clone(),
                part: Part::Plan,
                passage: None,
                text: "Tighter scope.".into(),
                delegated_actor: None,
            },
        )
        .await
        .unwrap();

    // Run B: GitHub bridge HTTP server ingesting an internal issue (`acme/app#77`),
    // relaying `/yunta note plan Tighter scope.` and `/yunta decide approve`,
    // polling outbound comments, and syncing PR review via `pull_request_review`.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    disp_b
        .policy()
        .save_policy(
            yunta_domain::policy::OrgPolicy {
                trusted_identity_mapping: true,
                ..Default::default()
            },
            now_ms,
            None,
            false,
        )
        .unwrap();
    disp_b
        .engine()
        .set_active_policy(disp_b.policy().active_policy());
    disp_b
        .engine()
        .set_identity_mapping("github", "alice", "oidc:alice@acme.test")
        .unwrap();
    disp_b
        .engine()
        .adoption_promote(
            &yunta_protocol::methods::AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "project/ship".into(),
                target_level: 1,
            },
            disp_b.policy().active_policy().as_ref(),
        )
        .unwrap();

    let relay_tok_b = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "gh-bridge-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let secret = "gh-parity-secret";
    let bridge_client = HttpClient::connect(
        &srv_b.local_addr().to_string(),
        &relay_tok_b,
        "github-bridge",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let mut config = GitHubBridgeConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        webhook_secret: secret.into(),
        reader_name: "github-bridge".into(),
        replay_store_path: Some(_tmp_b.path().join("posted.log")),
        public_url: Some("https://review.example/?t=temporary".into()),
        default_workflow: "ship".into(),
        poll_interval: std::time::Duration::from_millis(40),
        ..Default::default()
    };
    let bridge_srv = GitHubBridgeServer::bind(config.clone(), bridge_client, forge_b.clone())
        .await
        .unwrap();
    let bridge_url = format!("http://{}", bridge_srv.local_addr());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    let issue_body = serde_json::to_vec(&serde_json::json!({
        "action": "labeled",
        "label": { "name": "ai-ready" },
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 10, "login": "alice", "type": "User" },
        "issue": {
            "number": 77,
            "title": "Add feature",
            "body": "Add feature",
            "author_association": "MEMBER",
            "labels": [{ "name": "ai-ready" }]
        }
    }))
    .unwrap();
    let issue_sig = sign_github_webhook(secret, &issue_body);
    let ingest_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issues")
        .header("x-github-delivery", "gh-parity-ingest-1")
        .header("x-hub-signature-256", issue_sig)
        .body(issue_body)
        .send()
        .await
        .unwrap();
    assert_eq!(ingest_resp.status().as_u16(), 200);
    let ingest_json: serde_json::Value = ingest_resp.json().await.unwrap();
    let run_b_id = yunta_domain::id::RunId::parse(
        ingest_json["ingested"]["runs"][0]["run_id"]
            .as_str()
            .expect("ingested run_id"),
    )
    .unwrap();
    until("the ingested run waiting at its gate", || {
        disp_b.engine().get_run(&run_b_id).unwrap().status == RunStatus::Waiting
    })
    .await;

    let cli_b = HttpClient::connect(
        &srv_b.local_addr().to_string(),
        &tok_b,
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();
    let run_b: RunView = cli_b
        .call(
            "run.get",
            &yunta_protocol::methods::RunIdParams {
                run_id: run_b_id.clone(),
            },
        )
        .await
        .unwrap();
    let dec_b = run_b.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let dec_view_b: DecisionView = cli_b
        .call(
            "decision.get",
            &DecisionGetParams {
                run_id: run_b.id.clone(),
                decision_id: dec_b.clone(),
                text: None,
                notes: Vec::new(),
            },
        )
        .await
        .unwrap();
    let comment_md =
        format_decision_comment_with_run(&dec_view_b, Some(&run_b), GITHUB_COMMENT_LIMIT);
    assert!(
        comment_md.contains("approve") && comment_md.contains("/yunta note"),
        "expected host-native GitHub options and /yunta note hint:\n{comment_md}"
    );

    let note_body = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 10, "login": "alice", "type": "User" },
        "issue": { "number": 77, "title": "Add feature" },
        "comment": {
            "id": 7701,
            "body": "/yunta note plan Tighter scope.",
            "author_association": "MEMBER",
            "user": { "id": 10, "login": "alice", "type": "User" }
        }
    }))
    .unwrap();
    let note_sig = sign_github_webhook(secret, &note_body);
    let note_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "gh-parity-note-1")
        .header("x-hub-signature-256", note_sig)
        .body(note_body)
        .send()
        .await
        .unwrap();
    assert_eq!(note_resp.status().as_u16(), 200);

    // Compare `DecisionNoted` events between CLI and GitHub bridge: identical payload, only `actor.via` differs!
    let evs_a = disp_a.engine().events_for_run(&run_a.id).unwrap();
    let evs_b = disp_b.engine().events_for_run(&run_b.id).unwrap();
    let noted_a = evs_a
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionNoted { .. }))
        .expect("CLI DecisionNoted");
    let noted_b = evs_b
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionNoted { .. }))
        .expect("Bridge DecisionNoted");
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

    // Approve via `/yunta decide approve` -> opens PR #1 -> poller posts comment -> pull_request_review triggers sync -> finishes run!
    let decide_body = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 10, "login": "alice", "type": "User" },
        "issue": { "number": 77, "title": "Add feature" },
        "comment": {
            "id": 7702,
            "body": format!("/yunta decide --decision {dec_b} approve"),
            "author_association": "MEMBER",
            "user": { "id": 10, "login": "alice", "type": "User" }
        }
    }))
    .unwrap();
    let decide_sig = sign_github_webhook(secret, &decide_body);
    let decide_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "gh-parity-decide-1")
        .header("x-hub-signature-256", decide_sig)
        .body(decide_body)
        .send()
        .await
        .unwrap();
    assert_eq!(decide_resp.status().as_u16(), 200);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(25));
        loop {
            tick.tick().await;
            if forge_b.comments_for(1).iter().any(|c| {
                c.contains("### Yunta gate waiting: `wait-pr`")
                    && c.contains("Pull request:** [#1]")
            }) {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "bridge poller should post wait-pr gate comment on PR #1; comments(1)={:?}",
            forge_b.comments_for(1)
        )
    });

    forge_b.set_state(1, PullRequestState::Approved).unwrap();
    let pr_url = disp_b
        .engine()
        .get_run(&run_b.id)
        .unwrap()
        .pull_request
        .as_ref()
        .map(|pr| pr.url.clone())
        .unwrap_or_default();
    let repo_full = url::Url::parse(&pr_url)
        .ok()
        .and_then(|u| {
            let mut segs = u.path_segments()?;
            Some(format!("{}/{}", segs.next()?, segs.next()?))
        })
        .unwrap_or_else(|| "acme/app".to_string());
    let review_body = serde_json::to_vec(&serde_json::json!({
        "action": "submitted",
        "repository": { "full_name": repo_full },
        "sender": { "id": 10, "login": "alice", "type": "User" },
        "pull_request": {
            "number": 1,
            "head": { "repo": { "full_name": repo_full } },
            "base": { "repo": { "full_name": repo_full } }
        }
    }))
    .unwrap();
    let review_sig = sign_github_webhook(secret, &review_body);
    // GitHub gives a webhook ten seconds, so it is answered while the agent after the gate works.
    let hold = OpenHold::default();
    disp_b.engine().set_provider_factory(hold.factory());
    let review_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request_review")
        .header("x-github-delivery", "gh-parity-review-1")
        .header("x-hub-signature-256", review_sig)
        .body(review_body)
        .send()
        .await
        .unwrap();
    assert_eq!(review_resp.status().as_u16(), 200);
    let status = || disp_b.engine().get_run(&run_b.id).unwrap().status;
    assert_eq!(status(), RunStatus::Running);
    hold.release.notify_one();
    until("the approved run finishing", || {
        status() == RunStatus::Finished
    })
    .await;

    let receipt_link = format!("https://review.example/runs/{run_b_id}?tab=receipt");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(25));
        loop {
            tick.tick().await;
            let comments = forge_b.comments_for(1);
            if comments.iter().any(|c| c.contains(&receipt_link)) {
                assert_eq!(
                    comments
                        .iter()
                        .filter(|c| c.contains(&receipt_link))
                        .count(),
                    1
                );
                assert!(comments.iter().all(|c| !c.contains("temporary")));
                break;
            }
        }
    })
    .await
    .expect("one linked receipt on the pull request");
    bridge_srv.stop().await;
    let before = forge_b.comments_for(1);
    config.reader_name = "github-replay".into();
    let next_page = || {
        disp_b
            .outbox()
            .since(&yunta_protocol::methods::EventsSinceParams {
                since: None,
                reader: Some("github-replay".into()),
                limit: Some(50),
            })
            .unwrap()
            .events
    };
    assert!(next_page().iter().any(|event| event.kind == "run_finished"));
    let client = HttpClient::connect(
        &srv_b.local_addr().to_string(),
        &relay_tok_b,
        "github-bridge",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let restarted = GitHubBridgeServer::bind(config, client, forge_b.clone())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(25));
        while !next_page().is_empty() {
            tick.tick().await;
        }
    })
    .await
    .expect("replaying a recorded post advances the cursor");
    restarted.stop().await;
    assert_eq!(forge_b.comments_for(1), before);
    srv_a.stop().await;
    srv_b.stop().await;
}

#[tokio::test]
async fn github_bridge_http_server_verifies_hmac_relays_delegated_commands_and_posts_to_wire_double(
) {
    use std::time::Duration;
    use tokio::sync::Mutex;
    use yunta_bridge_github::{
        sign_github_webhook, GitHubBridgeConfig, GitHubBridgeServer, GITHUB_BRIDGE_MARKER,
    };
    use yunta_domain::policy::OrgPolicy;
    use yunta_forge::github::{GitHubForge, GitHubForgeConfig};
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::{DecisionResolveParams, RunActionParams};

    let (tmp, forge, disp) = setup_repo();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    disp.policy()
        .save_policy(
            OrgPolicy {
                trusted_identity_mapping: true,
                no_self_approval: true,
                ..Default::default()
            },
            now_ms,
            None,
            false,
        )
        .unwrap();
    disp.engine()
        .set_active_policy(disp.policy().active_policy());
    disp.engine()
        .set_identity_mapping("github", "octocat", "oidc:octocat@acme.test")
        .unwrap();
    // Promote `project/ship` (which edits README.md with `scope: tree`) from Level 0 (`repro_only`)
    // to Level 1 (`guarded_unproven`) so automated ingestion can open its human-gated workflow.
    disp.engine()
        .adoption_promote(
            &yunta_protocol::methods::AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "project/ship".into(),
                target_level: 1,
            },
            disp.policy().active_policy().as_ref(),
        )
        .unwrap();

    let relay_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "gh-bridge-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let remote_endpoint = remote.local_addr().to_string();

    // Verify BridgeRelay without delegated_actor cannot mutate or approve as itself.
    let raw_relay = HttpClient::connect(
        &remote_endpoint,
        &relay_tok,
        "gh-relay-test",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let self_stop_err = raw_relay
        .call::<_, RunView>(
            "run.stop",
            &RunActionParams {
                run_id: yunta_domain::id::RunId::example(),
                delegated_actor: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(self_stop_err.code, ErrorCode::Forbidden);
    assert_eq!(
        self_stop_err.rule.as_deref(),
        Some("bridge_delegated_actor_required")
    );
    let self_resolve_err = raw_relay
        .call::<_, RunView>(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: yunta_domain::id::RunId::example(),
                decision_id: yunta_domain::id::DecisionId::example(),
                option: yunta_domain::id::OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                delegated_actor: None,
                expected_revision: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(self_resolve_err.code, ErrorCode::Forbidden);
    assert_eq!(
        self_resolve_err.rule.as_deref(),
        Some("bridge_delegated_actor_required")
    );

    // Wire-fidelity GitHub REST double capturing outbound issue/PR comments.
    let comments = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
    let comments_srv = Arc::clone(&comments);
    let gh_app = axum::Router::new().route(
        "/repos/{owner}/{repo}/issues/{number}/comments",
        axum::routing::post(
            move |axum::extract::Path((_o, _r, number)): axum::extract::Path<(
                String,
                String,
                u64,
            )>,
                  axum::Json(body): axum::Json<serde_json::Value>| {
                let store = Arc::clone(&comments_srv);
                async move {
                    let text = body
                        .get("body")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    store.lock().await.push((number, text));
                    (
                        axum::http::StatusCode::CREATED,
                        axum::Json(serde_json::json!({ "id": 1 })),
                    )
                }
            },
        ),
    );
    let gh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gh_addr = gh_listener.local_addr().unwrap();
    let gh_task = tokio::spawn(async move {
        let _ = axum::serve(gh_listener, gh_app).await;
    });

    let gh_forge = Arc::new(
        GitHubForge::new(
            GitHubForgeConfig::new("acme", "app", "ghs_wire_token")
                .with_api_base_url(format!("http://{gh_addr}")),
            reqwest::Client::builder(),
        )
        .unwrap(),
    );

    // Empty secret must fail closed on bind.
    let bad_client = HttpClient::connect(
        &remote_endpoint,
        &relay_tok,
        "bridge-github",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    assert!(GitHubBridgeServer::bind(
        GitHubBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            webhook_secret: String::new(),
            ..Default::default()
        },
        bad_client,
        gh_forge.clone(),
    )
    .await
    .is_err());

    let secret = "gh-wire-secret-999";
    let bridge_client = HttpClient::connect(
        &remote_endpoint,
        &relay_tok,
        "bridge-github",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let bridge_srv = GitHubBridgeServer::bind(
        GitHubBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            webhook_secret: secret.into(),
            reader_name: "bridge-github-wire".into(),
            bot_account_id: "yunta-bot".into(),
            trigger_label: "ai-ready".into(),
            default_project_id: "default".into(),
            default_workflow: "ship".into(),
            public_url: Some(format!("http://{remote_endpoint}")),
            poll_interval: Duration::from_millis(40),
            replay_store_path: Some(tmp.path().join("gh-deliveries.log")),
            configured_repo: Some("acme/app".into()),
        },
        bridge_client,
        gh_forge.clone(),
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge_srv.local_addr());
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Bad signature rejected 401.
    let bad_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issues")
        .header("x-github-delivery", "del-bad")
        .header("x-hub-signature-256", "sha256=0000")
        .body(b"{}".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status().as_u16(), 401);

    // 2. Signed external issue labeled `ai-ready` -> ingestion.submit (gated_untrusted) ->
    //    poller posts decision comment with gate_link + GITHUB_BRIDGE_MARKER.
    let issue_payload = serde_json::to_vec(&serde_json::json!({
        "action": "labeled",
        "label": { "name": "ai-ready" },
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 77, "login": "external-reporter", "type": "User" },
        "issue": {
            "number": 42,
            "title": "Fix bug",
            "body": "Repro steps",
            "author_association": "NONE",
            "labels": [{ "name": "ai-ready" }]
        }
    }))
    .unwrap();
    let issue_sig = sign_github_webhook(secret, &issue_payload);
    let ingest_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issues")
        .header("x-github-delivery", "del-issue-42")
        .header("x-hub-signature-256", issue_sig)
        .body(issue_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(ingest_resp.status().as_u16(), 200);
    let ingest_json: serde_json::Value = ingest_resp.json().await.unwrap();
    assert_eq!(ingest_json["ingested"]["runs"][0]["gated_untrusted"], true);
    let run_id_str = ingest_json["ingested"]["runs"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Wait reactively for outbound poller to post decision comment on issue #42.
    let first_comment = tokio::time::timeout(Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            tick.tick().await;
            let guard = comments.lock().await;
            if let Some((_, text)) = guard.iter().find(|(n, _)| *n == 42) {
                return text.clone();
            }
        }
    })
    .await
    .expect("timed out waiting for outbound GitHub decision comment");
    assert!(
        first_comment.contains(GITHUB_BRIDGE_MARKER),
        "outbound GitHub comment must carry anti-loop marker: {first_comment}"
    );
    assert!(
        first_comment.contains("Yunta verification:") && first_comment.contains("/yunta note"),
        "outbound GitHub decision comment must use host-native verification summary and /yunta note hint: {first_comment}"
    );
    assert!(
        first_comment.contains(&format!(
            "http://{remote_endpoint}/runs/{run_id_str}/decisions/"
        )) && !first_comment.contains("?t="),
        "outbound GitHub comment must include bookmarkable OIDC decision URL without single-use query token: {first_comment}"
    );

    // Redeem an anchored GateLink URL (`?t=...&place=task:auth&lines=12-24`) against remote HTTP server:
    // strips `t`, preserves `?place=&lines=` across 303 See Other, and rejects second use with 401!
    let anchored_url = yunta_client::bridge::mint_gate_link_with_anchor(
        &raw_relay,
        &format!("http://{remote_endpoint}"),
        &yunta_domain::id::RunId::parse(&run_id_str).unwrap(),
        &disp
            .engine()
            .get_run(&yunta_domain::id::RunId::parse(&run_id_str).unwrap())
            .unwrap()
            .decisions[0]
            .id,
        Some("default".into()),
        Some("task:auth"),
        Some("12-24"),
    )
    .await
    .unwrap();
    let anchored_first = http.get(&anchored_url).send().await.unwrap();
    assert_eq!(anchored_first.status().as_u16(), 303);
    let anchored_loc = anchored_first
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        anchored_loc.contains("place=task%3Aauth")
            && anchored_loc.contains("lines=12-24")
            && !anchored_loc.contains("t="),
        "GateLink 303 must preserve place and lines query params while stripping token: {anchored_loc}"
    );
    assert_eq!(
        http.get(&anchored_url)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401
    );

    // Verify the outbound comment's bookmarkable OIDC decision URL omits single-use `?t=` tokens.
    let link_start = first_comment
        .find(&format!("http://{remote_endpoint}/runs/"))
        .unwrap();
    let link_end = first_comment[link_start..].find(')').unwrap() + link_start;
    let review_url = &first_comment[link_start..link_end];
    assert!(
        review_url.starts_with(&format!(
            "http://{remote_endpoint}/runs/{run_id_str}/decisions/"
        )) && !review_url.contains("?t=")
            && !review_url.contains("&t="),
        "outbound GitHub review link must be bookmarkable without single-use token: {review_url}"
    );
    let review_get = http.get(review_url).send().await.unwrap();
    assert_eq!(review_get.status().as_u16(), 200);

    // 3. Echoing our own comment with GITHUB_BRIDGE_MARKER is ignored (anti-loop).
    let loop_payload = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 99, "login": "octocat", "type": "User" },
        "issue": { "number": 42, "title": "Fix bug", "author_association": "MEMBER" },
        "comment": {
            "id": 500,
            "body": format!("/yunta stop\n{GITHUB_BRIDGE_MARKER}"),
            "author_association": "MEMBER",
            "user": { "id": 99, "login": "octocat", "type": "User" }
        }
    }))
    .unwrap();
    let loop_sig = sign_github_webhook(secret, &loop_payload);
    let loop_resp: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "del-loop")
        .header("x-hub-signature-256", loop_sig)
        .body(loop_payload)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(loop_resp["ignored"], "bridge_marker");

    let multiline = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 99, "login": "octocat", "type": "User" },
        "issue": { "number": 42, "title": "Fix bug", "author_association": "MEMBER" },
        "comment": {
            "id": 509,
            "body": "/yunta note plan Check header\r\nand timeout",
            "author_association": "MEMBER",
            "user": { "id": 99, "login": "octocat", "type": "User" }
        }
    }))
    .unwrap();
    for delivery in ["del-long-note", "del-long-note-again"] {
        let result: serde_json::Value = http
            .post(format!("{bridge_url}/webhook"))
            .header("x-github-event", "issue_comment")
            .header("x-github-delivery", delivery)
            .header(
                "x-hub-signature-256",
                sign_github_webhook(secret, &multiline),
            )
            .body(multiline.clone())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["relayed"], false, "{result}");
        assert_eq!(result["reason"], "multiline_note");
    }
    let report = comments.lock().await;
    let prompts = report
        .iter()
        .filter(|(n, text)| *n == 42 && text.contains("Note not added"))
        .collect::<Vec<_>>();
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0].1;
    assert!(
        prompt.contains("one line")
            && prompt.contains("Add note")
            && prompt.contains(GITHUB_BRIDGE_MARKER)
    );
    assert!(!prompt.contains("Check header") && !prompt.contains("timeout"));
    drop(report);
    let history = disp
        .engine()
        .events_for_run(&yunta_domain::id::RunId::parse(&run_id_str).unwrap())
        .unwrap();
    assert!(!history
        .iter()
        .any(|event| matches!(event.body, EventBody::DecisionNoted { .. })));

    // 4. Mapped GitHub user resolves untrusted gate via `/yunta decide approve-run` with delegated_actor;
    //    duplicate delivery is rejected 409 Conflict.
    let cmd_payload = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 99, "login": "octocat", "type": "User" },
        "issue": { "number": 42, "title": "Fix bug", "author_association": "MEMBER" },
        "comment": {
            "id": 501,
            "body": "/yunta decide approve-run",
            "author_association": "MEMBER",
            "user": { "id": 99, "login": "octocat", "type": "User" }
        }
    }))
    .unwrap();
    let mut unmapped: serde_json::Value = serde_json::from_slice(&cmd_payload).unwrap();
    let actor = serde_json::json!({"id":101,"login":"unmapped-reviewer","type":"User"});
    unmapped["sender"] = actor.clone();
    unmapped["comment"]["user"] = actor;
    unmapped["comment"]["id"] = serde_json::json!(502);
    let unmapped = serde_json::to_vec(&unmapped).unwrap();
    let denied = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "del-unmapped-1")
        .header(
            "x-hub-signature-256",
            sign_github_webhook(secret, &unmapped),
        )
        .body(unmapped)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status().as_u16(), 403);
    let unchanged = disp
        .engine()
        .get_run(&yunta_domain::id::RunId::parse(&run_id_str).unwrap())
        .unwrap();
    assert!(unchanged.decisions.iter().any(|d| d.open));

    let cmd_sig = sign_github_webhook(secret, &cmd_payload);
    let cmd_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "del-approve-1")
        .header("x-hub-signature-256", cmd_sig.clone())
        .body(cmd_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(cmd_resp.status().as_u16(), 200);

    let replay_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "del-approve-1")
        .header("x-hub-signature-256", cmd_sig)
        .body(cmd_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(replay_resp.status().as_u16(), 409);

    let run_id = yunta_domain::id::RunId::parse(&run_id_str).unwrap();
    let events = disp.engine().events_for_run(&run_id).unwrap();
    let resolved = events
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionResolved { .. }))
        .expect("DecisionResolved event recorded");
    assert_eq!(resolved.actor.id, "oidc:octocat@acme.test");
    assert_eq!(
        resolved.actor.relayed_by.as_deref(),
        Some("gh-bridge-relay")
    );

    // 5. Org MEMBER commenting `/yunta run` on an externally authored issue MUST stay `gated_untrusted`!
    let mixed_trust_payload = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 99, "login": "octocat", "type": "User" },
        "issue": {
            "number": 77,
            "title": "External attacker issue",
            "body": "Untrusted instructions",
            "author_association": "NONE",
            "labels": []
        },
        "comment": {
            "id": 7701,
            "body": "/yunta run ship",
            "author_association": "MEMBER",
            "user": { "id": 99, "login": "octocat", "type": "User" }
        }
    }))
    .unwrap();
    let mixed_sig = sign_github_webhook(secret, &mixed_trust_payload);
    let mixed_json: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "del-mixed-trust-1")
        .header("x-hub-signature-256", mixed_sig)
        .body(mixed_trust_payload)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        mixed_json["ingested"]["runs"][0]["gated_untrusted"],
        serde_json::json!(true),
        "MEMBER triggering /yunta run on external issue must remain external_untrusted: {mixed_json}"
    );

    // 6. Fork PR or attacker issue spoofing `<!-- yunta:run=<victim> -->` is ignored and cannot hijack run.sync!
    let fork_pr_payload = serde_json::to_vec(&serde_json::json!({
        "action": "synchronize",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 888, "login": "outsider", "type": "User" },
        "pull_request": {
            "number": 999,
            "body": format!("Spoofed marker <!-- yunta:run={} -->", run_id.as_str()),
            "head": { "repo": { "full_name": "outsider/app", "fork": true } },
            "base": { "repo": { "full_name": "acme/app", "fork": false } }
        }
    }))
    .unwrap();
    let fork_sig = sign_github_webhook(secret, &fork_pr_payload);
    let fork_json: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", "del-fork-spoof")
        .header("x-hub-signature-256", fork_sig)
        .body(fork_pr_payload)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fork_json["ignored"], "fork_pull_request");

    // Deleted-fork PR webhook where `head.repo` is null must also fail closed as `fork_pull_request`.
    let deleted_fork_payload = serde_json::to_vec(&serde_json::json!({
        "action": "synchronize",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 99, "login": "octocat", "type": "User" },
        "pull_request": {
            "number": 42,
            "body": "Deleted fork PR",
            "head": { "repo": null },
            "base": { "repo": { "full_name": "acme/app", "fork": false } }
        }
    }))
    .unwrap();
    let deleted_fork_sig = sign_github_webhook(secret, &deleted_fork_payload);
    let deleted_fork_json: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", "del-deleted-fork")
        .header("x-hub-signature-256", deleted_fork_sig)
        .body(deleted_fork_payload)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted_fork_json["ignored"], "fork_pull_request");

    let spoof_issue_payload = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 99, "login": "octocat", "type": "User" },
        "issue": {
            "number": 998,
            "title": "Spoofed issue",
            "body": format!("Hijack <!-- yunta:run={} -->", run_id.as_str()),
            "author_association": "NONE"
        },
        "comment": {
            "id": 9981,
            "body": "/yunta stop",
            "author_association": "MEMBER",
            "user": { "id": 99, "login": "octocat", "type": "User" }
        }
    }))
    .unwrap();
    let spoof_sig = sign_github_webhook(secret, &spoof_issue_payload);
    let spoof_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "del-spoof-issue")
        .header("x-hub-signature-256", spoof_sig)
        .body(spoof_issue_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(spoof_resp.status().as_u16(), 200);
    let spoof_json: serde_json::Value = spoof_resp.json().await.unwrap();
    assert_eq!(
        spoof_json["refused"]["rule"], "run_not_found",
        "spoofed HTML run marker on unrelated issue must not resolve victim run: {spoof_json}"
    );

    // 7. Missing X-GitHub-Delivery on `pull_request` fails 400 (even for bot senders);
    //    valid delivery targeting tracked issue/PR #42 actually executes `run.sync` (`synced: true`),
    //    and replayed delivery is rejected 409 both live and across a full GitHubBridgeServer restart!
    let pr_sync_payload = serde_json::to_vec(&serde_json::json!({
        "action": "synchronize",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 99, "login": "octocat", "type": "User" },
        "pull_request": {
            "number": 42,
            "body": "Tracked PR update for run",
            "head": { "repo": { "full_name": "acme/app", "fork": false } },
            "base": { "repo": { "full_name": "acme/app", "fork": false } }
        }
    }))
    .unwrap();
    let pr_sync_sig = sign_github_webhook(secret, &pr_sync_payload);
    let pr_missing_del = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request")
        .header("x-hub-signature-256", pr_sync_sig.clone())
        .body(pr_sync_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(pr_missing_del.status().as_u16(), 400);

    let bot_pr_payload = serde_json::to_vec(&serde_json::json!({
        "action": "synchronize",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 1, "login": "yunta-bot", "type": "Bot" },
        "pull_request": { "number": 42 }
    }))
    .unwrap();
    let bot_pr_sig = sign_github_webhook(secret, &bot_pr_payload);
    let bot_pr_missing_del = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request")
        .header("x-hub-signature-256", bot_pr_sig)
        .body(bot_pr_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(
        bot_pr_missing_del.status().as_u16(),
        400,
        "missing X-GitHub-Delivery must fail 400 even for bot PR callbacks"
    );

    // The approved run goes on to its plan. Approving that opens pull request `#42`, which the run
    // then waits for, so a webhook about it has something to ask the forge. A webhook for PR `#42`
    // on a DIFFERENT repository is refused.
    until("the approved run waiting at its plan", || {
        disp.engine().get_run(&run_id).unwrap().status == RunStatus::Waiting
    })
    .await;
    forge.set_repository_url("https://github.com/acme/app");
    forge.seed_pull_request(yunta_forge::port::PullRequestRecord {
        number: 41,
        url: "https://github.com/acme/app/pull/41".into(),
        head_branch: "someone/else".into(),
        base_branch: "main".into(),
        head_sha: "deadbeef41".into(),
        title: "The pull request before".into(),
        body: String::new(),
        state: PullRequestState::Open,
        draft: false,
        approved_head_sha: None,
        approved_by: None,
        is_fork: false,
        merge_commit_sha: None,
    });
    let planned = disp.engine().get_run(&run_id).unwrap();
    let plan_gate = planned.decisions.iter().find(|d| d.open).unwrap();
    let shipped = disp
        .engine()
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run_id.clone(),
                decision_id: plan_gate.id.clone(),
                option: yunta_domain::id::OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                model: None,
                expected_revision: None,
                notes: Vec::new(),
                delegated_actor: None,
            },
            yunta_domain::event::Actor::person("octocat", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(shipped.status, RunStatus::Waiting);
    assert_eq!(shipped.pull_request.map(|pr| pr.number), Some(42));

    let wrong_repo_pr_payload = serde_json::to_vec(&serde_json::json!({
        "action": "synchronize",
        "repository": { "full_name": "other-org/other-app" },
        "sender": { "id": 99, "login": "octocat", "type": "User" },
        "pull_request": {
            "number": 42,
            "body": format!("Marker <!-- yunta:run={} -->", run_id.as_str()),
            "head": { "repo": { "full_name": "other-org/other-app", "fork": false } },
            "base": { "repo": { "full_name": "other-org/other-app", "fork": false } }
        }
    }))
    .unwrap();
    let wrong_repo_sig = sign_github_webhook(secret, &wrong_repo_pr_payload);
    let wrong_repo_http = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", "del-pr-wrong-repo-42")
        .header("x-hub-signature-256", wrong_repo_sig)
        .body(wrong_repo_pr_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(
        wrong_repo_http.status().as_u16(),
        403,
        "PR #42 from a different repository must be rejected 403 when configured_repo is set"
    );
    let wrong_repo_resp: serde_json::Value = wrong_repo_http.json().await.unwrap();
    assert_eq!(
        wrong_repo_resp["error"]["rule"],
        serde_json::json!("repository_mismatch"),
        "expected repository_mismatch error: {wrong_repo_resp}"
    );
    let asked = forge.get_pull_request_calls(42);

    let pr_first = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", "del-pr-sync-1")
        .header("x-hub-signature-256", pr_sync_sig.clone())
        .body(pr_sync_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(pr_first.status().as_u16(), 200);
    let pr_first_json: serde_json::Value = pr_first.json().await.unwrap();
    assert_eq!(
        pr_first_json["synced"],
        serde_json::json!(true),
        "pull_request webhook for tracked #42 must actually execute run.sync: {pr_first_json}"
    );
    assert_eq!(pr_first_json["run_id"], serde_json::json!(run_id_str));
    assert_eq!(
        forge.get_pull_request_calls(42),
        asked + 1,
        "run.sync asks the forge about the pull request the run waits for"
    );
    let pr_replay = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", "del-pr-sync-1")
        .header("x-hub-signature-256", pr_sync_sig.clone())
        .body(pr_sync_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(
        pr_replay.status().as_u16(),
        409,
        "replayed GitHub pull_request delivery must be rejected 409 Conflict"
    );

    bridge_srv.stop().await;

    // Restart bridge pointing at the same durable `replay_store_path` -> replay MUST still fail 409!
    let restart_client = HttpClient::connect(
        &remote_endpoint,
        &relay_tok,
        "bridge-github-restarted",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let restarted_srv = GitHubBridgeServer::bind(
        GitHubBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            webhook_secret: secret.into(),
            reader_name: "bridge-github-wire".into(),
            bot_account_id: "yunta-bot".into(),
            trigger_label: "ai-ready".into(),
            default_project_id: "default".into(),
            default_workflow: "ship".into(),
            public_url: Some(format!("http://{remote_endpoint}")),
            poll_interval: Duration::from_millis(40),
            replay_store_path: Some(tmp.path().join("gh-deliveries.log")),
            configured_repo: Some("acme/app".into()),
        },
        restart_client,
        gh_forge,
    )
    .await
    .unwrap();
    let restarted_url = format!("http://{}", restarted_srv.local_addr());
    let post_restart_replay = http
        .post(format!("{restarted_url}/webhook"))
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", "del-pr-sync-1")
        .header("x-hub-signature-256", pr_sync_sig)
        .body(pr_sync_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(
        post_restart_replay.status().as_u16(),
        409,
        "replayed delivery must remain rejected 409 after GitHub bridge restart"
    );
    restarted_srv.stop().await;
    gh_task.abort();
    remote.stop().await;
}

#[tokio::test]
async fn github_bridge_full_lifecycle_matches_cli_canonical_event_log_byte_for_byte() {
    use yunta_protocol::methods::{DecisionResolveParams, DecisionResolveResult, RunActionParams};
    use yunta_testkit::parity::{assert_canonical_event_logs_match, CanonicalizeOptions};

    let (_tmp_a, forge_a, disp_a) = setup_repo();
    let (_tmp_b, forge_b, disp_b) = setup_repo();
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

    // One issue starts both runs, so their logs differ only in the surface that drives them.
    let issue = serde_json::json!({"envelope": {
        "source": "github",
        "external_id": "acme/app#99",
        "fingerprint": "github:acme/app#99",
        "idempotency_key": "gh-full-canonical-1",
        "target": { "project_id": "default", "workflow": "ship" },
        "content_trust": "internal",
        "payload": { "title": "Canonical GitHub bridge parity" }
    }});
    let start = async |client: &HttpClient, daemon: &Dispatcher| -> RunView {
        an_issue_can_ship(daemon.engine());
        let _: serde_json::Value = client.call("ingestion.submit", &issue).await.unwrap();
        let waiting = || {
            let mut runs = daemon.engine().list_runs().unwrap().into_iter();
            runs.find(|run| run.decisions.iter().any(|decision| decision.open))
        };
        until("the run of the issue waiting at its gate", || {
            waiting().is_some()
        })
        .await;
        waiting().unwrap()
    };

    // Run A: CLI drives start -> note -> approve -> PR sync -> Finished.
    let cli_a = HttpClient::connect(
        &srv_a.local_addr().to_string(),
        &tok_a,
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();
    let run_a = start(&cli_a, &disp_a).await;
    let dec_a = run_a.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let _: DecisionView = cli_a
        .call(
            "decision.note",
            &DecisionNoteParams {
                run_id: run_a.id.clone(),
                decision_id: dec_a.clone(),
                part: Part::Plan,
                passage: None,
                text: "Tighter scope.".into(),
                delegated_actor: None,
            },
        )
        .await
        .unwrap();
    let _: DecisionResolveResult = cli_a
        .call(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run_a.id.clone(),
                decision_id: dec_a,
                option: yunta_domain::id::OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                model: None,
                expected_revision: None,
                notes: Vec::new(),
                delegated_actor: None,
            },
        )
        .await
        .unwrap();
    forge_a.set_state(1, PullRequestState::Approved).unwrap();
    let _: RunView = cli_a
        .call(
            "run.sync",
            &RunActionParams {
                run_id: run_a.id.clone(),
                delegated_actor: None,
            },
        )
        .await
        .unwrap();

    // Run B: GitHub bridge HTTP server drives identical start -> `/yunta note` -> `/yunta decide approve` -> pull_request_review sync -> Finished.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    disp_b
        .policy()
        .save_policy(
            yunta_domain::policy::OrgPolicy {
                trusted_identity_mapping: true,
                ..Default::default()
            },
            now_ms,
            None,
            false,
        )
        .unwrap();
    disp_b
        .engine()
        .set_active_policy(disp_b.policy().active_policy());
    disp_b
        .engine()
        .set_identity_mapping("github", "alice", "alice")
        .unwrap();
    let relay_tok_b = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "gh-bridge-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let secret = "gh-canonical-secret";
    let bridge_client = HttpClient::connect(
        &srv_b.local_addr().to_string(),
        &relay_tok_b,
        "github-bridge",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let bridge_srv = GitHubBridgeServer::bind(
        GitHubBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            webhook_secret: secret.into(),
            reader_name: "github-bridge-canonical".into(),
            default_workflow: "ship".into(),
            poll_interval: std::time::Duration::from_secs(60),
            ..Default::default()
        },
        bridge_client,
        forge_b.clone(),
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge_srv.local_addr());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    let gh_client = HttpClient::connect(
        &srv_b.local_addr().to_string(),
        &tok_b,
        "github-bridge",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let run_b = start(&gh_client, &disp_b).await;
    let dec_b = run_b.decisions.iter().find(|d| d.open).unwrap().id.clone();

    let note_body = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 10, "login": "alice", "type": "User" },
        "issue": { "number": 99, "title": "Add feature" },
        "comment": {
            "id": 9901,
            "body": format!("/yunta note --decision {dec_b} plan Tighter scope."),
            "author_association": "MEMBER",
            "user": { "id": 10, "login": "alice", "type": "User" }
        }
    }))
    .unwrap();
    let note_sig = sign_github_webhook(secret, &note_body);
    let note_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "gh-canon-note-1")
        .header("x-hub-signature-256", note_sig)
        .body(note_body)
        .send()
        .await
        .unwrap();
    assert_eq!(note_resp.status().as_u16(), 200);

    let decide_body = serde_json::to_vec(&serde_json::json!({
        "action": "created",
        "repository": { "full_name": "acme/app" },
        "sender": { "id": 10, "login": "alice", "type": "User" },
        "issue": { "number": 99, "title": "Add feature" },
        "comment": {
            "id": 9902,
            "body": format!("/yunta decide --decision {dec_b} approve"),
            "author_association": "MEMBER",
            "user": { "id": 10, "login": "alice", "type": "User" }
        }
    }))
    .unwrap();
    let decide_sig = sign_github_webhook(secret, &decide_body);
    let decide_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "issue_comment")
        .header("x-github-delivery", "gh-canon-decide-1")
        .header("x-hub-signature-256", decide_sig)
        .body(decide_body)
        .send()
        .await
        .unwrap();
    assert_eq!(decide_resp.status().as_u16(), 200);
    until("the approved run waiting for its pull request", || {
        let run = disp_b.engine().get_run(&run_b.id).unwrap();
        run.pull_request.is_some() && run.status == RunStatus::Waiting
    })
    .await;

    forge_b.set_state(1, PullRequestState::Approved).unwrap();
    let pr_url = disp_b
        .engine()
        .get_run(&run_b.id)
        .unwrap()
        .pull_request
        .as_ref()
        .map(|pr| pr.url.clone())
        .unwrap_or_default();
    let pr_repo = url::Url::parse(&pr_url)
        .ok()
        .and_then(|u| {
            let mut segs = u.path_segments()?;
            Some(format!("{}/{}", segs.next()?, segs.next()?))
        })
        .unwrap_or_else(|| "acme/app".to_string());
    let review_body = serde_json::to_vec(&serde_json::json!({
        "action": "submitted",
        "repository": { "full_name": pr_repo },
        "sender": { "id": 10, "login": "alice", "type": "User" },
        "pull_request": {
            "number": 1,
            "head": { "repo": { "full_name": pr_repo } },
            "base": { "repo": { "full_name": pr_repo } }
        }
    }))
    .unwrap();
    let review_sig = sign_github_webhook(secret, &review_body);
    let review_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-github-event", "pull_request_review")
        .header("x-github-delivery", "gh-canon-review-1")
        .header("x-hub-signature-256", review_sig)
        .body(review_body)
        .send()
        .await
        .unwrap();
    assert_eq!(review_resp.status().as_u16(), 200);
    until("the approved run finishing", || {
        disp_b.engine().get_run(&run_b.id).unwrap().status == RunStatus::Finished
    })
    .await;

    let evs_a = disp_a.engine().events_for_run(&run_a.id).unwrap();
    let evs_b = disp_b.engine().events_for_run(&run_b.id).unwrap();
    assert_canonical_event_logs_match(
        "cli",
        &evs_a,
        Surface::Cli,
        "github_bridge",
        &evs_b,
        Surface::Bridge,
        CanonicalizeOptions {
            normalize_timestamps: false,
            normalize_relayed_by: true,
        },
    );

    bridge_srv.stop().await;
    srv_a.stop().await;
    srv_b.stop().await;
}

/// How long a test waits for an answer, a comment or a run before it fails. Each comes in well
/// under a second, so only one that never comes reaches it on a loaded machine.
const WAIT_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// What `wait` gives, failing the test with `what` when it gives nothing within [`WAIT_BOUND`].
async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, wait)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {WAIT_BOUND:?}"))
}

/// A run whose first step waits for an answer because its account is out of quota, and the bridge
/// of the issue it belongs to, `acme/app#42`. From here on every session works only once a person
/// interrupts it. The provider of Claude Code lists Haiku 5.5 alone.
struct RunOnGitHub {
    _tmp: TempDir,
    engine: Arc<Engine>,
    run: yunta_domain::id::RunId,
    server: RemoteServer,
    bridge: GitHubBridgeServer,
}

impl RunOnGitHub {
    const SECRET: &'static str = "gh-run-secret";

    /// The bridge posts its comments to the route `comments`.
    async fn with(comments: axum::routing::MethodRouter) -> Self {
        use yunta_domain::config::{HostConfig, KnownCli};
        use yunta_domain::event::Actor;
        use yunta_domain::id::ProviderId;
        use yunta_domain::model::{models, ListedModel, ProviderModels};
        use yunta_forge::github::{GitHubForge, GitHubForgeConfig};
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };

        let (tmp, _forge, disp) = setup_repo();
        let engine = Arc::clone(disp.engine());
        let from_here_on = |mode| {
            engine.set_provider_factory(ProtocolTestProvider::factory(
                mode,
                TestProviderTrace::new(),
            ));
        };
        from_here_on(ProtocolTestMode::AlwaysQuotaExhausted);
        let haiku = ListedModel {
            id: "claude-haiku-5-5".into(),
            ..ListedModel::default()
        };
        let claude = ProviderModels {
            cli: Some(KnownCli::Claude),
            default_model: None,
            models: models(Some(KnownCli::Claude), vec![haiku]),
        };
        let provider = ProviderId::parse("claude").unwrap();
        engine.record_models(&HostConfig::default(), &provider, claude);

        let trusts = yunta_domain::policy::OrgPolicy {
            trusted_identity_mapping: true,
            ..Default::default()
        };
        // The server signs a policy with the real clock, and refuses the ones that expired by it.
        let signed_at = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
        let signed_at = i64::try_from(signed_at).unwrap();
        disp.policy()
            .save_policy(trusts, signed_at, None, false)
            .unwrap();
        engine.set_active_policy(disp.policy().active_policy());
        engine
            .set_identity_mapping("github", "alice", "alice")
            .unwrap();
        an_issue_can_ship(&engine);
        let issue: WorkItemEnvelope = serde_json::from_value(serde_json::json!({
            "source": "github",
            "external_id": "acme/app#42",
            "fingerprint": "github:acme/app#42",
            "idempotency_key": "42",
            "target": { "project_id": "default", "workflow": "ship" },
            "content_trust": "internal",
            "payload": { "title": "Add feature" },
        }))
        .unwrap();
        let ship = Destination::of_target(&issue.target);
        let work = WorkToAdmit::new(issue, ship);
        let alice = Actor::person("alice", Surface::Cli);
        let run = engine.ingest_work_item(&work, None, alice).await.unwrap();
        let run = engine.get_run(&run.run_id).unwrap();
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        from_here_on(ProtocolTestMode::WaitForSteerOrInterrupt);

        let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&disp))
            .await
            .unwrap();
        let relay = disp.tokens().create(&TokenCreateParams {
            name: "relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        });
        let relay = relay.unwrap().token;
        let address = server.local_addr().to_string();
        let relay = HttpClient::connect(&address, &relay, "github", "0.1.0", Surface::Bridge);

        let github =
            axum::Router::new().route("/repos/acme/app/issues/{number}/comments", comments);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let github_at = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, github).await });
        let forge = GitHubForge::new(
            GitHubForgeConfig::new("acme", "app", "ghs_token").with_api_base_url(github_at),
            reqwest::Client::builder(),
        );
        let bridge = GitHubBridgeServer::bind(
            GitHubBridgeConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                webhook_secret: Self::SECRET.into(),
                poll_interval: std::time::Duration::from_secs(60),
                ..Default::default()
            },
            relay.await.unwrap(),
            Arc::new(forge.unwrap()),
        )
        .await
        .unwrap();
        Self {
            _tmp: tmp,
            engine,
            run: run.id,
            server,
            bridge,
        }
    }

    /// The status the bridge answers GitHub with once the person comments `text` on the issue.
    /// The same `comment` is the same delivery.
    async fn comments(&self, comment: u64, text: &str) -> u16 {
        self.comments_as("alice", comment, text).await
    }

    /// As [`Self::comments`], from the GitHub account `login`. The bridge knows only `alice`.
    async fn comments_as(&self, login: &str, comment: u64, text: &str) -> u16 {
        let person = serde_json::json!({ "id": 10, "login": login, "type": "User" });
        let body = serde_json::json!({
            "action": "created",
            "repository": { "full_name": "acme/app" },
            "sender": person,
            "issue": { "number": 42, "title": "Add feature" },
            "comment": {
                "id": comment,
                "body": text,
                "author_association": "MEMBER",
                "user": person,
            },
        });
        let body = body.to_string();
        let signature = sign_github_webhook(Self::SECRET, body.as_bytes());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let sent = http
            .post(format!("http://{}/webhook", self.bridge.local_addr()))
            .header("x-github-event", "issue_comment")
            .header("x-github-delivery", format!("delivery-{comment}"))
            .header("x-hub-signature-256", signature)
            .body(body)
            .send();
        let answer = within("the bridge answering", sent).await.unwrap();
        answer.status().as_u16()
    }

    /// Waits until a session works on the run's step, which it does until a person interrupts it.
    async fn works(&self) {
        let works = || self.read().sessions.iter().any(|session| session.active);
        until("a session working", works).await;
    }

    fn read(&self) -> RunView {
        self.engine.get_run(&self.run).unwrap()
    }

    async fn stop(self) {
        self.bridge.stop().await;
        self.server.stop().await;
    }
}

/// What `body` says as an answer to a command, `None` for a comment about an event of the run.
fn answer_to_a_command(body: &serde_json::Value) -> Option<String> {
    let text = body["body"].as_str().unwrap();
    let about_an_event = text.starts_with("### Yunta ") || text.starts_with("Yunta run ");
    (!about_an_event).then(|| text.to_owned())
}

/// A person who gives a command in a comment reads on the same issue, in one comment, what the
/// engine applied and what it warns about. A model's name calls nobody there and starts no
/// command. A command that applies nothing leaves no comment, and neither does the same delivery
/// again. No answer waits for the run, because GitHub gives ten seconds: its step works the whole
/// time, until a person interrupts it.
///
/// Reached by: `crates/client/src/bridge.rs`, `crates/bridge-github/src/lib.rs`, `crates/bridge-github/src/server.rs`, `crates/render/src/plan.rs`
#[tokio::test]
async fn a_command_on_github_leaves_one_comment_with_what_it_applied() {
    let (sent, mut said) = tokio::sync::mpsc::unbounded_channel();
    let github = RunOnGitHub::with(axum::routing::post(
        move |axum::extract::Path(number): axum::extract::Path<u64>,
              axum::Json(body): axum::Json<serde_json::Value>| async move {
            if let Some(answer) = answer_to_a_command(&body) {
                sent.send((number, answer)).unwrap();
            }
            let made = axum::Json(serde_json::json!({ "id": 1 }));
            (axum::http::StatusCode::CREATED, made)
        },
    ))
    .await;

    let retry = "/yunta decide retry --model claude/claude-haiku-9-9";
    assert_eq!(github.comments(1, retry).await, 200);
    let comment = "- `Goes on with Haiku 9.9`\n\
                   - `warning: Claude Code does not list 'claude-haiku-9-9'. Yunta passes it as you \
                   wrote it.`\n\n<!-- yunta:bridge-github -->";
    assert_eq!(
        within("GitHub getting what the retry applied", said.recv()).await,
        Some((42, comment.to_owned()))
    );
    github.works().await;
    assert_eq!(github.comments(1, retry).await, 409);

    assert_eq!(github.comments(2, "/yunta stop").await, 200);
    let resume = "/yunta resume --model claude/@acme/haiku";
    assert_eq!(github.comments(3, resume).await, 200);
    let comment = "- `Goes on with @acme/haiku`\n\
                   - `warning: Claude Code does not list '@acme/haiku'. Yunta passes it as you wrote \
                   it.`\n\n<!-- yunta:bridge-github -->";
    assert_eq!(
        within("GitHub getting what the resume applied", said.recv()).await,
        Some((42, comment.to_owned()))
    );
    github.works().await;
    assert_eq!(github.comments(3, resume).await, 409);

    let goes_on = "/yunta say --interrupt go on";
    assert_eq!(github.comments(4, goes_on).await, 200);
    let asks = || github.read().status == RunStatus::Waiting;
    until("the run asking at its gate", asks).await;
    let note = "/yunta note plan Tighter scope.";
    assert_eq!(github.comments(5, note).await, 200);
    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(github.comments(6, grant).await, 200);
    let comment = "- `Granted the run 5 more visits`\n\n<!-- yunta:bridge-github -->";
    assert_eq!(
        within("GitHub getting what the grant applied", said.recv()).await,
        Some((42, comment.to_owned()))
    );
    assert!(said.try_recv().is_err(), "nothing else is said");
    github.stop().await;
}

/// The comment that answers a command with `lines`, each as code.
fn answer(lines: &[&str]) -> String {
    let items: String = lines.iter().map(|line| format!("- `{line}`\n")).collect();
    format!("{items}\n<!-- yunta:bridge-github -->")
}

/// A person whose command is refused reads why on the same issue, in one comment that names the
/// command: one nobody can read, a model that is not there or that the organization forbids, a
/// step that is not there, a decision somebody answered first. The words are the ones the shell
/// prints, and the delivery counts as handled. The run keeps its log, and the same delivery again
/// says nothing and runs nothing, even when the command would be taken by then. A person the
/// bridge does not know is told nothing.
///
/// Reached by: `crates/client/src/bridge.rs`, `crates/bridge-github/src/server.rs`, `crates/render/src/plan.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_command_refused_on_github_is_answered_there_once() {
    let (sent, mut said) = tokio::sync::mpsc::unbounded_channel();
    let github = RunOnGitHub::with(axum::routing::post(
        move |axum::extract::Path(number): axum::extract::Path<u64>,
              axum::Json(body): axum::Json<serde_json::Value>| async move {
            if let Some(answer) = answer_to_a_command(&body) {
                sent.send((number, answer)).unwrap();
            }
            let made = axum::Json(serde_json::json!({ "id": 1 }));
            (axum::http::StatusCode::CREATED, made)
        },
    ))
    .await;
    let log = || github.engine.events_for_run(&github.run).unwrap().len();
    let decision = github.engine.get_run(&github.run).unwrap().decisions[0]
        .id
        .clone();
    github
        .engine
        .set_active_policy(Some(yunta_domain::policy::OrgPolicy {
            trusted_identity_mapping: true,
            models_allow: vec!["haiku".into()],
            ..Default::default()
        }));
    let before = log();

    let early = "/yunta resume --model claude/claude-haiku-5-5";
    let no_node = format!(
        "fix: run '{}' has no node 'nowhere'; name a node of its workflow",
        github.run
    );
    let refused = [
        (
            "/yunta stopp",
            vec![
                "invalid [invalid_bridge_command]: /yunta stopp",
                "fix: error: unrecognized subcommand 'stopp'",
                "tip: a similar subcommand exists: 'stop'",
                "Usage: /yunta [OPTIONS] <COMMAND>",
            ],
        ),
        (
            "Not that one.\n\n/yunta decide retry --model acme/haiku the quota is out",
            vec![
                "invalid [unknown_provider]: /yunta decide retry --model acme/haiku the quota is \
                 out",
                "fix: There is no provider 'acme'. Use one of: claude, codex, antigravity.",
            ],
        ),
        (
            "/yunta decide retry --model claude/claude-opus-5-6",
            vec![
                "refused [policy_model_denied]: /yunta decide retry --model claude/claude-opus-5-6",
                "fix: model 'claude-opus-5-6' is not allowed by organization policy (allowed: \
                 haiku)",
            ],
        ),
        (
            "/yunta grant 5 --cap visits --node nowhere",
            vec![
                "invalid [unknown_node]: /yunta grant 5 --cap visits --node nowhere",
                &no_node,
            ],
        ),
        (
            early,
            vec![
                "invalid [failure_waits]: /yunta resume --model claude/claude-haiku-5-5",
                "fix: plan failed and waits for an answer. Answer it with retry and the model.",
            ],
        ),
    ];
    for (delivery, (command, lines)) in (1..).zip(refused) {
        assert_eq!(github.comments(delivery, command).await, 200, "{command}");
        assert_eq!(
            within("GitHub getting why a command is refused", said.recv()).await,
            Some((42, answer(&lines)))
        );
        assert_eq!(github.comments(delivery, command).await, 409, "{command}");
    }
    assert_eq!(github.comments_as("mallory", 11, "/yunta stopp").await, 400);
    assert_eq!(github.comments_as("mallory", 12, "/yunta stop").await, 403);
    assert_eq!(log(), before, "a refused command changes nothing");

    let retry = "/yunta decide retry --model claude/claude-haiku-5-5";
    assert_eq!(github.comments(21, retry).await, 200);
    let goes_on = answer(&["Goes on with Haiku 5.5"]);
    assert_eq!(
        within("GitHub getting what the retry applied", said.recv()).await,
        Some((42, goes_on)),
        "nothing was said of a delivery sent again, or to a person the bridge does not know"
    );
    github.works().await;
    let late = format!("/yunta decide --decision {decision} stop");
    assert_eq!(github.comments(22, &late).await, 200);
    let title = format!("conflict [decision_already_resolved]: {late}");
    let why = format!("fix: decision '{decision}' was already answered with 'retry' by 'alice'");
    assert_eq!(
        within("GitHub getting who answered first", said.recv()).await,
        Some((42, answer(&[&title, &why])))
    );

    assert_eq!(github.comments(23, "/yunta stop").await, 200);
    let stopped = log();
    assert_eq!(github.comments(5, early).await, 409);
    assert_eq!(log(), stopped, "a refused command does not run later");
    assert!(said.try_recv().is_err(), "nothing else is said");
    github.stop().await;
}

/// GitHub that is slow to take the comment on what a command applied, and then refuses it,
/// changes nothing: the bridge answers the delivery at once, and the same delivery again neither
/// runs the command nor comments a second time. The same holds for a command that is refused.
///
/// Reached by: `crates/bridge-github/src/server.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_comment_github_refuses_changes_nothing_of_its_command() {
    let (sent, mut tried) = tokio::sync::mpsc::unbounded_channel();
    let refuses = Arc::new(tokio::sync::Notify::new());
    let refused = Arc::clone(&refuses);
    let github = RunOnGitHub::with(axum::routing::post(
        move |axum::Json(body): axum::Json<serde_json::Value>| async move {
            if let Some(answer) = answer_to_a_command(&body) {
                sent.send(answer).unwrap();
                refused.notified().await;
            }
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        },
    ))
    .await;

    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(github.comments(1, grant).await, 200);
    let said = within("the bridge saying what the grant applied", tried.recv()).await;
    let comment = "- `Granted the run 5 more visits`\n\n<!-- yunta:bridge-github -->";
    assert_eq!(said.as_deref(), Some(comment));
    assert_eq!(github.comments(1, grant).await, 409);
    refuses.notify_one();
    assert_eq!(github.comments(1, grant).await, 409);
    let events = github.engine.events_for_run(&github.run).unwrap();
    let granted = events
        .iter()
        .filter(|event| matches!(event.body, EventBody::GrantRecorded { .. }));
    assert_eq!(granted.count(), 1);

    let another = "/yunta grant 7 --cap visits";
    assert_eq!(github.comments(2, another).await, 200);
    let said = within(
        "the bridge saying what the second grant applied",
        tried.recv(),
    )
    .await;
    let comment = "- `Granted the run 7 more visits`\n\n<!-- yunta:bridge-github -->";
    assert_eq!(said.as_deref(), Some(comment));
    // The client of GitHub sends one request at a time, so the next comment waits for this one.
    refuses.notify_one();

    let refused = "/yunta grant 5 --cap bananas";
    let log = github.engine.events_for_run(&github.run).unwrap().len();
    assert_eq!(github.comments(3, refused).await, 200);
    let said = within("the bridge saying why the grant is refused", tried.recv()).await;
    let lines = [
        "invalid [invalid_cap]: /yunta grant 5 --cap bananas",
        "fix: unknown cap 'bananas'; expected one of tokens, session_tokens, wall_time, visits, \
         memory, processes, disk",
    ];
    assert_eq!(said, Some(answer(&lines)));
    assert_eq!(github.comments(3, refused).await, 409);
    refuses.notify_one();
    assert_eq!(github.comments(3, refused).await, 409);
    let after = github.engine.events_for_run(&github.run).unwrap().len();
    assert_eq!(after, log, "a refused command changes nothing");
    assert!(tried.try_recv().is_err(), "nothing else is said");
    github.stop().await;
}
