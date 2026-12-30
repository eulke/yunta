//! End-to-end integration tests for structured `Questions` decision validation/persistence
//! (`Engine::resolve_decision`) and native parked-session resume with graceful degradation
//! over intact worktrees.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use yunta_domain::event::{Actor, DecisionKind, EventBody, RunStatus, Surface};
use yunta_domain::id::{OptionId, Timestamp};
use yunta_domain::launch::SandboxBackend;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{DecisionResolveParams, RunRequest};
use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    ModelReport, ProviderError, ProviderRuntime, Session, SessionControl, SessionEnd, SessionEvent,
    SessionFailureCause, SessionSpec, StopReason as ProviderStopReason, Turn, TurnUsage,
};
use yunta_testkit::plans;
use yunta_workspace::git::HermeticGit;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

fn init_git_repo(dir: &Path, scratch: &Path) {
    let git = HermeticGit::new(scratch.to_path_buf(), &yunta_testkit::host::path_var())
        .expect("hermetic git");
    git.run(dir, &["init", "-b", "main"]).expect("git init");
    git.run(dir, &["add", "."]).expect("git add");
    git.run(dir, &["commit", "-m", "initial"])
        .expect("git commit");
}

async fn socket_rpc(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    wr: &mut tokio::net::unix::OwnedWriteHalf,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    wr.write_all(format!("{req}\n").as_bytes())
        .await
        .expect("write rpc");
    wr.flush().await.expect("flush rpc");
    let mut line = String::new();
    let n = reader.read_line(&mut line).await.expect("read rpc");
    assert!(n > 0, "unexpected EOF from RunToolServer");
    serde_json::from_str(&line).expect("parse rpc json")
}

#[derive(Debug, Clone)]
struct RecordedOpen {
    resume_handle: Option<String>,
    model: Option<String>,
    /// The `CODEX_HOME` the launch points the CLI at, when the provider is Codex.
    codex_home: Option<String>,
    prompts: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
enum ResumeMode {
    /// Returns a handle synchronously in `open()` and resumes cleanly on call 2.
    SyncHandleResume,
    /// Resumes like [`Self::SyncHandleResume`], and moves to another model before it asks.
    SwapBeforeAsk,
    /// Returns `None` in `open()`, sets the handle during Turn 1 (like Claude `stream-json`),
    /// and fails immediately on Turn 1 when resumed with that handle to test Turn-1 fallback.
    LateHandleFailResumedTurn1,
    /// Returns a handle in `open()`, then fails `open()` with `Protocol` error when resumed.
    FailOpenOnResume,
    /// Never records a resume handle on the parked session.
    NoHandleRecorded,
    /// Returns a handle in `open()`, then succeeds on resume `open()` with `capabilities.resume = false`.
    CapabilitiesResumeFalseOnResume,
    /// Submits declared `handoff` output before calling `ask`, then completes without re-submitting.
    SubmitOutputBeforeAsk,
    /// Submits a self-plan and parks on two independent proof exceptions.
    ContestBase { regress: bool },
}

#[derive(Clone)]
struct QuestionsTestDriver {
    mode: ResumeMode,
    tool_payload: Value,
    open_calls: Arc<AtomicUsize>,
    recorded: Arc<Mutex<Vec<RecordedOpen>>>,
}

struct TestCtrl {
    turns_tx: tokio::sync::mpsc::Sender<Turn>,
    handle: Arc<Mutex<Option<String>>>,
}

impl SessionControl for TestCtrl {
    fn send(&self, turn: Turn) -> yunta_providers::port::BoxFuture<'_, Result<(), ProviderError>> {
        let tx = self.turns_tx.clone();
        Box::pin(async move {
            tx.send(turn)
                .await
                .map_err(|_| ProviderError::Protocol("session closed".into()))
        })
    }

    fn interrupt(&self) -> yunta_providers::port::BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> yunta_providers::port::BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        self.handle.lock().ok().and_then(|g| g.clone())
    }
}

impl ProviderRuntime for QuestionsTestDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open(
        &self,
        spec: SessionSpec,
    ) -> yunta_providers::port::BoxFuture<'_, Result<Session, ProviderError>> {
        let mode = self.mode;
        let tool_payload = self.tool_payload.clone();
        let call_idx = self.open_calls.fetch_add(1, Ordering::SeqCst);
        let recorded = Arc::clone(&self.recorded);

        Box::pin(async move {
            let incoming_handle = spec.resume_handle.clone();
            let had_incoming_handle = incoming_handle.is_some();
            {
                let mut log = recorded.lock().unwrap();
                log.push(RecordedOpen {
                    resume_handle: incoming_handle.clone(),
                    model: spec.model.clone(),
                    codex_home: spec.launch.confinement.env.get("CODEX_HOME").cloned(),
                    prompts: Vec::new(),
                });
            }

            if matches!(mode, ResumeMode::FailOpenOnResume) && incoming_handle.is_some() {
                return Err(ProviderError::Protocol(
                    "remote session handle expired".to_string(),
                ));
            }

            let initial_handle = match mode {
                ResumeMode::SyncHandleResume
                | ResumeMode::SwapBeforeAsk
                | ResumeMode::CapabilitiesResumeFalseOnResume
                | ResumeMode::ContestBase { .. }
                | ResumeMode::SubmitOutputBeforeAsk
                    if call_idx == 0 =>
                {
                    Some("native-sess-42".to_string())
                }
                ResumeMode::FailOpenOnResume if call_idx == 0 => Some("stale-handle-1".to_string()),
                _ => incoming_handle.clone(),
            };
            let handle_arc = Arc::new(Mutex::new(initial_handle));
            let handle_for_task = Arc::clone(&handle_arc);

            let (turns_tx, mut turns_rx) = tokio::sync::mpsc::channel::<Turn>(4);
            let (events_tx, events_rx) = tokio::sync::mpsc::channel::<SessionEvent>(16);

            let sock_path = spec.mcp_socket.clone();
            let tree = spec.tree.clone();
            let rec_for_task = Arc::clone(&recorded);
            tokio::spawn(async move {
                if let Some(turn) = turns_rx.recv().await {
                    {
                        let mut log = rec_for_task.lock().unwrap();
                        if let Some(entry) = log.get_mut(call_idx) {
                            entry.prompts.push(turn.prompt.clone());
                        }
                    }

                    if call_idx == 0 {
                        // Write a file before parking to verify worktree remains intact across resume/fallback.
                        std::fs::write(tree.join("src/pre_park.txt"), "kept-across-park\n")
                            .expect("write pre_park file");
                        if matches!(mode, ResumeMode::LateHandleFailResumedTurn1) {
                            *handle_for_task.lock().unwrap() = Some("late-claude-uuid".to_string());
                        }
                        if matches!(mode, ResumeMode::SwapBeforeAsk) {
                            let haiku = ModelReport::of("claude-haiku-5-5");
                            let said = SessionEvent::model(spec.policy.as_ref(), haiku);
                            events_tx.send(said).await.unwrap();
                        }
                        if let Some(sock) = &sock_path {
                            let stream = UnixStream::connect(sock)
                                .await
                                .expect("connect run tool server");
                            let (rd, mut wr) = stream.into_split();
                            let mut reader = BufReader::new(rd);
                            let _init = socket_rpc(
                                &mut reader,
                                &mut wr,
                                90,
                                "initialize",
                                json!({
                                    "protocolVersion": "2025-06-18",
                                    "capabilities": {},
                                    "clientInfo": { "name": "questions-test", "version": "0.1.0" }
                                }),
                            )
                            .await;
                            wr.write_all(
                                b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
                            )
                            .await
                            .unwrap();
                            wr.flush().await.unwrap();
                            if matches!(mode, ResumeMode::SubmitOutputBeforeAsk) {
                                let sub_resp = socket_rpc(
                                    &mut reader,
                                    &mut wr,
                                    1,
                                    "tools/call",
                                    json!({
                                        "name": "submit",
                                        "arguments": {
                                            "output": "plan",
                                            "value": plans::filled(json!({
                                                "claim": "Prepared initial task plan",
                                                "steps": [{
                                                    "id": "t1",
                                                    "title": "Finish edit after answer",
                                                    "scope": ["src/**"],
                                                    "criteria": [{
                                                        "cmd": "test -f src/result.txt",
                                                        "proves": "resumed session wrote result.txt",
                                                        "proof": []
                                                    }]
                                                }]
                                            }))
                                        }
                                    }),
                                )
                                .await;
                                assert!(
                                    sub_resp.get("error").is_none()
                                        && sub_resp.pointer("/result/isError")
                                            != Some(&json!(true)),
                                    "submit tool call must succeed: {sub_resp}"
                                );
                            }
                            let calls = if matches!(mode, ResumeMode::ContestBase { .. }) {
                                let mut calls = vec![json!({
                                    "name": "submit",
                                    "arguments": {"output": "tasks", "value": tool_payload}
                                })];
                                for criterion in ["task:cli-reference:c2", "task:enforce:c1"] {
                                    calls.push(json!({
                                        "name": "contest",
                                        "arguments": {
                                            "criterion": criterion,
                                            "reason": "The fixture alone passes on the base"
                                        }
                                    }));
                                }
                                calls
                            } else {
                                vec![json!({"name": "ask", "arguments": tool_payload})]
                            };
                            for (id, call) in (2..).zip(calls) {
                                let resp =
                                    socket_rpc(&mut reader, &mut wr, id, "tools/call", call).await;
                                assert_eq!(resp["result"]["isError"], false, "{resp}");
                            }
                        }
                        let _ = events_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: ProviderStopReason::EndTurn,
                                usage: Some(TurnUsage::default()),
                                response_text: "Asked questions and waiting for person.".into(),
                            })
                            .await;
                    } else if matches!(mode, ResumeMode::LateHandleFailResumedTurn1)
                        && incoming_handle.is_some()
                    {
                        let _ = events_tx
                            .send(SessionEvent::Ended(SessionEnd::Failed(
                                SessionFailureCause::ProtocolError {
                                    message: "CLI rejected --resume late-claude-uuid".into(),
                                },
                            )))
                            .await;
                        return;
                    } else {
                        // Resumed or degraded fresh session completes the visit and verifies intact worktree.
                        assert_eq!(
                            std::fs::read_to_string(tree.join("src/pre_park.txt"))
                                .expect("pre_park file must survive parking"),
                            "kept-across-park\n"
                        );
                        std::fs::write(tree.join("src/result.txt"), "completed\n")
                            .expect("write result file");
                        if matches!(mode, ResumeMode::ContestBase { regress: true }) {
                            std::fs::write(tree.join("src/rejected.txt"), "rejected\n").unwrap();
                        }
                        let _ = events_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: ProviderStopReason::EndTurn,
                                usage: Some(TurnUsage::default()),
                                response_text: "Completed visit with person answers.".into(),
                            })
                            .await;
                    }
                }
                let _ = events_tx.send(SessionEvent::Ended(SessionEnd::Clean)).await;
            });

            Ok(Session {
                control: Arc::new(TestCtrl {
                    turns_tx,
                    handle: handle_arc,
                }),
                events: events_rx,
                capabilities: CapabilitySet {
                    resume: !matches!(mode, ResumeMode::NoHandleRecorded)
                        && !(matches!(mode, ResumeMode::CapabilitiesResumeFalseOnResume)
                            && had_incoming_handle),
                    ..CapabilitySet::default()
                },
                backend: SandboxBackend::External,
            })
        })
    }
}

fn setup_engine() -> (TempDir, Engine) {
    setup_engine_with_config(
        "version: 1\nproviders:\n  claude:\n    cli: claude\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
}

fn setup_engine_with_config(config: &str) -> (TempDir, Engine) {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn init() {}\n").unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), config).unwrap();
    init_git_repo(&repo, &scratch);

    let engine = Engine::open(
        repo,
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .expect("open engine");
    (tmp, engine)
}

fn setup_engine_with_workflow(name: &str) -> (TempDir, Engine) {
    let (tmp, engine) = setup_engine();
    save_ask_workflow(&engine, name);
    (tmp, engine)
}

fn save_ask_workflow(engine: &Engine, name: &str) {
    let yaml = r#"version: 1
description: Ask clarifying questions then edit
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    prompt: Ask the person before finishing the edit.
    permissions: edit
    scope:
      - "src/**"
"#;
    engine
        .workflows()
        .save(
            name,
            &WorkflowPlace::Project,
            yaml,
            &ExpectedRevision::Absent,
        )
        .expect("save workflow");
}

/// Reached by: `crates/engine/src/tools/session_handler.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn base_only_contests_keep_candidate_and_delivery_checks_mandatory() {
    use yunta_domain::event::{CriterionPhase, CriterionVerdict, Failure};

    for regress in [true, false] {
        let (_tmp, engine) = setup_engine();
        engine
            .workflows()
            .save(
                "proof-exceptions",
                &WorkflowPlace::Project,
                r#"version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: tasks
    plan: self
    attempts: 1
    prompt: Check the reference and enforce the fixture.
"#,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let driver = QuestionsTestDriver {
            mode: ResumeMode::ContestBase { regress },
            tool_payload: plans::filled(json!({
                "claim": "Validate generated reference",
                "steps": [
                    {
                        "id": "cli-reference", "title": "Generate reference", "scope": ["src/**"],
                        "criteria": [
                            {"cmd": "test -s src/result.txt", "proves": "output exists", "proof": []},
                            {"cmd": "test -s src/pre_park.txt && test ! -f src/rejected.txt",
                             "proves": "fixture has no rejection", "proof": ["src/pre_park.txt"]}
                        ]
                    },
                    {
                        "id": "enforce", "title": "Keep fixture", "scope": ["src/**"],
                        "criteria": [
                            {"cmd": "test -s src/pre_park.txt", "proves": "fixture exists",
                             "proof": ["src/pre_park.txt"]}
                        ]
                    }
                ],
            })),
            open_calls: Arc::clone(&opens),
            recorded: Arc::new(Mutex::new(Vec::new())),
        };
        engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));
        let actor = Actor::person("alice", Surface::Cli);
        let mut run = engine
            .start_run(
                &RunRequest {
                    workflow: "proof-exceptions".into(),
                    ..Default::default()
                },
                actor.clone(),
            )
            .await
            .unwrap();
        let contests: Vec<_> = run
            .decisions
            .iter()
            .filter(|d| d.open && d.kind == DecisionKind::Contest)
            .map(|d| engine.get_decision(&run.id, &d.id).unwrap())
            .collect();
        assert_eq!(contests.len(), 2, "{run:?}");

        for criterion in ["task:enforce:c1", "task:cli-reference:c2"] {
            let decision = contests
                .iter()
                .find(|d| d.question.contains(criterion))
                .unwrap();
            assert!(decision.question.contains("Full approval waives all three"));
            let option = OptionId::parse("approve_base").unwrap();
            assert!(
                decision
                    .menu
                    .iter()
                    .any(|m| m.offered && m.option == option),
                "the person needs a base-only choice for {criterion}: {:?}",
                decision.menu
            );
            run = engine
                .resolve_decision(
                    &DecisionResolveParams {
                        run_id: run.id.clone(),
                        decision_id: decision.id.clone(),
                        option,
                        text: None,
                        answers: BTreeMap::new(),
                        notes: Vec::new(),
                        model: None,
                        expected_revision: None,
                        outside_plan: None,
                    },
                    actor.clone(),
                )
                .await
                .unwrap();
            if criterion == "task:enforce:c1" {
                assert_eq!(run.status, RunStatus::Waiting);
                assert_eq!(run.decisions.iter().filter(|d| d.open).count(), 1);
                assert_eq!(opens.load(Ordering::SeqCst), 1);
            }
        }
        let events = engine.events_for_run(&run.id).unwrap();
        let results: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::CriteriaJudged { results, .. }
                | EventBody::DeliveryJudged { results, .. } => Some(results),
                _ => None,
            })
            .flatten()
            .collect();
        let check = |name: &str, phase: CriterionPhase| {
            results
                .iter()
                .copied()
                .find(|r| r.name == name && r.phase == phase)
                .unwrap_or_else(|| panic!("missing {phase:?} check for {name}: {results:?}"))
        };
        for name in ["task:enforce:c1", "task:cli-reference:c2"] {
            let proof = check(name, CriterionPhase::Proof);
            assert!(matches!(proof.verdict, CriterionVerdict::Skipped { .. }));
            assert!(!proof.red_on_base);
        }
        for name in ["task:cli-reference:c1", "task:enforce:c1"] {
            assert_eq!(
                check(name, CriterionPhase::Head).verdict,
                CriterionVerdict::Green
            );
        }
        let candidate = check("task:cli-reference:c2", CriterionPhase::Head);
        if regress {
            assert!(matches!(candidate.verdict, CriterionVerdict::Red { .. }));
            assert_eq!(run.status, RunStatus::Waiting);
            assert!(events.iter().any(|event| matches!(
                &event.body, EventBody::NodeFailed {failure: Failure::Criteria { red }, ..}
                    if red == &["task:cli-reference:c2"]
            )));
            assert!(!events.iter().any(|event| matches!(
                event.body,
                EventBody::TaskClosed { passed: true, .. } | EventBody::DeliveryJudged { .. }
            )));
        } else {
            assert_eq!(candidate.verdict, CriterionVerdict::Green);
            assert_eq!(run.status, RunStatus::Finished);
            for name in [
                "task:cli-reference:c1",
                "task:cli-reference:c2",
                "task:enforce:c1",
            ] {
                assert!(!check(name, CriterionPhase::Delivered).red_on_base);
                assert_eq!(
                    check(name, CriterionPhase::Delivered).verdict,
                    CriterionVerdict::Green
                );
            }
        }
    }
}

#[tokio::test]
async fn questions_answers_validated_defaults_applied_and_resumed_natively() {
    let (_tmp, engine) = setup_engine_with_workflow("ask-and-resume");
    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::SyncHandleResume,
        tool_payload: json!({
            "questions": [
                {
                    "id": "mode",
                    "text": "Which validation mode should be used?",
                    "type": "choice",
                    "values": ["strict", "lenient"],
                    "required": true
                },
                {
                    "id": "migrate",
                    "text": "Run schema migration?",
                    "type": "bool",
                    "required": true
                },
                {
                    "id": "label",
                    "text": "Optional release label?",
                    "type": "text",
                    "required": false,
                    "assumes": "default-label"
                },
                {
                    "id": "speed",
                    "text": "Execution speed profile?",
                    "type": "choice",
                    "values": ["fast", "thorough"],
                    "required": true,
                    "assumes": "fast"
                }
            ]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));

    // 1. Start run -> agent calls `yunta.ask` -> run parks in Waiting.
    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "ask-and-resume".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("start_run");
    assert_eq!(waiting.status, RunStatus::Waiting);
    let q_dec = waiting
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .expect("open questions decision");

    // 2. Resolve with structured `answers` ONLY (`text: None`), omitting both `assumes` fields.
    let mut answers = BTreeMap::new();
    answers.insert("mode".to_string(), json!("strict"));
    answers.insert("migrate".to_string(), json!(true));
    let finished = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers,
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("resolve_decision");
    assert_eq!(finished.status, RunStatus::Finished);

    // 3. Verify native resume handle & exact structured answers (including `assumes`) reached Turn 1 of resumed session.
    let opens = recorded.lock().unwrap().clone();
    assert_eq!(
        opens.len(),
        2,
        "expected initial + natively resumed session"
    );
    assert_eq!(opens[0].resume_handle, None);
    assert_eq!(
        opens[1].resume_handle.as_deref(),
        Some("native-sess-42"),
        "resumed session must receive recorded resume_handle"
    );
    let resumed_prompt = opens[1].prompts.first().expect("resumed turn prompt");
    for expected in [
        "mode: strict",
        "migrate: true",
        "label: default-label",
        "speed: fast",
    ] {
        assert!(
            resumed_prompt.contains(expected),
            "resumed prompt missing `{expected}`:\n{resumed_prompt}"
        );
    }

    // 4. Verify replay/projection preserves structured answers and no CapabilityDegraded occurred.
    let dec_view = engine
        .get_decision(&waiting.id, &q_dec.id)
        .expect("get_decision");
    let resolved_text = dec_view
        .resolved_text
        .as_deref()
        .expect("resolved_text persisted in blob store");
    for expected in [
        "mode: strict",
        "migrate: true",
        "label: default-label",
        "speed: fast",
    ] {
        assert!(
            resolved_text.contains(expected),
            "replayed decision missing `{expected}`:\n{resolved_text}"
        );
    }
    let events = engine.events_for_run(&waiting.id).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.body, EventBody::CapabilityDegraded { .. })),
        "clean native resume must not emit CapabilityDegraded"
    );
}

#[tokio::test]
async fn questions_resolve_rejects_missing_required_and_invalid_values() {
    let (_tmp, engine) = setup_engine_with_workflow("ask-validation");
    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::SyncHandleResume,
        tool_payload: json!({
            "questions": [
                {
                    "id": "mode",
                    "text": "Mode?",
                    "type": "choice",
                    "values": ["strict", "lenient"],
                    "required": true
                },
                {
                    "id": "migrate",
                    "text": "Migrate?",
                    "type": "bool",
                    "required": true
                },
                {
                    "id": "note",
                    "text": "Justification?",
                    "type": "text",
                    "required": true
                }
            ]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "ask-validation".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("start_run");
    let q_dec = waiting
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .expect("open questions decision");

    let cases: Vec<(&str, BTreeMap<String, Value>, &str)> = vec![
        (
            "missing required choice without assumes",
            BTreeMap::from([
                ("migrate".into(), json!(true)),
                ("note".into(), json!("ok")),
            ]),
            "missing_required_answer",
        ),
        (
            "blank whitespace for required text",
            BTreeMap::from([
                ("mode".into(), json!("strict")),
                ("migrate".into(), json!(true)),
                ("note".into(), json!("   ")),
            ]),
            "missing_required_answer",
        ),
        (
            "out-of-range choice value",
            BTreeMap::from([
                ("mode".into(), json!("unsupported")),
                ("migrate".into(), json!(true)),
                ("note".into(), json!("ok")),
            ]),
            "invalid_answer",
        ),
        (
            "non-boolean value for bool question",
            BTreeMap::from([
                ("mode".into(), json!("strict")),
                ("migrate".into(), json!("maybe")),
                ("note".into(), json!("ok")),
            ]),
            "invalid_answer",
        ),
        (
            "unknown question id",
            BTreeMap::from([
                ("mode".into(), json!("strict")),
                ("migrate".into(), json!(false)),
                ("note".into(), json!("ok")),
                ("bogus".into(), json!("x")),
            ]),
            "unknown_question",
        ),
    ];

    for (label, bad_answers, expected_reason) in cases {
        let err = engine
            .resolve_decision(
                &DecisionResolveParams {
                    run_id: waiting.id.clone(),
                    decision_id: q_dec.id.clone(),
                    option: OptionId::parse("answer").unwrap(),
                    text: None,
                    answers: bad_answers,
                    notes: Vec::new(),
                    model: None,
                    expected_revision: None,
                    outside_plan: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .expect_err(label);
        assert_eq!(err.code, ErrorCode::Invalid, "{label}: {err}");
        assert_eq!(
            err.rule.as_deref(),
            Some(expected_reason),
            "{label}: unexpected reason in {err}"
        );
        // Decision must remain open after every rejected attempt.
        let still_open = engine.get_decision(&waiting.id, &q_dec.id).unwrap();
        assert!(still_open.open, "{label}: decision must stay open");
    }

    // Now supply valid answers + optional freeform text and confirm completion.
    let finished = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: Some("Double-check edge cases".into()),
                answers: BTreeMap::from([
                    ("mode".into(), json!("lenient")),
                    ("migrate".into(), json!(false)),
                    ("note".into(), json!("backward compatible")),
                ]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("valid resolve_decision");
    assert_eq!(finished.status, RunStatus::Finished);

    let opens = recorded.lock().unwrap().clone();
    let resumed_prompt = opens[1].prompts.first().expect("resumed prompt");
    for expected in [
        "mode: lenient",
        "migrate: false",
        "note: backward compatible",
        "Additional comment: Double-check edge cases",
    ] {
        assert!(
            resumed_prompt.contains(expected),
            "missing `{expected}` in:\n{resumed_prompt}"
        );
    }
}

/// A conversation goes on where it was, on the model its session was asked to run, though its CLI
/// had moved to another one when it asked the person.
///
/// Reached by: `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_views.rs`
#[tokio::test]
async fn a_session_that_moved_to_another_model_resumes_natively_on_its_own() {
    let (_tmp, engine) = setup_engine_with_config(
        "version: 1\nagent_profiles:\n  builder: { provider: claude, model: claude-opus-5-6 }\n",
    );
    save_ask_workflow(&engine, "ask");
    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::SwapBeforeAsk,
        tool_payload: json!({
            "questions": [{"id": "ok", "text": "Proceed?", "type": "bool", "required": true}]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));
    let alice = || Actor::person("alice", Surface::Cli);
    let request = RunRequest {
        workflow: "ask".into(),
        ..RunRequest::default()
    };
    let waiting = engine.start_run(&request, alice()).await.unwrap();
    let moved = waiting.sessions[0].stand_in.as_ref();
    assert_eq!(moved.expect("the CLI moved").model_name, "Haiku 5.5");
    let asks = waiting.decisions.iter().find(|decision| decision.open);
    let answer = DecisionResolveParams {
        run_id: waiting.id.clone(),
        decision_id: asks.unwrap().id.clone(),
        option: OptionId::parse("answer").unwrap(),
        text: None,
        notes: Vec::new(),
        answers: BTreeMap::from([("ok".to_string(), json!(true))]),
        model: None,
        expected_revision: None,
        outside_plan: None,
    };
    let finished = engine.resolve_decision(&answer, alice()).await.unwrap();
    assert_eq!(finished.status, RunStatus::Finished);

    let opens = recorded.lock().unwrap();
    let opens = opens
        .iter()
        .map(|open| (open.model.as_deref(), open.resume_handle.as_deref()));
    let opus = Some("claude-opus-5-6");
    assert_eq!(
        opens.collect::<Vec<_>>(),
        [(opus, None), (opus, Some("native-sess-42"))]
    );
}

#[tokio::test]
async fn parked_resume_degrades_cleanly_when_driver_open_fails_with_handle() {
    let (_tmp, engine) = setup_engine_with_workflow("resume-open-fallback");
    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::FailOpenOnResume,
        tool_payload: json!({
            "questions": [{
                "id": "target",
                "text": "Target env?",
                "type": "choice",
                "values": ["staging", "prod"],
                "required": true
            }]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "resume-open-fallback".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("start_run");
    let q_dec = waiting
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .expect("open questions decision");

    let finished = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("target".into(), json!("staging"))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("resolve_decision");
    assert_eq!(finished.status, RunStatus::Finished);

    let opens = recorded.lock().unwrap().clone();
    assert_eq!(opens.len(), 3, "initial + failed resume + fresh fallback");
    assert_eq!(opens[1].resume_handle.as_deref(), Some("stale-handle-1"));
    assert_eq!(opens[2].resume_handle, None);
    let fallback_prompt = opens[2].prompts.first().expect("fallback prompt");
    assert!(
        fallback_prompt.contains("target: staging"),
        "fallback prompt must preserve answers:\n{fallback_prompt}"
    );
    assert!(
        fallback_prompt.contains("Handover Digest"),
        "fallback prompt must include Handover Digest:\n{fallback_prompt}"
    );

    let events = engine.events_for_run(&waiting.id).unwrap();
    assert!(
        events.iter().any(|e| matches!(
            &e.body,
            EventBody::CapabilityDegraded { capability, .. } if capability == "resume"
        )),
        "expected CapabilityDegraded(resume) event"
    );
}

/// A Codex conversation keeps its home: the session that parks and the native resume of its
/// conversation share one `CODEX_HOME`, and the fresh session that follows a failed resume starts
/// a conversation with a home of its own.
/// Reached by: `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_codex_resume_reuses_its_conversation_home_and_a_new_conversation_gets_another() {
    let (_tmp, engine) = setup_engine_with_config(
        "version: 1\nproviders:\n  codex:\n    cli: codex\nagent_profiles:\n  builder:\n    provider: codex\n",
    );
    save_ask_workflow(&engine, "codex-conversations");
    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::FailOpenOnResume,
        tool_payload: json!({
            "questions": [{
                "id": "target",
                "text": "Target env?",
                "type": "choice",
                "values": ["staging", "prod"],
                "required": true
            }]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "codex-conversations".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("start_run");
    let q_dec = waiting
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .expect("open questions decision");
    engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("target".into(), json!("staging"))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("resolve_decision");

    let opens = recorded.lock().unwrap().clone();
    assert_eq!(opens.len(), 3, "initial + failed resume + fresh session");
    let homes: Vec<&str> = opens
        .iter()
        .map(|open| {
            open.codex_home
                .as_deref()
                .expect("a Codex launch names its home")
        })
        .collect();
    assert_eq!(opens[1].resume_handle.as_deref(), Some("stale-handle-1"));
    assert_eq!(
        homes[0], homes[1],
        "the resume of a conversation reuses the home its first session was given"
    );
    assert_eq!(opens[2].resume_handle, None);
    assert_ne!(
        homes[2], homes[0],
        "a new conversation gets a home of its own"
    );
}

/// A native resume keeps the agent profile's instructions in its history. A fresh conversation after
/// a failed resume needs them again.
///
/// Reached by: `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn parked_resume_captures_late_handle_on_close_and_falls_back_when_turn1_fails() {
    let style = "Report risks first.";
    let (_tmp, engine) = setup_engine_with_config(&format!(
        "version: 1\nagent_profiles:\n  builder: {{ provider: claude, model: sonnet, personality: {style} }}\n"
    ));
    save_ask_workflow(&engine, "resume-turn1-fallback");
    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::LateHandleFailResumedTurn1,
        tool_payload: json!({
            "questions": [{
                "id": "confirm",
                "text": "Proceed?",
                "type": "bool",
                "required": true
            }]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "resume-turn1-fallback".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("start_run");
    let q_dec = waiting
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .expect("open questions decision");

    // Verify `SessionClosed` persisted the late-learned handle durably.
    let pre_events = engine.events_for_run(&waiting.id).unwrap();
    assert!(
        pre_events.iter().any(|e| matches!(
            &e.body,
            EventBody::SessionClosed { resume_handle: Some(h), .. } if h == "late-claude-uuid"
        )),
        "SessionClosed must persist late-learned resume_handle"
    );

    let finished = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("confirm".into(), json!(true))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("resolve_decision");
    assert_eq!(finished.status, RunStatus::Finished);

    let opens = recorded.lock().unwrap().clone();
    assert_eq!(
        opens.len(),
        3,
        "initial + failed turn-1 resume + fresh fallback"
    );
    assert_eq!(
        opens[1].resume_handle.as_deref(),
        Some("late-claude-uuid"),
        "resumed open must receive late-learned handle from SessionClosed"
    );
    assert_eq!(opens[2].resume_handle, None);
    for (open, expected) in opens.iter().zip([1, 0, 1]) {
        let prompt = open.prompts.first().expect("a turn");
        assert_eq!(prompt.matches(style).count(), expected, "{prompt}");
    }
    let fallback_prompt = opens[2].prompts.first().expect("fallback prompt");
    assert!(
        fallback_prompt.contains("confirm: true"),
        "fallback prompt must preserve answers:\n{fallback_prompt}"
    );
    assert!(
        fallback_prompt.contains("Handover Digest"),
        "fallback prompt must include Handover Digest:\n{fallback_prompt}"
    );

    let events = engine.events_for_run(&waiting.id).unwrap();
    assert!(
        events.iter().any(|e| matches!(
            &e.body,
            EventBody::CapabilityDegraded { capability, .. } if capability == "resume"
        )),
        "expected CapabilityDegraded(resume) after Turn 1 resume failure"
    );
}

#[tokio::test]
async fn parked_resume_degrades_cleanly_when_parked_session_recorded_no_handle() {
    let (_tmp, engine) = setup_engine_with_workflow("resume-no-handle");
    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::NoHandleRecorded,
        tool_payload: json!({
            "questions": [{
                "id": "branch-name",
                "text": "Branch suffix?",
                "type": "text",
                "required": true
            }]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "resume-no-handle".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("start_run");
    let q_dec = waiting
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .expect("open questions decision");

    let finished = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("branch-name".into(), json!("release-fix"))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("resolve_decision");
    assert_eq!(finished.status, RunStatus::Finished);

    let opens = recorded.lock().unwrap().clone();
    assert_eq!(opens.len(), 2, "initial + fresh fallback with no handle");
    assert_eq!(opens[1].resume_handle, None);
    let fallback_prompt = opens[1].prompts.first().expect("fallback prompt");
    assert!(
        fallback_prompt.contains("branch-name: release-fix"),
        "fresh fallback must deliver structured answers:\n{fallback_prompt}"
    );
    assert!(
        fallback_prompt.contains("Handover Digest"),
        "fresh fallback must include Handover Digest:\n{fallback_prompt}"
    );

    let events = engine.events_for_run(&waiting.id).unwrap();
    assert!(
        events.iter().any(|e| matches!(
            &e.body,
            EventBody::CapabilityDegraded { capability, .. } if capability == "resume"
        )),
        "expected CapabilityDegraded(resume) when parked handle was absent"
    );
}

#[tokio::test]
async fn questions_resolve_idempotent_on_same_answers_and_conflicts_on_different_answers() {
    let (_tmp, engine) = setup_engine_with_workflow("ask-idempotency");
    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::SyncHandleResume,
        tool_payload: json!({
            "questions": [
                {
                    "id": "mode",
                    "text": "Mode?",
                    "type": "choice",
                    "values": ["strict", "lenient"],
                    "required": true
                },
                {
                    "id": "speed",
                    "text": "Speed?",
                    "type": "choice",
                    "values": ["fast", "thorough"],
                    "required": true,
                    "assumes": "fast"
                }
            ]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "ask-idempotency".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("start_run");
    let q_dec = waiting
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .expect("open questions decision");

    // Resolve once with `mode: strict` (omitting `speed`, which defaults via `assumes: fast`).
    let first = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("mode".into(), json!("strict"))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("first resolve");
    assert_eq!(first.status, RunStatus::Finished);

    // Identical retry (and equivalent retry explicitly specifying `speed: fast`) is idempotent.
    let retry_same = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([
                    ("mode".into(), json!("strict")),
                    ("speed".into(), json!("fast")),
                ]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("bob", Surface::Cli),
        )
        .await
        .expect("equivalent retry must succeed idempotently");
    assert_eq!(retry_same.status, RunStatus::Finished);

    // Conflicting answers on the same `"answer"` option MUST return Conflict!
    let conflict = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("mode".into(), json!("lenient"))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("bob", Surface::Cli),
        )
        .await
        .expect_err("conflicting answers must fail with Conflict");
    assert_eq!(conflict.code, ErrorCode::Conflict);
    assert_eq!(conflict.rule.as_deref(), Some("decision_already_resolved"));

    // Invalid answers on an already-resolved decision also return Conflict rather than succeeding.
    let conflict_invalid = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("mode".into(), json!("bogus"))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("bob", Surface::Cli),
        )
        .await
        .expect_err("invalid second answers must return Conflict");
    assert_eq!(conflict_invalid.code, ErrorCode::Conflict);
}

#[tokio::test]
async fn native_resume_preserves_accepted_outputs_submitted_before_parking() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn init() {}\n").unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        "version: 1\nproviders:\n  claude:\n    cli: claude\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    init_git_repo(&repo, &scratch);

    let engine = Engine::open(
        repo,
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .expect("open engine");
    let yaml = r#"version: 1
description: Submit declared output then park on questions and finish on resume
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    prompt: Submit handoff output, ask a question, then complete the edit.
    permissions: edit
    scope:
      - "src/**"
    outputs:
      plan: tasks
"#;
    engine
        .workflows()
        .save(
            "submit-then-ask",
            &WorkflowPlace::Project,
            yaml,
            &ExpectedRevision::Absent,
        )
        .expect("save workflow");

    let recorded = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver = QuestionsTestDriver {
        mode: ResumeMode::SubmitOutputBeforeAsk,
        tool_payload: json!({
            "questions": [{
                "id": "confirm",
                "text": "Proceed?",
                "type": "bool",
                "required": true
            }]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded),
    };
    engine.set_provider_factory(Arc::new(move |_| Box::new(driver.clone())));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "submit-then-ask".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("start_run");
    let q_dec = waiting
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .expect("open questions decision");

    // Resumed session completes edits WITHOUT re-submitting `plan`; closing judgment must pass!
    let finished = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: q_dec.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("confirm".into(), json!(true))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("resolve_decision");
    assert_eq!(finished.status, RunStatus::Finished);
    let opens = recorded.lock().unwrap().clone();
    assert_eq!(opens.len(), 2);
    assert_eq!(opens[1].resume_handle.as_deref(), Some("native-sess-42"));
}

#[tokio::test]
async fn parked_resume_handles_capabilities_false_agent_profile_mismatch_and_minimal_event_json() {
    // 1. Persisted SessionClosed JSON omitting `resume_handle` deserializes cleanly.
    let minimal_json = json!({
        "kind": "session_closed",
        "session": "01JABCDEFGHJKMNPQRSTVWXY01",
        "reason": "completed",
        "hosts_used": []
    });
    let parsed: EventBody =
        serde_json::from_value(minimal_json).expect("SessionClosed without resume_handle");
    assert!(matches!(
        parsed,
        EventBody::SessionClosed {
            resume_handle: None,
            ..
        }
    ));

    // 2. Driver returns `capabilities.resume == false` on resume -> closes, emits CapabilityDegraded, retries fresh!
    let (_tmp1, engine1) = setup_engine_with_workflow("cap-false-resume");
    let recorded1 = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver1 = QuestionsTestDriver {
        mode: ResumeMode::CapabilitiesResumeFalseOnResume,
        tool_payload: json!({
            "questions": [{
                "id": "env",
                "text": "Env?",
                "type": "choice",
                "values": ["dev", "prod"],
                "required": true
            }]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded1),
    };
    engine1.set_provider_factory(Arc::new(move |_| Box::new(driver1.clone())));
    let waiting1 = engine1
        .start_run(
            &RunRequest {
                workflow: "cap-false-resume".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let dec1 = waiting1
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .unwrap();
    let fin1 = engine1
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting1.id.clone(),
                decision_id: dec1.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("env".into(), json!("dev"))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(fin1.status, RunStatus::Finished);
    let opens1 = recorded1.lock().unwrap().clone();
    assert_eq!(
        opens1.len(),
        3,
        "initial + cap-false rejected + fresh retry"
    );
    assert_eq!(opens1[1].resume_handle.as_deref(), Some("native-sess-42"));
    assert_eq!(opens1[2].resume_handle, None);
    let evs1 = engine1.events_for_run(&waiting1.id).unwrap();
    assert!(evs1.iter().any(|e| matches!(
        &e.body,
        EventBody::CapabilityDegraded { capability, .. } if capability == "resume"
    )));

    // 3. Agent profile override (`run.resume` with different model/provider) skips native resume with HandoverDigest
    //    and records ZERO CapabilityDegraded events.
    let tmp2 = TempDir::new().unwrap();
    let repo2 = tmp2.path().join("repo");
    let data2 = tmp2.path().join("data");
    let person2 = tmp2.path().join("person");
    let scratch2 = tmp2.path().join("scratch");
    std::fs::create_dir_all(repo2.join("src")).unwrap();
    std::fs::create_dir_all(repo2.join(".yunta")).unwrap();
    std::fs::create_dir_all(&data2).unwrap();
    std::fs::create_dir_all(&person2).unwrap();
    std::fs::create_dir_all(&scratch2).unwrap();
    std::fs::write(repo2.join("src/lib.rs"), "pub fn init() {}\n").unwrap();
    std::fs::write(
        repo2.join(".yunta/config.yaml"),
        "version: 1\nproviders:\n  claude:\n    cli: claude\n  codex:\n    cli: codex\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n  backup:\n    provider: codex\n    model: gpt-5\n",
    )
    .unwrap();
    init_git_repo(&repo2, &scratch2);

    let engine2 = Engine::open(
        repo2,
        person2,
        data2,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp2.path().join("home")),
    )
    .unwrap();
    let wf2 = r#"version: 1
description: Agent profile mismatch handover on parked resume
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    prompt: Ask then complete.
    permissions: edit
    scope:
      - "src/**"
"#;
    engine2
        .workflows()
        .save(
            "agent-profile-mismatch",
            &WorkflowPlace::Project,
            wf2,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    let recorded2 = Arc::new(Mutex::new(Vec::<RecordedOpen>::new()));
    let driver2 = QuestionsTestDriver {
        mode: ResumeMode::SyncHandleResume,
        tool_payload: json!({
            "questions": [{
                "id": "confirm",
                "text": "Go?",
                "type": "bool",
                "required": true
            }]
        }),
        open_calls: Arc::new(AtomicUsize::new(0)),
        recorded: Arc::clone(&recorded2),
    };
    engine2.set_provider_factory(Arc::new(move |_| Box::new(driver2.clone())));

    let waiting2 = engine2
        .start_run(
            &RunRequest {
                workflow: "agent-profile-mismatch".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let dec2 = waiting2
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Questions)
        .unwrap();
    engine2
        .resume_run(
            &yunta_protocol::methods::RunResumeParams {
                run_id: waiting2.id.clone(),
                agent_profile_override: Some(yunta_domain::id::AgentName::parse("backup").unwrap()),
                model: None,
                grant: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let fin2 = engine2
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting2.id.clone(),
                decision_id: dec2.id.clone(),
                option: OptionId::parse("answer").unwrap(),
                text: None,
                answers: BTreeMap::from([("confirm".into(), json!(true))]),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(fin2.status, RunStatus::Finished);
    let opens2 = recorded2.lock().unwrap().clone();
    assert_eq!(opens2.len(), 2);
    assert_eq!(
        opens2[1].resume_handle, None,
        "different agent profile must NOT pass prior provider's resume_handle"
    );
    let prompt2 = opens2[1].prompts.first().unwrap();
    assert!(
        prompt2.contains("Handover Digest") && prompt2.contains("confirm: true"),
        "agent profile switch must carry Handover Digest and structured answers:\n{prompt2}"
    );
    let evs2 = engine2.events_for_run(&waiting2.id).unwrap();
    assert!(
        !evs2.iter().any(|e| matches!(
            &e.body,
            EventBody::CapabilityDegraded { capability, .. } if capability == "resume"
        )),
        "intentional agent profile switch must not record resume CapabilityDegraded"
    );
}
