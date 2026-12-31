//! Two daemons on one machine never end each other's processes. Each engine keeps its state in a
//! data directory of its own and runs a one-node workflow through its own loop and the real OS
//! sandbox, with the compiled double as the provider's command. Both engines run on one fixed
//! clock, so their sessions get the same id. The end of a session kills every process on the
//! machine that carries its mark, and the first session ends while the second one's double
//! still waits in its turn: the second session finishes only if the two marks differ.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[cfg(unix)]
mod unix_process_marks {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::sync::oneshot;
    use yunta_domain::event::{Actor, RunStatus, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::RunRequest;
    use yunta_protocol::views::{ExpectedRevision, RunView, WorkflowPlace};
    use yunta_testkit::script::{DoubleScript, TurnAction};
    use yunta_workspace::git::HermeticGit;

    /// 120 s bounds both runs together: each finishes in seconds, and a run that never ends must
    /// fail the test instead of hanging it.
    const BOTH_RUNS_DEADLINE_SECS: u64 = 120;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// One daemon: an engine over a project of its own, keeping its state in its own data
    /// directory, whose provider is the Claude Code double waiting in its turn on `release`.
    struct Daemon {
        _tmp: TempDir,
        _fifo: TempDir,
        engine: Engine,
        release: PathBuf,
    }

    impl Daemon {
        fn open(clock: Clock) -> Self {
            let tmp = TempDir::new().unwrap();
            // Outside the home, the project and the data directory, which the sandbox hides: in
            // Cargo's scratch directory for integration tests, not the system temporary
            // directory, since `bwrap` covers `/tmp` with a tmpfs of its own.
            let fifo = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
            let release = fifo.path().join("release");
            let made = std::process::Command::new("mkfifo")
                .arg(&release)
                .status()
                .unwrap();
            assert!(made.success(), "mkfifo failed: {made:?}");
            let script = fifo.path().join("double-script.json");
            let turn = DoubleScript {
                session_id: "two-daemons".to_string(),
                turns: vec![vec![
                    TurnAction::WaitForRelease {
                        fifo: release.to_string_lossy().into_owned(),
                    },
                    TurnAction::Voice {
                        text: "released".to_string(),
                    },
                ]],
                ..DoubleScript::default()
            };
            write(&script, &serde_json::to_string(&turn).unwrap());

            let proj = tmp.path().join("proj");
            write(
                &proj.join(".yunta/config.yaml"),
                &format!(
                    "version: 1\nproviders:\n  claude:\n    cli: claude\n    command: [\"{double}\", \"--script\", \"{script}\"]\nagent_profiles:\n  builder:\n    provider: claude\n",
                    double = env!("CARGO_BIN_EXE_fake-claude"),
                    script = script.display(),
                ),
            );
            let git = HermeticGit::new(tmp.path().join("git"), &yunta_testkit::host::path_var())
                .expect("hermetic git");
            git.run(&proj, &["init", "-b", "main"]).expect("git init");
            git.run(&proj, &["add", "."]).expect("git add");
            git.run(&proj, &["commit", "-m", "initial"])
                .expect("git commit");

            let engine = Engine::open(
                proj,
                tmp.path().join("person"),
                tmp.path().join("data"),
                Arc::new(InMemoryForge::new()),
                clock,
                false,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap();
            engine
                .workflows()
                .save(
                    "wait",
                    &WorkflowPlace::Project,
                    "version: 1\ndescription: Waits in its turn until the test lets it go\ndefaults:\n  role: builder\n  on_failure: { \"*\": ask }\nnodes:\n  wait:\n    kind: agent\n    permissions: edit\n    scope: [notes/**]\n    prompt: Wait until you are let go.\n",
                    &ExpectedRevision::Absent,
                )
                .unwrap();
            Self {
                _tmp: tmp,
                _fifo: fifo,
                engine,
                release,
            }
        }

        async fn run(&self) -> RunView {
            self.engine
                .start_run(
                    &RunRequest {
                        workflow: "wait".into(),
                        request: Some("wait".into()),
                        ..Default::default()
                    },
                    Actor::person("alice", Surface::Cli),
                )
                .await
                .unwrap()
        }

        /// Resolves with the write end of the FIFO once the double opens it to read: from
        /// then on the double waits in its turn, until the returned file is dropped.
        fn waiting(&self) -> oneshot::Receiver<std::fs::File> {
            let (tx, rx) = oneshot::channel();
            let fifo = self.release.clone();
            // A thread of its own: the open blocks until the double reads, and a double that
            // never reads must not keep the runtime from ending.
            std::thread::spawn(move || {
                if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&fifo) {
                    let _ = tx.send(file);
                }
            });
            rx
        }

        fn assert_finished(&self, run: &RunView, which: &str) {
            assert_eq!(
                run.status,
                RunStatus::Finished,
                "the {which} daemon's run did not finish: {run:?}\nevents: {:#?}",
                self.engine.events_for_run(&run.id).unwrap()
            );
        }
    }

    /// Two daemons on one clock each finish a session whose CLI is alive while the other's
    /// session ends.
    ///
    /// Reached by: `crates/sandbox/src/process.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/engine.rs`
    #[tokio::test]
    async fn two_daemons_on_one_clock_each_finish_a_session_while_the_other_ends_its_own() {
        yunta_sandbox::probe::probe_sandbox(false)
            .expect("the doubles run inside the real OS sandbox");
        let clock: Clock = Arc::new(|| Timestamp::from_millis(1_780_000_000_000));
        let first = Daemon::open(Arc::clone(&clock));
        let second = Daemon::open(clock);

        let first_waits = first.waiting();
        let second_waits = second.waiting();
        let (first_finished_tx, first_finished) = oneshot::channel();
        let first_run = async {
            let run = first.run().await;
            let _ = first_finished_tx.send(());
            run
        };
        let release = async {
            let second_holds = second_waits
                .await
                .expect("the second daemon's double waits in its turn");
            let first_holds = first_waits
                .await
                .expect("the first daemon's double waits in its turn");
            // The first double finishes its turn, and its session ends and sweeps its mark
            // while the second double still waits.
            drop(first_holds);
            let _ = first_finished.await;
            drop(second_holds);
        };
        let (first_view, second_view, ()) =
            tokio::time::timeout(Duration::from_secs(BOTH_RUNS_DEADLINE_SECS), async {
                tokio::join!(first_run, second.run(), release)
            })
            .await
            .expect("both runs end");

        first.assert_finished(&first_view, "first");
        second.assert_finished(&second_view, "second");
    }
}
