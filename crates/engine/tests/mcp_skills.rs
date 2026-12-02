//! MCP skill resource delivery through the per-session listener: resources
//! capability, instructions when skills are attached, `list_resources` over
//! frozen skill files and safe symlinks, `read_resource` for text and binary
//! files, and rejection of traversal or unknown skills.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::model::{ReadResourceRequestParams, ResourceContents};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::ServiceExt;
use yunta_core::{NodeId, NodeKind, RunId, SkillName, ToolNaming, Workflow};
use yunta_engine::{
    open_session_listener, CheckoutPool, HostOf, Memo, RunToolsAccess, RunToolsHost,
    RunToolsSession,
};
use yunta_storage::Storage;
use yunta_testkit_core::FixedClock;

async fn start_listener(root: &Path, skills: Vec<(SkillName, PathBuf)>) -> RunToolsSession {
    let storage = Storage::open(&root.join("yunta.db")).unwrap();
    let (worktree, run_dir) = (root.join("worktree"), root.join("run"));
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&run_dir).unwrap();
    let workflow =
        Workflow::parse("name: skills-test\nnodes:\n  - { id: solo, kind: bash, run: \"true\" }\n")
            .unwrap();
    let clock = Arc::new(FixedClock);
    let host = Arc::new(RunToolsHost::new(
        &workflow,
        HostOf {
            storage: storage.async_handle(),
            run_id: RunId::from("run-mcp-skills"),
            clock: clock.clone(),
            observer: None,
            run_dir: run_dir.clone(),
            max_artifact_bytes: None,
            redactor: yunta_core::Redactor::default(),
            memo: Arc::new(Memo::new(yunta_core::sha256_hex(b"mcp-skills"))),
            pool: CheckoutPool::new(&root.join("worktrees"), &worktree, &run_dir, clock),
            process_registry: None,
            subprocess_vars: Vec::new(),
            search_path: yunta_core::process::SearchPath::default(),
            environment: None,
            worktree: worktree.clone(),
            suite: None,
            formatters: Vec::new(),
        },
    ));
    open_session_listener(
        RunToolsAccess {
            host,
            node: NodeId::from("solo"),
            node_kind: NodeKind::Prompt {
                prompt: yunta_core::PromptSource::Inline(String::new()),
            },
            declared: Vec::new(),
            naming: ToolNaming::Bare,
            skills,
        },
        (None, None),
        worktree,
    )
    .await
    .unwrap()
}

async fn connect(session: &RunToolsSession) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    let config = StreamableHttpClientTransportConfig::with_uri(session.endpoint.url.clone())
        .auth_header(session.endpoint.token.expose().to_string());
    let transport = StreamableHttpClientTransport::with_client(reqwest::Client::default(), config);
    ().serve(transport).await.unwrap()
}

fn seed_skill_dir(root: &Path) -> PathBuf {
    let skill_dir = root.join("frozen-skills/audit-guide");
    std::fs::create_dir_all(skill_dir.join("references")).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "# Audit Guide\nCheck invariants.\n",
    )
    .unwrap();
    std::fs::write(
        skill_dir.join("references/checklist.txt"),
        "item-1\nitem-2\n",
    )
    .unwrap();
    std::fs::write(skill_dir.join("bin.dat"), [0x00_u8, 0xFF, 0x10, 0x80]).unwrap();
    let external = root.join("shared-note.md");
    std::fs::write(&external, "followed symlink file\n").unwrap();
    symlink(&external, skill_dir.join("linked.md")).unwrap();
    std::fs::write(root.join("frozen-skills/secret.txt"), "do-not-leak\n").unwrap();
    skill_dir
}

#[tokio::test]
async fn mcp_skill_instructions_and_listing_include_nested_and_symlinked_files() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = seed_skill_dir(dir.path());
    let session = start_listener(
        dir.path(),
        vec![(SkillName::from("audit-guide"), skill_dir)],
    )
    .await;
    let client = connect(&session).await;

    let info = client.peer_info().expect("initialize response present");
    assert!(info.capabilities.resources.is_some());
    let instructions = info.instructions.as_deref().expect("instructions present");
    assert!(instructions.contains("audit-guide") && instructions.contains("list_resources"));

    let listed = client.list_resources(None).await.unwrap();
    let uris: Vec<&str> = listed.resources.iter().map(|r| r.uri.as_str()).collect();
    assert_eq!(
        uris,
        vec![
            "skill://audit-guide/SKILL.md",
            "skill://audit-guide/bin.dat",
            "skill://audit-guide/linked.md",
            "skill://audit-guide/references/checklist.txt",
        ]
    );
    assert_eq!(listed.ttl_ms, Some(0));
    assert_eq!(
        listed.cache_scope,
        Some(yunta_mcp_protocol::CacheScope::Private)
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn mcp_read_resource_serves_text_symlinks_and_binary_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = seed_skill_dir(dir.path());
    let session = start_listener(
        dir.path(),
        vec![(SkillName::from("audit-guide"), skill_dir)],
    )
    .await;
    let client = connect(&session).await;

    let skill_md = client
        .read_resource(ReadResourceRequestParams::new(
            "skill://audit-guide/SKILL.md",
        ))
        .await
        .unwrap();
    assert_eq!(skill_md.ttl_ms, Some(0));
    assert!(
        matches!(&skill_md.contents[0], ResourceContents::TextResourceContents { text, mime_type, .. } if text == "# Audit Guide\nCheck invariants.\n" && mime_type.as_deref() == Some("text/markdown"))
    );

    let linked = client
        .read_resource(ReadResourceRequestParams::new(
            "skill://audit-guide/linked.md",
        ))
        .await
        .unwrap();
    assert!(
        matches!(&linked.contents[0], ResourceContents::TextResourceContents { text, .. } if text == "followed symlink file\n")
    );

    let binary = client
        .read_resource(ReadResourceRequestParams::new(
            "skill://audit-guide/bin.dat",
        ))
        .await
        .unwrap();
    assert!(
        matches!(&binary.contents[0], ResourceContents::BlobResourceContents { blob, mime_type, .. } if blob == "AP8QgA==" && mime_type.as_deref() == Some("application/octet-stream"))
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn mcp_read_resource_rejects_traversal_and_unknown_skills() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = seed_skill_dir(dir.path());
    let session = start_listener(
        dir.path(),
        vec![(SkillName::from("audit-guide"), skill_dir)],
    )
    .await;
    let client = connect(&session).await;

    assert!(client
        .read_resource(ReadResourceRequestParams::new(
            "skill://audit-guide/../secret.txt"
        ))
        .await
        .is_err());
    assert!(client
        .read_resource(ReadResourceRequestParams::new(
            "skill://missing-skill/SKILL.md"
        ))
        .await
        .is_err());
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn mcp_listener_without_skills_omits_instructions_and_lists_no_resources() {
    let dir = tempfile::tempdir().unwrap();
    let session = start_listener(dir.path(), Vec::new()).await;
    let client = connect(&session).await;

    let info = client.peer_info().expect("initialize response present");
    assert!(info.capabilities.resources.is_some());
    assert!(info.instructions.is_none());
    assert!(client
        .list_resources(None)
        .await
        .unwrap()
        .resources
        .is_empty());
    client.cancel().await.unwrap();
}
