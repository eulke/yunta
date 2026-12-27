//! A server with workspaces, where work belongs to teams: what somebody can ask for from a channel,
//! by a command or by a mention, and that only they read what comes of it.

use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge::RunningBridge;
use yunta_bridge_slack::{start_with_clock, SlackApiClient};
use yunta_domain::event::{RunStatus, Surface};
use yunta_domain::id::{BridgeName, RunId};
use yunta_protocol::methods::{EventsSinceParams, Role};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::outbox::Readers;
use yunta_testkit::parity::until;

use crate::support::{
    admin, commit_project, config, connect, link, open_server, relay, At, Slack, SlackApi,
};

const REVIEW_WF: &str = r#"version: 1
description: Review billing and checkout changes
inputs: {review: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#;

const RETRY_FIX_WF: &str = r#"version: 1
description: Fix webhook retry backoff timeouts
inputs: {review: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#;

const RECONCILE_OP_WF: &str = r#"version: 1
inputs:
  request: {type: text, required: false}
  order-id: {type: text, required: true}
  filter: {type: text, required: true}
  review: {type: bool, default: false}
outputs:
  ledger-ref: inputs.order-id
  filter-ref: inputs.filter
  internal-secret: "'vault-only-secret'"
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#;

/// A project of the server, by its name and its workflows. The first is the one it is opened in.
type Project = (&'static str, &'static [(&'static str, &'static str)]);

const REVIEWED: &[(&str, &str)] = &[("review", REVIEW_WF)];

const ALICE: At = At::channel("U1");
const BOB: At = At::channel("U2");
/// Whoever is linked to nobody.
const OUTSIDER: At = At::channel("U_OUTSIDER");

/// The answer to whoever asks for something that is not there for them.
const UNAVAILABLE: &str =
    "This request is unavailable here. Check the workspace, channel and your access in Yunta.";

/// A server with these projects behind the bridge of a Slack, whose accounts `U1` and `U2` of `T1`
/// are of alice and of bob. It has no workspace until a test saves one.
struct Teams {
    folder: TempDir,
    dispatcher: Arc<Dispatcher>,
    remote: RemoteServer,
    slack: Slack,
    api: SlackApi,
    client: SlackApiClient,
    bridge: RunningBridge,
}

impl Teams {
    async fn start(projects: &[Project]) -> Self {
        let folder = TempDir::new().unwrap();
        for (project, workflows) in projects {
            let written: Vec<_> = workflows
                .iter()
                .map(|(name, text)| (format!(".yunta/workflows/{name}.yaml"), *text))
                .collect();
            let mut files = vec![
                (".yunta/config.yaml", "version: 1\n"),
                ("README.md", "# Service\n"),
            ];
            files.extend(written.iter().map(|(file, text)| (file.as_str(), *text)));
            commit_project(&folder.path().join(project), &files);
        }
        let dispatcher = open_server(folder.path(), "default");
        for (name, _) in projects.iter().filter(|(name, _)| *name != "default") {
            let project = json!({"name": name, "path": folder.path().join(name)});
            admin(&dispatcher, "project.add", project).await;
        }
        for (account, person) in [("T1/U1", "alice"), ("T1/U2", "bob")] {
            link(&dispatcher, account, person);
        }
        let (api, client) = SlackApi::start().await;
        Self::with(folder, dispatcher, Slack::new(), api, client).await
    }

    async fn with(
        folder: TempDir,
        dispatcher: Arc<Dispatcher>,
        slack: Slack,
        api: SlackApi,
        client: SlackApiClient,
    ) -> Self {
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&dispatcher));
        let remote = remote.await.unwrap();
        let connection = connect(&remote.local_addr().to_string(), &relay(&dispatcher)).await;
        let config = yunta_bridge_slack::SlackBridgeConfig {
            default_channel: "C_PUBLIC".into(),
            ..config()
        };
        let bridge = start_with_clock(config, connection, Some(client.clone()), slack.clock());
        Self {
            bridge: bridge.await.unwrap(),
            folder,
            dispatcher,
            remote,
            slack,
            api,
            client,
        }
    }

    /// The same server and the same bridge, started again on what they left.
    async fn restart(self) -> Self {
        let Self {
            folder,
            dispatcher,
            remote,
            slack,
            api,
            client,
            bridge,
        } = self;
        bridge.stop().await;
        remote.stop().await;
        drop(dispatcher);
        let dispatcher = open_server(folder.path(), "default");
        Self::with(folder, dispatcher, slack, api, client).await
    }

    async fn save(&self, workspace: Value) {
        let workspace = json!({"workspace": workspace});
        admin(&self.dispatcher, "workspace.save", workspace).await;
    }

    /// What `by` alone reads after they type `/yunta <text>`.
    async fn says(&self, by: At<'_>, trigger: &str, text: &str) -> String {
        let (status, answer) = self.slack.command(&self.bridge, by, trigger, text).await;
        assert_eq!(status, 200, "{text}: {answer}");
        assert_eq!(answer["response_type"], "ephemeral", "{answer}");
        answer["text"].as_str().unwrap().to_owned()
    }

    /// What `by` alone reads after they mention the bridge with `text` at the time `ts`, in the
    /// thread they write in or else in the one that their message begins.
    async fn mentions(&self, by: At<'_>, ts: &str, text: &str) -> String {
        let (status, answer) = self.slack.mentions(&self.bridge, by, ts, text).await;
        assert_eq!(status, 200, "{text}: {answer}");
        assert_eq!(answer["delivered"], true, "{answer}");
        let told = self.api.private();
        assert_eq!(told["user"], by.user, "{told}");
        assert_eq!(told["channel"], by.channel, "{told}");
        let thread = Some(by.thread).filter(|thread| !thread.is_empty());
        assert_eq!(told["thread_ts"], thread.unwrap_or(ts), "{told}");
        told["text"].as_str().unwrap().to_owned()
    }

    /// What the web gives `person`, who may do there what `role` does.
    async fn web(&self, person: &str, role: Role, method: &str, params: Value) -> Value {
        let person = AuthContext::remote_principal(person.into(), role, None);
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let answer = self
            .dispatcher
            .handle_with_auth(request, Surface::Web, &person);
        let answer = answer.await;
        assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
        answer.result.unwrap()
    }

    /// The item `id` as `person` finds it in the web.
    async fn item(&self, person: &str, role: Role, id: &str) -> Value {
        let found = self.web(person, role, "work.list", json!({"target": id}));
        found.await["items"][0].clone()
    }

    /// Stops all of it. No test here has anything to say to a whole channel.
    async fn stop(self) {
        assert_eq!(self.api.public(), [Value::Null; 0]);
        self.bridge.stop().await;
        self.remote.stop().await;
    }
}

/// The rule by which a channel gives a project, and a workflow when there is one.
fn rule_of(channel: &str, id: &str, pattern: &str, project: &str, workflow: Option<&str>) -> Value {
    let mut rule = json!({
        "id": id, "source": "slack", "pattern": pattern, "project": project,
        "conditions": {"facts": {"channel": channel}},
    });
    if let Some(workflow) = workflow {
        rule["workflow"] = json!(workflow);
    }
    rule
}

fn member(person: &str, project: &str) -> Value {
    json!({"subject": person, "project": project, "access": "run"})
}

/// The id of the item that `receipt` is of.
fn id_in(receipt: &str) -> String {
    let (_, id) = receipt.split_once("/yunta status ").unwrap();
    id.trim().to_owned()
}

/// Fails when `text` has any of `hidden`.
fn hides(text: &str, hidden: &[&str]) {
    for hidden in hidden {
        assert!(!text.contains(hidden), "Slack reads `{hidden}`: {text}");
    }
}

/// What a mention asks for follows the rules of the channel and waits for a confirmation. One that no
/// rule takes gets suggestions, which start nothing. Whoever wrote it reads the answer, in its
/// thread, and never of a project they may not see.
///
/// Reached by: `crates/server/src/dispatch/routing.rs`, `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/bridges.rs`, `crates/domain/src/routing.rs`
#[tokio::test]
async fn signed_slack_mentions_reply_privately_resolve_threads_and_hide_private_projects() {
    let teams = Teams::start(&[
        (
            "default",
            &[("review", REVIEW_WF), ("retry-fix", RETRY_FIX_WF)],
        ),
        ("billing", REVIEWED),
        ("restricted", REVIEWED),
    ])
    .await;
    let retries = rule_of(
        "T1/C1",
        "slack-retry",
        "*retry*",
        "default",
        Some("retry-fix"),
    );
    teams
        .save(json!({
            "id": "store", "name": "Store",
            "projects": ["default", "billing", "restricted"],
            "members": [member("alice", "default"), member("alice", "billing")],
            "automations": [retries],
        }))
        .await;

    let listed = teams
        .mentions(ALICE, "1700000010.000100", "workflows")
        .await;
    assert!(
        listed.contains("retry-fix") && listed.contains("billing"),
        "{listed}"
    );
    hides(&listed, &["restricted"]);

    let asked = "1700000020.000100";
    let ready = teams
        .mentions(ALICE, asked, "Cap webhook retry backoff at 30s")
        .await;
    assert!(ready.contains("retry-fix"), "{ready}");
    assert!(ready.contains("/yunta start "), "{ready}");
    let status = teams
        .mentions(ALICE.thread(asked), "1700000021.000100", "status")
        .await;
    assert!(status.contains("retry-fix"), "{status}");

    let suggested = teams
        .mentions(ALICE, "1700000030.000100", "Review billing invoice totals")
        .await;
    assert!(suggested.contains("read-only suggestions"), "{suggested}");
    assert!(suggested.contains("billing"), "{suggested}");
    hides(&suggested, &["restricted"]);

    let listed = teams.says(ALICE, "sl-1", "workflows").await;
    assert!(listed.contains("retry-fix"), "{listed}");
    hides(&listed, &["restricted"]);
    let suggested = teams
        .says(ALICE, "sl-2", "diagnose webhook retry backoff")
        .await;
    assert!(suggested.contains("retry-fix"), "{suggested}");
    hides(&suggested, &["restricted"]);
    teams.stop().await;
}

/// Somebody whose account is linked to nobody reads which account an administrator has to link, and
/// nothing of any team, whatever they ask for and however they ask it. The id of a person is not
/// theirs in another workspace of Slack, so the same id there is somebody else.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/protocol/src/bridges.rs`
#[tokio::test]
async fn somebody_who_is_not_linked_reads_how_to_be_and_nothing_of_a_team() {
    let teams = Teams::start(&[("default", REVIEWED)]).await;
    teams
        .save(json!({
            "id": "store", "name": "Store", "projects": ["default"],
            "members": [member("alice", "default")],
            "automations": [rule_of("T1/C1", "support", "*", "default", None)],
        }))
        .await;
    let mine = teams.says(ALICE, "mine", "run review Check totals").await;
    let mine = id_in(&mine);

    let elsewhere = At {
        team: "T2",
        ..ALICE
    };
    for (somebody, account) in [(OUTSIDER, "T1/U_OUTSIDER"), (elsewhere, "T2/U1")] {
        let named = format!("`{account}`");
        for (nth, asked) in [
            "run review Check totals",
            "request reconcile Check totals",
            "workflows",
            "diagnose Check totals",
            &format!("status {mine}"),
            &format!("start {mine}"),
        ]
        .into_iter()
        .enumerate()
        {
            let told = teams
                .says(somebody, &format!("{account}-{nth}"), asked)
                .await;
            assert!(told.contains(&named), "{asked}: {told}");
            assert!(told.contains("yunta identity link"), "{asked}: {told}");
            hides(&told, &["store", "Store", "default", &mine]);
        }
        for (nth, asked) in ["workflows", "Check totals", "status"]
            .into_iter()
            .enumerate()
        {
            let ts = format!("170000000{nth}.000100");
            let told = teams.mentions(somebody, &ts, asked).await;
            assert!(told.contains(&named), "{asked}: {told}");
            hides(&told, &["store", "Store", "default", &mine]);
        }
    }
    assert_eq!(teams.dispatcher.engine().list_runs().unwrap(), []);
    teams.stop().await;
}

/// A channel gives a project by a rule, and then a request needs to say only what to do. Where no
/// rule does and the person may run nowhere, they read what a rule for that channel asks for, which
/// is how an administrator writes it: with it, the same request finds its project.
///
/// Reached by: `crates/server/src/dispatch/routing.rs`, `crates/domain/src/routing.rs`
#[tokio::test]
async fn a_channel_without_a_rule_names_the_text_that_a_rule_asks_for() {
    let teams = Teams::start(&[("default", REVIEWED), ("billing", REVIEWED)]).await;
    let store = |people: Vec<Value>, rules: Vec<Value>| {
        json!({
            "id": "store", "name": "Store", "projects": ["default", "billing"],
            "members": people, "automations": rules,
        })
    };
    teams
        .save(store(vec![member("carol", "default")], vec![]))
        .await;
    let ask = "run review Check totals";
    let told = teams.says(ALICE, "nowhere", ask).await;
    assert!(told.starts_with(UNAVAILABLE), "{told}");
    assert!(told.contains("the fact `channel` with `T1/C1`"), "{told}");
    hides(&told, &["store", "Store", "default", "billing"]);
    let mentioned = teams
        .mentions(ALICE, "1700000010.000100", "Check totals")
        .await;
    assert_eq!(mentioned, told);

    let people = || vec![member("alice", "default"), member("alice", "billing")];
    let revised = async |rules: Vec<Value>| {
        let listed = admin(&teams.dispatcher, "workspace.list", json!({})).await;
        let mut workspace = store(people(), rules);
        workspace["revision"] = listed["items"][0]["revision"].clone();
        teams.save(workspace).await;
    };
    revised(vec![]).await;
    let choices = teams.says(ALICE, "either", ask).await;
    assert!(choices.contains("/yunta select "), "{choices}");
    revised(vec![rule_of("T1/C1", "support", "*", "billing", None)]).await;
    let ready = teams.says(ALICE, "ruled", ask).await;
    assert!(
        ready.contains("billing · review") && ready.contains("/yunta start "),
        "{ready}"
    );
    let no_workflow = teams.says(ALICE, "no-workflow", "run --prompt Check").await;
    assert!(no_workflow.contains("/yunta workflows"), "{no_workflow}");
    teams.stop().await;
}

/// Somebody who may run in two teams is asked which one a request is for, with the command for each,
/// which is taken as it is. So are the words of a mention, where the first is no workflow.
///
/// Reached by: `crates/bridge/src/refusal.rs`, `crates/server/src/dispatch/routing.rs`
#[tokio::test]
async fn a_person_of_two_teams_is_asked_which_with_commands_that_work() {
    let teams = Teams::start(&[("default", REVIEWED), ("billing", REVIEWED)]).await;
    for (id, project) in [("store", "default"), ("finance", "billing")] {
        let carts = format!("{id}-carts");
        teams
            .save(json!({
                "id": id, "name": id, "projects": [project],
                "members": [member("alice", project)],
                "automations": [
                    rule_of("T1/C1", id, "*", project, None),
                    rule_of("T1/C1", &carts, "*cart*", project, Some("review")),
                ],
            }))
            .await;
    }
    let offered = |question: &str, team: &str| {
        let mut lines = question.lines();
        let start = format!("- `{team}`: `/yunta ");
        let line = lines.find_map(|line| line.strip_prefix(&start));
        let line = line.unwrap_or_else(|| panic!("no command for {team}: {question}"));
        line.trim_end_matches('`').to_owned()
    };
    let asked = teams
        .says(ALICE, "which", "run review Fix <the> totals & more")
        .await;
    for (team, project) in [("store", "default"), ("finance", "billing")] {
        // Slack writes these three for whoever reads, and gives them back as they were typed.
        let command = offered(&asked, team)
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        let ready = teams.says(ALICE, team, &command).await;
        let place = format!("Workspace {team} · {project} · review");
        assert!(ready.contains(&place), "{command}: {ready}");
        let item = teams.item("alice", Role::Runner, &id_in(&ready)).await;
        assert_eq!(item["request"], "Fix <the> totals & more", "{command}");
    }

    let words = "check the cart's totals";
    let asked = teams.mentions(ALICE, "1700000010.000100", words).await;
    let command = offered(&asked, "finance");
    let ready = teams.says(ALICE, "mentioned", &command).await;
    let place = "Workspace finance · billing · review";
    assert!(ready.contains(place), "{command}: {ready}");
    let item = teams.item("alice", Role::Runner, &id_in(&ready)).await;
    assert_eq!(item["request"], words, "{command}");
    teams.stop().await;
}

/// A request for the operation of another team says its inputs, and Slack reads neither them nor
/// what comes of them: the team that owns it reads the first, and whoever asked reads the second, in
/// Yunta. A wrong input is answered with how to write it, without what they wrote.
///
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/bridge/src/command_words.rs`
#[tokio::test]
async fn signed_slack_operation_inputs_execute_contract_and_redact_rejections() {
    let teams = Teams::start(&[
        ("default", REVIEWED),
        ("billing", REVIEWED),
        ("ledger", &[("check-order", RECONCILE_OP_WF)]),
    ])
    .await;
    teams
        .save(json!({
            "id": "checkout", "name": "Checkout", "projects": ["default", "billing"],
            "members": [
                member("alice", "default"), member("alice", "billing"), member("bob", "default"),
            ],
        }))
        .await;
    teams
        .save(json!({
            "id": "finance", "name": "Finance", "projects": ["ledger"],
            "members": [{"subject": "treasurer", "project": "ledger", "access": "approve"}],
            "operations": [{
                "name": "reconcile", "project": "ledger", "workflow": "check-order",
                "consumers": ["checkout"], "inputs": ["order-id", "filter"],
                "outputs": ["ledger-ref", "filter-ref"],
            }],
        }))
        .await;
    let of_finance = [
        "finance",
        "ledger",
        "check-order",
        "vault-only-secret",
        "treasurer",
    ];

    let wrong = [
        (
            "request reconcile --input SECRET_NO_EQUALS Check totals",
            "--input KEY=VALUE",
            "SECRET_NO_EQUALS",
        ),
        (
            "request reconcile --input BAD_KEY=SECRET_KEYVAL Check totals",
            "--input KEY=VALUE",
            "SECRET_KEYVAL",
        ),
        (
            "request reconcile --input order-id= Check totals",
            "non-empty",
            "order-id",
        ),
        (
            r#"request reconcile --input "order-id=   " Check totals"#,
            "non-empty",
            "order-id",
        ),
        (
            "request reconcile --input =SECRET_BLANK_KEY Check totals",
            "non-empty",
            "SECRET_BLANK_KEY",
        ),
        (
            "request reconcile --input order-id=SECRET_ONE --input order-id=SECRET_TWO Check totals",
            "only once",
            "SECRET_ONE",
        ),
        (
            "run review --project default --input order-id=SECRET_NON_OP Check totals",
            "--operation",
            "SECRET_NON_OP",
        ),
        (
            r#"request reconcile --input order-id="SECRET_UNCLOSED Check totals"#,
            "quotation marks",
            "SECRET_UNCLOSED",
        ),
        ("request reconcile Check totals", "--input KEY=VALUE", "order-id"),
        (
            "request reconcile --input order-id=SECRET_ORD --input filter=ok --input extra=SECRET_EXTRA Check totals",
            "--input KEY=VALUE",
            "SECRET_ORD",
        ),
    ];
    for (nth, (command, hint, secret)) in wrong.into_iter().enumerate() {
        let told = teams.says(ALICE, &format!("wrong-{nth}"), command).await;
        assert!(told.contains(hint), "{command}: {told}");
        let written = ["BAD_KEY", "SECRET_TWO", "SECRET_EXTRA", "extra", "filter"];
        hides(&told, &[secret]);
        hides(&told, &written);
        hides(&told, &of_finance);
    }

    let outsider = "request reconcile --input order-id=SECRET_OUTSIDER --input filter=a=b Check";
    let told = teams.says(OUTSIDER, "outsider", outsider).await;
    hides(&told, &["SECRET_OUTSIDER", "checkout", "reconcile"]);
    hides(&told, &of_finance);
    let unknown = "request secret-op --input order-id=SECRET_UNKNOWN Check totals";
    let told = teams.says(ALICE, "unknown", unknown).await;
    assert!(told.contains("unavailable"), "{told}");
    hides(&told, &["SECRET_UNKNOWN", "secret-op", "--input"]);
    let nothing = teams.web("alice", Role::Runner, "work.list", json!({}));
    assert_eq!(nothing.await["items"], json!([]));

    // The team that owns the operation takes the request and starts its run.
    let accepts = async |id: &str| {
        let web = |method, params| teams.web("treasurer", Role::Approver, method, params);
        let accepts = json!({"id": id, "action": "accept"});
        let run = web("work.respond", accepts).await["run_id"].clone();
        let read = web("run.get", json!({"run_id": run})).await;
        let decision = read["decisions"][0]["id"].clone();
        let answer = json!({"run_id": run, "decision_id": decision, "option": "approve-run"});
        web("decision.resolve", answer).await;
    };
    let thread = "1700000100.000100";
    let asked =
        r#"request reconcile --input order-id="ORD 42" --input filter="a=b=c" Check totals"#;
    let told = teams.says(ALICE.thread(thread), "asks", asked).await;
    let requested = "Workspace checkout · operation reconcile";
    assert!(told.contains(requested), "{told}");
    assert!(told.contains("owning team"), "{told}");
    let values = ["ORD 42", "a=b=c"];
    hides(&told, &values);
    hides(&told, &of_finance);
    let id = id_in(&told);
    let owned = teams.item("treasurer", Role::Approver, &id).await;
    let inputs = json!({"order-id": "ORD 42", "filter": "a=b=c"});
    assert_eq!(owned["operation_inputs"], inputs);
    let pending = teams.item("alice", Role::Runner, &id).await;
    let of_the_owner = pending.get("operation_inputs");
    assert!(
        of_the_owner.is_none_or(|inputs| *inputs == json!({})),
        "{pending}"
    );
    accepts(&id).await;

    let typed = teams.says(ALICE, "status", &format!("status {id}")).await;
    let mentioned = teams
        .mentions(ALICE.thread(thread), "1700000101.000100", "status")
        .await;
    for told in [typed, mentioned] {
        assert!(told.contains("Finished."), "{told}");
        hides(&told, &values);
        hides(&told, &of_finance);
    }
    let finished = teams.item("alice", Role::Runner, &id).await;
    assert_eq!(finished["status"], "finished");
    let outputs = json!({"ledger-ref": "ORD 42", "filter-ref": "a=b=c"});
    assert_eq!(finished["outputs"], outputs);
    let of_bob = teams.says(BOB, "bob", &format!("status {id}")).await;
    assert_eq!(of_bob, UNAVAILABLE);

    // Work of a project of theirs that waits for the operation.
    let asked = r#"run review --project default --operation reconcile --input 'order-id=ORD 99' --input=filter="currency=USD&region=eu-west" Check dependent order"#;
    let told = teams.says(ALICE, "depends", asked).await;
    let requested = "Workspace checkout · default · review · operation reconcile";
    assert!(told.contains(requested), "{told}");
    assert!(told.contains("owning team"), "{told}");
    let id = id_in(&told);
    accepts(&id).await;
    let ready = teams.says(ALICE, "ready", &format!("status {id}")).await;
    assert!(ready.contains(&format!("/yunta start {id}")), "{ready}");
    let started = teams.says(ALICE, "starts", &format!("start {id}")).await;
    assert!(started.contains("Run "), "{started}");
    for told in [told, ready, started] {
        hides(&told, &["ORD 99", "currency=USD&region=eu-west"]);
        hides(&told, &of_finance);
    }
    let outputs = json!({"ledger-ref": "ORD 99", "filter-ref": "currency=USD&region=eu-west"});
    let started = teams.item("alice", Role::Runner, &id).await;
    assert_eq!(started["outputs"], outputs);

    let ordinary = "run review --project billing Check ordinary totals";
    let ready = teams.says(ALICE, "ordinary", ordinary).await;
    assert!(
        ready.contains("billing") && ready.contains("/yunta start "),
        "{ready}"
    );
    teams.stop().await;
}

/// The item of a thread is found there also after it became an initiative and after everything
/// started again. Nobody else reads of it, in that thread or by its id.
///
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/initiative_ops.rs`
#[tokio::test]
async fn signed_slack_source_continuity_persists_across_initiative_promotion_and_restart() {
    let teams = Teams::start(&[("default", REVIEWED), ("mobile", REVIEWED)]).await;
    teams
        .save(json!({
            "id": "checkout", "name": "Checkout", "projects": ["default", "mobile"],
            "members": [
                member("alice", "default"), member("alice", "mobile"), member("bob", "default"),
            ],
            "automations": [
                rule_of("T1/C1", "support", "*", "default", None),
                rule_of("T1/C1", "slack-review", "*checkout*", "default", Some("review")),
            ],
        }))
        .await;

    let origin = "1700000200.000100";
    let submitted = teams
        .mentions(ALICE, origin, "Review checkout totals")
        .await;
    let place = "Workspace checkout · default · review";
    assert!(submitted.contains(place), "{submitted}");
    let id = id_in(&submitted);
    let spec = json!({
        "id": "checkout-review",
        "description": "Coordinate checkout review across default and mobile",
        "stages": [
            {"id": "web", "project_id": "default", "workflow": "review", "inputs": {"review": "true"}},
            {"id": "app", "project_id": "mobile", "workflow": "review", "after": ["web"]},
        ],
    });
    let web = |method, params| teams.web("alice", Role::Runner, method, params);
    web("initiative.define", json!({"spec": spec})).await;
    let starts = json!({"id": "checkout-review", "workspace": "checkout", "work_item": id});
    web("initiative.start", starts).await;

    let follows = async |teams: &Teams, round: &str| {
        let ts = format!("170000020{round}.000100");
        for told in [
            teams.mentions(ALICE.thread(origin), &ts, "status").await,
            teams.says(ALICE, &ts, &format!("status {id}")).await,
        ] {
            let running = "Running. Initiative checkout-review.";
            assert!(told.contains(running), "{told}");
            assert!(told.contains(&format!("/yunta status {id}")), "{told}");
        }
    };
    follows(&teams, "1").await;
    let teams = teams.restart().await;
    follows(&teams, "2").await;

    let of_bob = teams.says(BOB, "bob", &format!("status {id}")).await;
    assert_eq!(of_bob, UNAVAILABLE);
    for (nth, somebody) in [BOB, OUTSIDER].into_iter().enumerate() {
        let ts = format!("170000030{nth}.000100");
        let told = teams.mentions(somebody.thread(origin), &ts, "status").await;
        hides(&told, &["checkout-review", "checkout", "mobile", &id]);
    }
    teams.stop().await;
}

/// A request from Slack goes only where the person who wrote it may run, whichever channel they
/// write it in, and a project that they may not see reads like one that is not there. It starts when
/// they confirm it, once. The bridge hears what the runs of teams do and says none of it, neither in
/// the channel that hears of other runs.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/work.rs`, `crates/domain/src/workspaces.rs`
#[tokio::test]
async fn workspace_intake_confirms_privately_without_posting_to_the_default_channel() {
    let teams = Teams::start(&[
        ("default", REVIEWED),
        ("billing", REVIEWED),
        ("restricted", REVIEWED),
    ])
    .await;
    // Before the server has any workspace, a request goes as on one without them.
    let before = teams.says(OUTSIDER, "before", "run review --project restricted Check");
    assert_eq!(before.await, UNAVAILABLE);
    teams
        .save(json!({
            "id": "store", "name": "Store", "projects": ["default", "billing", "restricted"],
            "members": [
                member("alice", "default"), member("alice", "billing"), member("bob", "default"),
            ],
        }))
        .await;
    teams
        .save(json!({
            "id": "finance", "name": "Finance", "projects": ["restricted"],
            "members": [{"subject": "owner", "project": "restricted", "access": "approve"}],
            "operations": [{
                "name": "reconcile", "project": "restricted", "workflow": "review",
                "consumers": ["store"],
            }],
        }))
        .await;
    let alice = async |trigger: &str, text: &str| teams.says(ALICE, trigger, text).await;

    let in_thread = ALICE.thread("1700000000.000101");
    let submit = "run review --workspace store Check billing totals";
    let submitted = teams
        .slack
        .command(&teams.bridge, in_thread, "submit", submit);
    let (_, choices) = submitted.await;
    // A name of a project or of a branch is no format of Slack.
    assert_eq!(choices["mrkdwn"], false, "{choices}");
    let choices = choices["text"].as_str().unwrap();
    assert!(
        choices.contains("mentions billing") && choices.contains("default"),
        "{choices}"
    );
    hides(choices, &["restricted", "/yunta start"]);
    let again = teams.says(in_thread, "submit", submit).await;
    assert_eq!(again, choices, "Slack sent the command twice");
    let (_, id) = choices.split_once("/yunta select ").unwrap();
    let id = id.split_whitespace().next().unwrap();
    let elsewhere = At {
        channel: "C2",
        ..ALICE
    };
    let elsewhere = teams.says(elsewhere, "elsewhere", submit).await;
    assert!(elsewhere.contains("mentions billing"), "{elsewhere}");

    let nowhere = alice("nowhere", "run review --project nowhere Check totals").await;
    assert!(nowhere.starts_with(UNAVAILABLE), "{nowhere}");
    for (trigger, hidden) in [
        ("hidden", "run review --project restricted Check totals"),
        ("wrong", "run review --workspace finance Check totals"),
        ("no-team", "run review --workspace nothing Check totals"),
    ] {
        assert_eq!(alice(trigger, hidden).await, nowhere, "{hidden}");
    }
    let selects = |project: &str| format!("select {id} {project}");
    let of_bob = teams.says(BOB, "bob", &selects("default")).await;
    assert_eq!(of_bob, UNAVAILABLE);
    assert_eq!(
        alice("restricted", &selects("restricted")).await,
        UNAVAILABLE
    );

    let ready = alice("pick", &selects("default")).await;
    assert!(ready.contains(&format!("/yunta start {id}")), "{ready}");
    assert!(
        ready.contains("Local repository") && ready.contains("Write scope"),
        "{ready}"
    );
    hides(&ready, &[teams.folder.path().to_str().unwrap()]);
    let explicit = alice("explicit", "run --project billing review Check invoices").await;
    assert!(
        explicit.contains("billing") && explicit.contains("/yunta start"),
        "{explicit}"
    );
    let handoff = alice("request", "request reconcile Check the totals").await;
    assert!(handoff.contains("owning team"), "{handoff}");
    hides(&handoff, &["restricted"]);
    let combined = "run review --project default --operation reconcile Check totals";
    let combined = alice("combined", combined).await;
    assert!(
        combined.contains("owning team") && combined.contains("default"),
        "{combined}"
    );
    hides(&combined, &["restricted", "/yunta start"]);
    let dependent = id_in(&combined);
    let early = alice("too-early", &format!("start {dependent}")).await;
    assert_eq!(early, UNAVAILABLE);
    let declines = json!({"id": dependent, "action": "decline"});
    admin(&teams.dispatcher, "work.respond", declines).await;
    let declined = alice("declined", &format!("status {dependent}")).await;
    assert!(declined.contains("declined"), "{declined}");
    hides(&declined, &["restricted"]);
    let engine = teams.dispatcher.engine();
    assert_eq!(engine.list_runs().unwrap(), []);

    let started = alice("start", &format!("start {id}")).await;
    assert_eq!(alice("start", &format!("start {id}")).await, started);
    let runs = engine.list_runs().unwrap();
    assert_eq!(runs.len(), 1, "{started}");
    let run = &runs[0].id;
    assert!(started.contains(run.as_str()), "{started}");
    let starter = engine.events_for_run(run).unwrap()[0].actor.clone();
    assert_eq!(
        (starter.id.as_str(), starter.via),
        ("alice", Surface::Bridge)
    );
    assert_eq!(starter.relayed_by.as_deref(), Some("slack"));
    let target = runs[0].target.as_ref().unwrap();
    assert_eq!(target.workspace.as_deref(), Some("store"));
    assert_eq!(target.project_id, "default");
    assert_eq!(target.work_item.as_deref(), Some(id));

    let status = alice("status", &format!("--run {run} status")).await;
    assert!(status.contains(run.as_str()), "{status}");
    assert_eq!(teams.says(in_thread, "thread", "status").await, status);
    let of_bob = teams.says(BOB, "other", &format!("status {id}")).await;
    assert_eq!(of_bob, UNAVAILABLE);
    hides(&alice("no-thread", "status").await, &[run.as_str()]);
    let second = teams.says(in_thread, "second", submit).await;
    assert_ne!(second, choices);
    let several = teams.says(in_thread, "several", "status").await;
    assert!(several.contains("<work-id>"), "{several}");
    hides(&several, &[id]);

    let live = alice("stop", &format!("--run {run} stop")).await;
    assert!(
        live.contains("Open the run in Yunta") && live.contains("/yunta status"),
        "{live}"
    );
    let written = teams
        .slack
        .writes(&teams.bridge, in_thread, "EvStop", "/yunta stop")
        .await;
    assert_eq!(written.1["ignored"], "private_workspace");
    let clicked = teams
        .slack
        .clicks(&teams.bridge, in_thread, "1700000002.0001", "any", "any")
        .await;
    assert_eq!(clicked.1["ignored"], "private_workspace");
    assert_eq!(engine.get_run(run).unwrap().status, RunStatus::Waiting);

    hears(&teams, run).await;
    teams.stop().await;
}

/// Waits until the bridge read an event that `run` stopped.
async fn hears(teams: &Teams, run: &RunId) {
    let outbox = teams.dispatcher.outbox();
    let stopped = outbox.record_checked("run_stopped", run.clone(), json!({}));
    let stopped = stopped.unwrap();
    let bridge = BridgeName::parse("slack").unwrap();
    let readers = Readers::of(Some(&bridge), None);
    let reader = EventsSinceParams {
        since: None,
        reader: Some("bridge-slack".into()),
        limit: None,
    };
    until("the bridge reading the event", || {
        let left = outbox.since_filtered(&reader, &readers, |_| true).unwrap();
        left.events.is_empty() && left.next_cursor >= stopped
    })
    .await;
}
