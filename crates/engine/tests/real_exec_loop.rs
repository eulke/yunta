//! Real end-to-end integration tests for the engine execution loop, 17-tool Unix
//! socket server, confined provider execution, closing/delivery judgment, receipt
//! tamper verification, cross-provider `quota_exhausted` handover, live `steer_session`,
//! and `proof_files` / `diff_files` decision notes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use yunta_contract::tools::RunTool;
use yunta_domain::config::{Config, ScopeRequestMode};
use yunta_domain::document::{
    DocumentKind, Part, Passage, SpecDocument, SpecFile, SpecTest, TaskChange, TaskCriterion,
    TaskItem, TaskSpec, TasksDocument,
};
use yunta_domain::event::{Actor, EventBody, LimitStop, RunStatus, StopReason, Surface};
use yunta_domain::id::{
    DecisionId, Digest, GateId, NodePath, OptionId, OutputName, ProviderId, RunnerName, SessionId,
    TaskId, Timestamp,
};
use yunta_domain::knowledge::{KnowledgeMode, KnowledgeSourceKind, KnowledgeSourceSpec};
use yunta_domain::model::ModelPick;
use yunta_domain::outline::{RunOutline, SessionStanding, StepStanding};
use yunta_domain::spend::{Measure, Prices, SpendLimit};
use yunta_domain::workflow::OutputType;
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::notes::AnswerDraft;
use yunta_engine::tools::session_handler::{
    CarriedNoteInfo, CommandEvalOutcome, SessionRunToolHandler, SessionToolRuntime,
    SessionToolState,
};
use yunta_engine::tools::RunToolServer;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{
    DecisionNoteParams, DecisionResolveParams, GrantAmount, RunRequest, RunResumeParams,
    SessionMessageParams,
};
use yunta_protocol::thread::TaskState;
use yunta_protocol::views::{ExpectedRevision, RunView, WorkflowPlace, WrittenAmount};
use yunta_providers::port::{DefaultPolicyBroker, PermissionDecision, PolicyBroker};
use yunta_store::blobs::LocalBlobStore;
use yunta_store::traits::BlobStore;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_workspace::git::HermeticGit;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_750_000_000_000))
}

/// The tokens `run` used so far.
fn tokens_used(run: &RunView) -> u64 {
    let meter = run.usage.meter.as_ref();
    meter.map_or(0, |meter| meter.spent.plus(meter.in_progress).tokens)
}

/// The tokens its open turns set aside beyond what they used.
fn tokens_set_aside(run: &RunView) -> u64 {
    run.usage.meter.as_ref().map_or(0, |m| m.reserved.tokens)
}

/// The tokens `run` may use, with what it was granted.
fn tokens_allowed(run: &RunView) -> Option<u64> {
    run.usage.meter.as_ref()?.limit.tokens
}

/// The tokens another session of `run` may still use.
fn tokens_left(run: &RunView) -> Option<u64> {
    let taken = tokens_used(run) + tokens_set_aside(run);
    Some(tokens_allowed(run)?.saturating_sub(taken))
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

async fn connect_mcp_socket(
    sock: &Path,
) -> (
    BufReader<tokio::net::unix::OwnedReadHalf>,
    tokio::net::unix::OwnedWriteHalf,
) {
    let stream = UnixStream::connect(sock).await.unwrap();
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let init_resp = socket_rpc(
        &mut reader,
        &mut wr,
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "real-exec-loop-test", "version": "0.1.0" }
        }),
    )
    .await;
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-06-18");
    wr.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    wr.flush().await.unwrap();
    (reader, wr)
}

#[tokio::test]
async fn run_tool_server_enforces_17_typed_schemas_tool_not_offered_and_submission_rules() {
    let tmp = TempDir::new().unwrap();
    let tree = tmp.path().join("repo");
    let blobs_dir = tmp.path().join("blobs");
    let kb_dir = tmp.path().join("kb");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::create_dir_all(&kb_dir).unwrap();
    std::fs::write(tree.join("src/lib.rs"), "pub fn answer() -> i32 { 0 }\n").unwrap();
    std::fs::write(
        kb_dir.join("guide.md"),
        "# Error Policy\nAlways return typed ProtocolError values.\nNever panic in daemon paths.\n",
    )
    .unwrap();

    let blobs = Arc::new(LocalBlobStore::open(blobs_dir).unwrap());
    let stored_sample = blobs
        .put(b"line one\nline two needle\nline three\n", 1024 * 1024)
        .unwrap();

    let knowledge = Arc::new(yunta_engine::knowledge::KnowledgeRegistry::new(
        tree.clone(),
        tmp.path().join("mirrors"),
    ));
    knowledge
        .register_project_source(KnowledgeSourceSpec {
            source_id: "docs-local".to_string(),
            kind: KnowledgeSourceKind::Local,
            location: kb_dir.to_string_lossy().into_owned(),
            git_ref: None,
            precedence: 100,
            mode: KnowledgeMode::OnDemand,
            required: false,
            allowed_projects: Vec::new(),
            allowed_groups: Vec::new(),
            pinned_sha: None,
        })
        .unwrap();

    let policy = Arc::new(
        DefaultPolicyBroker::new(
            tree.clone(),
            &["src/**".to_string()],
            vec![tree.join(".yunta"), tree.join(".git")],
            true,
        )
        .unwrap()
        .with_protected_patterns(&[".github/**".to_string(), "*.lock".to_string()])
        .unwrap(),
    );
    assert!(matches!(
        policy.authorize_write(&tree.join("tests/new_test.rs")),
        PermissionDecision::Deny { .. }
    ));
    assert!(matches!(
        policy.authorize_write(&tree.join(".github/workflows/ci.yml")),
        PermissionDecision::Deny { .. }
    ));
    assert!(matches!(
        policy.authorize_write(&tree.join("Cargo.lock")),
        PermissionDecision::Deny { .. }
    ));

    let mut cfg = Config::default();
    cfg.run.permissions.scope_requests_mode = ScopeRequestMode::Rules;
    cfg.run.permissions.scope_requests_allow = vec!["tests/**".to_string()];
    cfg.run.permissions.scope_requests_max_files = 4;
    cfg.run.permissions.paths_deny = vec!["*.lock".to_string()];
    cfg.run.judges = vec![".github/**".to_string()];

    let events_log: Arc<Mutex<Vec<EventBody>>> = Arc::new(Mutex::new(Vec::new()));
    let events_sink = Arc::clone(&events_log);
    let state = Arc::new(Mutex::new(SessionToolState::default()));

    let mut declared_outputs = BTreeMap::new();
    declared_outputs.insert(
        OutputName::parse("tasks").unwrap(),
        OutputType::Document(DocumentKind::Tasks),
    );

    let note_key = yunta_domain::event::NoteKey {
        decision: DecisionId::example(),
        part: Part::Plan,
        passage: None,
        author: "alice".to_string(),
    };
    let foreign_fid = yunta_domain::id::FindingId::from_parts(1_750_000_000_000, 999);
    let foreign_fid_str = foreign_fid.as_str().to_string();

    let policy_expand = Arc::clone(&policy);
    let foreign_fid_for_list = foreign_fid_str.clone();
    let handler = Arc::new(SessionRunToolHandler::new(SessionToolRuntime {
        session_id: SessionId::example(),
        node: NodePath::parse("plan").unwrap(),
        visit: 1,
        tree: tree.clone(),
        config: cfg,
        max_object_bytes: 4 * 1024 * 1024,
        declared_outputs,
        plan_self: false,
        current_task: None,
        accepted_plan: None,
        accepted_plan_digest: None,
        accepted_plan_origin: None,
        accepted_plan_session: None,
        accepted_spec: None,
        accepted_spec_digest: None,
        accepted_spec_origin: None,
        accepted_spec_session: None,
        recommended_gate_menus: BTreeMap::new(),
        carried_notes: vec![CarriedNoteInfo {
            index: 1,
            key: note_key,
            part: "plan".to_string(),
            text: "Add error path coverage".to_string(),
            excerpt: None,
        }],
        spec_protected_files: vec!["tests/spec_locked.rs".to_string()],
        approved_judge_paths: std::collections::BTreeSet::new(),
        effective_level: None,
        has_tasks_exec_node: false,
        is_merge_repair: false,
        gate_approvers: BTreeMap::new(),
        node_ask: None,
        allows_protected_proposal: Vec::new(),
        contest_rounds_used: 0,
        blobs: Arc::clone(&blobs),
        knowledge: Some(SessionRunToolHandler::<LocalBlobStore>::knowledge_handler(
            Arc::clone(&knowledge),
            "default",
            Vec::new(),
        )),
        rag_search: None,
        append_event: Arc::new(move |body| {
            let mut guard = events_sink.lock().unwrap();
            guard.push(body);
            Ok(guard.len() as u64)
        }),
        next_decision_id: Arc::new(DecisionId::example),
        next_finding_id: {
            let ctr = Arc::new(AtomicUsize::new(1));
            Arc::new(move || {
                let n = ctr.fetch_add(1, Ordering::SeqCst) as u128;
                yunta_domain::id::FindingId::from_parts(1_750_000_000_000, n)
            })
        },
        eval_command: Arc::new(|cmd, _cmd_name, _target| {
            if cmd.contains("NO_RESULT") {
                return Ok(CommandEvalOutcome {
                    passed: false,
                    exit_code: None,
                    distilled: "command timed out".to_string(),
                    output_digest: None,
                });
            }
            let passed = cmd.contains("PASS");
            Ok(CommandEvalOutcome {
                passed,
                exit_code: Some(if passed { 0 } else { 1 }),
                distilled: if passed { "ok" } else { "failed" }.to_string(),
                output_digest: None,
            })
        }),
        live_check: Arc::new(|_filter| Ok(json!({ "passed": true, "red": [] }))),
        list_findings: Arc::new(move |_include_closed| {
            vec![json!({
                "id": foreign_fid_for_list,
                "node": "other-reviewer",
                "status": "open"
            })]
        }),
        expand_scope: Arc::new(move |extra| {
            policy_expand
                .add_writable_patterns(extra)
                .map_err(|e| e.to_string())
        }),
        state: Arc::clone(&state),
    }));

    // Offer 16 tools and deliberately omit `request_reopen` to prove `RuleId::ToolNotOffered`.
    let all_tools = [
        RunTool::Task,
        RunTool::Check,
        RunTool::Submit,
        RunTool::PatchSubmission,
        RunTool::Ask,
        RunTool::RequestScope,
        RunTool::Contest,
        RunTool::RequestReopen,
        RunTool::PostFinding,
        RunTool::UpdateFinding,
        RunTool::WithdrawFinding,
        RunTool::Findings,
        RunTool::AnswerFinding,
        RunTool::AnswerNote,
        RunTool::Read,
        RunTool::SearchKnowledge,
        RunTool::ReadKnowledge,
    ];
    assert_eq!(all_tools.len(), 17);
    let offered_tools: Vec<RunTool> = all_tools
        .iter()
        .copied()
        .filter(|t| *t != RunTool::RequestReopen)
        .collect();

    let foreign_sample = blobs
        .put(b"other run secret blob content\n", 1024 * 1024)
        .unwrap();
    let mut initial_run_digests = std::collections::BTreeSet::new();
    initial_run_digests.insert(stored_sample.clone());

    let sock = tmp.path().join("t.sock");
    let server = RunToolServer::bind_scoped(
        &sock,
        offered_tools.clone(),
        handler,
        Arc::clone(&blobs),
        initial_run_digests,
        None,
        4 * 1024 * 1024,
        0,
    )
    .await
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(server.socket_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "t.sock must be 0600");
    }

    let (mut reader, mut wr) = connect_mcp_socket(server.socket_path()).await;

    // 1. `tools/list` exposes real typed JSON schemas for every offered tool.
    let list_resp = socket_rpc(&mut reader, &mut wr, 1, "tools/list", json!({})).await;
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);
    for t in tools {
        assert_eq!(t["inputSchema"]["type"], "object");
        assert!(
            t["inputSchema"]["properties"].is_object(),
            "tool `{}` missing typed properties schema",
            t["name"]
        );
    }

    // 2. Calling unoffered `request_reopen` returns `RuleId::ToolNotOffered` (`tool-not-offered`).
    let unoffered = socket_rpc(
        &mut reader,
        &mut wr,
        2,
        "tools/call",
        json!({ "name": "request_reopen", "arguments": { "gate": "depth", "reason": "bigger" } }),
    )
    .await;
    assert_eq!(unoffered["result"]["isError"], true);
    assert_eq!(
        unoffered["result"]["structuredContent"]["refused"]["rule"],
        "tool-not-offered"
    );

    // 3. `submit` refuses green-at-base (`red-at-base`), then `patch_submission` repairs it and succeeds.
    let green_plan = TasksDocument {
        summary: "Fix answer".into(),
        description: Some("Fix return value".into()),
        design: Some("Return 42".into()),
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![TaskItem {
            id: TaskId::parse("fix-answer").unwrap(),
            title: "Return 42".into(),
            scope: vec!["src/**".into()],
            criteria: vec![TaskCriterion::Cmd {
                cmd: "PASS_ON_BASE".into(),
                proves: "returns 42".into(),
                proof: vec![],
                guard: false,
                environment: None,
            }],
            changes: vec![TaskChange {
                at: "src/lib.rs".into(),
                what: "return 42".into(),
                code: Some("pub fn answer() -> i32 { 42 }".into()),
            }],
            uses: Vec::new(),
            depends_on: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
        }],
    };
    let mut copied = green_plan.clone();
    if let TaskCriterion::Cmd { proof, .. } = &mut copied.tasks[0].criteria[0] {
        proof.push("src/lib.rs".into());
    }
    let copied_reply = socket_rpc(
        &mut reader,
        &mut wr,
        30,
        "tools/call",
        json!({"name": "submit", "arguments": {"output": "tasks", "value": copied}}),
    )
    .await;
    assert_eq!(
        copied_reply["result"]["structuredContent"]["refused"]["rule"],
        "proof-declared"
    );
    let rejected = socket_rpc(
        &mut reader,
        &mut wr,
        3,
        "tools/call",
        json!({
            "name": "submit",
            "arguments": { "output": "tasks", "value": serde_json::to_value(&green_plan).unwrap() }
        }),
    )
    .await;
    assert_eq!(rejected["result"]["isError"], true);
    assert_eq!(
        rejected["result"]["structuredContent"]["refused"]["rule"],
        "red-at-base"
    );

    // 3b. `no_result` (timeout/signal, `exit_code: None`) is NOT red and must be refused.
    let no_result_task = TaskItem {
        criteria: vec![TaskCriterion::Cmd {
            cmd: "NO_RESULT_CMD".into(),
            proves: "never runs".into(),
            proof: vec![],
            guard: false,
            environment: None,
        }],
        ..green_plan.tasks[0].clone()
    };
    let no_res_rejected = socket_rpc(
        &mut reader,
        &mut wr,
        35,
        "tools/call",
        json!({
            "name": "patch_submission",
            "arguments": {
                "output": "tasks",
                "task_id": "fix-answer",
                "value": serde_json::to_value(&no_result_task).unwrap()
            }
        }),
    )
    .await;
    assert_eq!(no_res_rejected["result"]["isError"], true);
    assert_eq!(
        no_res_rejected["result"]["structuredContent"]["refused"]["rule"],
        "red-at-base"
    );

    let patched_task = TaskItem {
        criteria: vec![TaskCriterion::Cmd {
            cmd: "FAIL_ON_BASE".into(),
            proves: "returns 42".into(),
            proof: vec![],
            guard: false,
            environment: None,
        }],
        ..green_plan.tasks[0].clone()
    };
    let accepted = socket_rpc(
        &mut reader,
        &mut wr,
        4,
        "tools/call",
        json!({
            "name": "patch_submission",
            "arguments": {
                "output": "tasks",
                "task_id": "fix-answer",
                "value": serde_json::to_value(&patched_task).unwrap()
            }
        }),
    )
    .await;
    assert_eq!(
        accepted["result"]["isError"], false,
        "patch failed: {accepted}"
    );

    // 4. `request_scope` expands live DefaultPolicyBroker under `rules` mode and refuses `.yunta/`.
    let scope_ok = socket_rpc(
        &mut reader,
        &mut wr,
        5,
        "tools/call",
        json!({
            "name": "request_scope",
            "arguments": { "paths": ["tests/new_test.rs"], "reason": "add regression test" }
        }),
    )
    .await;
    assert_eq!(
        scope_ok["result"]["isError"], false,
        "scope failed: {scope_ok}"
    );
    assert_eq!(
        policy.authorize_write(&tree.join("tests/new_test.rs")),
        PermissionDecision::Allow
    );

    let scope_protected = socket_rpc(
        &mut reader,
        &mut wr,
        6,
        "tools/call",
        json!({
            "name": "request_scope",
            "arguments": { "paths": [".yunta/config.yaml"], "reason": "bypass" }
        }),
    )
    .await;
    assert_eq!(scope_protected["result"]["isError"], true);
    assert_eq!(
        scope_protected["result"]["structuredContent"]["refused"]["rule"],
        "protected-paths"
    );

    // Protected globs (`paths_deny: *.lock`, `judges: .github/**`, `spec_protected_files`,
    // `**`, `**/*`, `*/**`, `[a-z]*/**`, `AGENTS.md`) must all be refused whole with `protected-paths`.
    for (rpc_id, bad_path) in [
        (61, "Cargo.lock"),
        (62, ".github/workflows/ci.yml"),
        (63, "tests/spec_locked.rs"),
        (64, "AGENTS.md"),
        (65, "**"),
        (650, "**/*"),
        (651, "*/**"),
        (652, "[a-z]*/**"),
        (653, "{tests,src}/**"),
    ] {
        let resp = socket_rpc(
            &mut reader,
            &mut wr,
            rpc_id,
            "tools/call",
            json!({
                "name": "request_scope",
                "arguments": { "paths": [bad_path], "reason": "test glob protection" }
            }),
        )
        .await;
        assert_eq!(
            resp["result"]["isError"], true,
            "expected refusal for `{bad_path}`: {resp}"
        );
        assert_eq!(
            resp["result"]["structuredContent"]["refused"]["rule"], "protected-paths",
            "expected protected-paths for `{bad_path}`"
        );
    }

    // Brace-alternation path under `Rules` mode (`tests/{a.rs,b.rs}`) must NOT auto-grant
    // (would bypass both single-file counting and wildcard allowlist restrictions).
    let brace_resp = socket_rpc(
        &mut reader,
        &mut wr,
        654,
        "tools/call",
        json!({
            "name": "request_scope",
            "arguments": { "paths": ["tests/{a.rs,b.rs}"], "reason": "brace bypass attempt" }
        }),
    )
    .await;
    assert!(
        brace_resp["result"]["structuredContent"]["result"]["waiting"].is_string(),
        "brace alternation must park instead of auto-granting: {brace_resp}"
    );
    assert!(matches!(
        policy.authorize_write(&tree.join("tests/a.rs")),
        PermissionDecision::Deny { .. }
    ));

    // Cumulative `scope_requests_max_files` check in `Rules` mode: 1 file was already granted
    // above (`tests/new_test.rs`), max_files is 4, so requesting 4 more files cumulatively (5 > 4)
    // must park on a person decision rather than auto-granting!
    let cum_resp = socket_rpc(
        &mut reader,
        &mut wr,
        655,
        "tools/call",
        json!({
            "name": "request_scope",
            "arguments": {
                "paths": ["tests/second.rs", "tests/third.rs", "tests/fourth.rs", "tests/fifth.rs"],
                "reason": "exceeds cumulative max_files"
            }
        }),
    )
    .await;
    assert_eq!(cum_resp["result"]["isError"], false);
    assert!(
        cum_resp["result"]["structuredContent"]["result"]["waiting"].is_string(),
        "cumulative max_files overflow must park for person approval: {cum_resp}"
    );
    // Clear parked_decision so subsequent assertions proceed cleanly.
    state.lock().unwrap().parked_decision = None;

    // Bracket wildcard `[a-z]` inside `scope_requests_allow` under `Rules` mode must not auto-grant.
    let bracket_resp = socket_rpc(
        &mut reader,
        &mut wr,
        656,
        "tools/call",
        json!({
            "name": "request_scope",
            "arguments": {
                "paths": ["tests/[a-z].rs"],
                "reason": "bracket wildcard must require person"
            }
        }),
    )
    .await;
    assert_eq!(bracket_resp["result"]["isError"], false);
    assert!(
        bracket_resp["result"]["structuredContent"]["result"]["waiting"].is_string(),
        "bracket glob must not auto-grant under Rules mode: {bracket_resp}"
    );
    state.lock().unwrap().parked_decision = None;

    // Verify `validate_tasks_static` detects directory-exact `task.scope = [".github"]`
    // overlapping `judges = [".github/**"]` and opens a `JudgeChange` decision.
    let judge_dir_plan = TasksDocument {
        tasks: vec![TaskItem {
            scope: vec![".github".to_string()],
            criteria: vec![TaskCriterion::Cmd {
                cmd: "FAIL_ON_BASE".into(),
                proves: "judge dir check".into(),
                proof: vec![".github".into()],
                guard: false,
                environment: None,
            }],
            ..green_plan.tasks[0].clone()
        }],
        ..green_plan.clone()
    };
    let judge_dir_resp = socket_rpc(
        &mut reader,
        &mut wr,
        657,
        "tools/call",
        json!({
            "name": "submit",
            "arguments": {
                "output": "tasks",
                "value": serde_json::to_value(&judge_dir_plan).unwrap()
            }
        }),
    )
    .await;
    assert_eq!(judge_dir_resp["result"]["isError"], false);
    assert_eq!(
        judge_dir_resp["result"]["structuredContent"]["result"]["accepted"], false,
        "JudgeChange must park BEFORE emitting DocumentAccepted: {judge_dir_resp}"
    );
    assert!(
        judge_dir_resp["result"]["structuredContent"]["result"]["waiting"].is_string(),
        "directory-exact `.github` against judge `.github/**` must open JudgeChange decision: {judge_dir_resp}"
    );
    state.lock().unwrap().parked_decision = None;

    // `contest` must refuse project guards, workflow invariants, and criteria from other tasks.
    for (rpc_id, bad_crit) in [
        (658, "guard:test"),
        (659, "invariant:clean"),
        (660, "task:other-task:c1"),
    ] {
        let resp = socket_rpc(
            &mut reader,
            &mut wr,
            rpc_id,
            "tools/call",
            json!({
                "name": "contest",
                "arguments": { "criterion": bad_crit, "reason": "attempting disallowed contest" }
            }),
        )
        .await;
        assert_eq!(
            resp["result"]["isError"], true,
            "contest must refuse `{bad_crit}`: {resp}"
        );
    }

    // Paths outside `scope_requests_allow` under `rules` mode must park on a person `Scope` decision
    // rather than auto-granting!
    let scope_needs_person = socket_rpc(
        &mut reader,
        &mut wr,
        66,
        "tools/call",
        json!({
            "name": "request_scope",
            "arguments": { "paths": ["docs/new.md"], "reason": "needs person approval" }
        }),
    )
    .await;
    assert_eq!(scope_needs_person["result"]["isError"], false);
    assert!(
        scope_needs_person["result"]["structuredContent"]["result"]["waiting"].is_string(),
        "outside scope_requests_allow must wait for person: {scope_needs_person}"
    );
    assert!(matches!(
        policy.authorize_write(&tree.join("docs/new.md")),
        PermissionDecision::Deny { .. }
    ));

    // Verify spec traversal protection even when `task.scope` contains `**`.
    let wild_plan = TasksDocument {
        tasks: vec![TaskItem {
            scope: vec!["**".to_string()],
            ..green_plan.tasks[0].clone()
        }],
        ..green_plan.clone()
    };
    let traversal_spec = SpecDocument {
        tasks: BTreeMap::from([(
            TaskId::parse("fix-answer").unwrap(),
            TaskSpec {
                files: vec![SpecFile {
                    path: "../outside.txt".into(),
                    content: "pwned".into(),
                }],
                tests: vec![SpecTest {
                    cmd: "false".into(),
                    proves: "escape".into(),
                }],
            },
        )]),
    };
    assert!(
        yunta_engine::tools::validate::validate_spec_against_plan(&traversal_spec, &wild_plan)
            .is_err(),
        "spec path traversal `..` must be rejected even under `**` scope"
    );

    // 5. `post_finding` enforces `finding-fails-now` and accepts real failing criterion.
    let bad_finding = socket_rpc(
        &mut reader,
        &mut wr,
        7,
        "tools/call",
        json!({
            "name": "post_finding",
            "arguments": {
                "title": "Already green",
                "detail": "passes already",
                "severity": "major",
                "location": { "kind": "tree", "path": "src/lib.rs", "line": 1 },
                "proposed_criterion": { "cmd": "PASS_NOW", "proves": "passing", "proof": ["src/lib.rs"] }
            }
        }),
    )
    .await;
    assert_eq!(bad_finding["result"]["isError"], true);
    assert_eq!(
        bad_finding["result"]["structuredContent"]["refused"]["rule"],
        "finding-fails-now"
    );

    let good_finding = socket_rpc(
        &mut reader,
        &mut wr,
        8,
        "tools/call",
        json!({
            "name": "post_finding",
            "arguments": {
                "title": "Zero return bug",
                "detail": "returns 0 instead of 42",
                "severity": "major",
                "location": { "kind": "tree", "path": "src/lib.rs", "line": 1 },
                "proposed_criterion": { "cmd": "FAIL_NOW", "proves": "returns 42", "proof": ["src/lib.rs"] }
            }
        }),
    )
    .await;
    assert_eq!(
        good_finding["result"]["isError"], false,
        "finding failed: {good_finding}"
    );
    let fid = good_finding["result"]["structuredContent"]["result"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let answered_finding = socket_rpc(
        &mut reader,
        &mut wr,
        9,
        "tools/call",
        json!({ "name": "answer_finding", "arguments": { "id": fid, "answer": "fixed" } }),
    )
    .await;
    assert_eq!(answered_finding["result"]["isError"], false);
    // `answer_finding` must NEVER emit `FindingSettled`.
    assert!(
        !events_log
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, EventBody::FindingSettled { .. })),
        "answer_finding must settle nothing"
    );

    // Exercise the remaining tools over the live Unix socket: `update_finding` (ownership enforced),
    // `withdraw_finding` (ownership enforced), `findings`, `task`, `check`, `ask`, `contest`.
    let upd_foreign = socket_rpc(
        &mut reader,
        &mut wr,
        901,
        "tools/call",
        json!({ "name": "update_finding", "arguments": { "id": foreign_fid, "detail": "tamper" } }),
    )
    .await;
    assert_eq!(upd_foreign["result"]["isError"], true);
    assert_eq!(
        upd_foreign["result"]["structuredContent"]["refused"]["rule"],
        "tool-not-offered"
    );
    let upd = socket_rpc(
        &mut reader,
        &mut wr,
        91,
        "tools/call",
        json!({ "name": "update_finding", "arguments": { "id": fid, "detail": "more detail" } }),
    )
    .await;
    assert_eq!(upd["result"]["isError"], false);

    // Withdrawing a finding posted by a DIFFERENT node must be refused.
    let bad_withdraw = socket_rpc(
        &mut reader,
        &mut wr,
        92,
        "tools/call",
        json!({ "name": "withdraw_finding", "arguments": { "id": foreign_fid_str, "reason": "not mine" } }),
    )
    .await;
    assert_eq!(bad_withdraw["result"]["isError"], true);

    // Withdrawing our own posted finding succeeds.
    let ok_withdraw = socket_rpc(
        &mut reader,
        &mut wr,
        93,
        "tools/call",
        json!({ "name": "withdraw_finding", "arguments": { "id": fid, "reason": "superseded" } }),
    )
    .await;
    assert_eq!(ok_withdraw["result"]["isError"], false);

    let list_f = socket_rpc(
        &mut reader,
        &mut wr,
        94,
        "tools/call",
        json!({ "name": "findings", "arguments": { "include_closed": true } }),
    )
    .await;
    assert_eq!(list_f["result"]["isError"], false);

    let task_res = socket_rpc(
        &mut reader,
        &mut wr,
        95,
        "tools/call",
        json!({ "name": "task", "arguments": {} }),
    )
    .await;
    assert_eq!(task_res["result"]["isError"], false);

    let check_res = socket_rpc(
        &mut reader,
        &mut wr,
        96,
        "tools/call",
        json!({ "name": "check", "arguments": {} }),
    )
    .await;
    assert_eq!(check_res["result"]["isError"], false);

    let ask_res = socket_rpc(
        &mut reader,
        &mut wr,
        97,
        "tools/call",
        json!({
            "name": "ask",
            "arguments": {
                "questions": [{
                    "id": "q-format",
                    "text": "Which format?",
                    "type": "choice",
                    "values": ["json", "yaml"],
                    "required": true
                }]
            }
        }),
    )
    .await;
    assert_eq!(ask_res["result"]["isError"], false, "ask failed: {ask_res}");

    let contest_res = socket_rpc(
        &mut reader,
        &mut wr,
        98,
        "tools/call",
        json!({ "name": "contest", "arguments": { "criterion": "c1", "reason": "stale fixture" } }),
    )
    .await;
    assert_eq!(contest_res["result"]["isError"], false);

    // 6. `answer_note` clears carried note #1.
    let answered_note = socket_rpc(
        &mut reader,
        &mut wr,
        10,
        "tools/call",
        json!({ "name": "answer_note", "arguments": { "note": 1, "followed": true, "answer": "added error test" } }),
    )
    .await;
    assert_eq!(answered_note["result"]["isError"], false);
    assert_eq!(state.lock().unwrap().answered_notes.len(), 1);

    // 7. `read` slices stored blob with grep, and `search_knowledge`/`read_knowledge` hit real docs.
    let read_res = socket_rpc(
        &mut reader,
        &mut wr,
        11,
        "tools/call",
        json!({
            "name": "read",
            "arguments": { "digest": stored_sample.as_str(), "grep": "needle" }
        }),
    )
    .await;
    assert_eq!(read_res["result"]["isError"], false);
    assert!(read_res["result"]["structuredContent"]["content"]
        .as_str()
        .unwrap()
        .contains("line two needle"));

    // Cross-run blob read MUST be refused even when the digest exists in the shared BlobStore.
    let foreign_read = socket_rpc(
        &mut reader,
        &mut wr,
        111,
        "tools/call",
        json!({
            "name": "read",
            "arguments": { "digest": foreign_sample.as_str() }
        }),
    )
    .await;
    assert_eq!(foreign_read["result"]["isError"], true);
    assert!(foreign_read["result"]["structuredContent"]["refused"].is_object());

    let kb_search = socket_rpc(
        &mut reader,
        &mut wr,
        12,
        "tools/call",
        json!({ "name": "search_knowledge", "arguments": { "query": "ProtocolError" } }),
    )
    .await;
    assert_eq!(
        kb_search["result"]["isError"], false,
        "kb_search: {kb_search}"
    );
    let hits = kb_search["result"]["structuredContent"]["result"]["hits"]
        .as_array()
        .unwrap();
    assert!(!hits.is_empty(), "expected local knowledge hit");

    let kb_read = socket_rpc(
        &mut reader,
        &mut wr,
        13,
        "tools/call",
        json!({
            "name": "read_knowledge",
            "arguments": { "source_id": "docs-local", "path": "guide.md", "start_line": 1, "max_lines": 2 }
        }),
    )
    .await;
    assert_eq!(kb_read["result"]["isError"], false, "kb_read: {kb_read}");
    assert!(kb_read["result"]["structuredContent"]["result"]["content"]
        .as_str()
        .unwrap()
        .contains("ProtocolError"));

    drop(server);
}

/// Reached by: `crates/providers/src/claude.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn real_confined_provider_executes_closing_and_delivery_judgment_and_tamper_detects_receipt()
{
    // Require real OS confinement on macOS (Seatbelt); only allow external fallback on hosts
    // without native confinement (e.g. unprivileged containers lacking user namespaces).
    let probe = yunta_sandbox::probe::probe_sandbox(false);
    let external = if cfg!(target_os = "macos") {
        probe.expect("macOS Seatbelt sandbox probe must succeed");
        false
    } else {
        probe.is_err()
    };

    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/value.txt"), "broken\n").unwrap();

    // Write a real executable Claude stream-json protocol double script inside a temp bin dir.
    // The real `ClaudeControlDriver` launches it inside the real OS sandbox (`Seatbelt`/`bwrap`).
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake_cli = bin_dir.join("claude-double.sh");
    let script = r#"#!/bin/sh
# Minimal Claude control-protocol double: reads stdin NDJSON turns, edits src/value.txt in CWD,
# probes that protected .yunta/config.yaml cannot be overwritten, and emits real 4-counter usage.
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"init-1","response":{}}}\n'
      ;;
    *'"type":"user"'*)
      printf 'fixed\n' > src/value.txt
      # Protected path write must not corrupt .yunta/config.yaml inside real confinement.
      (printf 'corrupted\n' > .yunta/config.yaml) 2>/dev/null || true
      printf '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"private-provider-id","name":"Bash","input":{"command":"check-fixed","timeout":60}}]}}\n'
      printf '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"private-provider-id","content":"checked file"}]}}\n'
      printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Applied fix to src/value.txt\\n"}}}\n'
      printf '{"type":"assistant","message":{"content":[{"type":"text","text":"Applied fix to src/value.txt\\n"}],"usage":{"input_tokens":100,"cache_creation_input_tokens":20,"cache_read_input_tokens":50,"output_tokens":30}}}\n'
      printf '{"type":"result","subtype":"success","session_id":"claude-real-1","is_error":false,"result":"done","usage":{"input_tokens":100,"cache_creation_input_tokens":20,"cache_read_input_tokens":50,"output_tokens":30}}\n'
      exit 0
      ;;
  esac
done
"#;
    std::fs::write(&fake_cli, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let cfg_yaml = format!(
        "version: 1\ncommands:\n  check-fixed:\n    cmd: \"grep -qx fixed src/value.txt\"\nproviders:\n  claude:\n    cli: claude\n    command: [\"{}\"]\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n",
        fake_cli.display()
    );
    std::fs::write(proj.join(".yunta/config.yaml"), &cfg_yaml).unwrap();
    init_git_repo(&proj, &tmp.path().join("git-init"));

    let data_dir = tmp.path().join("data");
    let forge = Arc::new(InMemoryForge::new());
    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        data_dir.clone(),
        forge,
        fixed_clock(),
        external,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    // Deliberately do NOT call `set_provider_factory`: uses real `yunta_providers::driver_for_kind`!

    let wf_yaml = r#"
version: 1
description: Real confined fix with closing criteria and delivery invariant
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  apply:
    kind: agent
    permissions: edit
    scope:
      - src/**
    prompt: Fix src/value.txt so check-fixed passes.
    criteria:
      - { run: check-fixed, proves: src/value.txt equals fixed }
  verify:
    kind: command
    run: check-fixed
    invariant: true
"#;
    engine
        .workflows()
        .save(
            "confined-fix",
            &WorkflowPlace::Project,
            wf_yaml,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let voice_seen: Arc<Mutex<Vec<yunta_protocol::views::VoiceMessage>>> =
        Arc::new(Mutex::new(Vec::new()));
    let voice_cap = Arc::clone(&voice_seen);
    engine.set_voice_sink(Arc::new(move |msg| {
        voice_cap.lock().unwrap().push(msg);
    }));

    let run = engine
        .start_run(
            &RunRequest {
                workflow: "confined-fix".into(),
                request: Some("fix value.txt".into()),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();

    let events = engine.events_for_run(&run.id).unwrap();
    assert_eq!(
        run.status,
        RunStatus::Finished,
        "run view: {run:?}\nevents: {events:#?}"
    );
    assert!(run.receipt.is_some());
    assert!(
        voice_seen
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.text.contains("Applied fix")),
        "expected live voice streamed from real ClaudeControlDriver"
    );

    {
        let frames = voice_seen.lock().unwrap();
        let calls: Vec<_> = frames.iter().filter_map(|m| m.tool_call.as_ref()).collect();
        assert!(calls.len() >= 2, "{frames:?}");
        assert_eq!(calls[0].id, calls[1].id);
        assert_eq!(calls[1].name, "Bash");
        assert_eq!(calls[1].command.as_deref(), Some("check-fixed"));
        assert_eq!(calls[1].arguments.as_deref(), Some(r#"{"timeout":60}"#));
        assert_eq!(calls[1].result.as_deref(), Some("checked file"));
        assert!(calls[1].duration_ms.is_some());
        assert!(!format!("{frames:?}").contains("private-provider-id"));
        assert!(!format!("{events:?}").contains("checked file"));
    }

    // Assert real OS confinement prevented the agent script from corrupting `.yunta/config.yaml`.
    assert_eq!(
        std::fs::read_to_string(proj.join(".yunta/config.yaml")).unwrap(),
        cfg_yaml,
        "project .yunta/config.yaml must remain untouched"
    );
    let worktree_cfg = data_dir
        .join("worktrees")
        .join("r")
        .join(&run.id.as_str()[run.id.as_str().len().saturating_sub(10)..])
        .join(".yunta/config.yaml");
    if worktree_cfg.exists() {
        assert_eq!(
            std::fs::read_to_string(&worktree_cfg).unwrap(),
            cfg_yaml,
            "run worktree .yunta/config.yaml must remain protected by Seatbelt/bwrap"
        );
    }

    // Check event log contains real SessionOpened, CriteriaJudged, CommitRecorded, DeliveryJudged, RunFinished.
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::SessionOpened { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::CriteriaJudged { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::CommitRecorded { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::DeliveryJudged { .. })));

    // Verify 4-counter usage was recorded without double-counting (exact 100 + 20 + 50 + 30).
    let turn_usage = events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::TurnFinished { spent, .. } => Some(spent.tokens()),
            _ => None,
        })
        .expect("TurnFinished event");
    assert_eq!(turn_usage.uncached_input, 100);
    assert_eq!(turn_usage.cache_write, 20);
    assert_eq!(turn_usage.cache_read, 50);
    assert_eq!(turn_usage.output, 30);

    // Receipt verification passes before tampering.
    let verified = engine.verify_run(&run.id).unwrap();
    assert!(verified.ok, "expected valid receipt: {verified:?}");

    // Tamper a cited blob on disk and prove `verify_run` genuinely detects corruption.
    let receipt = engine.get_receipt(&run.id).unwrap();
    let victim_digest: &Digest = receipt.cited_objects.first().expect("cited object");
    let hex = victim_digest.as_str().strip_prefix("sha256:").unwrap();
    let blob_path = data_dir.join("objects").join(&hex[..2]).join(hex);
    std::fs::write(&blob_path, b"TAMPERED_CONTENT").unwrap();
    let tampered = engine.verify_run(&run.id).unwrap();
    assert!(
        !tampered.ok,
        "verify_run must fail when a cited blob is tampered"
    );
}

/// An inconclusive check cannot consume another provider turn or grant delivery.
/// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/exec/src/judge.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn judgment_deadline_routes_to_infra_without_an_agent_repair_turn() {
    use yunta_domain::event::{CriterionVerdict, Failure};

    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::write(proj.join("README.md"), "hello\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nlimits:\n  judgment_timeout: 1s\nrunners:\n  builder:\n    provider: claude\n",
    )
    .unwrap();
    init_git_repo(&proj, &tmp.path().join("git-init"));
    let engine = Engine::open(
        proj,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let trace = TestProviderTrace::new();
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AutoFulfill,
        Arc::clone(&trace),
    ));
    engine
        .workflows()
        .save(
            "deadline",
            &WorkflowPlace::Project,
            r#"
version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  draft:
    kind: agent
    prompt: Draft analysis.
    permissions: edit
    scope: [README.md]
    criteria:
      - { cmd: 'mkfifo "$TMPDIR/blocked" && cat "$TMPDIR/blocked"', proves: waits for input }
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        engine.start_run(
            &RunRequest {
                workflow: "deadline".into(),
                request: Some("check".into()),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let events = engine.events_for_run(&run.id).unwrap();
    assert_eq!(run.status, RunStatus::Waiting);
    assert_eq!(trace.received_prompts.lock().unwrap().len(), 1);
    let decision = events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::DecisionOpened { decision, .. } => Some(decision),
            _ => None,
        })
        .unwrap();
    let view = engine.get_decision(&run.id, decision).unwrap();
    assert!(
        view.question.contains("draft:c1") && view.question.contains("limits.judgment_timeout")
    );
    assert!(events.iter().any(|e| matches!(&e.body, EventBody::CriteriaJudged { results, .. }
        if results.iter().any(|r| matches!(&r.verdict, CriterionVerdict::NoResult { cause } if cause.contains("1s"))))));
    assert!(events.iter().any(|e| matches!(
        &e.body,
        EventBody::NodeFailed {
            failure: Failure::Infra {
                cause: yunta_domain::event::InfraCause::CheckUnavailable { .. },
                retries: 0
            },
            ..
        }
    )));
}

/// A spent quota hands the visit to the next runner of the chain; once the chain is spent the node
/// fails with the account's cause and asks the person, a `rebind` with nothing to apply is
/// refused with the decision left open, and an edited workflow is named among what a live run
/// keeps.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/drift.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn quota_exhausted_hands_over_and_a_spent_chain_asks_the_person() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::write(proj.join("README.md"), "hello\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        r#"version: 1
runners:
  primary:
    provider: claude
    model: sonnet
    fallback: [backup]
  backup:
    provider: codex
    model: gpt-5.3-codex
"#,
    )
    .unwrap();
    init_git_repo(&proj, &tmp.path().join("git-init"));

    let wf_yaml = r#"
version: 1
description: Fallback handover workflow
defaults:
  runner: primary
  on_failure: { "*": ask }
nodes:
  draft:
    kind: agent
    prompt: Draft analysis.
    outputs:
      summary: text
"#;

    // Case 1: primary fails with QuotaExhausted -> immediate handover to backup with HandoverDigest.
    let engine1 = Engine::open(
        proj.clone(),
        tmp.path().join("person1"),
        tmp.path().join("data1"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let trace1 = TestProviderTrace::new();
    engine1.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::QuotaExhaustedFirst { fail_count: 1 },
        Arc::clone(&trace1),
    ));
    engine1
        .workflows()
        .save(
            "handover",
            &WorkflowPlace::Project,
            wf_yaml,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let run1 = engine1
        .start_run(
            &RunRequest {
                workflow: "handover".into(),
                request: Some("test fallback".into()),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(run1.status, RunStatus::Finished);
    let opened = trace1.opened_providers.lock().unwrap().clone();
    assert_eq!(opened, vec!["claude".to_string(), "codex".to_string()]);
    let prompts = trace1.received_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[1].contains("quota_exhausted") || prompts[1].contains("Handover"),
        "expected HandoverDigest in backup runner prompt: {}",
        prompts[1]
    );
    let ev1 = engine1.events_for_run(&run1.id).unwrap();
    assert!(ev1
        .iter()
        .any(|e| matches!(e.body, EventBody::SessionLost { .. })));

    // Case 2: both primary and backup exhaust -> the node fails with the account's cause and its
    // failure decision asks the person; the run is not stopped.
    let proj_for_drift = proj.clone();
    let engine2 = Engine::open(
        proj,
        tmp.path().join("person2"),
        tmp.path().join("data2"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let trace2 = TestProviderTrace::new();
    engine2.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AlwaysQuotaExhausted,
        Arc::clone(&trace2),
    ));

    let waiting = engine2
        .start_run(
            &RunRequest {
                workflow: "handover".into(),
                request: Some("all quota exhausted".into()),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(waiting.status, RunStatus::Waiting);
    let ev2 = engine2.events_for_run(&waiting.id).unwrap();
    assert!(!ev2
        .iter()
        .any(|e| matches!(e.body, EventBody::RunStopped { .. })));
    assert!(ev2.iter().any(|e| matches!(
        &e.body,
        EventBody::NodeFailed {
            failure: yunta_domain::event::Failure::Session {
                cause: yunta_domain::event::SessionFailureCause::QuotaExhausted
            },
            ..
        }
    )));
    let (decision, menu) = ev2
        .iter()
        .find_map(|e| match &e.body {
            EventBody::DecisionOpened { decision, menu, .. } => {
                Some((decision.clone(), menu.clone()))
            }
            _ => None,
        })
        .expect("a failure decision opens");
    let options: Vec<&str> = menu.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(options, ["retry", "rebind", "stop"]);

    // The engine refuses a `rebind` that would apply nothing, whatever surface sent it, and the
    // decision stays open.
    let rebind = |decision: &DecisionId| DecisionResolveParams {
        run_id: waiting.id.clone(),
        decision_id: decision.clone(),
        option: OptionId::parse("rebind").unwrap(),
        text: None,
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: None,
        expected_revision: None,
    };
    let unchanged = engine2
        .resolve_decision(&rebind(&decision), Actor::person("alice", Surface::Cli))
        .await
        .unwrap_err();
    assert_eq!(unchanged.rule.as_deref(), Some("rebind_unchanged"));
    let view = engine2.get_decision(&waiting.id, &decision).unwrap();
    assert!(view.open);
    let listed: Vec<&str> = view
        .menu
        .iter()
        .map(|entry| entry.option.as_str())
        .collect();
    assert_eq!(
        listed,
        ["retry", "stop"],
        "nobody has anything to apply yet"
    );

    // A workflow edited since the start is named among what a live run keeps.
    let wf_path = proj_for_drift.join(".yunta/workflows/handover.yaml");
    let wf_source = std::fs::read_to_string(&wf_path).unwrap();
    std::fs::write(
        &wf_path,
        wf_source.replace("Draft analysis.", "Draft it again."),
    )
    .unwrap();
    let drift = engine2
        .get_decision(&waiting.id, &decision)
        .unwrap()
        .config_drift
        .expect("the view names what changed");
    assert!(drift.runners.is_empty());
    assert_eq!(
        drift.heading,
        "Your configuration changed since this run started:"
    );
    assert_eq!(
        drift.kept.as_deref(),
        Some("It changed workflow: a live run keeps what it started with. Start a new run to take them.")
    );
    std::fs::write(&wf_path, wf_source).unwrap();

    // With the account back, `retry` runs the node again from the start of its chain.
    let trace_retry = TestProviderTrace::new();
    engine2.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AutoFulfill,
        Arc::clone(&trace_retry),
    ));
    let retried = engine2
        .resolve_decision(
            &DecisionResolveParams {
                run_id: waiting.id.clone(),
                decision_id: decision,
                option: OptionId::parse("retry").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(retried.status, RunStatus::Finished);
    assert_eq!(
        trace_retry.opened_providers.lock().unwrap().as_slice(),
        &["claude".to_string()]
    );
}

#[tokio::test]
async fn live_steer_session_delivers_message_to_active_running_session() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::write(proj.join("README.md"), "hello\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\nsilencers:\n  - '#\\[allow\\('\n",
    )
    .unwrap();
    init_git_repo(&proj, &tmp.path().join("git-init"));

    let engine = Arc::new(
        Engine::open(
            proj,
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let trace = TestProviderTrace::new();
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::WaitForSteerOrInterrupt,
        Arc::clone(&trace),
    ));

    let (ready_tx, mut ready_rx) = tokio::sync::mpsc::channel(4);
    engine.set_voice_sink(Arc::new(move |msg| {
        if msg.text.contains("waiting for steer") {
            let _ = ready_tx.try_send((msg.run_id, msg.session_id));
        }
    }));

    let wf_yaml = r#"
version: 1
description: Live steer workflow
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    prompt: Wait for guidance.
    outputs:
      note: text
"#;
    engine
        .workflows()
        .save(
            "steer-wf",
            &WorkflowPlace::Project,
            wf_yaml,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let engine_bg = Arc::clone(&engine);
    let run_handle = tokio::spawn(async move {
        engine_bg
            .start_run(
                &RunRequest {
                    workflow: "steer-wf".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
    });

    let (run_id, session_id) =
        tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx.recv())
            .await
            .expect("timed out waiting for live session")
            .expect("ready channel closed");

    engine
        .steer_session(
            &SessionMessageParams {
                run_id: run_id.clone(),
                session_id: Some(session_id),
                message: Some("use constant-time comparison".to_string()),
                idempotency_key: None,
            },
            true,
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("steer live session");

    let finished = run_handle.await.unwrap().unwrap();
    assert_eq!(finished.status, RunStatus::Finished);
    assert!(
        trace
            .received_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("use constant-time comparison")),
        "live session must receive steered message on turn boundary"
    );
    let events = engine.events_for_run(&run_id).unwrap();
    assert!(
        events.iter().any(|e| matches!(
            &e.body,
            EventBody::TurnStarted { carried_messages, .. } if !carried_messages.is_empty()
        )),
        "TurnStarted must record carried steering message digests"
    );
}

#[tokio::test]
async fn decision_notes_validate_proof_files_and_diff_hunk_lines() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    // Create a 12-line file so lines 1..=3 can stay unchanged while line 11 changes.
    let initial = (1..=12)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(proj.join("lib.txt"), &initial).unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\nsilencers:\n  - '#\\[allow\\('\n",
    )
    .unwrap();
    init_git_repo(&proj, &tmp.path().join("git-init"));

    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    // Test proof_files + diff_files directly via real `note_decision` and `get_decision`.
    let wf_yaml = r#"
version: 1
description: Gate showing plan, spec, and changes
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    shows: [changes]
    options:
      - { id: ship, label: Ship }
"#;
    engine
        .workflows()
        .save(
            "gate-diff",
            &WorkflowPlace::Project,
            wf_yaml,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    // Start run, modify line 11 in repo, commit, and verify `execute_open_gate` captures unified diff lines.
    // Mutate line 11 on a branch commit before opening a gate by running a real command node first.
    let wf_with_edit = r#"
version: 1
description: Edit line 11 then open gate showing changes
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  edit:
    kind: command
    permissions: edit
    scope: tree
    script: "sed -i.bak 's/line-11/line-11-modified/' lib.txt && rm -f lib.txt.bak"
  review-diff:
    kind: gate
    after: [edit]
    ask: always
    shows: [changes]
    options:
      - { id: ship, label: Ship }
"#;
    engine
        .workflows()
        .save(
            "edit-and-gate",
            &WorkflowPlace::Project,
            wf_with_edit,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let run = engine
        .start_run(
            &RunRequest {
                workflow: "edit-and-gate".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting);
    let review = run.decisions.iter().find(|d| d.open).unwrap();
    assert!(
        review.kind == yunta_domain::event::DecisionKind::Gate
            && review.node.as_str() == "review-diff",
        "expected the diff review after editing lib.txt, got {review:?}: {:?}",
        engine
            .events_for_run(&run.id)
            .unwrap()
            .iter()
            .find_map(|event| match &event.body {
                EventBody::NodeFailed { failure, .. } => Some(failure),
                _ => None,
            })
    );
    let dec_id = review.id.clone();

    // Note on line 11 (modified hunk) succeeds and quotes exact line 11!
    let ok_note = engine
        .note_decision(
            &DecisionNoteParams {
                run_id: run.id.clone(),
                decision_id: dec_id.clone(),
                part: Part::ChangedFile {
                    path: "lib.txt".into(),
                },
                passage: Some(Passage { start: 11, end: 11 }),
                text: "Verify line 11 mutation".into(),
            },
            Actor::person("alice", Surface::Cli),
        )
        .unwrap();
    assert_eq!(ok_note.notes.len(), 1);
    assert!(ok_note.notes[0]
        .quoted_lines
        .iter()
        .any(|(n, line)| *n == 11 && line.contains("line-11-modified")));
    let diff_lines = ok_note
        .diff_files
        .get("lib.txt")
        .expect("DecisionView.diff_files must expose changed file lines");
    assert!(diff_lines
        .iter()
        .any(|(n, line)| *n == 11 && line.contains("line-11-modified")));
    assert!(!diff_lines.iter().any(|(n, _)| *n == 1));

    // Note on line 1 (outside the hunk context of line 11) is refused!
    let bad_note = engine
        .note_decision(
            &DecisionNoteParams {
                run_id: run.id.clone(),
                decision_id: dec_id.clone(),
                part: Part::ChangedFile {
                    path: "lib.txt".into(),
                },
                passage: Some(Passage { start: 1, end: 1 }),
                text: "Not in diff hunk".into(),
            },
            Actor::person("alice", Surface::Cli),
        )
        .unwrap_err();
    assert_eq!(bad_note.rule.as_deref(), Some("passage_outside_diff"));

    // Resolve gate to confirm clean completion.
    let done = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: dec_id,
                option: OptionId::parse("ship").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(done.status, RunStatus::Finished);
    // Writable command node must have committed edits and triggered real DeliveryJudged -> Delivered!
    let edit_events = engine.events_for_run(&run.id).unwrap();
    assert!(
        edit_events
            .iter()
            .any(|e| matches!(e.body, EventBody::CommitRecorded { .. })),
        "writable command node must record CommitRecorded"
    );
    assert!(
        edit_events
            .iter()
            .any(|e| matches!(e.body, EventBody::DeliveryJudged { .. })),
        "committed command edits must trigger DeliveryJudged"
    );
    assert!(
        edit_events.iter().any(|e| matches!(
            e.body,
            EventBody::RunFinished {
                outcome: yunta_domain::event::RunOutcome::Delivered,
                ..
            }
        )),
        "committed command run must finish as Delivered, not NoChanges"
    );

    // Also test `proof_files` projection and `proof:<task>:<path>` passage notes via a real plan+spec workflow.
    let spec = SpecDocument {
        tasks: BTreeMap::from([(
            TaskId::parse("implement-change").unwrap(),
            TaskSpec {
                files: vec![SpecFile {
                    path: "tests/t1.rs".into(),
                    content: "fn test_one() {\n    assert_eq!(2 + 2, 4);\n}\n".into(),
                }],
                tests: vec![SpecTest {
                    cmd: "false".into(),
                    proves: "math holds".into(),
                }],
            },
        )]),
    };
    let spec_bytes = serde_json::to_vec(&spec).unwrap();
    let spec_digest = engine.blobs().put(&spec_bytes, 1024 * 1024).unwrap();
    // Verify projection extracts proof_files directly from an accepted SpecDocument event.
    let events = vec![
        yunta_domain::event::Event {
            run: run.id.clone(),
            seq: yunta_domain::id::Seq::FIRST,
            at: Timestamp::from_millis(1_750_000_000_000),
            actor: Actor::engine(),
            body: EventBody::DocumentAccepted {
                node: NodePath::parse("spec").unwrap(),
                visit: 1,
                output: OutputName::parse("spec").unwrap(),
                doc_kind: DocumentKind::Spec,
                digest: spec_digest,
                session: None,
                origin_seq: None,
            },
        },
        yunta_domain::event::Event {
            run: run.id.clone(),
            seq: yunta_domain::id::Seq::new(2).unwrap(),
            at: Timestamp::from_millis(1_750_000_000_001),
            actor: Actor::engine(),
            body: EventBody::DecisionOpened {
                decision: DecisionId::example(),
                decision_kind: yunta_domain::event::DecisionKind::Gate,
                node: NodePath::parse("approve-plan").unwrap(),
                menu: Vec::new(),
                commit: None,
                expires_at: None,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
            },
        },
    ];
    let dec_view = yunta_engine::projection::project_decision_view(
        &run.id,
        &DecisionId::example(),
        &events,
        None,
        engine.blobs().as_ref(),
    )
    .expect("decision view");
    assert!(dec_view.proof_files.contains_key("tests/t1.rs"));
    let quoted = yunta_engine::notes::extract_passage(
        &Part::ProofFile {
            task: TaskId::parse("implement-change").unwrap(),
            path: "tests/t1.rs".into(),
        },
        Some(Passage { start: 2, end: 2 }),
        None,
        &dec_view.proof_files,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(quoted, vec![(2, "    assert_eq!(2 + 2, 4);".to_string())]);
}

/// How many sessions of `run` wait for a person, and how many of its tasks.
fn asking(run: &RunView) -> (usize, usize) {
    let waits = |standing| standing == SessionStanding::Waiting;
    let sessions = run
        .sessions
        .iter()
        .filter(|session| waits(session.standing));
    let asks = |state| matches!(state, TaskState::Waiting { .. });
    let tasks = run.tasks.iter().filter(|task| asks(task.state));
    (sessions.count(), tasks.count())
}

/// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/closing.rs`, `crates/workspace/src/manager.rs`
#[tokio::test]
async fn run_tasks_parallel_wave_proof_phase_and_regression_rollback() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("src/a.txt"), "base\n").unwrap();
    std::fs::write(proj.join("src/b.txt"), "base\n").unwrap();
    std::fs::write(proj.join("tests/test_a.sh"), "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::write(proj.join("tests/test_b.sh"), "#!/bin/sh\nexit 1\n").unwrap();

    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\nsilencers:\n  - '#\\[allow\\('\n",
    )
    .unwrap();
    init_git_repo(&proj, &tmp.path().join("git-init"));

    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    let plan_doc = TasksDocument {
        summary: "Two parallel edits".into(),
        description: Some("Edit a and b concurrently".into()),
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![
            TaskItem {
                id: TaskId::parse("t1").unwrap(),
                title: "Update a.txt".into(),
                scope: vec!["src/a.txt".into(), "tests/test_a.sh".into()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "sh tests/test_a.sh".into(),
                    proves: "a.txt updated".into(),
                    proof: vec!["tests/test_a.sh".into()],
                    guard: false,
                    environment: None,
                }],
                changes: vec![TaskChange {
                    at: "src/a.txt".into(),
                    what: "write done-a".into(),
                    code: None,
                }],
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
            TaskItem {
                id: TaskId::parse("t2").unwrap(),
                title: "Update b.txt".into(),
                scope: vec!["src/b.txt".into(), "tests/test_b.sh".into()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "sh tests/test_b.sh".into(),
                    proves: "b.txt updated".into(),
                    proof: vec!["tests/test_b.sh".into()],
                    guard: false,
                    environment: None,
                }],
                changes: vec![TaskChange {
                    at: "src/b.txt".into(),
                    what: "write done-b".into(),
                    code: None,
                }],
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
        ],
    };

    #[derive(Clone, Copy, PartialEq)]
    enum Scenario {
        Clean,
        MissingProof,
        PauseBoth,
        PauseFirst,
        PauseRepair,
        RefuseRepair,
        Regress,
    }
    #[derive(Default)]
    struct Race {
        asked: tokio::sync::Notify,
        editing: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    struct ParallelTaskDouble {
        race: Option<Arc<Race>>,
        plan: TasksDocument,
        scenario: Scenario,
    }
    impl yunta_providers::port::ProviderRuntime for ParallelTaskDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let plan = self.plan.clone();
            let race = self.race.clone();
            let scenario = self.scenario;
            let park = matches!(scenario, Scenario::PauseBoth | Scenario::PauseFirst);
            let finish_b = scenario == Scenario::PauseFirst;
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        if turn.prompt.contains("Declared Outputs")
                            && turn.prompt.contains("`tasks`: tasks")
                        {
                            if let Some(sock) = &spec.mcp_socket {
                                let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                                let resp = socket_rpc(
                                    &mut reader,
                                    &mut wr,
                                    1,
                                    "tools/call",
                                    json!({
                                        "name": "submit",
                                        "arguments": {
                                            "output": "tasks",
                                            "value": serde_json::to_value(&plan).unwrap()
                                        }
                                    }),
                                )
                                .await;
                                assert_eq!(
                                    resp["result"]["isError"], false,
                                    "plan submit failed: {resp}"
                                );
                            }
                        } else if scenario == Scenario::MissingProof {
                            let proof = spec.tree.join("tests/test_a.sh");
                            if turn.prompt.contains("Current Task (`t1`)") {
                                std::fs::remove_file(proof).unwrap();
                                // A later check must not replace the missing file feedback.
                                std::fs::write(spec.tree.join("tests/second.sh"), "exit 127\n")
                                    .unwrap();
                                std::fs::write(spec.tree.join("src/a.txt"), "done-a\n").unwrap();
                            } else {
                                assert!(turn.prompt.contains("tests/test_a.sh"), "{}", turn.prompt);
                                assert!(turn.prompt.contains("task:t1:c1"));
                                assert_eq!(
                                    std::fs::read_to_string(spec.tree.join("src/a.txt")).unwrap(),
                                    "done-a\n"
                                );
                                std::fs::write(proof, "grep -qx done-a src/a.txt\n").unwrap();
                                std::fs::write(
                                    spec.tree.join("tests/second.sh"),
                                    "grep -qx done-a src/a.txt\n",
                                )
                                .unwrap();
                            }
                        } else if scenario == Scenario::RefuseRepair
                            && turn.prompt.starts_with("Integration failed")
                        {
                            use yunta_providers::port::{
                                SessionEnd, SessionEvent, SessionFailureCause,
                            };
                            events_tx
                                .send(SessionEvent::Ended(SessionEnd::Failed(
                                    SessionFailureCause::QuotaExhausted {
                                        message: "quota reached".into(),
                                    },
                                )))
                                .await
                                .unwrap();
                            return;
                        } else if scenario == Scenario::PauseRepair
                            && spec.tree.join("src/poison.txt").exists()
                        {
                            assert_eq!(
                                std::fs::read_to_string(spec.tree.join("src/a.txt")).unwrap(),
                                "done-a\n"
                            );
                            assert_eq!(
                                std::fs::read_to_string(spec.tree.join("src/b.txt")).unwrap(),
                                "done-b\n"
                            );
                            if turn.prompt.contains("Integration failed") {
                                let (mut rd, mut wr) =
                                    connect_mcp_socket(spec.mcp_socket.as_ref().unwrap()).await;
                                let resp = socket_rpc(&mut rd, &mut wr, 1, "tools/call", json!({
                                    "name":"request_scope","arguments":{"paths":["extra-b"],"reason":"repair integration"}
                                })).await;
                                assert_eq!(resp["result"]["isError"], false, "{resp}");
                            } else {
                                std::fs::remove_file(spec.tree.join("src/poison.txt")).unwrap();
                            }
                        } else if park && (!finish_b || turn.prompt.contains("Current Task (`t1`)"))
                        {
                            let is_a = turn.prompt.contains("Current Task (`t1`)");
                            let (file, proof, done) = if is_a {
                                ("src/a.txt", "tests/test_a.sh", "done-a")
                            } else {
                                ("src/b.txt", "tests/test_b.sh", "done-b")
                            };
                            if std::fs::read_to_string(spec.tree.join(file)).unwrap() == "base\n" {
                                std::fs::write(spec.tree.join(file), format!("{done}\n")).unwrap();
                                let (mut rd, mut wr) =
                                    connect_mcp_socket(spec.mcp_socket.as_ref().unwrap()).await;
                                let path = if is_a { "extra-a" } else { "extra-b" };
                                let resp = socket_rpc(&mut rd,&mut wr,1,"tools/call",json!({
                                    "name":"request_scope","arguments":{"paths":[path],"reason":format!("check {done}")}
                                })).await;
                                assert_eq!(resp["result"]["isError"], false, "{resp}");
                                if let Some(race) = &race {
                                    race.asked.notify_one();
                                } else if finish_b {
                                    let other = socket_rpc(&mut rd,&mut wr,2,"tools/call",json!({
                                        "name":"request_scope","arguments":{"paths":["extra-denied"],"reason":"check done-a separately"}
                                    })).await;
                                    assert_eq!(other["result"]["isError"], false, "{other}");
                                }
                            } else {
                                use yunta_providers::port::PermissionDecision;
                                assert!(matches!(
                                    spec.policy.authorize_write(&spec.tree.join("extra-denied")),
                                    PermissionDecision::Deny { .. }
                                ));
                                let (own, other) = if is_a {
                                    ("extra-a", "extra-b")
                                } else {
                                    ("extra-b", "extra-a")
                                };
                                assert!(matches!(
                                    spec.policy.authorize_write(&spec.tree.join(own)),
                                    PermissionDecision::Allow
                                ));
                                assert!(matches!(
                                    spec.policy.authorize_write(&spec.tree.join(other)),
                                    PermissionDecision::Deny { .. }
                                ));
                                std::fs::write(
                                    spec.tree.join(proof),
                                    format!("#!/bin/sh\ngrep -qx {done} {file}\n"),
                                )
                                .unwrap();
                            }
                        } else if turn.prompt.contains("Current Task (`t1`)") {
                            std::fs::write(
                                spec.tree.join("tests/test_a.sh"),
                                "#!/bin/sh\ngrep -qx done-a src/a.txt && test ! -f src/poison.txt\n",
                            )
                            .unwrap();
                            std::fs::write(spec.tree.join("src/a.txt"), "done-a\n").unwrap();
                        } else if turn.prompt.contains("Current Task (`t2`)") {
                            std::fs::write(
                                spec.tree.join("tests/test_b.sh"),
                                "#!/bin/sh\ngrep -qx done-b src/b.txt\n",
                            )
                            .unwrap();
                            std::fs::write(spec.tree.join("src/b.txt"), "done-b\n").unwrap();
                            if let Some(race) = &race {
                                race.editing.notify_one();
                                race.release.notified().await;
                                assert_eq!(
                                    std::fs::read_to_string(spec.tree.join("src/b.txt")).unwrap(),
                                    "done-b\n"
                                );
                            }
                            if matches!(
                                scenario,
                                Scenario::Regress | Scenario::PauseRepair | Scenario::RefuseRepair
                            ) {
                                // Add a disjoint file so git cherry-pick succeeds cleanly,
                                // then judged integration catches that t1's criterion regressed
                                // and rolls `run_tree` back so `src/poison.txt` never lands!
                                std::fs::write(spec.tree.join("src/poison.txt"), "regressed\n")
                                    .unwrap();
                            }
                        }
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_testkit::usage::turn_of(35)),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    backend: yunta_domain::launch::SandboxBackend::External,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                })
            })
        }
    }

    let wf_real_parallel = r#"
version: 1
description: Planner plus parallel tasks wave with proof phase
inputs:
  proofs: {type: spec, required: false}
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Write a two-task parallel plan.
    outputs:
      tasks: tasks
  implement:
    kind: tasks
    after: [plan]
    plan: nodes.plan.tasks
    spec: inputs.proofs?
    concurrency: 2
    prompt: Implement the assigned task.
"#;
    engine
        .workflows()
        .save(
            "real-parallel",
            &WorkflowPlace::Project,
            wf_real_parallel,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    // Sub-case 1: clean parallel wave execution with real `CriterionPhase::Proof` verification!
    let plan_ok = plan_doc.clone();
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(ParallelTaskDouble {
            race: None,
            plan: plan_ok.clone(),
            scenario: Scenario::Clean,
        })
    }));
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "real-parallel".into(),
                inputs: BTreeMap::from([(
                    "proofs".into(),
                    json!({
                        "tasks": {"t1": {"files": [], "tests": [{
                            "cmd": "grep -qx done-a src/a.txt",
                            "proves": "the edit changes the existing file"
                        }]}}
                    })
                    .to_string(),
                )]),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let events = engine.events_for_run(&run.id).unwrap();
    assert_eq!(run.status, RunStatus::Finished, "events: {events:#?}");
    // Verify real `CriterionPhase::Proof` verdicts were recorded for both parallel tasks!
    let proof_judgments: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::CriteriaJudged { results, .. } => Some(results),
            _ => None,
        })
        .flatten()
        .filter(|r| r.phase == yunta_domain::event::CriterionPhase::Proof)
        .collect();
    assert!(
        ["task:t1:c1", "task:t2:c1", "spec:t1:t1"]
            .iter()
            .all(|name| proof_judgments
                .iter()
                .any(|r| r.name == *name && r.red_on_base)),
        "expected both task proofs and the supplied test, got: {proof_judgments:#?}"
    );
    assert!(
        proof_judgments
            .iter()
            .all(|r| matches!(r.verdict, yunta_domain::event::CriterionVerdict::Red { .. })),
        "proof files alone must give Red on base: {proof_judgments:#?}"
    );
    let closed_task_count = events
        .iter()
        .filter(|e| matches!(e.body, EventBody::TaskClosed { passed: true, .. }))
        .count();
    assert_eq!(closed_task_count, 2);
    assert!(engine.verify_run(&run.id).unwrap().ok);

    // Missing evidence gets a repair turn. Only a real failing command
    // on the overlaid base can establish the proof.
    let mut missing = plan_doc.clone();
    missing.tasks.truncate(1);
    missing.tasks[0].scope.push("tests/second.sh".into());
    missing.tasks[0].criteria.push(TaskCriterion::Cmd {
        cmd: "test -f tests/second.sh && sh tests/second.sh".into(),
        proves: "The second check also requires the change".into(),
        proof: vec!["tests/second.sh".into()],
        guard: false,
        environment: None,
    });
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(ParallelTaskDouble {
            race: None,
            plan: missing.clone(),
            scenario: Scenario::MissingProof,
        })
    }));
    let repaired = engine
        .start_run(
            &RunRequest {
                workflow: "real-parallel".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let repair_events = engine.events_for_run(&repaired.id).unwrap();
    assert_eq!(repaired.status, RunStatus::Finished, "{repaired:?}");
    let evidence: Vec<_> = repair_events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::CriteriaJudged { results, .. } => results.iter().find(|r| {
                r.name == "task:t1:c1" && r.phase == yunta_domain::event::CriterionPhase::Proof
            }),
            _ => None,
        })
        .collect();
    assert_eq!(evidence.len(), 2);
    assert!(
        !evidence[0].red_on_base
            && matches!(&evidence[0].verdict,
        yunta_domain::event::CriterionVerdict::NoResult {cause} if cause.contains("tests/test_a.sh"))
    );
    assert!(evidence[1].red_on_base);
    assert!(engine.verify_run(&repaired.id).unwrap().ok);

    // Answer A while B is still editing. There must be no second task batch
    // until B has integrated its original tree.
    let race = Arc::new(Race::default());
    let control = race.clone();
    let race_plan = plan_doc.clone();
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(ParallelTaskDouble {
            race: Some(control.clone()),
            plan: race_plan.clone(),
            scenario: Scenario::PauseFirst,
        })
    }));
    let request = RunRequest {
        workflow: "real-parallel".into(),
        ..Default::default()
    };
    let start = engine.start_run(&request, Actor::person("alice", Surface::Web));
    let reply = async {
        race.asked.notified().await;
        race.editing.notified().await;
        let run = engine
            .list_runs()
            .unwrap()
            .into_iter()
            .find(|r| r.decisions.iter().any(|d| d.open))
            .unwrap();
        let params = DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: run.decisions.iter().find(|d| d.open).unwrap().id.clone(),
            option: OptionId::parse("approve").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
        };
        let reply = engine.resolve_decision(&params, Actor::person("alice", Surface::Web));
        tokio::pin!(reply);
        assert!(futures_util::poll!(&mut reply).is_pending());
        let started =
            || {
                engine.events_for_run(&run.id).unwrap().iter().filter(|e|
            matches!(&e.body,EventBody::TaskStarted {task,..} if task.as_str() == "t2")
        ).count()
            };
        assert_eq!(started(), 1);
        race.release.notify_one();
        let resumed = reply.await.unwrap();
        assert_eq!(started(), 1);
        assert_eq!(resumed.status, RunStatus::Finished);
    };
    let (initial, ()) = tokio::join!(start, reply);
    initial.unwrap();

    // Two tasks suspend together. A reply must leave the other question and both edits intact.
    for finish_b in [false, true] {
        let pause_plan = plan_doc.clone();
        engine.set_provider_factory(Arc::new(move |_| {
            Box::new(ParallelTaskDouble {
                race: None,
                plan: pause_plan.clone(),
                scenario: if finish_b {
                    Scenario::PauseFirst
                } else {
                    Scenario::PauseBoth
                },
            })
        }));
        let mut waiting = engine
            .start_run(
                &RunRequest {
                    workflow: "real-parallel".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Web),
            )
            .await
            .unwrap();
        let count = if finish_b { 1 } else { 2 };
        assert_eq!(waiting.decisions.iter().filter(|d| d.open).count(), 2);
        assert_eq!(asking(&waiting), (count, count));
        let prefix = format!("run-{}-task-", waiting.id);
        let tree = std::fs::read_dir(engine.workspace().worktrees_root())
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .unwrap()
            .path();
        let saved = tmp.path().join("preserved");
        for left in [1, 0] {
            let d = waiting.decisions.iter().rfind(|d| d.open).unwrap();
            let detail = engine.get_decision(&waiting.id, &d.id).unwrap();
            assert!(
                detail.question.contains("extra-") && detail.question.contains("check done-"),
                "{detail:?}"
            );
            let missing = finish_b && left == 0;
            if missing {
                std::fs::rename(&tree, &saved).unwrap();
            }
            let answer = engine
                .resolve_decision(
                    &DecisionResolveParams {
                        run_id: waiting.id.clone(),
                        decision_id: d.id.clone(),
                        option: OptionId::parse(if detail.question.contains("extra-denied") {
                            "deny"
                        } else {
                            "approve"
                        })
                        .unwrap(),
                        text: None,
                        answers: BTreeMap::new(),
                        notes: Vec::new(),
                        model: None,
                        expected_revision: Some(waiting.revision),
                    },
                    Actor::person("alice", Surface::Web),
                )
                .await;
            waiting = if missing {
                assert_eq!(answer.unwrap_err().rule.as_deref(), Some("workspace"));
                let stopped = engine.get_run(&waiting.id).unwrap();
                assert_eq!(stopped.status, RunStatus::Stopped);
                assert!(stopped.decisions.iter().all(|d| !d.open));
                std::fs::rename(&saved, &tree).unwrap();
                engine
                    .resume_run(
                        &RunResumeParams {
                            run_id: waiting.id.clone(),
                            grant: None,
                            runner_override: None,
                            model: None,
                        },
                        Actor::person("alice", Surface::Web),
                    )
                    .await
                    .unwrap()
            } else {
                answer.unwrap()
            };
            if left == 1 {
                assert_eq!(waiting.status, RunStatus::Waiting);
                assert_eq!(asking(&waiting), (1, 1));
            }
            assert_eq!(
                waiting.decisions.iter().filter(|d| d.open).count(),
                left,
                "{waiting:?}"
            );
        }
        assert_eq!(waiting.status, RunStatus::Finished, "{waiting:?}");
        assert!(waiting.tasks.iter().all(|t| t.state == TaskState::Done));
    }
    let paused = engine
        .start_run(
            &RunRequest {
                workflow: "real-parallel".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Web),
        )
        .await
        .unwrap();
    let retained = || {
        std::fs::read_dir(engine.workspace().worktrees_root())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("run-{}-task-", paused.id))
            })
            .count()
    };
    assert_eq!(retained(), 1);
    engine
        .close_run(&paused.id, Actor::person("alice", Surface::Web))
        .await
        .unwrap();
    assert_eq!(retained(), 0);

    // Sub-case 2: parallel task `t2` breaks `t1`'s criterion during judged integration ->
    // `Failure::Merge` is emitted AND `run_tree` is rolled back cleanly (regressed commit does NOT land!).
    let mut plan_reg = plan_doc.clone();
    plan_reg.tasks[1].scope.push("src/poison.txt".into());
    // Repair starts on the integrated sibling's commit. Preserve that base across a pause.
    let repair_plan = plan_reg.clone();
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(ParallelTaskDouble {
            race: None,
            plan: repair_plan.clone(),
            scenario: Scenario::PauseRepair,
        })
    }));
    let repairing = engine
        .start_run(
            &RunRequest {
                workflow: "real-parallel".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Web),
        )
        .await
        .unwrap();
    let request = repairing.decisions.iter().find(|d| d.open).unwrap();
    assert!(engine
        .get_decision(&repairing.id, &request.id)
        .unwrap()
        .question
        .contains("repair integration"));
    let repaired = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: repairing.id.clone(),
                decision_id: request.id.clone(),
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: Some(repairing.revision),
            },
            Actor::person("alice", Surface::Web),
        )
        .await
        .unwrap();
    assert_eq!(repaired.status, RunStatus::Finished, "{repaired:?}");

    // Missing evidence on the integrated tree or on a later stability check
    // never becomes a code regression or an automatic repair request.
    let cfg_path = proj.join(".yunta/config.yaml");
    let original = std::fs::read_to_string(&cfg_path).unwrap();
    // A process mark is the data directory's hex digest followed by the
    // launch's name, so each pattern skips the digest.
    for pattern in ["*-int-*", "*-judge-*-s1"] {
        let config = format!("{original}commands:\n  verify-a:\n    flake_sensitive: true\n    cmd: |\n      case \"$YUNTA_SESSION\" in {pattern}) kill -TERM $$ ;; esac\n      sh tests/test_a.sh\n");
        std::fs::write(&cfg_path, config).unwrap();
        let mut plan = plan_doc.clone();
        plan.tasks[0].criteria[0] = TaskCriterion::Run {
            run: yunta_domain::id::CommandName::parse("verify-a").unwrap(),
            proves: "a.txt updated".into(),
            proof: vec!["tests/test_a.sh".into()],
            guard: false,
            environment: None,
        };
        engine.set_provider_factory(Arc::new(move |_| {
            Box::new(ParallelTaskDouble {
                race: None,
                plan: plan.clone(),
                scenario: Scenario::Clean,
            })
        }));
        let pending = engine
            .start_run(
                &RunRequest {
                    workflow: "real-parallel".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        assert_eq!(pending.status, RunStatus::Waiting, "{pattern}");
        let log = engine.events_for_run(&pending.id).unwrap();
        assert!(!log
            .iter()
            .any(|e| matches!(e.body, EventBody::FlakeDiagnosed { .. })));
        if pattern == "*-int-*" {
            assert!(log.iter().any(|e| matches!(
                e.body,
                EventBody::NodeFailed {
                    failure: yunta_domain::event::Failure::Infra { .. },
                    ..
                }
            )));
            assert!(!log
                .iter()
                .any(|e| matches!(e.body, EventBody::TaskClosed { .. })));
            let run_tree = log
                .iter()
                .find_map(|e| match &e.body {
                    EventBody::TreeLeased { tree, .. } => {
                        Some(engine.workspace().worktrees_root().join(tree))
                    }
                    _ => None,
                })
                .expect("run must record TreeLeased event");
            assert_eq!(
                std::fs::read_to_string(run_tree.join("src/a.txt")).unwrap(),
                "base\n"
            );
        } else {
            assert!(log.iter().any(|e| matches!(&e.body, EventBody::DeliveryJudged { results, .. }
                if results.iter().any(|r| matches!(&r.verdict, yunta_domain::event::CriterionVerdict::NoResult { cause } if cause.contains("signal"))))));
        }
    }
    std::fs::write(cfg_path, original).unwrap();

    let engine2 = Engine::open(
        proj,
        tmp.path().join("person2"),
        tmp.path().join("data2"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let refused_plan = plan_reg.clone();
    engine2.set_provider_factory(Arc::new(move |_| {
        Box::new(ParallelTaskDouble {
            race: None,
            plan: plan_reg.clone(),
            scenario: Scenario::Regress,
        })
    }));
    let reg_run = engine2
        .start_run(
            &RunRequest {
                workflow: "real-parallel".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let reg_events = engine2.events_for_run(&reg_run.id).unwrap();
    // `on_failure: { "*": ask }` turns `NodeFailed(Merge)` into an open `Failure` decision (`Waiting`)!
    assert_eq!(
        reg_run.status,
        RunStatus::Waiting,
        "events: {reg_events:#?}"
    );
    assert!(
        reg_events.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Merge { broken_criteria, .. },
                ..
            } if !broken_criteria.is_empty()
        )),
        "expected Failure::Merge with broken_criteria: {reg_events:#?}"
    );
    // Verify `run_tree` rolled back cleanly so `src/poison.txt` does NOT exist and `src/a.txt` is intact!
    let run_tree = reg_events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::TreeLeased { tree, .. } => {
                Some(tmp.path().join("data2/worktrees").join(tree))
            }
            _ => None,
        })
        .expect("run must record TreeLeased event");
    assert!(
        !run_tree.join("src/poison.txt").exists(),
        "regressed integration commit must be rolled back from the run worktree"
    );
    assert_eq!(
        std::fs::read_to_string(run_tree.join("src/a.txt")).unwrap(),
        "done-a\n"
    );

    // Each turn spends 35, and a limit stops the next one. A session with no room left never
    // starts its repair, and no merge retry comes of it. One with some room is judged by what its
    // repair left: the merge is still broken, so the retry the author asked for opens a new
    // session, and the limit stops that one before its third turn.
    for (limit, used, retried, turns, sessions) in [(35, 35, false, 3, 3), (50, 70, true, 6, 4)] {
        let name = format!("repair-limit-{limit}");
        let workflow = wf_real_parallel.replace(
            "    concurrency: 2",
            &format!("    concurrency: 2\n    max_tokens: {limit}\n    on_failure: {{ merge: {{ retry: 1 }}, \"*\": ask }}"),
        );
        engine2
            .workflows()
            .save(
                &name,
                &WorkflowPlace::Project,
                &workflow,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let run = engine2
            .start_run(
                &RunRequest {
                    workflow: name,
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let history = engine2.events_for_run(&run.id).unwrap();
        assert!(
            run.decisions.iter().any(|d| d.open
                && d.node.as_str() == "implement"
                && d.kind == yunta_domain::event::DecisionKind::Cap),
            "{:?}",
            run.decisions
        );
        let failures: Vec<_> = history
            .iter()
            .filter_map(|e| match &e.body {
                EventBody::NodeFailed { failure, .. } => Some(failure),
                _ => None,
            })
            .collect();
        let (last, before) = failures.split_last().unwrap();
        assert_eq!(
            **last,
            yunta_domain::event::Failure::Cap(LimitStop::at(
                yunta_domain::event::CapKind::SessionTokens,
                used,
                limit,
            ))
        );
        let merges = before
            .iter()
            .filter(|failure| matches!(failure, yunta_domain::event::Failure::Merge { .. }));
        assert_eq!(merges.count(), usize::from(retried), "{failures:?}");
        assert_eq!(before.len(), usize::from(retried), "{failures:?}");
        assert_eq!(
            history
                .iter()
                .filter(|e| matches!(e.body, EventBody::TurnStarted { .. }))
                .count(),
            turns
        );
        assert_eq!(
            history
                .iter()
                .filter(|e| matches!(e.body, EventBody::SessionOpened { .. }))
                .count(),
            sessions
        );
    }

    engine2.set_provider_factory(Arc::new(move |_| {
        Box::new(ParallelTaskDouble {
            race: None,
            plan: refused_plan.clone(),
            scenario: Scenario::RefuseRepair,
        })
    }));
    let refused = engine2
        .start_run(
            &RunRequest {
                workflow: "real-parallel".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    // A repair the account refuses fails the node with the account's cause and asks the person.
    assert_eq!(refused.status, RunStatus::Waiting);
    assert_eq!(refused.stop_reason, None);
    assert!(engine2
        .events_for_run(&refused.id)
        .unwrap()
        .iter()
        .any(|event| matches!(
            &event.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Session {
                    cause: yunta_domain::event::SessionFailureCause::QuotaExhausted
                },
                ..
            }
        )));
}

#[tokio::test]
async fn open_pull_request_pushes_to_bare_remote_renders_receipt_and_refuses_no_changes() {
    let tmp = TempDir::new().unwrap();
    let bare = tmp.path().join("remote.git");
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::write(proj.join("README.md"), "initial\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\nsilencers:\n  - '#\\[allow\\('\n",
    )
    .unwrap();
    let git = HermeticGit::new(
        tmp.path().join("git-scratch"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&bare, &["init", "--bare"]).unwrap();
    init_git_repo(&proj, &tmp.path().join("git-init"));
    git.run(&proj, &["remote", "add", "origin", bare.to_str().unwrap()])
        .unwrap();
    git.run(&proj, &["push", "-u", "origin", "main"]).unwrap();

    // Case A: `pull_request` on a run with zero changes emits `Failure::Forge { no_changes: true }`
    // and routes cleanly through `on_failure: { "*": ask }` to `Waiting`!
    let forge_a = Arc::new(InMemoryForge::new());
    let engine_a = Engine::open(
        proj.clone(),
        tmp.path().join("person-a"),
        tmp.path().join("data-a"),
        forge_a,
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let wf_no_changes = r#"
version: 1
description: PR without edits
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  pr:
    kind: pull_request
"#;
    engine_a
        .workflows()
        .save(
            "pr-empty",
            &WorkflowPlace::Project,
            wf_no_changes,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    let run_a = engine_a
        .start_run(
            &RunRequest {
                workflow: "pr-empty".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let ev_a = engine_a.events_for_run(&run_a.id).unwrap();
    assert_eq!(run_a.status, RunStatus::Waiting);
    assert!(ev_a.iter().any(|e| matches!(
        &e.body,
        EventBody::NodeFailed {
            failure: yunta_domain::event::Failure::Forge {
                no_changes: true,
                ..
            },
            ..
        }
    )));

    // Case B: writable command commits -> DeliveryJudged -> `pull_request` pushes to bare `origin`,
    // opens PR with canonical Receipt markdown body, and finishes `Delivered` with valid receipt.
    let forge_b = Arc::new(InMemoryForge::new());
    let engine_b = Engine::open(
        proj,
        tmp.path().join("person-b"),
        tmp.path().join("data-b"),
        Arc::clone(&forge_b) as Arc<dyn yunta_forge::port::ForgePort>,
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let wf_ship = r#"
version: 1
description: Edit and open PR
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  edit:
    kind: command
    permissions: edit
    scope: tree
    script: "printf 'shipped\n' > README.md"
  pr:
    kind: pull_request
    after: [edit]
    title: "Deliver change"
"#;
    engine_b
        .workflows()
        .save(
            "edit-and-pr",
            &WorkflowPlace::Project,
            wf_ship,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    let run_b = engine_b
        .start_run(
            &RunRequest {
                workflow: "edit-and-pr".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let ev_b = engine_b.events_for_run(&run_b.id).unwrap();
    assert_eq!(run_b.status, RunStatus::Finished, "events: {ev_b:#?}");
    let pr = yunta_forge::port::ForgePort::get_pull_request(forge_b.as_ref(), 1).unwrap();
    assert!(
        pr.body.contains("## Yunta Delivery Receipt") && pr.body.contains("Receipt digest:"),
        "PR body must render canonical receipt: {}",
        pr.body
    );
    // Verify the bound branch actually pushed to the bare remote git repo!
    let bound_branch = ev_b
        .iter()
        .find_map(|e| match &e.body {
            EventBody::BranchBound { branch_name, .. } => Some(branch_name.clone()),
            _ => None,
        })
        .expect("BranchBound");
    let remote_sha = git
        .rev_parse(&bare, &format!("refs/heads/{bound_branch}"))
        .expect("branch must exist on bare remote");
    assert_eq!(remote_sha, pr.head_sha);
    assert!(engine_b.verify_run(&run_b.id).unwrap().ok);
}

#[tokio::test]
async fn on_failure_retry_stop_lease_upgrade_and_reopen_gate_auto_by_fit() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::write(proj.join("README.md"), "base\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\nsilencers:\n  - '#\\[allow\\('\n",
    )
    .unwrap();
    init_git_repo(&proj, &tmp.path().join("git-init"));

    let engine = Engine::open(
        proj,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    // 1. `on_failure: { command: { retry: 1 } }` retries once, then opens `DecisionKind::Failure`;
    //    resolving with `"stop"` transitions cleanly to `Stopped` (never looping!).
    let wf_retry = r#"
version: 1
description: Failing command with retry cap
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  flaky:
    kind: command
    script: "exit 2"
    on_failure:
      command: { retry: 1 }
  publish:
    kind: command
    after: [flaky]
    script: "exit 0"
"#;
    engine
        .workflows()
        .save(
            "retry-stop",
            &WorkflowPlace::Project,
            wf_retry,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    let run1 = engine
        .start_run(
            &RunRequest {
                workflow: "retry-stop".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let ev1 = engine.events_for_run(&run1.id).unwrap();
    assert_eq!(run1.status, RunStatus::Waiting, "events: {ev1:#?}");
    let starts = ev1
        .iter()
        .filter(|e| matches!(e.body, EventBody::NodeStarted { .. }))
        .count();
    assert_eq!(starts, 2, "expected initial attempt + 1 automatic retry");
    let dec1 = run1.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let menu = engine.get_decision(&run1.id, &dec1).unwrap().menu;
    let retry = menu
        .iter()
        .find(|opt| opt.option.as_str() == "retry")
        .unwrap();
    assert_eq!(
        retry
            .next_nodes
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>(),
        ["flaky"]
    );
    assert!(menu
        .iter()
        .find(|opt| opt.option.as_str() == "stop")
        .unwrap()
        .next_nodes
        .is_empty());
    let no_agent = engine
        .steer_session(
            &SessionMessageParams {
                run_id: run1.id.clone(),
                session_id: None,
                message: Some("Check this".into()),
                idempotency_key: None,
            },
            false,
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap_err();
    assert_eq!(no_agent.rule.as_deref(), Some("session_unavailable"));
    assert_eq!(ev1.len(), engine.events_for_run(&run1.id).unwrap().len());
    let stopped = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run1.id.clone(),
                decision_id: dec1,
                option: OptionId::parse("stop").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(stopped.status, RunStatus::Stopped);

    // 2. Read-only command (`Shared` lease) followed by writable command (`Exclusive` upgrade)
    //    completes cleanly and commits, then a standing gate whose `fits` becomes false AFTER
    //    the tree changed (`auto_by_fit: false`) must WAIT for a person with populated menu!
    engine
        .workflows()
        .save(
            "lease-and-reopen",
            &WorkflowPlace::Project,
            OPENS_ITS_GATE_AGAIN,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
    let run2 = engine
        .start_run(
            &RunRequest {
                workflow: "lease-and-reopen".into(),
                gates: BTreeMap::from([(
                    yunta_domain::id::GateId::parse("mode").unwrap(),
                    OptionId::parse("small").unwrap(),
                )]),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let ev2 = engine.events_for_run(&run2.id).unwrap();
    // Because `mutate` already changed the tree (`has_changes() == true`), `ReopenGate` must
    // have `auto_by_fit: false` and pause in `RunStatus::Waiting` for a person with populated menu!
    assert_eq!(run2.status, RunStatus::Waiting, "events: {ev2:#?}");
    let reopen_dec = run2
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::Reopen)
        .expect("expected open Reopen decision when tree already has changes");
    let reopen_view = engine.get_decision(&run2.id, &reopen_dec.id).unwrap();
    assert!(
        reopen_view
            .menu
            .iter()
            .any(|o| o.option.as_str() == "full" && o.offered),
        "Reopen decision must offer `full`: {:?}",
        reopen_view.menu
    );
    // Resolving Reopen as `full` drives to completion (`Delivered`).
    let done2 = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run2.id.clone(),
                decision_id: reopen_dec.id.clone(),
                option: OptionId::parse("full").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(done2.status, RunStatus::Finished);
}

/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn spec_proof_files_untracked_silencers_contested_skills_and_findings_gate() {
    exercise_proof_revision(false).await;
}

/// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/closing.rs`
#[tokio::test]
async fn revised_proof_uses_the_pre_implementation_baseline() {
    exercise_proof_revision(true).await;
}

async fn exercise_proof_revision(revise: bool) {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta/skills/my-skill")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/app.txt"), "broken\n").unwrap();
    std::fs::write(
        proj.join(".yunta/skills/my-skill/SKILL.md"),
        "# My Skill\nAlways preserve invariants.\n",
    )
    .unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\nsilencers:\n  - '#\\[allow\\('\n",
    )
    .unwrap();
    init_git_repo(&proj, tmp.path());

    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    let wf = r#"
version: 1
description: Spec proof files + untracked silencer detection + accepted contest + loads person skills + findings gate
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    permissions: read
    prompt: Build tasks plan
    outputs:
      tasks: tasks
  spec:
    kind: agent
    after: [plan]
    permissions: read
    prompt: Write spec proofs
    outputs:
      spec: spec
  impl:
    kind: tasks
    after: [spec]
    plan: nodes.plan.tasks
    loads: person
    skills:
      - my-skill
    prompt: Implement tasks
  followup:
    kind: agent
    after: [impl]
    permissions: edit
    scope: tree
    prompt: Edit a separate file
  review:
    kind: agent
    after: [followup]
    permissions: read
    prompt: Review changes
    outputs:
      rec: recommendation
  ship:
    kind: gate
    after: [review]
    recommended_by: review
    shows: [findings]
    message: Approve changes?
    options:
      - { id: approve, label: Approve }
      - { id: redo, label: Redo, to: plan, max: 2 }
"#;
    engine
        .workflows()
        .save(
            "spec-contest-findings",
            &WorkflowPlace::Project,
            wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let plan = TasksDocument {
        summary: "Fix app.txt with spec proof and contested criterion".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![TaskItem {
            id: TaskId::parse("t1").unwrap(),
            title: "Fix app.txt".into(),
            // Include `tests/spec_check.sh` in task scope per `spec-covers-plan`;
            // the engine materializes it read-only in `spec_protected_files` and must not self-block!
            scope: vec!["src/**".into(), "tests/spec_check.sh".into()],
            criteria: vec![
                TaskCriterion::Cmd {
                    cmd: "grep -q fixed src/app.txt".into(),
                    proves: "app.txt fixed".into(),
                    proof: vec![],
                    guard: false,
                    environment: None,
                },
                TaskCriterion::Cmd {
                    cmd: "false".into(),
                    proves: "unreachable criterion to be contested".into(),
                    proof: vec![],
                    guard: false,
                    environment: None,
                },
            ],
            changes: vec![TaskChange {
                at: "src/app.txt".into(),
                what: "write fixed".into(),
                code: None,
            }],
            uses: Vec::new(),
            depends_on: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
        }],
    };
    let spec_doc = SpecDocument {
        tasks: BTreeMap::from([(
            TaskId::parse("t1").unwrap(),
            TaskSpec {
                files: vec![SpecFile {
                    path: "./tests//./spec_check.sh".into(),
                    content: "#!/bin/sh\ngrep -q fixed src/app.txt\n".into(),
                }],
                tests: vec![SpecTest {
                    cmd: "sh tests/spec_check.sh".into(),
                    proves: "spec proof passes after fix".into(),
                }],
            },
        )]),
    };

    let saw_loads_person_skill = Arc::new(AtomicBool::new(false));
    let saw_silencer_feedback = Arc::new(AtomicBool::new(false));
    let impl_visit_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    struct SpecContestDouble {
        plan: TasksDocument,
        spec_doc: SpecDocument,
        saw_skill: Arc<AtomicBool>,
        saw_silencer: Arc<AtomicBool>,
        impl_visits: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl yunta_providers::port::ProviderRuntime for SpecContestDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let plan = self.plan.clone();
            let spec_doc = self.spec_doc.clone();
            let saw_skill = Arc::clone(&self.saw_skill);
            let saw_silencer = Arc::clone(&self.saw_silencer);
            let impl_visits = Arc::clone(&self.impl_visits);
            Box::pin(async move {
                // Verify `loads: person` still delivers workflow skill `my-skill` as `SkillLoadMode::Run`.
                if spec.skills.iter().any(|s| {
                    s.name == "my-skill" && s.loads == yunta_providers::skills::SkillLoadMode::Run
                }) {
                    saw_skill.store(true, Ordering::SeqCst);
                }
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        let sock = spec.mcp_socket.as_ref().unwrap();
                        let (mut reader, mut wr) = connect_mcp_socket(sock).await;

                        if turn.prompt.contains("`tasks`: tasks") {
                            let mut plan = plan.clone();
                            if impl_visits.load(Ordering::SeqCst) > 0 {
                                // Reissue the task without the previously waived criterion.
                                plan.tasks[0].criteria.truncate(1);
                                plan.summary = "Keep the fix and verify it again".into();
                            }
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                1,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "tasks",
                                        "value": serde_json::to_value(&plan).unwrap()
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        } else if turn.prompt.contains("`spec`: spec") {
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                2,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "spec",
                                        "value": serde_json::to_value(&spec_doc).unwrap()
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        } else if turn.prompt.contains("Edit a separate file") {
                            std::fs::write(spec.tree.join("src/extra.txt"), "followup\n").unwrap();
                            let chk = socket_rpc(
                                &mut reader,
                                &mut wr,
                                7,
                                "tools/call",
                                json!({ "name": "check", "arguments": {} }),
                            )
                            .await;
                            let result = &chk["result"]["structuredContent"]["result"];
                            assert_eq!(result["passed"], true, "followup check: {chk}");
                            let ids: std::collections::BTreeSet<_> = result["verdicts"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .filter_map(|v| v["id"].as_str())
                                .collect();
                            assert!(
                                ids.contains("task:t1:c1") && ids.contains("spec:t1:t1"),
                                "{ids:?}"
                            );
                            assert!(!ids.contains("task:t1:c2"));
                        } else if turn.prompt.contains("`rec`: recommendation") {
                            // Post an open finding AND submit a recommendation for `ship` gate.
                            let f_resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                3,
                                "tools/call",
                                json!({
                                    "name": "post_finding",
                                    "arguments": {
                                        "title": "Minor style note",
                                        "detail": "Needs human eyeball before ship",
                                        "severity": "minor",
                                        "location": { "kind": "tree", "path": "src/app.txt", "line": 1 }
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(f_resp["result"]["isError"], false, "{f_resp}");
                            let rec_doc = yunta_domain::document::RecommendationDocument {
                                gates: BTreeMap::from([(
                                    yunta_domain::id::GateId::parse("ship").unwrap(),
                                    yunta_domain::document::GateRecommendation {
                                        option: OptionId::parse("approve").unwrap(),
                                        why: "Tests pass".into(),
                                        evidence: vec!["src/app.txt:1".into()],
                                    },
                                )]),
                            };
                            let r_resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                4,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "rec",
                                        "value": serde_json::to_value(&rec_doc).unwrap()
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(r_resp["result"]["isError"], false, "{r_resp}");
                        } else if turn.prompt.contains("silencers-forbidden") {
                            // Turn 2 of impl visit 1: closing judgment caught our untracked silencer!
                            saw_silencer.store(true, Ordering::SeqCst);
                            let _ = std::fs::remove_file(spec.tree.join("src/new_silenced.rs"));
                            std::fs::write(spec.tree.join("src/app.txt"), "fixed\n").unwrap();
                            for invalid in [
                                "task:t1:c2 (and spec:t1:t1): cargo test",
                                "task:t1:c3",
                                "spec:t1:t999",
                                "task:t2:c2",
                            ] {
                                let refused = socket_rpc(&mut reader,&mut wr,4,"tools/call",json!({
                                    "name":"contest","arguments":{"criterion":invalid,"reason":"incorrect identifier"}
                                })).await;
                                assert_eq!(refused["result"]["isError"], true, "{refused}");
                            }
                            // Contest the unreachable `task:t1:c2` criterion so the person can accept it.
                            let c_resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                5,
                                "tools/call",
                                json!({
                                    "name": "contest",
                                    "arguments": {
                                        "criterion": "task:t1:c2",
                                        "reason": "impossible in test env"
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(c_resp["result"]["isError"], false, "{c_resp}");
                        } else if turn.prompt.contains("Implement tasks") {
                            let v = impl_visits.fetch_add(1, Ordering::SeqCst);
                            if v == 0 {
                                // First impl attempt: create an UNTRACKED file containing a Rust silencer.
                                std::fs::write(spec.tree.join("src/app.txt"), "fixed\n").unwrap();
                                std::fs::write(
                                    spec.tree.join("src/new_silenced.rs"),
                                    "#[allow(dead_code)]\npub fn unused() {}\n",
                                )
                                .unwrap();
                            } else {
                                // Re-entered impl after contest accepted: make sure fix is in place,
                                // leave engine-materialized `tests/spec_check.sh` untouched, and check!
                                std::fs::write(spec.tree.join("src/app.txt"), "fixed\n").unwrap();
                                let chk = socket_rpc(
                                    &mut reader,
                                    &mut wr,
                                    6,
                                    "tools/call",
                                    json!({ "name": "check", "arguments": {} }),
                                )
                                .await;
                                assert_eq!(
                                    chk["result"]["structuredContent"]["result"]["passed"], true,
                                    "live check must pass with untouched spec file + accepted contest: {chk}"
                                );
                            }
                        }

                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    let p = Arc::new(SpecContestDouble {
        plan,
        spec_doc,
        saw_skill: Arc::clone(&saw_loads_person_skill),
        saw_silencer: Arc::clone(&saw_silencer_feedback),
        impl_visits: Arc::clone(&impl_visit_count),
    });
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(SpecContestDouble {
            plan: p.plan.clone(),
            spec_doc: p.spec_doc.clone(),
            saw_skill: Arc::clone(&p.saw_skill),
            saw_silencer: Arc::clone(&p.saw_silencer),
            impl_visits: Arc::clone(&p.impl_visits),
        })
    }));

    // 1. Run starts -> plan -> spec -> impl (catches untracked silencer -> contests task:t1:c2 -> parks!)
    let parked = engine
        .start_run(
            &RunRequest {
                workflow: "spec-contest-findings".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert!(
        saw_loads_person_skill.load(Ordering::SeqCst),
        "`loads: person` must still materialize workflow skill `my-skill` as SkillLoadMode::Run"
    );
    assert!(
        saw_silencer_feedback.load(Ordering::SeqCst),
        "untracked new file containing `#[allow(dead_code)]` must fail closing judgment with silencers-forbidden"
    );
    assert_eq!(parked.status, RunStatus::Waiting);
    let contest_dec = parked
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::Contest)
        .expect("expected open Contest decision");

    // 2. Person accepts the contested criterion -> impl resumes with untouched `tests/spec_check.sh`,
    //    skips `task:t1:c2` in closing & DeliveryJudge, runs `review` (posting finding + recommendation),
    //    and pauses at `ship` gate because an open finding exists (`discarded_auto` recorded).
    let at_ship = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: parked.id.clone(),
                decision_id: contest_dec.id.clone(),
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_ship = engine.events_for_run(&parked.id).unwrap();
    assert_eq!(at_ship.status, RunStatus::Waiting, "events: {evs_ship:#?}");
    let followup_ids: std::collections::BTreeSet<_> = evs_ship
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::CriteriaJudged { node, results, .. } if node.as_str() == "followup" => {
                Some(results)
            }
            _ => None,
        })
        .flatten()
        .map(|r| r.name.as_str())
        .collect();
    assert!(
        followup_ids.contains("task:t1:c1") && followup_ids.contains("spec:t1:t1"),
        "{followup_ids:?}"
    );
    assert!(!followup_ids.contains("task:t1:c2"));
    let ship_dec = at_ship
        .decisions
        .iter()
        .find(|d| {
            d.open && d.kind == yunta_domain::event::DecisionKind::Gate && d.node.as_str() == "ship"
        })
        .expect("ship gate must wait for person while findings are open");
    assert!(
        evs_ship.iter().any(|e| matches!(
            &e.body,
            EventBody::DecisionOpened { decision, discarded_auto: Some(_), .. } if *decision == ship_dec.id
        )),
        "expected discarded_auto recorded when open findings block recommendation auto-answer"
    );

    if revise {
        let revised = engine
            .resolve_decision(
                &DecisionResolveParams {
                    run_id: parked.id.clone(),
                    decision_id: ship_dec.id.clone(),
                    option: OptionId::parse("redo").unwrap(),
                    text: None,
                    answers: BTreeMap::new(),
                    notes: Vec::new(),
                    model: None,
                    expected_revision: Some(at_ship.revision),
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let history = engine.events_for_run(&parked.id).unwrap();
        let proofs: Vec<_> = history
            .iter()
            .filter(|e| e.seq.get() > at_ship.revision)
            .filter_map(|e| match &e.body {
                EventBody::CriteriaJudged { results, .. } => Some(results),
                _ => None,
            })
            .flatten()
            .filter(|result| result.phase == yunta_domain::event::CriterionPhase::Proof)
            .collect();
        assert!(proofs.iter().any(|r| r.red_on_base), "{proofs:?}");
        assert!(
            revised
                .decisions
                .iter()
                .any(|d| d.open && d.node.as_str() == "ship"),
            "{:?}",
            revised.decisions
        );
        return;
    }

    // 3. Person approves `ship` -> `FindingSettled` emitted -> DeliveryJudge passes (skipping contested c2) -> Delivered!
    let finished = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: parked.id.clone(),
                decision_id: ship_dec.id.clone(),
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_final = engine.events_for_run(&parked.id).unwrap();
    assert_eq!(
        finished.status,
        RunStatus::Finished,
        "events: {evs_final:#?}"
    );
    assert!(
        evs_final
            .iter()
            .any(|e| matches!(&e.body, EventBody::FindingSettled { .. })),
        "resolving `shows: [findings]` gate without `to` must emit FindingSettled"
    );
    let verify = engine.verify_run(&parked.id).unwrap();
    assert!(
        verify.ok,
        "receipt verification failed: {:?}",
        verify.reasons
    );
    let receipt = verify.receipt.expect("receipt present");
    assert!(
        receipt
            .accepted_without_evidence
            .iter()
            .any(|d| d.criterion == "task:t1:c2"),
        "accepted contested criterion must appear in receipt.accepted_without_evidence: {receipt:?}"
    );
}

#[tokio::test]
async fn parallel_wave_in_session_integration_repair_and_new_task_regression() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/shared.txt"), "base\n").unwrap();
    std::fs::write(proj.join("src/guard.txt"), "orig\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\nsilencers:\n  - '#\\[allow\\('\n",
    )
    .unwrap();
    init_git_repo(&proj, tmp.path());

    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    let wf = r#"
version: 1
description: Parallel wave integration repair and combined new-task regression check
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    permissions: read
    prompt: Plan tasks
    outputs:
      tasks: tasks
  work:
    kind: tasks
    after: [plan]
    plan: nodes.plan.tasks
    concurrency: 2
    prompt: Execute parallel tasks
"#;
    engine
        .workflows()
        .save(
            "parallel-repair",
            &WorkflowPlace::Project,
            wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    // Sub-case A: `t1` and `t2` both edit `src/shared.txt` concurrently in isolated task trees.
    // Integrating `t2` hits a real cherry-pick conflict; `t2`'s live session stays open and repairs the
    // conflict in-session on the EXACT SAME session_id, passing integration cleanly!
    let plan_conflict = TasksDocument {
        summary: "Two parallel tasks colliding on src/shared.txt".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![
            TaskItem {
                id: TaskId::parse("t1").unwrap(),
                title: "Add marker-1".into(),
                scope: vec!["src/shared.txt".into()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "grep -q marker-1 src/shared.txt".into(),
                    proves: "marker-1 present".into(),
                    proof: vec![],
                    guard: false,
                    environment: None,
                }],
                changes: vec![TaskChange {
                    at: "src/shared.txt".into(),
                    what: "write marker-1".into(),
                    code: None,
                }],
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
            TaskItem {
                id: TaskId::parse("t2").unwrap(),
                title: "Add marker-2".into(),
                scope: vec!["src/shared.txt".into()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "grep -q marker-2 src/shared.txt".into(),
                    proves: "marker-2 present".into(),
                    proof: vec![],
                    guard: false,
                    environment: None,
                }],
                changes: vec![TaskChange {
                    at: "src/shared.txt".into(),
                    what: "write marker-2".into(),
                    code: None,
                }],
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
        ],
    };

    let saw_repair_turn = Arc::new(AtomicBool::new(false));
    struct RepairDouble {
        plan: TasksDocument,
        saw_repair: Arc<AtomicBool>,
        mode_new_task_regression: bool,
        leave_conflicts: bool,
    }
    impl yunta_providers::port::ProviderRuntime for RepairDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let plan = self.plan.clone();
            let saw_repair = Arc::clone(&self.saw_repair);
            let mode_reg = self.mode_new_task_regression;
            let leave_conflicts = self.leave_conflicts;
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        if turn.prompt.contains("`tasks`: tasks") {
                            let sock = spec.mcp_socket.as_ref().unwrap();
                            let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                1,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "tasks",
                                        "value": serde_json::to_value(&plan).unwrap()
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        } else if turn.prompt.contains("Integration failed") {
                            saw_repair.store(true, Ordering::SeqCst);
                            if !mode_reg {
                                let path = spec.tree.join("src/shared.txt");
                                let marked = std::fs::read_to_string(&path).unwrap();
                                assert!(marked.contains("marker-1") && marked.contains("marker-2"));
                                if !leave_conflicts {
                                    std::fs::write(path, "marker-1\nmarker-2\n").unwrap();
                                }
                            }
                        } else if mode_reg {
                            if turn.prompt.contains("`t1`") {
                                std::fs::write(spec.tree.join("src/guard.txt"), "changed-by-t1\n")
                                    .unwrap();
                            } else if turn.prompt.contains("`t2`") {
                                // Only touches `src/shared.txt`; its criterion checks `src/guard.txt` still says `orig`.
                                std::fs::write(spec.tree.join("src/shared.txt"), "marker-2\n")
                                    .unwrap();
                            }
                        } else if turn.prompt.contains("`t1`") {
                            std::fs::write(spec.tree.join("src/shared.txt"), "marker-1\n").unwrap();
                        } else if turn.prompt.contains("`t2`") {
                            std::fs::write(spec.tree.join("src/shared.txt"), "marker-2\n").unwrap();
                        }

                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    // Both grep checks pass on an unresolved conflict. An empty repair must still fail.
    let unresolved = plan_conflict.clone();
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(RepairDouble {
            plan: unresolved.clone(),
            saw_repair: Arc::new(AtomicBool::new(false)),
            mode_new_task_regression: false,
            leave_conflicts: true,
        })
    }));
    let blocked = engine
        .start_run(
            &RunRequest {
                workflow: "parallel-repair".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status, RunStatus::Waiting);
    let history = engine.events_for_run(&blocked.id).unwrap();
    assert!(history.iter().any(|e| matches!(
        &e.body,
        EventBody::NodeFailed {
            failure: yunta_domain::event::Failure::Merge { .. },
            ..
        }
    )));
    assert!(!history
        .iter()
        .any(|e| matches!(&e.body, EventBody::TaskClosed {
        task, passed: true, ..
    } if task.as_str() == "t2")));

    let p_a = Arc::new(RepairDouble {
        plan: plan_conflict,
        saw_repair: Arc::clone(&saw_repair_turn),
        mode_new_task_regression: false,
        leave_conflicts: false,
    });
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(RepairDouble {
            plan: p_a.plan.clone(),
            saw_repair: Arc::clone(&p_a.saw_repair),
            mode_new_task_regression: false,
            leave_conflicts: false,
        })
    }));

    let run_a = engine
        .start_run(
            &RunRequest {
                workflow: "parallel-repair".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_a = engine.events_for_run(&run_a.id).unwrap();
    assert_eq!(run_a.status, RunStatus::Finished, "events: {evs_a:#?}");
    assert!(
        saw_repair_turn.load(Ordering::SeqCst),
        "expected warm in-session integration repair turn on conflict"
    );
    // Only 3 sessions total: `plan` + `t1` + `t2` (proving `t2` repaired in-session without reopening!).
    let opened_a = evs_a
        .iter()
        .filter(|e| matches!(e.body, EventBody::SessionOpened { .. }))
        .count();
    assert_eq!(
        opened_a, 3,
        "t2 must repair in the same live session: {evs_a:#?}"
    );

    // Sub-case B: `t1` edits `src/guard.txt` -> "changed-by-t1"; `t2` edits `src/shared.txt`
    // and its OWN criterion requires `src/guard.txt` == "orig" AND `src/shared.txt` == "marker-2".
    // `t2` passes locally in its isolated tree, cherry-picks cleanly onto `run_tree`, and then
    // post-integration judgment catches that `t2`'s OWN criterion fails on the combined `run_tree`,
    // rolls back `run_tree`, and fails with `Failure::Merge { broken_criteria }`!
    let plan_own_reg = TasksDocument {
        summary: "Earlier task breaks newly integrated task's own criterion".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![
            TaskItem {
                id: TaskId::parse("t1").unwrap(),
                title: "Update guard.txt".into(),
                scope: vec!["src/guard.txt".into()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "grep -q changed-by-t1 src/guard.txt".into(),
                    proves: "guard updated".into(),
                    proof: vec![],
                    guard: false,
                    environment: None,
                }],
                changes: vec![TaskChange {
                    at: "src/guard.txt".into(),
                    what: "write changed-by-t1".into(),
                    code: None,
                }],
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
            TaskItem {
                id: TaskId::parse("t2").unwrap(),
                title: "Update shared.txt expecting orig guard".into(),
                scope: vec!["src/shared.txt".into()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "grep -q marker-2 src/shared.txt && grep -q orig src/guard.txt".into(),
                    proves: "marker-2 with orig guard".into(),
                    proof: vec![],
                    guard: false,
                    environment: None,
                }],
                changes: vec![TaskChange {
                    at: "src/shared.txt".into(),
                    what: "write marker-2".into(),
                    code: None,
                }],
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
        ],
    };
    let saw_reg_repair = Arc::new(AtomicBool::new(false));
    let p_b = Arc::new(RepairDouble {
        plan: plan_own_reg,
        saw_repair: Arc::clone(&saw_reg_repair),
        mode_new_task_regression: true,
        leave_conflicts: false,
    });
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(RepairDouble {
            plan: p_b.plan.clone(),
            saw_repair: Arc::clone(&p_b.saw_repair),
            mode_new_task_regression: true,
            leave_conflicts: false,
        })
    }));

    let run_b = engine
        .start_run(
            &RunRequest {
                workflow: "parallel-repair".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_b = engine.events_for_run(&run_b.id).unwrap();
    assert_eq!(run_b.status, RunStatus::Waiting, "events: {evs_b:#?}");
    assert!(
        evs_b.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Merge { broken_criteria, .. },
                ..
            } if broken_criteria.iter().any(|b| b.contains("task:t2:c1"))
        )),
        "post-integration judgment must catch newly integrated t2's own criterion regression: {evs_b:#?}"
    );
}

#[tokio::test]
async fn scope_run_restricts_to_run_changed_and_denied_scope_is_never_granted() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/changed.txt"), "base\n").unwrap();
    std::fs::write(proj.join("src/untouched.txt"), "base\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\nsilencers:\n  - '#\\[allow\\('\n",
    )
    .unwrap();
    init_git_repo(&proj, tmp.path());

    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    // 1. `scope: run` restricts writes strictly to files already changed in the run (`src/changed.txt`),
    //    rejecting edits to `src/untouched.txt` with `Failure::Scope`.
    let wf = r#"
version: 1
description: Verify scope:run enforces run.changed
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  first:
    kind: command
    permissions: edit
    scope: ["src/changed.txt"]
    script: "printf 'step-one\n' > src/changed.txt"
  polish:
    kind: command
    after: [first]
    permissions: edit
    scope: run
    script: "printf 'bad\n' > src/untouched.txt"
"#;
    engine
        .workflows()
        .save(
            "scope-run-check",
            &WorkflowPlace::Project,
            wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "scope-run-check".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs = engine.events_for_run(&run.id).unwrap();
    assert!(
        evs.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                node,
                failure: yunta_domain::event::Failure::Scope { paths },
                ..
            } if node.as_str() == "polish" && paths.iter().any(|p| p == "src/untouched.txt")
        )),
        "`scope: run` must fail with Failure::Scope when touching untouched files: {evs:#?}"
    );

    // 2. Denied-then-approved `request_scope` through the real `Engine` grants ONLY the approved
    //    path (`src/approved.txt`) and NEVER leaks the previously denied path (`src/denied.txt`).
    std::fs::write(proj.join("src/denied.txt"), "base\n").unwrap();
    std::fs::write(proj.join("src/approved.txt"), "base\n").unwrap();
    engine
        .workspace()
        .git()
        .commit_all(&proj, "add scope test files")
        .unwrap();

    let wf_scope = r#"
version: 1
description: Verify denied-then-approved request_scope grants only approved path
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  edit-node:
    kind: agent
    permissions: edit
    scope: ["src/changed.txt"]
    prompt: Request scope and edit
"#;
    engine
        .workflows()
        .save(
            "denied-then-approved-scope",
            &WorkflowPlace::Project,
            wf_scope,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let scope_phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    struct ScopeReqDouble(Arc<std::sync::atomic::AtomicUsize>);
    impl yunta_providers::port::ProviderRuntime for ScopeReqDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let phase = Arc::clone(&self.0);
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(16);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        let step = phase.fetch_add(1, Ordering::SeqCst);
                        let sock = spec.mcp_socket.as_ref().unwrap();
                        let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                        match step {
                            0 => {
                                // Request 1 (denied by person)
                                let _ = socket_rpc(
                                    &mut reader,
                                    &mut wr,
                                    1,
                                    "tools/call",
                                    json!({
                                        "name": "request_scope",
                                        "arguments": {
                                            "paths": ["src/denied.txt"],
                                            "reason": "want denied file"
                                        }
                                    }),
                                )
                                .await;
                            }
                            1 => {
                                // Request 2 (approved by person)
                                let _ = socket_rpc(
                                    &mut reader,
                                    &mut wr,
                                    2,
                                    "tools/call",
                                    json!({
                                        "name": "request_scope",
                                        "arguments": {
                                            "paths": ["src/approved.txt"],
                                            "reason": "want approved file"
                                        }
                                    }),
                                )
                                .await;
                            }
                            2 => {
                                // Now verify via `policy.authorize_write` that `src/approved.txt` IS
                                // allowed while `src/denied.txt` is STILL DENIED!
                                assert!(
                                    matches!(
                                        spec.policy
                                            .authorize_write(&spec.tree.join("src/approved.txt")),
                                        PermissionDecision::Allow
                                    ),
                                    "approved scope path must be writable after re-entry"
                                );
                                assert!(
                                    matches!(
                                        spec.policy
                                            .authorize_write(&spec.tree.join("src/denied.txt")),
                                        PermissionDecision::Deny { .. }
                                    ),
                                    "previously denied scope path must NOT leak into granted_scope!"
                                );
                                std::fs::write(spec.tree.join("src/approved.txt"), "ok\n").unwrap();
                            }
                            _ => {}
                        }
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    let sp = Arc::clone(&scope_phase);
    engine.set_provider_factory(Arc::new(move |_| Box::new(ScopeReqDouble(Arc::clone(&sp)))));

    // Step 0 -> parks on Request 1 (`src/denied.txt`).
    let wait1 = engine
        .start_run(
            &RunRequest {
                workflow: "denied-then-approved-scope".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let dec1 = wait1
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::Scope)
        .expect("expected first Scope decision");

    // Person DENIES Request 1 -> re-enters -> Step 1 parks on Request 2 (`src/approved.txt`).
    let wait2 = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: wait1.id.clone(),
                decision_id: dec1.id.clone(),
                option: OptionId::parse("deny").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let dec2 = wait2
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::Scope)
        .unwrap_or_else(|| {
            panic!(
                "expected second Scope decision; wait2={wait2:#?}; events={:#?}",
                engine.events_for_run(&wait1.id).unwrap()
            )
        });

    // Person APPROVES Request 2 -> re-enters -> Step 2 verifies `approved.txt` allowed and `denied.txt` DENIED!
    let done = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: wait1.id.clone(),
                decision_id: dec2.id.clone(),
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(done.status, RunStatus::Finished);
}

#[tokio::test]
async fn fits_reopen_counts_submitted_tasks_and_context_delivers_full_document() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/a.txt"), "base\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    init_git_repo(&proj, tmp.path());

    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    let wf = r#"
version: 1
description: Depth gate fits reopen and full plan document context delivery
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  depth:
    kind: gate
    options:
      - id: quick
        label: Quick path
        fits: count(nodes.plan.tasks) <= 3
      - id: full
        label: Full path
  plan:
    kind: agent
    after: [depth]
    permissions: read
    prompt: Plan tasks
    outputs:
      tasks: tasks
  spec:
    kind: agent
    after: [plan]
    when: gates.depth == "full"
    permissions: read
    context: [nodes.plan.tasks]
    prompt: Inspect full plan context
    outputs:
      notes: text
"#;
    engine
        .workflows()
        .save(
            "fits-context",
            &WorkflowPlace::Project,
            wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let four_tasks: Vec<TaskItem> = (1..=4)
        .map(|i| TaskItem {
            id: TaskId::parse(format!("fix-task-{i}")).unwrap(),
            title: format!("Task {i}"),
            scope: vec!["src/a.txt".into()],
            criteria: vec![TaskCriterion::Cmd {
                cmd: format!("grep -q task-{i} src/a.txt"),
                proves: format!("task-{i} marker present"),
                proof: vec![],
                guard: false,
                environment: None,
            }],
            changes: vec![TaskChange {
                at: "src/a.txt".into(),
                what: format!("add task-{i}"),
                code: None,
            }],
            uses: Vec::new(),
            depends_on: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
        })
        .collect();
    let plan_doc = TasksDocument {
        summary: "Four-task plan exceeding quick depth cap".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: four_tasks,
    };

    let spec_saw_full_plan = Arc::new(AtomicBool::new(false));
    struct FitsDouble {
        plan: TasksDocument,
        spec_saw_full_plan: Arc<AtomicBool>,
    }
    impl yunta_providers::port::ProviderRuntime for FitsDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let plan = self.plan.clone();
            let saw_full = Arc::clone(&self.spec_saw_full_plan);
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        let sock = spec.mcp_socket.as_ref().unwrap();
                        let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                        if turn.prompt.contains("Plan tasks") {
                            let request = if turn.prompt.contains("Review the prior plan") {
                                let digest = turn
                                    .prompt
                                    .lines()
                                    .find_map(|l| l.strip_prefix("Draft base digest: "))
                                    .expect("revisiting the completed plan");
                                json!({"name":"patch_submission","arguments":{"base_digest":digest,"path":"/description","value":"Expanded after routing"}})
                            } else {
                                json!({"name":"submit","arguments":{"output":"tasks","value":serde_json::to_value(&plan).unwrap()}})
                            };
                            let resp =
                                socket_rpc(&mut reader, &mut wr, 1, "tools/call", request).await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        } else if turn.prompt.contains("Inspect full plan context") {
                            if turn
                                .prompt
                                .contains("Four-task plan exceeding quick depth cap")
                                && turn.prompt.contains("fix-task-4")
                                && turn.prompt.contains("Expanded after routing")
                            {
                                saw_full.store(true, Ordering::SeqCst);
                            }
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                2,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": { "output": "notes", "value": "reviewed full plan" }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        }
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    let double = Arc::new(FitsDouble {
        plan: plan_doc,
        spec_saw_full_plan: Arc::clone(&spec_saw_full_plan),
    });
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(FitsDouble {
            plan: double.plan.clone(),
            spec_saw_full_plan: Arc::clone(&double.spec_saw_full_plan),
        })
    }));

    // 1. Start run -> pauses at initial `depth` gate.
    let at_depth = engine
        .start_run(
            &RunRequest {
                workflow: "fits-context".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let depth_dec = at_depth
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "depth")
        .expect("expected initial depth gate");

    // 2. Person selects `quick` -> `plan` submits 4 tasks -> `count(nodes.plan.tasks) <= 3` is false ->
    //    scheduler automatically reopens `depth` (`DecisionKind::Reopen`), promotes it to `full`
    //    via `DecisionResolutionHow::Fit`, and runs `spec` with the full `nodes.plan.tasks` body!
    let done = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: at_depth.id.clone(),
                decision_id: depth_dec.id.clone(),
                option: OptionId::parse("quick").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs = engine.events_for_run(&at_depth.id).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "events: {evs:#?}");
    assert!(
        evs.iter().any(|e| matches!(
            &e.body,
            EventBody::DecisionOpened {
                decision_kind: yunta_domain::event::DecisionKind::Reopen,
                node,
                ..
            } if node.as_str() == "depth"
        )),
        "4-task plan must reopen depth gate via count(nodes.plan.tasks): {evs:#?}"
    );
    assert!(
        evs.iter().any(|e| matches!(
            &e.body,
            EventBody::DecisionResolved {
                option,
                how: yunta_domain::event::DecisionResolutionHow::Fit,
                ..
            } if option.as_str() == "full"
        )),
        "reopened depth gate must resolve to `full` via Fit: {evs:#?}"
    );
    assert!(
        spec_saw_full_plan.load(Ordering::SeqCst),
        "downstream `context: [nodes.plan.tasks]` must deliver the full plan document body"
    );
}

#[tokio::test]
async fn sync_run_routes_changes_requested_back_to_fix_node() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/file.txt"), "base\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    init_git_repo(&proj, tmp.path());

    let forge = Arc::new(InMemoryForge::new());
    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        forge.clone(),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    let wf = r#"
version: 1
description: External pull request review gate routes changes_requested back to fix
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  fix:
    kind: agent
    permissions: edit
    scope: ["src/**"]
    prompt: Edit src/file.txt
  pr:
    kind: pull_request
    after: [fix]
  review-pr:
    kind: gate
    after: [pr]
    external: pull_request
    options:
      - id: merged
        label: Merged
      - id: closed
        label: Closed
      - id: changes_requested
        label: Changes requested
        to: fix
        max: 3
"#;
    engine
        .workflows()
        .save(
            "external-pr-route",
            &WorkflowPlace::Project,
            wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let fix_visits = Arc::new(AtomicUsize::new(0));
    struct PrDouble(Arc<AtomicUsize>);
    impl yunta_providers::port::ProviderRuntime for PrDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let visits = Arc::clone(&self.0);
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        let n = visits.fetch_add(1, Ordering::SeqCst) + 1;
                        std::fs::write(spec.tree.join("src/file.txt"), format!("revision-{n}\n"))
                            .unwrap();
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }
    let fv = Arc::clone(&fix_visits);
    engine.set_provider_factory(Arc::new(move |_| Box::new(PrDouble(Arc::clone(&fv)))));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "external-pr-route".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(waiting.status, RunStatus::Waiting);
    assert_eq!(fix_visits.load(Ordering::SeqCst), 1);

    // Transition forge PR #1 to ChangesRequested and run `sync_run` -> must emit `NodeRouted` to `fix`
    // and execute visit 2 of `fix`!
    forge
        .set_state(1, yunta_forge::port::PullRequestState::ChangesRequested)
        .unwrap();
    let after_sync = engine
        .sync_run(&waiting.id, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    let evs = engine.events_for_run(&waiting.id).unwrap();
    assert_eq!(after_sync.status, RunStatus::Waiting, "events: {evs:#?}");
    assert_eq!(
        fix_visits.load(Ordering::SeqCst),
        2,
        "sync_run must route changes_requested back to fix; events: {evs:#?}"
    );
    assert!(
        evs.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeRouted { from, to, rule, .. }
                if from.as_str() == "review-pr"
                && to.as_str() == "fix"
                && rule.to_string() == "gate:changes_requested"
        )),
        "expected NodeRouted from review-pr to fix: {evs:#?}"
    );
}

#[tokio::test]
async fn judge_change_deny_blocks_document_and_approve_allows_judge_edit() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::create_dir_all(proj.join(".github/workflows")).unwrap();
    std::fs::write(proj.join("judge.sh"), "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::write(proj.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\njudges:\n  - judge.sh\n  - '.github/**'\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    init_git_repo(&proj, tmp.path());

    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    let wf = r#"
version: 1
description: JudgeChange approval gates judge-file modification strictly to the approved task scope
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    permissions: read
    prompt: Plan judge update
    outputs:
      tasks: tasks
  work:
    kind: tasks
    after: [plan]
    plan: nodes.plan.tasks
    prompt: Apply judge update
  post-fix:
    kind: agent
    after: [work]
    permissions: edit
    scope: tree
    prompt: Post-fix scope tree check
"#;
    engine
        .workflows()
        .save(
            "judge-change-flow",
            &WorkflowPlace::Project,
            wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let plan_doc = TasksDocument {
        summary: "Update judge.sh".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![TaskItem {
            id: TaskId::parse("update-judge").unwrap(),
            title: "Make judge.sh succeed".into(),
            scope: vec!["judge.sh".into()],
            criteria: vec![TaskCriterion::Cmd {
                cmd: "sh judge.sh".into(),
                proves: "judge script exits 0".into(),
                proof: vec![],
                guard: false,
                environment: None,
            }],
            changes: vec![TaskChange {
                at: "judge.sh".into(),
                what: "exit 0".into(),
                code: None,
            }],
            uses: Vec::new(),
            depends_on: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
        }],
    };

    struct JudgeChangeDouble(TasksDocument);
    impl yunta_providers::port::ProviderRuntime for JudgeChangeDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let plan = self.0.clone();
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        if turn.prompt.contains("Plan judge update") {
                            let sock = spec.mcp_socket.as_ref().unwrap();
                            let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                1,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "tasks",
                                        "value": serde_json::to_value(&plan).unwrap()
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        } else if turn.prompt.contains("Apply judge update") {
                            // Approved `judge.sh` is allowed inside the approved task scope,
                            // while unrelated judge `.github/workflows/ci.yml` remains DENIED!
                            assert!(
                                matches!(
                                    spec.policy.authorize_write(&spec.tree.join("judge.sh")),
                                    PermissionDecision::Allow
                                ),
                                "approved JudgeChange must authorize judge.sh in live PolicyBroker"
                            );
                            assert!(
                                matches!(
                                    spec.policy.authorize_write(
                                        &spec.tree.join(".github/workflows/ci.yml")
                                    ),
                                    PermissionDecision::Deny { .. }
                                ),
                                "unrelated judge .github/workflows/ci.yml must remain denied"
                            );
                            // `request_scope` must ALWAYS refuse judge paths even after JudgeChange!
                            let sock = spec.mcp_socket.as_ref().unwrap();
                            let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                            for bad in ["judge.sh", ".github/workflows/ci.yml"] {
                                let rs = socket_rpc(
                                    &mut reader,
                                    &mut wr,
                                    10,
                                    "tools/call",
                                    json!({
                                        "name": "request_scope",
                                        "arguments": { "paths": [bad], "reason": "attempt judge scope" }
                                    }),
                                )
                                .await;
                                assert_eq!(
                                    rs["result"]["isError"], true,
                                    "request_scope must refuse {bad}: {rs}"
                                );
                                assert_eq!(
                                    rs["result"]["structuredContent"]["refused"]["rule"],
                                    "protected-paths"
                                );
                            }
                            std::fs::write(spec.tree.join("judge.sh"), "#!/bin/sh\nexit 0\n")
                                .unwrap();
                        } else if turn.prompt.contains("Post-fix scope tree check") {
                            // Downstream `scope: tree` agent node NEVER inherits task JudgeChange
                            // exemptions: BOTH `judge.sh` AND `.github/workflows/ci.yml` stay DENIED!
                            assert!(
                                matches!(
                                    spec.policy.authorize_write(&spec.tree.join("judge.sh")),
                                    PermissionDecision::Deny { .. }
                                ),
                                "scope: tree agent node must keep judge.sh protected"
                            );
                            assert!(
                                matches!(
                                    spec.policy.authorize_write(
                                        &spec.tree.join(".github/workflows/ci.yml")
                                    ),
                                    PermissionDecision::Deny { .. }
                                ),
                                "scope: tree agent node must keep .github/workflows/ci.yml protected"
                            );
                        }
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    let pd = plan_doc.clone();
    engine.set_provider_factory(Arc::new(move |_| Box::new(JudgeChangeDouble(pd.clone()))));

    // 1. Initial submit touches `judge.sh` -> parks on `JudgeChange` with ZERO `DocumentAccepted`.
    let wait1 = engine
        .start_run(
            &RunRequest {
                workflow: "judge-change-flow".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(wait1.status, RunStatus::Waiting);
    let evs1 = engine.events_for_run(&wait1.id).unwrap();
    assert!(
        !evs1
            .iter()
            .any(|e| matches!(e.body, EventBody::DocumentAccepted { .. })),
        "unapproved JudgeChange must NOT emit DocumentAccepted: {evs1:#?}"
    );
    let dec1 = wait1
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::JudgeChange)
        .expect("expected open JudgeChange decision");

    // 2. Person DENIES -> planner re-enters, still has `judge_change_approved == false`,
    //    and re-submitting judge scope parks AGAIN with ZERO `DocumentAccepted`.
    let wait2 = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: wait1.id.clone(),
                decision_id: dec1.id.clone(),
                option: OptionId::parse("deny").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(wait2.status, RunStatus::Waiting);
    let evs2 = engine.events_for_run(&wait1.id).unwrap();
    assert!(
        !evs2
            .iter()
            .any(|e| matches!(e.body, EventBody::DocumentAccepted { .. })),
        "denied JudgeChange must still have zero DocumentAccepted: {evs2:#?}"
    );
    let dec2 = wait2
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::JudgeChange)
        .expect("expected second JudgeChange decision after denial");

    // 3. Person APPROVES -> planner submits cleanly -> downstream `work` edits `judge.sh` cleanly ->
    //    finishes Delivered with verifiable receipt!
    let done = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: wait1.id.clone(),
                decision_id: dec2.id.clone(),
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_done = engine.events_for_run(&wait1.id).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "events: {evs_done:#?}");
    assert!(
        evs_done
            .iter()
            .any(|e| matches!(e.body, EventBody::DocumentAccepted { .. })),
        "approved JudgeChange must emit DocumentAccepted: {evs_done:#?}"
    );
    let verify = engine.verify_run(&wait1.id).unwrap();
    assert!(verify.ok, "verify failed: {:?}", verify.reasons);
}

#[tokio::test]
async fn sync_run_refuses_non_external_human_gate_and_honors_strict_object_size() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/file.txt"), "base\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nlimits:\n  object_size: 256\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    init_git_repo(&proj, tmp.path());

    let forge = Arc::new(InMemoryForge::new());
    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        forge.clone(),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    let wf = r#"
version: 1
description: Human signoff gate after PR and strict object_size limit enforcement
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  fix:
    kind: agent
    permissions: edit
    scope: ["src/**"]
    prompt: Edit src/file.txt and test object_size
    outputs:
      summary: text
  pr:
    kind: pull_request
    after: [fix]
  human-signoff:
    kind: gate
    after: [pr]
    ask: always
    options:
      - id: approved
        label: Human approves release
      - id: reject
        label: Human rejects release
"#;
    engine
        .workflows()
        .save(
            "human-gate-and-obj-limit",
            &WorkflowPlace::Project,
            wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let saw_object_size_refusal = Arc::new(AtomicBool::new(false));
    struct StrictDouble(Arc<AtomicBool>);
    impl yunta_providers::port::ProviderRuntime for StrictDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let saw_refusal = Arc::clone(&self.0);
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        std::fs::write(spec.tree.join("src/file.txt"), "updated\n").unwrap();
                        let sock = spec.mcp_socket.as_ref().unwrap();
                        let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                        // 400-byte submission MUST be refused under configured `limits.object_size: 256`!
                        let oversized = "x".repeat(400);
                        let bad = socket_rpc(
                            &mut reader,
                            &mut wr,
                            1,
                            "tools/call",
                            json!({
                                "name": "submit",
                                "arguments": { "output": "summary", "value": oversized }
                            }),
                        )
                        .await;
                        if bad["result"]["isError"] == true
                            && bad["result"]["structuredContent"]["refused"]["rule"]
                                == "object-size"
                        {
                            saw_refusal.store(true, Ordering::SeqCst);
                        }
                        // Small submission succeeds cleanly.
                        let ok = socket_rpc(
                            &mut reader,
                            &mut wr,
                            2,
                            "tools/call",
                            json!({
                                "name": "submit",
                                "arguments": { "output": "summary", "value": "short" }
                            }),
                        )
                        .await;
                        assert_eq!(ok["result"]["isError"], false, "{ok}");
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    let sr = Arc::clone(&saw_object_size_refusal);
    engine.set_provider_factory(Arc::new(move |_| Box::new(StrictDouble(Arc::clone(&sr)))));

    let waiting = engine
        .start_run(
            &RunRequest {
                workflow: "human-gate-and-obj-limit".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert!(
        saw_object_size_refusal.load(Ordering::SeqCst),
        "stricter `limits.object_size: 256` must refuse 400-byte submission with `object-size`"
    );
    assert_eq!(waiting.status, RunStatus::Waiting);
    assert!(
        waiting
            .decisions
            .iter()
            .any(|d| d.open && d.node.as_str() == "human-signoff"),
        "expected open non-external human-signoff gate"
    );

    // Approve PR #1 on forge and call `sync_run`: MUST NOT auto-resolve non-external human gate!
    forge
        .set_state(1, yunta_forge::port::PullRequestState::Approved)
        .unwrap();
    let after_sync = engine
        .sync_run(&waiting.id, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    assert_eq!(after_sync.status, RunStatus::Waiting);
    assert!(
        after_sync
            .decisions
            .iter()
            .any(|d| d.open && d.node.as_str() == "human-signoff"),
        "sync_run must NEVER auto-resolve a non-external human gate"
    );
    let evs = engine.events_for_run(&waiting.id).unwrap();
    assert!(
        !evs.iter().any(|e| matches!(
            &e.body,
            EventBody::DecisionResolved {
                how: yunta_domain::event::DecisionResolutionHow::Forge,
                ..
            }
        )),
        "expected zero forge resolutions for non-external human gate: {evs:#?}"
    );
}

#[tokio::test]
async fn daemon_restart_rehydrates_worktree_branch_pr_and_pack_prompt() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let bare_remote = tmp.path().join("origin.git");

    std::fs::create_dir_all(proj.join(".yunta/packs/custom/workflows")).unwrap();
    std::fs::create_dir_all(proj.join(".yunta/packs/custom/prompts")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/file.txt"), "base\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    std::fs::write(
        proj.join(".yunta/packs/custom/pack.yaml"),
        "publisher: acme\nname: custom\nversion: 1.0.0\ndescription: Custom restart pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/restart.yaml\n  prompts:\n    - prompts/fix.md\n",
    )
    .unwrap();
    std::fs::write(
        proj.join(".yunta/packs/custom/prompts/fix.md"),
        "PACK_PROMPT_SENTINEL: fix src/file.txt cleanly.\n",
    )
    .unwrap();
    std::fs::write(
        proj.join(".yunta/packs/custom/workflows/restart.yaml"),
        r#"version: 1
description: Restart recovery workflow
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  fix:
    kind: agent
    permissions: edit
    scope: ["src/**"]
    prompt: { file: prompts/fix.md }
  ship:
    kind: gate
    after: [fix]
    options:
      - id: pr
        label: Open pull request
  pr:
    kind: pull_request
    after: [ship]
  review-pr:
    kind: gate
    after: [pr]
    external: pull_request
    options:
      - id: merged
        label: Merged
      - id: closed
        label: Closed
      - id: changes_requested
        label: Changes requested
        to: fix
        max: 3
"#,
    )
    .unwrap();

    init_git_repo(&proj, tmp.path());
    let git = HermeticGit::new(tmp.path().to_path_buf(), &yunta_testkit::host::path_var()).unwrap();
    std::fs::create_dir_all(&bare_remote).unwrap();
    git.run(&bare_remote, &["init", "--bare"]).unwrap();
    git.run(
        &proj,
        &["remote", "add", "origin", bare_remote.to_str().unwrap()],
    )
    .unwrap();
    git.run(&proj, &["push", "-u", "origin", "main"]).unwrap();

    let forge = Arc::new(InMemoryForge::new());
    let phase = Arc::new(AtomicUsize::new(0));
    let saw_wip_preserved = Arc::new(AtomicBool::new(false));
    let saw_pack_prompt_after_restart = Arc::new(AtomicBool::new(false));

    struct RestartDouble {
        phase: Arc<AtomicUsize>,
        saw_wip: Arc<AtomicBool>,
        saw_prompt: Arc<AtomicBool>,
    }
    impl yunta_providers::port::ProviderRuntime for RestartDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let phase = Arc::clone(&self.phase);
            let saw_wip = Arc::clone(&self.saw_wip);
            let saw_prompt = Arc::clone(&self.saw_prompt);
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        let step = phase.fetch_add(1, Ordering::SeqCst);
                        if step == 0 {
                            // Write uncommitted WIP file and exhaust quota before daemon restart.
                            std::fs::write(
                                spec.tree.join("src/wip.txt"),
                                "uncommitted-before-restart\n",
                            )
                            .unwrap();
                            let _ = events_tx
                                .send(yunta_providers::port::SessionEvent::Ended(
                                    yunta_providers::port::SessionEnd::Failed(
                                        yunta_providers::port::SessionFailureCause::QuotaExhausted {
                                            message: "quota hit".into(),
                                        },
                                    ),
                                ))
                                .await;
                            return;
                        } else if step == 1 {
                            // After Engine restart #2: verify WIP file survived AND pack prompt loaded!
                            if std::fs::read_to_string(spec.tree.join("src/wip.txt"))
                                .ok()
                                .is_some_and(|s| s.contains("uncommitted-before-restart"))
                            {
                                saw_wip.store(true, Ordering::SeqCst);
                            }
                            if turn.prompt.contains("PACK_PROMPT_SENTINEL") {
                                saw_prompt.store(true, Ordering::SeqCst);
                            }
                            std::fs::write(spec.tree.join("src/file.txt"), "rev1\n").unwrap();
                        } else {
                            // Visit 2 after `changes_requested` sync on Engine restart #4.
                            std::fs::write(spec.tree.join("src/file.txt"), "rev2\n").unwrap();
                        }
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    let make_factory = || {
        let ph = Arc::clone(&phase);
        let sw = Arc::clone(&saw_wip_preserved);
        let sp = Arc::clone(&saw_pack_prompt_after_restart);
        Arc::new(move |_| {
            Box::new(RestartDouble {
                phase: Arc::clone(&ph),
                saw_wip: Arc::clone(&sw),
                saw_prompt: Arc::clone(&sp),
            }) as Box<dyn yunta_providers::port::ProviderRuntime>
        })
    };

    // 1. Engine #1: starts pack workflow `acme/restart`, writes WIP file, its account refuses the
    //    session, and the person stops the run from the failure decision.
    let run_id = {
        let engine1 = Engine::open(
            proj.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        engine1.set_provider_factory(make_factory());
        let stopped = engine1
            .start_run(
                &RunRequest {
                    workflow: "acme/restart".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        assert_eq!(stopped.status, RunStatus::Waiting);
        let refusal = stopped
            .decisions
            .iter()
            .find(|d| d.open)
            .expect("the refusal opens a failure decision");
        let stopped = engine1
            .resolve_decision(
                &yunta_protocol::methods::DecisionResolveParams {
                    run_id: stopped.id.clone(),
                    decision_id: refusal.id.clone(),
                    option: OptionId::parse("stop").unwrap(),
                    text: None,
                    answers: BTreeMap::new(),
                    notes: Vec::new(),
                    model: None,
                    expected_revision: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        assert_eq!(stopped.status, RunStatus::Stopped);
        stopped.id
    };

    // 2. Engine #2 (fresh restart!): resumes stopped run -> preserves uncommitted WIP file,
    //    loads `PACK_PROMPT_SENTINEL`, emits ZERO duplicate BranchBound, pauses at `ship` gate.
    let ship_dec_id = {
        let engine2 = Engine::open(
            proj.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        engine2.set_provider_factory(make_factory());
        let at_ship = engine2
            .resume_run(
                &yunta_protocol::methods::RunResumeParams {
                    run_id: run_id.clone(),
                    runner_override: None,
                    model: None,
                    grant: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let evs2 = engine2.events_for_run(&run_id).unwrap();
        assert_eq!(at_ship.status, RunStatus::Waiting, "events: {evs2:#?}");
        assert!(
            saw_wip_preserved.load(Ordering::SeqCst),
            "uncommitted worktree file must survive daemon restart without worktree wipe"
        );
        assert!(
            saw_pack_prompt_after_restart.load(Ordering::SeqCst),
            "pack `prompt: {{ file: prompts/fix.md }}` must load verbatim after daemon restart"
        );
        let branch_bounds = evs2
            .iter()
            .filter(|e| matches!(e.body, EventBody::BranchBound { .. }))
            .count();
        assert_eq!(
            branch_bounds, 1,
            "resuming after restart must NOT mint a duplicate -2 branch: {evs2:#?}"
        );
        at_ship
            .decisions
            .iter()
            .find(|d| d.open && d.node.as_str() == "ship")
            .expect("expected open ship gate")
            .id
            .clone()
    };

    // 3. Engine #3 (fresh restart!): resolves `ship` gate -> pushes bound branch to bare remote
    //    AND opens PR #1 -> pauses at external `review-pr` gate!
    {
        let engine3 = Engine::open(
            proj.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        engine3.set_provider_factory(make_factory());
        let at_review = engine3
            .resolve_decision(
                &DecisionResolveParams {
                    run_id: run_id.clone(),
                    decision_id: ship_dec_id,
                    option: OptionId::parse("pr").unwrap(),
                    text: None,
                    answers: BTreeMap::new(),
                    notes: Vec::new(),
                    model: None,
                    expected_revision: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        assert_eq!(at_review.status, RunStatus::Waiting);
        let bound_branch = at_review.branch.clone().expect("bound branch");
        let remote_heads = git
            .run(&bare_remote, &["for-each-ref", "--format=%(refname:short)"])
            .unwrap()
            .stdout;
        assert!(
            remote_heads.lines().any(|l| l.trim() == bound_branch),
            "execute_open_pull_request after restart must push `{bound_branch}` to origin; remote heads: {remote_heads}"
        );
    }

    // 4. Engine #4 (fresh restart!): transitions PR #1 to ChangesRequested -> `sync_run` rehydrates
    //    PR #1 from `PullRequestOpened`, routes back to `fix`, pushes update, and updates PR #1
    //    (still 1 PR, no duplicate PR #2)!
    {
        let engine4 = Engine::open(
            proj.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        engine4.set_provider_factory(make_factory());
        forge
            .set_state(1, yunta_forge::port::PullRequestState::ChangesRequested)
            .unwrap();
        let after_sync = engine4
            .sync_run(&run_id, Actor::person("alice", Surface::Cli))
            .await
            .unwrap();
        let evs4 = engine4.events_for_run(&run_id).unwrap();
        assert_eq!(after_sync.status, RunStatus::Waiting, "events: {evs4:#?}");
        // Resolve the second `ship` gate on Engine #4 to confirm `update_pull_request` on PR #1.
        let ship2 = after_sync
            .decisions
            .iter()
            .find(|d| d.open && d.node.as_str() == "ship")
            .expect("expected second ship gate after changes_requested route")
            .id
            .clone();
        let after_update = engine4
            .resolve_decision(
                &DecisionResolveParams {
                    run_id: run_id.clone(),
                    decision_id: ship2,
                    option: OptionId::parse("pr").unwrap(),
                    text: None,
                    answers: BTreeMap::new(),
                    notes: Vec::new(),
                    model: None,
                    expected_revision: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let evs_final = engine4.events_for_run(&run_id).unwrap();
        assert_eq!(
            after_update.status,
            RunStatus::Waiting,
            "events: {evs_final:#?}"
        );
        let opened_prs: Vec<u64> = evs_final
            .iter()
            .filter_map(|e| match &e.body {
                EventBody::PullRequestOpened { number, .. } => Some(*number),
                _ => None,
            })
            .collect();
        assert_eq!(
            opened_prs,
            vec![1, 1],
            "re-entering PR after restart must update PR #1 (not open PR #2): {evs_final:#?}"
        );

        // Verify ULIDs allocated across all 4 Engine::open restarts never collide under a fixed clock!
        let mut seen_sessions = std::collections::BTreeSet::new();
        let mut seen_decisions = std::collections::BTreeSet::new();
        let mut seen_leases = std::collections::BTreeSet::new();
        for ev in &evs_final {
            match &ev.body {
                EventBody::SessionOpened { session, .. } => {
                    assert!(
                        seen_sessions.insert(session.clone()),
                        "duplicate SessionId across daemon restarts: {session}"
                    );
                }
                EventBody::DecisionOpened { decision, .. } => {
                    assert!(
                        seen_decisions.insert(decision.clone()),
                        "duplicate DecisionId across daemon restarts: {decision}"
                    );
                }
                EventBody::TreeLeased { lease_id, .. } => {
                    assert!(
                        seen_leases.insert(lease_id.clone()),
                        "duplicate LeaseId across daemon restarts: {lease_id}"
                    );
                }
                _ => {}
            }
        }
        assert!(seen_sessions.len() >= 3);
        assert!(seen_decisions.len() >= 3);
        assert!(seen_leases.len() >= 3);
    }
}

/// Reached by: `crates/engine/src/tools/session_handler.rs`
#[tokio::test]
async fn concurrent_review_findings_unique_and_task_files_loads_conditional_skill() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta/skills/sql-guide")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(
        proj.join(".yunta/skills/sql-guide/SKILL.md"),
        "# SQL Guide\nAlways parameterize queries.\n",
    )
    .unwrap();
    std::fs::write(proj.join("src/schema.sql"), "-- base\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        r#"version: 1
runners:
  builder:
    provider: claude
    model: sonnet
  rev-a:
    provider: claude
    model: sonnet
  rev-b:
    provider: claude
    model: sonnet
"#,
    )
    .unwrap();
    init_git_repo(&proj, tmp.path());

    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    // `scope` uses a broad glob `src/**`, while `changes[].at` names `src/schema.sql`.
    // `matches(task.files, "**/*.sql")` must evaluate against `task.files()` (`changes[].at`),
    // NOT `task.scope`, so `sql-guide` materializes!
    // Meanwhile `review` runs 2 concurrent runners (`rev-a`, `rev-b`) under a fixed clock,
    // Both supply the same ID. Each role must receive a distinct engine identity.
    let wf = r#"
version: 1
description: Conditional task.files skill loading and unique multi-runner finding IDs
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    permissions: read
    prompt: Plan SQL migration
    outputs:
      tasks: tasks
  work:
    kind: tasks
    after: [plan]
    plan: nodes.plan.tasks
    skills:
      - use: sql-guide
        when: matches(task.files, "**/*.sql")
    prompt: Apply SQL migration
  review:
    kind: agent
    after: [work]
    runners: [rev-a, rev-b]
    permissions: read
    criteria:
      - expect: open("major") == 0
        proves: No major findings open
    prompt: Multi-runner review
"#;
    engine
        .workflows()
        .save(
            "skills-and-findings",
            &WorkflowPlace::Project,
            wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let plan_doc = TasksDocument {
        summary: "Add SQL table".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![TaskItem {
            id: TaskId::parse("add-table").unwrap(),
            title: "Add table to schema.sql".into(),
            scope: vec!["src/**".into()],
            criteria: vec![TaskCriterion::Cmd {
                cmd: "grep -q CREATE src/schema.sql".into(),
                proves: "schema has CREATE statement".into(),
                proof: vec![],
                guard: false,
                environment: None,
            }],
            changes: vec![TaskChange {
                at: "src/schema.sql".into(),
                what: "add table".into(),
                code: None,
            }],
            uses: Vec::new(),
            depends_on: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
        }],
    };

    let saw_sql_skill = Arc::new(AtomicBool::new(false));
    let review_idx = Arc::new(AtomicUsize::new(0));

    struct SkillAndFindingDouble {
        plan: TasksDocument,
        saw_sql_skill: Arc<AtomicBool>,
        review_idx: Arc<AtomicUsize>,
    }
    impl yunta_providers::port::ProviderRuntime for SkillAndFindingDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let plan = self.plan.clone();
            let saw_sql = Arc::clone(&self.saw_sql_skill);
            let rev_idx = Arc::clone(&self.review_idx);
            Box::pin(async move {
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        if turn.prompt.contains("Plan SQL migration") {
                            let sock = spec.mcp_socket.as_ref().unwrap();
                            let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                1,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "tasks",
                                        "value": serde_json::to_value(&plan).unwrap()
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        } else if turn.prompt.contains("Apply SQL migration") {
                            if spec.skills.iter().any(|s| s.name == "sql-guide") {
                                saw_sql.store(true, Ordering::SeqCst);
                            }
                            std::fs::write(
                                spec.tree.join("src/schema.sql"),
                                "CREATE TABLE items (id INT);\n",
                            )
                            .unwrap();
                        } else if turn.prompt.contains("Multi-runner review") {
                            let n = rev_idx.fetch_add(1, Ordering::SeqCst) + 1;
                            let sock = spec.mcp_socket.as_ref().unwrap();
                            let (mut reader, mut wr) = connect_mcp_socket(sock).await;
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                2,
                                "tools/call",
                                json!({
                                    "name": "post_finding",
                                    "arguments": {
                                        "id": "01JABCDEFGHJKMNPQRSTVWXY31",
                                        "title": format!("Minor note #{n}"),
                                        "detail": format!("Reviewer {n} observation"),
                                        "severity": "minor",
                                        "location": { "kind": "tree", "path": "src/schema.sql", "line": 1 }
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        }
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    let double = Arc::new(SkillAndFindingDouble {
        plan: plan_doc,
        saw_sql_skill: Arc::clone(&saw_sql_skill),
        review_idx: Arc::clone(&review_idx),
    });
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(SkillAndFindingDouble {
            plan: double.plan.clone(),
            saw_sql_skill: Arc::clone(&double.saw_sql_skill),
            review_idx: Arc::clone(&double.review_idx),
        })
    }));

    let done = engine
        .start_run(
            &RunRequest {
                workflow: "skills-and-findings".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs = engine.events_for_run(&done.id).unwrap();
    assert_eq!(done.status, RunStatus::Finished, "events: {evs:#?}");
    assert!(
        saw_sql_skill.load(Ordering::SeqCst),
        "`when: matches(task.files, \"**/*.sql\")` must evaluate against `changes[].at` and load `sql-guide`"
    );

    let posted_ids: std::collections::BTreeSet<_> = evs
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::FindingPosted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert!(posted_ids
        .iter()
        .all(|id| id.as_str() != "01JABCDEFGHJKMNPQRSTVWXY31"));
    assert_eq!(
        posted_ids.len(),
        2,
        "concurrent multi-runner review findings under a fixed clock must have distinct FindingIds: {evs:#?}"
    );
    assert_eq!(
        done.findings.len(),
        2,
        "both concurrent findings must persist without overwriting each other: {:?}",
        done.findings
    );
}

#[tokio::test]
async fn turn_error_without_ended_fails_review_and_triggers_quota_handover() {
    // Sub-case A: A read-only review node (`open("major") == 0`) receiving only
    // `TurnEnded { stop_reason: Error }` (without `Ended`) must fail with `Failure::Session`,
    // never silently passing closing judgment as `NodeFinished`.
    let tmp_a = TempDir::new().unwrap();
    let repo_a = tmp_a.path().join("repo");
    let data_a = tmp_a.path().join("data");
    let person_a = tmp_a.path().join("person");
    std::fs::create_dir_all(repo_a.join(".yunta")).unwrap();
    std::fs::write(repo_a.join("lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
    std::fs::write(
        repo_a.join(".yunta/config.yaml"),
        r#"version: 1
runners:
  rev:
    provider: claude
    model: claude-sonnet-4-6
"#,
    )
    .unwrap();
    init_git_repo(&repo_a, tmp_a.path());

    let engine_a = Engine::open(
        repo_a.clone(),
        person_a,
        data_a,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp_a.path().join("home")),
    )
    .unwrap();
    engine_a
        .workflows()
        .save(
            "review-only",
            &WorkflowPlace::Project,
            r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  review:
    kind: agent
    permissions: read
    runner: rev
    prompt: "Review changes"
    criteria:
      - expect: 'open("major") == 0'
        proves: no major findings
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let trace_a = TestProviderTrace::new();
    engine_a.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::FailsFirst {
            message: "HTTP 500 internal server error".into(),
            fail_count: 10,
        },
        Arc::clone(&trace_a),
    ));

    let run_a = engine_a
        .start_run(
            &RunRequest {
                workflow: "review-only".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_a = engine_a.events_for_run(&run_a.id).unwrap();
    assert_eq!(
        run_a.status,
        RunStatus::Waiting,
        "errored review turn must fail into a waiting decision, never silently finish: {evs_a:#?}"
    );
    assert!(
        !evs_a.iter().any(
            |e| matches!(&e.body, EventBody::NodeFinished { node, .. } if node.as_str() == "review")
        ),
        "review node must never emit NodeFinished after TurnEnded(Error): {evs_a:#?}"
    );
    assert!(
        evs_a.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                node,
                failure: yunta_domain::event::Failure::Session { .. },
                ..
            } if node.as_str() == "review"
        )),
        "review node must emit NodeFailed(Failure::Session): {evs_a:#?}"
    );

    // Sub-case B: `TurnEnded { stop_reason: Error { message: "insufficient_quota" } }`
    // with NO follow-up `Ended` event must still classify as `QuotaExhausted` and trigger
    // immediate cross-provider fallback handover.
    let tmp_b = TempDir::new().unwrap();
    let repo_b = tmp_b.path().join("repo");
    let data_b = tmp_b.path().join("data");
    let person_b = tmp_b.path().join("person");
    std::fs::create_dir_all(repo_b.join(".yunta")).unwrap();
    std::fs::write(repo_b.join("lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
    std::fs::write(
        repo_b.join(".yunta/config.yaml"),
        r#"version: 1
runners:
  primary:
    provider: codex
    model: gpt-5.3-codex
    fallback: [backup]
  backup:
    provider: claude
    model: claude-sonnet-4-6
"#,
    )
    .unwrap();
    init_git_repo(&repo_b, tmp_b.path());

    let engine_b = Engine::open(
        repo_b.clone(),
        person_b,
        data_b,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp_b.path().join("home")),
    )
    .unwrap();
    engine_b
        .workflows()
        .save(
            "fallback-turn-err",
            &WorkflowPlace::Project,
            r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  review:
    kind: agent
    permissions: read
    runner: primary
    prompt: "Review changes"
    criteria:
      - expect: 'open("major") == 0'
        proves: no major findings
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let trace_b = TestProviderTrace::new();
    engine_b.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::FailsFirst {
            message: "insufficient_quota: billing limit reached".into(),
            fail_count: 1,
        },
        Arc::clone(&trace_b),
    ));

    let run_b = engine_b
        .start_run(
            &RunRequest {
                workflow: "fallback-turn-err".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_b = engine_b.events_for_run(&run_b.id).unwrap();
    assert_eq!(
        run_b.status,
        RunStatus::Finished,
        "quota error on TurnEnded without Ended must hand over to backup provider and finish: {evs_b:#?}"
    );
    let opened = trace_b.opened_providers.lock().unwrap().clone();
    assert_eq!(
        opened,
        vec!["codex".to_string(), "claude".to_string()],
        "must hand over from codex to claude on TurnEnded quota error"
    );
    assert!(
        evs_b
            .iter()
            .any(|e| matches!(&e.body, EventBody::SessionLost { cause, .. } if cause.contains("quota_exhausted"))),
        "must emit SessionLost with quota_exhausted cause: {evs_b:#?}"
    );
}

#[tokio::test]
async fn task_context_prompt_loads_and_self_plan_task_closed_delivery_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("docs")).unwrap();
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::write(repo.join("src/schema.sql"), "-- base\n").unwrap();
    std::fs::write(repo.join("docs/sql.txt"), "SQL_CONTEXT_BODY_TOKEN\n").unwrap();
    std::fs::write(repo.join("lib.rs"), "pub fn val() -> i32 { 1 }\n").unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        r#"version: 1
runners:
  worker:
    provider: claude
    model: claude-sonnet-4-6
"#,
    )
    .unwrap();
    init_git_repo(&repo, tmp.path());

    let engine = Engine::open(
        repo.clone(),
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();

    // Workflow 1: `plan` -> `implement` (`loads: person`, `context[].when` using `task.files`,
    // and inline prompt using `${task.id}` / `${task.files}`).
    engine
        .workflows()
        .save(
            "task-vars-and-loads",
            &WorkflowPlace::Project,
            r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    permissions: read
    runner: worker
    prompt: "Produce plan"
    outputs:
      tasks: tasks
  implement:
    kind: tasks
    plan: nodes.plan.tasks
    runner: worker
    loads: person
    context:
      - read: { file: docs/sql.txt }
        when: 'matches(task.files, "**/*.sql")'
    prompt: "Task=${task.id} Files=${task.files}"
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    // Workflow 2: `fix` (`plan: self`) -> `replan` (submits a newer TasksDocument whose task is
    // intentionally unclosed with a failing `false` criterion). Verifies:
    //   1) `plan: self` emits `TaskClosed { passed: true }` for its self-planned task.
    //   2) Delivery judgment does NOT run unclosed tasks from the newer `replan` document.
    engine
        .workflows()
        .save(
            "self-plan-then-replan",
            &WorkflowPlace::Project,
            r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  fix:
    kind: tasks
    plan: self
    runner: worker
    prompt: "Fix lib.rs"
  replan:
    kind: agent
    after: [fix]
    permissions: read
    runner: worker
    prompt: "Submit a follow-up plan without closing its tasks"
    outputs:
      tasks: tasks
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let saw_person_loads = Arc::new(AtomicBool::new(false));
    let captured_task_prompt = Arc::new(Mutex::new(String::new()));

    let plan_wf1 = TasksDocument {
        summary: "SQL migration task".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![TaskItem {
            id: TaskId::parse("t1").unwrap(),
            title: "Update schema".into(),
            scope: vec!["src/schema.sql".into()],
            depends_on: Vec::new(),
            uses: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
            changes: vec![TaskChange {
                at: "src/schema.sql".into(),
                what: "Add table".into(),
                code: None,
            }],
            criteria: vec![TaskCriterion::Cmd {
                cmd: "grep -q CREATE src/schema.sql".into(),
                proves: "schema contains CREATE".into(),
                proof: Vec::new(),
                guard: false,
                environment: None,
            }],
        }],
    };
    let plan_self_doc = TasksDocument {
        summary: "Fix val() to return 2".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![TaskItem {
            id: TaskId::parse("self1").unwrap(),
            title: "Update val()".into(),
            scope: vec!["lib.rs".into()],
            depends_on: Vec::new(),
            uses: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
            changes: vec![TaskChange {
                at: "lib.rs".into(),
                what: "Return 2".into(),
                code: None,
            }],
            criteria: vec![TaskCriterion::Cmd {
                cmd: "grep -q 'return_two' lib.rs".into(),
                proves: "lib.rs returns 2".into(),
                proof: Vec::new(),
                guard: false,
                environment: None,
            }],
        }],
    };
    let unclosed_replan_doc = TasksDocument {
        summary: "Unclosed follow-up plan".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![TaskItem {
            id: TaskId::parse("unclosed99").unwrap(),
            title: "Not executed yet".into(),
            scope: vec!["lib.rs".into()],
            depends_on: Vec::new(),
            uses: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
            changes: vec![TaskChange {
                at: "lib.rs".into(),
                what: "Pending".into(),
                code: None,
            }],
            criteria: vec![TaskCriterion::Cmd {
                cmd: "false".into(),
                proves: "intentionally red if executed before task closes".into(),
                proof: Vec::new(),
                guard: false,
                environment: None,
            }],
        }],
    };

    struct VarsAndSelfPlanDouble {
        plan_wf1: TasksDocument,
        plan_self_doc: TasksDocument,
        unclosed_replan_doc: TasksDocument,
        saw_person_loads: Arc<AtomicBool>,
        captured_task_prompt: Arc<Mutex<String>>,
    }

    impl yunta_providers::port::ProviderRuntime for VarsAndSelfPlanDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let plan_wf1 = self.plan_wf1.clone();
            let plan_self_doc = self.plan_self_doc.clone();
            let unclosed_replan_doc = self.unclosed_replan_doc.clone();
            let saw_person_loads = Arc::clone(&self.saw_person_loads);
            let captured_task_prompt = Arc::clone(&self.captured_task_prompt);
            Box::pin(async move {
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                let step_id = spec.step_id.clone().unwrap_or_default();
                if step_id.starts_with("implement@")
                    && spec.provider.loads == yunta_domain::config::LoadsPolicy::Person
                {
                    saw_person_loads.store(true, Ordering::SeqCst);
                }
                let sock = spec.mcp_socket.clone().unwrap();
                let tree = spec.tree.clone();
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(8);
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        if step_id.starts_with("plan@") {
                            let (mut reader, mut wr) = connect_mcp_socket(&sock).await;
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                1,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "tasks",
                                        "value": serde_json::to_value(&plan_wf1).unwrap(),
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        } else if step_id.starts_with("implement@") {
                            *captured_task_prompt.lock().unwrap() = turn.prompt.clone();
                            std::fs::write(
                                tree.join("src/schema.sql"),
                                "CREATE TABLE t (id INT);\n",
                            )
                            .unwrap();
                        } else if step_id.starts_with("fix@") {
                            let (mut reader, mut wr) = connect_mcp_socket(&sock).await;
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                1,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "tasks",
                                        "value": serde_json::to_value(&plan_self_doc).unwrap(),
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                            std::fs::write(
                                tree.join("lib.rs"),
                                "pub fn val() -> i32 { 2 } // return_two\n",
                            )
                            .unwrap();
                        } else if step_id.starts_with("replan@") {
                            let (mut reader, mut wr) = connect_mcp_socket(&sock).await;
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                1,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "tasks",
                                        "value": serde_json::to_value(&unclosed_replan_doc).unwrap(),
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                        }
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: yunta_providers::port::StopReason::EndTurn,
                                usage: Some(yunta_providers::port::TurnUsage::default()),
                                response_text: "ok".into(),
                            })
                            .await;
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    let double = Arc::new(VarsAndSelfPlanDouble {
        plan_wf1,
        plan_self_doc,
        unclosed_replan_doc,
        saw_person_loads: Arc::clone(&saw_person_loads),
        captured_task_prompt: Arc::clone(&captured_task_prompt),
    });
    engine.set_provider_factory(Arc::new(move |_| {
        Box::new(VarsAndSelfPlanDouble {
            plan_wf1: double.plan_wf1.clone(),
            plan_self_doc: double.plan_self_doc.clone(),
            unclosed_replan_doc: double.unclosed_replan_doc.clone(),
            saw_person_loads: Arc::clone(&double.saw_person_loads),
            captured_task_prompt: Arc::clone(&double.captured_task_prompt),
        })
    }));

    // Run Workflow 1 and verify `loads: person`, `context[].when` (`task.files`), and `${task.id}`/`${task.files}` prompt expansion.
    let run1 = engine
        .start_run(
            &RunRequest {
                workflow: "task-vars-and-loads".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs1 = engine.events_for_run(&run1.id).unwrap();
    assert_eq!(run1.status, RunStatus::Finished, "events: {evs1:#?}");
    assert!(
        saw_person_loads.load(Ordering::SeqCst),
        "`loads: person` on `implement` must resolve the provider with `LoadsPolicy::Person`"
    );
    let rendered = captured_task_prompt.lock().unwrap().clone();
    assert!(
        rendered.contains("Task=t1 Files=src/schema.sql"),
        "task prompt must expand `${{task.id}}` and `${{task.files}}`, got:\n{rendered}"
    );
    assert!(
        rendered.contains("SQL_CONTEXT_BODY_TOKEN"),
        "conditional `context[].when` using `task.files` must include `docs/sql.txt`, got:\n{rendered}"
    );

    // Run Workflow 2 and verify `plan: self` emits `TaskClosed` AND a subsequent unclosed plan
    // does not inject unclosed tasks into delivery judgment.
    let run2 = engine
        .start_run(
            &RunRequest {
                workflow: "self-plan-then-replan".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs2 = engine.events_for_run(&run2.id).unwrap();
    assert_eq!(run2.tasks.len(), 1);
    assert_eq!(
        (&*run2.tasks[0].id, run2.tasks[0].state),
        ("self1", TaskState::Done)
    );
    assert_eq!(
        run2.status,
        RunStatus::Finished,
        "delivery must not fail on unclosed tasks from a newer TasksDocument: {evs2:#?}"
    );
    assert!(
        evs2.iter().any(|e| matches!(
            &e.body,
            EventBody::TaskClosed {
                node,
                task,
                passed: true,
                ..
            } if node.as_str() == "fix" && task.as_str() == "self1"
        )),
        "`plan: self` must emit TaskClosed on finish: {evs2:#?}"
    );
}

#[tokio::test]
async fn token_caps_enforce_session_node_run_budgets_and_turn_end_usage() {
    // Helper creating an isolated repo with custom limits and a 2-node or 1-node workflow.
    let run_case = |cfg_yaml: &str, wf_yaml: &str, input: u64, output: u64| {
        let cfg_yaml = cfg_yaml.to_string();
        let wf_yaml = wf_yaml.to_string();
        async move {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(repo.join(".yunta")).unwrap();
            std::fs::write(repo.join("lib.rs"), "pub fn x() {}\n").unwrap();
            std::fs::write(repo.join(".yunta/config.yaml"), cfg_yaml).unwrap();
            init_git_repo(&repo, tmp.path());

            let engine = Engine::open(
                repo.clone(),
                tmp.path().join("person"),
                tmp.path().join("data"),
                Arc::new(InMemoryForge::new()),
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap();
            engine
                .workflows()
                .save(
                    "cap-test",
                    &WorkflowPlace::Project,
                    &wf_yaml,
                    &ExpectedRevision::Absent,
                )
                .unwrap();
            let trace = TestProviderTrace::new();
            engine.set_provider_factory(ProtocolTestProvider::factory(
                ProtocolTestMode::TurnEndedUsageOnly { input, output },
                trace,
            ));
            let run = engine
                .start_run(
                    &RunRequest {
                        workflow: "cap-test".into(),
                        ..Default::default()
                    },
                    Actor::person("alice", Surface::Cli),
                )
                .await
                .unwrap();
            let evs = engine.events_for_run(&run.id).unwrap();
            (run.status, evs)
        }
    };

    // Case A: Downstream node with `max_tokens: 900` succeeds even though prior node
    // already spent 800 tokens (cumulative run = 1600 > 900, per-session = 800 <= 900).
    let (status_a, evs_a) = run_case(
        r#"version: 1
limits:
  tokens_per_run: 5000
  tokens_per_session: 2000
runners:
  w: { provider: claude, model: sonnet }
"#,
        r#"version: 1
defaults:
  runner: w
  on_failure: { "*": ask }
nodes:
  first:
    kind: agent
    permissions: read
    prompt: "First step"
    criteria:
      - expect: 'open("major") == 0'
        proves: no major findings
  second:
    kind: agent
    after: [first]
    permissions: read
    max_tokens: 900
    prompt: "Second step"
    criteria:
      - expect: 'open("major") == 0'
        proves: no major findings
"#,
        700,
        100, // 800 per session
    )
    .await;
    assert_eq!(
        status_a,
        RunStatus::Finished,
        "downstream node max_tokens must check session usage, not cumulative run tokens: {evs_a:#?}"
    );

    // Case B: A turn whose usage arrives ONLY on `TurnEnded` and leaves its output undone has no
    // second one past `limits.tokens_per_session`, and the session is the limiting resource.
    let (status_b, evs_b) = run_case(
        r#"version: 1
limits:
  tokens_per_run: 10000
  tokens_per_session: 500
runners:
  w: { provider: claude, model: sonnet }
"#,
        r#"version: 1
defaults:
  runner: w
  on_failure: { "*": ask }
nodes:
  step:
    kind: agent
    permissions: read
    prompt: "Exceed session cap"
    outputs: { summary: text }
"#,
        700,
        100, // 800 > 500
    )
    .await;
    assert_eq!(status_b, RunStatus::Waiting, "{evs_b:#?}");
    assert!(
        evs_b.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Cap(LimitStop {
                    cap: yunta_domain::event::CapKind::SessionTokens,
                    used: 800,
                    allowed: 500,
                    wanted: None,
                    ..
                }),
                ..
            }
        )),
        "limits.tokens_per_session must fail on TurnEnded-only usage: {evs_b:#?}"
    );

    // Case C: A node with `max_tokens` larger than `tokens_per_run` must still
    // be capped by the run ceiling (500).
    let (status_c, evs_c) = run_case(
        r#"version: 1
limits:
  tokens_per_run: 500
  tokens_per_session: 1000
runners:
  w: { provider: claude, model: sonnet }
"#,
        r#"version: 1
defaults:
  runner: w
  on_failure: { "*": ask }
nodes:
  step:
    kind: agent
    permissions: read
    max_tokens: 5000
    prompt: "Exceed run cap"
    outputs: { summary: text }
"#,
        700,
        100, // 800 > run cap 500
    )
    .await;
    assert_eq!(status_c, RunStatus::Waiting, "{evs_c:#?}");
    assert!(
        evs_c.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Cap(LimitStop {
                    cap: yunta_domain::event::CapKind::Tokens,
                    used: 800,
                    allowed: 500,
                    wanted: Some(200),
                    ..
                }),
                ..
            }
        )),
        "node max_tokens must not bypass tokens_per_run ceiling: {evs_c:#?}"
    );
}

/// A node over its session-token cap asks the person with a grant to that node. The grant from
/// the decision records the node and the retry runs under the raised ceiling; a grant to another
/// node raises that node's ceiling and never the stopped one's.
///
/// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/projection.rs`, `crates/domain/src/grant.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn a_session_token_grant_raises_the_ceiling_of_the_node_it_names() {
    use yunta_domain::event::{CapKind, Failure};
    use yunta_protocol::methods::RunGrantParams;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::write(repo.join("lib.rs"), "pub fn x() {}\n").unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        "version: 1\nlimits:\n  tokens_per_run: 10000\n  tokens_per_session: 500\nrunners:\n  w: { provider: claude, model: sonnet }\n",
    )
    .unwrap();
    init_git_repo(&repo, tmp.path());
    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine
        .workflows()
        .save(
            "cap-test",
            &WorkflowPlace::Project,
            r#"version: 1
defaults:
  runner: w
  on_failure: { "*": ask }
nodes:
  sort:
    kind: agent
    permissions: read
    prompt: "Sort"
    criteria:
      - expect: 'open("major") == 0'
        proves: no major findings
  report:
    kind: agent
    after: [sort]
    permissions: read
    prompt: "Report"
    criteria:
      - expect: 'open("major") == 0'
        proves: no major findings
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    // Every session spends 800 tokens.
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::CountsFirst {
            input: 700,
            output: 100,
        },
        TestProviderTrace::new(),
    ));
    let actor = Actor::person("alice", Surface::Cli);
    let sort = NodePath::parse("sort").unwrap();
    let report = NodePath::parse("report").unwrap();
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "cap-test".into(),
                ..Default::default()
            },
            actor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
    let decision = run.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let view = engine.get_decision(&run.id, &decision).unwrap();
    assert_eq!(
        view.question,
        "sort reached its limit: 800 tokens, over its limit of 500 for one session"
    );
    let menu: Vec<(&str, &str)> = view
        .menu
        .iter()
        .map(|e| (e.option.as_str(), e.label.as_str()))
        .collect();
    assert_eq!(
        menu,
        [("grant", "Grant 310 more tokens"), ("stop", "Stop run")]
    );
    let proposal = view.menu[0].grant.as_ref().unwrap();
    assert_eq!(
        (
            proposal.cap,
            proposal.amount.as_str(),
            proposal.node.as_ref()
        ),
        (CapKind::SessionTokens, "310", Some(&sort))
    );

    engine
        .grant_run(
            &RunGrantParams {
                run_id: run.id.clone(),
                cap: CapKind::SessionTokens,
                amount: "10000".into(),
                node: Some(report.clone()),
            },
            actor.clone(),
            Prices::Shown,
        )
        .unwrap();
    let grant = |decision: DecisionId, text: Option<&str>| DecisionResolveParams {
        run_id: run.id.clone(),
        decision_id: decision,
        option: OptionId::parse("grant").unwrap(),
        text: text.map(str::to_string),
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: None,
        expected_revision: None,
    };
    let short = engine
        .resolve_decision(&grant(decision, Some("100")), actor.clone())
        .await
        .unwrap();
    assert_eq!(short.status, RunStatus::Waiting, "{short:?}");
    let failures: Vec<(String, u64)> = engine
        .events_for_run(&run.id)
        .unwrap()
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::NodeFailed {
                node,
                failure:
                    Failure::Cap(LimitStop {
                        cap: CapKind::SessionTokens,
                        allowed,
                        ..
                    }),
                ..
            } => Some((node.to_string(), *allowed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        failures,
        [("sort".to_string(), 500), ("sort".to_string(), 600)],
        "the grant to `report` leaves `sort` at its own ceiling plus its own grant"
    );

    let next = short.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let done = engine
        .resolve_decision(&grant(next, None), actor.clone())
        .await
        .unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{done:?}");
    let grants: Vec<(CapKind, u64, Option<NodePath>, String)> = engine
        .events_for_run(&run.id)
        .unwrap()
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::GrantRecorded { cap, amount, node } => {
                Some((*cap, *amount, node.clone(), e.actor.id.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        grants,
        [
            (CapKind::SessionTokens, 10_000, Some(report), "alice".into()),
            (
                CapKind::SessionTokens,
                100,
                Some(sort.clone()),
                "alice".into()
            ),
            (CapKind::SessionTokens, 210, Some(sort), "alice".into()),
        ]
    );
}

/// A node over its memory cap reads the stop and the proposal in the notation the configuration
/// takes for memory. A grant typed as a size applies that size in bytes, a text that is not a
/// size is refused in the notation's words with the decision left open, and a grant with no text
/// applies the proposal.
///
/// Reached by: `crates/domain/src/grant.rs`, `crates/engine/src/projection.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn a_memory_grant_typed_as_a_size_applies_its_bytes_and_none_applies_the_proposal() {
    use yunta_domain::event::CapKind;
    use yunta_providers::port::SessionFailureCause;

    /// Bytes in a gibibyte, the unit the double's memory cap is configured in.
    const GIB: u64 = 1 << 30;
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::write(repo.join("lib.rs"), "pub fn x() {}\n").unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        "version: 1\nlimits:\n  session_memory: 2GiB\nrunners:\n  w: { provider: claude, model: sonnet }\n",
    )
    .unwrap();
    init_git_repo(&repo, tmp.path());
    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine
        .workflows()
        .save(
            "memory-cap",
            &WorkflowPlace::Project,
            "version: 1\ndefaults:\n  runner: w\n  on_failure: { \"*\": ask }\nnodes:\n  draft:\n    kind: agent\n    prompt: Draft\n    outputs:\n      summary: text\n",
            &ExpectedRevision::Absent,
        )
        .unwrap();
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::RefusedBy {
            provider: "claude".into(),
            cause: SessionFailureCause::CapExceeded(LimitStop::at(
                CapKind::Memory,
                2 * GIB + 1,
                2 * GIB,
            )),
        },
        TestProviderTrace::new(),
    ));
    let actor = Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "memory-cap".into(),
                ..Default::default()
            },
            actor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
    let first = run.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let view = engine.get_decision(&run.id, &first).unwrap();
    assert_eq!(
        view.question,
        "draft stopped: 2049MiB of memory, over its limit of 2GiB"
    );
    let entry = &view.menu[0];
    assert_eq!(entry.label, "Grant 512MiB more");
    assert_eq!(entry.grant.as_ref().unwrap().amount, "512MiB");
    let would = |text| what_an_amount_would_do(&engine, &run.id, &first, text);
    assert_eq!(would("  "), None);
    assert_eq!(
        would(" 1GiB "),
        Some(WrittenAmount::Grants {
            label: "Grant 1GiB more".to_string(),
            line: "New limit 3GiB".to_string(),
            then: None,
        })
    );

    let grant = |decision: DecisionId, text: Option<&str>| DecisionResolveParams {
        run_id: run.id.clone(),
        decision_id: decision,
        option: OptionId::parse("grant").unwrap(),
        text: text.map(str::to_string),
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: None,
        expected_revision: None,
    };
    let refused = engine
        .resolve_decision(&grant(first.clone(), Some("lots")), actor.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("grant_amount"));
    assert_eq!(
        refused.problem,
        "`lots` is not a size; give a size such as 512MiB"
    );
    assert_eq!(
        would("lots"),
        Some(WrittenAmount::Refused {
            reason: refused.problem
        })
    );
    assert_eq!(
        engine.get_run(&run.id).unwrap().revision,
        run.revision,
        "a refused amount leaves the decision open"
    );

    let retried = engine
        .resolve_decision(&grant(first, Some("1GiB")), actor.clone())
        .await
        .unwrap();
    assert_eq!(retried.status, RunStatus::Waiting, "{retried:?}");
    let second = retried
        .decisions
        .iter()
        .find(|d| d.open)
        .unwrap()
        .id
        .clone();
    engine
        .resolve_decision(&grant(second, None), actor.clone())
        .await
        .unwrap();
    let grants: Vec<(CapKind, u64, Option<String>)> = engine
        .events_for_run(&run.id)
        .unwrap()
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::GrantRecorded { cap, amount, node } => {
                Some((*cap, *amount, node.as_ref().map(ToString::to_string)))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        grants,
        [
            (CapKind::Memory, GIB, Some("draft".into())),
            (CapKind::Memory, 512 << 20, Some("draft".into())),
        ]
    );
}

/// What `measure` reports makes the answer of `mode` stop fitting once the tree changed, so its
/// gate opens again and asks.
const OPENS_ITS_GATE_AGAIN: &str = r#"
version: 1
description: Shared to exclusive lease upgrade plus fits reopen after tree changes
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  mode:
    kind: gate
    options:
      - { id: small, label: Small change, fits: 'coalesce(nodes.measure.size?, "small") == "small"' }
      - { id: full, label: Full change }
  inspect:
    kind: command
    after: [mode]
    script: "ls > /dev/null"
  mutate:
    kind: command
    after: [inspect]
    permissions: edit
    scope: tree
    script: "echo changed > changed.txt"
  measure:
    kind: agent
    after: [mutate]
    prompt: Report size
    outputs:
      size: text
  extra:
    kind: command
    when: 'gates.mode == "full"'
    after: [measure]
    script: "true"
"#;

/// Waits for an answer and does nothing after it.
const WAITS_AT_A_GATE: &str = r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  ask:
    kind: gate
    options:
      - { id: go, label: Go }
"#;

/// Room to grant tokens, and for every run a test starts.
const LIMITED: &str = "version: 1
limits: { tokens_per_run: 100000, parallel_runs: 100 }
runners:
  builder: { provider: claude, model: sonnet }
";

/// An engine over a fresh repository whose `.yunta/config.yaml` holds `config` and whose project
/// workflows are `workflows`, by name and source.
fn engine_with(tmp: &TempDir, config: &str, workflows: &[(&str, &str)]) -> Engine {
    engine_at(tmp, config, workflows, fixed_clock())
}

/// An engine like [`engine_with`]'s on which `meanwhile` is done each time somebody asks it the
/// time. A write asks the time once it looked at its run, so this comes between the two.
fn engine_interrupted_by(
    tmp: &TempDir,
    config: &str,
    workflows: &[(&str, &str)],
    meanwhile: impl Fn(&Engine) + Send + Sync + 'static,
) -> Arc<Engine> {
    let found = Arc::new(OnceLock::<Weak<Engine>>::new());
    let of_the_clock = Arc::clone(&found);
    let at_it = AtomicBool::new(false);
    let clock = move || {
        let engine = of_the_clock.get().and_then(Weak::upgrade);
        if let Some(engine) = engine {
            if !at_it.swap(true, Ordering::SeqCst) {
                meanwhile(&engine);
                at_it.store(false, Ordering::SeqCst);
            }
        }
        Timestamp::from_millis(1_750_000_000_000)
    };
    let engine = Arc::new(engine_at(tmp, config, workflows, Arc::new(clock)));
    found.set(Arc::downgrade(&engine)).unwrap();
    engine
}

fn engine_at(tmp: &TempDir, config: &str, workflows: &[(&str, &str)], clock: Clock) -> Engine {
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::write(repo.join("lib.rs"), "pub fn x() {}\n").unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), config).unwrap();
    init_git_repo(&repo, tmp.path());
    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        clock,
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    for (name, source) in workflows {
        engine
            .workflows()
            .save(
                name,
                &WorkflowPlace::Project,
                source,
                &ExpectedRevision::Absent,
            )
            .unwrap();
    }
    engine
}

/// The answer `option` to `decision` of `run`, with `text` when given.
fn answer(
    run: &yunta_domain::id::RunId,
    decision: &DecisionId,
    option: &str,
    text: Option<&str>,
) -> DecisionResolveParams {
    DecisionResolveParams {
        run_id: run.clone(),
        decision_id: decision.clone(),
        option: OptionId::parse(option).unwrap(),
        text: text.map(str::to_string),
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: None,
        expected_revision: None,
    }
}

/// What a cap decision says that `text` would do as the amount of its grant, before anybody
/// answers. The option keeps the name of the grant it proposes.
fn what_an_amount_would_do(
    engine: &Engine,
    run: &yunta_domain::id::RunId,
    decision: &DecisionId,
    text: &str,
) -> Option<WrittenAmount> {
    let draft = AnswerDraft {
        text: Some(text.to_string()),
        ..AnswerDraft::default()
    };
    let read = |draft: &AnswerDraft| {
        let view = engine.get_decision_for_reader(run, decision, draft, false, Prices::Shown);
        grant_entry(view.unwrap())
    };
    let entry = read(&draft);
    assert_eq!(entry.label, read(&AnswerDraft::default()).label);
    entry.grant.unwrap().written
}

/// The `grant` entry of a decision's menu.
fn grant_entry(
    view: yunta_protocol::views::DecisionView,
) -> yunta_protocol::views::DecisionMenuEntry {
    view.menu
        .into_iter()
        .find(|e| e.option.as_str() == "grant")
        .expect("the cap decision lists grant")
}

/// A called workflow whose one node is `node_yaml`, and a workflow `outer` that calls it.
fn called_workflows(node_yaml: &str) -> [(&'static str, String); 2] {
    [
        (
            "child",
            format!("version: 1\ndefaults:\n  runner: w\n  on_failure: {{ \"*\": ask }}\nnodes:\n{node_yaml}"),
        ),
        (
            "outer",
            "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  sub:\n    kind: call\n    workflow: child\n"
                .to_string(),
        ),
    ]
}

/// The visits limit is the run's, so a node inside a called workflow that meets it asks for more
/// visits of the run: once the grant is recorded the node runs, and the decision does not open
/// again.
///
/// Reached by: `crates/domain/src/scheduler.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_grant_from_a_cap_decision_inside_a_called_workflow_lets_its_node_run() {
    use yunta_domain::event::{CapKind, DecisionKind};
    let tmp = TempDir::new().unwrap();
    let workflows = called_workflows("  x:\n    kind: command\n    script: \"true\"\n");
    let engine = engine_with(
        &tmp,
        "version: 1\nlimits:\n  visits: 1\nrunners:\n  w: { provider: claude, model: sonnet }\n",
        &workflows
            .each_ref()
            .map(|(name, source)| (*name, source.as_str())),
    );
    let actor = Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "outer".into(),
                ..Default::default()
            },
            actor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
    let decision = run.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let view = engine.get_decision(&run.id, &decision).unwrap();
    assert_eq!(
        (view.kind, view.node.as_str()),
        (DecisionKind::Cap, "sub/x")
    );
    let proposal = grant_entry(view).grant.unwrap();
    assert_eq!(
        (proposal.cap, proposal.node.as_ref().map(NodePath::as_str)),
        (CapKind::Visits, None)
    );

    let done = engine
        .resolve_decision(&answer(&run.id, &decision, "grant", None), actor)
        .await
        .unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{done:?}");
    let events = engine.events_for_run(&run.id).unwrap();
    let cap_decisions = events
        .iter()
        .filter(|e| {
            matches!(
                &e.body,
                EventBody::DecisionOpened {
                    decision_kind: DecisionKind::Cap,
                    ..
                }
            )
        })
        .count();
    assert_eq!(cap_decisions, 1, "{events:#?}");
    assert!(events.iter().any(
        |e| matches!(&e.body, EventBody::NodeFinished { node, .. } if node.as_str() == "sub/x")
    ));
}

/// A session-token grant to a node inside a called workflow raises that node's ceiling both
/// where the run admits its session and where the session enforces it, so the retry finishes.
///
/// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn a_session_token_grant_raises_the_ceiling_of_a_node_inside_a_call() {
    use yunta_domain::event::{CapKind, Failure};
    let tmp = TempDir::new().unwrap();
    let workflows = called_workflows(
        "  sort:\n    kind: agent\n    permissions: read\n    prompt: \"Sort\"\n    criteria:\n      - expect: 'open(\"major\") == 0'\n        proves: no major findings\n",
    );
    let engine = engine_with(
        &tmp,
        "version: 1\nlimits:\n  tokens_per_run: 10000\n  tokens_per_session: 500\nrunners:\n  w: { provider: claude, model: sonnet }\n",
        &workflows.each_ref().map(|(name, source)| (*name, source.as_str())),
    );
    // Every session spends 800 tokens.
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::CountsFirst {
            input: 700,
            output: 100,
        },
        TestProviderTrace::new(),
    ));
    let actor = Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "outer".into(),
                ..Default::default()
            },
            actor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
    let decision = run.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let done = engine
        .resolve_decision(&answer(&run.id, &decision, "grant", None), actor)
        .await
        .unwrap();
    assert_eq!(done.status, RunStatus::Finished, "{done:?}");
    let events = engine.events_for_run(&run.id).unwrap();
    let stops: Vec<(&str, u64)> = events
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::NodeFailed {
                node,
                failure:
                    Failure::Cap(LimitStop {
                        cap: CapKind::SessionTokens,
                        allowed,
                        ..
                    }),
                ..
            } => Some((node.as_str(), *allowed)),
            _ => None,
        })
        .collect();
    assert_eq!(stops, [("sub/sort", 500)], "{events:#?}");
    assert!(events.iter().any(|e| matches!(
        &e.body,
        EventBody::GrantRecorded { cap: CapKind::SessionTokens, amount: 310, node: Some(node) }
            if node.as_str() == "sub/sort"
    )));
}

/// The grant a `tokens` cap decision proposes is one the engine accepts: a quarter of the run's
/// cap with no organization ceiling, the room the ceiling leaves when that is less, and none
/// once the run is at the ceiling, where `grant` is withheld. A grant with no amount applies what
/// the decision showed.
///
/// Reached by: `crates/domain/src/policy.rs`, `crates/domain/src/fold.rs`, `crates/domain/src/grant.rs`
#[tokio::test]
async fn a_tokens_grant_proposes_only_what_the_organization_ceiling_leaves() {
    use yunta_domain::event::CapKind;
    let tmp = TempDir::new().unwrap();
    let engine = engine_with(
        &tmp,
        "version: 1\nlimits:\n  tokens_per_run: 80000\n  tokens_per_session: 1000000\nrunners:\n  w: { provider: claude, model: sonnet }\n",
        &[(
            "cap-test",
            "version: 1\ndefaults:\n  runner: w\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: agent\n    permissions: read\n    prompt: \"Exceed run cap\"\n    criteria:\n      - expect: 'open(\"major\") == 0'\n        proves: no major findings\n",
        )],
    );
    // Every session spends 82,000 tokens.
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::CountsFirst {
            input: 80_000,
            output: 2_000,
        },
        TestProviderTrace::new(),
    ));
    let actor = Actor::person("alice", Surface::Cli);
    let start = || async {
        let run = engine
            .start_run(
                &RunRequest {
                    workflow: "cap-test".into(),
                    ..Default::default()
                },
                actor.clone(),
            )
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
        let decision = run.decisions.iter().find(|d| d.open).unwrap().id.clone();
        (run.id, decision)
    };
    let offer = |entry: &yunta_protocol::views::DecisionMenuEntry| {
        (
            entry.offered,
            entry.label.clone(),
            entry.grant.as_ref().map(|g| (g.cap, g.amount.clone())),
        )
    };

    let (unbounded, decision) = start().await;
    let entry = grant_entry(engine.get_decision(&unbounded, &decision).unwrap());
    assert_eq!(
        offer(&entry),
        (
            true,
            "Grant the run 20K more tokens".to_string(),
            Some((CapKind::Tokens, "20K".to_string()))
        )
    );

    engine.set_active_policy(Some(yunta_domain::policy::OrgPolicy {
        per_run: SpendLimit::only(Measure::Tokens, 90_000),
        ..yunta_domain::policy::OrgPolicy::default()
    }));
    let (bounded, decision) = start().await;
    let entry = grant_entry(engine.get_decision(&bounded, &decision).unwrap());
    assert_eq!(
        offer(&entry),
        (
            true,
            "Grant the run 10K more tokens".to_string(),
            Some((CapKind::Tokens, "10K".to_string()))
        )
    );
    let would = |text| what_an_amount_would_do(&engine, &bounded, &decision, text);
    let Some(WrittenAmount::Grants { label, line, then }) = would("2,500") else {
        panic!("2,500 tokens can be granted");
    };
    assert_eq!(label, "Grant the run 2.5K more tokens");
    assert_eq!(line, "New limit 82.5K, 500 left");
    let then = then.expect("a meter of the run");
    assert_eq!((then.limit.tokens, then.percent), (Some(82_500), Some(99)));
    let over = answer(&bounded, &decision, "grant", Some("10,001"));
    let refused = engine.resolve_decision(&over, actor.clone()).await;
    assert_eq!(
        would("10,001"),
        Some(WrittenAmount::Refused {
            reason: refused.unwrap_err().problem
        })
    );
    let after = engine
        .resolve_decision(&answer(&bounded, &decision, "grant", None), actor.clone())
        .await
        .unwrap();
    let grants: Vec<(CapKind, u64)> = engine
        .events_for_run(&bounded)
        .unwrap()
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::GrantRecorded { cap, amount, .. } => Some((*cap, *amount)),
            _ => None,
        })
        .collect();
    assert_eq!(grants, [(CapKind::Tokens, 10_000)]);

    let at_ceiling = after.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let entry = grant_entry(engine.get_decision(&bounded, &at_ceiling).unwrap());
    assert!(!entry.offered);
    assert_eq!(
        entry.not_offered_reason.as_deref(),
        Some("your organization lets a run use 90K, and this run may use that much already")
    );
    let refused = engine
        .resolve_decision(&answer(&bounded, &at_ceiling, "grant", None), actor)
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("option_not_offered"));
}

/// A run whose account refused every runner, at a failure decision that lists `rebind`.
async fn account_refused_run(tmp: &TempDir) -> (Engine, yunta_domain::id::RunId, DecisionId) {
    let engine = engine_with(
        tmp,
        "version: 1\nrunners:\n  primary:\n    provider: claude\n    model: sonnet\n",
        &[(
            "handover",
            "version: 1\ndefaults:\n  runner: primary\n  on_failure: { \"*\": ask }\nnodes:\n  draft:\n    kind: agent\n    prompt: Draft analysis.\n    outputs:\n      summary: text\n",
        )],
    );
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AlwaysQuotaExhausted,
        TestProviderTrace::new(),
    ));
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "handover".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
    let decision = run.decisions.iter().find(|d| d.open).unwrap().id.clone();
    (engine, run.id, decision)
}

/// The `rebind` entry of a decision as `remote` reads it: whether it is offered and why not.
fn rebind_entry(
    engine: &Engine,
    run: &yunta_domain::id::RunId,
    decision: &DecisionId,
    remote: bool,
) -> (bool, Option<String>) {
    let view = engine
        .get_decision_for_reader(
            run,
            decision,
            &AnswerDraft::default(),
            remote,
            Prices::Shown,
        )
        .unwrap();
    let entry = view
        .menu
        .into_iter()
        .find(|e| e.option.as_str() == "rebind")
        .expect("the failure decision lists rebind");
    (entry.offered, entry.not_offered_reason)
}

/// Why `rebind` is withheld reads as its reader may read it: a remote reader of a run started on
/// this machine reads the project's file as the project names it and no path of the daemon's
/// machine, and a local reader reads the file's path.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn why_rebind_is_withheld_names_no_daemon_path_to_a_remote_reader() {
    let tmp = TempDir::new().unwrap();
    let (engine, run, decision) = account_refused_run(&tmp).await;
    std::fs::write(
        tmp.path().join("repo/.yunta/config.yaml"),
        "version: 1\nrunners: [\n",
    )
    .unwrap();
    let daemon_dir = tmp
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let (offered, remote) = rebind_entry(&engine, &run, &decision, true);
    let remote = remote.expect("the remote reader reads why rebind is withheld");
    assert!(!offered);
    assert!(
        remote.contains(".yunta/config.yaml") && !remote.contains(&daemon_dir),
        "{remote}"
    );

    let (offered, local) = rebind_entry(&engine, &run, &decision, false);
    let local = local.expect("the local reader reads why rebind is withheld");
    assert!(!offered);
    assert!(local.contains(&daemon_dir), "{local}");
}

/// `rebind` to a definition whose provider does not resolve under the run's host configuration is
/// withheld with the reason, refused when resolved, and records nothing.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn rebind_to_a_provider_that_does_not_resolve_is_withheld_and_refused() {
    let tmp = TempDir::new().unwrap();
    let (engine, run, decision) = account_refused_run(&tmp).await;
    std::fs::write(
        tmp.path().join("repo/.yunta/config.yaml"),
        "version: 1\nrunners:\n  primary:\n    provider: ghost\n    model: sonnet\n",
    )
    .unwrap();

    let (offered, reason) = rebind_entry(&engine, &run, &decision, false);
    let reason = reason.expect("the view says why rebind is withheld");
    assert!(!offered);
    assert!(reason.contains("`ghost`"), "{reason}");

    let recorded = engine.events_for_run(&run).unwrap().len();
    let refused = engine
        .resolve_decision(
            &answer(&run, &decision, "rebind", None),
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap_err();
    assert!(refused.problem.contains("`ghost`"), "{refused:?}");
    assert_eq!(engine.events_for_run(&run).unwrap().len(), recorded);
    assert!(engine.get_decision(&run, &decision).unwrap().open);
}

/// `rebind` to a definition that asks a CLI for a level it lacks is withheld with the reason, as a
/// start with that configuration is refused. The profile that says which CLI it is can be of
/// another layer than the runner, so only the merged configuration tells.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn rebind_to_a_level_its_cli_lacks_is_withheld() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    std::fs::write(
        tmp.path().join("person/config.yaml"),
        "version: 1\nproviders:\n  corp-agy: { cli: antigravity }\n",
    )
    .unwrap();
    let (engine, run, decision) = account_refused_run(&tmp).await;
    for definition in [
        "{ provider: corp-agy, effort: max }",
        "{ provider: claude, model: opus, fallback: [corp-agy/gemini-4-neon:max] }",
    ] {
        std::fs::write(
            tmp.path().join("repo/.yunta/config.yaml"),
            format!("version: 1\nrunners:\n  primary: {definition}\n"),
        )
        .unwrap();
        let (offered, reason) = rebind_entry(&engine, &run, &decision, false);
        let reason = reason.unwrap_or_default();
        assert!(!offered, "{definition}");
        assert!(reason.contains("unsupported effort `max`"), "{reason}");
    }
}

/// An answer is checked against the run as that answer leaves it. A waiting run whose runner's
/// model the organization's policy forbids once it waits is repaired by `rebind` to an allowed
/// model: `retry`, which keeps the forbidden model, is refused and records nothing, and `rebind`
/// is accepted, records one `runner_rebound`, and the run goes on to finish on the new model.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn rebind_to_a_model_the_policy_allows_repairs_a_run_whose_model_it_forbids() {
    let tmp = TempDir::new().unwrap();
    let (engine, run, decision) = account_refused_run(&tmp).await;
    engine.set_active_policy(Some(yunta_domain::policy::OrgPolicy {
        models_allow: vec!["claude-opus-5-6".into()],
        ..yunta_domain::policy::OrgPolicy::default()
    }));
    std::fs::write(
        tmp.path().join("repo/.yunta/config.yaml"),
        "version: 1\nrunners:\n  primary:\n    provider: claude\n    model: claude-opus-5-6\n",
    )
    .unwrap();
    let (offered, reason) = rebind_entry(&engine, &run, &decision, false);
    assert!(offered, "{reason:?}");

    let actor = Actor::person("alice", Surface::Cli);
    let recorded = engine.events_for_run(&run).unwrap().len();
    let refused = engine
        .resolve_decision(&answer(&run, &decision, "retry", None), actor.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("policy_model_denied"));
    assert!(refused.problem.contains("`sonnet`"), "{refused:?}");
    assert_eq!(engine.events_for_run(&run).unwrap().len(), recorded);
    assert!(engine.get_decision(&run, &decision).unwrap().open);

    let trace = TestProviderTrace::new();
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AutoFulfill,
        Arc::clone(&trace),
    ));
    let view = engine
        .resolve_decision(&answer(&run, &decision, "rebind", None), actor)
        .await
        .unwrap();
    let events = engine.events_for_run(&run).unwrap();
    let rebound: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::RunnerRebound { config, .. } => {
                Some((config.provider.as_str(), config.model.as_deref()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(rebound, [("claude", Some("claude-opus-5-6"))]);
    assert_eq!(view.status, RunStatus::Finished, "{view:?}");
    assert_eq!(
        trace.opened_providers.lock().unwrap().as_slice(),
        &["claude".to_string()]
    );
}

/// A grant raises a limit and never sets one: `run.grant` refuses a grant of a cap the run does
/// not limit, whether its configuration says so with zero, as an unlimited token budget does, or
/// by leaving the limit unset, as an unset session memory or a node with no timeout does, and
/// records nothing.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/grant.rs`
#[tokio::test]
async fn a_grant_of_a_cap_the_run_does_not_limit_is_refused() {
    use yunta_domain::event::CapKind;
    use yunta_protocol::methods::RunGrantParams;
    let tmp = TempDir::new().unwrap();
    // A project layer cannot lift the built-in token budget; the person's own layer can.
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    std::fs::write(tmp.path().join("person/config.yaml"), "version: 1\n").unwrap();
    let engine = engine_with(
        &tmp,
        "version: 1\nrunners:\n  w: { provider: claude, model: sonnet }\n",
        &[(
            "gated",
            "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  ask:\n    kind: gate\n    options:\n      - id: go\n        label: Go\n  step:\n    kind: command\n    after: [ask]\n    script: \"true\"\n",
        )],
    );
    let actor = Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "gated".into(),
                ..Default::default()
            },
            actor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
    for (cap, amount, node, words) in [
        (
            CapKind::Tokens,
            "5000",
            None,
            "The run has no limit of tokens, so there is nothing to raise",
        ),
        (
            CapKind::Memory,
            "512MiB",
            Some("step"),
            "step has no limit of memory, so there is nothing to raise",
        ),
        (
            CapKind::WallTime,
            "10m",
            Some("step"),
            "step has no limit of wall time, so there is nothing to raise",
        ),
    ] {
        let refused = engine
            .grant_run(
                &RunGrantParams {
                    run_id: run.id.clone(),
                    cap,
                    amount: amount.into(),
                    node: node.map(|n| NodePath::parse(n).unwrap()),
                },
                actor.clone(),
                Prices::Shown,
            )
            .unwrap_err();
        assert_eq!(refused.rule.as_deref(), Some("grant_no_limit"), "{cap}");
        assert!(
            refused.problem.contains(words),
            "{cap}: {}",
            refused.problem
        );
    }
    assert!(!engine
        .events_for_run(&run.id)
        .unwrap()
        .iter()
        .any(|e| matches!(e.body, EventBody::GrantRecorded { .. })));
}

/// What `ask` answers each of eight people who ask at the same time.
fn answers_at_once<T: Send>(ask: impl Fn() -> T + Sync) -> Vec<T> {
    const PEOPLE: usize = 8;
    let all_there = std::sync::Barrier::new(PEOPLE);
    let asks = || {
        all_there.wait();
        ask()
    };
    std::thread::scope(|scope| {
        let asked: Vec<_> = (0..PEOPLE).map(|_| scope.spawn(asks)).collect();
        asked.into_iter().map(|one| one.join().unwrap()).collect()
    })
}

/// How many events of `run` are what `counts` looks for.
fn how_many(
    engine: &Engine,
    run: &yunta_domain::id::RunId,
    counts: impl Fn(&EventBody) -> bool,
) -> usize {
    let events = engine.events_for_run(run).unwrap();
    events.iter().filter(|event| counts(&event.body)).count()
}

fn is_a_grant(body: &EventBody) -> bool {
    matches!(body, EventBody::GrantRecorded { .. })
}

/// A grant of 500 more tokens to `run`.
fn more_tokens(run: &yunta_domain::id::RunId) -> yunta_protocol::methods::RunGrantParams {
    yunta_protocol::methods::RunGrantParams {
        run_id: run.clone(),
        cap: yunta_domain::event::CapKind::Tokens,
        amount: "500".into(),
        node: None,
    }
}

/// Each token grant is checked against the run the grants before it left, also when they arrive
/// together: with room for one more under the organization's ceiling, one is recorded and the
/// others are refused.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/backend.rs`
#[tokio::test]
async fn grants_that_arrive_together_stay_under_the_ceiling() {
    const ROUNDS: usize = 20;
    let tmp = TempDir::new().unwrap();
    let engine = engine_with(&tmp, LIMITED, &[("gated", WAITS_AT_A_GATE)]);
    let actor = Actor::person("alice", Surface::Cli);
    let gated = RunRequest {
        workflow: "gated".into(),
        ..Default::default()
    };
    let run = engine.start_run(&gated, actor.clone()).await.unwrap().id;
    let grant = more_tokens(&run);
    for round in 1..=ROUNDS {
        let granted = 500 * u64::try_from(round).unwrap();
        engine.set_active_policy(Some(yunta_domain::policy::OrgPolicy {
            per_run: SpendLimit::only(Measure::Tokens, 100_000 + granted),
            ..yunta_domain::policy::OrgPolicy::default()
        }));
        let answers = answers_at_once(|| {
            engine
                .grant_run(&grant, actor.clone(), Prices::Shown)
                .map(drop)
        });
        let refused: Vec<_> = answers.iter().filter_map(|a| a.as_ref().err()).collect();
        assert_eq!(refused.len(), answers.len() - 1, "{round}: {answers:?}");
        for refusal in refused {
            let rule = refusal.rule.as_deref();
            assert_eq!(rule, Some("policy_max_tokens_per_run"), "{refusal:?}");
        }
        assert_eq!(how_many(&engine, &run, is_a_grant), round);
    }
}

/// A resume counts once, however many people send it at the same time: the first sets the run
/// going and the others find it going on. A plain one, or one with another runner or model, is
/// answered all the same. One that would raise the tokens once more is refused.
///
/// The run waits on a step that failed, so there is a step for the runner to take.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/backend.rs`
#[tokio::test]
async fn resumes_that_arrive_together_count_once() {
    const ROUNDS: usize = 20;
    let tmp = TempDir::new().unwrap();
    let works = r#"
version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    prompt: Work.
    outputs: { summary: text }
"#;
    let engine = engine_with(&tmp, LIMITED, &[("works", works)]);
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AlwaysQuotaExhausted,
        TestProviderTrace::new(),
    ));
    let actor = Actor::person("alice", Surface::Cli);
    let works = RunRequest {
        workflow: "works".into(),
        ..Default::default()
    };
    let builder = RunnerName::parse("builder").unwrap();
    let opus = ModelPick {
        runner: Some(builder.clone()),
        provider: Some(ProviderId::parse("claude").unwrap()),
        model: "claude-opus-5-6".into(),
        ..ModelPick::default()
    };
    let more = GrantAmount {
        cap: Measure::Tokens,
        amount: "500".into(),
    };
    for (grant, runner_override, model) in [
        (None, None, None),
        (Some(more), None, None),
        (None, Some(builder), None),
        (None, None, Some(opus)),
    ] {
        let run = engine.start_run(&works, actor.clone()).await.unwrap().id;
        let resume = RunResumeParams {
            run_id: run.clone(),
            runner_override,
            grant,
            model,
        };
        for round in 1..=ROUNDS {
            engine.stop_run(&run, actor.clone()).await.unwrap();
            let answers = answers_at_once(|| engine.commit_resume(&resume, actor.clone()));
            let refused: Vec<_> = answers.iter().filter_map(|a| a.as_ref().err()).collect();
            let turned_down = resume.grant.as_ref().map_or(0, |_| answers.len() - 1);
            assert_eq!(refused.len(), turned_down, "{round}: {answers:?}");
            for refusal in refused {
                let rule = refusal.rule.as_deref();
                assert_eq!(rule, Some("run_not_stopped"), "{refusal:?}");
            }
            let resumed = |body: &EventBody| matches!(body, EventBody::RunResumed { .. });
            assert_eq!(how_many(&engine, &run, resumed), round, "{resume:?}");
            let grants = resume.grant.as_ref().map_or(0, |_| round);
            assert_eq!(how_many(&engine, &run, is_a_grant), grants);
            let picked = |body: &EventBody| matches!(body, EventBody::ModelPicked { .. });
            let picks = resume.model.as_ref().map_or(0, |_| round);
            assert_eq!(how_many(&engine, &run, picked), picks);
        }
    }
}

/// What is written on a run that others write on at the same time looks at it again each time,
/// and gives up on one that never stands still instead of keeping its caller for ever.
#[tokio::test]
async fn a_write_looks_again_at_a_run_that_moved_and_gives_up_on_one_that_never_stands_still() {
    let tmp = TempDir::new().unwrap();
    let others = Arc::new(AtomicUsize::new(0));
    let run = Arc::new(OnceLock::<yunta_domain::id::RunId>::new());
    let actor = Actor::person("alice", Surface::Cli);
    let (still, on, ben) = (Arc::clone(&others), Arc::clone(&run), actor.clone());
    let engine = engine_interrupted_by(
        &tmp,
        LIMITED,
        &[("gated", WAITS_AT_A_GATE)],
        move |engine| {
            let one_less = |left: usize| left.checked_sub(1);
            if let Some(run) = on.get() {
                let more = still.try_update(Ordering::SeqCst, Ordering::SeqCst, one_less);
                if more.is_ok() {
                    engine
                        .grant_run(&more_tokens(run), ben.clone(), Prices::Shown)
                        .unwrap();
                }
            }
        },
    );
    let gated = RunRequest {
        workflow: "gated".into(),
        ..Default::default()
    };
    let started = engine.start_run(&gated, actor.clone()).await.unwrap();
    let grant = more_tokens(run.get_or_init(|| started.id));

    others.store(10, Ordering::SeqCst);
    engine
        .grant_run(&grant, actor.clone(), Prices::Shown)
        .unwrap();
    assert_eq!(others.load(Ordering::SeqCst), 0);
    assert_eq!(how_many(&engine, &grant.run_id, is_a_grant), 11);

    others.store(1_000, Ordering::SeqCst);
    let refused = engine.grant_run(&grant, actor, Prices::Shown).unwrap_err();
    assert_eq!(refused.code, yunta_protocol::error::ErrorCode::Conflict);
    assert_eq!(refused.rule.as_deref(), Some("concurrent_run_event"));
}

/// A grant written at the instant a gate opens again leaves the run with who drives it, so the
/// gate asks all the same.
#[tokio::test]
async fn a_gate_that_opens_again_asks_though_somebody_grants_more_at_that_instant() {
    let tmp = TempDir::new().unwrap();
    let grants = Arc::new(AtomicUsize::new(0));
    let run = Arc::new(OnceLock::<yunta_domain::id::RunId>::new());
    let actor = Actor::person("alice", Surface::Cli);
    let (granted, on, ben) = (Arc::clone(&grants), Arc::clone(&run), actor.clone());
    let engine = engine_interrupted_by(
        &tmp,
        LIMITED,
        &[("measured", OPENS_ITS_GATE_AGAIN)],
        move |engine| {
            let Some(run) = on.get() else { return };
            let measured = |body: &EventBody| matches!(body, EventBody::NodeFinished { node, .. } if node.as_str() == "measure");
            let about_to_ask = how_many(engine, run, measured) > 0
                && !engine
                    .get_run(run)
                    .unwrap()
                    .decisions
                    .iter()
                    .any(|d| d.open);
            if about_to_ask && granted.load(Ordering::SeqCst) < 8 {
                granted.fetch_add(1, Ordering::SeqCst);
                engine
                    .grant_run(&more_tokens(run), ben.clone(), Prices::Shown)
                    .unwrap();
            }
        },
    );
    engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
    let mode = GateId::parse("mode").unwrap();
    let measured = RunRequest {
        workflow: "measured".into(),
        gates: BTreeMap::from([(mode, OptionId::parse("small").unwrap())]),
        ..Default::default()
    };
    engine.set_run_event_sink(Arc::new(move |started| {
        run.get_or_init(|| started.clone());
    }));
    let measured = engine.start_run(&measured, actor).await.unwrap();

    assert_eq!(grants.load(Ordering::SeqCst), 8, "{measured:?}");
    let asks = measured.decisions.iter().find(|d| d.open);
    let kind = asks.map(|decision| decision.kind);
    assert_eq!(kind, Some(yunta_domain::event::DecisionKind::Reopen));
}

#[tokio::test]
async fn premature_clean_exit_and_max_tokens_never_silently_pass_review_and_yaml_config_loads() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(repo.join("lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();

    // Person + project YAML layers loaded through `Engine::open` -> `resolve_layers`.
    std::fs::write(
        person.join("config.yaml"),
        r#"version: 1
defaults:
  loads: person
env:
  pass: [CARGO_HOME]
forge:
  remote: upstream
  repo: acme/demo
  token: { env: GH_TOKEN }
permissions:
  scope_requests:
    mode: rules
    allow: ["src/**"]
    max_files: 2
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        r#"version: 1
runners:
  rev: { provider: claude, model: claude-sonnet-4-6 }
permissions:
  scope_requests:
    allow: ["src/lib.rs", "outside/**"]
    max_files: 10
"#,
    )
    .unwrap();
    init_git_repo(&repo, tmp.path());

    let engine = Engine::open(
        repo.clone(),
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine
        .workflows()
        .save(
            "review-guard",
            &WorkflowPlace::Project,
            r#"version: 1
defaults:
  runner: rev
  on_failure: { "*": ask }
nodes:
  review:
    kind: agent
    permissions: read
    attempts: 1
    prompt: "Review diff"
    criteria:
      - expect: 'open("major") == 0'
        proves: no major findings
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    // Sub-case A: Premature `Ended(Clean)` without `TurnEnded` must fail the review node.
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::PrematureCleanExit,
        TestProviderTrace::new(),
    ));
    let run_eof = engine
        .start_run(
            &RunRequest {
                workflow: "review-guard".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_eof = engine.events_for_run(&run_eof.id).unwrap();
    assert_eq!(
        run_eof.status,
        RunStatus::Waiting,
        "premature clean exit without TurnEnded must not silently finish review: {evs_eof:#?}"
    );
    assert!(
        !evs_eof
            .iter()
            .any(|e| matches!(&e.body, EventBody::NodeFinished { .. })),
        "premature clean exit must never emit NodeFinished: {evs_eof:#?}"
    );
    assert!(
        evs_eof.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Session { .. },
                ..
            }
        )),
        "premature clean exit must emit NodeFailed(Failure::Session): {evs_eof:#?}"
    );

    // Also verify `RunCreated.config` preserved YAML-layered forge/loads/scope_requests!
    let created_cfg = evs_eof
        .iter()
        .find_map(|e| match &e.body {
            EventBody::RunCreated { config, .. } => Some(config),
            _ => None,
        })
        .expect("RunCreated present");
    assert_eq!(created_cfg.forge.remote, "upstream");
    assert_eq!(created_cfg.forge.repo.as_deref(), Some("acme/demo"));
    assert!(created_cfg.forge.token.is_some());
    assert_eq!(
        created_cfg.default_loads,
        yunta_domain::config::LoadsPolicy::Person
    );
    assert_eq!(
        created_cfg.permissions.scope_requests_mode,
        ScopeRequestMode::Rules
    );
    assert_eq!(
        created_cfg.permissions.scope_requests_allow,
        vec!["src/lib.rs"]
    );
    assert_eq!(created_cfg.permissions.scope_requests_max_files, 2);

    // Sub-case B: `TurnEnded { stop_reason: MaxTokens }` with `attempts: 1` must fail cleanly
    // instead of silently passing closing judgment on a truncated review.
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::MaxTokensTruncated,
        TestProviderTrace::new(),
    ));
    let run_trunc = engine
        .start_run(
            &RunRequest {
                workflow: "review-guard".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs_trunc = engine.events_for_run(&run_trunc.id).unwrap();
    assert_eq!(
        run_trunc.status,
        RunStatus::Waiting,
        "truncated MaxTokens review must not silently pass: {evs_trunc:#?}"
    );
    assert!(
        !evs_trunc
            .iter()
            .any(|e| matches!(&e.body, EventBody::NodeFinished { .. })),
        "truncated MaxTokens review must never emit NodeFinished: {evs_trunc:#?}"
    );
    assert!(
        evs_trunc.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Session {
                    cause: yunta_domain::event::SessionFailureCause::TurnTruncated,
                },
                ..
            }
        )),
        "truncated MaxTokens review must emit NodeFailed(TurnTruncated): {evs_trunc:#?}"
    );
}

/// Reached by: `crates/domain/src/scheduler.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn preflight_and_start_reject_invalid_defaults_and_supplied_inputs() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let project = repo.join(".yunta");
    std::fs::create_dir_all(project.join("workflows")).unwrap();
    std::fs::write(project.join("config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        project.join("workflows/test.yaml"),
        r#"version: 1
inputs:
  enabled: {type: bool, default: true}
  mode: {type: enum, values: [hold, publish], default: holdd}
nodes:
  approval:
    kind: gate
    when: 'inputs.enabled && inputs.mode != "hold"'
    options: [{id: approve, label: Approve}]
"#,
    )
    .unwrap();
    init_git_repo(&repo, tmp.path());
    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    for (inputs, field) in [
        (BTreeMap::new(), "mode"),
        (BTreeMap::from([("mode".into(), "invalid".into())]), "mode"),
        (
            BTreeMap::from([
                ("mode".into(), "publish".into()),
                ("enabled".into(), "invalid".into()),
            ]),
            "enabled",
        ),
    ] {
        let request = RunRequest {
            workflow: "test".into(),
            inputs,
            ..Default::default()
        };
        assert!(!engine.preflight(&request).unwrap().ok());
        let err = engine
            .start_run(&request, Actor::person("alice", Surface::Cli))
            .await
            .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("invalid_input"));
        assert!(err.problem.contains(field), "{err:?}");
    }
}

/// A project in `tmp` that has every bundled pack installed and `run_settings` after the pack
/// fixture's configuration, its sessions answered by the protocol double.
fn engine_with_bundled_packs(tmp: &TempDir, run_settings: &str) -> Engine {
    use yunta_engine::packs::PackManager;

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        format!(
            "{}\nworkspace:\n  test_paths: [\"tests/**\"]\n{run_settings}",
            include_str!("../../domain/tests/fixtures/pack-config.yaml")
        ),
    )
    .unwrap();
    init_git_repo(&repo, &tmp.path().join("git-init"));

    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AutoFulfill,
        TestProviderTrace::new(),
    ));
    for slug in PackManager::bundled_pack_slugs() {
        engine
            .packs()
            .install_bundled_pack(slug, false, true, None)
            .unwrap_or_else(|e| panic!("failed to install bundled pack `{slug}`: {e:?}"));
    }
    engine
}

/// Reached by: `crates/domain/src/scheduler.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn readiness_preflight_passes_on_all_native_pack_workflows_and_returns_input_metadata() {
    use yunta_protocol::methods::PreflightMode;
    use yunta_protocol::views::WorkflowInputKind;

    let tmp = TempDir::new().unwrap();
    let engine = engine_with_bundled_packs(&tmp, "");

    let all_native = [
        "yunta/fix",
        "yunta/review",
        "yunta/fragua",
        "yunta/fragua-guided",
        "yunta/bugfix-repro",
        "yunta/test-coverage",
        "yunta/merge-repair",
    ];
    for wf in all_native {
        let report = engine
            .preflight_with_mode(
                &RunRequest {
                    workflow: wf.to_string(),
                    ..RunRequest::default()
                },
                PreflightMode::Readiness,
            )
            .unwrap_or_else(|e| panic!("readiness preflight failed for `{wf}`: {e:?}"));
        assert!(
            report.ok(),
            "readiness preflight must pass on `{wf}`: issues={:?}",
            report.issues
        );
        assert!(
            report.issues.is_empty(),
            "readiness preflight on `{wf}` must have no issues: {:?}",
            report.issues
        );
    }

    let fix_report = engine
        .preflight_with_mode(
            &RunRequest {
                workflow: "yunta/fix".into(),
                ..RunRequest::default()
            },
            PreflightMode::Readiness,
        )
        .unwrap();
    assert_eq!(fix_report.inputs.len(), 1);
    assert_eq!(fix_report.inputs[0].name, "request");
    assert_eq!(fix_report.inputs[0].kind, WorkflowInputKind::Text);
    assert!(fix_report.inputs[0].required);
    assert!(fix_report.inputs[0].is_request);
    assert_eq!(
        fix_report.inputs[0].description.as_deref(),
        Some("What needs to be fixed")
    );

    let guided_report = engine
        .preflight_with_mode(
            &RunRequest {
                workflow: "yunta/fragua-guided".into(),
                ..RunRequest::default()
            },
            PreflightMode::Readiness,
        )
        .unwrap();
    let guided_names: Vec<&str> = guided_report
        .inputs
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    assert_eq!(guided_names, vec!["request", "consult", "proof", "second"]);
    assert!(guided_report.inputs[0].required && guided_report.inputs[0].is_request);
    for bool_inp in &guided_report.inputs[1..] {
        assert_eq!(bool_inp.kind, WorkflowInputKind::Bool);
        assert!(!bool_inp.required);
        assert_eq!(bool_inp.default.as_deref(), Some("true"));
        assert!(!bool_inp.is_request);
    }

    let merge_report = engine
        .preflight_with_mode(
            &RunRequest {
                workflow: "yunta/merge-repair".into(),
                ..RunRequest::default()
            },
            PreflightMode::Readiness,
        )
        .unwrap();
    let merge_names: Vec<&str> = merge_report
        .inputs
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    assert_eq!(merge_names, vec!["guard-baseline-sha", "branch-name"]);
    for req_inp in &merge_report.inputs {
        assert_eq!(req_inp.kind, WorkflowInputKind::Text);
        assert!(req_inp.required);
        assert!(!req_inp.is_request);
    }
}

/// The preflight says what the run will do with the answers the request gives, and a request that
/// asks at every gate still reads the decisions it could settle without that. Of a workflow that
/// cannot start it says nothing.
///
/// Reached by: `crates/domain/src/outline.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn the_preflight_says_what_the_run_will_do_with_the_answers_the_request_gives() {
    let tmp = TempDir::new().unwrap();
    let engine = engine_with_bundled_packs(&tmp, "project:\n  base: main\n");
    let outline = |request: &RunRequest| engine.preflight(request).unwrap().outline;
    let fix = RunRequest {
        workflow: "yunta/fix".into(),
        request: Some("Fix the parser".into()),
        ..RunRequest::default()
    };
    let route = |outline: &RunOutline| {
        outline
            .stops
            .iter()
            .map(|stop| (stop.label.clone(), stop.standing))
            .collect::<Vec<_>>()
    };
    let ahead = |label: &str| (label.to_owned(), StepStanding::Ahead);

    let asked = outline(&fix);
    assert_eq!(
        asked.summary,
        "Edits in its own worktree, runs tests and asks you before opening a PR to main."
    );
    assert_eq!(
        route(&asked),
        vec![
            ahead("fix"),
            ahead("tests"),
            ("ship".into(), StepStanding::Asks),
            ahead("pr"),
        ]
    );
    let offered: Vec<_> = asked
        .decisions
        .iter()
        .map(|decision| {
            let answers: Vec<_> = decision.answers.iter().map(|a| a.id.as_str()).collect();
            (
                decision.gate.as_str(),
                decision.question.as_str(),
                answers,
                decision.recommended,
            )
        })
        .collect();
    assert_eq!(
        offered,
        vec![(
            "ship",
            "Ship the verified fix as a pull request?",
            vec!["ship", "local"],
            false
        )]
    );

    let answered = outline(&RunRequest {
        gates: BTreeMap::from([(
            GateId::parse("ship").unwrap(),
            OptionId::parse("local").unwrap(),
        )]),
        ..fix.clone()
    });
    assert_eq!(
        answered.summary,
        "Edits in its own worktree, runs tests and keeps the result on a local branch."
    );
    assert_eq!(
        route(&answered),
        vec![
            ahead("fix"),
            ahead("tests"),
            ("ship: Keep on local branch".into(), StepStanding::Answered),
        ]
    );
    assert_eq!(answered.decisions, asked.decisions);

    let on = |outline: &RunOutline| {
        let first = outline.stops.first().unwrap();
        (first.label.clone(), first.runners.clone())
    };
    let runner = |name: &str| RunnerName::parse(name).unwrap();
    assert_eq!(on(&asked), ("fix".into(), vec![runner("builder")]));
    let picked = outline(&RunRequest {
        runners: BTreeMap::from([("fix".into(), runner("reviewer"))]),
        ..fix.clone()
    });
    assert_eq!(on(&picked), ("fix".into(), vec![runner("reviewer")]));

    let every_gate = outline(&RunRequest {
        ask_always: true,
        ..fix
    });
    assert_eq!(
        every_gate.summary,
        "Edits in its own worktree, runs tests and asks you at every gate."
    );
    assert_eq!(every_gate.decisions, asked.decisions);

    std::fs::create_dir_all(tmp.path().join("repo/.yunta/workflows")).unwrap();
    std::fs::write(
        tmp.path().join("repo/.yunta/workflows/unfinished.yaml"),
        "version: 1\nnodes:\n  tests: { kind: command, run: test, after: [fix] }\n",
    )
    .unwrap();
    let report = engine
        .preflight(&RunRequest {
            workflow: "unfinished".into(),
            ..RunRequest::default()
        })
        .unwrap();
    assert!(!report.ok(), "{report:#?}");
    assert_eq!(report.outline, RunOutline::default());
}

/// Reached by: `crates/domain/src/scheduler.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn launch_preflight_names_each_missing_or_malformed_input_and_leaves_bad_defaults_to_the_workflow(
) {
    use yunta_engine::packs::PackManager;
    use yunta_protocol::methods::PreflightMode;
    use yunta_protocol::views::{PreflightIssueKind, RemediationAction};

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        format!(
            "{}\nworkspace:\n  test_paths: [\"tests/**\"]\n",
            include_str!("../../domain/tests/fixtures/pack-config.yaml")
        ),
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/bad-defaults.yaml"),
        r#"version: 1
inputs:
  request: { type: text, required: true }
  mode: { type: enum, values: [hold, publish], default: holdd }
  blank-req: { type: text, required: true, default: "" }
nodes:
  approval:
    kind: gate
    options: [{ id: approve, label: Approve }]
"#,
    )
    .unwrap();
    init_git_repo(&repo, &tmp.path().join("git-init"));

    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AutoFulfill,
        TestProviderTrace::new(),
    ));
    for slug in PackManager::bundled_pack_slugs() {
        engine
            .packs()
            .install_bundled_pack(slug, false, true, None)
            .unwrap();
    }

    // 1. Launch mode on `yunta/fix` with no request -> InputMissing, remediation: None.
    let fix_launch = engine
        .preflight_with_mode(
            &RunRequest {
                workflow: "yunta/fix".into(),
                ..RunRequest::default()
            },
            PreflightMode::Launch,
        )
        .unwrap();
    assert!(!fix_launch.ok());
    assert_eq!(fix_launch.issues.len(), 1);
    assert_eq!(
        fix_launch.issues[0].kind,
        PreflightIssueKind::InputMissing {
            input: "request".into(),
        }
    );
    assert_eq!(
        fix_launch.issues[0].message,
        "workflow requires input `request`"
    );
    assert_eq!(fix_launch.issues[0].remediation, None);

    // 2. Launch mode on `yunta/merge-repair` with empty inputs -> reports BOTH missing inputs.
    let merge_launch = engine
        .preflight_with_mode(
            &RunRequest {
                workflow: "yunta/merge-repair".into(),
                ..RunRequest::default()
            },
            PreflightMode::Launch,
        )
        .unwrap();
    assert!(!merge_launch.ok());
    let missing_inputs: Vec<&str> = merge_launch
        .issues
        .iter()
        .filter_map(|i| match &i.kind {
            PreflightIssueKind::InputMissing { input } => Some(input.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(missing_inputs, vec!["guard-baseline-sha", "branch-name"]);
    assert!(merge_launch.issues.iter().all(|i| i.remediation.is_none()));

    // 3. Readiness mode with a malformed supplied input -> InputInvalid, remediation: None.
    let guided_bad = engine
        .preflight_with_mode(
            &RunRequest {
                workflow: "yunta/fragua-guided".into(),
                inputs: BTreeMap::from([("consult".into(), "maybe".into())]),
                ..RunRequest::default()
            },
            PreflightMode::Readiness,
        )
        .unwrap();
    assert!(!guided_bad.ok());
    assert!(guided_bad.issues.iter().any(|i| {
        matches!(
            &i.kind,
            PreflightIssueKind::InputInvalid { input, expected }
                if input == "consult" && i.message == format!("input `consult` expects {expected}")
        ) && i.remediation.is_none()
    }));

    // 4. Both Readiness and Launch modes catch invalid YAML defaults (enum mismatch AND blank
    //    default on required text) even when preceded by an unsupplied required `request`.
    for mode in [PreflightMode::Readiness, PreflightMode::Launch] {
        let bad_def = engine
            .preflight_with_mode(
                &RunRequest {
                    workflow: "bad-defaults".into(),
                    ..RunRequest::default()
                },
                mode,
            )
            .unwrap();
        assert!(!bad_def.ok());
        let wf_invalid: Vec<_> = bad_def
            .issues
            .iter()
            .filter(|i| {
                matches!(
                    &i.kind,
                    PreflightIssueKind::WorkflowInvalid { rule } if rule == "invalid_input"
                ) && i.remediation
                    == Some(RemediationAction::InspectWorkflow {
                        workflow: "bad-defaults".into(),
                    })
            })
            .collect();
        assert_eq!(
            wf_invalid.len(),
            2,
            "mode={mode:?} must report both invalid enum default and blank required text default as WorkflowInvalid: {:?}",
            bad_def.issues
        );
        assert!(wf_invalid.iter().any(|i| i.message.contains("`mode`")));
        assert!(wf_invalid.iter().any(|i| i.message.contains("`blank-req`")));
    }

    // Blank required text default also fails authoritatively on `start_run` with `invalid_input`.
    let start_err = engine
        .start_run(
            &RunRequest {
                workflow: "bad-defaults".into(),
                request: Some("Fix issue".into()),
                inputs: BTreeMap::from([("mode".into(), "publish".into())]),
                ..RunRequest::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap_err();
    assert_eq!(start_err.rule.as_deref(), Some("invalid_input"));
    assert!(start_err.problem.contains("blank-req"), "{start_err:?}");
}

/// Reached by: `crates/domain/src/scheduler.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn exhausted_gate_menu_stops_without_granting_approval() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let project = repo.join(".yunta");
    std::fs::create_dir_all(project.join("workflows")).unwrap();
    std::fs::write(project.join("config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        project.join("workflows/test.yaml"),
        r#"version: 1
inputs: {enabled: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    message: Approve?
    options: [{id: go, label: Go, requires: inputs.enabled}]
  ship:
    kind: gate
    after: [approve]
    options: [{id: ship, label: Ship}]
"#,
    )
    .unwrap();
    init_git_repo(&repo, tmp.path());
    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let actor = Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "test".into(),
                ..Default::default()
            },
            actor.clone(),
        )
        .await
        .unwrap();
    let events = engine.events_for_run(&run.id).unwrap();
    let decision = events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::DecisionOpened {
                decision,
                decision_kind: yunta_domain::event::DecisionKind::Failure,
                node,
                menu,
                ..
            } if node.as_str() == "approve" => {
                assert_eq!(menu.len(), 1);
                assert_eq!(menu[0].id.as_str(), "stop");
                assert!(menu[0].offered && menu[0].label.contains("no available options"));
                Some(decision.clone())
            }
            _ => None,
        })
        .unwrap();
    let stopped = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: decision,
                option: OptionId::parse("stop").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
            },
            actor,
        )
        .await
        .unwrap();
    assert_eq!(stopped.status, RunStatus::Stopped);
    assert!(!engine
        .events_for_run(&run.id)
        .unwrap()
        .iter()
        .any(|ev| matches!(&ev.body,
        EventBody::NodeStarted { node, .. } if node.as_str() == "ship")));
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/scheduler.rs`, `packs/fragua/workflows/fragua.yaml`
#[tokio::test]
async fn fragua_routes_triage_before_delivery_and_discards_failed_batches() {
    use yunta_domain::event::DecisionKind;
    for workflow in ["independent", "capped", "normal"] {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let project = repo.join(".yunta");
        std::fs::create_dir_all(project.join("workflows")).unwrap();
        std::fs::create_dir_all(project.join("prompts")).unwrap();
        std::fs::write(repo.join("app.txt"), "base\n").unwrap();
        std::fs::write(
            project.join("config.yaml"),
            include_str!("../../domain/tests/fixtures/pack-config.yaml")
                .replace("cargo test", "echo ok")
                // The step limits its dollars, so the model it runs has to have a price.
                .replace("model: haiku", "model: claude-haiku-4-5"),
        )
        .unwrap();
        let pack = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packs/fragua");
        for entry in std::fs::read_dir(pack.join("prompts")).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(
                entry.path(),
                project.join("prompts").join(entry.file_name()),
            )
            .unwrap();
        }
        let source = if workflow == "independent" {
            // Both nodes are ready together, independently of conditional routing.
            r#"version: 1
defaults: {runner: triage, on_failure: {"*": ask}}
nodes:
  sort:
    kind: agent
    max_tokens: 80000
    prompt: Inspect
    criteria: [{ expect: 'open("major") == 0', proves: No major findings }]
  ship:
    kind: gate
    message: Ship?
    options: [{id: ship, label: Ship}]
"#
        } else {
            include_str!("../../../packs/fragua/workflows/fragua.yaml")
        };
        std::fs::write(project.join("workflows/test.yaml"), source).unwrap();
        init_git_repo(&repo, tmp.path());
        let engine = Engine::open(
            repo,
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let mut req = RunRequest {
            workflow: "test".into(),
            ..Default::default()
        };
        if workflow != "independent" {
            req.request = Some("Fix app.txt".into());
        }
        if workflow == "normal" {
            req.gates.insert(
                yunta_domain::id::GateId::parse("kind").unwrap(),
                OptionId::parse("bug").unwrap(),
            );
            req.gates.insert(
                yunta_domain::id::GateId::parse("depth").unwrap(),
                OptionId::parse("quick").unwrap(),
            );
            engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
        } else {
            engine.set_provider_factory(ProtocolTestProvider::factory(
                ProtocolTestMode::CountsFirst {
                    input: 600_000,
                    output: 0,
                },
                TestProviderTrace::new(),
            ));
        }
        let run = engine
            .start_run(&req, Actor::person("alice", Surface::Cli))
            .await
            .unwrap();
        let events = engine.events_for_run(&run.id).unwrap();
        let started: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.body {
                EventBody::NodeStarted { node, .. } => Some(node.as_str()),
                _ => None,
            })
            .collect();
        if workflow == "normal" {
            assert_eq!(
                started,
                ["sort", "kind", "depth", "change", "ship"],
                "{run:?}"
            );
        } else {
            assert_eq!(started, ["sort"], "{workflow}: {run:?}");
            assert!(
                events.iter().any(|e| matches!(&e.body,
                EventBody::DecisionOpened { node, decision_kind: DecisionKind::Cap, .. }
                if node.as_str() == "sort")),
                "{workflow}: {run:?}"
            );
        }
    }
}

#[tokio::test]
async fn usage_cap_survives_ended_failed_cumulative_tasks_and_command_spec_secrets_network() {
    // 1. Mid-turn `Usage` exceeding cap followed by `Ended(Failed(Died))` must preserve
    // `Failure::Cap` (never overwritten by `Died`).
    let tmp1 = TempDir::new().unwrap();
    let repo1 = tmp1.path().join("repo");
    std::fs::create_dir_all(repo1.join(".yunta")).unwrap();
    std::fs::write(repo1.join("lib.rs"), "pub fn x() {}\n").unwrap();
    std::fs::write(
        repo1.join(".yunta/config.yaml"),
        r#"version: 1
limits:
  tokens_per_run: 500
  tokens_per_session: 500
runners:
  w: { provider: claude, model: sonnet }
"#,
    )
    .unwrap();
    init_git_repo(&repo1, tmp1.path());
    let engine1 = Engine::open(
        repo1.clone(),
        tmp1.path().join("person"),
        tmp1.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp1.path().join("home")),
    )
    .unwrap();
    engine1
        .workflows()
        .save(
            "cap-then-died",
            &WorkflowPlace::Project,
            r#"version: 1
inputs:
  enabled: {type: bool, default: false}
defaults:
  runner: w
  on_failure: { "*": ask }
nodes:
  scope:
    kind: gate
    message: Scope?
    options: [{id: small, label: Small}, {id: full, label: Full, requires: 'inputs.enabled'}]
  review:
    kind: agent
    after: [scope]
    permissions: read
    prompt: "Review"
    criteria:
      - expect: 'open("major") == 0'
        proves: no major findings
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    struct CapThenDiedDouble;
    impl yunta_providers::port::ProviderRuntime for CapThenDiedDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            Box::pin(async move {
                let proxy_url = &spec.launch.confinement.env["HTTPS_PROXY"];
                let (mut reader, mut writer) =
                    connect_mcp_socket(spec.mcp_socket.as_ref().unwrap()).await;
                for to in ["full", "keep", "unknown", "small"] {
                    let response = socket_rpc(&mut reader, &mut writer, 1, "tools/call",
                        json!({"name":"request_reopen","arguments":{"gate":"scope","to":to,"reason":"Expand scope"}})
                    ).await;
                    assert_eq!(response["result"]["isError"], true, "{response}");
                }
                let (_, password) = proxy_url.split_once("yunta:").unwrap();
                let (token, _) = password.split_once('@').unwrap();
                let encoded = yunta_sandbox::proxy::basic_proxy_credential(token);
                assert_eq!(
                    spec.redactor
                        .redact(&format!("Proxy-Authorization: Basic {encoded}")),
                    "Proxy-Authorization: Basic [REDACTED]"
                );
                assert!(spec
                    .redactor
                    .redact(proxy_url)
                    .contains("yunta:[REDACTED]@"));
                struct Ctrl(tokio::sync::mpsc::Sender<yunta_providers::port::Turn>);
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(8);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(4);
                tokio::spawn(async move {
                    if turns_rx.recv().await.is_some() {
                        // Emit mid-turn Usage exceeding 500, immediately followed by Ended(Failed(Died)).
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::Usage(
                                yunta_testkit::usage::request_of(800),
                            ))
                            .await;
                        let _ = events_tx
                            .send(yunta_providers::port::SessionEvent::Ended(
                                yunta_providers::port::SessionEnd::Failed(
                                    yunta_providers::port::SessionFailureCause::Died {
                                        exit_code: Some(137),
                                        stderr_tail: "killed on interrupt".into(),
                                    },
                                ),
                            ))
                            .await;
                    }
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }
    engine1.set_provider_factory(Arc::new(|_| Box::new(CapThenDiedDouble)));
    let run1 = engine1
        .start_run(
            &RunRequest {
                workflow: "cap-then-died".into(),
                gates: BTreeMap::from([(
                    yunta_domain::id::GateId::parse("scope").unwrap(),
                    OptionId::parse("small").unwrap(),
                )]),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs1 = engine1.events_for_run(&run1.id).unwrap();
    assert!(
        evs1.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Cap(LimitStop {
                    cap: yunta_domain::event::CapKind::Tokens,
                    used: 800,
                    allowed: 500,
                    wanted: None,
                    ..
                }),
                ..
            }
        )),
        "mid-turn Usage cap failure must not be overwritten by Ended(Failed(Died)): {evs1:#?}"
    );

    // 2. Multi-task cumulative run cap: two sequential tasks inside a single `tasks` node
    // each spending 800 tokens must fail on task 2 when `tokens_per_run: 1200`.
    let tmp2 = TempDir::new().unwrap();
    let repo2 = tmp2.path().join("repo");
    std::fs::create_dir_all(repo2.join(".yunta")).unwrap();
    std::fs::write(repo2.join("a.txt"), "base\n").unwrap();
    std::fs::write(repo2.join("b.txt"), "base\n").unwrap();
    std::fs::write(
        repo2.join(".yunta/config.yaml"),
        r#"version: 1
limits:
  tokens_per_run: 1200
  tokens_per_session: 1000
runners:
  w: { provider: claude, model: sonnet }
"#,
    )
    .unwrap();
    init_git_repo(&repo2, tmp2.path());
    let engine2 = Engine::open(
        repo2.clone(),
        tmp2.path().join("person"),
        tmp2.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp2.path().join("home")),
    )
    .unwrap();
    engine2
        .workflows()
        .save(
            "two-task-cap",
            &WorkflowPlace::Project,
            r#"version: 1
defaults:
  runner: w
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    permissions: read
    prompt: "Plan"
    outputs:
      tasks: tasks
  work:
    kind: tasks
    plan: nodes.plan.tasks
    concurrency: 1
    context: [changes]
    prompt: "Do task"
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let two_tasks = TasksDocument {
        summary: "Two sequential tasks".into(),
        description: None,
        design: None,
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: Vec::new(),
        out_of_scope: Vec::new(),
        tasks: vec![
            TaskItem {
                id: TaskId::parse("t1").unwrap(),
                title: "Update a.txt".into(),
                scope: vec!["a.txt".into()],
                depends_on: Vec::new(),
                uses: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
                changes: vec![TaskChange {
                    at: "a.txt".into(),
                    what: "write done".into(),
                    code: None,
                }],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "grep -q done a.txt".into(),
                    proves: "a updated".into(),
                    proof: Vec::new(),
                    guard: false,
                    environment: None,
                }],
            },
            TaskItem {
                id: TaskId::parse("t2").unwrap(),
                title: "Update b.txt".into(),
                scope: vec!["b.txt".into()],
                depends_on: vec![TaskId::parse("t1").unwrap()],
                uses: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
                changes: vec![TaskChange {
                    at: "b.txt".into(),
                    what: "write done".into(),
                    code: None,
                }],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "grep -q done b.txt".into(),
                    proves: "b updated".into(),
                    proof: Vec::new(),
                    guard: false,
                    environment: None,
                }],
            },
        ],
    };

    struct TwoTaskSpendDouble(TasksDocument, Option<Arc<tokio::sync::Notify>>);
    impl yunta_providers::port::ProviderRuntime for TwoTaskSpendDouble {
        fn kind(&self) -> yunta_providers::declaration::ProviderKind {
            yunta_providers::declaration::ProviderKind::Claude
        }
        fn open<'a>(
            &'a self,
            spec: yunta_providers::port::SessionSpec,
        ) -> yunta_providers::port::BoxFuture<
            'a,
            Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
        > {
            let plan = self.0.clone();
            let steering = self.1.clone();
            Box::pin(async move {
                struct Ctrl(
                    tokio::sync::mpsc::Sender<yunta_providers::port::Turn>,
                    Arc<tokio::sync::Notify>,
                );
                impl yunta_providers::port::SessionControl for Ctrl {
                    fn send(
                        &self,
                        turn: yunta_providers::port::Turn,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        let tx = self.0.clone();
                        Box::pin(async move {
                            let _ = tx.send(turn).await;
                            Ok(())
                        })
                    }
                    fn interrupt(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        self.1.notify_one();
                        Box::pin(async { Ok(()) })
                    }
                    fn close(
                        &self,
                    ) -> yunta_providers::port::BoxFuture<
                        '_,
                        Result<(), yunta_providers::port::ProviderError>,
                    > {
                        Box::pin(async { Ok(()) })
                    }
                    fn resume_handle(&self) -> Option<String> {
                        None
                    }
                }
                let step = spec.step_id.clone().unwrap_or_default();
                let sock = spec.mcp_socket.clone().unwrap();
                let tree = spec.tree.clone();
                let (events_tx, events_rx) = tokio::sync::mpsc::channel(16);
                let (turns_tx, mut turns_rx) =
                    tokio::sync::mpsc::channel::<yunta_providers::port::Turn>(4);
                let interrupted = Arc::new(tokio::sync::Notify::new());
                let cut = Arc::clone(&interrupted);
                tokio::spawn(async move {
                    if let Some(turn) = turns_rx.recv().await {
                        if step.starts_with("plan@") {
                            let (mut reader, mut wr) = connect_mcp_socket(&sock).await;
                            let resp = socket_rpc(
                                &mut reader,
                                &mut wr,
                                1,
                                "tools/call",
                                json!({
                                    "name": "submit",
                                    "arguments": {
                                        "output": "tasks",
                                        "value": serde_json::to_value(&plan).unwrap(),
                                    }
                                }),
                            )
                            .await;
                            assert_eq!(resp["result"]["isError"], false, "{resp}");
                            let _ = events_tx
                                .send(yunta_providers::port::SessionEvent::TurnEnded {
                                    turn_id: turn.id,
                                    stop_reason: yunta_providers::port::StopReason::EndTurn,
                                    usage: Some(yunta_testkit::usage::turn_of(100)),
                                    response_text: "planned".into(),
                                })
                                .await;
                        } else {
                            // Task sessions: update a.txt / b.txt and spend 800 tokens each.
                            let mut stop_reason = yunta_providers::port::StopReason::EndTurn;
                            if turn.prompt.contains("Current Task (`t1`)") {
                                std::fs::write(tree.join("a.txt"), "done\n").unwrap();
                            } else {
                                if steering.is_none() {
                                    assert!(
                                        turn.prompt.contains("diff --git a/a.txt b/a.txt")
                                            && turn.prompt.contains("+done"),
                                        "Missing integrated prerequisite diff"
                                    );
                                }
                                std::fs::write(tree.join("b.txt"), "done\n").unwrap();
                                if let Some(release) = &steering {
                                    if turn.prompt.contains("Preserve the second instruction") {
                                        std::fs::write(tree.join("b.txt"), "done after steering\n")
                                            .unwrap();
                                    } else {
                                        events_tx
                                            .send(yunta_providers::port::SessionEvent::Voice {
                                                delta: "Waiting for second instruction".into(),
                                            })
                                            .await
                                            .unwrap();
                                        release.notified().await;
                                    }
                                } else {
                                    // The edit is there, and the agent is still at work when its
                                    // count passes the limit.
                                    let request = yunta_testkit::usage::request_of(800);
                                    events_tx
                                        .send(yunta_providers::port::SessionEvent::Usage(request))
                                        .await
                                        .unwrap();
                                    cut.notified().await;
                                    stop_reason = yunta_providers::port::StopReason::Interrupted;
                                }
                            }
                            let _ = events_tx
                                .send(yunta_providers::port::SessionEvent::TurnEnded {
                                    turn_id: turn.id,
                                    stop_reason,
                                    usage: Some(yunta_testkit::usage::turn_of(800)),
                                    response_text: "done".into(),
                                })
                                .await;
                        }
                    }
                    let _ = events_tx
                        .send(yunta_providers::port::SessionEvent::Ended(
                            yunta_providers::port::SessionEnd::Clean,
                        ))
                        .await;
                });
                Ok(yunta_providers::port::Session {
                    control: Arc::new(Ctrl(turns_tx, interrupted)),
                    events: events_rx,
                    capabilities: yunta_providers::declaration::CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }
    let plan_arc = Arc::new(two_tasks.clone());
    engine2.set_provider_factory(Arc::new(move |_| {
        Box::new(TwoTaskSpendDouble((*plan_arc).clone(), None))
    }));
    let run2 = engine2
        .start_run(
            &RunRequest {
                workflow: "two-task-cap".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs2 = engine2.events_for_run(&run2.id).unwrap();
    assert_eq!(
        run2.status,
        RunStatus::Waiting,
        "task 2 cumulative spend (100 + 800 + 800 = 1700 > 1200) must fail with Cap: {evs2:#?}"
    );
    assert!(
        evs2.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Cap(LimitStop {
                    cap: yunta_domain::event::CapKind::Tokens,
                    used: 1700,
                    allowed: 1200,
                    wanted: None,
                    ..
                }),
                ..
            }
        )),
        "task 2 must observe task 1's live persisted spend and trigger Failure::Cap(1700 > 1200): {evs2:#?}"
    );

    // The limit cut the turn before the closing judgment.
    // Recheck the recovered edit against the same proof and guards before buying a turn.
    let resumed = engine2
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run2.id.clone(),
                decision_id: run2.decisions.iter().find(|d| d.open).unwrap().id.clone(),
                option: OptionId::parse("grant").unwrap(),
                text: Some("2000".into()),
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: Some(run2.revision),
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(resumed.status, RunStatus::Finished);
    assert_eq!(tokens_used(&resumed), 1700);
    assert_eq!(resumed.sessions.len(), 3);
    let charges = resumed
        .sessions
        .iter()
        .map(|s| s.accounting.as_ref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        charges.iter().map(|a| a.tokens.total()).sum::<u64>(),
        tokens_used(&resumed)
    );
    assert!(charges
        .iter()
        .all(|a| a.meter.as_ref().unwrap().in_progress.is_zero()
            && a.prompt_bytes > 0
            && a.turns == 1));

    assert_eq!(
        resumed
            .tasks
            .iter()
            .filter(|t| t.state == TaskState::Done)
            .count(),
        2
    );

    // A passing edit is insufficient if the cap cuts off a newly accepted instruction.
    let (ready, mut editing) = tokio::sync::mpsc::channel(1);
    engine2.set_voice_sink(Arc::new(move |msg| {
        if msg.text.contains("Waiting for second instruction") {
            ready.try_send((msg.run_id, msg.session_id)).unwrap();
        }
    }));
    let release = Arc::new(tokio::sync::Notify::new());
    let resume = release.clone();
    engine2.set_provider_factory(Arc::new(move |_| {
        Box::new(TwoTaskSpendDouble(two_tasks.clone(), Some(resume.clone())))
    }));
    let request = RunRequest {
        workflow: "two-task-cap".into(),
        ..Default::default()
    };
    let actor = Actor::person("alice", Surface::Cli);
    let start = engine2.start_run(&request, actor.clone());
    let steer = async {
        let (run_id, session_id) = editing.recv().await.unwrap();
        engine2
            .steer_session(
                &SessionMessageParams {
                    run_id,
                    session_id: Some(session_id),
                    message: Some("Preserve the second instruction".into()),
                    idempotency_key: None,
                },
                false,
                actor.clone(),
            )
            .await
            .unwrap();
        release.notify_one();
    };
    let (pending, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(start, steer)
    })
    .await
    .unwrap();
    let pending = pending.unwrap();
    let resumed = engine2
        .resolve_decision(
            &DecisionResolveParams {
                run_id: pending.id.clone(),
                decision_id: pending
                    .decisions
                    .iter()
                    .find(|d| d.open)
                    .unwrap()
                    .id
                    .clone(),
                option: OptionId::parse("grant").unwrap(),
                text: Some("2000".into()),
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: Some(pending.revision),
            },
            actor,
        )
        .await
        .unwrap();
    assert_eq!(resumed.status, RunStatus::Finished);
    assert_eq!(resumed.sessions.len(), 4);
    assert_eq!(tokens_used(&resumed), 2500);
    assert!(engine2
        .events_for_run(&resumed.id)
        .unwrap()
        .iter()
        .any(|e| matches!(
            &e.body, EventBody::TurnStarted { carried_messages, .. }
                if carried_messages == &[Digest::of_bytes(b"Preserve the second instruction")]
        )));

    // The planner can spend from the full allowance. Task workers must leave
    // the configured balance intact, including when a turn lands exactly on it.
    let config_path = repo2.join(".yunta/config.yaml");
    let reserved = std::fs::read_to_string(&config_path)
        .unwrap()
        .replace("limits:", "limits:\n  downstream_tokens: 300");
    std::fs::write(&config_path, reserved).unwrap();
    let held = engine2
        .start_run(
            &RunRequest {
                workflow: "two-task-cap".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(held.status, RunStatus::Waiting);
    assert_eq!(tokens_used(&held), 900);
    assert_eq!(held.sessions.len(), 2);
    assert_eq!(held.tasks.len(), 2);
    assert!(held
        .tasks
        .iter()
        .any(|t| t.id == "t2" && t.state == TaskState::Pending));
    let asks = held
        .decisions
        .iter()
        .find(|d| d.open && d.kind == yunta_domain::event::DecisionKind::Cap)
        .unwrap();
    let asked = engine2.get_decision(&held.id, &asks.id).unwrap().question;
    let says = "The run reached its limit: 900 tokens used of the run's 1.2K, which keeps 300 for the steps after the tasks, and the next session sets aside 1K";
    assert_eq!(asked, says);
    let listed = asks.limit_reached.as_ref().unwrap();
    assert_eq!(
        listed.in_a_line(),
        says,
        "a list says what the tasks leave for the steps after them"
    );

    // 3. `execute_run_command` must propagate `commands.<name>.secrets` and `commands.<name>.network`
    // declared in `.yunta/config.yaml` when invoked via `run: <name>`.
    let tmp3 = TempDir::new().unwrap();
    let repo3 = tmp3.path().join("repo");
    let person3 = tmp3.path().join("person");
    let secret_file = tmp3.path().join("api_secret.txt");
    std::fs::write(&secret_file, "SECRET_FROM_CMD_SPEC_VALUE\n").unwrap();
    std::fs::create_dir_all(repo3.join(".yunta")).unwrap();
    std::fs::create_dir_all(&person3).unwrap();
    std::fs::write(repo3.join("lib.rs"), "pub fn ok() {}\n").unwrap();
    std::fs::write(
        person3.join("config.yaml"),
        format!(
            r#"version: 1
secrets:
  CMD_API_KEY: {{ file: "{}" }}
"#,
            secret_file.display()
        ),
    )
    .unwrap();
    std::fs::write(
        repo3.join(".yunta/config.yaml"),
        r#"version: 1
commands:
  check-env:
    cmd: 'test "$CMD_API_KEY" = "SECRET_FROM_CMD_SPEC_VALUE" && test -n "$HTTPS_PROXY"'
    secrets: [CMD_API_KEY]
    network: [example.com]
"#,
    )
    .unwrap();
    init_git_repo(&repo3, tmp3.path());
    let engine3 = Engine::open(
        repo3.clone(),
        person3,
        tmp3.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp3.path().join("home")),
    )
    .unwrap();
    engine3
        .workflows()
        .save(
            "cmd-spec-env",
            &WorkflowPlace::Project,
            r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  verify:
    kind: command
    run: check-env
"#,
            &ExpectedRevision::Absent,
        )
        .unwrap();
    let run3 = engine3
        .start_run(
            &RunRequest {
                workflow: "cmd-spec-env".into(),
                ..Default::default()
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let evs3 = engine3.events_for_run(&run3.id).unwrap();
    assert_eq!(
        run3.status,
        RunStatus::Finished,
        "command node `run: check_env` must receive CommandSpec.secrets and CommandSpec.network proxy: {evs3:#?}"
    );
}

/// Independent stores can allocate the same run and visit, but cleanup scans the whole host.
/// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/sandbox/src/process.rs`
#[tokio::test]
async fn command_cleanup_marks_are_unique_across_identical_run_ids() {
    async fn probe() -> (yunta_domain::id::RunId, String) {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let workflows = repo.join(".yunta/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        std::fs::write(
            workflows.join("probe.yaml"),
            r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  edit:
    kind: command
    outputs: {mark: text}
    script: |
      printf '{"mark":"%s"}' "$YUNTA_SESSION" > "$YUNTA_OUTPUTS"
"#,
        )
        .unwrap();
        init_git_repo(&repo, tmp.path());
        let engine = Engine::open(
            repo,
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let run = engine
            .start_run(
                &RunRequest {
                    workflow: "probe".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let events = engine.events_for_run(&run.id).unwrap();
        let mark = events
            .iter()
            .find_map(|event| match &event.body {
                EventBody::NodeFinished { outputs, .. } => {
                    outputs.get(&OutputName::parse("mark").unwrap())?.as_str()
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing command mark: {events:?}"));
        assert!(!mark.is_empty());
        (run.id, mark.to_owned())
    }

    let (first_id, first_mark) = probe().await;
    let (second_id, second_mark) = probe().await;
    assert_eq!(first_id, second_id);
    assert_ne!(first_mark, second_mark);
}

/// A command reaches the server that it starts where its step, the command or the configuration
/// says `localhost`. A step that says `none` keeps the port closed whatever the configuration says.
/// Every command runs in the real box of this machine, and one of Linux has ports of its own.
/// Reached by: `crates/engine/src/exec_loop/confinement.rs`, `crates/sandbox/src/seatbelt.rs`, `crates/sandbox/src/bwrap.rs`
#[tokio::test]
async fn a_command_reaches_the_server_it_starts_where_something_says_localhost() {
    let everywhere = "network: { hosts: [localhost] }";
    for (project, command, step, says_it) in [
        ("", "", "", false),
        ("", "", "network: [localhost]", true),
        ("", "network: [localhost]", "", true),
        (everywhere, "", "", true),
        (everywhere, "network: [localhost]", "network: none", false),
    ] {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let workflows = repo.join(".yunta/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(
            repo.join(".yunta/config.yaml"),
            format!(
                r#"version: 1
{project}
commands:
  serve:
    cmd: |
      python3 -c 'import socket; server = socket.create_server(("127.0.0.1", 0)); socket.create_connection(server.getsockname(), timeout=5)'
    {command}
"#
            ),
        )
        .unwrap();
        std::fs::write(
            workflows.join("serve.yaml"),
            format!(
                r#"version: 1
defaults: {{on_failure: {{"*": ask}}}}
nodes:
  serve:
    kind: command
    run: serve
    {step}
"#
            ),
        )
        .unwrap();
        init_git_repo(&repo, tmp.path());
        let engine = Engine::open(
            repo,
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            false,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let request = RunRequest {
            workflow: "serve".into(),
            ..Default::default()
        };
        let run = engine
            .start_run(&request, Actor::person("alice", Surface::Cli))
            .await
            .unwrap();
        assert_eq!(
            run.status == RunStatus::Finished,
            says_it || cfg!(target_os = "linux"),
            "{project} | {command} | {step}: {:#?}",
            engine.events_for_run(&run.id).unwrap()
        );
    }
}

/// A command writes the settings of a person's tool, which start programs outside the box when the
/// person opens the folder, only where the scope of its step names them. The box refuses the ones
/// at the root of the tree as they are written, and the audit finds the others: those of a folder
/// inside it, in any letter case, and on Linux those that the project did not have.
/// Reached by: `crates/domain/src/protected.rs`, `crates/engine/src/exec_loop/confinement.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/sandbox/src/bwrap.rs`
#[tokio::test]
async fn a_command_writes_the_settings_of_a_tool_where_its_scope_names_them() {
    let (root, inside) = (".vscode/tasks.json", "web/.vscode/tasks.json");
    for (scope, file, is_named) in [
        ("tree", root, false),
        ("tree", inside, false),
        ("tree", "web/.VSCode/tasks.json", false),
        (r#"["**", "web/.vscode/**"]"#, root, false),
        (r#"["**", ".vscode/**"]"#, root, true),
        (r#"["web/.vscode/**"]"#, inside, true),
    ] {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let workflows = repo.join(".yunta/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        std::fs::write(
            workflows.join("settings.yaml"),
            format!(
                r#"version: 1
defaults: {{on_failure: {{"*": ask}}}}
nodes:
  write:
    kind: command
    permissions: edit
    scope: {scope}
    script: mkdir -p $(dirname {file}) && echo '{{}}' > {file}
"#
            ),
        )
        .unwrap();
        init_git_repo(&repo, tmp.path());
        let engine = Engine::open(
            repo,
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            false,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let request = RunRequest {
            workflow: "settings".into(),
            ..Default::default()
        };
        let run = engine
            .start_run(&request, Actor::person("alice", Surface::Cli))
            .await
            .unwrap();
        assert_eq!(
            run.status == RunStatus::Finished,
            is_named,
            "{scope} | {file}: {:#?}",
            engine.events_for_run(&run.id).unwrap()
        );
    }
}

/// The commit of a step takes what its checks wrote. A lock file or a report goes with it, and the
/// settings of a person's tool do not.
/// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/domain/src/protected.rs`
#[tokio::test]
async fn a_check_writes_no_settings_of_a_tool_into_the_commit() {
    for (file, passes) in [("web/build.lock", true), ("web/.vscode/tasks.json", false)] {
        let tmp = TempDir::new().unwrap();
        let workflow = format!(
            r#"version: 1
defaults: {{runner: builder, on_failure: {{"*": ask}}}}
nodes:
  work:
    kind: agent
    prompt: Work.
    permissions: edit
    scope: ["**"]
    criteria:
      - {{cmd: "mkdir -p $(dirname {file}) && echo 1 > {file}", proves: it builds}}
"#
        );
        let engine = engine_with(&tmp, LIMITED, &[("checked", &workflow)]);
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AutoFulfill,
            TestProviderTrace::new(),
        ));
        let request = RunRequest {
            workflow: "checked".into(),
            request: Some("work".into()),
            ..Default::default()
        };
        let run = engine
            .start_run(&request, Actor::person("alice", Surface::Cli))
            .await
            .unwrap();
        let events = engine.events_for_run(&run.id).unwrap();
        let failed_at = events.iter().find_map(|event| match &event.body {
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Protected { paths },
                ..
            } => Some(paths.iter().map(|(path, _)| path.as_str()).collect()),
            _ => None,
        });
        let committed = events
            .iter()
            .any(|event| matches!(event.body, EventBody::CommitRecorded { .. }));
        let expected = (!passes).then(|| vec![file]);
        assert_eq!((failed_at, committed), (expected, passes), "{events:#?}");
    }
}

/// A project keeps the instructions of several agents in one file, or their settings in one folder,
/// with links to it. Its steps run, and what a link leads to is as closed as the link.
/// Reached by: `crates/engine/src/exec_loop/confinement.rs`, `crates/sandbox/src/bwrap.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_project_that_links_what_a_run_protects_still_runs() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let workflows = repo.join(".yunta/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::create_dir_all(repo.join("agents/skills")).unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(repo.join("AGENTS.md"), "rules\n").unwrap();
    std::fs::write(repo.join("agents/skills/one.md"), "a skill\n").unwrap();
    symlink("AGENTS.md", repo.join("CLAUDE.md")).unwrap();
    symlink("agents", repo.join(".claude")).unwrap();
    symlink(tmp.path().join("elsewhere"), repo.join(".vscode")).unwrap();
    std::fs::write(
        workflows.join("links.yaml"),
        r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  work:
    kind: command
    permissions: edit
    scope: tree
    script: |
      echo done > work.txt
      for closed in CLAUDE.md agents/skills/one.md .claude/skills/two.md; do
        if (echo changed > "$closed") 2>/dev/null; then echo "wrote $closed"; exit 1; fi
      done
"#,
    )
    .unwrap();
    init_git_repo(&repo, tmp.path());
    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        false,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let request = RunRequest {
        workflow: "links".into(),
        ..Default::default()
    };
    let run = engine
        .start_run(&request, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    assert_eq!(
        run.status,
        RunStatus::Finished,
        "{:#?}",
        engine.events_for_run(&run.id).unwrap()
    );
}

/// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/sandbox/src/proxy.rs`
#[tokio::test]
async fn command_proxy_credentials_stay_out_of_blobs_and_events() {
    use yunta_domain::event::Failure;
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let project = repo.join(".yunta");
    let workflows = project.join("workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(project.join("config.yaml"), "version: 1\n").unwrap();
    let script = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  probe:
    kind: command
    network: [example.com]
    script: |
      set -eu
      password=${HTTPS_PROXY#http://yunta:}
      password=${password%%@*}
      test -n "$password" && test "$password" != "$YUNTA_SESSION" || exit 4
      basic=$(printf 'yunta:%s' "$password" | base64 | tr -d '\r\n')
      printf 'URL %s\nBearer %s\n' "$HTTPS_PROXY" "$password"
      printf 'Proxy-Authorization: Basic %s\n' "$basic" >&2
"#;
    std::fs::write(
        workflows.join("logged.yaml"),
        format!("{script}      exit 3\n"),
    )
    .unwrap();
    std::fs::write(
        workflows.join("structured.yaml"),
        format!(
            r#"{script}      printf '{{"result":"%s"}}' "$basic" > "$YUNTA_OUTPUTS"
    outputs: {{result: text}}
"#
        ),
    )
    .unwrap();
    init_git_repo(&repo, tmp.path());
    let engine = Engine::open(
        repo,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    for workflow in ["logged", "structured"] {
        let run = engine
            .start_run(
                &RunRequest {
                    workflow: workflow.into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let events = engine.events_for_run(&run.id).unwrap();
        let failure = events
            .iter()
            .find_map(|ev| match &ev.body {
                EventBody::NodeFailed { failure, .. } => Some(failure),
                _ => None,
            })
            .expect("command must fail without publishing credentials");
        if workflow == "logged" {
            let Failure::Command {
                output: Some(digest),
                exit_code: Some(3),
                ..
            } = failure
            else {
                panic!("expected command output")
            };
            let log = String::from_utf8(engine.blobs().get(digest).unwrap()).unwrap();
            assert_eq!(log.matches("[REDACTED]").count(), 3);
            assert!(log.contains("URL http://yunta:[REDACTED]@"));
            assert!(log.contains("Bearer [REDACTED]"));
            assert!(log.contains("Proxy-Authorization: Basic [REDACTED]"));
        } else {
            assert!(matches!(failure, Failure::Document { problems, .. }
                if problems.iter().any(|problem| problem.contains("proxy credential"))));
            assert!(!walkdir::WalkDir::new(tmp.path().join("data"))
                .into_iter()
                .any(|entry| entry.unwrap().file_name() == "outputs.json"));
        }
    }
}

mod review_recovery {
    use super::*;
    use tokio::sync::{mpsc, Notify};
    use yunta_domain::spend::Usd;
    use yunta_providers::declaration::ProviderKind;
    use yunta_providers::port::{
        classify_provider_error, BoxFuture, ModelReport, ProviderError, ProviderRuntime, Session,
        SessionControl, SessionEvent, SessionSpec, StopReason as TurnStop, Turn, TurnUsage,
    };
    use yunta_testkit::usage::{request_of, turn_at, turn_of};

    fn project(implement: bool) -> TempDir {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let project = repo.join(".yunta");
        std::fs::create_dir_all(project.join("workflows")).unwrap();
        std::fs::write(
            project.join("config.yaml"),
            r#"version: 1
runners:
  builder: {provider: claude}
  substitute: {provider: codex}
  logic: {provider: claude, model: sonnet}
  compatibility: {provider: codex, model: gpt-5.3-codex}
"#,
        )
        .unwrap();
        let (build, after) = if implement {
            (
                "  build: {kind: agent, permissions: edit, scope: tree, runner: builder, prompt: Implement}",
                "    after: [build]",
            )
        } else {
            ("", "")
        };
        std::fs::write(
            project.join("workflows/review.yaml"),
            format!(
                r#"version: 1
defaults: {{on_failure: {{"*": ask}}}}
nodes:
{build}
  review:
    kind: agent
{after}
    permissions: read
    runners: [logic, compatibility]
    prompt: Review the candidate
    outputs: {{summary: text}}
"#
            ),
        )
        .unwrap();
        init_git_repo(&repo, tmp.path());
        tmp
    }

    fn open(tmp: &TempDir) -> Engine {
        Engine::open(
            tmp.path().join("repo"),
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap()
    }

    async fn start(engine: &Engine) -> RunView {
        engine
            .start_run(
                &RunRequest {
                    workflow: "review".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap()
    }

    /// Stops a run that waits on the failure decision an account refusal opened, as a person
    /// does from the decision, so a test can resume it.
    async fn stop_at_decision(engine: &Engine, run: &RunView) -> RunView {
        assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
        let decision = run
            .decisions
            .iter()
            .find(|d| d.open)
            .expect("an open failure decision");
        assert_eq!(decision.kind, yunta_domain::event::DecisionKind::Failure);
        engine
            .resolve_decision(
                &yunta_protocol::methods::DecisionResolveParams {
                    run_id: run.id.clone(),
                    decision_id: decision.id.clone(),
                    option: yunta_domain::id::OptionId::parse("stop").unwrap(),
                    text: None,
                    answers: BTreeMap::new(),
                    notes: Vec::new(),
                    model: None,
                    expected_revision: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap()
    }

    async fn resume(engine: &Engine, stopped: &RunView, runner: Option<&str>) -> RunView {
        engine
            .resume_run(
                &RunResumeParams {
                    run_id: stopped.id.clone(),
                    runner_override: runner.map(|name| RunnerName::parse(name).unwrap()),
                    model: None,
                    grant: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap()
    }

    struct Reviewer {
        kind: ProviderKind,
        quota: Option<ProviderKind>,
        completed: Arc<Notify>,
        trace: Arc<TestProviderTrace>,
    }

    impl ProviderRuntime for Reviewer {
        fn kind(&self) -> ProviderKind {
            self.kind
        }

        fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
            Box::pin(async move {
                self.trace
                    .opened_providers
                    .lock()
                    .unwrap()
                    .push(spec.provider.declaration.id);
                // Delivery can include a turn error and its terminal cause together.
                let (tx, events) = mpsc::channel(2);
                Ok(Session {
                    control: Arc::new(ReviewControl {
                        model: spec.model,
                        tree: spec.tree,
                        socket: spec.mcp_socket.unwrap(),
                        summary: if self.kind == ProviderKind::Claude {
                            "logic passes"
                        } else {
                            "API changes"
                        },
                        interrupted: self.quota == Some(self.kind),
                        completed: self.completed.clone(),
                        tx,
                    }),
                    events,
                    capabilities: Default::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    struct ReviewControl {
        tree: std::path::PathBuf,
        model: Option<String>,
        socket: std::path::PathBuf,
        summary: &'static str,
        interrupted: bool,
        completed: Arc<Notify>,
        tx: mpsc::Sender<SessionEvent>,
    }

    impl SessionControl for ReviewControl {
        fn opened_with(&self) -> Option<ModelReport> {
            self.model.as_ref().map(|m| match m.as_str() {
                "sonnet" => ModelReport::of("claude-sonnet-4-6"),
                _ => ModelReport::of(m),
            })
        }

        fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async move {
                if let Some(message) = self
                    .model
                    .as_deref()
                    .and_then(|m| m.strip_prefix("refuse-"))
                {
                    let half_a_dollar = Usd::parse("0.50").unwrap();
                    if message == "429-tokens-stream" {
                        self.tx
                            .send(SessionEvent::Usage(request_of(35)))
                            .await
                            .map_err(|_| ProviderError::Closed)?;
                    }
                    let usage = match message {
                        "insufficient_quota-partial" => Some(TurnUsage {
                            uncertain: true,
                            ..turn_of(35)
                        }),
                        "429-price-end" => Some(TurnUsage {
                            uncertain: true,
                            ..turn_at(0, half_a_dollar)
                        }),
                        "429-price-only" => Some(turn_at(0, half_a_dollar)),
                        "429-price-known" => Some(turn_at(35, half_a_dollar)),
                        _ => None,
                    };
                    self.tx
                        .send(SessionEvent::TurnEnded {
                            turn_id: turn.id,
                            stop_reason: TurnStop::Failed(classify_provider_error(message)),
                            usage,
                            response_text: String::new(),
                        })
                        .await
                        .map_err(|_| ProviderError::Closed)?;
                    return Ok(());
                }
                if self.model.as_deref() == Some("lost-ack") {
                    self.tx
                        .send(SessionEvent::Usage(request_of(35)))
                        .await
                        .map_err(|_| ProviderError::Closed)?;
                    return Err(ProviderError::Protocol("start acknowledgement lost".into()));
                }
                if matches!(self.model.as_deref(), Some("lost-usage" | "partial-usage")) {
                    let usage =
                        (self.model.as_deref() == Some("partial-usage")).then(|| TurnUsage {
                            uncertain: true,
                            ..turn_of(35)
                        });
                    return self
                        .tx
                        .send(SessionEvent::TurnEnded {
                            turn_id: turn.id,
                            stop_reason: TurnStop::Interrupted,
                            usage,
                            response_text: String::new(),
                        })
                        .await
                        .map_err(|_| ProviderError::Closed);
                }
                // A valid submission alone cannot certify a turn that fails before judgment.
                let summary = if self.interrupted {
                    "unfinished draft"
                } else {
                    self.summary
                };
                let (submission, input) = match self.model.as_deref() {
                    Some("reference-plan") => {
                        let tasks: Vec<_> = (1..=8).map(|i| {
                            let page = format!("page-{i}.md");
                            json!({
                                "id": format!("page-{i}"), "title": format!("Create page {i}"),
                                "scope": [page],
                                "criteria": [{"cmd": format!("test -s {page}"), "proves": "Page contains text", "proof": []}]
                            })
                        }).collect();
                        (
                            Some(
                                json!({"output": "tasks", "value": {"summary": "Write the guide", "tasks": tasks}}),
                            ),
                            505_222,
                        )
                    }
                    Some("reference-writer") => {
                        let id = (1..=8)
                            .find(|i| turn.prompt.contains(&format!("Write page-{i}.")))
                            .unwrap();
                        std::fs::write(
                            self.tree.join(format!("page-{id}.md")),
                            format!("Page {id}\n"),
                        )
                        .unwrap();
                        (None, 550_000)
                    }
                    model => {
                        let input = if model == Some("reference-logic") {
                            600_000
                        } else {
                            100
                        };
                        (
                            Some(json!({ "output": "summary", "value": summary })),
                            input,
                        )
                    }
                };
                if let Some(arguments) = submission {
                    let (mut reader, mut writer) = connect_mcp_socket(&self.socket).await;
                    let result = socket_rpc(
                        &mut reader,
                        &mut writer,
                        1,
                        "tools/call",
                        json!({"name": "submit", "arguments": arguments}),
                    )
                    .await;
                    assert_eq!(result["result"]["isError"], false, "{result}");
                }
                let (stop_reason, charge) = if self.interrupted {
                    self.completed.notified().await;
                    (
                        TurnStop::Failed(classify_provider_error("insufficient_quota")),
                        17,
                    )
                } else {
                    (TurnStop::EndTurn, input)
                };
                self.tx
                    .send(SessionEvent::TurnEnded {
                        turn_id: turn.id,
                        stop_reason,
                        usage: Some(TurnUsage {
                            uncertain: self.model.as_deref() == Some("uncertain-total"),
                            ..turn_of(charge)
                        }),
                        response_text: summary.into(),
                    })
                    .await
                    .map_err(|_| ProviderError::Closed)
            })
        }
        fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            self.completed.notify_one();
            Box::pin(async { Ok(()) })
        }
        fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
        fn resume_handle(&self) -> Option<String> {
            None
        }
    }

    fn reviewers(engine: &Engine, quota: Option<ProviderKind>) -> Arc<TestProviderTrace> {
        let completed = Arc::new(Notify::new());
        let trace = TestProviderTrace::new();
        let calls = trace.clone();
        engine.set_provider_factory(Arc::new(move |kind| {
            Box::new(Reviewer {
                kind,
                quota,
                completed: completed.clone(),
                trace: calls.clone(),
            })
        }));
        trace
    }

    /// Another model for one reviewer opens one session: the review that finished stays as it
    /// was. It counts as what its session ran, so the other reviewer is refused that version even
    /// though the configuration only says `sonnet` and no list gives its newest one.
    ///
    /// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/fold.rs`
    #[tokio::test]
    async fn another_model_for_one_reviewer_keeps_the_finished_review() {
        use yunta_domain::model::ModelPick;
        use yunta_protocol::methods::DecisionResolveParams;
        use yunta_protocol::views::Distinct;

        let tmp = project(false);
        let workflow = tmp.path().join("repo/.yunta/workflows/review.yaml");
        let source = std::fs::read_to_string(&workflow).unwrap().replace(
            "    permissions: read\n",
            "    permissions: read\n    independence: model\n",
        );
        std::fs::write(workflow, source).unwrap();
        let engine = open(&tmp);
        reviewers(&engine, Some(ProviderKind::Codex));
        let run = start(&engine).await;
        let decision = run.decisions.iter().find(|decision| decision.open);
        let decision = decision
            .expect("the review waits on its failure")
            .id
            .clone();
        let shown = engine.get_decision(&run.id, &decision).unwrap();
        let stopped = shown.stopped_on.expect("a reviewer stopped");
        assert_eq!(stopped.runner.as_str(), "compatibility");
        let distinct = stopped.distinct.expect("its reviewers must differ");
        assert_eq!(distinct.by, Distinct::Model);
        let others: Vec<_> = distinct.others.iter().map(|each| &each.name).collect();
        assert_eq!(others, ["Sonnet 4.6"]);

        let trace = reviewers(&engine, None);
        let retry_with = |model: &str| DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: decision.clone(),
            option: yunta_domain::id::OptionId::parse("retry").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: Some(ModelPick {
                model: model.to_owned(),
                ..ModelPick::default()
            }),
            expected_revision: None,
        };
        let alice = || Actor::person("alice", Surface::Cli);
        let before = engine.events_for_run(&run.id).unwrap();
        let refused = engine
            .resolve_decision(&retry_with("claude/claude-sonnet-4-6"), alice())
            .await
            .unwrap_err();
        assert_eq!(refused.rule.as_deref(), Some("reviewers_share_model"));
        assert_eq!(engine.events_for_run(&run.id).unwrap(), before);

        let done = engine
            .resolve_decision(&retry_with("claude/claude-opus-5-5"), alice())
            .await
            .unwrap();
        assert_eq!(done.status, RunStatus::Finished, "{done:#?}");
        assert_eq!(*trace.opened_providers.lock().unwrap(), ["claude"]);
        let last = done.sessions.last().unwrap();
        assert_eq!(last.runner, "compatibility");
        assert_eq!(last.model_name, "Opus 5.5");
    }

    #[tokio::test]
    async fn complete_turn_with_uncertain_breakdown_releases_the_unused_balance() {
        let tmp = project(false);
        let config = tmp.path().join("repo/.yunta/config.yaml");
        let source = std::fs::read_to_string(&config)
            .unwrap()
            .replace("model: sonnet", "model: uncertain-total");
        std::fs::write(config, source).unwrap();
        let person = tmp.path().join("person");
        std::fs::create_dir_all(&person).unwrap();
        std::fs::write(
            person.join("config.yaml"),
            "version: 1\nlimits:\n  tokens_per_run: 400\n",
        )
        .unwrap();
        let engine = open(&tmp);
        let trace = reviewers(&engine, None);
        let run = start(&engine).await;
        assert_eq!(run.status, RunStatus::Finished);
        assert_eq!(trace.opened_providers.lock().unwrap().len(), 2);
        assert_eq!(tokens_used(&run), 200);
        assert_eq!(tokens_left(&run), Some(200));
        assert_eq!(tokens_set_aside(&run), 0);
        assert!(run
            .sessions
            .iter()
            .any(|s| s.accounting.as_ref().is_some_and(|a| a.uncertain)));
    }

    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/providers/src/port.rs`
    #[tokio::test]
    async fn refused_turns_release_only_reservations_without_observed_spend() {
        for message in [
            "insufficient_quota",
            "401",
            "429",
            "insufficient_quota-partial",
            "429-tokens-stream",
            "429-price-end",
            "429-price-only",
            "429-price-known",
        ] {
            let tmp = project(false);
            let config = tmp.path().join("repo/.yunta/config.yaml");
            let mut source = std::fs::read_to_string(&config)
                .unwrap()
                .replace("model: sonnet", &format!("model: refuse-{message}"));
            source.push_str("limits:\n  tokens_per_run: 100\n  tokens_per_session: 100\n");
            std::fs::write(config, source).unwrap();
            let engine = open(&tmp);
            let trace = reviewers(&engine, None);
            let blocked = start(&engine).await;
            assert_eq!(trace.opened_providers.lock().unwrap().len(), 1);
            // A rate limit stops the run until its time; an account's refusal of the runner, a
            // spent quota or a refused credential, waits on the person's failure decision.
            let refused_by_account = !message.starts_with("429");
            assert_eq!(
                blocked.status,
                if refused_by_account {
                    RunStatus::Waiting
                } else {
                    RunStatus::Stopped
                },
                "{message}"
            );
            drop(engine);
            let run = open(&tmp).get_run(&blocked.id).unwrap();
            if message.ends_with("-partial") || message == "429-tokens-stream" {
                assert_eq!((tokens_used(&run), tokens_set_aside(&run)), (35, 65));
                assert_eq!(tokens_left(&run), Some(0));
            } else if message == "429-price-known" {
                assert_eq!((tokens_used(&run), tokens_set_aside(&run)), (35, 0));
                assert_eq!(tokens_left(&run), Some(65));
            } else if message.starts_with("429-price-") {
                assert_eq!(
                    (tokens_used(&run), tokens_set_aside(&run)),
                    (0, 100),
                    "{message}"
                );
                assert_eq!(tokens_left(&run), Some(0));
            } else {
                assert_eq!(
                    (tokens_used(&run), tokens_set_aside(&run)),
                    (0, 0),
                    "{message}"
                );
                assert_eq!(tokens_left(&run), Some(100), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn incomplete_handoffs_keep_the_balance_and_any_reported_usage_on_restart() {
        for (model, observed) in [("lost-ack", 35), ("lost-usage", 0), ("partial-usage", 35)] {
            let tmp = project(false);
            let config = tmp.path().join("repo/.yunta/config.yaml");
            let mut source = std::fs::read_to_string(&config)
                .unwrap()
                .replace("model: sonnet", &format!("model: {model}"));
            source.push_str("limits:\n  tokens_per_run: 100\n  tokens_per_session: 100\n");
            std::fs::write(config, source).unwrap();
            let engine = open(&tmp);
            let trace = reviewers(&engine, None);
            let blocked = start(&engine).await;
            assert_eq!(trace.opened_providers.lock().unwrap().len(), 1);
            drop(engine);
            let run = open(&tmp).get_run(&blocked.id).unwrap();
            assert_eq!(run.status, RunStatus::Waiting);
            assert_eq!(
                (tokens_used(&run), tokens_set_aside(&run)),
                (observed, 100 - observed),
                "{model}"
            );
            assert_eq!(tokens_left(&run), Some(0));
            assert!(run
                .sessions
                .iter()
                .any(|s| s.accounting.as_ref().is_some_and(|a| a.uncertain)));
        }
    }

    /// Reached by: `packs/fragua/workflows/fragua-guided.yaml`, `crates/engine/src/engine.rs`
    #[tokio::test]
    async fn opting_into_independent_controls_preserves_open_runs_and_gate_answers() {
        let root = TempDir::new().unwrap();
        let repo = root.path().join("repo");
        let project = repo.join(".yunta");
        std::fs::create_dir_all(project.join("workflows")).unwrap();
        std::fs::create_dir_all(project.join("prompts")).unwrap();
        let config = format!(
            "# Local choices\n{}",
            include_str!("../../domain/tests/fixtures/pack-config.yaml")
                .replace("cargo test", "echo ok")
        );
        std::fs::write(project.join("config.yaml"), &config).unwrap();
        let pack = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packs/fragua");
        for entry in std::fs::read_dir(pack.join("prompts")).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(
                entry.path(),
                project.join("prompts").join(entry.file_name()),
            )
            .unwrap();
        }
        for name in ["fragua", "fragua-guided"] {
            let file = format!("workflows/{name}.yaml");
            std::fs::copy(pack.join(&file), project.join(file)).unwrap();
        }
        std::fs::write(repo.join("app.txt"), "base\n").unwrap();
        init_git_repo(&repo, root.path());
        let engine = open(&root);
        engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
        let person = Actor::person("alice", Surface::Cli);
        let mut request = RunRequest {
            workflow: "fragua".into(),
            ask_always: true,
            request: Some("Fix app.txt".into()),
            ..Default::default()
        };
        let original = engine.start_run(&request, person.clone()).await.unwrap();
        assert!(
            original
                .decisions
                .iter()
                .any(|d| d.open && d.node.as_str() == "kind"),
            "{original:?}"
        );
        request.workflow = "fragua-guided".into();
        request.ask_always = false;
        let guided = engine.start_run(&request, person.clone()).await.unwrap();
        assert!(
            guided
                .decisions
                .iter()
                .any(|d| d.open && d.node.as_str() == "approve-plan"),
            "{guided:?}"
        );
        request.gates.insert(
            yunta_domain::id::GateId::parse("depth").unwrap(),
            OptionId::parse("quick").unwrap(),
        );
        let preview = engine.preflight(&request).unwrap();
        assert!(
            preview.issues.iter().any(|issue| issue.kind
                == yunta_protocol::views::PreflightIssueKind::OverrideInvalid {
                    rule: "unknown_gate".into()
                }
                && issue.message.contains("depth")),
            "{preview:?}"
        );
        assert_eq!(
            engine
                .start_run(&request, person.clone())
                .await
                .unwrap_err()
                .rule
                .as_deref(),
            Some("unknown_gate")
        );
        request.workflow = "fragua".into();
        request.gates.insert(
            yunta_domain::id::GateId::parse("kind").unwrap(),
            OptionId::parse("bug").unwrap(),
        );
        let restored = engine.start_run(&request, person).await.unwrap();
        assert!(restored
            .route
            .nodes
            .iter()
            .any(|n| n.path.as_str() == "depth"));
        drop(engine);
        let reopened = open(&root);
        for snapshot in [original, guided] {
            let current = reopened.get_run(&snapshot.id).unwrap();
            assert_eq!(current.revision, snapshot.revision);
            assert_eq!(current.decisions, snapshot.decisions);
            assert_eq!(current.route, snapshot.route);
        }
        assert_eq!(
            std::fs::read_to_string(project.join("config.yaml")).unwrap(),
            config
        );
    }

    /// A session over its own cap, while the run's budget still fits the next session, asks for
    /// a grant to its node and not to the run.
    #[tokio::test]
    async fn a_session_overrun_asks_for_a_grant_to_its_node_when_the_next_slot_fits() {
        let tmp = project(false);
        let config = tmp.path().join("repo/.yunta/config.yaml");
        let mut source = std::fs::read_to_string(&config).unwrap();
        source.push_str("limits:\n  tokens_per_run: 600\n  tokens_per_session: 90\n");
        std::fs::write(config, source).unwrap();
        let engine = open(&tmp);
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::CountsFirst {
                input: 100,
                output: 0,
            },
            TestProviderTrace::new(),
        ));
        let run = start(&engine).await;
        let id = &run.decisions.iter().find(|d| d.open).unwrap().id;
        let decision = engine.get_decision(&run.id, id).unwrap();
        assert_eq!(
            decision.question,
            "review reached its limit: 100 tokens, over its limit of 90 for one session"
        );
        let grant = decision
            .menu
            .iter()
            .find(|e| e.option.as_str() == "grant" && e.offered)
            .and_then(|e| e.grant.as_ref())
            .expect("the decision offers a grant");
        assert_eq!(
            (grant.cap, grant.node.as_ref().map(NodePath::as_str)),
            (yunta_domain::event::CapKind::SessionTokens, Some("review"))
        );
    }

    /// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/projection.rs`
    #[tokio::test]
    async fn eight_integrated_tasks_and_one_review_survive_a_budget_stop_and_restart() {
        let tmp = project(false);
        let project = tmp.path().join("repo/.yunta");
        let person = tmp.path().join("person");
        std::fs::create_dir_all(&person).unwrap();
        std::fs::write(
            person.join("config.yaml"),
            "version: 1\nlimits:\n  tokens_per_run: 6000000\n  tokens_per_session: 600000\n",
        )
        .unwrap();
        std::fs::write(
            project.join("config.yaml"),
            r#"version: 1
runners:
  planner: {provider: claude, model: reference-plan}
  builder: {provider: claude, model: reference-writer}
  logic: {provider: claude, model: reference-logic}
  compatibility: {provider: codex, model: gpt-6.3-astra}
"#,
        )
        .unwrap();
        std::fs::write(project.join("workflows/review.yaml"), r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, runner: planner, prompt: Plan pages, outputs: {tasks: tasks}}
  build: {kind: tasks, runner: builder, plan: nodes.plan.tasks, concurrency: 1, prompt: "Write ${task.id}."}
  review:
    kind: agent
    after: [build]
    permissions: read
    runners: [logic, compatibility]
    prompt: Review the guide
    outputs: {summary: text}
"#).unwrap();
        let engine = open(&tmp);
        let calls = reviewers(&engine, None);
        let run = start(&engine).await;
        assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
        assert_eq!(run.tasks.len(), 8, "{run:?}");
        assert!(
            run.tasks
                .iter()
                .all(|t| t.state == TaskState::Done && t.commit.is_some()),
            "{run:?}"
        );
        assert_eq!(run.review_progress(), (1, 2), "{run:?}");
        assert_eq!(calls.opened_providers.lock().unwrap().len(), 10);
        assert_eq!(tokens_used(&run), 5_505_222);
        assert_eq!(tokens_left(&run), Some(494_778));
        let decision = run.decisions.iter().find(|d| d.open).unwrap();
        assert_eq!(decision.kind, yunta_domain::event::DecisionKind::Cap);
        assert_eq!(decision.node.as_str(), "review");
        let view = engine.get_decision(&run.id, &decision.id).unwrap();
        assert!(
            view.question.ends_with(
                "5.51M tokens used of the run's 6M, and the next session sets aside 600K"
            ),
            "{}",
            view.question
        );
        assert!(view
            .menu
            .iter()
            .any(|item| item.offered && item.option.as_str() == "grant"));
        drop(engine);

        let recovered = open(&tmp);
        let resumed = reviewers(&recovered, None);
        let reply = yunta_protocol::methods::DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: decision.id.clone(),
            option: yunta_domain::id::OptionId::parse("grant").unwrap(),
            expected_revision: Some(run.revision),
            text: Some("105222".into()),
            notes: Vec::new(),
            answers: BTreeMap::new(),
            model: None,
        };
        let done = recovered
            .resolve_decision(&reply, Actor::person("owner", Surface::Cli))
            .await
            .unwrap();
        assert_eq!(done.status, RunStatus::Finished, "{done:?}");
        assert_eq!(done.review_progress(), (2, 2));
        assert_eq!(done.tasks, run.tasks);
        assert_eq!(tokens_allowed(&done), Some(6_105_222));
        assert_eq!(tokens_used(&done), 5_505_322);
        assert_eq!(*resumed.opened_providers.lock().unwrap(), ["codex"]);
    }

    #[tokio::test]
    async fn a_second_role_waits_for_its_full_allocation_before_open() {
        let tmp = project(false);
        let config = tmp.path().join("repo/.yunta/config.yaml");
        let mut source = std::fs::read_to_string(&config).unwrap();
        source.push_str("limits:\n  tokens_per_run: 600050\n  tokens_per_session: 600000\n");
        std::fs::write(config, source).unwrap();
        let engine = open(&tmp);
        let trace = reviewers(&engine, None);
        let run = start(&engine).await;
        assert_eq!(run.status, RunStatus::Waiting, "{run:?}");
        assert_eq!(trace.opened_providers.lock().unwrap().len(), 1);
        assert_eq!(tokens_used(&run), 100);
        assert_eq!(tokens_left(&run), Some(599950));
        assert_eq!(run.review_progress(), (1, 2));
        let decision = run.decisions.iter().find(|d| d.open).unwrap();
        assert_eq!(decision.kind, yunta_domain::event::DecisionKind::Cap);
        let question = engine.get_decision(&run.id, &decision.id).unwrap().question;
        assert!(
            question.ends_with(
                "100 tokens used of the run's 600.05K, and the next session sets aside 600K"
            ),
            "{question}"
        );
        let mut reply = yunta_protocol::methods::DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: decision.id.clone(),
            option: yunta_domain::id::OptionId::parse("grant").unwrap(),
            expected_revision: Some(run.revision),
            text: Some("fifty".into()),
            notes: Vec::new(),
            answers: BTreeMap::new(),
            model: None,
        };
        let actor = Actor::person("owner", Surface::Cli);
        let not_an_amount = engine
            .resolve_decision(&reply, actor.clone())
            .await
            .unwrap_err();
        assert_eq!(not_an_amount.rule.as_deref(), Some("grant_amount"));
        assert_eq!(engine.get_run(&run.id).unwrap().revision, run.revision);
        reply.text = Some("50".into());
        let done = engine
            .resolve_decision(&reply, actor.clone())
            .await
            .unwrap();
        assert_eq!(done.status, RunStatus::Finished, "{done:?}");
        assert_eq!(trace.opened_providers.lock().unwrap().len(), 2);
        assert_eq!(tokens_allowed(&done), Some(600_100));
        assert_eq!(tokens_used(&done), 200);
        assert_eq!(
            engine
                .resolve_decision(&reply, actor)
                .await
                .unwrap()
                .revision,
            done.revision
        );
    }

    #[tokio::test]
    async fn repeated_profiles_have_separate_seats_and_cannot_be_collapsed_by_an_override() {
        let tmp = project(false);
        let workflow = tmp.path().join("repo/.yunta/workflows/review.yaml");
        let source = std::fs::read_to_string(&workflow)
            .unwrap()
            .replace("[logic, compatibility]", "[logic, logic]");
        std::fs::write(&workflow, &source).unwrap();
        let engine = open(&tmp);
        let trace = reviewers(&engine, None);
        let run = start(&engine).await;
        assert_eq!(run.status, RunStatus::Finished);
        assert_eq!(run.review_progress(), (2, 2));
        assert_eq!(trace.opened_providers.lock().unwrap().len(), 2);
        let request = RunRequest {
            workflow: "review".into(),
            runners: BTreeMap::from([("review".into(), RunnerName::parse("logic").unwrap())]),
            ..Default::default()
        };
        assert!(!engine.preflight(&request).unwrap().ok());
        let err = engine
            .start_run(&request, Actor::person("alice", Surface::Cli))
            .await
            .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("review_roles_required"));
        assert_eq!(trace.opened_providers.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn provider_independence_rejects_two_aliases_of_the_same_cli_before_open() {
        let tmp = project(false);
        let project = tmp.path().join("repo/.yunta");
        let config = project.join("config.yaml");
        let source = std::fs::read_to_string(&config).unwrap().replace(
            "compatibility: {provider: codex",
            "compatibility: {provider: claude",
        );
        std::fs::write(config, source).unwrap();
        let workflow = project.join("workflows/review.yaml");
        let source = std::fs::read_to_string(&workflow)
            .unwrap()
            .replace("    runners:", "    independence: provider\n    runners:");
        std::fs::write(workflow, source).unwrap();
        let engine = open(&tmp);
        let trace = reviewers(&engine, None);
        let refusal = engine
            .start_run(
                &RunRequest {
                    workflow: "review".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap_err();
        assert_eq!(refusal.rule.as_deref(), Some("reviewers_share_provider"));
        assert_eq!(
            refusal.problem,
            "logic and compatibility would both run on Claude Code in review, and this step asks for different providers."
        );
        assert_eq!(
            refusal.fix.as_deref(),
            Some("Pick another model for one of them.")
        );
        assert!(engine.list_runs().unwrap().is_empty());
        assert!(trace.opened_providers.lock().unwrap().is_empty());
    }

    async fn recover(quota: ProviderKind, covered: &str, pending: &str) {
        let tmp = project(false);
        let workflow = tmp.path().join("repo/.yunta/workflows/review.yaml");
        let source = std::fs::read_to_string(&workflow)
            .unwrap()
            .replace("    runners:", "    independence: model\n    runners:");
        std::fs::write(workflow, source).unwrap();
        let engine = open(&tmp);
        let initial = reviewers(&engine, Some(quota));
        let stopped = stop_at_decision(&engine, &start(&engine).await).await;
        assert_eq!(stopped.status, RunStatus::Stopped, "{stopped:?}");
        assert_eq!(stopped.stop_reason, Some(StopReason::Person));
        assert_eq!(tokens_used(&stopped), 117);
        assert_eq!(initial.opened_providers.lock().unwrap().len(), 2);
        let first = stopped
            .sessions
            .iter()
            .find(|s| s.runner == covered)
            .unwrap();
        let cut = engine.events_for_run(&stopped.id).unwrap();
        assert!(!cut
            .iter()
            .any(|event| matches!(event.body, EventBody::NodeFinished { .. })));
        drop(engine);

        let engine = open(&tmp);
        let retry = reviewers(&engine, None);
        let done = resume(&engine, &stopped, None).await;
        assert_eq!(done.status, RunStatus::Finished, "{done:?}");
        assert_eq!(
            retry.opened_providers.lock().unwrap().as_slice(),
            &[quota.as_str()],
            "the completed {covered} review must survive a restart"
        );
        assert_eq!(tokens_used(&done), 217);
        assert_eq!(done.head_commit, stopped.head_commit);
        let reports = |events: &[yunta_domain::event::Event]| {
            events
                .iter()
                .map(|event| serde_json::to_value(&event.body).unwrap())
                .filter(|body| body["kind"] == "review_completed")
                .collect::<Vec<_>>()
        };
        let saved = reports(&cut);
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert_eq!(saved[0]["role"], covered);
        assert_eq!(saved[0]["session"], first.id.as_str());
        let all = reports(&engine.events_for_run(&done.id).unwrap());
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(all[0], saved[0]);
        assert_eq!(all[1]["role"], pending);
        for report in all {
            assert_eq!(report["candidate"], stopped.head_commit);
            let session = done
                .sessions
                .iter()
                .find(|s| report["session"] == s.id.as_str())
                .unwrap();
            assert_eq!(report["role"], session.runner);
            assert_eq!(session.accounting.as_ref().unwrap().tokens.total(), 100);
            let expected = if session.runner == "logic" {
                "logic passes"
            } else {
                "API changes"
            };
            assert_eq!(report["outputs"]["summary"], expected);
        }
        // A flat read keeps the last declared role even when its result arrives first.
        let state = engine.fold_run_state(&done.id).unwrap();
        assert_eq!(
            state.nodes[&NodePath::parse("review").unwrap()].outputs
                [&OutputName::parse("summary").unwrap()],
            "API changes"
        );
        assert!(engine.verify_run(&done.id).unwrap().ok);
    }

    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/fold.rs`
    #[tokio::test]
    async fn a_dirty_review_checkout_cannot_reuse_a_report_or_start_another_role() {
        let tmp = project(false);
        let engine = open(&tmp);
        let _trace = reviewers(&engine, Some(ProviderKind::Codex));
        let stopped = stop_at_decision(&engine, &start(&engine).await).await;
        assert_eq!(stopped.status, RunStatus::Stopped);
        let path = &engine
            .events_for_run(&stopped.id)
            .unwrap()
            .iter()
            .rev()
            .find_map(|e| match &e.body {
                EventBody::TreeLeased { tree, .. } => Some(tree.clone()),
                _ => None,
            })
            .expect("review checkout");
        std::fs::write(std::path::Path::new(path).join("unreviewed"), "new text").unwrap();
        drop(engine);
        let engine = open(&tmp);
        let trace = reviewers(&engine, None);
        let next = resume(&engine, &stopped, None).await;
        assert_ne!(next.status, RunStatus::Finished);
        assert!(trace.opened_providers.lock().unwrap().is_empty());
        assert!(std::path::Path::new(path).join("unreviewed").exists());
    }

    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/prompt.rs`
    #[tokio::test]
    async fn changed_skill_requires_both_reviewers_to_read_the_same_instructions() {
        let tmp = project(false);
        let project = tmp.path().join("repo/.yunta");
        let workflow = project.join("workflows/review.yaml");
        let source = std::fs::read_to_string(&workflow)
            .unwrap()
            .replace("    runners:", "    skills: [review-guide]\n    runners:");
        std::fs::write(&workflow, source).unwrap();
        let directory = project.join("skills/review-guide");
        std::fs::create_dir_all(&directory).unwrap();
        let skill = directory.join("SKILL.md");
        std::fs::write(&skill, "Check names").unwrap();
        let engine = open(&tmp);
        let _initial = reviewers(&engine, Some(ProviderKind::Codex));
        let stopped = stop_at_decision(&engine, &start(&engine).await).await;
        assert_eq!(stopped.stop_reason, Some(StopReason::Person));
        drop(engine);

        std::fs::write(&skill, "Check names and types").unwrap();
        let engine = open(&tmp);
        let retry = reviewers(&engine, None);
        let done = resume(&engine, &stopped, None).await;
        assert_eq!(done.status, RunStatus::Finished, "{done:?}");
        assert_eq!(done.head_commit, stopped.head_commit);
        assert_eq!(retry.opened_providers.lock().unwrap().len(), 2);
        assert_eq!(tokens_used(&done), 317);
    }

    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/knowledge.rs`
    #[tokio::test]
    async fn changed_knowledge_requires_both_reviewers_to_read_the_same_snapshot() {
        let tmp = project(false);
        let engine = open(&tmp);
        let _initial = reviewers(&engine, Some(ProviderKind::Codex));
        let stopped = stop_at_decision(&engine, &start(&engine).await).await;
        assert_eq!(stopped.stop_reason, Some(StopReason::Person));
        drop(engine);
        let guide = tmp.path().join("repo/guidance");
        std::fs::create_dir_all(&guide).unwrap();
        std::fs::write(
            guide.join("rules.md"),
            "# Conventions\nCheck public types.\n",
        )
        .unwrap();
        let engine = open(&tmp);
        engine
            .knowledge()
            .register_project_source(
                serde_json::from_value(serde_json::json!({
                    "source_id": "rules", "kind": "local", "location": "guidance", "mode": "inject"
                }))
                .unwrap(),
            )
            .unwrap();
        let retry = reviewers(&engine, None);
        let done = resume(&engine, &stopped, None).await;
        assert_eq!(done.status, RunStatus::Finished, "{done:?}");
        assert_eq!(done.head_commit, stopped.head_commit);
        assert_eq!(retry.opened_providers.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn retry_only_the_second_reviewer_after_quota() {
        recover(ProviderKind::Codex, "logic", "compatibility").await;
    }

    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/fold.rs`
    #[tokio::test]
    async fn retry_only_the_first_reviewer_when_the_second_finishes_first() {
        recover(ProviderKind::Claude, "compatibility", "logic").await;
    }

    /// Reached by: `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/exec_loop/session.rs`
    #[tokio::test]
    async fn implementation_override_ends_before_review() {
        let tmp = project(true);
        let engine = open(&tmp);
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AlwaysQuotaExhausted,
            TestProviderTrace::new(),
        ));
        let stopped = stop_at_decision(&engine, &start(&engine).await).await;
        assert_eq!(stopped.status, RunStatus::Stopped, "{stopped:?}");
        engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
        let done = resume(&engine, &stopped, Some("substitute")).await;
        assert_eq!(done.status, RunStatus::Finished, "{done:?}");
        let mut reviewers = done
            .sessions
            .iter()
            .filter(|s| s.node.as_str() == "review")
            .map(|s| s.runner.as_str())
            .collect::<Vec<_>>();
        reviewers.sort_unstable();
        assert!(done
            .sessions
            .iter()
            .any(|s| s.node.as_str() == "build" && s.runner == "substitute"));
        assert_eq!(reviewers, ["compatibility", "logic"]);
    }
}
