//! What runs spend, over a daemon: what an organization lets each project use, who reads what it
//! costs, who raises a limit, and where the daemon asks for the prices. The agents only count.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_client::http::HttpClient;
use yunta_client::socket::UnixSocketClient;
use yunta_domain::event::{RunStatus, StopReason, Surface};
use yunta_domain::id::Timestamp;
use yunta_domain::policy::OrgPolicy;
use yunta_domain::project_limit::LimitPeriod;
use yunta_domain::spend::{Measure, Prices, SpendLimit, Usd, Used};
use yunta_engine::engine::Engine;
use yunta_engine::prices::{Answer, ListClient, NoList, PriceFeed};
use yunta_engine::trust::DaemonCaBundle;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    Method, PolicyStatusView, ProjectUsageView, Role, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::usage::{LimitRoom, WorkflowUsageView};
use yunta_protocol::views::{PreflightReport, RunView, SubscriptionEvent};
use yunta_providers::port::BoxFuture;
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::maintenance::{configure_dispatcher, DaemonRuntimeConfig};
use yunta_server::outbox::WebhookWorkerConfig;
use yunta_server::socket::LocalDaemon;
use yunta_testkit::counting::{self, Asked, Does};
use yunta_testkit::parity::until;
use yunta_testkit::usage::{request_of, turn_of};
use yunta_workspace::git::HermeticGit;

/// Reached only by a broken test.
const PATIENCE: Duration = Duration::from_secs(60);

const HAIKU: &str = "claude-haiku-4-5";
const MILLION: u64 = 1_000_000;

/// Three steps, one after the other, that a turn each ends.
const THREE_STEPS: &str = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  one:
    kind: agent
    permissions: read
    prompt: Read
    criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }]
  two:
    kind: agent
    after: [one]
    permissions: read
    prompt: Read
    criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }]
  three:
    kind: agent
    after: [two]
    permissions: read
    prompt: Read
    criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }]
"#;

/// A daemon with two projects, `shop` and `bakery`, each a repository of its own with the workflow
/// `work`, which is [`THREE_STEPS`].
struct World {
    root: TempDir,
    disp: Arc<Dispatcher>,
}

impl World {
    /// `limits` is one line of YAML, for the runs of both. A million tokens cost `dollars`.
    async fn opens(limits: &str, dollars: f64) -> Self {
        let root = TempDir::new().unwrap();
        let git =
            HermeticGit::new(root.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
        for project in ["shop", "bakery"] {
            let repo = root.path().join(project);
            std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
            let config = format!(
                "version: 1\nlimits: {limits}\nagent_profiles:\n  builder: {{ provider: claude, model: {HAIKU} }}\n"
            );
            std::fs::write(repo.join(".yunta/config.yaml"), config).unwrap();
            std::fs::write(repo.join(".yunta/workflows/work.yaml"), THREE_STEPS).unwrap();
            git.run(&repo, &["init", "-b", "main"]).unwrap();
            git.commit_all(&repo, "initial").unwrap();
        }
        let engine = Engine::open(
            root.path().join("shop"),
            root.path().join("person"),
            root.path().join("data"),
            Arc::new(InMemoryForge::new()),
            Arc::new(Timestamp::example),
            false,
            yunta_testkit::host::host_paths(root.path().join("home")),
        )
        .unwrap();
        engine.set_price_feed(PriceFeed::fixed(
            counting::priced(&[(HAIKU, dollars)]).unwrap(),
        ));
        engine.set_provider_factory(counting::agents(|_| Does::Ends(turn_of(MILLION))));
        let socket = root.path().join("d.sock");
        let disp = Arc::new(Dispatcher::new(Arc::new(engine), socket, "admin".into()).unwrap());
        disp.attach_self(&disp);
        let world = Self { root, disp };
        for project in ["shop", "bakery"] {
            let path = world.root.path().join(project);
            let added = json!({ "name": project, "path": path });
            world.as_admin("project.add", added).await;
        }
        world
    }

    /// From here on an item goes to every project that one of its labels names.
    fn sends_items_by_their_labels(&self) {
        let config = self.root.path().join("shop/.yunta/config.yaml");
        let rule = |project: &str| {
            format!(
                "      - {{ match: {{ labels: [{project}] }}, project_id: {project}, workflow: work, continue: true }}\n"
            )
        };
        let rules = ["shop", "bakery"].map(rule).concat();
        let before = std::fs::read_to_string(&config).unwrap();
        let with_rules = format!("{before}server:\n  ingestion:\n    routing:\n{rules}");
        std::fs::write(config, with_rules).unwrap();
    }

    /// Agents whose turns do what `plays` says.
    fn agents(&self, plays: impl Fn(&Asked<'_>) -> Does + Send + Sync + 'static) {
        (self.disp.engine()).set_provider_factory(counting::agents(plays));
    }

    async fn call(
        &self,
        caller: &AuthContext,
        method: &str,
        params: Value,
    ) -> Result<Value, ProtocolError> {
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let answer = self.disp.handle_with_auth(request, Surface::Web, caller);
        let answered = tokio::time::timeout(PATIENCE, answer).await.unwrap();
        match answered.error {
            Some(refused) => Err(refused.data),
            None => Ok(answered.result.unwrap_or_default()),
        }
    }

    async fn as_admin(&self, method: &str, params: Value) -> Value {
        let admin = AuthContext::local_admin("admin".to_owned());
        self.call(&admin, method, params).await.unwrap()
    }

    async fn has_policy(&self, policy: &OrgPolicy) {
        let params = json!({ "policy": policy, "ttl_ms": 3_600_000 });
        self.as_admin("policy.save", params).await;
    }

    async fn run(&self, run: &RunView) -> RunView {
        read(self.as_admin("run.get", json!({ "run_id": run.id })).await)
    }

    /// Waits until an agent of the only run says that it is at work, and gives the run.
    async fn run_at_work(&self) -> RunView {
        let engine = self.disp.engine();
        until("a turn under way", || {
            !engine.used_by_open_turns().is_empty()
        })
        .await;
        engine.list_runs().unwrap().pop().unwrap()
    }
}

fn read<View: serde::de::DeserializeOwned>(answer: Value) -> View {
    serde_json::from_value(answer).unwrap()
}

/// Somebody whose token is for `project` alone.
fn of(project: &str, role: Role) -> AuthContext {
    AuthContext::remote_principal(format!("{project}-bot"), role, Some(project.to_owned()))
}

fn person(name: &str, role: Role) -> AuthContext {
    AuthContext::remote_principal(name.to_owned(), role, None)
}

fn usd(text: &str) -> Usd {
    Usd::parse(text).unwrap()
}

fn used(cost: &str, tokens: u64) -> Used {
    Used {
        cost: usd(cost),
        tokens,
        unpriced_tokens: 0,
    }
}

fn spent(run: &RunView) -> Used {
    run.usage.meter.as_ref().unwrap().spent
}

fn a_day(limit: SpendLimit) -> OrgPolicy {
    OrgPolicy {
        per_day: limit,
        ..OrgPolicy::default()
    }
}

fn work() -> Value {
    json!({ "workflow": "work" })
}

/// A project that reaches what the organization lets it use in a day stops its run before the next
/// turn and starts, resumes and answers nothing, while another one goes on with a day of its own.
/// Room alone moves nothing: the run goes on once somebody resumes it.
///
/// Reached by: `crates/server/src/policy.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/side_chat/answerer.rs`
#[tokio::test]
async fn a_project_at_its_limit_stops_its_runs_until_it_has_room() {
    for (limit, says) in [
        (
            SpendLimit::only(Measure::Cost, usd("$1.50").micros()),
            "The project reached its daily limit: $2.00, over the project's limit of $1.50 a day",
        ),
        (
            SpendLimit::only(Measure::Tokens, 1_500_000),
            "The project reached its daily limit: 2.00M tokens, over the project's limit of 1.5M a day",
        ),
    ] {
        let world = World::opens("{}", 1.0).await;
        world.has_policy(&a_day(limit)).await;
        let (shop, bakery) = (of("shop", Role::Runner), of("bakery", Role::Runner));

        let run: RunView = read(world.call(&shop, "run.start", work()).await.unwrap());
        assert_eq!(run.status, RunStatus::Stopped, "{says}");
        assert_eq!(spent(&run), used("$2", 2 * MILLION), "{says}");
        let Some(StopReason::ProjectLimit(reached)) = &run.stop_reason else {
            panic!("{says}: {:?}", run.stop_reason);
        };
        assert_eq!(reached.period, LimitPeriod::Day);
        let shown = run.limit_reached.as_ref().unwrap();
        assert_eq!(shown.in_a_line(), says);
        let starts_at = reached.starts_again_at;
        assert_eq!(shown.room, LimitRoom::NextPeriod { starts_at });

        let another = world.call(&shop, "run.start", work()).await.unwrap_err();
        let report = PreflightReport::of_refusal(&another).unwrap();
        let rules: Vec<_> = report.issues.iter().map(|it| it.kind.rule()).collect();
        assert_eq!(rules, ["project_limit"], "{says}");
        let about = json!({ "run_id": run.id });
        let resumed = world.call(&shop, "run.resume", about.clone()).await;
        assert_eq!(resumed.unwrap_err().rule.as_deref(), Some("project_limit"));
        let chat = world.call(&shop, "side_chat.get", about.clone()).await;
        let closed = chat.unwrap();
        let why = closed.pointer("/unavailable/code");
        assert_eq!(why, Some(&json!("side_chat_project_limit")), "{closed}");

        let theirs: RunView = read(world.call(&bakery, "run.start", work()).await.unwrap());
        assert_eq!(spent(&theirs), used("$2", 2 * MILLION), "{says}");

        world.has_policy(&a_day(SpendLimit::NONE)).await;
        world.disp.tick_schedules_at(0).await;
        world.disp.tick_initiatives().await;
        assert_eq!(world.run(&run).await.status, RunStatus::Stopped, "{says}");
        let chat = world.call(&shop, "side_chat.get", about.clone()).await;
        assert_eq!(chat.unwrap().get("unavailable"), None, "{says}");
        let resumed = world.call(&shop, "run.resume", about).await.unwrap();
        let ended: RunView = read(resumed["run"].clone());
        assert_eq!(ended.status, RunStatus::Finished, "{says}");
        assert_eq!(spent(&ended), used("$3", 3 * MILLION), "{says}");
    }
}

/// The folder the daemon started in has one day, by whichever of its names a run starts: its own,
/// or `default` for a screen that names no project. What it used before somebody registered it is
/// of the same day, and the status has it once.
///
/// Reached by: `crates/server/src/project_names.rs`, `crates/server/src/policy.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_folder_with_two_names_has_one_limit() {
    let world = World::opens("{}", 1.0).await;
    let limit = SpendLimit::only(Measure::Cost, usd("$5").micros());
    world.has_policy(&a_day(limit)).await;
    let starts = async |params: Value| {
        let admin = AuthContext::local_admin("admin".to_owned());
        world.call(&admin, "run.start", params).await
    };
    let of_project = |project: &str| json!({ "workflow": "work", "project": project });

    let shop = json!({ "name": "shop" });
    world.as_admin("project.remove", shop).await;
    let unnamed: RunView = read(starts(work()).await.unwrap());
    assert_eq!(spent(&unnamed), used("$3", 3 * MILLION));
    let shop = json!({ "name": "shop", "path": world.root.path().join("shop") });
    world.as_admin("project.add", shop).await;

    let named: RunView = read(starts(of_project("shop")).await.unwrap());
    assert_eq!(named.status, RunStatus::Stopped);
    assert_eq!(spent(&named), used("$2", 2 * MILLION));
    for asked in [work(), of_project("shop")] {
        let refused = starts(asked.clone()).await.unwrap_err();
        let report = PreflightReport::of_refusal(&refused).unwrap();
        let rules: Vec<_> = report.issues.iter().map(|it| it.kind.rule()).collect();
        assert_eq!(rules, ["project_limit"], "{asked}");
    }
    let status: PolicyStatusView = read(world.as_admin("policy.status", json!({})).await);
    let ProjectUsageView { project, meter } = status.today.unwrap();
    assert_eq!((&*project, &*meter.amount), ("shop", "$5.00 of $5"));

    let theirs: RunView = read(starts(of_project("bakery")).await.unwrap());
    assert_eq!(theirs.status, RunStatus::Finished);
}

/// The folder the daemon started in has two names, its own and `default`, for a screen that names
/// no project. What its last runs used reads the same under both and never under another project,
/// and a token for one of the names reads the runs of that one.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn the_past_of_a_folder_reads_the_same_under_each_of_its_names() {
    let world = World::opens("{}", 1.0).await;
    let of_project = |project: &str| json!({ "workflow": "work", "project": project });
    let mut started = Vec::new();
    for named in [work(), of_project("shop"), of_project("bakery")] {
        let run: RunView = read(world.as_admin("run.start", named).await);
        started.push(run.id);
    }
    let [unnamed, shop, bakery] = started.try_into().unwrap();
    let past = |asked: Value| {
        let world = &world;
        async move {
            let past: WorkflowUsageView = read(world.as_admin("workflow.usage", asked).await);
            BTreeSet::from_iter(past.runs.into_iter().map(|of| of.run))
        }
    };
    let both = BTreeSet::from([unnamed, shop.clone()]);
    assert_eq!(past(work()).await, both);
    assert_eq!(past(of_project("shop")).await, both);
    assert_eq!(past(of_project("bakery")).await, BTreeSet::from([bakery]));

    let token = of("shop", Role::Viewer);
    let its_own = world.call(&token, "workflow.usage", work()).await.unwrap();
    let its_own: WorkflowUsageView = read(its_own);
    let its_own: Vec<_> = its_own.runs.into_iter().map(|of| of.run).collect();
    assert_eq!(its_own, [shop]);
}

/// A reader sees a request's cost before the turn ends, without reloading the run.
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/budget.rs`, `crates/server/src/dispatch.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn a_run_subscriber_hears_what_an_open_turn_uses() {
    let world = World::opens("{}", 1.0).await;
    world.agents(|_| Does::IsAtWork(request_of(300_000)));
    let mut news = world.disp.subscribe_notifications();
    let stop = async {
        let active = world.run_at_work().await;
        world
            .as_admin("run.stop", json!({ "run_id": active.id }))
            .await;
        active
    };
    let shop = of("shop", Role::Runner);
    let (started, active) = tokio::join!(world.call(&shop, "run.start", work()), stop);
    assert_eq!(read::<RunView>(started.unwrap()).status, RunStatus::Stopped);
    let mut amounts = Vec::new();
    while let Ok(notice) = news.try_recv() {
        if let Some(SubscriptionEvent::RunChanged { change, .. }) =
            SubscriptionEvent::from_notification(&notice)
        {
            if change.run_id == active.id && change.revision == active.revision {
                if let Some(meter) = change.snapshot.usage.meter {
                    amounts.push(meter.in_progress);
                }
            }
        }
    }
    assert_eq!(amounts.last(), Some(&used("$0.30", 300_000)));
}

/// A delivery worker hears the log advance once even when the open turn reports usage.
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_meter_update_does_not_wake_log_readers() {
    let world = World::opens("{}", 1.0).await;
    world.agents(|_| Does::IsAtWork(request_of(300_000)));
    let revisions = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&revisions);
    let engine = Arc::downgrade(world.disp.engine());
    world.disp.engine().set_run_event_sink(Arc::new(move |id| {
        let run = engine.upgrade().unwrap().get_run(id).unwrap();
        seen.lock().unwrap().push(run.revision);
    }));
    let stop = async {
        let active = world.run_at_work().await;
        let recorded = revisions.lock().unwrap().clone();
        world
            .as_admin("run.stop", json!({ "run_id": active.id }))
            .await;
        recorded
            .iter()
            .filter(|rev| **rev == active.revision)
            .count()
    };
    let shop = of("shop", Role::Runner);
    let (started, notices) = tokio::join!(world.call(&shop, "run.start", work()), stop);
    assert_eq!(read::<RunView>(started.unwrap()).status, RunStatus::Stopped);
    assert_eq!(notices, 1);
}

/// `policy.status` counts the turn under way, and who may not read a project learns neither its
/// name nor what it used: a token for another project, and a person whose workspaces lack it.
///
/// Reached by: `crates/server/src/policy.rs`, `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/workspaces.rs`
#[tokio::test]
async fn the_status_counts_the_turn_under_way_for_who_may_read_its_project() {
    let world = World::opens("{}", 1.0).await;
    world.agents(|_| Does::IsAtWork(request_of(300_000)));
    let policy = OrgPolicy {
        per_day: SpendLimit::only(Measure::Cost, usd("$1").micros()),
        per_month: SpendLimit::only(Measure::Tokens, MILLION),
        ..OrgPolicy::default()
    };
    world.has_policy(&policy).await;
    let read_by = async |readers: Vec<(AuthContext, bool)>| {
        for (reader, may) in readers {
            let who = reader.actor_id.clone();
            let answer = world.call(&reader, "policy.status", json!({})).await;
            let answer = answer.unwrap();
            let status: PolicyStatusView = read(answer.clone());
            if !may {
                assert_eq!((status.today, status.this_month), (None, None), "{who}");
                assert!(!answer.to_string().contains("shop"), "{who}: {answer}");
                continue;
            }
            for period in [status.today, status.this_month] {
                let ProjectUsageView { project, meter } = period.unwrap();
                assert_eq!(project, "shop", "{who}");
                let (spent, in_progress) = (meter.spent, meter.in_progress);
                let so_far = (Used::default(), used("$0.30", 300_000));
                assert_eq!((spent, in_progress), so_far, "{who}");
            }
        }
    };
    let reads = async {
        let run = world.run_at_work().await;
        let admin = AuthContext::local_admin("admin".to_owned());
        let shop = (of("shop", Role::Viewer), true);
        let bakery = (of("bakery", Role::Viewer), false);
        read_by(vec![(admin.clone(), true), shop, bakery]).await;

        for (id, project, member) in [("sales", "shop", "ana"), ("bread", "bakery", "bob")] {
            let members = json!([{ "subject": member, "project": project, "access": "read" }]);
            let workspace =
                json!({ "id": id, "name": id, "projects": [project], "members": members });
            let params = json!({ "workspace": workspace });
            world.as_admin("workspace.save", params).await;
        }
        let ana = (person("ana", Role::Viewer), true);
        let bob = (person("bob", Role::Viewer), false);
        let carl = (person("carl", Role::Viewer), false);
        read_by(vec![(admin, true), ana, bob, carl]).await;
        world
            .as_admin("run.stop", json!({ "run_id": run.id }))
            .await;
    };
    let shop = of("shop", Role::Runner);
    let (started, ()) = tokio::join!(world.call(&shop, "run.start", work()), reads);
    let run: RunView = read(started.unwrap());
    assert_eq!(run.status, RunStatus::Stopped);
}

/// Who may run and not approve goes on with a run and does not raise its limit on the way, in
/// dollars or in tokens, and does not try what a grant would do either. Nor does who started the
/// run, where nobody approves their own.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn a_limit_rises_only_for_who_may_approve() {
    for (cap, amount) in [("cost", "$9"), ("tokens", "9M")] {
        let world = World::opens("{ cost_per_run: $5, tokens_per_run: 5M }", 1.0).await;
        let own = OrgPolicy {
            no_self_approval: true,
            ..OrgPolicy::default()
        };
        world.has_policy(&own).await;
        let (ana, bob) = (person("ana", Role::Approver), person("bob", Role::Runner));
        let carl = person("carl", Role::Approver);

        world.agents(|_| Does::IsAtWork(request_of(1)));
        let stops = async {
            let run = world.run_at_work().await;
            world
                .as_admin("run.stop", json!({ "run_id": run.id }))
                .await;
            run
        };
        let (_, run) = tokio::join!(world.call(&ana, "run.start", work()), stops);
        world.agents(|_| Does::Ends(turn_of(1)));

        let grant = json!({ "run_id": run.id, "cap": cap, "amount": amount });
        let preview = json!({ "run_id": run.id, "cap": cap, "text": amount });
        let resume = json!({ "run_id": run.id, "grant": { "cap": cap, "amount": amount } });
        for (caller, rule) in [(&bob, "role_denied"), (&ana, "no_self_approval")] {
            for (method, params) in [
                ("run.resume", &resume),
                ("run.grant", &grant),
                ("run.grant_preview", &preview),
            ] {
                let refused = world.call(caller, method, params.clone()).await;
                let refused = refused.unwrap_err();
                let who = format!("{method} of {cap} by {}", caller.actor_id);
                assert_eq!(refused.code, ErrorCode::Forbidden, "{who}");
                assert_eq!(refused.rule.as_deref(), Some(rule), "{who}");
            }
        }
        assert_eq!(world.run(&run).await.status, RunStatus::Stopped, "{cap}");

        let tried = world.call(&carl, "run.grant_preview", preview).await;
        assert_eq!(tried.unwrap()["written"]["kind"], "grants", "{cap}");
        if cap == "cost" {
            let resumed = world.call(&carl, "run.resume", resume).await.unwrap();
            assert_eq!(resumed["run"]["status"], "finished", "{resumed}");
        } else {
            let about = json!({ "run_id": run.id });
            let resumed = world.call(&bob, "run.resume", about).await.unwrap();
            assert_eq!(resumed["run"]["status"], "finished", "{resumed}");
        }
    }
}

/// What a test hears from the daemon, by where it heard it.
#[derive(Default)]
struct Heard(Vec<(String, String)>);

impl Heard {
    fn said(&mut self, by: &str, what: &impl ToString) {
        self.0.push((by.to_owned(), what.to_string()));
    }

    /// Each place that said an amount of dollars, with the first one it said and the words around.
    fn in_dollars(&self) -> BTreeMap<&str, String> {
        let around = |text: &str, at: usize| {
            let from = text[..at].char_indices().rev().nth(80);
            let upto = text[at..].char_indices().nth(40);
            let from = from.map_or(0, |(start, _)| start);
            let upto = upto.map_or(text.len(), |(end, _)| at + end);
            text[from..upto].to_owned()
        };
        let said = self.0.iter().filter_map(|(by, text)| {
            let mut signs = text.match_indices('$');
            let sign =
                signs.find(|(at, _)| text[at + 1..].starts_with(|it: char| it.is_ascii_digit()));
            let figure = AMOUNTS.iter().find_map(|it| text.find(it));
            Some((
                by.as_str(),
                around(text, sign.map(|(at, _)| at).or(figure)?),
            ))
        });
        said.collect()
    }
}

/// What a million tokens cost where [`in_dollars`](Heard::in_dollars) looks, what the first two
/// steps cost, the limit of the run and the organization's, as a figure with no sign has them.
/// Nothing else has these digits.
const AMOUNTS: [&str; 6] = ["1.2345", "2.469", "2.47", "1.7391", "1.74", "9.8765"];

/// The daemon answers, pushes and words no amount of dollars for people of an organization that
/// keeps prices to itself: over the socket and over HTTP, every method that only reads, the news a
/// subscriber hears, what a grant would do, each refusal, and what the side chat is told of the
/// run. The same places say it to people who may see prices, so each of them is really looked at.
/// Whoever may save the configuration and the policy still reads what is written in them.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/prices.rs`, `crates/engine/src/grants.rs`, `crates/engine/src/thread.rs`, `crates/engine/src/side_chat/brief.rs`, `crates/engine/src/past_usage.rs`, `crates/protocol/src/views.rs`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_may_not_see_prices_is_told_none() {
    let (shown, hidden) = (told(Prices::Shown).await, told(Prices::Hidden).await);
    let says = shown.in_dollars();
    for place in [
        "http run.get",
        "http run.list",
        "http run.thread",
        "http run.stats",
        "http workflow.usage",
        "http config.get",
        "http provider.prices",
        "http decision.get",
        "http decision.list",
        "http policy.status",
        "http the configuration of the project",
        "socket run.get",
        "socket run.thread",
        "socket decision.get",
        "news of runs",
        "news of decisions",
        "a grant that is too small",
        "a grant over the organization's limit",
        "what a grant would do",
        "what a small grant would do",
        "an answer that grants too little",
        "a grant",
        "a start in a project at its limit",
        "a resume in a project at its limit",
        "an item for a project at its limit",
        "an item for that project and for another one",
        "what was used to who saves its limit",
        "the side chat's brief",
    ] {
        assert!(says.contains_key(place), "{place} has no price: {says:#?}");
    }
    let leaks = hidden.in_dollars();
    let places: Vec<_> = leaks.keys().copied().collect();
    assert_eq!(places, WRITTEN_BY_ITS_READER, "{leaks:#?}");
}

/// Where whoever may save a document reads it.
const WRITTEN_BY_ITS_READER: [&str; 3] = [
    "the configuration of the project to who saves it",
    "the configuration to who saves it",
    "the policy to who saves it",
];

/// Everything a daemon tells about a run that stopped at its limit in dollars, to people who may
/// see prices or not.
async fn told(prices: Prices) -> Heard {
    let world = World::opens("{ cost_per_run: $1.7391 }", 1.2345).await;
    let mut policy = OrgPolicy {
        per_run: SpendLimit::only(Measure::Cost, usd("$9.8765").micros()),
        ..OrgPolicy::default()
    };
    if prices == Prices::Hidden {
        policy.metrics_groups_deny = vec!["economics".to_owned()];
    }
    world.has_policy(&policy).await;
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let keeps = Arc::clone(&prompts);
    world.agents(move |asked| {
        keeps.lock().unwrap().push(asked.prompt.to_owned());
        Does::Ends(turn_of(MILLION))
    });

    let token = |name: &str, role| {
        let params = TokenCreateParams {
            name: name.to_owned(),
            role,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        };
        world.disp.tokens().create(&params).unwrap().token
    };
    let (admin, viewer) = (token("ana", Role::Admin), token("vera", Role::Viewer));
    let anywhere = "127.0.0.1:0".parse().unwrap();
    let remote = RemoteServer::bind(anywhere, Arc::clone(&world.disp)).await;
    let remote = remote.unwrap();
    let address = remote.local_addr().to_string();
    let socket = world.root.path().join("d.sock");
    let daemon = LocalDaemon::bind(socket.clone(), Arc::clone(&world.disp)).await;
    let daemon = daemon.unwrap();
    let over_http = |token: String| {
        let address = address.clone();
        async move {
            let client = HttpClient::connect(&address, &token, "test", "0.1.0", Surface::Web);
            client.await.unwrap()
        }
    };
    let (admin, viewer) = (over_http(admin).await, over_http(viewer).await);
    let here = UnixSocketClient::connect(&socket, "test", "0.1.0", Surface::Cli);
    let here = here.await.unwrap();

    let mut heard = Heard::default();
    let mut news = here.subscribe_notifications();
    for topic in ["runs", "decisions"] {
        here.subscribe(topic, None).await.unwrap();
    }
    let start = json!({ "workflow": "work", "project": "shop" });
    let run: RunView = here.call("run.start", &start).await.unwrap();
    assert_eq!(run.status, RunStatus::Waiting);
    let decision = run.decisions.iter().find(|it| it.open).unwrap();
    for (kind, topic) in [("run_changed", "runs"), ("decisions_changed", "decisions")] {
        loop {
            let frame = tokio::time::timeout(PATIENCE, news.recv()).await;
            let frame = serde_json::to_value(frame.unwrap().unwrap()).unwrap();
            heard.said(&format!("news of {topic}"), &frame);
            if frame["params"]["kind"] == kind && frame.to_string().contains("limit_reached") {
                break;
            }
        }
    }

    let params = json!({
        "run_id": run.id, "decision_id": decision.id, "since_seq": 0, "limit": 1_000,
        "query": "work", "name": "work", "workflow": "work", "project": "shop",
    });
    for method in Method::ALL {
        let reads = !method.is_internal() && method.min_role() == Role::Viewer;
        // A schema is of no run.
        if !reads || *method == Method::DocumentShape {
            continue;
        }
        let answers = [
            (
                "http",
                viewer.call::<_, Value>(method.name(), &params).await,
            ),
            ("socket", here.call(method.name(), &params).await),
        ];
        for (over, answer) in answers {
            let said = answer.map(|answer| match (over, method) {
                ("socket", Method::ConfigGet) => String::new(),
                ("socket", Method::PolicyStatus) => less_its_policy(answer).to_string(),
                _ => answer.to_string(),
            });
            let said = said.unwrap_or_else(|refused| format!("{refused:?}"));
            heard.said(&format!("{over} {}", method.name()), &said);
        }
    }
    let merged = json!({ "project": "shop" });
    let of_the_project = json!({ "project": "shop", "scope": "project" });
    let read: Value = viewer.call("config.get", &of_the_project).await.unwrap();
    heard.said("http the configuration of the project", &read);
    for (place, method, params) in [
        (WRITTEN_BY_ITS_READER[0], "config.get", of_the_project),
        (WRITTEN_BY_ITS_READER[1], "config.get", merged),
        (WRITTEN_BY_ITS_READER[2], "policy.status", json!({})),
    ] {
        let read: Value = admin.call(method, &params).await.unwrap();
        heard.said(place, &read);
    }

    let about = |more: Value| {
        let mut params = json!({ "run_id": run.id });
        let fields = params.as_object_mut().unwrap();
        fields.extend(more.as_object().unwrap().clone());
        params
    };
    let in_words = |answer: Result<Value, ProtocolError>| match answer {
        Ok(told) => told.to_string(),
        Err(refused) => format!("{refused} {refused:?}"),
    };
    for (what, method, more) in [
        (
            "a grant that is too small",
            "run.grant",
            json!({ "cap": "cost", "amount": "0.01" }),
        ),
        (
            "a grant over the organization's limit",
            "run.grant",
            json!({ "cap": "cost", "amount": "50" }),
        ),
        (
            "what a grant would do",
            "run.grant_preview",
            json!({ "cap": "cost" }),
        ),
        (
            "what a small grant would do",
            "run.grant_preview",
            json!({ "cap": "cost", "text": "0.01" }),
        ),
        (
            "what a small grant would do",
            "decision.get",
            json!({ "decision_id": decision.id, "text": "0.01" }),
        ),
        (
            "an answer that grants too little",
            "decision.resolve",
            json!({ "decision_id": decision.id, "option": "grant", "text": "0.01" }),
        ),
    ] {
        let answer = in_words(admin.call(method, &about(more)).await);
        // Whoever wrote an amount knows it, so what they would grant is named with it.
        heard.said(what, &answer.replace("Grant the run $0.01 more", ""));
    }

    let asked = about(json!({ "question": "What did the marmot spend?" }));
    let _: Value = admin.call("side_chat.ask", &asked).await.unwrap();
    until("the side chat asking its agent", || {
        let prompts = prompts.lock().unwrap();
        prompts.iter().any(|prompt| prompt.contains("marmot"))
    })
    .await;
    for prompt in prompts.lock().unwrap().iter() {
        heard.said("the side chat's brief", prompt);
    }

    let grant = about(json!({ "cap": "cost", "amount": "1" }));
    heard.said("a grant", &in_words(admin.call("run.grant", &grant).await));
    let _: Value = admin.call("run.stop", &about(json!({}))).await.unwrap();
    policy.per_day = SpendLimit::only(Measure::Cost, usd("$1").micros());
    world.has_policy(&policy).await;
    for (what, method, params) in [
        ("a start in a project at its limit", "run.start", start),
        (
            "a resume in a project at its limit",
            "run.resume",
            about(json!({})),
        ),
    ] {
        let refused = admin.call::<_, Value>(method, &params).await;
        heard.said(what, &in_words(Err(refused.unwrap_err())));
    }
    let alone = item_for(&["shop"]);
    let refused = in_words(admin.call("ingestion.submit", &alone).await);
    heard.said("an item for a project at its limit", &refused);
    world.sends_items_by_their_labels();
    let both = item_for(&["shop", "bakery"]);
    let taken: Value = admin.call("ingestion.submit", &both).await.unwrap();
    assert_eq!(taken["refused"][0]["project"], "shop", "{taken}");
    assert_eq!(taken["runs"][0]["started"], true, "{taken}");
    heard.said("an item for that project and for another one", &taken);
    let status: Value = admin.call("policy.status", &json!({})).await.unwrap();
    assert_eq!(status["today"]["project"], "shop");
    heard.said(
        "what was used to who saves its limit",
        &less_its_policy(status),
    );
    daemon.stop().await;
    remote.stop().await;
    heard
}

/// An item of a tracker with a label for each project that has work to do for it.
fn item_for(projects: &[&str]) -> Value {
    json!({ "envelope": {
        "source": "tracker", "external_id": "acme/app#7", "fingerprint": "tracker:acme/app#7",
        "idempotency_key": projects.join("+"),
        "target": { "project_id": projects[0], "workflow": "work" },
        "trigger_actor": { "external_account_id": "ana-t" },
        "content_trust": "internal",
        "payload": { "title": "The cart is empty", "body_markdown": "", "labels": projects },
    } })
}

/// The answer of `policy.status` without the document that whoever may save it reads.
fn less_its_policy(mut status: Value) -> Value {
    (status["policy"], status["bundle"]) = (Value::Null, Value::Null);
    status
}

/// Keeps every address it is asked at, and has no list.
#[derive(Default)]
struct Asks(Mutex<Vec<String>>);

impl ListClient for Asks {
    fn public_url(&self) -> &str {
        "https://public.example/prices.json"
    }

    fn ask<'a>(
        &'a self,
        address: &'a str,
        _known: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Answer<Vec<u8>>, NoList>> {
        self.0.lock().unwrap().push(address.to_owned());
        Box::pin(async { Err(NoList::Refused(503)) })
    }
}

impl Asks {
    async fn is_asked_at(&self, address: &str) {
        until("the daemon asking for its prices", || {
            self.0.lock().unwrap().iter().any(|it| it == address)
        })
        .await;
    }
}

/// The daemon asks for its prices as soon as it works, asks at the address a person writes once
/// they write it, without a run to price, and leaves nothing that asks once it stops.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/maintenance.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_daemon_asks_for_its_prices_where_a_person_says() {
    const THEIRS: &str = "https://prices.example/list.json";

    let world = World::opens("{}", 1.0).await;
    let lists = Arc::new(Asks::default());
    let cfg = DaemonRuntimeConfig {
        price_lists: Some(Arc::clone(&lists) as Arc<dyn ListClient>),
        env_backend_pref: Some("inmemory".to_owned()),
        ..DaemonRuntimeConfig::default()
    };
    configure_dispatcher(world.disp.engine(), &world.disp, &cfg).unwrap();
    let workers = world.disp.spawn_background_workers(
        WebhookWorkerConfig::default(),
        &DaemonCaBundle::default(),
        PATIENCE,
    );
    let workers = workers.unwrap();
    lists.is_asked_at(lists.public_url()).await;

    let config = json!({
        "scope": "person",
        "source": format!("version: 1\nprices: {{ source: {THEIRS} }}\n"),
        "expected": { "kind": "absent" },
    });
    world.as_admin("config.save", config).await;
    lists.is_asked_at(THEIRS).await;

    world.disp.request_shutdown();
    for worker in workers {
        let ended = tokio::time::timeout(PATIENCE, worker).await;
        ended.unwrap().unwrap();
    }
}
