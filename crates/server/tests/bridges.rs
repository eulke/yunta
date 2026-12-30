//! What the server does for any bridge, seen from two that nobody wrote: `tracker` and `chat`. It
//! keeps how each describes itself and whose accounts are whose, lets it act for a person, takes no
//! work of another bridge from it and keeps its place among what happens. Where an item goes is in
//! `work_item_destinations.rs`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::event::{ActorKind, EventBody, Surface};
use yunta_domain::id::{RunId, Timestamp};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Role;
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;

/// A run of it has a decision to note and to answer until somebody does.
const SHIP: &str = "version: 1
description: Waits for a person
nodes:
  approve:
    kind: gate
    ask: always
    options: [{id: go, label: Approve}]
";

/// A server with the project `default` and its workflow `ship`.
struct Server {
    tmp: TempDir,
    dispatcher: Dispatcher,
}

fn opens(tmp: &TempDir) -> Dispatcher {
    let data = tmp.path().join("data");
    let engine = Engine::open(
        tmp.path().join("app"),
        tmp.path().join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    );
    let engine = Arc::new(engine.unwrap());
    Dispatcher::new(engine, data.join("daemon.sock"), "admin".into()).unwrap()
}

fn makes_a_repo(root: &Path) {
    std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
    std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(root.join(".yunta/workflows/ship.yaml"), SHIP).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.test"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-m", "init"],
    ] {
        let git = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output();
        assert!(git.unwrap().status.success(), "git {args:?}");
    }
}

impl Server {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("person")).unwrap();
        makes_a_repo(&tmp.path().join("app"));
        let dispatcher = opens(&tmp);
        Self { tmp, dispatcher }
    }

    /// The same server after it stopped and started.
    fn again(self) -> Self {
        let Self { tmp, dispatcher } = self;
        drop(dispatcher);
        let dispatcher = opens(&tmp);
        Self { tmp, dispatcher }
    }

    async fn call(
        &self,
        auth: &AuthContext,
        method: &str,
        params: Value,
    ) -> Result<Value, ProtocolError> {
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let answer = self
            .dispatcher
            .handle_with_auth(request, Surface::Web, auth)
            .await;
        match answer.error {
            Some(error) => Err(error.data),
            None => Ok(answer.result.unwrap()),
        }
    }

    async fn admin(&self, method: &str, params: Value) -> Value {
        let admin = person("admin", Role::Admin);
        self.call(&admin, method, params).await.unwrap()
    }

    /// The error `auth` gets, and the rule behind it.
    async fn refuses(
        &self,
        auth: &AuthContext,
        method: &str,
        params: Value,
    ) -> (ProtocolError, String) {
        let refused = self.call(auth, method, params).await.unwrap_err();
        let rule = refused.rule.as_deref().unwrap_or_default().to_owned();
        (refused, rule)
    }

    async fn links(&self, bridge: &str, account: &str, subject: &str) {
        self.admin("identity.link", link(bridge, account, subject))
            .await;
    }

    async fn trusts_linked_accounts(&self) {
        let policy = json!({ "trusted_identity_mapping": true, "no_self_approval": true });
        self.admin("policy.save", json!({ "policy": policy })).await;
    }

    /// With the team `web`, whose `members` may start work in the project.
    async fn has_a_team(&self, members: &[&str], automations: Value) {
        let members = members
            .iter()
            .map(|subject| json!({ "subject": subject, "project": "default", "access": "run" }));
        let team = json!({
            "id": "web", "name": "Web", "projects": ["default"],
            "members": members.collect::<Vec<_>>(), "automations": automations,
        });
        self.admin("workspace.save", json!({ "workspace": team }))
            .await;
    }

    /// A new run that waits for a person, started by `auth`.
    async fn starts_a_run(&self, auth: &AuthContext) -> Value {
        let started = self.call(auth, "run.start", json!({ "workflow": "ship" }));
        started.await.unwrap()
    }

    /// A new run for the item that `tracker` calls `reference`, which nobody in particular brought.
    async fn brings(&self, tracker: &AuthContext, reference: &str) -> Value {
        let item = item_of("tracker", reference);
        let brought = self.call(tracker, "ingestion.submit", json!({ "envelope": item }));
        let run = json!({ "run_id": brought.await.unwrap()["runs"][0]["run_id"] });
        self.call(tracker, "run.get", run).await.unwrap()
    }

    fn log_of(&self, run: &Value) -> Vec<yunta_domain::event::Event> {
        let run = RunId::parse(run["id"].as_str().unwrap()).unwrap();
        self.dispatcher.engine().events_for_run(&run).unwrap()
    }
}

fn person(id: &str, role: Role) -> AuthContext {
    AuthContext::remote_principal(id.into(), role, None)
}

fn bridge(name: &str) -> AuthContext {
    person(name, Role::BridgeRelay)
}

fn link(bridge: &str, account: &str, subject: &str) -> Value {
    json!({ "bridge": bridge, "account": account, "subject": subject })
}

/// An item of `source` that nobody in particular brought, with `reference` as its name.
fn item_of(source: &str, reference: &str) -> Value {
    json!({
        "source": source,
        "external_id": "PAY-42",
        "fingerprint": reference,
        "idempotency_key": reference,
        "target": { "project_id": "default", "workflow": "ship" },
        "payload": { "title": "The cart is empty" },
    })
}

/// `params` for whoever has `account` in the tool, after the event `delivery` there.
fn for_account(account: &str, delivery: &str, mut params: Value) -> Value {
    params["on_behalf_of"] = json!({ "account": account, "delivery": delivery });
    params
}

/// The question that `run` waits with.
fn open_decision(run: &Value) -> Value {
    let decisions = run["decisions"].as_array().unwrap();
    let open = decisions.iter().find(|decision| decision["open"] == true);
    open.unwrap()["id"].clone()
}

/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/domain/src/bridges.rs`
#[tokio::test]
async fn a_bridge_describes_itself_under_the_name_of_its_token() {
    let server = Server::new();
    let nobody = json!({ "items": [] });
    assert_eq!(server.admin("bridge.list", json!({})).await, nobody);

    let tracker = json!({
        "title": "Acme Tracker",
        "version": "1.4.0",
        "facts": { "team": { "title": "Team", "example": "checkout" } },
        "account": { "title": "Badge", "example": "A-420" },
    });
    let chat = json!({ "title": "Acme Chat", "version": "0.1.0" });
    let named = |name: &str, description: &Value| {
        let mut known = description.clone();
        known["name"] = json!(name);
        known
    };
    for (name, description) in [("tracker", &tracker), ("chat", &chat)] {
        let registered = server
            .call(&bridge(name), "bridge.register", description.clone())
            .await;
        assert_eq!(registered.unwrap(), named(name, description));
    }

    // Whatever it says of its name, it describes the holder of its token.
    let newer = json!({ "title": "Acme Tracker", "version": "1.5.0" });
    let as_chat = named("chat", &newer);
    let registered = server
        .call(&bridge("tracker"), "bridge.register", as_chat)
        .await;
    assert_eq!(registered.unwrap(), named("tracker", &newer));

    let server = server.again();
    let viewer = person("ana", Role::Viewer);
    let known = server.call(&viewer, "bridge.list", json!({})).await;
    let both = json!({ "items": [named("chat", &chat), named("tracker", &newer)] });
    assert_eq!(known.unwrap(), both);

    let admin = person("admin", Role::Admin);
    let (_, rule) = server.refuses(&admin, "bridge.register", chat).await;
    assert_eq!(rule, "bridge_only");
    let forget = json!({ "name": "tracker" });
    let by_itself = server
        .refuses(&bridge("tracker"), "bridge.forget", forget.clone())
        .await;
    assert_eq!(by_itself.0.code, ErrorCode::Forbidden);
    server.admin("bridge.forget", forget.clone()).await;
    let (gone, _) = server.refuses(&admin, "bridge.forget", forget).await;
    assert_eq!(gone.code, ErrorCode::NotFound);
    let left = server.admin("bridge.list", json!({})).await;
    assert_eq!(left["items"].as_array().unwrap().len(), 1);
}

/// The name of a token is what a bridge goes by, in its references, its accounts and the rules.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/domain/src/id.rs`
#[tokio::test]
async fn a_token_of_a_bridge_has_a_name_that_a_bridge_can_have() {
    let server = Server::new();
    let token = |name: &str, role: &str| json!({ "name": name, "role": role });
    let admin = person("admin", Role::Admin);
    for name in ["Acme Tracker", "acme:tracker", "workspace", ""] {
        let asked = token(name, "bridge_relay");
        let (refused, rule) = server.refuses(&admin, "token.create", asked).await;
        assert_eq!(refused.code, ErrorCode::Invalid, "{name}");
        assert_eq!(rule, "bridge_name", "{name}: {}", refused.problem);
    }
    server
        .admin("token.create", token("acme-tracker", "bridge_relay"))
        .await;
    server
        .admin("token.create", token("Laptop of Ana", "runner"))
        .await;
}

/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/store/src/server_state.rs`,
/// `crates/store/src/postgres/server_state.rs`
#[tokio::test]
async fn an_account_of_a_tool_is_of_one_person() {
    let server = Server::new();
    let admin = person("admin", Role::Admin);
    let of_ana = link("tracker", "A-420", "ana@acme.test");
    for _ in 0..2 {
        let linked = server.admin("identity.link", of_ana.clone()).await;
        assert_eq!(linked, of_ana, "a link that is there already is no news");
    }
    let of_bob = link("tracker", "A-420", "bob@acme.test");
    let (taken, rule) = server
        .refuses(&admin, "identity.link", of_bob.clone())
        .await;
    assert_eq!(
        (taken.code, rule.as_str()),
        (ErrorCode::Conflict, "account_linked")
    );
    assert_eq!(*taken.data, of_ana, "whoever links it reads whose it is");
    let of_a_group = link("tracker", "A-430", "group:web");
    let (refused, _) = server.refuses(&admin, "identity.link", of_a_group).await;
    assert_eq!(refused.code, ErrorCode::Invalid);

    // The same text in another tool is another account.
    server.links("chat", "A-420", "bob@acme.test").await;
    let of_bob_in_chat = link("chat", "A-420", "bob@acme.test");
    for (sought, found) in [
        (json!({}), json!([of_bob_in_chat, of_ana])),
        (json!({ "bridge": "tracker" }), json!([of_ana])),
        (
            json!({ "subject": "bob@acme.test" }),
            json!([of_bob_in_chat]),
        ),
        (
            json!({ "bridge": "chat", "subject": "ana@acme.test" }),
            json!([]),
        ),
    ] {
        let listed = server.admin("identity.list", sought.clone()).await;
        assert_eq!(listed["items"], found, "{sought}");
    }

    let account = json!({ "bridge": "tracker", "account": "A-420" });
    server.admin("identity.unlink", account.clone()).await;
    let (gone, _) = server.refuses(&admin, "identity.unlink", account).await;
    assert_eq!(gone.code, ErrorCode::NotFound);
    let run = server.starts_a_run(&admin).await;
    let stops = json!({ "run_id": run["id"] });
    let stops = for_account("A-420", "event-1", stops);
    let (_, rule) = server
        .refuses(&bridge("tracker"), "run.stop", stops.clone())
        .await;
    assert_eq!(rule, "account_not_linked");
    server.admin("identity.link", of_bob).await;
    let stopped = server.call(&bridge("tracker"), "run.stop", stops).await;
    stopped.unwrap();
}

/// A bridge finds its own things by the text it gives them, so nobody else can write one that looks
/// like it.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/server/src/dispatch/ingestion.rs`,
/// `crates/server/src/dispatch/work.rs`
#[tokio::test]
async fn a_bridge_brings_only_its_own_work() {
    let server = Server::new();
    let brings = |source: &str, reference: &str| json!({ "envelope": item_of(source, reference) });
    let tracker = bridge("tracker");
    for (source, reference, why) in [
        ("chat", "chat:PAY-42", "bridge_source"),
        ("chat", "tracker:PAY-42", "bridge_source"),
        ("tracker", "chat:PAY-42", "bridge_reference"),
        ("tracker", "trackers:PAY-42", "bridge_reference"),
        ("tracker", "PAY-42", "bridge_reference"),
    ] {
        let (refused, rule) = server
            .refuses(&tracker, "ingestion.submit", brings(source, reference))
            .await;
        assert_eq!(refused.code, ErrorCode::Forbidden, "{source} {reference}");
        assert_eq!(rule, why, "{source} {reference}");
    }
    let own = brings("tracker", "tracker:PAY-42");
    let own = server.call(&tracker, "ingestion.submit", own).await;
    assert_eq!(own.unwrap()["runs"][0]["started"], true);

    server.has_a_team(&["ana"], json!([])).await;
    server.links("tracker", "A-420", "ana").await;
    let asks = |reference: &str| {
        json!({
            "workflow": "ship", "request": "Fix the cart", "idempotency_key": reference,
            "external_ref": reference,
        })
    };
    let ana = person("ana", Role::Runner);
    for (auth, asked) in [
        (
            &tracker,
            for_account("A-420", "event-1", asks("chat:PAY-42")),
        ),
        (&ana, asks("tracker:PAY-42")),
    ] {
        let (refused, rule) = server.refuses(auth, "work.submit", asked).await;
        assert_eq!(refused.code, ErrorCode::Forbidden);
        assert_eq!(rule, "bridge_reference");
    }
    let own = for_account("A-420", "event-1", asks("tracker:PAY-42"));
    let own = server.call(&tracker, "work.submit", own).await.unwrap();
    assert_eq!(own["external_ref"], "tracker:PAY-42");
}

/// A bridge that starts for the first time has nothing to say about what happened before it. Then
/// it misses nothing, also when it stops before its first event. A person who reads the events sees
/// them from the first one.
///
/// Reached by: `crates/server/src/outbox.rs`, `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn each_reader_keeps_a_place_of_its_own_among_what_happens() {
    let server = Server::new();
    let admin = person("admin", Role::Admin);
    let (tracker, chat) = (bridge("tracker"), bridge("chat"));
    let of_a_project = |name: &str| {
        AuthContext::remote_principal(name.into(), Role::BridgeRelay, Some("default".into()))
    };
    let reads = async |server: &Server, auth: &AuthContext| {
        let page = server.call(auth, "events.since", json!({ "reader": "mine" }));
        let page = page.await.unwrap();
        let events = page["events"].as_array().unwrap().iter();
        let mut runs: Vec<String> = events
            .map(|event| event["run_id"].as_str().unwrap().to_owned())
            .collect();
        runs.dedup();
        (runs, page["next_cursor"].clone())
    };
    let starts = async |server: &Server| {
        let run = server.starts_a_run(&admin).await;
        run["id"].as_str().unwrap().to_owned()
    };

    let first = starts(&server).await;
    assert_eq!(reads(&server, &tracker).await.0, [""; 0]);
    assert_eq!(reads(&server, &admin).await.0, [first.as_str()]);

    let server = server.again();
    let second = starts(&server).await;
    let (heard, last) = reads(&server, &tracker).await;
    assert_eq!(heard, [second.as_str()], "its place is from its first call");
    assert_eq!(reads(&server, &chat).await.0, [""; 0]);
    let same_name_elsewhere = of_a_project("tracker");
    assert_eq!(reads(&server, &same_name_elsewhere).await.0, [""; 0]);

    let heard = json!({ "reader": "mine", "cursor": last });
    server.call(&tracker, "events.ack", heard).await.unwrap();
    assert_eq!(reads(&server, &tracker).await.0, [""; 0]);
    let third = starts(&server).await;
    for bridge in [&tracker, &chat, &same_name_elsewhere] {
        assert_eq!(reads(&server, bridge).await.0, [third.as_str()]);
    }
    assert_eq!(
        reads(&server, &admin).await.0,
        [first, second, third],
        "no bridge moves the place of a person"
    );
}

/// What an earlier shape of the rules left in the store holds for nothing, and does not keep the
/// team from being opened and written again.
///
/// Reached by: `crates/server/src/dispatch/workspaces.rs`
#[tokio::test]
async fn a_rule_the_server_cannot_read_does_not_close_the_team() {
    let server = Server::new();
    let rule = json!({
        "id": "bugs", "source": "tracker", "pattern": "*", "project": "default", "workflow": "ship",
        "enabled": true, "conditions": { "labels": ["bug"] },
    });
    server.has_a_team(&["ana"], json!([rule])).await;

    let store = server.dispatcher.engine().store_arc();
    let (revision, saved) = store.workspace_head("catalog").unwrap().unwrap();
    let mut saved: Value = serde_json::from_str(&saved).unwrap();
    let team = &mut saved["items"][0];
    team["channels"] = json!([{ "bridge": "chat", "id": "C1", "project": "default" }]);
    team["members"][0]["accounts"] = json!([{ "bridge": "chat", "id": "U1" }]);
    let unreadable = json!({ "id": "old", "pattern": "*", "conditions": { "room": "C1" } });
    team["automations"].as_array_mut().unwrap().push(unreadable);
    saved["revision"] = json!(revision + 1);
    let written = store.append_workspace_event("catalog", revision + 1, &saved.to_string());
    assert!(written.unwrap());
    drop(store);

    let server = server.again();
    let listed = server.admin("workspace.list", json!({})).await;
    assert_eq!(listed["items"][0]["automations"], json!([rule]));
    let mut team = listed["items"][0].clone();
    let bob = json!({ "subject": "bob", "project": "default", "access": "run" });
    team["members"].as_array_mut().unwrap().push(bob);
    let saved = server.admin("workspace.save", json!({ "workspace": team }));
    assert_eq!(saved.await["automations"], json!([rule]));
    let listed = server.admin("workspace.list", json!({})).await;
    assert_eq!(listed["items"][0]["members"].as_array().unwrap().len(), 2);
}

/// Only a bridge speaks for somebody else, and only with the accounts of its own tool. A delivery
/// that is refused is not used up, and the same name of a delivery is another one in each bridge.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_bridge_speaks_for_the_people_of_its_tool_and_each_delivery_counts_once() {
    let server = Server::new();
    server.trusts_linked_accounts().await;
    server.links("tracker", "B-7", "bob").await;
    server.links("chat", "bob", "bob").await;
    let alice = person("alice", Role::Approver);
    let (tracker, chat) = (bridge("tracker"), bridge("chat"));
    let run = server.starts_a_run(&alice).await;
    let decision = open_decision(&run);
    let note = |text: &str| {
        let part = json!({ "kind": "plan" });
        json!({ "run_id": run["id"], "decision_id": decision, "part": part, "text": text })
    };
    let approval = json!({ "run_id": run["id"], "decision_id": decision, "option": "go" });

    // Alice started the run, so her approval in the name of somebody else would be her own.
    let forged = for_account("B-7", "event-1", approval.clone());
    let (forged, rule) = server.refuses(&alice, "decision.resolve", forged).await;
    assert_eq!(forged.code, ErrorCode::Forbidden);
    assert_eq!(rule, "on_behalf_of_bridge_only");

    // Nobody is linked to the account in this bridge, also when it is somebody's in another one.
    for account in ["A-100", "bob"] {
        let unknown = for_account(account, "event-42", note("from a stranger"));
        let (unknown, rule) = server.refuses(&tracker, "decision.note", unknown).await;
        assert_eq!(unknown.code, ErrorCode::Forbidden);
        assert_eq!(rule, "account_not_linked");
        let whose = json!({ "bridge": "tracker", "account": account });
        assert_eq!(*unknown.data, whose);
    }
    let mut from_no_event = note("from no event");
    from_no_event["on_behalf_of"] = json!({ "account": "B-7" });
    let for_nobody = for_account("B-7", "event-42", json!({}));
    for (method, params, why) in [
        (
            "decision.note",
            note("from nobody"),
            "on_behalf_of_required",
        ),
        ("decision.note", from_no_event, "delivery_required"),
        ("workspace.enabled", for_nobody, "on_behalf_of_unused"),
    ] {
        let (_, rule) = server.refuses(&tracker, method, params).await;
        assert_eq!(rule, why, "{method}");
    }

    // None of them used the delivery up.
    let noted = for_account("B-7", "event-42", note("from the tracker"));
    let answer = server.call(&tracker, "decision.note", noted.clone()).await;
    assert_eq!(answer.unwrap()["notes"].as_array().unwrap().len(), 1);
    let (again, rule) = server.refuses(&tracker, "decision.note", noted).await;
    assert_eq!(again.code, ErrorCode::Conflict);
    assert_eq!(rule, "delivery_seen");
    let approved = for_account("bob", "event-42", approval);
    let approved = server.call(&chat, "decision.resolve", approved).await;
    approved.unwrap();

    // The log says who the person is, and which bridge brought what they said.
    let log = server.log_of(&run);
    let said = |wanted: fn(&EventBody) -> bool| {
        let event = log.iter().find(|event| wanted(&event.body)).unwrap();
        (event.actor.id.as_str(), event.actor.relayed_by.as_deref())
    };
    assert_eq!(
        said(|body| matches!(body, EventBody::DecisionNoted { .. })),
        ("bob", Some("tracker"))
    );
    assert_eq!(
        said(|body| matches!(body, EventBody::DecisionResolved { .. })),
        ("bob", Some("chat"))
    );
}

/// Whoever can link accounts could link their own to somebody who approves. So an account is enough
/// for what its person may do, and only the policy the organization signs lets it approve.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_linked_account_approves_only_with_the_word_of_the_organization() {
    let server = Server::new();
    server.links("tracker", "B-7", "bob").await;
    let tracker = bridge("tracker");
    let run = server.starts_a_run(&person("alice", Role::Runner)).await;
    let approval = json!({
        "run_id": run["id"], "decision_id": open_decision(&run), "option": "go",
    });
    let approval = for_account("B-7", "event-1", approval);
    let (refused, rule) = server
        .refuses(&tracker, "decision.resolve", approval.clone())
        .await;
    assert_eq!(refused.code, ErrorCode::Forbidden);
    assert_eq!(rule, "trusted_identity_mapping");

    server.trusts_linked_accounts().await;
    let approved = server.call(&tracker, "decision.resolve", approval).await;
    approved.unwrap();
}

/// A bridge claims a delivery before it tells a person that their command is refused. The server
/// grants it once, to a bridge, for a person it knows, and runs no command from it afterwards, also
/// once it starts again.
///
/// Reached by: `crates/bridge/src/refusal.rs`
#[tokio::test]
async fn a_delivery_is_claimed_once_for_a_person_the_server_knows() {
    let server = Server::new();
    server.trusts_linked_accounts().await;
    server.links("tracker", "B-7", "bob").await;
    let ana = person("ana", Role::Approver);
    let tracker = bridge("tracker");
    let claim = |account: &str| for_account(account, "delivery-1", json!({}));
    let run = server.starts_a_run(&ana).await;
    let answer = json!({
        "run_id": run["id"], "decision_id": open_decision(&run), "option": "go",
    });
    let answer = for_account("B-7", "delivery-1", answer);

    for (auth, params, why) in [
        (&ana, claim("B-7"), "on_behalf_of_bridge_only"),
        (&ana, json!({}), "on_behalf_of_required"),
        (&tracker, claim("A-100"), "account_not_linked"),
    ] {
        let (_, rule) = server.refuses(auth, "delivery.claim", params).await;
        assert_eq!(rule, why);
    }
    let claimed = server.call(&tracker, "delivery.claim", claim("B-7")).await;
    assert_eq!(claimed.unwrap()["ok"], true, "none of them used it up");
    let logged = server.log_of(&run).len();

    let seen_by = async |server: &Server| {
        for (method, params) in [
            ("delivery.claim", claim("B-7")),
            ("decision.resolve", answer.clone()),
        ] {
            let (_, rule) = server.refuses(&tracker, method, params).await;
            assert_eq!(rule, "delivery_seen", "{method}");
        }
    };
    seen_by(&server).await;
    let server = server.again();
    seen_by(&server).await;
    assert_eq!(server.log_of(&run).len(), logged, "no command ran from it");
}

/// What is asked and the delivery that brings it are written together. An order that comes again
/// hears that it was applied, whatever became of its run, and one that is refused can come again.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`,
/// `crates/store/src/sqlite.rs`, `crates/store/src/postgres/mod.rs`
#[tokio::test]
async fn an_order_and_its_delivery_are_written_together() {
    let server = Server::new();
    server.trusts_linked_accounts().await;
    server.links("tracker", "B-7", "bob").await;
    let tracker = bridge("tracker");
    let ana = person("ana", Role::Approver);
    let runs = [
        server.starts_a_run(&ana).await,
        server.starts_a_run(&ana).await,
        server.starts_a_run(&ana).await,
    ];
    let on =
        |run: &Value, delivery: &str| for_account("B-7", delivery, json!({ "run_id": run["id"] }));
    for (method, delivery) in [
        ("run.stop", "stops"),
        ("run.resume", "goes on"),
        ("run.close", "closes"),
    ] {
        let order = on(&runs[0], delivery);
        let applied = server.call(&tracker, method, order.clone()).await;
        applied.unwrap();
        let (again, rule) = server.refuses(&tracker, method, order).await;
        assert_eq!(again.code, ErrorCode::Conflict, "{method}");
        assert_eq!(rule, "delivery_seen", "{method}");
    }

    let (_, rule) = server
        .refuses(&tracker, "run.stop", on(&runs[0], "too late"))
        .await;
    assert_eq!(rule, "run_already_final");
    let elsewhere = server.call(&tracker, "run.stop", on(&runs[1], "too late"));
    elsewhere.await.unwrap();

    let answers = |option: &str, delivery: &str| {
        let mut answer = on(&runs[2], delivery);
        answer["decision_id"] = open_decision(&runs[2]);
        answer["option"] = json!(option);
        answer
    };
    let unknown = answers("no such option", "answer-1");
    server.refuses(&tracker, "decision.resolve", unknown).await;
    // A person who presses twice sends two events of the tool that say the same.
    for delivery in ["answer-1", "answer-2"] {
        let answered = server.call(&tracker, "decision.resolve", answers("go", delivery));
        answered.await.unwrap();
        let claimed = for_account("B-7", delivery, json!({}));
        let (_, rule) = server.refuses(&tracker, "delivery.claim", claimed).await;
        assert_eq!(rule, "delivery_seen", "{delivery}");
    }
    let resolved = |log: &[yunta_domain::event::Event]| {
        let answers = log
            .iter()
            .filter(|event| matches!(event.body, EventBody::DecisionResolved { .. }));
        answers.count()
    };
    assert_eq!(resolved(&server.log_of(&runs[2])), 1);
}

/// A monitor that nobody watches ends or goes on with what it started, and with nothing of anybody
/// else. More tokens are an approval, which only a person gives.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/protocol/src/bridges.rs`
#[tokio::test]
async fn a_bridge_by_itself_ends_only_the_runs_its_references_name() {
    let server = Server::new();
    let (tracker, chat) = (bridge("tracker"), bridge("chat"));
    let own = server.brings(&tracker, "tracker:PAY-42").await;
    let of_ana = server.starts_a_run(&person("ana", Role::Runner)).await;
    let orders = ["run.stop", "run.resume", "run.close"];
    for (auth, run) in [(&tracker, &of_ana), (&chat, &own)] {
        for method in orders {
            let on = json!({ "run_id": run["id"] });
            let (refused, rule) = server.refuses(auth, method, on).await;
            assert_eq!(refused.code, ErrorCode::Forbidden, "{method}");
            assert_eq!(rule, "bridge_run", "{method}");
        }
    }

    let tokens = json!({ "run_id": own["id"], "cap": "tokens", "amount": "1000" });
    let more = json!({ "cap": "tokens", "amount": "1000" });
    let resumes_with_more = json!({ "run_id": own["id"], "grant": more });
    for (method, params) in [("run.grant", tokens), ("run.resume", resumes_with_more)] {
        let (_, rule) = server.refuses(&tracker, method, params).await;
        assert_eq!(rule, "on_behalf_of_required", "{method}");
    }

    for method in orders {
        let done = server.call(&tracker, method, json!({ "run_id": own["id"] }));
        done.await.unwrap();
    }
    let log = server.log_of(&own);
    let by = &log.last().unwrap().actor;
    assert!(matches!(log.last().unwrap().body, EventBody::RunClosed));
    assert_eq!(
        (by.kind, by.id.as_str(), by.relayed_by.as_deref()),
        (ActorKind::Bridge, "tracker", None),
        "the log says that no person did it"
    );
}

/// A tool gives the name of a thing after the run is there, such as the thread of the message that
/// tells of it. From then on the run is found by that name, and it is one of the bridge's.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`,
/// `crates/store/src/sqlite.rs`, `crates/store/src/postgres/mod.rs`
#[tokio::test]
async fn a_bridge_ties_a_run_to_a_thing_of_its_tool() {
    let server = Server::new();
    server.links("tracker", "B-7", "bob").await;
    let (tracker, ana) = (bridge("tracker"), person("ana", Role::Runner));
    let run = server.starts_a_run(&ana).await;
    let to = |external_ref: &str| json!({ "run_id": run["id"], "external_ref": external_ref });
    for (auth, params) in [
        (&ana, to("tracker:PAY-42")),
        (&tracker, to("chat:PAY-42")),
        (&tracker, for_account("B-7", "event-1", to("chat:PAY-42"))),
    ] {
        let (refused, rule) = server.refuses(auth, "run.link", params).await;
        assert_eq!(refused.code, ErrorCode::Forbidden);
        assert_eq!(rule, "bridge_reference");
    }

    // Each would be kept and never found, or found by something else that reads the same.
    let unclear = ["", " ", " PAY-42", "PAY-42 ", "PAY\n42", "PAY\t42"];
    for unclear in unclear.map(|thing| format!("tracker:{thing}")) {
        let (refused, rule) = server.refuses(&tracker, "run.link", to(&unclear)).await;
        assert_eq!(refused.code, ErrorCode::Invalid, "{unclear:?}");
        assert_eq!(rule, "bridge_reference", "{unclear:?}");
        let item = json!({ "envelope": item_of("tracker", &unclear) });
        let (_, rule) = server.refuses(&tracker, "ingestion.submit", item).await;
        assert_eq!(rule, "bridge_reference", "{unclear:?}");
    }

    let first = json!(["tracker:PAY-42"]);
    for _ in 0..2 {
        let tied = server.call(&tracker, "run.link", to("tracker:PAY-42"));
        assert_eq!(tied.await.unwrap()["external_refs"], first);
    }
    let for_bob = for_account("B-7", "event-1", to("tracker:PAY-43"));
    let tied = server.call(&tracker, "run.link", for_bob).await.unwrap();
    assert_eq!(
        tied["external_refs"],
        json!(["tracker:PAY-42", "tracker:PAY-43"])
    );
    let links = |log: &[yunta_domain::event::Event]| {
        let links = log
            .iter()
            .filter(|event| matches!(event.body, EventBody::RunLinked { .. }));
        links.count()
    };
    assert_eq!(links(&server.log_of(&run)), 2, "a name it has is no news");

    let server = server.again();
    let named = |external_ref: &str| json!({ "external_refs": [external_ref], "all": true });
    for external_ref in ["tracker:PAY-42", "tracker:PAY-43"] {
        let found = server.call(&tracker, "run.list", named(external_ref));
        let found = found.await.unwrap();
        assert_eq!(found["items"].as_array().unwrap().len(), 1);
        assert_eq!(found["items"][0]["id"], run["id"], "{external_ref}");
    }

    let closes = server.call(&tracker, "run.close", json!({ "run_id": run["id"] }));
    closes.await.unwrap();
    let same = server.call(&tracker, "run.link", to("tracker:PAY-42"));
    same.await.unwrap();
    let (_, rule) = server
        .refuses(&tracker, "run.link", to("tracker:PAY-44"))
        .await;
    assert_eq!(rule, "run_already_final");
}

/// Whoever takes the name of a bridge later would speak for the people of the one before it.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/store/src/sqlite.rs`,
/// `crates/store/src/postgres/server_state.rs`
#[tokio::test]
async fn a_bridge_that_is_forgotten_leaves_its_accounts_to_nobody() {
    let server = Server::new();
    let tracker = bridge("tracker");
    for bridge in ["tracker", "chat"] {
        server.links(bridge, "B-7", "bob").await;
    }
    let described = json!({ "title": "Acme Tracker", "version": "1.4.0" });
    let registered = server.call(&tracker, "bridge.register", described);
    registered.await.unwrap();
    let run = server.starts_a_run(&person("bob", Role::Runner)).await;
    server
        .admin("bridge.forget", json!({ "name": "tracker" }))
        .await;

    let left = server.admin("identity.list", json!({})).await;
    assert_eq!(left["items"], json!([link("chat", "B-7", "bob")]));
    let stops = for_account("B-7", "event-1", json!({ "run_id": run["id"] }));
    let (_, rule) = server.refuses(&tracker, "run.stop", stops).await;
    assert_eq!(rule, "account_not_linked");

    // One that never described itself is known by its accounts alone.
    let forget = json!({ "name": "chat" });
    server.admin("bridge.forget", forget.clone()).await;
    let left = server.admin("identity.list", json!({})).await;
    assert_eq!(left["items"], json!([]));
    let admin = person("admin", Role::Admin);
    let (gone, _) = server.refuses(&admin, "bridge.forget", forget).await;
    assert_eq!(gone.code, ErrorCode::NotFound);
}

/// Whoever takes the name of a bridge later would have what the teams gave to the one before it.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/domain/src/organizations.rs`
#[tokio::test]
async fn a_bridge_is_not_forgotten_while_a_team_lets_it_in() {
    let server = Server::new();
    server.links("tracker", "B-7", "bob").await;
    server
        .has_a_team(&["ana", "bridge:tracker"], json!([]))
        .await;
    let admin = person("admin", Role::Admin);
    let forget = json!({ "name": "tracker" });
    let (refused, rule) = server
        .refuses(&admin, "bridge.forget", forget.clone())
        .await;
    assert_eq!(refused.code, ErrorCode::Refused);
    assert_eq!(rule, "bridge_in_use");
    assert_eq!(refused.data["workspaces"], json!(["web"]));
    let links = json!([link("tracker", "B-7", "bob")]);
    let kept = server.admin("identity.list", json!({})).await;
    assert_eq!(kept["items"], links, "nothing of it is gone");

    let teams = server.admin("workspace.list", json!({})).await;
    let mut team = teams["items"][0].clone();
    let members = team["members"].as_array_mut().unwrap();
    members.retain(|member| member["subject"] == "ana");
    // Somebody whose name is the one of the bridge is somebody else.
    let namesake = json!({ "subject": "tracker", "project": "default", "access": "run" });
    members.push(namesake);
    server
        .admin("workspace.save", json!({ "workspace": team }))
        .await;
    server.admin("bridge.forget", forget).await;
    let left = server.admin("identity.list", json!({})).await;
    assert_eq!(left["items"], json!([]));
}

/// A bridge speaks for everybody whose account is linked under its name, in every project. A link
/// that opens a browser would let in whoever made it as the bridge.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn an_administrator_of_one_project_lets_no_bridge_in() {
    let server = Server::new();
    let of_a_project =
        AuthContext::remote_principal("root".into(), Role::Admin, Some("default".into()));
    let token = |role: &str| json!({ "name": "tracker", "role": role, "project": "default" });
    let (refused, rule) = server
        .refuses(&of_a_project, "token.create", token("bridge_relay"))
        .await;
    assert_eq!(refused.code, ErrorCode::Forbidden);
    assert_eq!(rule, "project_scope_denied");
    let runner = server.call(&of_a_project, "token.create", token("runner"));
    runner.await.unwrap();

    let everywhere = person("admin", Role::Admin);
    for role in ["bridge_relay", "worker", "deployer"] {
        let mut link = token(role);
        link["purpose"] = json!("gate_link");
        for auth in [&of_a_project, &everywhere] {
            let (refused, rule) = server.refuses(auth, "token.create", link.clone()).await;
            assert_eq!(refused.code, ErrorCode::Invalid, "{role}");
            assert_eq!(rule, "token_role", "{role}");
        }
    }
}

/// An item under the name of a bridge that works for this server would be found by it, and the
/// rules would read what its tool never said. An administrator can, to try a rule out.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn nobody_brings_the_items_of_a_bridge_by_hand() {
    let server = Server::new();
    let ana = person("ana", Role::Runner);
    let brings = |source: &str, reference: &str, event: &str| {
        let mut item = item_of(source, reference);
        item["idempotency_key"] = json!(event);
        json!({ "envelope": item })
    };
    let before = brings("tracker", "tracker:PAY-41", "one");
    let before = server.call(&ana, "ingestion.submit", before).await;
    before.expect("no bridge has the name yet");

    let token = json!({ "name": "tracker", "role": "bridge_relay" });
    let created = server.admin("token.create", token).await;
    for (source, reference) in [
        ("tracker", "tracker:PAY-42"),
        ("tracker", "PAY-42"),
        ("by-hand", "tracker:PAY-42"),
    ] {
        let forged = brings(source, reference, "two");
        let (refused, rule) = server.refuses(&ana, "ingestion.submit", forged).await;
        assert_eq!(refused.code, ErrorCode::Forbidden, "{source} {reference}");
        assert_eq!(rule, "bridge_source", "{source} {reference}");
    }
    let own = brings("by-hand", "by-hand:PAY-42", "three");
    server.call(&ana, "ingestion.submit", own).await.unwrap();
    server
        .admin(
            "ingestion.submit",
            brings("tracker", "tracker:PAY-42", "four"),
        )
        .await;

    let revoked = json!({ "id": created["meta"]["id"] });
    server.admin("token.revoke", revoked).await;
    let after = brings("tracker", "tracker:PAY-43", "five");
    let after = server.call(&ana, "ingestion.submit", after).await;
    after.expect("a token that is revoked is of no bridge");
}

/// A server that goes back to an earlier copy of its store has fewer events than its readers were
/// told of, and what it keeps of each reader is of that copy. So a reader goes on from there, and
/// hears also what happened before it asked again.
///
/// Reached by: `crates/server/src/outbox.rs`
#[tokio::test]
async fn a_reader_ahead_of_the_events_goes_on_from_its_kept_place() {
    let server = Server::new();
    let (tracker, ana) = (bridge("tracker"), person("ana", Role::Runner));
    let before = server.starts_a_run(&ana).await;
    let asks = async |asked: Value| {
        let page = server.call(&tracker, "events.since", asked).await.unwrap();
        let mut runs: Vec<Value> = (page["events"].as_array().unwrap().iter())
            .map(|event| event["run_id"].clone())
            .collect();
        runs.dedup();
        (runs, page["next_cursor"].clone())
    };
    let (heard, kept) = asks(json!({ "reader": "mine" })).await;
    assert_eq!(heard, [] as [Value; 0], "it is new here");

    let after = server.starts_a_run(&ana).await;
    assert_ne!(before["id"], after["id"]);
    let ahead = json!({ "reader": "mine", "cursor": 1_000_000 });
    server.call(&tracker, "events.ack", ahead).await.unwrap();
    for asked in [
        json!({ "reader": "mine" }),
        json!({ "reader": "mine", "since": 1_000_000 }),
        json!({ "since": kept }),
    ] {
        let (heard, _) = asks(asked.clone()).await;
        assert_eq!(heard, [after["id"].clone()], "{asked}");
    }

    // Nothing says where somebody without a name was, so they hear what comes from now on.
    let (heard, last) = asks(json!({ "since": 1_000_000 })).await;
    assert_eq!(heard, [] as [Value; 0]);
    let next = server.starts_a_run(&ana).await;
    let (heard, _) = asks(json!({ "since": last })).await;
    assert_eq!(heard, [next["id"].clone()]);
}
