//! MCP and rail helpers plus grant-turn verifications for `multi_turn_session`.

use std::sync::Arc;

use async_trait::async_trait;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::ServiceExt;
use yunta_core::events::{EventDraft, EventPayload, SessionEvent};
use yunta_core::port::{AgentEvent, AgentOutcome, SessionOpenRequest, TurnRequest};
use yunta_core::process::SearchPath;
use yunta_core::protected::Protected;
use yunta_core::{
    ContentHash, Criterion, LoopUntil, NodeId, NodeKind, PromptSource, RunId, RunnerCandidate,
    ScopeExpansion, ScopeExpansionMode, ScopeGlob, Seq, SessionId, Task, ToolNaming, Workflow,
};
use yunta_engine::scope_expansion::GrantWindow;
use yunta_engine::{
    CheckoutPool, HostOf, KeepsOutput, Memo, RunToolsAccess, RunToolsHost, ScopeGovernance,
    SessionObserver, SessionSetup, Unit, UnitId, UnitRef,
};
use yunta_storage::{Storage, StorageError};
use yunta_testkit::{init_repo, Owner};
use yunta_testkit_core::FixedClock;

pub(super) struct ObserverLog {
    storage: yunta_storage::AsyncStorage,
    run_id: RunId,
}

impl ObserverLog {
    pub(super) fn new(storage: &Storage, run_id: RunId) -> Self {
        Self {
            storage: storage.async_handle(),
            run_id,
        }
    }
}

#[async_trait]
impl KeepsOutput for ObserverLog {
    async fn keep_output(
        &self,
        _output: &yunta_engine::process::CommandOutput,
    ) -> std::io::Result<ContentHash> {
        Ok(yunta_core::sha256_hex(b"kept"))
    }
    async fn kept_output(&self, _hash: &ContentHash) -> Option<Vec<u8>> {
        None
    }
}

#[async_trait]
impl SessionObserver for ObserverLog {
    async fn record(
        &self,
        node_id: &NodeId,
        payload: EventPayload,
    ) -> std::result::Result<Seq, StorageError> {
        let draft = EventDraft::new(self.run_id.clone(), Some(node_id.clone()), payload)
            .expect("valid test event draft");
        self.storage
            .append(draft, jiff::Timestamp::UNIX_EPOCH)
            .await
    }

    async fn refused_writes(
        &self,
        _sessions: &[SessionId],
    ) -> std::result::Result<Vec<yunta_core::events::ToolTarget>, StorageError> {
        Ok(Vec::new())
    }

    fn process_registry(&self) -> Option<&yunta_engine::ProcessRegistry> {
        None
    }
}

pub(super) fn task_governance<'a>(
    scope_expansion: Option<&'a ScopeExpansion>,
    grants: &'a GrantWindow,
    protected: Arc<Protected>,
) -> ScopeGovernance<'a> {
    ScopeGovernance {
        permissions: None,
        profile: yunta_core::port::PermissionProfile::Edit,
        scope_expansion,
        max_expansion_files: 5,
        grants,
        already_granted_paths: &[],
        beside: &[],
        protected,
    }
}

pub(super) async fn request_scope_and_assert_refused(req: SessionOpenRequest) -> Vec<AgentEvent> {
    let rail = req.rail.unwrap();
    let (_, denied) = tokio::task::spawn_blocking(move || post_before_write(&rail, "b.txt"))
        .await
        .unwrap();
    assert!(denied.contains("write refused"), "{denied}");
    let ep = req.run_tools_endpoint.unwrap();
    call_mcp_tool(
        &ep.url,
        ep.token.expose(),
        "yunta_request_scope_expansion",
        serde_json::json!({ "paths": ["b.txt"], "reason": "need b", "proposed_criterion": { "cmd": "test -f b.txt" } }),
    )
    .await;
    completed_turn("requested")
}

pub(super) async fn verify_granted_and_write(
    req: SessionOpenRequest,
    turn: TurnRequest,
) -> Vec<AgentEvent> {
    assert!(turn.prompt.contains("was granted"), "{}", turn.prompt);
    let rail = req.rail.unwrap();
    let (status, body) = tokio::task::spawn_blocking(move || post_before_write(&rail, "b.txt"))
        .await
        .unwrap();
    assert!(
        status.starts_with("HTTP/1.1 200") && !body.contains("write refused"),
        "{status} {body}"
    );
    let ep = req.run_tools_endpoint.unwrap();
    let task_view = call_mcp_tool(
        &ep.url,
        ep.token.expose(),
        "yunta_task",
        serde_json::json!({}),
    )
    .await;
    assert!(task_view.contains("b.txt"), "{task_view}");
    std::fs::write(req.cwd.join("b.txt"), "granted\n").unwrap();
    completed_turn("done")
}

pub(super) fn simple_task(scope: &[&str], cmd: &str) -> Task {
    Task {
        id: "T1".into(),
        title: "Work".to_string(),
        notes: None,
        description: None,
        depends_on: Vec::new(),
        changes: Vec::new(),
        outcome: None,
        uses: Vec::new(),
        invariants: Vec::new(),
        scope: scope.iter().map(|s| ScopeGlob::from(*s)).collect(),
        criteria: vec![Criterion {
            cmd: cmd.to_string(),
            r#type: None,
            proves: None,
        }],
    }
}

pub(super) async fn call_mcp_tool(
    url: &str,
    token: &str,
    tool: &str,
    args: serde_json::Value,
) -> String {
    let config = StreamableHttpClientTransportConfig::with_uri(url.to_string())
        .auth_header(token.to_string());
    let transport = StreamableHttpClientTransport::with_client(reqwest::Client::default(), config);
    let client = ().serve(transport).await.unwrap();
    let mut params = CallToolRequestParams::new(tool.to_string());
    if let Some(obj) = args.as_object() {
        params = params.with_arguments(obj.clone());
    }
    let result = client.call_tool(params).await.unwrap();
    assert!(
        !result.is_error.unwrap_or(false),
        "tool {tool} error: {result:?}"
    );
    let text = result
        .content
        .iter()
        .filter_map(|c| c.as_text())
        .map(|t| t.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    client.cancel().await.unwrap();
    text
}

pub(super) fn post_before_write(
    rail: &yunta_core::rail::RailEndpoint,
    path: &str,
) -> (String, String) {
    use std::io::{Read, Write};
    let authority = rail
        .url
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap();
    let body = serde_json::json!({ "session_id": "scripted-session-1", "act": { "event": "before-write", "paths": [path] } }).to_string();
    let mut stream = std::net::TcpStream::connect(authority).unwrap();
    write!(
        stream,
        "POST /rail/before-write HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        rail.token.expose(),
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    (response.lines().next().unwrap_or("").to_string(), response)
}

pub(super) fn opened_events(events: &[yunta_core::events::StoredEvent]) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(
                e.payload(),
                Some(EventPayload::Session(SessionEvent::Opened(_)))
            )
        })
        .count()
}

pub(super) fn completed_turn(summary: &str) -> Vec<AgentEvent> {
    vec![AgentEvent::Completed {
        result: AgentOutcome {
            summary: summary.to_string(),
        },
    }]
}

pub(super) fn init_test_dirs(
    root: &std::path::Path,
    run_id: &RunId,
) -> (std::path::PathBuf, std::path::PathBuf, Storage) {
    let (worktree, run_dir) = (root.join("worktree"), root.join("run"));
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&run_dir).unwrap();
    init_repo(&worktree);
    let storage = Storage::open(&root.join("yunta.db")).unwrap();
    let created = yunta_core::events::EventPayload::Run(yunta_core::events::RunEvent::Created(
        yunta_core::events::RunCreatedPayload {
            checkout: None,
            manifest_hash: yunta_core::sha256_hex(b"mt"),
            inputs: Default::default(),
            mode: "default".into(),
            promoted_from: None,
            yunta_schema: None,
            base_branch: "main".to_string(),
            base_commit: yunta_core::CommitSha::from("abc1234"),
            environment: None,
            left_out: Vec::new(),
            opens_on_base: false,
        },
    ));
    let draft = yunta_core::events::EventDraft::new(run_id.clone(), None, created).unwrap();
    storage.append(&draft, &FixedClock).unwrap();
    (worktree, run_dir, storage)
}

pub(super) fn task_setup(
    root: &std::path::Path,
    worktree: &std::path::Path,
    run_dir: &std::path::Path,
    run_id: &RunId,
    storage: &Storage,
    with_run_tools: bool,
) -> SessionSetup {
    let mut setup = SessionSetup::bare(
        run_id.clone(),
        run_dir.to_path_buf(),
        NodeId::from_static("work"),
        RunnerCandidate {
            adapter: "mock".into(),
            model: Some("mock-model".into()),
            agent: None,
            effort: None,
        },
    );
    if with_run_tools {
        setup.run_tools = Some(make_run_tools(root, worktree, run_dir, run_id, storage));
    }
    setup
}

pub(super) fn scope_expansion(mode: ScopeExpansionMode) -> ScopeExpansion {
    ScopeExpansion {
        mode,
        retired_within: None,
        max_per_run: None,
    }
}

pub(super) async fn make_unit(
    owner: &Owner,
    run_id: &RunId,
    task_id: &yunta_core::TaskId,
    worktree: &std::path::Path,
) -> Unit {
    let from = yunta_engine::head_tree(worktree, owner.supervision())
        .await
        .unwrap();
    let base = yunta_engine::head_commit(worktree, owner.supervision())
        .await
        .unwrap();
    Unit {
        who: UnitId::Task(task_id.as_str().into()),
        worktree: worktree.to_path_buf(),
        base,
        from,
        keeps: UnitRef::of(run_id, &UnitId::Task("mt".into()), 1),
    }
}

fn make_run_tools(
    root: &std::path::Path,
    worktree: &std::path::Path,
    run_dir: &std::path::Path,
    run_id: &RunId,
    storage: &Storage,
) -> RunToolsAccess {
    let wf = Workflow::parse("name: w\nnodes:\n  - { id: work, kind: loop, runner: e, until: all_tasks_complete, prompt: p, scope_expansion: { mode: rules } }\n").unwrap();
    let clock = Arc::new(FixedClock);
    let host = Arc::new(RunToolsHost::new(
        &wf,
        HostOf {
            storage: storage.async_handle(),
            run_id: run_id.clone(),
            clock: clock.clone(),
            observer: None,
            run_dir: run_dir.to_path_buf(),
            max_artifact_bytes: None,
            redactor: yunta_core::Redactor::default(),
            memo: Arc::new(Memo::new(yunta_core::sha256_hex(b"mt"))),
            pool: CheckoutPool::new(&root.join("pool"), worktree, run_dir, clock),
            process_registry: None,
            subprocess_vars: Vec::new(),
            search_path: SearchPath::default(),
            environment: None,
            worktree: worktree.to_path_buf(),
            suite: None,
            formatters: Vec::new(),
        },
    ));
    RunToolsAccess {
        host,
        node: NodeId::from_static("work"),
        node_kind: NodeKind::Loop {
            until: LoopUntil::AllTasksComplete,
            prompt: PromptSource::Inline("p".into()),
            concurrency: None,
            scope_expansion: None,
        },
        declared: Vec::new(),
        naming: ToolNaming::Bare,
        skills: Vec::new(),
    }
}
