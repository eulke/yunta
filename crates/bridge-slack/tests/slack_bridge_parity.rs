//! Slack bridge `Parity` test: verifies `/yunta note` writes the exact same
//! `decision_noted` event as CLI (differing only in `actor.via`), `/yunta grant`
//! answers with the sentence the CLI gets for the same grant, interactive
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
use yunta_bridge_slack::{
    build_decision_card, sign_slack_request, SlackBridgeConfig, SlackBridgeServer,
    SLACK_CONFIRM_NOTE_BLOCK_ID, SLACK_TEXT_LIMIT,
};
use yunta_client::http::HttpClient;
use yunta_domain::document::Part;
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::{OptionId, Timestamp};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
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

fn init_slack_project(project: &std::path::Path) {
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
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
            .current_dir(project)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }
}

fn setup_repo() -> (TempDir, Arc<Dispatcher>) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    init_slack_project(&project);
    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge,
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
        workspace: None,
        work_item: None,
        workflow: "review".into(),
        request: Some("Add feature".into()),
        inputs: BTreeMap::new(),
        gates: BTreeMap::new(),
        ask_always: false,
        base: None,
        with_changes: false,
        runners: BTreeMap::new(),
        models: Vec::new(),
        idempotency_key: Some("slack-parity-1".into()),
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
                decision_id: dec_a,
                part: Part::Plan,
                passage: None,
                text: "Tighter scope.".into(),
                delegated_actor: None,
            },
        )
        .await
        .unwrap();

    // Run B: Slack card + unauthorized rejection + `/yunta note` + button click.
    let cli_b = HttpClient::connect(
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

    let card = build_decision_card(&dec_view, None);
    assert!(card.markdown_body.len() <= SLACK_TEXT_LIMIT);
    assert_eq!(card.buttons.len(), 2);

    let now_secs = 1_700_000_000i64;
    let signing_secret = "slack-parity-signing-secret";
    let policy_now_ms = std::time::SystemTime::now()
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
            policy_now_ms,
            None,
            false,
        )
        .unwrap();
    disp_b
        .engine()
        .set_active_policy(disp_b.policy().active_policy());
    disp_b
        .engine()
        .set_identity_mapping("slack", "U_ALICE", "alice")
        .unwrap();
    let relay_tok_b = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "slack-bridge-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let slack_client = HttpClient::connect(
        &srv_b.local_addr().to_string(),
        &relay_tok_b,
        "bridge-slack",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let bridge_srv = SlackBridgeServer::bind_with_clock(
        SlackBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            signing_secret: signing_secret.into(),
            reader_name: "bridge-slack-parity-1".into(),
            default_channel: "C_PAR".into(),
            allowed_users: std::collections::BTreeSet::from(["U_ALICE".to_string()]),
            default_workflow: "review".into(),
            poll_interval: std::time::Duration::from_secs(60),
            ..Default::default()
        },
        slack_client,
        None,
        Arc::new(move || now_secs * 1_000),
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge_srv.local_addr());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // Unauthorized user must be rejected with 403 Forbidden.
    let intruder_payload = serde_json::to_string(&serde_json::json!({
        "type": "block_actions",
        "user": { "id": "U_INTRUDER" },
        "trigger_id": "trig-intruder",
        "actions": [{
            "action_id": format!("yunta:decide:{dec_b}:approve"),
            "value": format!("{}:{dec_b}:approve", run_b.id)
        }]
    }))
    .unwrap();
    let intruder_form =
        serde_urlencoded::to_string([("payload", intruder_payload.as_str())]).unwrap();
    let intruder_sig = sign_slack_request(signing_secret, now_secs, intruder_form.as_bytes());
    let denied = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", intruder_sig)
        .body(intruder_form)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status().as_u16(), 403);
    let denied_json: serde_json::Value = denied.json().await.unwrap();
    assert_eq!(denied_json["error"]["code"], serde_json::json!("forbidden"));

    // Authorized user posts channel-level `/yunta --run <id> note plan Tighter scope.` (without `thread_ts`!).
    let note_text = format!("--run {} note plan Tighter scope.", run_b.id);
    let note_form = serde_urlencoded::to_string([
        ("text", note_text.as_str()),
        ("user_id", "U_ALICE"),
        ("channel_id", "C_PAR"),
        ("trigger_id", "trig-note-1"),
    ])
    .unwrap();
    let note_sig = sign_slack_request(signing_secret, now_secs, note_form.as_bytes());
    let note_resp = http
        .post(format!("{bridge_url}/slack/commands"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", note_sig)
        .body(note_form)
        .send()
        .await
        .unwrap();
    assert_eq!(note_resp.status().as_u16(), 200);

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

    // `/yunta grant` answers the person with what the engine raised, in the words the CLI gets.
    let cli_granted: yunta_protocol::methods::RunGrantResult = cli_a
        .call(
            "run.grant",
            &yunta_protocol::methods::RunGrantParams {
                run_id: run_a.id.clone(),
                cap: yunta_domain::event::CapKind::Visits,
                amount: "5".into(),
                node: None,
                delegated_actor: None,
            },
        )
        .await
        .unwrap();
    let grant_text = format!("--run {} grant 5 --cap visits", run_b.id);
    let grant_form = serde_urlencoded::to_string([
        ("text", grant_text.as_str()),
        ("user_id", "U_ALICE"),
        ("channel_id", "C_PAR"),
        ("trigger_id", "trig-grant-1"),
    ])
    .unwrap();
    let grant_sig = sign_slack_request(signing_secret, now_secs, grant_form.as_bytes());
    let grant_resp = http
        .post(format!("{bridge_url}/slack/commands"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", grant_sig)
        .body(grant_form)
        .send()
        .await
        .unwrap();
    assert_eq!(grant_resp.status().as_u16(), 200);
    let grant_json: serde_json::Value = grant_resp.json().await.unwrap();
    assert_eq!(
        grant_json["text"].as_str(),
        Some(
            format!(
                "Relayed command for run `{}`.\n{}",
                run_b.id, cli_granted.granted
            )
            .as_str()
        ),
        "the reply says what the engine granted"
    );

    // `/yunta decide` without `trigger_id` MUST refuse 1-step resolution (`confirmation_modal_required`).
    let decide_text = format!("--run {} decide approve", run_b.id);
    let decide_form = serde_urlencoded::to_string([
        ("text", decide_text.as_str()),
        ("user_id", "U_ALICE"),
        ("channel_id", "C_PAR"),
    ])
    .unwrap();
    let decide_sig = sign_slack_request(signing_secret, now_secs, decide_form.as_bytes());
    let direct_slash = http
        .post(format!("{bridge_url}/slack/commands"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", decide_sig)
        .body(decide_form)
        .send()
        .await
        .unwrap();
    assert_eq!(direct_slash.status().as_u16(), 200);
    let direct_slash_json: serde_json::Value = direct_slash.json().await.unwrap();
    let refused = format!("refused [confirmation_modal_required]: /yunta {decide_text}\nfix: ");
    let reply = direct_slash_json["text"].as_str().unwrap();
    assert!(reply.starts_with(&refused), "{reply}");
    let still_waiting = disp_b.engine().get_run(&run_b.id).unwrap();
    assert_eq!(
        still_waiting.status,
        yunta_domain::event::RunStatus::Waiting
    );

    bridge_srv.stop().await;
    srv_a.stop().await;
    srv_b.stop().await;
}

/// How long a test waits for an answer, a private message or a run before it fails. Each comes in
/// well under a second, so only one that never comes reaches it on a loaded machine.
const WAIT_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// The thread of `C_PAR` the run belongs to.
const RUN_THREAD: &str = "1700000000.000100";

/// What `wait` gives, failing the test with `what` when it gives nothing within [`WAIT_BOUND`].
async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, wait)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {WAIT_BOUND:?}"))
}

/// Waits until `run` is as `wanted` says.
async fn until(
    engine: &Engine,
    run: &yunta_domain::id::RunId,
    what: &str,
    wanted: impl Fn(&RunView) -> bool,
) {
    within(what, async {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(25));
        while !wanted(&engine.get_run(run).unwrap()) {
            tick.tick().await;
        }
    })
    .await;
}

/// A run whose first step waits for an answer because its account is out of quota, and the bridge
/// of the thread it belongs to. From here on every session works only once a person interrupts
/// it. The provider of Claude Code lists Haiku 5.5 alone.
struct RunInSlack {
    _tmp: TempDir,
    engine: Arc<Engine>,
    run: yunta_domain::id::RunId,
    server: RemoteServer,
    bridge: SlackBridgeServer,
    clock_ms: Arc<std::sync::atomic::AtomicI64>,
}

impl RunInSlack {
    /// The bridge talks to `slack`, which takes everything the route of `private` does not.
    async fn with(private: axum::routing::MethodRouter) -> Self {
        use std::sync::atomic::{AtomicI64, Ordering};
        use yunta_domain::config::{HostConfig, KnownCli};
        use yunta_domain::event::{Actor, RunStatus};
        use yunta_domain::id::ProviderId;
        use yunta_domain::model::{models, ListedModel, ProviderModels};
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };

        let (tmp, disp) = setup_repo();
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
            .set_identity_mapping("slack", "U_ALICE", "alice")
            .unwrap();
        let request = RunRequest {
            workflow: "review".into(),
            ..RunRequest::default()
        };
        let alice = Actor::person("alice", Surface::Cli);
        let run = engine.start_run(&request, alice).await.unwrap();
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
        let relay = HttpClient::connect(&address, &relay, "slack", "0.1.0", Surface::Bridge);

        let slack = axum::Router::new()
            .route("/api/chat.postEphemeral", private)
            .fallback(|| async { axum::Json(serde_json::json!({ "ok": true, "ts": "1.1" })) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slack_at = format!("http://{}/api", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, slack).await });
        let api = yunta_bridge_slack::SlackApiClient::new(
            &slack_at,
            "xoxb-token",
            &yunta_client::http::ClientCaBundle::default(),
        );

        let threads = tmp.path().join("threads.json");
        let thread = serde_json::json!([
            { "channel": "C_PAR", "thread_ts": RUN_THREAD, "run_id": run.id }
        ]);
        std::fs::write(&threads, thread.to_string()).unwrap();
        let clock_ms = Arc::new(AtomicI64::new(1_700_000_000_000));
        let now_ms = Arc::clone(&clock_ms);
        let bridge = SlackBridgeServer::bind_with_clock(
            SlackBridgeConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                signing_secret: Self::SECRET.into(),
                allowed_users: ["U_ALICE", "U_NEW"].map(String::from).into(),
                poll_interval: std::time::Duration::from_secs(60),
                thread_store_path: Some(threads),
                ..Default::default()
            },
            relay.await.unwrap(),
            Some(api.unwrap()),
            Arc::new(move || now_ms.load(Ordering::SeqCst)),
        )
        .await
        .unwrap();
        Self {
            _tmp: tmp,
            engine,
            run: run.id,
            server,
            bridge,
            clock_ms,
        }
    }

    const SECRET: &'static str = "slack-run-signing-secret";

    /// What the bridge answers to `body`, signed as Slack signs it.
    async fn post(&self, path: &str, kind: &str, body: String) -> (u16, serde_json::Value) {
        let at = self.clock_ms.load(std::sync::atomic::Ordering::SeqCst) / 1_000;
        let signature = sign_slack_request(Self::SECRET, at, body.as_bytes());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let sent = http
            .post(format!("http://{}{path}", self.bridge.local_addr()))
            .header("content-type", kind)
            .header("x-slack-request-timestamp", at.to_string())
            .header("x-slack-signature", signature)
            .body(body)
            .send();
        let answer = within("the bridge answering", sent).await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }

    async fn form(&self, path: &str, form: &[(&str, &str)]) -> (u16, serde_json::Value) {
        let form = serde_urlencoded::to_string(form).unwrap();
        let kind = "application/x-www-form-urlencoded";
        self.post(path, kind, form).await
    }

    /// `/yunta --run <the run> <text>`, as Slack sends a command written in the channel.
    async fn slash(&self, trigger: &str, text: &str) -> serde_json::Value {
        self.slash_as("U_ALICE", trigger, text).await.1
    }

    /// As [`Self::slash`], from the Slack account `person`, with the status of the answer. The
    /// bridge lets `U_ALICE` and `U_NEW` in, and knows only `U_ALICE`.
    async fn slash_as(&self, person: &str, trigger: &str, text: &str) -> (u16, serde_json::Value) {
        let text = format!("--run {} {text}", self.run);
        let form = [
            ("text", text.as_str()),
            ("user_id", person),
            ("channel_id", "C_PAR"),
            ("trigger_id", trigger),
        ];
        self.form("/slack/commands", &form).await
    }

    /// The dialog that `/yunta decide <answer>` opens.
    async fn dialog(&self, answer: &str) -> serde_json::Value {
        let opened = self.slash("trig-decide", &format!("decide {answer}")).await;
        assert_eq!(opened["modal_opened"], true, "{opened}");
        opened["modal"].clone()
    }

    /// What the dialog answers once the person confirms it, after its lock.
    async fn confirm(&self, dialog: &serde_json::Value) -> serde_json::Value {
        let lock_ms = yunta_bridge_slack::SLACK_CONFIRM_LOCK_MS + 1_000;
        self.clock_ms
            .fetch_add(lock_ms, std::sync::atomic::Ordering::SeqCst);
        let confirms = serde_json::json!({
            "type": "view_submission",
            "user": { "id": "U_ALICE" },
            "view": {
                "callback_id": dialog["callback_id"],
                "private_metadata": dialog["private_metadata"],
            },
        });
        let form = [("payload", confirms.to_string())];
        let form = form.each_ref().map(|(name, value)| (*name, value.as_str()));
        self.form("/slack/interactions", &form).await.1
    }

    /// The status the bridge answers Slack with once the person writes `text` in the run's
    /// thread. The same `event` is the same delivery.
    async fn writes(&self, event: &str, text: &str) -> u16 {
        self.writes_as("U_ALICE", RUN_THREAD, event, text).await
    }

    /// As [`Self::writes`], from the Slack account `person` in `thread`.
    async fn writes_as(&self, person: &str, thread: &str, event: &str, text: &str) -> u16 {
        let event = serde_json::json!({
            "type": "event_callback",
            "event_id": event,
            "event": {
                "type": "message",
                "user": person,
                "channel": "C_PAR",
                "thread_ts": thread,
                "text": text,
            },
        });
        let kind = "application/json";
        self.post("/slack/events", kind, event.to_string()).await.0
    }

    /// Waits until a session works on the run's step, which it does until a person interrupts it.
    async fn works(&self) {
        let works = |run: &RunView| run.sessions.iter().any(|session| session.active);
        until(&self.engine, &self.run, "a session working", works).await;
    }

    async fn stop(self) {
        self.bridge.stop().await;
        self.server.stop().await;
    }
}

/// The private message of `text` to the person, in the run's thread.
fn told_in_thread(text: &str) -> serde_json::Value {
    told_in(RUN_THREAD, text)
}

/// The private message of `text` to the person, in `thread`.
fn told_in(thread: &str, text: &str) -> serde_json::Value {
    serde_json::json!({
        "channel": "C_PAR",
        "user": "U_ALICE",
        "thread_ts": thread,
        "text": text,
    })
}

/// A person who gives a command from Slack reads there what the engine applied and what it warns
/// about, once and where they gave it: the dialog of an answer says it after they confirm, a
/// command in the run's thread in a private message, a command in the channel in its reply. A
/// command that applies nothing says nothing, and its dialog closes. No answer waits for the run,
/// because Slack gives three seconds: its step works the whole time, until a person interrupts it.
///
/// Reached by: `crates/client/src/bridge.rs`, `crates/bridge-slack/src/blocks.rs`, `crates/bridge-slack/src/lib.rs`, `crates/render/src/plan.rs`
#[tokio::test]
async fn a_run_goes_on_from_slack_with_the_model_a_command_names() {
    use yunta_domain::event::RunStatus;

    let (sent, mut told) = tokio::sync::mpsc::unbounded_channel();
    let slack = RunInSlack::with(axum::routing::post(
        move |axum::Json(message): axum::Json<serde_json::Value>| async move {
            sent.send(message).unwrap();
            axum::Json(serde_json::json!({ "ok": true, "message_ts": "1.2" }))
        },
    ))
    .await;

    let dialog = slack.dialog("retry --model claude/claude-haiku-9-9").await;
    assert!(
        dialog["blocks"]
            .to_string()
            .contains("Goes on with the model `claude/claude-haiku-9-9`."),
        "{dialog}"
    );
    let run = slack.engine.get_run(&slack.run).unwrap();
    assert_eq!(run.status, RunStatus::Waiting);
    let section = |text: &str| serde_json::json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } });
    assert_eq!(
        slack.confirm(&dialog).await,
        serde_json::json!({
            "response_action": "update",
            "view": {
                "type": "modal",
                "title": { "type": "plain_text", "text": "Decision recorded" },
                "close": { "type": "plain_text", "text": "Close" },
                "blocks": [
                    section("goes on with Haiku 9.9"),
                    section(
                        "warning: Claude Code does not list `claude-haiku-9-9`. Yunta passes it as \
                         you wrote it."
                    ),
                ],
            },
        })
    );
    slack.works().await;
    let run = slack.engine.get_run(&slack.run).unwrap();
    let ran = run.sessions.last().map(|ran| ran.model_name.as_str());
    assert_eq!(ran, Some("Haiku 9.9"), "{run:#?}");

    assert_eq!(slack.writes("Ev-stop-1", "/yunta stop").await, 200);
    let resumed = slack
        .slash("trig-resume", "resume --model claude/claude-haiku-9-9")
        .await;
    let reply = format!(
        "Relayed command for run `{}`.\ngoes on with Haiku 9.9\nwarning: Claude Code does not \
         list `claude-haiku-9-9`. Yunta passes it as you wrote it.",
        slack.run
    );
    assert_eq!(resumed["text"].as_str(), Some(reply.as_str()), "{resumed}");
    slack.works().await;

    assert_eq!(slack.writes("Ev-stop-2", "/yunta stop").await, 200);
    let resume = "/yunta resume --model 'claude/<!here>&co'";
    assert_eq!(slack.writes("Ev-resume", resume).await, 200);
    assert_eq!(
        within("Slack getting what the resume applied", told.recv()).await,
        Some(told_in_thread(
            "goes on with &lt;!here&gt;&amp;co\nwarning: Claude Code does not list \
             `&lt;!here&gt;&amp;co`. Yunta passes it as you wrote it."
        ))
    );
    slack.works().await;
    assert_eq!(slack.writes("Ev-resume", resume).await, 409);
    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(slack.writes("Ev-grant", grant).await, 200);
    assert_eq!(
        within("Slack getting what the grant applied", told.recv()).await,
        Some(told_in_thread("granted the run 5 more node visits"))
    );

    let goes_on = "/yunta say --interrupt go on";
    assert_eq!(slack.writes("Ev-say", goes_on).await, 200);
    let waits = |run: &RunView| run.status == RunStatus::Waiting;
    until(
        &slack.engine,
        &slack.run,
        "the run asking at its gate",
        waits,
    )
    .await;
    let dialog = slack.dialog("approve").await;
    assert_eq!(
        slack.confirm(&dialog).await,
        serde_json::json!({ "response_action": "clear" })
    );
    assert!(told.try_recv().is_err(), "nothing else is said");
    slack.stop().await;
}

/// A person whose command is refused reads why where they gave it: a private message in the
/// thread, or the reply of a command in the channel. It names the command and says what the shell
/// prints, for a command nobody can read, a model that is not there or that the organization
/// forbids, a step that is not there, a thread with no run, and an answer that needs its dialog.
/// The event counts as handled, so Slack does not send it again. The run keeps its log, and the
/// same event again says nothing and runs nothing, even when the command would be taken by then. A
/// person the bridge does not know is told nothing.
///
/// Reached by: `crates/client/src/bridge.rs`, `crates/bridge-slack/src/lib.rs`, `crates/render/src/plan.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_command_refused_in_slack_is_answered_there_once() {
    let (sent, mut told) = tokio::sync::mpsc::unbounded_channel();
    let slack = RunInSlack::with(axum::routing::post(
        move |axum::Json(message): axum::Json<serde_json::Value>| async move {
            sent.send(message).unwrap();
            axum::Json(serde_json::json!({ "ok": true, "message_ts": "1.2" }))
        },
    ))
    .await;
    let log = || slack.engine.events_for_run(&slack.run).unwrap().len();
    // The organization allows one model from here on.
    slack
        .engine
        .set_active_policy(Some(yunta_domain::policy::OrgPolicy {
            trusted_identity_mapping: true,
            models_allow: vec!["haiku".into()],
            ..Default::default()
        }));
    let before = log();

    let no_node = format!(
        "run `{}` has no node `nowhere`; name a node of its workflow",
        slack.run
    );
    let decision = slack.engine.get_run(&slack.run).unwrap().decisions[0]
        .id
        .clone();
    let early = "/yunta resume --model claude/claude-haiku-5-5";
    let refused = [
        (
            "Ev-typo",
            "/yunta stopp <!here>",
            "invalid [invalid_bridge_command]: /yunta stopp &lt;!here&gt;\n\
             fix: error: unrecognized subcommand 'stopp'\n\
             tip: a similar subcommand exists: 'stop'\n\
             Usage: /yunta [OPTIONS] &lt;COMMAND&gt;",
        ),
        (
            "Ev-step",
            "/yunta grant 5 --cap visits --node nowhere",
            &format!(
                "invalid [unknown_node]: /yunta grant 5 --cap visits --node nowhere\nfix: {no_node}"
            ),
        ),
        (
            "Ev-decide",
            "/yunta decide retry",
            "refused [confirmation_modal_required]: /yunta decide retry\n\
             fix: Slack decisions require the 2-step confirmation modal; click the decision card \
             button or run `/yunta decide`",
        ),
        (
            "Ev-early",
            early,
            "invalid [failure_waits]: /yunta resume --model claude/claude-haiku-5-5\n\
             fix: plan failed and waits for an answer. Answer it with retry and the model.",
        ),
    ];
    for (event, command, text) in refused {
        assert_eq!(slack.writes(event, command).await, 200, "{command}");
        assert_eq!(
            within("Slack getting why a command is refused", told.recv()).await,
            Some(told_in_thread(text))
        );
        assert_eq!(slack.writes(event, command).await, 409, "{command}");
    }
    let elsewhere = "1700000000.000900";
    let stop = "/yunta stop";
    let no_run = slack.writes_as("U_ALICE", elsewhere, "Ev-no-run", stop);
    assert_eq!(no_run.await, 200);
    assert_eq!(
        within("Slack getting that no run is there", told.recv()).await,
        Some(told_in(
            elsewhere,
            "not found [run_not_found]: /yunta stop\n\
             fix: no active Yunta run associated with this Slack message thread"
        ))
    );
    let chat = slack.writes_as("U_ALICE", elsewhere, "Ev-chat", "is it done?");
    assert_eq!(chat.await, 200);

    for (trigger, command, title, fix) in [
        (
            "trig-typo",
            "stopp",
            "invalid [invalid_bridge_command]",
            "error: unrecognized subcommand 'stopp'\n\
             tip: a similar subcommand exists: 'stop'\n\
             Usage: /yunta [OPTIONS] &lt;COMMAND&gt;",
        ),
        (
            "trig-step",
            "grant 5 --cap visits --node nowhere",
            "invalid [unknown_node]",
            &no_node,
        ),
        (
            "trig-option",
            "decide ship",
            "invalid [option_not_offered]",
            &format!("option `ship` is not offered for decision `{decision}`"),
        ),
    ] {
        let (status, reply) = slack.slash_as("U_ALICE", trigger, command).await;
        let run = &slack.run;
        let text = format!("{title}: /yunta --run {run} {command}\nfix: {fix}");
        assert_eq!(
            (status, reply),
            (
                200,
                serde_json::json!({ "response_type": "ephemeral", "text": text })
            )
        );
        let (status, _) = slack.slash_as("U_ALICE", trigger, command).await;
        assert_eq!(status, 409, "{command}");
    }

    let typo = slack.writes_as("U_NEW", RUN_THREAD, "Ev-new-1", "/yunta stopp");
    assert_eq!(typo.await, 400);
    let stop = slack.writes_as("U_NEW", RUN_THREAD, "Ev-new-2", "/yunta stop");
    assert_eq!(stop.await, 403);
    let intruder = slack.writes_as("U_INTRUDER", RUN_THREAD, "Ev-in", "/yunta stopp");
    assert_eq!(intruder.await, 403);
    let (status, _) = slack.slash_as("U_NEW", "trig-new", "stopp").await;
    assert_eq!(status, 400);
    assert_eq!(log(), before, "a refused command changes nothing");

    let dialog = slack.dialog("retry --model claude/claude-haiku-5-5").await;
    let confirmed = slack.confirm(&dialog).await;
    assert_eq!(confirmed["response_action"], "update", "{confirmed}");
    slack.works().await;
    assert_eq!(slack.writes("Ev-stop", "/yunta stop").await, 200);
    let stopped = log();
    assert_eq!(slack.writes("Ev-early", early).await, 409);
    let no_provider = "/yunta resume --model acme/haiku";
    assert_eq!(slack.writes("Ev-model", no_provider).await, 200);
    assert_eq!(
        within("Slack getting which providers there are", told.recv()).await,
        Some(told_in_thread(
            "invalid [unknown_provider]: /yunta resume --model acme/haiku\n\
             fix: There is no provider `acme`. Use one of: claude, codex, antigravity."
        )),
        "nothing was said of an event sent again, or to a person the bridge does not know"
    );
    let forbidden = "/yunta resume --model claude/claude-opus-5-6";
    assert_eq!(slack.writes("Ev-policy", forbidden).await, 200);
    assert_eq!(
        within("Slack getting which models are allowed", told.recv()).await,
        Some(told_in_thread(
            "refused [policy_model_denied]: /yunta resume --model claude/claude-opus-5-6\n\
             fix: model `claude-opus-5-6` is not allowed by organization policy (allowed: haiku)"
        ))
    );
    assert_eq!(log(), stopped, "a refused command does not run later");
    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(slack.writes("Ev-grant", grant).await, 200);
    assert_eq!(
        within("Slack getting what the grant applied", told.recv()).await,
        Some(told_in_thread("granted the run 5 more node visits"))
    );
    slack.stop().await;
}

/// Slack that is slow to take the message of what a command applied, and then refuses it, changes
/// nothing: the bridge answers the delivery at once, and the same delivery again neither runs the
/// command nor says it a second time. The same holds for a command that is refused.
///
/// Reached by: `crates/bridge-slack/src/lib.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_message_slack_refuses_changes_nothing_of_its_command() {
    let (sent, mut tried) = tokio::sync::mpsc::unbounded_channel();
    let refuses = Arc::new(tokio::sync::Notify::new());
    let refused = Arc::clone(&refuses);
    let slack = RunInSlack::with(axum::routing::post(
        move |axum::Json(message): axum::Json<serde_json::Value>| async move {
            sent.send(message["text"].clone()).unwrap();
            refused.notified().await;
            axum::Json(serde_json::json!({ "ok": false, "error": "not_in_channel" }))
        },
    ))
    .await;

    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(slack.writes("Ev-grant", grant).await, 200);
    let said = within("the bridge saying what the grant applied", tried.recv()).await;
    assert_eq!(said, Some("granted the run 5 more node visits".into()));
    assert_eq!(slack.writes("Ev-grant", grant).await, 409);
    refuses.notify_one();
    assert_eq!(slack.writes("Ev-grant", grant).await, 409);
    let events = slack.engine.events_for_run(&slack.run).unwrap();
    let granted = events
        .iter()
        .filter(|event| matches!(event.body, EventBody::GrantRecorded { .. }));
    assert_eq!(granted.count(), 1);

    let another = "/yunta grant 7 --cap visits";
    assert_eq!(slack.writes("Ev-again", another).await, 200);
    let said = within(
        "the bridge saying what the second grant applied",
        tried.recv(),
    )
    .await;
    assert_eq!(said, Some("granted the run 7 more node visits".into()));

    let refused = "/yunta grant 5 --cap bananas";
    let log = slack.engine.events_for_run(&slack.run).unwrap().len();
    assert_eq!(slack.writes("Ev-refused", refused).await, 200);
    let said = within("the bridge saying why the grant is refused", tried.recv()).await;
    let text = "invalid [invalid_cap]: /yunta grant 5 --cap bananas\n\
                fix: unknown cap `bananas`; expected one of tokens, session_tokens, wall_time, \
                visits, memory, processes, disk";
    assert_eq!(said, Some(text.into()));
    assert_eq!(slack.writes("Ev-refused", refused).await, 409);
    refuses.notify_waiters();
    assert_eq!(slack.writes("Ev-refused", refused).await, 409);
    let after = slack.engine.events_for_run(&slack.run).unwrap().len();
    assert_eq!(after, log, "a refused command changes nothing");
    assert!(tried.try_recv().is_err(), "nothing else is said");
    slack.stop().await;
}

#[tokio::test]
async fn slack_bridge_http_server_verifies_v0_signature_posts_block_kit_and_handles_interactions() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;
    use tokio::sync::Mutex;
    use yunta_bridge_slack::{
        sign_slack_request, truncate_slack_label, SlackApiClient, SlackBridgeConfig,
        SlackBridgeServer, SlackClock, SLACK_CONFIRM_LOCK_MS, SLACK_LABEL_MAX_CHARS,
    };
    use yunta_domain::policy::OrgPolicy;

    assert_eq!(
        truncate_slack_label(
            "Confirm: approve-with-very-long-option-identifier",
            SLACK_LABEL_MAX_CHARS
        )
        .chars()
        .count(),
        SLACK_LABEL_MAX_CHARS
    );

    let (_tmp, disp) = setup_repo();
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
        .set_identity_mapping("slack", "U_ALICE", "oidc:alice@acme.test")
        .unwrap();
    disp.engine()
        .set_identity_mapping("slack", "U_BOB", "oidc:bob@acme.test")
        .unwrap();

    let relay_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "slack-bridge-relay".into(),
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

    // Wire-fidelity Slack Web API double capturing `chat.postMessage` and `views.open`.
    let posted = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let opened_views = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let posted_srv = Arc::clone(&posted);
    let views_srv = Arc::clone(&opened_views);
    let slack_api_app = axum::Router::new()
        .route(
            "/api/chat.postMessage",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let store = Arc::clone(&posted_srv);
                async move {
                    let mut guard = store.lock().await;
                    let idx = guard.len() + 1;
                    guard.push(body);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "ts": format!("1700000000.{idx:06}")
                        })),
                    )
                }
            }),
        )
        .route(
            "/api/views.open",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let store = Arc::clone(&views_srv);
                async move {
                    let mut guard = store.lock().await;
                    let idx = guard.len() + 1;
                    guard.push(body);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "view": { "id": format!("V_MODAL_{idx}") }
                        })),
                    )
                }
            }),
        );
    let slack_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slack_addr = slack_listener.local_addr().unwrap();
    let slack_task = tokio::spawn(async move {
        let _ = axum::serve(slack_listener, slack_api_app).await;
    });

    let signing_secret = "slack-wire-secret-555";
    let client = HttpClient::connect(
        &remote_endpoint,
        &relay_tok,
        "bridge-slack-wire",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let api = SlackApiClient::new(
        &format!("http://{slack_addr}/api"),
        "xoxb-wire-token",
        &yunta_client::http::ClientCaBundle::default(),
    )
    .unwrap();
    let clock_ms = Arc::new(AtomicI64::new(jiff::Timestamp::now().as_millisecond()));
    let clock_fn: SlackClock = {
        let c = Arc::clone(&clock_ms);
        Arc::new(move || c.load(Ordering::SeqCst))
    };
    let bridge_srv = SlackBridgeServer::bind_with_clock(
        SlackBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            signing_secret: signing_secret.into(),
            reader_name: "bridge-slack-wire".into(),
            bot_user_id: "U_BOT".into(),
            default_channel: "C_OPS".into(),
            allowed_users: BTreeSet::from(["U_ALICE".to_string(), "U_BOB".to_string()]),
            default_project_id: "default".into(),
            default_workflow: "review".into(),
            public_url: Some(format!("http://{remote_endpoint}")),
            poll_interval: Duration::from_millis(40),
            thread_store_path: None,
        },
        client,
        Some(api),
        clock_fn,
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge_srv.local_addr());
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let now_secs = clock_ms.load(Ordering::SeqCst) / 1_000;

    // 1. Stale timestamp (> 5m skew) rejected 401.
    let challenge_body = br#"{"type":"url_verification","challenge":"hello-slack"}"#;
    let stale_ts = now_secs - 400;
    let stale_sig = sign_slack_request(signing_secret, stale_ts, challenge_body);
    let stale_resp = http
        .post(format!("{bridge_url}/slack/events"))
        .header("x-slack-request-timestamp", stale_ts.to_string())
        .header("x-slack-signature", stale_sig)
        .body(challenge_body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(stale_resp.status().as_u16(), 401);

    // 2. Valid url_verification returns challenge.
    let ok_sig = sign_slack_request(signing_secret, now_secs, challenge_body);
    let challenge_json: serde_json::Value = http
        .post(format!("{bridge_url}/slack/events"))
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", ok_sig)
        .body(challenge_body.to_vec())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(challenge_json["challenge"], "hello-slack");

    // 3. Signed form-encoded `/yunta run review` starts run and poller posts Block Kit decision card.
    let cmd_form = "command=%2Fyunta&text=run+review+Ship+from+Slack&user_id=U_ALICE&channel_id=C_OPS&trigger_id=trig-1";
    let cmd_sig = sign_slack_request(signing_secret, now_secs, cmd_form.as_bytes());
    let submit = async || {
        let reply = http
            .post(format!("{bridge_url}/slack/commands"))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("x-slack-request-timestamp", now_secs.to_string())
            .header("x-slack-signature", &cmd_sig)
            .body(cmd_form.as_bytes().to_vec())
            .send()
            .await
            .unwrap();
        let status = reply.status();
        let result: serde_json::Value = reply.json().await.unwrap();
        assert_eq!(status.as_u16(), 200, "{result}");
        result
    };
    let cmd_json = submit().await;
    let run_id_str = cmd_json["run_id"].as_str().unwrap().to_string();
    assert_eq!(submit().await, cmd_json, "Slack retries must reuse the run");
    assert_eq!(disp.engine().list_runs().unwrap().len(), 1);
    let introductions = posted
        .lock()
        .await
        .iter()
        .filter(|message| {
            message["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("Started Yunta run"))
        })
        .count();
    assert_eq!(
        introductions, 1,
        "Slack retries must not post another introduction"
    );

    // Wait reactively for Block Kit decision card containing `actions` buttons + gate_link URL.
    let card_msg = tokio::time::timeout(Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            tick.tick().await;
            let guard = posted.lock().await;
            if let Some(m) = guard.iter().find(|m| {
                m["blocks"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|b| b["type"] == "actions"))
            }) {
                return m.clone();
            }
        }
    })
    .await
    .expect("timed out waiting for Slack Block Kit decision card");
    assert!(
        !card_msg["text"].as_str().unwrap_or("").is_empty(),
        "Slack card must carry plain-text notification fallback"
    );
    let actions_block = card_msg["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "actions")
        .unwrap();
    let approve_btn = actions_block["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|el| el["action_id"].as_str().unwrap_or("").ends_with(":approve"))
        .expect("approve button in Block Kit actions");
    let gate_btn = actions_block["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|el| {
            el["url"].as_str().is_some_and(|u| {
                u.contains(&format!("/runs/{run_id_str}/decisions/")) && !u.contains("?t=")
            })
        })
        .expect("Slack decision card must include bookmarkable OIDC decision URL button");
    for el in actions_block["elements"].as_array().unwrap() {
        let label = el["text"]["text"].as_str().unwrap_or("");
        assert!(
            label.chars().count() <= SLACK_LABEL_MAX_CHARS,
            "Slack button label `{label}` exceeds 24-char ceiling"
        );
    }
    let gate_url = gate_btn["url"].as_str().unwrap();
    assert!(
        gate_url.contains("place=overview") && !gate_url.contains("?t="),
        "Slack decision link must carry canonical Web Desk anchor without single-use query token: {gate_url}"
    );

    // 4. Bot event in thread is ignored (anti-loop).
    let bot_ev = serde_json::to_vec(&serde_json::json!({
        "type": "event_callback",
        "event_id": "EvBot1",
        "event": {
            "type": "message",
            "bot_id": "B123",
            "channel": "C_OPS",
            "thread_ts": "1700000000.000001",
            "text": "/yunta stop"
        }
    }))
    .unwrap();
    let bot_sig = sign_slack_request(signing_secret, now_secs, &bot_ev);
    let bot_json: serde_json::Value = http
        .post(format!("{bridge_url}/slack/events"))
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", bot_sig)
        .body(bot_ev)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bot_json["ignored"], "bot");

    // 5. 2-step confirmation modal, >= 400ms duplicate-click & confirm lock, shared `openedPlaces`,
    //    stale `reviewRev` invalidation, `no_self_approval`, and single-use replay rejection!
    let action_id = approve_btn["action_id"].as_str().unwrap();
    let action_val = approve_btn["value"].as_str().unwrap();
    let gate_action_id = gate_btn["action_id"].as_str().unwrap();

    // 5a. Authenticated Web visit by Bob (`oidc:bob@acme.test`, mapped from Slack `U_BOB`) to
    //     `/runs/<id>/decisions/<dec>?place=overview` populates shared daemon `openedPlaces`
    //     WITHOUT clicking any Slack button!
    let bob_web_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:bob@acme.test".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let dec_id_from_btn = gate_action_id
        .strip_prefix("yunta:gate_link:")
        .expect("decision id on gate link button");
    let web_visit = http
        .get(format!(
            "http://{remote_endpoint}/runs/{run_id_str}/decisions/{dec_id_from_btn}?place=overview"
        ))
        .header("authorization", format!("Bearer {bob_web_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(web_visit.status().as_u16(), 200);

    // 5a-i. Security isolation checks on `/internal/opened-places`:
    //   (a) Viewer token MUST be refused 403 when attempting to read or poison another actor's places.
    let viewer_spoof_get = http
        .get(format!(
            "http://{remote_endpoint}/internal/opened-places?decision_id={dec_id_from_btn}&provider=slack&external_user_id=U_ALICE"
        ))
        .header("authorization", format!("Bearer {bob_web_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        viewer_spoof_get.status().as_u16(),
        403,
        "Viewer must not read another external actor's opened_places"
    );
    let viewer_spoof_post = http
        .post(format!("http://{remote_endpoint}/internal/opened-places"))
        .header("authorization", format!("Bearer {bob_web_tok}"))
        .json(&serde_json::json!({
            "decision_id": dec_id_from_btn,
            "place": "findings",
            "provider": "slack",
            "external_user_id": "U_ALICE",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        viewer_spoof_post.status().as_u16(),
        403,
        "Viewer must not poison another external actor's opened_places"
    );

    //   (b) Alice clicking a Slack GateLink for `findings` must NOT leak into Bob's `opened_places`!
    let alice_gate_payload = serde_json::json!({
        "type": "block_actions",
        "trigger_id": "T_ALICE_GATE",
        "user": { "id": "U_ALICE" },
        "actions": [{
            "action_id": gate_action_id,
            "value": "findings",
            "action_ts": "1700000000.000100"
        }]
    })
    .to_string();
    let alice_gate_form = format!(
        "payload={}",
        url::form_urlencoded::byte_serialize(alice_gate_payload.as_bytes()).collect::<String>()
    );
    let alice_gate_sig = sign_slack_request(signing_secret, now_secs, alice_gate_form.as_bytes());
    let alice_gate_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", alice_gate_sig)
        .body(alice_gate_form)
        .send()
        .await
        .unwrap();
    assert_eq!(alice_gate_resp.status().as_u16(), 200);
    // Verify Bob's daemon opened_places still only has `overview` (NOT Alice's `findings`).
    let bob_places_check: serde_json::Value = http
        .get(format!(
            "http://{remote_endpoint}/internal/opened-places?decision_id={dec_id_from_btn}"
        ))
        .header("authorization", format!("Bearer {bob_web_tok}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bob_places: Vec<&str> = bob_places_check["places"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert_eq!(
        bob_places,
        vec!["overview"],
        "Alice's Slack GateLink click must never contaminate Bob's opened_places"
    );

    // 5a-ii. Slack `/yunta decide approve` in a thread event MUST refuse 1-step commit!
    let direct_decide_ev = serde_json::to_vec(&serde_json::json!({
        "type": "event_callback",
        "event_id": "EvDirectDecide1",
        "event": {
            "type": "message",
            "user": "U_BOB",
            "channel": "C_OPS",
            "thread_ts": "1700000000.000001",
            "text": "/yunta decide approve"
        }
    }))
    .unwrap();
    let direct_decide_sig = sign_slack_request(signing_secret, now_secs, &direct_decide_ev);
    let direct_decide_resp = http
        .post(format!("{bridge_url}/slack/events"))
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", direct_decide_sig)
        .body(direct_decide_ev)
        .send()
        .await
        .unwrap();
    assert_eq!(direct_decide_resp.status().as_u16(), 200);
    let direct_decide_body: serde_json::Value = direct_decide_resp.json().await.unwrap();
    assert_eq!(
        direct_decide_body["refused"]["rule"],
        serde_json::json!("confirmation_modal_required")
    );

    // Slash `/yunta decide approve` without trigger_id also refuses 1-step commit.
    let slash_no_trig = serde_urlencoded::to_string([
        ("command", "/yunta"),
        ("text", "decide approve"),
        ("user_id", "U_BOB"),
        ("channel_id", "C_OPS"),
        ("thread_ts", "1700000000.000001"),
    ])
    .unwrap();
    let slash_no_trig_sig = sign_slack_request(signing_secret, now_secs, slash_no_trig.as_bytes());
    let slash_no_trig_resp = http
        .post(format!("{bridge_url}/slack/commands"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", slash_no_trig_sig)
        .body(slash_no_trig.into_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(slash_no_trig_resp.status().as_u16(), 200);
    let slash_no_trig_body: serde_json::Value = slash_no_trig_resp.json().await.unwrap();
    let refused = "refused [confirmation_modal_required]: /yunta decide approve\nfix: ";
    let reply = slash_no_trig_body["text"].as_str().unwrap();
    assert!(reply.starts_with(refused), "{reply}");

    // 5b. Starter `U_ALICE` opens modal (`block_actions`) -> NEVER resolves on click ->
    //     submits modal after >= 400ms -> rejected 403 (`no_self_approval`)!
    let self_click_payload = serde_json::to_string(&serde_json::json!({
        "type": "block_actions",
        "user": { "id": "U_ALICE" },
        "trigger_id": "trig-click-self",
        "actions": [{
            "action_id": action_id,
            "value": action_val,
            "action_ts": "1700000001.000000"
        }]
    }))
    .unwrap();
    let self_click_form =
        serde_urlencoded::to_string([("payload", self_click_payload.as_str())]).unwrap();
    let self_sig = sign_slack_request(signing_secret, now_secs, self_click_form.as_bytes());
    let self_open_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", self_sig)
        .body(self_click_form.into_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(self_open_resp.status().as_u16(), 200);
    let self_open_json: serde_json::Value = self_open_resp.json().await.unwrap();
    assert_eq!(self_open_json["modal_opened"], true);
    let self_modal = &self_open_json["modal"];
    assert!(
        self_modal["title"]["text"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= SLACK_LABEL_MAX_CHARS,
        "Slack modal title must obey 24-char ceiling: {self_modal}"
    );
    let self_meta = self_modal["private_metadata"].as_str().unwrap().to_string();

    // Duplicate click by U_ALICE within < 400ms (+150ms) is suppressed 409 Conflict!
    clock_ms.fetch_add(150, Ordering::SeqCst);
    let dup_secs = clock_ms.load(Ordering::SeqCst) / 1_000;
    let dup_form = serde_urlencoded::to_string([("payload", self_click_payload.as_str())]).unwrap();
    let dup_sig = sign_slack_request(signing_secret, dup_secs, dup_form.as_bytes());
    let dup_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", dup_secs.to_string())
        .header("x-slack-signature", dup_sig)
        .body(dup_form.into_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(
        dup_resp.status().as_u16(),
        409,
        "duplicate click within < 400ms must be rejected 409"
    );

    // Submitting modal before 400ms (+200ms total) is rejected 409 (`confirm_lock_active`)!
    clock_ms.fetch_add(50, Ordering::SeqCst);
    let early_secs = clock_ms.load(Ordering::SeqCst) / 1_000;
    let self_submit_payload = serde_json::to_string(&serde_json::json!({
        "type": "view_submission",
        "user": { "id": "U_ALICE" },
        "view": {
            "callback_id": "yunta:confirm",
            "private_metadata": self_meta
        }
    }))
    .unwrap();
    let self_submit_form =
        serde_urlencoded::to_string([("payload", self_submit_payload.as_str())]).unwrap();
    let early_sig = sign_slack_request(signing_secret, early_secs, self_submit_form.as_bytes());
    let early_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", early_secs.to_string())
        .header("x-slack-signature", early_sig)
        .body(self_submit_form.as_bytes().to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(
        early_resp.status().as_u16(),
        200,
        "Slack view_submission errors must return HTTP 200 with response_action=errors"
    );
    let early_json: serde_json::Value = early_resp.json().await.unwrap();
    assert_eq!(early_json["response_action"], serde_json::json!("errors"));
    assert!(
        early_json["errors"][SLACK_CONFIRM_NOTE_BLOCK_ID]
            .as_str()
            .is_some_and(|m| m.contains("confirm_lock_active")),
        "expected confirm_lock_active modal error: {early_json}"
    );

    // Advance past 400ms lock -> U_ALICE is blocked (`no_self_approval`) via Slack modal errors!
    clock_ms.fetch_add(SLACK_CONFIRM_LOCK_MS, Ordering::SeqCst);
    let after_lock_secs = clock_ms.load(Ordering::SeqCst) / 1_000;
    let after_sig =
        sign_slack_request(signing_secret, after_lock_secs, self_submit_form.as_bytes());
    let self_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", after_lock_secs.to_string())
        .header("x-slack-signature", after_sig)
        .body(self_submit_form.into_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(self_resp.status().as_u16(), 200);
    let self_json: serde_json::Value = self_resp.json().await.unwrap();
    assert_eq!(self_json["response_action"], serde_json::json!("errors"));
    assert!(
        self_json["errors"][SLACK_CONFIRM_NOTE_BLOCK_ID]
            .as_str()
            .is_some_and(|m| m.contains("self") || m.contains("forbidden")),
        "run starter U_ALICE must be blocked by no_self_approval: {self_json}"
    );

    // 5c. Distinct mapped approver `U_BOB` opens modal showing shared `openedPlaces` (1/1),
    //     then a live note advances `reviewRev` -> stale modal is rejected 409!
    let bob_click_payload = serde_json::to_string(&serde_json::json!({
        "type": "block_actions",
        "user": { "id": "U_BOB" },
        "trigger_id": "trig-click-bob-1",
        "actions": [{
            "action_id": action_id,
            "value": action_val,
            "action_ts": "1700000001.000001"
        }]
    }))
    .unwrap();
    let bob_click_form =
        serde_urlencoded::to_string([("payload", bob_click_payload.as_str())]).unwrap();
    let bob_sig1 = sign_slack_request(signing_secret, after_lock_secs, bob_click_form.as_bytes());
    let bob_open1: serde_json::Value = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", after_lock_secs.to_string())
        .header("x-slack-signature", bob_sig1)
        .body(bob_click_form.into_bytes())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bob_open1["opened_places_count"], 1);
    let bob_modal_text = bob_open1["modal"]["blocks"][0]["text"]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        bob_modal_text.contains("*Reviewed places:* 1/4"),
        "Slack confirmation modal must disclose shared Web->Slack openedPlaces count: {bob_modal_text}"
    );
    assert!(
        !opened_views.lock().await.is_empty(),
        "Slack bridge must call views.open for 2-step confirmation modals"
    );
    let stale_meta = bob_open1["modal"]["private_metadata"]
        .as_str()
        .unwrap()
        .to_string();

    // Add a note on the run to advance `reviewRev` while U_BOB's modal is open!
    let run_id = yunta_domain::id::RunId::parse(&run_id_str).unwrap();
    let open_dec_id = disp
        .engine()
        .get_run(&run_id)
        .unwrap()
        .decisions
        .iter()
        .find(|d| d.open)
        .unwrap()
        .id
        .clone();
    disp.engine()
        .note_decision(
            &DecisionNoteParams {
                run_id: run_id.clone(),
                decision_id: open_dec_id,
                part: Part::Plan,
                passage: None,
                text: "Advance review revision before confirm".into(),
                delegated_actor: None,
            },
            yunta_domain::event::Actor::person("bob", Surface::Web),
        )
        .unwrap();

    clock_ms.fetch_add(SLACK_CONFIRM_LOCK_MS + 50, Ordering::SeqCst);
    let stale_secs = clock_ms.load(Ordering::SeqCst) / 1_000;
    let stale_submit_payload = serde_json::to_string(&serde_json::json!({
        "type": "view_submission",
        "user": { "id": "U_BOB" },
        "view": {
            "callback_id": "yunta:confirm",
            "private_metadata": stale_meta
        }
    }))
    .unwrap();
    let stale_submit_form =
        serde_urlencoded::to_string([("payload", stale_submit_payload.as_str())]).unwrap();
    let stale_submit_sig =
        sign_slack_request(signing_secret, stale_secs, stale_submit_form.as_bytes());
    let stale_submit_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", stale_secs.to_string())
        .header("x-slack-signature", stale_submit_sig)
        .body(stale_submit_form.into_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(stale_submit_resp.status().as_u16(), 200);
    let stale_json: serde_json::Value = stale_submit_resp.json().await.unwrap();
    assert_eq!(stale_json["response_action"], serde_json::json!("errors"));
    assert!(
        stale_json["errors"][SLACK_CONFIRM_NOTE_BLOCK_ID]
            .as_str()
            .is_some_and(|m| m.contains("stale_review_revision")),
        "stale reviewRev confirmation modal must return response_action=errors: {stale_json}"
    );

    // 5d. U_BOB re-opens modal at the latest `reviewRev`, waits >= 400ms, and commits!
    let bob_click2_payload = serde_json::to_string(&serde_json::json!({
        "type": "block_actions",
        "user": { "id": "U_BOB" },
        "trigger_id": "trig-click-bob-2",
        "actions": [{
            "action_id": action_id,
            "value": action_val,
            "action_ts": "1700000002.000002"
        }]
    }))
    .unwrap();
    let bob_click2_form =
        serde_urlencoded::to_string([("payload", bob_click2_payload.as_str())]).unwrap();
    let bob_sig2 = sign_slack_request(signing_secret, stale_secs, bob_click2_form.as_bytes());
    let bob_open2: serde_json::Value = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", stale_secs.to_string())
        .header("x-slack-signature", bob_sig2)
        .body(bob_click2_form.into_bytes())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let fresh_meta = bob_open2["modal"]["private_metadata"]
        .as_str()
        .unwrap()
        .to_string();

    clock_ms.fetch_add(SLACK_CONFIRM_LOCK_MS + 50, Ordering::SeqCst);
    let commit_secs = clock_ms.load(Ordering::SeqCst) / 1_000;
    let bob_submit_payload = serde_json::to_string(&serde_json::json!({
        "type": "view_submission",
        "user": { "id": "U_BOB" },
        "view": {
            "callback_id": "yunta:confirm",
            "private_metadata": fresh_meta
        }
    }))
    .unwrap();
    let bob_submit_form =
        serde_urlencoded::to_string([("payload", bob_submit_payload.as_str())]).unwrap();
    let bob_submit_sig =
        sign_slack_request(signing_secret, commit_secs, bob_submit_form.as_bytes());
    let inter_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", commit_secs.to_string())
        .header("x-slack-signature", bob_submit_sig.clone())
        .body(bob_submit_form.as_bytes().to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(inter_resp.status().as_u16(), 200);
    let inter_json: serde_json::Value = inter_resp.json().await.unwrap();
    assert_eq!(
        inter_json["response_action"],
        serde_json::json!("clear"),
        "successful Slack view_submission must return response_action=clear: {inter_json}"
    );

    // Replaying the exact same view_submission is rejected with response_action=errors!
    let replay_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", commit_secs.to_string())
        .header("x-slack-signature", bob_submit_sig)
        .body(bob_submit_form.into_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(replay_resp.status().as_u16(), 200);
    let replay_json: serde_json::Value = replay_resp.json().await.unwrap();
    assert_eq!(replay_json["response_action"], serde_json::json!("errors"));
    assert!(
        replay_json["errors"][SLACK_CONFIRM_NOTE_BLOCK_ID]
            .as_str()
            .is_some_and(|m| m.contains("invalid_or_replayed_confirmation")),
        "replayed Slack view_submission must return invalid_or_replayed_confirmation: {replay_json}"
    );

    until(disp.engine(), &run_id, "the run finishing", |run| {
        run.status == yunta_domain::event::RunStatus::Finished
    })
    .await;
    let events = disp.engine().events_for_run(&run_id).unwrap();
    let created = events
        .iter()
        .find(|e| matches!(e.body, EventBody::RunCreated { .. }))
        .expect("RunCreated event recorded");
    assert_eq!(created.actor.id, "oidc:alice@acme.test");
    assert_eq!(
        created.actor.relayed_by.as_deref(),
        Some("slack-bridge-relay")
    );
    let resolved = events
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionResolved { .. }))
        .expect("DecisionResolved event recorded");
    assert_eq!(resolved.actor.id, "oidc:bob@acme.test");
    assert_eq!(
        resolved.actor.relayed_by.as_deref(),
        Some("slack-bridge-relay")
    );

    // 7. Project-scoped token for another project MUST be refused 403 on `/internal/opened-places`
    //    even AFTER the decision is resolved (fail-closed scope enforcement).
    let other_proj_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "other-project-viewer".into(),
            role: Role::Viewer,
            project: Some("other-project".into()),
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let cross_proj_get = http
        .get(format!(
            "http://{remote_endpoint}/internal/opened-places?decision_id={dec_id_from_btn}"
        ))
        .header("authorization", format!("Bearer {other_proj_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        cross_proj_get.status().as_u16(),
        403,
        "project-scoped token must not read opened_places for a resolved decision in another project"
    );
    let get_body: serde_json::Value = cross_proj_get.json().await.unwrap();
    assert_eq!(
        get_body["rule"].as_str(),
        Some("project_scope_denied"),
        "403 GET response must surface project_scope_denied rule: {get_body}"
    );
    let cross_proj_post = http
        .post(format!("http://{remote_endpoint}/internal/opened-places"))
        .header("authorization", format!("Bearer {other_proj_tok}"))
        .json(&serde_json::json!({
            "decision_id": dec_id_from_btn,
            "place": "overview",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        cross_proj_post.status().as_u16(),
        403,
        "project-scoped token must not write opened_places for a resolved decision in another project"
    );
    let post_body: serde_json::Value = cross_proj_post.json().await.unwrap();
    assert_eq!(
        post_body["rule"].as_str(),
        Some("project_scope_denied"),
        "403 POST response must surface project_scope_denied rule: {post_body}"
    );

    // 7b. Role::Admin MUST NOT delegate `/internal/opened-places` on behalf of external users
    //     (delegation is restricted strictly to `Role::BridgeRelay`).
    let admin_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "admin-user".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let admin_delegated_get = http
        .get(format!(
            "http://{remote_endpoint}/internal/opened-places?decision_id={dec_id_from_btn}&provider=slack&external_user_id=U_ALICE"
        ))
        .header("authorization", format!("Bearer {admin_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        admin_delegated_get.status().as_u16(),
        403,
        "Admin must not query delegated external actor opened_places"
    );
    let admin_delegated_post = http
        .post(format!("http://{remote_endpoint}/internal/opened-places"))
        .header("authorization", format!("Bearer {admin_tok}"))
        .json(&serde_json::json!({
            "decision_id": dec_id_from_btn,
            "place": "findings",
            "provider": "slack",
            "external_user_id": "U_ALICE",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        admin_delegated_post.status().as_u16(),
        403,
        "Admin must not mutate delegated external actor opened_places"
    );

    // 7c. Out-of-scope project token visiting decision URL must NOT record opened_places.
    let other_proj_visit = http
        .get(format!(
            "http://{remote_endpoint}/runs/{run_id_str}/decisions/{dec_id_from_btn}?place=findings"
        ))
        .header("authorization", format!("Bearer {other_proj_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(other_proj_visit.status().as_u16(), 200);
    let parsed_dec_id = yunta_domain::id::DecisionId::parse(dec_id_from_btn).unwrap();
    assert!(
        disp.opened_places_for_actor("other-project-viewer", None, &parsed_dec_id, None)
            .unwrap()
            .is_empty(),
        "out-of-scope page visit must never record opened_places"
    );

    // 7d. Redeeming a GateLink for one principal while presenting an existing session cookie
    //     for a different principal must NOT dual-record the visit onto the cookie principal.
    let cookie_user_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "cookie-holder".into(),
            role: Role::Approver,
            project: None,
            purpose: TokenPurpose::GateLink,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let first_redeem = http
        .get(format!("http://{remote_endpoint}/?t={cookie_user_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(first_redeem.status().as_u16(), 303);
    let cookie_header = first_redeem
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .expect("session cookie set")
        .to_string();
    let other_gate_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "gatelink-recipient".into(),
            role: Role::Approver,
            project: None,
            purpose: TokenPurpose::GateLink,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let second_redeem = http
        .get(format!(
            "http://{remote_endpoint}/runs/{run_id_str}/decisions/{dec_id_from_btn}?t={other_gate_tok}&place=findings"
        ))
        .header("cookie", cookie_header)
        .send()
        .await
        .unwrap();
    assert_eq!(second_redeem.status().as_u16(), 303);
    assert!(
        disp.opened_places_for_actor("gatelink-recipient", None, &parsed_dec_id, None)
            .unwrap()
            .contains("findings"),
        "GateLink recipient must record visited place"
    );
    assert!(
        disp.opened_places_for_actor("cookie-holder", None, &parsed_dec_id, None)
            .unwrap()
            .is_empty(),
        "GateLink redemption must never dual-record onto a different pre-existing cookie principal"
    );

    bridge_srv.stop().await;
    slack_task.abort();
    remote.stop().await;
}

#[tokio::test]
async fn slack_confirmation_modal_detects_same_build_daemon_restart_via_instance_id_and_fails_closed(
) {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;
    use yunta_bridge_slack::{
        sign_slack_request, SlackBridgeConfig, SlackBridgeServer, SLACK_CONFIRM_LOCK_MS,
    };
    use yunta_domain::policy::OrgPolicy;

    let (tmp, disp1) = setup_repo();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    disp1
        .policy()
        .save_policy(
            OrgPolicy {
                trusted_identity_mapping: true,
                no_self_approval: false,
                ..Default::default()
            },
            now_ms,
            None,
            false,
        )
        .unwrap();
    disp1
        .engine()
        .set_active_policy(disp1.policy().active_policy());
    disp1
        .engine()
        .set_identity_mapping("slack", "U_BOB", "oidc:bob@acme.test")
        .unwrap();
    let relay_tok = disp1
        .tokens()
        .create(&TokenCreateParams {
            name: "slack-restart-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    // Start a waiting run on daemon 1.
    let run = disp1
        .engine()
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "review".into(),
                request: None,
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                base: None,
                with_changes: false,
                runners: BTreeMap::new(),
                models: Vec::new(),
                idempotency_key: None,
                project: None,
            },
            yunta_domain::event::Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let dec_id = run.decisions[0].id.clone();

    let remote1 = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&disp1))
        .await
        .unwrap();
    let bound_addr = remote1.local_addr();
    let remote_endpoint = bound_addr.to_string();

    let signing_secret = "slack-restart-secret";
    let clock_ms = Arc::new(AtomicI64::new(1_700_000_100_000));
    let clock_c = Arc::clone(&clock_ms);
    let client = HttpClient::connect(
        &remote_endpoint,
        &relay_tok,
        "bridge-slack-restart",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let bridge_srv = SlackBridgeServer::bind_with_clock(
        SlackBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            signing_secret: signing_secret.into(),
            reader_name: "bridge-slack-restart".into(),
            bot_user_id: "U_BOT".into(),
            default_channel: "C1".into(),
            allowed_users: std::collections::BTreeSet::from(["U_BOB".to_string()]),
            default_project_id: "default".into(),
            default_workflow: "review".into(),
            public_url: Some(format!("http://{remote_endpoint}")),
            poll_interval: Duration::from_secs(60),
            thread_store_path: None,
        },
        client,
        None,
        Arc::new(move || clock_c.load(Ordering::SeqCst)),
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge_srv.local_addr());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Open confirmation modal against daemon 1 (captures daemon 1's `instance_id`).
    let open_secs = clock_ms.load(Ordering::SeqCst) / 1_000;
    let open_payload = serde_json::to_string(&serde_json::json!({
        "type": "block_actions",
        "user": { "id": "U_BOB" },
        "trigger_id": "trig-restart-1",
        "actions": [{
            "action_id": format!("yunta:decide:{dec_id}:approve"),
            "value": format!("{}:{dec_id}:approve", run.id),
            "action_ts": "1700000100.000000"
        }]
    }))
    .unwrap();
    let open_form = serde_urlencoded::to_string([("payload", open_payload.as_str())]).unwrap();
    let open_sig = sign_slack_request(signing_secret, open_secs, open_form.as_bytes());
    let open_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", open_secs.to_string())
        .header("x-slack-signature", open_sig)
        .body(open_form)
        .send()
        .await
        .unwrap();
    assert_eq!(open_resp.status().as_u16(), 200);
    let open_json: serde_json::Value = open_resp.json().await.unwrap();
    let meta = open_json["modal"]["private_metadata"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Restart daemon on the EXACT SAME address & storage (same build, same uptime second,
    //    brand-new `instance_id`).
    remote1.stop().await;
    drop(disp1);

    let forge2 = Arc::new(InMemoryForge::new());
    let engine2 = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge2,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp2 =
        Arc::new(Dispatcher::new(engine2, data.join("daemon.sock"), "admin".into()).unwrap());
    disp2
        .engine()
        .set_active_policy(disp2.policy().active_policy());
    let remote2 = RemoteServer::bind(bound_addr, Arc::clone(&disp2))
        .await
        .unwrap();

    // 3. Submit modal after confirm lock window: MUST be rejected 409 `stale_review_revision`
    //    because daemon `instance_id` changed even though build & uptime match!
    clock_ms.fetch_add(SLACK_CONFIRM_LOCK_MS + 100, Ordering::SeqCst);
    let sub_secs = clock_ms.load(Ordering::SeqCst) / 1_000;
    let sub_payload = serde_json::to_string(&serde_json::json!({
        "type": "view_submission",
        "user": { "id": "U_BOB" },
        "view": {
            "callback_id": "yunta:confirm",
            "private_metadata": meta
        }
    }))
    .unwrap();
    let sub_form = serde_urlencoded::to_string([("payload", sub_payload.as_str())]).unwrap();
    let sub_sig = sign_slack_request(signing_secret, sub_secs, sub_form.as_bytes());
    let sub_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", sub_secs.to_string())
        .header("x-slack-signature", sub_sig)
        .body(sub_form)
        .send()
        .await
        .unwrap();
    assert_eq!(
        sub_resp.status().as_u16(),
        200,
        "Slack view_submission errors must return HTTP 200 with response_action=errors"
    );
    let sub_json: serde_json::Value = sub_resp.json().await.unwrap();
    assert_eq!(sub_json["response_action"], serde_json::json!("errors"));
    assert!(
        sub_json["errors"][SLACK_CONFIRM_NOTE_BLOCK_ID]
            .as_str()
            .is_some_and(|m| m.contains("stale_review_revision")),
        "expected stale_review_revision after daemon restart: {sub_json}"
    );

    // 4. Stopping daemon completely causes modal open to fail closed (502/503, never 200).
    remote2.stop().await;
    clock_ms.fetch_add(SLACK_CONFIRM_LOCK_MS + 100, Ordering::SeqCst);
    let down_secs = clock_ms.load(Ordering::SeqCst) / 1_000;
    let down_form = serde_urlencoded::to_string([("payload", open_payload.as_str())]).unwrap();
    let down_sig = sign_slack_request(signing_secret, down_secs, down_form.as_bytes());
    let down_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", down_secs.to_string())
        .header("x-slack-signature", down_sig)
        .body(down_form)
        .send()
        .await
        .unwrap();
    assert!(
        down_resp.status().is_server_error(),
        "modal open must fail closed when daemon is unreachable, got {}",
        down_resp.status()
    );

    bridge_srv.stop().await;
}

#[tokio::test]
async fn slack_bridge_canonical_event_log_parity_and_bidirectional_web_opened_places_gatelink() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;
    use yunta_bridge_slack::{
        sign_slack_request, SlackBridgeConfig, SlackBridgeServer, SLACK_CONFIRM_LOCK_MS,
    };
    use yunta_domain::policy::OrgPolicy;
    use yunta_protocol::methods::{DecisionResolveParams, DecisionResolveResult};
    use yunta_testkit::parity::{assert_canonical_event_logs_match, CanonicalizeOptions};

    let (_tmp_a, disp_a) = setup_repo();
    let (_tmp_b, disp_b) = setup_repo();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    disp_b
        .policy()
        .save_policy(
            OrgPolicy {
                trusted_identity_mapping: true,
                no_self_approval: false,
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
        .set_identity_mapping("slack", "U_BOB", "oidc:bob@acme.test")
        .unwrap();
    disp_b
        .engine()
        .set_identity_mapping("slack", "U_CAROL", "oidc:carol@acme.test")
        .unwrap();

    let srv_a = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&disp_a))
        .await
        .unwrap();
    let srv_b = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&disp_b))
        .await
        .unwrap();
    let ep_a = srv_a.local_addr().to_string();
    let ep_b = srv_b.local_addr().to_string();

    let cli_starter_tok_a = disp_a
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:alice@acme.test".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let cli_approver_tok_a = disp_a
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:bob@acme.test".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let admin_tok_b = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:alice@acme.test".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let relay_tok_b = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "slack-parity-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let req = RunRequest {
        workspace: None,
        work_item: None,
        workflow: "review".into(),
        request: Some("Slack canonical parity".into()),
        inputs: BTreeMap::new(),
        gates: BTreeMap::new(),
        ask_always: false,
        base: None,
        with_changes: false,
        runners: BTreeMap::new(),
        models: Vec::new(),
        idempotency_key: Some("slack-canonical-1".into()),
        project: None,
    };

    // Run A: CLI start (alice) + note & approve (bob, matching delegated Slack identity).
    let cli_starter_a =
        HttpClient::connect(&ep_a, &cli_starter_tok_a, "cli", "0.1.0", Surface::Cli)
            .await
            .unwrap();
    let run_a: RunView = cli_starter_a.call("run.start", &req).await.unwrap();
    let dec_a = run_a.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let cli_a = HttpClient::connect(&ep_a, &cli_approver_tok_a, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let _: DecisionView = cli_a
        .call(
            "decision.note",
            &DecisionNoteParams {
                run_id: run_a.id.clone(),
                decision_id: dec_a.clone(),
                part: Part::Plan,
                passage: None,
                text: "Looks sharp from Slack.".into(),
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
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                model: None,
                expected_revision: None,
                delegated_actor: None,
            },
        )
        .await
        .unwrap();

    // Run B: started under Surface::Bridge, then exercised via Web GateLink + bidirectional
    // `/internal/opened-places` + Slack slash `/yunta note` + Slack 2-step confirmation modal.
    let starter_b = HttpClient::connect(
        &ep_b,
        &admin_tok_b,
        "slack-starter",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let run_b: RunView = starter_b.call("run.start", &req).await.unwrap();
    let dec_b = run_b.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let dec_view_b: DecisionView = starter_b
        .call(
            "decision.get",
            &DecisionGetParams {
                run_id: run_b.id.clone(),
                decision_id: dec_b.clone(),
            },
        )
        .await
        .unwrap();
    let first_task_place = dec_view_b
        .plan
        .as_ref()
        .and_then(|p| p.tasks.first())
        .map(|t| format!("task:{}", t.id))
        .unwrap_or_else(|| "overview".into());

    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Browser redeems GateLink for `oidc:bob@acme.test` landing on `/runs/:id/decisions/:decId?place=overview`.
    let gate_tok = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:bob@acme.test".into(),
            role: Role::Approver,
            project: None,
            purpose: TokenPurpose::GateLink,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let redeem = http
        .get(format!(
            "http://{ep_b}/runs/{}/decisions/{}?t={gate_tok}&place=overview",
            run_b.id, dec_b
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(redeem.status().as_u16(), 303);
    assert_eq!(
        redeem
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some(format!("/runs/{}/decisions/{}?place=overview", run_b.id, dec_b).as_str())
    );
    let web_cookie = redeem
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .expect("yunta_session cookie")
        .to_string();

    // 2. Browser posts `first_task_place` via same-origin cookie `POST /internal/opened-places`.
    let post_resp = http
        .post(format!("http://{ep_b}/internal/opened-places"))
        .header("origin", format!("http://{ep_b}"))
        .header("cookie", &web_cookie)
        .json(&serde_json::json!({
            "decision_id": dec_b.as_str(),
            "place": first_task_place,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status().as_u16(), 200);
    assert!(
        post_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("no-store")),
        "POST /internal/opened-places must return Cache-Control: no-store"
    );

    // 3. BridgeRelay records an additional place (`risks`) for `("slack", "U_BOB")` -> Web cookie
    //    `GET /internal/opened-places` immediately sees the union of all 3 places with `no-store`!
    let relay_post = http
        .post(format!("http://{ep_b}/internal/opened-places"))
        .bearer_auth(&relay_tok_b)
        .json(&serde_json::json!({
            "decision_id": dec_b.as_str(),
            "place": "risks",
            "provider": "slack",
            "external_user_id": "U_BOB",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(relay_post.status().as_u16(), 200);

    let web_get = http
        .get(format!(
            "http://{ep_b}/internal/opened-places?decision_id={}",
            dec_b.as_str()
        ))
        .header("cookie", &web_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(web_get.status().as_u16(), 200);
    assert!(
        web_get
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("no-store")),
        "GET /internal/opened-places must return Cache-Control: no-store"
    );
    let web_places_json: serde_json::Value = web_get.json().await.unwrap();
    let web_places: BTreeSet<String> = web_places_json["places"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert!(web_places.contains("overview"));
    assert!(web_places.contains(&first_task_place));
    assert!(web_places.contains("risks"));

    // 4. Start SlackBridgeServer, post `/yunta note`, open confirmation modal (proving Web-opened
    //    places are NOT listed as unopened in Slack!), wait arm lock, submit modal -> Finished!
    let signing_secret = "slack-canonical-secret";
    let clock_ms = Arc::new(AtomicI64::new(1_700_000_200_000));
    let clock_c = Arc::clone(&clock_ms);
    let bridge_client = HttpClient::connect(
        &ep_b,
        &relay_tok_b,
        "bridge-slack-parity",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let bridge_srv = SlackBridgeServer::bind_with_clock(
        SlackBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            signing_secret: signing_secret.into(),
            reader_name: "bridge-slack-parity".into(),
            bot_user_id: "U_BOT".into(),
            default_channel: "C_PAR".into(),
            allowed_users: BTreeSet::from(["U_BOB".to_string(), "U_CAROL".to_string()]),
            default_project_id: "default".into(),
            default_workflow: "review".into(),
            public_url: Some(format!("http://{ep_b}")),
            poll_interval: Duration::from_secs(60),
            thread_store_path: None,
        },
        bridge_client,
        None,
        Arc::new(move || clock_c.load(Ordering::SeqCst)),
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge_srv.local_addr());

    // Post `/yunta note` via delegated BridgeRelay Slack HTTP slash command (`Surface::Bridge`,
    // resolving `U_BOB` -> `oidc:bob@acme.test` with `relayed_by`).
    let note_ts = clock_ms.load(Ordering::SeqCst) / 1_000;
    let note_text = format!(
        "--run {} note --decision {} plan Looks sharp from Slack.",
        run_b.id, dec_b
    );
    let note_form = serde_urlencoded::to_string([
        ("text", note_text.as_str()),
        ("user_id", "U_BOB"),
        ("channel_id", "C_PAR"),
        ("trigger_id", "slack-parity-note-1"),
    ])
    .unwrap();
    let note_sig = sign_slack_request(signing_secret, note_ts, note_form.as_bytes());
    let note_resp = http
        .post(format!("{bridge_url}/slack/commands"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", note_ts.to_string())
        .header("x-slack-signature", note_sig)
        .body(note_form)
        .send()
        .await
        .unwrap();
    assert_eq!(note_resp.status().as_u16(), 200);

    // Open Slack confirmation modal for `U_BOB` (who opened `overview` + `first_task_place`
    // on Web and `risks` via relay) AND negative control `U_CAROL` (who opened 0 places!).
    let all_places = yunta_bridge_slack::blocks::decision_review_places(&dec_view_b);
    let total_places = all_places.len();
    let bob_expected_opened = all_places
        .iter()
        .filter(|p| web_places.contains(p.as_str()))
        .count();
    assert!(
        bob_expected_opened >= 2,
        "expected Bob to have at least overview + first task opened, got {web_places:?} vs {all_places:?}"
    );

    let open_ts = clock_ms.load(Ordering::SeqCst) / 1_000;
    let open_payload = serde_json::to_string(&serde_json::json!({
        "type": "block_actions",
        "user": { "id": "U_BOB" },
        "trigger_id": "trig-open-1",
        "actions": [{
            "action_id": format!("yunta:decide:{dec_b}:approve"),
            "value": format!("{}:{dec_b}:approve", run_b.id),
            "action_ts": "1700000200.000000"
        }]
    }))
    .unwrap();
    let open_form = serde_urlencoded::to_string([("payload", open_payload.as_str())]).unwrap();
    let open_sig = sign_slack_request(signing_secret, open_ts, open_form.as_bytes());
    let open_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", open_ts.to_string())
        .header("x-slack-signature", open_sig)
        .body(open_form)
        .send()
        .await
        .unwrap();
    assert_eq!(open_resp.status().as_u16(), 200);
    let open_json: serde_json::Value = open_resp.json().await.unwrap();
    let modal_blocks = open_json["modal"]["blocks"]
        .as_array()
        .expect("modal blocks array");
    let modal_str = serde_json::to_string(&open_json["modal"]).unwrap();
    assert!(
        modal_str.contains(&format!(
            "*Reviewed places:* {bob_expected_opened}/{total_places}"
        )),
        "Bob's Slack confirmation modal must reflect Web-opened places ({bob_expected_opened}/{total_places}): {modal_str}"
    );
    let bob_unopened_text: String = modal_blocks
        .iter()
        .filter_map(|b| b.pointer("/text/text").and_then(|v| v.as_str()))
        .filter(|t| t.contains("Unopened place"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !bob_unopened_text.contains("overview") && !bob_unopened_text.contains(&first_task_place),
        "Bob's Slack modal must NOT list Web-opened `overview` or `{first_task_place}` as unopened: {bob_unopened_text}"
    );

    // Negative control: `U_CAROL` has NOT opened any place on Web, so her Slack modal MUST show
    // `0/{total_places}` reviewed and list both `overview` and `first_task_place` as unopened.
    let carol_payload = serde_json::to_string(&serde_json::json!({
        "type": "block_actions",
        "user": { "id": "U_CAROL" },
        "trigger_id": "trig-open-carol",
        "actions": [{
            "action_id": format!("yunta:decide:{dec_b}:approve"),
            "value": format!("{}:{dec_b}:approve", run_b.id),
            "action_ts": "1700000200.000001"
        }]
    }))
    .unwrap();
    let carol_form = serde_urlencoded::to_string([("payload", carol_payload.as_str())]).unwrap();
    let carol_sig = sign_slack_request(signing_secret, open_ts, carol_form.as_bytes());
    let carol_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", open_ts.to_string())
        .header("x-slack-signature", carol_sig)
        .body(carol_form)
        .send()
        .await
        .unwrap();
    assert_eq!(carol_resp.status().as_u16(), 200);
    let carol_json: serde_json::Value = carol_resp.json().await.unwrap();
    let carol_blocks = carol_json["modal"]["blocks"]
        .as_array()
        .expect("Carol modal blocks");
    let carol_modal_str = serde_json::to_string(&carol_json["modal"]).unwrap();
    assert!(
        carol_modal_str.contains(&format!("*Reviewed places:* 0/{total_places}")),
        "Unopened user Carol must show 0/{total_places} reviewed places: {carol_modal_str}"
    );
    let carol_unopened_text: String = carol_blocks
        .iter()
        .filter_map(|b| b.pointer("/text/text").and_then(|v| v.as_str()))
        .filter(|t| t.contains("Unopened place"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        carol_unopened_text.contains("overview") && carol_unopened_text.contains(&first_task_place),
        "Unopened user Carol must list both `overview` and `{first_task_place}` under Unopened places: {carol_unopened_text}"
    );

    let meta = open_json["modal"]["private_metadata"]
        .as_str()
        .unwrap()
        .to_string();

    // Advance past arm lock and submit Slack confirmation modal -> resolves decision!
    clock_ms.fetch_add(SLACK_CONFIRM_LOCK_MS + 100, Ordering::SeqCst);
    let sub_ts = clock_ms.load(Ordering::SeqCst) / 1_000;
    let sub_payload = serde_json::to_string(&serde_json::json!({
        "type": "view_submission",
        "user": { "id": "U_BOB" },
        "view": {
            "callback_id": "yunta:confirm",
            "private_metadata": meta,
            "state": {
                "values": {
                    "unopened_ack": {
                        "ack": {
                            "selected_options": [{ "value": "ack" }]
                        }
                    }
                }
            }
        }
    }))
    .unwrap();
    let sub_form = serde_urlencoded::to_string([("payload", sub_payload.as_str())]).unwrap();
    let sub_sig = sign_slack_request(signing_secret, sub_ts, sub_form.as_bytes());
    let sub_resp = http
        .post(format!("{bridge_url}/slack/interactions"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", sub_ts.to_string())
        .header("x-slack-signature", sub_sig)
        .body(sub_form)
        .send()
        .await
        .unwrap();
    assert_eq!(
        sub_resp.status().as_u16(),
        200,
        "Slack modal confirm failed: {}",
        sub_resp.text().await.unwrap_or_default()
    );

    until(disp_b.engine(), &run_b.id, "the run finishing", |run| {
        run.status == yunta_domain::event::RunStatus::Finished
    })
    .await;
    let evs_a = disp_a.engine().events_for_run(&run_a.id).unwrap();
    let evs_b = disp_b.engine().events_for_run(&run_b.id).unwrap();
    let slack_noted = evs_b
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionNoted { .. }))
        .expect("Slack DecisionNoted");
    assert_eq!(slack_noted.actor.via, Surface::Bridge);
    assert_eq!(slack_noted.actor.id, "oidc:bob@acme.test");
    assert!(
        slack_noted.actor.relayed_by.is_some(),
        "delegated Slack `/yunta note` must record relayed_by"
    );
    let slack_resolved = evs_b
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionResolved { .. }))
        .expect("Slack DecisionResolved");
    assert_eq!(slack_resolved.actor.via, Surface::Bridge);
    assert_eq!(slack_resolved.actor.id, "oidc:bob@acme.test");
    assert!(
        slack_resolved.actor.relayed_by.is_some(),
        "Slack modal resolve must record relayed_by"
    );

    assert_canonical_event_logs_match(
        "cli",
        &evs_a,
        Surface::Cli,
        "slack_bridge",
        &evs_b,
        Surface::Bridge,
        CanonicalizeOptions {
            normalize_timestamps: false,
            normalize_relayed_by: true,
        },
    );

    // Thread-scoped slash command carrying `thread_ts` must reject explicit `--run` override.
    let bad_thread_form = format!(
        "user_id=U_BOB&channel_id=C_PAR&thread_ts=1700000001.000100&text=--run+{}+stop",
        run_b.id.as_str()
    );
    let ts_reject = clock_ms.load(Ordering::SeqCst) / 1_000;
    let sig_reject = sign_slack_request(signing_secret, ts_reject, bad_thread_form.as_bytes());
    let reject_resp = http
        .post(format!("{bridge_url}/slack/commands"))
        .header("x-slack-request-timestamp", ts_reject.to_string())
        .header("x-slack-signature", sig_reject)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(bad_thread_form)
        .send()
        .await
        .unwrap();
    assert_eq!(reject_resp.status().as_u16(), 200);
    let rejected: serde_json::Value = reject_resp.json().await.unwrap();
    let refused = format!(
        "invalid [unsupported_run_flag]: /yunta --run {} stop\nfix: ",
        run_b.id
    );
    assert!(
        rejected["text"].as_str().unwrap().starts_with(&refused),
        "thread-scoped slash commands must reject --run overrides: {rejected}"
    );

    bridge_srv.stop().await;
    srv_a.stop().await;
    srv_b.stop().await;
}

/// A signed Slack request can only select a project the sender can run in the
/// bound team and channel. Every follow-up checks that same origin again.
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/domain/src/workspaces.rs`
#[tokio::test]
async fn workspace_intake_confirms_privately_without_posting_to_the_default_channel() {
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use yunta_bridge_slack::SlackApiClient;
    use yunta_protocol::methods::EventsSinceParams;
    use yunta_protocol::rpc::{RpcId, RpcRequest};
    use yunta_server::auth::AuthContext;

    let (tmp, disp) = setup_repo();
    let admin = AuthContext::local_admin("admin".into());
    let configure = async |method: &str, params: Value| {
        let reply = disp
            .handle_with_auth(
                RpcRequest::new(RpcId::Number(1), method, params),
                Surface::Cli,
                &admin,
            )
            .await;
        assert!(reply.error.is_none(), "{method} failed: {:?}", reply.error);
    };
    let token = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "slack-workspaces".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), disp.clone())
        .await
        .unwrap();
    let client = HttpClient::connect(
        &remote.local_addr().to_string(),
        &token,
        "slack-workspaces",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();

    let public_posts = Arc::new(AtomicUsize::new(0));
    let counter = public_posts.clone();
    let api = axum::Router::new().route(
        "/api/chat.postMessage",
        axum::routing::post(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { axum::Json(json!({"ok": true, "ts":"1700000000.000100"})) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}/api", listener.local_addr().unwrap());
    let api_task = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let secret = "slack-workspace-secret";
    let now_secs = 1_700_000_000;
    let bridge = SlackBridgeServer::bind_with_clock(
        SlackBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            signing_secret: secret.into(),
            default_channel: "C_BROADCAST".into(),
            default_workflow: "review".into(),
            poll_interval: Duration::from_millis(20),
            ..Default::default()
        },
        client,
        Some(
            SlackApiClient::new(
                &api_url,
                "xoxb-private",
                &yunta_client::http::ClientCaBundle::default(),
            )
            .unwrap(),
        ),
        Arc::new(move || now_secs * 1_000),
    )
    .await
    .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let command =
        async |team: &str, channel: &str, user: &str, trigger: &str, thread: &str, text: &str| {
            let body = serde_urlencoded::to_string([
                ("team_id", team),
                ("channel_id", channel),
                ("user_id", user),
                ("trigger_id", trigger),
                ("thread_ts", thread),
                ("text", text),
            ])
            .unwrap();
            let signature = sign_slack_request(secret, now_secs, body.as_bytes());
            let reply: Value = http
                .post(format!("http://{}/slack/commands", bridge.local_addr()))
                .header("content-type", "application/x-www-form-urlencoded")
                .header("x-slack-request-timestamp", now_secs.to_string())
                .header("x-slack-signature", signature)
                .body(body)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(reply["response_type"], "ephemeral", "{reply}");
            assert_eq!(reply["mrkdwn"], false);
            reply["text"].as_str().unwrap().to_string()
        };
    let alice =
        async |trigger: &str, text: &str| command("T1", "C1", "U1", trigger, "", text).await;
    let denied = alice("before", "run review --project restricted Check totals").await;
    assert!(denied.contains("unavailable"));
    assert!(!denied.contains("restricted"));
    for name in ["billing", "restricted"] {
        let path = tmp.path().join(name);
        init_slack_project(&path);
        configure("project.add", json!({ "name": name, "path": path })).await;
    }
    configure(
        "workspace.save",
        json!({"workspace":{
            "id":"store","name":"Store","projects":["default","billing","restricted"],
            "channels":[{"team_id":"T1","channel_id":"C1"}],
            "members":[
                {"subject":"alice","slack_user_id":"U1","project":"default","access":"run"},
                {"subject":"alice","slack_user_id":"U1","project":"billing","access":"run"},
                {"subject":"bob","slack_user_id":"U2","project":"default","access":"run"}
            ]
        }}),
    )
    .await;
    configure("workspace.save", json!({"workspace":{
        "id":"finance","name":"Finance","projects":["restricted"],
        "members":[{"subject":"owner","project":"restricted","access":"approve"}],
        "operations":[{"name":"reconcile","project":"restricted","workflow":"review","consumers":["store"]}]
    }})).await;

    let thread = "1700000000.000101";
    let submit = "run review --workspace store Check billing totals";
    let choices = command("T1", "C1", "U1", "submit", thread, submit).await;
    assert!(
        choices.contains("billing") && choices.contains("default"),
        "{choices}"
    );
    assert!(!choices.contains("restricted"));
    assert!(
        choices.contains("mentions billing") && !choices.contains("/yunta start"),
        "{choices}"
    );
    assert_eq!(
        command("T1", "C1", "U1", "submit", thread, submit).await,
        choices
    );
    let id = choices
        .split_once("/yunta select ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    assert_eq!(
        alice("invalid", "run review --project restricted Check totals").await,
        denied
    );
    assert_eq!(
        alice("wrong", "run review --workspace finance Check totals").await,
        denied
    );
    assert_eq!(command("T2", "C1", "U1", "team", "", submit).await, denied);
    assert_eq!(
        command("T1", "C2", "U1", "channel", "", submit).await,
        denied
    );
    assert_eq!(
        command(
            "T1",
            "C1",
            "U2",
            "user",
            "",
            &format!("select {id} default")
        )
        .await,
        denied
    );
    assert_eq!(
        alice("hidden", &format!("select {id} restricted")).await,
        denied
    );

    let ready = alice("pick", &format!("select {id} default")).await;
    assert!(ready.contains(&format!("/yunta start {id}")), "{ready}");
    assert!(
        ready.contains("Local repository") && ready.contains("Write scope"),
        "{ready}"
    );
    assert!(!ready.contains(tmp.path().to_str().unwrap()));
    let explicit = alice("explicit", "run --project billing review Check invoices").await;
    assert!(
        explicit.contains("billing") && explicit.contains("/yunta start"),
        "{explicit}"
    );
    let handoff = alice("request", "request reconcile Check the totals").await;
    assert!(handoff.contains("owning team"), "{handoff}");
    assert!(!handoff.contains("restricted"));
    let combined = alice(
        "combined",
        "run review --project default --operation reconcile Check totals",
    )
    .await;
    assert!(
        combined.contains("owning team") && combined.contains("default"),
        "{combined}"
    );
    assert!(!combined.contains("restricted") && !combined.contains("/yunta start"));
    let dependent = combined.split_once("/yunta status ").unwrap().1;
    assert_eq!(
        alice("too-early", &format!("start {dependent}")).await,
        denied
    );
    configure("work.respond", json!({"id":dependent,"action":"decline"})).await;
    let declined = alice("declined", &format!("status {dependent}")).await;
    assert!(declined.contains("declined") && !declined.contains("restricted"));
    assert!(disp.engine().list_runs().unwrap().is_empty());

    let started = alice("start", &format!("start {id}")).await;
    assert_eq!(alice("start", &format!("start {id}")).await, started);
    let runs = disp.engine().list_runs().unwrap();
    assert_eq!(runs.len(), 1, "{started}");
    let run_id = &runs[0].id;
    assert!(started.contains(run_id.as_str()), "{started}");
    let events = disp.engine().events_for_run(run_id).unwrap();
    assert_eq!(events[0].actor.id, "alice");
    assert_eq!(events[0].actor.via, Surface::Bridge);
    assert!(events[0].actor.relayed_by.is_some());
    let target = runs[0].target.as_ref().unwrap();
    assert_eq!(target.workspace.as_deref(), Some("store"));
    assert_eq!(target.project_id, "default");
    assert_eq!(target.work_item.as_deref(), Some(id));
    let status = alice("status", &format!("--run {run_id} status")).await;
    assert!(status.contains(run_id.as_str()), "{status}");
    assert_eq!(
        command("T1", "C1", "U1", "thread", thread, "status").await,
        status
    );
    assert_eq!(
        command("T1", "C1", "U2", "other", "", &format!("status {id}")).await,
        denied
    );
    assert!(!alice("ambiguous", "status").await.contains(run_id.as_str()));
    let second = command("T1", "C1", "U1", "second", thread, submit).await;
    assert_ne!(second, choices);
    let ambiguous = command("T1", "C1", "U1", "ambiguous", thread, "status").await;
    assert!(ambiguous.contains("<work-id>") && !ambiguous.contains(id));
    assert!(alice("stop", &format!("--run {run_id} stop"))
        .await
        .contains("Open Yunta"));
    assert_eq!(
        disp.engine().get_run(run_id).unwrap().status,
        yunta_domain::event::RunStatus::Waiting
    );

    let cursor = disp
        .outbox()
        .record_checked("run_stopped", run_id.clone(), json!({}))
        .unwrap();
    let reader = EventsSinceParams {
        since: None,
        reader: Some("bridge-slack".into()),
        limit: None,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        loop {
            let page = disp.outbox().since(&reader).unwrap();
            if page.events.is_empty() && page.next_cursor >= cursor {
                break;
            }
            tick.tick().await;
        }
    })
    .await
    .expect("the bridge acknowledges scoped events");
    assert_eq!(public_posts.load(Ordering::SeqCst), 0);
    bridge.stop().await;
    remote.stop().await;
    api_task.abort();
}
