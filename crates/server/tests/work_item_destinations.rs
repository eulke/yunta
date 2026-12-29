//! One item can need work in several apps: each gets its own run, and none refuses, holds or hides
//! another. Tests send events through `ingestion.submit` and requests through `work.submit` on
//! servers with and without workspaces.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Role;
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;

/// A step that waits for a person, so a run stays live until a test closes it.
const WAITS: &str = "version: 1
description: Waits for a person
nodes:
  look:
    kind: gate
    ask: always
    options: [{id: done, label: Done}]
";

/// `shop` leaves `mobile` its turn, and nothing comes after `mobile`.
const BOTH_APPS: &str = "version: 1
server:
  ingestion:
    routing:
      - {match: {labels: [shop]}, project_id: shop, workflow: fix, continue: true}
      - {match: {labels: [mobile]}, project_id: mobile, workflow: fix}
";

/// A server with the projects `default`, `shop` and `mobile`, each with the workflows `fix` and
/// `review`.
struct Server {
    tmp: TempDir,
    dispatcher: Dispatcher,
    now: Arc<AtomicI64>,
}

fn makes_a_repo(root: &Path, config: &str) {
    std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
    std::fs::write(root.join(".yunta/config.yaml"), config).unwrap();
    for workflow in ["fix", "review"] {
        std::fs::write(
            root.join(format!(".yunta/workflows/{workflow}.yaml")),
            WAITS,
        )
        .unwrap();
    }
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."],
        &[
            "-c",
            "user.email=t@example.test",
            "-c",
            "user.name=T",
            "commit",
            "-m",
            "init",
        ],
    ] {
        let git = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output();
        assert!(git.unwrap().status.success(), "git {args:?}");
    }
}

impl Server {
    /// Without workspaces, with `config` as the one of the default project.
    async fn plain(config: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("person")).unwrap();
        makes_a_repo(&tmp.path().join("base"), config);
        let now = Arc::new(AtomicI64::new(1_760_000_000_000));
        let clock = Arc::clone(&now);
        let data = tmp.path().join("data");
        let engine = Engine::open(
            tmp.path().join("base"),
            tmp.path().join("person"),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            Arc::new(move || Timestamp::from_millis(clock.load(Ordering::SeqCst))),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let socket = data.join("daemon.sock");
        let dispatcher = Dispatcher::new(Arc::new(engine), socket, "admin".into()).unwrap();
        let server = Self {
            tmp,
            dispatcher,
            now,
        };
        for app in ["shop", "mobile"] {
            let root = server.tmp.path().join(app);
            makes_a_repo(&root, "version: 1\n");
            server
                .admin("project.add", json!({ "name": app, "path": root }))
                .await;
        }
        server
    }

    /// With the teams of `workspaces`, where ana may run everything, linked to their account.
    async fn managed(workspaces: &[(&str, &[&str], Value)]) -> Self {
        let server = Self::plain("version: 1\n").await;
        for (id, projects, automations) in workspaces {
            let members: Vec<Value> = projects
                .iter()
                .map(|app| json!({ "subject": "ana", "project": app, "access": "run" }))
                .collect();
            let workspace = json!({
                "id": id, "name": id, "projects": projects, "members": members, "automations": automations,
            });
            server
                .admin("workspace.save", json!({ "workspace": workspace }))
                .await;
        }
        server.links_ana().await;
        server
    }

    async fn links_ana(&self) {
        let link = json!({ "bridge": "tracker", "account": "ana-t", "subject": "ana" });
        self.admin("identity.link", link).await;
    }

    /// Saves the first team again after `change`.
    async fn changes_the_team(&self, change: impl FnOnce(&mut Value)) {
        let teams = self.admin("workspace.list", json!({})).await;
        let mut team = teams["items"][0].clone();
        change(&mut team);
        self.admin("workspace.save", json!({ "workspace": team }))
            .await;
    }

    /// With two teams that share `shop`, each with a rule of its own for the label `bug`.
    async fn with_two_teams_in_shop() -> Self {
        let rule = |id: &str| json!([automation(id, "bug", "shop", "fix")]);
        Self::managed(&[
            ("checkout", &["shop"], rule("ours")),
            ("growth", &["shop"], rule("theirs")),
        ])
        .await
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
            .handle_with_auth(request, Surface::Bridge, auth)
            .await;
        match answer.error {
            Some(error) => Err(error.data),
            None => Ok(answer.result.unwrap()),
        }
    }

    async fn admin(&self, method: &str, params: Value) -> Value {
        let admin = AuthContext::remote_principal("admin".into(), Role::Admin, None);
        self.call(&admin, method, params).await.unwrap()
    }

    /// What the bridge is answered for `envelope`.
    async fn sends(&self, envelope: &Value) -> Result<Value, ProtocolError> {
        self.sends_as(&bridge(None), envelope).await
    }

    async fn sends_as(&self, auth: &AuthContext, envelope: &Value) -> Result<Value, ProtocolError> {
        self.call(auth, "ingestion.submit", json!({ "envelope": envelope }))
            .await
    }

    /// Where `envelope` went, as [`places`] tells it.
    async fn goes(&self, envelope: &Value) -> Vec<String> {
        places(&self.sends(envelope).await.unwrap())
    }

    async fn closes(&self, answer: &Value) {
        for run in answer["runs"].as_array().unwrap() {
            self.admin("run.close", json!({ "run_id": run["run_id"] }))
                .await;
        }
    }

    async fn runs(&self) -> usize {
        self.dispatcher.engine().list_runs().unwrap().len()
    }

    /// The records `ingestion.submit` left, each as `allowed` or its rule, and the place it names.
    async fn audited(&self) -> Vec<String> {
        let page = self.admin("audit.export", json!({ "limit": 1000 })).await;
        let records = page["records"].as_array().unwrap().iter();
        let mut told: Vec<String> = records
            .filter(|record| record["method"] == "ingestion.submit")
            .map(|record| {
                let outcome = match record["allowed"].as_bool().unwrap() {
                    true => "allowed",
                    false => record["rule"].as_str().unwrap(),
                };
                let of = |key: &str| record[key].as_str().unwrap_or("-").to_owned();
                format!(
                    "{outcome}: {} {} {}",
                    of("workspace"),
                    of("project"),
                    of("workflow")
                )
            })
            .collect();
        told.sort();
        told
    }

    /// The inputs the run in `place` of `answer` was started with.
    async fn inputs(&self, answer: &Value, place: usize) -> Value {
        let run = json!({ "run_id": answer["runs"][place]["run_id"] });
        let events = self.admin("run.events", run).await;
        let events = events["items"].as_array().unwrap();
        let created = events.iter().find(|e| e["body"]["kind"] == "run_created");
        created.unwrap()["body"]["inputs"].clone()
    }
}

fn bridge(project: Option<&str>) -> AuthContext {
    let project = project.map(Into::into);
    AuthContext::remote_principal("tracker".into(), Role::BridgeRelay, project)
}

/// `project workflow outcome` for each run of `answer`, then for each destination without one.
fn places(answer: &Value) -> Vec<String> {
    let of = |place: &Value, outcome: &str| {
        let (project, workflow) = (&place["project"], &place["workflow"]);
        format!(
            "{} {} {outcome}",
            project.as_str().unwrap(),
            workflow.as_str().unwrap()
        )
    };
    let runs = answer["runs"].as_array().unwrap().iter().map(|run| {
        let started = run["started"].as_bool().unwrap();
        of(run, if started { "started" } else { "joined" })
    });
    let refused = answer["refused"].as_array().unwrap().iter();
    runs.chain(refused.map(|one| of(one, one["error"]["rule"].as_str().unwrap())))
        .collect()
}

/// `envelope` as another event of its item. The same envelope twice is one request, sent again.
fn another(envelope: &Value) -> Value {
    static EVENTS: AtomicUsize = AtomicUsize::new(0);
    let mut other = envelope.clone();
    let event = EVENTS.fetch_add(1, Ordering::Relaxed);
    other["idempotency_key"] = json!(format!("event-{event}"));
    other
}

/// An event of item 7 with `labels`, for the bridge's own `fix` in the default project.
fn item(labels: &[&str]) -> Value {
    another(&json!({
        "source": "tracker",
        "external_id": "acme/app#7",
        "fingerprint": "tracker:acme/app#7",
        "target": { "project_id": "default", "workflow": "fix" },
        "trigger_actor": { "external_account_id": "ana-t" },
        "content_trust": "internal",
        "payload": payload(labels),
    }))
}

fn payload(labels: &[&str]) -> Value {
    json!({ "title": "The cart is empty", "body_markdown": "It was not.", "labels": labels })
}

/// `item` after an event that changed the labels it had `before`.
fn changed(mut item: Value, before: &[&str]) -> Value {
    item["before"] = payload(before);
    item
}

/// `item` with a command on it, by somebody the bridge knows or not.
fn commanded(mut item: Value, asked: Value, trusted: bool) -> Value {
    item["asked"] = asked;
    item["trigger_actor"]["trusted"] = json!(trusted);
    item
}

/// `item` from a bridge that says no place for what the rules of the teams do not know.
fn for_the_teams(item: Value) -> Value {
    with_target(item, json!({ "project_id": "", "workflow": "" }))
}

fn with_target(mut item: Value, target: Value) -> Value {
    item["target"] = target;
    item
}

/// `item` as the one with that number, which is another one for its runs.
fn numbered(mut item: Value, number: u8) -> Value {
    item["external_id"] = json!(format!("acme/app#{number}"));
    item["fingerprint"] = json!(format!("tracker:acme/app#{number}"));
    item
}

/// A rule of a team that sends the items with `label` to `workflow` in `project`.
fn automation(id: &str, label: &str, project: &str, workflow: &str) -> Value {
    json!({
        "id": id, "source": "tracker", "pattern": "*", "project": project, "workflow": workflow,
        "conditions": { "labels": [label] },
    })
}

/// A rule of a team that sends what is asked for on the items with the label `project` there. It
/// says no workflow, so it starts nothing by itself.
fn default_for(project: &str) -> Value {
    json!({
        "id": format!("of-{project}"), "source": "tracker", "pattern": "*", "project": project,
        "conditions": { "labels": [project] },
    })
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/ingestion.rs`,
/// `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_item_with_work_in_two_apps_gets_a_run_in_each() {
    let server = Server::plain(BOTH_APPS).await;
    let both = item(&["shop", "mobile"]);
    let first = server.sends(&both).await.unwrap();
    assert_eq!(places(&first), ["shop fix started", "mobile fix started"]);
    for (run, app) in first["runs"]
        .as_array()
        .unwrap()
        .iter()
        .zip(["shop", "mobile"])
    {
        let run = server
            .admin("run.get", json!({ "run_id": run["run_id"] }))
            .await;
        assert_eq!(run["target"]["project_id"], app);
    }

    let again = server.sends(&another(&both)).await.unwrap();
    assert_eq!(places(&again), ["shop fix joined", "mobile fix joined"]);
    for place in 0..2 {
        assert_eq!(
            again["runs"][place]["run_id"],
            first["runs"][place]["run_id"]
        );
        assert_eq!(again["runs"][place]["occurrence_count"], 2);
    }
    assert_eq!(
        server.audited().await,
        [
            "allowed: - mobile fix",
            "allowed: - mobile fix",
            "allowed: - shop fix",
            "allowed: - shop fix"
        ],
        "each place leaves its own record"
    );

    let first_only = Server::plain(&BOTH_APPS.replace(", continue: true", "")).await;
    assert_eq!(first_only.goes(&both).await, ["shop fix started"]);
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn a_command_wins_over_the_rules_and_its_words_over_the_item() {
    let server = Server::plain(BOTH_APPS).await;
    let labelled = item(&["shop"]);
    let review = commanded(labelled.clone(), json!({ "workflow": "review" }), true);
    assert_eq!(server.goes(&review).await, ["shop review started"]);

    let asked = json!({ "project": "mobile", "workflow": "review", "words": "Only on the phone" });
    let answer = server
        .sends(&commanded(labelled.clone(), asked, true))
        .await
        .unwrap();
    assert_eq!(places(&answer), ["mobile review started"]);
    let inputs = server.inputs(&answer, 0).await;
    assert_eq!(inputs["request"], "The cart is empty\n\nOnly on the phone");

    let asked = json!({ "project": "mobile" });
    let elsewhere = server.goes(&commanded(labelled, asked, true)).await;
    assert_eq!(
        elsewhere,
        ["mobile fix started"],
        "the rule of another project has no say"
    );
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn only_somebody_known_names_a_project_and_only_inside_the_scope_of_the_token() {
    let server = Server::plain(BOTH_APPS).await;
    let to_mobile = |trusted| commanded(item(&[]), json!({ "project": "mobile" }), trusted);
    let outside = server.sends(&to_mobile(false)).await.unwrap_err();
    assert_eq!(outside.code, ErrorCode::Forbidden);
    assert_eq!(outside.rule.as_deref(), Some("untrusted_destination"));
    let team = commanded(item(&[]), json!({ "workspace": "checkout" }), false);
    let team = server.sends(&team).await.unwrap_err();
    assert_eq!(team.rule.as_deref(), Some("untrusted_destination"));
    assert_eq!(server.runs().await, 0);
    let without_place = commanded(item(&[]), json!({ "words": "Now" }), false);
    assert_eq!(server.goes(&without_place).await, ["default fix started"]);
    assert_eq!(server.goes(&to_mobile(true)).await, ["mobile fix started"]);

    // A tool does not always tell its bridge who is of the organization. An administrator can.
    server.links_ana().await;
    let words = json!({ "project": "mobile", "words": "Only on the phone" });
    let linked = commanded(item(&[]), words, false);
    assert_eq!(server.goes(&linked).await, ["mobile fix started"]);

    let shop = bridge(Some("shop"));
    let elsewhere = server.sends_as(&shop, &to_mobile(true)).await.unwrap_err();
    assert_eq!(elsewhere.code, ErrorCode::Forbidden);
    assert_eq!(elsewhere.rule.as_deref(), Some("project_scope_denied"));
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_rule_that_leaves_the_scope_of_the_token_is_refused_beside_the_run_inside_it() {
    // The rules of a scoped token are those of its project.
    let server = Server::plain("version: 1\n").await;
    let config = server.tmp.path().join("shop/.yunta/config.yaml");
    std::fs::write(config, BOTH_APPS).unwrap();
    let both = item(&["shop", "mobile"]);
    let answer = server.sends_as(&bridge(Some("shop")), &both).await.unwrap();
    assert_eq!(
        places(&answer),
        ["shop fix started", "mobile fix project_scope_denied"]
    );
    assert_eq!(
        server.audited().await,
        ["allowed: - shop fix", "project_scope_denied: - mobile fix"]
    );
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/sqlite.rs`
#[tokio::test]
async fn other_words_ask_for_other_work_when_the_person_is_known() {
    let server = Server::plain("version: 1\n").await;
    let says = |words: &str, trusted| commanded(item(&[]), json!({ "words": words }), trusted);
    let cart = server.sends(&says("Fix the cart", true)).await.unwrap();
    assert_eq!(places(&cart), ["default fix started"]);
    let same = server.sends(&says(" Fix  the\ncart ", true)).await.unwrap();
    assert_eq!(places(&same), ["default fix joined"]);
    assert_eq!(same["runs"][0]["run_id"], cart["runs"][0]["run_id"]);
    assert_eq!(
        server.goes(&says("Fix the menu", true)).await,
        ["default fix started"]
    );

    assert_eq!(
        server.goes(&says("Let me in", false)).await,
        ["default fix started"]
    );
    for words in ["Let me in now", "And now?"] {
        assert_eq!(
            server.goes(&says(words, false)).await,
            ["default fix joined"],
            "somebody from outside opens one run, whatever they write"
        );
    }
}

/// Reached by: `crates/domain/src/ingestion.rs`, `crates/engine/src/engine.rs`,
/// `crates/store/src/sqlite.rs`
#[tokio::test]
async fn somebody_from_outside_opens_one_run_besides_the_configured_one() {
    let server = Server::plain("version: 1\n").await;
    let workflows = server.tmp.path().join("base/.yunta/workflows");
    let others = ["docs", "tidy", "bump", "lint"];
    for workflow in others {
        std::fs::write(workflows.join(format!("{workflow}.yaml")), WAITS).unwrap();
    }
    let names =
        |workflow: &str, trusted| commanded(item(&[]), json!({ "workflow": workflow }), trusted);
    let chosen = server.sends(&names("review", false)).await.unwrap();
    assert_eq!(places(&chosen), ["default review started"]);
    for workflow in others {
        let joined = server.sends(&names(workflow, false)).await.unwrap();
        assert_eq!(
            places(&joined),
            ["default review joined"],
            "the answer names what the run does, not `{workflow}`"
        );
        assert_eq!(joined["runs"][0]["run_id"], chosen["runs"][0]["run_id"]);
    }

    let configured = server.goes(&item(&[])).await;
    assert_eq!(configured, ["default fix started"]);
    let same = server.goes(&names("fix", false)).await;
    assert_eq!(same, ["default fix joined"]);
    let known = server.goes(&names("docs", true)).await;
    assert_eq!(known, ["default docs started"]);
    assert_eq!(server.runs().await, 3);
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn a_rule_says_what_runs_when_somebody_from_outside_asks() {
    let server = Server::plain(BOTH_APPS).await;
    let review = |labels: &[&str], trusted| {
        commanded(item(labels), json!({ "workflow": "review" }), trusted)
    };
    assert_eq!(
        server.goes(&review(&["shop"], false)).await,
        ["shop fix started"]
    );
    assert_eq!(
        server.goes(&review(&["shop"], true)).await,
        ["shop review started"]
    );
    assert_eq!(
        server.goes(&review(&["docs"], false)).await,
        ["default review started"],
        "no rule knows this item"
    );
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/sqlite.rs`,
/// `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn work_that_was_just_done_starts_again_when_somebody_known_asks() {
    let server = Server::plain("version: 1\n").await;
    let label = item(&["yunta"]);
    server.closes(&server.sends(&label).await.unwrap()).await;
    server.now.fetch_add(60_000, Ordering::SeqCst);
    let by = |trusted| commanded(another(&label), json!({ "workflow": "fix" }), trusted);

    assert_eq!(server.goes(&another(&label)).await, ["default fix joined"]);
    assert_eq!(server.goes(&by(false)).await, ["default fix joined"]);
    let asked = server.sends(&by(true)).await.unwrap();
    assert_eq!(places(&asked), ["default fix started"]);
    server.closes(&asked).await;
    server.now.fetch_add(60_000, Ordering::SeqCst);

    let within = |envelope: Value, minutes: i64| json!({ "envelope": envelope, "cooldown_ms": minutes * 60_000 });
    let sends = |params| async { server.call(&bridge(None), "ingestion.submit", params).await };
    let held = sends(within(by(true), 5)).await.unwrap();
    assert_eq!(
        places(&held),
        ["default fix joined"],
        "what the request names wins"
    );
    let free = sends(within(another(&label), 0)).await.unwrap();
    assert_eq!(places(&free), ["default fix started"]);
    let joined = server.sends(&another(&label)).await.unwrap();
    assert_eq!(joined["runs"][0]["run_id"], free["runs"][0]["run_id"]);
    assert_eq!(
        joined["runs"][0]["occurrence_count"], 2,
        "the runs before it had events of their own"
    );
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn a_label_added_later_starts_only_the_work_it_brings() {
    let plain = Server::plain(BOTH_APPS).await;
    let managed = Server::managed(&[(
        "checkout",
        &["shop", "mobile"],
        json!([
            automation("web", "shop", "shop", "fix"),
            automation("app", "mobile", "mobile", "fix")
        ]),
    )])
    .await;
    for (server, sent) in [
        (&plain, (|item| item) as fn(Value) -> Value),
        (&managed, for_the_teams),
    ] {
        let shop = server.sends(&sent(item(&["shop"]))).await.unwrap();
        assert_eq!(places(&shop), ["shop fix started"]);
        server.closes(&shop).await;
        server.now.fetch_add(24 * 3_600_000, Ordering::SeqCst);

        let later = changed(sent(item(&["shop", "mobile"])), &["shop"]);
        assert_eq!(server.goes(&later).await, ["mobile fix started"]);
        let no_news = changed(sent(item(&["shop", "mobile"])), &["shop", "mobile"]);
        let nothing = server.sends(&no_news).await.unwrap();
        assert_eq!(nothing, json!({ "runs": [], "refused": [] }));
        assert_eq!(server.runs().await, 2);
        assert!(server
            .audited()
            .await
            .contains(&"allowed: - - -".to_owned()));
    }

    let target_only = changed(item(&["docs"]), &[]);
    assert!(plain.goes(&target_only).await.is_empty());
}

/// Teams watch a tracker whose items are mostly not theirs, and every edit of one arrives. Nobody
/// has to know who made an edit that asks for nothing.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn an_edit_of_an_item_no_rule_knows_brings_nothing() {
    let rules = json!([automation("web", "shop", "shop", "fix")]);
    let server = Server::managed(&[("checkout", &["shop"], rules)]).await;
    let nothing = json!({ "runs": [], "refused": [] });
    let by = |account: &str, labels: &[&str]| {
        let mut item = for_the_teams(item(labels));
        item["trigger_actor"]["external_account_id"] = json!(account);
        item
    };
    for account in ["ana-t", "somebody-else"] {
        for (labels, before) in [
            (&["docs"][..], &[][..]),
            (&["shop", "docs"], &["shop"]),
            (&[], &["shop"]),
        ] {
            let edited = changed(by(account, labels), before);
            let edited = server.sends(&edited).await.unwrap();
            assert_eq!(edited, nothing, "{account} {labels:?}");
        }
    }
    assert_eq!(server.audited().await, ["allowed: - - -"; 6]);

    let new_here = server.sends(&by("ana-t", &["docs"])).await.unwrap_err();
    assert_eq!(new_here.rule.as_deref(), Some("workspace_access"));
    let command = commanded(by("ana-t", &["docs"]), json!({}), true);
    let command = server.sends(&command).await.unwrap_err();
    assert_eq!(command.rule.as_deref(), Some("workspace_access"));

    // The label asks for work, and only then it matters who put it there.
    let news = changed(by("somebody-else", &["shop"]), &[]);
    let unknown = server.sends(&news).await.unwrap_err();
    assert_eq!(unknown.rule.as_deref(), Some("account_not_linked"));
    let news = changed(by("ana-t", &["shop"]), &[]);
    assert_eq!(server.goes(&news).await, ["shop fix started"]);
}

/// A bridge sends an envelope again when it cannot tell what came of it. That starts nothing
/// that is already done, and drives nothing twice.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/sqlite.rs`
#[tokio::test]
async fn the_same_request_gets_the_run_it_started() {
    let server = Server::plain(BOTH_APPS).await;
    let label = item(&["shop"]);
    let command = commanded(item(&["shop"]), json!({ "words": "Now" }), true);
    for request in [label, command] {
        let first = server.sends(&request).await.unwrap();
        assert_eq!(places(&first), ["shop fix started"]);
        let run = json!({ "run_id": first["runs"][0]["run_id"] });
        let at_work = server.admin("run.events", run.clone()).await;
        assert_eq!(server.sends(&request).await.unwrap(), first);
        assert_eq!(server.admin("run.events", run.clone()).await, at_work);

        server.closes(&first).await;
        let over = server.admin("run.events", run.clone()).await;
        server.now.fetch_add(24 * 3_600_000, Ordering::SeqCst);
        assert_eq!(server.sends(&request).await.unwrap(), first);
        assert_eq!(server.admin("run.events", run).await, over);

        let other = server.sends(&another(&request)).await.unwrap();
        assert_eq!(places(&other), ["shop fix started"]);
        assert_ne!(other["runs"][0]["run_id"], first["runs"][0]["run_id"]);
    }

    let mut without_key = item(&["mobile"]);
    without_key["idempotency_key"] = json!("");
    assert_eq!(server.goes(&without_key).await, ["mobile fix started"]);
    assert_eq!(
        server.goes(&without_key).await,
        ["mobile fix joined"],
        "nothing says that these two are one request"
    );
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/sqlite.rs`
#[tokio::test]
async fn a_request_sent_again_starts_only_what_was_missing() {
    let server = Server::plain(BOTH_APPS).await;
    let missing = server.tmp.path().join("mobile/.yunta/workflows/fix.yaml");
    std::fs::remove_file(&missing).unwrap();
    let both = commanded(item(&["shop", "mobile"]), json!({}), true);
    let first = server.sends(&both).await.unwrap();
    assert_eq!(places(&first), ["shop fix started", "mobile fix not_found"]);
    server.closes(&first).await;
    let shop_again = another(&commanded(item(&["shop"]), json!({}), true));
    let other = server.sends(&shop_again).await.unwrap();
    assert_eq!(places(&other), ["shop fix started"]);
    server.closes(&other).await;

    std::fs::write(&missing, WAITS).unwrap();
    let rest = server.sends(&both).await.unwrap();
    assert_eq!(places(&rest), ["shop fix started", "mobile fix started"]);
    assert_eq!(rest["runs"][0], first["runs"][0]);
    assert_eq!(server.sends(&both).await.unwrap(), rest);
    assert_eq!(server.runs().await, 3);
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/work.rs`
#[tokio::test]
async fn the_same_request_keeps_the_work_of_its_runs() {
    let server = Server::with_two_teams_in_shop().await;
    let command = commanded(for_the_teams(item(&["bug"])), json!({}), true);
    let first = server.sends(&command).await.unwrap();
    assert_eq!(places(&first), ["shop fix started", "shop fix started"]);
    server.closes(&first).await;

    let ana = AuthContext::remote_principal("ana".into(), Role::Runner, None);
    let work = server.call(&ana, "work.list", json!({})).await.unwrap();
    assert_eq!(server.sends(&command).await.unwrap(), first);
    let after = server.call(&ana, "work.list", json!({})).await.unwrap();
    assert_eq!(after, work);
    assert_eq!(after["items"].as_array().unwrap().len(), 2);
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn an_app_that_cannot_start_neither_holds_nor_hides_the_other() {
    let server = Server::plain(BOTH_APPS).await;
    let config = |app: &str| server.tmp.path().join(app).join(".yunta/config.yaml");
    let both = item(&["shop", "mobile"]);
    std::fs::write(config("mobile"), "version: 1\nnonsense: true\n").unwrap();
    std::fs::write(config("shop"), "version: 1\nnonsense: true\n").unwrap();
    let neither = server.sends(&both).await.unwrap_err();
    assert_eq!(neither.code, ErrorCode::Refused);
    assert_eq!(neither.rule.as_deref(), Some("config_invalid"));
    assert!(neither.problem.starts_with("No run started."), "{neither}");
    assert!(neither.problem.contains("`fix` in `shop`"), "{neither}");
    assert!(neither.problem.contains("`fix` in `mobile`"), "{neither}");
    let alone = server.sends(&item(&["mobile"])).await.unwrap_err();
    assert_eq!(alone.rule.as_deref(), Some("config_invalid"));
    assert!(
        !alone.problem.contains("No run started")
            && alone
                .fix
                .as_deref()
                .is_none_or(|f| !f.contains("No run started")),
        "{alone}"
    );
    for (refused, apps) in [(&neither, &["shop", "mobile"][..]), (&alone, &["mobile"])] {
        let places = refused.data["refused"].as_array().unwrap().iter();
        let named: Vec<&Value> = places.map(|place| &place["project"]).collect();
        assert_eq!(named, apps, "one place is told as several are");
    }

    std::fs::write(config("shop"), "version: 1\n").unwrap();
    let one = server.sends(&both).await.unwrap();
    assert_eq!(
        places(&one),
        ["shop fix started", "mobile fix config_invalid"]
    );
    let mut audited = server.audited().await;
    audited.dedup();
    assert_eq!(
        audited,
        [
            "allowed: - shop fix",
            "config_invalid: - mobile fix",
            "config_invalid: - shop fix"
        ]
    );

    std::fs::write(config("mobile"), "version: 1\n").unwrap();
    let rest = server.sends(&both).await.unwrap();
    assert_eq!(places(&rest), ["shop fix started", "mobile fix started"]);
    assert_eq!(rest["runs"][0], one["runs"][0], "the run it started then");
}

/// A bridge can write on the item why nothing started, where people from outside read it. So it
/// learns that the folder of a project is wrong and not where it is, which an administrator does.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_bridge_is_told_no_folder_of_the_server() {
    let server = Server::plain(BOTH_APPS).await;
    let root = server.tmp.path().join("mobile");
    std::fs::rename(&root, server.tmp.path().join("elsewhere")).unwrap();
    let alone = server.sends(&item(&["mobile"])).await.unwrap_err();
    let beside = server.sends(&item(&["shop", "mobile"])).await.unwrap();
    assert_eq!(
        places(&beside),
        ["shop fix started", "mobile fix not_found"]
    );
    for told in [json!(alone), beside["refused"][0]["error"].clone()] {
        assert_eq!(
            told["problem"],
            "project_root `mobile ([REDACTED])` was not found"
        );
        let folder = server.tmp.path().to_str().unwrap();
        assert!(!told.to_string().contains(folder), "{told}");
    }

    let remote_admin = AuthContext::remote_principal("admin".into(), Role::Admin, None);
    let remote_told = server.sends_as(&remote_admin, &item(&["mobile"])).await;
    let remote_told = remote_told.unwrap_err().into_inner().problem;
    assert!(
        !remote_told.contains(root.to_str().unwrap()),
        "{remote_told}"
    );

    let local_admin = AuthContext::local_admin("admin".into());
    let local_told = server.sends_as(&local_admin, &item(&["mobile"])).await;
    let local_told = local_told.unwrap_err().into_inner().problem;
    assert!(local_told.contains(root.to_str().unwrap()), "{local_told}");
}

/// Whoever sent an event reads in the first reason whether to send it again, and whoever asked for
/// the work what is wrong with it. A lack of room passes by itself and a wrong configuration does
/// not. That somebody may not start work in one app says nothing of the others.
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_reason_that_passes_goes_first_when_no_app_starts() {
    let server = Server::plain(BOTH_APPS).await;
    let write = |file: &str, text: &str| std::fs::write(server.tmp.path().join(file), text);
    write("shop/.yunta/config.yaml", "version: 1\nnonsense: true\n").unwrap();
    let no_room = "version: 1\nlimits: {parallel_runs: 0}\n";
    write("mobile/.yunta/config.yaml", no_room).unwrap();
    let works = "version: 1
description: Works at once
defaults: {on_failure: {'*': ask}}
nodes:
  look: {kind: command, permissions: read, script: 'true'}
";
    write("mobile/.yunta/workflows/fix.yaml", works).unwrap();
    let neither = server.sends(&item(&["shop", "mobile"])).await;
    let neither = neither.unwrap_err();
    assert_eq!(neither.rule.as_deref(), Some("parallel_runs"), "{neither}");
    let place = |app: &str| neither.problem.find(&format!("`fix` in `{app}`")).unwrap();
    assert!(place("shop") < place("mobile"), "{neither}");
    let fix = neither.data["refused"][1]["error"]["fix"].as_str().unwrap();
    assert_eq!(neither.fix.as_deref(), Some(fix));

    write("mobile/.yunta/config.yaml", BOTH_APPS).unwrap();
    std::fs::remove_file(server.tmp.path().join("mobile/.yunta/workflows/fix.yaml")).unwrap();
    let of_mobile = bridge(Some("mobile"));
    let both = item(&["shop", "mobile"]);
    let neither = server.sends_as(&of_mobile, &both).await.unwrap_err();
    let rules = [0, 1].map(|place| &neither.data["refused"][place]["error"]["rule"]);
    assert_eq!(rules, ["project_scope_denied", "not_found"]);
    assert_eq!(neither.rule.as_deref(), Some("not_found"));
}

/// An item can be read by people who do not know the projects of a team, so the reason that a bridge
/// can write there names none. It has them as data, and an administrator reads them.
/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_bridge_is_told_no_place_of_a_team() {
    let rules = json!([
        automation("mends", "bug", "shop", "fix"),
        automation("reads", "bug", "shop", "review"),
    ]);
    let server = Server::managed(&[("checkout", &["shop"], rules)]).await;
    for workflow in ["fix", "review"] {
        let file = format!("shop/.yunta/workflows/{workflow}.yaml");
        std::fs::remove_file(server.tmp.path().join(file)).unwrap();
    }
    let sent = for_the_teams(item(&["bug"]));
    let told = server.sends(&sent).await.unwrap_err();
    assert_eq!(told.problem, "workflow `fix` was not found");
    let refused = [0, 1].map(|place| &told.data["refused"][place]["workflow"]);
    assert_eq!(refused, ["fix", "review"]);

    let admin = AuthContext::remote_principal("admin".into(), Role::Admin, None);
    let told = server.sends_as(&admin, &another(&sent)).await.unwrap_err();
    for workflow in ["fix", "review"] {
        let place = format!("`{workflow}` in `shop` for `checkout`");
        assert!(told.problem.contains(&place), "{told}");
    }
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/work.rs`,
/// `crates/server/src/dispatch/routing.rs`
#[tokio::test]
async fn two_teams_that_share_an_app_each_get_their_run_of_an_item() {
    let server = Server::with_two_teams_in_shop().await;
    let sent = for_the_teams(item(&["bug"]));
    let answer = server.sends(&sent).await.unwrap();
    assert_eq!(places(&answer), ["shop fix started", "shop fix started"]);

    let ana = AuthContext::remote_principal("ana".into(), Role::Runner, None);
    let list = server.call(&ana, "work.list", json!({})).await.unwrap();
    let items = list["items"].as_array().unwrap();
    for (run, (team, rule)) in answer["runs"]
        .as_array()
        .unwrap()
        .iter()
        .zip([("checkout", "ours"), ("growth", "theirs")])
    {
        assert_eq!(run["workspace"], team);
        let item = items.iter().find(|item| item["workspace"] == team).unwrap();
        assert_eq!(item["run_id"], run["run_id"]);
        let place = if team == "checkout" { 0 } else { 1 };
        let inputs = server.inputs(&answer, place).await;
        assert_eq!(inputs["automation_rule"], rule);
        assert_eq!(inputs["automation_workspace"], team);
    }
    assert_eq!(
        server.audited().await,
        ["allowed: checkout shop fix", "allowed: growth shop fix"]
    );
    assert_eq!(
        server.goes(&another(&sent)).await,
        ["shop fix joined", "shop fix joined"]
    );

    let to_shop = |asked| commanded(for_the_teams(item(&["bug"])), asked, true);
    let which = server
        .sends(&to_shop(json!({ "project": "shop", "workflow": "review" })))
        .await;
    let which = which.unwrap_err();
    assert_eq!(which.rule.as_deref(), Some("workspace_required"));
    assert_eq!(which.data["workspaces"], json!(["checkout", "growth"]));
    assert_eq!(which.problem, "Several workspaces fit this request.");
    assert_eq!(which.fix.as_deref(), Some("Say which one it is for."));
    let said = json!({ "project": "shop", "workflow": "review", "workspace": "growth" });
    let said = server.sends(&to_shop(said)).await.unwrap();
    assert_eq!(said["runs"][0]["workspace"], "growth");
}

/// Nobody can say which workspace a label is for, so a shared app that the token or the bridge
/// names is no reason to refuse it.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_label_reaches_every_team_of_the_app_its_bridge_is_for() {
    let server = Server::with_two_teams_in_shop().await;
    let numbered = |number: u8, labels: &[&str], workflow: &str| {
        let in_shop = json!({ "project_id": "shop", "workflow": workflow });
        with_target(numbered(item(labels), number), in_shop)
    };
    let any = bridge(None);
    let of_shop = bridge(Some("shop"));
    let nothing = json!({ "runs": [], "refused": [] });
    for (auth, sent) in [
        (&of_shop, for_the_teams(numbered(1, &["bug"], ""))),
        (&any, numbered(2, &["bug"], "")),
        (&any, numbered(3, &["bug"], "fix")),
    ] {
        let answer = server.sends_as(auth, &sent).await.unwrap();
        assert_eq!(places(&answer), ["shop fix started", "shop fix started"]);
        let teams = [0, 1].map(|run| answer["runs"][run]["workspace"].clone());
        assert_eq!(teams, ["checkout", "growth"]);
        let no_news = changed(sent, &["bug"]);
        assert_eq!(server.sends_as(auth, &no_news).await.unwrap(), nothing);
    }

    let asks = async |asked: Value| {
        let command = commanded(numbered(4, &["bug"], ""), asked, true);
        server.sends_as(&of_shop, &command).await
    };
    let fix = asks(json!({ "workflow": "fix" })).await.unwrap();
    assert_eq!(
        places(&fix),
        ["shop fix started", "shop fix started"],
        "the rules of both teams start it, and it names no app"
    );
    for asked in [
        json!({ "project": "shop" }),
        json!({ "project": "shop", "workflow": "review" }),
        json!({ "workflow": "review" }),
    ] {
        let which = asks(asked.clone()).await.unwrap_err();
        assert_eq!(which.rule.as_deref(), Some("workspace_required"), "{asked}");
    }

    let no_rule = numbered(5, &["docs"], "fix");
    let which = server.sends(&no_rule).await.unwrap_err();
    assert_eq!(which.rule.as_deref(), Some("workspace_required"));
    let changed = server.sends(&changed(no_rule, &[])).await.unwrap();
    assert_eq!(changed, nothing, "the target of the bridge is no news");
    let nowhere = server.sends(&numbered(6, &["docs"], "")).await.unwrap_err();
    assert_eq!(nowhere.rule.as_deref(), Some("workspace_access"));
}

/// Whoever writes a command can say which of several places they mean, so they are asked. Nobody
/// answers for an event, so it goes to every place that is clear. An edit asks for nothing by
/// itself, and to know where work would go is no reason to start any.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/routing.rs`,
/// `crates/domain/src/routing.rs`
#[tokio::test]
async fn a_rule_without_a_workflow_takes_what_is_asked_for() {
    let rules = json!([default_for("shop"), default_for("mobile")]);
    let server = Server::managed(&[("checkout", &["shop", "mobile"], rules)]).await;
    let asks = |labels: &[&str], asked| commanded(for_the_teams(item(labels)), asked, true);
    let event = |labels: &[&str], workflow: &str| {
        let mut event = for_the_teams(item(labels));
        event["target"]["workflow"] = json!(workflow);
        event
    };
    let review = || json!({ "workflow": "review" });
    let both = &["shop", "mobile"];

    let one = server.goes(&asks(&["shop"], review())).await;
    assert_eq!(one, ["shop review started"]);
    let which = server.sends(&asks(both, review())).await.unwrap_err();
    assert_eq!(which.rule.as_deref(), Some("project_required"));
    assert_eq!(which.data["projects"], json!(["mobile", "shop"]));
    assert_eq!(which.problem, "Several projects fit this request.");
    assert_eq!(which.fix.as_deref(), Some("Say which one it is for."));
    let said = json!({ "project": "mobile", "workflow": "review" });
    assert_eq!(
        server.goes(&asks(both, said)).await,
        ["mobile review started"]
    );

    let edited = |workflow| changed(event(both, workflow), &["shop"]);
    let no_news = server.sends(&edited("")).await.unwrap();
    assert_eq!(no_news, json!({ "runs": [], "refused": [] }));
    let what_to_run = server.goes(&edited("fix")).await;
    assert_eq!(what_to_run, ["mobile fix started"]);
    let everywhere = server.goes(&event(both, "fix")).await;
    assert_eq!(everywhere, ["shop fix started", "mobile fix joined"]);

    for nothing_to_run in [asks(&["shop"], json!({})), event(&["shop"], "")] {
        let what = server.sends(&nothing_to_run).await.unwrap_err();
        assert_eq!(what.rule.as_deref(), Some("workflow_required"));
        assert_eq!(what.problem, "Nothing says which workflow to run.");
        assert_eq!(
            what.fix.as_deref(),
            Some("Name one in the request, or in a rule of the workspace.")
        );
    }

    let of_shop = || json!([default_for("shop")]);
    let two_teams = [
        ("checkout", &["shop"][..], of_shop()),
        ("growth", &["shop"], of_shop()),
    ];
    let server = Server::managed(&two_teams).await;
    let whose = server.sends(&asks(&["shop"], review())).await.unwrap_err();
    assert_eq!(whose.rule.as_deref(), Some("workspace_required"));
    assert_eq!(whose.data["workspaces"], json!(["checkout", "growth"]));
    let everywhere = server.goes(&event(&["shop"], "fix")).await;
    assert_eq!(everywhere, ["shop fix started", "shop fix started"]);
}

/// Reached by: `crates/server/src/dispatch/routing.rs`, `crates/domain/src/routing.rs`
#[tokio::test]
async fn conflicting_workflows_ask_for_an_explicit_destination() {
    let rules = json!([
        automation("mends", "bug", "shop", "fix"),
        automation("reads", "bug", "shop", "review"),
    ]);
    let server = Server::managed(&[("checkout", &["shop"], rules)]).await;
    let asked = json!({
        "workflow": "", "request": "Look at the cart", "labels": ["bug"],
        "idempotency_key": "one", "on_behalf_of": { "account": "ana-t" },
    });
    let error = server
        .call(&bridge(None), "work.submit", asked)
        .await
        .unwrap_err();
    assert_eq!(error.rule.as_deref(), Some("ambiguous_routing_rule"));
    assert_eq!(
        error.problem,
        "Multiple workspace routing rules match this request."
    );
    assert_eq!(
        error.fix.as_deref(),
        Some("Specify an explicit destination or narrow the rule conditions.")
    );
}

/// A person reads the places they can choose from in the question itself. A bridge can write it
/// where anybody reads, so it has them only as data.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/routing.rs`
#[tokio::test]
async fn whoever_asks_by_themselves_reads_the_places_in_the_question() {
    let server = Server::with_two_teams_in_shop().await;
    let ana = AuthContext::remote_principal("ana".into(), Role::Runner, None);
    let asked = json!({ "workflow": "fix", "request": "Mend it", "idempotency_key": "one" });
    let mut through_a_bridge = asked.clone();
    through_a_bridge["on_behalf_of"] = json!({ "account": "ana-t" });
    let mut told = Vec::new();
    for (auth, asked) in [(ana, asked), (bridge(None), through_a_bridge)] {
        let which = server.call(&auth, "work.submit", asked).await.unwrap_err();
        assert_eq!(which.rule.as_deref(), Some("workspace_required"));
        assert_eq!(which.data["workspaces"], json!(["checkout", "growth"]));
        assert_eq!(which.fix.as_deref(), Some("Say which one it is for."));
        told.push(which.into_inner().problem);
    }
    assert!(told[0].contains("`checkout`, `growth`"), "{told:?}");
    assert!(!told[1].contains("checkout"), "{told:?}");
}

/// Somebody can change the rules between a request and the moment it is sent again. What it started
/// stays its own, and it is not asked for twice.
///
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_request_keeps_what_it_got_when_the_rules_change() {
    let to = |app: &str| automation(app, "bug", app, "fix");
    let rules = json!([to("shop")]);
    let server = Server::managed(&[("checkout", &["shop", "mobile"], rules)]).await;
    let tracker = bridge(None);
    let asks = async |key: &str| {
        let asked = json!({
            "workflow": "", "request": "The cart is empty", "labels": ["bug"],
            "idempotency_key": key, "on_behalf_of": { "account": "ana-t" },
        });
        server.call(&tracker, "work.submit", asked).await.unwrap()
    };
    let asked = asks("one").await;
    assert_eq!(asked["project"], "shop");
    let event = for_the_teams(item(&["bug"]));
    let first = server.sends(&event).await.unwrap();
    assert_eq!(places(&first), ["shop fix started"]);

    let both = json!([to("shop"), to("mobile")]);
    server
        .changes_the_team(|team| team["automations"] = both)
        .await;
    let again = server.sends(&event).await.unwrap();
    assert_eq!(places(&again), ["shop fix started", "mobile fix started"]);
    assert_eq!(again["runs"][0], first["runs"][0]);

    let elsewhere = json!([to("mobile")]);
    server
        .changes_the_team(|team| team["automations"] = elsewhere)
        .await;
    let same = asks("one").await;
    assert_eq!(
        (&same["id"], &same["project"]),
        (&asked["id"], &json!("shop"))
    );
    assert_eq!(asks("two").await["project"], "mobile");
}

/// An alert has nobody behind. A team lets in the bridge that brings it as `bridge:<name>`, so a
/// person of that name is not let in with it, and its runs are the bridge's.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/workspaces.rs`,
/// `crates/server/src/auth.rs`, `crates/domain/src/organizations.rs`
#[tokio::test]
async fn a_bridge_brings_its_own_work_where_it_is_a_member() {
    let rules = json!([
        automation("web", "shop", "shop", "fix"),
        automation("app", "mobile", "mobile", "fix"),
    ]);
    let server = Server::managed(&[("checkout", &["shop", "mobile"], rules)]).await;
    let alert = |labels: &[&str]| {
        let mut alert = for_the_teams(item(labels));
        alert.as_object_mut().unwrap().remove("trigger_actor");
        alert
    };
    let joins = async |subject: &str| {
        let member = json!({ "subject": subject, "project": "shop", "access": "run" });
        let joins = |team: &mut Value| team["members"].as_array_mut().unwrap().push(member);
        server.changes_the_team(joins).await;
    };
    for namesake in [None, Some("tracker")] {
        if let Some(namesake) = namesake {
            joins(namesake).await;
        }
        let stranger = server.sends(&alert(&["shop"])).await.unwrap_err();
        assert_eq!(stranger.rule.as_deref(), Some("workspace_access"));
    }

    joins("bridge:tracker").await;
    let answer = server.sends(&alert(&["shop", "mobile"])).await.unwrap();
    assert_eq!(places(&answer), ["shop fix started"]);
    let run = json!({ "run_id": answer["runs"][0]["run_id"] });
    let log = server.admin("run.events", run).await;
    let by = &log["items"][0]["actor"];
    assert_eq!(
        (&by["kind"], &by["id"], &by["via"]),
        (&json!("bridge"), &json!("tracker"), &json!("bridge"))
    );

    // It answers for the words it writes itself. Those of a person can be of anybody.
    let mut of_nobody_it_knows = numbered(alert(&["shop"]), 8);
    of_nobody_it_knows
        .as_object_mut()
        .unwrap()
        .remove("content_trust");
    let of_ana = numbered(for_the_teams(item(&["shop"])), 9);
    let mut waits = vec![answer["runs"][0]["gated_untrusted"].clone()];
    for sent in [of_nobody_it_knows, of_ana] {
        let answer = server.sends(&sent).await.unwrap();
        waits.push(answer["runs"][0]["gated_untrusted"].clone());
    }
    assert_eq!(waits, [false, true, true]);
}

/// The place a bridge is started with is for the items that no rule of a team knows. A rule knows
/// better where an item lives, and the workflow of the bridge is for a rule that says none.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn an_item_that_no_rule_knows_goes_where_its_bridge_says() {
    let rules = json!([
        automation("mends", "bug", "shop", "fix"),
        default_for("shop")
    ]);
    let server = Server::managed(&[("checkout", &["shop", "mobile"], rules)]).await;
    let sent = |number: u8, labels: &[&str]| {
        let to = json!({ "project_id": "mobile", "workflow": "review" });
        with_target(numbered(item(labels), number), to)
    };
    let asks = |number: u8, asked: Value| commanded(sent(number, &["docs"]), asked, true);
    for (sent, place) in [
        (sent(1, &["docs"]), "mobile review started"),
        (sent(2, &["bug"]), "shop fix started"),
        (sent(3, &["shop"]), "shop review started"),
        (asks(4, json!({})), "mobile review started"),
        (asks(5, json!({ "workflow": "fix" })), "mobile fix started"),
        (asks(6, json!({ "project": "shop" })), "shop review started"),
    ] {
        assert_eq!(server.goes(&sent).await, [place]);
    }

    // The team it says is the one of its project, and of no other.
    let teams = [
        ("checkout", &["shop", "mobile"][..], json!([])),
        ("growth", &["shop"], json!([])),
    ];
    let server = Server::managed(&teams).await;
    let to = json!({ "workspace": "growth", "project_id": "shop", "workflow": "fix" });
    let event = with_target(item(&["docs"]), to);
    let in_mobile = commanded(event.clone(), json!({ "project": "mobile" }), true);
    for (sent, team, place) in [
        (event, "growth", "shop fix started"),
        (in_mobile, "checkout", "mobile fix started"),
    ] {
        let answer = server.sends(&sent).await.unwrap();
        assert_eq!(places(&answer), [place]);
        assert_eq!(answer["runs"][0]["workspace"], team);
    }
}

/// A rule says where an item lives. Somebody who may not start work there gets it started nowhere
/// else, because nobody would know why it went there.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn an_item_of_a_project_somebody_may_not_run_goes_to_no_other() {
    let rules = json!([automation("mends", "bug", "shop", "fix")]);
    let server = Server::managed(&[("checkout", &["shop", "mobile"], rules)]).await;
    let only_mobile = json!([{ "subject": "ana", "project": "mobile", "access": "run" }]);
    server
        .changes_the_team(|team| team["members"] = only_mobile)
        .await;
    let to_mobile = json!({ "project_id": "mobile", "workflow": "fix" });
    let event = with_target(item(&["bug"]), to_mobile);
    let command = commanded(event.clone(), json!({}), true);
    for sent in [event, command] {
        let refused = server.sends(&sent).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::Forbidden);
        assert_eq!(refused.rule.as_deref(), Some("workspace_access"));
    }
    assert_eq!(server.runs().await, 0);
}

/// Whoever writes a command says what to run, and a rule for something else still says where the
/// item lives. It counts when no team knows better, and only where the workflow is.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/routing.rs`
#[tokio::test]
async fn a_rule_for_another_workflow_still_says_where_an_item_lives() {
    let mends = || json!([automation("mends", "bug", "shop", "fix")]);
    let server = Server::managed(&[("checkout", &["shop", "mobile"], mends())]).await;
    let of_mobile = server.tmp.path().join("mobile/.yunta/workflows/docs.yaml");
    std::fs::write(of_mobile, WAITS).unwrap();
    let asks = |workflow: &str| {
        let asked = json!({ "workflow": workflow });
        commanded(for_the_teams(item(&["bug"])), asked, true)
    };
    assert_eq!(server.goes(&asks("review")).await, ["shop review started"]);
    let not_there = server.sends(&asks("docs")).await.unwrap_err();
    assert_eq!(not_there.rule.as_deref(), Some("workspace_access"));

    let mut takes_anything = default_for("shop");
    takes_anything["conditions"]["labels"] = json!(["bug"]);
    let teams = [
        ("checkout", &["shop"][..], mends()),
        ("growth", &["shop"], json!([takes_anything])),
    ];
    let server = Server::managed(&teams).await;
    let knows_better = server.sends(&asks("review")).await.unwrap();
    assert_eq!(places(&knows_better), ["shop review started"]);
    assert_eq!(knows_better["runs"][0]["workspace"], "growth");
}

/// The rule that knows the workflow leads where ana may not start work. One for another workflow does
/// not take the item elsewhere, because nobody would know why it went there.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/routing.rs`
#[tokio::test]
async fn a_rule_for_another_workflow_is_no_way_around_the_one_that_knows() {
    let reviews = json!([automation("reviews", "bug", "shop", "review")]);
    let mends = json!([automation("mends", "bug", "mobile", "fix")]);
    let teams = [
        ("checkout", &["shop", "mobile"][..], reviews),
        ("growth", &["mobile"], mends),
    ];
    let server = Server::managed(&teams).await;
    let only_mobile = json!([{ "subject": "ana", "project": "mobile", "access": "run" }]);
    server
        .changes_the_team(|team| team["members"] = only_mobile)
        .await;

    let on_the_item = commanded(
        for_the_teams(item(&["bug"])),
        json!({ "workflow": "review" }),
        true,
    );
    let refused = server.sends(&on_the_item).await.unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("workspace_access"));
    let in_words = json!({
        "workflow": "review", "request": "Look at the cart", "labels": ["bug"],
        "idempotency_key": "one", "on_behalf_of": { "account": "ana-t" },
    });
    let refused = server.call(&bridge(None), "work.submit", in_words).await;
    assert_eq!(
        refused.unwrap_err().rule.as_deref(),
        Some("workspace_access")
    );
    assert_eq!(server.runs().await, 0);
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn every_workflow_the_rules_of_an_app_name_gets_a_run_or_a_reason() {
    let rules = json!([
        automation("mends", "bug", "shop", "fix"),
        automation("mends-too", "bug", "shop", "fix"),
        automation("reads", "bug", "shop", "review"),
    ]);
    let server = Server::managed(&[("checkout", &["shop"], rules)]).await;
    let answer = server.sends(&for_the_teams(item(&["bug"]))).await.unwrap();
    assert_eq!(places(&answer), ["shop fix started", "shop review started"]);
    let inputs = server.inputs(&answer, 0).await;
    assert_eq!(inputs["automation_rule"], "mends,mends-too");
    let inputs = server.inputs(&answer, 1).await;
    assert_eq!(inputs["automation_rule"], "reads");
    server.closes(&answer).await;

    let in_shop = json!({ "project": "shop" });
    let in_shop = commanded(for_the_teams(item(&["bug"])), in_shop, true);
    let answer = server.sends(&another(&in_shop)).await.unwrap();
    assert_eq!(places(&answer), ["shop fix started", "shop review started"]);
    server.closes(&answer).await;

    std::fs::remove_file(server.tmp.path().join("shop/.yunta/workflows/review.yaml")).unwrap();
    let answer = server.sends(&in_shop).await.unwrap();
    assert_eq!(
        places(&answer),
        ["shop fix started", "shop review not_found"]
    );
    let audited = server.audited().await;
    assert!(
        audited.contains(&"not_found: checkout shop review".to_owned()),
        "{audited:?}"
    );
}
