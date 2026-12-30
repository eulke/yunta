//! End-to-end CLI tests for `yunta migrate` (offline read-only check without auto-spawn,
//! pre-migration daemon guidance, exclusive `yunta.db.lock` contention, offline apply &
//! lost `signing.key` recovery), `yunta restore` lock/contract/stale-key enforcement,
//! fail-fast daemon startup validation, and pooled `HttpRpcTransport`.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use yunta::commands::CliTransport;
use yunta::HttpRpcTransport;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{
    AuditExportParams, InitializeResult, Method, Role, TokenCreateParams, TokenPurpose,
    PROTOCOL_VERSION,
};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcResponse};
use yunta_protocol::views::{MigrationApplyResult, MigrationPlanView};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::policy::PolicyManager;
use yunta_store::backend::ControlStore;
use yunta_store::lock::DatabaseFileLock;
use yunta_store::migrations::{sqlite_migrations, SCHEMA_VERSION};
use yunta_tui::TuiTransport;

fn yunta_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_yunta"))
}

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

fn setup_git_project(dir: &Path) {
    std::fs::create_dir_all(dir.join(".yunta")).unwrap();
    std::fs::write(dir.join("README.md"), "cli migrate contract\n").unwrap();
    std::fs::write(dir.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@yunta.invalid"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }
}

/// Creates a synthetic drifted SQLite database at schema 6 with 3-column `run_starters`.
fn create_drifted_schema_6_db(db_path: &Path) {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut conn = rusqlite::Connection::open(db_path).unwrap();
    sqlite_migrations().to_version(&mut conn, 6).unwrap();
    conn.execute_batch(
        "DROP TABLE run_starters;
         CREATE TABLE run_starters (
             run_id TEXT PRIMARY KEY,
             actor_id TEXT NOT NULL,
             created_at_ms INTEGER NOT NULL
         );
         INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '6');",
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 6i64).unwrap();
}

/// Creates a healthy pre-upgrade schema-6 SQLite database.
fn create_healthy_schema_6_db(db_path: &Path) {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut conn = rusqlite::Connection::open(db_path).unwrap();
    sqlite_migrations().to_version(&mut conn, 6).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '6')",
        [],
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 6i64).unwrap();
}

#[test]
fn migrate_check_without_daemon_never_spawns_and_leaves_drifted_db_untouched() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data_dir = home.join(".yunta/data");
    let db_path = data_dir.join("yunta.db");
    let sock = tmp.path().join("daemon.sock");
    create_drifted_schema_6_db(&db_path);

    let bytes_before = std::fs::read(&db_path).unwrap();
    let mtime_before = std::fs::metadata(&db_path).unwrap().modified().unwrap();

    let out = Command::new(yunta_bin())
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "migrate",
            "--check",
            "--json",
        ])
        .env("HOME", &home)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();

    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan: MigrationPlanView = serde_json::from_slice(&out.stdout).expect("valid plan JSON");
    assert!(!plan.ready);
    assert_eq!(plan.schema_version, 6);
    assert_eq!(plan.supported_schema_version, SCHEMA_VERSION);
    assert!(plan.items.iter().any(|i| i.id == "store.sqlite.schema"));

    // Must NEVER auto-spawn a daemon, create signing.key, or touch yunta.db bytes/mtime!
    assert!(
        !sock.exists(),
        "yunta migrate --check must never spawn a daemon"
    );
    assert!(!data_dir.join("signing.key").exists());
    assert_eq!(std::fs::read(&db_path).unwrap(), bytes_before);
    assert_eq!(
        std::fs::metadata(&db_path).unwrap().modified().unwrap(),
        mtime_before
    );

    // Offline apply is refused while DatabaseFileLock is held on another socket!
    let held_lock = DatabaseFileLock::try_acquire(&db_path).unwrap();
    let locked_apply = Command::new(yunta_bin())
        .args(["migrate", "--offline", "--apply", "--json"])
        .env("HOME", &home)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(
        !locked_apply.status.success(),
        "offline apply while db lock held must fail"
    );
    assert!(
        String::from_utf8_lossy(&locked_apply.stderr).contains("store_locked")
            || String::from_utf8_lossy(&locked_apply.stdout).contains("store_locked")
    );
    drop(held_lock);

    // Once lock is released, offline apply succeeds with a 0600 backup and repairs DB to SCHEMA_VERSION!
    let apply_out = Command::new(yunta_bin())
        .args(["migrate", "--offline", "--apply", "--json"])
        .env("HOME", &home)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(
        apply_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let applied: MigrationApplyResult = serde_json::from_slice(&apply_out.stdout).unwrap();
    assert!(applied.ok);
    assert_eq!(applied.applied.len(), 1);
    assert!(applied.remaining.is_empty());

    let post_check = Command::new(yunta_bin())
        .args(["migrate", "--offline", "--check", "--json"])
        .env("HOME", &home)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(post_check.status.success());
    let post_plan: MigrationPlanView = serde_json::from_slice(&post_check.stdout).unwrap();
    assert!(post_plan.ready);
    assert_eq!(post_plan.schema_version, SCHEMA_VERSION);
}

#[test]
fn migrate_offline_policy_bundle_recovery_and_zero_key_creation_on_check() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data_dir = home.join(".yunta/data");
    let db_path = data_dir.join("yunta.db");
    std::fs::create_dir_all(&data_dir).unwrap();

    {
        let store = Arc::new(ControlStore::open_sqlite(&db_path).unwrap());
        let pm = PolicyManager::load_or_create(&data_dir).unwrap();
        pm.attach_store(Arc::clone(&store), tmp.path()).unwrap();
        pm.save_policy(OrgPolicy::default(), 1_760_000_000_000, None, false)
            .unwrap();
    }
    let key_path = data_dir.join("signing.key");
    std::fs::remove_file(&key_path).unwrap();

    let check_out = Command::new(yunta_bin())
        .args(["migrate", "--offline", "--check", "--json"])
        .env("HOME", &home)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert_eq!(check_out.status.code(), Some(1));
    assert!(
        !key_path.exists(),
        "offline --check must never create signing.key on disk"
    );
    let plan: MigrationPlanView = serde_json::from_slice(&check_out.stdout).unwrap();
    assert!(plan
        .items
        .iter()
        .any(|i| i.id == "store.policy_bundle_recovery"));

    let apply_out = Command::new(yunta_bin())
        .args([
            "migrate",
            "--offline",
            "--apply",
            "--id",
            "store.policy_bundle_recovery",
            "--json",
        ])
        .env("HOME", &home)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(
        apply_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply_out.stderr)
    );
    assert!(
        key_path.is_file(),
        "recovery must ensure a fresh signing.key"
    );
}

#[tokio::test]
async fn migrate_against_pre_migration_daemon_prints_daemon_restart_guidance() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("older-daemon-mock.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let server_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let (rd, mut wr) = stream.into_split();
            let mut lines = BufReader::new(rd).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(RpcFrame::Request(req)) = parse_frame(line.as_bytes()) else {
                    continue;
                };
                let resp = if req.method == "initialize" {
                    RpcResponse::ok(
                        req.id,
                        serde_json::to_value(InitializeResult {
                            supports_criterion_scopes: false,
                            can_link_accounts: false,
                            protocol_version: PROTOCOL_VERSION,
                            server_version: "0.1.0".into(),
                            capabilities: Vec::new(),
                            actor_id: "alice".into(),
                            role: Role::Admin,
                            build_id: None,
                            exe_path: None,
                            exe_fingerprint: None,
                            maintenance_reason: None,
                        })
                        .unwrap(),
                    )
                } else {
                    RpcResponse::err(
                        req.id,
                        yunta_protocol::error::ProtocolError::invalid(
                            "unknown_method",
                            format!("method `{}` is not supported", req.method),
                        ),
                    )
                };
                let mut raw = serde_json::to_string(&resp).unwrap();
                raw.push('\n');
                let _ = wr.write_all(raw.as_bytes()).await;
                let _ = wr.flush().await;
            }
        }
    });

    let sock_s = sock.to_string_lossy().to_string();
    let home = tmp.path().join("home");
    let out = tokio::task::spawn_blocking(move || {
        Command::new(yunta_bin())
            .args(["--socket", &sock_s, "migrate", "--check"])
            .env("HOME", &home)
            .env_remove("YUNTA_POSTGRES_URL")
            .env_remove("YUNTA_SERVER")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    server_task.abort();

    assert!(!out.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("yunta daemon restart"),
        "expected actionable `yunta daemon restart` guidance, got: {combined}"
    );
}

#[test]
fn daemon_start_names_an_invalid_ca_bundle_and_fails_fast_on_remote_drift() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    setup_git_project(&repo);

    // 1. A `network.ca_bundle` that holds no certificate does not stop the daemon: it starts, so
    //    a person can still see what is wrong, and its standard error names the cause.
    let bad_pem = tmp.path().join("bad-ca.pem");
    std::fs::write(&bad_pem, "NOT A VALID PEM").unwrap();
    let bad_bundle_layer = format!(
        "version: 1\nnetwork:\n  ca_bundle: {:?}\n",
        bad_pem.display().to_string()
    );
    let person_config = home.join(".yunta/config.yaml");
    std::fs::create_dir_all(person_config.parent().unwrap()).unwrap();
    let person_layer = format!("{bad_bundle_layer}prices: {{ source: off }}\n");
    std::fs::write(&person_config, person_layer).unwrap();
    let sock1 = tmp.path().join("d1.sock");
    let out1 = Command::new(yunta_bin())
        .current_dir(&repo)
        .args([
            "--socket",
            &sock1.to_string_lossy(),
            "daemon",
            "start",
            "--idle-exit",
            "300ms",
        ])
        .env("HOME", &home)
        .env_remove("YUNTA_HOME")
        .env_remove("YUNTA_ORG_CONFIG")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        out1.status.success(),
        "the daemon starts with any configuration: {stderr1}"
    );
    assert!(
        stderr1.contains("network_ca_bundle_invalid")
            && stderr1.contains("must contain at least one PEM certificate"),
        "stderr: {stderr1}"
    );
    std::fs::remove_file(&person_config).unwrap();

    // A component that needs the bundle while the daemon starts stops the start with the same
    // cause: OIDC discovery on a remote listener, whose layers are the machine's and the
    // organization's.
    let org_config = tmp.path().join("org-config.yaml");
    std::fs::write(&org_config, &bad_bundle_layer).unwrap();
    let sock_oidc = tmp.path().join("d-oidc.sock");
    let out_oidc = Command::new(yunta_bin())
        .current_dir(&repo)
        .args([
            "--socket",
            &sock_oidc.to_string_lossy(),
            "daemon",
            "start",
            "--listen",
            "127.0.0.1:0",
            "--oidc-issuer",
            "https://issuer.example.test",
        ])
        .env("HOME", &home)
        .env_remove("YUNTA_HOME")
        .env("YUNTA_ORG_CONFIG", &org_config)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr_oidc = String::from_utf8_lossy(&out_oidc.stderr);
    assert_eq!(out_oidc.status.code(), Some(1), "stderr: {stderr_oidc}");
    assert!(
        stderr_oidc.contains("network_ca_bundle_invalid")
            && stderr_oidc.contains("OIDC cannot start without the daemon's trust store"),
        "stderr: {stderr_oidc}"
    );
    assert!(!sock_oidc.exists());
    std::fs::remove_file(&org_config).unwrap();

    // 2. Remote `--listen` fails closed on drifted SQLite DB (never enters Maintenance Mode).
    let db_path = home.join(".yunta/data/yunta.db");
    {
        let _store = ControlStore::open_sqlite(&db_path).unwrap();
    }
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("ALTER TABLE tokens DROP COLUMN local_person;")
            .unwrap();
    }
    let sock2 = tmp.path().join("d2.sock");
    let out2 = Command::new(yunta_bin())
        .current_dir(&repo)
        .args([
            "--socket",
            &sock2.to_string_lossy(),
            "daemon",
            "start",
            "--listen",
            "127.0.0.1:0",
        ])
        .env("HOME", &home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(1));
    assert!(!sock2.exists());
}

#[test]
fn restore_enforces_db_lock_accepts_healthy_pre_upgrade_rejects_drifted_and_cleans_stale_key() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data_dir = home.join(".yunta/data");
    let live_db = data_dir.join("yunta.db");
    std::fs::create_dir_all(&data_dir).unwrap();
    let _live = ControlStore::open_sqlite(&live_db).unwrap();
    let stale_key = data_dir.join("signing.key");
    std::fs::write(&stale_key, "00".repeat(32)).unwrap();

    // Helper to write a valid checksummed directory backup without signing.key.
    let write_dir_backup = |dir: &Path, db_builder: fn(&Path)| {
        std::fs::create_dir_all(dir.join("objects")).unwrap();
        let db = dir.join("yunta.db");
        db_builder(&db);
        let bytes = std::fs::read(&db).unwrap();
        let digest = yunta_domain::id::Digest::of_bytes(&bytes);
        let manifest = yunta_engine::backup::BackupManifest {
            schema: yunta_engine::backup::BACKUP_MANIFEST_SCHEMA.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            files: vec![yunta_engine::backup::BackupFileEntry {
                path: "yunta.db".to_string(),
                sha256: digest
                    .as_str()
                    .strip_prefix("sha256:")
                    .unwrap_or(digest.as_str())
                    .to_string(),
                bytes: bytes.len() as u64,
            }],
        };
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    };

    let healthy_backup = tmp.path().join("healthy-schema-6-backup");
    write_dir_backup(&healthy_backup, create_healthy_schema_6_db);

    let drifted_backup = tmp.path().join("drifted-schema-6-backup");
    write_dir_backup(&drifted_backup, create_drifted_schema_6_db);

    // 1. Refused when yunta.db.lock is held by another daemon (even on a different --socket!).
    let held_lock = DatabaseFileLock::try_acquire(&live_db).unwrap();
    let locked_out = Command::new(yunta_bin())
        .args([
            "--socket",
            &tmp.path().join("other.sock").to_string_lossy(),
            "restore",
            &healthy_backup.to_string_lossy(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(locked_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&locked_out.stderr).contains("database lock"),
        "stderr: {}",
        String::from_utf8_lossy(&locked_out.stderr)
    );
    drop(held_lock);

    // 2. Rejects structurally drifted backup via version-aware physical schema contract.
    let drifted_out = Command::new(yunta_bin())
        .args([
            "--socket",
            &tmp.path().join("other.sock").to_string_lossy(),
            "restore",
            &drifted_backup.to_string_lossy(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(drifted_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&drifted_out.stderr).contains("failed integrity verification"),
        "drifted backup must fail schema contract verification; stderr: {}",
        String::from_utf8_lossy(&drifted_out.stderr)
    );

    let drifted_json = Command::new(yunta_bin())
        .args([
            "--json",
            "--socket",
            &tmp.path().join("other.sock").to_string_lossy(),
            "restore",
            &drifted_backup.to_string_lossy(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(drifted_json.status.code(), Some(1));
    assert!(drifted_json.stdout.is_empty());
    let parsed: serde_json::Value = serde_json::from_slice(&drifted_json.stderr)
        .expect("restore --json error must emit valid ProtocolError JSON on stderr");
    assert_eq!(parsed["rule"], "corrupt_backup_db");

    // 3. Accepts valid healthy pre-upgrade schema-6 backup and removes stale signing.key!
    let ok_out = Command::new(yunta_bin())
        .args([
            "--socket",
            &tmp.path().join("other.sock").to_string_lossy(),
            "restore",
            &healthy_backup.to_string_lossy(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "healthy schema-6 backup must restore cleanly; stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(
        !stale_key.exists(),
        "restore must remove stale signing.key when backup contains no signing.key"
    );
}

/// The server reads `run.start` and closes the connection before replying.
/// The next call initializes again without repeating `run.start`.
/// Reached by: `crates/cli/src/lib.rs`, `crates/client/src/http.rs`
#[tokio::test]
async fn a_lost_reply_renews_the_http_client_without_repeating_the_request() {
    use tokio::io::AsyncReadExt;
    use yunta_protocol::error::rule;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let peer = async {
        for expected in [
            Method::Initialize,
            Method::RunStart,
            Method::Initialize,
            Method::DaemonStatus,
        ] {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(stream);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(socket.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            socket.read_exact(&mut body).await.unwrap();
            let RpcFrame::Request(request) = parse_frame(&body).unwrap() else {
                panic!("expected an RPC request");
            };
            assert_eq!(request.method, expected.name());
            if expected == Method::RunStart {
                continue;
            }
            let result = if expected == Method::Initialize {
                json!({
                    "protocol_version": PROTOCOL_VERSION, "server_version": "test",
                    "capabilities": [], "actor_id": "alice", "role": Role::Admin
                })
            } else {
                json!({"ready": true})
            };
            let reply = serde_json::to_string(&RpcResponse::ok(request.id, result)).unwrap();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    };
    let calls = async {
        let tx = HttpRpcTransport::new(url, String::new(), Surface::Cli);
        let error = CliTransport::invoke(&tx, Method::RunStart, json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.rule.as_deref(), Some(rule::DAEMON_DISCONNECTED));
        let status = CliTransport::invoke(&tx, Method::DaemonStatus, json!({}))
            .await
            .unwrap();
        assert_eq!(status["ready"], true);
    };
    tokio::join!(peer, calls);
}

#[tokio::test]
async fn http_rpc_transport_pools_client_across_sequential_rpcs_and_caches_role() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    setup_git_project(&project);
    std::fs::create_dir_all(&person).unwrap();

    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(Dispatcher::new(engine, data.join("d.sock"), "alice".into()).unwrap());
    let tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "pooled-client".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let url = format!("http://{}", remote.local_addr());

    let tx = HttpRpcTransport::new(url, tok.token, Surface::Cli);
    assert_eq!(TuiTransport::connected_role(&tx), None);

    // Invoke 3 sequential RPCs over the same HttpRpcTransport.
    let _s1 = CliTransport::invoke(&tx, Method::DaemonStatus, json!({}))
        .await
        .unwrap();
    let _s2 = CliTransport::invoke(&tx, Method::MigrationPlan, json!({}))
        .await
        .unwrap();
    let _s3 = CliTransport::invoke(&tx, Method::DaemonStatus, json!({}))
        .await
        .unwrap();

    assert_eq!(TuiTransport::connected_role(&tx), Some(Role::Admin));

    disp.audit().flush_async().await;
    let audit = disp.audit().export(&AuditExportParams::default()).unwrap();
    let init_count = audit
        .records
        .iter()
        .filter(|r| r.method == "initialize")
        .count();
    assert_eq!(
        init_count, 1,
        "pooled HttpRpcTransport must initialize exactly once across sequential RPC calls"
    );

    // The connection can close before the next call or while it waits for a reply.
    let bound_addr = remote.local_addr();
    remote.stop().await;
    let err = CliTransport::invoke(&tx, Method::DaemonStatus, json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::Unavailable);

    let restarted = RemoteServer::bind(bound_addr, disp.clone()).await.unwrap();
    let _s4 = CliTransport::invoke(&tx, Method::DaemonStatus, json!({}))
        .await
        .unwrap();
    disp.audit().flush_async().await;
    let audit_after = disp.audit().export(&AuditExportParams::default()).unwrap();
    let init_count_after = audit_after
        .records
        .iter()
        .filter(|r| r.method == "initialize")
        .count();
    assert_eq!(
        init_count_after, 2,
        "pooled HttpRpcTransport must evict dead HttpClient on disconnect and re-initialize on reconnect"
    );

    restarted.stop().await;
}

struct SubprocessDaemonGuard {
    socket: PathBuf,
    home: PathBuf,
    child: std::process::Child,
}

impl Drop for SubprocessDaemonGuard {
    fn drop(&mut self) {
        let _ = Command::new(yunta_bin())
            .args(["--socket", &self.socket.to_string_lossy(), "daemon", "stop"])
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[tokio::test]
async fn end_to_end_drifted_sqlite_offline_and_online_evolution_with_lossless_config_and_atomic_run(
) {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;
    use yunta_store::migrations::{rollback_sqlite_from_backup, verify_sqlite_schema_contract};
    use yunta_store::traits::EventStore;

    // -------------------------------------------------------------------------
    // Fixture A: Realistic drifted schema-6 SQLite DB (3-column `run_starters`,
    // `schema_version = 6`, fabricated `migration_checksum_4`, prior run history
    // in WAL mode) -> offline non-mutating check, WAL-clean rollback proof,
    // locked offline apply, 0600 VACUUM INTO backup, schema repair & projection
    // rebuild preserving prior run history + project-scoped `run_starters`.
    // -------------------------------------------------------------------------
    let tmp_a = TempDir::new().unwrap();
    let home_a = tmp_a.path().join("home");
    let data_a = home_a.join(".yunta/data");
    let db_a = data_a.join("yunta.db");
    let sock_a = tmp_a.path().join("offline.sock");
    let proj_a = tmp_a.path().join("proj-a");
    std::fs::create_dir_all(&data_a).unwrap();
    setup_git_project(&proj_a);
    std::fs::write(
        proj_a.join(".yunta/config.yaml"),
        "version: 1\nproject:\n  base: main\ncommands:\n  check:\n    cmd: \"true\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj_a.join(".yunta/workflows")).unwrap();
    std::fs::write(
        proj_a.join(".yunta/workflows/smoke.yaml"),
        "version: 1\ndescription: Smoke check\ndefaults:\n  on_failure:\n    \"*\": ask\nnodes:\n  verify:\n    kind: command\n    run: check\n",
    )
    .unwrap();

    // Seed a genuine prior run into `db_a`, then downgrade `db_a` into the exact
    // drifted schema-6 shape while preserving fabricated `migration_checksum_4`.
    let prior_run_id = {
        let engine = Engine::open(
            proj_a.clone(),
            home_a.join(".yunta"),
            data_a.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp_a.path().join("home")),
        )
        .unwrap();
        let run = engine
            .start_run_for_project(
                &yunta_protocol::methods::RunRequest {
                    workflow: "smoke".into(),
                    ..Default::default()
                },
                Some("acme-api"),
                yunta_domain::event::Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        run.id
    };

    {
        let conn = rusqlite::Connection::open(&db_a).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        // Verify `migration_checksum_4` is present and keep it intact while breaking `run_starters`.
        let sum4: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'migration_checksum_4'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!sum4.is_empty());

        conn.execute_batch(
            "DROP TABLE run_starters;
             CREATE TABLE run_starters (
                 run_id TEXT PRIMARY KEY,
                 actor_id TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL
             );
             DELETE FROM meta WHERE key IN ('migration_checksum_7', 'migration_checksum_8', 'projection_version');
             INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '6');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO run_starters (run_id, actor_id, created_at_ms) VALUES (?1, 'alice', 1760000000000)",
            [prior_run_id.as_str()],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 6i64).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }

    // 1. Offline `--check` never spawns a daemon and never mutates `db_a` bytes or mtime.
    let bytes_before = std::fs::read(&db_a).unwrap();
    let mtime_before = std::fs::metadata(&db_a).unwrap().modified().unwrap();
    let check_a = Command::new(yunta_bin())
        .args([
            "--socket",
            &sock_a.to_string_lossy(),
            "migrate",
            "--check",
            "--json",
        ])
        .env("HOME", &home_a)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert_eq!(check_a.status.code(), Some(1));
    assert!(!sock_a.exists());
    assert_eq!(std::fs::read(&db_a).unwrap(), bytes_before);
    assert_eq!(
        std::fs::metadata(&db_a).unwrap().modified().unwrap(),
        mtime_before
    );
    let plan_a: MigrationPlanView = serde_json::from_slice(&check_a.stdout).unwrap();
    assert!(!plan_a.ready);
    assert_eq!(plan_a.schema_version, 6);
    assert!(plan_a.items.iter().any(|i| i.id == "store.sqlite.schema"));

    // 2. Verify WAL-clean rollback on a simulated failure before touching the live copy.
    {
        let rb_dir = tmp_a.path().join("rollback-sim");
        std::fs::create_dir_all(&rb_dir).unwrap();
        let rb_db = rb_dir.join("yunta.db");
        let rb_backup = rb_dir.join("yunta.pre-migrate-6.db");
        std::fs::copy(&db_a, &rb_db).unwrap();
        {
            let conn = rusqlite::Connection::open(&rb_db).unwrap();
            let escaped = rb_backup.to_string_lossy().replace('\'', "''");
            conn.execute_batch(&format!("VACUUM INTO '{escaped}';"))
                .unwrap();
            // Simulate a mid-migration write that leaves dirty WAL/SHM sidecars behind.
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            conn.execute_batch("DROP TABLE run_starters;").unwrap();
        }
        rollback_sqlite_from_backup(&rb_db, &rb_backup).unwrap();
        assert!(!rb_dir.join("yunta.db-wal").exists());
        assert!(!rb_dir.join("yunta.db-shm").exists());
        let conn = rusqlite::Connection::open(&rb_db).unwrap();
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let preserved: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM run_starters WHERE run_id = ?1",
                [prior_run_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved, 1);
    }

    // 3. Offline `--apply` honors `yunta.db.lock`, then creates `0600` backup and repairs drift.
    let held_lock = DatabaseFileLock::try_acquire(&db_a).unwrap();
    let locked_apply = Command::new(yunta_bin())
        .args(["migrate", "--offline", "--apply", "--json"])
        .env("HOME", &home_a)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(!locked_apply.status.success());
    drop(held_lock);

    let apply_a = Command::new(yunta_bin())
        .args(["migrate", "--offline", "--apply", "--json"])
        .env("HOME", &home_a)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(
        apply_a.status.success(),
        "offline apply failed: {}",
        String::from_utf8_lossy(&apply_a.stderr)
    );
    let applied_a: MigrationApplyResult = serde_json::from_slice(&apply_a.stdout).unwrap();
    assert!(applied_a.ok);
    let schema_receipt = applied_a
        .applied
        .iter()
        .find(|r| r.id == "store.sqlite.schema")
        .expect("store.sqlite.schema applied receipt");
    let backup_a = PathBuf::from(
        schema_receipt
            .backup_path
            .as_deref()
            .expect("expected 0600 pre-migration backup_path"),
    );
    assert!(
        backup_a.is_file(),
        "expected backup file at {}",
        backup_a.display()
    );
    assert!(
        backup_a
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("yunta.pre-migrate-") && n.ends_with(".db")),
        "unexpected backup filename: {}",
        backup_a.display()
    );
    assert_eq!(
        std::fs::metadata(&backup_a).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 4. Schema contract + integrity check + deterministic `rebuild_projections()` preserve history.
    {
        let conn = rusqlite::Connection::open(&db_a).unwrap();
        verify_sqlite_schema_contract(&conn).unwrap();
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
    }
    {
        let store = ControlStore::open_sqlite(&db_a).unwrap();
        store.rebuild_projections().unwrap();
        let events = store.events_for_run(&prior_run_id).unwrap();
        assert!(!events.is_empty(), "prior run events must be preserved");
    }
    {
        let conn = rusqlite::Connection::open(&db_a).unwrap();
        let (actor_id, project_id): (String, String) = conn
            .query_row(
                "SELECT actor_id, project_id FROM run_starters WHERE run_id = ?1",
                [prior_run_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(actor_id, "alice");
        assert_eq!(project_id, "acme-api");
    }

    // -------------------------------------------------------------------------
    // Fixture B: Post-7 dropped additive column + commented `.yunta/config.yaml`
    // with exact prior starter models (`claude-sonnet-4-6`, `gpt-5.3-codex`) ->
    // real daemon Maintenance Mode -> online `yunta migrate --apply` ->
    // CAS-protected lossless CST `config.project.auto_models` -> atomic `yunta run`.
    // -------------------------------------------------------------------------
    let tmp_b = TempDir::new().unwrap();
    let home_b = tmp_b.path().join("home");
    let data_b = home_b.join(".yunta/data");
    let db_b = data_b.join("yunta.db");
    let proj_b = tmp_b.path().join("proj-b");
    let sock_b = tmp_b.path().join("online.sock");
    std::fs::create_dir_all(&data_b).unwrap();
    yunta_testkit::host::stay_offline(&home_b);
    setup_git_project(&proj_b);

    let commented_cfg = "\
# Header comment preserved byte-for-byte
version: 1
project:
  base: main
agent_profiles:
  # Claude starter pin to remove
  builder:
    provider: claude
    model: claude-sonnet-4-6
    effort: high
  # Codex starter pin to remove
  reviewer:
    provider: codex
    model: gpt-5.3-codex
  automatic: { provider: claude, model: auto }
  family: { provider: claude, model: sonnet } # Follow this family
  # Custom non-starter pin kept intact
  specialist:
    provider: claude
    model: claude-custom-pinned-9
commands:
  check:
    cmd: \"true\"
";
    let expected_after_cst = "\
# Header comment preserved byte-for-byte
version: 1
project:
  base: main
agent_profiles:
  # Claude starter pin to remove
  builder:
    provider: claude
    effort: high
  # Codex starter pin to remove
  reviewer:
    provider: codex
  automatic: { provider: claude, model: auto }
  family: { provider: claude, model: sonnet } # Follow this family
  # Custom non-starter pin kept intact
  specialist:
    provider: claude
    model: claude-custom-pinned-9
commands:
  check:
    cmd: \"true\"
";
    std::fs::write(proj_b.join(".yunta/config.yaml"), commented_cfg).unwrap();
    std::fs::create_dir_all(proj_b.join(".yunta/workflows")).unwrap();
    std::fs::write(
        proj_b.join(".yunta/workflows/smoke.yaml"),
        "version: 1\ndescription: Atomic commit smoke\ndefaults:\n  on_failure:\n    \"*\": ask\nnodes:\n  verify:\n    kind: command\n    run: check\n",
    )
    .unwrap();
    for args in [&["add", "."][..], &["commit", "-m", "add smoke config"][..]] {
        let st = Command::new("git")
            .current_dir(&proj_b)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }

    // Drop an additive column on a post-7 DB so daemon boots into Maintenance Mode.
    {
        let _store = ControlStore::open_sqlite(&db_b).unwrap();
    }
    {
        let conn = rusqlite::Connection::open(&db_b).unwrap();
        conn.execute_batch("ALTER TABLE tokens DROP COLUMN local_person;")
            .unwrap();
    }

    let child = Command::new(yunta_bin())
        .current_dir(&proj_b)
        .args(["--socket", &sock_b.to_string_lossy(), "daemon", "start"])
        .env("HOME", &home_b)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut daemon_guard = SubprocessDaemonGuard {
        socket: sock_b.clone(),
        home: home_b.clone(),
        child,
    };

    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let ready = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tick.tick().await;
            if let Some(st) = daemon_guard.child.try_wait().unwrap() {
                panic!("maintenance daemon exited unexpectedly: {st}");
            }
            if tokio::net::UnixStream::connect(&sock_b).await.is_ok() {
                break;
            }
        }
    })
    .await;
    assert!(ready.is_ok(), "maintenance daemon socket did not bind");

    // Online check reports Maintenance Mode + blocking `store.sqlite.schema`.
    let check_b = Command::new(yunta_bin())
        .current_dir(&proj_b)
        .args([
            "--socket",
            &sock_b.to_string_lossy(),
            "migrate",
            "--check",
            "--json",
        ])
        .env("HOME", &home_b)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert_eq!(check_b.status.code(), Some(1));
    let plan_b: MigrationPlanView = serde_json::from_slice(&check_b.stdout).unwrap();
    assert!(plan_b.maintenance_mode);
    assert!(!plan_b.ready);
    assert!(plan_b.items.iter().any(|i| i.id == "store.sqlite.schema"));

    // Online `yunta migrate --apply` repairs DB and transitions live daemon to Ready!
    let apply_b = Command::new(yunta_bin())
        .current_dir(&proj_b)
        .args([
            "--socket",
            &sock_b.to_string_lossy(),
            "migrate",
            "--apply",
            "--json",
        ])
        .env("HOME", &home_b)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(
        apply_b.status.success(),
        "online migrate --apply failed: {}",
        String::from_utf8_lossy(&apply_b.stderr)
    );
    let applied_b: MigrationApplyResult = serde_json::from_slice(&apply_b.stdout).unwrap();
    assert!(applied_b.ok);
    assert!(applied_b
        .applied
        .iter()
        .any(|r| r.id == "store.sqlite.schema"));

    // Ready daemon now surfaces advisory `config.project.auto_models` with CAS revision.
    let plan_after_tx = yunta::SocketRpcTransport::new(sock_b.clone(), Surface::Cli, false);
    let ready_plan: MigrationPlanView = serde_json::from_value(
        CliTransport::invoke(&plan_after_tx, Method::MigrationPlan, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(ready_plan.ready && !ready_plan.maintenance_mode);
    assert!(ready_plan
        .items
        .iter()
        .any(|i| i.id == "config.project.auto_models" && i.expected_revision.is_some()));

    let command = |args: &[&str]| {
        Command::new(yunta_bin())
            .current_dir(&proj_b)
            .args(["--socket", &sock_b.to_string_lossy()])
            .args(args)
            .env("HOME", &home_b)
            .env_remove("YUNTA_POSTGRES_URL")
            .env_remove("YUNTA_SERVER")
            .output()
            .unwrap()
    };
    let doctor = command(&["doctor", "--json"]);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let models = &report["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "claude")
        .unwrap()["agent_profile_models"];
    assert_eq!(models["automatic"]["rule"]["kind"], "provider_default");
    assert_eq!(models["family"]["rule"]["kind"], "latest");
    assert_eq!(models["specialist"]["rule"]["kind"], "fixed");
    assert_eq!(models["specialist"]["from_starter"], Value::Null);
    assert_eq!(models["builder"]["from_starter"], true);
    let doctor = command(&["doctor"]);
    let doctor_text = format!(
        "{}{}",
        String::from_utf8_lossy(&doctor.stdout),
        String::from_utf8_lossy(&doctor.stderr)
    );
    assert!(
        doctor_text.contains("config.project.auto_models"),
        "{doctor_text}"
    );
    let startup = command(&["run", "smoke", "--detach"]);
    let warning = String::from_utf8_lossy(&startup.stderr);
    assert!(
        startup.status.success()
            && warning.contains("config.project.auto_models")
            && warning.contains("claude-sonnet-4-6"),
        "{warning}"
    );
    assert!(!warning.contains("specialist"), "{warning}");

    // Verify CAS mismatch rejects stale `expected_revisions` without editing the file!
    let cas_err = CliTransport::invoke(
        &plan_after_tx,
        Method::MigrationApply,
        json!({
            "ids": ["config.project.auto_models"],
            "expected_revisions": { "config.project.auto_models": "stale-rev-0000" }
        }),
    )
    .await
    .expect_err("stale expected_revision must conflict");
    assert_eq!(cas_err.code, yunta_protocol::error::ErrorCode::Conflict);
    assert_eq!(
        std::fs::read_to_string(proj_b.join(".yunta/config.yaml")).unwrap(),
        commented_cfg
    );

    // Apply advisory migration via CLI `--apply --include-advisory` -> exact byte-for-byte CST edit!
    let adv_apply = Command::new(yunta_bin())
        .current_dir(&proj_b)
        .args([
            "--socket",
            &sock_b.to_string_lossy(),
            "migrate",
            "--apply",
            "--include-advisory",
            "--json",
        ])
        .env("HOME", &home_b)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(
        adv_apply.status.success(),
        "advisory migrate failed: {}",
        String::from_utf8_lossy(&adv_apply.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(proj_b.join(".yunta/config.yaml")).unwrap(),
        expected_after_cst,
        "lossless CST patch must preserve every comment, key order, and custom pin byte-for-byte"
    );

    let preflight = CliTransport::invoke(
        &plan_after_tx,
        Method::RunPreflight,
        json!({"workflow":"smoke"}),
    )
    .await
    .unwrap();
    assert_eq!(preflight["warnings"], json!([]));
    let status = command(&["provider", "status", "--json"]);
    let providers: Value = serde_json::from_slice(&status.stdout).unwrap();
    let claude = providers
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "claude")
        .unwrap();
    let builder = &claude["agent_profile_models"]["builder"];
    assert_eq!(builder["rule"]["kind"], "provider_default");

    // Subsequent `yunta run smoke` commits `events` + `runs` + `run_starters` atomically with zero orphans!
    let run_out = Command::new(yunta_bin())
        .current_dir(&proj_b)
        .args([
            "--socket",
            &sock_b.to_string_lossy(),
            "--json",
            "run",
            "smoke",
        ])
        .env("HOME", &home_b)
        .env_remove("YUNTA_POSTGRES_URL")
        .env_remove("YUNTA_SERVER")
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "post-migration yunta run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    // Stop daemon before inspecting DB directly.
    drop(daemon_guard);
    let conn_b = rusqlite::Connection::open(&db_b).unwrap();
    verify_sqlite_schema_contract(&conn_b).unwrap();
    let integrity_b: String = conn_b
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity_b, "ok");
    let created_events: i64 = conn_b
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'run_created'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let runs_count: i64 = conn_b
        .query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))
        .unwrap();
    let starters_count: i64 = conn_b
        .query_row(
            "SELECT COUNT(*) FROM run_starters WHERE project_id = 'proj-b'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(created_events, 2);
    assert_eq!(runs_count, 2);
    assert_eq!(starters_count, 2);
}
