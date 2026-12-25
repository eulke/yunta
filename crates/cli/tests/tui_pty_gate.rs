//! Live POSIX PTY runtime verification gate (`portable-pty` + `vt100`) driving
//! the real compiled `yunta` binary against a real `LocalDaemon`.
//!
//! Proves:
//! 1. Full grid rendering at `120x35`, `80x24`, and `60x24` with CJK/wide glyphs,
//!    `/` filter, `?` help overlay, `:` `nucleo-matcher` palette, and `Health`
//!    Braille sparklines + `Enter` bucket inspection.
//! 2. Resize reflow (`120x35 -> 60x24`) mid-`CONFIRM` never implicitly submits.
//! 3. Foreground `$EDITOR` roundtrip (invalid YAML diagnostics -> reopen at error
//!    line -> comment-preserving CAS save on disk) with zero stolen keystrokes.
//! 4. Real POSIX `Ctrl+Z` (`SIGTSTP`) suspend and `SIGCONT` resume restoring
//!    raw mode, alternate screen, and keyboard responsiveness. The shell owns
//!    teardown after `fg` so no input races the terminal mode change.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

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
    use yunta_domain::event::{Actor, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::RunRequest;
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::socket::LocalDaemon;
    use yunta_store::traits::BlobStore;

    /// Maximum wait for a PTY screen transition before failing the test.
    const PTY_WAIT_SECS: u64 = 12;

    /// Read timeout slice when draining PTY output chunks via channel (zero `sleep` calls).
    const PTY_POLL_MS: u64 = 40;

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    const CFG_YAML: &str = "\
version: 1
project:
  base: main
runners:
  builder:
    provider: codex
    model: gpt-5.3-codex
";

    const GATED_WF: &str = "\
version: 1
description: Gated review workflow
defaults:
  runner: builder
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
  runner: builder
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
  runner: builder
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

            let bin = env!("CARGO_BIN_EXE_yunta");
            let mut cmd = CommandBuilder::new(bin);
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
            // The child never reads the real home; a test that seeds one passes its own `HOME`.
            let home = sock.parent().unwrap_or(cwd).join("home");
            std::fs::create_dir_all(&home).expect("create the child's home");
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
                    !remaining.is_zero(),
                    "PTY teardown timed out after {PTY_WAIT_SECS}s for child {:?}. Last screen:\n{}",
                    self.child.process_id(),
                    self.screen_text()
                );
                // Drain the final screen restoration under the same deadline as the child.
                let step = remaining.min(Duration::from_millis(PTY_POLL_MS));
                match self.rx.recv_timeout(step) {
                    Ok(chunk) => self.parser.process(&chunk),
                    Err(_) => {
                        if let Some(status) = status {
                            return status;
                        }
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
                    runners: Default::default(),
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
                    runners: Default::default(),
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
    async fn pty_plan_review_resize_reflow_preserves_open_gate() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, proj, run_id) = setup_seeded_daemon(tmp.path()).await;
        let parsed_run = yunta_domain::id::RunId::parse(&run_id).unwrap();
        let initial_run = engine.get_run(&parsed_run).unwrap();
        let dec_id = initial_run.decisions[0].id.clone();

        // Seed anchored + line-ranged notes so option consequences strictly exceed the
        // 3-row 60x24 CONFIRM footer and force real `Read remaining consequences` overflow.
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
                yunta_domain::document::Part::OutOfScope,
                Some(yunta_domain::document::Passage { start: 1, end: 1 }),
                "Ensure unrelated refactors remain excluded",
            ),
            (
                yunta_domain::document::Part::Task {
                    task: yunta_domain::id::TaskId::parse("implement-change").unwrap(),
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
                        delegated_actor: None,
                    },
                    Actor::person("alice", Surface::Cli),
                )
                .unwrap();
        }

        let sock = daemon.socket_path().to_path_buf();
        let run_id_c = run_id.clone();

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
            pty.wait_for("Plan Review Desk auto-opened", |scr| {
                scr.contents().contains("Plan review") && scr.contents().contains("plan-gate")
            });

            // Navigate to Task place, step cursor past Task(0) and Change header(1) onto line 1
            // (`1| // updated` of `README.md`), and leave a live line-addressed note (`jj` -> `n` -> Enter).
            pty.send(b"]");
            pty.wait_for("switched to task place", |scr| {
                let txt = scr.contents();
                txt.contains("Apply requested change") && txt.contains("File: README.md")
            });
            pty.send(b"jj");
            pty.send(b"nLive PTY \x05");
            pty.wait_for("foreground editor receives cooked stdin", |scr| {
                !scr.alternate_screen() && scr.contents().contains("NOTE_EDITOR_READY")
            });
            pty.send(b"line note\r");
            pty.wait_for("note stays private on the same line", |scr| {
                let txt = scr.contents();
                scr.alternate_screen()
                    && txt.contains("Live PTY line note")
                    && txt.contains("4 notes")
            });
            pty.send(b"\x1b");
            pty.wait_for("cancel retains the draft without sending", |scr| {
                let txt = scr.contents();
                !txt.contains("Live PTY line note") && txt.contains("4 notes")
            });
            pty.send(b"n\r");
            pty.wait_for("line-addressed note saved confirmation", |scr| {
                let txt = scr.contents();
                txt.contains("Live PTY line note") && txt.contains("5 notes")
            });

            // Arm option 2 (`adjust`, carrying all 5 notes to `plan`), clearing repeat guard via non-Enter key `2`.
            pty.send(b"2");
            pty.wait_for("armed CONFIRM footer", |scr| {
                scr.contents().contains("CONFIRM")
            });
            // Shrink PTY mid-CONFIRM 120x35 -> 60x24 and explicitly verify unread overflow warning!
            pty.resize(60, 24);
            pty.wait_for("unread consequence warning after resize reflow", |scr| {
                scr.size() == (NonZeroU16::new(24).unwrap(), NonZeroU16::new(60).unwrap())
                    && scr.contents().contains("Read remaining consequences")
            });

            // 1. Pressing Enter while unread after resize (is_repeat == false) MUST NOT commit!
            pty.send(b"\r");
            // Drain until PTY output goes quiet so a complete frame is rendered and any
            // accidental commit would have already cleared the Plan Review screen.
            pty.drain_quiet(Duration::from_millis(120));
            assert!(
                pty.screen_text().contains("Read remaining consequences"),
                "Enter must remain blocked while consequences are unread:\n{}",
                pty.screen_text()
            );

            // 2. Scroll down (`j`) until EVERY consequence line is read and green Enter hint appears!
            for _ in 0..20 {
                if pty.screen_text().contains("Enter confirm decision") {
                    break;
                }
                pty.send(b"j");
                let _ = pty.pump_once(Duration::from_millis(30));
            }
            pty.wait_for("all consequences read", |scr| {
                scr.contents().contains("Enter confirm decision")
            });

            // 3. Send CSI O (FocusLost), explicitly wait for `"Terminal unfocused"`, then press Enter -> MUST NOT commit!
            pty.send(b"\x1b[O");
            pty.wait_for("Terminal unfocused warning", |scr| {
                scr.contents().contains("Terminal unfocused")
            });
            pty.send(b"\r");
            pty.drain_quiet(Duration::from_millis(120));
            assert!(
                pty.screen_text().contains("Terminal unfocused"),
                "Enter must remain blocked while terminal is unfocused:\n{}",
                pty.screen_text()
            );

            // 4. Send CSI I (FocusGained) -> green Enter hint returns -> clear repeat guard (`k`, `j`) -> press Enter -> COMMITS!
            pty.send(b"\x1b[I");
            pty.wait_for("focused confirm ready after CSI I", |scr| {
                scr.contents().contains("Enter confirm decision")
            });
            // Toggle scroll up/down to guarantee `last_enter_at = None` (non-repeat Enter) while staying at bottom.
            pty.send(b"kj");
            pty.wait_for("bottom confirm ready", |scr| {
                scr.contents().contains("Enter confirm decision")
            });
            pty.send(b"\r");
            pty.wait_for(
                "confirmed decision recorded and returned to RunMap",
                |scr| {
                    let txt = scr.contents();
                    txt.contains("Decision recorded") || !txt.contains("Plan review")
                },
            );

            pty.send(b"q");
            pty.wait_for("returned to Runs", |scr| scr.contents().contains("Runs"));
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

    /// The ordered list keeps the selected entry while it moves. Only a checked save writes it.
    /// Reached by: `crates/tui/src/state/settings.rs`, `crates/tui/src/state/settings/runners.rs`, `crates/tui/src/views/settings.rs`, `crates/tui/src/views/runners.rs`, `crates/server/src/dispatch.rs`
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
            pty.send(b"/runners.builder\r");
            pty.wait_for("selected runner", |s| {
                s.contents().contains("runners.builder")
            });
            // Right goes from the runner's model to its fallbacks, and Enter opens them.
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
                text.contains("runners.builder")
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
                layer.values["runners"]["builder"]["fallback"],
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

            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.arg("-im");
            cmd.cwd(&proj);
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
            let bin = env!("CARGO_BIN_EXE_yunta");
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
    async fn pty_plan_review_structured_questions_block_then_commit() {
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
                    runners: Default::default(),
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
            pty.wait_for("Plan Review with questions place loaded", |scr| {
                let txt = scr.contents();
                txt.contains("Plan review") && txt.contains("questions (3)")
            });

            // 1. Pressing `1` before answering required Q3 (`Target release note`) must block inline
            //    (no CONFIRM) and auto-focus Q3.
            pty.send(b"1");
            pty.wait_for("required-question validation error blocks arming", |scr| {
                let txt = scr.contents();
                txt.contains("Answer required question")
                    && !txt.contains("CONFIRM")
                    && txt.contains("Press a or Space to type an answer.")
            });

            // 2. Answer Q3 (Text: `a` + text + Enter), step up to Q2 (Choice: `2` -> `1`),
            //    and step up to Q1 (Bool: `n` -> `y`).
            pty.send(b"aReady for canary\r");
            pty.wait_for("Text question answered", |scr| {
                scr.contents().contains("Ready for canary")
            });
            pty.send(b"k");
            pty.send(b"2");
            pty.wait_for("Choice question selected lenient", |scr| {
                scr.contents().contains("[answered: lenient]")
            });
            pty.send(b"1");
            pty.wait_for("Choice question answered strict", |scr| {
                scr.contents().contains("[answered: strict]")
            });
            pty.send(b"k");
            pty.send(b"n");
            pty.wait_for("Bool question toggled false", |scr| {
                scr.contents().contains("[answered: false]")
            });
            pty.send(b"y");
            pty.wait_for("Bool question answered true", |scr| {
                scr.contents().contains("[answered: true]")
            });

            // 3. Focus decision bar (`d`), arm `1` (`answer`), verify answered count in CONFIRM footer, commit!
            pty.send(b"d");
            pty.send(b"1");
            pty.wait_for("CONFIRM footer shows answered count", |scr| {
                let txt = scr.contents();
                txt.contains("CONFIRM") && txt.contains("Answered 3 of 3 questions.")
            });
            pty.send(b"\x1b[B");
            pty.wait_for("final answer visible before commit", |scr| {
                let txt = scr.contents();
                txt.contains("= Ready for canary") && !txt.contains("Read remaining consequences")
            });
            pty.send(b"\r");
            pty.wait_for("decision resolved and exited Plan Review", |scr| {
                let txt = scr.contents();
                txt.contains("Decision recorded") || !txt.contains("Plan review")
            });

            pty.send(b"q");
            pty.wait_for("returned to Runs", |scr| scr.contents().contains("Runs"));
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
            payload.contains("q-choice") && payload.contains("strict"),
            "expected Choice answer persisted in resolved payload:\n{payload}"
        );
        assert!(
            payload.contains("q-text") && payload.contains("Ready for canary"),
            "expected Text answer persisted in resolved payload:\n{payload}"
        );
        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pty_run_map_streams_live_push_and_voice_without_keypress() {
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
        engine.set_provider_factory(yunta_testkit::agent_double::ProtocolTestProvider::factory(
            yunta_testkit::agent_double::ProtocolTestMode::WaitForSteerOrInterrupt,
            trace,
        ));
        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();

        // Start the run in a background task because `WaitForSteerOrInterrupt` intentionally
        // holds turn 1 open while streaming live voice until steered/interrupted.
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
                        runners: Default::default(),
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
        // is already sitting idle on RunMap (and then Voice) with zero keypresses!
        let (stage1_tx, stage1_rx) = tokio::sync::oneshot::channel::<u64>();
        let (stage2_tx, stage2_rx) = tokio::sync::oneshot::channel::<()>();
        let engine_mut = Arc::clone(&engine);
        let run_mut = parsed_run.clone();
        let driver = tokio::spawn(async move {
            let initial_rev = stage1_rx.await.expect("stage 1 initial rev");
            // Mutation 1 (while PTY is idle on RunMap DAG): grant tokens -> increments run rev!
            let granted = engine_mut
                .grant_run(
                    &yunta_protocol::methods::RunGrantParams {
                        run_id: run_mut.clone(),
                        cap: yunta_domain::event::CapKind::Tokens,
                        amount: "10000".into(),
                        node: None,
                        delegated_actor: None,
                    },
                    Actor::person("alice", Surface::Cli),
                )
                .unwrap();
            assert!(
                granted.run.revision > initial_rev,
                "grant_run must advance revision beyond {initial_rev}"
            );
            // Wait until PTY switches to Voice tab, then steer + interrupt so turn 2 streams live voice!
            stage2_rx.await.expect("stage 2 voice tab ready");
            let _ = engine_mut
                .steer_session(
                    &yunta_protocol::methods::SessionMessageParams {
                        run_id: run_mut.clone(),
                        session_id: None,
                        message: Some("Finish plan now".to_string()),
                        delegated_actor: None,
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
                        delegated_actor: None,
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
            // An active session opens directly from Inbox. The map remains one key away.
            pty.send(b"\r");
            pty.wait_for("live session opened from Inbox", |scr| {
                scr.contents().contains("LiveSession")
            });
            pty.send(b"\x1b");
            pty.wait_for("back to Inbox", |scr| scr.contents().contains("Inbox"));
            pty.send(b"m");
            pty.wait_for("RunMap opened for active run", |scr| {
                let txt = scr.contents();
                txt.contains("RunMap") && txt.contains("rev ")
            });

            // Extract current `rev N` from the RunMap header before triggering daemon mutation.
            let initial_rev: u64 = pty
                .screen_text()
                .split("rev ")
                .nth(1)
                .and_then(|s| {
                    s.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                        .parse()
                        .ok()
                })
                .expect("parse initial rev from RunMap header");
            let expected_next_rev = initial_rev + 1;
            let _ = stage1_tx.send(initial_rev);

            // ZERO keypresses: wait for live `run:<id>` push notification to advance header `rev`.
            pty.wait_for("live RunMap push incremented rev without keypress", |scr| {
                let txt = scr.contents();
                (expected_next_rev..=expected_next_rev + 10)
                    .any(|r| txt.contains(&format!("rev {r}")))
            });

            // Switch to Voice tab (`2`) and trigger turn 2; ZERO keypresses while waiting for streamed voice!
            pty.send(b"2");
            pty.wait_for("Voice tab active", |scr| scr.contents().contains("Voice"));
            let _ = stage2_tx.send(());
            pty.wait_for("live voice chunk streamed without keypress", |scr| {
                scr.contents().contains("executing turn")
            });

            pty.send(b"\x1b");
            pty.wait_for("returned to Runs", |scr| scr.contents().contains("Runs"));
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        driver.await.unwrap();
        let _ = run_task.await.unwrap();
        daemon.stop().await;
    }

    /// Whether the run map's header names a run of `workflow` in `status`, with either separator
    /// the theme paints.
    fn run_map_header_says(screen: &str, workflow: &str, status: &str) -> bool {
        ["·", "|"]
            .iter()
            .any(|sep| screen.contains(&format!("{workflow} {sep} {status} {sep} rev ")))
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
                    txt.contains("RunMap") && txt.contains("demo/pack-check")
                },
            );
            pty.wait_for("the pack run finishes on its open run map", |scr| {
                let txt = scr.contents();
                txt.contains("RunMap") && run_map_header_says(&txt, "demo/pack-check", "finished")
            });

            // Return to Runs (`Esc`), press `a` to show finished runs, and confirm `demo/pack-check` appears.
            pty.send(b"\x1b");
            pty.wait_for("returned to Runs", |scr| scr.contents().contains("Runs"));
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
  runner: builder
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
            pty.wait_for("the run opens on its conversation, ready to write", |scr| {
                let txt = scr.contents();
                txt.contains("STEER") && txt.contains("[2] Voice") && txt.contains("onboard")
            });
            pty.wait_for("the auto-model run finishes where the person is", |scr| {
                run_map_header_says(&scr.contents(), "onboard", "finished")
            });

            pty.send(b"\x1b");
            pty.wait_for("Esc closes the message box", |scr| {
                scr.contents().contains("RunMap")
            });
            pty.send(b"\x1b");
            pty.wait_for("returned to Runs", |scr| scr.contents().contains("Runs"));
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
                yunta_domain::event::EventBody::SessionModelResolved { model, .. }
                    | yunta_domain::event::EventBody::SessionOpened { model, .. }
                    if model == RESOLVED_MODEL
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
description: One agent node whose runner the person rebinds
defaults:
  runner: builder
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
        "version: 1\nproject:\n  base: main\nrunners:\n  builder:\n    provider: claude\n    model: opus\n";

    const CODEX_BUILDER: &str = "version: 1\nproject:\n  base: main\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.4\n";

    const NO_BUILDER: &str =
        "version: 1\nproject:\n  base: main\nrunners:\n  spare:\n    provider: claude\n    model: opus\n";

    /// The whole stumble on the real binary: a spent quota stops the run on a failure decision
    /// whose `rebind` is withheld. The person edits the project's configuration in another window
    /// and drops the runner by mistake: asking for `rebind` reads the decision again and says why
    /// as the file stands, which the screen did not hold. They fix the file and come back:
    /// regaining focus reads the decision again, the drift shows, `rebind` is chosen and
    /// confirmed, the run screen says what it applied, and the run finishes on the new runner.
    ///
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/plan_review_state.rs`, `crates/tui/src/views/plan_review.rs`, `crates/tui/src/views/run_map.rs`, `crates/tui/src/runtime.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/drift.rs`, `crates/render/src/plan.rs`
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
                    runners: Default::default(),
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
            pty.wait_for("the failure decision with rebind withheld", |scr| {
                let txt = scr.contents();
                txt.contains("Claude Code ran out of quota")
                    && txt.contains("The draft step was using")
                    && txt.contains("1. retry")
                    && txt.contains("2. apply the new runner from here [unavailable")
            });

            // Asked for while withheld, after an edit that dropped the runner: the screen holds
            // the reason of the file as it was, so only the decision read again can give this one.
            // Waiting for it also puts that read behind the edit that follows.
            std::fs::write(proj.join(".yunta/config.yaml"), NO_BUILDER).unwrap();
            pty.send(b"2");
            pty.wait_for("why rebind is withheld as the file stands", |scr| {
                scr.contents().contains("no longer defines runner")
            });

            // Fixed in another window; coming back reads the decision again.
            std::fs::write(proj.join(".yunta/config.yaml"), CODEX_BUILDER).unwrap();
            pty.send(b"\x1b[O");
            pty.send(b"\x1b[I");
            pty.wait_for("the drift read again on focus", |scr| {
                let txt = scr.contents();
                txt.contains("Your .yunta/config.yaml changed since this run started:")
                    && txt
                        .contains("runners.builder  Latest Opus on Claude Code -> GPT 5.4 on Codex")
                    && txt.contains("1. retry as it was")
                    && !txt.contains("[unavailable")
            });

            pty.send(b"2");
            pty.wait_for("rebind armed under its label", |scr| {
                scr.contents()
                    .contains("Confirm [2] apply the new runner from here")
            });
            for _ in 0..20 {
                if pty.screen_text().contains("Enter confirm decision") {
                    break;
                }
                pty.send(b"j");
                let _ = pty.pump_once(Duration::from_millis(PTY_POLL_MS));
            }
            pty.wait_for("every consequence read", |scr| {
                scr.contents().contains("Enter confirm decision")
            });
            pty.send(b"\r");
            pty.wait_for("the run screen says what rebind applied", |scr| {
                scr.contents().contains(
                    "applied runners.builder  Latest Opus on Claude Code -> GPT 5.4 on Codex",
                )
            });
            pty.wait_for("the run finishes on the new runner", |_| {
                engine_c.get_run(&run_c).unwrap().status == RunStatus::Finished
            });

            pty.send(b"q");
            pty.wait_for("returned to Runs", |scr| scr.contents().contains("Runs"));
            pty.send(b"q");
            pty.wait_exit_ok();
        })
        .await
        .unwrap();

        assert_eq!(
            *trace.opened_providers.lock().unwrap(),
            ["claude", "codex"],
            "the retry launches the rebound runner"
        );
        let rebound_by = engine
            .events_for_run(&run_id)
            .unwrap()
            .iter()
            .find_map(|e| match &e.body {
                EventBody::RunnerRebound { runner, config, .. } => {
                    Some((runner.clone(), config.clone(), e.actor.clone()))
                }
                _ => None,
            })
            .expect("the log records the rebound runner");
        assert_eq!(rebound_by.0.as_str(), "builder");
        assert_eq!(rebound_by.1.provider.as_str(), "codex");
        assert_eq!(rebound_by.1.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(rebound_by.2.kind, ActorKind::Person);
        daemon.stop().await;
    }
}
