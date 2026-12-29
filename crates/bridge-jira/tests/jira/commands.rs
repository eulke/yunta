//! What a command written on an issue leaves there: one answer, in the words the shell prints.
//!
//! The comments go over the wire to a Jira of the test, which can be slow or refuse them.

use std::sync::Arc;

use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::{post, MethodRouter};
use axum::Json;
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::Notify;
use yunta_bridge::RunningBridge;
use yunta_domain::config::{HostConfig, KnownCli};
use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};
use yunta_domain::id::{ProviderId, RunId};
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_protocol::methods::RunRequest;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_testkit::parity::until;

use crate::support::{config, seen, within, App, Issues, Jira, Who, BOB};

/// The issue whose comments give the commands.
const ISSUE: &str = "PAY-7";

/// A run whose first step waits for an answer because its account is out of quota, and the bridge of
/// [`ISSUE`]. No issue started the run, so each event names it, as a relay in front of the bridge
/// can. From here on every session works only once a person interrupts it. The provider of Claude
/// Code lists Haiku 5.5 alone.
struct RunInJira {
    app: App,
    run: RunId,
    bridge: RunningBridge,
    jira: Jira,
}

impl RunInJira {
    /// The bridge posts its comments to the route `comments`.
    async fn with(comments: MethodRouter<Issues>) -> Self {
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
        let request = RunRequest {
            workflow: "plan".into(),
            ..RunRequest::default()
        };
        let alice = Actor::person("oidc:alice@acme.test", Surface::Cli);
        let run = app.engine().start_run(&request, alice).await.unwrap();
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        from_here_on(ProtocolTestMode::WaitForSteerOrInterrupt);

        let jira = Jira::taking_comments_with(comments).await;
        Self {
            bridge: app.bridge(config(), Some(jira.api())).await,
            app,
            run: run.id,
            jira,
        }
    }

    /// As [`Self::with`], in a Jira that takes every comment, and the answers to commands it gets.
    async fn answering() -> (Self, UnboundedReceiver<(String, Value)>) {
        let (sent, said) = unbounded_channel();
        let takes = post(
            move |Path(issue): Path<String>, Json(comment): Json<Value>| async move {
                sent.send((issue, comment)).unwrap();
                StatusCode::CREATED
            },
        );
        (Self::with(takes).await, said)
    }

    /// The status the bridge answers Jira with once bob comments `text` on the issue. The same
    /// `delivery` is the same event.
    async fn comments(&self, delivery: &str, text: &str) -> u16 {
        self.comments_as(BOB, delivery, text).await.0
    }

    /// Jira sends again what it takes for lost.
    async fn comments_again(&self, delivery: &str, text: &str) {
        let answered = self.comments_as(BOB, delivery, text).await;
        assert_eq!(answered, seen(), "{text}");
    }

    async fn comments_as(&self, (account, kind): Who, delivery: &str, text: &str) -> (u16, Value) {
        let event = json!({
            "webhook_event_id": delivery,
            "issue_key": ISSUE,
            "summary": "Add feature",
            "actor_account_id": account,
            "actor_account_type": kind,
            "comment_body": text,
            "run_id": self.run,
        });
        self.jira.sends(&self.bridge, &event).await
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

/// The comment that answers the command of `delivery` with `lines`, each as code, with the mark that
/// keeps the bridge from reading its own comment.
fn answer(delivery: &str, lines: &[&str]) -> Value {
    let items = lines.iter().map(|line| {
        let line = json!({"type": "text", "text": line, "marks": [{"type": "code"}]});
        let line = json!({"type": "paragraph", "content": [line]});
        json!({"type": "listItem", "content": [line]})
    });
    let items: Vec<_> = items.collect();
    json!({
        "body": {
            "version": 1, "type": "doc",
            "content": [{"type": "bulletList", "content": items}],
        },
        "properties": [{
            "key": "yunta.bridge",
            "value": {"origin": "bridge-jira", "webhook_event_id": delivery},
        }],
    })
}

/// A person who gives a command in a comment reads on the same issue, in one comment, what the
/// engine applied and what it warns about. A command that applies nothing leaves no comment, and
/// neither does the same delivery again. No answer waits for the run: its step works the whole
/// time, until a person interrupts it.
///
/// Reached by: `crates/bridge/src/apply.rs`, `crates/render/src/plan.rs`
#[tokio::test]
async fn a_command_in_jira_leaves_one_comment_with_what_it_applied() {
    let (jira, mut said) = RunInJira::answering().await;
    let on_the_issue = |comment| Some((ISSUE.to_owned(), comment));

    let retry = "/yunta decide retry --model claude/claude-haiku-9-9";
    assert_eq!(jira.comments("ev-retry", retry).await, 200);
    let comment = answer(
        "ev-retry",
        &[
            "Goes on with Haiku 9.9",
            "warning: Claude Code does not list 'claude-haiku-9-9'. Yunta passes it as you wrote \
             it.",
        ],
    );
    assert_eq!(
        within("Jira getting what the retry applied", said.recv()).await,
        on_the_issue(comment)
    );
    jira.works().await;
    jira.comments_again("ev-retry", retry).await;

    assert_eq!(jira.comments("ev-stop", "/yunta stop").await, 200);
    let resume = "/yunta resume --model claude/claude-haiku-9-9";
    assert_eq!(jira.comments("ev-resume", resume).await, 200);
    let comment = answer(
        "ev-resume",
        &[
            "Goes on with Haiku 9.9",
            "warning: Claude Code does not list 'claude-haiku-9-9'. Yunta passes it as you wrote \
             it.",
        ],
    );
    assert_eq!(
        within("Jira getting what the resume applied", said.recv()).await,
        on_the_issue(comment)
    );
    jira.works().await;
    jira.comments_again("ev-resume", resume).await;

    let goes_on = "/yunta say --interrupt go on";
    assert_eq!(jira.comments("ev-say", goes_on).await, 200);
    let asks = || jira.app.read(&jira.run).status == RunStatus::Waiting;
    until("the run asking at its gate", asks).await;
    let note = "/yunta note plan Tighter scope.";
    assert_eq!(jira.comments("ev-note", note).await, 200);
    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(jira.comments("ev-grant", grant).await, 200);
    let comment = answer("ev-grant", &["Granted the run 5 more visits"]);
    assert_eq!(
        within("Jira getting what the grant applied", said.recv()).await,
        on_the_issue(comment)
    );
    assert!(said.try_recv().is_err(), "nothing else is said");
    jira.stop().await;
}

/// A person whose command is refused reads why on the same issue, in one comment that names the
/// command: one nobody can read, a model that is not there or that the organization forbids, a
/// step that is not there, how a run goes, which says what it used. The words are the ones the
/// shell prints, and the delivery counts as handled, so Jira does not send it again. The run keeps
/// its log, and the same delivery again says nothing and runs nothing, even when the command would
/// be taken by then. A person that Yunta does not know is told nothing.
///
/// Reached by: `crates/bridge/src/refusal.rs`, `crates/bridge/src/apply.rs`, `crates/bridge/src/written_command.rs`, `crates/render/src/plan.rs`, `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn a_command_refused_in_jira_is_answered_there_once() {
    let (jira, mut said) = RunInJira::answering().await;
    let on_the_issue = |comment| Some((ISSUE.to_owned(), comment));
    jira.app.engine().set_active_policy(Some(OrgPolicy {
        trusted_identity_mapping: true,
        models_allow: vec!["haiku".into()],
        ..OrgPolicy::default()
    }));
    let before = jira.events();

    let early = "/yunta resume --model claude/claude-haiku-5-5";
    let no_node = format!("run '{}' has no node 'nowhere'", jira.run);
    let refused = [
        (
            "ev-typo",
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
            "ev-model",
            "/yunta decide retry --model acme/haiku",
            vec![
                "invalid: /yunta decide retry --model acme/haiku",
                "There is no provider 'acme'.",
                "fix: Use one of: claude, codex, antigravity.",
            ],
        ),
        (
            "ev-policy",
            "/yunta decide retry --model claude/claude-opus-5-6",
            vec![
                "refused: /yunta decide retry --model claude/claude-opus-5-6",
                "model 'claude-opus-5-6' is not allowed by organization policy (allowed: haiku)",
            ],
        ),
        (
            "ev-step",
            "/yunta grant 10m --cap wall_time --node nowhere",
            vec![
                "invalid: /yunta grant 10m --cap wall_time --node nowhere",
                &no_node,
                "fix: Name a node of its workflow.",
            ],
        ),
        (
            "ev-early",
            early,
            vec![
                "invalid: /yunta resume --model claude/claude-haiku-5-5",
                "plan failed and waits for an answer. Answer it with retry and the model.",
            ],
        ),
        (
            "ev-status",
            "/yunta status",
            vec![
                "refused: /yunta status",
                "Everybody here would read the answer, and it says what the run used.",
                "fix: Open the run in Yunta.",
            ],
        ),
    ];
    for (delivery, command, lines) in refused {
        assert_eq!(jira.comments(delivery, command).await, 200, "{command}");
        let comment = answer(delivery, &lines);
        assert_eq!(
            within("Jira getting why a command is refused", said.recv()).await,
            on_the_issue(comment)
        );
        jira.comments_again(delivery, command).await;
    }
    let stranger = ("acct-stranger", "atlassian");
    for (event, command) in [
        ("ev-stranger-1", "/yunta stopp"),
        ("ev-stranger-2", "/yunta stop"),
    ] {
        let (status, why) = jira.comments_as(stranger, event, command).await;
        let answered = (status, why["error"]["rule"].as_str());
        assert_eq!(answered, (403, Some("account_not_linked")), "{command}");
    }
    assert_eq!(jira.events(), before, "a refused command changes nothing");

    let retry = "/yunta decide retry --model claude/claude-haiku-5-5";
    assert_eq!(jira.comments("ev-retry", retry).await, 200);
    let comment = answer("ev-retry", &["Goes on with Haiku 5.5"]);
    assert_eq!(
        within("Jira getting what the retry applied", said.recv()).await,
        on_the_issue(comment),
        "nothing was said of a delivery sent again, or to somebody Yunta does not know"
    );
    jira.works().await;
    assert_eq!(jira.comments("ev-stop", "/yunta stop").await, 200);
    let stopped = jira.events();
    jira.comments_again("ev-early", early).await;
    assert_eq!(
        jira.events(),
        stopped,
        "a refused command does not run later"
    );
    assert!(said.try_recv().is_err(), "nothing else is said");
    jira.stop().await;
}

/// Jira that is slow to take the comment on what a command applied, and then refuses it, changes
/// nothing: the bridge answers the delivery at once, and the same delivery again neither runs the
/// command nor comments a second time. The same holds for a command that is refused.
///
/// Reached by: `crates/bridge/src/deliveries.rs`, `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn a_comment_jira_refuses_changes_nothing_of_its_command() {
    let (sent, mut tried) = unbounded_channel();
    let refuses = Arc::new(Notify::new());
    let refused = Arc::clone(&refuses);
    let jira = RunInJira::with(post(move |Json(comment): Json<Value>| async move {
        sent.send(comment).unwrap();
        refused.notified().await;
        StatusCode::FORBIDDEN
    }))
    .await;

    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(jira.comments("ev-grant", grant).await, 200);
    let said = within("the bridge saying what the grant applied", tried.recv()).await;
    let comment = answer("ev-grant", &["Granted the run 5 more visits"]);
    assert_eq!(said, Some(comment));
    jira.comments_again("ev-grant", grant).await;
    refuses.notify_one();
    jira.comments_again("ev-grant", grant).await;
    let events = jira.app.log(&jira.run);
    let granted = events
        .iter()
        .filter(|event| matches!(event.body, EventBody::GrantRecorded { .. }));
    assert_eq!(granted.count(), 1);

    let another = "/yunta grant 7 --cap visits";
    assert_eq!(jira.comments("ev-again", another).await, 200);
    let said = within(
        "the bridge saying what the second grant applied",
        tried.recv(),
    )
    .await;
    let comment = answer("ev-again", &["Granted the run 7 more visits"]);
    assert_eq!(said, Some(comment));

    let refused = "/yunta grant 5 --cap bananas";
    let before = jira.events();
    assert_eq!(jira.comments("ev-refused", refused).await, 200);
    let said = within("the bridge saying why the grant is refused", tried.recv()).await;
    let lines = [
        "invalid: /yunta grant 5 --cap bananas",
        "unknown cap 'bananas'; expected one of cost, tokens, session_cost, session_tokens, \
         wall_time, visits, memory, processes, disk",
    ];
    assert_eq!(said, Some(answer("ev-refused", &lines)));
    jira.comments_again("ev-refused", refused).await;
    refuses.notify_waiters();
    jira.comments_again("ev-refused", refused).await;
    assert_eq!(jira.events(), before, "a refused command changes nothing");
    assert!(tried.try_recv().is_err(), "nothing else is said");
    jira.stop().await;
}

/// A command on a Jira issue without a Yunta run fails with `not_found` + `run_not_found` and
/// posts clean plain-English problem and fix guidance.
#[tokio::test]
async fn a_command_on_an_issue_without_a_run_reports_run_not_found() {
    let (jira, mut said) = RunInJira::answering().await;
    let event = json!({
        "webhook_event_id": "ev-no-run",
        "issue_key": "PAY-999",
        "summary": "Untracked issue",
        "actor_account_id": BOB.0,
        "actor_account_type": BOB.1,
        "comment_body": "/yunta stop",
    });
    let (status, body) = jira.jira.sends(&jira.bridge, &event).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["refused"]["code"], "not_found", "{body}");
    assert_eq!(body["refused"]["rule"], "run_not_found", "{body}");

    let expected = answer(
        "ev-no-run",
        &[
            "not found: /yunta stop",
            "No Yunta run belongs to Jira issue 'PAY-999'.",
            "fix: Start a run with '/yunta run' or name a run with '--run <id>'.",
        ],
    );
    assert_eq!(
        within("Jira getting run_not_found refusal", said.recv()).await,
        Some(("PAY-999".to_owned(), expected))
    );
    jira.stop().await;
}
