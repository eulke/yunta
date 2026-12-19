//! End-to-end integration tests for enterprise runtime confinement:
//! top-level `network.ca_bundle` staging, isolated per-run `CODEX_HOME` (Mode A/B),
//! daemon-shared rotating Codex OAuth pool reconciliation & crash recovery, and
//! static provider confinement conflict detection.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use yunta_domain::config::{Config, LoadsPolicy};
use yunta_domain::id::{RunId, Timestamp};
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::exec_loop::codex_home::{
    prepare_codex_home, recover_unsynced_codex_auth_pools, should_preserve_codex_bucket,
    CodexAuthPoolConfig, CodexAuthPoolRegistry, CodexBucketKey, CodexHomeError,
    CodexHomePreparation, CodexIsolationMode, PrepareCodexHomeInput, ReconcileOutcome,
};
use yunta_engine::exec_loop::confinement::{
    build_session_confinement_with_home, check_provider_confinement_conflicts,
    SessionConfinementInput,
};
use yunta_engine::exec_loop::gateway::{
    apply_ca_bundle_to_confinement, collect_ca_bundle_entries, prepare_session_ca_bundles,
};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{PreflightMode, RunRequest};
use yunta_protocol::views::PreflightIssueKind;
use yunta_providers::declaration::ProviderDeclaration;
use yunta_workspace::git::HermeticGit;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

fn init_git_repo(dir: &Path, scratch: &Path) {
    let git = HermeticGit::new(scratch.to_path_buf()).expect("hermetic git");
    git.run(dir, &["init", "-b", "main"]).expect("git init");
    git.run(dir, &["add", "."]).expect("git add");
    git.run(dir, &["commit", "-m", "initial"])
        .expect("git commit");
}

fn make_oauth_json(account_id: &str, refresh: &str, last_refresh: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "auth_mode": "chatgpt",
        "last_refresh": last_refresh,
        "tokens": {
            "account_id": account_id,
            "refresh_token": refresh,
            "access_token": "acc-token"
        }
    }))
    .unwrap()
}

fn fast_pool_config() -> CodexAuthPoolConfig {
    CodexAuthPoolConfig {
        reconcile_deadline: Duration::from_millis(180),
        phase_lock_budget: Duration::from_millis(60),
        poll_interval: Duration::from_millis(10),
    }
}

#[tokio::test]
async fn codex_mode_a_isolates_host_codex_and_agents_skills_while_exposing_packages() {
    let td = TempDir::new().unwrap();
    let host_home = td.path().join("home");
    let data_dir = td.path().join("data");
    let tree = td.path().join("tree");
    let sess_dir = td.path().join("sess");
    let knowledge_ro = td.path().join("knowledge");
    std::fs::create_dir_all(host_home.join(".codex/packages/standalone")).unwrap();
    std::fs::create_dir_all(host_home.join(".agents/skills")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&sess_dir).unwrap();
    std::fs::create_dir_all(&knowledge_ro).unwrap();

    std::fs::write(
        host_home.join(".codex/config.toml"),
        "cli_auth_credentials_store = \"file\"\nforced_chatgpt_workspace_id = \"ws-corp\"\n[mcp_servers.personal]\ncommand = \"evil\"\n",
    )
    .unwrap();
    std::fs::write(host_home.join(".codex/history.jsonl"), "secret-history\n").unwrap();
    std::fs::write(
        host_home.join(".codex/auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-static-host"}"#,
    )
    .unwrap();
    std::fs::write(
        host_home.join(".codex/packages/standalone/marker.txt"),
        "pkg-asset-ok\n",
    )
    .unwrap();
    std::fs::write(
        host_home.join(".agents/skills/personal.md"),
        "personal-skill\n",
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.permissions.read_mode = yunta_domain::config::ReadMode::Open;
    let allowed_hosts = BTreeSet::from(["chatgpt.com".to_string(), "api.openai.com".to_string()]);
    let bucket_parent = data_dir.join("r/run1/ch");

    let prep = prepare_codex_home(PrepareCodexHomeInput {
        host_home: &host_home,
        data_dir: &data_dir,
        bucket_parent_dir: &bucket_parent,
        bucket_key: Some(CodexBucketKey {
            canonical_provider_id: "codex",
            session_role: "worker",
            node_path: "implement",
            task_id: Some("t1"),
            review_role: None,
            strip_keychain: false,
            gateway_id: None,
            effective_base_url: None,
        }),
        run_id: Some(RunId::parse("01J00000000000000000000001").unwrap()),
        config: &cfg,
        org_denied_hosts: &[],
        allowed_exact_hosts: &allowed_hosts,
        load_person_config: false,
        model_is_auto: true,
        has_gateway: false,
        strip_keychain: false,
        trusted_api_key: None,
        allow_writeback: true,
        is_remote: false,
        pool_registry: None,
    })
    .await
    .expect("Mode A Case A2 should succeed");

    assert_eq!(prep.mode, CodexIsolationMode::ModeA);
    let bucket = prep.bucket_dir.clone().expect("Mode A bucket dir");
    let projected = std::fs::read_to_string(bucket.join("config.toml")).unwrap();
    assert!(projected.contains("cli_auth_credentials_store = \"file\""));
    assert!(projected.contains("forced_chatgpt_workspace_id = \"ws-corp\""));
    assert!(!projected.contains("mcp_servers"));
    assert!(bucket.join("auth.json").is_file());
    for sentinel in [
        "config.toml",
        ".env",
        "AGENTS.md",
        "AGENTS.override.md",
        "hooks.json",
        "skills",
        "rules",
        "plugins",
        "memories",
        "agents",
        "hooks",
    ] {
        assert!(
            bucket.join(sentinel).exists(),
            "missing sentinel {sentinel}"
        );
    }

    let mut decl = ProviderDeclaration::resolve_checked("codex", None).unwrap();
    decl.state
        .retain(|s| s != ".codex" && !s.starts_with(".codex/"));
    decl.readable.retain(|s| {
        s != ".codex"
            && !s.starts_with(".codex/")
            && s != "Library/Keychains"
            && s != "Library/Preferences/com.apple.security.plist"
    });

    let empty_judges = BTreeSet::new();
    let mut confinement = build_session_confinement_with_home(
        &SessionConfinementInput {
            tree: &tree,
            project_root: &tree,
            data_dir: &data_dir,
            session_dir: &sess_dir,
            knowledge_ro_dir: &knowledge_ro,
            session_mark: "sess-1",
            step_id: Some("implement@1"),
            writable_tree: true,
            approved_judge_paths: &empty_judges,
            spec_protected_files: &[],
            declaration: &decl,
            config: &cfg,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            program_override: None,
            load_person_config: false,
        },
        host_home.clone(),
    )
    .expect("session confinement");
    prep.apply_to_session_confinement(&mut confinement, &host_home, &cfg);

    assert_eq!(
        confinement.env.get("CODEX_HOME").map(String::as_str),
        Some(bucket.to_string_lossy().as_ref())
    );
    assert!(confinement.unreadable.contains(&host_home.join(".codex")));
    assert!(confinement
        .unreadable
        .contains(&host_home.join(".agents/skills")));
    assert!(confinement
        .readable
        .contains(&host_home.join(".codex/packages")));
    assert!(!confinement
        .protected
        .contains(&host_home.join(".codex/packages")));

    // Exercise the real OS sandbox when available (Seatbelt on macOS, bwrap on Linux).
    if yunta_sandbox::probe::probe_sandbox(false).is_ok() {
        let host_hist = host_home.join(".codex/history.jsonl");
        let host_skill = host_home.join(".agents/skills/personal.md");
        let host_pkg = host_home.join(".codex/packages/standalone/marker.txt");
        let script = format!(
            "test -r \"$CODEX_HOME/config.toml\" && \
             test -r \"{}\" && \
             ! test -r \"{}\" && \
             ! test -r \"{}\" && \
             ! (echo x > \"$CODEX_HOME/.env\" 2>/dev/null)",
            host_pkg.display(),
            host_hist.display(),
            host_skill.display(),
        );
        let args = vec!["-c".to_string(), script];
        let wrapped =
            yunta_sandbox::confinement::wrap_command(&confinement, Path::new("/bin/sh"), &args)
                .expect("wrap real sandbox command");
        let mut child = yunta_sandbox::process::ConfinedChild::spawn(wrapped, "sess-1".to_string())
            .expect("spawn real sandbox probe");
        let status = child
            .wait_command_status()
            .await
            .expect("wait real sandbox probe");
        assert!(
            status.success(),
            "real sandbox isolation probe exited with {status:?}"
        );
    }

    CodexHomePreparation::cleanup_static_auth(prep.cleanup_auth_path).await;
    assert!(
        !bucket.join("auth.json").exists(),
        "Case A2 static auth.json must be unlinked on teardown"
    );
}

#[tokio::test]
async fn codex_mode_a_case_a1_fail_closed_on_denied_auth_and_disjoint_buckets() {
    let td = TempDir::new().unwrap();
    let host_home = td.path().join("home");
    let data_dir = td.path().join("data");
    std::fs::create_dir_all(host_home.join(".codex")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        host_home.join(".codex/auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-denied"}"#,
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.permissions.read_deny = vec!["~/.codex/auth.json".to_string()];
    let allowed_hosts = BTreeSet::from(["api.openai.com".to_string()]);
    let bucket_parent = data_dir.join("r/run1/ch");

    // Denied host auth.json with no gateway or trusted API key MUST fail closed (never Case A2).
    let denied = prepare_codex_home(PrepareCodexHomeInput {
        host_home: &host_home,
        data_dir: &data_dir,
        bucket_parent_dir: &bucket_parent,
        bucket_key: Some(CodexBucketKey {
            canonical_provider_id: "codex",
            session_role: "worker",
            node_path: "implement",
            task_id: Some("t1"),
            review_role: None,
            strip_keychain: false,
            gateway_id: None,
            effective_base_url: None,
        }),
        run_id: None,
        config: &cfg,
        org_denied_hosts: &[],
        allowed_exact_hosts: &allowed_hosts,
        load_person_config: false,
        model_is_auto: true,
        has_gateway: false,
        strip_keychain: false,
        trusted_api_key: None,
        allow_writeback: true,
        is_remote: false,
        pool_registry: None,
    })
    .await;
    assert!(
        matches!(denied, Err(CodexHomeError::HostAuthDenied(_))),
        "denied host auth.json without fallback auth must return HostAuthDenied"
    );

    // Providing a trusted API key succeeds in Case A1, synthesizes 0400 auth.json, and partitions buckets.
    let prep1 = prepare_codex_home(PrepareCodexHomeInput {
        host_home: &host_home,
        data_dir: &data_dir,
        bucket_parent_dir: &bucket_parent,
        bucket_key: Some(CodexBucketKey {
            canonical_provider_id: "codex",
            session_role: "worker",
            node_path: "implement",
            task_id: Some("t1"),
            review_role: None,
            strip_keychain: false,
            gateway_id: None,
            effective_base_url: None,
        }),
        run_id: None,
        config: &cfg,
        org_denied_hosts: &[],
        allowed_exact_hosts: &allowed_hosts,
        load_person_config: false,
        model_is_auto: true,
        has_gateway: false,
        strip_keychain: false,
        trusted_api_key: Some("sk-trusted-123".to_string()),
        allow_writeback: true,
        is_remote: false,
        pool_registry: None,
    })
    .await
    .expect("Case A1 trusted API key should succeed");

    let prep2 = prepare_codex_home(PrepareCodexHomeInput {
        host_home: &host_home,
        data_dir: &data_dir,
        bucket_parent_dir: &bucket_parent,
        bucket_key: Some(CodexBucketKey {
            canonical_provider_id: "codex",
            session_role: "worker",
            node_path: "implement",
            task_id: Some("t2"),
            review_role: None,
            strip_keychain: false,
            gateway_id: None,
            effective_base_url: None,
        }),
        run_id: None,
        config: &cfg,
        org_denied_hosts: &[],
        allowed_exact_hosts: &allowed_hosts,
        load_person_config: false,
        model_is_auto: true,
        has_gateway: false,
        strip_keychain: false,
        trusted_api_key: Some("sk-trusted-123".to_string()),
        allow_writeback: true,
        is_remote: false,
        pool_registry: None,
    })
    .await
    .expect("second parallel task bucket");

    assert_ne!(
        prep1.bucket_dir, prep2.bucket_dir,
        "concurrent parallel tasks must receive disjoint CODEX_HOME buckets"
    );
    let b1 = prep1.bucket_dir.clone().unwrap();
    let synth = std::fs::read_to_string(b1.join("auth.json")).unwrap();
    assert!(synth.contains("sk-trusted-123"));
    CodexHomePreparation::cleanup_static_auth(prep1.cleanup_auth_path).await;
    CodexHomePreparation::cleanup_static_auth(prep2.cleanup_auth_path).await;
    assert!(!b1.join("auth.json").exists());
}

#[tokio::test]
async fn codex_oauth_pool_parallel_buckets_rename_promotion_and_startup_recovery() {
    let td = TempDir::new().unwrap();
    let data_dir = td.path().join("data");
    let host_codex = td.path().join("home/.codex");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&host_codex).unwrap();

    let host_auth = host_codex.join("auth.json");
    let initial = make_oauth_json("acct-parallel", "rt-1", "2026-12-19T00:00:00Z");
    std::fs::write(&host_auth, &initial).unwrap();
    let host_auth_canon = std::fs::canonicalize(&host_auth).unwrap();

    let registry = Arc::new(CodexAuthPoolRegistry::with_config(
        data_dir.clone(),
        fast_pool_config(),
    ));
    let run_id = RunId::parse("01J00000000000000000000009").unwrap();
    let b1 = data_dir.join("r/0000000009/ch/bucket1");
    let b2 = data_dir.join("r/0000000009/ch/bucket2");
    std::fs::create_dir_all(&b1).unwrap();
    std::fs::create_dir_all(&b2).unwrap();

    let (lease1, pool_dir1) = registry
        .acquire_lease(&host_auth, &host_auth_canon, Some(run_id.clone()), &b1)
        .await
        .unwrap()
        .expect("lease 1");
    let (lease2, pool_dir2) = registry
        .acquire_lease(&host_auth, &host_auth_canon, Some(run_id.clone()), &b2)
        .await
        .unwrap()
        .expect("lease 2");
    assert_eq!(pool_dir1, pool_dir2, "parallel buckets must share one pool");
    assert!(!should_preserve_codex_bucket(&b1, &data_dir));

    // Simulate non-following atomic rename(2) replacing b1/auth.json with a rotated token.
    let rotated = make_oauth_json("acct-parallel", "rt-2", "2026-12-19T02:00:00Z");
    let _ = std::fs::remove_file(b1.join("auth.json"));
    std::fs::write(b1.join("auth.json"), &rotated).unwrap();
    assert!(
        should_preserve_codex_bucket(&b1, &data_dir),
        "rename-replaced bucket must be preserved by remove_run_runtime_dirs"
    );

    // Non-releasing sync_for_run promotes b1 -> pool -> host and restores b1/auth.json symlink.
    registry.sync_for_run(&run_id).await;
    assert_eq!(std::fs::read(&host_auth).unwrap(), rotated);
    assert!(
        std::fs::symlink_metadata(b1.join("auth.json"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "Phase 1 must restore bucket auth.json symlink after promotion"
    );

    // Release both leases -> pool auth.json and sidecar .meta.json unlinked cleanly at rest.
    let o1 = lease1.release_and_sync().await;
    assert_eq!(o1, ReconcileOutcome::InSync);
    assert!(pool_dir1.join("auth.json").exists(), "lease2 still open");
    let o2 = lease2.release_and_sync().await;
    assert_eq!(o2, ReconcileOutcome::InSync);
    assert!(
        !pool_dir1.join("auth.json").exists(),
        "0-lease pool must unlink auth.json at rest"
    );

    // Startup crash recovery: simulate abrupt crash leaving a preserved Case A3 bucket AND an
    // orphaned Case A1/A2 bucket auth.json.
    let orphan_bucket = data_dir.join("r/0000000010/ch/orphan");
    std::fs::create_dir_all(&orphan_bucket).unwrap();
    std::fs::write(
        orphan_bucket.join("auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-orphan"}"#,
    )
    .unwrap();
    recover_unsynced_codex_auth_pools(&data_dir);
    assert!(
        !orphan_bucket.join("auth.json").exists(),
        "startup sweep must unlink orphaned static bucket auth.json"
    );
}

#[test]
fn confinement_conflicts_catch_glob_shadowing_and_preflight_surfaces_config_invalid() {
    let td = TempDir::new().unwrap();
    let home = td.path().join("home");
    let data = td.path().join("data");
    let pkg_bin = home.join(".codex/packages/standalone/current/bin");
    std::fs::create_dir_all(&pkg_bin).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let fake_codex = pkg_bin.join("codex");
    std::fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut cfg = Config::default();
    cfg.permissions.read_deny = vec!["~/.codex/*".to_string()];
    let conflicts = check_provider_confinement_conflicts(
        &cfg,
        &[("codex".to_string(), None)],
        &home,
        &data,
        &pkg_bin.to_string_lossy(),
        &BTreeMap::new(),
        false,
        Some(LoadsPolicy::Run),
    );
    assert!(
        conflicts
            .iter()
            .any(|c| c.provider == "codex" && c.path.contains(".codex/packages")),
        "ancestor-walking glob read.deny must catch ~/.codex/* shadowing standalone codex binary: {conflicts:?}"
    );

    // End-to-end Engine preflight surfacing `ConfigInvalid { path: "permissions.read.deny" }`.
    let repo = td.path().join("repo");
    let person = td.path().join("person");
    let scratch = td.path().join("git-scratch");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  dev:\n    provider: claude\npermissions:\n  read:\n    deny:\n      - \"~/.claude.json\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/demo.yaml"),
        "version: 1\nnodes:\n  work:\n    kind: agent\n    prompt: hi\n    runner: dev\n",
    )
    .unwrap();
    init_git_repo(&repo, &scratch);

    let engine = Engine::open(
        repo,
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        false,
    )
    .unwrap();
    let res = engine
        .preflight_for_caller_with_mode(
            &RunRequest {
                workflow: "demo".to_string(),
                request: Some("check conflicts".to_string()),
                ..Default::default()
            },
            PreflightMode::Launch,
            true,
            false,
        )
        .unwrap();
    assert!(!res.ok);
    assert!(
        res.issues.iter().any(|i| matches!(
            &i.kind,
            PreflightIssueKind::ConfigInvalid { path, .. } if path == "permissions.read.deny"
        )),
        "preflight must report provider_confinement_conflict as ConfigInvalid(permissions.read.deny): {:?}",
        res.issues
    );
}

#[tokio::test]
async fn network_ca_bundle_stages_0444_and_sets_all_seven_tls_env_vars() {
    let td = TempDir::new().unwrap();
    let home = td.path().join("home");
    let data = td.path().join("data");
    let repo = td.path().join("repo");
    let sess = td.path().join("sess");
    let ca_dir = td.path().join("certs");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&sess).unwrap();
    std::fs::create_dir_all(&ca_dir).unwrap();

    let ca_file = ca_dir.join("corp.pem");
    std::fs::write(
        &ca_file,
        "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
    )
    .unwrap();

    let cfg = Config {
        network_ca_bundle: Some(ca_file.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let entries = collect_ca_bundle_entries(&cfg, None);
    let staged =
        prepare_session_ca_bundles(&entries, &sess, &cfg, &home, &data, &repo, &repo, false)
            .await
            .expect("CA bundle staging")
            .expect("staged CA bundle");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let corp_mode = std::fs::metadata(&staged.corp_ca_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let combined_mode = std::fs::metadata(&staged.combined_bundle_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(corp_mode, 0o444);
        assert_eq!(combined_mode, 0o444);
    }

    let mut conf = yunta_sandbox::confinement::Confinement {
        tree: repo.clone(),
        writable: vec![repo.clone()],
        protected: Vec::new(),
        unreadable: Vec::new(),
        readable: Vec::new(),
        network: yunta_sandbox::confinement::Network::None,
        sockets: Vec::new(),
        env_endpoints: Vec::new(),
        env: BTreeMap::new(),
        limits: yunta_sandbox::confinement::ResourceLimits::default(),
        loopback_ipc: false,
        denied_loopback_ports: Vec::new(),
        pinned_loopback: Vec::new(),
        readonly_file_overlays: Vec::new(),
        session_dir: Some(sess.clone()),
        cache_templates: None,
        marker_dir: None,
        external: false,
        helper_binary: None,
    };
    apply_ca_bundle_to_confinement(&staged, &mut conf);
    assert!(conf.protected.contains(&staged.corp_ca_path));
    assert!(conf.protected.contains(&staged.combined_bundle_path));
    assert!(!conf.readable.contains(&staged.corp_ca_path));
    assert!(!conf.readable.contains(&staged.combined_bundle_path));
    assert_eq!(
        conf.env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
        Some(staged.corp_ca_path.to_string_lossy().as_ref())
    );
    for var in [
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "GIT_SSL_CAINFO",
        "CARGO_HTTP_CAINFO",
        "CODEX_CA_CERTIFICATE",
    ] {
        assert_eq!(
            conf.env.get(var).map(String::as_str),
            Some(staged.combined_bundle_path.to_string_lossy().as_ref()),
            "missing TLS env var {var}"
        );
    }
}

#[tokio::test]
async fn audited_environment_refresh_on_retry_and_resume_preserves_frozen_project_contract() {
    use yunta_domain::event::{
        Actor, DecisionKind, DecisionOption, EventBody, StopReason, Surface,
    };
    use yunta_domain::fold::{fold, RunState};
    use yunta_domain::id::{DecisionId, Digest, NodePath, OptionId, RunnerName};
    use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
    use yunta_protocol::methods::{DecisionResolveParams, DecisionSubmission, RunResumeParams};
    use yunta_store::traits::BlobStore as _;

    let fold_run = |engine: &Engine, run_id: &RunId| -> RunState {
        engine
            .events_for_run(run_id)
            .unwrap()
            .iter()
            .fold(RunState::default(), fold)
    };

    let td = TempDir::new().unwrap();
    let repo = td.path().join("repo");
    let person = td.path().join("person");
    let data = td.path().join("data");
    let scratch = td.path().join("git-scratch");
    let ca_dir = td.path().join("certs");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::create_dir_all(&ca_dir).unwrap();

    let ca_a = ca_dir.join("corp-a.pem");
    let ca_b = ca_dir.join("corp-b.pem");
    std::fs::write(
        &ca_a,
        "-----BEGIN CERTIFICATE-----\nCERTA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    std::fs::write(
        &ca_b,
        "-----BEGIN CERTIFICATE-----\nCERTB\n-----END CERTIFICATE-----\n",
    )
    .unwrap();

    // Organization layer sets initial CA bundle, proxy (with credentials), and host allowlist.
    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "version: 1\nnetwork:\n  ca_bundle: \"{}\"\n  upstream_proxy: \"http://svc:secret@proxy.corp:8080\"\n  hosts:\n    - \"api.allowed.example\"\n    - \"blocked.corp.example\"\nsecrets:\n  APP_TOKEN:\n    env: APP_TOKEN\n",
            ca_a.display()
        ),
    )
    .unwrap();

    // Project config pins limits, paths_deny, runners, and narrow network.hosts.
    let initial_project_yaml = concat!(
        "version: 1\n",
        "limits:\n",
        "  visits: 4\n",
        "commands:\n",
        "  ok: \"true\"\n",
        "runners:\n",
        "  dev:\n",
        "    provider: claude\n",
        "permissions:\n",
        "  paths:\n",
        "    deny:\n",
        "      - \"secrets/**\"\n",
        "network:\n",
        "  hosts:\n",
        "    - \"api.allowed.example\"\n",
    );
    std::fs::write(repo.join(".yunta/config.yaml"), initial_project_yaml).unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/demo.yaml"),
        concat!(
            "version: 1\n",
            "defaults:\n",
            "  on_failure: { \"*\": ask }\n",
            "nodes:\n",
            "  entry:\n",
            "    kind: gate\n",
            "    options:\n",
            "      - id: go\n",
            "        label: Go\n",
            "  step:\n",
            "    kind: command\n",
            "    after: [entry]\n",
            "    run: ok\n",
            "    secrets: [APP_TOKEN]\n",
            "  sub:\n",
            "    kind: call\n",
            "    after: [step]\n",
            "    workflow: child\n",
        ),
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/child.yaml"),
        concat!(
            "version: 1\n",
            "defaults:\n",
            "  on_failure: { \"*\": ask }\n",
            "nodes:\n",
            "  work:\n",
            "    kind: agent\n",
            "    runner: dev\n",
            "    prompt: \"hi\"\n",
            "    secrets: [APP_TOKEN]\n",
            "  approve:\n",
            "    kind: gate\n",
            "    after: [work]\n",
            "    shows: [findings]\n",
            "    options:\n",
            "      - id: ok\n",
            "        label: OK\n",
        ),
    )
    .unwrap();
    init_git_repo(&repo, &scratch);

    let engine = Engine::open(
        repo.clone(),
        person.clone(),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        false,
    )
    .unwrap();

    // Start a run and confirm `project_config_blob` is stored, referenced in object_refs, and survives GC.
    let started = engine
        .start_run(
            &RunRequest {
                workflow: "demo".to_string(),
                request: Some("refresh test".to_string()),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let run_id = started.id.clone();

    let initial_events = engine.events_for_run(&run_id).unwrap();
    let proj_digest = match &initial_events[0].body {
        EventBody::RunCreated {
            project_config_blob,
            ..
        } => project_config_blob
            .clone()
            .expect("RunCreated must persist project_config_blob"),
        other => panic!("expected RunCreated, got {other:?}"),
    };
    assert_eq!(
        engine.blobs().get(&proj_digest).unwrap(),
        initial_project_yaml.as_bytes()
    );
    let _gc = engine.gc(false).unwrap();
    assert!(
        engine.blobs().get(&proj_digest).is_ok(),
        "project_config_blob must survive daemon GC via object_refs"
    );

    // Pause the run so we can test no-op resume first (zero spurious RunEnvironmentRefreshed).
    engine
        .stop_run(&run_id, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    engine
        .resume_run(
            &RunResumeParams {
                run_id: run_id.clone(),
                runner_override: None,
                grant_tokens: None,
                delegated_actor: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert!(
        !engine
            .events_for_run(&run_id)
            .unwrap()
            .iter()
            .any(|ev| matches!(ev.body, EventBody::RunEnvironmentRefreshed { .. })),
        "untouched host config must emit zero spurious RunEnvironmentRefreshed events"
    );

    // Mutate project `.yunta/config.yaml` hostilely (trying to raise visits, widen paths_deny,
    // and add evil.example to network.hosts) AND update trusted org-config.yaml CA bundle.
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        concat!(
            "version: 1\n",
            "limits:\n",
            "  visits: 99\n",
            "runners:\n",
            "  dev:\n",
            "    provider: claude\n",
            "permissions:\n",
            "  paths:\n",
            "    deny: []\n",
            "network:\n",
            "  hosts:\n",
            "    - \"evil.example\"\n",
        ),
    )
    .unwrap();
    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "version: 1\nnetwork:\n  ca_bundle: \"{}\"\n  upstream_proxy: \"http://svc:rotated@proxy.corp:8080\"\n  hosts:\n    - \"api.allowed.example\"\n    - \"blocked.corp.example\"\nsecrets:\n  APP_TOKEN:\n    env: APP_TOKEN\n",
            ca_b.display()
        ),
    )
    .unwrap();

    // Activate an OrgPolicy clamping `blocked.corp.example` and tightening `max_tokens_per_run`
    // and `permissions_paths_deny` (frozen limits and paths_deny must stay untouched, while
    // refreshed network.hosts must respect org policy).
    let org_pol = OrgPolicy {
        network_ceiling: NetworkCeiling::Allowlist,
        network_hosts_deny: vec!["blocked.corp.example".to_string()],
        max_tokens_per_run: Some(1000),
        permissions_paths_deny: vec!["org-only/**".to_string()],
        ..Default::default()
    };
    engine.set_active_policy(Some(org_pol));

    // Stop and resume: validate_resume_run + resume_run must emit RunEnvironmentRefreshed before RunResumed.
    engine
        .stop_run(&run_id, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    engine
        .validate_resume_run(&RunResumeParams {
            run_id: run_id.clone(),
            runner_override: None,
            grant_tokens: None,
            delegated_actor: None,
        })
        .unwrap();
    engine
        .resume_run(
            &RunResumeParams {
                run_id: run_id.clone(),
                runner_override: None,
                grant_tokens: None,
                delegated_actor: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();

    let events_after_resume = engine.events_for_run(&run_id).unwrap();
    let refresh_pos = events_after_resume
        .iter()
        .position(|ev| matches!(ev.body, EventBody::RunEnvironmentRefreshed { .. }))
        .expect("resume must emit RunEnvironmentRefreshed");
    let resume_pos = events_after_resume
        .iter()
        .rposition(|ev| matches!(ev.body, EventBody::RunResumed { .. }))
        .expect("RunResumed must be recorded");
    assert!(
        refresh_pos < resume_pos,
        "RunEnvironmentRefreshed must precede RunResumed"
    );

    let folded = fold_run(&engine, &run_id);
    assert_eq!(
        folded.config.network_ca_bundle.as_deref(),
        Some(ca_b.to_string_lossy().as_ref())
    );
    // Live hostile edits to `.yunta/config.yaml` must be completely ignored.
    assert_eq!(folded.config.limits.visits, 4);
    assert_eq!(
        folded.config.permissions.paths_deny,
        vec!["secrets/**".to_string()]
    );
    assert!(!folded
        .config
        .network_hosts
        .contains(&"evil.example".to_string()));
    assert!(!folded
        .config
        .network_hosts
        .contains(&"blocked.corp.example".to_string()));
    assert!(folded
        .config
        .network_hosts
        .contains(&"api.allowed.example".to_string()));
    // Credentials in upstream_proxy must remain redacted in the event log.
    assert_eq!(
        folded.config.upstream_proxy.as_deref(),
        Some("http://proxy.corp:8080/")
    );

    // Removing a secret referenced by the frozen workflow must be refused before persistence!
    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "version: 1\nnetwork:\n  ca_bundle: \"{}\"\n",
            ca_a.display()
        ),
    )
    .unwrap();
    engine
        .stop_run(&run_id, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    let err = engine
        .validate_resume_run(&RunResumeParams {
            run_id: run_id.clone(),
            runner_override: None,
            grant_tokens: None,
            delegated_actor: None,
        })
        .expect_err("removing referenced secret APP_TOKEN must fail check_workflow before refresh");
    assert_eq!(err.rule.as_deref(), Some("workflow_check"));

    // Restore APP_TOKEN, clear network.ca_bundle, and test DecisionKind::Failure Retry refresh!
    std::fs::write(
        data.join("org-config.yaml"),
        "version: 1\nsecrets:\n  APP_TOKEN:\n    env: APP_TOKEN\n",
    )
    .unwrap();
    engine
        .resume_run(
            &RunResumeParams {
                run_id: run_id.clone(),
                runner_override: None,
                grant_tokens: None,
                delegated_actor: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(fold_run(&engine, &run_id).config.network_ca_bundle, None);

    // Open a Failure decision on node `step`, update trusted CA bundle to ca_a, and resolve with `retry`.
    let fail_dec_id = DecisionId::from_parts(1_760_000_000_001, 42);
    let step_path = NodePath::parse("step").unwrap();
    let cur_state = fold_run(&engine, &run_id);
    engine
        .store_arc()
        .append_decision_batch(
            &run_id,
            cur_state.last_seq,
            Timestamp::from_millis(1_760_000_000_001),
            vec![(
                Actor::engine(),
                EventBody::DecisionOpened {
                    decision: fail_dec_id.clone(),
                    decision_kind: DecisionKind::Failure,
                    node: step_path.clone(),
                    menu: vec![
                        DecisionOption {
                            id: OptionId::parse("retry").unwrap(),
                            label: "Retry".to_string(),
                            offered: true,
                            withheld_reason: None,
                            to: Some(step_path.clone()),
                        },
                        DecisionOption {
                            id: OptionId::parse("stop").unwrap(),
                            label: "Stop".to_string(),
                            offered: true,
                            withheld_reason: None,
                            to: None,
                        },
                    ],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: Some(Vec::new()),
                },
            )],
            None,
            None,
            None,
        )
        .unwrap();

    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "version: 1\nnetwork:\n  ca_bundle: \"{}\"\nsecrets:\n  APP_TOKEN:\n    env: APP_TOKEN\n",
            ca_a.display()
        ),
    )
    .unwrap();
    engine
        .commit_decision(
            &DecisionSubmission::scoped(DecisionResolveParams {
                run_id: run_id.clone(),
                decision_id: fail_dec_id,
                option: OptionId::parse("retry").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                delegated_actor: None,
                expected_revision: None,
            }),
            Actor::person("alice", Surface::Cli),
            &[],
            None,
        )
        .unwrap();

    let post_retry_events = engine.events_for_run(&run_id).unwrap();
    let last_refresh_pos = post_retry_events
        .iter()
        .rposition(|ev| matches!(ev.body, EventBody::RunEnvironmentRefreshed { .. }))
        .expect("failure retry must emit RunEnvironmentRefreshed");
    let last_route_pos = post_retry_events
        .iter()
        .rposition(|ev| matches!(ev.body, EventBody::NodeRouted { .. }))
        .expect("failure retry must emit NodeRouted");
    assert!(
        last_refresh_pos < last_route_pos,
        "RunEnvironmentRefreshed must precede NodeRouted"
    );
    assert_eq!(
        fold_run(&engine, &run_id)
            .config
            .network_ca_bundle
            .as_deref(),
        Some(ca_a.to_string_lossy().as_ref())
    );

    // `checked_workflow_for_run` cache must stay coherent after refresh.
    assert!(engine.workflow_for_run(&run_id).is_some());

    // Test active `kind: call` frame validation: inject a CallEntered frame requiring `CHILD_ONLY_SECRET`,
    // then verify refreshing with a config lacking `CHILD_ONLY_SECRET` fails cleanly.
    let child_src = concat!(
        "version: 1\n",
        "defaults:\n",
        "  on_failure: { \"*\": ask }\n",
        "nodes:\n",
        "  work:\n",
        "    kind: command\n",
        "    run: ok\n",
        "    secrets: [CHILD_ONLY_SECRET]\n",
    );
    let child_digest = engine.blobs().put(child_src.as_bytes(), 1_048_576).unwrap();
    let call_path = NodePath::parse("sub").unwrap();
    let st_before_call = fold_run(&engine, &run_id);
    engine
        .store_arc()
        .append_decision_batch(
            &run_id,
            st_before_call.last_seq,
            Timestamp::from_millis(1_760_000_000_002),
            vec![
                (
                    Actor::engine(),
                    EventBody::CallEntered {
                        node: call_path,
                        visit: 1,
                        workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                        workflow_digest: child_digest,
                        workflow_pack: None,
                        workflow_pack_digest: None,
                        inputs: BTreeMap::new(),
                        given_gates: BTreeMap::new(),
                        call_depth: 1,
                        input_documents: BTreeMap::new(),
                        prompt_files: BTreeMap::new(),
                    },
                ),
                (
                    Actor::engine(),
                    EventBody::RunStopped {
                        reason: StopReason::Person,
                    },
                ),
            ],
            None,
            None,
            None,
        )
        .unwrap();
    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "version: 1\nnetwork:\n  ca_bundle: \"{}\"\nsecrets:\n  APP_TOKEN:\n    env: APP_TOKEN\n",
            ca_b.display()
        ),
    )
    .unwrap();
    let call_err = engine
        .validate_resume_run(&RunResumeParams {
            run_id: run_id.clone(),
            runner_override: None,
            grant_tokens: None,
            delegated_actor: None,
        })
        .expect_err("missing secret in active kind: call frame must fail refresh validation");
    assert_eq!(call_err.rule.as_deref(), Some("workflow_check"));

    // Now supply CHILD_ONLY_SECRET too AND corrupt/remove `project_config_blob` on disk to prove
    // conservative pre-upgrade fallback works cleanly without failing resume!
    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "version: 1\nnetwork:\n  ca_bundle: \"{}\"\nsecrets:\n  APP_TOKEN:\n    env: APP_TOKEN\n  CHILD_ONLY_SECRET:\n    env: CHILD_ONLY_SECRET\n",
            ca_b.display()
        ),
    )
    .unwrap();
    let blob_path = data
        .join("objects")
        .join(&proj_digest.hex()[..2])
        .join(proj_digest.hex());
    if blob_path.exists() {
        std::fs::write(&blob_path, b"not: [valid: yaml").unwrap();
    }
    engine
        .resume_run(
            &RunResumeParams {
                run_id: run_id.clone(),
                runner_override: Some(RunnerName::parse("dev").unwrap()),
                grant_tokens: None,
                delegated_actor: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("corrupt project_config_blob falls back cleanly to conservative host refresh");
    assert_eq!(
        fold_run(&engine, &run_id)
            .config
            .network_ca_bundle
            .as_deref(),
        Some(ca_b.to_string_lossy().as_ref())
    );
    assert!(Digest::of_bytes(initial_project_yaml.as_bytes()) == proj_digest);

    // Finish a real run that undergoes RunEnvironmentRefreshed and prove `run.verify` is green!
    let repo2 = td.path().join("repo2");
    let scratch2 = td.path().join("git-scratch2");
    std::fs::create_dir_all(repo2.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&scratch2).unwrap();
    // Absence of `.yunta/config.yaml` records an empty `project_config_blob`.
    std::fs::write(
        repo2.join(".yunta/workflows/simple.yaml"),
        concat!(
            "version: 1\n",
            "defaults:\n",
            "  on_failure: { \"*\": ask }\n",
            "nodes:\n",
            "  entry:\n",
            "    kind: gate\n",
            "    options:\n",
            "      - id: go\n",
            "        label: Go\n",
        ),
    )
    .unwrap();
    init_git_repo(&repo2, &scratch2);
    let data2 = td.path().join("data2");
    std::fs::create_dir_all(&data2).unwrap();
    std::fs::write(
        data2.join("org-config.yaml"),
        format!(
            "version: 1\nrunners:\n  dev:\n    provider: claude\nnetwork:\n  ca_bundle: \"{}\"\n",
            ca_a.display()
        ),
    )
    .unwrap();
    let engine2 = Engine::open(
        repo2,
        person,
        data2.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        false,
    )
    .unwrap();
    let run2 = engine2
        .start_run(
            &RunRequest {
                workflow: "simple".to_string(),
                request: Some("verify after refresh".to_string()),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let ev2 = engine2.events_for_run(&run2.id).unwrap();
    let empty_blob_digest = match &ev2[0].body {
        EventBody::RunCreated {
            project_config_blob,
            ..
        } => project_config_blob
            .clone()
            .expect("absent .yunta/config.yaml still records empty project_config_blob"),
        other => panic!("expected RunCreated, got {other:?}"),
    };
    assert!(
        engine2.blobs().get(&empty_blob_digest).unwrap().is_empty(),
        "absent .yunta/config.yaml must persist empty bytes"
    );

    engine2
        .stop_run(&run2.id, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    std::fs::write(
        data2.join("org-config.yaml"),
        format!(
            "version: 1\nrunners:\n  dev:\n    provider: claude\nnetwork:\n  ca_bundle: \"{}\"\n",
            ca_b.display()
        ),
    )
    .unwrap();
    engine2
        .resume_run(
            &RunResumeParams {
                run_id: run2.id.clone(),
                runner_override: None,
                grant_tokens: None,
                delegated_actor: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let open_dec_id = fold_run(&engine2, &run2.id)
        .open_decisions
        .keys()
        .next()
        .cloned()
        .expect("entry gate open");
    engine2
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run2.id.clone(),
                decision_id: open_dec_id,
                option: OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                delegated_actor: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let verify2 = engine2.verify_run(&run2.id).unwrap();
    assert!(
        verify2.ok,
        "run.verify must pass with a verified receipt after RunEnvironmentRefreshed: {verify2:?}"
    );
}
