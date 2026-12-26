//! `run.start` with `return_after_commit` answers as soon as the run exists, with the run as the
//! daemon reads it after starting its drive, and the daemon drives the run on; without it the
//! call answers once the run settles. Everything else a start answers is the same either way: a
//! refusal carries its launch report, a reserved name is refused, and one idempotency key gives
//! one run however close its starts come. A drive that fails after a detached answer stops the
//! run with its fault, as an inline drive does. `run.resume` and `run.sync` take the same field,
//! and a call that waits for its run does not hold it: the run goes on when the caller hangs up.
//!
//! What the daemon moves by itself goes on the same way. A round of its clock that starts a
//! scheduled run, a stage of an initiative or a repair of the merge queue, applies a gate's
//! deadline or hears that a pull request was approved is over once that is written, and each kind
//! of round comes round on its own. An initiative answers its start, and a work item is accepted,
//! once the runs they start exist.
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

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use yunta_domain::event::{
    DecisionResolutionHow, Event, EventBody, RunStatus, StopReason, Surface,
};
use yunta_domain::id::{OptionId, RunId, Timestamp};
use yunta_domain::initiative::{
    InitiativeSpec, InitiativeStageRuntime, InitiativeStageSpec, UpstreamNoChangesPolicy,
};
use yunta_domain::merge_queue::MergeQueueItemState;
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::trust::DaemonCaBundle;
use yunta_forge::port::{
    CommitCheckSpec, ForgeError, ForgePort, InMemoryForge, PullRequestRecord, PullRequestSpec,
    PullRequestState,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    MergeQueueEnqueueParams, PreflightMode, Role, RunDeleteParams, RunPreflightParams, RunRequest,
};
use yunta_protocol::rpc::{RpcId, RpcNotification, RpcRequest};
use yunta_protocol::views::{PreflightIssueKind, PreflightReport, RunView, SubscriptionEvent};
use yunta_server::auth::{AuthContext, WEB_SESSION_COOKIE_NAME};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::outbox::WebhookWorkerConfig;
use yunta_testkit::agent_double::{OpenHold, ProtocolTestMode};
use yunta_testkit::parity::until;
use yunta_workspace::git::HermeticGit;

/// How long a test waits for a call to answer, a session to open or a run to settle before it
/// fails: a drive of these workflows takes well under a second, so only a wait that would never
/// end reaches it on a loaded machine.
const WAIT_BOUND: Duration = Duration::from_secs(60);

/// The instant the engine of a [`Fixture`] writes events at until a test moves its clock, long
/// before the wall clock the daemon's own rounds read.
const NOW_MS: i64 = 1_780_000_000_000;

/// A minute after [`NOW_MS`], when the gates of [`EXPIRES_WORKFLOW`] and [`SHIPS_WORKFLOW`] answer
/// themselves.
const DEADLINE_MS: i64 = NOW_MS + 60_000;

/// The repository's `.yunta/config.yaml`: the runner `builder` on `claude`, and `places` runs at a
/// time.
fn project_config(places: u32) -> String {
    format!(
        "version: 1\nlimits:\n  parallel_runs: {places}\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n"
    )
}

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

/// A change, its pull request, the gate that waits a minute for the forge's answer, and the agent
/// node that follows it.
const SHIPS_WORKFLOW: &str = r#"version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  change:
    kind: command
    permissions: edit
    scope: tree
    script: "printf 'ready\n' > README.md"
  open-pr:
    kind: pull_request
    after: [change]
    title: Ready to ship
  wait-pr:
    kind: gate
    after: [open-pr]
    external: pull_request
    expires: 1m
    on_expiry: closed
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
  announce:
    kind: agent
    after: [wait-pr]
    prompt: Say what changed
    outputs:
      summary: text
"#;

/// A change, its pull request, and two gates that wait for the forge, one after the other. The
/// first closes itself after a minute.
const REVIEWS_WORKFLOW: &str = r#"version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  change:
    kind: command
    permissions: edit
    scope: tree
    script: "printf 'ready\n' > README.md"
  open-pr:
    kind: pull_request
    after: [change]
    title: Ready to ship
  first:
    kind: gate
    after: [open-pr]
    external: pull_request
    expires: 1m
    on_expiry: closed
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
  second:
    kind: gate
    after: [first]
    external: pull_request
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
"#;

/// A gate that answers itself after a minute, and the agent node that follows.
const EXPIRES_WORKFLOW: &str = r#"version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  copy:
    kind: gate
    ask: always
    message: Which text goes in the guide?
    expires: 1m
    on_expiry: short
    options:
      - { id: short, label: Use the short text }
      - { id: full, label: Use the full text }
  announce:
    kind: agent
    after: [copy]
    prompt: Say what changed
    outputs:
      summary: text
"#;

/// The configuration of a repository whose merge queue wants the file `ok.flag`, after the lines
/// of [`project_config`].
const QUEUE_CONFIG: &str = r#"guards: [flag]
merge_queue:
  mode: pr_api_strict
commands:
  flag:
    cmd: test -f ok.flag
    repeatable: true
"#;

/// The agent node `look`, then the change that brings `ok.flag` back.
const REPAIR_WORKFLOW: &str = r#"version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  look:
    kind: agent
    prompt: Say what broke
    outputs:
      summary: text
  fix:
    kind: command
    after: [look]
    permissions: edit
    scope: tree
    script: "printf 'green\n' > ok.flag"
"#;

/// What a test holds until it sends word, once.
type Held = Mutex<Option<mpsc::Receiver<()>>>;

/// Holds the next one that comes to `held`.
fn holds_the_next(held: &Held) -> mpsc::Sender<()> {
    let (lets_it, waits) = mpsc::channel();
    *held.lock().unwrap() = Some(waits);
    lets_it
}

/// Waits for the test's word when it holds this one.
fn waits_if(held: &Held) -> Result<(), ForgeError> {
    let waits = held.lock().unwrap().take();
    waits.map_or(Ok(()), |waits| {
        (waits.recv_timeout(WAIT_BOUND))
            .map_err(|_| ForgeError::Transport("nobody let this one go".into()))
    })
}

/// A forge whose next answer about a pull request a test can hold on its way, and whose next
/// check it can keep waiting. It counts the checks it took.
struct SlowForge {
    forge: Arc<InMemoryForge>,
    answer: Held,
    check: Held,
    receipts_checked: Mutex<Vec<String>>,
}

impl ForgePort for SlowForge {
    fn open_pull_request(
        &self,
        spec: &PullRequestSpec,
        head_sha: &str,
    ) -> Result<PullRequestRecord, ForgeError> {
        self.forge.open_pull_request(spec, head_sha)
    }

    fn update_pull_request(
        &self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<PullRequestRecord, ForgeError> {
        self.forge
            .update_pull_request(number, title, body, head_sha)
    }

    fn get_pull_request(&self, number: u64) -> Result<PullRequestRecord, ForgeError> {
        let answer = self.forge.get_pull_request(number);
        waits_if(&self.answer)?;
        answer
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        self.forge.post_comment(number, body)
    }

    fn publish_commit_check(&self, number: u64, spec: &CommitCheckSpec) -> Result<(), ForgeError> {
        waits_if(&self.check)?;
        let mut checked = self.receipts_checked.lock().unwrap();
        checked.push(spec.receipt_digest.clone());
        self.forge.publish_commit_check(number, spec)
    }
}

/// A repository with the workflows `held`, `calls`, `leaf`, `ships`, `reviews` and `expires`,
/// served by a dispatcher that owns itself as a daemon's does, and whose agent sessions open as
/// [`Fixture::hold`] lets them.
struct Fixture {
    tmp: TempDir,
    engine: Arc<Engine>,
    disp: Arc<Dispatcher>,
    forge: Arc<InMemoryForge>,
    slow_forge: Arc<SlowForge>,
    hold: OpenHold,
    now: Arc<AtomicI64>,
}

/// A fixture with one place for a run at a time, so a second run of one key would be refused for
/// the place the first holds.
fn fixture() -> Fixture {
    fixture_with_places(1)
}

fn fixture_with_places(places: u32) -> Fixture {
    fixture_of(places, ProtocolTestMode::AutoFulfill)
}

/// [`fixture`] whose sessions, once they open, do what `mode` says.
fn fixture_whose_sessions(mode: ProtocolTestMode) -> Fixture {
    fixture_of(1, mode)
}

fn fixture_of(places: u32, mode: ProtocolTestMode) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    for dir in [&repo.join(".yunta/workflows"), &person, &data] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(repo.join(".yunta/config.yaml"), project_config(places)).unwrap();
    for (name, text) in [
        ("held", HELD_WORKFLOW),
        ("calls", CALLS_WORKFLOW),
        ("leaf", LEAF_WORKFLOW),
        ("ships", SHIPS_WORKFLOW),
        ("reviews", REVIEWS_WORKFLOW),
        ("expires", EXPIRES_WORKFLOW),
    ] {
        std::fs::write(repo.join(format!(".yunta/workflows/{name}.yaml")), text).unwrap();
    }
    let git = git_for(tmp.path());
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "initial"]).unwrap();

    let now = Arc::new(AtomicI64::new(NOW_MS));
    let reads = Arc::clone(&now);
    let clock: Clock = Arc::new(move || Timestamp::from_millis(reads.load(Ordering::SeqCst)));
    let forge = Arc::new(InMemoryForge::new());
    let slow_forge = Arc::new(SlowForge {
        forge: Arc::clone(&forge),
        answer: Held::default(),
        check: Held::default(),
        receipts_checked: Mutex::default(),
    });
    let engine = Arc::new(
        Engine::open(
            repo,
            person,
            data,
            Arc::<SlowForge>::clone(&slow_forge),
            clock,
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let hold = OpenHold::default();
    engine.set_provider_factory(hold.factory_in(mode));
    let disp = serves(&engine, tmp.path());
    Fixture {
        tmp,
        engine,
        disp,
        forge,
        slow_forge,
        hold,
        now,
    }
}

/// A Git that reads no configuration of the machine and keeps its own under `dir`.
fn git_for(dir: &Path) -> HermeticGit {
    HermeticGit::new(dir.join("git"), &yunta_testkit::host::path_var()).unwrap()
}

/// A dispatcher over `engine` that owns itself as a daemon's does, its socket under `dir`.
fn serves(engine: &Arc<Engine>, dir: &Path) -> Arc<Dispatcher> {
    let socket = dir.join("yunta.sock");
    let disp = Arc::new(Dispatcher::new(Arc::clone(engine), socket, "local-admin".into()).unwrap());
    disp.attach_self(&disp);
    disp
}

async fn rpc(disp: &Dispatcher, method: &str, params: Value) -> Result<Value, ProtocolError> {
    rpc_of(
        &AuthContext::local_admin("local-admin".to_string()),
        disp,
        method,
        params,
    )
    .await
}

async fn rpc_of(
    who: &AuthContext,
    disp: &Dispatcher,
    method: &str,
    params: Value,
) -> Result<Value, ProtocolError> {
    let resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
            who,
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

/// `told` hears that no decision of `run` waits for an answer any more.
async fn nothing_waits(told: &mut broadcast::Receiver<RpcNotification>, run: &RunId) {
    within("a subscriber being told that nothing waits", async {
        loop {
            let notification = match told.recv().await {
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                received => received.expect("the dispatcher keeps telling its subscribers"),
            };
            if let Some(SubscriptionEvent::DecisionsChanged {
                run_id, decisions, ..
            }) = SubscriptionEvent::from_notification(&notification)
            {
                if run_id == *run && decisions.is_empty() {
                    return;
                }
            }
        }
    })
    .await;
}

/// The run's first node opening its session, which the test then holds until it releases it.
async fn opened(hold: &OpenHold) {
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
    assert_eq!(resumed["model"]["name"], "Haiku 9.9", "{resumed:#}");
    opened(&fx.hold).await;
    let mut told = fx.disp.subscribe_notifications();
    fx.hold.release.notify_one();
    let finished = settled(&mut told, &run).await;
    assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");
}

/// With `return_after_commit`, asking about an approved pull request answers with the run
/// `running` while the agent that follows its gate is held, and the daemon drives the run to its
/// end. While the forge has nothing to say, the same call answers with the run as it waits.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn a_detached_sync_answers_while_the_run_it_moved_goes_on() {
    let fx = fixture();
    let waiting = start(&fx.disp, json!({"workflow": "ships"})).await.unwrap();
    assert_eq!(waiting.status, RunStatus::Waiting, "{waiting:#?}");
    let opened_pr = waiting.pull_request.expect("the run opened a pull request");
    let asks = || {
        within(
            "the forge's answer reaching the caller",
            rpc(
                &fx.disp,
                "run.sync",
                json!({"run_id": waiting.id, "return_after_commit": true}),
            ),
        )
    };
    let unmoved = asks().await.unwrap();
    assert_eq!(unmoved["status"], json!(RunStatus::Waiting), "{unmoved:#}");

    fx.forge
        .set_state(opened_pr.number, PullRequestState::Approved)
        .unwrap();
    let moved = asks().await.unwrap();
    assert_eq!(moved["status"], json!(RunStatus::Running), "{moved:#}");
    opened(&fx.hold).await;
    let mut told = fx.disp.subscribe_notifications();
    fx.hold.release.notify_one();
    let finished = settled(&mut told, &waiting.id).await;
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
    let relayed = || rpc_of(&relay, &fx.disp, "run.resume", resume.clone());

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

/// Releases the agent `run` waits for, and sees the daemon drive the run to its end.
async fn goes_on_to_its_end(fx: &Fixture, run: &RunId) {
    opened(&fx.hold).await;
    let mut told = fx.disp.subscribe_notifications();
    fx.hold.release.notify_one();
    let finished = settled(&mut told, run).await;
    assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");
}

/// A scheduled run is started by a round that ends while the run's agent is held, and firing a
/// schedule by hand answers then too. The daemon drives each run to its end.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_schedule_starts_its_run_without_waiting_for_it() {
    let fx = fixture();
    rpc(
        &fx.disp,
        "schedule.set",
        json!({"name": "nightly", "cron": "* * * * *", "workflow": "held", "overlap": "allow"}),
    )
    .await
    .unwrap();
    let started = within(
        "the round that starts the scheduled run",
        fx.disp.tick_schedules_at(NOW_MS),
    )
    .await;
    assert_eq!(started, 1);
    let run = fx.engine.list_runs().unwrap().remove(0).id;
    goes_on_to_its_end(&fx, &run).await;

    let fired = within(
        "a schedule fired by hand answering",
        rpc(
            &fx.disp,
            "schedule.fire",
            json!({"name": "nightly", "fire_at_ms": NOW_MS + 60_000}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(fired["fired"], json!(true), "{fired:#}");
    let run: RunId = serde_json::from_value(fired["run_id"].clone()).unwrap();
    goes_on_to_its_end(&fx, &run).await;
}

/// A gate whose deadline passed is answered by a round that ends while the agent after it is
/// held, and who follows the open decisions is told that nothing waits there any more.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_deadline_answers_its_gate_without_waiting_for_the_run() {
    let fx = fixture();
    let waiting = start(&fx.disp, json!({"workflow": "expires"}))
        .await
        .unwrap();
    assert_eq!(waiting.status, RunStatus::Waiting, "{waiting:#?}");
    assert_eq!(fx.disp.tick_expired_decisions_at(DEADLINE_MS - 1).await, 0);

    let mut told = fx.disp.subscribe_notifications();
    let applied = within(
        "the round that applies the deadline",
        fx.disp.tick_expired_decisions_at(DEADLINE_MS),
    )
    .await;
    assert_eq!(applied, 1);
    nothing_waits(&mut told, &waiting.id).await;
    goes_on_to_its_end(&fx, &waiting.id).await;
}

/// An approved pull request moves its run in a round that ends while the agent after the gate is
/// held.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_approval_moves_its_run_without_the_round_waiting_for_it() {
    let fx = fixture();
    let waiting = start(&fx.disp, json!({"workflow": "ships"})).await.unwrap();
    let opened_pr = waiting.pull_request.expect("the run opened a pull request");
    fx.forge
        .set_state(opened_pr.number, PullRequestState::Approved)
        .unwrap();
    let mut told = fx.disp.subscribe_notifications();
    within(
        "the round that asks the forge",
        fx.disp.tick_external_forge_gates(),
    )
    .await;
    nothing_waits(&mut told, &waiting.id).await;
    goes_on_to_its_end(&fx, &waiting.id).await;
}

/// A gate whose deadline passed takes the option of `on_expiry`, also when the forge's approval is
/// the first of the two to be looked at, whether a round asks the forge or a person does.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_deadline_that_passed_counts_before_what_the_forge_says() {
    for a_person_asks in [false, true] {
        let fx = fixture();
        let waiting = start(&fx.disp, json!({"workflow": "ships"})).await.unwrap();
        let opened_pr = waiting.pull_request.expect("the run opened a pull request");
        fx.forge
            .set_state(opened_pr.number, PullRequestState::Approved)
            .unwrap();
        fx.now.store(DEADLINE_MS, Ordering::SeqCst);
        if a_person_asks {
            let params = json!({"run_id": waiting.id, "return_after_commit": true});
            rpc(&fx.disp, "run.sync", params).await.unwrap();
        } else {
            assert_eq!(fx.disp.tick_external_forge_gates().await, 1);
        }
        let answers: Vec<_> = fx
            .engine
            .events_for_run(&waiting.id)
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.body {
                EventBody::DecisionResolved { option, how, .. } => Some((option, how)),
                _ => None,
            })
            .collect();
        let closed = OptionId::parse("closed").unwrap();
        assert_eq!(answers, [(closed, DecisionResolutionHow::Expiry)]);
        goes_on_to_its_end(&fx, &waiting.id).await;
    }
}

/// An answer of the forge counts for the gate that waited for it when it was asked. One that is
/// still on its way when the run goes on to its next gate, because a deadline answered the first,
/// does not answer that one too: the approval may be gone by then.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_approval_that_comes_late_does_not_answer_the_next_gate() {
    let fx = fixture();
    let waiting = start(&fx.disp, json!({"workflow": "reviews"}))
        .await
        .unwrap();
    let opened_pr = waiting.pull_request.expect("the run opened a pull request");
    fx.forge
        .set_state(opened_pr.number, PullRequestState::Approved)
        .unwrap();
    let lets_it = holds_the_next(&fx.slow_forge.answer);
    let disp = Arc::clone(&fx.disp);
    let asking = tokio::spawn(async move { disp.tick_external_forge_gates().await });
    until("the forge being asked", || {
        fx.slow_forge.answer.lock().unwrap().is_none()
    })
    .await;

    fx.forge
        .set_state(opened_pr.number, PullRequestState::Open)
        .unwrap();
    assert_eq!(fx.disp.tick_expired_decisions_at(DEADLINE_MS).await, 1);
    let waits_at = |node: &str| {
        let run = fx.engine.get_run(&waiting.id).unwrap();
        let mut open = run.decisions.into_iter().filter(|decision| decision.open);
        open.any(|decision| decision.node.to_string() == node)
    };
    until("the run coming to its second gate", || waits_at("second")).await;
    lets_it.send(()).unwrap();
    within("the round that asked the forge", asking)
        .await
        .unwrap();
    assert!(waits_at("second"));
}

/// A stage of an initiative that runs `held` in the project's own repository.
fn held_stage(id: &str, after: &[&str]) -> InitiativeStageSpec {
    InitiativeStageSpec {
        id: id.into(),
        project_id: "default".into(),
        workflow: "held".into(),
        operation: None,
        wait_for: Default::default(),
        after: after.iter().map(|id| (*id).to_owned()).collect(),
        on_upstream_no_changes: UpstreamNoChangesPolicy::Continue,
        inputs: BTreeMap::from([("request".into(), "the release notes".into())]),
    }
}

/// The run of each stage of the initiative `rollout` that started one.
fn stage_runs(fx: &Fixture) -> BTreeMap<String, RunId> {
    let of_a_stage = |stage: InitiativeStageRuntime| {
        let run = stage.run_id?;
        Some((stage.id, RunId::parse(run).unwrap()))
    };
    let rollout = fx.engine.initiative_get("rollout").unwrap();
    rollout.stages.into_iter().filter_map(of_a_stage).collect()
}

/// An initiative answers its start while the agents of its first stages are held, both at once,
/// and shows the run of each. The round after they end starts the stage that follows and is over
/// while its agent is held, and a round meanwhile starts no stage twice.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_initiative_starts_its_stages_without_waiting_for_their_runs() {
    let fx = fixture_with_places(2);
    let spec = InitiativeSpec {
        id: "rollout".into(),
        description: "Tell the release".into(),
        stages: vec![
            held_stage("notes", &[]),
            held_stage("guide", &[]),
            held_stage("news", &["notes", "guide"]),
        ],
    };
    fx.engine.initiative_define(&spec).unwrap();
    within(
        "the initiative answering its start",
        rpc(&fx.disp, "initiative.start", json!({"id": "rollout"})),
    )
    .await
    .unwrap();
    let first = stage_runs(&fx);
    assert_eq!(first.keys().collect::<Vec<_>>(), ["guide", "notes"]);
    let at_work = |run: &RunId| {
        let events = fx.engine.events_for_run(run).unwrap();
        let begins = |event: &Event| matches!(event.body, EventBody::NodeStarted { .. });
        events.iter().any(begins)
    };
    until("both agents being at work", || first.values().all(at_work)).await;

    let round = || within("a round of the initiatives", fx.disp.tick_initiatives());
    assert_eq!(round().await, 0);
    assert_eq!(stage_runs(&fx), first);
    let ended = |run: &&RunId| fx.engine.get_run(run).unwrap().status == RunStatus::Finished;
    for how_many in 1..=first.len() {
        fx.hold.release.notify_one();
        until("one more of the runs ending", || {
            first.values().filter(ended).count() == how_many
        })
        .await;
    }
    round().await;
    let news = stage_runs(&fx)
        .remove("news")
        .expect("the stage that follows starts");
    goes_on_to_its_end(&fx, &news).await;
    assert_eq!(fx.engine.list_runs().unwrap().len(), 3);
}

/// A work item is accepted while the agent of the run it starts is held, and one more with its
/// fingerprint is told which run it joined.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_work_item_is_accepted_without_waiting_for_its_run() {
    let fx = fixture();
    let submits = || {
        let envelope = json!({
            "source": "github",
            "external_id": "acme/app#7",
            "fingerprint": "github:acme/app#7",
            "idempotency_key": "delivery-7",
            "target": {"project_id": "default", "workflow": "held"},
            "trigger_actor": {"external_account_id": "octocat"},
            "content_trust": "internal",
            "payload": {"title": "The release notes"},
        });
        within(
            "the work item being answered",
            rpc(&fx.disp, "ingestion.submit", json!({"envelope": envelope})),
        )
    };
    let accepted = submits().await.unwrap();
    assert_eq!(accepted["accepted"], json!(true), "{accepted:#}");
    let run: RunId = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    let working = fx.engine.get_run(&run).unwrap();
    assert_eq!(working.status, RunStatus::Running, "{working:#?}");

    let again = submits().await.unwrap();
    assert_eq!(again["deduplicated"], json!(true), "{again:#}");
    assert_eq!(again["run_id"], accepted["run_id"]);
    goes_on_to_its_end(&fx, &run).await;
}

/// The round of the merge queue that starts a repair is over while the repair's agent is held,
/// and the queue names the repair it waits for. The round after the repair ends puts its commit
/// on the pull request. Closing the repair takes its own branch away and leaves the pull
/// request's.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_merge_repair_goes_on_after_the_round_that_started_it() {
    let fx = fixture();
    let repo = fx.tmp.path().join("repo");
    let git = git_for(fx.tmp.path());
    let config = format!("{}{QUEUE_CONFIG}", project_config(1));
    std::fs::write(repo.join(".yunta/config.yaml"), config).unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/merge-repair.yaml"),
        REPAIR_WORKFLOW,
    )
    .unwrap();
    std::fs::write(repo.join("ok.flag"), "green\n").unwrap();
    for args in [
        &["add", "."][..],
        &["commit", "-m", "want the flag"][..],
        &["checkout", "-b", "broken"][..],
        &["rm", "ok.flag"][..],
        &["commit", "-m", "lose the flag"][..],
    ] {
        git.run(&repo, args).unwrap();
    }
    let broken = git.rev_parse(&repo, "HEAD").unwrap();
    git.run(&repo, &["checkout", "main"]).unwrap();
    let asks_for = PullRequestSpec {
        head_branch: "broken".into(),
        base_branch: "main".into(),
        title: "Lose the flag".into(),
        body: String::new(),
        draft: false,
    };
    let opened_pr = fx.forge.open_pull_request(&asks_for, &broken).unwrap();
    let delivered = start(&fx.disp, json!({"workflow": "leaf"})).await.unwrap();
    let queued = fx
        .engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: delivered.id,
            pr_number: opened_pr.number,
            branch_name: "broken".into(),
            target_branch: "main".into(),
            pr_head_sha: broken.clone(),
        })
        .unwrap();

    let round = || {
        within(
            "a round of the merge queue",
            fx.disp.tick_merge_queue_once(),
        )
    };
    let repairing = round().await.expect("the round takes the pull request");
    assert_eq!(repairing.state, MergeQueueItemState::Repairing);
    let repair = RunId::parse(repairing.repair_run_id.clone().unwrap()).unwrap();
    let working = fx.engine.get_run(&repair).unwrap();
    assert_eq!(working.status, RunStatus::Running, "{working:#?}");
    round().await;
    let store = fx.engine.store_arc();
    let now = || {
        store
            .get_merge_queue_item(&queued.item_id)
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        now(),
        repairing,
        "a round meanwhile leaves the item as it is"
    );

    goes_on_to_its_end(&fx, &repair).await;
    round().await;
    let repaired = now();
    assert_eq!(repaired.state, MergeQueueItemState::AwaitingReapproval);
    assert_ne!(repaired.pr_head_sha, broken);
    let there = fx.forge.get_pull_request(opened_pr.number).unwrap();
    assert_eq!(there.head_sha, repaired.pr_head_sha);

    let ended = fx.engine.get_run(&repair).unwrap();
    let its_own = ended.branch.expect("the repair works on a branch");
    assert_ne!(its_own, "broken");
    fx.engine
        .delete_run(&RunDeleteParams {
            run_id: repair,
            force: false,
        })
        .await
        .unwrap();
    let branches = fx.engine.workspace().local_branches().unwrap();
    assert!(!branches.contains(&its_own), "{branches:?}");
    assert!(branches.contains(&"broken".to_owned()), "{branches:?}");
}

/// Each kind of round comes round on its own: while the round that asks the forge about a pull
/// request waits for its answer, another run's gate is answered at its deadline. Every kind ends
/// when the daemon shuts down.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_round_that_waits_for_the_forge_holds_no_other_kind_of_round() {
    let fx = fixture();
    let shipping = start(&fx.disp, json!({"workflow": "reviews"}))
        .await
        .unwrap();
    assert_eq!(fx.disp.tick_expired_decisions_at(DEADLINE_MS).await, 1);
    until("the run coming to the gate with no deadline", || {
        let run = fx.engine.get_run(&shipping.id).unwrap();
        run.status == RunStatus::Waiting
    })
    .await;
    let lets_it = holds_the_next(&fx.slow_forge.answer);
    let rounds = fx
        .disp
        .spawn_background_workers(
            WebhookWorkerConfig::default(),
            &DaemonCaBundle::default(),
            Duration::from_millis(50),
        )
        .unwrap();
    until("the forge being asked", || {
        fx.slow_forge.answer.lock().unwrap().is_none()
    })
    .await;

    let waiting = start(&fx.disp, json!({"workflow": "expires"}))
        .await
        .unwrap();
    goes_on_to_its_end(&fx, &waiting.id).await;
    lets_it.send(()).expect("the forge still being asked");
    fx.disp.request_shutdown();
    for round in rounds {
        within("a kind of round ending with the daemon", round)
            .await
            .unwrap();
    }
}

/// A daemon that has just started has told nobody of the gates it found open, and still tells
/// who follows the open decisions that one closed, while the agent after it is held: when the
/// forge answers it and when a person does, whether or not the call waits for the run.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn an_answer_after_a_restart_tells_that_its_gate_closed() {
    for (workflow, early) in [
        ("ships", true),
        ("ships", false),
        ("expires", true),
        ("expires", false),
    ] {
        let fx = fixture();
        let waiting = start(&fx.disp, json!({"workflow": workflow}))
            .await
            .unwrap();
        let (method, params) = match waiting.pull_request {
            Some(opened_pr) => {
                fx.forge
                    .set_state(opened_pr.number, PullRequestState::Approved)
                    .unwrap();
                let params = json!({"run_id": waiting.id, "return_after_commit": early});
                ("run.sync", params)
            }
            None => {
                let answer = json!({
                    "run_id": waiting.id,
                    "decision_id": waiting.decisions[0].id,
                    "option": "full",
                    "return_after_commit": early,
                });
                ("decision.resolve", answer)
            }
        };
        let restarted = serves(&fx.engine, fx.tmp.path());
        let mut told = restarted.subscribe_notifications();
        let answers = tokio::spawn(async move { rpc(&restarted, method, params).await });
        nothing_waits(&mut told, &waiting.id).await;
        opened(&fx.hold).await;
        fx.hold.release.notify_one();
        let finished = settled(&mut told, &waiting.id).await;
        assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");
        within("the call answering", answers)
            .await
            .unwrap()
            .unwrap();
    }
}

/// Nobody waits for the check that a team's daemon puts on the pull request of a finished run:
/// the call that finds the run finished answers while the forge has not taken the check yet, and
/// the check is there once it does. Asking about the run again puts no second one.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn nobody_waits_for_the_check_on_a_pull_request() {
    let fx = fixture();
    let waiting = start(&fx.disp, json!({"workflow": "ships"})).await.unwrap();
    let opened_pr = waiting.pull_request.expect("the run opened a pull request");
    fx.forge
        .set_state(opened_pr.number, PullRequestState::Approved)
        .unwrap();
    fx.disp.tick_external_forge_gates().await;
    goes_on_to_its_end(&fx, &waiting.id).await;

    let lets_it = holds_the_next(&fx.slow_forge.check);
    let ana = AuthContext::remote_principal("ana".to_string(), Role::Admin, None);
    let params = json!({"run_id": waiting.id});
    let asks = || rpc_of(&ana, &fx.disp, "run.sync", params.clone());
    let found = asks().await.unwrap();
    assert_eq!(found["status"], json!(RunStatus::Finished), "{found:#}");
    asks().await.unwrap();
    lets_it
        .send(())
        .expect("the call answers before the forge takes the check");
    let of_the_receipt = || {
        let checked = fx.slow_forge.receipts_checked.lock().unwrap();
        let of_it = checked.iter().filter(|one| found["receipt"] == json!(one));
        of_it.count()
    };
    until("the check of the receipt reaching the pull request", || {
        of_the_receipt() > 0
    })
    .await;
    asks().await.unwrap();
    assert_eq!(of_the_receipt(), 1);
}
