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
//! A daemon that stops waits for no forge and no container engine that keeps silent, and the one
//! that starts next removes the tokens it left.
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

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use yunta_domain::environment::{
    EnvResetStrategy, EnvServiceResources, EnvServiceSpec, EnvironmentSpec,
    DEFAULT_ENV_MAX_TTL_SECS,
};
use yunta_domain::event::{
    Actor, CapKind, DecisionKind, DecisionResolutionHow, Event, EventBody, RunStatus, StopReason,
    Surface, TaskRef,
};
use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId, Seq, TaskId, Timestamp};
use yunta_domain::initiative::{
    InitiativeSpec, InitiativeStageRuntime, InitiativeStageSpec, InitiativeStageStatus,
    InitiativeState, UpstreamNoChangesPolicy,
};
use yunta_domain::merge_queue::{
    MergeQueueItem, MergeQueueItemState, DEFAULT_MERGE_QUEUE_MAX_REPAIRS,
};
use yunta_domain::spend::{Prices, Usd, Used};
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::trust::DaemonCaBundle;
use yunta_environments::ComposeBackend;
use yunta_forge::port::{
    CommitCheckSpec, ForgeError, ForgePort, InMemoryForge, PullRequestNeeds,
    PullRequestObservation, PullRequestRecord, PullRequestSpec, PullRequestState,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    MergeQueueEnqueueParams, PreflightMode, Role, RunDeleteParams, RunGrantParams,
    RunPreflightParams, RunRequest,
};
use yunta_protocol::rpc::{RpcId, RpcNotification, RpcRequest};
use yunta_protocol::views::{
    ExpectedRevision, PreflightIssueKind, PreflightReport, PullRequestView, RunView,
    SubscriptionEvent, WorkflowPlace,
};
use yunta_server::auth::{AuthContext, WEB_SESSION_COOKIE_NAME};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::outbox::WebhookWorkerConfig;
use yunta_testkit::agent_double::{OpenHold, ProtocolTestMode};
use yunta_testkit::parity::until;
use yunta_workspace::git::{HermeticGit, HttpsGitToken, RemoteGitAuth};

/// How long a test waits for a call to answer, a session to open or a run to settle before it
/// fails: a drive of these workflows takes well under a second, so only a wait that would never
/// end reaches it on a loaded machine.
const WAIT_BOUND: Duration = Duration::from_secs(60);

/// 300 ms: what a call that waits for nobody needs many times over, and what a test waits for one
/// that does wait.
const GOES_AHEAD_WITHIN: Duration = Duration::from_millis(300);

/// The instant the engine of a [`Fixture`] writes events at until a test moves its clock, long
/// before the wall clock the daemon's own rounds read.
const NOW_MS: i64 = 1_780_000_000_000;

/// A minute after [`NOW_MS`], when the gates of [`EXPIRES_WORKFLOW`] and [`SHIPS_WORKFLOW`] answer
/// themselves.
const DEADLINE_MS: i64 = NOW_MS + 60_000;

/// The repository's `.yunta/config.yaml`: the agent profile `builder` on `claude`, and `places` runs at a
/// time.
fn project_config(places: u32) -> String {
    format!(
        "version: 1\nlimits:\n  parallel_runs: {places}\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n"
    )
}

/// One agent node, `work`, over the run's required request.
const HELD_WORKFLOW: &str = r#"version: 1
defaults:
  role: builder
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
  role: builder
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
  role: builder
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

/// The observation and the answer must reach the same visit, even across concurrent writes.
const WATCH_WORKFLOW: &str = r#"version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  change:
    kind: command
    permissions: edit
    scope: tree
    script: "printf 'ready\n' > README.md"
  publish: {kind: pull_request, after: [change]}
  watch:
    kind: gate
    after: [publish]
    external: pull_request
    options: [{id: approved, on: approved}, {id: merged}, {id: closed}]
  announce:
    kind: agent
    after: [watch]
    prompt: Say what changed
    outputs:
      summary: text
"#;

/// A change, its pull request, and two gates that wait for the forge, one after the other. The
/// first closes itself after a minute.
const REVIEWS_WORKFLOW: &str = r#"version: 1
defaults:
  role: builder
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
  role: builder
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
  role: builder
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
/// check and last request it can keep waiting. It counts the checks it took, and says that every
/// branch `conflicts` with its base once a test wants that.
struct SlowForge {
    forge: Arc<InMemoryForge>,
    answer: Held,
    check: Held,
    last_request: Held,
    receipts_checked: Mutex<Vec<String>>,
    conflicts: AtomicBool,
}

impl ForgePort for SlowForge {
    fn default_branch(&self) -> Result<String, ForgeError> {
        self.forge.default_branch()
    }

    fn merge_pull_request_strict(
        &self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        self.forge
            .merge_pull_request_strict(number, expected_head_sha)
    }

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

    fn observe_pull_request(
        &self,
        number: u64,
        needs: PullRequestNeeds,
    ) -> Result<PullRequestObservation, ForgeError> {
        let answer = self.forge.observe_pull_request(number, needs);
        waits_if(&self.answer)?;
        answer
    }

    fn sync_pr_branch(&self, number: u64, base: &str) -> Result<String, ForgeError> {
        if self.conflicts.load(Ordering::SeqCst) {
            return Err(ForgeError::Conflict(format!("PR #{number} and `{base}`")));
        }
        Ok(self.forge.get_pull_request(number)?.head_sha)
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

    fn shutdown_blocking(&self) {
        waits_if(&self.last_request).unwrap();
    }
}

/// What a test has happen once, while the engine looks at its clock. The engine does that between
/// reading a run and writing on it.
type AtTheNextLook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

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
    at_the_next_look: AtTheNextLook,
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
        ("watch", WATCH_WORKFLOW),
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
    let at_the_next_look = AtTheNextLook::default();
    let (reads, looked) = (Arc::clone(&now), Arc::clone(&at_the_next_look));
    let clock: Clock = Arc::new(move || {
        let happens = looked.lock().unwrap().take();
        if let Some(happens) = happens {
            happens();
        }
        Timestamp::from_millis(reads.load(Ordering::SeqCst))
    });
    let forge = Arc::new(InMemoryForge::new());
    let slow_forge = Arc::new(SlowForge {
        forge: Arc::clone(&forge),
        answer: Held::default(),
        check: Held::default(),
        last_request: Held::default(),
        receipts_checked: Mutex::default(),
        conflicts: AtomicBool::default(),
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
        at_the_next_look,
    }
}

impl Fixture {
    fn has_workflow(&self, name: &str, text: &str) {
        let (place, absent) = (WorkflowPlace::Project, ExpectedRevision::Absent);
        let workflows = self.engine.workflows();
        workflows.save(name, &place, text, &absent).unwrap();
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

/// A resume of a run that is at work changes nothing: it answers with the run as it goes on, and
/// one that asks for another agent profile, which no agent would use, is refused.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_resume_of_a_run_at_work_changes_nothing() {
    let fx = fixture();
    let asked = json!({"workflow": "held", "request": "notes", "return_after_commit": true});
    let run = start(&fx.disp, asked).await.unwrap().id;
    opened(&fx.hold).await;
    let before = fx.engine.events_for_run(&run).unwrap();
    let resumes = |also: Value| {
        let mut params = json!({"run_id": run, "return_after_commit": true});
        let also = also.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(also);
        within("the resume answering", rpc(&fx.disp, "run.resume", params))
    };
    let goes_on = resumes(json!({})).await.unwrap();
    let status = &goes_on["run"]["status"];
    assert_eq!(*status, json!(RunStatus::Running), "{goes_on:#}");
    let refused = resumes(json!({"agent_profile_override": "builder"}))
        .await
        .expect_err("another agent profile reaches no agent of a run at work");
    assert_eq!(
        refused.rule.as_deref(),
        Some("run_not_stopped"),
        "{refused:?}"
    );
    assert_eq!(fx.engine.events_for_run(&run).unwrap(), before);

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

/// Alice is linked to the account `A-420` of the tracker.
fn knows_alice_in_the_tracker(fx: &Fixture) {
    let link = yunta_domain::bridges::AccountLink {
        bridge: "tracker".parse().unwrap(),
        account: "A-420".into(),
        subject: "alice".into(),
    };
    assert_eq!(fx.engine.link_account(&link).unwrap(), "alice");
}

/// Relays the resume of `run` that alice asked for in the tracker: the same delivery each time.
async fn relays_a_resume(fx: &Fixture, run: &RunId) -> Result<Value, ProtocolError> {
    let relay = AuthContext::remote_principal("tracker".into(), Role::BridgeRelay, None);
    let resume = json!({
        "run_id": run,
        "return_after_commit": true,
        "on_behalf_of": { "account": "A-420", "delivery": "event-1" },
    });
    rpc_of(&relay, &fx.disp, "run.resume", resume).await
}

/// A resume a bridge relays for a run that is at work has nothing to add, and its delivery is done
/// all the same: it is spent, so the bridge brings it no more.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/store/src/backend.rs`
#[tokio::test]
async fn a_relayed_resume_of_a_run_at_work_spends_its_delivery() {
    let fx = fixture();
    let asked = json!({"workflow": "held", "request": "notes", "return_after_commit": true});
    let run = start(&fx.disp, asked).await.unwrap().id;
    opened(&fx.hold).await;
    knows_alice_in_the_tracker(&fx);

    let before = fx.engine.events_for_run(&run).unwrap();
    let goes_on = relays_a_resume(&fx, &run).await.unwrap();
    assert_eq!(goes_on["run"]["status"], "running", "{goes_on:#}");
    let again = relays_a_resume(&fx, &run).await;
    let again = again.expect_err("the delivery is spent");
    assert_eq!(again.rule.as_deref(), Some("delivery_seen"));
    assert_eq!(fx.engine.events_for_run(&run).unwrap(), before);

    let mut told = fx.disp.subscribe_notifications();
    fx.hold.release.notify_one();
    let finished = settled(&mut told, &run).await;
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
    knows_alice_in_the_tracker(&fx);

    let mut told = fx.disp.subscribe_notifications();
    let held = json!({"workflow": "held", "request": "the notes", "return_after_commit": true});
    let active = start(&fx.disp, held).await.unwrap();
    opened(&fx.hold).await;
    let refused = relays_a_resume(&fx, &stopped).await;
    let refused = refused.expect_err("another run holds the place");
    assert_eq!(refused.rule.as_deref(), Some("parallel_runs"));
    fx.hold.release.notify_one();
    let finished = settled(&mut told, &active.id).await;
    assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");

    let resumed = relays_a_resume(&fx, &stopped).await.unwrap();
    assert_eq!(resumed["run"]["status"], "running", "{resumed:#}");
    let again = relays_a_resume(&fx, &stopped).await;
    let again = again.expect_err("the delivery is spent");
    assert_eq!(again.rule.as_deref(), Some("delivery_seen"));
}

/// A run whose steps all wait holds none of `limits.parallel_runs`, so another starts meanwhile.
/// The answer that sets it going is refused as any other start with no place, changes nothing, and
/// goes in once there is one.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/backend.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn an_answer_that_wakes_a_run_at_rest_needs_a_place() {
    let (fx, run) = stopped_on_its_first_session().await;
    let work = NodePath::parse("work").unwrap();
    let decision = DecisionId::from_parts(1_780_000_000_000, 1);
    let rests = vec![
        EventBody::RunResumed {
            agent_profile_override: None,
            step: None,
            versions: BTreeMap::new(),
        },
        EventBody::NodeStarted {
            node: work.clone(),
            visit: 2,
            base_commit: "a".repeat(40),
            reads: vec![],
            run_changed_digest: None,
        },
        EventBody::DecisionOpened {
            decision: decision.clone(),
            decision_kind: DecisionKind::StartStep,
            node: work.clone(),
            menu: vec![],
            commit: None,
            expires_at: None,
            parked_session: None,
            discarded_auto: None,
            allowed_approvers: None,
            about: Some(TaskRef {
                node: work.clone(),
                task: TaskId::parse("release").unwrap(),
                plan: Seq::FIRST,
            }),
        },
        EventBody::TasksRested {
            node: work,
            visit: 2,
        },
    ];
    let rests = rests.into_iter().map(|body| (Actor::engine(), body));
    let at = Timestamp::from_millis(NOW_MS);
    let store = fx.engine.store_arc();
    let written = store.append_next_batch(&run, at, rests.collect()).unwrap();
    assert!(written.is_some());
    assert_eq!(fx.engine.get_run(&run).unwrap().status, RunStatus::Waiting);

    let mut told = fx.disp.subscribe_notifications();
    let held = json!({"workflow": "held", "request": "the notes", "return_after_commit": true});
    let active = start(&fx.disp, held).await.unwrap();
    opened(&fx.hold).await;
    let answer = json!({
        "run_id": run,
        "decision_id": decision,
        "option": "approve",
        "return_after_commit": true,
    });
    let before = fx.engine.events_for_run(&run).unwrap();
    let refused = rpc(&fx.disp, "decision.resolve", answer.clone()).await;
    let refused = refused.expect_err("another run holds the place");
    assert_eq!(refused.rule.as_deref(), Some("parallel_runs"));
    assert_eq!(refused.problem, "All parallel run slots are busy.");
    assert_eq!(
        refused.fix.as_deref(),
        Some("Wait for an active run to pause or finish, or raise `limits.parallel_runs`.")
    );
    assert_eq!(fx.engine.events_for_run(&run).unwrap(), before);

    fx.hold.release.notify_one();
    let finished = settled(&mut told, &active.id).await;
    assert_eq!(finished.status, RunStatus::Finished, "{finished:#?}");
    let goes_on = rpc(&fx.disp, "decision.resolve", answer).await.unwrap();
    assert_eq!(goes_on["run"]["status"], "running", "{goes_on:#}");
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

/// Plans one step that somebody lets start a day after the plan is there, and builds it.
const TOMORROW_WORKFLOW: &str = r#"version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    permissions: read
    prompt: Plan it
    outputs:
      tasks: tasks
  work:
    kind: tasks
    after: [plan]
    plan: nodes.plan.tasks
    prompt: Build one step
"#;

fn steps_asked_about(fx: &Fixture, run: &RunId) -> usize {
    let events = fx.engine.events_for_run(run).unwrap();
    let asks = events.iter().filter(|event| {
        matches!(
            event.body,
            EventBody::DecisionOpened {
                decision_kind: DecisionKind::StartStep,
                ..
            }
        )
    });
    asks.count()
}

/// The day a step waits for comes once, at the round after it and not before, and the question
/// that waits behind it is asked once however many rounds follow. A daemon that starts days later
/// finds the day in the log as the one before it would have.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`,
/// `crates/engine/src/exec_loop/steps.rs`, `crates/store/src/sqlite.rs`
#[tokio::test]
async fn a_step_is_asked_about_once_when_its_day_comes() {
    const A_DAY_MS: i64 = 24 * 60 * 60 * 1_000;
    let mut step = yunta_testkit::plans::step("release", "Let go of the old table");
    step.scope = vec!["old.sql".into()];
    step.criteria = vec![yunta_domain::document::TaskCriterion::Cmd {
        cmd: "test -f old.sql".into(),
        proves: "The old table is let go of".into(),
        proof: Vec::new(),
        guard: false,
        environment: None,
    }];
    step.changes = vec![yunta_domain::plan::PlannedChange {
        at: "old.sql".into(),
        what: "Drop the old table".into(),
        code: None,
    }];
    step.ask_first = Some(yunta_domain::plan::AskFirst {
        what: "Let go of the old table".into(),
        when: None,
        wait: Some(yunta_domain::id::DurationSpec(24 * 60 * 60)),
        on: None,
    });
    let plan = yunta_testkit::plans::plan("The old table goes", vec![step]);
    for days_late in [0, 3] {
        let plan = Box::new(plan.clone());
        let mode = ProtocolTestMode::AutoFulfillWithPlan { plan };
        let mut fx = fixture_whose_sessions(mode);
        fx.has_workflow("tomorrow", TOMORROW_WORKFLOW);
        let mut told = fx.disp.subscribe_notifications();
        let asked = json!({"workflow": "tomorrow", "return_after_commit": true});
        let run = start(&fx.disp, asked).await.unwrap().id;
        opened(&fx.hold).await;
        fx.hold.release.notify_one();
        let rests = settled(&mut told, &run).await;
        assert_eq!(rests.status, RunStatus::Held, "{rests:#?}");

        let comes = NOW_MS + A_DAY_MS;
        assert_eq!(fx.disp.tick_due_steps_at(comes - 60_000).await, 0);
        assert_eq!(steps_asked_about(&fx, &run), 0, "at 23:59");
        if days_late > 0 {
            fx.disp = serves(&fx.engine, fx.tmp.path());
        }
        let mut told = fx.disp.subscribe_notifications();
        let now = comes + days_late * A_DAY_MS;
        fx.now.store(now, Ordering::SeqCst);
        assert_eq!(fx.disp.tick_due_steps_at(now).await, 1);
        let waits = settled(&mut told, &run).await;
        assert_eq!(waits.status, RunStatus::Waiting, "{waits:#?}");
        for later in 1..=10 {
            assert_eq!(fx.disp.tick_due_steps_at(now + later).await, 0);
        }
        assert_eq!(steps_asked_about(&fx, &run), 1, "{days_late} days late");
    }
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

/// How each decision of `run` that is over was answered.
fn answers(fx: &Fixture, run: &RunId) -> Vec<(OptionId, DecisionResolutionHow)> {
    let events = fx.engine.events_for_run(run).unwrap();
    let of_a_decision = |event: Event| match event.body {
        EventBody::DecisionResolved { option, how, .. } => Some((option, how)),
        _ => None,
    };
    events.into_iter().filter_map(of_a_decision).collect()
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
        let closed = OptionId::parse("closed").unwrap();
        assert_eq!(
            answers(&fx, &waiting.id),
            [(closed, DecisionResolutionHow::Expiry)]
        );
        goes_on_to_its_end(&fx, &waiting.id).await;
    }
}

/// A run that was stopped keeps the deadline of its gate too. The forge's approval does not answer
/// a gate whose deadline passed meanwhile, and the first round after the run is resumed applies
/// `on_expiry`.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_deadline_that_passed_while_the_run_was_stopped_counts_when_it_goes_on() {
    let fx = fixture();
    let waiting = start(&fx.disp, json!({"workflow": "ships"})).await.unwrap();
    let opened_pr = waiting.pull_request.expect("the run opened a pull request");
    fx.forge
        .set_state(opened_pr.number, PullRequestState::Approved)
        .unwrap();
    let run = json!({"run_id": waiting.id, "return_after_commit": true});
    rpc(&fx.disp, "run.stop", json!({"run_id": waiting.id}))
        .await
        .unwrap();
    fx.now.store(DEADLINE_MS, Ordering::SeqCst);
    rpc(&fx.disp, "run.sync", run.clone()).await.unwrap();
    assert_eq!(answers(&fx, &waiting.id), []);

    rpc(&fx.disp, "run.resume", run).await.unwrap();
    assert_eq!(fx.disp.tick_expired_decisions_at(DEADLINE_MS).await, 1);
    let closed = OptionId::parse("closed").unwrap();
    assert_eq!(
        answers(&fx, &waiting.id),
        [(closed, DecisionResolutionHow::Expiry)]
    );
    goes_on_to_its_end(&fx, &waiting.id).await;
}

fn hide_projects(fx: &Fixture) -> rusqlite::Connection {
    let database = rusqlite::Connection::open(fx.tmp.path().join("data/yunta.db")).unwrap();
    database
        .execute_batch("ALTER TABLE run_starters RENAME TO hidden")
        .unwrap();
    database
}

/// A missing project lookup cannot turn a poll or a manual sync into a request
/// to the default connector. The next round can still use the restored binding.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_forge_read_waits_for_the_runs_project_to_be_known() {
    let fx = fixture();
    let run = start(&fx.disp, json!({"workflow": "watch"})).await.unwrap();
    let database = hide_projects(&fx);
    let polled = fx.disp.tick_external_forge_gates().await;
    let manual = rpc(&fx.disp, "run.sync", json!({"run_id": run.id})).await;
    database
        .execute_batch("ALTER TABLE hidden RENAME TO run_starters")
        .unwrap();
    assert_eq!(
        (polled, manual.err().map(|err| err.code)),
        (0, Some(ErrorCode::Internal))
    );
    assert_eq!(fx.engine.get_run(&run.id).unwrap().revision, run.revision);

    fx.forge
        .set_state(run.pull_request.unwrap().number, PullRequestState::Approved)
        .unwrap();
    assert_eq!(fx.disp.tick_external_forge_gates().await, 1);
    goes_on_to_its_end(&fx, &run.id).await;
}

/// The clock also waits for the owning project before resuming a timed out gate.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_forge_deadline_waits_for_the_runs_project_to_be_known() {
    let fx = fixture();
    let run = start(&fx.disp, json!({"workflow": "ships"})).await.unwrap();
    let database = hide_projects(&fx);
    fx.now.store(DEADLINE_MS, Ordering::SeqCst);
    let expired = fx.disp.tick_expired_decisions_at(DEADLINE_MS).await;
    database
        .execute_batch("ALTER TABLE hidden RENAME TO run_starters")
        .unwrap();
    assert_eq!(expired, 0);
    assert_eq!(fx.disp.tick_expired_decisions_at(DEADLINE_MS).await, 1);
    goes_on_to_its_end(&fx, &run.id).await;
}

/// The forge's answer counts also when something else is written on the run at that instant, here
/// a grant.
///
/// Reached by: `crates/engine/src/engine/pr_tracking.rs`
#[tokio::test]
async fn an_approval_counts_while_something_else_is_written() {
    for workflow in ["ships", "watch"] {
        approval_during_a_grant(workflow).await;
    }
}

async fn approval_during_a_grant(workflow: &str) {
    let fx = fixture();
    let limited = json!({"workflow": workflow, "limit": {"tokens": "10k"}});
    let waiting = start(&fx.disp, limited).await.unwrap();
    let opened_pr = waiting.pull_request.expect("the run opened a pull request");
    fx.forge
        .set_state(opened_pr.number, PullRequestState::Approved)
        .unwrap();
    let lets_it = holds_the_next(&fx.slow_forge.answer);
    let disp = Arc::clone(&fx.disp);
    let params = json!({"run_id": waiting.id, "return_after_commit": true});
    let asking = tokio::spawn(async move { rpc(&disp, "run.sync", params).await });
    until("the forge being asked", || {
        fx.slow_forge.answer.lock().unwrap().is_none()
    })
    .await;

    let grant = RunGrantParams {
        run_id: waiting.id.clone(),
        cap: CapKind::Tokens,
        amount: "500".into(),
        node: None,
    };
    let engine = Arc::clone(&fx.engine);
    let grants = move || {
        drop(
            engine
                .grant_run(&grant, Actor::engine(), Prices::Shown)
                .unwrap(),
        )
    };
    *fx.at_the_next_look.lock().unwrap() = Some(Box::new(grants));
    lets_it.send(()).unwrap();
    within("the forge's answer reaching the caller", asking)
        .await
        .unwrap()
        .unwrap();
    let events = fx.engine.events_for_run(&waiting.id).unwrap();
    let granted = |event: &Event| matches!(event.body, EventBody::GrantRecorded { .. });
    assert!(events.iter().any(granted), "{events:#?}");
    let approved = OptionId::parse("approved").unwrap();
    assert_eq!(
        answers(&fx, &waiting.id),
        [(approved, DecisionResolutionHow::Forge)]
    );
    goes_on_to_its_end(&fx, &waiting.id).await;
}

/// A slower read cannot reinstate an approval after a second read records a request for changes.
///
/// Reached by: `crates/engine/src/engine/pr_tracking.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn a_late_approval_cannot_overwrite_a_newer_observation_on_the_same_gate() {
    let fx = fixture();
    let waiting = start(&fx.disp, json!({"workflow": "watch"})).await.unwrap();
    let run = waiting.id;
    let number = waiting.pull_request.unwrap().number;
    fx.forge
        .set_state(number, PullRequestState::Approved)
        .unwrap();
    let release = holds_the_next(&fx.slow_forge.answer);
    let engine = Arc::clone(&fx.engine);
    let id = run.clone();
    let asking = tokio::spawn(async move { engine.hear_from_the_forge(&id).await });
    until("the first read", || {
        fx.slow_forge.answer.lock().unwrap().is_none()
    })
    .await;
    fx.forge
        .set_state(number, PullRequestState::ChangesRequested)
        .unwrap();
    assert!(!fx.engine.hear_from_the_forge(&run).await.unwrap());
    let before = fx.engine.fold_run_state(&run).unwrap();
    assert_eq!(
        before
            .pull_request
            .as_ref()
            .unwrap()
            .facts
            .as_ref()
            .unwrap()
            .review,
        Some(yunta_domain::pull_request::ReviewState::ChangesRequested)
    );
    release.send(()).unwrap();
    assert!(!within("the stale approval", asking).await.unwrap().unwrap());
    assert_eq!(
        fx.engine.fold_run_state(&run).unwrap().last_seq,
        before.last_seq
    );
    assert!(answers(&fx, &run).is_empty());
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

/// Whether `told` heard of the initiative `rollout` since this was asked last.
fn heard_of_the_rollout(told: &mut broadcast::Receiver<RpcNotification>) -> bool {
    let of_the_rollout = |notification: &RpcNotification| {
        matches!(
            SubscriptionEvent::from_notification(notification),
            Some(SubscriptionEvent::InitiativesChanged { initiative_id, .. })
                if initiative_id == "rollout"
        )
    };
    let since = std::iter::from_fn(|| told.try_recv().ok());
    since.filter(of_the_rollout).count() > 0
}

/// With one place for a run, an initiative whose first stages are two answers its start with the
/// run of one of them, and the other waits for the place: a round meanwhile leaves it waiting, and
/// the round after that run ends starts it. Whoever follows the initiatives hears of each run.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_stage_waits_for_a_place_while_another_works() {
    let fx = fixture();
    let spec = InitiativeSpec {
        id: "rollout".into(),
        description: "Tell the release".into(),
        stages: vec![held_stage("notes", &[]), held_stage("guide", &[])],
    };
    fx.engine.initiative_define(&spec).unwrap();
    let mut told = fx.disp.subscribe_notifications();
    within(
        "the initiative answering its start",
        rpc(&fx.disp, "initiative.start", json!({"id": "rollout"})),
    )
    .await
    .unwrap();
    let first = stage_runs(&fx);
    assert_eq!(first.keys().collect::<Vec<_>>(), ["notes"]);
    assert!(heard_of_the_rollout(&mut told));

    let round = || within("a round of the initiatives", fx.disp.tick_initiatives());
    round().await;
    assert_eq!(stage_runs(&fx), first);
    assert!(!heard_of_the_rollout(&mut told));
    goes_on_to_its_end(&fx, &first["notes"]).await;
    round().await;
    let guide = stage_runs(&fx)
        .remove("guide")
        .expect("the stage that waited starts");
    assert!(heard_of_the_rollout(&mut told));
    goes_on_to_its_end(&fx, &guide).await;
}

/// How the initiative `rollout` stands, with each of its stages and why it failed.
fn rollout(fx: &Fixture) -> (InitiativeState, Vec<(InitiativeStageStatus, String)>) {
    let rollout = fx.engine.initiative_get("rollout").unwrap();
    let of_a_stage =
        |stage: InitiativeStageRuntime| (stage.status, stage.failure_reason.unwrap_or_default());
    let stages = rollout.stages.into_iter().map(of_a_stage).collect();
    (rollout.state, stages)
}

/// A stage that cannot start fails and says why. The stages that need nothing of it start all the
/// same, and the initiative has failed once the last of them ends. Resumed or started once more,
/// it tries the failed stage again, and the refusal is the answer when that leaves nothing at
/// work. Whoever follows the initiatives hears of each.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_stage_that_cannot_start_fails_and_holds_up_no_other() {
    use InitiativeStageStatus::{Failed, NoChanges, Pending, Running};

    let guide = held_stage("guide", &[]);
    let asks_nothing = InitiativeStageSpec {
        inputs: BTreeMap::new(),
        ..guide.clone()
    };
    let of_a_workflow_that_goes = InitiativeStageSpec {
        workflow: "print".into(),
        ..guide
    };
    for (guide, lacks) in [
        (asks_nothing, "request"),
        (of_a_workflow_that_goes, "print"),
    ] {
        let fx = fixture();
        let goes = fx.tmp.path().join("repo/.yunta/workflows/print.yaml");
        std::fs::write(&goes, HELD_WORKFLOW).unwrap();
        let spec = InitiativeSpec {
            id: "rollout".into(),
            description: "Tell the release".into(),
            stages: vec![
                guide,
                held_stage("notes", &[]),
                held_stage("news", &["guide"]),
            ],
        };
        fx.engine.initiative_define(&spec).unwrap();
        std::fs::remove_file(goes).unwrap();
        let mut told = fx.disp.subscribe_notifications();
        let asks = |method| {
            let answers = rpc(&fx.disp, method, json!({"id": "rollout"}));
            within("the initiative answering", answers)
        };
        asks("initiative.start").await.unwrap();
        assert!(heard_of_the_rollout(&mut told));
        let (state, stages) = rollout(&fx);
        assert_eq!(state, InitiativeState::Running);
        let [(Failed, why), (Running, _), (Pending, _)] = &stages[..] else {
            panic!("{stages:#?}");
        };
        assert!(why.contains(lacks), "{why}");

        let first = stage_runs(&fx);
        assert_eq!(first.keys().collect::<Vec<_>>(), ["notes"]);
        goes_on_to_its_end(&fx, &first["notes"]).await;
        within("a round of the initiatives", fx.disp.tick_initiatives()).await;
        assert!(heard_of_the_rollout(&mut told));
        let over = rollout(&fx);
        assert_eq!(over.0, InitiativeState::Failed);
        let [(Failed, _), (NoChanges, _), (Pending, _)] = &over.1[..] else {
            panic!("{over:#?}");
        };

        for once_more in ["initiative.resume", "initiative.start"] {
            let refused = asks(once_more).await.expect_err("nothing of it works");
            assert!(refused.problem.contains(lacks), "{refused:?}");
            assert!(heard_of_the_rollout(&mut told));
            assert_eq!(rollout(&fx), over);
        }
        assert_eq!(fx.engine.list_runs().unwrap().len(), 1);
    }
}

/// An initiative that failed because it lacked something starts with the same call once that is
/// there. One that is over does not.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_initiative_that_failed_at_its_start_starts_once_it_can() {
    let fx = fixture();
    let held = fx.tmp.path().join("repo/.yunta/workflows/held.yaml");
    let spec = InitiativeSpec {
        id: "rollout".into(),
        description: "Tell the release".into(),
        stages: vec![held_stage("notes", &[])],
    };
    fx.engine.initiative_define(&spec).unwrap();
    let starts = || {
        let answers = rpc(&fx.disp, "initiative.start", json!({"id": "rollout"}));
        within("the initiative answering its start", answers)
    };
    std::fs::remove_file(&held).unwrap();
    starts().await.expect_err("its workflow is gone");
    assert_eq!(rollout(&fx).0, InitiativeState::Failed);

    std::fs::write(&held, HELD_WORKFLOW).unwrap();
    starts().await.unwrap();
    let notes = stage_runs(&fx).remove("notes").expect("the stage starts");
    goes_on_to_its_end(&fx, &notes).await;
    within("a round of the initiatives", fx.disp.tick_initiatives()).await;
    assert_eq!(rollout(&fx).0, InitiativeState::Completed);
    let refused = starts().await.expect_err("it is over");
    assert!(refused.problem.contains("define it again"), "{refused:?}");
    assert_eq!(rollout(&fx).0, InitiativeState::Completed);
}

/// A stage that comes up when its project reached its limit of the day waits, whether the limit is
/// in dollars or in tokens, and starts in the first round that finds room.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/policy.rs`
#[tokio::test]
async fn a_stage_waits_for_room_in_the_limit_of_its_project() {
    use InitiativeStageStatus::{NoChanges, Running};

    let fx = fixture();
    let spec = InitiativeSpec {
        id: "rollout".into(),
        description: "Tell the release".into(),
        stages: vec![held_stage("notes", &[]), held_stage("news", &["notes"])],
    };
    fx.engine.initiative_define(&spec).unwrap();
    let start = rpc(&fx.disp, "initiative.start", json!({"id": "rollout"}));
    within("the initiative answering its start", start)
        .await
        .unwrap();
    let first = stage_runs(&fx);
    goes_on_to_its_end(&fx, &first["notes"]).await;

    let limited_to = |a_day: Value| rpc(&fx.disp, "policy.save", json!({ "policy": a_day }));
    let round = || within("a round of the initiatives", fx.disp.tick_initiatives());
    let used = Used {
        cost: Usd::from_dollars(0.05).unwrap(),
        tokens: 20_000,
        unpriced_tokens: 0,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    fx.disp
        .policy()
        .record_spend("default", &used, i64::try_from(now.as_millis()).unwrap())
        .unwrap();
    for reached in [
        json!({"max_cost_per_day": "$0.05"}),
        json!({"max_tokens_per_day": "20k"}),
    ] {
        limited_to(reached).await.unwrap();
        round().await;
        let waits = rollout(&fx);
        assert_eq!(waits.0, InitiativeState::Running);
        let [(NoChanges, _), (Running, _)] = &waits.1[..] else {
            panic!("{waits:#?}");
        };
        assert_eq!(stage_runs(&fx), first);
    }

    limited_to(json!({"max_cost_per_day": "$5", "max_tokens_per_day": "2M"}))
        .await
        .unwrap();
    round().await;
    let news = stage_runs(&fx)
        .remove("news")
        .expect("the stage that waited starts");
    goes_on_to_its_end(&fx, &news).await;
}

/// A stage whose run was closed or deleted fails and says which of the two.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_stage_fails_with_its_run() {
    for (method, what_becomes_of_it) in [("run.close", "closed"), ("run.delete", "deleted")] {
        let fx = fixture();
        let spec = InitiativeSpec {
            id: "rollout".into(),
            description: "Tell the release".into(),
            stages: vec![held_stage("notes", &[])],
        };
        fx.engine.initiative_define(&spec).unwrap();
        rpc(&fx.disp, "initiative.start", json!({"id": "rollout"}))
            .await
            .unwrap();
        let run = stage_runs(&fx).remove("notes").unwrap();
        opened(&fx.hold).await;
        for (method, params) in [
            ("run.stop", json!({"run_id": run})),
            (method, json!({"run_id": run, "force": true})),
        ] {
            within(method, rpc(&fx.disp, method, params)).await.unwrap();
        }
        let mut told = fx.disp.subscribe_notifications();
        within("a round of the initiatives", fx.disp.tick_initiatives()).await;
        assert!(heard_of_the_rollout(&mut told));
        let why = format!("run `{run}` was {what_becomes_of_it}");
        let failed = (InitiativeStageStatus::Failed, why);
        assert_eq!(rollout(&fx), (InitiativeState::Failed, vec![failed]));
    }
}

/// An initiative that is starting its stages is aborted once each of them has its run, so the
/// answer names every run that is left to stop.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn an_initiative_is_aborted_once_its_stages_have_their_runs() {
    let fx = fixture_with_places(2);
    let spec = InitiativeSpec {
        id: "rollout".into(),
        description: "Tell the release".into(),
        stages: vec![held_stage("notes", &[]), held_stage("guide", &[])],
    };
    fx.engine.initiative_define(&spec).unwrap();
    let abort = Arc::new(Mutex::new(None));
    let (disp, asked) = (Arc::clone(&fx.disp), Arc::clone(&abort));
    let first_event = std::sync::Once::new();
    fx.engine.set_run_event_sink(Arc::new(move |_| {
        first_event.call_once(|| {
            let disp = Arc::clone(&disp);
            let (begins, begun) = mpsc::channel();
            let (over, waits) = mpsc::channel::<()>();
            let asks = std::thread::spawn(move || {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let abort = rpc(&disp, "initiative.abort", json!({"id": "rollout"}));
                begins.send(()).unwrap();
                let answer = runtime.block_on(abort);
                drop(over);
                answer
            });
            begun.recv_timeout(WAIT_BOUND).unwrap();
            // An abort that does not wait for the start is over by then.
            let _ = waits.recv_timeout(GOES_AHEAD_WITHIN);
            *asked.lock().unwrap() = Some(asks);
        });
    }));
    within(
        "the initiative answering its start",
        rpc(&fx.disp, "initiative.start", json!({"id": "rollout"})),
    )
    .await
    .unwrap();
    let asked = abort.lock().unwrap().take().unwrap();
    let aborted = asked.join().unwrap().unwrap();
    let stages = aborted["initiative"]["stages"].as_array().unwrap();
    assert_eq!(stages.len(), 2);
    assert!(
        stages.iter().all(|stage| stage["run_id"].is_string()),
        "{aborted:#}"
    );
    let rollout = fx.engine.initiative_get("rollout").unwrap();
    assert_eq!(rollout.state, InitiativeState::Aborted);
    assert_eq!(fx.engine.list_runs().unwrap().len(), 2);
}

/// A work item is accepted while the agent of the run it starts is held, and one more with its
/// fingerprint is told which run it joined.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_work_item_is_accepted_without_waiting_for_its_run() {
    let fx = fixture();
    let submits = |delivery: &str| {
        let envelope = json!({
            "source": "tracker",
            "external_id": "acme/app#7",
            "fingerprint": "tracker:acme/app#7",
            "idempotency_key": delivery,
            "target": {"project_id": "default", "workflow": "held"},
            "trigger_actor": {"external_account_id": "ana-t"},
            "content_trust": "internal",
            "payload": {"title": "The release notes"},
        });
        within(
            "the work item being answered",
            rpc(&fx.disp, "ingestion.submit", json!({"envelope": envelope})),
        )
    };
    let accepted = &submits("delivery-7").await.unwrap()["runs"][0];
    assert_eq!(accepted["started"], json!(true), "{accepted:#}");
    let run: RunId = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    let working = fx.engine.get_run(&run).unwrap();
    assert_eq!(working.status, RunStatus::Running, "{working:#?}");

    let again = &submits("delivery-8").await.unwrap()["runs"][0];
    assert_eq!(again["started"], json!(false), "{again:#}");
    assert_eq!(again["run_id"], accepted["run_id"]);
    goes_on_to_its_end(&fx, &run).await;
}

/// Has the default branch want the file of [`QUEUE_CONFIG`], which a branch made before lacks.
fn wants_the_flag(fx: &Fixture) {
    let repo = fx.tmp.path().join("repo");
    let git = git_for(fx.tmp.path());
    let config = format!("{}{QUEUE_CONFIG}", project_config(1));
    std::fs::write(repo.join(".yunta/config.yaml"), config).unwrap();
    std::fs::write(repo.join("ok.flag"), "green\n").unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "want the flag"]).unwrap();
}

/// Queues a pull request whose branch, `broken`, lacks the file that the queue of
/// [`QUEUE_CONFIG`] wants, in a repository whose workflow `merge-repair` brings it back.
async fn queues_a_broken_pull_request(fx: &Fixture) -> MergeQueueItem {
    let repo = fx.tmp.path().join("repo");
    let git = git_for(fx.tmp.path());
    std::fs::write(
        repo.join(".yunta/workflows/merge-repair.yaml"),
        REPAIR_WORKFLOW,
    )
    .unwrap();
    wants_the_flag(fx);
    for args in [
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
    fx.engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: delivered.id,
            pr_number: opened_pr.number,
            branch_name: "broken".into(),
            target_branch: "main".into(),
            pr_head_sha: broken,
        })
        .unwrap()
}

/// One round of the merge queue, and the item it moved.
async fn queue_round(fx: &Fixture) -> Option<MergeQueueItem> {
    let round = fx.disp.tick_merge_queue_once();
    within("a round of the merge queue", round).await
}

/// The queue's item as it stands.
fn queue_item(fx: &Fixture, item: &str) -> MergeQueueItem {
    let store = fx.engine.store_arc();
    store.get_merge_queue_item(item).unwrap().unwrap()
}

/// The repair the queue started for `item`.
fn repair_of(item: &MergeQueueItem) -> RunId {
    assert_eq!(item.state, MergeQueueItemState::Repairing, "{item:#?}");
    let run = item
        .repair_run_id
        .clone()
        .expect("the item names its repair");
    RunId::parse(run).unwrap()
}

/// Deletes `run`, which is over.
async fn delete(fx: &Fixture, run: RunId) {
    let params = RunDeleteParams {
        run_id: run,
        force: false,
    };
    fx.engine.delete_run(&params).await.unwrap();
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
    let queued = queues_a_broken_pull_request(&fx).await;
    let repairing = queue_round(&fx)
        .await
        .expect("the round takes the pull request");
    let repair = repair_of(&repairing);
    let working = fx.engine.get_run(&repair).unwrap();
    assert_eq!(working.status, RunStatus::Running, "{working:#?}");
    queue_round(&fx).await;
    let now = || queue_item(&fx, &queued.item_id);
    assert_eq!(
        now(),
        repairing,
        "a round meanwhile leaves the item as it is"
    );

    goes_on_to_its_end(&fx, &repair).await;
    queue_round(&fx).await;
    let repaired = now();
    assert_eq!(repaired.state, MergeQueueItemState::AwaitingReapproval);
    assert_ne!(repaired.pr_head_sha, queued.pr_head_sha);
    let there = fx.forge.get_pull_request(queued.pr_number).unwrap();
    assert_eq!(there.head_sha, repaired.pr_head_sha);

    let ended = fx.engine.get_run(&repair).unwrap();
    let its_own = ended.branch.expect("the repair works on a branch");
    assert_ne!(its_own, "broken");
    delete(&fx, repair).await;
    let branches = fx.engine.workspace().local_branches().unwrap();
    assert!(!branches.contains(&its_own), "{branches:?}");
    assert!(branches.contains(&"broken".to_owned()), "{branches:?}");
}

/// The queue goes on without a repair that somebody deleted before a round took what it did: the
/// pull request gets another one while it has repairs left, and then leaves the queue.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_pull_request_whose_repair_was_deleted_goes_on() {
    let fx = fixture();
    let queued = queues_a_broken_pull_request(&fx).await;
    let mut deleted = Vec::new();
    while let Some(item) = queue_round(&fx).await {
        if item.state == MergeQueueItemState::Evicted {
            break;
        }
        let repair = repair_of(&item);
        assert!(!deleted.contains(&repair), "{repair} was deleted already");
        goes_on_to_its_end(&fx, &repair).await;
        delete(&fx, repair.clone()).await;
        deleted.push(repair);
    }
    let left = queue_item(&fx, &queued.item_id);
    assert_eq!(left.state, MergeQueueItemState::Evicted, "{left:#?}");
    let repairs = usize::try_from(DEFAULT_MERGE_QUEUE_MAX_REPAIRS).unwrap();
    assert_eq!(deleted.len(), repairs);
}

/// A round that loses its pull request while it creates the repair closes that run before any
/// agent works on it, and the repair counts for nothing. The next round that has the pull request
/// starts another. A round loses it when somebody pauses it, and when the queue passes to another
/// holder.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_round_that_loses_its_pull_request_leaves_no_repair() {
    type Moves = fn(&Engine, &str);
    let paused: [Moves; 2] = [
        |engine, item| engine.merge_queue_pause(item).map(drop).unwrap(),
        |engine, item| engine.merge_queue_resume(item).map(drop).unwrap(),
    ];
    let passed_on: [Moves; 2] = [
        |engine, _| {
            let store = engine.store_arc();
            let taken =
                store.try_acquire_merge_queue_reconcile_lock("default", "another", i64::MAX, 1);
            assert!(taken.unwrap());
        },
        |engine, _| {
            let store = engine.store_arc();
            (store.release_merge_queue_reconcile_lock("default", "another")).unwrap();
        },
    ];
    for (conflicts, [loses, gets_back]) in [
        (false, paused),
        (false, passed_on),
        (true, paused),
        (true, passed_on),
    ] {
        let fx = fixture();
        fx.slow_forge.conflicts.store(conflicts, Ordering::SeqCst);
        let queued = queues_a_broken_pull_request(&fx).await;
        let (engine, item) = (Arc::downgrade(&fx.engine), queued.item_id.clone());
        let first_event = std::sync::Once::new();
        fx.engine.set_run_event_sink(Arc::new(move |_| {
            first_event.call_once(|| loses(&engine.upgrade().unwrap(), &item));
        }));
        assert_eq!(queue_round(&fx).await, None);
        let left = queue_item(&fx, &queued.item_id);
        assert_eq!((left.repair_run_id, left.repair_count), (None, 0));
        let runs = fx.engine.list_runs().unwrap();
        let repairs: Vec<_> = (runs.iter())
            .filter(|run| run.workflow == "merge-repair")
            .collect();
        assert_eq!(repairs.len(), 1, "{runs:#?}");
        assert_eq!(repairs[0].status, RunStatus::Closed, "{repairs:#?}");

        gets_back(&fx.engine, &queued.item_id);
        let repairing = queue_round(&fx)
            .await
            .expect("the round takes the pull request");
        let another = repair_of(&repairing);
        assert_ne!(another, repairs[0].id);
        goes_on_to_its_end(&fx, &another).await;
    }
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

/// What `test` gives, once the threads it left asking the forge are done too.
fn to_the_last_thread<T>(test: impl Future<Output = T>) -> T {
    let mut one_thread = tokio::runtime::Builder::new_current_thread();
    let runtime = one_thread.enable_all().build().unwrap();
    let gives = runtime.block_on(test);
    drop(runtime);
    gives
}

/// The pull request of a run that shipped, and what a team's member asks about it.
async fn ships(fx: &Fixture) -> (PullRequestView, Value) {
    let waiting = start(&fx.disp, json!({"workflow": "ships"})).await.unwrap();
    let opened_pr = waiting.pull_request.expect("the run opened a pull request");
    fx.forge
        .set_state(opened_pr.number, PullRequestState::Approved)
        .unwrap();
    fx.disp.tick_external_forge_gates().await;
    goes_on_to_its_end(fx, &waiting.id).await;
    (opened_pr, json!({"run_id": waiting.id}))
}

/// Nobody waits for the check that a team's daemon puts on the pull request of a finished run:
/// the call that finds the run finished answers while the forge has not taken the check yet, and
/// the check is there once it does. Asking about the run again puts no second one.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[test]
fn nobody_waits_for_the_check_on_a_pull_request() {
    let fx = fixture();
    let receipt = to_the_last_thread(async {
        let (_, params) = ships(&fx).await;
        let lets_it = holds_the_next(&fx.slow_forge.check);
        let ana = AuthContext::remote_principal("ana".to_string(), Role::Admin, None);
        let asks = || rpc_of(&ana, &fx.disp, "run.sync", params.clone());
        let found = asks().await.unwrap();
        assert_eq!(found["status"], json!(RunStatus::Finished), "{found:#}");
        asks().await.unwrap();
        lets_it
            .send(())
            .expect("the call answers before the forge takes the check");
        let checked = &fx.slow_forge.receipts_checked;
        until("the check of the receipt reaching the pull request", || {
            let checked = checked.lock().unwrap();
            checked.iter().any(|one| found["receipt"] == json!(one))
        })
        .await;
        asks().await.unwrap();
        found["receipt"].clone()
    });
    let checked = fx.slow_forge.receipts_checked.lock().unwrap();
    let of_it = checked.iter().filter(|one| receipt == json!(one));
    assert_eq!(of_it.count(), 1, "{checked:?}");
}

/// Once the merge queue judged a commit, its pull request shows what the queue found, also when
/// the check of the run that made it was on its way since before.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[test]
fn a_late_check_does_not_hide_what_the_merge_queue_found() {
    let fx = fixture();
    let opened_pr = to_the_last_thread(async {
        let (opened_pr, params) = ships(&fx).await;
        let answers_the_call = holds_the_next(&fx.slow_forge.answer);
        let ana = AuthContext::remote_principal("ana".to_string(), Role::Admin, None);
        let disp = Arc::clone(&fx.disp);
        let asked = params.clone();
        let asks = tokio::spawn(async move { rpc_of(&ana, &disp, "run.sync", asked).await });
        let taken = || fx.slow_forge.answer.lock().unwrap().is_none();
        until("the call asking the forge", taken).await;
        let lets_the_check_go = holds_the_next(&fx.slow_forge.answer);
        answers_the_call.send(()).unwrap();
        let found = within("the call answering", asks).await.unwrap().unwrap();
        until("the check asking what is on the pull request", taken).await;

        wants_the_flag(&fx);
        let there = fx.forge.get_pull_request(opened_pr.number).unwrap();
        fx.engine
            .merge_queue_enqueue(&MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                run_id: serde_json::from_value(found["id"].clone()).unwrap(),
                pr_number: opened_pr.number,
                branch_name: there.head_branch,
                target_branch: "main".into(),
                pr_head_sha: there.head_sha,
            })
            .unwrap();
        queue_round(&fx).await;
        lets_the_check_go.send(()).unwrap();
        opened_pr
    });
    let shown = fx.forge.checks_for(opened_pr.number);
    let states: Vec<_> = shown.iter().map(|check| check.state.as_str()).collect();
    assert_eq!(states, ["failure"], "{shown:#?}");
}

/// The check of a run that was deleted while it was on its way reaches no pull request.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[test]
fn a_late_check_says_nothing_of_a_deleted_run() {
    let fx = fixture();
    let receipt = to_the_last_thread(async {
        let (_, params) = ships(&fx).await;
        let answers_the_call = holds_the_next(&fx.slow_forge.answer);
        let ana = AuthContext::remote_principal("ana".to_string(), Role::Admin, None);
        let disp = Arc::clone(&fx.disp);
        let asks = tokio::spawn(async move { rpc_of(&ana, &disp, "run.sync", params).await });
        let taken = || fx.slow_forge.answer.lock().unwrap().is_none();
        until("the call asking the forge", taken).await;
        let lets_the_check_go = holds_the_next(&fx.slow_forge.answer);
        answers_the_call.send(()).unwrap();
        let found = within("the call answering", asks).await.unwrap().unwrap();
        until("the check asking what is on the pull request", taken).await;
        delete(&fx, serde_json::from_value(found["id"].clone()).unwrap()).await;
        lets_the_check_go.send(()).unwrap();
        found["receipt"].clone()
    });
    let checked = fx.slow_forge.receipts_checked.lock().unwrap();
    assert!(
        checked.iter().all(|one| receipt != json!(one)),
        "{checked:?}"
    );
}

/// The files under `dir` that say `text`, and the ones that do not.
fn files_that_say(dir: &Path, text: &str) -> (BTreeSet<PathBuf>, BTreeSet<PathBuf>) {
    let (mut say, mut others) = (BTreeSet::new(), BTreeSet::new());
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                dirs.push(path);
                continue;
            }
            // One that is gone by now says nothing.
            let holds = std::fs::read(&path).unwrap_or_default();
            let says = String::from_utf8_lossy(&holds).contains(text);
            if says { &mut say } else { &mut others }.insert(path);
        }
    }
    (say, others)
}

/// A daemon can end while a `git` of its own goes on, and then nobody removes the token that
/// `git` was given. The next daemon does as it starts, and leaves the rest where it is.
///
/// Reached by: `crates/workspace/src/git.rs`
#[tokio::test]
async fn a_daemon_that_starts_removes_the_tokens_the_one_before_left() {
    const TOKEN: &str = "a-token-for-git";
    let fx = fixture();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let remote = format!("http://{}/team/app.git", silent.local_addr().unwrap());
    let auth = RemoteGitAuth {
        https_token: Some(HttpsGitToken {
            username: "builder".into(),
            token: TOKEN.into(),
        }),
        token_hosts: vec!["127.0.0.1".into()],
        ..RemoteGitAuth::default()
    };
    let engine = Arc::clone(&fx.engine);
    let fetches = tokio::task::spawn_blocking(move || {
        let trees = engine.workspace();
        trees
            .git()
            .run_remote(trees.repo_root(), &["fetch", &remote], &auth)
    });
    let data = fx.engine.data_dir();
    let is_there = || !files_that_say(data, TOKEN).0.is_empty();
    until("git being given its token", is_there).await;
    let (_, others) = files_that_say(data, TOKEN);

    serves(&fx.engine, fx.tmp.path());
    let (left, stay) = files_that_say(data, TOKEN);
    assert_eq!(left, BTreeSet::new());
    assert!(others.is_subset(&stay), "{others:#?} {stay:#?}");

    drop(silent);
    let fetched = within("git ending", fetches).await.unwrap();
    assert!(fetched.is_err(), "nobody answered it: {fetched:?}");
}

/// A daemon that stops gives the forge a moment to end what it was asked, and goes on without it.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_daemon_that_stops_does_not_wait_for_a_silent_forge() {
    let fx = fixture();
    let lets_it = holds_the_next(&fx.slow_forge.last_request);
    within("the daemon going on", fx.disp.tear_down()).await;
    lets_it.send(()).expect("the forge still being asked");
}

/// A container engine that runs whatever it is asked for on its own port, and does not answer when
/// it is asked to end a container. It counts how many it was asked for.
async fn silent_container_engine() -> (ComposeBackend, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked_to_end = Arc::new(AtomicUsize::new(0));
    let ends = Arc::clone(&asked_to_end);
    let answers = move |asked: axum::http::Uri| {
        let ends = Arc::clone(&ends);
        async move {
            if asked.path().ends_with("/kill") {
                ends.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            let on_this_port = json!([{"HostIp": "127.0.0.1", "HostPort": port.to_string()}]);
            axum::Json(json!({
                "Id": "container",
                "Warnings": [],
                "Warning": "",
                "NetworkSettings": {"Ports": {"5432/tcp": on_this_port}},
            }))
        }
    };
    let serves = axum::serve(listener, axum::Router::new().fallback(answers));
    tokio::spawn(async move { serves.await });
    let endpoint = format!("http://127.0.0.1:{port}");
    (ComposeBackend::Bollard { endpoint }, asked_to_end)
}

/// A daemon that stops asks for the environments of all its runs to be taken down at once, and
/// goes on when nobody answers it.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/environments/src/lib.rs`
#[tokio::test]
async fn a_daemon_that_stops_does_not_wait_for_a_silent_container_engine() {
    let fx = fixture();
    let (silent, asked_to_end) = silent_container_engine().await;
    let database = EnvServiceSpec {
        image: format!("ghcr.io/org/db@sha256:{}", "a".repeat(64)),
        port: 5432,
        env: BTreeMap::new(),
        readiness: None,
        resources: EnvServiceResources::default(),
    };
    let environment = EnvironmentSpec {
        name: "database".into(),
        max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
        reset_strategy: EnvResetStrategy::Recreate,
        seed_command: None,
        services: BTreeMap::from([("db".into(), database)]),
    };
    let environments = fx.engine.compose_envs();
    environments.set_backend(silent).unwrap();
    for run in ["one", "another"] {
        environments
            .provision_async(run, &environment, &["ghcr.io".into()])
            .await
            .unwrap();
    }

    let disp = Arc::clone(&fx.disp);
    let stopping = tokio::spawn(async move { disp.tear_down().await });
    until("both being asked to end", || {
        asked_to_end.load(Ordering::SeqCst) == 2
    })
    .await;
    tokio::time::pause();
    within("the daemon going on", stopping).await.unwrap();
}
