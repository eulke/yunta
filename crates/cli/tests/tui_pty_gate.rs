//! Live POSIX PTY runtime verification gate (`portable-pty` + `vt100`) driving
//! the real compiled `yunta` binary against a real `LocalDaemon`.
//!
//! Proves:
//! 1. Full grid rendering at `120x35`, `80x24`, and `60x24` with CJK/wide glyphs,
//!    `/` filter, `?` help overlay, `:` `nucleo-matcher` palette, and `Health`
//!    Braille sparklines + `Enter` bucket inspection.
//! 2. A terminal that shrinks (`120x35 -> 60x24`) or loses the focus while something waits to be
//!    signed never signs it.
//! 3. Foreground `$EDITOR` roundtrip (invalid YAML diagnostics -> reopen at error
//!    line -> comment-preserving CAS save on disk) with zero stolen keystrokes.
//! 4. Real POSIX `Ctrl+Z` (`SIGTSTP`) suspend and `SIGCONT` resume restoring
//!    raw mode, alternate screen, and keyboard responsiveness. The shell owns
//!    teardown after `fg` so no input races the terminal mode change.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

#[cfg(unix)]
mod unix_pty_gate {
    use std::io::{Read, Write};
    use std::num::NonZeroU16;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
    use tempfile::TempDir;
    use yunta_domain::event::{Actor, EventBody, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_domain::spend::WrittenLimit;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::RunRequest;
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::socket::LocalDaemon;
    use yunta_store::traits::BlobStore;

    /// How long the screen has to show something, in seconds. A loaded machine takes many times
    /// what an idle one does, and only what never comes takes it whole.
    const PTY_WAIT_SECS: u64 = 60;

    /// How long a key has to change the screen, in seconds. One that changes nothing costs it whole.
    const MOVE_SECS: u64 = 2;

    /// The most times a key is pressed on the way to something.
    const MOST_KEYS: usize = 60;

    const PAGE_UP: &[u8] = b"\x1b[5~";

    /// Read timeout slice when draining PTY output chunks via channel (zero `sleep` calls).
    const PTY_POLL_MS: u64 = 40;

    /// The program, already launched once. macOS reads a whole program before its first launch after
    /// a build, which takes longer than any screen may, so nobody's wait has that in it.
    fn launched_program(home: &Path) -> &'static str {
        let bin = env!("CARGO_BIN_EXE_yunta");
        let launch = std::process::Command::new(bin)
            .arg("--version")
            .env("HOME", home)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status();
        assert!(launch.expect("launch yunta").success());
        bin
    }

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    const CFG_YAML: &str = "\
version: 1
project:
  base: main
agent_profiles:
  builder:
    provider: codex
    model: gpt-5.3-codex
";

    const GATED_WF: &str = "\
version: 1
description: Gated review workflow
defaults:
  role: builder
  on_failure:
    \"*\": ask
nodes:
  plan:
    kind: agent
    prompt: Draft implementation plan.
    outputs: { tasks: tasks }
  plan-gate:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - id: approve
        label: Approve
      - id: adjust
        label: Adjust
        to: plan
        max: 2
";

    const DEPLOY_WF: &str = "\
version: 1
description: Staged release workflow
defaults:
  role: builder
  on_failure:
    \"*\": ask
nodes:
  stage:
    kind: agent
    prompt: Prepare release artifacts.
    outputs: { tasks: tasks }
  ship-gate:
    kind: gate
    after: [stage]
    shows: [nodes.stage.tasks]
    ask: always
    options:
      - id: ship
        label: Ship
";

    const QUESTIONS_WF: &str = "\
version: 1
description: Structured questions review workflow
defaults:
  role: builder
  on_failure:
    \"*\": ask
nodes:
  plan:
    kind: agent
    prompt: Draft plan with clarifying questions.
    outputs: { tasks: tasks }
  plan-gate:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - id: approve
        label: Approve
";

    const PACK_CHECK_WF: &str = "\
version: 1
description: Installed pack check workflow
defaults:
  on_failure:
    \"*\": ask
nodes:
  verify:
    kind: command
    run: check
";

    /// Inspects `ICANON|ECHO` directly on the PTY master fd (`tcgetattr` on the
    /// controlling master). Unlike reopening the slave path (which resets termios to
    /// cooked defaults on macOS once the child closes the slave) or holding a slave fd
    /// (which macOS revokes with `ENOTTY` when the session leader exits), the master fd
    /// preserves the child's exact final termios state across exit on both macOS and Linux.
    fn is_cooked_master_termios(master: &dyn MasterPty) -> bool {
        let t = master
            .get_termios()
            .expect("inspect termios directly on PTY master fd");
        let bits = t.local_flags.bits();
        (bits & nix::libc::ICANON) != 0 && (bits & nix::libc::ECHO) != 0
    }

    struct LivePtyHarness {
        master: Box<dyn MasterPty + Send>,
        writer: Box<dyn Write + Send>,
        child: Box<dyn portable_pty::Child + Send + Sync>,
        rx: mpsc::Receiver<Vec<u8>>,
        parser: vt100::Parser,
    }

    impl LivePtyHarness {
        fn spawn(
            sock: &Path,
            cwd: &Path,
            cols: u16,
            rows: u16,
            extra_args: &[&str],
            extra_env: &[(&str, &str)],
        ) -> Self {
            let pty_system = native_pty_system();
            let pair = pty_system
                .openpty(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .expect("openpty");

            // The child never reads the real home; a test that seeds one passes its own `HOME`.
            let home = sock.parent().unwrap_or(cwd).join("home");
            std::fs::create_dir_all(&home).expect("create the child's home");
            let mut cmd = CommandBuilder::new(launched_program(&home));
            cmd.cwd(cwd);
            cmd.arg("--socket");
            cmd.arg(sock);
            for arg in extra_args {
                cmd.arg(arg);
            }
            cmd.env("TERM", "xterm-256color");
            cmd.env("YUNTA_GLYPHS", "unicode");
            cmd.env_remove("NO_COLOR");
            // Never inherit CI / YUNTA_NO_TUI from runner environments (GitHub Actions sets CI=true),
            // which would disable bare-command TUI auto-open before PTY interactions run.
            cmd.env_remove("CI");
            cmd.env_remove("GITHUB_ACTIONS");
            cmd.env_remove("YUNTA_NO_TUI");
            cmd.env("HOME", &home);
            for (k, v) in extra_env {
                cmd.env(k, v);
            }

            let child = pair.slave.spawn_command(cmd).expect("spawn yunta in pty");
            drop(pair.slave);

            let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
            let writer = pair.master.take_writer().expect("take pty writer");
            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });

            Self {
                master: pair.master,
                writer,
                child,
                rx,
                parser: vt100::Parser::new(
                    NonZeroU16::new(rows).unwrap(),
                    NonZeroU16::new(cols).unwrap(),
                    0,
                ),
            }
        }

        fn send(&mut self, bytes: &[u8]) {
            self.writer.write_all(bytes).expect("write to pty");
            self.writer.flush().expect("flush pty");
        }

        fn resize(&mut self, cols: u16, rows: u16) {
            self.master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .expect("resize pty");
            self.parser.screen_mut().set_size(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
            );
        }

        fn screen_text(&self) -> String {
            self.parser.screen().contents()
        }

        fn pump_once(&mut self, timeout: Duration) -> bool {
            match self.rx.recv_timeout(timeout) {
                Ok(chunk) => {
                    self.parser.process(&chunk);
                    while let Ok(more) = self.rx.try_recv() {
                        self.parser.process(&more);
                    }
                    true
                }
                Err(mpsc::RecvTimeoutError::Timeout) => false,
                Err(mpsc::RecvTimeoutError::Disconnected) => false,
            }
        }

        /// Drains all PTY output chunks until the stream stays quiet for `quiet`,
        /// guaranteeing we never assert against a half-transmitted frame split across reads.
        fn drain_quiet(&mut self, quiet: Duration) {
            while self.pump_once(quiet) {}
        }

        fn wait_for<F>(&mut self, desc: &str, mut pred: F)
        where
            F: FnMut(&vt100::Screen) -> bool,
        {
            let deadline = Instant::now() + Duration::from_secs(PTY_WAIT_SECS);
            loop {
                if pred(self.parser.screen()) {
                    return;
                }
                let now = Instant::now();
                assert!(
                    now < deadline,
                    "timed out waiting for PTY condition `{desc}`.\nCurrent screen ({}x{}):\n{}",
                    self.parser.screen().size().1,
                    self.parser.screen().size().0,
                    self.screen_text()
                );
                let step = Duration::from_millis(PTY_POLL_MS).min(deadline - now);
                let _ = self.pump_once(step);
            }
        }

        /// Where the keys are: the rows with the cursor, how much there is above and below, and what
        /// each key does. The rest of the screen also changes when the daemon says something.
        fn place(&self) -> Vec<(usize, String)> {
            let text = self.screen_text();
            let keys = text.lines().count().saturating_sub(1);
            text.lines()
                .enumerate()
                .filter(|(at, row)| {
                    let marks = ["▸", "more above", "more below"];
                    *at == keys || marks.iter().any(|mark| row.contains(mark))
                })
                .map(|(at, row)| (at, row.to_string()))
                .collect()
        }

        /// Presses `key` and waits for what it changes, so that what is read next is of after it. A
        /// change that is not its own would have it pressed again, and two Enters can sign.
        fn moves(&mut self, key: &[u8]) {
            let before = self.place();
            self.send(key);
            let deadline = Instant::now() + Duration::from_secs(MOVE_SECS);
            while self.place() == before && Instant::now() < deadline {
                self.pump_once(Duration::from_millis(PTY_POLL_MS));
            }
            self.drain_quiet(Duration::from_millis(PTY_POLL_MS));
        }

        /// Presses `key` until the cursor is on the row that says `words`.
        fn goes_to(&mut self, words: &str, key: &[u8]) {
            self.moves_until(words, key, |row| row.contains('▸') && row.contains(words));
        }

        /// Presses `key` until a row on the screen says `words`.
        fn reads(&mut self, words: &str, key: &[u8]) {
            self.moves_until(words, key, |row| row.contains(words));
        }

        fn moves_until(&mut self, sought: &str, key: &[u8], is_it: impl Fn(&str) -> bool) {
            for _ in 0..MOST_KEYS {
                if self.screen_text().lines().any(&is_it) {
                    return;
                }
                self.moves(key);
            }
            panic!("no key comes to {sought:?}:\n{}", self.screen_text());
        }

        /// Presses Tab until Enter would do what `does` says, and presses it.
        fn takes(&mut self, does: &str) {
            let sought = format!("Enter {does}");
            for _ in 0..MOST_KEYS {
                if self.screen_text().contains(&sought) {
                    self.send(b"\r");
                    return;
                }
                self.moves(b"\t");
            }
            panic!(
                "Tab comes to nothing where Enter is {does:?}:\n{}",
                self.screen_text()
            );
        }

        /// Presses Enter as an act of its own: a key between two of them tells them from one held
        /// down.
        fn presses_enter(&mut self) {
            self.send(b"\x1b[A");
            self.send(b"\r");
        }

        /// Signs what is being confirmed, once it is ready and was read to its end, saying that it
        /// goes without the places nobody opened.
        fn signs(&mut self, confirm: &str) {
            let ready = format!("Enter {confirm}");
            self.wait_for("a confirmation", |scr| scr.contents().contains("Confirm: "));
            loop {
                self.wait_for("that it can be signed", |scr| {
                    let txt = scr.contents();
                    txt.contains(&ready)
                        || txt.contains("Enter Read on")
                        || txt.contains("Enter Read again")
                        || txt.contains("Space Check")
                });
                // What is read again is not agreed to yet.
                if self.screen_text().contains("Space Check") {
                    self.moves(b" ");
                    continue;
                }
                if self.screen_text().contains(&ready) {
                    self.presses_enter();
                    return;
                }
                self.presses_enter();
                self.drain_quiet(Duration::from_millis(PTY_POLL_MS));
            }
        }

        /// Stops writing in the box, which keeps its text. The digits answer again after it.
        fn stops_writing(&mut self) {
            // Read apart from the next key, or the two are one key with Alt.
            self.send(b"\x1b");
            self.wait_for("the box is not written in", |scr| {
                !scr.contents().contains("Esc Back to reading")
            });
        }

        /// Presses Esc until the run is closed. The first ones close what is open in it.
        fn leaves_the_run(&mut self) {
            for _ in 0..MOST_KEYS {
                // `yunta / Runs / 000020` is a run, and every list has one name less.
                let screen = self.screen_text();
                let place = screen.lines().next().unwrap_or_default();
                if place.matches(" / ").count() < 2 {
                    return;
                }
                self.moves(b"\x1b");
            }
            panic!("Esc does not leave the run:\n{}", self.screen_text());
        }

        fn assert_cooked_termios_restored(&self) {
            let t = self
                .master
                .get_termios()
                .expect("inspect termios on PTY master fd after exit");
            let bits = t.local_flags.bits();
            assert!(
                (bits & nix::libc::ICANON) != 0 && (bits & nix::libc::ECHO) != 0,
                "termios ICANON|ECHO must be restored after exit; got {:?}",
                t.local_flags
            );
        }

        fn wait_for_exit(&mut self) -> portable_pty::ExitStatus {
            let deadline = Instant::now() + Duration::from_secs(PTY_WAIT_SECS);
            let mut status = None;
            loop {
                if status.is_none() {
                    status = self.child.try_wait().expect("check PTY child exit");
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    status.is_some() || !remaining.is_zero(),
                    "PTY teardown timed out after {PTY_WAIT_SECS}s for child {:?}. Last screen:\n{}",
                    self.child.process_id(),
                    self.screen_text()
                );
                // Drain the final screen restoration under the same deadline as the child. On a
                // busy machine the thread that reads can bring it after the child is gone, so a
                // quiet moment ends the wait only once the screen is back. A child that died and
                // left it as it was ends the wait at the deadline.
                let step = remaining.min(Duration::from_millis(PTY_POLL_MS));
                let all_read = match self.rx.recv_timeout(step) {
                    Ok(chunk) => {
                        self.parser.process(&chunk);
                        false
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        remaining.is_zero() || !self.parser.screen().alternate_screen()
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => true,
                };
                if all_read {
                    if let Some(status) = status {
                        return status;
                    }
                }
            }
        }

        fn wait_exit_ok(mut self) {
            let status = self.wait_for_exit();
            assert!(
                status.success(),
                "expected clean yunta exit 0, got {status:?}\nLast screen:\n{}",
                self.screen_text()
            );
            assert!(
                !self.parser.screen().alternate_screen(),
                "yunta must leave alternate screen on exit"
            );
            self.assert_cooked_termios_restored();
        }

        fn wait_exit_code(mut self, expected: u32) {
            let status = self.wait_for_exit();
            assert_eq!(
                status.exit_code(),
                expected,
                "expected yunta exit {expected}, got {status:?}\nLast screen:\n{}",
                self.screen_text()
            );
            assert!(
                !self.parser.screen().alternate_screen(),
                "yunta must leave alternate screen on exit {expected}"
            );
            self.assert_cooked_termios_restored();
        }
    }

    impl Drop for LivePtyHarness {
        fn drop(&mut self) {
            // Ensure zero orphan processes even on test assertion panic.
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    async fn setup_seeded_daemon(root: &Path) -> (LocalDaemon, Arc<Engine>, PathBuf, String) {
        let proj = root.join("proj");
        let person = root.join("person");
        let data = root.join("data");
        let sock = root.join("daemon.sock");
        std::fs::create_dir_all(proj.join(".yunta/workflows")).unwrap();
        std::fs::write(proj.join(".yunta/config.yaml"), CFG_YAML).unwrap();
        std::fs::write(proj.join(".yunta/workflows/gated.yaml"), GATED_WF).unwrap();
        std::fs::write(proj.join(".yunta/workflows/deploy.yaml"), DEPLOY_WF).unwrap();
        std::fs::write(proj.join("README.md"), "pty runtime gate\n").unwrap();

        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let forge = Arc::new(InMemoryForge::new());
        let engine = Arc::new(
            Engine::open(
                proj.clone(),
                person,
                data,
                forge,
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(root.join("home")),
            )
            .unwrap(),
        );
        engine.set_provider_factory(
            yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
        );
        let run = engine
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "gated".into(),
                    request: Some("修復 HTTP 504 リトライ上限".into()),
                    gates: Default::default(),
                    inputs: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: Default::default(),
                    limit: Default::default(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let _deploy_run = engine
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "deploy".into(),
                    request: Some("Release service canary".into()),
                    gates: Default::default(),
                    inputs: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: Default::default(),
                    limit: Default::default(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();

        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();
        (daemon, engine, proj, run.id.as_str().to_string())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_full_cockpit_at_60x24_80x24_and_120x35_with_cjk_palette_and_health() {
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, proj, _run_id) = setup_seeded_daemon(tmp.path()).await;
        let sock = daemon.socket_path().to_path_buf();

        for (cols, rows) in [(120_u16, 35_u16), (80_u16, 24_u16), (60_u16, 24_u16)] {
            let sock_c = sock.clone();
            let proj_c = proj.clone();
            tokio::task::spawn_blocking(move || {
                let mut pty = LivePtyHarness::spawn(&sock_c, &proj_c, cols, rows, &[], &[]);
                pty.wait_for("Inbox opens with a decision", |scr| {
                    let text = scr.contents();
                    text.contains("Inbox") && text.contains("gated") && text.contains("Needs you")
                });
                pty.send(b"1");
                pty.wait_for("Runs cockpit with both seeded runs", |scr| {
                    let txt = scr.contents();
                    scr.alternate_screen()
                        && txt.contains("Runs")
                        && txt.contains("gated")
                        && txt.contains("deploy")
                });

                // Move selection down to the earlier `gated` run (runs are listed newest-first)
                // and verify real CJK wide-glyph rendering in the vt100 grid (non-vacuous!).
                if cols >= 80 {
                    pty.send(b"j");
                    pty.wait_for("CJK wide glyphs (`修復`) in vt100 grid", |scr| {
                        scr.contents().contains("修復")
                    });
                    pty.send(b"k");
                }

                // Drive `/` fuzzy filter and prove the non-matching `deploy` row disappears,
                // then clearing the filter restores both `gated` and `deploy`.
                pty.send(b"/gated\r");
                pty.wait_for("fuzzy filter excludes non-matching deploy run", |scr| {
                    let txt = scr.contents();
                    txt.contains("gated") && !txt.contains("deploy")
                });
                pty.send(b"/\x15\r");
                pty.wait_for("cleared filter restores deploy run", |scr| {
                    let txt = scr.contents();
                    txt.contains("gated") && txt.contains("deploy")
                });

                // `s` opens New run on the first workflow and its route, and `/` finds another.
                pty.send(b"s");
                pty.wait_for("New run opens on deploy and its route", |scr| {
                    let txt = scr.contents();
                    txt.contains("New run in")
                        && txt.contains("deploy")
                        && txt.contains("stage")
                        && txt.contains("ship-gate")
                });
                pty.send(b"/gated");
                pty.wait_for("the workflow list finds gated", |scr| {
                    let txt = scr.contents();
                    txt.contains("Choose a workflow") && txt.contains("gated")
                });
                pty.send(b"\r");
                pty.wait_for("New run shows the route of gated", |scr| {
                    let txt = scr.contents();
                    txt.contains("plan-gate")
                        && !txt.contains("ship-gate")
                        && !txt.contains("Choose a workflow")
                });
                pty.send(b"\x1b");
                pty.wait_for("returned from New run", |scr| {
                    let txt = scr.contents();
                    txt.contains("Runs") && !txt.contains("New run in")
                });

                // `?` opens contextual keymap overlay, `Esc` dismisses.
                pty.send(b"?");
                pty.wait_for("keymap overlay", |scr| scr.contents().contains("Keymap"));
                pty.send(b"\x1b");
                pty.wait_for("keymap dismissed", |scr| !scr.contents().contains("Keymap"));

                // `:` opens fuzzy command palette, jump to Health (`health` + Enter).
                pty.send(b":");
                pty.wait_for("command palette", |scr| {
                    scr.contents().contains("Command Palette")
                });
                pty.send(b"health\r");
                pty.wait_for("Health screen with Braille sparklines", |scr| {
                    let txt = scr.contents();
                    txt.contains("Metrics")
                        && txt.chars().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c))
                });

                // `Enter` opens raw bucket inspector on Health.
                pty.send(b"\r");
                pty.wait_for("Health bucket inspection", |scr| {
                    scr.contents().contains("Inspect") && scr.contents().contains("gaps")
                });

                // Back to Runs (`1`) and clean quit (`q` at 120/80, `Ctrl+C` exit 130 at 60x24 verifying termios restore on BOTH exit paths).
                pty.send(b"1");
                pty.wait_for("back to Runs", |scr| scr.contents().contains("gated"));
                if cols == 60 {
                    pty.send(b"\x03");
                    pty.wait_exit_code(130);
                } else {
                    pty.send(b"q");
                    pty.wait_exit_ok();
                }
            })
            .await
            .unwrap();
        }

        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_an_answer_is_signed_only_by_somebody_who_read_it_all() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, proj, run_id) = setup_seeded_daemon(tmp.path()).await;
        let parsed_run = yunta_domain::id::RunId::parse(&run_id).unwrap();
        let initial_run = engine.get_run(&parsed_run).unwrap();
        let dec_id = initial_run.decisions[0].id.clone();

        // With so many notes to send, what is signed has more rows than a box of 60x24 shows.
        for (part, passage, text) in [
            (
                yunta_domain::document::Part::Plan,
                None,
                "Confirm error handling strategy across retries",
            ),
            (
                yunta_domain::document::Part::Risks,
                Some(yunta_domain::document::Passage { start: 1, end: 1 }),
                "Keep timeout budget explicit in risk mitigation",
            ),
            (
                yunta_domain::document::Part::LeftOut,
                Some(yunta_domain::document::Passage { start: 1, end: 1 }),
                "Ensure unrelated refactors remain excluded",
            ),
            (
                yunta_domain::document::Part::Step {
                    step: yunta_domain::id::TaskId::parse("implement-change").unwrap(),
                },
                None,
                "Verify task scope touches only target file",
            ),
        ] {
            engine
                .note_decision(
                    &yunta_protocol::methods::DecisionNoteParams {
                        run_id: parsed_run.clone(),
                        decision_id: dec_id.clone(),
                        part,
                        passage,
                        text: text.to_string(),
                    },
                    Actor::person("alice", Surface::Cli),
                )
                .unwrap();
        }

        let sock = daemon.socket_path().to_path_buf();
        let run_id_c = run_id.clone();
        let engine_c = Arc::clone(&engine);
        let run_c = parsed_run.clone();

        let editor = tmp.path().join("note-editor.sh");
        std::fs::write(
            &editor,
            r#"#!/bin/sh
set -eu
echo NOTE_EDITOR_READY
IFS= read -r TEXT
printf '%s' "$TEXT" >> "$1"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        tokio::task::spawn_blocking(move || {
            let mut pty = LivePtyHarness::spawn(
                &sock,
                &proj,
                120,
                35,
                &["decide", &run_id_c],
                &[("VISUAL", editor.to_str().unwrap())],
            );
            pty.wait_for("the run opens at its decision", |scr| {
                let txt = scr.contents();
                txt.contains("Needs you")
                    && txt.contains("Implement requested change cleanly.")
                    && txt.contains("Verify task scope touches only target file")
            });

            // A step opens beside the thread, and a line of its change is quoted in the box.
            pty.goes_to("Apply requested change", b"\t");
            pty.send(b"\r");
            pty.wait_for("the step beside the thread", |scr| {
                let txt = scr.contents();
                txt.contains("Update target file") && txt.contains("// updated")
            });
            pty.goes_to("// updated", b"j");
            pty.send(b"n");
            pty.wait_for("the line quoted in the box", |scr| {
                scr.contents().contains("Enter ") && scr.contents().contains("Ctrl+N New line")
            });
            pty.send(b"Live PTY \x05");
            pty.wait_for("foreground editor receives cooked stdin", |scr| {
                !scr.alternate_screen() && scr.contents().contains("NOTE_EDITOR_READY")
            });
            pty.send(b"line note\r");
            pty.wait_for(
                "the words are back in the box, for nobody else yet",
                |scr| {
                    let txt = scr.contents();
                    scr.alternate_screen()
                        && txt.contains("Live PTY line note")
                        && txt.contains("Keep note")
                },
            );
            pty.takes("Keep note");
            pty.wait_for("the note is kept on its line", |scr| {
                let txt = scr.contents();
                txt.contains("Live PTY line note") && !txt.contains("Keep note")
            });

            // `2` sends the plan back with the notes, and asks once more.
            pty.stops_writing();
            pty.send(b"2");
            pty.wait_for("what follows from it", |scr| {
                let txt = scr.contents();
                txt.contains("Confirm: Adjust") && txt.contains("Goes back to plan")
            });
            // The terminal shrinks while it waits to be signed, and what is below is not read. Once
            // the daemon said what follows, only the keys change it.
            pty.resize(60, 24);
            pty.wait_for("there is more to read on 60x24", |scr| {
                let txt = scr.contents();
                scr.size() == (NonZeroU16::new(24).unwrap(), NonZeroU16::new(60).unwrap())
                    && txt.contains("Enter Read on")
                    && !txt.contains("Reading what follows")
                    && !txt.contains("Arming")
            });
            let answered = || {
                let events = engine_c.events_for_run(&run_c).unwrap();
                let mut events = events.iter();
                events.any(|event| matches!(event.body, EventBody::DecisionResolved { .. }))
            };

            // Enter reads on, a page at a time, and signs nothing on its way.
            pty.moves(b" ");
            for _ in 0..MOST_KEYS {
                pty.wait_for("what Enter does", |scr| {
                    let txt = scr.contents();
                    txt.contains("Enter Read on") || txt.contains("Enter Adjust")
                });
                if pty.screen_text().contains("Enter Adjust") {
                    break;
                }
                assert!(
                    !answered(),
                    "it signed what nobody read:\n{}",
                    pty.screen_text()
                );
                pty.moves(b"\r");
            }
            assert!(
                pty.screen_text().contains("Enter Adjust"),
                "Enter does not reach its end:\n{}",
                pty.screen_text()
            );

            // Without the focus (CSI O) Enter may be meant for another window.
            pty.send(b"\x1b[O");
            pty.send(b"\r");
            pty.wait_for("why nothing was signed", |scr| {
                scr.contents().contains("may not have the focus")
            });
            assert!(!answered(), "{}", pty.screen_text());

            // With it (CSI I) the decision is read again and Enter signs.
            pty.send(b"\x1b[I");
            pty.wait_for("ready to sign", |scr| {
                let txt = scr.contents();
                txt.contains("Enter Adjust") && !txt.contains("Arming")
            });
            pty.presses_enter();
            pty.wait_for("the thread has the answer", |scr| {
                let txt = scr.contents();
                !txt.contains("Confirm: ") && txt.contains("Round 2. No step changed.")
            });

            pty.leaves_the_run();
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        // Confirm the live line-addressed note persisted AND the focused post-scroll Enter resolved the gate!
        let events = engine.events_for_run(&parsed_run).unwrap();
        let noted_count = events
            .iter()
            .filter(|e| matches!(e.body, yunta_domain::event::EventBody::DecisionNoted { .. }))
            .count();
        assert_eq!(noted_count, 5, "expected 4 seeded + 1 live PTY line note");
        assert!(
            events.iter().any(|e| matches!(
                &e.body,
                yunta_domain::event::EventBody::DecisionNoted {
                    part: yunta_domain::document::Part::Change { .. },
                    passage: Some(yunta_domain::document::Passage { start: 1, end: 1 }),
                    ..
                }
            )),
            "live PTY note must target line 1-1 of the task's change snippet"
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.body,
                yunta_domain::event::EventBody::DecisionResolved { decision, option, .. }
                    if decision == &dec_id && option.as_str() == "adjust"
            )),
            "focused post-scroll Enter must resolve the gate with `adjust`"
        );
        daemon.stop().await;
    }

    /// A layered switch follows the parent until pinned. Restoring the default removes the key
    /// from the file on a checked save.
    /// Reached by: `crates/tui/src/state/settings.rs`, `crates/tui/src/views/settings.rs`, `crates/domain/src/settings.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_settings_switch_pins_and_restores_the_default() {
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, proj, _) = setup_seeded_daemon(tmp.path()).await;
        let sock = daemon.socket_path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let path = proj.join(".yunta/config.yaml");
            let source = format!("{CFG_YAML}metrics: {{enabled: false}}\n");
            std::fs::write(&path, &source).unwrap();
            let mut pty = LivePtyHarness::spawn(&sock, &proj, 60, 24, &[], &[]);
            pty.wait_for("Inbox", |s| s.contents().contains("Inbox"));
            pty.send(b"S");
            pty.wait_for("project fields", |s| s.contents().contains("Base branch"));
            pty.send(b"/metrics.enabled\r");
            let shows = |text: &str, value: &str, check: &str| {
                text.lines().any(|line| {
                    line.contains("▸ Collect metrics")
                        && line.contains(value)
                        && line.contains(check)
                })
            };
            pty.wait_for("local metrics", |s| {
                shows(&s.contents(), "Off", "[ ] Use default")
            });
            for (key, value, check) in [
                (b'd', "On", "[x] Use default"),
                (b'd', "On", "[ ] Use default"),
                (b' ', "Off", "[ ] Use default"),
                (b'd', "On", "[x] Use default"),
            ] {
                pty.send(&[key]);
                pty.wait_for(value, |s| shows(&s.contents(), value, check));
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
            pty.send(b"w");
            pty.wait_for("checked save", |s| {
                let text = s.contents();
                shows(&text, "On", "[x] Use default")
                    && !text.contains("[modified]")
                    && !text.contains("[saving]")
            });
            let saved = std::fs::read_to_string(&path).unwrap();
            let layer = yunta_domain::settings::form(
                &saved,
                yunta_domain::config::ConfigScope::Project,
                &[],
                None,
            )
            .unwrap();
            assert!(
                layer.values.pointer("/metrics/enabled").is_none(),
                "{saved}"
            );
            pty.send(b"qq");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();
        daemon.stop().await;
    }

    /// The ordered list keeps the selected entry while it moves. Only a checked save writes it.
    /// Reached by: `crates/tui/src/state/settings.rs`, `crates/tui/src/state/settings/agent_profiles.rs`, `crates/tui/src/views/settings.rs`, `crates/tui/src/views/agent_profiles.rs`, `crates/server/src/dispatch.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_settings_reorders_fallbacks_and_saves_the_selected_layer() {
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, proj, _) = setup_seeded_daemon(tmp.path()).await;
        let sock = daemon.socket_path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let path = proj.join(".yunta/config.yaml");
            let source = format!(
                "{CFG_YAML}    fallback: [review, backup]\n  backup: {{provider: codex}}\n  review: {{provider: claude}}\n"
            );
            std::fs::write(&path, &source).unwrap();
            let mut pty = LivePtyHarness::spawn(&sock, &proj, 60, 24, &[], &[]);
            pty.wait_for("Inbox", |s| s.contents().contains("Inbox"));
            pty.send(b"S");
            pty.wait_for("project fields", |s| s.contents().contains("Base branch"));
            pty.send(b"/agent_profiles.builder\r");
            pty.wait_for("selected agent profile", |s| {
                s.contents().contains("agent_profiles.builder")
            });
            // Right goes from the agent profile's model to its fallbacks, and Enter opens them.
            pty.send(b"\x1b[C\r");
            pty.wait_for("ordered fallbacks", |s| s.contents().contains("1 review"));
            pty.send(b"\x1b[C");
            pty.wait_for("review moves down", |s| s.contents().contains("2 review"));
            pty.send(b"\r");
            pty.wait_for("unsaved draft", |s| s.contents().contains("[modified]"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
            pty.send(b"w");
            pty.wait_for("checked save", |s| {
                let text = s.contents();
                text.contains("agent_profiles.builder")
                    && !text.contains("[modified]")
                    && !text.contains("[saving]")
            });
            let saved = std::fs::read_to_string(&path).unwrap();
            let layer = yunta_domain::settings::form(
                &saved,
                yunta_domain::config::ConfigScope::Project,
                &[],
                None,
            )
            .unwrap();
            assert_eq!(
                layer.values["agent_profiles"]["builder"]["fallback"],
                serde_json::json!(["backup", "review"])
            );
            pty.send(b"qq");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();
        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_external_editor_roundtrip_shows_diagnostics_and_preserves_comments() {
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, proj, _run_id) = setup_seeded_daemon(tmp.path()).await;
        let sock = daemon.socket_path().to_path_buf();

        let counter = tmp.path().join("edit-count");
        let editor_script = tmp.path().join("mock-editor.sh");
        // Interactive $EDITOR fixture: reads a line from cooked stdin before saving a real `kind: agent`
        // + `kind: gate` workflow, proving raw mode & reader thread were genuinely released with zero stolen keys.
        std::fs::write(
            &editor_script,
            format!(
                r#"#!/bin/sh
set -eu
COUNTER="{}"
for arg in "$@"; do FILE="$arg"; done
if [ ! -f "$COUNTER" ]; then
  echo 1 > "$COUNTER"
  printf 'EDITOR_READY_1\n'
  IFS= read -r LINE
  test "$LINE" = "COOKED_PASS_1"
  sed 's/kind: gate/kind: gta/' "$FILE" > "$FILE.tmp"
  mv "$FILE.tmp" "$FILE"
else
  echo 2 > "$COUNTER"
  printf 'EDITOR_READY_2\n'
  IFS= read -r LINE
  test "$LINE" = "COOKED_PASS_2"
  printf '# preserved-yaml-comment\n' > "$FILE.tmp"
  sed 's/kind: gta/kind: gate/' "$FILE" >> "$FILE.tmp"
  mv "$FILE.tmp" "$FILE"
fi
"#,
                counter.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&editor_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let editor_str = editor_script.to_string_lossy().to_string();
        let proj_c = proj.clone();
        tokio::task::spawn_blocking(move || {
            let mut pty = LivePtyHarness::spawn(
                &sock,
                &proj_c,
                80,
                24,
                &[],
                &[("EDITOR", &editor_str), ("VISUAL", &editor_str)],
            );
            pty.wait_for("Runs cockpit ready", |scr| {
                scr.alternate_screen() && scr.contents().contains("gated")
            });

            // Open New run (`s`), find `gated` in its workflows (`/`), and open its YAML (Ctrl+O).
            pty.send(b"s");
            pty.wait_for("New run opened", |scr| {
                scr.contents().contains("New run in") && scr.contents().contains("deploy")
            });
            pty.send(b"/gated");
            pty.wait_for("the workflow list is on gated", |scr| {
                scr.contents().contains("Ctrl+O edit YAML") && scr.contents().contains("▸   gated")
            });
            pty.send(b"\x0f");
            pty.wait_for("first interactive $EDITOR received cooked TTY", |scr| {
                !scr.alternate_screen() && scr.contents().contains("EDITOR_READY_1")
            });
            pty.send(b"COOKED_PASS_1\r");
            pty.wait_for("invalid YAML span diagnostic after 1st editor run", |scr| {
                let txt = scr.contents();
                scr.alternate_screen()
                    && txt.contains("unknown-node-kind")
                    && txt.contains("Diagnostics")
            });

            // Press `e` again from EditorDiagnostics -> 2nd interactive editor run fixes YAML preserving comment.
            pty.send(b"e");
            pty.wait_for("second interactive $EDITOR received cooked TTY", |scr| {
                !scr.alternate_screen() && scr.contents().contains("EDITOR_READY_2")
            });
            pty.send(b"COOKED_PASS_2\r");
            pty.wait_for("CAS workflow.save succeeded after 2nd editor run", |scr| {
                scr.alternate_screen() && scr.contents().contains("Saved gated.yaml")
            });

            // The list is as it was left. Esc closes it, and another one leaves New run.
            pty.send(b"\x1b");
            pty.wait_for("the workflow list closed", |scr| {
                !scr.contents().contains("Choose a workflow")
            });
            pty.send(b"\x1b");
            pty.wait_for("returned from New run", |scr| {
                let txt = scr.contents();
                txt.contains("Runs") && !txt.contains("New run in")
            });
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        let on_disk = std::fs::read_to_string(proj.join(".yunta/workflows/gated.yaml")).unwrap();
        assert!(
            on_disk.contains("# preserved-yaml-comment"),
            "YAML comment must survive $EDITOR CAS save roundtrip verbatim:\n{on_disk}"
        );
        assert!(on_disk.contains("kind: gate"));
        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_ctrl_z_sigtstp_and_sigcont_restores_raw_mode_and_alt_screen() {
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, proj, _run_id) = setup_seeded_daemon(tmp.path()).await;
        let sock = daemon.socket_path().to_path_buf();

        tokio::task::spawn_blocking(move || {
            // Spawn a real interactive job-control POSIX shell (`sh -im`) inside the PTY so
            // `yunta` runs in a non-orphaned foreground process group (matching real shell `Ctrl+Z` / `fg`).
            let pty_system = native_pty_system();
            let pair = pty_system
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .expect("openpty");

            let home = sock.parent().unwrap_or(&proj).join("home");
            std::fs::create_dir_all(&home).expect("create the child's home");
            let bin = launched_program(&home);
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.arg("-im");
            cmd.cwd(&proj);
            cmd.env("HOME", &home);
            cmd.env("LC_ALL", "C");
            cmd.env("PS1", "YUNTA_SH> ");
            cmd.env("TERM", "xterm-256color");
            cmd.env("YUNTA_GLYPHS", "unicode");
            cmd.env_remove("NO_COLOR");
            cmd.env_remove("CI");
            cmd.env_remove("GITHUB_ACTIONS");
            cmd.env_remove("YUNTA_NO_TUI");
            let child = pair.slave.spawn_command(cmd).expect("spawn job-control sh");
            drop(pair.slave);

            let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
            let writer = pair.master.take_writer().expect("take pty writer");
            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });

            let mut pty = LivePtyHarness {
                master: pair.master,
                writer,
                child,
                rx,
                parser: vt100::Parser::new(
                    NonZeroU16::new(24).unwrap(),
                    NonZeroU16::new(80).unwrap(),
                    0,
                ),
            };

            pty.wait_for("shell prompt ready", |scr| {
                scr.contents().contains("YUNTA_SH>")
            });

            // Launch compiled `yunta` from the interactive shell with CI unset so TUI auto-opens on CI runners too.
            let launch = format!(
                "unset CI GITHUB_ACTIONS YUNTA_NO_TUI NO_COLOR; '{}' --socket '{}'\r",
                bin,
                sock.display()
            );
            pty.send(launch.as_bytes());
            pty.wait_for("Runs cockpit active in alt screen", |scr| {
                scr.alternate_screen() && scr.contents().contains("gated")
            });

            // Press Ctrl+Z (\x1a): yunta pauses reader, leaves alt screen, restores cooked termios,
            // and stops via synchronous `raise(SIGTSTP)` returning foreground control to the parent shell.
            // Wait explicitly for the shell's `Stopped` notice AND a fresh prompt AFTER it (not the
            // stale pre-launch prompt on the main screen).
            pty.send(b"\x1a");
            pty.wait_for("suspended back to parent shell prompt", |scr| {
                !scr.alternate_screen()
                    && scr
                        .contents()
                        .split_once("Stopped")
                        .is_some_and(|(_, after)| after.contains("YUNTA_SH>"))
            });

            // A shell can use its own line editor at the prompt. Only command execution
            // produces the marker because the input separates the format and argument.
            pty.send(b"printf 'SUSPENDED_%s\\n' SHELL_OK\r");
            pty.wait_for("parent shell executed a command while suspended", |scr| {
                scr.contents()
                    .split_once("SUSPENDED_SHELL_OK")
                    .is_some_and(|(_, after)| after.contains("YUNTA_SH>"))
            });

            // The main screen can show an earlier prompt before cooked mode returns.
            // Have the shell propagate the foreground job's status without a second write.
            pty.send(b"fg; exit \"$?\"\r");
            pty.wait_for("re-entered alternate screen after fg/SIGCONT", |scr| {
                scr.alternate_screen() && scr.contents().contains("gated")
            });

            assert!(!is_cooked_master_termios(&*pty.master));
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        daemon.stop().await;
    }

    #[test]
    fn pty_termios_check_negative_control_detects_raw_leak() {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        assert!(
            is_cooked_master_termios(&*pair.master),
            "fresh PTY must start in cooked mode (ICANON|ECHO)"
        );

        // Spawn a real session-leader child that switches the PTY slave into raw mode
        // and exits WITHOUT restoring cooked mode. Dropping `pair.slave` mirrors the
        // exact child-exit lifecycle where reopening the slave path false-passes on macOS.
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("stty raw -echo");
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .expect("spawn raw-leak negative-control child");
        drop(pair.slave);
        let status = child.wait().expect("wait raw-leak child");
        assert!(
            status.success(),
            "stty raw -echo child must succeed; got {status:?}"
        );

        assert!(
            !is_cooked_master_termios(&*pair.master),
            "master fd termios check must detect leaked raw mode after session-leader child exits"
        );
    }

    #[test]
    #[ignore = "spawned inside a real PTY by pty_panic_hook_restores_cooked_termios_and_exits_alt_screen"]
    #[allow(clippy::panic)]
    fn pty_panic_child_helper() {
        if std::env::var_os("YUNTA_PTY_PANIC_HELPER").is_none() {
            return;
        }
        let options = surco_tty::RawOptions::default()
            .alt_screen(true)
            .bracketed_paste(true)
            .focus_events(true);
        let raw = surco_tty::RawTerminal::enter(options).expect("enter raw terminal in PTY child");
        raw.write_frame(b"PANIC_RAW_READY")
            .expect("write ready marker");
        let mut trigger = [0u8; 1];
        std::io::stdin()
            .read_exact(&mut trigger)
            .expect("read parent trigger byte");
        // Leak the guard so `Drop` never runs (matching `panic = "abort"` release builds):
        // only the panic hook installed by `surco_tty::RawTerminal::enter` can restore the TTY.
        std::mem::forget(raw);
        panic!("simulated tui panic with Drop bypassed");
    }

    #[test]
    fn pty_panic_hook_restores_cooked_termios_and_exits_alt_screen() {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        let exe = std::env::current_exe().expect("locate tui_pty_gate test binary");
        let mut cmd = CommandBuilder::new(exe);
        cmd.arg("--exact");
        cmd.arg("unix_pty_gate::pty_panic_child_helper");
        cmd.arg("--ignored");
        cmd.arg("--nocapture");
        cmd.env("YUNTA_PTY_PANIC_HELPER", "1");
        cmd.env("TERM", "xterm-256color");

        let child = pair
            .slave
            .spawn_command(cmd)
            .expect("spawn panic helper in pty");
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
        let writer = pair.master.take_writer().expect("take pty writer");
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let mut pty = LivePtyHarness {
            master: pair.master,
            writer,
            child,
            rx,
            parser: vt100::Parser::new(
                NonZeroU16::new(24).unwrap(),
                NonZeroU16::new(80).unwrap(),
                0,
            ),
        };

        pty.wait_for("panic child entered raw mode and alt screen", |scr| {
            scr.alternate_screen() && scr.contents().contains("PANIC_RAW_READY")
        });
        assert!(
            !is_cooked_master_termios(&*pty.master),
            "panic helper must genuinely enter raw mode before panicking"
        );

        pty.send(b"!");
        let status = pty.wait_for_exit();
        assert!(
            !status.success(),
            "panic helper must exit non-zero after panic; got {status:?}"
        );
        assert!(
            !pty.parser.screen().alternate_screen(),
            "panic hook must leave alternate screen even when Drop does not run"
        );
        pty.assert_cooked_termios_restored();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_the_questions_of_an_agent_are_answered_in_the_thread() {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        let person = tmp.path().join("person");
        let data = tmp.path().join("data");
        let sock = tmp.path().join("daemon.sock");
        std::fs::create_dir_all(proj.join(".yunta/workflows")).unwrap();
        std::fs::write(proj.join(".yunta/config.yaml"), CFG_YAML).unwrap();
        std::fs::write(proj.join(".yunta/workflows/ask-plan.yaml"), QUESTIONS_WF).unwrap();
        std::fs::write(proj.join("README.md"), "questions gate\n").unwrap();

        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let forge = Arc::new(InMemoryForge::new());
        let engine = Arc::new(
            Engine::open(
                proj.clone(),
                person,
                data,
                forge,
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap(),
        );
        let trace = yunta_testkit::agent_double::TestProviderTrace::new();
        engine.set_provider_factory(yunta_testkit::agent_double::ProtocolTestProvider::factory(
            yunta_testkit::agent_double::ProtocolTestMode::AskQuestions,
            trace,
        ));
        let run = engine
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "ask-plan".into(),
                    request: Some("Clarify validation rules".into()),
                    gates: Default::default(),
                    inputs: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: Default::default(),
                    limit: Default::default(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let run_id = run.id.as_str().to_string();
        let parsed_run = run.id.clone();

        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();
        let sock_c = daemon.socket_path().to_path_buf();
        let run_id_c = run_id.clone();

        tokio::task::spawn_blocking(move || {
            let mut pty =
                LivePtyHarness::spawn(&sock_c, &proj, 120, 35, &["decide", &run_id_c], &[]);
            pty.wait_for("the questions stand in the thread", |scr| {
                let txt = scr.contents();
                txt.contains("Needs you") && txt.contains("Questions \u{2713} 2/3")
            });

            // An answer without what is required signs nothing, and says what is left.
            pty.send(b"1");
            pty.wait_for("what has to be answered first", |scr| {
                let txt = scr.contents();
                txt.contains("Answer 1 required question first") && !txt.contains("Enter Send")
            });

            // One that is written, and two that are chosen.
            pty.takes("To the question");
            pty.wait_for("the question that is left", |scr| {
                scr.contents().contains("Enter Write the answer")
            });
            pty.moves(b"\r");
            pty.send(b"Ready for canary\r");
            pty.wait_for("the written answer", |scr| {
                let txt = scr.contents();
                txt.contains("Ready for canary") && txt.contains("Questions \u{2713} 3/3")
            });
            // The agent assumed the other two, and the person takes another of one.
            pty.goes_to("▸( ) lenient", b"\t");
            pty.takes("Choose");
            pty.wait_for("a choice", |scr| {
                scr.contents().contains("( ) strict ▸(●) lenient")
            });

            pty.send(b"1");
            pty.signs("Send answers");
            // The plan that comes of them opens at its top, and leaves the answers above it.
            pty.wait_for("the plan that waits for a yes", |scr| {
                let txt = scr.contents();
                !txt.contains("Confirm: ") && txt.contains("Approve the plan?")
            });
            pty.reads("3 answers · you answered", PAGE_UP);

            pty.leaves_the_run();
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        let events = engine.events_for_run(&parsed_run).unwrap();
        let resolved = events.iter().find_map(|e| match &e.body {
            yunta_domain::event::EventBody::DecisionResolved { option, text, .. } => {
                Some((option.as_str(), text.clone()))
            }
            _ => None,
        });
        let (opt, text_digest) = resolved.expect("expected DecisionResolved event");
        assert_eq!(opt, "answer");
        let digest = text_digest.expect("structured answers payload digest");
        let payload = String::from_utf8(engine.blobs().get(&digest).unwrap()).unwrap();
        assert!(
            payload.contains("q-bool") && payload.contains("true"),
            "expected Bool answer persisted in resolved payload:\n{payload}"
        );
        assert!(
            payload.contains("q-choice") && payload.contains("lenient"),
            "expected Choice answer persisted in resolved payload:\n{payload}"
        );
        assert!(
            payload.contains("q-text") && payload.contains("Ready for canary"),
            "expected Text answer persisted in resolved payload:\n{payload}"
        );
        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_a_run_moves_and_talks_with_no_key_pressed() {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        let person = tmp.path().join("person");
        let data = tmp.path().join("data");
        let sock = tmp.path().join("daemon.sock");
        std::fs::create_dir_all(proj.join(".yunta/workflows")).unwrap();
        std::fs::write(proj.join(".yunta/config.yaml"), CFG_YAML).unwrap();
        std::fs::write(proj.join(".yunta/workflows/gated.yaml"), GATED_WF).unwrap();
        std::fs::write(proj.join("README.md"), "live push gate\n").unwrap();

        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let forge = Arc::new(InMemoryForge::new());
        let engine = Arc::new(
            Engine::open(
                proj.clone(),
                person,
                data,
                forge,
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap(),
        );
        let trace = yunta_testkit::agent_double::TestProviderTrace::new();
        let read = Arc::new(tokio::sync::Notify::new());
        engine.set_provider_factory(yunta_testkit::agent_double::ProtocolTestProvider::factory(
            yunta_testkit::agent_double::ProtocolTestMode::WaitThenTalk {
                read: Arc::clone(&read),
            },
            trace,
        ));
        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();

        // The run starts in a task of its own: its agent works until somebody interrupts it.
        let engine_start = Arc::clone(&engine);
        let run_task = tokio::spawn(async move {
            engine_start
                .start_run(
                    &RunRequest {
                        workspace: None,
                        work_item: None,
                        workflow: "gated".into(),
                        request: Some("Live push run".into()),
                        gates: Default::default(),
                        inputs: Default::default(),
                        ask_always: false,
                        base: None,
                        with_changes: false,
                        agent_profiles: Default::default(),
                        limit: WrittenLimit {
                            tokens: Some("1M".into()),
                            ..Default::default()
                        },
                        models: Vec::new(),
                        idempotency_key: None,
                        project: None,
                    },
                    Actor::person("alice", Surface::Cli),
                )
                .await
                .unwrap()
        });

        // Wait until the running session has been registered in the event log.
        let parsed_run = tokio::time::timeout(Duration::from_secs(10), async {
            let mut tick = tokio::time::interval(Duration::from_millis(25));
            loop {
                tick.tick().await;
                if let Ok(runs) = engine.list_runs() {
                    if let Some(r) = runs.first() {
                        if !r.sessions.is_empty() {
                            return r.id.clone();
                        }
                    }
                }
            }
        })
        .await
        .expect("run did not open active session");

        // Channel handshake so the async test triggers daemon mutations ONLY while the PTY
        // is already sitting idle on the run, with zero keypresses!
        let (stage1_tx, stage1_rx) = tokio::sync::oneshot::channel::<()>();
        let (stage2_tx, stage2_rx) = tokio::sync::oneshot::channel::<()>();
        let engine_mut = Arc::clone(&engine);
        let run_mut = parsed_run.clone();
        let driver = tokio::spawn(async move {
            stage1_rx.await.expect("the run is on display");
            // Its first agent works. A limit raised meanwhile moves the run and says so in it.
            engine_mut
                .grant_run(
                    &yunta_protocol::methods::RunGrantParams {
                        run_id: run_mut.clone(),
                        cap: yunta_domain::event::CapKind::Tokens,
                        amount: "10000".into(),
                        node: None,
                    },
                    Actor::person("alice", Surface::Cli),
                    yunta_domain::spend::Prices::Shown,
                )
                .unwrap();
            // Then its words interrupt the agent, whose second turn talks.
            stage2_rx.await.expect("the limit was read");
            let _ = engine_mut
                .steer_session(
                    &yunta_protocol::methods::SessionMessageParams {
                        run_id: run_mut.clone(),
                        session_id: None,
                        message: Some("Finish plan now".to_string()),
                        idempotency_key: None,
                    },
                    false,
                    Actor::person("alice", Surface::Cli),
                )
                .await;
            let _ = engine_mut
                .steer_session(
                    &yunta_protocol::methods::SessionMessageParams {
                        run_id: run_mut.clone(),
                        session_id: None,
                        message: None,
                        idempotency_key: None,
                    },
                    true,
                    Actor::person("alice", Surface::Cli),
                )
                .await;
        });

        let sock_c = daemon.socket_path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut pty = LivePtyHarness::spawn(&sock_c, &proj, 120, 35, &[], &[]);
            pty.wait_for("Runs cockpit showing live gated run", |scr| {
                let txt = scr.contents();
                scr.alternate_screen() && txt.contains("Runs") && txt.contains("gated")
            });
            pty.send(b"\r");
            pty.wait_for("the run with its agent at work", |scr| {
                let txt = scr.contents();
                txt.contains("Live push run") && txt.contains("Running")
            });
            let _ = stage1_tx.send(());
            pty.wait_for("the limit somebody raised", |scr| {
                (scr.contents()).contains("You granted the run 10K more tokens")
            });
            let _ = stage2_tx.send(());
            pty.wait_for("what the agent says", |scr| {
                scr.contents().contains("executing turn")
            });
            read.notify_one();
            pty.wait_for("the plan that waits for an answer", |scr| {
                scr.contents().contains("Approve the plan?")
            });

            pty.leaves_the_run();
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        driver.await.unwrap();
        let _ = run_task.await.unwrap();
        daemon.stop().await;
    }

    struct ColdDaemonCleanupGuard {
        socket: PathBuf,
        home: PathBuf,
    }

    impl Drop for ColdDaemonCleanupGuard {
        fn drop(&mut self) {
            let bin = env!("CARGO_BIN_EXE_yunta");
            let _ = std::process::Command::new(bin)
                .args(["--socket", &self.socket.to_string_lossy(), "daemon", "stop"])
                .env("HOME", &self.home)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if let Some(meta) = yunta_server::socket::DaemonLock::read_metadata(&self.socket) {
                if meta.pid != std::process::id()
                    && yunta_server::socket::DaemonLock::is_locked(&self.socket)
                {
                    let _ = std::process::Command::new("kill")
                        .args(["-TERM", &meta.pid.to_string()])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_installed_pack_cold_daemon_auto_launch_shows_pack_workflow() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg_cfg = tmp.path().join("xdg-config");
        let xdg_data = tmp.path().join("xdg-data");
        let proj = tmp.path().join("proj");
        let sock = tmp.path().join("cold-daemon.sock");
        let pack_dir = home.join(".yunta/packs/demo");
        std::fs::create_dir_all(pack_dir.join("workflows")).unwrap();
        yunta_testkit::host::stay_offline(&home);
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::create_dir_all(&xdg_cfg).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();

        std::fs::write(
            pack_dir.join("pack.yaml"),
            "name: demo\npublisher: demo\nversion: 0.1.0\ndescription: Cold-launch test pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/pack-check.yaml\n",
        )
        .unwrap();
        std::fs::write(pack_dir.join("workflows/pack-check.yaml"), PACK_CHECK_WF).unwrap();
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            format!("{CFG_YAML}commands:\n  check:\n    cmd: \"true\"\n"),
        )
        .unwrap();
        std::fs::write(proj.join("README.md"), "cold pack launch\n").unwrap();

        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let _cleanup = ColdDaemonCleanupGuard {
            socket: sock.clone(),
            home: home.clone(),
        };

        let home_s = home.to_string_lossy().to_string();
        let xdg_cfg_s = xdg_cfg.to_string_lossy().to_string();
        let xdg_data_s = xdg_data.to_string_lossy().to_string();
        tokio::task::spawn_blocking(move || {
            // NO pre-started LocalDaemon: compiled `yunta` must auto-spawn its local daemon cleanly.
            let mut pty = LivePtyHarness::spawn(
                &sock,
                &proj,
                120,
                35,
                &[],
                &[
                    ("HOME", &home_s),
                    ("XDG_CONFIG_HOME", &xdg_cfg_s),
                    ("XDG_DATA_HOME", &xdg_data_s),
                ],
            );
            pty.wait_for(
                "cold auto-launched daemon connected to Runs cockpit",
                |scr| {
                    let txt = scr.contents();
                    scr.alternate_screen() && txt.contains("Runs") && txt.contains("Connected")
                },
            );

            // Open New run (`s`) on the installed person-pack workflow and start it at once
            // (Ctrl+S) against the cold auto-started daemon: a start waits for no check.
            pty.send(b"s");
            pty.wait_for("installed pack workflow offered in New run", |scr| {
                let txt = scr.contents();
                txt.contains("New run in") && txt.contains("demo/pack-check")
            });
            pty.send(b"\x13");
            pty.wait_for(
                "installed pack workflow launched on cold-started daemon",
                |scr| {
                    let txt = scr.contents();
                    txt.contains("Side chat") && txt.contains("demo/pack-check")
                },
            );
            pty.wait_for("the pack run finishes in its window", |scr| {
                let txt = scr.contents();
                txt.contains("demo/pack-check") && txt.contains("Finished without changes")
            });

            // Leave the run, go to Runs (`1`), press `a` to show finished runs, and confirm
            // `demo/pack-check` appears.
            pty.leaves_the_run();
            pty.send(b"1");
            pty.wait_for("the list of runs", |scr| scr.contents().contains("Runs"));
            pty.send(b"a");
            pty.wait_for("finished pack run listed in Runs", |scr| {
                let txt = scr.contents();
                txt.contains("Runs") && txt.contains("demo/pack-check")
            });

            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();
    }

    const ONBOARD_AUTO_WF: &str = "\
version: 1
description: Auto-model onboarding workflow
defaults:
  role: builder
  on_failure:
    \"*\": ask
nodes:
  draft:
    kind: agent
    prompt: Draft a short implementation note.
    outputs: { tasks: tasks }
";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_uninitialized_repo_guided_init_and_auto_model_run() {
        const RESOLVED_MODEL: &str = "claude-sonnet-5-5";
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let person = home.join(".yunta");
        let data = person.join("data");
        let proj = tmp.path().join("proj");
        let sock = tmp.path().join("onboard.sock");
        let fake_bin = tmp.path().join("fake-bin");
        std::fs::create_dir_all(&person).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(proj.join(".yunta/workflows")).unwrap();
        std::fs::create_dir_all(&fake_bin).unwrap();

        let claude_stub = fake_bin.join("claude");
        std::fs::write(&claude_stub, "#!/bin/sh\necho stub\n").unwrap();
        std::fs::set_permissions(&claude_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Deliberately leave `.yunta/config.yaml` absent so TUI hits guided onboarding.
        std::fs::write(proj.join("README.md"), "pty guided init repo\n").unwrap();
        std::fs::write(
            proj.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(proj.join(".yunta/workflows/onboard.yaml"), ONBOARD_AUTO_WF).unwrap();

        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let forge = Arc::new(InMemoryForge::new());
        let engine = Arc::new(
            Engine::open(
                proj.clone(),
                person,
                data.clone(),
                forge,
                fixed_clock(),
                true,
                yunta_sandbox::host_paths::HostPaths {
                    path_var: format!("{}:/usr/bin:/bin", fake_bin.display()),
                    ..yunta_testkit::host::host_paths(tmp.path().join("home"))
                },
            )
            .unwrap(),
        );
        engine.set_provider_factory(
            yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_with_resolved_model_factory(
                RESOLVED_MODEL,
            ),
        );
        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock.clone(), dispatcher).await.unwrap();

        let home_s = home.to_string_lossy().to_string();
        let proj_c = proj.clone();
        tokio::task::spawn_blocking(move || {
            let mut pty = LivePtyHarness::spawn(&sock, &proj_c, 120, 35, &[], &[("HOME", &home_s)]);
            pty.wait_for("Runs cockpit connected", |scr| {
                let txt = scr.contents();
                scr.alternate_screen() && txt.contains("Runs") && txt.contains("Connected")
            });

            // New run (`s`) on a repository with no config says so and offers to set it up. A
            // start (Ctrl+S) goes to that way out.
            pty.send(b"s");
            pty.wait_for("New run offers to set the project up", |scr| {
                let txt = scr.contents();
                txt.contains("New run in") && txt.contains("[ Initialize project config ]")
            });
            pty.send(b"\x13");
            pty.wait_for("the refused start goes to the way out", |scr| {
                scr.contents().contains("Enter take it")
            });

            // Setting up is two steps: Enter shows the file it writes, and Enter writes it.
            pty.send(b"\r");
            pty.wait_for("the starter config is there to read", |scr| {
                let txt = scr.contents();
                txt.contains("Enter confirm") && txt.contains("provider: claude")
            });
            // A key between the two, or the second Enter reads as the first one held down.
            pty.send(b"\x1b[B");
            pty.send(b"\r");
            pty.wait_for("the project is set up and nothing stops the start", |scr| {
                let txt = scr.contents();
                txt.contains("Initialized project config")
                    && !txt.contains("[ Initialize project config ]")
            });

            pty.send(b"\x13");
            pty.wait_for("the run opens in its window and finishes there", |scr| {
                let txt = scr.contents();
                txt.contains("onboard") && txt.contains("Finished without changes")
            });

            pty.leaves_the_run();
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        let starter_yaml = std::fs::read_to_string(proj.join(".yunta/config.yaml"))
            .expect("guided init must write .yunta/config.yaml");
        assert!(
            starter_yaml.contains("provider: claude"),
            "starter config must detect stub claude provider:\n{starter_yaml}"
        );
        for forbidden in ["model:", "claude-", "gpt-", "gemini-"] {
            assert!(
                !starter_yaml.contains(forbidden),
                "starter config must contain zero hardcoded models (`{forbidden}`):\n{starter_yaml}"
            );
        }

        let runs = engine.list_runs().unwrap();
        assert_eq!(runs.len(), 1, "expected exactly 1 run launched from TUI");
        let events = engine.events_for_run(&runs[0].id).unwrap();
        assert!(
            events.iter().any(|e| matches!(
                &e.body,
                yunta_domain::event::EventBody::RunCreated {
                    spend_project: Some(sp),
                    ..
                } if !sp.is_empty()
            )),
            "RunCreated.spend_project must be populated"
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.body,
                yunta_domain::event::EventBody::SessionModelResolved { said, .. }
                    if said.model == RESOLVED_MODEL
            )),
            "EventLog must record concrete resolved model `{RESOLVED_MODEL}`"
        );
        let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        let starter_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM run_starters WHERE run_id = ?1 AND project_id != ''",
                [runs[0].id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(starter_count, 1, "durable project-scoped run_starters row");

        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_maintenance_mode_auto_promotes_migrations_and_recovers_live() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg_cfg = tmp.path().join("xdg-config");
        let xdg_data = tmp.path().join("xdg-data");
        let data_dir = home.join(".yunta/data");
        let db_path = data_dir.join("yunta.db");
        let proj = tmp.path().join("proj");
        let sock = tmp.path().join("maint-daemon.sock");
        std::fs::create_dir_all(&data_dir).unwrap();
        yunta_testkit::host::stay_offline(&home);
        std::fs::create_dir_all(&xdg_cfg).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::write(proj.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        std::fs::write(proj.join("README.md"), "pty maintenance recovery\n").unwrap();

        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        // Seed a post-7 SQLite DB with a dropped additive column so the compiled daemon
        // enters Maintenance Mode on boot and offers `store.sqlite.schema` repair.
        {
            let _store = yunta_store::backend::ControlStore::open_sqlite(&db_path).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("ALTER TABLE tokens DROP COLUMN local_person;")
                .unwrap();
        }

        let _cleanup = ColdDaemonCleanupGuard {
            socket: sock.clone(),
            home: home.clone(),
        };

        let home_s = home.to_string_lossy().to_string();
        let xdg_cfg_s = xdg_cfg.to_string_lossy().to_string();
        let xdg_data_s = xdg_data.to_string_lossy().to_string();
        tokio::task::spawn_blocking(move || {
            let mut pty = LivePtyHarness::spawn(
                &sock,
                &proj,
                120,
                35,
                &[],
                &[
                    ("HOME", &home_s),
                    ("XDG_CONFIG_HOME", &xdg_cfg_s),
                    ("XDG_DATA_HOME", &xdg_data_s),
                ],
            );

            // Auto-launched daemon enters Maintenance Mode -> TUI auto-promotes to Migrations!
            pty.wait_for(
                "auto-promoted Migrations screen in Maintenance Mode",
                |scr| {
                    let txt = scr.contents();
                    scr.alternate_screen()
                        && txt.contains("MAINTENANCE MODE")
                        && txt.contains("store.sqlite.schema")
                },
            );

            // Arm 2-step migration confirmation (`a`), scroll consequences if needed, confirm (`Enter`).
            pty.send(b"a");
            pty.wait_for("migration 2-step CONFIRM footer armed", |scr| {
                scr.contents().contains("CONFIRM")
            });
            for _ in 0..10 {
                if pty.screen_text().contains("Enter confirm apply") {
                    break;
                }
                pty.send(b"j");
                let _ = pty.pump_once(Duration::from_millis(30));
            }
            pty.wait_for("all migration consequences read", |scr| {
                scr.contents().contains("Enter confirm apply")
            });
            pty.send(b"\r");

            // Daemon swaps live from Maintenance -> Ready without restarting TUI!
            pty.wait_for("live Maintenance -> Ready recovery in TUI", |scr| {
                let txt = scr.contents();
                txt.contains("No pending migrations.") && !txt.contains("MAINTENANCE MODE")
            });

            // Navigate back to Runs (`1`) on the live recovered workspace and quit cleanly.
            pty.send(b"1");
            pty.wait_for("Runs cockpit healthy after live recovery", |scr| {
                let txt = scr.contents();
                txt.contains("Runs") && !txt.contains("MAINTENANCE MODE")
            });
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        // Confirm repaired schema contract, PRAGMA integrity_check, and 0600 backup file!
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        yunta_store::migrations::verify_sqlite_schema_contract(&conn).unwrap();

        let backup_entry = std::fs::read_dir(&data_dir)
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.starts_with("yunta.pre-migrate-") && name.ends_with(".db")
            })
            .expect("expected pre-migration VACUUM INTO backup in data_dir");
        let mode = std::fs::metadata(backup_entry.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "pre-migration backup must be mode 0600");
    }

    const REBIND_WF: &str = "\
version: 1
description: One agent step whose profile the person rebinds
defaults:
  role: builder
  on_failure:
    \"*\": ask
nodes:
  draft:
    kind: agent
    prompt: Draft the change.
    outputs:
      summary: text
";

    const CLAUDE_BUILDER: &str =
        "version: 1\nproject:\n  base: main\nagent_profiles:\n  builder:\n    provider: claude\n    model: opus\n";

    const CODEX_BUILDER: &str = "version: 1\nproject:\n  base: main\nagent_profiles:\n  builder:\n    provider: codex\n    model: gpt-5.4\n";

    const NO_BUILDER: &str =
        "version: 1\nproject:\n  base: main\nagent_profiles:\n  spare:\n    provider: claude\n    model: opus\n";

    /// The whole stumble on the real binary: a spent quota stops the run on a failure decision,
    /// which lists no `rebind` while there is nothing to apply. The person edits the project's
    /// configuration in another window and drops the agent profile by mistake: coming back reads the
    /// decision again, and the option says why nobody can take it. They fix the file and come
    /// back: the drift shows, `rebind` is chosen and confirmed, the run finishes on the new
    /// agent profile, and its thread keeps what the answer changed.
    ///
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/state/run.rs`, `crates/tui/src/state/run/opened.rs`, `crates/tui/src/views/run/writing_box.rs`, `crates/render/src/run_window/deciding.rs`, `crates/tui/src/runtime.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/drift.rs`, `crates/render/src/plan.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_rebind_after_a_spent_quota_reads_the_edit_on_focus_and_finishes_the_run() {
        use yunta_domain::event::{ActorKind, EventBody, RunStatus};
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let proj = root.join("proj");
        let home = root.join("home");
        let sock = root.join("daemon.sock");
        std::fs::create_dir_all(proj.join(".yunta/workflows")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(proj.join(".yunta/config.yaml"), CLAUDE_BUILDER).unwrap();
        std::fs::write(proj.join(".yunta/workflows/rebind.yaml"), REBIND_WF).unwrap();
        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }
        let fake_bin = root.join("fake-bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        for cli in ["claude", "codex"] {
            let path = fake_bin.join(cli);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let engine = Arc::new(
            Engine::open(
                proj.clone(),
                root.join("person"),
                root.join("data"),
                Arc::new(InMemoryForge::new()),
                fixed_clock(),
                true,
                yunta_sandbox::host_paths::HostPaths {
                    path_var: format!("{}:/usr/bin:/bin", fake_bin.display()),
                    ..yunta_testkit::host::host_paths(home)
                },
            )
            .unwrap(),
        );
        let trace = TestProviderTrace::new();
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::RefusedBy {
                provider: "claude".into(),
                cause: yunta_providers::port::SessionFailureCause::QuotaExhausted {
                    message: "account quota exhausted".into(),
                },
            },
            Arc::clone(&trace),
        ));
        let run = engine
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "rebind".into(),
                    request: Some("Draft it".into()),
                    gates: Default::default(),
                    inputs: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: Default::default(),
                    limit: Default::default(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        assert_eq!(
            run.status,
            RunStatus::Waiting,
            "a spent quota waits on a decision"
        );
        let run_id = run.id.clone();
        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock.clone(), dispatcher).await.unwrap();

        let engine_c = Arc::clone(&engine);
        let run_c = run_id.clone();
        tokio::task::spawn_blocking(move || {
            let mut pty =
                LivePtyHarness::spawn(&sock, &proj, 140, 40, &["decide", run_c.as_str()], &[]);
            pty.wait_for("the failure decision, with nothing to apply yet", |scr| {
                let txt = scr.contents();
                txt.contains("Claude Code ran out of quota")
                    && txt.contains("The draft step was using")
                    && txt.contains("Stop run")
                    && !txt.contains("Apply the new agent profile from here")
            });

            // A person edits the configuration in another window. Coming back reads the decision
            // again.
            let edits_and_comes_back = |pty: &mut LivePtyHarness, config: &str| {
                std::fs::write(proj.join(".yunta/config.yaml"), config).unwrap();
                pty.send(b"\x1b[O");
                pty.send(b"\x1b[I");
            };
            edits_and_comes_back(&mut pty, NO_BUILDER);
            pty.wait_for("why the new agent profile cannot be applied", |scr| {
                let txt = scr.contents();
                txt.contains("Apply the new agent profile from here")
                    && txt.contains("no longer defines agent profile")
            });
            edits_and_comes_back(&mut pty, CODEX_BUILDER);
            pty.wait_for("what the configuration changed", |scr| {
                let txt = scr.contents();
                txt.contains("Your .yunta/config.yaml changed since this run started:")
                    && txt.contains(
                        "agent_profiles.builder  Latest Opus on Claude Code -> GPT 5.4 on Codex",
                    )
                    && !txt.contains("no longer defines agent profile")
            });

            pty.send(b"2");
            pty.signs("Apply the new agent profile from here");
            pty.wait_for("the run finishes on the new agent profile", |_| {
                engine_c.get_run(&run_c).unwrap().status == RunStatus::Finished
            });
            pty.wait_for(
                "the window says who goes on with what, and who chose it",
                |scr| {
                    let txt = scr.contents();
                    txt.contains("builder goes on with GPT 5.4 · you chose it")
                },
            );

            pty.leaves_the_run();
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        assert_eq!(
            *trace.opened_providers.lock().unwrap(),
            ["claude", "codex"],
            "the retry launches the rebound agent profile"
        );
        let rebound_by = engine
            .events_for_run(&run_id)
            .unwrap()
            .iter()
            .find_map(|e| match &e.body {
                EventBody::AgentProfileRebound {
                    agent_profile,
                    config,
                    ..
                } => Some((agent_profile.clone(), config.clone(), e.actor.clone())),
                _ => None,
            })
            .expect("the log records the rebound agent profile");
        assert_eq!(rebound_by.0.as_str(), "builder");
        assert_eq!(rebound_by.1.provider.as_str(), "codex");
        assert_eq!(rebound_by.1.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(rebound_by.2.kind, ActorKind::Person);
        daemon.stop().await;
    }
}
