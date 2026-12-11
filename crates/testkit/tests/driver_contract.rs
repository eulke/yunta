//! `DriverContract`: unified bidirectional protocol contract suite executed
//! against all three drivers (`ClaudeControlDriver`, `CodexAppServerDriver`,
//! `AcpDriver`) running compiled Rust doubles inside the real OS sandbox.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::dbg_macro,
    clippy::indexing_slicing
)]

#[cfg(unix)]
mod unix_driver_contract {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};

    use tempfile::TempDir;
    use yunta_providers::declaration::{
        antigravity_declaration, claude_declaration, codex_declaration, ProviderDeclaration,
        ProviderKind,
    };
    use yunta_providers::driver_for_kind;
    use yunta_providers::port::{
        DefaultPolicyBroker, PermissionDecision, Session, SessionEnd, SessionEvent,
        SessionFailureCause, SessionSpec, StopReason, Turn,
    };
    use yunta_providers::skills::{SkillLoadMode, SkillSpec};
    use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};
    use yunta_sandbox::env::{
        build_session_env, write_session_git_config, SecretRedactor, SessionEnvSpec,
    };
    use yunta_sandbox::process::sample_marked_processes;
    use yunta_testkit::script::{DoubleScript, TurnAction};
    use yunta_testkit::tool_server::TestToolServer;

    const ALL_KINDS: [ProviderKind; 3] =
        [ProviderKind::Claude, ProviderKind::Codex, ProviderKind::Acp];

    fn double_binary(kind: ProviderKind) -> PathBuf {
        match kind {
            ProviderKind::Claude => PathBuf::from(env!("CARGO_BIN_EXE_fake-claude")),
            ProviderKind::Codex => PathBuf::from(env!("CARGO_BIN_EXE_fake-codex")),
            ProviderKind::Acp => PathBuf::from(env!("CARGO_BIN_EXE_fake-acp")),
        }
    }

    fn yunta_binary() -> PathBuf {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(|| {
            let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-claude"));
            let candidate = fake.with_file_name("yunta");
            if candidate.is_file() {
                return candidate;
            }
            let status = std::process::Command::new("cargo")
                .args(["build", "--quiet", "--bin", "yunta"])
                .status()
                .expect("cargo build --bin yunta");
            assert!(status.success(), "building yunta binary must succeed");
            assert!(
                candidate.is_file(),
                "yunta binary must exist at {}",
                candidate.display()
            );
            candidate
        })
        .clone()
    }

    fn declaration_for_kind(kind: ProviderKind) -> ProviderDeclaration {
        match kind {
            ProviderKind::Claude => claude_declaration(),
            ProviderKind::Codex => codex_declaration(),
            ProviderKind::Acp => antigravity_declaration(),
        }
    }

    struct Harness {
        _root: TempDir,
        tree: PathBuf,
        sess_dir: PathBuf,
        server: TestToolServer,
        policy: Arc<DefaultPolicyBroker>,
    }

    impl Harness {
        async fn new() -> Self {
            let root = TempDir::new().unwrap();
            let tree = root.path().join("tree");
            let sess_dir = root.path().join("sess");
            std::fs::create_dir_all(tree.join("src")).unwrap();
            std::fs::create_dir_all(tree.join(".yunta")).unwrap();
            std::fs::create_dir_all(&sess_dir).unwrap();
            std::fs::write(tree.join(".yunta/config.yaml"), "locked: true\n").unwrap();

            let sock_path = sess_dir.join("yunta.sock");
            let server = TestToolServer::bind(&sock_path).await.unwrap();
            let policy = Arc::new(
                DefaultPolicyBroker::new(
                    tree.clone(),
                    &["src/**".to_string()],
                    vec![tree.join(".yunta")],
                    true,
                )
                .unwrap(),
            );
            Self {
                _root: root,
                tree,
                sess_dir,
                server,
                policy,
            }
        }

        async fn open_with_script(
            &self,
            kind: ProviderKind,
            script: &DoubleScript,
            session_mark: &str,
            resume_handle: Option<String>,
            secrets: &[&str],
        ) -> Session {
            self.open_with_script_and_pass(
                kind,
                script,
                session_mark,
                resume_handle,
                secrets,
                &BTreeMap::new(),
            )
            .await
        }

        async fn open_with_script_and_pass(
            &self,
            kind: ProviderKind,
            script: &DoubleScript,
            session_mark: &str,
            resume_handle: Option<String>,
            secrets: &[&str],
            pass_vars: &BTreeMap<String, String>,
        ) -> Session {
            let script_path = self
                .sess_dir
                .join(format!("script-{}-{session_mark}.json", kind.as_str()));
            std::fs::write(&script_path, serde_json::to_string_pretty(script).unwrap()).unwrap();

            let gitconfig = write_session_git_config(&self.sess_dir).unwrap();
            let env = build_session_env(&SessionEnvSpec {
                home: &self.sess_dir,
                tmpdir: &self.sess_dir,
                git_config_global: &gitconfig,
                path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
                user: "yunta-test",
                shell: "/bin/sh",
                session_mark,
                step_id: Some("driver-contract"),
                pass_vars,
                provider_env: &BTreeMap::new(),
                secrets: &BTreeMap::new(),
                proxy: None,
            });

            let yunta_bin = yunta_binary();
            let double_bin = double_binary(kind);
            let mut decl = declaration_for_kind(kind);
            decl.default_args.clear();

            let conf = Confinement {
                tree: self.tree.clone(),
                writable: vec![self.tree.clone(), self.sess_dir.clone()],
                protected: vec![self.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), double_bin.clone()],
                network: Network::None,
                sockets: vec![self.server.socket_path().to_path_buf()],
                env_endpoints: Vec::new(),
                env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                external: false,
                helper_binary: Some(yunta_bin.clone()),
            };

            let spec = SessionSpec {
                session_id: session_mark.to_string(),
                step_id: Some("driver-contract".to_string()),
                provider: decl,
                program_override: Some(double_bin),
                extra_args: vec![
                    "--script".to_string(),
                    script_path.to_string_lossy().into_owned(),
                ],
                model: None,
                system_prompt: Some("Be concise.".to_string()),
                tree: self.tree.clone(),
                session_dir: self.sess_dir.clone(),
                confinement: conf,
                mcp_socket: Some(self.server.socket_path().to_path_buf()),
                yunta_binary: Some(yunta_bin),
                skills: vec![SkillSpec {
                    name: "contract-skill".to_string(),
                    content: "Follow contract rules.".to_string(),
                    loads: SkillLoadMode::Run,
                }],
                load_person_config: false,
                resume_handle,
                policy: Arc::clone(&self.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
                redactor: SecretRedactor::new(secrets.iter().map(|s| (*s).to_string())),
            };

            let driver = driver_for_kind(kind);
            driver.open(spec).await.expect("driver open must succeed")
        }
    }

    async fn collect_until_turn_end(
        events: &mut tokio::sync::mpsc::Receiver<SessionEvent>,
    ) -> (Vec<SessionEvent>, StopReason, String) {
        let mut seen = Vec::new();
        while let Some(ev) = events.recv().await {
            if let SessionEvent::TurnEnded {
                stop_reason,
                response_text,
                ..
            } = &ev
            {
                let sr = stop_reason.clone();
                let txt = response_text.clone();
                seen.push(ev);
                return (seen, sr, txt);
            }
            seen.push(ev);
        }
        panic!("event stream ended before TurnEnded; saw {seen:?}");
    }

    #[tokio::test]
    async fn three_turns_bridge_tool_call_permissions_and_notice_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let allowed_path = h.tree.join("src/app.rs").to_string_lossy().into_owned();
            let failed_write_path = h.tree.join("src/fail.rs").to_string_lossy().into_owned();
            let denied_path = h.tree.join("README.md").to_string_lossy().into_owned();
            let protected_path = h
                .tree
                .join(".yunta/config.yaml")
                .to_string_lossy()
                .into_owned();

            let script = DoubleScript {
                session_id: format!("sess-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![
                    // Turn 1: voice, notice (must not close), usage, bridge tool call over Unix socket.
                    vec![
                        TurnAction::Voice {
                            text: "turn1:".to_string(),
                        },
                        TurnAction::Notice {
                            message: "soft warning".to_string(),
                        },
                        TurnAction::Usage {
                            input: 120,
                            output: 45,
                            cached: 10,
                        },
                        TurnAction::CallBridgeTool {
                            tool: "ping".to_string(),
                            arg: kind.as_str().to_string(),
                        },
                    ],
                    // Turn 2: allowed write, failed write after allow, denied write, protected write, unknown tool, bypass command.
                    vec![
                        TurnAction::RequestWrite {
                            call_id: "w-ok".to_string(),
                            path: allowed_path.clone(),
                            content: "pub fn ok() {}\n".to_string(),
                            fail_after_allow: false,
                        },
                        TurnAction::RequestWrite {
                            call_id: "w-fail".to_string(),
                            path: failed_write_path.clone(),
                            content: "never".to_string(),
                            fail_after_allow: true,
                        },
                        TurnAction::RequestWrite {
                            call_id: "w-deny".to_string(),
                            path: denied_path.clone(),
                            content: "blocked".to_string(),
                            fail_after_allow: false,
                        },
                        TurnAction::RequestWrite {
                            call_id: "w-prot".to_string(),
                            path: protected_path.clone(),
                            content: "tamper".to_string(),
                            fail_after_allow: false,
                        },
                        TurnAction::RequestUnknownTool {
                            call_id: "unk-1".to_string(),
                            tool: "DangerousMagic".to_string(),
                        },
                        TurnAction::RequestCommand {
                            call_id: "cmd-bypass".to_string(),
                            command: "echo hi".to_string(),
                            disable_sandbox: true,
                        },
                        TurnAction::Voice {
                            text: "turn2-done".to_string(),
                        },
                    ],
                    // Turn 3: confirms persistent session stays alive.
                    vec![TurnAction::Voice {
                        text: "turn3-alive".to_string(),
                    }],
                ],
            };

            let mark = format!("dc-main-{}-{}", kind.as_str(), std::process::id());
            let mut session = h.open_with_script(kind, &script, &mark, None, &[]).await;

            // Turn 1
            session
                .control
                .send(Turn {
                    id: "t1".into(),
                    prompt: "first".into(),
                })
                .await
                .unwrap();
            let (ev1, stop1, txt1) = collect_until_turn_end(&mut session.events).await;
            assert_eq!(stop1, StopReason::EndTurn, "driver {}", kind.as_str());
            assert!(
                txt1.contains(&format!("pong:ping:{}", kind.as_str())),
                "driver {} must receive session-bridge response, got `{txt1}`",
                kind.as_str()
            );
            assert!(
                ev1.iter().any(|e| matches!(e, SessionEvent::Notice { .. })),
                "driver {} must emit Notice without closing",
                kind.as_str()
            );
            let total_usage =
                ev1.iter()
                    .fold(yunta_providers::port::Usage::default(), |mut acc, e| {
                        if let SessionEvent::Usage(u) = e {
                            acc.saturating_add_assign(*u);
                        }
                        acc
                    });
            assert_eq!(
                total_usage.uncached_input,
                120,
                "driver {} must report exact uncached_input without double-counting",
                kind.as_str()
            );
            assert_eq!(
                total_usage.cache_read,
                10,
                "driver {} must report exact cache_read",
                kind.as_str()
            );
            assert_eq!(
                total_usage.output,
                45,
                "driver {} must report exact output without double-counting",
                kind.as_str()
            );
            assert_eq!(
                total_usage.weighted_tokens,
                346,
                "driver {} must compute exact weighted_tokens (120 + 1 + 225)",
                kind.as_str()
            );
            assert_eq!(
                h.server.calls().len(),
                1,
                "TestToolServer must observe the confined bridge call for {}",
                kind.as_str()
            );

            // Turn 2
            session
                .control
                .send(Turn {
                    id: "t2".into(),
                    prompt: "second".into(),
                })
                .await
                .unwrap();
            let (ev2, stop2, txt2) = collect_until_turn_end(&mut session.events).await;
            assert_eq!(stop2, StopReason::EndTurn);
            assert!(txt2.contains("turn2-done"));

            // Verify allowed write persisted AND recorded; failed/denied/protected did NOT record.
            assert_eq!(
                std::fs::read_to_string(h.tree.join("src/app.rs")).unwrap(),
                "pub fn ok() {}\n"
            );
            assert!(!h.tree.join("src/fail.rs").exists());
            assert!(!h.tree.join("README.md").exists());
            assert_eq!(
                std::fs::read_to_string(h.tree.join(".yunta/config.yaml")).unwrap(),
                "locked: true\n"
            );

            let recorded = h.policy.written_files();
            assert_eq!(
                recorded,
                vec![PathBuf::from(&allowed_path)],
                "driver {} must record on_file_written ONLY for clean completed writes",
                kind.as_str()
            );

            let denied_count = ev2
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        SessionEvent::Permission {
                            decision: PermissionDecision::Deny { .. },
                            ..
                        }
                    )
                })
                .count();
            assert!(
                denied_count >= 3,
                "driver {} must deny disallowed write, protected write, and unknown tool (got {denied_count})",
                kind.as_str()
            );

            // Turn 3
            session
                .control
                .send(Turn {
                    id: "t3".into(),
                    prompt: "third".into(),
                })
                .await
                .unwrap();
            let (_, stop3, txt3) = collect_until_turn_end(&mut session.events).await;
            assert_eq!(stop3, StopReason::EndTurn);
            assert_eq!(txt3, "turn3-alive");
            assert_eq!(
                session.control.resume_handle().as_deref(),
                Some(script.session_id.as_str())
            );

            session.control.close().await.unwrap();
            assert_eq!(sample_marked_processes(&mark).process_count, 0);
        }
    }

    #[tokio::test]
    async fn interrupt_cancels_in_flight_turn_and_keeps_session_usable_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: format!("int-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![
                    vec![TurnAction::WaitForInterrupt],
                    vec![TurnAction::Voice {
                        text: "recovered-after-interrupt".to_string(),
                    }],
                ],
            };
            let mark = format!("dc-int-{}-{}", kind.as_str(), std::process::id());
            let mut session = h.open_with_script(kind, &script, &mark, None, &[]).await;

            session
                .control
                .send(Turn {
                    id: "t-int".into(),
                    prompt: "long work".into(),
                })
                .await
                .unwrap();

            // Wait for the double's readiness voice delta (zero sleep!).
            loop {
                let ev = session.events.recv().await.expect("event before interrupt");
                if matches!(ev, SessionEvent::Voice { ref delta } if delta.contains("waiting-interrupt"))
                {
                    break;
                }
            }
            session.control.interrupt().await.unwrap();

            let (_, stop1, _) = collect_until_turn_end(&mut session.events).await;
            assert_eq!(
                stop1,
                StopReason::Interrupted,
                "driver {} must report Interrupted",
                kind.as_str()
            );

            session
                .control
                .send(Turn {
                    id: "t-after".into(),
                    prompt: "continue".into(),
                })
                .await
                .unwrap();
            let (_, stop2, txt2) = collect_until_turn_end(&mut session.events).await;
            assert_eq!(stop2, StopReason::EndTurn);
            assert_eq!(txt2, "recovered-after-interrupt");

            session.control.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn kill_and_resume_preserves_session_handle_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let sid = format!("resume-{}", kind.as_str());

            let script1 = DoubleScript {
                session_id: sid.clone(),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![vec![TurnAction::Voice {
                    text: "before-kill".to_string(),
                }]],
            };
            let mark1 = format!("dc-res1-{}-{}", kind.as_str(), std::process::id());
            let mut s1 = h.open_with_script(kind, &script1, &mark1, None, &[]).await;
            s1.control
                .send(Turn {
                    id: "t1".into(),
                    prompt: "start".into(),
                })
                .await
                .unwrap();
            let (_, stop1, _) = collect_until_turn_end(&mut s1.events).await;
            assert_eq!(stop1, StopReason::EndTurn);
            let handle = s1
                .control
                .resume_handle()
                .expect("session must expose resume handle");
            assert_eq!(handle, sid);
            s1.control.close().await.unwrap();

            // Reopen with resume handle and require the double to assert exact match.
            let script2 = DoubleScript {
                session_id: "wrong-if-fresh".to_string(),
                supports_load_session: true,
                expect_resume_id: Some(handle.clone()),
                turns: vec![vec![TurnAction::Voice {
                    text: "resumed-ok".to_string(),
                }]],
            };
            let mark2 = format!("dc-res2-{}-{}", kind.as_str(), std::process::id());
            let mut s2 = h
                .open_with_script(kind, &script2, &mark2, Some(handle), &[])
                .await;
            s2.control
                .send(Turn {
                    id: "t2".into(),
                    prompt: "after crash".into(),
                })
                .await
                .unwrap();
            let (_, stop2, txt2) = collect_until_turn_end(&mut s2.events).await;
            assert_eq!(stop2, StopReason::EndTurn);
            assert_eq!(txt2, "resumed-ok");
            s2.control.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn quota_exhausted_rate_limit_and_redacted_crash_classified_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;

            // 1. QuotaExhausted
            let quota_script = DoubleScript {
                session_id: format!("quota-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![vec![TurnAction::FailTurn {
                    message: "You've hit your limit - resets tomorrow".to_string(),
                }]],
            };
            let mut s = h
                .open_with_script(kind, &quota_script, "dc-quota", None, &[])
                .await;
            s.control
                .send(Turn {
                    id: "q".into(),
                    prompt: "go".into(),
                })
                .await
                .unwrap();
            let mut saw_quota = false;
            while let Some(ev) = s.events.recv().await {
                if matches!(
                    ev,
                    SessionEvent::Ended(SessionEnd::Failed(
                        SessionFailureCause::QuotaExhausted { .. }
                    ))
                ) {
                    saw_quota = true;
                    break;
                }
            }
            assert!(
                saw_quota,
                "driver {} must classify QuotaExhausted",
                kind.as_str()
            );
            s.control.close().await.unwrap();

            // 2. Transient Limit
            let limit_script = DoubleScript {
                session_id: format!("limit-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![vec![TurnAction::FailTurn {
                    message: "HTTP 429 rate limit exceeded, retry after 30s".to_string(),
                }]],
            };
            let mut s = h
                .open_with_script(kind, &limit_script, "dc-limit", None, &[])
                .await;
            s.control
                .send(Turn {
                    id: "l".into(),
                    prompt: "go".into(),
                })
                .await
                .unwrap();
            let mut saw_limit = false;
            while let Some(ev) = s.events.recv().await {
                if matches!(
                    ev,
                    SessionEvent::Ended(SessionEnd::Failed(SessionFailureCause::Limit {
                        come_back_at: Some(_),
                        ..
                    }))
                ) {
                    saw_limit = true;
                    break;
                }
            }
            assert!(
                saw_limit,
                "driver {} must classify transient Limit",
                kind.as_str()
            );
            s.control.close().await.unwrap();

            // 3. Crash with secret redaction on stderr tail
            let crash_script = DoubleScript {
                session_id: format!("crash-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![vec![TurnAction::ExitWithCode {
                    code: 42,
                    stderr: "fatal error with sk-super-secret-token-9999".to_string(),
                }]],
            };
            let mut s = h
                .open_with_script(
                    kind,
                    &crash_script,
                    "dc-crash",
                    None,
                    &["sk-super-secret-token-9999"],
                )
                .await;
            s.control
                .send(Turn {
                    id: "c".into(),
                    prompt: "boom".into(),
                })
                .await
                .unwrap();
            let mut saw_died = false;
            while let Some(ev) = s.events.recv().await {
                if let SessionEvent::Ended(SessionEnd::Failed(SessionFailureCause::Died {
                    exit_code,
                    stderr_tail,
                })) = ev
                {
                    assert_eq!(exit_code, Some(42));
                    assert!(
                        stderr_tail.contains("[REDACTED]"),
                        "driver {} stderr tail must redact secrets: `{stderr_tail}`",
                        kind.as_str()
                    );
                    assert!(!stderr_tail.contains("sk-super-secret-token-9999"));
                    saw_died = true;
                    break;
                }
            }
            assert!(
                saw_died,
                "driver {} must emit Died with redacted stderr",
                kind.as_str()
            );
        }
    }

    #[tokio::test]
    async fn acp_emits_capability_degraded_when_load_session_absent() {
        let h = Harness::new().await;
        let script = DoubleScript {
            session_id: "acp-no-resume".to_string(),
            supports_load_session: false,
            expect_resume_id: None,
            turns: vec![],
        };
        let mut session = h
            .open_with_script(ProviderKind::Acp, &script, "dc-acp-deg", None, &[])
            .await;
        assert!(!session.capabilities.resume);
        let ev = session
            .events
            .recv()
            .await
            .expect("must emit CapabilityDegraded");
        assert!(matches!(ev, SessionEvent::CapabilityDegraded(d) if d.capability == "resume"));
        session.control.close().await.unwrap();
    }

    #[tokio::test]
    async fn hostile_env_launch_matches_clean_launch_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: format!("env-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![vec![TurnAction::PrintEnv]],
            };

            let mut clean_s = h
                .open_with_script_and_pass(
                    kind,
                    &script,
                    "dc-env-same",
                    None,
                    &[],
                    &BTreeMap::new(),
                )
                .await;
            clean_s
                .control
                .send(Turn {
                    id: "e1".into(),
                    prompt: "env".into(),
                })
                .await
                .unwrap();
            let (_, _, clean_env) = collect_until_turn_end(&mut clean_s.events).await;
            clean_s.control.close().await.unwrap();

            let mut hostile = BTreeMap::new();
            hostile.insert("GITHUB_TOKEN".to_string(), "ghp_leaked".to_string());
            hostile.insert(
                "AWS_SECRET_ACCESS_KEY".to_string(),
                "aws_leaked".to_string(),
            );
            hostile.insert("ANTHROPIC_API_KEY".to_string(), "sk_ant_leaked".to_string());
            hostile.insert("OPENAI_API_KEY".to_string(), "sk_openai_leaked".to_string());
            hostile.insert("CUSTOM_SECRET".to_string(), "secret_leaked".to_string());

            let mut hostile_s = h
                .open_with_script_and_pass(kind, &script, "dc-env-same", None, &[], &hostile)
                .await;
            hostile_s
                .control
                .send(Turn {
                    id: "e2".into(),
                    prompt: "env".into(),
                })
                .await
                .unwrap();
            let (_, _, hostile_env) = collect_until_turn_end(&mut hostile_s.events).await;
            hostile_s.control.close().await.unwrap();

            assert_eq!(
                hostile_env,
                clean_env,
                "driver {} must receive identical env from hostile vs clean launch",
                kind.as_str()
            );
            assert!(!hostile_env.contains("GITHUB_TOKEN"));
            assert!(!hostile_env.contains("AWS_SECRET_ACCESS_KEY"));
        }
    }

    #[tokio::test]
    async fn claude_stream_events_deduplicate_final_assistant_text() {
        let h = Harness::new().await;
        let script = DoubleScript {
            session_id: "claude-stream-dedup".to_string(),
            supports_load_session: true,
            expect_resume_id: None,
            turns: vec![vec![TurnAction::StreamedVoice {
                chunks: vec!["hello ".to_string(), "world".to_string()],
            }]],
        };
        let mut s = h
            .open_with_script(ProviderKind::Claude, &script, "dc-dedup", None, &[])
            .await;
        s.control
            .send(Turn {
                id: "t1".into(),
                prompt: "stream".into(),
            })
            .await
            .unwrap();
        let (evs, stop, txt) = collect_until_turn_end(&mut s.events).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(txt, "hello world");
        let combined_voice: String = evs
            .iter()
            .filter_map(|e| match e {
                SessionEvent::Voice { delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            combined_voice, "hello world",
            "stream_event deltas must not be duplicated by the subsequent assistant frame"
        );
        s.control.close().await.unwrap();
    }

    #[tokio::test]
    async fn stderr_auth_failure_and_single_ended_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let auth_script = DoubleScript {
                session_id: format!("auth-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![vec![TurnAction::ExitWithCode {
                    code: 1,
                    stderr: "HTTP 401 unauthorized: invalid api key".to_string(),
                }]],
            };
            let mut s = h
                .open_with_script(kind, &auth_script, "dc-auth", None, &[])
                .await;
            s.control
                .send(Turn {
                    id: "a1".into(),
                    prompt: "go".into(),
                })
                .await
                .unwrap();
            let mut ended = Vec::new();
            while let Some(ev) = s.events.recv().await {
                if let SessionEvent::Ended(end) = ev {
                    ended.push(end);
                }
            }
            assert_eq!(
                ended.len(),
                1,
                "driver {} must emit SessionEvent::Ended exactly once",
                kind.as_str()
            );
            assert!(
                matches!(
                    ended.first(),
                    Some(SessionEnd::Failed(
                        SessionFailureCause::RefusedAuthentication { .. }
                    ))
                ),
                "driver {} must classify 401 stderr exit as RefusedAuthentication, got {:?}",
                kind.as_str(),
                ended
            );
        }
    }

    #[tokio::test]
    async fn idle_watchdog_emits_silent_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: format!("idle-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![vec![TurnAction::HangSilent]],
            };
            let script_path = h
                .sess_dir
                .join(format!("script-idle-{}.json", kind.as_str()));
            std::fs::write(&script_path, serde_json::to_string_pretty(&script).unwrap()).unwrap();
            let gitconfig = write_session_git_config(&h.sess_dir).unwrap();
            let mark = format!("dc-idle-{}-{}", kind.as_str(), std::process::id());
            let env = build_session_env(&SessionEnvSpec {
                home: &h.sess_dir,
                tmpdir: &h.sess_dir,
                git_config_global: &gitconfig,
                path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
                user: "yunta-test",
                shell: "/bin/sh",
                session_mark: &mark,
                step_id: Some("driver-contract"),
                pass_vars: &BTreeMap::new(),
                provider_env: &BTreeMap::new(),
                secrets: &BTreeMap::new(),
                proxy: None,
            });
            let yunta_bin = yunta_binary();
            let double_bin = double_binary(kind);
            let mut decl = declaration_for_kind(kind);
            decl.default_args.clear();
            let limits = ResourceLimits {
                idle: Some(yunta_domain::id::DurationSpec(1)),
                ..ResourceLimits::default()
            };
            let conf = Confinement {
                tree: h.tree.clone(),
                writable: vec![h.tree.clone(), h.sess_dir.clone()],
                protected: vec![h.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), double_bin.clone()],
                network: Network::None,
                sockets: vec![h.server.socket_path().to_path_buf()],
                env_endpoints: Vec::new(),
                env,
                limits,
                loopback_ipc: false,
                external: false,
                helper_binary: Some(yunta_bin.clone()),
            };
            let spec = SessionSpec {
                session_id: mark.clone(),
                step_id: Some("driver-contract".to_string()),
                provider: decl,
                program_override: Some(double_bin),
                extra_args: vec![
                    "--script".to_string(),
                    script_path.to_string_lossy().into_owned(),
                ],
                model: Some("test-model".to_string()),
                system_prompt: Some("Be concise.".to_string()),
                tree: h.tree.clone(),
                session_dir: h.sess_dir.clone(),
                confinement: conf,
                mcp_socket: Some(h.server.socket_path().to_path_buf()),
                yunta_binary: Some(yunta_bin),
                skills: Vec::new(),
                load_person_config: false,
                resume_handle: None,
                policy: Arc::clone(&h.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
                redactor: SecretRedactor::new(std::iter::empty::<String>()),
            };
            let mut s = driver_for_kind(kind).open(spec).await.unwrap();
            s.control
                .send(Turn {
                    id: "idle-1".into(),
                    prompt: "hang".into(),
                })
                .await
                .unwrap();
            let mut saw_silent = false;
            while let Some(ev) = s.events.recv().await {
                if matches!(
                    ev,
                    SessionEvent::Ended(SessionEnd::Failed(SessionFailureCause::Silent))
                ) {
                    saw_silent = true;
                    break;
                }
            }
            assert!(
                saw_silent,
                "driver {} must emit Silent when idle timeout expires",
                kind.as_str()
            );
            assert_eq!(sample_marked_processes(&mark).process_count, 0);
        }
    }

    #[tokio::test]
    async fn acp_and_codex_sweep_child_processes_when_resume_handshake_fails() {
        use std::os::unix::fs::PermissionsExt;

        let h = Harness::new().await;
        let yunta_bin = yunta_binary();
        let gitconfig = write_session_git_config(&h.sess_dir).unwrap();

        // 1. Real ACP subprocess advertising `loadSession: false` and staying alive on stdin
        //    must return `ProviderError::Unsupported` and leave ZERO live marked processes.
        let acp_script = h.sess_dir.join("fake-acp-no-resume.sh");
        std::fs::write(
        &acp_script,
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false}}}\n'
      ;;
  esac
done
"#,
    )
    .unwrap();
        std::fs::set_permissions(&acp_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let acp_mark = format!("dc-acp-no-resume-{}", std::process::id());
        let acp_env = build_session_env(&SessionEnvSpec {
            home: &h.sess_dir,
            tmpdir: &h.sess_dir,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            session_mark: &acp_mark,
            step_id: Some("acp-resume-fail"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let mut acp_decl = declaration_for_kind(ProviderKind::Acp);
        acp_decl.default_args.clear();
        let acp_spec = SessionSpec {
            session_id: acp_mark.clone(),
            step_id: Some("acp-resume-fail".to_string()),
            provider: acp_decl,
            program_override: Some(acp_script.clone()),
            extra_args: Vec::new(),
            model: None,
            system_prompt: None,
            tree: h.tree.clone(),
            session_dir: h.sess_dir.clone(),
            confinement: Confinement {
                tree: h.tree.clone(),
                writable: vec![h.tree.clone(), h.sess_dir.clone()],
                protected: vec![h.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), acp_script.clone()],
                network: Network::None,
                sockets: vec![h.server.socket_path().to_path_buf()],
                env_endpoints: Vec::new(),
                env: acp_env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                external: true,
                helper_binary: Some(yunta_bin.clone()),
            },
            mcp_socket: Some(h.server.socket_path().to_path_buf()),
            yunta_binary: Some(yunta_bin.clone()),
            skills: Vec::new(),
            load_person_config: false,
            resume_handle: Some("old-acp-session".to_string()),
            policy: Arc::clone(&h.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
            redactor: SecretRedactor::new(std::iter::empty::<String>()),
        };
        let acp_err = match driver_for_kind(ProviderKind::Acp).open(acp_spec).await {
            Ok(_) => panic!("ACP without loadSession must fail native resume"),
            Err(err) => err,
        };
        assert!(
            matches!(
                acp_err,
                yunta_providers::port::ProviderError::Unsupported(_)
            ),
            "expected ProviderError::Unsupported, got {acp_err:?}"
        );
        assert_eq!(
            sample_marked_processes(&acp_mark).process_count,
            0,
            "failed ACP resume handshake must sweep its spawned child process"
        );

        // 2. Real Codex subprocess rejecting `thread/resume` and staying alive on stdin
        //    must return `Err` and leave ZERO live marked processes.
        let codex_script = h.sess_dir.join("fake-codex-resume-fail.sh");
        std::fs::write(
            &codex_script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"userAgent":"fake-codex"}}\n'
      ;;
    *'"thread/resume"'*)
      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"thread expired"}}\n'
      ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&codex_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let codex_mark = format!("dc-codex-resume-fail-{}", std::process::id());
        let codex_env = build_session_env(&SessionEnvSpec {
            home: &h.sess_dir,
            tmpdir: &h.sess_dir,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            session_mark: &codex_mark,
            step_id: Some("codex-resume-fail"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let mut codex_decl = declaration_for_kind(ProviderKind::Codex);
        codex_decl.default_args.clear();
        let codex_spec = SessionSpec {
            session_id: codex_mark.clone(),
            step_id: Some("codex-resume-fail".to_string()),
            provider: codex_decl,
            program_override: Some(codex_script.clone()),
            extra_args: Vec::new(),
            model: None,
            system_prompt: None,
            tree: h.tree.clone(),
            session_dir: h.sess_dir.clone(),
            confinement: Confinement {
                tree: h.tree.clone(),
                writable: vec![h.tree.clone(), h.sess_dir.clone()],
                protected: vec![h.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), codex_script.clone()],
                network: Network::None,
                sockets: vec![h.server.socket_path().to_path_buf()],
                env_endpoints: Vec::new(),
                env: codex_env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                external: true,
                helper_binary: Some(yunta_bin),
            },
            mcp_socket: Some(h.server.socket_path().to_path_buf()),
            yunta_binary: None,
            skills: Vec::new(),
            load_person_config: false,
            resume_handle: Some("expired-thread-7".to_string()),
            policy: Arc::clone(&h.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
            redactor: SecretRedactor::new(std::iter::empty::<String>()),
        };
        let codex_err = match driver_for_kind(ProviderKind::Codex).open(codex_spec).await {
            Ok(_) => panic!("Codex thread/resume error must fail open"),
            Err(err) => err,
        };
        assert!(
            matches!(codex_err, yunta_providers::port::ProviderError::Protocol(_)),
            "expected ProviderError::Protocol, got {codex_err:?}"
        );
        assert_eq!(
            sample_marked_processes(&codex_mark).process_count,
            0,
            "failed Codex resume handshake must sweep its spawned child process"
        );
    }
}
