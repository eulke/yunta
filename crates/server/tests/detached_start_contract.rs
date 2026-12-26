//! `run.start` with `return_after_commit` answers as soon as the run exists, with the run as the
//! daemon reads it after starting its drive, and the daemon drives the run on; without it the
//! call answers once the run settles. Everything else a start answers is the same either way: a
//! refusal carries its launch report, a reserved name is refused, and one idempotency key gives
//! one run however close its starts come. A drive that fails after a detached answer stops the
//! run with its fault, as an inline drive does. `run.resume` takes the same field, and a call
//! that waits for its run does not hold it: the run goes on when the caller hangs up.
//!
//! A test holds the run's first node with a provider whose session opens only once the test
//! releases it, so whether the call answered before the node ended needs no clock. Each wait is
//! bounded, so a call that drives inline or a drive that never ends fails the test instead of
//! hanging it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, Notify};
use yunta_domain::event::{RunStatus, StopReason, Surface};
use yunta_domain::id::{RunId, Timestamp};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{PreflightMode, Role, RunPreflightParams, RunRequest};
use yunta_protocol::rpc::{RpcId, RpcNotification, RpcRequest};
use yunta_protocol::views::{PreflightIssueKind, PreflightReport, RunView, SubscriptionEvent};
use yunta_providers::declaration::ProviderKind;
use yunta_providers::port::{ProviderError, ProviderRuntime, Session, SessionSpec};
use yunta_server::auth::{AuthContext, WEB_SESSION_COOKIE_NAME};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};

/// How long a test waits for a call to answer, a session to open or a run to settle before it
/// fails: a drive of these workflows takes well under a second, so only a wait that would never
/// end reaches it on a loaded machine.
const WAIT_BOUND: Duration = Duration::from_secs(60);

/// The repository's `.yunta/config.yaml`: the runner `builder` on `claude`, one run at a time,
/// so a second run of one key would be refused for the place the first holds.
const PROJECT_CONFIG: &str =
    "version: 1\nlimits:\n  parallel_runs: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n";

/// One agent node, `work`, over the run's required request.
const HELD_WORKFLOW: &str = r#"version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
inputs:
  request: { type: text, required: true }
nodes:
  work:
    kind: agent
    prompt: "Summarize ${inputs.request}"
    outputs:
      summary: text
"#;

/// The agent node `work`, then a call of the workflow `leaf`.
const CALLS_WORKFLOW: &str = r#"version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    prompt: Summarize the repository
    outputs:
      summary: text
  sub:
    kind: call
    after: [work]
    workflow: leaf
"#;

/// One command node that succeeds.
const LEAF_WORKFLOW: &str = r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: command
    script: "true"
"#;

/// Two signals around the opening of each agent session: the provider raises `opening` once a
/// drive opens a session, and opens it only after the test raises `release`. Each signal keeps
/// its permit, so neither side must be waiting first.
#[derive(Clone, Default)]
struct Hold {
    opening: Arc<Notify>,
    release: Arc<Notify>,
}

/// A provider that fulfills every node, each session once [`Hold::release`] lets it open.
struct HeldProvider {
    hold: Hold,
    inner: ProtocolTestProvider,
}

impl ProviderRuntime for HeldProvider {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        Box::pin(async move {
            self.hold.opening.notify_one();
            self.hold.release.notified().await;
            self.inner.open(spec).await
        })
    }
}

/// A repository with the workflows `held`, `calls` and `leaf`, served by a dispatcher that owns
/// itself as a daemon's does, and whose agent sessions open as [`Fixture::hold`] lets them.
struct Fixture {
    tmp: TempDir,
    engine: Arc<Engine>,
    disp: Arc<Dispatcher>,
    hold: Hold,
}

fn fixture() -> Fixture {
    fixture_whose_sessions(ProtocolTestMode::AutoFulfill)
}

/// [`fixture`] whose sessions, once they open, do what `mode` says.
fn fixture_whose_sessions(mode: ProtocolTestMode) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    for dir in [&repo.join(".yunta/workflows"), &person, &data] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(repo.join(".yunta/config.yaml"), PROJECT_CONFIG).unwrap();
    for (name, text) in [
        ("held", HELD_WORKFLOW),
        ("calls", CALLS_WORKFLOW),
        ("leaf", LEAF_WORKFLOW),
    ] {
        std::fs::write(repo.join(format!(".yunta/workflows/{name}.yaml")), text).unwrap();
    }
    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join("git"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "initial"]).unwrap();

    let clock: Clock = Arc::new(|| Timestamp::from_millis(1_780_000_000_000));
    let engine = Arc::new(
        Engine::open(
            repo,
            person,
            data,
            Arc::new(InMemoryForge::new()),
            clock,
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let hold = Hold::default();
    let trace = TestProviderTrace::new();
    let provider_hold = hold.clone();
    engine.set_provider_factory(Arc::new(move |kind| {
        Box::new(HeldProvider {
            hold: provider_hold.clone(),
            inner: ProtocolTestProvider::new(kind, mode.clone(), Arc::clone(&trace)),
        })
    }));
    let disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&engine),
            tmp.path().join("yunta.sock"),
            "local-admin".into(),
        )
        .unwrap(),
    );
    disp.attach_self(&disp);
    Fixture {
        tmp,
        engine,
        disp,
        hold,
    }
}

async fn rpc(disp: &Dispatcher, method: &str, params: Value) -> Result<Value, ProtocolError> {
    let auth = AuthContext::local_admin("local-admin".to_string());
    rpc_as(&auth, disp, method, params).await
}

async fn rpc_as(
    auth: &AuthContext,
    disp: &Dispatcher,
    method: &str,
    params: Value,
) -> Result<Value, ProtocolError> {
    let resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
            auth,
        )
        .await;
    match resp.error {
        Some(err) => Err(err.data),
        None => Ok(resp.result.unwrap_or(Value::Null)),
    }
}

/// `run.start` with `params`, answered with a run.
async fn start(disp: &Dispatcher, params: Value) -> Result<RunView, ProtocolError> {
    rpc(disp, "run.start", params)
        .await
        .map(|run| serde_json::from_value(run).unwrap())
}

/// What `wait` gives, failing the test with `what` when it gives nothing within [`WAIT_BOUND`].
async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, wait)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {WAIT_BOUND:?}"))
}

/// The first run of `run` that `told` hears is no longer running.
async fn settled(told: &mut broadcast::Receiver<RpcNotification>, run: &RunId) -> RunView {
    within("a subscriber being told the run settled", async {
        loop {
            let notification = match told.recv().await {
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                received => received.expect("the dispatcher keeps telling its subscribers"),
            };
            if let Some(SubscriptionEvent::RunChanged { change, .. }) =
                SubscriptionEvent::from_notification(&notification)
            {
                if change.run_id == *run && change.snapshot.status != RunStatus::Running {
                    return change.snapshot;
                }
            }
        }
    })
    .await
}

/// The run's first node opening its session, which the test then holds until it releases it.
async fn opened(hold: &Hold) {
    within(
        "the run's first node opening its session",
        hold.opening.notified(),
    )
    .await;
}

/// With `return_after_commit`, a start whose first node is held answers with a run that is
/// `running`, and a subscriber is told once the run finishes after the release. The call is raced
/// against the node's session: a call that answers first answered while the node was held; a
/// session that opens first is released, and the call still answers with the run it read before
/// the drive moved it on, where a start that drove the run would answer with the finished run. On
/// this one-thread runtime the drive the call spawns runs only once the call yields, after that
/// read.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn a_detached_start_answers_with_the_running_run_before_its_first_node_ends() {
    let fx = fixture();
    let mut told = fx.disp.subscribe_notifications();
    let call = start(
        &fx.disp,
        json!({"workflow": "held", "request": "the release notes", "return_after_commit": true}),
    );
    tokio::pin!(call);
    let (answered, held) = within("the start answering", async {
        tokio::select! {
            biased;
            answer = &mut call => (answer, true),
            () = fx.hold.opening.notified() => {
                fx.hold.release.notify_one();
                ((&mut call).await, false)
            }
        }
    })
    .await;
    let answered = answered.unwrap();
    assert_eq!(answered.status, RunStatus::Running, "{answered:#?}");
    assert!(answered.sessions.is_empty(), "{answered:#?}");
    if held {
        opened(&fx.hold).await;
        fx.hold.release.notify_one();
    }

    let finished = settled(&mut told, &answered.id).await;
    assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");
    assert!(finished.revision > answered.revision, "{finished:#?}");
    assert_eq!(fx.engine.list_runs().unwrap().len(), 1);
}

/// Without `return_after_commit`, the same start answers only once the run settles: the call has
/// not answered when the node's session opens, and answers with the finished run after the
/// release.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_attached_start_answers_once_its_run_settles() {
    let fx = fixture();
    let call = start(
        &fx.disp,
        json!({"workflow": "held", "request": "the release notes"}),
    );
    tokio::pin!(call);
    within("the run's first node opening its session", async {
        tokio::select! {
            biased;
            answer = &mut call => panic!("the start answered while its node was held: {answer:#?}"),
            () = fx.hold.opening.notified() => {}
        }
    })
    .await;
    fx.hold.release.notify_one();
    let answered = within("the start answering once its run settled", call)
        .await
        .unwrap();
    assert_eq!(answered.status, RunStatus::Finished, "{answered:#?}");
    assert_eq!(
        answered.revision,
        fx.engine.get_run(&answered.id).unwrap().revision,
        "the answer is the run as it settled"
    );
}

/// With `return_after_commit`, a start answers as it does without it, for what a start decides
/// before the run exists: a refusal carries the launch report `run.preflight` gives; a reserved
/// input and a reserved idempotency key are refused; and a used idempotency key returns its run,
/// which a second start does not refuse for the place of `limits.parallel_runs` that run holds.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_detached_start_decides_what_an_attached_start_decides() {
    let fx = fixture();
    let mut told = fx.disp.subscribe_notifications();

    let report: PreflightReport = serde_json::from_value(
        rpc(
            &fx.disp,
            "run.preflight",
            json!(RunPreflightParams {
                follows: None,
                run: RunRequest {
                    workflow: "held".into(),
                    ..Default::default()
                },
                mode: PreflightMode::Launch,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let refused = start(
        &fx.disp,
        json!({"workflow": "held", "return_after_commit": true}),
    )
    .await
    .expect_err("a start without its required request is refused");
    assert_eq!(
        PreflightReport::of_refusal(&refused).as_ref(),
        Some(&report),
        "{refused:?}"
    );
    assert_eq!(
        report.issues.iter().map(|i| &i.kind).collect::<Vec<_>>(),
        vec![&PreflightIssueKind::InputMissing {
            input: "request".into()
        }]
    );
    for (params, rule) in [
        (
            json!({"workflow": "held", "request": "notes", "inputs": {"merge-repair-item-id": "item-1"}, "return_after_commit": true}),
            "reserved_input",
        ),
        (
            json!({"workflow": "held", "request": "notes", "idempotency_key": "__yunta_internal:notes", "return_after_commit": true}),
            "reserved_idempotency_key",
        ),
    ] {
        let err = start(&fx.disp, params)
            .await
            .expect_err("a reserved name is refused");
        assert_eq!(err.rule.as_deref(), Some(rule), "{err:?}");
    }
    assert!(fx.engine.list_runs().unwrap().is_empty());

    let keyed = json!({"workflow": "held", "request": "notes", "idempotency_key": "notes-1", "return_after_commit": true});
    let first = within(
        "a start answering while its node is held",
        start(&fx.disp, keyed.clone()),
    )
    .await
    .unwrap();
    let again = within("a retried start answering", start(&fx.disp, keyed))
        .await
        .unwrap();
    assert_eq!(again.id, first.id, "a used key returns its run");
    opened(&fx.hold).await;
    fx.hold.release.notify_one();
    assert_eq!(
        settled(&mut told, &first.id).await.status,
        RunStatus::Finished
    );
    assert_eq!(fx.engine.list_runs().unwrap().len(), 1);
}

/// Two detached starts of one idempotency key on two threads at once give one run: the second
/// gets back the run the first wrote, and is not refused for the one place of
/// `limits.parallel_runs` that run holds. Each start of a key looks for the key's run, asks the
/// launch report and writes in a turn of its own.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_detached_starts_of_one_key_give_one_run() {
    let fx = fixture();
    let mut told = fx.disp.subscribe_notifications();
    let raced = json!({"workflow": "held", "request": "notes", "idempotency_key": "notes", "return_after_commit": true});
    let starts = [raced.clone(), raced].map(|params| {
        let disp = Arc::clone(&fx.disp);
        tokio::spawn(async move { start(&disp, params).await })
    });
    let [one, other] = starts;
    let (one, other) = within("both starts answering while the node is held", async {
        (one.await.unwrap().unwrap(), other.await.unwrap().unwrap())
    })
    .await;
    assert_eq!(one.id, other.id, "one key gives one run");
    assert_eq!(fx.engine.list_runs().unwrap().len(), 1);
    opened(&fx.hold).await;
    fx.hold.release.notify_one();
    assert_eq!(
        settled(&mut told, &one.id).await.status,
        RunStatus::Finished
    );
}

/// A drive that fails after a detached start answered has no caller to tell: the run records its
/// own stop with the fault, here a call of a workflow removed while the node before it ran, and
/// a subscriber is told.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_drive_that_fails_after_a_detached_answer_stops_the_run_with_its_fault() {
    let fx = fixture();
    let mut told = fx.disp.subscribe_notifications();
    let call = start(
        &fx.disp,
        json!({"workflow": "calls", "return_after_commit": true}),
    );
    tokio::pin!(call);
    let answered = within("the run's first node opening its session", async {
        tokio::select! {
            biased;
            answer = &mut call => {
                fx.hold.opening.notified().await;
                Some(answer)
            }
            () = fx.hold.opening.notified() => None,
        }
    })
    .await;
    std::fs::remove_file(fx.tmp.path().join("repo/.yunta/workflows/leaf.yaml")).unwrap();
    fx.hold.release.notify_one();
    let answered = match answered {
        Some(answer) => answer,
        None => within("the start answering", call).await,
    }
    .unwrap();
    assert_eq!(answered.status, RunStatus::Running, "{answered:#?}");

    let stopped = settled(&mut told, &answered.id).await;
    assert_eq!(stopped.status, RunStatus::Stopped, "{stopped:#?}");
    assert!(
        matches!(
            &stopped.stop_reason,
            Some(StopReason::EngineFault { fault_id }) if fault_id == "not_found"
        ),
        "{stopped:#?}"
    );
}

/// A run of [`CALLS_WORKFLOW`] a person stopped on its first session, which ran out of quota.
/// Every session after that one works, once [`Fixture::hold`] lets it open.
async fn stopped_on_its_first_session() -> (Fixture, RunId) {
    let fx = fixture_whose_sessions(ProtocolTestMode::QuotaExhaustedFirst { fail_count: 1 });
    fx.hold.release.notify_one();
    let run = start(&fx.disp, json!({"workflow": "calls"})).await.unwrap();
    opened(&fx.hold).await;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    let stop = json!({"run_id": run.id, "decision_id": run.decisions[0].id, "option": "stop"});
    let stopped = rpc(&fx.disp, "decision.resolve", stop).await.unwrap();
    assert_eq!(stopped["run"]["status"], "stopped", "{stopped:#}");
    (fx, run.id)
}

/// Without `return_after_commit`, a resume answers its caller with what the drive came to: the run
/// as it settled, or the error the drive failed with, here a call of a workflow removed while the
/// node before it ran.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_attached_resume_answers_with_what_its_drive_came_to() {
    for removed in [false, true] {
        let (fx, run) = stopped_on_its_first_session().await;
        let call = rpc(&fx.disp, "run.resume", json!({"run_id": run}));
        tokio::pin!(call);
        within("the run's first node opening its session", async {
            tokio::select! {
                biased;
                answer = &mut call => panic!("the resume answered before its step ran: {answer:?}"),
                () = fx.hold.opening.notified() => {}
            }
        })
        .await;
        if removed {
            std::fs::remove_file(fx.tmp.path().join("repo/.yunta/workflows/leaf.yaml")).unwrap();
        }
        fx.hold.release.notify_one();
        let answer = within("the resume answering", call).await;
        let status = fx.engine.get_run(&run).unwrap().status;
        if removed {
            let failed = answer.expect_err("the drive has no workflow to call");
            assert_eq!(failed.code, ErrorCode::NotFound, "{failed:?}");
            assert_eq!(status, RunStatus::Stopped);
        } else {
            let answered = answer.unwrap();
            assert_eq!(answered["run"]["status"], "finished", "{answered:#}");
            assert_eq!(status, RunStatus::Finished);
        }
    }
}

/// With `return_after_commit`, resuming a stopped run answers with the run `running`, and what it
/// goes on with, while its agent is held, and the daemon drives the run to its end.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn a_detached_resume_answers_while_its_agent_works() {
    let fx = fixture();
    let disp = Arc::clone(&fx.disp);
    let first = tokio::spawn(async move {
        let params = json!({"workflow": "held", "request": "the release notes"});
        start(&disp, params).await
    });
    opened(&fx.hold).await;
    let run = fx.engine.list_runs().unwrap().remove(0).id;
    rpc(&fx.disp, "run.stop", json!({"run_id": run}))
        .await
        .unwrap();
    fx.hold.release.notify_one();
    let stopped = within("the stopped run letting its caller go", first)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.status, RunStatus::Stopped, "{stopped:#?}");

    let resumed = within(
        "the resume answering while its agent works",
        rpc(
            &fx.disp,
            "run.resume",
            json!({
                "run_id": run,
                "model": {"provider": "claude", "model": "claude-haiku-9-9"},
                "return_after_commit": true,
            }),
        ),
    )
    .await
    .unwrap();
    let running = json!(RunStatus::Running);
    assert_eq!(resumed["run"]["status"], running, "{resumed:#}");
    assert_eq!(resumed["picked"]["name"], "Haiku 9.9", "{resumed:#}");
    opened(&fx.hold).await;
    let mut told = fx.disp.subscribe_notifications();
    fx.hold.release.notify_one();
    let finished = settled(&mut told, &run).await;
    assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");
}

/// A run goes on to its end when the page whose call waits for it hangs up while an agent works,
/// as it does when a person reloads the page.
///
/// Reached by: `crates/server/src/http.rs`
#[tokio::test]
async fn a_run_goes_on_when_the_page_that_waits_for_it_hangs_up() {
    let fx = fixture();
    let mut told = fx.disp.subscribe_notifications();
    let web = RemoteServer::bind_local_web("127.0.0.1:0".parse().unwrap(), Arc::clone(&fx.disp))
        .await
        .unwrap();
    let addr = web.local_addr();
    let session = fx
        .disp
        .web_sessions()
        .create_session(
            AuthContext::local_admin("local-admin".to_string()),
            jiff::Timestamp::now().as_millisecond(),
        )
        .unwrap();
    let asks = |method: &str, params: Value| {
        let body =
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        format!(
            "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\
             Cookie: {WEB_SESSION_COOKIE_NAME}={session}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    };

    let mut page = TcpStream::connect(addr).await.unwrap();
    let waits = asks(
        "run.start",
        json!({"workflow": "held", "request": "the release notes"}),
    );
    page.write_all(waits.as_bytes()).await.unwrap();
    opened(&fx.hold).await;
    drop(page);
    // Another call answers, so the daemon had its turn to see that the first caller is gone.
    let mut other = TcpStream::connect(addr).await.unwrap();
    let asked = asks("run.list", json!({}));
    other.write_all(asked.as_bytes()).await.unwrap();
    let mut answer = String::new();
    within("another call answering", other.read_to_string(&mut answer))
        .await
        .unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    fx.hold.release.notify_one();
    let run = fx.engine.list_runs().unwrap().remove(0);
    let finished = settled(&mut told, &run.id).await;
    assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");
}

/// A resume a bridge relays, and the limit of active runs refuses, leaves the delivery that
/// brought it unspent, so the bridge can claim it to tell the person and no resume is lost. The
/// same delivery resumes the run once there is room, and is refused as spent after that.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/store/src/backend.rs`
#[tokio::test]
async fn a_relayed_resume_with_no_room_to_run_spends_no_delivery() {
    let (fx, stopped) = stopped_on_its_first_session().await;
    let trusts = yunta_domain::policy::OrgPolicy {
        trusted_identity_mapping: true,
        ..Default::default()
    };
    // The server signs a policy with the real clock, and refuses the ones that expired by it.
    let signed_at = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
    let signed_at = i64::try_from(signed_at).unwrap();
    let policy = fx.disp.policy();
    policy.save_policy(trusts, signed_at, None, false).unwrap();
    fx.engine.set_active_policy(policy.active_policy());
    fx.engine
        .set_identity_mapping("slack", "U_ALICE", "alice")
        .unwrap();
    let relay = AuthContext::remote_principal("relay".into(), Role::BridgeRelay, None);
    let resume = json!({
        "run_id": stopped,
        "return_after_commit": true,
        "delegated_actor": {
            "provider": "slack",
            "external_account_id": "U_ALICE",
            "webhook_event_id": "slack:Ev-1",
        },
    });
    let relayed = || rpc_as(&relay, &fx.disp, "run.resume", resume.clone());

    let mut told = fx.disp.subscribe_notifications();
    let held = json!({"workflow": "held", "request": "the notes", "return_after_commit": true});
    let active = start(&fx.disp, held).await.unwrap();
    opened(&fx.hold).await;
    let refused = relayed().await.expect_err("another run holds the place");
    assert_eq!(refused.rule.as_deref(), Some("parallel_runs"));
    fx.hold.release.notify_one();
    let finished = settled(&mut told, &active.id).await;
    assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");

    let resumed = relayed().await.unwrap();
    assert_eq!(resumed["run"]["status"], "running", "{resumed:#}");
    let again = relayed().await.expect_err("the delivery is spent");
    assert_eq!(again.rule.as_deref(), Some("delegated_approval_replay"));
}
