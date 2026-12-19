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
