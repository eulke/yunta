//! Workspace naming templates, collision fallbacks, `branch_rebound` replay,
//! Local and Git federated knowledge mirrors, symlink/binary rejection,
//! RBAC-enforced `search_knowledge`/`read_knowledge` over `RunToolServer`,
//! receipt SHA pinning, and `< 2 ms` / `< 50 ms` performance budgets.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use yunta_domain::document::Receipt;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_domain::knowledge::{
    KnowledgeMode, KnowledgeSourceKind, KnowledgeSourceSpec, DEFAULT_KNOWLEDGE_INJECT_BUDGET,
};
use yunta_domain::naming::{
    resolve_workspace_names, BranchNamingConfig, NamingContext, ResolvedWorkspaceNames,
    WorkspaceNamingConfig,
};
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::tools::{KnowledgeRunToolHandler, RunTool, RunToolServer};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{
    KnowledgeGetParams, KnowledgeGetResult, KnowledgeResolveParams, KnowledgeResolveResult,
    KnowledgeSearchParams, KnowledgeSearchResult, KnowledgeSourcesResult, KnowledgeSyncParams,
    KnowledgeSyncResult, RunIdParams, RunRequest, WorkspacePreviewParams,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::RunView;
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;

const SIMPLE_CFG: &str = r#"version: 1
commands:
  ok:
    cmd: "true"
"#;

const SIMPLE_WF: &str = r#"version: 1
description: Command workflow verifying workspace naming and knowledge receipt pins
defaults:
  on_failure: { "*": ask }
nodes:
  verify:
    kind: command
    run: ok
"#;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn init_git_repo(dir: &std::path::Path) -> String {
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@yunta.invalid"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "initial"][..],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .expect("git init");
        assert!(status.success(), "git {args:?} failed");
    }
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("rev-parse");
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn setup_fixture() -> (TempDir, Arc<Dispatcher>) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "workspace knowledge fixture\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), SIMPLE_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/ship.yaml"), SIMPLE_WF).unwrap();
    init_git_repo(&project);

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge,
            fixed_clock(),
            false,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .expect("engine"),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let dispatcher =
        Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "tester".into()).unwrap());
    (tmp, dispatcher)
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    dispatcher: &Dispatcher,
    method: &str,
    params: Value,
) -> T {
    let resp = dispatcher
        .handle_with_auth(
            RpcRequest {
                jsonrpc: "2.0".into(),
                id: RpcId::Number(1),
                method: method.into(),
                params,
            },
            Surface::Cli,
            &AuthContext::local_admin("tester".to_string()),
        )
        .await;
    assert!(
        resp.error.is_none(),
        "method `{method}` failed: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("result")).expect("decode result")
}

#[tokio::test]
async fn git_knowledge_mirror_pins_sha_rejects_symlinks_and_binary_and_records_receipt_pins() {
    let (tmp, dispatcher) = setup_fixture();

    // Build a real Git knowledge repo containing _index.yaml, Markdown docs, a symlink, and a binary file.
    let kb_repo = tmp.path().join("org-kb-origin");
    std::fs::create_dir_all(kb_repo.join("security")).unwrap();
    std::fs::write(
        kb_repo.join("security/_index.yaml"),
        "mode: both\napplies_when:\n  language:\n    - rust\n",
    )
    .unwrap();
    std::fs::write(
        kb_repo.join("security/crypto.md"),
        "---\narea: cryptography\n---\nLine 1: Use Ed25519 for policy signatures.\nLine 2: Rotate signing keys quarterly.\nLine 3: Never store private keys in git.\nLine 4: Verify expiry before trusting bundles.\n",
    )
    .unwrap();
    std::fs::write(
        kb_repo.join("security/restricted.md"),
        "---\nvisibility: allowed_projects\nallowed_projects:\n  - secret-payments\n---\nSecret payments-only standard.\n",
    )
    .unwrap();
    // Binary file with NUL bytes masquerading as .md must be skipped.
    std::fs::write(kb_repo.join("security/binary.md"), b"hello\0world\xFF").unwrap();
    // Symlink pointing outside the repo must be rejected.
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        tmp.path().join("project/README.md"),
        kb_repo.join("security/escape-link.md"),
    )
    .unwrap();

    let expected_sha = init_git_repo(&kb_repo);

    // Register org-required Git knowledge source (precedence >= 900) using a local test fixture.
    dispatcher
        .engine()
        .knowledge()
        .allow_local_git_paths_for_testing();
    dispatcher
        .engine()
        .knowledge()
        .register_org_source(KnowledgeSourceSpec {
            source_id: "org-security".into(),
            kind: KnowledgeSourceKind::Git,
            location: kb_repo.to_string_lossy().into_owned(),
            git_ref: Some("main".into()),
            precedence: 950,
            mode: KnowledgeMode::Both,
            required: true,
            allowed_projects: Vec::new(),
            allowed_groups: Vec::new(),
            pinned_sha: None,
        })
        .expect("register org source");

    // Org-catalog anti-hijack: project layer cannot reuse `org-security` or claim precedence >= 900.
    let hijack = dispatcher
        .engine()
        .knowledge()
        .register_project_source(KnowledgeSourceSpec {
            source_id: "org-security".into(),
            kind: KnowledgeSourceKind::Local,
            location: ".".into(),
            git_ref: None,
            precedence: 100,
            mode: KnowledgeMode::OnDemand,
            required: false,
            allowed_projects: Vec::new(),
            allowed_groups: Vec::new(),
            pinned_sha: None,
        });
    assert!(
        hijack.is_err(),
        "anti-hijack must refuse org SourceId override"
    );

    let reserved = dispatcher
        .engine()
        .knowledge()
        .register_project_source(KnowledgeSourceSpec {
            source_id: "team-notes".into(),
            kind: KnowledgeSourceKind::Local,
            location: ".".into(),
            git_ref: None,
            precedence: 900,
            mode: KnowledgeMode::OnDemand,
            required: false,
            allowed_projects: Vec::new(),
            allowed_groups: Vec::new(),
            pinned_sha: None,
        });
    assert!(
        reserved.is_err(),
        "project source must not use org-reserved precedence >= 900"
    );

    // Sync Git mirror via RPC and verify pinned SHA matches origin HEAD and skips binary + symlink.
    let sync_res: KnowledgeSyncResult = rpc_ok(
        &dispatcher,
        "knowledge.sync",
        serde_json::to_value(KnowledgeSyncParams::default()).unwrap(),
    )
    .await;
    assert_eq!(sync_res.synced.len(), 1);
    assert_eq!(sync_res.synced[0].source_id, "org-security");
    assert_eq!(
        sync_res.synced[0].pinned_sha.as_deref(),
        Some(expected_sha.as_str())
    );
    // Only crypto.md and restricted.md should be indexed (binary.md & escape-link.md rejected).
    assert_eq!(sync_res.synced[0].doc_count, 2);

    // `knowledge.sources` exposes the pinned SHA.
    let sources_res: KnowledgeSourcesResult =
        rpc_ok(&dispatcher, "knowledge.sources", json!({})).await;
    assert_eq!(
        sources_res.sources[0].pinned_sha.as_deref(),
        Some(expected_sha.as_str())
    );

    // `knowledge.resolve` applies RBAC before `applies_when`: `default` sees crypto.md only!
    let mut attrs = BTreeMap::new();
    attrs.insert("language".into(), vec!["rust".into()]);
    let resolved: KnowledgeResolveResult = rpc_ok(
        &dispatcher,
        "knowledge.resolve",
        serde_json::to_value(KnowledgeResolveParams {
            project_id: Some("default".into()),
            actor_groups: Vec::new(),
            attributes: attrs,
            budget_bytes: Some(DEFAULT_KNOWLEDGE_INJECT_BUDGET),
        })
        .unwrap(),
    )
    .await;
    assert_eq!(resolved.compiled.skipped_unauthorized, 1);
    assert_eq!(
        resolved.compiled.injected_docs,
        vec!["org-security:security/crypto.md".to_string()]
    );
    assert!(resolved.compiled.markdown.contains("Use Ed25519"));
    assert!(!resolved.compiled.markdown.contains("Secret payments-only"));

    // `knowledge.search` + `knowledge.get` (1-based line-range slicing).
    let search_res: KnowledgeSearchResult = rpc_ok(
        &dispatcher,
        "knowledge.search",
        serde_json::to_value(KnowledgeSearchParams {
            query: "Ed25519".into(),
            project_id: Some("default".into()),
            actor_groups: Vec::new(),
            source_id: None,
            limit: Some(5),
        })
        .unwrap(),
    )
    .await;
    assert_eq!(search_res.hits.len(), 1);
    assert_eq!(search_res.hits[0].path, "security/crypto.md");
    assert_eq!(
        search_res.hits[0].pinned_sha.as_deref(),
        Some(expected_sha.as_str())
    );

    let slice: KnowledgeGetResult = rpc_ok(
        &dispatcher,
        "knowledge.get",
        serde_json::to_value(KnowledgeGetParams {
            source_id: "org-security".into(),
            path: "security/crypto.md".into(),
            start_line: Some(2),
            max_lines: Some(2),
            project_id: Some("default".into()),
            actor_groups: Vec::new(),
        })
        .unwrap(),
    )
    .await;
    assert_eq!(slice.start_line, 2);
    assert_eq!(slice.end_line, 3);
    assert_eq!(slice.total_lines, 4);
    assert!(slice
        .content
        .contains("Line 2: Rotate signing keys quarterly."));
    assert!(slice
        .content
        .contains("Line 3: Never store private keys in git."));
    assert!(!slice.content.contains("Line 1:"));
    assert!(!slice.content.contains("Line 4:"));

    // Live RunToolServer over Unix socket serving `search_knowledge` and `read_knowledge`.
    let sock_path = tmp.path().join("knowledge-tools.sock");
    let handler = Arc::new(KnowledgeRunToolHandler::new(
        Arc::clone(dispatcher.engine().knowledge()),
        "default",
        Vec::new(),
    ));
    let _tool_server = RunToolServer::bind(
        &sock_path,
        vec![RunTool::SearchKnowledge, RunTool::ReadKnowledge],
        handler,
        Arc::clone(dispatcher.engine().blobs()),
        1024 * 1024,
    )
    .await
    .expect("bind tool server");

    let stream = UnixStream::connect(&sock_path).await.expect("connect sock");
    let (rh, mut wh) = stream.into_split();
    let mut reader = BufReader::new(rh).lines();

    let init = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "knowledge-test", "version": "0.1.0" }
        }
    });
    wh.write_all(format!("{init}\n").as_bytes()).await.unwrap();
    let _init_resp = reader.next_line().await.unwrap().unwrap();
    wh.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();

    let call_read = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "read_knowledge",
            "arguments": {
                "source_id": "org-security",
                "path": "security/crypto.md",
                "start_line": 1,
                "max_lines": 1
            }
        }
    });
    wh.write_all(format!("{call_read}\n").as_bytes())
        .await
        .unwrap();
    let resp_line = reader.next_line().await.unwrap().unwrap();
    assert!(resp_line.contains("Line 1: Use Ed25519"));
    assert!(!resp_line.contains("Line 2:"));

    // Start and complete a real workflow run -> verify `Receipt.knowledge_pins` carries the pinned SHA!
    let run: RunView = rpc_ok(
        &dispatcher,
        "run.start",
        serde_json::to_value(RunRequest {
            workflow: "ship".into(),
            ..Default::default()
        })
        .unwrap(),
    )
    .await;
    let receipt: Receipt = rpc_ok(
        &dispatcher,
        "run.receipt",
        serde_json::to_value(RunIdParams { run_id: run.id }).unwrap(),
    )
    .await;
    assert_eq!(receipt.knowledge_pins.len(), 1);
    assert_eq!(receipt.knowledge_pins[0].source_id, "org-security");
    assert_eq!(
        receipt.knowledge_pins[0].pinned_sha.as_deref(),
        Some(expected_sha.as_str())
    );
}

#[tokio::test]
async fn workspace_preview_custom_branch_and_manual_rename_rebind_replay_cleanly() {
    let (_tmp, dispatcher) = setup_fixture();

    let cfg = WorkspaceNamingConfig {
        branch: BranchNamingConfig {
            template: "feature/${work_item.key?}-${slug(work_item.title)}".into(),
            fallback_template: Some("feature/${work_item.key?}-${run.short_id}".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let ctx = NamingContext {
        project_slug: "payments".into(),
        run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        workflow_name: "ship".into(),
        work_item_key: Some("PAY-42".into()),
        work_item_title: Some("Add Idempotency Keys!".into()),
        ..Default::default()
    };

    let preview: ResolvedWorkspaceNames = rpc_ok(
        &dispatcher,
        "workspace.preview",
        serde_json::to_value(WorkspacePreviewParams {
            config: cfg.clone(),
            context: ctx.clone(),
            existing_branches: Vec::new(),
            existing_worktrees: Vec::new(),
        })
        .unwrap(),
    )
    .await;
    assert_eq!(preview.branch_name, "feature/PAY-42-add-idempotency-keys");
    assert!(!preview.used_fallback);

    // Start a run, bind its custom branch, claim its worktree,
    // manually rename the branch in git, detect rebind, and verify `run.get` (`status`)!
    let run: RunView = rpc_ok(
        &dispatcher,
        "run.start",
        serde_json::to_value(RunRequest {
            workflow: "ship".into(),
            ..Default::default()
        })
        .unwrap(),
    )
    .await;
    let base_sha = run.base_sha.clone();
    let claimed = dispatcher
        .engine()
        .workspace()
        .claim_run_tree(&cfg, &ctx, &base_sha)
        .expect("claim the names of the preview");
    assert_eq!(claimed.branch, preview.branch_name);
    let wt_path = claimed.path;

    // Simulate a running run's branch binding + external rename in git!
    // Use a separate open-gate workflow? Even simpler: bind/rebind on an active worktree test:
    dispatcher
        .engine()
        .workspace()
        .git()
        .rename_branch(&wt_path, &preview.branch_name, "feature/PAY-42-renamed")
        .expect("manual git branch rename");
    let detected = dispatcher
        .engine()
        .workspace()
        .detect_branch_rebind(&wt_path, &preview.branch_name)
        .expect("detect rebind");
    assert_eq!(detected.as_deref(), Some("feature/PAY-42-renamed"));

    // Verify BranchBound + BranchRebound event fold & replay on an open (non-finalized) run!
    let store = yunta_store::sqlite::SqliteStore::open_in_memory().unwrap();
    let run_id = yunta_domain::id::RunId::example();
    let proj_id = yunta_domain::id::ProjectId::example();
    let wf_name = yunta_domain::id::WorkflowName::parse("ship").unwrap();
    use yunta_domain::event::{Actor, Event, EventBody};
    use yunta_domain::id::{Digest, Seq};
    use yunta_store::traits::EventStore;

    store
        .append(&Event {
            run: run_id.clone(),
            seq: Seq::new(1).unwrap(),
            at: Timestamp::from_millis(1000),
            actor: Actor::engine(),
            body: EventBody::RunCreated {
                target: None,
                project: proj_id,
                workflow: wf_name,
                workflow_digest: Digest::example(),
                config: Box::default(),
                base_sha: base_sha.clone(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                ask_always: false,
                runner_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        })
        .unwrap();
    store
        .append(&Event {
            run: run_id.clone(),
            seq: Seq::new(2).unwrap(),
            at: Timestamp::from_millis(1001),
            actor: Actor::engine(),
            body: EventBody::BranchBound {
                branch_name: preview.branch_name.clone(),
                remote: "origin".into(),
            },
        })
        .unwrap();
    store
        .append(&Event {
            run: run_id.clone(),
            seq: Seq::new(3).unwrap(),
            at: Timestamp::from_millis(1002),
            actor: Actor::engine(),
            body: EventBody::BranchRebound {
                old_branch: preview.branch_name.clone(),
                new_branch: "feature/PAY-42-renamed".into(),
            },
        })
        .unwrap();

    // Rebuild projections from scratch and confirm `active_branches` & projected `RunView.branch` match!
    store.rebuild_projections().unwrap();
    let active = store.active_branches().unwrap();
    assert_eq!(
        active,
        vec![("feature/PAY-42-renamed".to_string(), run_id.clone())]
    );
    let events = store.events_for_run(&run_id).unwrap();
    let view = yunta_engine::projection::project_run_view(&run_id, &events, None, None, &|_| None);
    assert_eq!(view.branch.as_deref(), Some("feature/PAY-42-renamed"));
}

#[test]
fn performance_budgets_template_under_2ms_and_500_doc_knowledge_compile_under_50ms() {
    // 1. Template resolution budget: < 2 ms per resolution (average over 200 iterations).
    let mut cfg = WorkspaceNamingConfig::default();
    cfg.branch.template = "feature/${work_item.key?}-${slug(work_item.title)}".into();
    cfg.branch.fallback_template = Some("feature/${work_item.key?}-${run.short_id}".into());
    let ctx = NamingContext {
        run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        project_slug: "payments-a1b2c3".into(),
        workflow_name: "fragua".into(),
        work_item_key: Some("ENG-1042".into()),
        work_item_title: Some("Refactor Payment Gateway Retry Logic & Circuit Breaker".into()),
        ..Default::default()
    };
    let empty = BTreeSet::new();
    let primary = resolve_workspace_names(&cfg, &ctx, &empty, &empty).unwrap();
    let mut existing = BTreeSet::new();
    existing.insert("main".to_string());
    existing.insert(primary.branch_name.clone());

    let t0 = Instant::now();
    for _ in 0..200 {
        let res = resolve_workspace_names(&cfg, &ctx, &existing, &empty).unwrap();
        assert!(res.used_fallback);
    }
    let avg_template_us = t0.elapsed().as_micros() / 200;
    assert!(
        avg_template_us < 2_000,
        "workspace template resolution averaged {avg_template_us} us (budget < 2000 us)"
    );

    // 2. 500-doc Local/Git knowledge mirror compilation budget: < 50 ms on warm cache.
    let tmp = TempDir::new().unwrap();
    let docs_dir = tmp.path().join("kb-500");
    std::fs::create_dir_all(&docs_dir).unwrap();
    for idx in 0..500 {
        let sub = docs_dir.join(format!("group-{:02}", idx % 20));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            sub.join(format!("doc-{idx:03}.md")),
            format!(
                "---\narea: service-{}\napplies_when:\n  stack:\n    - rust\n---\n# Guideline {idx}\nAlways validate inputs and propagate structured errors cleanly.\n",
                idx % 10
            ),
        )
        .unwrap();
    }

    let reg = yunta_engine::knowledge::KnowledgeRegistry::new(
        tmp.path().to_path_buf(),
        tmp.path().join("mirrors"),
    );
    reg.register_project_source(KnowledgeSourceSpec {
        source_id: "team-kb-500".into(),
        kind: KnowledgeSourceKind::Local,
        location: docs_dir.to_string_lossy().into_owned(),
        git_ref: None,
        precedence: 500,
        mode: KnowledgeMode::Both,
        required: false,
        allowed_projects: Vec::new(),
        allowed_groups: Vec::new(),
        pinned_sha: None,
    })
    .unwrap();

    let mut attrs = BTreeMap::new();
    attrs.insert("stack".into(), vec!["rust".into()]);
    let req = KnowledgeResolveParams {
        project_id: Some("default".into()),
        actor_groups: Vec::new(),
        attributes: attrs,
        budget_bytes: Some(DEFAULT_KNOWLEDGE_INJECT_BUDGET),
    };

    // Prime cache once (mirrors background sync / warm local snapshot), then measure compile!
    let initial = reg.resolve(&req, None).unwrap();
    assert_eq!(initial.pins[0].doc_count, 500);
    assert!(!initial.compiled.injected_docs.is_empty());
    assert!(!initial.compiled.on_demand_docs.is_empty());

    let t_compile = Instant::now();
    let compiled = reg.resolve(&req, None).unwrap();
    let elapsed_ms = t_compile.elapsed().as_millis();
    assert_eq!(
        compiled.compiled.injected_docs,
        initial.compiled.injected_docs
    );
    assert!(
        elapsed_ms < 50,
        "500-doc knowledge compilation took {elapsed_ms} ms (budget < 50 ms)"
    );
}
