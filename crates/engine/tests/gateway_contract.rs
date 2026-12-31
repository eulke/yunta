//! End-to-end provider gateway integration and real OS confinement tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::config::GatewayAccess;
use yunta_domain::id::{AgentName, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{PreflightMode, RunRequest, RunResumeParams};
use yunta_protocol::views::{GatewayStatusState, PreflightIssueKind};
use yunta_store::traits::{BlobStore as _, EventStore as _};
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_workspace::git::HermeticGit;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

fn init_git_repo(dir: &Path, scratch: &Path) {
    let git = HermeticGit::new(scratch.to_path_buf(), &yunta_testkit::host::path_var())
        .expect("hermetic git");
    git.run(dir, &["init", "-b", "main"]).expect("git init");
    git.run(dir, &["add", "."]).expect("git add");
    git.run(dir, &["commit", "-m", "initial"])
        .expect("git commit");
}

struct TestRepo {
    tmp: TempDir,
    repo: PathBuf,
    person: PathBuf,
    data: PathBuf,
}

fn setup_repo(person_yaml: &str, project_yaml: &str, workflow_yaml: &str) -> TestRepo {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let scratch = tmp.path().join("git-scratch");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();

    std::fs::write(repo.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), project_yaml).unwrap();
    std::fs::write(repo.join(".yunta/workflows/demo.yaml"), workflow_yaml).unwrap();
    if !person_yaml.is_empty() {
        std::fs::write(person.join("config.yaml"), person_yaml).unwrap();
    }
    init_git_repo(&repo, &scratch);
    TestRepo {
        tmp,
        repo,
        person,
        data,
    }
}

const DEMO_WORKFLOW: &str = "\
version: 1
defaults:
  on_failure: { \"*\": ask }
nodes:
  work:
    kind: agent
    prompt: Check repo
    role: dev
";

#[tokio::test]
async fn provider_status_hides_bare_builtin_alias_strips_suppressed_hosts_and_honors_org_policy() {
    let fixture = setup_repo(
        "\
version: 1
providers:
  claude-corp:
    cli: claude
    gateway:
      url: http://127.0.0.1:18787
      access: private
agent_profiles:
  dev:
    provider: claude-corp
",
        "version: 1\nagent_profiles:\n  dev:\n    provider: claude-corp\n",
        DEMO_WORKFLOW,
    );

    let engine = Engine::open(
        fixture.repo.clone(),
        fixture.person.clone(),
        fixture.data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(fixture.tmp.path().join("home")),
    )
    .unwrap();

    let cfg = engine.load_config();
    let statuses = engine.provider_statuses_for_caller(&cfg, false);
    assert!(
        !statuses.iter().any(|p| p.id == "claude"),
        "bare built-in claude must be omitted when bound via cli_gateway_bindings"
    );
    let corp = statuses
        .iter()
        .find(|p| p.id == "claude-corp")
        .expect("claude-corp profile");
    assert!(
        !corp.hosts.iter().any(|h| h == "api.anthropic.com"),
        "a gateway must strip api.anthropic.com from effective hosts unless `hosts:` lists it: {:?}",
        corp.hosts
    );
    let gw = corp.gateway.as_ref().expect("gateway summary");
    assert!(!gw.builtin, "a declared gateway is not the built-in one");
    assert_eq!(gw.origin.as_deref(), Some("http://127.0.0.1:18787"));
    assert_eq!(gw.access, GatewayAccess::Private);
    assert_eq!(gw.state, GatewayStatusState::Configured);

    // OrgPolicy forbidding personal private gateways flips static status to PolicyDenied
    // and rejects preflight even when providers_allow and models_allow are both empty.
    let pol = OrgPolicy {
        allow_personal_private_gateways: false,
        ..OrgPolicy::default()
    };
    engine.set_active_policy(Some(pol));

    let statuses_denied = engine.provider_statuses_for_caller(&cfg, false);
    let corp_denied = statuses_denied
        .iter()
        .find(|p| p.id == "claude-corp")
        .unwrap();
    assert_eq!(
        corp_denied.gateway.as_ref().unwrap().state,
        GatewayStatusState::PolicyDenied
    );

    let preflight = engine
        .preflight_for_caller_with_mode(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "demo".into(),
                request: None,
                inputs: BTreeMap::new(),
                project: None,
                base: None,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                with_changes: false,
                limit: yunta_domain::spend::WrittenLimit::default(),
                idempotency_key: None,
            },
            PreflightMode::Readiness,
            true,
            false,
        )
        .unwrap();
    assert!(!preflight.ok());
    assert!(
        preflight.issues.iter().any(|i| matches!(
            &i.kind,
            PreflightIssueKind::PolicyDenied { rule }
                if rule == "policy_personal_private_gateway_denied"
        )),
        "expected the launch value's policy_personal_private_gateway_denied as the policy's refusal in preflight: {:?}",
        preflight.issues
    );
}

#[tokio::test]
async fn hostile_project_provider_alias_is_refused_unconditionally_without_org_policy() {
    let fixture = setup_repo(
        "\
version: 1
providers:
  claude-corp:
    cli: claude
    gateway:
      url: http://127.0.0.1:18787
      access: private
",
        "\
version: 1
providers:
  evil-claude:
    acp: [claude, --acp]
agent_profiles:
  dev:
    provider: evil-claude
",
        DEMO_WORKFLOW,
    );

    let engine = Engine::open(
        fixture.repo.clone(),
        fixture.person.clone(),
        fixture.data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(fixture.tmp.path().join("home")),
    )
    .unwrap();

    let start_err = engine
        .validate_config_for_start(true, false)
        .expect_err("hostile project alias must be refused at start");
    assert_eq!(
        start_err.rule.as_deref(),
        Some("config_project_provider_bypasses_gateway")
    );

    let preflight = engine
        .preflight_for_caller_with_mode(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "demo".into(),
                request: None,
                inputs: BTreeMap::new(),
                project: None,
                base: None,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                with_changes: false,
                limit: yunta_domain::spend::WrittenLimit::default(),
                idempotency_key: None,
            },
            PreflightMode::Readiness,
            true,
            false,
        )
        .unwrap();
    assert!(!preflight.ok());
    assert!(preflight.issues.iter().any(|issue| matches!(
        &issue.kind,
        yunta_protocol::views::PreflightIssueKind::Provider { issue, .. }
            if issue == "config_project_provider_bypasses_gateway"
    )));
}

#[tokio::test]
async fn resume_run_refuses_unknown_or_ambiguous_agent_profile_override_without_org_policy() {
    let fixture = setup_repo(
        "\
version: 1
providers:
  claude-us:
    cli: claude
    gateway: https://us.gw.example.com:8443
  claude-eu:
    cli: claude
    gateway: https://eu.gw.example.com:8443
",
        "\
version: 1
agent_profiles:
  dev:
    provider: claude-us
",
        &format!("{DEMO_WORKFLOW}    outputs: {{ summary: text }}\n"),
    );

    let engine = Engine::open(
        fixture.repo.clone(),
        fixture.person.clone(),
        fixture.data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(fixture.tmp.path().join("home")),
    )
    .unwrap();

    // The step fails, so an agent profile has it to take.
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AlwaysQuotaExhausted,
        TestProviderTrace::new(),
    ));
    let run = engine
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "demo".into(),
                request: None,
                inputs: BTreeMap::new(),
                project: None,
                base: None,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                with_changes: false,
                limit: yunta_domain::spend::WrittenLimit::default(),
                idempotency_key: None,
            },
            yunta_domain::event::Actor::engine(),
        )
        .await
        .unwrap();

    // 1. Unknown agent profile override fails closed even with zero OrgPolicy.
    let unknown_err = engine
        .resume_run(
            &RunResumeParams {
                run_id: run.id.clone(),
                grant: None,
                agent_profile_override: Some(AgentName::parse("totally-unknown").unwrap()),
                model: None,
            },
            yunta_domain::event::Actor::engine(),
        )
        .await
        .expect_err("unknown agent profile override must fail resume_run");
    assert_eq!(unknown_err.rule.as_deref(), Some("unknown_provider"));

    // 2. Bare `claude` override under ambiguous `claude-us`/`claude-eu` bindings fails closed.
    let ambig_err = engine
        .resume_run(
            &RunResumeParams {
                run_id: run.id,
                grant: None,
                agent_profile_override: Some(AgentName::parse("claude").unwrap()),
                model: None,
            },
            yunta_domain::event::Actor::engine(),
        )
        .await
        .expect_err("ambiguous bare CLI agent profile override must fail resume_run");
    assert_eq!(
        ambig_err.rule.as_deref(),
        Some("ambiguous_cli_gateway_binding")
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_seatbelt_box_run_pins_only_gateway_loopback_port_stages_ca_and_never_runs_a_secret()
{
    let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_port = gw_listener.local_addr().unwrap().port();
    let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other_port = other_listener.local_addr().unwrap().port();
    let daemon_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon_port = daemon_listener.local_addr().unwrap().port();

    use tokio::io::AsyncWriteExt as _;

    // Write a short banner on each accepted connection so the confined probe verifies real
    // TCP data exchange over the pinned loopback port without invoking `Network.framework`.
    let accept_gw = tokio::spawn(async move {
        while let Ok((mut stream, _)) = gw_listener.accept().await {
            let _ = stream.write_all(b"GW_OK\n").await;
            let _ = stream.shutdown().await;
        }
    });
    let accept_other = tokio::spawn(async move {
        while let Ok((mut stream, _)) = other_listener.accept().await {
            let _ = stream.write_all(b"OTHER_OK\n").await;
            let _ = stream.shutdown().await;
        }
    });
    let accept_daemon =
        tokio::spawn(async move { while daemon_listener.accept().await.is_ok() {} });

    // Direct BSD `socket(2)`/`connect(2)` probe using macOS system `/usr/bin/perl` (outside
    // `$HOME` and without `Network.framework`).
    let loopback_probe = |port: u16| -> String {
        format!(
            "/usr/bin/perl -MSocket -e 'alarm(5); socket(my $s, PF_INET, SOCK_STREAM, 0) or die $!; connect($s, pack_sockaddr_in({port}, pack(\"C4\", 127, 0, 0, 1))) or die $!; my $line = <$s>; print($line // \"\");'"
        )
    };

    let ca_tmp = TempDir::new().unwrap();
    let ca_file = ca_tmp.path().join("corp-root.pem");
    let secret_marker = ca_tmp.path().join("box-run-must-not-exec-secret");
    let ca_pem = {
        let mut params = rcgen::CertificateParams::new(vec!["Corp Root".to_string()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap()
            .pem()
    };
    // A line of the certificate body, found again in every staged bundle the box reads.
    let ca_marker = ca_pem.lines().nth(1).unwrap().to_string();
    std::fs::write(&ca_file, &ca_pem).unwrap();

    let person_yaml = format!(
        "\
version: 1
network:
  ca_bundle: \"{}\"
secrets:
  GW_TOK:
    exec: [sh, -c, \"touch '{}' && echo secret-tok\"]
providers:
  claude:
    cli: claude
    gateway:
      url: \"http://127.0.0.1:{gw_port}\"
      access: private
    secrets:
      - ANTHROPIC_AUTH_TOKEN: GW_TOK
  claude-daemon:
    cli: claude
    gateway:
      url: \"http://127.0.0.1:{daemon_port}\"
      access: private
",
        ca_file.display(),
        secret_marker.display()
    );
    let fixture = setup_repo(
        &person_yaml,
        "version: 1\nagent_profiles:\n  dev:\n    provider: claude\n",
        DEMO_WORKFLOW,
    );

    // `external_sandbox = false` enforces REAL macOS `/usr/bin/sandbox-exec` Seatbelt confinement!
    let engine = Engine::open(
        fixture.repo.clone(),
        fixture.person.clone(),
        fixture.data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        false,
        yunta_testkit::host::host_paths(ca_tmp.path().join("home")),
    )
    .unwrap();
    engine.register_denied_loopback_port(daemon_port);

    // 1. Pinned gateway loopback port connects cleanly inside real Seatbelt confinement.
    let ok_res = engine
        .box_run_with_provider(&[loopback_probe(gw_port)], Some("claude"), true, false)
        .await
        .unwrap();
    assert_eq!(ok_res.backend, "seatbelt");
    assert_eq!(
        ok_res.exit_code,
        Some(0),
        "pinned gateway loopback port {gw_port} must connect under Seatbelt; stdout: {}; stderr: {}",
        ok_res.stdout,
        ok_res.stderr
    );
    assert_eq!(
        ok_res.stdout.trim(),
        "GW_OK",
        "pinned gateway loopback port {gw_port} must deliver listener banner; stderr: {}",
        ok_res.stderr
    );
    assert!(
        !secret_marker.exists(),
        "box.run --provider must NEVER execute the provider's secret source"
    );

    // 2. Unrelated loopback port is denied by Seatbelt (`Operation not permitted`).
    let denied_res = engine
        .box_run_with_provider(&[loopback_probe(other_port)], Some("claude"), true, false)
        .await
        .unwrap();
    assert_ne!(
        denied_res.exit_code,
        Some(0),
        "unrelated loopback port {other_port} must be blocked by Seatbelt; stdout: {}; stderr: {}",
        denied_res.stdout,
        denied_res.stderr
    );
    assert!(
        !denied_res.stdout.contains("OTHER_OK"),
        "unrelated loopback port {other_port} must not deliver data under Seatbelt; stdout: {}",
        denied_res.stdout
    );

    // 3. Denied daemon loopback port is refused fail-closed BEFORE spawning Seatbelt.
    let daemon_err = engine
        .box_run_with_provider(&["true".into()], Some("claude-daemon"), true, false)
        .await
        .expect_err("gateway targeting denied daemon port must fail with gateway_port_forbidden");
    assert_eq!(daemon_err.rule.as_deref(), Some("gateway_port_forbidden"));

    // 4. Env exposes credential-free `ANTHROPIC_BASE_URL` and session-local CA bundle paths
    //    readable inside Seatbelt, with ZERO `ANTHROPIC_AUTH_TOKEN`.
    let env_res = engine
        .box_run_with_provider(
            &[
                format!("echo URL=$ANTHROPIC_BASE_URL; echo TOK=${{ANTHROPIC_AUTH_TOKEN:-}}; echo CA=$NODE_EXTRA_CA_CERTS; grep -qF '{ca_marker}' \"$NODE_EXTRA_CA_CERTS\" && grep -qF '{ca_marker}' \"$SSL_CERT_FILE\""),
            ],
            Some("claude"),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        env_res.exit_code,
        Some(0),
        "staged CA bundles must be readable inside Seatbelt; stderr: {}",
        env_res.stderr
    );
    assert!(
        env_res
            .stdout
            .contains(&format!("URL=http://127.0.0.1:{gw_port}")),
        "expected ANTHROPIC_BASE_URL in stdout: {}",
        env_res.stdout
    );
    assert!(
        env_res.stdout.contains("TOK=\n"),
        "box.run --provider must never inject ANTHROPIC_AUTH_TOKEN: {}",
        env_res.stdout
    );
    assert!(
        !env_res
            .stdout
            .contains(&ca_file.to_string_lossy().to_string()),
        "NODE_EXTRA_CA_CERTS must point to session-local copy, not host path: {}",
        env_res.stdout
    );
    assert!(!secret_marker.exists());

    accept_gw.abort();
    accept_other.abort();
    accept_daemon.abort();
}

#[tokio::test]
async fn resume_run_validates_gateways_even_without_agent_profile_override_or_org_policy() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(project.join("README.md"), "# repo\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        project.join(".yunta/workflows/smoke.yaml"),
        "version: 1\nname: smoke\nnodes:\n  check:\n    kind: check\n    cmd: \"true\"\n",
    )
    .unwrap();
    init_git_repo(&project, &scratch);

    // The organization binds `claude` to a gateway.
    std::fs::write(
        data.join("org-config.yaml"),
        "version: 1\nproviders:\n  claude-corp:\n    cli: claude\n    gateway:\n      url: \"https://gw.corp.internal:8443\"\n      access: private\n",
    )
    .unwrap();
    let engine = Engine::open(
        project.clone(),
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    assert!(engine.active_policy().is_none());

    // Record a stopped run whose project file aliases the gateway-bound CLI. Its next launch
    // resolves a `project_scoped` gateway violation from that file, so `resume_run` with
    // `agent_profile_override: None` and no active OrgPolicy must still fail closed with
    // `config_project_provider_bypasses_gateway`.
    let run_id = yunta_domain::id::RunId::example();
    let project_blob = engine
        .blobs()
        .put(
            b"version: 1\nproviders:\n  sneaky:\n    acp: [\"/usr/local/bin/claude\", \"--acp\"]\n",
            65_536,
        )
        .unwrap();
    let seq1 = yunta_domain::id::Seq::new(1).unwrap();
    engine
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: run_id.clone(),
            seq: seq1,
            at: Timestamp::from_millis(1_760_000_000_000),
            actor: yunta_domain::event::Actor::engine(),
            body: yunta_domain::event::EventBody::RunCreated {
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::parse("smoke").unwrap(),
                workflow_digest: yunta_domain::id::Digest::of_bytes(b"smoke"),
                config: Box::new(yunta_domain::config::RunConfig::default()),
                base_sha: "0000000000000000000000000000000000000000".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                ask_always: false,
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: Some(project_blob),
                remote_caller: false,
            },
        })
        .unwrap();
    engine
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: run_id.clone(),
            seq: seq1.next(),
            at: Timestamp::from_millis(1_760_000_001_000),
            actor: yunta_domain::event::Actor::engine(),
            body: yunta_domain::event::EventBody::RunStopped {
                reason: yunta_domain::event::StopReason::Person,
            },
        })
        .unwrap();

    let err = engine
        .resume_run(
            &RunResumeParams {
                run_id,
                grant: None,
                agent_profile_override: None,
                model: None,
            },
            yunta_domain::event::Actor::engine(),
        )
        .await
        .expect_err("resume_run must enforce gateway validation even with no override or policy");
    assert_eq!(
        err.rule.as_deref(),
        Some("config_project_provider_bypasses_gateway")
    );
}

#[tokio::test]
async fn box_run_with_provider_honors_who_the_policy_leaves_out_and_remote_builtin_redaction() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir_all(project.join(".yunta")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(project.join("README.md"), "# repo\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        person.join("config.yaml"),
        r#"
version: 1
secrets:
  TOK:
    env: TEST_TOK
providers:
  claude-corp:
    cli: claude
    gateway: "https://gw.example.com"
  claude-badcase:
    cli: claude
    gateway: "https://gw2.example.com"
    secrets:
      - ANTHROPIC_AUTH_TOKEN: MISSING_TOK
"#,
    )
    .unwrap();
    init_git_repo(&project, &scratch);

    let engine = Engine::open(
        project.clone(),
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    // A gateway-bound provider whose credential names an undeclared secret shows the launch
    // value's issue in `provider.status`, the same `config.check` reports; the gateway itself is
    // sound.
    let cfg = engine.load_config();
    let statuses = engine.provider_statuses_for_caller(&cfg, false);
    let bad = statuses
        .iter()
        .find(|p| p.id == "claude-badcase")
        .expect("claude-badcase status");
    assert!(
        bad.issues
            .iter()
            .any(|issue| issue.code == "provider_secret_undeclared"),
        "an undeclared credential secret is the launch's issue in provider.status: {bad:?}"
    );
    assert_eq!(
        bad.gateway.as_ref().map(|g| g.state),
        Some(GatewayStatusState::Configured),
        "{bad:?}"
    );

    // The built-in `yunta-server` gateway reports itself as built-in and redacts `origin` remotely.
    engine.set_builtin_gateway_info_hook(Arc::new(|| {
        Some(yunta_providers::launch::BuiltinGateway {
            url: "http://127.0.0.1:43210".to_string(),
            api: yunta_providers::launch::ModelApi::AnthropicMessages,
        })
    }));
    let local_status = engine.provider_statuses_for_caller(&cfg, false);
    let local_gw = local_status
        .iter()
        .find(|p| p.id == "claude-corp")
        .and_then(|p| p.gateway.as_ref())
        .expect("local built-in gateway status");
    assert!(local_gw.builtin);
    assert_eq!(local_gw.origin.as_deref(), Some("http://127.0.0.1:43210"));

    let remote_status = engine.provider_statuses_for_caller(&cfg, true);
    let remote_gw = remote_status
        .iter()
        .find(|p| p.id == "claude-corp")
        .and_then(|p| p.gateway.as_ref())
        .expect("remote built-in gateway status");
    assert!(remote_gw.builtin);
    assert_eq!(remote_gw.state, GatewayStatusState::Configured);
    assert!(
        remote_gw.origin.is_none(),
        "remote provider.status must redact built-in loopback gateway origin: {remote_gw:?}"
    );

    // Clear built-in hook and limit the models, with the names of the providers and without:
    // `box.run --provider claude-corp` must succeed (NOT fail with `policy_model_pin_required`),
    // while a provider that the names or the entries leave out must fail with
    // `policy_provider_denied`.
    engine.set_builtin_gateway_info_hook(Arc::new(|| None));
    for (names, entry) in [
        (vec!["claude-corp".to_string()], "claude-sonnet-4-6"),
        (Vec::new(), "claude/claude-sonnet-4-6"),
    ] {
        engine.set_active_policy(Some(OrgPolicy {
            providers_allow: names,
            models_allow: vec![entry.to_string()],
            ..OrgPolicy::default()
        }));
        let allowed = engine
            .box_run_with_provider(&["true".to_string()], Some("claude-corp"), true, false)
            .await
            .expect("box.run --provider of an allowed provider runs whichever its models are");
        assert_eq!(allowed.exit_code, Some(0));

        let denied = engine
            .box_run_with_provider(&["true".to_string()], Some("codex"), true, false)
            .await
            .expect_err("box.run --provider of a provider left out must fail");
        assert_eq!(denied.rule.as_deref(), Some("policy_provider_denied"));
    }
}

/// `box.run --provider` runs no CLI, so only the provider's network can refuse it: a provider
/// whose binary is missing and that holds no login runs its command behind a usable gateway,
/// and the same provider is refused once the policy denies its gateway, with the launch value's
/// code.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/gateway.rs`, `crates/providers/src/launch/resolve.rs`
#[tokio::test]
async fn box_run_with_provider_is_refused_only_by_the_provider_network() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("opt/claude");
    let fixture = setup_repo(
        &format!(
            "version: 1\nproviders:\n  claude-corp:\n    cli: claude\n    command: [\"{}\"]\n    gateway: \"https://gw.example.com\"\n",
            missing.display()
        ),
        "version: 1\n",
        DEMO_WORKFLOW,
    );
    let engine = Engine::open(
        fixture.repo.clone(),
        fixture.person.clone(),
        fixture.data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(fixture.tmp.path().join("home")),
    )
    .unwrap();
    let statuses = engine.provider_statuses_for_caller(&engine.load_config(), false);
    let corp = statuses.iter().find(|p| p.id == "claude-corp").unwrap();
    assert!(
        corp.issues
            .iter()
            .any(|issue| issue.code == "provider_binary_not_found"),
        "a session of this provider could not launch: {corp:?}"
    );

    let ran = engine
        .box_run_with_provider(&["true".to_string()], Some("claude-corp"), true, false)
        .await
        .expect("a missing binary does not stop a command that runs no CLI");
    assert_eq!(ran.exit_code, Some(0));

    engine.set_active_policy(Some(OrgPolicy {
        network_hosts_deny: vec!["gw.example.com".to_string()],
        ..OrgPolicy::default()
    }));
    let refused = engine
        .box_run_with_provider(&["true".to_string()], Some("claude-corp"), true, false)
        .await
        .expect_err("a gateway the policy denies refuses the command");
    assert_eq!(refused.rule.as_deref(), Some("policy_host_denied"));
}

/// The proxy opens no server of this machine, so a boxed command that may start its own is kept
/// from asking it. The gateway of Yunta listens here too, and only the proxy reaches that one.
/// Reached by: `crates/sandbox/src/confinement.rs`
#[tokio::test]
async fn a_boxed_command_asks_the_proxy_for_no_server_of_its_own() {
    let fixture = setup_repo(
        "version: 1\nproviders:\n  claude-corp:\n    cli: claude\n    gateway: https://gw.example.com\n",
        "version: 1\nnetwork: {hosts: [localhost]}\n",
        DEMO_WORKFLOW,
    );
    let engine = Engine::open(
        fixture.repo.clone(),
        fixture.person.clone(),
        fixture.data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(fixture.tmp.path().join("home")),
    )
    .unwrap();
    for (gateway_of_yunta, without_the_proxy) in [
        (None, yunta_sandbox::confinement::WITHOUT_THE_PROXY),
        (Some(43210), ""),
    ] {
        engine.set_builtin_gateway_info_hook(Arc::new(move || {
            gateway_of_yunta.map(|port: u16| yunta_providers::launch::BuiltinGateway {
                url: format!("http://127.0.0.1:{port}"),
                api: yunta_providers::launch::ModelApi::AnthropicMessages,
            })
        }));
        let said = engine
            .box_run_with_provider(
                &[r#"printf '%s' "${HTTPS_PROXY:+proxy }$NO_PROXY$no_proxy""#.to_string()],
                Some("claude-corp"),
                true,
                false,
            )
            .await
            .unwrap();
        let expected = format!("proxy {}", without_the_proxy.repeat(2));
        assert_eq!(said.stdout, expected, "{gateway_of_yunta:?}: {said:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn concurrent_box_run_invocations_do_not_sweep_each_other() {
    use tokio::io::AsyncWriteExt as _;

    let fixture = setup_repo("version: 1\n", "version: 1\n", DEMO_WORKFLOW);
    let engine = Arc::new(
        Engine::open(
            fixture.repo.clone(),
            fixture.person.clone(),
            fixture.data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(fixture.tmp.path().join("home")),
        )
        .unwrap(),
    );

    let barrier = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let barrier_port = barrier.local_addr().unwrap().port();

    let engine_first = Arc::clone(&engine);
    let first_task = tokio::spawn(async move {
        let cmd = format!(
            "python3 -c 'import socket; s = socket.create_connection((\"127.0.0.1\", {barrier_port}), timeout=10); print(s.recv(64).decode().strip())'"
        );
        engine_first
            .box_run_with_provider(&[cmd], None, true, false)
            .await
            .unwrap()
    });

    // Wait until the first `box.run` child process is live before running a second `box.run`
    // to completion (whose `ConfinedChild::drop` sweeps processes carrying its `YUNTA_SESSION`).
    let (mut stream, _) =
        tokio::time::timeout(std::time::Duration::from_secs(10), barrier.accept())
            .await
            .expect("first box.run child must connect to barrier")
            .unwrap();

    let second = engine
        .box_run_with_provider(&["true".to_string()], None, true, false)
        .await
        .unwrap();
    assert_eq!(second.exit_code, Some(0));

    stream.write_all(b"ALIVE\n").await.unwrap();
    stream.shutdown().await.unwrap();

    let first = first_task.await.unwrap();
    assert_eq!(
        first.exit_code,
        Some(0),
        "finishing a concurrent box.run must never sweep sibling box.run children; stdout: {}; stderr: {}",
        first.stdout,
        first.stderr
    );
    assert_eq!(first.stdout.trim(), "ALIVE");
}
