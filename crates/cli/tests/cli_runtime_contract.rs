//! Real compiled-binary CLI runtime contract tests over pipes, redirects, and
//! POSIX PTYs against a live `LocalDaemon`.
//!
//! Verifies:
//! 1. All four output modes (`--json`, `--tsv`/Plain, Live `--follow`, TTY ANSI)
//!    and capability negotiation (`NO_COLOR`, `YUNTA_GLYPHS=ascii`).
//! 2. Exact exit codes (`0`, `1`, `2`, `3` waiting gate, `130` `SIGINT`).
//! 3. Atomic `--note` batch validation (zero mutations before all anchors pass).
//! 4. `prune --dry-run | --apply` conflict/non-interactive guards and structured
//!    `RunsPruned` outward event emission.
//! 5. `graph` workflow/run mismatch exit `2` + live state parity across TTY/JSON/Mermaid.
//! 6. `check` actionable source-span caret diagnostics (`line`, `column`, `^^^`).
//! 7. Clean `SIGPIPE` / broken-pipe termination with zero panic output.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[cfg(unix)]
mod unix_cli_runtime_contract {
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use serde_json::{json, Value};
    use tempfile::TempDir;
    use yunta_domain::event::{Actor, Surface};
    use yunta_domain::id::{RunId, Timestamp};
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::RunRequest;
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::socket::LocalDaemon;

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    const GATED_WF: &str = "\
version: 1
description: Gated workflow for CLI contract
defaults:
  on_failure:
    \"*\": ask
nodes:
  plan-gate:
    kind: gate
    ask: always
    options:
      - id: approve
        label: Approve
      - id: adjust
        label: Adjust
";

    const OTHER_WF: &str = "\
version: 1
description: Separate command workflow
defaults:
  on_failure:
    \"*\": ask
nodes:
  step:
    kind: command
    script: \"true\"
";

    async fn setup_daemon(root: &Path) -> (LocalDaemon, Arc<Engine>, PathBuf) {
        setup_daemon_with_config(root, "version: 1\nproject:\n  base: main\n").await
    }

    async fn setup_daemon_with_config(
        root: &Path,
        config: &str,
    ) -> (LocalDaemon, Arc<Engine>, PathBuf) {
        let proj = root.join("proj");
        let person = root.join("person");
        let data = root.join("data");
        let sock = root.join("daemon.sock");
        std::fs::create_dir_all(proj.join(".yunta/workflows")).unwrap();
        std::fs::write(proj.join(".yunta/config.yaml"), config).unwrap();
        let stop_flag = root.join("stop-slow");
        let slow_wf = format!(
            "version: 1\ndescription: Deterministic command workflow for SIGINT test\ndefaults:\n  on_failure:\n    \"*\": ask\nnodes:\n  wait-step:\n    kind: command\n    script: \"while [ ! -f '{}' ]; do sleep 0.1; done\"\n",
            stop_flag.display()
        );
        std::fs::write(proj.join(".yunta/workflows/gated.yaml"), GATED_WF).unwrap();
        std::fs::write(proj.join(".yunta/workflows/other.yaml"), OTHER_WF).unwrap();
        std::fs::write(proj.join(".yunta/workflows/slow.yaml"), slow_wf).unwrap();
        std::fs::write(proj.join("README.md"), "cli runtime contract\n").unwrap();

        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = Command::new("git")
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
        let fake_claude = fake_bin.join("claude");
        std::fs::write(&fake_claude, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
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
                yunta_sandbox::host_paths::HostPaths {
                    path_var: format!("{}:/usr/bin:/bin", fake_bin.display()),
                    ..yunta_testkit::host::host_paths(root.join("home"))
                },
            )
            .unwrap(),
        );
        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();
        (daemon, engine, proj)
    }

    fn run_bin(
        sock: &Path,
        cwd: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yunta"));
        cmd.current_dir(cwd)
            .env("HOME", sock.with_file_name("home"))
            .arg("--socket")
            .arg(sock)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn compiled yunta")
    }

    async fn run_bin_async(
        sock: &Path,
        cwd: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> std::process::Output {
        let (sock, cwd) = (sock.to_path_buf(), cwd.to_path_buf());
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        let envs: Vec<(String, String)> = envs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        tokio::task::spawn_blocking(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let envs: Vec<(&str, &str)> =
                envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            run_bin(&sock, &cwd, &args, &envs)
        })
        .await
        .unwrap()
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

    const CODEX_BUILDER: &str = "version: 1\nproject:\n  base: main\nagent_profiles:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n";

    /// An agent profile whose account refuses every session, for a spent quota or a refused credential,
    /// with no fallback left: a failure decision opens and the run waits. Rebind refuses an
    /// unchanged configuration and a definition the organization forbids, each with its words,
    /// and leaves the decision open. Once the project's configuration gives the agent profile another
    /// provider, the decision shows the change, `yunta decide <run> rebind` applies it, the run
    /// finishes on the new agent profile, its log holds the person's `agent_profile_rebound`, and a replay of
    /// that log gives the engine's state with the configuration file changed again.
    ///
    /// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/drift.rs`, `crates/domain/src/fold.rs`, `crates/domain/src/resolution.rs`, `crates/domain/src/scheduler.rs`, `crates/server/src/dispatch.rs`, `crates/render/src/plan.rs`, `crates/render/src/method_views/core.rs`, `crates/cli/src/commands/runs.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rebind_applies_the_configured_agent_profile_after_an_account_refusal() {
        use yunta_domain::config::KnownCli;
        use yunta_domain::event::{ActorKind, EventBody, RunStatus, SessionFailureCause};
        use yunta_domain::fold::{fold, RunState};
        use yunta_domain::policy::OrgPolicy;
        use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};
        use yunta_providers::port::SessionFailureCause as AccountRefusal;
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };

        let refusals = [
            (
                AccountRefusal::QuotaExhausted {
                    message: "account quota exhausted".into(),
                },
                SessionFailureCause::QuotaExhausted,
            ),
            (
                AccountRefusal::RefusedAuthentication {
                    message: "credential refused".into(),
                },
                SessionFailureCause::RefusedAuthentication,
            ),
        ];
        for (refusal, cause) in refusals {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            let home_str = home.to_str().unwrap().to_string();
            let envs = [("HOME", home_str.as_str()), ("NO_COLOR", "1")];
            let (daemon, engine, proj) = setup_daemon_with_config(tmp.path(), CLAUDE_BUILDER).await;
            let sock = daemon.socket_path().to_path_buf();
            let fake_codex = tmp.path().join("fake-bin/codex");
            std::fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").unwrap();
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let trace = TestProviderTrace::new();
            engine.set_provider_factory(ProtocolTestProvider::factory(
                ProtocolTestMode::RefusedBy {
                    provider: "claude".into(),
                    cause: refusal,
                },
                Arc::clone(&trace),
            ));
            engine
                .workflows()
                .save(
                    "rebind",
                    &WorkflowPlace::Project,
                    REBIND_WF,
                    &ExpectedRevision::Absent,
                )
                .unwrap();

            let started = run_bin_async(
                &sock,
                &proj,
                &["--json", "run", "rebind", "Draft it"],
                &envs,
            )
            .await;
            assert_eq!(
                started.status.code(),
                Some(3),
                "a refused account with no fallback waits on a decision; stderr={}",
                String::from_utf8_lossy(&started.stderr)
            );
            let started: Value = serde_json::from_slice(&started.stdout).unwrap();
            let run = started["id"].as_str().unwrap().to_string();
            let run_id = RunId::parse(&run).unwrap();
            let events = engine.events_for_run(&run_id).unwrap();
            assert!(!events
                .iter()
                .any(|e| matches!(e.body, EventBody::RunStopped { .. })));
            assert!(events.iter().any(|e| matches!(
                &e.body,
                EventBody::NodeFailed {
                    failure: yunta_domain::event::Failure::Session { cause: failed },
                    ..
                } if *failed == cause
            )));

            let next_run = RunRequest {
                workflow: "rebind".into(),
                request: Some("Draft again".into()),
                ..Default::default()
            };
            let plan = engine.preflight(&next_run).unwrap().execution;
            let claude = plan
                .providers
                .iter()
                .find(|it| it.id.as_str() == "claude")
                .unwrap();
            assert_eq!(
                claude.out_of_quota_at.is_some(),
                cause == SessionFailureCause::QuotaExhausted,
                "the next run knows which account ran out of quota"
            );

            let refusal = |out: std::process::Output| -> String {
                assert_ne!(out.status.code(), Some(0));
                let err: Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|_| {
                    panic!("a JSON refusal: {}", String::from_utf8_lossy(&out.stderr))
                });
                err["problem"].as_str().unwrap_or_default().to_string()
            };
            let unchanged = refusal(
                run_bin_async(&sock, &proj, &["--json", "decide", &run, "rebind"], &envs).await,
            );
            assert_eq!(
                unchanged,
                yunta_domain::drift::NoAgentProfileChange::Unchanged.to_string(),
                "an unchanged configuration is refused with what to change"
            );

            std::fs::write(proj.join(".yunta/config.yaml"), CODEX_BUILDER).unwrap();
            let policy = OrgPolicy {
                providers_allow: vec!["claude".into()],
                ..OrgPolicy::default()
            };
            let (_, policy_words) = policy
                .check_provider_and_model("codex", Some(KnownCli::Codex), Some("gpt-5.3-codex"))
                .unwrap_err();
            engine.set_active_policy(Some(policy));
            let plan = engine.preflight(&next_run).unwrap().execution;
            let builder = plan
                .agent_profiles
                .iter()
                .find(|r| r.name.as_str() == "builder")
                .unwrap();
            let blocked = builder.cannot_launch_in(&plan.steps[0]).unwrap();
            assert_eq!(blocked.message, policy_words);
            assert!(blocked.code.starts_with("policy"), "{blocked:?}");
            let codex = plan
                .providers
                .iter()
                .find(|it| it.id.as_str() == "codex")
                .unwrap();
            assert!(codex.out_of_quota_at.is_none());
            let forbidden = refusal(
                run_bin_async(&sock, &proj, &["--json", "decide", &run, "rebind"], &envs).await,
            );
            engine.set_active_policy(None);
            assert!(
                forbidden.contains(&policy_words),
                "a definition the organization forbids is refused in the policy's words: {forbidden}"
            );
            let events = engine.events_for_run(&run_id).unwrap();
            assert!(
                !events.iter().any(|e| matches!(
                    e.body,
                    EventBody::DecisionResolved { .. } | EventBody::AgentProfileRebound { .. }
                )),
                "a refused rebind leaves the decision open"
            );

            let shown = run_bin_async(&sock, &proj, &["decide", &run], &envs).await;
            assert_eq!(shown.status.code(), Some(0));
            let shown = String::from_utf8_lossy(&shown.stdout);
            for line in [
                "Your .yunta/config.yaml changed since this run started:",
                "agent_profiles.builder  Latest Opus on Claude Code -> GPT 5.3 Codex",
                "1. Retry as it was (retry)",
                "2. Apply the new agent profile from here (rebind)",
                "3. Stop run (stop)",
            ] {
                assert!(shown.contains(line), "missing {line:?} in:\n{shown}");
            }

            let rebound = run_bin_async(&sock, &proj, &["decide", &run, "rebind"], &envs).await;
            assert_eq!(
                rebound.status.code(),
                Some(0),
                "stderr={}",
                String::from_utf8_lossy(&rebound.stderr)
            );
            let rebound = String::from_utf8_lossy(&rebound.stdout);
            assert!(
                rebound.contains(
                    "Applied agent_profiles.builder  Latest Opus on Claude Code -> GPT 5.3 Codex"
                ),
                "the answer names what it applied: {rebound}"
            );

            assert_eq!(engine.get_run(&run_id).unwrap().status, RunStatus::Finished);
            assert_eq!(
                *trace.opened_providers.lock().unwrap(),
                ["claude", "codex"],
                "the retry launches the rebound agent profile"
            );
            let events = engine.events_for_run(&run_id).unwrap();
            let rebound_by = events
                .iter()
                .find_map(|e| match &e.body {
                    EventBody::AgentProfileRebound {
                        agent_profile,
                        config,
                        versions,
                        ..
                    } => Some((agent_profile, config, versions, &e.actor)),
                    _ => None,
                })
                .expect("the log records the rebound agent profile");
            let (agent_profile, config, versions, actor) = rebound_by;
            assert_eq!(agent_profile.as_str(), "builder");
            assert_eq!(config.provider.as_str(), "codex");
            assert_eq!(config.model.as_deref(), Some("gpt-5.3-codex"));
            let own = versions[agent_profile].own.as_ref();
            let model = own.expect("the version it stands for");
            assert_eq!(
                (&*model.id, &*model.name),
                ("gpt-5.3-codex", "GPT 5.3 Codex")
            );
            assert_eq!(actor.kind, ActorKind::Person);
            assert_eq!(actor.id, "alice");

            std::fs::write(proj.join(".yunta/config.yaml"), CLAUDE_BUILDER).unwrap();
            let replayed = events.iter().fold(RunState::default(), fold);
            assert_eq!(replayed, engine.fold_run_state(&run_id).unwrap());
            assert_eq!(
                replayed
                    .config
                    .agent_profiles
                    .get(&yunta_domain::id::AgentName::parse("builder").unwrap()),
                Some(config),
                "the replay takes the agent profile from the log, not the file"
            );

            daemon.stop().await;
        }
    }

    /// `yunta run` retried under the idempotency key of a run that holds the only place of
    /// `limits.parallel_runs` prints that run and exits as a started run does: `run.start` says
    /// whether a run starts, and returns the run its key started before any check. A start under
    /// another key is refused by the launch report, with the report's exit code.
    ///
    /// Reached by: `crates/cli/src/commands/runs.rs`, `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retried_run_gets_back_the_run_its_key_started_while_it_fills_the_last_place() {
        use yunta_domain::event::{DecisionResolutionHow, Event, EventBody, RunStatus};
        use yunta_domain::id::OptionId;
        use yunta_store::traits::EventStore as _;

        let tmp = TempDir::new().unwrap();
        let (daemon, engine, proj) = setup_daemon_with_config(
            tmp.path(),
            "version: 1\nproject:\n  base: main\nlimits:\n  parallel_runs: 1\n",
        )
        .await;
        let sock = daemon.socket_path().to_path_buf();
        let start = |key: &'static str| {
            let (sock, proj) = (sock.clone(), proj.clone());
            async move {
                run_bin_async(
                    &sock,
                    &proj,
                    &[
                        "--json",
                        "run",
                        "gated",
                        "--detach",
                        "--idempotency-key",
                        key,
                    ],
                    &[("NO_COLOR", "1")],
                )
                .await
            }
        };
        let run_of = |out: &std::process::Output| -> String {
            let run: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
                panic!(
                    "{err}: stdout={} stderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            });
            run["id"].as_str().unwrap().to_string()
        };

        let mut told = daemon
            .ready_dispatcher()
            .expect("ready dispatcher")
            .subscribe_notifications();
        let first = start("ship-1").await;
        assert_eq!(first.status.code(), Some(0), "{first:?}");
        let run = RunId::parse(run_of(&first)).unwrap();
        // The command returns while the daemon drives the run to its gate.
        assert_eq!(
            settled_status(&mut told, run.as_str()).await,
            RunStatus::Waiting
        );

        // The run passes its gate in the log alone, so it counts as running without a session.
        let state = engine.fold_run_state(&run).unwrap();
        let gate = state
            .open_decisions
            .into_keys()
            .next()
            .expect("the run waits");
        let next = engine
            .events_for_run(&run)
            .unwrap()
            .last()
            .unwrap()
            .seq
            .next();
        engine
            .store_arc()
            .append(&Event {
                run: run.clone(),
                seq: next,
                at: Timestamp::from_millis(1_700_000_000_001),
                actor: Actor::engine(),
                body: EventBody::DecisionResolved {
                    decision: gate,
                    option: OptionId::parse("approve").unwrap(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            })
            .unwrap();
        assert_eq!(engine.get_run(&run).unwrap().status, RunStatus::Running);

        let other = start("ship-2").await;
        assert_eq!(other.status.code(), Some(1), "{other:?}");
        assert!(
            String::from_utf8_lossy(&other.stderr).contains("parallel_runs_cap"),
            "{other:?}"
        );

        let retried = start("ship-1").await;
        assert_eq!(retried.status.code(), Some(0), "{retried:?}");
        assert_eq!(run_of(&retried), run.as_str());
        assert_eq!(engine.list_runs().unwrap().len(), 1);

        daemon.stop().await;
    }

    /// How long a test waits for the command to end, a session to open or a run to settle
    /// before it fails: a drive of these workflows takes well under a second, so only a wait that
    /// would never end reaches it on a loaded machine.
    const WAIT_BOUND: Duration = Duration::from_secs(60);

    /// What `wait` gives, failing the test with `what` when it gives nothing within
    /// [`WAIT_BOUND`].
    async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(WAIT_BOUND, wait)
            .await
            .map_err(|_| format!("{what} did not happen within {WAIT_BOUND:?}"))
            .unwrap()
    }

    use yunta_testkit::agent_double::{OpenHold, ProtocolTestMode};

    /// A daemon over a project with `config` whose workflow `rebind` runs the agent node `draft`,
    /// and whose sessions open as the returned [`OpenHold`] lets them, then do what `mode` says.
    async fn held_daemon(
        root: &Path,
        config: &str,
        mode: ProtocolTestMode,
    ) -> (LocalDaemon, PathBuf, OpenHold) {
        use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};

        let (daemon, engine, proj) = setup_daemon_with_config(root, config).await;
        let hold = OpenHold::default();
        engine.set_provider_factory(hold.factory_in(mode));
        engine
            .workflows()
            .save(
                "rebind",
                &WorkflowPlace::Project,
                REBIND_WF,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        (daemon, proj, hold)
    }

    /// The first run of `run` that `told` hears is no longer running.
    async fn settled_status(
        told: &mut tokio::sync::broadcast::Receiver<yunta_protocol::rpc::RpcNotification>,
        run: &str,
    ) -> yunta_domain::event::RunStatus {
        use yunta_protocol::views::SubscriptionEvent;
        within("a subscriber being told the run settled", async {
            loop {
                let notification = match told.recv().await {
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    received => received.expect("the daemon keeps telling its subscribers"),
                };
                if let Some(SubscriptionEvent::RunChanged { change, .. }) =
                    SubscriptionEvent::from_notification(&notification)
                {
                    if change.run_id.as_str() == run
                        && change.snapshot.status != yunta_domain::event::RunStatus::Running
                    {
                        return change.snapshot.status;
                    }
                }
            }
        })
        .await
    }

    /// What a command that drives a run printed on its two outputs, in the order it printed it:
    /// by the time the run's next session opens, and once it ended.
    struct HeldCommand {
        while_held: String,
        after: String,
        status: std::process::ExitStatus,
    }

    /// Runs `yunta` with `args`, and lets the session it leads to open once the test has what the
    /// command printed until then. Printed while the session is held is printed before the run
    /// could settle.
    async fn held_command(
        daemon: &LocalDaemon,
        proj: &Path,
        hold: &OpenHold,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> HeldCommand {
        let output = tempfile::NamedTempFile::new().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_yunta"));
        command
            .current_dir(proj)
            .env("HOME", daemon.socket_path().with_file_name("home"))
            .arg("--socket")
            .arg(daemon.socket_path())
            .args(args)
            .stdin(Stdio::null())
            // One file position for both, so neither writes over the other.
            .stdout(output.as_file().try_clone().unwrap())
            .stderr(output.as_file().try_clone().unwrap());
        for (key, value) in envs {
            command.env(key, value);
        }
        let printed = || std::fs::read_to_string(output.path()).unwrap();
        let mut child = command.spawn().unwrap();
        let exited = tokio::task::spawn_blocking(move || child.wait().unwrap());
        tokio::pin!(exited);
        let ended = within("the run's next session opening", async {
            tokio::select! {
                biased;
                () = hold.opening.notified() => None,
                status = &mut exited => Some(status),
            }
        })
        .await;
        let while_held = printed();
        assert!(
            ended.is_none(),
            "{args:?} ended before a session opened ({ended:?}): {while_held}"
        );
        hold.release.notify_one();
        let status = within("the command ending once its run settled", exited)
            .await
            .unwrap();
        HeldCommand {
            while_held,
            after: printed(),
            status,
        }
    }

    /// `yunta run --detach` returns while the run's first node is held, printing the run as
    /// `running`, and the daemon drives the run to its end after the release. Nothing releases
    /// the node before the command returns, so a command that waited for the run would not
    /// return, and fails the wait.
    ///
    /// Reached by: `crates/cli/src/commands/runs.rs`, `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_detached_run_returns_while_its_first_node_runs() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let home_str = home.to_str().unwrap().to_string();
        let envs = [("HOME", home_str.as_str()), ("NO_COLOR", "1")];
        let (daemon, proj, hold) =
            held_daemon(tmp.path(), CLAUDE_BUILDER, ProtocolTestMode::AutoFulfill).await;
        let sock = daemon.socket_path().to_path_buf();
        let mut told = daemon
            .ready_dispatcher()
            .expect("ready dispatcher")
            .subscribe_notifications();

        let out = within(
            "`yunta run --detach` returning while the run's first node is held",
            run_bin_async(
                &sock,
                &proj,
                &["--json", "run", "rebind", "Draft it", "--detach"],
                &envs,
            ),
        )
        .await;
        assert_eq!(
            out.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let run: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(run["status"], "running", "{run:#}");
        within(
            "the run's first node opening its session",
            hold.opening.notified(),
        )
        .await;
        hold.release.notify_one();
        let run = run["id"].as_str().unwrap();
        assert_eq!(
            settled_status(&mut told, run).await,
            yunta_domain::event::RunStatus::Finished
        );

        daemon.stop().await;
    }

    /// `yunta run` prints the warnings of a launch report that passes before it starts the run:
    /// the warning is on the command's output while the run's node is held, so before the run
    /// could settle. With `--json` the preflight is not asked, and no warning prints.
    ///
    /// Reached by: `crates/cli/src/commands/runs.rs`, `crates/engine/src/engine.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_warning_of_the_launch_report_prints_before_the_start() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let home_str = home.to_str().unwrap().to_string();
        let envs = [("HOME", home_str.as_str()), ("NO_COLOR", "1")];
        let pinned = CLAUDE_BUILDER.replace("model: opus", "model: claude-sonnet-4-6");
        let (daemon, proj, hold) =
            held_daemon(tmp.path(), &pinned, ProtocolTestMode::AutoFulfill).await;
        let sock = daemon.socket_path().to_path_buf();

        let HeldCommand {
            while_held,
            after,
            status,
        } = held_command(&daemon, &proj, &hold, &["run", "rebind", "Draft it"], &envs).await;
        assert!(status.success(), "{status:?}: {after}");
        assert!(
            while_held.contains("Fixed pins") && while_held.contains("claude-sonnet-4-6"),
            "the warning prints while the run's node is held: {while_held:?}"
        );

        hold.release.notify_one();
        let json = within(
            "`yunta --json run` ending once its run settled",
            run_bin_async(
                &sock,
                &proj,
                &["--json", "run", "rebind", "Draft it"],
                &envs,
            ),
        )
        .await;
        assert_eq!(
            json.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&json.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&json.stderr).contains("Fixed pins"),
            "{json:?}"
        );

        daemon.stop().await;
    }

    /// A start can know what the check before it did not, because it asks a provider nobody asked
    /// yet for its models. `yunta run` prints that warning while the run's first step is held, so
    /// before it waits for the run, and prints one the check said already only once. With `--json`
    /// the answer holds the warnings, detached or followed, and nothing prints; with `--tsv`
    /// nothing says them.
    ///
    /// Reached by: `crates/cli/src/commands/runs.rs`, `crates/server/src/dispatch.rs`, `crates/protocol/src/methods.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_prints_the_warnings_its_check_did_not_know() {
        use std::io::{BufRead as _, BufReader, Read as _};
        use yunta_domain::config::KnownCli;
        use yunta_domain::event::RunStatus;
        use yunta_testkit::models::{plant_cli, DoubleModel};

        let tmp = TempDir::new().unwrap();
        let (daemon, engine, proj) = setup_daemon_with_config(tmp.path(), CLAUDE_BUILDER).await;
        let sock = daemon.socket_path().to_path_buf();
        let opus = DoubleModel::new("claude-opus-5-6", "Opus 5.6", &["low", "high"]);
        plant_cli(&tmp.path().join("fake-bin"), KnownCli::Claude, &[opus]);
        let go = tmp.path().join("go");
        let workflow = format!(
            "version: 1\ndefaults:\n  role: builder\n  on_failure: {{ \"*\": ask }}\nnodes:\n  wait:\n    kind: command\n    script: \"while [ ! -f '{}' ]; do sleep 0.1; done\"\n  entry:\n    kind: gate\n    after: [wait]\n    options:\n      - id: go\n        label: Go\n  draft:\n    kind: agent\n    after: [entry]\n    prompt: Draft it\n    outputs:\n      summary: text\n",
            go.display()
        );
        std::fs::write(proj.join(".yunta/workflows/held.yaml"), workflow).unwrap();
        let warning =
            "Claude Code does not list `claude-haiku-9-9`. Yunta passes it as you wrote it.";
        let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let times = |bytes: &[u8]| {
            let text = String::from_utf8_lossy(bytes);
            one_line(&text).matches(warning).count()
        };
        let run = ["run", "held", "--model", "claude/claude-haiku-9-9"];

        let mut child = Command::new(env!("CARGO_BIN_EXE_yunta"))
            .current_dir(&proj)
            .env("HOME", tmp.path().join("home"))
            .arg("--socket")
            .arg(&sock)
            .args(run)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let warned = tokio::task::spawn_blocking(move || {
            let mut said = String::new();
            while !one_line(&said).contains(&format!("warning: {warning}")) {
                let read = stderr.read_line(&mut said).unwrap();
                assert_ne!(read, 0, "the command ended without its warning: {said:?}");
            }
            stderr
        });
        let warned = tokio::time::timeout(Duration::from_secs(20), warned).await;
        let status = engine.list_runs().unwrap().remove(0).status;
        std::fs::write(&go, "").unwrap();
        let mut stderr = warned.expect("the warning prints").unwrap();
        assert_eq!(
            status,
            RunStatus::Running,
            "it prints before the run settles"
        );
        let (rest, ended) = within(
            "the command ending once its run settled",
            tokio::task::spawn_blocking(move || {
                let mut rest = Vec::new();
                stderr.read_to_end(&mut rest).unwrap();
                (rest, child.wait_with_output().unwrap())
            }),
        )
        .await
        .unwrap();
        assert_eq!(ended.status.code(), Some(3), "{ended:?}");
        assert_eq!((times(&rest), times(&ended.stdout)), (0, 0));

        // The list is there now, so the check before the start says the warning too.
        for (before, after, says) in [
            (&[][..], &[][..], (1, 0)),
            (&["--tsv"], &[], (0, 0)),
            (&["--json"], &[], (0, 1)),
            (&["--json"], &["--detach"], (0, 1)),
        ] {
            let args = [before, &run, after].concat();
            let out = run_bin_async(&sock, &proj, &args, &[("NO_COLOR", "1")]);
            let out = within("`yunta run` ending", out).await;
            assert_eq!(
                (times(&out.stderr), times(&out.stdout)),
                says,
                "{args:?}: {out:?}"
            );
            if before == ["--json"] {
                let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(answer["warnings"], serde_json::json!([warning]));
                assert_eq!(answer["workflow"], "held");
            }
        }

        daemon.stop().await;
    }

    /// A model nobody lists is warned about where a person gives it to a run that is going, as
    /// `yunta run` warns about one: `yunta decide <run> retry` and `yunta resume` print the
    /// warning while the session that takes the model is held, so before the wait it is about,
    /// and say the model the run goes on with once it settles. A resumed run ends the command
    /// with the code `yunta run` gives it. With `--json` the answer holds the warnings and the
    /// settled run, and no warning prints.
    ///
    /// Reached by: `crates/cli/src/commands/runs.rs`, `crates/server/src/dispatch.rs`, `crates/engine/src/live_models.rs`, `crates/render/src/plan.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_that_goes_on_warns_before_it_waits() {
        use yunta_domain::config::{HostConfig, KnownCli};
        use yunta_domain::id::ProviderId;
        use yunta_domain::model::{models, ListedModel, ProviderModels};

        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let home_str = home.to_str().unwrap().to_string();
        let envs = [("HOME", home_str.as_str()), ("NO_COLOR", "1")];
        let quota = ProtocolTestMode::QuotaExhaustedFirst { fail_count: 3 };
        let (daemon, proj, hold) = held_daemon(tmp.path(), CLAUDE_BUILDER, quota).await;
        let sock = daemon.socket_path().to_path_buf();
        let opus = ListedModel {
            id: "claude-opus-5-6".into(),
            ..ListedModel::default()
        };
        let claude = ProviderModels {
            cli: Some(KnownCli::Claude),
            default_model: None,
            models: models(Some(KnownCli::Claude), vec![opus]),
        };
        let dispatcher = daemon.ready_dispatcher().expect("ready dispatcher");
        dispatcher.engine().record_models(
            &HostConfig::default(),
            &ProviderId::parse("claude").unwrap(),
            claude,
        );
        let warning =
            "Claude Code does not list `claude-haiku-9-9`. Yunta passes it as you wrote it.";
        let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let warns = |held: &HeldCommand| {
            let said = one_line(&held.while_held);
            assert!(said.contains(&format!("warning: {warning}")), "{said:?}");
            assert_eq!(one_line(&held.after).matches(warning).count(), 1);
            assert!(!held.while_held.contains("Goes on with"), "{said:?}");
            assert!(held.after.contains("Goes on with Haiku 9.9"));
        };

        let started = ["run", "rebind", "Draft it"];
        let started = held_command(&daemon, &proj, &hold, &started, &envs).await;
        assert_eq!(started.status.code(), Some(3), "{}", started.after);
        let run = dispatcher.engine().list_runs().unwrap().remove(0).id;
        let run = run.as_str();
        let haiku = "claude/claude-haiku-9-9";
        let stop = || async {
            let stopped = run_bin_async(&sock, &proj, &["decide", run, "stop"], &envs).await;
            assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
        };

        let retry = ["decide", run, "retry", "--model", haiku];
        let retried = held_command(&daemon, &proj, &hold, &retry, &envs).await;
        assert_eq!(retried.status.code(), Some(0), "{}", retried.after);
        warns(&retried);
        stop().await;

        hold.release.notify_one();
        let resume = ["--json", "resume", run, "--model", haiku];
        let resumed = run_bin_async(&sock, &proj, &resume, &envs);
        let resumed = within("`yunta --json resume` ending", resumed).await;
        hold.opening.notified().await;
        assert_eq!(resumed.status.code(), Some(3), "{resumed:?}");
        let answer: Value = serde_json::from_slice(&resumed.stdout).unwrap();
        assert_eq!(answer["run"]["status"], "waiting", "{answer:#}");
        assert_eq!(answer["model"]["name"], "Haiku 9.9", "{answer:#}");
        assert_eq!(answer["warnings"], serde_json::json!([warning]));
        assert!(resumed.stderr.is_empty(), "{resumed:?}");
        stop().await;

        let resume = ["resume", run, "--model", haiku];
        let resumed = held_command(&daemon, &proj, &hold, &resume, &envs).await;
        assert_eq!(resumed.status.code(), Some(0), "{}", resumed.after);
        warns(&resumed);

        daemon.stop().await;
    }

    /// `yunta decide <run> grant` on a cap decision says what the engine granted, in the sentence
    /// `yunta grant` answers with: the proposal when no amount is given, the typed amount as the
    /// engine read it otherwise. `yunta grant <run> --preview` says that proposal before, of the
    /// limit the run waits at and with no `--cap`.
    ///
    /// Reached by: `crates/domain/src/resolution.rs`, `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`, `crates/render/src/method_views/core.rs`, `crates/render/src/run_window/confirming.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deciding_grant_says_what_the_engine_granted() {
        use yunta_domain::event::{CapKind, LimitStop};
        use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};
        use yunta_providers::port::SessionFailureCause;
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };

        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let home_str = home.to_str().unwrap().to_string();
        let envs = [("HOME", home_str.as_str()), ("NO_COLOR", "1")];
        let config = format!("{CLAUDE_BUILDER}limits:\n  session_wall: 30m\n");
        let (daemon, engine, proj) = setup_daemon_with_config(tmp.path(), &config).await;
        let sock = daemon.socket_path().to_path_buf();
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::RefusedBy {
                provider: "claude".into(),
                cause: SessionFailureCause::CapExceeded(LimitStop::at(
                    CapKind::WallTime,
                    1_800_400,
                    1_800_000,
                )),
            },
            TestProviderTrace::new(),
        ));
        engine
            .workflows()
            .save(
                "rebind",
                &WorkflowPlace::Project,
                REBIND_WF,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let started = run_bin_async(
            &sock,
            &proj,
            &["--json", "run", "rebind", "Draft it"],
            &envs,
        )
        .await;
        assert_eq!(
            started.status.code(),
            Some(3),
            "a cap stop waits on a decision"
        );
        let started: Value = serde_json::from_slice(&started.stdout).unwrap();
        let run = started["id"].as_str().unwrap().to_string();

        for (args, granted) in [
            (
                vec!["grant", run.as_str(), "--preview"],
                "You can grant 7m 30s.",
            ),
            (
                vec!["decide", run.as_str(), "grant"],
                "Granted draft 7m 30s more of wall time",
            ),
            (
                vec!["decide", run.as_str(), "grant", "--text", "10m"],
                "Granted draft 10m more of wall time",
            ),
        ] {
            let decided = run_bin_async(&sock, &proj, &args, &envs).await;
            assert_eq!(
                decided.status.code(),
                Some(0),
                "stderr={}",
                String::from_utf8_lossy(&decided.stderr)
            );
            let decided = String::from_utf8_lossy(&decided.stdout);
            assert!(
                decided.contains(granted),
                "the answer says what the engine granted: {decided}"
            );
        }

        daemon.stop().await;
    }

    /// What a step does with a file outside its plan is written, read and refused in one text:
    /// `config set` keeps the comments of the file and writes the shortest form, `config get`
    /// gives it back, `config options` lists each way with its value and what it does, a looser
    /// choice than the organization's is refused with whose it is, and `check` points at the value of
    /// a workflow that says something else.
    ///
    /// Reached by: `crates/domain/src/outside_plan.rs`, `crates/domain/src/settings.rs`,
    /// `crates/domain/src/workflow.rs`, `crates/mcp/src/config.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_choice_outside_the_plan_is_written_read_and_refused_from_the_command_line() {
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let floor = "version: 1\npermissions: { outside_plan: { ask_in: [migrations/**] } }\n";
        std::fs::write(data.join("org-config.yaml"), floor).unwrap();
        let config = "# ours\nversion: 1\nproject: { base: main }\npermissions:\n  read: { mode: open } # all of it\n";
        let (daemon, _engine, proj) = setup_daemon_with_config(tmp.path(), config).await;
        let sock = daemon.socket_path().to_path_buf();
        let envs = [("NO_COLOR", "1")];
        let says = |out: &std::process::Output| {
            let both = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
            String::from_utf8(both).unwrap()
        };
        let source = || std::fs::read_to_string(proj.join(".yunta/config.yaml")).unwrap();
        let set = |value: &'static str| {
            let (sock, proj) = (sock.clone(), proj.clone());
            async move {
                let args = ["--json", "config", "set", "permissions.outside_plan", value];
                run_bin_async(&sock, &proj, &args, &envs).await
            }
        };

        let written = set("{ask_after_files: 4, ask_in: [migrations/**]}").await;
        assert_eq!(written.status.code(), Some(0), "{}", says(&written));
        let shortest = "{ ask_in: [migrations/**], ask_after_files: 4 }";
        assert_eq!(source(), format!("{config}  outside_plan: {shortest}\n"));
        let args = ["--json", "config", "get", "permissions.outside_plan"];
        let read = run_bin_async(&sock, &proj, &args, &envs).await;
        let read: Value = serde_json::from_slice(&read.stdout).unwrap();
        let both = json!({ "ask_in": ["migrations/**"], "ask_after_files": 4 });
        assert_eq!(read["value"], both);
        assert_eq!(
            read["effective"], shortest,
            "it holds what the organization asks"
        );

        let args = ["config", "options", "permissions.outside_plan"];
        let listed = says(&run_bin_async(&sock, &proj, &args, &envs).await);
        for line in [
            "For every run of this project.",
            "Set here",
            &format!(
                "{shortest} · Ask first in some cases (now) · It goes on in the rest."
            ),
            "never · Stay inside the plan · The step does without it and says so.",
            "Go on and say so · Blocked · Your organization picked “Ask first in some cases”. Here \
             you can only be stricter.",
        ] {
            assert!(listed.contains(line), "{line}\n{listed}");
        }

        for (value, reason) in [
            (
                "go_on",
                "Your organization picked “Ask first in some cases”. Here you can only be stricter.",
            ),
            ("{ask_in: [../x]}", "`../x` leaves the project"),
        ] {
            let before = source();
            let refused = set(value).await;
            assert_ne!(refused.status.code(), Some(0), "{value}");
            let told = says(&refused);
            assert!(told.contains(reason), "{value}: {told}");
            assert_eq!(source(), before);
        }

        let wrong = GATED_WF.replacen("defaults:\n", "defaults:\n  outside_plan: sometimes\n", 1);
        std::fs::write(proj.join(".yunta/workflows/gated.yaml"), &wrong).unwrap();
        let args = ["--json", "check", "gated"];
        let checked = run_bin_async(&sock, &proj, &args, &envs).await;
        assert_ne!(checked.status.code(), Some(0));
        let at_the_value = "line 4:17: `outside_plan` has no choice `sometimes`";
        assert!(says(&checked).contains(at_the_value), "{}", says(&checked));
    }

    /// `yunta grant` takes the amount in the notation the configuration takes for the cap's
    /// limit and says what it granted in those words; a bare number of milliseconds is refused
    /// for wall time, and the cap reads in every spelling `CapKind` takes while help and refusals
    /// name the canonical caps.
    ///
    /// Reached by: `crates/domain/src/grant.rs`, `crates/engine/src/engine.rs`, `crates/cli/src/cli/args.rs`, `crates/render/src/method_views/core.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_grant_reads_and_answers_in_the_notation_a_person_configures() {
        use yunta_domain::event::{CapKind, EventBody};

        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let home_str = home.to_str().unwrap().to_string();
        let envs = [("HOME", home_str.as_str()), ("NO_COLOR", "1")];
        let (daemon, engine, proj) = setup_daemon_with_config(
            tmp.path(),
            "version: 1\nproject:\n  base: main\nlimits:\n  session_wall: 30m\n",
        )
        .await;
        let sock = daemon.socket_path().to_path_buf();
        let started = run_bin_async(&sock, &proj, &["--json", "run", "gated"], &envs).await;
        assert_eq!(started.status.code(), Some(3));
        let started: Value = serde_json::from_slice(&started.stdout).unwrap();
        let run = started["id"].as_str().unwrap().to_string();
        let run_id = RunId::parse(&run).unwrap();
        let wall_time_grants = || -> Vec<u64> {
            engine
                .events_for_run(&run_id)
                .unwrap()
                .iter()
                .filter_map(|e| match &e.body {
                    EventBody::GrantRecorded {
                        cap: CapKind::WallTime,
                        amount,
                        node: Some(node),
                    } if node.as_str() == "plan-gate" => Some(*amount),
                    _ => None,
                })
                .collect()
        };

        let granted = run_bin_async(
            &sock,
            &proj,
            &[
                "grant",
                &run,
                "10m",
                "--cap",
                "wall_time",
                "--node",
                "plan-gate",
            ],
            &envs,
        )
        .await;
        assert_eq!(
            granted.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&granted.stderr)
        );
        let said = String::from_utf8_lossy(&granted.stdout);
        assert!(
            said.contains("Granted plan-gate 10m more of wall time"),
            "the answer says the grant in the person's notation: {said}"
        );
        assert_eq!(wall_time_grants(), [600_000]);

        let refused = run_bin_async(
            &sock,
            &proj,
            &[
                "--json",
                "grant",
                &run,
                "600000",
                "--cap",
                "wall_time",
                "--node",
                "plan-gate",
            ],
            &envs,
        )
        .await;
        assert_ne!(refused.status.code(), Some(0));
        let refusal: Value = serde_json::from_slice(&refused.stderr).unwrap();
        assert_eq!(refusal["rule"], "grant_amount");
        assert_eq!(
            refusal["problem"],
            "`600000` is not a duration; give a duration such as 10m"
        );
        assert_eq!(wall_time_grants(), [600_000]);

        let dashed = run_bin_async(
            &sock,
            &proj,
            &[
                "grant",
                &run,
                "1m",
                "--cap",
                "wall-time",
                "--node",
                "plan-gate",
            ],
            &envs,
        )
        .await;
        assert_eq!(
            dashed.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&dashed.stderr)
        );
        assert_eq!(wall_time_grants(), [600_000, 60_000]);

        let unknown =
            run_bin_async(&sock, &proj, &["grant", &run, "1", "--cap", "depth"], &envs).await;
        assert_eq!(unknown.status.code(), Some(2));
        let unknown = String::from_utf8_lossy(&unknown.stderr);
        assert!(
            unknown.contains(
                "expected one of cost, tokens, session_cost, session_tokens, wall_time, visits, memory, processes, disk"
            ),
            "a refused cap names the canonical caps: {unknown}"
        );

        let help = run_bin_async(&sock, &proj, &["grant", "--help"], &envs).await;
        let help = String::from_utf8_lossy(&help.stdout);
        for example in [
            "`$7`",
            "`10M`",
            "`600,000`",
            "`1h 30m`",
            "`512MiB`",
            "wall_time",
        ] {
            assert!(help.contains(example), "help shows {example}: {help}");
        }
        assert!(
            !help.contains("wall-time"),
            "help names the canonical cap: {help}"
        );

        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_modes_exit_codes_atomic_notes_prune_graph_and_check_spans() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, proj) = setup_daemon(tmp.path()).await;
        let sock = daemon.socket_path().to_path_buf();

        // 1. Attached `yunta run gated` settles at waiting gate -> exit 3 with canonical JSON snapshot.
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let run_out = tokio::task::spawn_blocking(move || {
            run_bin(
                &sock_c,
                &proj_c,
                &["--json", "run", "gated", "Gate check"],
                &[],
            )
        })
        .await
        .unwrap();
        assert_eq!(
            run_out.status.code(),
            Some(3),
            "attached run settling at waiting gate must exit 3; stderr={}",
            String::from_utf8_lossy(&run_out.stderr)
        );
        let run_stdout = String::from_utf8(run_out.stdout).unwrap();
        assert!(
            !run_stdout.contains("\x1b["),
            "JSON stdout must have zero ANSI"
        );
        let run_json: Value = serde_json::from_str(&run_stdout).unwrap();
        let run_id = run_json["id"].as_str().unwrap().to_string();
        let dec_id = run_json["decisions"][0]["id"].as_str().unwrap().to_string();
        let initial_rev = run_json["revision"].as_u64().unwrap();

        // 2. `--tsv` emits headerless tab-separated records with zero ANSI and trailing LF.
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let tsv_out = tokio::task::spawn_blocking(move || {
            run_bin(&sock_c, &proj_c, &["--tsv", "list", "--runs"], &[])
        })
        .await
        .unwrap();
        assert_eq!(tsv_out.status.code(), Some(0));
        let tsv = String::from_utf8(tsv_out.stdout).unwrap();
        assert!(tsv.ends_with('\n'));
        assert!(!tsv.contains("\x1b["), "TSV must never contain ANSI");
        let cols: Vec<&str> = tsv.trim_end_matches('\n').split('\t').collect();
        assert_eq!(cols[0], run_id);
        assert_eq!(cols[1], "needs you");
        assert_eq!(cols[2], "gated");

        // 3. `NO_COLOR=1` & `YUNTA_GLYPHS=ascii` emit strictly plain ASCII without ANSI escapes.
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let plain_out = tokio::task::spawn_blocking(move || {
            run_bin(
                &sock_c,
                &proj_c,
                &["list", "--runs"],
                &[("NO_COLOR", "1"), ("YUNTA_GLYPHS", "ascii")],
            )
        })
        .await
        .unwrap();
        assert_eq!(plain_out.status.code(), Some(0));
        let plain_stdout = String::from_utf8(plain_out.stdout).unwrap();
        assert!(!plain_stdout.contains("\x1b["));
        assert!(plain_stdout.is_ascii());

        // 4. Atomic `--note` batch: valid note #1 + invalid note #2 MUST fail exit 2 with ZERO notes saved!
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let rid_c = run_id.clone();
        let did_c = dec_id.clone();
        let atomic_out = tokio::task::spawn_blocking(move || {
            run_bin(
                &sock_c,
                &proj_c,
                &[
                    "decide",
                    &rid_c,
                    "--decision",
                    &did_c,
                    "--note",
                    "plan",
                    "Valid first note",
                    "--note",
                    "step:nonexistent",
                    "Invalid anchor on second note",
                ],
                &[],
            )
        })
        .await
        .unwrap();
        assert_eq!(
            atomic_out.status.code(),
            Some(2),
            "invalid anchor in batch must exit 2; stderr={}",
            String::from_utf8_lossy(&atomic_out.stderr)
        );
        let after_failed_batch = engine.get_run(&RunId::parse(&run_id).unwrap()).unwrap();
        assert_eq!(
            after_failed_batch.revision, initial_rev,
            "failed atomic --note batch must NOT bump run revision"
        );
        assert_eq!(
            after_failed_batch.decisions[0].note_count, 0,
            "failed atomic --note batch must write ZERO notes"
        );

        // 5. `graph` live state parity + workflow/run mismatch exit 2 + conflicting format exit 2.
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let rid_c = run_id.clone();
        let mismatch = tokio::task::spawn_blocking(move || {
            run_bin(&sock_c, &proj_c, &["graph", "other", "--run", &rid_c], &[])
        })
        .await
        .unwrap();
        assert_eq!(mismatch.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&mismatch.stderr).contains("workflow_run_mismatch")
                || String::from_utf8_lossy(&mismatch.stderr).contains("belongs to workflow")
        );

        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let rid_c = run_id.clone();
        let graph_mermaid = tokio::task::spawn_blocking(move || {
            run_bin(
                &sock_c,
                &proj_c,
                &["graph", "gated", "--run", &rid_c, "--format", "mermaid"],
                &[],
            )
        })
        .await
        .unwrap();
        assert_eq!(graph_mermaid.status.code(), Some(0));
        let mmd = String::from_utf8(graph_mermaid.stdout).unwrap();
        assert!(mmd.contains("flowchart TD"));
        assert!(mmd.contains("(waiting for an answer)"), "{mmd}");
        assert!(
            mmd.contains("class n_plan_gate needs_you"),
            "expected the class of a gate that waits in Mermaid:\n{mmd}"
        );

        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let bad_combo = tokio::task::spawn_blocking(move || {
            run_bin(
                &sock_c,
                &proj_c,
                &["--json", "graph", "gated", "--format", "mermaid"],
                &[],
            )
        })
        .await
        .unwrap();
        assert_eq!(bad_combo.status.code(), Some(2));

        // 6. `check` invalid YAML emits exact span caret diagnostics (`line:col`, `^^^`) with exit 2;
        //    unknown file path exits 2; extra positional arg exits 2.
        let bad_wf = tmp.path().join("broken.yaml");
        std::fs::write(
            &bad_wf,
            "version: 1\ndescription: bad\nnodes:\n  plan-gate:\n    kind: gta\n",
        )
        .unwrap();
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let bad_wf_str = bad_wf.to_string_lossy().to_string();
        let check_out = tokio::task::spawn_blocking(move || {
            run_bin(&sock_c, &proj_c, &["check", &bad_wf_str], &[])
        })
        .await
        .unwrap();
        assert_eq!(check_out.status.code(), Some(2));
        let check_err = String::from_utf8(check_out.stderr).unwrap();
        assert!(check_err.contains("unknown-node-kind"), "{check_err}");
        assert!(check_err.contains(":5:11"), "{check_err}");
        assert!(check_err.contains("^^^"), "{check_err}");

        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let missing_check = tokio::task::spawn_blocking(move || {
            run_bin(&sock_c, &proj_c, &["check", "./does-not-exist.yaml"], &[])
        })
        .await
        .unwrap();
        assert_eq!(missing_check.status.code(), Some(2));

        // 7. `prune` non-interactive confirmation guard, `--dry-run --apply` conflict, and `RunsPruned` event.
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let bare_prune =
            tokio::task::spawn_blocking(move || run_bin(&sock_c, &proj_c, &["prune"], &[]))
                .await
                .unwrap();
        assert_eq!(bare_prune.status.code(), Some(2));

        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let conflict_prune = tokio::task::spawn_blocking(move || {
            run_bin(&sock_c, &proj_c, &["prune", "--dry-run", "--apply"], &[])
        })
        .await
        .unwrap();
        assert_eq!(conflict_prune.status.code(), Some(2));

        // Close the run so it becomes eligible for prune, then `--dry-run` (0 deleted) and `--apply` (`RunsPruned`).
        engine
            .close_run(
                &RunId::parse(&run_id).unwrap(),
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let dry_prune = tokio::task::spawn_blocking(move || {
            run_bin(&sock_c, &proj_c, &["--json", "prune", "--dry-run"], &[])
        })
        .await
        .unwrap();
        assert_eq!(dry_prune.status.code(), Some(0));
        let dry_val: Value = serde_json::from_slice(&dry_prune.stdout).unwrap();
        assert_eq!(dry_val["dry_run"], Value::Bool(true));
        assert_eq!(dry_val["deleted_runs"].as_array().unwrap().len(), 1);

        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let apply_prune = tokio::task::spawn_blocking(move || {
            run_bin(&sock_c, &proj_c, &["--json", "prune", "--apply"], &[])
        })
        .await
        .unwrap();
        assert_eq!(apply_prune.status.code(), Some(0));
        let events_out = tokio::task::spawn_blocking({
            let sock_c = sock.clone();
            let proj_c = proj.clone();
            move || run_bin(&sock_c, &proj_c, &["--json", "events", "--public"], &[])
        })
        .await
        .unwrap();
        assert_eq!(
            events_out.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&events_out.stderr)
        );
        let ev_json: Value = serde_json::from_slice(&events_out.stdout).unwrap();
        let runs_pruned_ev = ev_json["events"]
            .as_array()
            .and_then(|arr| arr.iter().find(|e| e["kind"] == "RunsPruned"));
        assert!(
            runs_pruned_ev.is_some(),
            "prune --apply must emit structured RunsPruned public event: {ev_json}"
        );
        let pruned_payload = &runs_pruned_ev.unwrap()["payload"];
        assert_eq!(
            pruned_payload["reclamation"],
            Value::String("planned".into())
        );
        assert!(pruned_payload.get("planned_trees").is_some());
        assert!(pruned_payload.get("planned_branches").is_some());
        assert!(pruned_payload.get("planned_blobs").is_some());
        assert!(pruned_payload.get("planned_reclaimed_bytes").is_some());

        // 11. Extra positional arg on `check`, duplicate `--decision` on `decide`, unknown/empty `--format` on `graph`,
        //     `run <unknown>`, and `--json` parse error (pure JSON on stderr, exit 2).
        for bad_args in [
            vec!["check", ".yunta/workflows/gated.yaml", "extra.yaml"],
            vec!["decide", &run_id, "--decision", "d1", "--decision", "d2"],
            vec!["graph", "gated", "--format", "bogus"],
            vec!["graph", "gated", "--format", ""],
            vec!["run", "does-not-exist-wf"],
        ] {
            let sock_c = sock.clone();
            let proj_c = proj.clone();
            let args_owned: Vec<String> = bad_args.iter().map(|s| (*s).to_string()).collect();
            let res = tokio::task::spawn_blocking(move || {
                let refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
                run_bin(&sock_c, &proj_c, &refs, &[])
            })
            .await
            .unwrap();
            assert_eq!(
                res.status.code(),
                Some(2),
                "args `{bad_args:?}` must exit 2, got {:?}: {}",
                res.status.code(),
                String::from_utf8_lossy(&res.stderr)
            );
        }

        // `--json` parse error must emit pure JSON on stderr with zero prose and exit 2.
        let json_parse_err = tokio::task::spawn_blocking({
            let sock_c = sock.clone();
            let proj_c = proj.clone();
            move || run_bin(&sock_c, &proj_c, &["--json", "not-a-real-subcommand"], &[])
        })
        .await
        .unwrap();
        assert_eq!(json_parse_err.status.code(), Some(2));
        assert!(json_parse_err.stdout.is_empty());
        let parsed_err: Value =
            serde_json::from_slice(&json_parse_err.stderr).unwrap_or_else(|e| {
                panic!(
                    "--json clap error must be pure JSON on stderr ({e}): {}",
                    String::from_utf8_lossy(&json_parse_err.stderr)
                )
            });
        assert_eq!(parsed_err["code"], "invalid");

        // 12. Immutable recorded workflow graph: delete workflow YAML on disk after run start ->
        //     `graph --run <id> --format json` STILL renders the recorded run topology!
        let recorded_run = engine
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "gated".into(),
                    request: Some("Recorded topology test".into()),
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
        let rec_id = recorded_run.id.as_str().to_string();
        std::fs::remove_file(proj.join(".yunta/workflows/gated.yaml")).unwrap();
        let immut_graph = tokio::task::spawn_blocking({
            let sock_c = sock.clone();
            let proj_c = proj.clone();
            let rid = rec_id.clone();
            move || {
                run_bin(
                    &sock_c,
                    &proj_c,
                    &["graph", "--run", &rid, "--format", "json"],
                    &[],
                )
            }
        })
        .await
        .unwrap();
        assert_eq!(
            immut_graph.status.code(),
            Some(0),
            "recorded run graph must survive workflow deletion on disk: {}",
            String::from_utf8_lossy(&immut_graph.stderr)
        );
        let immut_json: Value = serde_json::from_slice(&immut_graph.stdout).unwrap();
        assert_eq!(immut_json["workflow"], "gated");
        assert_eq!(
            immut_json["nodes"][0]["standing"],
            serde_json::json!({ "kind": "waiting", "on": "gate" })
        );

        // `status <run> --follow --node plan-gate` on waiting run exits 3.
        let follow_node = tokio::task::spawn_blocking({
            let sock_c = sock.clone();
            let proj_c = proj.clone();
            let rid = rec_id.clone();
            move || {
                run_bin(
                    &sock_c,
                    &proj_c,
                    &["status", &rid, "--follow", "--node", "plan-gate"],
                    &[],
                )
            }
        })
        .await
        .unwrap();
        assert_eq!(follow_node.status.code(), Some(3));

        // 13. `--tsv` inside a real POSIX PTY (with CI unset) must NEVER auto-open the TUI!
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let pty_tsv_out = tokio::task::spawn_blocking(move || {
            struct LocalPtyGuard(Box<dyn portable_pty::Child + Send + Sync>);
            impl Drop for LocalPtyGuard {
                fn drop(&mut self) {
                    if self.0.try_wait().ok().flatten().is_none() {
                        let _ = self.0.kill();
                        let _ = self.0.wait();
                    }
                }
            }
            let pty_system = native_pty_system();
            let pair = pty_system
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .expect("openpty");
            let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_yunta"));
            cmd.cwd(&proj_c);
            cmd.env("HOME", sock_c.with_file_name("home"));
            cmd.arg("--socket");
            cmd.arg(&sock_c);
            cmd.arg("--tsv");
            cmd.env("TERM", "xterm-256color");
            cmd.env_remove("CI");
            cmd.env_remove("GITHUB_ACTIONS");
            cmd.env_remove("YUNTA_NO_TUI");
            let mut child =
                LocalPtyGuard(pair.slave.spawn_command(cmd).expect("spawn --tsv in pty"));
            drop(pair.slave);
            let mut reader = pair.master.try_clone_reader().expect("reader");
            let mut buf = String::new();
            let _ = reader.read_to_string(&mut buf);
            let status = child.0.wait().expect("wait --tsv pty exit");
            (status.exit_code(), buf)
        })
        .await
        .unwrap();
        assert_eq!(pty_tsv_out.0, 0);
        assert!(
            !pty_tsv_out.1.contains("\x1b[?1049h") && pty_tsv_out.1.contains(&rec_id),
            "--tsv in real PTY must emit TSV without entering alt screen: {:?}",
            pty_tsv_out.1
        );

        // 13b. `--json check ./missing.yaml` emits pure JSON stderr (exit 2),
        //      `--tsv status <run>` emits pure TSV with zero ANSI,
        //      missing `run --input k=@missing.txt` exits 2, and
        //      short run suffix works with atomic multi-`--note` batch + TSV output!
        let missing_check_json = tokio::task::spawn_blocking({
            let s = sock.clone();
            let p = proj.clone();
            move || run_bin(&s, &p, &["--json", "check", "./does-not-exist.yaml"], &[])
        })
        .await
        .unwrap();
        assert_eq!(missing_check_json.status.code(), Some(2));
        let parsed_err: Value = serde_json::from_slice(&missing_check_json.stderr)
            .expect("--json check missing file must emit pure valid JSON on stderr");
        assert_eq!(parsed_err["code"], "invalid");

        let tsv_status = tokio::task::spawn_blocking({
            let s = sock.clone();
            let p = proj.clone();
            let rid = rec_id.clone();
            move || run_bin(&s, &p, &["--tsv", "status", &rid], &[])
        })
        .await
        .unwrap();
        assert_eq!(tsv_status.status.code(), Some(0));
        let tsv_status_str = String::from_utf8_lossy(&tsv_status.stdout);
        assert!(
            tsv_status_str.contains(&rec_id)
                && tsv_status_str.contains('\t')
                && !tsv_status_str.contains('\x1b'),
            "--tsv status must emit clean tab-separated fields without ANSI: {tsv_status_str:?}"
        );

        let bad_input_file = tokio::task::spawn_blocking({
            let s = sock.clone();
            let p = proj.clone();
            move || {
                run_bin(
                    &s,
                    &p,
                    &[
                        "--json",
                        "run",
                        "gated",
                        "--input",
                        "k=@./no-such-input.txt",
                    ],
                    &[],
                )
            }
        })
        .await
        .unwrap();
        assert_eq!(
            bad_input_file.status.code(),
            Some(2),
            "missing run --input @file must exit 2"
        );
        let _: Value = serde_json::from_slice(&bad_input_file.stderr)
            .expect("--json run missing --input @file must emit valid JSON stderr");

        let short_suffix = &rec_id[rec_id.len() - 6..];
        let short_batch = tokio::task::spawn_blocking({
            let s = sock.clone();
            let p = proj.clone();
            let suf = short_suffix.to_string();
            move || {
                run_bin(
                    &s,
                    &p,
                    &[
                        "--tsv",
                        "decide",
                        &suf,
                        "--note",
                        "plan",
                        "Short-ID batch note 1",
                        "--note",
                        "risks",
                        "Short-ID batch note 2",
                    ],
                    &[],
                )
            }
        })
        .await
        .unwrap();
        assert_eq!(
            short_batch.status.code(),
            Some(0),
            "multi-note batch with short run suffix must succeed; stderr={}",
            String::from_utf8_lossy(&short_batch.stderr)
        );
        let batch_tsv = String::from_utf8_lossy(&short_batch.stdout);
        assert!(
            batch_tsv.contains("Short-ID batch note 1")
                && batch_tsv.contains("Short-ID batch note 2"),
            "TSV batch output must include both submitted notes: {batch_tsv:?}"
        );

        // 14. `completions bash` with closed downstream pipe exits cleanly with zero panic.
        let proj_c = proj.clone();
        tokio::task::spawn_blocking(move || {
            let mut child = Command::new(env!("CARGO_BIN_EXE_yunta"))
                .current_dir(&proj_c)
                .env("HOME", proj_c.with_file_name("home"))
                .args(["completions", "bash"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn completions");
            drop(child.stdout.take());
            let mut stderr = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut stderr);
            }
            let st = child.wait().expect("wait completions");
            assert!(!stderr.contains("panicked"), "stderr={stderr}");
            assert!(st.success(), "completions broken pipe status={st:?}");
        })
        .await
        .unwrap();

        // 15. `prune --apply` refused under org policy `forbid_run_deletion: true` exits non-zero and deletes 0 runs!
        engine
            .close_run(
                &RunId::parse(&rec_id).unwrap(),
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let pol_tmp = TempDir::new().unwrap();
        let (pol_daemon, pol_engine, pol_proj) = setup_daemon(pol_tmp.path()).await;
        let pol_sock = pol_daemon.socket_path().to_path_buf();
        let pol_run = pol_engine
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "gated".into(),
                    request: Some("Policy protected run".into()),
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
        pol_engine
            .close_run(&pol_run.id, Actor::person("alice", Surface::Cli))
            .await
            .unwrap();
        pol_daemon
            .ready_dispatcher()
            .expect("ready dispatcher")
            .policy()
            .save_policy(
                yunta_domain::policy::OrgPolicy {
                    immutable_run_retention: true,
                    ..Default::default()
                },
                1_700_000_000_000,
                None,
                false,
            )
            .unwrap();
        let pol_prune = tokio::task::spawn_blocking({
            let s = pol_sock.clone();
            let p = pol_proj.clone();
            move || run_bin(&s, &p, &["prune", "--apply"], &[])
        })
        .await
        .unwrap();
        let pol_err = String::from_utf8_lossy(&pol_prune.stderr);
        assert_ne!(pol_prune.status.code(), Some(0));
        assert!(
            pol_err.contains("immutable"),
            "expected immutable run retention refusal in stderr: {pol_err}"
        );
        assert!(
            pol_engine.get_run(&pol_run.id).is_ok(),
            "policy-protected run must not be pruned"
        );
        pol_daemon.stop().await;

        // 16. `--tsv status <run> --node <node>` and `--tsv doctor` emit pure headerless TSV
        //     with zero ANSI escapes, and `--json check --config <unreadable>` emits pure JSON on stderr.
        let tsv_node_out = tokio::task::spawn_blocking({
            let s = sock.clone();
            let p = proj.clone();
            let id = rec_id.clone();
            move || {
                run_bin(
                    &s,
                    &p,
                    &["--tsv", "status", &id, "--node", "plan-gate"],
                    &[],
                )
            }
        })
        .await
        .unwrap();
        assert_eq!(tsv_node_out.status.code(), Some(0));
        let tsv_node_stdout = String::from_utf8_lossy(&tsv_node_out.stdout);
        assert!(!tsv_node_stdout.contains('\x1b'));
        // Somebody closed the run while it waited at that gate.
        assert!(
            tsv_node_stdout.contains(&format!("{rec_id}\tplan-gate\tgate\tstopped\t1\t")),
            "expected headerless TSV node row, got: {tsv_node_stdout:?}"
        );

        let tsv_doctor_out = tokio::task::spawn_blocking({
            let s = sock.clone();
            let p = proj.clone();
            move || run_bin(&s, &p, &["--tsv", "doctor"], &[])
        })
        .await
        .unwrap();
        assert_eq!(tsv_doctor_out.status.code(), Some(0));
        let tsv_doctor_stdout = String::from_utf8_lossy(&tsv_doctor_out.stdout);
        assert!(!tsv_doctor_stdout.contains('\x1b'));
        assert!(
            tsv_doctor_stdout.contains("daemon\t") && tsv_doctor_stdout.contains("config\tok\t"),
            "expected headerless TSV doctor rows, got: {tsv_doctor_stdout:?}"
        );

        let bad_utf8_cfg = tmp.path().join("unreadable-config.yaml");
        std::fs::write(&bad_utf8_cfg, [0xff_u8, 0xfe_u8, 0xfd_u8]).unwrap();
        let bad_cfg_out = tokio::task::spawn_blocking({
            let s = sock.clone();
            let p = proj.clone();
            let cfg_str = bad_utf8_cfg.to_string_lossy().to_string();
            move || run_bin(&s, &p, &["--json", "check", "--config", &cfg_str], &[])
        })
        .await
        .unwrap();
        assert_eq!(bad_cfg_out.status.code(), Some(2));
        assert!(bad_cfg_out.stdout.is_empty());
        let bad_cfg_err: Value = serde_json::from_slice(&bad_cfg_out.stderr)
            .expect("unreadable --config in --json mode must emit pure JSON on stderr");
        assert_eq!(bad_cfg_err["rule"], "unreadable_config_file");

        // With the only provider binary gone from the daemon's PATH, `yunta --json doctor` exits 1.
        std::fs::remove_file(tmp.path().join("fake-bin/claude")).unwrap();
        let unready_doc = tokio::task::spawn_blocking({
            let s = sock.clone();
            let p = proj.clone();
            move || run_bin(&s, &p, &["--json", "doctor"], &[])
        })
        .await
        .unwrap();
        assert_eq!(unready_doc.status.code(), Some(1));
        let unready_val: Value = serde_json::from_slice(&unready_doc.stdout)
            .expect("unready --json doctor emits JSON payload on stdout");
        assert_eq!(unready_val["ready"], Value::Bool(false));

        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_handles_sigint_130_and_sigpipe_broken_pipe_cleanly() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, proj) = setup_daemon(tmp.path()).await;
        let sock = daemon.socket_path().to_path_buf();

        // Seed 5 runs so piped output produces multiple lines for SIGPIPE test.
        for i in 0..5 {
            let _ = engine
                .start_run(
                    &RunRequest {
                        workspace: None,
                        work_item: None,
                        workflow: "gated".into(),
                        request: Some(format!("Run #{i} for pipe test")),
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
        }

        // 1. SIGPIPE / broken pipe: close read end immediately -> must exit cleanly with zero panic!
        let sock_c = sock.clone();
        let proj_c = proj.clone();
        tokio::task::spawn_blocking(move || {
            let mut child = Command::new(env!("CARGO_BIN_EXE_yunta"))
                .current_dir(&proj_c)
                .env("HOME", sock_c.with_file_name("home"))
                .arg("--socket")
                .arg(&sock_c)
                .args(["--tsv", "list", "--runs"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn yunta for SIGPIPE test");
            // Drop stdout pipe immediately so child hits BrokenPipe on write.
            drop(child.stdout.take());
            let mut stderr = String::new();
            if let Some(mut err_pipe) = child.stderr.take() {
                let _ = err_pipe.read_to_string(&mut stderr);
            }
            let status = child.wait().expect("wait SIGPIPE child");
            assert!(
                !stderr.contains("panicked"),
                "broken pipe must never panic; stderr={stderr}"
            );
            assert!(
                status.success(),
                "broken pipe should exit cleanly: {status:?}"
            );
        })
        .await
        .unwrap();

        // 2. Real POSIX SIGINT on live PTY `yunta status <run> --follow` -> exits 130 & preserves running run!
        // Spawn `slow` concurrently so it is genuinely `Running` while `status --follow` observes it.
        let eng_bg = Arc::clone(&engine);
        let slow_task = tokio::spawn(async move {
            eng_bg
                .start_run(
                    &RunRequest {
                        workspace: None,
                        work_item: None,
                        workflow: "slow".into(),
                        request: Some("Observe SIGINT".into()),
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
        });

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        let slow_id = loop {
            if let Ok(runs) = engine.list_runs() {
                if let Some(r) = runs.iter().find(|r| {
                    r.workflow == "slow" && r.status == yunta_domain::event::RunStatus::Running
                }) {
                    break r.id.as_str().to_string();
                }
            }
            assert!(
                Instant::now() < wait_deadline,
                "timed out waiting for slow run to enter Running state"
            );
            tokio::task::yield_now().await;
        };

        let sock_c = sock.clone();
        let proj_c = proj.clone();
        let slow_id_c = slow_id.clone();
        tokio::task::spawn_blocking(move || {
            let pty_system = native_pty_system();
            let pair = pty_system
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .expect("openpty");
            let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_yunta"));
            cmd.cwd(&proj_c);
            cmd.env("HOME", sock_c.with_file_name("home"));
            cmd.arg("--socket");
            cmd.arg(&sock_c);
            cmd.args(["status", &slow_id_c, "--follow"]);
            cmd.env("TERM", "xterm-256color");
            struct PtyChildGuard(Box<dyn portable_pty::Child + Send + Sync>);
            impl Drop for PtyChildGuard {
                fn drop(&mut self) {
                    if self.0.try_wait().ok().flatten().is_none() {
                        let _ = self.0.kill();
                        let _ = self.0.wait();
                    }
                }
            }

            let mut child =
                PtyChildGuard(pair.slave.spawn_command(cmd).expect("spawn follow in pty"));
            drop(pair.slave);

            let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            });

            // Wait until LiveRegion says the step the run works on before SIGINT.
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut seen = String::new();
            while Instant::now() < deadline && !seen.contains("  wait-step") {
                if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(40)) {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                }
            }
            assert!(
                seen.contains("  wait-step"),
                "expected LiveRegion progress output before SIGINT: {seen:?}"
            );

            let pid = Pid::from_raw(i32::try_from(child.0.process_id().unwrap()).unwrap());
            kill(pid, Signal::SIGINT).expect("send SIGINT");
            let exit = child.0.wait().expect("wait follow exit");
            assert_eq!(
                exit.exit_code(),
                130,
                "SIGINT during status --follow must exit 130, got {exit:?}"
            );
        })
        .await
        .unwrap();

        // Confirm the run stayed alive/unmutated by SIGINT on the observer, then signal clean exit.
        let after_sigint = engine.get_run(&RunId::parse(&slow_id).unwrap()).unwrap();
        assert_eq!(
            after_sigint.status,
            yunta_domain::event::RunStatus::Running,
            "SIGINT on CLI observer must never stop the daemon run"
        );
        std::fs::write(tmp.path().join("stop-slow"), "done\n").unwrap();
        let _ = slow_task.await;

        // 13. `yunta --json login` without `--server` emits structured JSON error on stderr (exit 2).
        let login_err = tokio::task::spawn_blocking({
            let sock_c = sock.clone();
            let proj_c = proj.clone();
            move || {
                Command::new(env!("CARGO_BIN_EXE_yunta"))
                    .current_dir(&proj_c)
                    .env("HOME", sock_c.with_file_name("home"))
                    .env_remove("YUNTA_SERVER")
                    .env_remove("YUNTA_TOKEN")
                    .arg("--socket")
                    .arg(&sock_c)
                    .args(["--json", "login"])
                    .output()
                    .expect("spawn yunta --json login")
            }
        })
        .await
        .unwrap();
        assert_eq!(login_err.status.code(), Some(2));
        assert!(
            login_err.stdout.is_empty(),
            "login --json error must keep stdout empty: {}",
            String::from_utf8_lossy(&login_err.stdout)
        );
        let login_err_json: Value = serde_json::from_slice(&login_err.stderr)
            .expect("login --json error stderr must be valid JSON");
        assert_eq!(login_err_json["rule"].as_str(), Some("missing_server"));

        // 14. Daemon-side `config.check` (no local file path) returns YAML line/column/length spans.
        let orig_cfg = std::fs::read_to_string(proj.join(".yunta/config.yaml")).unwrap();
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            "version: 1\nunknown_top_key: true\n",
        )
        .unwrap();
        let cfg_check = tokio::task::spawn_blocking({
            let sock_c = sock.clone();
            let proj_c = proj.clone();
            move || run_bin(&sock_c, &proj_c, &["--json", "check", "--config"], &[])
        })
        .await
        .unwrap();
        std::fs::write(proj.join(".yunta/config.yaml"), orig_cfg).unwrap();
        assert_eq!(cfg_check.status.code(), Some(2));
        let cfg_json: Value = serde_json::from_slice(&cfg_check.stdout).unwrap();
        assert_eq!(cfg_json["ok"], Value::Bool(false));
        let first_diag = &cfg_json["diagnostics"][0];
        assert_eq!(first_diag["line"].as_u64(), Some(2));
        assert_eq!(first_diag["column"].as_u64(), Some(1));
        assert!(first_diag["length"].as_u64().unwrap_or(0) >= 1);

        // 15. `main.rs` local/remote command errors (`login`, `logout`, `migrate`, `daemon start`)
        //     share one `--json` and `--verbose` renderer without raw `eprintln!` leaks.
        for (args, expected_exit, expected_rule) in [
            (&["login"][..], 2, "missing_server"),
            (&["logout"][..], 2, "missing_server"),
            (
                &[
                    "--server",
                    "https://yunta.example.test",
                    "migrate",
                    "--offline",
                ],
                2,
                "invalid_migrate_flags",
            ),
            (
                &["daemon", "start", "--listen", "not-an-addr"],
                2,
                "invalid_listen_addr",
            ),
        ] {
            let run_with_prefix = |prefix: Option<&str>| {
                let mut full_args: Vec<&str> = Vec::new();
                if let Some(p) = prefix {
                    full_args.push(p);
                }
                full_args.extend_from_slice(args);
                Command::new(env!("CARGO_BIN_EXE_yunta"))
                    .current_dir(&proj)
                    .env("HOME", sock.with_file_name("home"))
                    .env_remove("YUNTA_SERVER")
                    .env_remove("YUNTA_TOKEN")
                    .args(&full_args)
                    .output()
                    .expect("spawn yunta for main.rs error parity")
            };

            let text_out = run_with_prefix(None);
            assert_eq!(text_out.status.code(), Some(expected_exit), "{args:?}");
            assert!(text_out.stdout.is_empty(), "{args:?}");
            let text_err = String::from_utf8_lossy(&text_out.stderr);
            assert!(!text_err.contains("code:"), "{args:?}: {text_err}");

            let json_out = run_with_prefix(Some("--json"));
            assert_eq!(json_out.status.code(), Some(expected_exit), "{args:?}");
            assert!(json_out.stdout.is_empty(), "{args:?}");
            let json_err: Value = serde_json::from_slice(&json_out.stderr).unwrap_or_else(|e| {
                panic!(
                    "expected JSON error stderr for `--json {}`: {e}\n{}",
                    args.join(" "),
                    String::from_utf8_lossy(&json_out.stderr)
                )
            });
            assert_eq!(json_err["rule"].as_str(), Some(expected_rule), "{args:?}");

            let verbose_out = run_with_prefix(Some("--verbose"));
            assert_eq!(verbose_out.status.code(), Some(expected_exit), "{args:?}");
            let verbose_err = String::from_utf8_lossy(&verbose_out.stderr);
            assert!(
                verbose_err.contains(&format!("rule: {expected_rule}")),
                "{args:?}: {verbose_err}"
            );
        }

        daemon.stop().await;
    }
}
