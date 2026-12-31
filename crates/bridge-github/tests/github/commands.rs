//! What a command written on an issue leaves there: one answer, in the words the shell prints.
//!
//! The comments go over the wire to a GitHub of the test, which can be slow or refuse them.

use std::sync::Arc;

use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::{post, MethodRouter};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::Notify;
use yunta_bridge::RunningBridge;
use yunta_connector_github::github::{GitHubForge, GitHubForgeConfig};
use yunta_domain::config::{HostConfig, KnownCli};
use yunta_domain::event::{EventBody, RunStatus};
use yunta_domain::id::{ProviderId, RunId};
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_testkit::parity::until;

use crate::support::{comment, config, follow, seen, within, App, GitHub, Who, ALICE};

/// A run whose first step waits for an answer because its account is out of quota, and the bridge
/// of the issue it belongs to, `acme/app#42`. From here on every session works only once a person
/// interrupts it. The provider of Claude Code lists Haiku 5.5 alone.
struct RunOnGitHub {
    app: App,
    run: RunId,
    bridge: RunningBridge,
    github: GitHub,
}

impl RunOnGitHub {
    /// The bridge posts its comments to the route `comments`.
    async fn with(comments: MethodRouter) -> Self {
        let app = App::start().await;
        let from_here_on = |mode| {
            let sessions = ProtocolTestProvider::factory(mode, TestProviderTrace::new());
            app.engine().set_provider_factory(sessions);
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
        app.engine()
            .record_models(&HostConfig::default(), &provider, claude);
        let run = app.run_of(42).await.id;
        from_here_on(ProtocolTestMode::WaitForSteerOrInterrupt);

        let api = Router::new().route("/repos/acme/app/issues/{number}/comments", comments);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_at = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, api).await });
        let forge = GitHubForge::new(
            GitHubForgeConfig::new("acme", "app", "ghs_token").with_api_base_url(api_at),
            reqwest::Client::builder(),
        );
        Self {
            bridge: app.bridge(config(), Arc::new(forge.unwrap())).await,
            app,
            run,
            github: GitHub::new(),
        }
    }

    /// As [`Self::with`], on a GitHub that takes every comment, and the answers to commands it gets.
    async fn answering() -> (Self, UnboundedReceiver<(u64, String)>) {
        let (sent, said) = unbounded_channel();
        let takes = post(
            move |Path(number): Path<u64>, Json(body): Json<Value>| async move {
                if let Some(answer) = answer_to_a_command(&body) {
                    sent.send((number, answer)).unwrap();
                }
                (StatusCode::CREATED, Json(json!({ "id": 1 })))
            },
        );
        (Self::with(takes).await, said)
    }

    /// The status the bridge answers GitHub with once alice comments `text` on the issue. The same
    /// comment is the same delivery.
    async fn comments(&self, id: u64, text: &str) -> u16 {
        self.comments_as(ALICE, id, text).await.0
    }

    /// Sends the comment `id` again, as GitHub does when somebody asks for its delivery once more.
    async fn comments_again(&self, id: u64, text: &str) {
        let answered = self.comments_as(ALICE, id, text).await;
        assert_eq!(answered, seen(), "{text}");
    }

    async fn comments_as(&self, who: Who, id: u64, text: &str) -> (u16, Value) {
        self.delivers(who, &format!("delivery-{id}"), id, text)
            .await
    }

    async fn delivers(&self, who: Who, delivery: &str, id: u64, text: &str) -> (u16, Value) {
        let issue = json!({"number": 42, "title": "Add feature"});
        let event = comment("acme/app", &issue, id, text, who);
        self.github
            .sends(&self.bridge, "issue_comment", delivery, &event)
            .await
    }

    /// Waits until a session works on the run's step, which it does until a person interrupts it.
    async fn works(&self) {
        let works = || {
            let run = self.app.read(&self.run);
            run.sessions.iter().any(|session| session.active)
        };
        until("a session working", works).await;
    }

    /// How many events the run has.
    fn events(&self) -> usize {
        self.app.log(&self.run).len()
    }

    async fn stop(self) {
        self.bridge.stop().await;
        self.app.remote.stop().await;
    }
}

/// What `body` says as an answer to a command, `None` for a comment about an event of the run.
fn answer_to_a_command(body: &Value) -> Option<String> {
    let text = body["body"].as_str().unwrap();
    let about_an_event = text.starts_with("### Yunta ") || text.starts_with("Yunta run ");
    (!about_an_event).then(|| text.to_owned())
}

/// The comment that answers a command with `lines`, each as code.
fn answer(lines: &[&str]) -> String {
    let items: String = lines.iter().map(|line| format!("- `{line}`\n")).collect();
    format!("{items}\n<!-- yunta:bridge-github -->")
}

/// A person who gives a command in a comment reads on the same issue, in one comment, what the
/// engine applied and what it warns about. A model's name calls nobody there and starts no
/// command. A command that applies nothing leaves no comment, and neither does the same delivery
/// again. No answer waits for the run, because GitHub gives ten seconds: its step works the whole
/// time, until a person interrupts it.
///
/// Reached by: `crates/bridge/src/apply.rs`, `crates/render/src/plan.rs`
#[tokio::test]
async fn a_command_on_github_leaves_one_comment_with_what_it_applied() {
    let (github, mut said) = RunOnGitHub::answering().await;

    let retry = "/yunta decide retry --model claude/claude-haiku-9-9";
    assert_eq!(github.comments(1, retry).await, 200);
    let applied = answer(&[
        "Goes on with Haiku 9.9",
        "warning: Claude Code does not list 'claude-haiku-9-9'. Yunta passes it as you wrote it.",
    ]);
    assert_eq!(
        within("GitHub getting what the retry applied", said.recv()).await,
        Some((42, applied))
    );
    github.works().await;
    github.comments_again(1, retry).await;

    assert_eq!(github.comments(2, "/yunta stop").await, 200);
    let resume = "/yunta resume --model claude/@acme/haiku";
    assert_eq!(github.comments(3, resume).await, 200);
    let applied = answer(&[
        "Goes on with @acme/haiku",
        "warning: Claude Code does not list '@acme/haiku'. Yunta passes it as you wrote it.",
    ]);
    assert_eq!(
        within("GitHub getting what the resume applied", said.recv()).await,
        Some((42, applied))
    );
    github.works().await;
    github.comments_again(3, resume).await;

    let goes_on = "/yunta say --interrupt go on";
    assert_eq!(github.comments(4, goes_on).await, 200);
    let asks = || github.app.read(&github.run).status == RunStatus::Waiting;
    until("the run asking at its gate", asks).await;
    let note = "/yunta note plan Tighter scope.";
    assert_eq!(github.comments(5, note).await, 200);
    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(github.comments(6, grant).await, 200);
    assert_eq!(
        within("GitHub getting what the grant applied", said.recv()).await,
        Some((42, answer(&["Granted the run 5 more visits"])))
    );
    assert!(said.try_recv().is_err(), "nothing else is said");
    github.stop().await;
}

/// A person whose command is refused reads why on the same issue, in one comment that names the
/// command: one nobody can read, a model that is not there or that the organization forbids, a
/// step that is not there, a decision somebody answered first, how a run goes, which says what it
/// used. The words are the ones the shell prints, and the delivery counts as handled. The run keeps
/// its log, and the same delivery again says nothing and runs nothing, even when the command would
/// be taken by then. A person that Yunta does not know is told nothing.
///
/// Reached by: `crates/bridge/src/refusal.rs`, `crates/render/src/plan.rs`, `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn a_command_refused_on_github_is_answered_there_once() {
    let (github, mut said) = RunOnGitHub::answering().await;
    let engine = github.app.engine();
    let decision = github.app.read(&github.run).decisions[0].id.clone();
    engine.set_active_policy(Some(OrgPolicy {
        trusted_identity_mapping: true,
        models_allow: vec!["haiku".into()],
        ..OrgPolicy::default()
    }));
    let before = github.events();

    let early = "/yunta resume --model claude/claude-haiku-5-5";
    let no_node = format!("run '{}' has no node 'nowhere'", github.run);
    let refused = [
        (
            "/yunta stopp",
            vec![
                "invalid: /yunta stopp",
                "Unknown '/yunta' subcommand 'stopp'.",
                "fix: Did you mean '/yunta stop'?",
                "Usage: /yunta stop [--run <id>]",
                "Example: /yunta stop",
            ],
        ),
        (
            "Not that one.\n\n/yunta decide retry --model acme/haiku the quota is out",
            vec![
                "invalid: /yunta decide retry --model acme/haiku the quota is out",
                "There is no provider 'acme'.",
                "fix: Use one of: claude, codex, antigravity.",
            ],
        ),
        (
            "/yunta decide retry --model claude/claude-opus-5-6",
            vec![
                "refused: /yunta decide retry --model claude/claude-opus-5-6",
                "model 'claude-opus-5-6' is not allowed by organization policy (allowed: haiku)",
            ],
        ),
        (
            "/yunta grant 10m --cap wall_time --node nowhere",
            vec![
                "invalid: /yunta grant 10m --cap wall_time --node nowhere",
                &no_node,
                "fix: Name a node of its workflow.",
            ],
        ),
        (
            early,
            vec![
                "invalid: /yunta resume --model claude/claude-haiku-5-5",
                "plan failed and waits for an answer. Answer it with retry and the model.",
            ],
        ),
        (
            "/yunta status",
            vec![
                "refused: /yunta status",
                "Everybody here would read the answer, and it says what the run used.",
                "fix: Open the run in Yunta.",
            ],
        ),
    ];
    for (delivery, (command, lines)) in (1..).zip(refused) {
        assert_eq!(github.comments(delivery, command).await, 200, "{command}");
        assert_eq!(
            within("GitHub getting why a command is refused", said.recv()).await,
            Some((42, answer(&lines)))
        );
        github.comments_again(delivery, command).await;
    }
    let mallory = (11, "mallory", "MEMBER");
    for (id, command) in [(11, "/yunta stopp"), (12, "/yunta stop")] {
        let (status, why) = github.comments_as(mallory, id, command).await;
        let answered = (status, why["error"]["rule"].as_str());
        assert_eq!(answered, (403, Some("account_not_linked")), "{command}");
    }
    assert_eq!(github.events(), before, "a refused command changes nothing");

    let retry = "/yunta decide retry --model claude/claude-haiku-5-5";
    assert_eq!(github.comments(21, retry).await, 200);
    let goes_on = answer(&["Goes on with Haiku 5.5"]);
    assert_eq!(
        within("GitHub getting what the retry applied", said.recv()).await,
        Some((42, goes_on)),
        "nothing was said of a delivery sent again, or to a person Yunta does not know"
    );
    github.works().await;
    let late = format!("/yunta decide --decision {decision} stop");
    assert_eq!(github.comments(22, &late).await, 200);
    let title = format!("conflict: {late}");
    let why = format!("decision '{decision}' was already answered with 'retry' by 'alice'");
    assert_eq!(
        within("GitHub getting who answered first", said.recv()).await,
        Some((42, answer(&[&title, &why])))
    );

    assert_eq!(github.comments(23, "/yunta stop").await, 200);
    let stopped = github.events();
    github.comments_again(5, early).await;
    assert_eq!(
        github.events(),
        stopped,
        "a refused command does not run later"
    );
    assert!(said.try_recv().is_err(), "nothing else is said");
    github.stop().await;
}

/// An organization that takes no approval from a bridge says so on the issue, once for each command,
/// to the person it knows. What they may do there without it, such as stopping the run, is done.
///
/// Reached by: `crates/bridge/src/refusal.rs`, `crates/server/src/auth.rs`
#[tokio::test]
async fn an_approval_github_may_not_bring_is_answered_with_where_to_give_it() {
    let (github, mut said) = RunOnGitHub::answering().await;
    follow(&github.app.daemon, OrgPolicy::default());
    let before = github.events();
    let approvals = [
        "/yunta decide retry",
        "/yunta grant 5 --cap visits",
        "/yunta note plan Tighter scope.",
    ];
    for (delivery, command) in (1..).zip(approvals) {
        assert_eq!(github.comments(delivery, command).await, 200, "{command}");
        let told = within("GitHub getting why it is not taken", said.recv()).await;
        let (number, why) = told.unwrap();
        assert_eq!(number, 42);
        for words in [command, "trusted_identity_mapping", "do it in Yunta"] {
            assert!(why.contains(words), "{words}: {why}");
        }
        github.comments_again(delivery, command).await;
    }
    assert_eq!(github.events(), before, "none of them changes the run");

    assert_eq!(github.comments(4, "/yunta stop").await, 200);
    assert_eq!(github.app.read(&github.run).status, RunStatus::Stopped);
    assert!(said.try_recv().is_err(), "nothing else is said");
    github.stop().await;
}

/// GitHub that is slow to take the comment on what a command applied, and then refuses it,
/// changes nothing: the bridge answers the delivery at once, and the same delivery again neither
/// runs the command nor comments a second time. The same holds for a command that is refused.
///
/// Reached by: `crates/bridge/src/deliveries.rs`, `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn a_comment_github_refuses_changes_nothing_of_its_command() {
    let (sent, mut tried) = unbounded_channel();
    let refuses = Arc::new(Notify::new());
    let refused = Arc::clone(&refuses);
    let github = RunOnGitHub::with(post(move |Json(body): Json<Value>| async move {
        if let Some(answer) = answer_to_a_command(&body) {
            sent.send(answer).unwrap();
            refused.notified().await;
        }
        StatusCode::INTERNAL_SERVER_ERROR
    }))
    .await;

    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(github.comments(1, grant).await, 200);
    let said = within("the bridge saying what the grant applied", tried.recv()).await;
    assert_eq!(said, Some(answer(&["Granted the run 5 more visits"])));
    github.comments_again(1, grant).await;
    refuses.notify_one();
    github.comments_again(1, grant).await;
    let events = github.app.log(&github.run);
    let granted = events
        .iter()
        .filter(|event| matches!(event.body, EventBody::GrantRecorded { .. }));
    assert_eq!(granted.count(), 1);

    let another = "/yunta grant 7 --cap visits";
    assert_eq!(github.comments(2, another).await, 200);
    let said = within("the bridge saying what the next one applied", tried.recv()).await;
    assert_eq!(said, Some(answer(&["Granted the run 7 more visits"])));
    // The client of GitHub sends one request at a time, so the next comment waits for this one.
    refuses.notify_one();

    let refused = "/yunta grant 5 --cap bananas";
    let before = github.events();
    assert_eq!(github.comments(3, refused).await, 200);
    let said = within("the bridge saying why the grant is refused", tried.recv()).await;
    let lines = [
        "invalid: /yunta grant 5 --cap bananas",
        "unknown cap 'bananas'; expected one of cost, tokens, session_cost, session_tokens, \
         wall_time, visits, memory, processes, disk",
    ];
    assert_eq!(said, Some(answer(&lines)));
    github.comments_again(3, refused).await;
    refuses.notify_one();
    github.comments_again(3, refused).await;
    assert_eq!(github.events(), before, "a refused command changes nothing");
    assert!(tried.try_recv().is_err(), "nothing else is said");
    github.stop().await;
}

/// A command is one line, so the rest of a note would be lost. The bridge adds none of it, and says
/// once what to do, without repeating the note.
#[tokio::test]
async fn a_note_of_several_lines_is_not_added() {
    let (github, mut said) = RunOnGitHub::answering().await;
    let note = "/yunta note plan Check header\r\nand timeout";
    for (delivery, id) in [("first", 9), ("of-another-webhook", 9), ("first", 9)] {
        let (_, answer) = github.delivers(ALICE, delivery, id, note).await;
        assert_ne!(answer["relayed"], json!(true), "{answer}");
    }
    let (number, told) = within("GitHub getting why", said.recv()).await.unwrap();
    assert_eq!(number, 42);
    for words in [
        "Note not added",
        "Add note",
        "one line",
        "<!-- yunta:bridge-github -->",
    ] {
        assert!(told.contains(words), "{words}: {told}");
    }
    assert!(
        !told.contains("header") && !told.contains("timeout"),
        "{told}"
    );
    let events = github.app.log(&github.run);
    let noted =
        |event: &yunta_domain::event::Event| matches!(event.body, EventBody::DecisionNoted { .. });
    assert!(!events.iter().any(noted));
    assert!(said.try_recv().is_err(), "nothing else is said");
    github.stop().await;
}

/// A command on an issue without a Yunta run fails with `not_found` + `run_not_found` and posts
/// clean plain-English problem and fix guidance.
#[tokio::test]
async fn a_command_on_an_issue_without_a_run_reports_run_not_found() {
    let (github, mut said) = RunOnGitHub::answering().await;
    let issue = json!({"number": 999, "title": "Untracked issue"});
    let event = comment("acme/app", &issue, 50, "/yunta stop", ALICE);
    let (status, body) = github
        .github
        .sends(&github.bridge, "issue_comment", "delivery-no-run", &event)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["refused"]["code"], "not_found", "{body}");
    assert_eq!(body["refused"]["rule"], "run_not_found", "{body}");

    let expected = answer(&[
        "not found: /yunta stop",
        "No Yunta run belongs to 'acme/app#999'.",
        "fix: Start a run with '/yunta run' or name a run with '--run <id>'.",
    ]);
    assert_eq!(
        within("GitHub getting run_not_found refusal", said.recv()).await,
        Some((999, expected))
    );
    github.stop().await;
}
