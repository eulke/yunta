//! What `config.check` and `provider.status` say stops a launch is what refuses it: each check
//! reports the launch value's issues in the value's own words (code, message, fix), and a run
//! started anyway fails its launch with those issues. `provider.status` says all of them;
//! `config.check` says the ones an edit to a configuration layer fixes, and passes a
//! configuration that is right on a machine that lacks the CLI. The preflight's half of the same
//! rule is proven by the engine's `enterprise_runtime_contract`, except for the trust store,
//! whose issue all three checks say here, and a secret whose source gives no value, which the
//! preflight and `provider.status` say here. A start a caller requests goes no further: `run.start`
//! is refused by the launch report `run.preflight` gives, and starts no run. Every check the
//! engine's start makes before it writes a run, each rule of its gateway check among them, has
//! its issue in that report, and a refusal speaks for the policy's issue before any other.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::config::{HostConfig, KnownCli, LoadsPolicy};
use yunta_domain::event::{
    Actor, DecisionKind, DecisionResolutionHow, Event, EventBody, RunStatus, Surface,
};
use yunta_domain::id::{AgentName, GateId, OptionId, ProviderId, SecretName, Timestamp};
use yunta_domain::launch::{LaunchIssue, SecretIssue};
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_domain::policy::{ExecutionMode, OrgPolicy};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AuditExportPage, AuditExportParams, DecisionResolveParams, DecisionResolveResult,
    PolicySaveParams, PreflightMode, Role, RunPreflightParams, RunRequest, RunResumeResult,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{
    ExecutionAgentProfile, ExecutionFallback, ExecutionStep, LaunchIssueView, PreflightIssue,
    PreflightIssueKind, PreflightReport, ProviderStatusView, RunView, WorkflowCheckView,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_store::traits::EventStore as _;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_testkit::parity::until;

/// One issue as a reader sees it: code, message, fix.
type Said = (String, String, String);

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_780_000_000_000))
}

/// A repository whose `launch` workflow waits at a gate, then runs the agent node `work` as
/// `builder` (`claude`), and whose `ship` workflow does the same once it has its request and an
/// integer `count`. At most one run runs at a time.
struct Fixture {
    tmp: TempDir,
    engine: Arc<Engine>,
    disp: Dispatcher,
}

/// The repository's `.yunta/config.yaml`: the agent profile `builder` on `claude`, one run at a time.
const PROJECT_CONFIG: &str =
    "version: 1\nlimits:\n  parallel_runs: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n";

/// The repository's `launch` workflow: a gate, then the agent node `work` as `builder`.
const LAUNCH_WORKFLOW: &str = r#"version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  entry:
    kind: gate
    options:
      - id: go
        label: Go
  work:
    kind: agent
    after: [entry]
    prompt: Summarize the repository
    outputs:
      summary: text
"#;

/// The repository on a machine whose organization layer points `claude` at a binary that is not
/// installed.
fn fixture() -> Fixture {
    fixture_with("")
}

/// [`fixture`] with `claude_keys`, YAML lines at the indent of a provider's keys, added to the
/// organization layer's `claude` profile.
fn fixture_with(claude_keys: &str) -> Fixture {
    repository(Some(claude_keys))
}

/// The repository on a machine where `claude` launches: no organization layer points it
/// elsewhere.
fn launchable_fixture() -> Fixture {
    repository(None)
}

/// The repository, with the organization layer of [`fixture_with`] when `claude_keys` is given.
fn repository(claude_keys: Option<&str>) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    for dir in [
        &repo.join(".yunta/workflows"),
        &tmp.path().join("person"),
        &data,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(repo.join(".yunta/config.yaml"), PROJECT_CONFIG).unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/ship.yaml"),
        r#"version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
inputs:
  request: { type: text, required: true }
  count: { type: int, default: 1 }
nodes:
  entry:
    kind: gate
    options:
      - id: go
        label: Go
  work:
    kind: agent
    after: [entry]
    prompt: "Ship ${inputs.count} changes for ${inputs.request}"
    outputs:
      summary: text
"#,
    )
    .unwrap();
    std::fs::write(repo.join(".yunta/workflows/launch.yaml"), LAUNCH_WORKFLOW).unwrap();
    commits_all(&tmp, &repo);
    if let Some(claude_keys) = claude_keys {
        let missing: PathBuf = tmp.path().join("opt/claude");
        std::fs::write(
            data.join("org-config.yaml"),
            format!(
                "version: 1\nproviders:\n  claude:\n    cli: claude\n    command: [\"{}\"]\n{claude_keys}",
                missing.display()
            ),
        )
        .unwrap();
    }

    let fx = served(tmp);
    fx.engine
        .set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AutoFulfill,
            TestProviderTrace::new(),
        ));
    fx
}

/// Makes a repository of `folder`, with one commit of all it has.
fn commits_all(tmp: &TempDir, folder: &Path) {
    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join("git"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(folder, &["init", "-b", "main"]).unwrap();
    git.commit_all(folder, "initial").unwrap();
}

/// A daemon over the repository, the person layer and the data in `tmp`, whose sessions run the
/// CLIs of the account.
fn served(tmp: TempDir) -> Fixture {
    let engine = Arc::new(
        Engine::open(
            tmp.path().join("repo"),
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(
        Arc::clone(&engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();
    Fixture { tmp, engine, disp }
}

async fn call_rpc(disp: &Dispatcher, method: &str, params: Value) -> Value {
    rpc(disp, method, params)
        .await
        .unwrap_or_else(|err| panic!("{method}: {err:?}"))
}

async fn rpc(disp: &Dispatcher, method: &str, params: Value) -> Result<Value, ProtocolError> {
    let auth = AuthContext::local_admin("local-admin".to_string());
    let resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
            &auth,
        )
        .await;
    match resp.error {
        Some(err) => Err(err.data),
        None => Ok(resp.result.unwrap_or(Value::Null)),
    }
}

/// A draft inherits the personal ceiling. It cannot replace concurrent changes.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/domain/src/settings.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn preview_settings_preserves_the_saved_revision_and_effective_limits() {
    let fx = launchable_fixture();
    write(
        &fx,
        "person/config.yaml",
        "version: 1
limits: { parallel_runs: 2 }
network: { upstream_proxy: 'http://private:token@example.org:8000' }
secrets: { BUILD_KEY: { env: PRIVATE_SOURCE } }
",
    );
    save_policy(
        &fx,
        OrgPolicy {
            adoption_max_level: 1,
            ..OrgPolicy::default()
        },
    )
    .await;
    let get = || call_rpc(&fx.disp, "config.get", json!({"scope":"project"}));
    let current = get().await;
    let draft = call_rpc(
        &fx.disp,
        "config.edit",
        json!({
            "scope":"project","source":current["source"],
            "edits":[
                {"op":"set","path":["limits","parallel_runs"],"value":8},
                {"op":"set","path":["adoption","level"],"value":3}
            ]
        }),
    )
    .await;
    assert_eq!(draft["values"]["limits"]["parallel_runs"], 8);
    let fields = draft["fields"].as_array().unwrap();
    let field = fields
        .iter()
        .find(|f| f["path"] == json!(["limits", "parallel_runs"]))
        .unwrap();
    assert!(field["description"].as_str().unwrap().contains("Personal"));
    assert_eq!(field["effective"], "2");
    assert_eq!(field["rules"]["origin"], "Personal");
    assert_eq!(field["rules"]["inherited"], "2");
    assert!(field["rules"]["impact"].is_string());
    let adoption = fields
        .iter()
        .find(|f| f["path"] == json!(["adoption", "level"]))
        .unwrap();
    assert_eq!(adoption["effective"], "1");
    assert_eq!(adoption["rules"]["origin"], "Organization policy");
    assert_eq!(draft["values"]["adoption"]["level"], 3);
    assert!(draft["catalog"]["agent_profiles"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["name"] == "builder"));
    assert!(!draft.to_string().contains("private:token"));
    assert_eq!(draft["catalog"]["secrets"], json!(["BUILD_KEY"]));
    assert!(!draft.to_string().contains("PRIVATE_SOURCE"));
    assert_eq!(get().await, current);

    let save = json!({"scope":"project","source":draft["source"],
        "expected":{"kind":"revision","sha256":current["revision"]}});
    call_rpc(&fx.disp, "config.save", save.clone()).await;
    assert_eq!(get().await["source"], draft["source"]);
    assert_eq!(
        rpc(&fx.disp, "config.save", save)
            .await
            .unwrap_err()
            .rule
            .as_deref(),
        Some("stale_revision")
    );
    assert!(rpc(
        &fx.disp,
        "config.edit",
        json!({"scope":"machine","source":""})
    )
    .await
    .is_err());
}

/// The strictest of a person and a project wins, so whoever edits their own settings while they look
/// at a project reads that it is stricter. With no project to look at there is nothing to say.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`,
/// `crates/domain/src/settings/leeway.rs`
#[tokio::test]
async fn a_person_reads_that_the_project_they_look_at_is_stricter() {
    let fx = launchable_fixture();
    let own = "version: 1\npermissions: { outside_plan: go_on }\n";
    let other = fx.tmp.path().join("other");
    std::fs::create_dir_all(other.join(".yunta")).unwrap();
    let asks = "version: 1\npermissions: { outside_plan: ask }\n";
    std::fs::write(other.join(".yunta/config.yaml"), asks).unwrap();
    commits_all(&fx.tmp, &other);
    let added = json!({ "name": "other", "path": other });
    call_rpc(&fx.disp, "project.add", added).await;

    let note = async |project: Option<&str>| {
        let params = json!({ "scope": "person", "source": own, "project": project });
        let form = call_rpc(&fx.disp, "config.edit", params).await;
        let mut fields = form["fields"].as_array().unwrap().iter();
        let field = fields.find(|field| field["path"] == json!(["permissions", "outside_plan"]));
        field.unwrap()["leeway"]["note"].clone()
    };
    let stricter = "This project is stricter, and the strictest wins.";
    assert_eq!(note(Some("other")).await, stricter);
    assert_eq!(note(None).await, Value::Null);
    // Their settings are theirs: they stay readable once the folder of that project is gone.
    std::fs::remove_dir_all(&other).unwrap();
    assert_eq!(note(Some("other")).await, Value::Null);
}

/// The strictest wins whatever a layer that does not read would say, so what the organization holds
/// is told and kept over it. Nothing else from above is claimed then.
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/settings.rs`
#[tokio::test]
async fn what_the_organization_holds_stands_while_the_settings_of_the_person_do_not_read() {
    let fx = launchable_fixture();
    let never = "version: 1\npermissions: { outside_plan: never }\n";
    write(&fx, "data/org-config.yaml", never);
    write(
        &fx,
        "person/config.yaml",
        "permissions: { outside_plan: nonsense }\n",
    );
    let project = |edits: Value| json!({ "scope": "project", "source": "", "edits": edits });

    let form = call_rpc(&fx.disp, "config.edit", project(json!([]))).await;
    let fields = form["fields"].as_array().unwrap();
    assert!(fields.iter().all(|field| field["effective"].is_null()));
    let mut fields = fields.iter();
    let field = fields.find(|field| field["path"] == json!(["permissions", "outside_plan"]));
    let leeway = &field.unwrap()["leeway"];
    assert_eq!(leeway["status"], "From your organization");
    let stricter =
        "Your organization picked “Stay inside the plan”. Here you can only be stricter.";
    assert_eq!(leeway["note"], stricter);

    let looser =
        json!([{ "op": "set", "path": ["permissions", "outside_plan"], "value": "go_on" }]);
    let refused = rpc(&fx.disp, "config.edit", project(looser)).await;
    assert_eq!(refused.unwrap_err().problem, stricter);
}

/// Even when a provider cannot start, the person can see both calls and change only one.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/execution.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn preview_execution_distinguishes_two_calls_to_the_same_workflow() {
    let fx = fixture();
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}  alternate:\n    provider: codex\n    fallback: [builder]\n"),
    );
    write(&fx,"repo/.yunta/workflows/pair.yaml","version: 1\nnodes:\n  left: { kind: call, workflow: launch }\n  right: { kind: call, workflow: launch }\n");
    let report = preflight(&fx, &named("pair"), PreflightMode::Readiness).await;
    assert!(!report.ok());
    let plan = report.execution;
    let paths: Vec<_> = plan.steps.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(paths, ["left/work", "right/work"]);
    assert!(plan.steps.iter().all(|step| asks_for(step) == ["builder"]));
    let mut agent_profiles = plan.agent_profiles.iter();
    let alt = agent_profiles
        .find(|agent_profile| agent_profile.name.as_str() == "alternate")
        .unwrap();
    assert_eq!(alt.provider.as_str(), "codex");
    assert!(alt.model.is_none());
    assert_eq!(alt.rule, "Codex default");
    let name = AgentName::parse("builder").unwrap();
    assert_eq!(alt.fallback, [ExecutionFallback::AgentProfile { name }]);
    let changed = RunRequest {
        agent_profiles: BTreeMap::from([(
            "left/work".into(),
            AgentName::parse("alternate").unwrap(),
        )]),
        ..named("pair")
    };
    let plan = preflight(&fx, &changed, PreflightMode::Launch)
        .await
        .execution;
    assert_eq!(asks_for(&plan.steps[0]), ["alternate"]);
    assert_eq!(asks_for(&plan.steps[1]), ["builder"]);
    let unchanged = preflight(&fx, &named("pair"), PreflightMode::Launch).await;
    assert_eq!(asks_for(&unchanged.execution.steps[0]), ["builder"]);
}

/// The agent profiles of `step`, one for each session it opens.
fn asks_for(step: &ExecutionStep) -> Vec<&str> {
    step.seats
        .iter()
        .map(|seat| seat.agent_profile.as_str())
        .collect()
}

/// A one-run selection can recover from a missing CLI. The session uses the previewed
/// provider and model, and the original workflow keeps the missing default.
/// Reached by: `crates/engine/src/execution.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn preview_replaces_an_unavailable_default_for_exactly_one_run() {
    let fx = fixture();
    let config = format!("{PROJECT_CONFIG}  other: {{ provider: codex, model: gpt-5.3-codex }}\n");
    write(&fx, PROJECT_CONFIG_PATH, &config);
    let default = named("launch");
    let blocked = preflight(&fx, &default, PreflightMode::Launch).await;
    assert!(!blocked.ok());
    assert_eq!(asks_for(&blocked.execution.steps[0]), ["builder"]);
    let req = RunRequest {
        gates: BTreeMap::from([(
            GateId::parse("entry").unwrap(),
            OptionId::parse("go").unwrap(),
        )]),
        agent_profiles: BTreeMap::from([("work".into(), AgentName::parse("other").unwrap())]),
        ..default.clone()
    };
    let selected = preflight(&fx, &req, PreflightMode::Launch).await;
    assert!(selected.ok(), "{selected:#?}");
    assert_eq!(asks_for(&selected.execution.steps[0]), ["other"]);
    let run: RunView =
        serde_json::from_value(call_rpc(&fx.disp, "run.start", json!(req)).await).unwrap();
    let events = fx.engine.events_for_run(&run.id).unwrap();
    assert!(events.iter().any(|e| matches!(&e.body,
        EventBody::RunCreated {agent_profile_overrides,..} if agent_profile_overrides == &req.agent_profiles)));
    let launched: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::SessionOpened {
                provider, model, ..
            } => Some((provider.as_str(), model.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(launched, [("codex", "gpt-5.3-codex")]);
    assert_eq!(
        std::fs::read_to_string(fx.tmp.path().join(PROJECT_CONFIG_PATH)).unwrap(),
        config
    );
    let next = preflight(&fx, &default, PreflightMode::Launch).await;
    assert_eq!(next.execution.steps, blocked.execution.steps);
    assert!(!next.ok());
}

/// A gateway that does not answer stops the agent profiles behind it, so the choices say it as they say a
/// missing CLI: the agent profile's own provider, by the name of its CLI, of its profile or of one a
/// person made of that CLI, or one it falls back to. Each says it in the name its own agent profile gives
/// the provider, as its start would. It stops them whatever settings a step loads.
/// One behind no such gateway stays free, and picking it starts the run.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/execution.rs`
#[tokio::test]
async fn a_gateway_that_does_not_answer_blocks_the_agent_profiles_behind_it() {
    let fx = launchable_fixture();
    let more = "  corp: { provider: claude-corp }\n  mine: { provider: claude-mine }\n  backed: { provider: codex, fallback: [corp] }\n  spare: { provider: codex }\n";
    write(&fx, PROJECT_CONFIG_PATH, &format!("{PROJECT_CONFIG}{more}"));
    write(&fx, ORG_CONFIG_PATH, &unanswered_gateway("claude-corp"));
    let mine = "version: 1\nproviders:\n  claude-mine: { cli: claude }\n";
    write(&fx, "person/config.yaml", mine);
    let post = "  post:\n    kind: agent\n    role: spare\n    loads: person\n    after: [work]\n    prompt: Post the summary\n    outputs:\n      summary: text\n";
    let both = format!("{LAUNCH_WORKFLOW}{post}");
    write(&fx, "repo/.yunta/workflows/post.yaml", &both);
    let report = preflight(&fx, &named("post"), PreflightMode::Launch).await;
    let [issue] = report.issues.as_slice() else {
        panic!("the gateway alone stops the start: {report:#?}");
    };
    let provider = "claude".to_string();
    assert_eq!(
        issue.kind,
        PreflightIssueKind::GatewayUnavailable { provider }
    );
    let plan = &report.execution;
    assert_eq!(
        plan.steps.iter().map(|step| step.loads).collect::<Vec<_>>(),
        [LoadsPolicy::Run, LoadsPolicy::Person]
    );
    let stops = |choice: &ExecutionAgentProfile| -> Vec<Option<LaunchIssueView>> {
        let steps = plan.steps.iter();
        steps
            .map(|step| choice.cannot_launch_in(step).cloned())
            .collect()
    };
    let stops: Vec<_> = (plan.agent_profiles.iter())
        .map(|choice| (choice.name.as_str(), stops(choice)))
        .collect();
    let own = |provider: &str| LaunchIssueView {
        code: "gateway_unavailable".into(),
        message: issue.message.replace("claude", provider),
        fix: issue.fix.replace("claude", provider),
    };
    let corp = own("claude-corp");
    let fallback = LaunchIssueView {
        code: "fallback_cannot_launch".into(),
        message: format!("its fallback cannot launch: {}", corp.message),
        fix: corp.fix.clone(),
    };
    let in_each = |stop: Option<LaunchIssueView>| vec![stop; 2];
    assert_eq!(
        stops,
        [
            ("backed", in_each(Some(fallback))),
            ("builder", in_each(Some(own("claude")))),
            ("corp", in_each(Some(corp))),
            ("mine", in_each(Some(own("claude-mine")))),
            ("spare", in_each(None))
        ]
    );
    let picked = RunRequest {
        agent_profiles: BTreeMap::from([("work".into(), AgentName::parse("spare").unwrap())]),
        ..named("post")
    };
    assert!(preflight(&fx, &picked, PreflightMode::Launch).await.ok());
}

/// One local gateway can serve several providers. When nothing answers there, it stops the agent profiles
/// of every one of them, and each says it as its own start would be refused: in the name of its
/// provider, with the URL that provider gives the gateway. One whose gateway answers starts.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/launch_check.rs`
#[tokio::test]
async fn a_silent_gateway_blocks_every_provider_that_dials_it() {
    let fx = launchable_fixture();
    let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    bind_agent_profiles(
        &fx,
        &[
            ("builder", "claude", "localhost", SILENT_PORT),
            ("codex", "codex", "127.0.0.1", SILENT_PORT),
            ("lab", "claude", "127.0.0.1", SILENT_PORT),
            (
                "live",
                "codex",
                "127.0.0.1",
                live.local_addr().unwrap().port(),
            ),
        ],
    );
    let report = preflight(&fx, &named("launch"), PreflightMode::Launch).await;
    for agent_profile in ["builder", "codex", "lab"] {
        let refused = refused_on(&fx, agent_profile).await;
        assert!(refused.is_some(), "{agent_profile} starts");
        assert_eq!(blocked_at(&report, agent_profile), refused);
    }
    assert_eq!(blocked_at(&report, "live"), None);
    assert_eq!(refused_on(&fx, "live").await, None);
}

/// `localhost` is two addresses. One step can find that nothing answers at the first and another
/// step at the second, and then a choice that dials both cannot launch. While only one is known to
/// be silent the other may answer, so the choice stays free.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`
#[tokio::test]
async fn a_choice_that_dials_two_addresses_is_blocked_once_both_are_silent() {
    let fx = launchable_fixture();
    bind_agent_profiles(
        &fx,
        &[
            ("builder", "claude", "127.0.0.1", SILENT_PORT),
            ("second", "claude", "[::1]", SILENT_PORT),
            ("both", "codex", "localhost", SILENT_PORT),
        ],
    );
    let post = "  post:\n    kind: agent\n    role: second\n    after: [work]\n    prompt: Post the summary\n    outputs:\n      summary: text\n";
    write(
        &fx,
        "repo/.yunta/workflows/post.yaml",
        &format!("{LAUNCH_WORKFLOW}{post}"),
    );
    let one = preflight(&fx, &named("launch"), PreflightMode::Launch).await;
    assert_eq!(blocked_at(&one, "both"), None);
    let two = preflight(&fx, &named("post"), PreflightMode::Launch).await;
    let refused = refused_on(&fx, "both").await;
    assert!(refused.is_some(), "both starts");
    assert_eq!(blocked_at(&two, "both"), refused);
}

/// A gateway URL a host file prints is read only for the providers a run uses, and what stops one
/// of them stops the other names of its profile.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`
#[tokio::test]
async fn a_silent_gateway_a_host_file_prints_blocks_every_name_of_its_provider() {
    let fx = launchable_fixture();
    let printed = fx.tmp.path().join("gateway-url");
    std::fs::write(&printed, format!("http://127.0.0.1:{SILENT_PORT}")).unwrap();
    let corp = format!(
        "version: 1\nproviders:\n  claude-corp:\n    cli: claude\n    gateway:\n      file: \"{}\"\n      access: private\n",
        printed.display()
    );
    write(&fx, ORG_CONFIG_PATH, &corp);
    let named_so = format!("{PROJECT_CONFIG}  corp: {{ provider: claude-corp }}\n");
    write(&fx, PROJECT_CONFIG_PATH, &named_so);
    let report = preflight(&fx, &named("launch"), PreflightMode::Launch).await;
    let refused = refused_on(&fx, "corp").await;
    assert!(refused.is_some(), "corp starts");
    assert_eq!(blocked_at(&report, "corp"), refused);
}

/// Declares each `(agent profile, cli, host, port)`: an agent profile of its own provider, of that CLI, behind a
/// gateway at that address.
fn bind_agent_profiles(fx: &Fixture, bound: &[(&str, &str, &str, u16)]) {
    let mut providers = String::from("version: 1\nproviders:\n");
    let mut agent_profiles = String::from("version: 1\nagent_profiles:\n");
    for (agent_profile, cli, host, port) in bound {
        providers.push_str(&format!(
            "  {cli}-{agent_profile}:\n    cli: {cli}\n    gateway:\n      url: \"http://{host}:{port}\"\n      access: private\n"
        ));
        agent_profiles.push_str(&format!(
            "  {agent_profile}: {{ provider: {cli}-{agent_profile} }}\n"
        ));
    }
    write(fx, ORG_CONFIG_PATH, &providers);
    write(fx, PROJECT_CONFIG_PATH, &agent_profiles);
}

/// What the choice `agent_profile` says against the first step of `report`: a message and its fix.
fn blocked_at(report: &PreflightReport, agent_profile: &str) -> Option<(String, String)> {
    let mut choices = report.execution.agent_profiles.iter();
    let choice = choices.find(|choice| choice.name.as_str() == agent_profile);
    let stop = choice
        .unwrap()
        .cannot_launch_in(&report.execution.steps[0])?;
    Some((stop.message.clone(), stop.fix.clone()))
}

/// What a start of `launch` with `agent_profile` in its step is refused with, when it is.
async fn refused_on(fx: &Fixture, agent_profile: &str) -> Option<(String, String)> {
    let request = RunRequest {
        agent_profiles: BTreeMap::from([("work".into(), AgentName::parse(agent_profile).unwrap())]),
        ..named("launch")
    };
    let report = preflight(fx, &request, PreflightMode::Launch).await;
    let mut issues = report.issues.into_iter();
    let issue = issues.next()?;
    assert_eq!(
        issues.next(),
        None,
        "the gateway alone stops {agent_profile}"
    );
    Some((issue.message, issue.fix))
}

/// Starts `launch` anyway, passes its gate, and returns the issues its launch is refused with,
/// as the failure decision shows them.
async fn launch_refusal(engine: &Engine) -> Vec<Said> {
    let actor = || Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "launch".into(),
                ..Default::default()
            },
            actor(),
        )
        .await
        .unwrap();
    let gate = engine
        .fold_run_state(&run.id)
        .unwrap()
        .open_decisions
        .keys()
        .next()
        .cloned()
        .expect("the run waits at its gate");
    engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: gate,
                option: OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            actor(),
        )
        .await
        .unwrap();
    let view = engine.get_run(&run.id).unwrap();
    let failure = view
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Failure)
        .unwrap_or_else(|| {
            panic!(
                "the launch is refused into its failure decision: {:#?}",
                engine.events_for_run(&run.id).unwrap()
            )
        });
    let mut refused: Vec<Said> = engine
        .get_decision(&run.id, &failure.id)
        .unwrap()
        .launch_issues
        .into_iter()
        .map(|issue| (issue.code, issue.message, issue.fix))
        .collect();
    refused.sort();
    refused
}

/// `config.check` says, in the launch's own code, message and fix, each issue an edit to a
/// configuration layer fixes, and nothing of what the machine lacks: here a secret no layer
/// declares, on a machine whose CLI is not installed.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`, `crates/domain/src/launch.rs`
#[tokio::test]
async fn config_check_names_what_a_configuration_edit_fixes_as_the_launch_is_refused_with_it() {
    let fx = fixture_with("    secrets:\n      ANTHROPIC_API_KEY: CORP_KEY\n");
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&fx.disp, "config.check", json!({})).await).unwrap();
    let refused = launch_refusal(&fx.engine).await;
    assert_eq!(
        refused
            .iter()
            .map(|(code, _, _)| code.as_str())
            .collect::<Vec<_>>(),
        vec!["provider_binary_not_found", "provider_secret_undeclared"]
    );
    assert!(!check.ok, "{check:#?}");
    assert_eq!(
        check
            .diagnostics
            .iter()
            .map(|d| (d.rule.clone(), d.message.clone(), d.fix.clone()))
            .collect::<Vec<Said>>(),
        refused
            .iter()
            .filter(|(code, _, _)| code == "provider_secret_undeclared")
            .cloned()
            .collect::<Vec<Said>>(),
        "config.check says the undeclared secret as the launch does, and not the missing CLI"
    );
}

/// A configuration that is right passes `config.check` on a machine that lacks the CLI. The
/// launch is still refused there, with the issue `provider.status` and the preflight name.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/launch_check.rs`, `crates/domain/src/launch.rs`
#[tokio::test]
async fn config_check_passes_a_right_configuration_on_a_machine_without_the_cli() {
    let fx = fixture();
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&fx.disp, "config.check", json!({})).await).unwrap();
    assert!(check.ok, "{check:#?}");
    assert!(check.diagnostics.is_empty(), "{check:#?}");
    assert_eq!(
        launch_refusal(&fx.engine)
            .await
            .iter()
            .map(|(code, _, _)| code.as_str())
            .collect::<Vec<_>>(),
        vec!["provider_binary_not_found"]
    );
}

/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`
#[tokio::test]
async fn provider_status_names_the_issues_the_launch_is_refused_with() {
    let fx = fixture();
    let statuses: Vec<ProviderStatusView> =
        serde_json::from_value(call_rpc(&fx.disp, "provider.status", json!({})).await).unwrap();
    let claude = statuses
        .iter()
        .find(|status| status.id == "claude")
        .expect("claude status");
    assert!(!claude.available, "{claude:#?}");
    let mut said: Vec<Said> = claude
        .issues
        .iter()
        .map(|issue| (issue.code.clone(), issue.message.clone(), issue.fix.clone()))
        .collect();
    said.sort();
    assert!(
        said.iter()
            .any(|(code, _, _)| code == "provider_binary_not_found"),
        "{claude:#?}"
    );
    assert_eq!(
        launch_refusal(&fx.engine).await,
        said,
        "the launch is refused with what provider.status said"
    );
}

/// A CA bundle that does not load stops every launch: `provider.status`, `config.check` and the
/// preflight each say it once, in the trust store's own code, message and fix, as the launch is
/// refused with it.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/engine/src/trust.rs`
#[tokio::test]
async fn every_check_names_the_trust_store_the_launch_is_refused_with() {
    let fx = fixture();
    let org = fx.tmp.path().join("data/org-config.yaml");
    let layer = std::fs::read_to_string(&org).unwrap();
    std::fs::write(
        &org,
        format!(
            "{layer}network:\n  ca_bundle: \"{}\"\n",
            fx.tmp.path().join("corp-ca.pem").display()
        ),
    )
    .unwrap();
    let is_trust_store = |code: &str| code.starts_with("network_ca_bundle");

    let statuses: Vec<ProviderStatusView> =
        serde_json::from_value(call_rpc(&fx.disp, "provider.status", json!({})).await).unwrap();
    let claude = statuses
        .iter()
        .find(|status| status.id == "claude")
        .expect("claude status");
    let mut said: Vec<Said> = claude
        .issues
        .iter()
        .map(|issue| (issue.code.clone(), issue.message.clone(), issue.fix.clone()))
        .collect();
    said.sort();
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&fx.disp, "config.check", json!({})).await).unwrap();
    let preflight: PreflightReport = serde_json::from_value(
        call_rpc(&fx.disp, "run.preflight", json!({ "workflow": "launch" })).await,
    )
    .unwrap();
    let refused = launch_refusal(&fx.engine).await;

    assert_eq!(
        said, refused,
        "provider.status says what refuses the launch"
    );
    let trust_store: Vec<&Said> = refused
        .iter()
        .filter(|(code, _, _)| is_trust_store(code))
        .collect();
    assert_eq!(trust_store.len(), 1, "{refused:#?}");
    let (code, message, fix) = trust_store[0];
    assert_eq!(
        check
            .diagnostics
            .iter()
            .filter(|d| is_trust_store(&d.rule))
            .map(|d| (&d.rule, &d.message, &d.fix))
            .collect::<Vec<_>>(),
        vec![(code, message, fix)],
        "config.check says the trust store once: {check:#?}"
    );
    let reported: Vec<_> = preflight
        .issues
        .iter()
        .filter(|issue| {
            matches!(
                &issue.kind,
                PreflightIssueKind::ConfigInvalid { path, .. } if path == "network.ca_bundle"
            )
        })
        .map(|issue| (&issue.message, &issue.fix))
        .collect();
    assert_eq!(
        reported,
        vec![(message, fix)],
        "the preflight says the trust store once: {preflight:#?}"
    );
}

/// The report `run.preflight` gives for `req` in `mode`.
async fn preflight(fx: &Fixture, req: &RunRequest, mode: PreflightMode) -> PreflightReport {
    serde_json::from_value(
        call_rpc(
            &fx.disp,
            "run.preflight",
            json!(RunPreflightParams {
                follows: None,
                run: req.clone(),
                mode,
            }),
        )
        .await,
    )
    .unwrap()
}

/// Asks `run.preflight` in launch mode for `req`, then `run.start`, and returns the refusal and
/// the report, after checking that the refusal carries that report and that no run started.
async fn refused_start(fx: &Fixture, req: &RunRequest) -> (ProtocolError, PreflightReport) {
    let report = preflight(fx, req, PreflightMode::Launch).await;
    let runs = fx.engine.list_runs().unwrap().len();
    let err = rpc(&fx.disp, "run.start", json!(req))
        .await
        .expect_err("the launch report blocks the start");
    assert_eq!(
        PreflightReport::of_refusal(&err).as_ref(),
        Some(&report),
        "run.start is refused by the report run.preflight gives: {err:?}"
    );
    assert_eq!(
        fx.engine.list_runs().unwrap().len(),
        runs,
        "a refused start starts no run"
    );
    (err, report)
}

fn ship(inputs: &[(&str, &str)]) -> RunRequest {
    RunRequest {
        workflow: "ship".into(),
        request: Some("the release notes".into()),
        inputs: inputs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect(),
        ..Default::default()
    }
}

fn kinds(report: &PreflightReport) -> Vec<&PreflightIssueKind> {
    report.issues.iter().map(|issue| &issue.kind).collect()
}

/// `run.start` is refused by the launch report `run.preflight` gives for the same request, and
/// starts no run: a required input left out, a value of the wrong type, an answer to a gate the
/// workflow does not have, a branch that is gone, a provider the machine cannot launch, and a
/// provider and a start the policy denies. The refusal is `Invalid` when the request is what to
/// change and `Refused` otherwise. A request the report passes starts from the commit the report
/// names, and a start retried under its idempotency key gets its run back while that run fills
/// `limits.parallel_runs`.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn run_start_is_refused_by_the_launch_report_and_starts_no_run() {
    let fx = launchable_fixture();

    let (err, report) = refused_start(
        &fx,
        &RunRequest {
            request: None,
            ..ship(&[])
        },
    )
    .await;
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::InputMissing {
            input: "request".into()
        }]
    );

    let (err, report) = refused_start(&fx, &ship(&[("count", "many")])).await;
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
    assert!(
        matches!(
            kinds(&report).as_slice(),
            [PreflightIssueKind::InputInvalid { input, .. }] if input == "count"
        ),
        "{report:#?}"
    );

    let (err, report) = refused_start(
        &fx,
        &RunRequest {
            gates: BTreeMap::from([(
                GateId::parse("approval").unwrap(),
                OptionId::parse("go").unwrap(),
            )]),
            ..ship(&[])
        },
    )
    .await;
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::OverrideInvalid {
            rule: "unknown_gate".into()
        }]
    );

    let gone = RunRequest {
        base: Some("gone".into()),
        ..ship(&[])
    };
    let (_, report) = refused_start(&fx, &gone).await;
    assert_eq!(kinds(&report), vec![&PreflightIssueKind::BaseRefInvalid]);
    assert_eq!(report.base_sha, None, "a branch that is gone has no commit");
    let said = &report.issues[0].message;
    assert!(
        said.contains("`gone`") && !said.contains("rev-parse"),
        "a person reads which branch is gone, not what git printed: {said}"
    );

    let not_installed = fixture();
    let (err, report) = refused_start(&not_installed, &ship(&[])).await;
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::Provider {
            provider: "claude".into(),
            issue: "provider_binary_not_found".into(),
            binary: Some(
                not_installed
                    .tmp
                    .path()
                    .join("opt/claude")
                    .display()
                    .to_string()
            ),
        }]
    );

    let denied = launchable_fixture();
    call_rpc(
        &denied.disp,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy {
                providers_allow: vec!["codex".into()],
                ..OrgPolicy::default()
            },
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    let (err, report) = refused_start(&denied, &ship(&[])).await;
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::PolicyDenied {
            rule: "policy_provider_denied".into()
        }]
    );
    assert_eq!(report.issues[0].remediation, None, "{report:#?}");
    // A policy that refuses every local start says so in the server's own check, which no
    // launch of the engine sees.
    call_rpc(
        &denied.disp,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy {
                execution: ExecutionMode::RemoteOnly,
                ..OrgPolicy::default()
            },
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    let (err, report) = refused_start(&denied, &ship(&[])).await;
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::PolicyDenied {
            rule: "policy_remote_only".into()
        }]
    );

    let first = RunRequest {
        idempotency_key: Some("ship-1".into()),
        ..ship(&[("count", "2")])
    };
    let passed: PreflightReport = serde_json::from_value(
        call_rpc(
            &fx.disp,
            "run.preflight",
            json!(RunPreflightParams {
                follows: None,
                run: first.clone(),
                mode: PreflightMode::Launch,
            }),
        )
        .await,
    )
    .unwrap();
    assert!(passed.ok(), "{passed:#?}");
    let run: RunView =
        serde_json::from_value(call_rpc(&fx.disp, "run.start", json!(first)).await).unwrap();
    assert_eq!(passed.base_sha.as_deref(), Some(run.base_sha.as_str()));

    // The run passes its gate in the log alone, so it counts as running without a session.
    let gate = fx
        .engine
        .fold_run_state(&run.id)
        .unwrap()
        .open_decisions
        .into_keys()
        .next()
        .expect("the run waits at its gate");
    let next = fx
        .engine
        .events_for_run(&run.id)
        .unwrap()
        .last()
        .unwrap()
        .seq
        .next();
    fx.engine
        .store_arc()
        .append(&Event {
            run: run.id.clone(),
            seq: next,
            at: Timestamp::from_millis(1_780_000_000_001),
            actor: Actor::engine(),
            body: EventBody::DecisionResolved {
                decision: gate,
                option: OptionId::parse("go").unwrap(),
                text: None,
                checked_revision: None,
                how: DecisionResolutionHow::Person,
                outside_plan: None,
            },
        })
        .unwrap();
    assert_eq!(
        fx.engine.get_run(&run.id).unwrap().status,
        RunStatus::Running
    );

    let (err, report) = refused_start(
        &fx,
        &RunRequest {
            idempotency_key: Some("ship-2".into()),
            ..ship(&[])
        },
    )
    .await;
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::ParallelRunsCap {
            active: 1,
            limit: 1
        }]
    );
    let retried: RunView =
        serde_json::from_value(call_rpc(&fx.disp, "run.start", json!(first)).await).unwrap();
    assert_eq!(retried.id, run.id, "a retried start gets its run back");
    assert_eq!(fx.engine.list_runs().unwrap().len(), 1);
}

/// Where the repository's configuration lives under the fixture's directory.
const PROJECT_CONFIG_PATH: &str = "repo/.yunta/config.yaml";

/// Where the organization layer lives under the fixture's directory.
const ORG_CONFIG_PATH: &str = "data/org-config.yaml";

/// An agent node `work` that edits files under `scope`, as `builder`.
fn edit_workflow(scope: &str) -> String {
    format!(
        "version: 1\ndefaults:\n  role: builder\n  on_failure: {{ \"*\": ask }}\nnodes:\n  work:\n    kind: agent\n    permissions: edit\n{scope}    prompt: Fix the failing test\n    outputs:\n      summary: text\n"
    )
}

/// Writes `text` at `path` under the fixture's directory.
fn write(fx: &Fixture, path: &str, text: &str) {
    let path = fx.tmp.path().join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A start that a policy past its lifetime refuses says who gives it back. Saving the same policy
/// again does.
///
/// Reached by: `crates/server/src/policy.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_policy_past_its_lifetime_says_who_saves_it_again_and_then_a_run_starts() {
    let fx = launchable_fixture();
    let policy = OrgPolicy::default();
    (fx.disp.policy())
        .save_policy(policy.clone(), 1_000, Some(1), false)
        .unwrap();
    let (_, report) = refused_start(&fx, &ship(&[])).await;
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::PolicyDenied {
            rule: "policy_expired".into()
        }]
    );
    assert!(
        report.issues[0].fix.contains("yunta policy save"),
        "{report:#?}"
    );

    let saved = call_rpc(&fx.disp, "policy.save", json!({ "policy": policy })).await;
    assert_eq!(saved.get("expires_at_ms"), None, "{saved:#}");
    let report = preflight(&fx, &ship(&[]), PreflightMode::Launch).await;
    assert!(report.ok(), "{report:#?}");
}

async fn save_policy(fx: &Fixture, policy: OrgPolicy) {
    call_rpc(
        &fx.disp,
        "policy.save",
        json!(PolicySaveParams {
            policy,
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
}

/// A request to start `workflow` with nothing else.
fn named(workflow: &str) -> RunRequest {
    RunRequest {
        workflow: workflow.into(),
        ..Default::default()
    }
}

/// Starts `req` in the engine alone, as a start no request makes does, and checks that it is
/// refused under `rule`; then checks with [`refused_start`] that `run.start` is refused by the
/// launch report, and that the report holds an issue `says` accepts. Returns the engine's
/// refusal and the report.
async fn refused_alike(
    fx: &Fixture,
    req: &RunRequest,
    rule: &str,
    says: impl Fn(&PreflightIssueKind) -> bool,
) -> (ProtocolError, PreflightReport) {
    let alone = match fx
        .engine
        .start_run_for_project(req, Some("default"), Actor::person("alice", Surface::Cli))
        .await
    {
        Ok(run) => panic!(
            "the start refuses {req:?} under `{rule}`, yet starts {}",
            run.id
        ),
        Err(err) => err,
    };
    assert_eq!(alone.rule.as_deref(), Some(rule), "{alone:?}");
    let (_, report) = refused_start(fx, req).await;
    assert!(
        report.issues.iter().any(|issue| says(&issue.kind)),
        "the launch report says what the start refuses under `{rule}`: {report:#?}"
    );
    (alone, report)
}

/// [`refused_alike`] for `ship` with its inputs, and the readiness report for `ship` with none
/// holds the same issue: what refuses it needs no value from the request.
async fn refused_without_inputs(
    fx: &Fixture,
    rule: &str,
    says: impl Fn(&PreflightIssueKind) -> bool,
) -> (ProtocolError, PreflightReport) {
    let refused = refused_alike(fx, &ship(&[]), rule, &says).await;
    let ready = preflight(fx, &named("ship"), PreflightMode::Readiness).await;
    assert!(
        ready.issues.iter().any(|issue| says(&issue.kind)),
        "the readiness report says what the start refuses under `{rule}`: {ready:#?}"
    );
    refused
}

/// Every check the start makes before it writes a run has its issue in the launch report: a
/// request the engine's start refuses under a rule, as the start of a schedule would be, gets a
/// launch report that blocks it, and `run.start` is refused by that report. In the start's
/// order: the configuration it freezes, the workflow's lookup and file, the request's gates and
/// agent profiles, its inputs, the organization's pack and run policy, the adoption level, the
/// workflow's check, the base commit, and the name the run records its workflow by. The gateway
/// check's rules have their own test. A reserved input, refused before the start looks for a
/// run its idempotency key started, is in the report too.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/workflows.rs`, `crates/engine/src/launch_check.rs`, `crates/server/src/dispatch.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn every_refusal_of_the_start_before_it_writes_a_run_is_in_the_launch_report() {
    let broken = launchable_fixture();
    write(&broken, PROJECT_CONFIG_PATH, "version: 1\nlimits: [\n");
    refused_alike(&broken, &ship(&[]), "config_invalid", |kind| {
        matches!(kind, PreflightIssueKind::ConfigInvalid { .. })
    })
    .await;

    let bare = launchable_fixture();
    std::fs::rename(
        bare.tmp.path().join(PROJECT_CONFIG_PATH),
        bare.tmp.path().join("repo/.yunta/config.yaml.moved"),
    )
    .unwrap();
    refused_alike(&bare, &ship(&[]), "project_not_initialized", |kind| {
        *kind == PreflightIssueKind::ProjectNotInitialized
    })
    .await;

    let fx = launchable_fixture();
    let not_found =
        |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::WorkflowNotFound { .. });
    refused_alike(&fx, &named("absent"), "not_found", not_found).await;
    refused_alike(&fx, &named("../ship"), "workflow_name", not_found).await;
    write(
        &fx,
        "repo/.yunta/workflows/broken.yaml",
        "version: 1\nnodes: [\n",
    );
    refused_alike(&fx, &named("broken"), "workflow_parse", |kind| {
        matches!(kind, PreflightIssueKind::WorkflowInvalid { rule } if rule == "workflow_parse")
    })
    .await;
    std::fs::write(
        fx.tmp.path().join("repo/.yunta/workflows/latin.yaml"),
        b"version: 1\n# \xff\n",
    )
    .unwrap();
    refused_alike(
        &fx,
        &named("latin"),
        "utf8",
        |kind| matches!(kind, PreflightIssueKind::WorkflowInvalid { rule } if rule == "utf8"),
    )
    .await;

    refused_alike(
        &fx,
        &RunRequest {
            gates: BTreeMap::from([(
                GateId::parse("approval").unwrap(),
                OptionId::parse("go").unwrap(),
            )]),
            ..ship(&[])
        },
        "unknown_gate",
        |kind| matches!(kind, PreflightIssueKind::OverrideInvalid { rule } if rule == "unknown_gate"),
    )
    .await;
    refused_alike(
        &fx,
        &RunRequest {
            agent_profiles: BTreeMap::from([(
                "work/deep".to_string(),
                AgentName::parse("builder").unwrap(),
            )]),
            ..ship(&[])
        },
        "unknown_node",
        |kind| matches!(kind, PreflightIssueKind::OverrideInvalid { rule } if rule == "unknown_node"),
    )
    .await;

    refused_alike(
        &fx,
        &RunRequest {
            request: None,
            ..ship(&[])
        },
        "missing_required_input",
        |kind| matches!(kind, PreflightIssueKind::InputMissing { input } if input == "request"),
    )
    .await;
    refused_alike(
        &fx,
        &ship(&[("count", "many")]),
        "invalid_input",
        |kind| matches!(kind, PreflightIssueKind::InputInvalid { input, .. } if input == "count"),
    )
    .await;
    write(
        &fx,
        "repo/.yunta/workflows/counted.yaml",
        &LAUNCH_WORKFLOW.replace(
            "nodes:\n",
            "inputs:\n  count: { type: int, default: many }\nnodes:\n",
        ),
    );
    refused_alike(&fx, &named("counted"), "invalid_input", |kind| {
        matches!(kind, PreflightIssueKind::WorkflowInvalid { rule } if rule == "invalid_input")
    })
    .await;

    let unlocked = launchable_fixture();
    write(
        &unlocked,
        "repo/.yunta/packs/unlocked-pack/pack.yaml",
        "name: unlocked-pack\npublisher: yunta\nversion: 1.0.0\ndescription: Unlocked\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/u.yaml\n",
    );
    write(
        &unlocked,
        "repo/.yunta/packs/unlocked-pack/workflows/u.yaml",
        LAUNCH_WORKFLOW,
    );
    save_policy(
        &unlocked,
        OrgPolicy {
            packs_require_signature: true,
            ..OrgPolicy::default()
        },
    )
    .await;
    refused_alike(&unlocked, &ship(&[]), "packs_require_signature", |kind| {
        matches!(kind, PreflightIssueKind::PolicyDenied { rule } if rule == "packs_require_signature")
    })
    .await;

    let foreign = launchable_fixture();
    write(
        &foreign,
        "repo/packs/repo-unsigned/pack.yaml",
        "name: repo-unsigned\npublisher: untrusted\nversion: 1.0.0\ndescription: Repo pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/rstep.yaml\n",
    );
    write(
        &foreign,
        "repo/packs/repo-unsigned/workflows/rstep.yaml",
        LAUNCH_WORKFLOW,
    );
    save_policy(
        &foreign,
        OrgPolicy {
            packs_publishers_allow: vec!["yunta".into()],
            ..OrgPolicy::default()
        },
    )
    .await;
    refused_alike(&foreign, &named("untrusted/rstep"), "packs_publisher_denied", |kind| {
        matches!(kind, PreflightIssueKind::PolicyDenied { rule } if rule == "packs_publisher_denied")
    })
    .await;

    let guarded = launchable_fixture();
    save_policy(
        &guarded,
        OrgPolicy {
            guards_required: vec!["lint".into()],
            ..OrgPolicy::default()
        },
    )
    .await;
    refused_alike(&guarded, &ship(&[]), "policy_guards_required", |kind| {
        matches!(kind, PreflightIssueKind::PolicyDenied { rule } if rule == "policy_guards_required")
    })
    .await;

    // Adoption level 0 lets a node edit only the configured test paths. What it refuses needs
    // no input, so the readiness report says it too.
    let repro = launchable_fixture();
    write(
        &repro,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}adoption:\n  level: 0\n"),
    );
    write(
        &repro,
        "repo/.yunta/workflows/edit.yaml",
        &edit_workflow("    scope: test_paths\n"),
    );
    for (rule, names) in [
        (
            "adoption_level_0_test_paths_required",
            "`workspace.test_paths`",
        ),
        ("adoption_level_0_scope_test_paths", "`scope: test_paths`"),
    ] {
        if rule == "adoption_level_0_scope_test_paths" {
            write(
                &repro,
                PROJECT_CONFIG_PATH,
                &format!(
                    "{PROJECT_CONFIG}adoption:\n  level: 0\nworkspace:\n  test_paths: [\"tests/**\"]\n"
                ),
            );
            write(
                &repro,
                "repo/.yunta/workflows/edit.yaml",
                &edit_workflow("    scope: [\"src/**\"]\n"),
            );
        }
        let refused = |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::PolicyDenied { rule: said } if said == rule);
        let (_, report) = refused_alike(&repro, &named("edit"), rule, refused).await;
        let issue = report.issues.iter().find(|i| refused(&i.kind)).unwrap();
        assert!(issue.fix.contains(names), "{issue:#?}");
        let ready = preflight(&repro, &named("edit"), PreflightMode::Readiness).await;
        assert!(ready.issues.contains(issue), "{ready:#?}");
    }

    write(&fx, "repo/.yunta/workflows/edit.yaml", &edit_workflow(""));
    refused_alike(&fx, &named("edit"), "workflow_check", |kind| {
        matches!(kind, PreflightIssueKind::WorkflowInvalid { .. })
    })
    .await;

    let unborn = launchable_fixture();
    yunta_workspace::git::HermeticGit::new(
        unborn.tmp.path().join("git-unborn"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap()
    .run(
        &unborn.tmp.path().join("repo"),
        &["update-ref", "-d", "refs/heads/main"],
    )
    .unwrap();
    refused_alike(&unborn, &ship(&[]), "unborn_repository", |kind| {
        *kind == PreflightIssueKind::BaseRefInvalid
    })
    .await;

    // A file the store finds under a name a run cannot record.
    write(&fx, "repo/.yunta/workflows/Ship_It.yaml", LAUNCH_WORKFLOW);
    refused_alike(&fx, &named("Ship_It"), "workflow_name", not_found).await;

    let reserved = ship(&[("merge-repair-item-id", "item-1")]);
    assert_eq!(
        kinds(&preflight(&fx, &reserved, PreflightMode::Launch).await),
        vec![&PreflightIssueKind::OverrideInvalid {
            rule: "reserved_input".into()
        }]
    );
    let err = rpc(&fx.disp, "run.start", json!(reserved))
        .await
        .expect_err("a reserved input refuses the start");
    assert_eq!(err.rule.as_deref(), Some("reserved_input"), "{err:?}");
    assert!(fx.engine.list_runs().unwrap().is_empty());
}

/// Each rule the start's gateway check refuses a start with is in the launch report, and in the
/// readiness report, since no input changes it: a project entry that rebinds a gateway-bound
/// provider, an agent profile or a fallback that names no provider, a bare CLI two gateway profiles
/// bind, and a gateway-bound provider that fills a variable from a secret no layer declares.
/// `config.check` says the fallback that names no provider too. The validator's other rules
/// refuse a layer as it is read, so a start is refused for that layer as invalid first, and
/// the report says that.
///
/// Reached by: `crates/domain/src/config.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`
#[tokio::test]
async fn every_gateway_rule_the_start_refuses_with_is_in_the_launch_report() {
    let gateway_claude =
        "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway: \"https://gw.example.com\"\n";
    let provider = |name: &'static str| move |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == name);

    let rebound = launchable_fixture();
    write(&rebound, ORG_CONFIG_PATH, gateway_claude);
    write(
        &rebound,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}providers:\n  claude:\n    cli: claude\n"),
    );
    refused_without_inputs(
        &rebound,
        "config_project_provider_bypasses_gateway",
        provider("claude"),
    )
    .await;

    let ghost_runner = launchable_fixture();
    write(
        &ghost_runner,
        PROJECT_CONFIG_PATH,
        &PROJECT_CONFIG.replace("provider: claude", "provider: ghost"),
    );
    refused_without_inputs(&ghost_runner, "unknown_provider", provider("ghost")).await;

    let ghost_fallback = launchable_fixture();
    write(
        &ghost_fallback,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}    fallback: [ghost]\n"),
    );
    refused_without_inputs(&ghost_fallback, "unknown_provider", provider("ghost")).await;
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&ghost_fallback.disp, "config.check", json!({})).await)
            .unwrap();
    assert!(
        check
            .diagnostics
            .iter()
            .any(|d| d.rule == "unknown_provider" && d.message.contains("`ghost`")),
        "{check:#?}"
    );

    let two_profiles = launchable_fixture();
    write(
        &two_profiles,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  claude-us:\n    cli: claude\n    gateway: \"https://us.gw.example.com\"\n  claude-eu:\n    cli: claude\n    gateway: \"https://eu.gw.example.com\"\n",
    );
    refused_without_inputs(
        &two_profiles,
        "ambiguous_cli_gateway_binding",
        provider("claude"),
    )
    .await;

    let undeclared = launchable_fixture();
    write(
        &undeclared,
        ORG_CONFIG_PATH,
        &format!("{gateway_claude}    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n"),
    );
    refused_without_inputs(&undeclared, "unknown_gateway_secret", provider("claude")).await;

    for (org, read_as) in [
        (
            "    cli: claude\n    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: \"1BAD\"\n",
            "invalid-gateway-env-var",
        ),
        (
            "    cli: claude\n    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: CUSTOM_BASE_URL\n",
            "gateway_base_url_env_ignored",
        ),
        (
            "    acp: [\"/opt/agent\"]\n    gateway: \"https://gw.example.com\"\n",
            "gateway_base_url_unknown",
        ),
        (
            "    cli: claude\n    gateway: \"ftp://gw.example.com\"\n",
            "invalid-gateway-url",
        ),
        (
            "    cli: claude\n    gateway: \"https://gw.example.com\"\n    secrets:\n      - LD_PRELOAD: ORG_TOK\n",
            "invalid-provider-secret-var",
        ),
    ] {
        let invalid = launchable_fixture();
        write(
            &invalid,
            ORG_CONFIG_PATH,
            &format!("version: 1\nproviders:\n  claude:\n{org}"),
        );
        let (alone, _) = refused_without_inputs(&invalid, "config_invalid", |kind| {
            matches!(kind, PreflightIssueKind::ConfigInvalid { .. })
        })
        .await;
        assert!(
            alone.problem.contains(read_as)
                || alone.fix.as_deref().is_some_and(|f| f.contains(read_as)),
            "{alone:?}"
        );
    }
}

/// Once a host file prints a gateway's URL, the launch report runs on it every check a launch
/// runs: with this machine's managed settings imposing a base URL at one origin and the file
/// printing another, `run.start` is refused with `machine_base_url_undeclared` in the words the
/// launch is refused with, and writes no run, as a literal gateway at that origin is refused.
///
/// Reached by: `crates/engine/src/launch_check.rs`, `crates/engine/src/exec_loop/gateway.rs`, `crates/providers/src/launch/resolve.rs`, `crates/providers/src/machine.rs`
#[tokio::test]
async fn a_gateway_url_a_host_file_prints_is_checked_against_the_managed_base_url() {
    const PRINTED: &str = "https://gw-b.corp.example";
    let undeclared = PreflightIssueKind::Provider {
        provider: "claude".into(),
        issue: "machine_base_url_undeclared".into(),
        binary: None,
    };
    let managed_at_another_origin = |fx: &Fixture| {
        let managed = fx
            .engine
            .host_paths()
            .system_path(if cfg!(target_os = "macos") {
                "/Library/Application Support/ClaudeCode/managed-settings.json"
            } else {
                "/etc/claude-code/managed-settings.json"
            });
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        std::fs::write(
            managed,
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://llm-a.corp.example"}}"#,
        )
        .unwrap();
    };

    let literal = launchable_fixture();
    managed_at_another_origin(&literal);
    write(
        &literal,
        ORG_CONFIG_PATH,
        &format!(
            "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway: \"{PRINTED}\"\n"
        ),
    );
    let (_, report) = refused_start(&literal, &ship(&[])).await;
    assert_eq!(kinds(&report), vec![&undeclared], "{report:#?}");

    let sourced = launchable_fixture();
    managed_at_another_origin(&sourced);
    let printed = sourced.tmp.path().join("gateway-url");
    std::fs::write(&printed, format!("{PRINTED}\n")).unwrap();
    write(
        &sourced,
        ORG_CONFIG_PATH,
        &format!(
            "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway:\n      file: \"{}\"\n",
            printed.display()
        ),
    );
    let (err, report) = refused_start(&sourced, &ship(&[])).await;
    assert_eq!(err.rule.as_deref(), Some("preflight_blocked"), "{err:?}");
    assert_eq!(kinds(&report), vec![&undeclared], "{report:#?}");
    let said = &report.issues[0];
    assert_eq!(
        launch_refusal(&sourced.engine).await,
        vec![(
            "machine_base_url_undeclared".to_string(),
            said.message.clone(),
            said.fix.clone()
        )],
        "the launch report says what the launch is refused with"
    );
}

/// Under Yunta's built-in gateway a gateway a layer declares at a managed base URL opens
/// nothing, and the provider naming the URL's host does, on the port the proxy lets a named host
/// be reached on. So `config.check` reports `machine_base_url_undeclared`, in the words the
/// launch report says it, while that edit repairs it; both pass once the layer names the host;
/// and for a managed URL on another port, which no layer opens, the launch report still says the
/// issue and `config.check` does not.
///
/// Reached by: `crates/domain/src/launch.rs`, `crates/providers/src/machine.rs`, `crates/providers/src/launch/resolve.rs`, `crates/engine/src/launch_check.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn config_check_reports_a_managed_url_past_the_builtin_gateway_while_a_layer_opens_it() {
    // Answers the dial the launch report makes of a loopback gateway.
    let listening = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let builtin_gateway = format!("http://{}", listening.local_addr().unwrap());
    let served_past = |managed_url: &str| {
        let fx = launchable_fixture();
        let url = builtin_gateway.clone();
        fx.engine.set_builtin_gateway_info_hook(Arc::new(move || {
            Some(yunta_providers::launch::BuiltinGateway {
                url: url.clone(),
                api: yunta_providers::launch::ModelApi::AnthropicMessages,
            })
        }));
        let managed = fx
            .engine
            .host_paths()
            .system_path(if cfg!(target_os = "macos") {
                "/Library/Application Support/ClaudeCode/managed-settings.json"
            } else {
                "/etc/claude-code/managed-settings.json"
            });
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        std::fs::write(
            managed,
            format!(r#"{{"env":{{"ANTHROPIC_BASE_URL":"{managed_url}"}}}}"#),
        )
        .unwrap();
        fx
    };
    let undeclared = PreflightIssueKind::Provider {
        provider: "claude".into(),
        issue: "machine_base_url_undeclared".into(),
        binary: None,
    };
    async fn config_check(fx: &Fixture) -> WorkflowCheckView {
        serde_json::from_value(call_rpc(&fx.disp, "config.check", json!({})).await).unwrap()
    }

    let openable = served_past("https://llm.corp.example");
    let report = preflight(&openable, &ship(&[]), PreflightMode::Launch).await;
    assert_eq!(kinds(&report), vec![&undeclared], "{report:#?}");
    let said = &report.issues[0];
    assert!(
        said.fix
            .contains("add `llm.corp.example` to `providers.claude.hosts`"),
        "{said:?}"
    );
    let check = config_check(&openable).await;
    assert!(!check.ok, "{check:#?}");
    assert_eq!(
        check
            .diagnostics
            .iter()
            .map(|d| (d.rule.clone(), d.message.clone(), d.fix.clone()))
            .collect::<Vec<Said>>(),
        vec![(
            "machine_base_url_undeclared".to_string(),
            said.message.clone(),
            said.fix.clone()
        )],
        "{check:#?}"
    );

    write(
        &openable,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  claude:\n    cli: claude\n    hosts: [llm.corp.example]\n",
    );
    let report = preflight(&openable, &ship(&[]), PreflightMode::Launch).await;
    assert!(report.ok(), "{report:#?}");
    let check = config_check(&openable).await;
    assert!(check.ok, "{check:#?}");

    let on_another_port = served_past("https://llm.corp.example:8443");
    let report = preflight(&on_another_port, &ship(&[]), PreflightMode::Launch).await;
    assert_eq!(kinds(&report), vec![&undeclared], "{report:#?}");
    let check = config_check(&on_another_port).await;
    assert!(check.ok, "{check:#?}");
}

/// The start's gateway check covers every agent profile the request overrides with, whether a session
/// uses it or not, and the launch report says what it refuses once. A `*` override on a
/// workflow whose node names its own agent profile sets a default no session uses; naming an agent profile on
/// a provider nothing declares, it refuses the start all the same, and the report says it as the
/// request's override, in readiness too. An override that names no agent profile is refused for that
/// alone, before its gateways are read. The same agent profile put on the node is the provider issue
/// the launch check says, alone; and a bare CLI the start checks under the gateway profile it
/// resolves to is said once, under the name the agent profile gives.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn every_agent_profile_the_request_overrides_with_has_its_gateway_checked_once() {
    let fx = launchable_fixture();
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}  other:\n    provider: ghost\n"),
    );
    write(
        &fx,
        "repo/.yunta/workflows/pinned.yaml",
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  work:\n    kind: agent\n    role: builder\n    prompt: Summarize the repository\n    outputs:\n      summary: text\n",
    );
    let overriding = |node: &str| RunRequest {
        agent_profiles: BTreeMap::from([(node.to_string(), AgentName::parse("other").unwrap())]),
        ..named("pinned")
    };
    let unused = overriding("*");
    let override_refused = |kind: &PreflightIssueKind| {
        *kind
            == PreflightIssueKind::OverrideInvalid {
                rule: "unknown_provider".into(),
            }
    };
    let (_, report) = refused_alike(&fx, &unused, "unknown_provider", override_refused).await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");
    assert!(report.issues[0].message.contains("`ghost`"), "{report:#?}");
    let ready = preflight(&fx, &unused, PreflightMode::Readiness).await;
    assert_eq!(ready.issues, report.issues, "{ready:#?}");

    // An override that names no agent profile refuses the start before its gateways are read.
    let (_, report) = refused_alike(
        &fx,
        &RunRequest {
            agent_profiles: BTreeMap::from([("*".to_string(), AgentName::parse("nobody").unwrap())]),
            ..named("pinned")
        },
        "unknown_agent_profile",
        |kind| matches!(kind, PreflightIssueKind::OverrideInvalid { rule } if rule == "unknown_agent_profile"),
    )
    .await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");

    let (_, report) = refused_alike(
        &fx,
        &overriding("work"),
        "unknown_provider",
        |kind| matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == "ghost"),
    )
    .await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");

    let aliased = launchable_fixture();
    write(
        &aliased,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  corp:\n    cli: claude\n    gateway: \"https://gw.example.com\"\n    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n",
    );
    let (_, report) = refused_alike(&aliased, &ship(&[]), "unknown_gateway_secret", |kind| {
        matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == "claude")
    })
    .await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");
}

/// Yunta's built-in gateway serving `claude` supersedes the gateway a profile declares for it,
/// so the launch check reads no such block, while the start's gateway check reads it all the
/// same. For a request that overrides nothing, each rule that check refuses with is said as the
/// provider's issue, never as the request's override: a secret no layer declares, a project
/// entry that rebinds the gateway-bound provider, and a bare CLI two gateway profiles bind. A
/// block the layer refuses as it is read is that layer's issue.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn a_gateway_the_builtin_gateway_supersedes_is_not_said_as_an_override() {
    let served = || {
        let fx = launchable_fixture();
        fx.engine.set_builtin_gateway_info_hook(Arc::new(|| {
            Some(yunta_providers::launch::BuiltinGateway {
                url: "http://127.0.0.1:43210".to_string(),
                api: yunta_providers::launch::ModelApi::AnthropicMessages,
            })
        }));
        fx
    };
    let provider = |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == "claude");
    let no_override = |report: &PreflightReport| {
        assert!(
            !kinds(report)
                .iter()
                .any(|kind| matches!(kind, PreflightIssueKind::OverrideInvalid { .. })),
            "a request that overrides nothing has no override issue: {report:#?}"
        );
    };
    let gateway_claude =
        "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway: \"https://gw.example.com\"\n";

    let declared = served();
    write(&declared, ORG_CONFIG_PATH, gateway_claude);
    let statuses: Vec<ProviderStatusView> =
        serde_json::from_value(call_rpc(&declared.disp, "provider.status", json!({})).await)
            .unwrap();
    let claude = statuses
        .iter()
        .find(|status| status.id == "claude")
        .unwrap();
    assert!(
        claude
            .gateway
            .as_ref()
            .is_some_and(|gateway| gateway.builtin),
        "the built-in gateway serves claude: {claude:#?}"
    );

    let undeclared = served();
    write(
        &undeclared,
        ORG_CONFIG_PATH,
        &format!("{gateway_claude}    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n"),
    );
    let (_, report) = refused_without_inputs(&undeclared, "unknown_gateway_secret", provider).await;
    no_override(&report);

    let rebound = served();
    write(&rebound, ORG_CONFIG_PATH, gateway_claude);
    write(
        &rebound,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}providers:\n  claude:\n    cli: claude\n"),
    );
    let (_, report) = refused_without_inputs(
        &rebound,
        "config_project_provider_bypasses_gateway",
        provider,
    )
    .await;
    no_override(&report);

    let two_profiles = served();
    write(
        &two_profiles,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  claude-us:\n    cli: claude\n    gateway: \"https://us.gw.example.com\"\n  claude-eu:\n    cli: claude\n    gateway: \"https://eu.gw.example.com\"\n",
    );
    let (_, report) =
        refused_without_inputs(&two_profiles, "ambiguous_cli_gateway_binding", provider).await;
    no_override(&report);

    for org in [
        "    cli: claude\n    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: \"1BAD\"\n",
        "    cli: claude\n    gateway: \"ftp://gw.example.com\"\n",
    ] {
        let invalid = served();
        write(
            &invalid,
            ORG_CONFIG_PATH,
            &format!("version: 1\nproviders:\n  claude:\n{org}"),
        );
        let (_, report) = refused_without_inputs(&invalid, "config_invalid", |kind| {
            matches!(kind, PreflightIssueKind::ConfigInvalid { .. })
        })
        .await;
        no_override(&report);
    }
}

/// A start refused for an issue of the policy's and an issue of the request's speaks for the
/// policy's: the refusal's fix is the policy issue's, and the audit records the start under the
/// policy's rule, though the report lists the missing input first.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/protocol/src/views.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_start_the_policy_refuses_is_audited_under_the_policy_rule() {
    let fx = launchable_fixture();
    save_policy(
        &fx,
        OrgPolicy {
            providers_allow: vec!["codex".into()],
            ..OrgPolicy::default()
        },
    )
    .await;
    let (err, report) = refused_start(
        &fx,
        &RunRequest {
            request: None,
            ..ship(&[])
        },
    )
    .await;
    assert_eq!(
        kinds(&report),
        vec![
            &PreflightIssueKind::InputMissing {
                input: "request".into()
            },
            &PreflightIssueKind::PolicyDenied {
                rule: "policy_provider_denied".into()
            },
        ]
    );
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
    assert_eq!(
        refused_start_audited_under(&fx).await.as_deref(),
        Some("policy_provider_denied")
    );
    assert_eq!(
        err.fix.as_deref(),
        Some(report.issues[1].fix.as_str()),
        "{err:?}"
    );
}

/// The rule the audit records the last `run.start` under, after checking that it records it
/// as refused.
async fn refused_start_audited_under(fx: &Fixture) -> Option<String> {
    let page: AuditExportPage = serde_json::from_value(
        call_rpc(
            &fx.disp,
            "audit.export",
            json!(AuditExportParams {
                since_seq: Some(0),
                limit: Some(100),
            }),
        )
        .await,
    )
    .unwrap();
    let start = page
        .records
        .iter()
        .rev()
        .find(|record| record.method == "run.start")
        .expect("the refused start is audited");
    assert!(!start.allowed, "{start:?}");
    start.rule.clone()
}

/// Nothing listens on port 1, and the system never hands it out. A free port that a test lets go
/// can be the next one another test listens on.
const SILENT_PORT: u16 = 1;

/// A `claude` profile in the organization layer whose declared loopback gateway nothing
/// answers at.
fn unanswered_gateway(provider: &str) -> String {
    format!(
        "version: 1\nproviders:\n  {provider}:\n    cli: claude\n    gateway:\n      url: \"http://127.0.0.1:{SILENT_PORT}\"\n      access: private\n"
    )
}

/// Every check that reads the configuration runs whenever the configuration loads, beside an
/// issue of a configuration that loads: the strict budget no provider enforces, or a CA
/// bundle that does not load. Under a policy the server's run-start check refuses, the report
/// holds the policy's issue too, the refusal speaks for it and the audit records its rule; and
/// the gateway step dials a declared loopback gateway nothing answers at. A layer that does not
/// load asks neither: what it would say is not known while the layer is unread.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn a_configuration_that_loads_is_checked_whatever_else_it_says() {
    let strict_budget = PROJECT_CONFIG.replace(
        "limits:\n",
        "limits:\n  strict_budget: true\n  cost_per_run: $5\n",
    );
    let remote_only = OrgPolicy {
        execution: ExecutionMode::RemoteOnly,
        ..OrgPolicy::default()
    };
    let is_policy = |kind: &PreflightIssueKind| {
        *kind
            == PreflightIssueKind::PolicyDenied {
                rule: "policy_remote_only".into(),
            }
    };
    let says_key = |key: &'static str| move |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::ConfigInvalid { path, .. } if path == key);

    let budget = launchable_fixture();
    write(&budget, PROJECT_CONFIG_PATH, &strict_budget);
    let ca_bundle = launchable_fixture();
    write(
        &ca_bundle,
        ORG_CONFIG_PATH,
        &format!(
            "version: 1\nnetwork:\n  ca_bundle: \"{}\"\n",
            ca_bundle.tmp.path().join("corp-ca.pem").display()
        ),
    );
    for (fx, key) in [
        (&budget, "limits.strict_budget"),
        (&ca_bundle, "network.ca_bundle"),
    ] {
        save_policy(fx, remote_only.clone()).await;
        let (err, report) = refused_start(fx, &ship(&[])).await;
        assert_eq!(report.issues.len(), 2, "{report:#?}");
        assert!(kinds(&report).into_iter().any(says_key(key)), "{report:#?}");
        assert!(kinds(&report).into_iter().any(is_policy), "{report:#?}");
        let leading = report.leading_issue().unwrap();
        assert!(is_policy(&leading.kind), "{report:#?}");
        assert_eq!(err.fix.as_deref(), Some(leading.fix.as_str()), "{err:?}");
        assert_eq!(
            refused_start_audited_under(fx).await.as_deref(),
            Some("policy_remote_only")
        );
    }

    let dialed = launchable_fixture();
    write(&dialed, PROJECT_CONFIG_PATH, &strict_budget);
    write(&dialed, ORG_CONFIG_PATH, &unanswered_gateway("claude"));
    let (_, report) = refused_start(&dialed, &ship(&[])).await;
    assert!(
        kinds(&report)
            .into_iter()
            .any(says_key("limits.strict_budget")),
        "{report:#?}"
    );
    assert!(
        kinds(&report).contains(&&PreflightIssueKind::GatewayUnavailable {
            provider: "claude".into()
        }),
        "{report:#?}"
    );

    let unread = launchable_fixture();
    write(&unread, ORG_CONFIG_PATH, &unanswered_gateway("claude"));
    write(&unread, "person/config.yaml", "version: 1\nlimits: [\n");
    save_policy(&unread, remote_only).await;
    let (_, report) = refused_start(&unread, &ship(&[])).await;
    assert!(
        matches!(
            kinds(&report).as_slice(),
            [PreflightIssueKind::ConfigInvalid { scope, .. }] if scope == "person"
        ),
        "{report:#?}"
    );
    assert_eq!(
        refused_start_audited_under(&unread).await.as_deref(),
        Some("config_invalid")
    );
}

/// The secret each `needs` workflow declares.
const LAUNCH_SECRET: &str = "LAUNCH_CHECK_TOKEN";

/// A variable no test sets, so an `env:` source of it gives no value.
const UNSET_VARIABLE: &str = "YUNTA_LAUNCH_CHECKS_CONTRACT_NEVER_SET";

/// The workflow `needs`: its command node `step` declares [`LAUNCH_SECRET`].
const COMMAND_NEEDING_SECRET: &str = "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    script: \"true\"\n    secrets: [LAUNCH_CHECK_TOKEN]\n";

/// The workflow `needs`: its agent node `work`, as `builder`, declares [`LAUNCH_SECRET`].
const AGENT_NEEDING_SECRET: &str = "version: 1\ndefaults:\n  role: builder\n  on_failure: { \"*\": ask }\nnodes:\n  work:\n    kind: agent\n    prompt: Summarize the repository\n    secrets: [LAUNCH_CHECK_TOKEN]\n    outputs:\n      summary: text\n";

/// A repository on a machine where `claude` launches, whose organization layer declares
/// [`LAUNCH_SECRET`] from `source` (a YAML flow mapping such as `{ env: VAR }`) and whose
/// workflow `needs` is `workflow`.
fn needing_secret(source: &str, workflow: &str) -> Fixture {
    let fx = launchable_fixture();
    write(
        &fx,
        ORG_CONFIG_PATH,
        &format!("version: 1\nsecrets:\n  {LAUNCH_SECRET}: {source}\n"),
    );
    write(&fx, "repo/.yunta/workflows/needs.yaml", workflow);
    fx
}

/// Starts `needs` in the engine alone, which no launch report refuses, and returns the issues
/// its first launch is refused with, as its failure decision shows them.
async fn first_launch_refusal(engine: &Engine) -> Vec<Said> {
    let run = engine
        .start_run(&named("needs"), Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    let failure = engine
        .get_run(&run.id)
        .unwrap()
        .decisions
        .into_iter()
        .find(|d| d.open && d.kind == DecisionKind::Failure)
        .unwrap_or_else(|| {
            panic!(
                "the launch is refused into its failure decision: {:#?}",
                engine.events_for_run(&run.id).unwrap()
            )
        });
    engine
        .get_decision(&run.id, &failure.id)
        .unwrap()
        .launch_issues
        .into_iter()
        .map(|issue| (issue.code, issue.message, issue.fix))
        .collect()
}

/// A secret a node declares whose source gives no value is in the launch report in the words its
/// launch is refused with, under the key to repair, in readiness too, and `run.start` is refused
/// by that report and writes no run: an `env:` variable that is not set and a `file:` that does
/// not exist, each read as a launch reads it, for a command node and for an agent node. A remote
/// reader is told the secret gives no value on the server, and nothing of this machine. A secret
/// no trusted layer declares is said once. A provider's secret is said by the report and by
/// `provider.status` as its sessions are refused with it, and not by `config.check`, since the
/// configuration is right. An `exec:` helper runs only at a launch, so the report neither runs it
/// nor names it, and a secret that gives a value passes without its value in any report.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/engine/src/exec_loop/confinement.rs`, `crates/sandbox/src/env.rs`
#[tokio::test]
async fn a_secret_whose_source_gives_no_value_is_in_the_launch_report() {
    let key = format!("secrets.{LAUNCH_SECRET}");
    let at_key = |report: &PreflightReport| -> Vec<PreflightIssue> {
        report
            .issues
            .iter()
            .filter(|issue| matches!(&issue.kind, PreflightIssueKind::ConfigInvalid { path, .. } if *path == key))
            .cloned()
            .collect()
    };
    let unset = format!("{{ env: {UNSET_VARIABLE} }}");
    for (source, workflow) in [
        (unset.as_str(), COMMAND_NEEDING_SECRET),
        ("{ file: \"@absent\" }", COMMAND_NEEDING_SECRET),
        (unset.as_str(), AGENT_NEEDING_SECRET),
    ] {
        let probe = TempDir::new().unwrap();
        let absent = probe.path().join("absent-token");
        let fx = needing_secret(
            &source.replace("@absent", &absent.display().to_string()),
            workflow,
        );
        let (err, report) = refused_start(&fx, &named("needs")).await;
        assert_eq!(err.rule.as_deref(), Some("preflight_blocked"), "{err:?}");
        assert_eq!(report.issues.len(), 1, "{source}: {report:#?}");
        let said = at_key(&report);
        assert_eq!(said.len(), 1, "{source}: {report:#?}");
        assert_eq!(
            said[0].kind,
            PreflightIssueKind::ConfigInvalid {
                scope: "effective".into(),
                path: key.clone(),
                line: None,
                column: None,
            }
        );
        let ready = preflight(&fx, &named("needs"), PreflightMode::Readiness).await;
        assert_eq!(at_key(&ready), said, "{ready:#?}");

        let remote = fx
            .engine
            .preflight_for_caller_with_mode(&named("needs"), PreflightMode::Launch, false, true)
            .unwrap();
        let told = at_key(&remote);
        assert_eq!(told.len(), 1, "{remote:#?}");
        assert!(
            matches!(&told[0].kind, PreflightIssueKind::ConfigInvalid { scope, .. } if scope == "server"),
            "{remote:#?}"
        );
        let daemon_dir = fx.tmp.path().display().to_string();
        assert!(
            !told[0].message.contains(UNSET_VARIABLE)
                && !told[0].message.contains(&daemon_dir)
                && !told[0].fix.contains(&daemon_dir),
            "{remote:#?}"
        );

        assert_eq!(
            first_launch_refusal(&fx.engine).await,
            vec![(
                "secret_unavailable".to_string(),
                said[0].message.clone(),
                said[0].fix.clone()
            )],
            "{source}: the launch report says what the launch is refused with"
        );
    }

    // A secret no trusted layer declares is said once, in the words a launch that lost it is
    // refused with, and not again as a name the workflow's check does not know.
    let fx = launchable_fixture();
    write(
        &fx,
        "repo/.yunta/workflows/needs.yaml",
        COMMAND_NEEDING_SECRET,
    );
    let (_, report) = refused_start(&fx, &named("needs")).await;
    let undeclared = LaunchIssue::from(SecretIssue::Undeclared {
        name: SecretName::parse(LAUNCH_SECRET).unwrap(),
    });
    assert_eq!(
        report
            .issues
            .iter()
            .map(|issue| (&issue.kind, issue.message.clone(), issue.fix.clone()))
            .collect::<Vec<_>>(),
        vec![(
            &PreflightIssueKind::ConfigInvalid {
                scope: "effective".into(),
                path: key.clone(),
                line: None,
                column: None,
            },
            undeclared.message(false),
            undeclared.fix(false)
        )],
        "{report:#?}"
    );

    // A secret a provider fills a variable from is resolved by each session of that provider,
    // and `provider.status` says it as the launch is refused with it.
    let fx = launchable_fixture();
    write(
        &fx,
        ORG_CONFIG_PATH,
        &format!(
            "version: 1\nsecrets:\n  {LAUNCH_SECRET}: {unset}\nproviders:\n  claude:\n    cli: claude\n    secrets:\n      ANTHROPIC_API_KEY: {LAUNCH_SECRET}\n"
        ),
    );
    let (_, report) = refused_start(&fx, &named("launch")).await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");
    let said = at_key(&report);
    assert_eq!(said.len(), 1, "{report:#?}");
    let statuses: Vec<ProviderStatusView> =
        serde_json::from_value(call_rpc(&fx.disp, "provider.status", json!({})).await).unwrap();
    let status: Vec<Said> = statuses
        .iter()
        .find(|status| status.id == "claude")
        .expect("claude status")
        .issues
        .iter()
        .map(|issue| (issue.code.clone(), issue.message.clone(), issue.fix.clone()))
        .collect();
    let refused = launch_refusal(&fx.engine).await;
    assert_eq!(
        refused,
        vec![(
            "secret_unavailable".to_string(),
            said[0].message.clone(),
            said[0].fix.clone()
        )],
        "the launch report says what the launch is refused with"
    );
    assert_eq!(
        status, refused,
        "provider.status says what refuses the launch"
    );
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&fx.disp, "config.check", json!({})).await).unwrap();
    assert!(
        !check
            .diagnostics
            .iter()
            .any(|d| d.rule == "secret_unavailable"),
        "a value this machine lacks is not a configuration edit's to fix: {check:#?}"
    );

    let probe = TempDir::new().unwrap();
    let ran = probe.path().join("helper-ran");
    let fx = needing_secret(
        &format!(
            "{{ exec: [/bin/sh, -c, \"touch '{}'; exit 3\"] }}",
            ran.display()
        ),
        COMMAND_NEEDING_SECRET,
    );
    for mode in [PreflightMode::Launch, PreflightMode::Readiness] {
        let report = preflight(&fx, &named("needs"), mode).await;
        assert!(report.ok(), "{report:#?}");
    }
    assert!(!ran.exists(), "a check ran the secret's helper");

    let value = "launch-check-value-7c1e";
    let token = probe.path().join("token");
    std::fs::write(&token, format!("{value}\n")).unwrap();
    let fx = needing_secret(
        &format!("{{ file: \"{}\" }}", token.display()),
        COMMAND_NEEDING_SECRET,
    );
    for mode in [PreflightMode::Launch, PreflightMode::Readiness] {
        let report = preflight(&fx, &named("needs"), mode).await;
        assert!(report.ok(), "{report:#?}");
        assert!(
            !serde_json::to_string(&report).unwrap().contains(value),
            "{report:#?}"
        );
    }
}

/// A secret of a command a launch of the workflow runs is in the launch report under its key, as
/// a secret a node declares is: the command of an agent node's `run:` criterion, the seed command
/// of the environment a node needs, and a guard when a node writes the tree. The report of a
/// workflow no node of which writes the tree says nothing of a guard's secret, because no launch
/// of that run resolves it.
///
/// Reached by: `crates/engine/src/launch_check.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn a_secret_of_a_command_the_workflow_runs_is_in_the_launch_report() {
    const CHECK_COMMAND: &str =
        "commands:\n  check:\n    cmd: \"true\"\n    secrets: [LAUNCH_CHECK_TOKEN]\n";
    const READ_ONLY: &str = "version: 1\ndefaults:\n  role: builder\n  on_failure: { \"*\": ask }\nnodes:\n  work:\n    kind: agent\n    prompt: Summarize the repository\n    outputs:\n      summary: text\n";
    const IN_ENVIRONMENT: &str = "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    environment: db\n    script: \"true\"\n";
    let judged =
        format!("{READ_ONLY}    criteria:\n      - {{ run: check, proves: the check passes }}\n");
    let seeded = format!(
        "workspace:\n  environments:\n    db:\n      seed_command: check\n      services:\n        pg:\n          image: \"ghcr.io/org/postgres@sha256:{}\"\n          port: 5432\n",
        "c".repeat(64)
    );
    let writer = edit_workflow("");
    let key = format!("secrets.{LAUNCH_SECRET}");
    for (case, project, workflow, said) in [
        ("a criterion's command", "", judged.as_str(), true),
        (
            "an environment's seed command",
            seeded.as_str(),
            IN_ENVIRONMENT,
            true,
        ),
        (
            "a guard of a run that writes the tree",
            "guards: [check]\n",
            writer.as_str(),
            true,
        ),
        (
            "a guard of a run that writes nothing",
            "guards: [check]\n",
            READ_ONLY,
            false,
        ),
    ] {
        let fx = needing_secret(&format!("{{ env: {UNSET_VARIABLE} }}"), workflow);
        write(
            &fx,
            PROJECT_CONFIG_PATH,
            &format!("{PROJECT_CONFIG}{CHECK_COMMAND}{project}"),
        );
        for mode in [PreflightMode::Launch, PreflightMode::Readiness] {
            let report = preflight(&fx, &named("needs"), mode).await;
            let at_key = report
                .issues
                .iter()
                .filter(|issue| {
                    matches!(&issue.kind, PreflightIssueKind::ConfigInvalid { path, .. } if *path == key)
                })
                .count();
            assert_eq!(at_key, usize::from(said), "{case}: {report:#?}");
            assert_eq!(report.ok(), !said, "{case}: {report:#?}");
        }
    }
}

/// A node the request's inputs rule out for the whole run launches nothing, so the launch report
/// leaves out what only it needs: its secret, its provider, and the workflow only it calls. With
/// inputs that let it run the report says each, and `run.start` decides by the same report. A
/// node whose `when:` waits on a gate's answer stays in the report, because the run may still
/// launch it.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn a_node_the_inputs_rule_out_is_left_out_of_the_launch_report() {
    const DEEP_INPUT: &str = "version: 1\ndefaults:\n  role: builder\n  on_failure: { \"*\": ask }\ninputs:\n  deep: { type: bool, default: false }\nnodes:\n  note:\n    kind: command\n    script: \"true\"\n";
    let unset = format!("{{ env: {UNSET_VARIABLE} }}");
    let deep = RunRequest {
        inputs: BTreeMap::from([("deep".to_string(), "true".to_string())]),
        ..named("needs")
    };
    let secret_key = format!("secrets.{LAUNCH_SECRET}");
    let names_secret = |report: &PreflightReport| {
        report.issues.iter().any(|issue| {
            matches!(&issue.kind, PreflightIssueKind::ConfigInvalid { path, .. } if *path == secret_key)
        })
    };
    let names_provider = |report: &PreflightReport| {
        report
            .issues
            .iter()
            .any(|issue| matches!(&issue.kind, PreflightIssueKind::Provider { .. }))
    };

    let fx = needing_secret(
        &unset,
        &format!("{DEEP_INPUT}  step:\n    kind: command\n    script: \"true\"\n    when: 'inputs.deep'\n    secrets: [LAUNCH_CHECK_TOKEN]\n"),
    );
    for mode in [PreflightMode::Launch, PreflightMode::Readiness] {
        let report = preflight(&fx, &named("needs"), mode).await;
        assert!(report.ok(), "the node's secret is left out: {report:#?}");
    }
    let (err, report) = refused_start(&fx, &deep).await;
    assert_eq!(err.rule.as_deref(), Some("preflight_blocked"), "{err:?}");
    assert!(names_secret(&report), "{report:#?}");
    let started: RunView =
        serde_json::from_value(call_rpc(&fx.disp, "run.start", json!(named("needs"))).await)
            .unwrap();
    assert_eq!(started.status, RunStatus::Finished, "{started:#?}");

    let fx = needing_secret(
        &unset,
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  ask:\n    kind: gate\n    options: [{ id: go, label: Go }, { id: stop, label: Stop }]\n  step:\n    kind: command\n    script: \"true\"\n    after: [ask]\n    when: 'gates.ask == \"go\"'\n    secrets: [LAUNCH_CHECK_TOKEN]\n",
    );
    let report = preflight(&fx, &named("needs"), PreflightMode::Launch).await;
    assert!(
        names_secret(&report),
        "a gate's answer rules nothing out: {report:#?}"
    );

    // On this machine `claude` cannot launch, so a session of `builder` is refused.
    let fx = fixture();
    for (case, node) in [
        (
            "its provider",
            "  review:\n    kind: agent\n    when: 'inputs.deep'\n    prompt: Review the repository\n    outputs:\n      summary: text\n",
        ),
        (
            "the workflow only it calls",
            "  sub:\n    kind: call\n    when: 'inputs.deep'\n    workflow: launch\n",
        ),
    ] {
        write(
            &fx,
            "repo/.yunta/workflows/needs.yaml",
            &format!("{DEEP_INPUT}{node}"),
        );
        let report = preflight(&fx, &named("needs"), PreflightMode::Launch).await;
        assert!(report.ok(), "{case} is left out: {report:#?}");
        let report = preflight(&fx, &deep, PreflightMode::Launch).await;
        assert!(names_provider(&report), "{case} is said: {report:#?}");
    }
}

/// The start checks the gateway of every agent profile a node names, whatever the run's inputs, so a
/// gateway the configuration gets wrong refuses the start for an agent profile that only a node the
/// inputs rule out names. The launch report says it as that provider's issue under the rule the
/// start refuses with, in readiness too, and `run.start` is refused as the configuration's
/// fault: the request overrides nothing, so no override of its own is at fault. With inputs that
/// let the node run, the launch check says the same provider once. An agent profile the request puts on
/// such a node is an agent profile a node names too, so its gateway is never the request's own issue.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/domain/src/config.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn a_gateway_fault_of_an_agent_profile_only_a_ruled_out_node_names_is_the_providers_issue() {
    let fx = launchable_fixture();
    write(
        &fx,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway: \"https://gw.example.com\"\n    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n",
    );
    write(
        &fx,
        "repo/.yunta/workflows/needs.yaml",
        "version: 1\ndefaults:\n  role: builder\n  on_failure: { \"*\": ask }\ninputs:\n  deep: { type: bool, default: false }\nnodes:\n  note:\n    kind: command\n    script: \"true\"\n  review:\n    kind: agent\n    when: 'inputs.deep'\n    prompt: Review the repository\n    outputs:\n      summary: text\n  audit:\n    kind: agent\n    when: 'inputs.deep'\n    prompt: Audit the repository\n    outputs:\n      summary: text\n",
    );
    let the_providers = PreflightIssueKind::Provider {
        provider: "claude".into(),
        issue: "unknown_gateway_secret".into(),
        binary: None,
    };

    let ruled_out = named("needs");
    let (_, report) = refused_alike(&fx, &ruled_out, "unknown_gateway_secret", |kind| {
        *kind == the_providers
    })
    .await;
    assert_eq!(kinds(&report), vec![&the_providers], "{report:#?}");
    let err = rpc(&fx.disp, "run.start", json!(ruled_out))
        .await
        .expect_err("the launch report blocks the start");
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    let ready = preflight(&fx, &ruled_out, PreflightMode::Readiness).await;
    assert_eq!(ready.issues, report.issues, "{ready:#?}");

    let deep = RunRequest {
        inputs: BTreeMap::from([("deep".to_string(), "true".to_string())]),
        ..named("needs")
    };
    let (_, report) = refused_alike(&fx, &deep, "unknown_gateway_secret", |kind| {
        matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == "claude")
    })
    .await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");

    // `other` is on a provider nothing declares, a second fault the start's check never reaches.
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}  other:\n    provider: ghost\n"),
    );
    let put_on_a_node = RunRequest {
        agent_profiles: BTreeMap::from([("audit".to_string(), AgentName::parse("other").unwrap())]),
        ..named("needs")
    };
    let (_, report) = refused_alike(&fx, &put_on_a_node, "unknown_gateway_secret", |kind| {
        *kind == the_providers
    })
    .await;
    assert_eq!(kinds(&report), vec![&the_providers], "{report:#?}");
}

/// A gateway fault is never the request's own while the agent profiles the nodes use fail the start's
/// check. An agent profile a node's agent profile falls back to is checked for that node, so the request naming
/// it in an override no node takes makes no fault of the configuration its own; and a provider a
/// node's agent profile is on stays the configuration's when such an override names another agent profile on
/// it. In both the report says the one provider issue the start refuses with, and `run.start` is
/// refused as the configuration's fault.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn a_gateway_fault_a_node_reaches_is_never_the_requests_override() {
    let fx = launchable_fixture();
    write(
        &fx,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway: \"https://gw.example.com\"\n    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n",
    );
    // `builder` falls back to `spare`, on a provider nothing declares; `another` is on `claude`.
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}    fallback: [spare]\n  another:\n    provider: claude\n  spare:\n    provider: ghost\n"),
    );
    write(
        &fx,
        "repo/.yunta/workflows/pinned.yaml",
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\ninputs:\n  deep: { type: bool, default: false }\nnodes:\n  note:\n    kind: command\n    script: \"true\"\n  review:\n    kind: agent\n    role: builder\n    when: 'inputs.deep'\n    prompt: Review the repository\n    outputs:\n      summary: text\n",
    );
    let the_providers = PreflightIssueKind::Provider {
        provider: "claude".into(),
        issue: "unknown_gateway_secret".into(),
        binary: None,
    };

    for unused_default in ["spare", "another"] {
        let req = RunRequest {
            agent_profiles: BTreeMap::from([(
                "*".to_string(),
                AgentName::parse(unused_default).unwrap(),
            )]),
            ..named("pinned")
        };
        let (_, report) = refused_alike(&fx, &req, "unknown_gateway_secret", |kind| {
            *kind == the_providers
        })
        .await;
        assert_eq!(
            kinds(&report),
            vec![&the_providers],
            "`*: {unused_default}`: {report:#?}"
        );
        let err = rpc(&fx.disp, "run.start", json!(req))
            .await
            .expect_err("the launch report blocks the start");
        assert_eq!(
            err.code,
            ErrorCode::Refused,
            "`*: {unused_default}`: {err:?}"
        );
    }
}

/// A gateway fault is the request's own when the agent profiles the nodes use pass the start's check
/// and an agent profile only its override names does not, whatever the two providers share: a person's
/// stale `providers.claude` entry leaves the bare CLI ambiguous, the node's agent profile is on the
/// organization's profile of that CLI, and the request's `*` override, which no node takes,
/// names an agent profile on the bare CLI. The report says that one issue as the request's, `run.start`
/// is refused as the request's fault, and the same request without the override passes.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn a_gateway_fault_of_a_bare_cli_only_the_override_names_is_the_requests() {
    let fx = launchable_fixture();
    write(
        &fx,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  claude-corp:\n    cli: claude\n    gateway: \"https://claude.gw.example.com\"\n  codex-corp:\n    cli: codex\n    gateway: \"https://codex.gw.example.com\"\n",
    );
    // Dropped as the layers merge: it rebinds a CLI the organization binds to a gateway.
    write(
        &fx,
        "person/config.yaml",
        "version: 1\nproviders:\n  claude:\n    cli: codex\n",
    );
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        "version: 1\nlimits:\n  parallel_runs: 1\nagent_profiles:\n  primary:\n    provider: claude-corp\n  spare:\n    provider: claude\n",
    );
    write(
        &fx,
        "repo/.yunta/workflows/pinned.yaml",
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  work:\n    kind: agent\n    role: primary\n    prompt: Summarize the repository\n    outputs:\n      summary: text\n",
    );
    let unused_default = RunRequest {
        agent_profiles: BTreeMap::from([("*".to_string(), AgentName::parse("spare").unwrap())]),
        ..named("pinned")
    };
    let the_requests = PreflightIssueKind::OverrideInvalid {
        rule: "ambiguous_cli_gateway_binding".into(),
    };

    let (_, report) = refused_alike(
        &fx,
        &unused_default,
        "ambiguous_cli_gateway_binding",
        |kind| *kind == the_requests,
    )
    .await;
    assert_eq!(kinds(&report), vec![&the_requests], "{report:#?}");
    let err = rpc(&fx.disp, "run.start", json!(unused_default))
        .await
        .expect_err("the launch report blocks the start");
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");

    let without = preflight(&fx, &named("pinned"), PreflightMode::Launch).await;
    assert!(without.ok(), "{without:#?}");
}

/// An agent profile a node names that nothing declares is one fault, said once: the start's gateway
/// check refuses that name too, read as a provider, and the report does not say it again. The
/// request's `*` override, which no node takes, names a declared agent profile on a provider nothing
/// declares; it answers for that only once the nodes' own agent profiles pass the check, so declaring a
/// agent profile under the missing name leaves the override as the one issue, the request's.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn a_missing_agent_profile_is_said_once_and_the_requests_unused_override_after_it() {
    let fx = launchable_fixture();
    let builder_on_ghost = PROJECT_CONFIG.replace("provider: claude", "provider: ghost");
    write(&fx, PROJECT_CONFIG_PATH, &builder_on_ghost);
    write(
        &fx,
        "repo/.yunta/workflows/ghosts.yaml",
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  review:\n    kind: agent\n    role: ghost\n    prompt: Review the repository\n    outputs:\n      summary: text\n",
    );
    let unused_default = RunRequest {
        agent_profiles: BTreeMap::from([("*".to_string(), AgentName::parse("builder").unwrap())]),
        ..named("ghosts")
    };

    let (err, report) = refused_start(&fx, &unused_default).await;
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::MissingAgentProfiles {
            agent_profiles: vec!["ghost".into()],
        }],
        "{report:#?}"
    );
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");

    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!("{builder_on_ghost}  ghost:\n    provider: claude\n"),
    );
    let (err, report) = refused_start(&fx, &unused_default).await;
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::OverrideInvalid {
            rule: "unknown_provider".into(),
        }],
        "{report:#?}"
    );
    assert!(
        report.issues[0].message.contains("`builder`"),
        "{report:#?}"
    );
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
}

/// `provider` lists `ids`, each with the levels Low and High.
fn offer(fx: &Fixture, provider: &str, ids: &[&str]) {
    let cli = KnownCli::from_id(provider);
    let listed = ids.iter().map(|id| ListedModel {
        id: (*id).to_owned(),
        efforts: Some(vec!["low".into(), "high".into()]),
        ..ListedModel::default()
    });
    let offered = ProviderModels {
        cli,
        default_model: None,
        models: models(cli, listed.collect()),
    };
    let provider = ProviderId::parse(provider).unwrap();
    fx.engine
        .record_models(&HostConfig::default(), &provider, offered);
}

/// `config.check` reads every list of the configuration, whoever uses it: an entry with a level
/// written wrong is refused in the words of the start, once its provider has listed the model.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn config_check_says_the_level_written_wrong_in_a_list() {
    let fx = launchable_fixture();
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!(
            "{PROJECT_CONFIG}  unused:\n    provider: claude\n    \
             fallback: [\"claude/opus:hgih\", claude/claude-opus-5-6]\n"
        ),
    );
    let check = || async {
        let check = call_rpc(&fx.disp, "config.check", json!({})).await;
        let check: WorkflowCheckView = serde_json::from_value(check).unwrap();
        let said = check.diagnostics.into_iter();
        said.map(|it| (it.rule, it.message, it.fix))
            .collect::<Vec<_>>()
    };
    assert_eq!(check().await, [], "nobody listed a model yet");

    offer(&fx, "claude", &["claude-sonnet-5", "claude-opus-5-6"]);
    assert_eq!(
        check().await,
        [(
            "effort_not_offered".to_owned(),
            "unused falls back to `claude/opus:hgih`, and Opus 5.6 has no Hgih.".to_owned(),
            "Use Low or High.".to_owned()
        )]
    );
}

/// `ship` with its inputs and `picks` for its sessions, each as a person writes one.
fn ship_with(picks: &[&str]) -> RunRequest {
    RunRequest {
        models: picks.iter().map(|pick| pick.parse().unwrap()).collect(),
        ..ship(&[])
    }
}

/// A model a request picks and no session can run is in the launch report like any other
/// refusal: a step or an agent profile the run does not have, a model nobody lists, one several
/// providers list, the newest version of a provider with no list, and a level the model lacks.
///
/// Reached by: `crates/engine/src/model_picks.rs`, `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn every_pick_the_start_refuses_is_in_the_launch_report() {
    let fx = launchable_fixture();
    offer(&fx, "claude", &["claude-sonnet-5", "claude-opus-5-6"]);
    for (picks, rule) in [
        (&["absent=claude-opus-5-6"][..], "unknown_node"),
        (&["@absent=claude-opus-5-6"], "unknown_role"),
        (&["absent/claude-opus-5-6"], "unknown_provider"),
        (&["claude-opus-5-6:max"], "effort_not_offered"),
        (&["opsu"], "unknown_model"),
        (
            &["claude-opus-5-6", "claude-sonnet-5"],
            "model_picked_twice",
        ),
        (&["codex/gpt-astra"], "models_not_listed"),
    ] {
        let said = |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::OverrideInvalid { rule: said } if said == rule);
        refused_alike(&fx, &ship_with(picks), rule, said).await;
    }
}

/// A teammate who may start runs on the server picks among the models the organization allows,
/// and no other: the report says it, and the start is refused with nothing written.
///
/// Reached by: `crates/domain/src/policy.rs`, `crates/engine/src/model_picks.rs`, `crates/server/src/policy.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_remote_agent_profile_cannot_pick_a_model_the_policy_refuses() {
    let fx = launchable_fixture();
    offer(&fx, "claude", &["claude-sonnet-5", "claude-opus-5-6"]);
    save_policy(
        &fx,
        OrgPolicy {
            models_allow: vec!["claude/sonnet".into()],
            ..OrgPolicy::default()
        },
    )
    .await;
    let teammate =
        AuthContext::remote_principal("bob".into(), Role::Runner, Some("default".into()));
    let ask = |method: &'static str, model: &str| {
        let request = RpcRequest::new(RpcId::Number(1), method, json!(ship_with(&[model])));
        fx.disp.handle_with_auth(request, Surface::Web, &teammate)
    };
    let report = ask("run.preflight", "claude-opus-5-6").await;
    let report: PreflightReport = serde_json::from_value(report.result.unwrap()).unwrap();
    let denied = PreflightIssueKind::PolicyDenied {
        rule: "policy_model_denied".into(),
    };
    assert_eq!(kinds(&report), [&denied], "{report:#?}");
    let refused = ask("run.start", "claude-opus-5-6").await;
    let refused = refused.error.expect("the policy refuses the model").data;
    assert_eq!(PreflightReport::of_refusal(&refused), Some(report));
    assert!(fx.engine.list_runs().unwrap().is_empty());

    let started = ask("run.start", "claude-sonnet-5").await;
    assert!(started.error.is_none(), "{:?}", started.error);
}

/// `run.start`, `decision.resolve` and `run.resume` each take a model, and the run opens its
/// session with it. The answer to a decision says which one it goes on with.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_model_goes_with_a_start_an_answer_and_a_resume() {
    let fx = launchable_fixture();
    offer(
        &fx,
        "claude",
        &["claude-sonnet-5", "claude-opus-5-6", "claude-haiku-5-5"],
    );
    let quota = ProtocolTestMode::QuotaExhaustedFirst { fail_count: 2 };
    let factory = ProtocolTestProvider::factory(quota, TestProviderTrace::new());
    fx.engine.set_provider_factory(factory);
    let request = RunRequest {
        gates: BTreeMap::from([(
            GateId::parse("entry").unwrap(),
            OptionId::parse("go").unwrap(),
        )]),
        ..ship_with(&["claude-opus-5-6"])
    };
    let run: RunView =
        serde_json::from_value(call_rpc(&fx.disp, "run.start", json!(request)).await).unwrap();
    let answer = |run: &RunView, option: &str, model: Option<&str>| {
        let decision = run.decisions.iter().find(|decision| decision.open);
        json!({
            "run_id": run.id,
            "decision_id": decision.expect("the run waits on its failure").id,
            "option": option,
            "model": model.map(|id| json!({ "model": id })),
        })
    };
    let retry = answer(&run, "retry", Some("claude-haiku-5-5"));
    let answered: DecisionResolveResult =
        serde_json::from_value(call_rpc(&fx.disp, "decision.resolve", retry).await).unwrap();
    let goes_on_with = answered.picked.map(|model| model.to_string());
    assert_eq!(goes_on_with.as_deref(), Some("Haiku 5.5"));
    let stop = answer(&answered.run, "stop", None);
    call_rpc(&fx.disp, "decision.resolve", stop).await;
    let resume = json!({ "run_id": run.id, "model": { "model": "claude-sonnet-5" } });
    let resumed: RunResumeResult =
        serde_json::from_value(call_rpc(&fx.disp, "run.resume", resume).await).unwrap();
    let done = resumed.run;
    assert_eq!(done.status, RunStatus::Finished, "{done:#?}");
    let ran: Vec<_> = done.sessions.iter().map(|each| &each.model_name).collect();
    assert_eq!(ran, ["Opus 5.6", "Haiku 5.5", "Sonnet 5"]);
}

/// Whatever a person gives a run that is already going is read against the lists as a start
/// reads it, and the answer says what the launch report would: the model of a retry or a resume,
/// the agent profile of a resume, and the definition a `rebind` applies with the agent profiles it adds to take
/// over. An answer sent again says the same as the first.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/model_picks.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/resolution.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_run_that_goes_on_says_the_warnings_of_a_start() {
    let fx = launchable_fixture();
    offer(&fx, "claude", &["claude-sonnet-5", "claude-opus-5-6"]);
    let quota = ProtocolTestMode::QuotaExhaustedFirst { fail_count: 6 };
    let factory = ProtocolTestProvider::factory(quota, TestProviderTrace::new());
    fx.engine.set_provider_factory(factory);
    let spare = "  spare:\n    provider: claude\n    model: claude-haiku-9-7\n";
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}{spare}"),
    );
    let unlisted = |id: &str| {
        json!([format!(
            "Claude Code does not list `{id}`. Yunta passes it as you wrote it."
        )])
    };
    let request = RunRequest {
        gates: BTreeMap::from([(
            GateId::parse("entry").unwrap(),
            OptionId::parse("go").unwrap(),
        )]),
        ..ship_with(&["claude/claude-haiku-9-9"])
    };
    let report = call_rpc(&fx.disp, "run.preflight", json!(request)).await;
    let said = report["warnings"].as_array().unwrap();
    assert!(
        said.contains(&unlisted("claude-haiku-9-9")[0]),
        "{report:#}"
    );

    let run = call_rpc(&fx.disp, "run.start", json!(request)).await;
    let run_id = run["id"].clone();
    let haiku = json!({ "provider": "claude", "model": "claude-haiku-9-9" });
    let answer = |run: &Value, option: &str, model: &Value| {
        let mut decisions = run["decisions"].as_array().unwrap().iter();
        let open = decisions.find(|decision| decision["open"] == true);
        json!({
            "run_id": run_id,
            "decision_id": open.expect("the run waits on its failure")["id"],
            "option": option,
            "model": model,
        })
    };

    let retry = answer(&run, "retry", &haiku);
    let retried = call_rpc(&fx.disp, "decision.resolve", retry.clone()).await;
    let again = call_rpc(&fx.disp, "decision.resolve", retry).await;
    for answered in [&retried, &again] {
        assert_eq!(answered["picked"]["name"], "Haiku 9.9");
        assert_eq!(answered["warnings"], unlisted("claude-haiku-9-9"));
    }

    let stop = answer(&retried["run"], "stop", &Value::Null);
    let stopped = call_rpc(&fx.disp, "decision.resolve", stop).await;
    assert!(stopped.get("warnings").is_none(), "{stopped:#}");
    let with_a_model = json!({ "run_id": run_id, "model": haiku });
    let resumed = call_rpc(&fx.disp, "run.resume", with_a_model).await;
    assert_eq!(resumed["model"]["name"], "Haiku 9.9");
    assert_eq!(resumed["warnings"], unlisted("claude-haiku-9-9"));

    let mut run = resumed["run"].clone();
    for (now, model) in [
        ("model: claude-haiku-9-8", "claude-haiku-9-8"),
        ("model: sonnet\n    fallback: [spare]", "claude-haiku-9-7"),
    ] {
        let changed = PROJECT_CONFIG.replace("model: sonnet", now);
        write(&fx, PROJECT_CONFIG_PATH, &format!("{changed}{spare}"));
        let rebind = answer(&run, "rebind", &Value::Null);
        let rebound = call_rpc(&fx.disp, "decision.resolve", rebind.clone()).await;
        let again = call_rpc(&fx.disp, "decision.resolve", rebind).await;
        for answered in [&rebound, &again] {
            assert_eq!(answered["rebound"][0]["agent_profile"], "builder", "{now}");
            assert_eq!(answered["warnings"], unlisted(model), "{now}");
        }
        run = rebound["run"].clone();
    }

    let stop = answer(&run, "stop", &Value::Null);
    call_rpc(&fx.disp, "decision.resolve", stop).await;
    let with_an_agent_profile = json!({ "run_id": run_id, "agent_profile_override": "spare" });
    let resumed = call_rpc(&fx.disp, "run.resume", with_an_agent_profile).await;
    assert_eq!(resumed["run"]["status"], "finished", "{resumed:#}");
    assert_eq!(resumed["model"]["name"], "Haiku 9.7", "{resumed:#}");
    assert_eq!(resumed["warnings"], unlisted("claude-haiku-9-7"));
}

/// A start asks a provider nobody asked yet for its models, and the report a person reads before
/// it asks nobody. So the answer of the start says what its own check warns about. The same start
/// sent again checks nothing, and answers the run alone.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/protocol/src/methods.rs`, `crates/engine/src/launches.rs`, `crates/engine/src/engine.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_start_says_the_warnings_of_its_own_check() {
    use yunta_testkit::models::{plant_cli, DoubleModel};

    let fx = served(launchable_fixture().tmp);
    let bin = fx.tmp.path().join("home/.local/bin");
    let sonnet = DoubleModel::new("claude-sonnet-5", "Sonnet 5", &["low", "high"]);
    plant_cli(&bin, KnownCli::Claude, &[sonnet]);
    let request = RunRequest {
        models: vec!["claude/claude-haiku-9-9".parse().unwrap()],
        idempotency_key: Some("haiku".into()),
        ..named("launch")
    };
    let report: PreflightReport =
        serde_json::from_value(call_rpc(&fx.disp, "run.preflight", json!(request)).await).unwrap();
    assert!(report.ok() && report.warnings.is_empty(), "{report:#?}");

    let started = call_rpc(&fx.disp, "run.start", json!(request)).await;
    assert_eq!(started["status"], "waiting", "{started:#}");
    assert_eq!(
        started["warnings"],
        json!(["Claude Code does not list `claude-haiku-9-9`. Yunta passes it as you wrote it."]),
        "{started:#}"
    );
    let mut again = call_rpc(&fx.disp, "run.start", json!(request)).await;
    assert!(again.get("warnings").is_none(), "{again:#}");
    again["warnings"] = started["warnings"].clone();
    assert_eq!(again, started, "the key gives back its run");
}

/// The agent profile a person names for a resume can be of a provider nobody asked for its models. Its
/// CLI is asked before the run goes on, as a start asks one, so the answer warns of a model that
/// CLI does not list. A CLI that gives no list stops nothing.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/launches.rs`, `crates/engine/src/model_lists.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_resume_asks_the_provider_of_the_agent_profile_it_names() {
    use yunta_testkit::models::{break_cli, plant_cli, starts, DoubleModel};

    let fx = served(launchable_fixture().tmp);
    let bin = fx.tmp.path().join("home/.local/bin");
    let astra = DoubleModel::new("gpt-6.3-astra", "GPT 6.3 Astra", &["low", "high"]);
    let codex = plant_cli(&bin, KnownCli::Codex, &[astra]);
    let [claude, agy] =
        [KnownCli::Claude, KnownCli::Antigravity].map(|cli| plant_cli(&bin, cli, &[]));
    for signed_out in [&claude, &agy] {
        break_cli(signed_out, "not signed in");
    }
    let spares = "  spare:\n    provider: codex\n    model: gpt-6.9-nova\n  silent:\n    provider: antigravity\n    model: gemini-9-neon\n";
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}{spares}"),
    );
    // The step fails, for nobody is signed in to its CLI. Its question waits before and after
    // each resume, so no session starts a CLI after that.
    let request = RunRequest {
        gates: BTreeMap::from([(
            GateId::parse("entry").unwrap(),
            OptionId::parse("go").unwrap(),
        )]),
        ..named("launch")
    };
    let run = call_rpc(&fx.disp, "run.start", json!(request)).await;
    for (agent_profile, warnings) in [
        (
            "spare",
            json!(["Codex does not list `gpt-6.9-nova`. Yunta passes it as you wrote it."]),
        ),
        ("silent", Value::Null),
    ] {
        call_rpc(&fx.disp, "run.stop", json!({ "run_id": run["id"] })).await;
        let asked = (starts(&codex), starts(&agy));
        let resume = json!({ "run_id": run["id"], "agent_profile_override": agent_profile });
        let resumed = call_rpc(&fx.disp, "run.resume", resume).await;
        assert_eq!(resumed["run"]["status"], "waiting", "{resumed:#}");
        assert_eq!(resumed["warnings"], warnings, "{resumed:#}");
        assert_ne!(
            (starts(&codex), starts(&agy)),
            asked,
            "{agent_profile} was asked"
        );
    }
}

/// A run a schedule starts is judged by the version its configuration's rule stands for that
/// day, and opens its session with that version: nobody is there to change a version the
/// organization does not allow yet.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/policy.rs`, `crates/engine/src/launches.rs`, `crates/engine/src/model_lists.rs`
#[tokio::test]
async fn a_schedule_is_judged_by_the_version_its_run_fixes() {
    let fx = launchable_fixture();
    write(
        &fx,
        "repo/.yunta/workflows/nightly.yaml",
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  work:\n    kind: agent\n    role: builder\n    prompt: Summarize the repository\n    outputs:\n      summary: text\n",
    );
    offer(&fx, "claude", &["claude-sonnet-5", "claude-sonnet-4-6"]);
    let nightly = json!({
        "name": "nightly",
        "workflow": "nightly",
        "cron": "0 3 * * *",
        "overlap": "allow",
        "catchup": "skip",
    });
    call_rpc(&fx.disp, "schedule.set", nightly).await;
    let night = 1_780_000_000_000;
    let day = 86_400_000;
    let allow = |model: &str| OrgPolicy {
        models_allow: vec![model.to_owned()],
        ..OrgPolicy::default()
    };

    let fire = |at: i64| {
        fx.disp
            .fire_schedule_slot("nightly", at, Actor::engine(), false)
    };
    save_policy(&fx, allow("claude-haiku-4-5")).await;
    let refused = fire(night).await.expect_err("no Sonnet is allowed");
    assert_eq!(refused.rule.as_deref(), Some("policy_model_denied"));
    assert!(
        format!("{refused:?}").contains("`claude-sonnet-5`"),
        "{refused:?}"
    );
    assert!(fx.engine.list_runs().unwrap().is_empty());

    for (nights, allowed, runs) in [
        (1, "claude-sonnet-4-6", "Sonnet 4.6"),
        (2, "claude-sonnet-5", "Sonnet 5"),
    ] {
        save_policy(&fx, allow(allowed)).await;
        let fired = fire(night + nights * day).await.unwrap();
        let run_id = fired.run_id.expect("it fired");
        let run = || fx.engine.get_run(&run_id).unwrap();
        until("the scheduled run ending", || run().status.is_final()).await;
        let run = run();
        let ran: Vec<_> = run.sessions.iter().map(|each| &each.model_name).collect();
        assert_eq!(ran, [runs]);
    }
}
