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
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};

    use tempfile::TempDir;
    use yunta_domain::config::{
        Config, ConfigScope, KnownCli, LoadsPolicy, ProviderConfig, SecretSource,
    };
    use yunta_domain::id::{ProviderId, SecretName, Timestamp};
    use yunta_domain::launch::SandboxBackend;
    use yunta_domain::model::{Model, ProviderModels};
    use yunta_domain::quota::QuotaReading;
    use yunta_domain::session_model::RelayCause;
    use yunta_domain::spend::{TokenTotals, Usd};
    use yunta_providers::declaration::{builtin_declarations, ProviderDeclaration, ProviderKind};
    use yunta_providers::driver_for_kind;
    use yunta_providers::launch::{
        check_provider, derive_launch, resolve_provider, LaunchSite, ProviderLaunch,
        ProviderRequest, ResolvedProvider, StateAccess,
    };
    use yunta_providers::model_list::{list_models, NoList};
    use yunta_providers::port::{
        DefaultPolicyBroker, ModelReport, ModelUsage, PermissionDecision, PolicyBroker, Session,
        SessionEnd, SessionEvent, SessionFailureCause, SessionSpec, StopReason, Turn, TurnUsage,
        WhenFlagged,
    };
    use yunta_providers::quota::{read_quota, NoAnswer};
    use yunta_providers::skills::{SkillLoadMode, SkillSpec};
    use yunta_sandbox::ca_bundle::CaBundle;
    use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};
    use yunta_sandbox::env::{
        build_session_env, write_session_git_config, SecretRedactor, SessionEnvSpec,
    };
    use yunta_sandbox::host_paths::HostPaths;
    use yunta_sandbox::process::{sample_marked_processes, ProcessMark};
    use yunta_testkit::models::DoubleModel;
    use yunta_testkit::quota::{DoubleWindow, Lasts, RESETS_AT};
    use yunta_testkit::script::{list_refusal, DoubleScript, ModelListAnswer, TurnAction};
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
                .args(["build", "--quiet", "-p", "yunta", "--bin", "yunta"])
                .status()
                .expect("cargo build -p yunta --bin yunta");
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
        builtin_declarations()
            .into_iter()
            .find(|decl| decl.kind == kind)
            .expect("driver has a registered provider")
    }

    struct Harness {
        /// Whether Codex launches with a key of its own, and not with the login of its home. A
        /// session refreshes that login, which `bwrap` cannot let it do, so then the box is the one
        /// around Yunta.
        gives_codex_a_key: bool,
        _root: TempDir,
        tree: PathBuf,
        sess_dir: PathBuf,
        server: TestToolServer,
        policy: Arc<DefaultPolicyBroker>,
        /// The account the provider launches as, apart from the box's own `HOME`.
        host_paths: HostPaths,
        data_dir: PathBuf,
        conversation_dir: PathBuf,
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
            let host_paths = yunta_testkit::host::host_paths(root.path().join("home"));
            let data_dir = root.path().join("data");
            let conversation_dir = root.path().join("conversation");
            std::fs::create_dir_all(&data_dir).unwrap();
            Self {
                gives_codex_a_key: true,
                _root: root,
                tree,
                sess_dir,
                server,
                policy,
                host_paths,
                data_dir,
                conversation_dir,
            }
        }

        /// What a local session hands the driver for `kind` running `program` with `args`, as
        /// `providers.<id>.command` names them, in `conf`, the box the test built: the value
        /// resolves the provider and derives the launch. With `gives_codex_a_key`, Codex runs on a
        /// key Yunta hands it in `OPENAI_API_KEY`, as a session with `providers.codex.secrets`
        /// does, so it needs no login.
        fn launch(
            &self,
            kind: ProviderKind,
            program: PathBuf,
            args: Vec<String>,
            mut conf: Confinement,
        ) -> (ResolvedProvider, ProviderLaunch) {
            let decl = declaration_for_kind(kind);
            let provider = ProviderId::parse(&decl.id).unwrap();
            let mut command = vec![program.to_string_lossy().into_owned()];
            command.extend(args);
            let mut pcfg = ProviderConfig {
                cli: decl.builtin,
                acp: Vec::new(),
                command,
                hosts: Vec::new(),
                env: BTreeMap::new(),
                secrets: BTreeMap::new(),
                gateway: None,
                loads: None,
                source_scope: Some(ConfigScope::Person),
            };
            let mut config = Config::default();
            if kind == ProviderKind::Codex && self.gives_codex_a_key {
                let secret = SecretName::parse("DRIVER_CONTRACT_KEY").unwrap();
                pcfg.secrets
                    .insert("OPENAI_API_KEY".to_string(), secret.clone());
                config
                    .host
                    .secrets
                    .insert(secret, SecretSource::Env("DRIVER_CONTRACT_KEY".to_string()));
                conf.env.insert(
                    "OPENAI_API_KEY".to_string(),
                    "driver-contract-key".to_string(),
                );
            }
            config.host.providers.insert(provider.clone(), pcfg);
            let request = ProviderRequest {
                provider: &provider,
                config: &config,
                loads: LoadsPolicy::Run,
                state_access: StateAccess::ReadWrite,
                host_paths: &self.host_paths,
                data_dir: &self.data_dir,
                backend: SandboxBackend::on_host(conf.external).unwrap(),
                remote: false,
                policy: None,
                denied_loopback_ports: &[],
                builtin_gateway: None,
                ca_bundle: CaBundle::default(),
            };
            assert!(check_provider(&request).unwrap().is_none());
            let resolved = resolve_provider(&request, None).unwrap();
            let launch = derive_launch(
                &resolved,
                LaunchSite {
                    confinement: conf,
                    conversation_dir: &self.conversation_dir,
                    run_token: None,
                },
            )
            .unwrap();
            (resolved, launch)
        }

        async fn open_with_script(
            &self,
            kind: ProviderKind,
            script: &DoubleScript,
            process_mark: &ProcessMark,
            resume_handle: Option<String>,
            secrets: &[&str],
        ) -> Session {
            self.open_with_script_and_pass(
                kind,
                script,
                process_mark,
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
            process_mark: &ProcessMark,
            resume_handle: Option<String>,
            secrets: &[&str],
            pass_vars: &BTreeMap<String, String>,
        ) -> Session {
            self.open_with_options(
                kind,
                script,
                process_mark,
                resume_handle,
                secrets,
                pass_vars,
                None,
                None,
            )
            .await
        }

        #[allow(clippy::too_many_arguments)]
        async fn open_with_options(
            &self,
            kind: ProviderKind,
            script: &DoubleScript,
            process_mark: &ProcessMark,
            resume_handle: Option<String>,
            secrets: &[&str],
            pass_vars: &BTreeMap<String, String>,
            model: Option<String>,
            effort: Option<String>,
        ) -> Session {
            let spec = self.session_spec(
                kind,
                script,
                process_mark,
                resume_handle,
                secrets,
                pass_vars,
                model,
                effort,
            );
            driver_for_kind(kind)
                .open(spec)
                .await
                .expect("driver open must succeed")
        }

        #[allow(clippy::too_many_arguments)]
        fn session_spec(
            &self,
            kind: ProviderKind,
            script: &DoubleScript,
            process_mark: &ProcessMark,
            resume_handle: Option<String>,
            secrets: &[&str],
            pass_vars: &BTreeMap<String, String>,
            model: Option<String>,
            effort: Option<String>,
        ) -> SessionSpec {
            let script_path = self
                .sess_dir
                .join(format!("script-{}-{process_mark}.json", kind.as_str()));
            std::fs::write(&script_path, serde_json::to_string_pretty(script).unwrap()).unwrap();

            let conf = self.session_box(kind, process_mark, pass_vars);
            self.spec_with(
                kind,
                double_binary(kind),
                vec![
                    "--script".to_string(),
                    script_path.to_string_lossy().into_owned(),
                ],
                conf,
                process_mark,
                resume_handle,
                secrets,
                model,
                effort,
            )
        }

        /// The box a session builds for the tree and the session before the provider's grants.
        fn session_box(
            &self,
            kind: ProviderKind,
            process_mark: &ProcessMark,
            pass_vars: &BTreeMap<String, String>,
        ) -> Confinement {
            let gitconfig = write_session_git_config(&self.sess_dir).unwrap();
            let env = build_session_env(&SessionEnvSpec {
                home: &self.sess_dir,
                tmpdir: &self.sess_dir,
                git_config_global: &gitconfig,
                path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
                user: "yunta-test",
                shell: "/bin/sh",
                process_mark,
                step_id: Some("driver-contract"),
                pass_vars,
                provider_env: &BTreeMap::new(),
                secrets: &BTreeMap::new(),
                proxy: None,
            });
            let yunta_bin = yunta_binary();
            Confinement {
                tree: self.tree.clone(),
                writable: vec![self.tree.clone(), self.sess_dir.clone()],
                protected: vec![self.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), double_binary(kind)],
                network: Network::None,
                sockets: vec![self.server.socket_path().to_path_buf()],
                system: Vec::new(),
                env_endpoints: Vec::new(),
                env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                denied_loopback_ports: Vec::new(),
                pinned_loopback: Vec::new(),
                readonly_file_overlays: Vec::new(),
                replaceable: Vec::new(),
                session_dir: Some(self.sess_dir.clone()),
                cache_templates: None,
                tools_home: None,
                marker_dir: None,
                external: !self.gives_codex_a_key,
                helper_binary: Some(yunta_bin),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn spec_with(
            &self,
            kind: ProviderKind,
            program: PathBuf,
            args: Vec<String>,
            conf: Confinement,
            process_mark: &ProcessMark,
            resume_handle: Option<String>,
            secrets: &[&str],
            model: Option<String>,
            effort: Option<String>,
        ) -> SessionSpec {
            let (provider, launch) = self.launch(kind, program, args, conf);
            SessionSpec {
                when_flagged: WhenFlagged::CliChooses,
                process_mark: process_mark.clone(),
                step_id: Some("driver-contract".to_string()),
                provider,
                launch,
                model,
                effort,
                system_prompt: Some("Be concise.".to_string()),
                tree: self.tree.clone(),
                session_dir: self.sess_dir.clone(),
                mcp_socket: Some(self.server.socket_path().to_path_buf()),
                yunta_binary: Some(yunta_binary()),
                skills: vec![SkillSpec {
                    name: "contract-skill".to_string(),
                    content: "Follow contract rules.".to_string(),
                    loads: SkillLoadMode::Run,
                }],
                reading_tools: Vec::new(),
                resume_handle,
                already_counted: Vec::new(),
                policy: Arc::clone(&self.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
                redactor: SecretRedactor::new(secrets.iter().map(|s| (*s).to_string())),
            }
        }
    }

    /// Uncached input, written to the cache, read from it, and output.
    fn tokens_of([uncached_input, cache_write, cache_read, output]: [u64; 4]) -> TokenTotals {
        TokenTotals {
            uncached_input,
            cache_write,
            cache_read,
            output,
            ..TokenTotals::default()
        }
    }

    /// What the requests of a turn added up to while it ran.
    fn tokens_while_it_ran(events: &[SessionEvent]) -> TokenTotals {
        let requests = events.iter().filter_map(|event| match event {
            SessionEvent::Usage(used) => Some(used.tokens),
            _ => None,
        });
        requests.fold(TokenTotals::default(), TokenTotals::plus)
    }

    /// What the end of a turn says it used.
    fn turn_usage(events: &[SessionEvent]) -> TurnUsage {
        match events.last() {
            Some(SessionEvent::TurnEnded {
                usage: Some(usage), ..
            }) => usage.clone(),
            other => panic!("the turn says nothing of what it used: {other:?}"),
        }
    }

    fn tokens_of_turn(turn: &TurnUsage) -> TokenTotals {
        let models = turn.models.iter().map(|used| used.tokens);
        models.fold(TokenTotals::default(), TokenTotals::plus)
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

    /// Reached by: `crates/providers/src/claude.rs`, `crates/providers/src/codex.rs`, `crates/providers/src/acp.rs`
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
                        TurnAction::StreamedVoice {
                            chunks: vec!["check protected-".into(), "token".into()],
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
                ..DoubleScript::default()
            };

            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-main-{}-{}", kind.as_str(), std::process::id()),
            );
            let mut session = h
                .open_with_script(kind, &script, &mark, None, &["protected-token"])
                .await;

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
            let used = tokens_of([120, 0, 10, 45]);
            assert_eq!(tokens_while_it_ran(&ev1), used, "driver {}", kind.as_str());
            let turn = turn_usage(&ev1);
            assert_eq!(tokens_of_turn(&turn), used, "driver {}", kind.as_str());
            assert!(!turn.uncertain, "driver {}: {turn:?}", kind.as_str());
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
            use yunta_providers::port::ToolPhase;
            let mut before = String::new();
            let mut command = None;
            let mut output = None;
            for event in &ev2 {
                match event {
                    SessionEvent::Voice { delta } if command.is_none() => before.push_str(delta),
                    SessionEvent::ToolActivity {
                        call_id,
                        phase,
                        details,
                        ..
                    } if call_id == "cmd-bypass" => match phase {
                        ToolPhase::Started => command = details.command.as_deref(),
                        ToolPhase::Finished { .. } => output = details.result.as_deref(),
                        ToolPhase::Updated => {}
                    },
                    _ => {}
                }
            }
            assert_eq!(command, Some("echo hi"), "{kind:?}: {ev2:?}");
            assert!(
                matches!(output, Some("ran" | "denied")),
                "{kind:?}: {ev2:?}"
            );
            assert!(before.ends_with("check [REDACTED]"), "{kind:?}: {before:?}");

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

    /// Every CLI counts in its own way, one of them the whole conversation, and each turn is
    /// told as what it used, by the model that answered.
    ///
    /// Reached by: `crates/providers/src/claude/usage.rs`, `crates/providers/src/codex/usage.rs`, `crates/providers/src/acp/usage.rs`
    #[tokio::test]
    async fn each_turn_says_what_it_used_and_nothing_of_the_ones_before() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let request = |input: u64, output: u64, cached: u64| TurnAction::Usage {
                input,
                output,
                cached,
            };
            let script = DoubleScript {
                resolved_model: Some("model-9".to_string()),
                turns: vec![
                    vec![request(100, 10, 0), request(20, 5, 100)],
                    vec![request(30, 7, 120)],
                ],
                ..DoubleScript::default()
            };
            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-use-{}-{}", kind.as_str(), std::process::id()),
            );
            let mut session = h.open_with_script(kind, &script, &mark, None, &[]).await;
            for (turn, tokens, micros) in [
                ("t1", tokens_of([120, 0, 100, 15]), 2350),
                ("t2", tokens_of([30, 0, 120, 7]), 1570),
            ] {
                session
                    .control
                    .send(Turn {
                        id: turn.into(),
                        prompt: "work".into(),
                    })
                    .await
                    .unwrap();
                let (events, ..) = collect_until_turn_end(&mut session.events).await;
                assert_eq!(tokens_while_it_ran(&events), tokens, "{kind:?} {turn}");
                let used = ModelUsage {
                    model: Some("model-9".to_string()),
                    tokens,
                    // Only Claude Code says what it costs.
                    reported: (kind == ProviderKind::Claude).then(|| Usd::from_micros(micros)),
                };
                let said = turn_usage(&events);
                assert_eq!(said.models, [used], "{kind:?} {turn}");
                assert!(!said.uncertain, "{kind:?} {turn}");
            }
            session.control.close().await.unwrap();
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
                    vec![
                        TurnAction::Usage {
                            input: 35,
                            output: 0,
                            cached: 0,
                        },
                        TurnAction::WaitForInterrupt,
                    ],
                    vec![TurnAction::Voice {
                        text: "recovered-after-interrupt".to_string(),
                    }],
                ],
                ..DoubleScript::default()
            };
            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-int-{}-{}", kind.as_str(), std::process::id()),
            );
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

            let (ended, stop1, _) = collect_until_turn_end(&mut session.events).await;
            if kind == ProviderKind::Codex {
                assert!(
                    matches!(ended.last(), Some(SessionEvent::TurnEnded {usage: Some(u), ..}) if tokens_of_turn(u).uncached_input == 35 && !u.uncertain),
                    "{ended:?}"
                );
            }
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
                ..DoubleScript::default()
            };
            let mark1 = ProcessMark::new(
                &h.data_dir,
                &format!("dc-res1-{}-{}", kind.as_str(), std::process::id()),
            );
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
                ..DoubleScript::default()
            };
            let mark2 = ProcessMark::new(
                &h.data_dir,
                &format!("dc-res2-{}-{}", kind.as_str(), std::process::id()),
            );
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
                ..DoubleScript::default()
            };
            let mut s = h
                .open_with_script(
                    kind,
                    &quota_script,
                    &ProcessMark::new(&h.data_dir, "dc-quota"),
                    None,
                    &[],
                )
                .await;
            s.control
                .send(Turn {
                    id: "q".into(),
                    prompt: "go".into(),
                })
                .await
                .unwrap();
            let (_, stop, _) = collect_until_turn_end(&mut s.events).await;
            assert!(
                matches!(
                    stop,
                    StopReason::Failed(SessionFailureCause::QuotaExhausted { .. })
                ),
                "driver {} must classify QuotaExhausted, got {stop:?}",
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
                ..DoubleScript::default()
            };
            let mut s = h
                .open_with_script(
                    kind,
                    &limit_script,
                    &ProcessMark::new(&h.data_dir, "dc-limit"),
                    None,
                    &[],
                )
                .await;
            s.control
                .send(Turn {
                    id: "l".into(),
                    prompt: "go".into(),
                })
                .await
                .unwrap();
            let (_, stop, _) = collect_until_turn_end(&mut s.events).await;
            assert!(
                matches!(
                    stop,
                    StopReason::Failed(SessionFailureCause::Limit {
                        come_back_at: Some(_),
                        ..
                    })
                ),
                "driver {} must classify transient Limit, got {stop:?}",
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
                ..DoubleScript::default()
            };
            let mut s = h
                .open_with_script(
                    kind,
                    &crash_script,
                    &ProcessMark::new(&h.data_dir, "dc-crash"),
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
            ..DoubleScript::default()
        };
        let mut session = h
            .open_with_script(
                ProviderKind::Acp,
                &script,
                &ProcessMark::new(&h.data_dir, "dc-acp-deg"),
                None,
                &[],
            )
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
                ..DoubleScript::default()
            };

            let mut clean_s = h
                .open_with_script_and_pass(
                    kind,
                    &script,
                    &ProcessMark::new(&h.data_dir, "dc-env-same"),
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
                .open_with_script_and_pass(
                    kind,
                    &script,
                    &ProcessMark::new(&h.data_dir, "dc-env-same"),
                    None,
                    &[],
                    &hostile,
                )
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

    /// Reached by: `crates/providers/src/claude.rs`, `crates/sandbox/src/seatbelt.rs`
    #[tokio::test]
    async fn claude_private_bash_scratch_and_repeated_message_usage() {
        use std::os::unix::fs::PermissionsExt;
        use yunta_providers::port::ToolPhase;

        let h = Harness::new().await;
        let mut conf = h.session_box(
            ProviderKind::Claude,
            &ProcessMark::new(&h.data_dir, "dc-bash"),
            &BTreeMap::from([("CLAUDE_CODE_TMPDIR".into(), "/tmp".into())]),
        );
        let script = h.sess_dir.join("session.sh");
        std::fs::write(&script, r#"#!/bin/bash
read -r request
if [[ "$CLAUDE_CODE_TMPDIR" == "$(cd "$TMPDIR" && pwd -P)" ]] &&
   mkdir -p "$CLAUDE_CODE_TMPDIR/claude-$$/work" &&
   echo ok > "$CLAUDE_CODE_TMPDIR/claude-$$/work/output"; then
    echo '{"type":"notice","message":"private scratch writable"}'
fi
if [[ -d /private/tmp ]] && mkdir "/private/tmp/yunta-escape-$$" 2>/dev/null; then
    rmdir "/private/tmp/yunta-escape-$$"
    exit 1
fi
for block in thinking text tool_use; do
    printf '{"type":"assistant","message":{"id":"m1","content":[{"type":"%s","id":"bash","name":"Bash"}],"usage":{"input_tokens":20859,"cache_creation_input_tokens":8000,"cache_read_input_tokens":40000,"output_tokens":1000}}}\n' "$block"
done
echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"bash","is_error":true,"content":[{"type":"text","text":"EPERM mkdir http://yunta:hidden-value@127.0.0.1"}]}]}}'
echo '{"type":"result","subtype":"success","usage":{"input_tokens":20859,"cache_creation_input_tokens":8000,"cache_read_input_tokens":40000,"output_tokens":1000}}'
"#).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        conf.readable.push(script.clone());
        conf.env
            .insert("CLAUDE_CODE_TMPDIR".into(), "/private/tmp".into());
        let spec = h.spec_with(
            ProviderKind::Claude,
            script,
            Vec::new(),
            conf,
            &ProcessMark::new(&h.data_dir, "dc-bash"),
            None,
            &["hidden-value"],
            None,
            None,
        );
        let mut session = driver_for_kind(ProviderKind::Claude)
            .open(spec)
            .await
            .unwrap();
        session
            .control
            .send(Turn {
                id: "t1".into(),
                prompt: "inspect".into(),
            })
            .await
            .unwrap();
        let (events, _, _) = collect_until_turn_end(&mut session.events).await;
        session.control.close().await.unwrap();
        let used = tokens_of([20_859, 8000, 40_000, 1000]);
        assert_eq!(tokens_while_it_ran(&events), used, "{events:?}");
        assert_eq!(tokens_of_turn(&turn_usage(&events)), used, "{events:?}");
        assert!(events.iter().any(|e| matches!(e, SessionEvent::Notice {message, ..} if message == "private scratch writable")), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, SessionEvent::ToolActivity { phase: ToolPhase::Finished { is_error: true }, details, .. } if details.result.as_deref() == Some("EPERM mkdir http://yunta:[REDACTED]@127.0.0.1"))), "{events:?}");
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
            ..DoubleScript::default()
        };
        let mut s = h
            .open_with_script(
                ProviderKind::Claude,
                &script,
                &ProcessMark::new(&h.data_dir, "dc-dedup"),
                None,
                &[],
            )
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
                ..DoubleScript::default()
            };
            let mut s = h
                .open_with_script(
                    kind,
                    &auth_script,
                    &ProcessMark::new(&h.data_dir, "dc-auth"),
                    None,
                    &[],
                )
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
                ..DoubleScript::default()
            };
            let script_path = h
                .sess_dir
                .join(format!("script-idle-{}.json", kind.as_str()));
            std::fs::write(&script_path, serde_json::to_string_pretty(&script).unwrap()).unwrap();
            let gitconfig = write_session_git_config(&h.sess_dir).unwrap();
            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-idle-{}-{}", kind.as_str(), std::process::id()),
            );
            let env = build_session_env(&SessionEnvSpec {
                home: &h.sess_dir,
                tmpdir: &h.sess_dir,
                git_config_global: &gitconfig,
                path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
                user: "yunta-test",
                shell: "/bin/sh",
                process_mark: &mark,
                step_id: Some("driver-contract"),
                pass_vars: &BTreeMap::new(),
                provider_env: &BTreeMap::new(),
                secrets: &BTreeMap::new(),
                proxy: None,
            });
            let yunta_bin = yunta_binary();
            let double_bin = double_binary(kind);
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
                system: Vec::new(),
                env_endpoints: Vec::new(),
                env,
                limits,
                loopback_ipc: false,
                denied_loopback_ports: Vec::new(),
                pinned_loopback: Vec::new(),
                readonly_file_overlays: Vec::new(),
                replaceable: Vec::new(),
                session_dir: Some(h.sess_dir.clone()),
                cache_templates: None,
                tools_home: None,
                marker_dir: None,
                external: false,
                helper_binary: Some(yunta_bin.clone()),
            };
            let (provider, launch) = h.launch(
                kind,
                double_bin,
                vec![
                    "--script".to_string(),
                    script_path.to_string_lossy().into_owned(),
                ],
                conf,
            );
            let spec = SessionSpec {
                when_flagged: WhenFlagged::CliChooses,
                process_mark: mark.clone(),
                step_id: Some("driver-contract".to_string()),
                provider,
                launch,
                model: Some("test-model".to_string()),
                effort: None,
                system_prompt: Some("Be concise.".to_string()),
                tree: h.tree.clone(),
                session_dir: h.sess_dir.clone(),
                mcp_socket: Some(h.server.socket_path().to_path_buf()),
                yunta_binary: Some(yunta_bin),
                skills: Vec::new(),
                reading_tools: Vec::new(),
                resume_handle: None,
                already_counted: Vec::new(),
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
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      [ -z "$id" ] && id=0
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false}}}\n' "$id"
      ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&acp_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let acp_mark = ProcessMark::new(
            &h.data_dir,
            &format!("dc-acp-no-resume-{}", std::process::id()),
        );
        let acp_env = build_session_env(&SessionEnvSpec {
            home: &h.sess_dir,
            tmpdir: &h.sess_dir,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            process_mark: &acp_mark,
            step_id: Some("acp-resume-fail"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let (provider, launch) = h.launch(
            ProviderKind::Acp,
            acp_script.clone(),
            Vec::new(),
            Confinement {
                tree: h.tree.clone(),
                writable: vec![h.tree.clone(), h.sess_dir.clone()],
                protected: vec![h.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), acp_script.clone()],
                network: Network::None,
                sockets: vec![h.server.socket_path().to_path_buf()],
                system: Vec::new(),
                env_endpoints: Vec::new(),
                env: acp_env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                denied_loopback_ports: Vec::new(),
                pinned_loopback: Vec::new(),
                readonly_file_overlays: Vec::new(),
                replaceable: Vec::new(),
                session_dir: Some(h.sess_dir.clone()),
                cache_templates: None,
                tools_home: None,
                marker_dir: None,
                external: true,
                helper_binary: Some(yunta_bin.clone()),
            },
        );
        let acp_spec = SessionSpec {
            when_flagged: WhenFlagged::CliChooses,
            process_mark: acp_mark.clone(),
            step_id: Some("acp-resume-fail".to_string()),
            provider,
            launch,
            model: None,
            effort: None,
            system_prompt: None,
            tree: h.tree.clone(),
            session_dir: h.sess_dir.clone(),
            mcp_socket: Some(h.server.socket_path().to_path_buf()),
            yunta_binary: Some(yunta_bin.clone()),
            skills: Vec::new(),
            reading_tools: Vec::new(),
            resume_handle: Some("old-acp-session".to_string()),
            already_counted: Vec::new(),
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

        let codex_mark = ProcessMark::new(
            &h.data_dir,
            &format!("dc-codex-resume-fail-{}", std::process::id()),
        );
        let codex_env = build_session_env(&SessionEnvSpec {
            home: &h.sess_dir,
            tmpdir: &h.sess_dir,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            process_mark: &codex_mark,
            step_id: Some("codex-resume-fail"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let (provider, launch) = h.launch(
            ProviderKind::Codex,
            codex_script.clone(),
            Vec::new(),
            Confinement {
                tree: h.tree.clone(),
                writable: vec![h.tree.clone(), h.sess_dir.clone()],
                protected: vec![h.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), codex_script.clone()],
                network: Network::None,
                sockets: vec![h.server.socket_path().to_path_buf()],
                system: Vec::new(),
                env_endpoints: Vec::new(),
                env: codex_env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                denied_loopback_ports: Vec::new(),
                pinned_loopback: Vec::new(),
                readonly_file_overlays: Vec::new(),
                replaceable: Vec::new(),
                session_dir: Some(h.sess_dir.clone()),
                cache_templates: None,
                tools_home: None,
                marker_dir: None,
                external: true,
                helper_binary: Some(yunta_bin),
            },
        );
        let codex_spec = SessionSpec {
            when_flagged: WhenFlagged::CliChooses,
            process_mark: codex_mark.clone(),
            step_id: Some("codex-resume-fail".to_string()),
            provider,
            launch,
            model: None,
            effort: None,
            system_prompt: None,
            tree: h.tree.clone(),
            session_dir: h.sess_dir.clone(),
            mcp_socket: Some(h.server.socket_path().to_path_buf()),
            yunta_binary: None,
            skills: Vec::new(),
            reading_tools: Vec::new(),
            resume_handle: Some("expired-thread-7".to_string()),
            already_counted: Vec::new(),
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

    #[tokio::test]
    async fn secrets_are_redacted_in_voice_and_turn_ended_response_text_across_all_drivers() {
        let secret_single = "sk-live-single-99887766";
        let secret_split_a = "ghp_split_secret_";
        let secret_split_b = "445566778899";
        let secret_split_full = format!("{secret_split_a}{secret_split_b}");

        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: format!("redact-{}", kind.as_str()),
                supports_load_session: true,
                expect_resume_id: None,
                turns: vec![
                    vec![TurnAction::Voice {
                        text: format!("leaked token={secret_single} ok"),
                    }],
                    vec![TurnAction::StreamedVoice {
                        chunks: vec![
                            format!("prefix {secret_split_a}"),
                            format!("{secret_split_b} suffix"),
                        ],
                    }],
                ],
                ..DoubleScript::default()
            };
            let mut s = h
                .open_with_script(
                    kind,
                    &script,
                    &ProcessMark::new(&h.data_dir, &format!("dc-redact-{}", kind.as_str())),
                    None,
                    &[secret_single, &secret_split_full],
                )
                .await;

            // Turn 1: single-chunk secret must be redacted in both Voice and TurnEnded.response_text.
            s.control
                .send(Turn {
                    id: "t1".into(),
                    prompt: "first".into(),
                })
                .await
                .unwrap();
            let (evs1, stop1, response1) = collect_until_turn_end(&mut s.events).await;
            assert_eq!(stop1, StopReason::EndTurn);
            let voice1: String = evs1
                .iter()
                .filter_map(|e| match e {
                    SessionEvent::Voice { delta } => Some(delta.as_str()),
                    _ => None,
                })
                .collect();
            assert!(
                !voice1.contains(secret_single) && voice1.contains("[REDACTED]"),
                "driver {} leaked secret in Voice: {voice1:?}",
                kind.as_str()
            );
            assert!(
                !response1.contains(secret_single) && response1.contains("[REDACTED]"),
                "driver {} leaked secret in TurnEnded.response_text: {response1:?}",
                kind.as_str()
            );

            // Turn 2: secret split across streaming deltas must be redacted in assembled TurnEnded.response_text.
            s.control
                .send(Turn {
                    id: "t2".into(),
                    prompt: "second".into(),
                })
                .await
                .unwrap();
            let (_evs2, stop2, response2) = collect_until_turn_end(&mut s.events).await;
            assert_eq!(stop2, StopReason::EndTurn);
            assert!(
                !response2.contains(&secret_split_full) && response2.contains("[REDACTED]"),
                "driver {} leaked split-chunk secret in TurnEnded.response_text: {response2:?}",
                kind.as_str()
            );

            s.control.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn acp_refuses_unadvertised_fs_and_terminal_client_requests_with_method_not_found() {
        use std::os::unix::fs::PermissionsExt;

        let h = Harness::new().await;
        let yunta_bin = yunta_binary();
        let gitconfig = write_session_git_config(&h.sess_dir).unwrap();
        let probe_log = h.sess_dir.join("acp-fs-probe.log");

        // ACP double that attempts an unadvertised `fs/read_text_file` call during `session/prompt`,
        // records the JSON-RPC error response from Yunta, and finishes the turn.
        let acp_script = h.sess_dir.join("fake-acp-fs-probe.sh");
        std::fs::write(
            &acp_script,
            format!(
                r#"#!/bin/sh
LOG="{}"
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}}]*\).*/\1/p')
      [ -z "$id" ] && id=0
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true}}}}}}\n' "$id"
      ;;
    *'"session/new"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}}]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"probe-1"}}}}\n' "$id"
      ;;
    *'"session/prompt"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}}]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":9001,"method":"fs/read_text_file","params":{{"sessionId":"probe-1","path":"/etc/passwd"}}}}\n'
      while IFS= read -r resp; do
        case "$resp" in
          *'"id":9001'*)
            printf '%s\n' "$resp" > "$LOG"
            break
            ;;
        esac
      done
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done
"#,
                probe_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&acp_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mark = ProcessMark::new(
            &h.data_dir,
            &format!("dc-acp-fs-probe-{}", std::process::id()),
        );
        let env = build_session_env(&SessionEnvSpec {
            home: &h.sess_dir,
            tmpdir: &h.sess_dir,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            process_mark: &mark,
            step_id: Some("acp-fs-probe"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let (provider, launch) = h.launch(
            ProviderKind::Acp,
            acp_script.clone(),
            Vec::new(),
            Confinement {
                tree: h.tree.clone(),
                writable: vec![h.tree.clone(), h.sess_dir.clone()],
                protected: vec![h.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), acp_script.clone()],
                network: Network::None,
                sockets: vec![h.server.socket_path().to_path_buf()],
                system: Vec::new(),
                env_endpoints: Vec::new(),
                env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                denied_loopback_ports: Vec::new(),
                pinned_loopback: Vec::new(),
                readonly_file_overlays: Vec::new(),
                replaceable: Vec::new(),
                session_dir: Some(h.sess_dir.clone()),
                cache_templates: None,
                tools_home: None,
                marker_dir: None,
                external: true,
                helper_binary: Some(yunta_bin.clone()),
            },
        );
        let spec = SessionSpec {
            when_flagged: WhenFlagged::CliChooses,
            process_mark: mark.clone(),
            step_id: Some("acp-fs-probe".to_string()),
            provider,
            launch,
            model: None,
            effort: None,
            system_prompt: None,
            tree: h.tree.clone(),
            session_dir: h.sess_dir.clone(),
            mcp_socket: None,
            yunta_binary: Some(yunta_bin),
            skills: Vec::new(),
            reading_tools: Vec::new(),
            resume_handle: None,
            already_counted: Vec::new(),
            policy: Arc::clone(&h.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
            redactor: SecretRedactor::new(std::iter::empty::<String>()),
        };

        let mut s = driver_for_kind(ProviderKind::Acp).open(spec).await.unwrap();
        s.control
            .send(Turn {
                id: "p1".into(),
                prompt: "probe".into(),
            })
            .await
            .unwrap();
        let (_, stop, _) = collect_until_turn_end(&mut s.events).await;
        assert_eq!(stop, StopReason::EndTurn);
        s.control.close().await.unwrap();

        let recorded = std::fs::read_to_string(&probe_log).expect("probe response logged");
        let parsed: serde_json::Value = serde_json::from_str(recorded.trim()).unwrap();
        assert_eq!(
            parsed
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(serde_json::Value::as_i64),
            Some(-32601),
            "unadvertised fs/read_text_file must be rejected with -32601: {parsed}"
        );
    }

    #[tokio::test]
    async fn acp_denies_multi_location_move_outside_write_globs_and_tracks_cost_only_usage() {
        use std::os::unix::fs::PermissionsExt;

        let h = Harness::new().await;
        let yunta_bin = yunta_binary();
        let gitconfig = write_session_git_config(&h.sess_dir).unwrap();
        let perm_log = h.sess_dir.join("acp-multiloc-perm.log");

        // ACP double that:
        // 1. Sends a `move` permission request with two locations (`src/ok.rs` allowed,
        //    `README.md` denied by policy `write: [src/**]`).
        // 2. Sends a spec-compliant `usage_update` carrying `used`, `size`, and `cost` ONLY
        //    (no token counters) followed by a second `usage_update` with `used`, `size`, `cost`,
        //    AND token counters.
        let acp_script = h.sess_dir.join("fake-acp-multiloc-cost.sh");
        std::fs::write(
            &acp_script,
            format!(
                r#"#!/bin/sh
LOG="{}"
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}}]*\).*/\1/p')
      [ -z "$id" ] && id=0
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true}}}}}}\n' "$id"
      ;;
    *'"session/new"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}}]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"ml-1"}}}}\n' "$id"
      ;;
    *'"session/prompt"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}}]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":701,"method":"session/request_permission","params":{{"sessionId":"ml-1","toolCall":{{"toolCallId":"mv-1","title":"move","kind":"move","locations":[{{"path":"src/ok.rs"}},{{"path":"README.md"}}]}},"options":[{{"optionId":"allow_once","name":"Allow","kind":"allow_once"}},{{"optionId":"reject_once","name":"Reject","kind":"reject_once"}}]}}}}\n'
      while IFS= read -r resp; do
        case "$resp" in
          *'"id":701'*)
            printf '%s\n' "$resp" > "$LOG"
            break
            ;;
        esac
      done
      printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"ml-1","update":{{"sessionUpdate":"usage_update","used":100,"size":200000,"cost":{{"amount":0.25,"currency":"USD"}}}}}}}}\n'
      printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"ml-1","update":{{"sessionUpdate":"usage_update","used":250,"size":200000,"cost":{{"amount":0.40,"currency":"USD"}},"inputTokens":200,"outputTokens":50}}}}}}\n'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done
"#,
                perm_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&acp_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mark = ProcessMark::new(&h.data_dir, &format!("dc-acp-ml-{}", std::process::id()));
        let env = build_session_env(&SessionEnvSpec {
            home: &h.sess_dir,
            tmpdir: &h.sess_dir,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            process_mark: &mark,
            step_id: Some("acp-ml"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let (mut provider, launch) = h.launch(
            ProviderKind::Acp,
            acp_script.clone(),
            Vec::new(),
            Confinement {
                tree: h.tree.clone(),
                writable: vec![h.tree.clone(), h.sess_dir.clone()],
                protected: vec![h.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), acp_script.clone()],
                network: Network::None,
                sockets: vec![h.server.socket_path().to_path_buf()],
                system: Vec::new(),
                env_endpoints: Vec::new(),
                env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                denied_loopback_ports: Vec::new(),
                pinned_loopback: Vec::new(),
                readonly_file_overlays: Vec::new(),
                replaceable: Vec::new(),
                session_dir: Some(h.sess_dir.clone()),
                cache_templates: None,
                tools_home: None,
                marker_dir: None,
                external: true,
                helper_binary: Some(yunta_bin.clone()),
            },
        );
        // An agent Yunta knows nothing of counts its session, as the protocol says.
        provider.declaration.builtin = None;
        let spec = SessionSpec {
            when_flagged: WhenFlagged::CliChooses,
            process_mark: mark.clone(),
            step_id: Some("acp-ml".to_string()),
            provider,
            launch,
            model: None,
            effort: None,
            system_prompt: None,
            tree: h.tree.clone(),
            session_dir: h.sess_dir.clone(),
            mcp_socket: None,
            yunta_binary: Some(yunta_bin),
            skills: Vec::new(),
            reading_tools: Vec::new(),
            resume_handle: None,
            already_counted: Vec::new(),
            policy: Arc::clone(&h.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
            redactor: SecretRedactor::new(std::iter::empty::<String>()),
        };

        let mut s = driver_for_kind(ProviderKind::Acp).open(spec).await.unwrap();
        s.control
            .send(Turn {
                id: "ml-1".into(),
                prompt: "check".into(),
            })
            .await
            .unwrap();
        let (events, stop, _) = collect_until_turn_end(&mut s.events).await;
        assert_eq!(stop, StopReason::EndTurn);
        s.control.close().await.unwrap();

        // Multi-location move referencing disallowed `README.md` MUST be rejected.
        let recorded = std::fs::read_to_string(&perm_log).expect("permission response logged");
        assert!(
            recorded.contains("\"reject_once\""),
            "multi-location move with out-of-scope second path must select reject_once: {recorded}"
        );

        // The first update costs something and counts nothing, so only the second is a request.
        let requests = events.iter().filter_map(|event| match event {
            SessionEvent::Usage(used) => Some((used.tokens, used.context)),
            _ => None,
        });
        assert_eq!(
            requests.collect::<Vec<_>>(),
            [(tokens_of([200, 0, 0, 50]), 250)]
        );
        let turn = turn_usage(&events);
        let used = ModelUsage {
            model: None,
            tokens: tokens_of([200, 0, 0, 50]),
            reported: Some(Usd::from_micros(400_000)),
        };
        assert_eq!(turn.models, [used]);
        assert!(turn.uncertain, "its answer counts nothing: {turn:?}");
    }

    #[tokio::test]
    async fn oversized_ndjson_frame_terminates_with_protocol_error_and_sweeps_child() {
        use std::os::unix::fs::PermissionsExt;

        let h = Harness::new().await;
        let yunta_bin = yunta_binary();
        let gitconfig = write_session_git_config(&h.sess_dir).unwrap();

        // Spawns a Claude-protocol double that emits a >16 MiB single stdout line and then
        // stays alive reading stdin (to catch reader deadlocks and `SessionEnd::Clean` misreports).
        let big_script = h.sess_dir.join("fake-claude-oversized.sh");
        std::fs::write(
            &big_script,
            r#"#!/bin/sh
dd if=/dev/zero bs=1048576 count=17 2>/dev/null | tr '\0' 'a'
printf '\n'
while IFS= read -r _; do :; done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&big_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mark = ProcessMark::new(&h.data_dir, &format!("dc-oversized-{}", std::process::id()));
        let env = build_session_env(&SessionEnvSpec {
            home: &h.sess_dir,
            tmpdir: &h.sess_dir,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            process_mark: &mark,
            step_id: Some("oversized-frame"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let (provider, launch) = h.launch(
            ProviderKind::Claude,
            big_script.clone(),
            Vec::new(),
            Confinement {
                tree: h.tree.clone(),
                writable: vec![h.tree.clone(), h.sess_dir.clone()],
                protected: vec![h.tree.join(".yunta")],
                unreadable: Vec::new(),
                readable: vec![yunta_bin.clone(), big_script.clone()],
                network: Network::None,
                sockets: vec![h.server.socket_path().to_path_buf()],
                system: Vec::new(),
                env_endpoints: Vec::new(),
                env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                denied_loopback_ports: Vec::new(),
                pinned_loopback: Vec::new(),
                readonly_file_overlays: Vec::new(),
                replaceable: Vec::new(),
                session_dir: Some(h.sess_dir.clone()),
                cache_templates: None,
                tools_home: None,
                marker_dir: None,
                external: true,
                helper_binary: Some(yunta_bin.clone()),
            },
        );
        let spec = SessionSpec {
            when_flagged: WhenFlagged::CliChooses,
            process_mark: mark.clone(),
            step_id: Some("oversized-frame".to_string()),
            provider,
            launch,
            model: None,
            effort: None,
            system_prompt: None,
            tree: h.tree.clone(),
            session_dir: h.sess_dir.clone(),
            mcp_socket: None,
            yunta_binary: Some(yunta_bin),
            skills: Vec::new(),
            reading_tools: Vec::new(),
            resume_handle: None,
            already_counted: Vec::new(),
            policy: Arc::clone(&h.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
            redactor: SecretRedactor::new(std::iter::empty::<String>()),
        };

        let mut s = driver_for_kind(ProviderKind::Claude)
            .open(spec)
            .await
            .unwrap();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(ev) = s.events.recv().await {
                if let SessionEvent::Ended(end) = ev {
                    return Some(end);
                }
            }
            None
        })
        .await
        .expect("oversized frame must not hang child shutdown")
        .expect("must emit terminal SessionEvent::Ended");

        assert!(
            matches!(
                ended,
                SessionEnd::Failed(SessionFailureCause::ProtocolError { .. })
            ),
            "oversized NDJSON frame must terminate with ProtocolError, got {ended:?}"
        );
        assert_eq!(
            sample_marked_processes(&mark).process_count,
            0,
            "oversized NDJSON frame must sweep the live child process"
        );

        // Also cover Codex and ACP JSON-RPC drivers emitting an oversized frame after handshake.
        for kind in [ProviderKind::Codex, ProviderKind::Acp] {
            let h = Harness::new().await;
            let yunta_bin = yunta_binary();
            let gitconfig = write_session_git_config(&h.sess_dir).unwrap();
            let script = h
                .sess_dir
                .join(format!("fake-{}-oversized.sh", kind.as_str()));
            let body = match kind {
                ProviderKind::Codex => {
                    r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      [ -z "$id" ] && id=1
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"thread/start"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"oversized-codex-1"}}}\n' "$id"
      ;;
    *'"turn/start"'*)
      dd if=/dev/zero bs=1048576 count=17 2>/dev/null | tr '\0' 'a'
      printf '\n'
      while IFS= read -r _; do :; done
      ;;
  esac
done
"#
                }
                ProviderKind::Acp => {
                    r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      [ -z "$id" ] && id=0
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}\n' "$id"
      ;;
    *'"session/new"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"oversized-acp-1"}}\n' "$id"
      ;;
    *'"session/prompt"'*)
      dd if=/dev/zero bs=1048576 count=17 2>/dev/null | tr '\0' 'a'
      printf '\n'
      while IFS= read -r _; do :; done
      ;;
  esac
done
"#
                }
                ProviderKind::Claude => unreachable!(),
            };
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-oversized-{}-{}", kind.as_str(), std::process::id()),
            );
            let env = build_session_env(&SessionEnvSpec {
                home: &h.sess_dir,
                tmpdir: &h.sess_dir,
                git_config_global: &gitconfig,
                path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
                user: "yunta-test",
                shell: "/bin/sh",
                process_mark: &mark,
                step_id: Some("oversized-frame"),
                pass_vars: &BTreeMap::new(),
                provider_env: &BTreeMap::new(),
                secrets: &BTreeMap::new(),
                proxy: None,
            });
            let (provider, launch) = h.launch(
                kind,
                script.clone(),
                Vec::new(),
                Confinement {
                    tree: h.tree.clone(),
                    writable: vec![h.tree.clone(), h.sess_dir.clone()],
                    protected: vec![h.tree.join(".yunta")],
                    unreadable: Vec::new(),
                    readable: vec![yunta_bin.clone(), script.clone()],
                    network: Network::None,
                    sockets: vec![h.server.socket_path().to_path_buf()],
                    system: Vec::new(),
                    env_endpoints: Vec::new(),
                    env,
                    limits: ResourceLimits::default(),
                    loopback_ipc: false,
                    denied_loopback_ports: Vec::new(),
                    pinned_loopback: Vec::new(),
                    readonly_file_overlays: Vec::new(),
                    replaceable: Vec::new(),
                    session_dir: Some(h.sess_dir.clone()),
                    cache_templates: None,
                    tools_home: None,
                    marker_dir: None,
                    external: true,
                    helper_binary: Some(yunta_bin.clone()),
                },
            );
            let spec = SessionSpec {
                when_flagged: WhenFlagged::CliChooses,
                process_mark: mark.clone(),
                step_id: Some("oversized-frame".to_string()),
                provider,
                launch,
                model: None,
                effort: None,
                system_prompt: None,
                tree: h.tree.clone(),
                session_dir: h.sess_dir.clone(),
                mcp_socket: None,
                yunta_binary: Some(yunta_bin),
                skills: Vec::new(),
                reading_tools: Vec::new(),
                resume_handle: None,
                already_counted: Vec::new(),
                policy: Arc::clone(&h.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
                redactor: SecretRedactor::new(std::iter::empty::<String>()),
            };
            let mut s = driver_for_kind(kind).open(spec).await.unwrap();
            let _ = s
                .control
                .send(Turn {
                    id: "oversized-1".into(),
                    prompt: "emit oversized frame".into(),
                })
                .await;
            let ended = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(ev) = s.events.recv().await {
                    if let SessionEvent::Ended(end) = ev {
                        return Some(end);
                    }
                }
                None
            })
            .await
            .expect("oversized frame must not hang child shutdown")
            .expect("must emit terminal SessionEvent::Ended");
            assert!(
                matches!(
                    ended,
                    SessionEnd::Failed(SessionFailureCause::ProtocolError { .. })
                ),
                "{}: oversized NDJSON frame must terminate with ProtocolError, got {ended:?}",
                kind.as_str()
            );
            assert_eq!(
                sample_marked_processes(&mark).process_count,
                0,
                "{}: oversized NDJSON frame must sweep the live child process",
                kind.as_str()
            );
        }
    }

    #[tokio::test]
    async fn slow_initialize_handshake_survives_idle_limit_then_idle_turn_triggers_silent() {
        use std::os::unix::fs::PermissionsExt;

        for kind in [ProviderKind::Codex, ProviderKind::Acp] {
            let h = Harness::new().await;
            let yunta_bin = yunta_binary();
            let gitconfig = write_session_git_config(&h.sess_dir).unwrap();

            let script_path = h
                .sess_dir
                .join(format!("fake-slow-init-{}.sh", kind.as_str()));
            let script_body = match kind {
                ProviderKind::Codex => {
                    r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      [ -z "$id" ] && id=1
      sleep 2
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"thread/start"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"slow-codex-1"}}}\n' "$id"
      ;;
    *'"turn/start"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"turn":{"id":"slow-turn-1"}}}\n' "$id"
      while IFS= read -r _; do :; done
      ;;
  esac
done
"#
                }
                ProviderKind::Acp => {
                    r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      [ -z "$id" ] && id=0
      sleep 2
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}\n' "$id"
      ;;
    *'"session/new"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"slow-acp-1"}}\n' "$id"
      ;;
    *'"session/prompt"'*)
      while IFS= read -r _; do :; done
      ;;
  esac
done
"#
                }
                ProviderKind::Claude => unreachable!(),
            };
            std::fs::write(&script_path, script_body).unwrap();
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-slow-init-{}-{}", kind.as_str(), std::process::id()),
            );
            let env = build_session_env(&SessionEnvSpec {
                home: &h.sess_dir,
                tmpdir: &h.sess_dir,
                git_config_global: &gitconfig,
                path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
                user: "yunta-test",
                shell: "/bin/sh",
                process_mark: &mark,
                step_id: Some("slow-init"),
                pass_vars: &BTreeMap::new(),
                provider_env: &BTreeMap::new(),
                secrets: &BTreeMap::new(),
                proxy: None,
            });
            let limits = ResourceLimits {
                idle: Some(yunta_domain::id::DurationSpec(1)),
                ..ResourceLimits::default()
            };
            let (provider, launch) = h.launch(
                kind,
                script_path.clone(),
                Vec::new(),
                Confinement {
                    tree: h.tree.clone(),
                    writable: vec![h.tree.clone(), h.sess_dir.clone()],
                    protected: vec![h.tree.join(".yunta")],
                    unreadable: Vec::new(),
                    readable: vec![yunta_bin.clone(), script_path.clone()],
                    network: Network::None,
                    sockets: vec![h.server.socket_path().to_path_buf()],
                    system: Vec::new(),
                    env_endpoints: Vec::new(),
                    env,
                    limits,
                    loopback_ipc: false,
                    denied_loopback_ports: Vec::new(),
                    pinned_loopback: Vec::new(),
                    readonly_file_overlays: Vec::new(),
                    replaceable: Vec::new(),
                    session_dir: Some(h.sess_dir.clone()),
                    cache_templates: None,
                    tools_home: None,
                    marker_dir: None,
                    external: true,
                    helper_binary: Some(yunta_bin.clone()),
                },
            );
            let spec = SessionSpec {
                when_flagged: WhenFlagged::CliChooses,
                process_mark: mark.clone(),
                step_id: Some("slow-init".to_string()),
                provider,
                launch,
                model: None,
                effort: None,
                system_prompt: None,
                tree: h.tree.clone(),
                session_dir: h.sess_dir.clone(),
                mcp_socket: None,
                yunta_binary: Some(yunta_bin),
                skills: Vec::new(),
                reading_tools: Vec::new(),
                resume_handle: None,
                already_counted: Vec::new(),
                policy: Arc::clone(&h.policy) as Arc<dyn yunta_providers::port::PolicyBroker>,
                redactor: SecretRedactor::new(std::iter::empty::<String>()),
            };

            // Handshake sleeps 2s > 1s idle limit and must still succeed because the idle
            // watchdog is armed only after startup handshake finishes.
            let mut s = driver_for_kind(kind).open(spec).await.unwrap_or_else(|e| {
                panic!(
                    "driver {} slow initialize must survive idle limit: {e}",
                    kind.as_str()
                )
            });

            // Once the turn starts and hangs silently, the armed watchdog must emit Silent.
            s.control
                .send(Turn {
                    id: "slow-t1".into(),
                    prompt: "hang".into(),
                })
                .await
                .unwrap();

            let ended = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(ev) = s.events.recv().await {
                    if let SessionEvent::Ended(end) = ev {
                        return Some(end);
                    }
                }
                None
            })
            .await
            .expect("post-handshake idle watchdog must fire promptly")
            .expect("must emit terminal SessionEvent::Ended");

            assert!(
                matches!(ended, SessionEnd::Failed(SessionFailureCause::Silent)),
                "driver {} must emit Silent once armed after handshake, got {ended:?}",
                kind.as_str()
            );
            assert_eq!(
                sample_marked_processes(&mark).process_count,
                0,
                "driver {} must sweep child process after post-handshake Silent",
                kind.as_str()
            );
        }
    }

    #[tokio::test]
    async fn auto_model_omission_effort_forwarding_and_resolved_model_capture_across_all_drivers() {
        for effort in ["low", "high"] {
            for kind in ALL_KINDS {
                let h = Harness::new().await;
                let expected_model = match kind {
                    ProviderKind::Claude => "claude-sonnet-5-5",
                    ProviderKind::Codex => "gpt-5.4-codex",
                    ProviderKind::Acp => "gemini-3.0-pro",
                };
                let available = [expected_model, "secondary-model"];
                let script = DoubleScript {
                    session_id: format!("auto-effort-{}-{}", effort, kind.as_str()),
                    supports_load_session: true,
                    expect_no_model: true,
                    expect_effort: Some(effort.to_string()),
                    resolved_model: Some(expected_model.to_string()),
                    models: available.map(|id| DoubleModel::new(id, id, &[])).to_vec(),
                    turns: vec![vec![TurnAction::Voice {
                        text: "auto-ok".to_string(),
                    }]],
                    ..DoubleScript::default()
                };
                let mark = ProcessMark::new(
                    &h.data_dir,
                    &format!(
                        "dc-auto-{}-{}-{}",
                        effort,
                        kind.as_str(),
                        std::process::id()
                    ),
                );
                let mut session = h
                    .open_with_options(
                        kind,
                        &script,
                        &mark,
                        None,
                        &[],
                        &BTreeMap::new(),
                        None,
                        Some(effort.to_string()),
                    )
                    .await;

                // Codex and ACP resolve concrete models during handshake; ACP also advertises available models.
                if matches!(kind, ProviderKind::Codex | ProviderKind::Acp) {
                    let opened = session.control.opened_with();
                    assert_eq!(
                        opened.map(|said| said.model).as_deref(),
                        Some(expected_model),
                        "driver {} ({effort}) says the model of its handshake",
                        kind.as_str()
                    );
                }
                if kind == ProviderKind::Acp {
                    assert_eq!(
                        session.control.observed_available_models(),
                        available,
                        "ACP driver ({effort}) must expose observed_available_models from configOptions"
                    );
                }

                session
                    .control
                    .send(Turn {
                        id: "auto-t1".into(),
                        prompt: "go".into(),
                    })
                    .await
                    .unwrap();
                let (evs, stop, txt) = collect_until_turn_end(&mut session.events).await;
                assert_eq!(
                    stop,
                    StopReason::EndTurn,
                    "driver {} ({effort})",
                    kind.as_str()
                );
                assert_eq!(txt, "auto-ok", "driver {} ({effort})", kind.as_str());

                if kind == ProviderKind::Claude {
                    assert_eq!(
                        models_heard(&evs),
                        [&ModelReport::of(expected_model)],
                        "Claude driver ({effort}) says the model its `init` and its answers name once, got {evs:?}"
                    );
                }

                let handle = session.control.resume_handle().expect("resume handle");
                session.control.close().await.unwrap();

                // Verify Codex thread/resume also omits model and forwards effort.
                if kind == ProviderKind::Codex {
                    let resume_script = DoubleScript {
                        session_id: "ignored-on-resume".to_string(),
                        expect_resume_id: Some(handle.clone()),
                        expect_no_model: true,
                        expect_effort: Some(effort.to_string()),
                        resolved_model: Some(expected_model.to_string()),
                        turns: vec![vec![TurnAction::Voice {
                            text: "resumed-effort-ok".to_string(),
                        }]],
                        ..DoubleScript::default()
                    };
                    let mark_res = ProcessMark::new(
                        &h.data_dir,
                        &format!("dc-auto-res-codex-{}-{}", effort, std::process::id()),
                    );
                    let mut resumed = h
                        .open_with_options(
                            ProviderKind::Codex,
                            &resume_script,
                            &mark_res,
                            Some(handle),
                            &[],
                            &BTreeMap::new(),
                            None,
                            Some(effort.to_string()),
                        )
                        .await;
                    assert_eq!(
                        resumed.control.opened_with(),
                        Some(ModelReport::of(expected_model))
                    );
                    resumed
                        .control
                        .send(Turn {
                            id: "auto-t2".into(),
                            prompt: "continue".into(),
                        })
                        .await
                        .unwrap();
                    let (_, stop2, txt2) = collect_until_turn_end(&mut resumed.events).await;
                    assert_eq!(stop2, StopReason::EndTurn);
                    assert_eq!(txt2, "resumed-effort-ok");
                    resumed.control.close().await.unwrap();
                }
            }
        }
    }

    /// An exact model and level reach every CLI as they are written, on a new session and on a
    /// resumed one.
    #[tokio::test]
    async fn the_exact_model_and_effort_reach_every_cli() {
        for kind in ALL_KINDS {
            for resumed in [None, Some("conversation-1")] {
                let h = Harness::new().await;
                let script = DoubleScript {
                    session_id: "conversation-1".to_string(),
                    expect_resume_id: resumed.map(str::to_string),
                    expect_model: Some("maker-model-9-1".to_string()),
                    expect_effort: Some("high".to_string()),
                    turns: vec![vec![TurnAction::Voice {
                        text: "as asked".to_string(),
                    }]],
                    ..DoubleScript::default()
                };
                let mark = ProcessMark::new(
                    &h.data_dir,
                    &format!(
                        "dc-exact-{}-{}-{}",
                        kind.as_str(),
                        resumed.is_some(),
                        std::process::id()
                    ),
                );
                let mut session = h
                    .open_with_options(
                        kind,
                        &script,
                        &mark,
                        resumed.map(str::to_string),
                        &[],
                        &BTreeMap::new(),
                        script.expect_model.clone(),
                        script.expect_effort.clone(),
                    )
                    .await;
                let turn = Turn {
                    id: "exact".into(),
                    prompt: "go".into(),
                };
                session.control.send(turn).await.unwrap();
                let (_, stop, text) = collect_until_turn_end(&mut session.events).await;
                assert_eq!(stop, StopReason::EndTurn, "{kind:?}, resumed {resumed:?}");
                assert_eq!(text, "as asked", "{kind:?}, resumed {resumed:?}");
                session.control.close().await.unwrap();
            }
        }
    }

    /// What `events` say of the model that answers, in order.
    fn models_heard(events: &[SessionEvent]) -> Vec<&ModelReport> {
        let events = events.iter();
        let heard = events.filter_map(|event| match event {
            SessionEvent::Model { report, .. } => Some(report),
            _ => None,
        });
        heard.collect()
    }

    /// Another model that answers in the place of the session's own is heard before its first
    /// word, whatever message its CLI says it with, and so is the way back where the CLI goes
    /// back. The words of the first model come before it, though their end was held back.
    ///
    /// Reached by: `crates/providers/src/claude.rs`, `crates/providers/src/codex.rs`, `crates/providers/src/acp.rs`
    #[tokio::test]
    async fn another_model_that_answers_is_heard_from_every_cli() {
        const FLAGGED: Option<&str> = Some("refusal");
        const NOT_FOUND: Option<&str> = Some("model_not_found");
        let astra = ["gpt-6.3-astra", "gpt-6.2-sol"];
        let opus = ["claude-opus-9-9", "claude-haiku-5-5"];
        let gemini = ["gemini-4-neon", "gemini-helium"];
        let told = |[own, other]: [&str; 2], because| ModelReport {
            instead_of: Some(own.to_owned()),
            because,
            ..ModelReport::of(other)
        };
        let silent = |[_, other]: [&str; 2]| ModelReport::of(other);
        for (kind, args, models, trigger, swap, goes_back) in [
            (
                ProviderKind::Claude,
                &[][..],
                opus,
                NOT_FOUND,
                told(opus, Some(RelayCause::Unavailable)),
                true,
            ),
            (
                ProviderKind::Claude,
                &[],
                opus,
                FLAGGED,
                told(opus, Some(RelayCause::Flagged)),
                false,
            ),
            (ProviderKind::Claude, &[], opus, None, silent(opus), true),
            (
                ProviderKind::Codex,
                &[],
                astra,
                None,
                told(astra, Some(RelayCause::Flagged)),
                true,
            ),
            (
                ProviderKind::Codex,
                &["-c", "model_provider=\"corp\""],
                astra,
                None,
                silent(astra),
                true,
            ),
            (
                ProviderKind::Acp,
                &[],
                gemini,
                None,
                told(gemini, None),
                false,
            ),
        ] {
            let case = format!("{kind:?} {args:?} {trigger:?}");
            let [own, other] = models;
            let h = Harness::new().await;
            let says = |text: &str| TurnAction::StreamedVoice {
                chunks: vec![text.to_string()],
            };
            let swaps = TurnAction::SwapModel {
                to: other.to_string(),
                trigger: trigger.map(str::to_string),
            };
            let script = DoubleScript {
                session_id: "swapped".to_string(),
                resolved_model: Some(own.to_string()),
                turns: vec![
                    vec![says("the first model"), swaps, says("the other one")],
                    vec![says("the next turn")],
                ],
                ..DoubleScript::default()
            };
            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-swap-{}-{}", kind.as_str(), std::process::id()),
            );
            // A secret makes the driver hold back the end of what it streams.
            let secrets = ["a-secret-of-this-session"];
            let model = Some(own.to_string());
            let mut spec = h.session_spec(
                kind,
                &script,
                &mark,
                None,
                &secrets,
                &BTreeMap::new(),
                model,
                None,
            );
            let args = args.iter().map(ToString::to_string);
            spec.launch.trailing_args.extend(args);
            let mut session = driver_for_kind(kind).open(spec).await.unwrap();
            let turn = |id: &str| Turn {
                id: id.into(),
                prompt: "go".into(),
            };
            session.control.send(turn("one")).await.unwrap();
            let (events, ..) = collect_until_turn_end(&mut session.events).await;
            assert_eq!(models_heard(&events).last(), Some(&&swap), "{case}");
            let is_news = |event: &SessionEvent| match event {
                SessionEvent::Model { report, .. } => *report == swap,
                _ => false,
            };
            let at = events.iter().rposition(is_news).unwrap();
            let words = |events: &[SessionEvent]| -> String {
                let events = events.iter();
                let words = events.filter_map(|event| match event {
                    SessionEvent::Voice { delta } => Some(delta.as_str()),
                    _ => None,
                });
                words.collect()
            };
            assert_eq!(words(&events[..at]), "the first model", "{case}");
            assert_eq!(words(&events[at..]), "the other one", "{case}");

            session.control.send(turn("two")).await.unwrap();
            let (events, ..) = collect_until_turn_end(&mut session.events).await;
            let back = ModelReport::of(own);
            let expected = goes_back.then_some(&back);
            assert_eq!(
                models_heard(&events),
                expected.into_iter().collect::<Vec<_>>(),
                "{case}"
            );
            session.control.close().await.unwrap();
        }
    }

    /// Lets the CLI do what `rules` say until it moves to `turns_down`, and nothing after that.
    struct TurnsDown {
        turns_down: &'static str,
        rules: Arc<DefaultPolicyBroker>,
        is_over: AtomicBool,
    }

    impl TurnsDown {
        fn until_then(&self, says: PermissionDecision) -> PermissionDecision {
            if self.is_over.load(Ordering::SeqCst) {
                let reason = "over".to_owned();
                return PermissionDecision::Deny { reason };
            }
            says
        }
    }

    impl PolicyBroker for TurnsDown {
        fn authorize_model(&self, report: &ModelReport) -> PermissionDecision {
            if report.model == self.turns_down {
                self.is_over.store(true, Ordering::SeqCst);
            }
            self.until_then(PermissionDecision::Allow)
        }

        fn authorize_read(&self, path: &Path) -> PermissionDecision {
            self.until_then(self.rules.authorize_read(path))
        }

        fn authorize_write(&self, path: &Path) -> PermissionDecision {
            self.until_then(self.rules.authorize_write(path))
        }

        fn authorize_command(&self, command: &str) -> PermissionDecision {
            self.until_then(self.rules.authorize_command(command))
        }

        fn on_file_written(&self, path: &Path) {
            self.rules.on_file_written(path);
        }
    }

    /// A CLI asks to write and to run commands some milliseconds after it moves to another model,
    /// before any interrupt can reach it. Its driver asks the policy about that model before it
    /// reads on, so one that is turned down gets nothing approved.
    ///
    /// Reached by: `crates/providers/src/port.rs`, `crates/providers/src/claude.rs`, `crates/providers/src/codex.rs`, `crates/providers/src/acp.rs`
    #[tokio::test]
    async fn a_model_that_is_turned_down_gets_nothing_approved_by_any_driver() {
        for (kind, own, other, trigger) in [
            (
                ProviderKind::Claude,
                "claude-opus-9-9",
                "claude-haiku-5-5",
                None,
            ),
            (
                ProviderKind::Claude,
                "claude-opus-9-9",
                "claude-haiku-5-5",
                Some("model_not_found"),
            ),
            (ProviderKind::Codex, "gpt-6.3-astra", "gpt-6.2-sol", None),
            (ProviderKind::Acp, "gemini-4-neon", "gemini-helium", None),
        ] {
            let case = format!("{kind:?} {trigger:?}");
            let h = Harness::new().await;
            let writes = |name: &str| TurnAction::RequestWrite {
                call_id: format!("write-{name}"),
                path: h.tree.join(name).to_string_lossy().into_owned(),
                content: "written".to_owned(),
                fail_after_allow: false,
            };
            let script = DoubleScript {
                session_id: "turned-down".to_owned(),
                resolved_model: Some(own.to_owned()),
                turns: vec![vec![
                    writes("src/before.rs"),
                    TurnAction::SwapModel {
                        to: other.to_owned(),
                        trigger: trigger.map(str::to_owned),
                    },
                    writes("src/after.rs"),
                    TurnAction::RequestCommand {
                        call_id: "command".to_owned(),
                        command: "echo hi".to_owned(),
                        disable_sandbox: false,
                    },
                ]],
                ..DoubleScript::default()
            };
            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-turned-down-{}-{}", kind.as_str(), std::process::id()),
            );
            let mut spec = h.session_spec(
                kind,
                &script,
                &mark,
                None,
                &[],
                &BTreeMap::new(),
                Some(own.to_owned()),
                None,
            );
            spec.policy = Arc::new(TurnsDown {
                turns_down: other,
                rules: Arc::clone(&h.policy),
                is_over: AtomicBool::new(false),
            });
            let mut session = driver_for_kind(kind).open(spec).await.unwrap();
            let turn = Turn {
                id: "one".into(),
                prompt: "go".into(),
            };
            session.control.send(turn).await.unwrap();
            let (events, ..) = collect_until_turn_end(&mut session.events).await;
            let is_allowed = |decision: &PermissionDecision| *decision == PermissionDecision::Allow;
            let answers = events.iter().filter_map(|event| match event {
                SessionEvent::Model { report, decision } if report.model == other => {
                    Some(("model", is_allowed(decision)))
                }
                SessionEvent::Permission { decision, .. } => Some(("asked", is_allowed(decision))),
                _ => None,
            });
            assert_eq!(
                answers.collect::<Vec<_>>(),
                [
                    ("asked", true),
                    ("model", false),
                    ("asked", false),
                    ("asked", false)
                ],
                "{case}"
            );
            assert!(h.tree.join("src/before.rs").exists(), "{case}");
            assert!(!h.tree.join("src/after.rs").exists(), "{case}");
            session.control.close().await.unwrap();
        }
    }

    /// A request that Claude Code's model does not take ends the turn when the session hands its
    /// work over, and when the person turned off that switch of Claude Code themselves. No other
    /// model answers, and what Claude Code signs as no model is not an answer: it is neither
    /// shown nor the last thing said. Its process stays, and nothing else says why the turn ended.
    ///
    /// Reached by: `crates/providers/src/claude.rs`
    #[tokio::test]
    async fn a_flagged_request_ends_the_turn_when_no_other_model_of_claude_code_takes_it() {
        let [own, other] = ["claude-opus-9-9", "claude-haiku-5-5"];
        let says = |text: &str| TurnAction::StreamedVoice {
            chunks: vec![text.to_string()],
        };
        let flags = TurnAction::SwapModel {
            to: other.to_string(),
            trigger: Some("refusal".to_string()),
        };
        for (when_flagged, flags) in [
            (WhenFlagged::HandsOver, flags),
            (WhenFlagged::CliChooses, TurnAction::RefuseRequest),
        ] {
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: "flagged".to_string(),
                resolved_model: Some(own.to_string()),
                turns: vec![vec![
                    says("the first words"),
                    flags,
                    says("the other model"),
                ]],
                ..DoubleScript::default()
            };
            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-flagged-{when_flagged:?}-{}", std::process::id()),
            );
            let model = Some(own.to_string());
            let kind = ProviderKind::Claude;
            let mut spec = h.session_spec(
                kind,
                &script,
                &mark,
                None,
                &[],
                &BTreeMap::new(),
                model,
                None,
            );
            spec.when_flagged = when_flagged;
            let mut session = driver_for_kind(kind).open(spec).await.unwrap();
            let turn = Turn {
                id: "flagged".into(),
                prompt: "go".into(),
            };
            session.control.send(turn).await.unwrap();
            let (events, stop, text) = collect_until_turn_end(&mut session.events).await;
            assert!(
                matches!(
                    stop,
                    StopReason::Failed(SessionFailureCause::FlaggedRequest { .. })
                ),
                "{when_flagged:?}: {stop:?}"
            );
            assert_eq!(text, "the first words", "{when_flagged:?}");
            let voice = events.iter().filter_map(|event| match event {
                SessionEvent::Voice { delta } => Some(delta.as_str()),
                _ => None,
            });
            assert_eq!(voice.collect::<String>(), "the first words");
            let mut heard = models_heard(&events).into_iter();
            assert!(heard.all(|said| said.model == own), "{when_flagged:?}");
            session.control.close().await.unwrap();
        }
    }

    /// A model that does not take a request flagged as unsafe is said as that cause, whatever the
    /// CLI calls it, so another model can take the work over. The process stays.
    ///
    /// Reached by: `crates/providers/src/claude.rs`, `crates/providers/src/codex.rs`, `crates/providers/src/acp.rs`
    #[tokio::test]
    async fn a_flagged_request_is_said_as_one_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: "unsafe".to_string(),
                turns: vec![vec![
                    TurnAction::Voice {
                        text: "the first words".to_string(),
                    },
                    TurnAction::RefuseRequest,
                ]],
                ..DoubleScript::default()
            };
            let name = format!("dc-unsafe-{}-{}", kind.as_str(), std::process::id());
            let mark = ProcessMark::new(&h.data_dir, &name);
            let mut session = h
                .open_with_options(
                    kind,
                    &script,
                    &mark,
                    None,
                    &[],
                    &BTreeMap::new(),
                    None,
                    None,
                )
                .await;
            let turn = Turn {
                id: "unsafe".into(),
                prompt: "go".into(),
            };
            session.control.send(turn).await.unwrap();
            let (_, stop, text) = collect_until_turn_end(&mut session.events).await;
            assert!(
                matches!(
                    stop,
                    StopReason::Failed(SessionFailureCause::FlaggedRequest { .. })
                ),
                "{kind:?}: {stop:?}"
            );
            assert_eq!(text, "the first words", "{kind:?}");
            assert!(
                sample_marked_processes(&mark).process_count > 0,
                "{kind:?}: its process stays"
            );
            session.control.close().await.unwrap();
        }
    }

    /// Only Claude Code has a switch to turn off, and only a session that hands its work over
    /// turns it off: it reads it in the environment that Yunta builds for the session.
    ///
    /// Reached by: `crates/providers/src/claude.rs`, `crates/providers/src/codex.rs`, `crates/providers/src/acp.rs`
    #[tokio::test]
    async fn claude_code_reads_that_a_session_hands_over_in_its_environment() {
        for kind in ALL_KINDS {
            for when_flagged in [WhenFlagged::HandsOver, WhenFlagged::CliChooses] {
                let case = format!("{}-{when_flagged:?}", kind.as_str());
                let h = Harness::new().await;
                let script = DoubleScript {
                    session_id: "switch".to_string(),
                    turns: vec![vec![TurnAction::PrintEnv]],
                    ..DoubleScript::default()
                };
                let name = format!("dc-switch-{case}-{}", std::process::id());
                let mark = ProcessMark::new(&h.data_dir, &name);
                let mut spec = h.session_spec(
                    kind,
                    &script,
                    &mark,
                    None,
                    &[],
                    &BTreeMap::new(),
                    None,
                    None,
                );
                spec.when_flagged = when_flagged;
                let mut session = driver_for_kind(kind).open(spec).await.unwrap();
                let turn = Turn {
                    id: "switch".into(),
                    prompt: "go".into(),
                };
                session.control.send(turn).await.unwrap();
                let (_, _, env) = collect_until_turn_end(&mut session.events).await;
                let off = kind == ProviderKind::Claude && when_flagged == WhenFlagged::HandsOver;
                let line = "CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK=1";
                assert_eq!(env.lines().any(|it| it == line), off, "{case}: {env}");
                session.control.close().await.unwrap();
            }
        }
    }

    /// An agent answers a change of one option with all of them, and says them all once more. Its
    /// session opens with the level it answered, its own when it refuses the one asked for, and
    /// what it repeats is not news.
    ///
    /// Reached by: `crates/providers/src/acp.rs`
    #[tokio::test]
    async fn an_agent_opens_at_the_level_it_answered() {
        for (asked, runs) in [("high", "high"), ("no-such-level", "medium")] {
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: "levels".to_string(),
                models: vec![DoubleModel::new("maker-model-9-1", "Model 9.1", &[])],
                expect_effort: Some(asked.to_string()),
                turns: vec![vec![TurnAction::Voice {
                    text: "at a level".to_string(),
                }]],
                ..DoubleScript::default()
            };
            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-level-{asked}-{}", std::process::id()),
            );
            let mut session = h
                .open_with_options(
                    ProviderKind::Acp,
                    &script,
                    &mark,
                    None,
                    &[],
                    &BTreeMap::new(),
                    Some("maker-model-9-1".to_string()),
                    Some(asked.to_string()),
                )
                .await;
            let expected = ModelReport {
                effort: Some(runs.to_owned()),
                ..ModelReport::of("maker-model-9-1")
            };
            assert_eq!(session.control.opened_with(), Some(expected), "{asked}");
            let turn = Turn {
                id: "level".into(),
                prompt: "go".into(),
            };
            session.control.send(turn).await.unwrap();
            let (events, ..) = collect_until_turn_end(&mut session.events).await;
            assert!(models_heard(&events).is_empty(), "{asked}: {events:?}");
            session.control.close().await.unwrap();
        }
    }

    /// A model the provider does not run is said as that cause, whatever the CLI calls it: by the
    /// turn it refuses, or by the end of the session of an ACP agent, which refuses it before a
    /// turn and does not go on with another of the models it lists.
    #[tokio::test]
    async fn a_refused_model_is_said_as_one_across_all_drivers() {
        for kind in ALL_KINDS {
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: "refused".to_string(),
                models: vec![DoubleModel::new("maker-model-9-1", "Model 9.1", &[])],
                turns: vec![vec![TurnAction::RefuseModel]],
                ..DoubleScript::default()
            };
            let mark = ProcessMark::new(
                &h.data_dir,
                &format!("dc-refused-{}-{}", kind.as_str(), std::process::id()),
            );
            let mut session = h
                .open_with_options(
                    kind,
                    &script,
                    &mark,
                    None,
                    &[],
                    &BTreeMap::new(),
                    Some("no-such-model".to_string()),
                    None,
                )
                .await;
            // best-effort: an agent that refused the model is gone, and its events say so.
            let _ = session
                .control
                .send(Turn {
                    id: "refused".into(),
                    prompt: "go".into(),
                })
                .await;
            let mut said = None;
            while let Some(event) = session.events.recv().await {
                said = match event {
                    SessionEvent::Ended(SessionEnd::Failed(cause)) => Some((cause, true)),
                    SessionEvent::TurnEnded {
                        stop_reason: StopReason::Failed(cause),
                        ..
                    } => Some((cause, false)),
                    _ => continue,
                };
                break;
            }
            let ends_the_session = kind == ProviderKind::Acp;
            assert!(
                matches!(
                    &said,
                    Some((SessionFailureCause::RefusedModel { .. }, ended))
                        if *ended == ends_the_session
                ),
                "{kind:?}: {said:?}"
            );
            session.control.close().await.unwrap();
            assert!(
                sample_marked_processes(&mark).process_count == 0,
                "{kind:?}"
            );
        }
    }

    /// An agent whose process ends while it takes its model said nothing against the model. Its
    /// session ends as one whose process died does, so a person reads why and is not asked for
    /// another model.
    ///
    /// Reached by: `crates/providers/src/acp.rs`
    #[tokio::test]
    async fn an_agent_that_dies_as_it_takes_its_model_did_not_refuse_it() {
        let h = Harness::new().await;
        let script = DoubleScript {
            session_id: "dies".to_string(),
            models: vec![
                DoubleModel::new("maker-model-9-1", "Model 9.1", &[]),
                DoubleModel::new("maker-model-9-2", "Model 9.2", &[]),
            ],
            expect_no_model: true,
            ..DoubleScript::default()
        };
        for asked in ["maker-model-9-1", "maker-model-9-2"] {
            let mark = ProcessMark::new(&h.data_dir, &format!("dc-{asked}-{}", std::process::id()));
            let mut session = h
                .open_with_options(
                    ProviderKind::Acp,
                    &script,
                    &mark,
                    None,
                    &[],
                    &BTreeMap::new(),
                    Some(asked.to_string()),
                    None,
                )
                .await;
            let mut end = None;
            while let Some(event) = session.events.recv().await {
                if let SessionEvent::Ended(how) = event {
                    end = Some(how);
                    break;
                }
            }
            let Some(SessionEnd::Failed(cause)) = end else {
                panic!("{asked}: {end:?}");
            };
            let said = format!("{cause:?}");
            assert!(
                !matches!(cause, SessionFailureCause::RefusedModel { .. })
                    && said.contains("to be omitted"),
                "{asked}: {said}"
            );
            session.control.close().await.unwrap();
        }
    }

    /// The box model discovery builds before the provider on the account `host_paths`: its home
    /// hidden but for `readable`, `unreadable` hidden inside what is readable, no network.
    fn discovery_box(
        host_paths: &HostPaths,
        dir: &std::path::Path,
        readable: Vec<PathBuf>,
        unreadable: Vec<PathBuf>,
        process_mark: &ProcessMark,
    ) -> Confinement {
        let gitconfig = write_session_git_config(dir).unwrap();
        let env = build_session_env(&SessionEnvSpec {
            home: &host_paths.home,
            tmpdir: dir,
            git_config_global: &gitconfig,
            path_var: &host_paths.path_var,
            user: "yunta-test",
            shell: "/bin/sh",
            process_mark,
            step_id: Some("model-discovery"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let yunta_bin = yunta_binary();
        let mut all_unreadable = vec![host_paths.home.clone()];
        all_unreadable.extend(unreadable);
        let mut all_readable = vec![yunta_bin.clone(), dir.to_path_buf()];
        all_readable.extend(readable);
        Confinement {
            tree: dir.to_path_buf(),
            writable: vec![dir.to_path_buf()],
            protected: Vec::new(),
            unreadable: all_unreadable,
            readable: all_readable,
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            session_dir: Some(dir.to_path_buf()),
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
            external: false,
            helper_binary: Some(yunta_bin),
        }
    }

    /// The launch of a question to the `cli` on `host_paths`'s `PATH`, as the daemon derives it:
    /// the value resolves it read-only under `loads: run`, with `args` after the program, and the
    /// question runs through the launch derived into `conf`. Codex gets a key Yunta hands it, as
    /// `providers.codex.secrets` does.
    fn question_launch(
        cli: KnownCli,
        host_paths: &HostPaths,
        args: Vec<String>,
        mut conf: Confinement,
        root: &std::path::Path,
    ) -> ProviderLaunch {
        let provider = ProviderId::parse(cli.profile().id).unwrap();
        let secret = SecretName::parse("LISTING_KEY").unwrap();
        let credential = cli.profile().credential_env.first();
        let mut command = vec![cli.profile().binary.to_string()];
        command.extend(args);
        let pcfg = ProviderConfig {
            cli: Some(cli),
            acp: Vec::new(),
            command,
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: credential
                .map(|name| ((*name).to_string(), secret.clone()))
                .into_iter()
                .collect(),
            gateway: None,
            loads: None,
            source_scope: Some(ConfigScope::Person),
        };
        let mut config = Config::default();
        config
            .host
            .secrets
            .insert(secret, SecretSource::Env("LISTING_KEY".to_string()));
        config.host.providers.insert(provider.clone(), pcfg);
        if let Some(name) = credential {
            conf.env.insert((*name).to_string(), "listing-key".into());
        }
        let data_dir = root.join("data");
        let conversation_dir = root.join("conversation");
        std::fs::create_dir_all(&data_dir).unwrap();
        let request = ProviderRequest {
            provider: &provider,
            config: &config,
            loads: LoadsPolicy::Run,
            state_access: StateAccess::ReadOnly,
            host_paths,
            data_dir: &data_dir,
            backend: SandboxBackend::on_host(false).unwrap(),
            remote: false,
            policy: None,
            denied_loopback_ports: &[],
            builtin_gateway: None,
            ca_bundle: CaBundle::default(),
        };
        let resolved = resolve_provider(&request, None).unwrap();
        derive_launch(
            &resolved,
            LaunchSite {
                confinement: conf,
                conversation_dir: &conversation_dir,
                run_token: None,
            },
        )
        .unwrap()
    }

    /// Two minutes for a double that does answer. Not the bound a CLI gets: macOS assesses a
    /// program just compiled on its first start, which can take longer than that alone.
    const A_FIRST_START: std::time::Duration = std::time::Duration::from_secs(120);

    /// Has `ask` ask a double of `cli` that follows `script`. A program of the CLI's name on the
    /// account's `PATH` starts the double, because `agy models` drops a session's arguments.
    async fn ask_double<T>(
        cli: KnownCli,
        script: &DoubleScript,
        ask: impl AsyncFnOnce(&ProviderLaunch, &ProcessMark, &SecretRedactor) -> T,
    ) -> T {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let bin = home.join(".local/bin");
        let dir = tmp.path().join("scratch");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let script_path = tmp.path().join("script.json");
        std::fs::write(&script_path, serde_json::to_string(script).unwrap()).unwrap();
        let double = double_binary(cli.profile().kind);
        let program = bin.join(cli.profile().binary);
        let starts = format!(
            "#!/bin/sh\nexec '{}' --script '{}' \"$@\"\n",
            double.display(),
            script_path.display()
        );
        std::fs::write(&program, starts).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host_paths = HostPaths {
            path_var: format!("{}:/usr/bin:/bin", bin.display()),
            home: home.clone(),
            system_root: home.join("system-root"),
            administrator_uid: 0,
        };
        let mark = ProcessMark::new(tmp.path(), &format!("dc-list-{}", std::process::id()));
        let readable = vec![script_path, double];
        let conf = discovery_box(&host_paths, &dir, readable, Vec::new(), &mark);
        let launch = question_launch(cli, &host_paths, Vec::new(), conf, &dir);
        let asked = ask(&launch, &mark, &SecretRedactor::default()).await;
        assert!(
            sample_marked_processes(&mark).process_count == 0,
            "{cli:?} left a process behind"
        );
        asked
    }

    async fn ask_for_models(
        cli: KnownCli,
        script: &DoubleScript,
        bound: std::time::Duration,
    ) -> Result<ProviderModels, NoList> {
        let ask = async |launch: &ProviderLaunch, mark: &ProcessMark, redactor: &SecretRedactor| {
            list_models(cli, launch, mark, redactor, bound).await
        };
        ask_double(cli, script, ask).await
    }

    async fn ask_for_quota(
        cli: KnownCli,
        script: &DoubleScript,
        bound: std::time::Duration,
    ) -> Result<QuotaReading, NoAnswer> {
        let ask = async |launch: &ProviderLaunch, mark: &ProcessMark, redactor: &SecretRedactor| {
            read_quota(cli, launch, mark, redactor, bound).await
        };
        ask_double(cli, script, ask).await
    }

    /// Every CLI offers the same three models, and each answer reads as what a person picks from:
    /// the newest of each family first, with its levels, and what a session runs by default when
    /// the CLI says it.
    #[tokio::test]
    async fn each_cli_lists_its_models_in_the_box_of_a_session() {
        for &cli in KnownCli::ALL {
            let (prefix, family) = match cli {
                KnownCli::Claude => ("claude-", "opus"),
                KnownCli::Codex => ("gpt-", "astra"),
                KnownCli::Antigravity => ("gemini-", "neon"),
            };
            let id = |version: &str| match cli {
                KnownCli::Claude => format!("{prefix}{family}-{version}"),
                KnownCli::Codex | KnownCli::Antigravity => format!("{prefix}{version}-{family}"),
            };
            let models = vec![
                DoubleModel::new(&id("9-1"), "Nine 9.1", &["low", "high"]).by_default(Some("high")),
                DoubleModel::new(&id("9-2"), "Nine 9.2", &["low", "medium", "high"]).newest(),
                DoubleModel::new(&id("9-0"), "Nine 9.0", &[]),
            ];
            let script = DoubleScript {
                models,
                ..DoubleScript::default()
            };
            let offered = ask_for_models(cli, &script, A_FIRST_START).await;
            let offered = offered.unwrap_or_else(|why| panic!("{cli:?} gave no list: {why}"));

            assert_eq!(offered.cli, Some(cli));
            let read = |model: &Model| {
                let name = model.name.clone();
                (
                    model.id.clone(),
                    name,
                    model.latest,
                    model.efforts.clone().unwrap().join(" "),
                )
            };
            assert_eq!(
                offered.models.iter().map(read).collect::<Vec<_>>(),
                [
                    (id("9-2"), "Nine 9.2".into(), true, "low medium high".into()),
                    (id("9-1"), "Nine 9.1".into(), false, "low high".into()),
                    (id("9-0"), "Nine 9.0".into(), false, String::new()),
                ],
                "{cli:?}"
            );
            // Antigravity never says what a session runs by default.
            let says = cli != KnownCli::Antigravity;
            assert_eq!(offered.default_model, says.then(|| id("9-1")), "{cli:?}");
            let default_effort = offered.models[1].default_effort.as_deref();
            assert_eq!(default_effort, says.then_some("high"), "{cli:?}");
        }
    }

    /// A CLI that refuses says why in its words, without the account it names. One that offers
    /// nothing and one that never answers are not lists either, and none leaves a process.
    #[tokio::test]
    async fn a_cli_with_no_list_says_why_and_names_no_account() {
        for &cli in KnownCli::ALL {
            let answers = |model_list: ModelListAnswer| DoubleScript {
                model_list,
                ..DoubleScript::default()
            };
            let refused =
                ask_for_models(cli, &answers(ModelListAnswer::Refuses), A_FIRST_START).await;
            let Err(NoList::Failed(why)) = refused else {
                panic!("{cli:?} must refuse: {refused:?}");
            };
            assert!(list_refusal().contains('@') && !why.contains('@'), "{why}");
            assert!(why.contains("log in again"), "{cli:?}: {why}");

            let nothing =
                ask_for_models(cli, &answers(ModelListAnswer::Models), A_FIRST_START).await;
            assert_eq!(nothing, Err(NoList::Empty), "{cli:?}");

            // The bound is short because the double answers at no time, however long it is given.
            let bound = std::time::Duration::from_millis(300);
            let hung = ask_for_models(cli, &answers(ModelListAnswer::Hangs), bound).await;
            assert_eq!(hung, Err(NoList::TooSlow), "{cli:?}");
        }
    }

    /// Every CLI has the same two windows, and each says them in its own words.
    #[tokio::test]
    async fn each_cli_says_what_is_left_of_its_plan_in_the_box_of_a_session() {
        for &cli in KnownCli::ALL {
            let plan = DoubleScript {
                quota: vec![
                    DoubleWindow::new(Lasts::Week, 84),
                    DoubleWindow::new(Lasts::FiveHours, 12),
                ],
                ..DoubleScript::default()
            };
            let reading = ask_for_quota(cli, &plan, A_FIRST_START).await;
            let reading = reading.unwrap_or_else(|why| panic!("{cli:?} says nothing: {why}"));
            assert!(reading.complete, "{cli:?}");
            assert!(!format!("{reading:?}").contains('@'), "{reading:?}");
            let read = reading.windows.iter();
            let read = read.map(|it| (it.name.as_str(), it.used_percent, it.resets_at));
            let (resets_at, _) = RESETS_AT;
            let resets_at = Some(Timestamp::from_millis(resets_at * 1000));
            let expected = match cli {
                KnownCli::Claude | KnownCli::Codex => {
                    [("5 hours", 12, resets_at), ("Week", 84, resets_at)]
                }
                KnownCli::Antigravity => [
                    ("5 hours, Gemini", 12, resets_at),
                    ("Week, Gemini", 84, resets_at),
                ],
            };
            assert_eq!(read.collect::<Vec<_>>(), expected, "{cli:?}");

            let no_plan = ask_for_quota(cli, &DoubleScript::default(), A_FIRST_START).await;
            let nothing = QuotaReading {
                windows: Vec::new(),
                complete: true,
            };
            assert_eq!(no_plan, Ok(nothing.clone()), "{cli:?}");

            // Codex would name the windows of a login beside the key.
            let on_a_key = DoubleScript {
                on_a_key: true,
                ..plan
            };
            if cli == KnownCli::Codex {
                let reading = ask_for_quota(cli, &on_a_key, A_FIRST_START).await;
                assert_eq!(reading, Ok(nothing), "{cli:?}");
            }
        }
    }

    /// Claude Code says it as each turn begins and Codex when it is asked. Antigravity says it
    /// nowhere.
    #[tokio::test]
    async fn a_session_says_that_a_key_pays_for_its_turns() {
        for kind in ALL_KINDS {
            for on_a_key in [true, false] {
                let h = Harness {
                    gives_codex_a_key: false,
                    ..Harness::new().await
                };
                let script = DoubleScript {
                    session_id: format!("payer-{}", kind.as_str()),
                    supports_load_session: true,
                    on_a_key,
                    turns: vec![vec![TurnAction::Voice {
                        text: "done".into(),
                    }]],
                    ..DoubleScript::default()
                };
                let mark = ProcessMark::new(&h.data_dir, "dc-payer");
                let mut s = h.open_with_script(kind, &script, &mark, None, &[]).await;
                let turn = Turn {
                    id: "p".into(),
                    prompt: "go".into(),
                };
                s.control.send(turn).await.unwrap();
                let (events, ..) = collect_until_turn_end(&mut s.events).await;
                let says = events.contains(&SessionEvent::PaysWithAKey);
                let can_say = kind != ProviderKind::Acp;
                assert_eq!(says, on_a_key && can_say, "{}", kind.as_str());
                s.control.close().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_cli_that_says_nothing_of_its_plan_says_why_and_names_no_account() {
        for &cli in KnownCli::ALL {
            let answers = |model_list: ModelListAnswer| DoubleScript {
                model_list,
                ..DoubleScript::default()
            };
            let refused =
                ask_for_quota(cli, &answers(ModelListAnswer::Refuses), A_FIRST_START).await;
            let Err(NoAnswer::Failed(why)) = refused else {
                panic!("{cli:?} must refuse: {refused:?}");
            };
            assert!(!why.contains('@') && why.contains("log in again"), "{why}");

            // The bound is short because the double answers at no time, however long it is given.
            let bound = std::time::Duration::from_millis(300);
            let hung = ask_for_quota(cli, &answers(ModelListAnswer::Hangs), bound).await;
            assert_eq!(hung, Err(NoAnswer::TooSlow), "{cli:?}");
        }
    }

    #[tokio::test]
    async fn codex_lists_its_models_from_a_home_toolchain_and_reads_its_built_config() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let fake_home = tmp.path().join("home");
        let toolchain_bin = fake_home.join(".local/bin");
        let codex_dir = fake_home.join(".codex");
        let dotfiles_dir = fake_home.join(".dotfiles");
        std::fs::create_dir_all(&toolchain_bin).unwrap();
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::create_dir_all(&dotfiles_dir).unwrap();
        // The person's config.toml sits behind a dotfile-manager symlink; the built home's own
        // config.toml is what the CLI reads.
        let dotfiles_cfg = dotfiles_dir.join("codex.toml");
        std::fs::write(
            &dotfiles_cfg,
            "[model_providers.custom]\nbase_url = \"https://models.example.com/api\"\n",
        )
        .unwrap();
        symlink(&dotfiles_cfg, codex_dir.join("config.toml")).unwrap();

        let fake_codex = double_binary(ProviderKind::Codex);
        let symlinked_codex = toolchain_bin.join("codex");
        symlink(&fake_codex, &symlinked_codex).unwrap();
        let host_paths = HostPaths {
            path_var: format!("{}:/usr/bin:/bin", toolchain_bin.display()),
            home: fake_home.clone(),
            system_root: fake_home.join("system-root"),
            administrator_uid: 0,
        };

        let script_dir = tmp.path().join("scripts");
        std::fs::create_dir_all(&script_dir).unwrap();
        let ok_script_path = script_dir.join("codex-list-ok.json");
        let ok_script = DoubleScript {
            session_id: "disc-1".to_string(),
            models: vec![
                DoubleModel::new("gpt-5.4-codex", "GPT-5.4-Codex", &[]).by_default(None),
                DoubleModel::new("gpt-5.4-mini", "GPT-5.4-Mini", &[]),
            ],
            expect_codex_config_readable: true,
            ..DoubleScript::default()
        };
        std::fs::write(
            &ok_script_path,
            serde_json::to_string_pretty(&ok_script).unwrap(),
        )
        .unwrap();

        let ok_dir = tmp.path().join("disc-ok");
        std::fs::create_dir_all(&ok_dir).unwrap();
        let mark = ProcessMark::new(tmp.path(), &format!("dc-disc-ok-{}", std::process::id()));
        let launch = question_launch(
            KnownCli::Codex,
            &host_paths,
            vec![
                "--script".to_string(),
                ok_script_path.to_string_lossy().into_owned(),
            ],
            discovery_box(
                &host_paths,
                &ok_dir,
                vec![ok_script_path.clone()],
                Vec::new(),
                &mark,
            ),
            &ok_dir,
        );
        let redactor = SecretRedactor::default();
        let offered = list_models(KnownCli::Codex, &launch, &mark, &redactor, A_FIRST_START)
        .await
        .expect("Codex must start through the home toolchain's symlink and read its built home's config.toml");
        assert_eq!(offered.default_model.as_deref(), Some("gpt-5.4-codex"));
        let ids: Vec<&str> = offered
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["gpt-5.4-codex", "gpt-5.4-mini"]);
    }

    #[tokio::test]
    async fn confined_codex_discovery_executes_authentic_volta_shim_layout_inside_os_sandbox() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let tmp = TempDir::new().unwrap();
        let fake_home = tmp.path().join("home");
        let volta_bin = fake_home.join(".volta/bin");
        let volta_user = fake_home.join(".volta/tools/user");
        let volta_pkg_bin = fake_home.join(".volta/tools/image/packages/codex/bin");
        let cargo_dir = fake_home.join(".cargo");
        std::fs::create_dir_all(&volta_bin).unwrap();
        std::fs::create_dir_all(&volta_user).unwrap();
        std::fs::create_dir_all(&volta_pkg_bin).unwrap();
        std::fs::create_dir_all(&cargo_dir).unwrap();
        // Plant a sibling credential file under `~/.cargo` to ensure masked `$HOME` stays sealed.
        std::fs::write(cargo_dir.join("credentials.toml"), "token = \"secret\"\n").unwrap();

        let fake_codex = double_binary(ProviderKind::Codex);
        let pkg_target = volta_pkg_bin.join("codex-real");
        symlink(&fake_codex, &pkg_target).unwrap();
        std::fs::write(
            volta_user.join("codex.json"),
            format!("{}\n", pkg_target.display()),
        )
        .unwrap();

        // Authentic Volta shim: `~/.volta/bin/codex -> ~/.volta/bin/volta-shim`.
        // The shim verifies `argv[0]` ends with `/codex` (fails if launched via canonical path!),
        // proves `~/.cargo/credentials.toml` remains unreadable inside masked `$HOME`,
        // reads `~/.volta/tools/user/codex.json`, and execs the target under `~/.volta/tools/image`.
        let volta_shim = volta_bin.join("volta-shim");
        let shim_script = r#"#!/bin/sh
set -eu
case "$0" in
  */codex) ;;
  *) echo "volta-shim: unexpected argv[0]=$0" >&2; exit 42 ;;
esac
creds="$(cat "$HOME/.cargo/credentials.toml" 2>/dev/null || true)"
if [ -n "$creds" ]; then
  echo "volta-shim: unexpected access to ~/.cargo/credentials.toml" >&2
  exit 43
fi
target="$(cat "$HOME/.volta/tools/user/codex.json")"
exec "$target" "$@"
"#;
        std::fs::write(&volta_shim, shim_script).unwrap();
        std::fs::set_permissions(&volta_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let volta_codex = volta_bin.join("codex");
        symlink(&volta_shim, &volta_codex).unwrap();

        let script_path = tmp.path().join("volta-codex.json");
        let script = DoubleScript {
            session_id: "volta-disc".to_string(),
            models: vec![DoubleModel::new("gpt-volta-auto", "Auto", &[]).by_default(None)],
            ..DoubleScript::default()
        };
        std::fs::write(&script_path, serde_json::to_string_pretty(&script).unwrap()).unwrap();

        let host_paths = HostPaths {
            path_var: format!("{}:/usr/bin:/bin", volta_bin.display()),
            home: fake_home.clone(),
            system_root: fake_home.join("system-root"),
            administrator_uid: 0,
        };
        let dir = tmp.path().join("disc");
        std::fs::create_dir_all(&dir).unwrap();
        let mark = ProcessMark::new(tmp.path(), &format!("dc-disc-volta-{}", std::process::id()));
        let launch = question_launch(
            KnownCli::Codex,
            &host_paths,
            vec![
                "--script".to_string(),
                script_path.to_string_lossy().into_owned(),
            ],
            discovery_box(
                &host_paths,
                &dir,
                vec![script_path, fake_codex],
                Vec::new(),
                &mark,
            ),
            &dir,
        );
        let redactor = SecretRedactor::default();
        let offered = list_models(KnownCli::Codex, &launch, &mark, &redactor, A_FIRST_START)
        .await
        .expect("authentic Volta shim layout must resolve argv[0] and read ~/.volta/tools inside OS sandbox");
        assert_eq!(offered.default_model.as_deref(), Some("gpt-volta-auto"));
    }

    #[tokio::test]
    async fn confined_codex_discovery_runs_mise_shim_and_enforces_nested_read_deny_under_read_allow(
    ) {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let tmp = TempDir::new().unwrap();
        let fake_home = tmp.path().join("home");
        let mise_shims = fake_home.join(".local/share/mise/shims");
        let mise_install_bin = fake_home.join(".local/share/mise/installs/codex/1.0/bin");
        let mise_cfg_dir = fake_home.join(".config/mise");
        let gh_cfg_dir = fake_home.join(".config/gh");
        let cargo_dir = fake_home.join(".cargo");
        std::fs::create_dir_all(&mise_shims).unwrap();
        std::fs::create_dir_all(&mise_install_bin).unwrap();
        std::fs::create_dir_all(&mise_cfg_dir).unwrap();
        std::fs::create_dir_all(&gh_cfg_dir).unwrap();
        std::fs::create_dir_all(&cargo_dir).unwrap();

        let fake_codex = double_binary(ProviderKind::Codex);
        let install_target = mise_install_bin.join("codex-real");
        symlink(&fake_codex, &install_target).unwrap();
        std::fs::write(
            mise_cfg_dir.join("config.toml"),
            format!("{}\n", install_target.display()),
        )
        .unwrap();
        std::fs::write(gh_cfg_dir.join("hosts.yml"), "oauth_token: secret\n").unwrap();
        std::fs::write(cargo_dir.join("other.txt"), "allowed\n").unwrap();
        std::fs::write(cargo_dir.join("credentials.toml"), "token = \"denied\"\n").unwrap();

        // Authentic mise shim: checks `argv[0]`, verifies `~/.config/gh/hosts.yml` stays
        // unreadable even though `~/.config/mise/config.toml` is granted, verifies a nested
        // unreadable path (`~/.cargo/credentials.toml`) overrides a readable one (`~/.cargo`),
        // reads `~/.config/mise/config.toml`, and execs the installed tool.
        let mise_shim = mise_shims.join("codex");
        let shim_script = r#"#!/bin/sh
set -eu
case "$0" in
  */codex) ;;
  *) echo "mise-shim: unexpected argv[0]=$0" >&2; exit 42 ;;
esac
gh_secret="$(cat "$HOME/.config/gh/hosts.yml" 2>/dev/null || true)"
if [ -n "$gh_secret" ]; then
  echo "mise-shim: unexpected access to ~/.config/gh/hosts.yml" >&2
  exit 43
fi
creds="$(cat "$HOME/.cargo/credentials.toml" 2>/dev/null || true)"
if [ -n "$creds" ]; then
  echo "mise-shim: nested read_deny ~/.cargo/credentials.toml was readable" >&2
  exit 44
fi
other="$(cat "$HOME/.cargo/other.txt")"
if [ "$other" != "allowed" ]; then
  echo "mise-shim: expected ~/.cargo/other.txt=allowed, got=$other" >&2
  exit 45
fi
target="$(cat "$HOME/.config/mise/config.toml")"
exec "$target" "$@"
"#;
        std::fs::write(&mise_shim, shim_script).unwrap();
        std::fs::set_permissions(&mise_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let script_path = tmp.path().join("mise-codex.json");
        let script = DoubleScript {
            session_id: "mise-disc".to_string(),
            models: vec![DoubleModel::new("gpt-mise-auto", "Auto", &[]).by_default(None)],
            ..DoubleScript::default()
        };
        std::fs::write(&script_path, serde_json::to_string_pretty(&script).unwrap()).unwrap();

        let host_paths = HostPaths {
            path_var: format!("{}:/usr/bin:/bin", mise_shims.display()),
            home: fake_home.clone(),
            system_root: fake_home.join("system-root"),
            administrator_uid: 0,
        };
        let dir = tmp.path().join("disc");
        std::fs::create_dir_all(&dir).unwrap();
        let mark = ProcessMark::new(tmp.path(), &format!("dc-disc-mise-{}", std::process::id()));
        let launch = question_launch(
            KnownCli::Codex,
            &host_paths,
            vec![
                "--script".to_string(),
                script_path.to_string_lossy().into_owned(),
            ],
            discovery_box(
                &host_paths,
                &dir,
                vec![script_path, fake_codex, cargo_dir.clone()],
                vec![cargo_dir.join("credentials.toml")],
                &mark,
            ),
            &dir,
        );
        let redactor = SecretRedactor::default();
        let offered = list_models(KnownCli::Codex, &launch, &mark, &redactor, A_FIRST_START)
        .await
        .expect("mise shim must read ~/.config/mise/config.toml and enforce nested read_deny inside OS sandbox");
        assert_eq!(offered.default_model.as_deref(), Some("gpt-mise-auto"));
    }

    #[tokio::test]
    async fn codex_real_wire_apply_patch_and_exec_command_argv_fixtures_enforce_policy() {
        let h = Harness::new().await;
        let allowed_patch = h.tree.join("src/patched.rs").to_string_lossy().into_owned();
        let denied_patch = h.tree.join("README.md").to_string_lossy().into_owned();
        let escalated_patch = h.tree.join("src/esc.rs").to_string_lossy().into_owned();

        let script = DoubleScript {
            session_id: "codex-real-wire".to_string(),
            turns: vec![vec![
                TurnAction::RequestApplyPatch {
                    call_id: "ap-allow".to_string(),
                    path: allowed_patch.clone(),
                    content: "pub fn patched() {}\n".to_string(),
                    grant_root: None,
                },
                TurnAction::RequestApplyPatch {
                    call_id: "ap-deny-scope".to_string(),
                    path: denied_patch.clone(),
                    content: "nope\n".to_string(),
                    grant_root: None,
                },
                TurnAction::RequestApplyPatch {
                    call_id: "ap-deny-grant-root".to_string(),
                    path: escalated_patch.clone(),
                    content: "nope\n".to_string(),
                    grant_root: Some("/tmp".to_string()),
                },
                TurnAction::RequestExecCommandArgv {
                    call_id: "exec-allow-argv".to_string(),
                    command_argv: vec!["echo".to_string(), "ok".to_string()],
                    network_escalation: false,
                },
                TurnAction::RequestExecCommandArgv {
                    call_id: "exec-allow-shell".to_string(),
                    command_argv: vec![
                        "/bin/bash".to_string(),
                        "-lc".to_string(),
                        "echo ok".to_string(),
                    ],
                    network_escalation: false,
                },
                TurnAction::RequestExecCommandArgv {
                    call_id: "exec-deny-net".to_string(),
                    command_argv: vec!["echo".to_string(), "ok".to_string()],
                    network_escalation: true,
                },
                TurnAction::Voice {
                    text: "done".to_string(),
                },
            ]],
            ..DoubleScript::default()
        };

        let mut sess = h
            .open_with_script(
                ProviderKind::Codex,
                &script,
                &ProcessMark::new(&h.data_dir, "codex-real-wire-fixtures"),
                None,
                &[],
            )
            .await;
        sess.control
            .send(Turn {
                id: "t1".to_string(),
                prompt: "apply patch and exec".to_string(),
            })
            .await
            .unwrap();
        let (events, stop, text) = collect_until_turn_end(&mut sess.events).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(text, "done");
        assert_eq!(
            std::fs::read_to_string(&allowed_patch).unwrap(),
            "pub fn patched() {}\n"
        );
        assert!(!std::path::Path::new(&denied_patch).exists());
        assert!(!std::path::Path::new(&escalated_patch).exists());

        let perms: Vec<(&str, Option<&str>, bool)> = events
            .iter()
            .filter_map(|ev| match ev {
                SessionEvent::Permission {
                    tool,
                    target,
                    decision,
                } => Some((
                    tool.as_str(),
                    target.as_deref(),
                    matches!(decision, PermissionDecision::Allow),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            perms
                .iter()
                .filter(|(t, _, ok)| *t == "applyPatchApproval" && *ok)
                .count(),
            1,
            "expected exactly 1 allowed applyPatchApproval: {perms:?}"
        );
        assert_eq!(
            perms
                .iter()
                .filter(|(t, _, ok)| *t == "applyPatchApproval" && !*ok)
                .count(),
            2,
            "expected 2 denied applyPatchApproval (out-of-scope + grantRoot): {perms:?}"
        );
        assert_eq!(
            perms
                .iter()
                .filter(|(t, _, ok)| *t == "execCommandApproval" && *ok)
                .count(),
            2,
            "expected 2 allowed execCommandApproval (direct argv + shell wrapper): {perms:?}"
        );
        assert_eq!(
            perms
                .iter()
                .filter(|(t, _, ok)| *t == "execCommandApproval" && !*ok)
                .count(),
            1,
            "expected 1 denied execCommandApproval (network escalation): {perms:?}"
        );
        sess.control.close().await.unwrap();
    }

    #[tokio::test]
    async fn drivers_sweep_stderr_holding_grandchild_and_redact_split_chunk_secrets() {
        let secret = "YUNTA_SUPER_SECRET_4242";
        for kind in ALL_KINDS {
            // 1. Split-chunk streaming voice + command permission target redaction.
            let h = Harness::new().await;
            let script = DoubleScript {
                session_id: format!("redact-{}", kind.as_str()),
                turns: vec![vec![
                    TurnAction::RequestCommand {
                        call_id: "cmd-sec".to_string(),
                        command: format!("echo token={secret}"),
                        disable_sandbox: false,
                    },
                    TurnAction::StreamedVoice {
                        chunks: vec![
                            "before YUNTA_SUPER_".to_string(),
                            "SECRET_4242 after".to_string(),
                        ],
                    },
                ]],
                ..DoubleScript::default()
            };
            let mut sess = h
                .open_with_script(
                    kind,
                    &script,
                    &ProcessMark::new(&h.data_dir, &format!("redact-stream-{}", kind.as_str())),
                    None,
                    &[secret],
                )
                .await;
            sess.control
                .send(Turn {
                    id: "t1".to_string(),
                    prompt: "stream secret".to_string(),
                })
                .await
                .unwrap();
            let (events, stop, text) = collect_until_turn_end(&mut sess.events).await;
            assert_eq!(stop, StopReason::EndTurn);
            assert!(
                !text.contains(secret),
                "{}: response leaked secret: {text}",
                kind.as_str()
            );
            let mut joined_voice = String::new();
            for ev in &events {
                match ev {
                    SessionEvent::Voice { delta } => {
                        assert!(
                            !delta.contains("YUNTA_SUPER_SECRET") && !delta.contains(secret),
                            "{}: streaming voice chunk leaked secret: `{delta}`",
                            kind.as_str()
                        );
                        joined_voice.push_str(delta);
                    }
                    SessionEvent::Permission {
                        target: Some(t), ..
                    } => {
                        assert!(
                            !t.contains(secret),
                            "{}: permission target leaked secret: `{t}`",
                            kind.as_str()
                        );
                    }
                    _ => {}
                }
            }
            assert_eq!(
                joined_voice,
                "before [REDACTED] after",
                "{}: assembled redacted voice mismatch",
                kind.as_str()
            );
            sess.control.close().await.unwrap();

            // 2. Grandchild inheriting stderr FD must never hang driver teardown.
            let launch = format!("stderr-holder-{}", kind.as_str());
            let mark = ProcessMark::new(&h.data_dir, &launch);
            let hang_script = DoubleScript {
                session_id: launch,
                turns: vec![vec![TurnAction::SpawnStderrHolderAndExit {
                    code: 17,
                    stderr: "fatal crash diagnostic".to_string(),
                }]],
                ..DoubleScript::default()
            };
            let mut hang_sess = h
                .open_with_script(kind, &hang_script, &mark, None, &[])
                .await;
            hang_sess
                .control
                .send(Turn {
                    id: "t1".to_string(),
                    prompt: "crash with grandchild".to_string(),
                })
                .await
                .unwrap();
            let ended = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(ev) = hang_sess.events.recv().await {
                    if let SessionEvent::Ended(end) = ev {
                        return Some(end);
                    }
                }
                None
            })
            .await
            .expect("driver teardown must not hang on grandchild holding stderr")
            .expect("driver must emit SessionEvent::Ended");
            assert!(
                matches!(ended, SessionEnd::Failed(SessionFailureCause::Died { .. })),
                "{}: expected Died failure, got {ended:?}",
                kind.as_str()
            );
            let surviving = sample_marked_processes(&mark);
            assert_eq!(
                surviving.process_count,
                0,
                "{}: grandchild must be swept before teardown finishes",
                kind.as_str()
            );
        }
    }

    #[tokio::test]
    async fn session_bridge_exits_promptly_when_tool_socket_closes_with_stdin_open() {
        let root = TempDir::new().unwrap();
        let sock_path = root.path().join("bridge-close.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            drop(stream);
        });

        let mut child = tokio::process::Command::new(yunta_binary())
            .args(["session-bridge", "--socket", &sock_path.to_string_lossy()])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Hold stdin open explicitly to verify `session-bridge` exits once the tool socket closes.
        let _keep_stdin_open = child.stdin.take();

        let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .expect(
                "session-bridge must exit promptly after tool socket closes even with stdin open",
            )
            .unwrap();
        assert!(
            status.success(),
            "session-bridge should exit cleanly on server close: {status:?}"
        );
        server_task.await.unwrap();
    }
}
