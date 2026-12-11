//! `BridgeJiraContract`: end-to-end Jira webhook signature/JWT authentication,
//! anti-loop immunity, `ingestion.submit` deduplication, `ExternalUntrusted`
//! gating, delegated `/yunta decide` via `identity_mappings` & anti-replay,
//! and ADF + Markdown status comments with configured Jira transitions.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use tempfile::TempDir;
use yunta_bridge_jira::{
    sign_jira_jwt, sign_jira_webhook, JiraBridge, JiraBridgeConfig, JiraWebhookEvent,
    JiraWebhookOutcome, JIRA_BRIDGE_MARKER,
};
use yunta_client::http::HttpClient;
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{Role, TokenCreateParams, TokenPurpose};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;

const JIRA_CFG: &str = r#"version: 1
commands:
  ok:
    cmd: "true"
"#;

const JIRA_WF: &str = r#"version: 1
description: Jira bridge contract workflow
defaults:
  on_failure: { "*": ask }
nodes:
  check-it:
    kind: command
    run: ok
"#;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

async fn setup_jira_server() -> (TempDir, Arc<Dispatcher>, RemoteServer, String, String) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "jira contract\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), JIRA_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/ship.yaml"), JIRA_WF).unwrap();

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
    let engine = Arc::new(
        Engine::open(project, person, data.clone(), forge, fixed_clock(), false).expect("engine"),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let dispatcher =
        Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "admin".into()).unwrap());

    // Enable trusted_identity_mapping + no_self_approval in org policy.
    let policy = OrgPolicy {
        trusted_identity_mapping: true,
        no_self_approval: true,
        ..Default::default()
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    dispatcher
        .policy()
        .save_policy(policy, now_ms, None, false)
        .unwrap();
    dispatcher
        .engine()
        .set_active_policy(dispatcher.policy().active_policy());

    // Map external Jira account -> OIDC subject.
    dispatcher
        .engine()
        .set_identity_mapping("jira", "acct-bob", "oidc:bob@acme.test")
        .unwrap();

    let bridge_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "jira-bridge-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&dispatcher))
        .await
        .expect("bind");
    let endpoint = server.local_addr().to_string();
    (tmp, dispatcher, server, endpoint, bridge_tok)
}

#[tokio::test]
async fn bridge_jira_contract_end_to_end_auth_dedup_delegated_approval_and_adf_sync() {
    let (_tmp, dispatcher, _server, endpoint, bridge_tok) = setup_jira_server().await;
    let client = HttpClient::connect(
        &endpoint,
        &bridge_tok,
        "bridge-jira",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let secret = "jira-webhook-secret-123";
    let cfg = JiraBridgeConfig {
        webhook_secret: secret.into(),
        bot_account_id: "yunta-bot-acct".into(),
        default_workflow: "ship".into(),
        ..Default::default()
    };
    let mut bridge = JiraBridge::new(client, cfg);

    // 1. Invalid signature / JWT must be rejected.
    let bad_body = br#"{"webhook_event_id":"ev-0"}"#;
    let unauth = bridge
        .handle_webhook(bad_body, Some("sha256=deadbeef"), None)
        .await
        .unwrap_err();
    assert_eq!(unauth.code, ErrorCode::Unauthenticated);

    // 2. Anti-loop: bot-authored webhook or comment containing marker is ignored cleanly.
    let bot_ev = JiraWebhookEvent {
        webhook_event_id: "ev-bot".into(),
        issue_key: "PAY-100".into(),
        summary: "Bot update".into(),
        description_markdown: "Details".into(),
        issue_type: Some("Bug".into()),
        labels: vec!["ai-ready".into()],
        actor_account_id: "yunta-bot-acct".into(),
        actor_account_type: "app".into(),
        actor_groups: Vec::new(),
        comment_body: None,
        run_id: None,
        decision_id: None,
    };
    let bot_raw = serde_json::to_vec(&bot_ev).unwrap();
    let bot_sig = sign_jira_webhook(secret, &bot_raw);
    assert_eq!(
        bridge
            .handle_webhook(&bot_raw, Some(&bot_sig), None)
            .await
            .unwrap(),
        JiraWebhookOutcome::IgnoredLoop
    );

    let marker_ev = JiraWebhookEvent {
        actor_account_id: "acct-bob".into(),
        comment_body: Some(format!("Status update\n{JIRA_BRIDGE_MARKER}")),
        ..bot_ev.clone()
    };
    let marker_raw = serde_json::to_vec(&marker_ev).unwrap();
    let marker_jwt = sign_jira_jwt(secret, &serde_json::json!({ "iss": "jira" }));
    assert_eq!(
        bridge
            .handle_webhook(&marker_raw, None, Some(&marker_jwt))
            .await
            .unwrap(),
        JiraWebhookOutcome::IgnoredLoop
    );

    // 3. External untrusted customer labels `ai-ready` -> creates 1 gated run; duplicate deduplicates!
    let ext_ev = JiraWebhookEvent {
        webhook_event_id: "ev-1".into(),
        issue_key: "PAY-100".into(),
        summary: "Fix invoice rounding".into(),
        description_markdown: "Totals differ by 1 cent.".into(),
        issue_type: Some("Bug".into()),
        labels: vec!["ai-ready".into()],
        actor_account_id: "acct-external".into(),
        actor_account_type: "customer".into(),
        actor_groups: Vec::new(),
        comment_body: None,
        run_id: None,
        decision_id: None,
    };
    let ext_raw = serde_json::to_vec(&ext_ev).unwrap();
    let ext_sig = sign_jira_webhook(secret, &ext_raw);
    let first = bridge
        .handle_webhook(&ext_raw, Some(&ext_sig), None)
        .await
        .unwrap();
    let run_id = match first {
        JiraWebhookOutcome::Ingested(res) => {
            assert!(res.accepted);
            assert!(!res.deduplicated);
            assert!(
                res.gated_untrusted,
                "external customer must trigger gate_before_any_agent"
            );
            res.run_id.expect("run id")
        }
        other => panic!("expected Ingested, got {other:?}"),
    };

    // Duplicate delivery returns deduplicated = true with same run_id and occurrence_count == 2.
    let dup = bridge
        .handle_webhook(&ext_raw, Some(&ext_sig), None)
        .await
        .unwrap();
    match dup {
        JiraWebhookOutcome::Ingested(res) => {
            assert!(!res.accepted);
            assert!(res.deduplicated);
            assert_eq!(res.occurrence_count, 2);
            assert_eq!(res.run_id.as_ref(), Some(&run_id));
        }
        other => panic!("expected deduplicated Ingested, got {other:?}"),
    }

    // 4. Unmapped Jira user attempting `/yunta decide approve_run` is rejected (`Forbidden`).
    let unmapped_cmd = JiraWebhookEvent {
        webhook_event_id: "ev-unmapped".into(),
        actor_account_id: "acct-stranger".into(),
        actor_account_type: "atlassian".into(),
        comment_body: Some("/yunta decide approve-run".into()),
        run_id: Some(run_id.clone()),
        decision_id: None,
        ..ext_ev.clone()
    };
    let unmapped_raw = serde_json::to_vec(&unmapped_cmd).unwrap();
    let unmapped_sig = sign_jira_webhook(secret, &unmapped_raw);
    let err = bridge
        .handle_webhook(&unmapped_raw, Some(&unmapped_sig), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);

    // 5. Mapped Jira user (`acct-bob` -> `oidc:bob@acme.test`) resolves gate -> records `relayed_by`!
    let open_dec_id = dispatcher
        .engine()
        .get_run(&run_id)
        .unwrap()
        .decisions
        .iter()
        .find(|d| d.open)
        .expect("open decision")
        .id
        .clone();
    let bob_cmd = JiraWebhookEvent {
        webhook_event_id: "ev-bob-approve".into(),
        actor_account_id: "acct-bob".into(),
        actor_account_type: "atlassian".into(),
        comment_body: Some("/yunta decide approve-run".into()),
        run_id: Some(run_id.clone()),
        decision_id: Some(open_dec_id),
        ..ext_ev.clone()
    };
    let bob_raw = serde_json::to_vec(&bob_cmd).unwrap();
    let bob_sig = sign_jira_webhook(secret, &bob_raw);
    assert_eq!(
        bridge
            .handle_webhook(&bob_raw, Some(&bob_sig), None)
            .await
            .unwrap(),
        JiraWebhookOutcome::CommandRelayed {
            verb: "decide".into()
        }
    );

    // Verify `Actor.relayed_by` was recorded in the event log!
    let events = dispatcher.engine().events_for_run(&run_id).unwrap();
    let resolved_ev = events
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionResolved { .. }))
        .expect("decision_resolved event");
    assert_eq!(resolved_ev.actor.id, "oidc:bob@acme.test");
    assert_eq!(resolved_ev.actor.via, Surface::Bridge);
    assert_eq!(
        resolved_ev.actor.relayed_by.as_deref(),
        Some("jira-bridge-relay")
    );

    // Replay of the exact same `webhook_event_id` must be rejected with `Conflict`.
    let replay_err = bridge
        .handle_webhook(&bob_raw, Some(&bob_sig), None)
        .await
        .unwrap_err();
    assert_eq!(replay_err.code, ErrorCode::Conflict);

    // 6. Outbound `sync_once` renders ADF + Markdown with bridge marker and transition IDs.
    let mut issue_map = BTreeMap::<RunId, String>::new();
    issue_map.insert(run_id.clone(), "PAY-100".into());
    let actions = bridge.sync_once(&issue_map).await.unwrap();
    assert!(!actions.is_empty());
    assert!(actions[0].markdown.contains(JIRA_BRIDGE_MARKER));
    assert_eq!(
        actions[0].adf.get("type").and_then(|v| v.as_str()),
        Some("doc")
    );
    // Second sync with acknowledged cursor emits zero duplicates.
    let actions_after_ack = bridge.sync_once(&issue_map).await.unwrap();
    assert!(actions_after_ack.is_empty());
}
