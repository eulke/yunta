//! `yunta ask` as a person types it: the compiled binary in a terminal, a real daemon, and a CLI
//! that answers played by the test.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use tempfile::TempDir;
use yunta_domain::event::{Actor, Surface};
use yunta_domain::id::{RunId, Timestamp};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::RunRequest;
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    BoxFuture, ProviderError, ProviderRuntime, Session, SessionControl, SessionEvent, SessionSpec,
    Turn,
};
use yunta_server::dispatch::Dispatcher;
use yunta_server::socket::LocalDaemon;
use yunta_workspace::git::HermeticGit;

/// How long a test waits for something that must happen. Reached only by a broken test.
const PATIENCE: Duration = Duration::from_secs(60);

/// Shorter than the 20 s a daemon holds a read of a chat that does not change, so a stop that
/// waits behind one is seen.
const AT_ONCE: Duration = Duration::from_secs(12);

/// Says the start of an answer and never ends it.
#[derive(Clone, Default)]
struct NeverEnds {
    closed: Arc<AtomicBool>,
}

struct Control {
    closed: Arc<AtomicBool>,
    _events: tokio::sync::mpsc::Sender<SessionEvent>,
}

impl ProviderRuntime for NeverEnds {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open(&self, _: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
        Box::pin(async {
            let (events_in, events) = tokio::sync::mpsc::channel(4);
            let delta = "It waits for you.".to_string();
            events_in.send(SessionEvent::Voice { delta }).await.unwrap();
            Ok(Session {
                control: Arc::new(Control {
                    closed: Arc::clone(&self.closed),
                    _events: events_in,
                }),
                events,
                capabilities: CapabilitySet::default(),
                backend: yunta_domain::launch::SandboxBackend::External,
            })
        })
    }
}

impl SessionControl for Control {
    fn send(&self, _: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.closed.store(true, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        None
    }
}

/// A daemon with one run, waiting at a gate.
async fn waiting_run(root: &Path, answers: NeverEnds) -> (LocalDaemon, PathBuf, RunId) {
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/ship.yaml"),
        "version: 1\nnodes:\n  ship:\n    kind: gate\n    ask: always\n    options: [{id: ship, label: Ship it}]\n",
    )
    .unwrap();
    let git = HermeticGit::new(root.join("git"), &yunta_testkit::host::path_var()).unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.commit_all(&repo, "initial").unwrap();
    let engine = Engine::open(
        repo.clone(),
        root.join("person"),
        root.join("data"),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000)),
        false,
        yunta_testkit::host::host_paths(root.join("home")),
    )
    .unwrap();
    engine.set_provider_factory(Arc::new(move |_| Box::new(answers.clone())));
    let engine = Arc::new(engine);
    let request = RunRequest {
        workflow: "ship".into(),
        ..RunRequest::default()
    };
    let run = engine
        .start_run(&request, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    let socket = root.join("daemon.sock");
    let dispatcher = Dispatcher::new(engine, socket.clone(), "alice".to_string()).unwrap();
    let daemon = LocalDaemon::bind(socket, Arc::new(dispatcher))
        .await
        .unwrap();
    (daemon, repo, run.id)
}

/// Runs `yunta ask` in a terminal, presses Ctrl-C once `words` are on it, and returns the exit
/// code, everything the terminal showed and how long the command took to go.
fn ask_and_press_ctrl_c(root: &Path, repo: &Path, args: &[&str], words: &str) -> Ended {
    let terminal = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 100,
            ..PtySize::default()
        })
        .unwrap();
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_yunta"));
    command.cwd(repo);
    command.arg("--socket");
    command.arg(root.join("daemon.sock"));
    command.args(args);
    command.env("TERM", "xterm-256color");
    let mut child = terminal.slave.spawn_command(command).unwrap();
    drop(terminal.slave);
    let mut reader = terminal.master.try_clone_reader().unwrap();
    let (shown_in, shown) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(read) = reader.read(&mut chunk) {
            let bytes = chunk.get(..read).unwrap_or_default();
            if read == 0
                || shown_in
                    .send(String::from_utf8_lossy(bytes).into())
                    .is_err()
            {
                break;
            }
        }
    });
    let mut screen = String::new();
    while !screen.contains(words) {
        match shown.recv_timeout(PATIENCE) {
            Ok(more) => screen.push_str(&more),
            Err(_) => {
                child.kill().unwrap();
                panic!("`{words}` never showed:\n{screen}");
            }
        }
    }
    let pressed = Instant::now();
    let pid = i32::try_from(child.process_id().unwrap()).unwrap();
    kill(Pid::from_raw(pid), Signal::SIGINT).unwrap();
    let exit_code = child.wait().unwrap().exit_code();
    let took = pressed.elapsed();
    while let Ok(more) = shown.recv_timeout(Duration::from_millis(200)) {
        screen.push_str(&more);
    }
    Ended {
        exit_code,
        screen,
        took,
    }
}

struct Ended {
    exit_code: u32,
    screen: String,
    took: Duration,
}

/// The answer grows on the terminal. Ctrl-C stops it at once, also while the daemon holds the
/// read that waits for more, and what it said stays on the screen and in the chat.
///
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/cli/src/lib.rs`,
/// `crates/client/src/socket.rs`, `crates/server/src/socket.rs`, `crates/engine/src/side_chat/chat.rs`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ctrl_c_stops_an_answer_that_grows() {
    let root = TempDir::new().unwrap();
    let answers = NeverEnds::default();
    let (daemon, repo, run) = waiting_run(root.path(), answers.clone()).await;
    let place = root.path().to_path_buf();
    let screen = tokio::task::spawn_blocking(move || {
        let args = ["ask", run.as_str(), "What", "now?"];
        let ended = ask_and_press_ctrl_c(&place, &repo, &args, "It waits for you.");
        assert_eq!(ended.exit_code, 130, "{}", ended.screen);
        assert!(ended.screen.contains("You stopped it."), "{}", ended.screen);
        assert!(ended.took < AT_ONCE, "{:?}", ended.took);

        let again = Command::new(env!("CARGO_BIN_EXE_yunta"))
            .current_dir(&repo)
            .arg("--socket")
            .arg(place.join("daemon.sock"))
            .args(["ask", run.as_str()])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8(again.stdout).unwrap()
    })
    .await
    .unwrap();
    for words in ["What now?", "It waits for you.", "You stopped it."] {
        assert!(screen.contains(words), "`{words}` is not in:\n{screen}");
    }
    // The answer reads as stopped at once, and its CLI closes behind it.
    tokio::time::timeout(PATIENCE, async {
        while !answers.closed.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the CLI that answered is still open");
    drop(daemon);
}
