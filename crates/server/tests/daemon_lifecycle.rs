//! Integration tests for local daemon exclusive kernel lock (`<socket>.lock`),
//! socket-inode watchdog, safe inode-checked socket unlink, idle-exit lifecycle,
//! active client tracking, and local-vs-remote `build_id`/`exe_path` exposure.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;
use yunta_client::http::HttpClient;
use yunta_client::socket::UnixSocketClient;
use yunta_domain::event::{Actor, ActorKind, RunStatus, Surface};
use yunta_domain::id::Timestamp;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{
    InitializeResult, Method, Role, RunRequest, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::views::DaemonStatusView;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::socket::{
    DaemonBindError, DaemonLock, DaemonLockMetadata, LocalDaemon, LocalDaemonOptions,
};
use yunta_workspace::git::HermeticGit;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

fn setup_dispatcher(tmp: &Path, sock_name: &str) -> (std::path::PathBuf, Arc<Dispatcher>) {
    let repo = tmp.join("repo");
    let person = tmp.join("person");
    let data = tmp.join("data");
    let scratch = tmp.join("scratch");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    let git = HermeticGit::new(scratch, &yunta_testkit::host::path_var()).unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "init"]).unwrap();

    let engine = Arc::new(
        Engine::open(
            repo,
            person,
            data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.join("home")),
        )
        .unwrap(),
    );
    let sock = tmp.join(sock_name);
    let disp = Arc::new(Dispatcher::new(engine, sock.clone(), "alice".to_string()).unwrap());
    (sock, disp)
}

#[tokio::test]
async fn exclusive_lock_prevents_second_bind_and_preserves_live_socket() {
    let tmp = TempDir::new().unwrap();
    let (sock, disp1) = setup_dispatcher(tmp.path(), "d.sock");
    disp1.set_build_info(
        Some("build-one".into()),
        Some("/bin/yunta".into()),
        Some("fp:10:20:30:40:50".into()),
    );

    let daemon1 = LocalDaemon::bind(sock.clone(), Arc::clone(&disp1))
        .await
        .expect("first daemon bind");

    // Verify `<socket>.lock` permissions `0600` and recorded metadata.
    let lock_path = DaemonLock::lock_path_for(&sock);
    assert!(lock_path.exists());
    let mode = std::fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "lock file must have mode 0600");
    let meta = DaemonLock::read_metadata(&sock).expect("lock metadata");
    assert_eq!(meta.pid, std::process::id());
    assert_eq!(meta.build_id.as_deref(), Some("build-one"));
    assert_eq!(meta.exe_path.as_deref(), Some("/bin/yunta"));
    assert_eq!(meta.exe_fingerprint.as_deref(), Some("fp:10:20:30:40:50"));
    assert!(DaemonLock::is_locked(&sock));

    // Second lock attempt fails cleanly with AlreadyRunning WITHOUT truncating metadata or unlinking socket.
    let second_meta = DaemonLockMetadata::current(Some("build-two".into()), None, None);
    let lock_err = match DaemonLock::try_acquire(&sock, &second_meta) {
        Ok(_) => panic!("second DaemonLock::try_acquire must fail"),
        Err(err) => err,
    };
    assert!(
        matches!(lock_err, DaemonBindError::AlreadyRunning(Some(ref m)) if m.pid == std::process::id()),
        "expected AlreadyRunning with holder pid, got {lock_err:?}"
    );
    let bind_err = match LocalDaemon::bind(sock.clone(), Arc::clone(&disp1)).await {
        Ok(_) => panic!("second LocalDaemon::bind must fail"),
        Err(err) => err,
    };
    assert_eq!(bind_err.kind(), std::io::ErrorKind::AddrInUse);

    // Live socket and metadata remain untouched and serving.
    let client = UnixSocketClient::connect(&sock, "test", "0.1.0", Surface::Cli)
        .await
        .expect("daemon1 socket must stay live");
    assert_eq!(client.server_info().build_id.as_deref(), Some("build-one"));
    let status: DaemonStatusView = serde_json::from_value(
        client
            .call_raw(Method::DaemonStatus.name(), json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status.build_id.as_deref(), Some("build-one"));
    assert_eq!(status.active_clients, 1);
    drop(client);

    // Stopping daemon1 releases the lock and unlinks the socket so daemon2 can bind.
    daemon1.stop().await;
    assert!(!DaemonLock::is_locked(&sock));
    assert!(!sock.exists());

    let daemon2 = LocalDaemon::bind(sock.clone(), Arc::clone(&disp1))
        .await
        .expect("second daemon binds after first stops");
    daemon2.stop().await;
}

#[tokio::test]
async fn socket_inode_watchdog_shuts_down_on_removal_or_replacement_without_unlinking_replacement()
{
    let tmp1 = TempDir::new().unwrap();
    let (sock1, disp1) = setup_dispatcher(tmp1.path(), "watch-del.sock");
    let mut shut1 = disp1.subscribe_shutdown();
    let daemon1 = LocalDaemon::bind_with_options(
        sock1.clone(),
        Arc::clone(&disp1),
        LocalDaemonOptions {
            watchdog_interval: Duration::from_millis(30),
            idle_exit: None,
        },
    )
    .await
    .unwrap();

    std::fs::remove_file(&sock1).unwrap();
    tokio::time::timeout(Duration::from_secs(2), shut1.recv())
        .await
        .expect("watchdog must fire when socket is deleted")
        .expect("shutdown broadcast");
    daemon1.stop().await;

    // Case 2: socket replaced by another inode -> old daemon shuts down and MUST NOT unlink the new inode.
    let tmp2 = TempDir::new().unwrap();
    let (sock2, disp2) = setup_dispatcher(tmp2.path(), "watch-rep.sock");
    let mut shut2 = disp2.subscribe_shutdown();
    let daemon2 = LocalDaemon::bind_with_options(
        sock2.clone(),
        Arc::clone(&disp2),
        LocalDaemonOptions {
            watchdog_interval: Duration::from_millis(30),
            idle_exit: None,
        },
    )
    .await
    .unwrap();

    std::fs::remove_file(&sock2).unwrap();
    std::fs::write(&sock2, "replacement-inode").unwrap();
    tokio::time::timeout(Duration::from_secs(2), shut2.recv())
        .await
        .expect("watchdog must fire when socket inode changes")
        .expect("shutdown broadcast");
    daemon2.stop().await;
    assert_eq!(
        std::fs::read_to_string(&sock2).expect("replacement file must remain untouched"),
        "replacement-inode"
    );
}

#[tokio::test]
async fn idle_exit_stays_alive_for_active_clients_and_schedules_then_exits_when_idle() {
    let tmp = TempDir::new().unwrap();
    let (sock, disp) = setup_dispatcher(tmp.path(), "idle.sock");
    let mut shut = disp.subscribe_shutdown();
    let daemon = LocalDaemon::bind_with_options(
        sock.clone(),
        Arc::clone(&disp),
        LocalDaemonOptions {
            watchdog_interval: Duration::from_secs(5),
            idle_exit: Some(Duration::from_millis(120)),
        },
    )
    .await
    .unwrap();

    // Hold a live client open: daemon MUST stay alive well past the 120ms idle window.
    let client = UnixSocketClient::connect(&sock, "test", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert_eq!(disp.active_clients(), 1);
    let early = tokio::time::timeout(Duration::from_millis(300), shut.recv()).await;
    assert!(
        early.is_err(),
        "daemon must NOT idle-exit while a client socket is held open"
    );

    // Register a schedule, drop the client: daemon still stays alive while a schedule is active.
    client
        .call_raw(
            Method::ScheduleSet.name(),
            json!({
                "name": "nightly",
                "workflow": "starter",
                "cron": "0 3 * * *",
                "overlap": "skip",
                "catchup": "skip"
            }),
        )
        .await
        .unwrap();
    drop(client);
    let with_sched = tokio::time::timeout(Duration::from_millis(300), shut.recv()).await;
    assert!(
        with_sched.is_err(),
        "daemon must NOT idle-exit while schedules are registered"
    );

    // Remove the schedule and disconnect -> daemon exits cleanly once the 120ms idle window elapses.
    let client2 = UnixSocketClient::connect(&sock, "test", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    client2
        .call_raw(Method::ScheduleRemove.name(), json!({ "name": "nightly" }))
        .await
        .unwrap();
    drop(client2);

    tokio::time::timeout(Duration::from_secs(2), shut.recv())
        .await
        .expect("daemon must idle-exit cleanly once clients and schedules are gone")
        .expect("shutdown broadcast");
    daemon.stop().await;
}

/// Ensures a POSIX FIFO used to hold a command node in `Running` state is always unblocked
/// and removed on drop so a test assertion failure can never hang a worker task.
struct FifoHoldGuard {
    path: std::path::PathBuf,
    released: bool,
}

impl FifoHoldGuard {
    fn create(path: std::path::PathBuf) -> Self {
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
        Self {
            path,
            released: false,
        }
    }

    fn release(&mut self) {
        use std::io::Write;

        if self.released {
            return;
        }
        self.released = true;
        // POSIX `O_RDWR` on a FIFO never blocks even when no reader is attached, and
        // immediately wakes any blocked `read _ < fifo` reader with zero child processes.
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
        {
            let _ = f.write_all(b"go\n");
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for FifoHoldGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[tokio::test]
async fn idle_exit_blocks_on_running_run_and_allows_waiting_run_with_rehydration() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();

    let fifo_path = tmp.path().join("hold.fifo");
    let mut fifo = FifoHoldGuard::create(fifo_path.clone());
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        format!(
            "commands:\n  hold: \"sh -c 'if [ -p \\\"{0}\\\" ]; then read _ < \\\"{0}\\\"; fi'\"\n",
            fifo_path.display()
        ),
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/hold-gate.yaml"),
        r#"version: 1
description: Holds in Running until released then parks in Waiting at gate
defaults:
  on_failure: { "*": ask }
nodes:
  hold:
    kind: command
    run: hold
  approve:
    kind: gate
    after: [hold]
    ask: always
    options:
      - { id: ship, label: Ship }
"#,
    )
    .unwrap();
    let git = HermeticGit::new(scratch, &yunta_testkit::host::path_var()).unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "init"]).unwrap();

    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let sock = tmp.path().join("run-idle.sock");
    let disp =
        Arc::new(Dispatcher::new(Arc::clone(&engine), sock.clone(), "alice".to_string()).unwrap());
    let mut shut = disp.subscribe_shutdown();
    let daemon = LocalDaemon::bind_with_options(
        sock.clone(),
        Arc::clone(&disp),
        LocalDaemonOptions {
            watchdog_interval: Duration::from_secs(5),
            idle_exit: Some(Duration::from_millis(120)),
        },
    )
    .await
    .unwrap();

    // Launch a real run in-process (zero connected clients): `hold` keeps it in `Running`.
    let eng_bg = Arc::clone(&engine);
    let run_task = tokio::spawn(async move {
        eng_bg
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "hold-gate".into(),
                    request: Some("verify idle-exit run states".into()),
                    inputs: Default::default(),
                    gates: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: Default::default(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
                    limit: Default::default(),
                },
                Actor {
                    kind: ActorKind::Person,
                    id: "alice".into(),
                    via: Surface::Cli,
                    relayed_by: None,
                },
            )
            .await
    });

    // Wait until the run is persisted as `Running` in SQLite.
    let became_running = tokio::time::timeout(Duration::from_secs(3), async {
        while disp.live_running_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(became_running.is_ok(), "run must enter Running state");
    assert_eq!(disp.active_clients(), 0);
    assert_eq!(disp.live_running_count(), 1);

    // Daemon MUST stay alive past the 120ms idle window while a run is `Running`.
    let during_running = tokio::time::timeout(Duration::from_millis(300), shut.recv()).await;
    assert!(
        during_running.is_err(),
        "daemon must NOT idle-exit while a Running run is active"
    );

    // Release the command node so the workflow advances to the `gate` node (`Waiting`).
    fifo.release();
    let parked_run = tokio::time::timeout(Duration::from_secs(5), run_task)
        .await
        .expect("run task should advance to Waiting")
        .expect("join")
        .expect("start_run result");
    assert_eq!(parked_run.status, RunStatus::Waiting);
    assert_eq!(disp.live_running_count(), 0);

    // A `Waiting` run MUST allow idle-exit and persist cleanly in SQLite.
    tokio::time::timeout(Duration::from_secs(2), shut.recv())
        .await
        .expect("daemon must idle-exit when only Waiting runs remain")
        .expect("shutdown broadcast");
    daemon.stop().await;

    // Re-open fresh Engine over the same SQLite store and verify the Waiting run rehydrates.
    let reopened = Engine::open(
        repo,
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let rehydrated = reopened.get_run(&parked_run.id).unwrap();
    assert_eq!(
        rehydrated.status,
        RunStatus::Waiting,
        "Waiting run must rehydrate cleanly from SQLite after idle-exit"
    );
}

#[tokio::test]
async fn remote_http_omits_build_id_and_exe_path_while_local_unix_exposes_them() {
    let tmp = TempDir::new().unwrap();
    let (sock, disp) = setup_dispatcher(tmp.path(), "buildinfo.sock");
    disp.set_build_info(
        Some("yunta-0.1.0-abc123".into()),
        Some("/usr/local/bin/yunta".into()),
        Some("fp:100:200:300:1:2".into()),
    );

    let daemon = LocalDaemon::bind(sock.clone(), Arc::clone(&disp))
        .await
        .unwrap();
    let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&disp))
        .await
        .unwrap();

    // Local Unix client sees `build_id` and `exe_path`.
    let local = UnixSocketClient::connect(&sock, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert_eq!(
        local.server_info().build_id.as_deref(),
        Some("yunta-0.1.0-abc123")
    );
    assert_eq!(
        local.server_info().exe_path.as_deref(),
        Some("/usr/local/bin/yunta")
    );
    assert_eq!(
        local.server_info().exe_fingerprint.as_deref(),
        Some("fp:100:200:300:1:2")
    );
    let local_status: DaemonStatusView = serde_json::from_value(
        local
            .call_raw(Method::DaemonStatus.name(), json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(local_status.build_id.as_deref(), Some("yunta-0.1.0-abc123"));
    assert_eq!(
        local_status.exe_path.as_deref(),
        Some("/usr/local/bin/yunta")
    );
    assert_eq!(
        local_status.exe_fingerprint.as_deref(),
        Some("fp:100:200:300:1:2")
    );

    // Mint admin service token and connect via RemoteServer HTTP: MUST omit `build_id` & `exe_path`.
    let created = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "remote-admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let endpoint = format!("http://{}", remote.local_addr());
    let http_client = HttpClient::connect(&endpoint, &created.token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let raw_init_val = http_client
        .call_raw(
            Method::Initialize.name(),
            json!({
                "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                "client_name": "cli",
                "client_version": "0.1.0",
                "surface": "cli"
            }),
        )
        .await
        .unwrap();
    let init_obj = raw_init_val.as_object().expect("initialize JSON object");
    assert!(
        !init_obj.contains_key("build_id")
            && !init_obj.contains_key("exe_path")
            && !init_obj.contains_key("exe_fingerprint"),
        "remote initialize wire JSON must omit build_id, exe_path, and exe_fingerprint keys: {init_obj:?}"
    );
    let raw_init: InitializeResult = serde_json::from_value(raw_init_val).unwrap();
    assert_eq!(
        raw_init.build_id, None,
        "remote initialize must omit build_id"
    );
    assert_eq!(
        raw_init.exe_path, None,
        "remote initialize must omit exe_path"
    );
    assert_eq!(
        raw_init.exe_fingerprint, None,
        "remote initialize must omit exe_fingerprint"
    );

    let remote_status_val = http_client
        .call_raw(Method::DaemonStatus.name(), json!({}))
        .await
        .unwrap();
    let status_obj = remote_status_val
        .as_object()
        .expect("daemon.status JSON object");
    assert!(
        !status_obj.contains_key("build_id")
            && !status_obj.contains_key("exe_path")
            && !status_obj.contains_key("exe_fingerprint"),
        "remote daemon.status wire JSON must omit build_id, exe_path, and exe_fingerprint keys: {status_obj:?}"
    );
    let remote_status: DaemonStatusView = serde_json::from_value(remote_status_val).unwrap();
    assert_eq!(
        remote_status.build_id, None,
        "remote daemon.status must omit build_id"
    );
    assert_eq!(
        remote_status.exe_path, None,
        "remote daemon.status must omit exe_path"
    );
    assert_eq!(
        remote_status.exe_fingerprint, None,
        "remote daemon.status must omit exe_fingerprint"
    );

    drop(local);
    remote.stop().await;
    daemon.stop().await;
}

#[tokio::test]
async fn daemon_stop_only_if_idle_protects_clients_and_web_sessions_and_single_stream_connects_once(
) {
    use yunta_client::socket::{
        connect_local_daemon_with_handoff, is_local_daemon_lock_held, wait_for_local_daemon_stop,
        DaemonStopWait, LocalDaemonConnectOptions,
    };
    use yunta_protocol::error::ErrorCode;

    let tmp = TempDir::new().unwrap();
    let (sock, disp) = setup_dispatcher(tmp.path(), "idle-stop.sock");
    let daemon = LocalDaemon::bind(sock.clone(), Arc::clone(&disp))
        .await
        .unwrap();

    // 1. Single-stream connect observes `active_clients == 1` (never inflated by a dropped probe).
    let opts = LocalDaemonConnectOptions {
        socket_path: sock.clone(),
        client_name: "cli".into(),
        client_version: "0.1.0".into(),
        surface: Surface::Cli,
        auto_start: false,
        auto_spawn_idle_exit: "5m".into(),
        daemon_exe: None,
        expected_build_id: None,
        expected_exe_path: None,
        expected_exe_fingerprint: None,
        skip_upgrade_check: true,
        allow_any_exe: false,
        project_root: None,
    };
    let (client1, _) = connect_local_daemon_with_handoff(&opts, || false)
        .await
        .unwrap();
    let st: DaemonStatusView = serde_json::from_value(
        client1
            .call_raw(Method::DaemonStatus.name(), json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st.active_clients, 1,
        "single-stream connect must report active_clients == 1"
    );

    // 2. Second connected client causes `daemon.stop { only_if_idle: true }` to fail with Conflict (`daemon_busy`).
    let client2 = UnixSocketClient::connect(&sock, "tui", "0.1.0", Surface::Tui)
        .await
        .unwrap();
    let busy_err = client1
        .call_raw(Method::DaemonStop.name(), json!({ "only_if_idle": true }))
        .await
        .expect_err("second active client must block only_if_idle stop");
    assert_eq!(busy_err.code, ErrorCode::Conflict);
    assert_eq!(busy_err.rule.as_deref(), Some("daemon_busy"));
    assert!(!disp.is_shutting_down());
    drop(client2);

    let mut tick = tokio::time::interval(Duration::from_millis(15));
    tokio::time::timeout(Duration::from_secs(2), async {
        while disp.active_clients() > 1 {
            tick.tick().await;
        }
    })
    .await
    .expect("second client should disconnect");

    // 3. An active local web token/session also blocks `daemon.stop { only_if_idle: true }`.
    let web_tok = client1
        .call_raw(
            Method::TokenCreate.name(),
            json!({
                "name": "open-web",
                "role": "admin",
                "purpose": "web",
            }),
        )
        .await
        .unwrap();
    let tok_id = web_tok["meta"]["id"].as_str().unwrap().to_string();
    let web_busy_err = client1
        .call_raw(Method::DaemonStop.name(), json!({ "only_if_idle": true }))
        .await
        .expect_err("active local web token must block only_if_idle stop");
    assert_eq!(web_busy_err.code, ErrorCode::Conflict);
    assert_eq!(web_busy_err.rule.as_deref(), Some("daemon_busy"));
    assert!(!disp.is_shutting_down());

    // Revoke the pending web token so the daemon becomes atomically idle again.
    client1
        .call_raw(Method::TokenRevoke.name(), json!({ "id": tok_id }))
        .await
        .unwrap();

    // 4. Now atomically idle (`live_runs == 0`, `active_clients == 1`, no web session) -> succeeds.
    client1
        .call_raw(Method::DaemonStop.name(), json!({ "only_if_idle": true }))
        .await
        .expect("idle daemon must honor only_if_idle stop");
    assert!(disp.is_shutting_down());
    drop(client1);
    daemon.stop().await;

    // 5. Supervisor KeepAlive PID replacement detection in `wait_for_local_daemon_stop`
    //    plus `DaemonLock::try_acquire` surviving concurrent `is_local_daemon_lock_held` probes.
    let sup_sock = tmp.path().join("supervisor.sock");
    let sup_meta = DaemonLockMetadata::current(Some("sup-build".into()), None, None);
    let _sup_lock = DaemonLock::try_acquire(&sup_sock, &sup_meta).unwrap();
    assert!(is_local_daemon_lock_held(&sup_sock));
    let outcome =
        wait_for_local_daemon_stop(&sup_sock, Some(std::process::id() + 9999), || false).await;
    assert_eq!(
        outcome,
        DaemonStopWait::RespawnedBySupervisor {
            new_pid: std::process::id()
        }
    );

    // Concurrent probes must not prevent `DaemonLock::try_acquire` from acquiring a free lock.
    let probe_sock = tmp.path().join("probe-race.sock");
    let lock_file = DaemonLock::lock_path_for(&probe_sock);
    std::fs::write(&lock_file, "{}\n").unwrap();
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_flag);
    let sock_bg = probe_sock.clone();
    let prober = std::thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = is_local_daemon_lock_held(&sock_bg);
        }
    });
    let acquired = DaemonLock::try_acquire(
        &probe_sock,
        &DaemonLockMetadata::current(Some("race-ok".into()), None, None),
    );
    stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
    prober.join().unwrap();
    assert!(
        acquired.is_ok(),
        "DaemonLock::try_acquire must survive transient client lock probes"
    );
}
