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

use serde_json::json;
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
        pm.attach_store(Arc::clone(&store)).unwrap();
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
fn daemon_start_fails_fast_on_invalid_webhook_ca_and_remote_drift() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    setup_git_project(&repo);

    // 1. Invalid YUNTA_WEBHOOK_CA_CERT PEM fails fast at daemon boot (exit 1, never enters Maintenance).
    let bad_pem = tmp.path().join("bad-ca.pem");
    std::fs::write(&bad_pem, "NOT A VALID PEM").unwrap();
    let sock1 = tmp.path().join("d1.sock");
    let out1 = Command::new(yunta_bin())
        .current_dir(&repo)
        .args(["--socket", &sock1.to_string_lossy(), "daemon", "start"])
        .env("HOME", &home)
        .env("YUNTA_WEBHOOK_CA_CERT", &bad_pem)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out1.stderr).contains("invalid webhook configuration"),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(!sock1.exists());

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
        String::from_utf8_lossy(&drifted_out.stderr).contains("schema drift"),
        "drifted backup must fail schema contract verification; stderr: {}",
        String::from_utf8_lossy(&drifted_out.stderr)
    );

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

    // Stopping the server and invoking an RPC must fail with Unavailable(server_unreachable)
    // and evict the dead pooled HttpClient so a restarted server triggers a fresh `initialize`!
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
