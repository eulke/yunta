//! End-to-end CLI tests for local daemon lifecycle: concurrent cold auto-starts
//! converging on strictly 1 daemon, `SIGTERM` graceful exit + socket cleanup,
//! `--idle-exit` parsing and enforcement, safe local upgrade handoff vs warning
//! when busy/different-exe, `yunta daemon restart`, a daemon that outlives `Ctrl+C` on the
//! command that started it, and one whose machine reaches the network through a proxy.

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
use std::sync::{Arc, Once};
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;
use yunta::commands::CliTransport;
use yunta::{canonical_exe_path, parse_idle_exit_duration, SocketRpcTransport, CLIENT_BUILD_ID};
use yunta_client::socket::UnixSocketClient;
use yunta_domain::event::{Actor, ActorKind, RunStatus, Surface};
use yunta_domain::id::Timestamp;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{Method, RunRequest};
use yunta_protocol::views::{DaemonStatusView, RunView};
use yunta_server::dispatch::Dispatcher;
use yunta_server::logging::read_recent_log_lines;
use yunta_server::socket::{DaemonLock, LocalDaemon};
use yunta_store::lock::DatabaseFileLock;
use yunta_testkit::parity::until;

/// The program under test, already started once. macOS assesses a program at its first start, and
/// cargo writes a new copy at each build: that start alone can outlast the five seconds a client
/// waits for its daemon. A person's client is `yunta` itself, so it has always started before.
fn yunta_bin() -> PathBuf {
    static STARTED: Once = Once::new();
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_yunta"));
    STARTED.call_once(|| {
        let first = Command::new(&bin).arg("--version").output();
        assert!(first.expect("start `yunta` once").status.success());
    });
    bin
}

async fn wait_for_daemon_ready(sock: &Path, child: &mut std::process::Child, label: &str) {
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let connected = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tick.tick().await;
            if let Some(status) = child.try_wait().expect("poll daemon child") {
                panic!("{label}: daemon exited prematurely with status {status}");
            }
            if tokio::net::UnixStream::connect(sock).await.is_ok() {
                break;
            }
        }
    })
    .await;
    assert!(connected.is_ok(), "{label}: daemon did not come up");
}

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

/// Ensures any daemon running on `socket` is cleanly stopped and killed on drop so tests
/// never leak orphan processes even on assertion failure.
struct DaemonCleanupGuard {
    socket: PathBuf,
    home: PathBuf,
}

impl Drop for DaemonCleanupGuard {
    fn drop(&mut self) {
        let _ = Command::new(yunta_bin())
            .args(["--socket", &self.socket.to_string_lossy(), "daemon", "stop"])
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(meta) = DaemonLock::read_metadata(&self.socket) {
            if meta.pid != std::process::id() && DaemonLock::is_locked(&self.socket) {
                let _ = Command::new("kill")
                    .args(["-TERM", &meta.pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

/// Ensures a POSIX FIFO used to hold a command node in `Running` state is always unblocked
/// and removed on drop so a test assertion failure can never hang a worker task.
struct FifoHoldGuard {
    path: PathBuf,
    ready_path: PathBuf,
    released: bool,
}

impl FifoHoldGuard {
    fn create(path: PathBuf) -> Self {
        let ready_path = path.with_extension("ready");
        let status = Command::new("mkfifo").arg(&path).status().expect("mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
        Self {
            path,
            ready_path,
            released: false,
        }
    }

    fn ready_path(&self) -> &Path {
        &self.ready_path
    }

    async fn wait_until_held(&self) {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            while !self.ready_path.exists() {
                tick.tick().await;
            }
        })
        .await;
        assert!(
            ready.is_ok(),
            "hold command never reached FIFO wait marker {}",
            self.ready_path.display()
        );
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
        let _ = std::fs::remove_file(&self.ready_path);
    }
}

impl Drop for FifoHoldGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn init_temp_repo(tmp: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    init_temp_repo_with_hold(tmp, None)
}

fn init_temp_repo_with_hold(
    tmp: &Path,
    fifo_hold: Option<(&Path, &Path)>,
) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let hold = fifo_hold.map(|(fifo, ready)| {
        format!(
            "sh -c 'if [ -p \\\"{0}\\\" ]; then : > \\\"{1}\\\"; read _ < \\\"{0}\\\"; fi'",
            fifo.display(),
            ready.display()
        )
    });
    init_temp_repo_holding(tmp, hold.as_deref())
}

/// A repository whose workflow `hold-gate` runs the configured command `hold`, written as
/// `hold_command` in a YAML double-quoted string, before its gate.
fn init_temp_repo_holding(
    tmp: &Path,
    hold_command: Option<&str>,
) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let repo = tmp.join("repo");
    let home = tmp.join("home");
    let data = home.join(".yunta").join("data");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    yunta_testkit::host::stay_offline(&home);
    std::fs::write(repo.join("README.md"), "demo\n").unwrap();
    if let Some(hold_command) = hold_command {
        std::fs::write(
            repo.join(".yunta/config.yaml"),
            format!("commands:\n  hold: \"{hold_command}\"\n"),
        )
        .unwrap();
        std::fs::write(
            repo.join(".yunta/workflows/hold-gate.yaml"),
            r#"version: 1
description: Holds in Running until FIFO is released then parks at gate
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
    }
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
    (repo, home, data, tmp.join("daemon.sock"))
}

#[test]
fn parse_idle_exit_duration_handles_units_and_disabled_values() {
    assert_eq!(parse_idle_exit_duration("0").unwrap(), None);
    assert_eq!(parse_idle_exit_duration("0s").unwrap(), None);
    assert_eq!(parse_idle_exit_duration("off").unwrap(), None);
    assert_eq!(parse_idle_exit_duration("none").unwrap(), None);
    assert_eq!(
        parse_idle_exit_duration("500ms").unwrap(),
        Some(Duration::from_millis(500))
    );
    assert_eq!(
        parse_idle_exit_duration("2s").unwrap(),
        Some(Duration::from_secs(2))
    );
    assert_eq!(
        parse_idle_exit_duration("15m").unwrap(),
        Some(Duration::from_secs(900))
    );
    assert_eq!(
        parse_idle_exit_duration("1h").unwrap(),
        Some(Duration::from_secs(3600))
    );
    assert_eq!(
        parse_idle_exit_duration("45").unwrap(),
        Some(Duration::from_secs(45))
    );
    assert!(parse_idle_exit_duration("bogus").is_err());
}

#[tokio::test]
async fn concurrent_auto_starts_converge_on_single_daemon_and_sigterm_cleans_up() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, _data, sock) = init_temp_repo(tmp.path());
    let _guard = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };

    // Launch 3 concurrent CLI calls against a cold socket: kernel lock converges on 1 daemon.
    let mut handles = Vec::new();
    for index in 0..3 {
        // A concurrently spawned daemon can inherit a sibling's output pipe
        // on macOS. Capture each client independently so exit suffices to read it.
        let stdout = tmp.path().join(format!("client-{index}.out"));
        let stderr = tmp.path().join(format!("client-{index}.err"));
        let bin = yunta_bin();
        let sock_c = sock.clone();
        let repo_c = repo.clone();
        let home_c = home.clone();
        handles.push(tokio::task::spawn_blocking(move || {
            let status = Command::new(bin)
                .args([
                    "--json",
                    "--socket",
                    &sock_c.to_string_lossy(),
                    "daemon",
                    "status",
                ])
                .current_dir(&repo_c)
                .env("HOME", &home_c)
                .env("YUNTA_DAEMON_IDLE_EXIT", "5m")
                .stdin(Stdio::null())
                .stdout(std::fs::File::create(&stdout).unwrap())
                .stderr(std::fs::File::create(&stderr).unwrap())
                .status()
                .expect("spawn yunta");
            std::process::Output {
                status,
                stdout: std::fs::read(stdout).unwrap(),
                stderr: std::fs::read(stderr).unwrap(),
            }
        }));
    }

    for h in handles {
        let out = h.await.unwrap();
        assert!(
            out.status.success(),
            "concurrent yunta daemon status failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let status: DaemonStatusView = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(status.build_id.as_deref(), Some(CLIENT_BUILD_ID));
    }

    assert!(DaemonLock::is_locked(&sock));
    let meta = DaemonLock::read_metadata(&sock).expect("lock metadata");
    assert_eq!(meta.build_id.as_deref(), Some(CLIENT_BUILD_ID));

    // Send real SIGTERM -> daemon exits cleanly and unlinks its socket.
    let kill_status = Command::new("kill")
        .args(["-TERM", &meta.pid.to_string()])
        .status()
        .unwrap();
    assert!(kill_status.success());
    assert!(
        SocketRpcTransport::wait_for_daemon_stop(&sock).await,
        "daemon pid {} must exit cleanly on SIGTERM and release lock (locked={}, meta={:?})",
        meta.pid,
        DaemonLock::is_locked(&sock),
        DaemonLock::read_metadata(&sock)
    );
    assert!(!sock.exists(), "SIGTERM shutdown must unlink owned socket");
}

#[tokio::test]
async fn daemon_restart_replaces_live_daemon_with_fresh_process() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, _data, sock) = init_temp_repo(tmp.path());
    let _guard = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };

    // Start initial daemon explicitly via `yunta daemon start --socket ...`.
    let mut child = Command::new(yunta_bin())
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .current_dir(&repo)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // Wait until the initial daemon accepts connections.
    wait_for_daemon_ready(&sock, &mut child, "initial daemon").await;

    let pid_before = DaemonLock::read_metadata(&sock).expect("meta before").pid;
    assert_eq!(pid_before, child.id());

    // Run real `yunta --json daemon restart` -> stops pid_before, starts a fresh process.
    let out = Command::new(yunta_bin())
        .args([
            "--json",
            "--socket",
            &sock.to_string_lossy(),
            "daemon",
            "restart",
        ])
        .current_dir(&repo)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "daemon restart failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let status: DaemonStatusView = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status.build_id.as_deref(), Some(CLIENT_BUILD_ID));

    let pid_after = DaemonLock::read_metadata(&sock).expect("meta after").pid;
    assert_ne!(
        pid_after, pid_before,
        "daemon restart must replace the previous daemon process"
    );
    let old_exit = child.wait().unwrap();
    assert!(old_exit.success(), "previous daemon must exit cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_restart_parks_and_resumes_running_run() {
    let tmp = TempDir::new().unwrap();
    let fifo_path = tmp.path().join("restart-hold.fifo");
    let mut fifo = FifoHoldGuard::create(fifo_path.clone());
    let (repo, home, data, sock) =
        init_temp_repo_with_hold(tmp.path(), Some((&fifo_path, fifo.ready_path())));
    let _guard = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };

    let person_dir = home.join(".yunta");
    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person_dir,
            data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp =
        Arc::new(Dispatcher::new(Arc::clone(&engine), sock.clone(), "alice".to_string()).unwrap());
    let mut shut_rx = disp.subscribe_shutdown();
    let daemon = LocalDaemon::bind(sock.clone(), Arc::clone(&disp))
        .await
        .unwrap();
    let pid_before = DaemonLock::read_metadata(&sock).expect("meta before").pid;

    // Launch a real run that blocks in `Running` until `daemon restart` parks it.
    let eng_bg = Arc::clone(&engine);
    let run_task = tokio::spawn(async move {
        eng_bg
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "hold-gate".into(),
                    request: Some("verify restart park-and-resume".into()),
                    inputs: Default::default(),
                    gates: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: Default::default(),
                    limit: Default::default(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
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

    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let became_running = tokio::time::timeout(Duration::from_secs(3), async {
        while disp.live_running_count() == 0 {
            tick.tick().await;
        }
    })
    .await;
    assert!(became_running.is_ok(), "run must enter Running state");
    fifo.wait_until_held().await;
    let run_id = engine.list_runs().unwrap()[0].id.clone();

    // When `yunta daemon restart` sends `daemon.stop`, abort the old in-flight run task
    // (simulating graceful daemon shutdown leaving the run `Running` in SQLite without
    // emitting `RunStopped`), unblock the old hold FIFO, and stop the old daemon.
    let stop_task = tokio::spawn(async move {
        if shut_rx.recv().await.is_ok() {
            run_task.abort();
            fifo.release();
            let _ = tokio::time::timeout(Duration::from_secs(2), run_task).await;
            daemon.stop().await;
        }
    });

    // Execute real `yunta --json --socket <sock> daemon restart` in a blocking task.
    let bin = yunta_bin();
    let sock_c = sock.clone();
    let repo_c = repo.clone();
    let home_c = home.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args([
                "--json",
                "--socket",
                &sock_c.to_string_lossy(),
                "daemon",
                "restart",
            ])
            .current_dir(&repo_c)
            .env("HOME", &home_c)
            .output()
            .expect("spawn yunta daemon restart")
    })
    .await
    .unwrap();
    stop_task.await.unwrap();

    assert!(
        out.status.success(),
        "daemon restart with active run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let pid_after = DaemonLock::read_metadata(&sock).expect("meta after").pid;
    assert_ne!(
        pid_after, pid_before,
        "daemon restart must hand over lock to the freshly spawned binary"
    );

    // Query the fresh daemon: `yunta daemon restart` must NOT have emitted `RunStopped`,
    // and the restarted daemon's `resume_interrupted_runs()` must auto-resume the run to Waiting.
    let client = UnixSocketClient::connect(&sock, "test", "0.1.0", Surface::Cli)
        .await
        .expect("connect to restarted daemon");
    let mut poll = tokio::time::interval(Duration::from_millis(25));
    let mut final_run: Option<RunView> = None;
    let reached_waiting = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            poll.tick().await;
            let rv: RunView = serde_json::from_value(
                client
                    .call_raw(Method::RunGet.name(), json!({ "run_id": run_id }))
                    .await
                    .unwrap(),
            )
            .unwrap();
            if rv.status == RunStatus::Waiting {
                final_run = Some(rv);
                break;
            }
        }
    })
    .await;
    assert!(
        reached_waiting.is_ok(),
        "restarted daemon must auto-resume the interrupted Running run to Waiting"
    );
    assert_eq!(final_run.unwrap().status, RunStatus::Waiting);
    let ev_page: serde_json::Value = client
        .call_raw(Method::RunEvents.name(), json!({ "run_id": run_id }))
        .await
        .unwrap();
    let has_run_stopped = ev_page["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|ev| ev["body"]["kind"].as_str() == Some("run_stopped"));
    assert!(
        !has_run_stopped,
        "yunta daemon restart must not eagerly emit RunStopped: {ev_page}"
    );
    let _: DaemonStatusView = serde_json::from_slice(&out.stdout).unwrap();
    let status_after: DaemonStatusView = serde_json::from_value(
        client
            .call_raw(Method::DaemonStatus.name(), json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status_after.waiting_runs, 1);
}

/// How long the interrupt test waits for the command, the daemon or the run before it fails: a
/// cold daemon start and a held command node take seconds at most, so only a wait that would
/// never end reaches it on a loaded machine.
const INTERRUPT_WAIT_BOUND: Duration = Duration::from_secs(60);

/// The scratch directory of the confined command `hold`, found by the marker it writes there once
/// it holds; a test releases it by writing `interrupt.released` beside the marker.
fn held_dir(root: &Path) -> Option<PathBuf> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .find(|entry| entry.file_name() == "interrupt.held")
        .and_then(|entry| entry.path().parent().map(Path::to_path_buf))
}

/// `Ctrl+C` on `yunta run` ends the command and leaves the run going. The command follows the
/// run with its progress on the terminal and exits `130`. The daemon it started for the run is in
/// a process group of its own, so the interrupt the terminal sends the command's group does not
/// reach it, and it drives the run on past the held node to its gate. The node holds in its
/// scratch directory, the one place a read-only command of a confined daemon may write.
///
/// Reached by: `crates/client/src/socket.rs`, `crates/cli/src/commands/runs.rs`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_on_yunta_run_leaves_the_daemon_it_started_driving_the_run() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::{Read, Write};

    let tmp = TempDir::new().unwrap();
    let (repo, home, _data, sock) = init_temp_repo_holding(
        tmp.path(),
        Some("sh -c ': > $TMPDIR/interrupt.held; while [ ! -f $TMPDIR/interrupt.released ]; do sleep 0.05; done'"),
    );
    let _guard = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };

    let root = tmp.path().to_path_buf();
    let (sock_c, repo_c, home_c) = (sock.clone(), repo.clone(), home.clone());
    let exit_code = tokio::task::spawn_blocking(move || {
        struct PtyChildGuard(Box<dyn portable_pty::Child + Send + Sync>);
        impl Drop for PtyChildGuard {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new(yunta_bin());
        cmd.cwd(&repo_c);
        cmd.args([
            "--socket",
            &sock_c.to_string_lossy(),
            "run",
            "hold-gate",
            "Interrupt the follow",
        ]);
        cmd.env("HOME", &home_c);
        cmd.env("TERM", "xterm-256color");
        cmd.env("YUNTA_DAEMON_IDLE_EXIT", "5m");
        let mut child = PtyChildGuard(
            pair.slave
                .spawn_command(cmd)
                .expect("spawn yunta run in a pty"),
        );
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let mut terminal = pair.master.take_writer().expect("pty writer");
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        let deadline = std::time::Instant::now() + INTERRUPT_WAIT_BOUND;
        let mut seen = String::new();
        while !(seen.contains("hold-gate  hold") && held_dir(&root).is_some()) {
            assert!(
                std::time::Instant::now() < deadline,
                "`yunta run` did not show the run's progress while its node was held: {seen:?}"
            );
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(40)) {
                seen.push_str(&String::from_utf8_lossy(&chunk));
            }
        }
        terminal.write_all(b"\x03").expect("type Ctrl+C");
        terminal.flush().expect("flush Ctrl+C");
        loop {
            if let Some(status) = child.0.try_wait().expect("poll yunta run") {
                break status.exit_code();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "`yunta run` did not end on Ctrl+C: {seen:?}"
            );
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(40)) {
                seen.push_str(&String::from_utf8_lossy(&chunk));
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(exit_code, 130, "Ctrl+C on `yunta run` exits 130");

    let client = UnixSocketClient::connect(&sock, "test", "0.1.0", Surface::Cli)
        .await
        .expect("the daemon `yunta run` started outlives the command's interrupt");
    let runs = client
        .call_raw(Method::RunList.name(), json!({}))
        .await
        .unwrap();
    let run_id = runs["items"][0]["id"].as_str().unwrap().to_string();
    let held = held_dir(tmp.path()).expect("the held command's directory");
    std::fs::write(held.join("interrupt.released"), "").unwrap();
    let mut poll = tokio::time::interval(Duration::from_millis(25));
    let waiting = tokio::time::timeout(INTERRUPT_WAIT_BOUND, async {
        loop {
            poll.tick().await;
            let run: RunView = serde_json::from_value(
                client
                    .call_raw(Method::RunGet.name(), json!({ "run_id": run_id }))
                    .await
                    .unwrap(),
            )
            .unwrap();
            if run.status != RunStatus::Running {
                break run.status;
            }
        }
    })
    .await
    .expect("the daemon drove the run on after the interrupt");
    assert_eq!(waiting, RunStatus::Waiting);
}

#[tokio::test]
async fn sigkill_stale_socket_recovery_duplicate_start_and_cli_idle_exit() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, _data, sock) = init_temp_repo(tmp.path());
    let _guard = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };

    // 1. Start foreground daemon explicitly, then launch a duplicate `daemon start` against it.
    let mut first = Command::new(yunta_bin())
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .current_dir(&repo)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for_daemon_ready(&sock, &mut first, "first daemon").await;
    let first_pid = first.id();

    let dup = Command::new(yunta_bin())
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .current_dir(&repo)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        dup.status.success(),
        "duplicate `yunta daemon start` must exit cleanly (0), stderr={}",
        String::from_utf8_lossy(&dup.stderr)
    );
    assert!(
        String::from_utf8_lossy(&dup.stderr).contains("already running"),
        "duplicate start should note daemon is already running: {}",
        String::from_utf8_lossy(&dup.stderr)
    );
    assert_eq!(
        DaemonLock::read_metadata(&sock).unwrap().pid,
        first_pid,
        "duplicate start must preserve the original daemon lock metadata"
    );

    // 2. Hard-kill with SIGKILL so a dead stale socket file remains on disk -> real connect recovers!
    let kill_rc = Command::new("kill")
        .args(["-KILL", &first_pid.to_string()])
        .status()
        .unwrap();
    assert!(kill_rc.success());
    let _ = first.wait();
    assert!(
        sock.exists(),
        "SIGKILL must leave a stale socket file on disk for recovery check"
    );
    assert!(
        !DaemonLock::is_locked(&sock),
        "OS kernel must release `<socket>.lock` immediately after SIGKILL"
    );

    let recovered = Command::new(yunta_bin())
        .args([
            "--json",
            "--socket",
            &sock.to_string_lossy(),
            "daemon",
            "status",
        ])
        .current_dir(&repo)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        recovered.status.success(),
        "auto-start must recover from SIGKILL stale socket: stdout={} stderr={}",
        String::from_utf8_lossy(&recovered.stdout),
        String::from_utf8_lossy(&recovered.stderr)
    );
    let recovered_pid = DaemonLock::read_metadata(&sock).unwrap().pid;
    assert_ne!(recovered_pid, first_pid);

    // Stop the recovered daemon before testing real CLI `--idle-exit`.
    let stop_out = Command::new(yunta_bin())
        .args(["--socket", &sock.to_string_lossy(), "daemon", "stop"])
        .current_dir(&repo)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(stop_out.status.success());
    assert!(SocketRpcTransport::wait_for_daemon_stop(&sock).await);

    // 3. Real CLI `yunta daemon start --idle-exit 300ms` exits cleanly on its own and unlinks socket.
    let mut idle_child = Command::new(yunta_bin())
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "daemon",
            "start",
            "--idle-exit",
            "300ms",
        ])
        .current_dir(&repo)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let idle_exit = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || idle_child.wait().expect("wait idle child")),
    )
    .await
    .expect("CLI `--idle-exit 300ms` daemon must exit within timeout")
    .unwrap();
    assert!(
        idle_exit.success(),
        "CLI `--idle-exit` daemon must exit cleanly with status 0"
    );
    assert!(!sock.exists(), "idle-exit must unlink owned socket");
    assert!(
        !DaemonLock::is_locked(&sock),
        "idle-exit must release `<socket>.lock`"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_build_handoff_respects_exe_path_and_active_clients() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let fifo_path = tmp.path().join("handoff-hold.fifo");
    let mut fifo = FifoHoldGuard::create(fifo_path.clone());
    let (repo, home, data, sock) =
        init_temp_repo_with_hold(tmp.path(), Some((&fifo_path, fifo.ready_path())));
    let _guard = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };

    // Isolated launcher wrapper so auto-spawned daemon writes strictly under `tmp` (never user `$HOME`).
    let wrapper = tmp.path().join("yunta-isolated.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport HOME=\"{}\"\ncd \"{}\"\nexec \"{}\" \"$@\"\n",
            home.display(),
            repo.display(),
            yunta_bin().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let exe_str = canonical_exe_path(&wrapper);

    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            home.join(".yunta"),
            data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp =
        Arc::new(Dispatcher::new(Arc::clone(&engine), sock.clone(), "alice".to_string()).unwrap());
    disp.set_build_info(Some("stale-build-000".into()), Some(exe_str.clone()), None);
    let mut shut_rx = disp.subscribe_shutdown();
    let daemon = LocalDaemon::bind(sock.clone(), Arc::clone(&disp))
        .await
        .unwrap();

    // 1. Different `exe_path`: NEVER stop the running daemon.
    let diff_exe_tx = SocketRpcTransport::new(sock.clone(), Surface::Cli, true)
        .with_quiet_notices(true)
        .with_build_identity(
            CLIENT_BUILD_ID.to_string(),
            Some("/some/other/yunta".to_string()),
        )
        .with_daemon_exe(wrapper.clone());
    let st1: DaemonStatusView = serde_json::from_value(
        diff_exe_tx
            .invoke(Method::DaemonStatus, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st1.build_id.as_deref(),
        Some("stale-build-000"),
        "different exe_path must NOT stop or replace the running daemon"
    );
    drop(diff_exe_tx);

    // 2. Same `exe_path`, but another client is connected (`active_clients == 2`): NEVER stop!
    let other_client = UnixSocketClient::connect(&sock, "tui", "0.1.0", Surface::Tui)
        .await
        .unwrap();
    let busy_tx = SocketRpcTransport::new(sock.clone(), Surface::Cli, true)
        .with_quiet_notices(true)
        .with_build_identity(CLIENT_BUILD_ID.to_string(), Some(exe_str.clone()))
        .with_daemon_exe(wrapper.clone());
    let st2: DaemonStatusView = serde_json::from_value(
        busy_tx
            .invoke(Method::DaemonStatus, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st2.build_id.as_deref(),
        Some("stale-build-000"),
        "active second client must prevent auto-handoff"
    );
    drop(busy_tx);
    drop(other_client);

    // 2b. Same `exe_path`, single client (`active_clients == 1`), but `live_runs == 1`: NEVER stop!
    let mut drain_tick = tokio::time::interval(Duration::from_millis(20));
    let drained_before_run = tokio::time::timeout(Duration::from_secs(2), async {
        while disp.active_clients() > 0 {
            drain_tick.tick().await;
        }
    })
    .await;
    assert!(drained_before_run.is_ok());

    let eng_bg = Arc::clone(&engine);
    let active_run_task = tokio::spawn(async move {
        eng_bg
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "hold-gate".into(),
                    request: Some("block handoff while running".into()),
                    inputs: Default::default(),
                    gates: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: Default::default(),
                    limit: Default::default(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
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
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let became_running = tokio::time::timeout(Duration::from_secs(3), async {
        while disp.live_running_count() == 0 {
            tick.tick().await;
        }
    })
    .await;
    assert!(became_running.is_ok());
    fifo.wait_until_held().await;

    let live_run_tx = SocketRpcTransport::new(sock.clone(), Surface::Cli, true)
        .with_quiet_notices(true)
        .with_build_identity(CLIENT_BUILD_ID.to_string(), Some(exe_str.clone()))
        .with_daemon_exe(wrapper.clone());
    let st2b: DaemonStatusView = serde_json::from_value(
        live_run_tx
            .invoke(Method::DaemonStatus, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st2b.live_runs, 1);
    assert_eq!(st2b.active_clients, 1);
    assert_eq!(
        st2b.build_id.as_deref(),
        Some("stale-build-000"),
        "active running run must prevent auto-handoff even when same exe_path and single client"
    );
    drop(live_run_tx);

    // Release the run so it parks at `gate` (`Waiting`, `live_runs == 0`).
    fifo.release();
    let parked = tokio::time::timeout(Duration::from_secs(5), active_run_task)
        .await
        .expect("run should advance to Waiting")
        .unwrap()
        .unwrap();
    assert_eq!(parked.status, RunStatus::Waiting);

    // 3. Same `exe_path`, idle (`live_runs == 0`), single client (`active_clients == 1`):
    //    auto-handoff stops the stale daemon cleanly and spawns the fresh binary!
    let mut final_tick = tokio::time::interval(Duration::from_millis(20));
    let drained = tokio::time::timeout(Duration::from_secs(2), async {
        while disp.active_clients() > 0 {
            final_tick.tick().await;
        }
    })
    .await;
    assert!(drained.is_ok());

    let stop_task = tokio::spawn(async move {
        if shut_rx.recv().await.is_ok() {
            daemon.stop().await;
        }
    });

    let handoff_tx = SocketRpcTransport::new(sock.clone(), Surface::Cli, true)
        .with_quiet_notices(true)
        .with_build_identity(CLIENT_BUILD_ID.to_string(), Some(exe_str))
        .with_daemon_exe(wrapper)
        .with_auto_spawn_idle_exit("2m".to_string());
    let st3: DaemonStatusView = serde_json::from_value(
        handoff_tx
            .invoke(Method::DaemonStatus, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st3.build_id.as_deref(),
        Some(CLIENT_BUILD_ID),
        "idle same-exe upgrade handoff must seamlessly reconnect to the fresh binary"
    );
    stop_task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_handles_fingerprint_rebuild_pre_build_id_unlinked_exe_and_in_process_protection() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcResponse};

    let tmp = TempDir::new().unwrap();
    let (repo, home, data, sock) = init_temp_repo_with_hold(tmp.path(), None);
    let _guard = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };

    let wrapper = tmp.path().join("yunta");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport HOME=\"{}\"\ncd \"{}\"\nexec \"{}\" \"$@\"\n",
            home.display(),
            repo.display(),
            yunta_bin().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let wrapper_canon = canonical_exe_path(&wrapper);

    // 1. In-process `LocalDaemon::bind` WITHOUT `set_build_info` (holds `<socket>.lock` with
    //    `build_id: None, exe_path: None`) must NEVER be treated as stale or stopped.
    let engine_inproc = Arc::new(
        Engine::open(
            repo.clone(),
            home.join(".yunta"),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp_inproc = Arc::new(
        Dispatcher::new(
            Arc::clone(&engine_inproc),
            sock.clone(),
            "alice".to_string(),
        )
        .unwrap(),
    );
    let daemon_inproc = LocalDaemon::bind(sock.clone(), Arc::clone(&disp_inproc))
        .await
        .unwrap();
    let tx_inproc = SocketRpcTransport::new(sock.clone(), Surface::Cli, true)
        .with_quiet_notices(true)
        .with_daemon_exe(wrapper.clone());
    let st_inproc: DaemonStatusView = serde_json::from_value(
        tx_inproc
            .invoke(Method::DaemonStatus, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_inproc.build_id, None);
    assert!(
        !disp_inproc.is_shutting_down(),
        "unconfigured in-process LocalDaemon holding lock must never be stopped by handoff"
    );
    drop(tx_inproc);
    daemon_inproc.stop().await;

    // 2. Same-commit binary rebuild: identical `build_id`, mismatched `exe_fingerprint` -> auto-handoff replaces idle daemon!
    let sock_fp = tmp.path().join("fp-handoff.sock");
    let _guard_fp = DaemonCleanupGuard {
        socket: sock_fp.clone(),
        home: home.clone(),
    };
    let disp_fp = Arc::new(
        Dispatcher::new(
            Arc::clone(&engine_inproc),
            sock_fp.clone(),
            "alice".to_string(),
        )
        .unwrap(),
    );
    disp_fp.set_build_info(
        Some(CLIENT_BUILD_ID.to_string()),
        Some(format!("{wrapper_canon} (deleted)")),
        Some("fp:1:1:1:1:1".to_string()),
    );
    let mut shut_fp = disp_fp.subscribe_shutdown();
    let daemon_fp = LocalDaemon::bind(sock_fp.clone(), Arc::clone(&disp_fp))
        .await
        .unwrap();
    let stop_fp = tokio::spawn(async move {
        if shut_fp.recv().await.is_ok() {
            daemon_fp.stop().await;
        }
    });
    let tx_fp = SocketRpcTransport::new(sock_fp.clone(), Surface::Cli, true)
        .with_quiet_notices(true)
        .with_daemon_exe(wrapper.clone())
        .with_auto_spawn_idle_exit("2m".to_string());
    let st_fp: DaemonStatusView =
        serde_json::from_value(tx_fp.invoke(Method::DaemonStatus, json!({})).await.unwrap())
            .unwrap();
    assert_eq!(st_fp.build_id.as_deref(), Some(CLIENT_BUILD_ID));
    assert_ne!(
        st_fp.exe_fingerprint.as_deref(),
        Some("fp:1:1:1:1:1"),
        "same-commit exe_fingerprint mismatch (even with Linux deleted suffix) must trigger idle handoff"
    );
    stop_fp.await.unwrap();
    let prev_fp_pid = yunta_client::socket::read_local_daemon_lock_pid(&sock_fp);
    let _ = tx_fp.invoke(Method::DaemonStop, json!({})).await;
    drop(tx_fp);
    yunta_client::socket::wait_for_local_daemon_stop(&sock_fp, prev_fp_pid, || false).await;
    drop(_guard_fp);

    // 3. Unlinked-package upgrade (`server_exe` ends in `yunta` and no longer exists on disk) -> auto-handoff replaces idle daemon!
    let sock_unlinked = tmp.path().join("unlinked-handoff.sock");
    let _guard_unlinked = DaemonCleanupGuard {
        socket: sock_unlinked.clone(),
        home: home.clone(),
    };
    let disp_unlinked = Arc::new(
        Dispatcher::new(
            Arc::clone(&engine_inproc),
            sock_unlinked.clone(),
            "alice".to_string(),
        )
        .unwrap(),
    );
    disp_unlinked.set_build_info(
        Some("older-pkg-build".to_string()),
        Some(
            tmp.path()
                .join("removed-cellar/bin/yunta")
                .display()
                .to_string(),
        ),
        Some("fp:2:2:2:2:2".to_string()),
    );
    let mut shut_unlinked = disp_unlinked.subscribe_shutdown();
    let daemon_unlinked = LocalDaemon::bind(sock_unlinked.clone(), Arc::clone(&disp_unlinked))
        .await
        .unwrap();
    let stop_unlinked = tokio::spawn(async move {
        if shut_unlinked.recv().await.is_ok() {
            daemon_unlinked.stop().await;
        }
    });
    let tx_unlinked = SocketRpcTransport::new(sock_unlinked.clone(), Surface::Cli, true)
        .with_quiet_notices(true)
        .with_daemon_exe(wrapper.clone())
        .with_auto_spawn_idle_exit("2m".to_string());
    let st_unlinked: DaemonStatusView = serde_json::from_value(
        tx_unlinked
            .invoke(Method::DaemonStatus, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_unlinked.build_id.as_deref(), Some(CLIENT_BUILD_ID));
    stop_unlinked.await.unwrap();
    let prev_unlinked_pid = yunta_client::socket::read_local_daemon_lock_pid(&sock_unlinked);
    let _ = tx_unlinked.invoke(Method::DaemonStop, json!({})).await;
    drop(tx_unlinked);
    yunta_client::socket::wait_for_local_daemon_stop(&sock_unlinked, prev_unlinked_pid, || false)
        .await;
    drop(_guard_unlinked);

    // 4. Pre-lock standalone daemon (no `<socket>.lock`, `build_id: None`, `exe_path: None`,
    //    minimal `{ "live_runs": 0 }` `daemon.status`) -> auto-handoff stops it and spawns fresh daemon!
    let sock_old = tmp.path().join("pre-build-id.sock");
    let _guard_old = DaemonCleanupGuard {
        socket: sock_old.clone(),
        home: home.clone(),
    };
    let listener = UnixListener::bind(&sock_old).unwrap();
    let sock_old_bg = sock_old.clone();
    let mock_old = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(RpcFrame::Request(req)) = parse_frame(line.as_bytes()) else {
                    continue;
                };
                let (result, should_exit) = match req.method.as_str() {
                    "initialize" => (
                        json!({
                            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                            "server_version": "0.1.0",
                            "capabilities": [],
                            "actor_id": "alice",
                            "role": "admin"
                        }),
                        false,
                    ),
                    "daemon.status" => (json!({ "live_runs": 0 }), false),
                    "daemon.stop" => (json!({ "ok": true, "detail": "daemon.stop" }), true),
                    _ => (json!({}), false),
                };
                let resp = RpcResponse::ok(req.id, result);
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                let _ = write_half.write_all(out.as_bytes()).await;
                let _ = write_half.flush().await;
                if should_exit {
                    break;
                }
            }
        }
        drop(listener);
        let _ = std::fs::remove_file(&sock_old_bg);
    });

    let tx_old = SocketRpcTransport::new(sock_old.clone(), Surface::Cli, true)
        .with_quiet_notices(true)
        .with_daemon_exe(wrapper)
        .with_auto_spawn_idle_exit("2m".to_string());
    let st_old: DaemonStatusView = serde_json::from_value(
        tx_old
            .invoke(Method::DaemonStatus, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st_old.build_id.as_deref(),
        Some(CLIENT_BUILD_ID),
        "pre-lock standalone daemon without build identity must hand off cleanly to fresh binary"
    );
    mock_old.await.unwrap();
}

#[test]
fn daemon_install_json_server_refusal_and_listen_lock_conflict_contract() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let sock = tmp.path().join("conflict.sock");
    let bin = yunta_bin();

    // 1. `yunta daemon install --json` emits structured manifest metadata with WorkingDirectory, PATH, HOME, and service.log.
    let out_json = Command::new(&bin)
        .env("HOME", &home)
        .args([
            "--json",
            "--socket",
            &sock.to_string_lossy(),
            "daemon",
            "install",
        ])
        .output()
        .expect("run daemon install --json");
    assert!(
        out_json.status.success(),
        "daemon install --json failed: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out_json.stdout).expect("valid JSON manifest output");
    assert_eq!(parsed["action"], "print");
    assert_eq!(parsed["working_directory"], home.display().to_string());
    assert!(parsed["log_path"]
        .as_str()
        .is_some_and(|p| p.ends_with("logs/service.log")));
    assert!(parsed["manifest"]
        .as_str()
        .is_some_and(|m| m.contains("service.log") && m.contains("HOME")));

    // 2. `yunta daemon install --server ...` is refused cleanly with exit code 2.
    let out_remote = Command::new(&bin)
        .env("HOME", &home)
        .args([
            "--json",
            "--server",
            "http://127.0.0.1:8443",
            "daemon",
            "install",
        ])
        .output()
        .expect("run daemon install --server");
    assert_eq!(
        out_remote.status.code(),
        Some(2),
        "daemon install --server must exit 2: stdout={} stderr={}",
        String::from_utf8_lossy(&out_remote.stdout),
        String::from_utf8_lossy(&out_remote.stderr)
    );

    // 3. When `<socket>.lock` is held, plain `daemon start` stays idempotent (exit 0),
    //    whereas `--listen` / `--postgres-url` / `--s3-bucket` exit non-zero (1).
    let _held_lock = yunta_server::socket::DaemonLock::try_acquire(
        &sock,
        &yunta_server::socket::DaemonLockMetadata::current(None, None, None),
    )
    .expect("acquire test daemon lock");

    let out_local = Command::new(&bin)
        .env("HOME", &home)
        .env_remove("YUNTA_SUPERVISED")
        .env("INVOCATION_ID", "inherited-terminal-unit")
        .env("XPC_SERVICE_NAME", "0")
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .output()
        .expect("run plain daemon start on locked socket");
    assert!(
        out_local.status.success(),
        "plain local daemon start (even with inherited INVOCATION_ID or XPC_SERVICE_NAME=0) must remain idempotent exit 0: stderr={}",
        String::from_utf8_lossy(&out_local.stderr)
    );

    let out_supervised = Command::new(&bin)
        .env("HOME", &home)
        .env("YUNTA_SUPERVISED", "1")
        .env_remove("XPC_SERVICE_NAME")
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .output()
        .expect("run supervised daemon start on locked socket");
    assert_eq!(
        out_supervised.status.code(),
        Some(1),
        "YUNTA_SUPERVISED=1 daemon start on held lock must exit 1: stderr={}",
        String::from_utf8_lossy(&out_supervised.stderr)
    );

    let out_launchd = Command::new(&bin)
        .env("HOME", &home)
        .env_remove("YUNTA_SUPERVISED")
        .env("XPC_SERVICE_NAME", "dev.yunta.daemon")
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .output()
        .expect("run launchd-labeled daemon start on locked socket");
    assert_eq!(
        out_launchd.status.code(),
        Some(1),
        "launchd-labeled daemon start on held lock must exit 1: stderr={}",
        String::from_utf8_lossy(&out_launchd.stderr)
    );

    let out_listen = Command::new(&bin)
        .env("HOME", &home)
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "daemon",
            "start",
            "--listen",
            "127.0.0.1:0",
        ])
        .output()
        .expect("run daemon start --listen on locked socket");
    assert_eq!(
        out_listen.status.code(),
        Some(1),
        "daemon start --listen on held lock must exit 1: stderr={}",
        String::from_utf8_lossy(&out_listen.stderr)
    );

    let out_pg = Command::new(&bin)
        .env("HOME", &home)
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "daemon",
            "start",
            "--postgres-url",
            "postgres://user:pass@127.0.0.1:5432/yunta",
        ])
        .output()
        .expect("run daemon start --postgres-url on locked socket");
    assert_eq!(
        out_pg.status.code(),
        Some(1),
        "daemon start --postgres-url on held lock must exit 1: stderr={}",
        String::from_utf8_lossy(&out_pg.stderr)
    );
}

/// A CLI of agents that says a word at its first turn and works until it is told to stop.
const WORKS_UNTIL_TOLD: &str = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"init-1","response":{}}}\n' ;;
    *'"type":"user"'*)
      printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"At work"}}}\n' ;;
  esac
done
"#;

/// The address a daemon over `data` says in its log that it listens at.
fn listens_at(data: &Path) -> Option<SocketAddr> {
    let lines = read_recent_log_lines(data, usize::MAX);
    lines.iter().find_map(|line| {
        let line: serde_json::Value = serde_json::from_str(line).ok()?;
        line["fields"]["listen"].as_str()?.parse().ok()
    })
}

/// Whoever waits for their run from another machine is told how far it came when the daemon stops
/// while an agent works.
///
/// Reached by: `crates/cli/src/main.rs`, `crates/server/src/http.rs`
#[tokio::test]
async fn whoever_waits_over_the_network_hears_from_a_daemon_that_stops() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let tmp = TempDir::new().unwrap();
    let (repo, home, data, sock) = init_temp_repo(tmp.path());
    let _cleanup = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };
    let agent = tmp.path().join("claude");
    std::fs::write(&agent, WORKS_UNTIL_TOLD).unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = format!(
        "version: 1\nproviders:\n  claude: {{ cli: claude, command: [\"{}\"] }}\n\
         agent_profiles:\n  builder: {{ provider: claude, model: sonnet }}\n",
        agent.display()
    );
    std::fs::write(repo.join(".yunta/config.yaml"), config).unwrap();
    let workflow = "version: 1\ndefaults: { role: builder, on_failure: { \"*\": ask } }\n\
                    nodes:\n  talk: { kind: agent, prompt: Talk, outputs: { said: text } }\n";
    std::fs::write(repo.join(".yunta/workflows/talks.yaml"), workflow).unwrap();
    // One that listens is a server, which reads no personal configuration.
    let organization = tmp.path().join("org-config.yaml");
    std::fs::write(&organization, "prices: { source: off }\n").unwrap();
    let mut daemon = Command::new(yunta_bin())
        .current_dir(&repo)
        .env("HOME", &home)
        .env_remove("YUNTA_HOME")
        .env("YUNTA_ORG_CONFIG", &organization)
        .env("YUNTA_LOG", "info")
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .args(["--listen", "127.0.0.1:0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start a daemon");
    wait_for_daemon_ready(&sock, &mut daemon, "the daemon of a team").await;
    until("the daemon listening", || listens_at(&data).is_some()).await;
    let at = listens_at(&data).unwrap();
    let here = UnixSocketClient::connect(&sock, "test", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let ana = json!({ "name": "ana", "role": "admin", "purpose": "service" });
    let made = here.call_raw(Method::TokenCreate.name(), ana).await;
    let token = made.unwrap()["token"].as_str().unwrap().to_owned();

    let mut there = tokio::net::TcpStream::connect(at).await.unwrap();
    let asks = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": Method::RunStart.name(),
        "params": { "workflow": "talks" },
    })
    .to_string();
    let request = format!(
        "POST /rpc HTTP/1.1\r\nHost: {at}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{asks}",
        asks.len()
    );
    there.write_all(request.as_bytes()).await.unwrap();
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let speaks = async {
        let reads = |method: Method, params| here.call_raw(method.name(), params);
        loop {
            tick.tick().await;
            let runs = reads(Method::RunList, json!({})).await.unwrap();
            let run = &runs["items"][0];
            let session = &run["sessions"][0]["id"];
            if session.is_null() {
                continue;
            }
            let of_it = json!({ "run_id": run["id"], "session_id": session });
            let said = reads(Method::RunVoice, of_it).await.unwrap();
            if said.to_string().contains("At work") {
                break;
            }
        }
    };
    tokio::time::timeout(INTERRUPT_WAIT_BOUND, speaks)
        .await
        .expect("the agent at work");

    here.call_raw(Method::DaemonStop.name(), json!({}))
        .await
        .unwrap();
    let mut answered = String::new();
    tokio::time::timeout(INTERRUPT_WAIT_BOUND, there.read_to_string(&mut answered))
        .await
        .expect("an answer over the network")
        .unwrap();
    let (_, body) = answered.split_once("\r\n\r\n").unwrap_or_default();
    let answer: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    assert_eq!(answer["result"]["status"], "running", "{answered}");
    assert!(daemon.wait().unwrap().success());
}

/// Puts first in the `PATH` that comes back a `git` that says so at `waits` and stands still while
/// `holds` is there.
fn git_that_can_be_held(tmp: &Path, holds: &Path, waits: &Path) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;

    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git");
    let first = tmp.join("bin");
    std::fs::create_dir_all(&first).unwrap();
    let git = first.join("git");
    let script = format!(
        "#!/bin/sh\nif [ -e '{holds}' ]; then\n  : > '{waits}'\n  \
         while [ -e '{holds}' ]; do sleep 0.05; done\nfi\nexec '{real}' \"$@\"\n",
        holds = holds.display(),
        waits = waits.display(),
        real = real.display(),
    );
    std::fs::write(&git, script).unwrap();
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::join_paths(std::iter::once(first).chain(std::env::split_paths(&path))).unwrap()
}

/// A request the daemon did not finish before it stopped can still write what it was asked. So
/// the next daemon finds the locks taken until the process of this one is gone, which waits for
/// nobody.
///
/// Reached by: `crates/cli/src/main.rs`, `crates/server/src/socket.rs`
#[tokio::test]
async fn the_locks_of_a_daemon_that_stops_are_free_once_its_process_is_gone() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, data, sock) = init_temp_repo(tmp.path());
    let _cleanup = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };
    let workflow = "version: 1\nnodes:\n  asks: { kind: gate, ask: always, \
                    options: [{ id: ship, label: Ship }] }\n";
    std::fs::write(repo.join(".yunta/workflows/asks.yaml"), workflow).unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    let (holds, waits) = (tmp.path().join("holds"), tmp.path().join("waits"));
    let mut daemon = Command::new(yunta_bin())
        .current_dir(&repo)
        .env("HOME", &home)
        .env("PATH", git_that_can_be_held(tmp.path(), &holds, &waits))
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start a daemon");
    wait_for_daemon_ready(&sock, &mut daemon, "a daemon whose git can be held").await;
    let client = || UnixSocketClient::connect(&sock, "test", "0.1.0", Surface::Cli);
    let (asks, stops) = (client().await.unwrap(), client().await.unwrap());

    std::fs::write(repo.join("README.md"), "changed\n").unwrap();
    std::fs::write(&holds, "").unwrap();
    let start = json!({ "workflow": "asks", "with_changes": true });
    let asked = tokio::spawn(async move { asks.call_raw(Method::RunStart.name(), start).await });
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    while !waits.exists() {
        tick.tick().await;
        assert!(!asked.is_finished(), "{:?}", asked.await);
    }
    stops
        .call_raw(Method::DaemonStop.name(), json!({}))
        .await
        .unwrap();

    let database = data.join("yunta.db");
    let is_free = || !DatabaseFileLock::is_locked(&database) || !DaemonLock::is_locked(&sock);
    let free = async {
        while !is_free() {
            tick.tick().await;
        }
    };
    tokio::time::timeout(INTERRUPT_WAIT_BOUND, free)
        .await
        .expect("the locks of a daemon that stopped");
    // The system lets go of the locks of a process while it takes it down.
    let gone = async {
        while daemon.try_wait().unwrap().is_none() {
            tick.tick().await;
        }
    };
    let gone = tokio::time::timeout(Duration::from_secs(1), gone).await;
    std::fs::remove_file(&holds).unwrap();
    assert!(gone.is_ok(), "a daemon let go of its locks and lives on");
    assert!(daemon.wait().unwrap().success());
    assert!(asked.await.unwrap().is_err());
}

/// The terminal looks for a daemon that went away. While nobody starts one its looks start none,
/// so a person can stop theirs with a terminal open, and it reaches the next one that starts.
#[tokio::test]
async fn a_terminal_reaches_the_daemon_that_came_back_and_starts_none_itself() {
    use yunta_tui::{TransportEvent, TuiTransport};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    yunta_testkit::host::stay_offline(&home);
    let sock = tmp.path().join("back.sock");
    let _cleanup = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };
    let start = || {
        Command::new(yunta_bin())
            .current_dir(&home)
            .env("HOME", &home)
            .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start a daemon")
    };
    let mut before = start();
    wait_for_daemon_ready(&sock, &mut before, "the daemon before").await;
    let terminal = SocketRpcTransport::new(sock.clone(), Surface::Tui, true)
        .with_quiet_notices(true)
        .with_skip_upgrade_check(true)
        .with_daemon_exe(yunta_bin());
    let mut events = terminal.transport_events().unwrap();
    CliTransport::invoke(&terminal, Method::DaemonStop, json!({}))
        .await
        .expect("stop the daemon");
    assert!(before.wait().unwrap().success());
    assert!(SocketRpcTransport::wait_for_daemon_stop(&sock).await);
    let told = events.recv().await.unwrap();
    assert!(matches!(told, TransportEvent::Disconnected(_)), "{told:?}");

    terminal.reconnect().await;
    assert!(!sock.exists(), "a look started a daemon");
    assert!(events.try_recv().is_err());

    let mut after = start();
    wait_for_daemon_ready(&sock, &mut after, "the daemon after").await;
    terminal.reconnect().await;
    let told = events.recv().await.unwrap();
    assert!(matches!(told, TransportEvent::Reconnected), "{told:?}");
}

/// The manual has whoever sits behind a proxy set `HTTPS_PROXY` where the daemon starts. What
/// reads it is the library that makes the request, so a new version of that library can stop.
///
/// Reached by: `Cargo.toml`, `crates/engine/src/trust.rs`, `crates/engine/src/prices.rs`.
#[tokio::test]
async fn a_daemon_behind_a_proxy_asks_it_for_the_price_list() {
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join(".yunta")).unwrap();
    // No name server knows this host, so the list comes through the proxy or not at all.
    let config = "version: 1\nprices: { source: \"https://prices.invalid/list.json\" }\n";
    std::fs::write(home.join(".yunta/config.yaml"), config).unwrap();
    let sock = tmp.path().join("proxied.sock");
    let _cleanup = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", proxy.local_addr().unwrap());
    let mut daemon = Command::new(yunta_bin())
        .current_dir(&home)
        .env("HOME", &home)
        .env("HTTPS_PROXY", at)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start a daemon");
    wait_for_daemon_ready(&sock, &mut daemon, "the daemon behind a proxy").await;

    let first_line = async {
        let (request, _) = proxy.accept().await.unwrap();
        let mut lines = BufReader::new(request).lines();
        lines.next_line().await.unwrap()
    };
    let asked = tokio::time::timeout(Duration::from_secs(10), first_line).await;
    let asked = asked.expect("the proxy was not asked");
    assert_eq!(
        asked.as_deref(),
        Some("CONNECT prices.invalid:443 HTTP/1.1")
    );

    let here = SocketRpcTransport::new(sock.clone(), Surface::Cli, false).with_quiet_notices(true);
    CliTransport::invoke(&here, Method::DaemonStop, json!({}))
        .await
        .expect("stop the daemon");
    assert!(daemon.wait().unwrap().success());
}

#[tokio::test]
async fn solo_local_daemon_start_defers_signing_key_on_disk() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data = home.join(".yunta/data");
    yunta_testkit::host::stay_offline(&home);
    let sock = tmp.path().join("solo.sock");
    let _cleanup = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };
    let bin = yunta_bin();

    let mut child = Command::new(&bin)
        .current_dir(&home)
        .env("HOME", &home)
        .env_remove("YUNTA_SIGNING_KEY")
        .env_remove("YUNTA_SIGNING_KEY_FILE")
        .args(["--socket", &sock.to_string_lossy(), "daemon", "start"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn solo daemon");

    wait_for_daemon_ready(&sock, &mut child, "solo-signing-key-defer").await;

    let tx = SocketRpcTransport::new(sock.clone(), Surface::Cli, false).with_quiet_notices(true);
    let _status = tx
        .invoke(Method::DaemonStatus, json!({}))
        .await
        .expect("solo daemon status");
    assert!(
        data.join("yunta.db").is_file(),
        "solo daemon must initialize yunta.db"
    );
    assert!(
        !data.join("signing.key").exists(),
        "pure local solo daemon start must not write signing.key on disk before policy.save"
    );

    let _ = tx.invoke(Method::DaemonStop, json!({})).await;
    let status = child.wait().expect("wait for solo daemon exit");
    assert!(status.success(), "solo daemon must exit cleanly: {status}");
}
