use super::*;
use yunta_core::fence::Advice;
use yunta_core::port::PermissionProfile;
use yunta_core::protected::Protected;
use yunta_core::{CommandPermissions, ConfinementInput, EditSandbox, RunId};

fn broker_with(
    cwd: &Path,
    allowed: Option<Vec<&str>>,
    permissions: Option<PermissionsConfig>,
    protected: Protected,
) -> EnginePolicyBroker {
    let is_scoped = allowed.is_some();
    let fence = Fence {
        allowed: allowed.map(|globs| globs.into_iter().map(Into::into).collect()),
        advice: Advice::ReportFinding,
    };
    let confinement = Confinement::of(ConfinementInput {
        profile: PermissionProfile::Edit,
        edit: EditSandbox::default(),
        scoped: is_scoped,
        checkout: cwd,
        protected: Arc::new(protected),
        git_register: None,
        shared_dirs: &[],
        artifact_dir: None,
        network: true,
    })
    .unwrap();
    EnginePolicyBroker::new(
        fence,
        confinement,
        permissions,
        cwd.to_path_buf(),
        ToolNaming::McpPrefixed,
        NodeId::from_static("node"),
        None,
    )
}

fn broker(
    cwd: &Path,
    allowed: Option<Vec<&str>>,
    permissions: Option<PermissionsConfig>,
) -> EnginePolicyBroker {
    broker_with(cwd, allowed, permissions, Protected::default())
}

#[test]
fn a_refusal_the_log_could_not_keep_is_taken_once_with_its_cause() {
    let dir = tempfile::tempdir().unwrap();
    let broker = broker(dir.path(), Some(vec!["src/**"]), None);
    broker.left_unrecorded(RunToolError::Storage {
        source: StorageError::Append {
            run_id: RunId::from("run-test"),
            source: "audit storage is down".into(),
        },
    });
    assert!(unrecorded_storage_cause(Some(&broker), None).is_some());
    assert!(unrecorded_storage_cause(Some(&broker), None).is_none());
}

#[tokio::test]
async fn authorize_write_and_set_fence_enforce_live_scope() {
    let dir = tempfile::tempdir().unwrap();
    let broker = broker(dir.path(), Some(vec!["src/**"]), None);
    let session = SessionId::from("sess-1");

    assert_eq!(
        broker
            .authorize_write(&session, &[PathBuf::from("src/lib.rs")])
            .await,
        WriteDecision::Allow
    );
    assert!(matches!(
        broker
            .authorize_write(&session, &[PathBuf::from("docs/readme.md")])
            .await,
        WriteDecision::Deny { .. }
    ));

    broker.set_fence(Fence {
        allowed: Some(vec!["src/**".into(), "docs/**".into()]),
        advice: Advice::ReportFinding,
    });
    assert_eq!(
        broker
            .authorize_write(&session, &[PathBuf::from("docs/readme.md")])
            .await,
        WriteDecision::Allow
    );
}

#[tokio::test]
async fn authorize_command_and_on_file_written_enforce_permissions_and_track_paths() {
    let dir = tempfile::tempdir().unwrap();
    let permissions = PermissionsConfig {
        commands: Some(CommandPermissions {
            allow: Vec::new(),
            deny: vec!["sudo *".to_string()],
        }),
        ..Default::default()
    };
    let broker = broker(dir.path(), None, Some(permissions));
    let session = SessionId::from("sess-1");

    assert_eq!(
        broker
            .authorize_command(&session, "cargo", &["test".to_string()], dir.path())
            .await,
        CommandDecision::Allow
    );
    assert!(matches!(
        broker
            .authorize_command(&session, "sudo", &["rm".to_string()], dir.path())
            .await,
        CommandDecision::Deny { .. }
    ));

    broker
        .on_file_written(
            &session,
            &[dir.path().join("src/a.rs"), PathBuf::from("src/a.rs")],
        )
        .await;
    assert_eq!(broker.take_written_paths(), vec![PathBuf::from("src/a.rs")]);
    assert!(broker.take_written_paths().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn authorize_write_denies_symlink_escapes_and_protected_targets() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_sub = outside.path().join("sub");
    std::fs::create_dir_all(&outside_sub).unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    std::os::unix::fs::symlink(&outside_sub, dir.path().join("src/escape")).unwrap();
    std::os::unix::fs::symlink("../.claude", dir.path().join("src/to_claude")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("missing/sub"),
        dir.path().join("src/dangling"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("target.txt"),
        dir.path().join("src/leaf.txt"),
    )
    .unwrap();

    let broker = broker(dir.path(), Some(vec!["src/**"]), None);
    let session = SessionId::from("sess-sym");

    for bad in [
        "src/escape/pwned.txt",
        "src/escape/../pwned.txt",
        "src/dangling/../pwned.txt",
        "src/to_claude/settings.json",
        "src/to_claude/../src/ok.txt",
        "src/leaf.txt",
    ] {
        assert!(
            matches!(
                broker
                    .authorize_write(&session, &[PathBuf::from(bad)])
                    .await,
                WriteDecision::Deny { .. }
            ),
            "expected deny for {bad}"
        );
    }
    assert_eq!(
        broker
            .authorize_write(&session, &[PathBuf::from("src/real.rs")])
            .await,
        WriteDecision::Allow
    );
}

#[cfg(unix)]
#[tokio::test]
async fn authorize_write_allows_canonical_target_for_symlinked_cwd() {
    let root = tempfile::tempdir().unwrap();
    let real_parent = root.path().join("real");
    let link_parent = root.path().join("link");
    let real_repo = real_parent.join("repo");
    std::fs::create_dir_all(real_repo.join("src")).unwrap();
    std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
    let broker = broker(&link_parent.join("repo"), Some(vec!["src/**"]), None);
    let session = SessionId::from("sess-canon");

    let canonical_ok = std::fs::canonicalize(&real_repo)
        .unwrap()
        .join("src/ok.txt");
    assert_eq!(
        broker.authorize_write(&session, &[canonical_ok]).await,
        WriteDecision::Allow
    );
    let outside_abs = root.path().join("outside/x.txt");
    assert!(matches!(
        broker.authorize_write(&session, &[outside_abs]).await,
        WriteDecision::Deny { .. }
    ));
}

#[tokio::test]
async fn authorize_write_denies_case_variants_of_protected_paths_when_lowercase_absent() {
    let dir = tempfile::tempdir().unwrap();
    let protected = Protected::with_agent_config(&[], &[], &[]).unwrap();
    let broker = broker_with(dir.path(), None, None, protected);
    let session = SessionId::from("sess-case");

    for target in [".CLAUDE/settings.json", ".MCP.json", ".GIT/config"] {
        assert!(
            matches!(
                broker
                    .authorize_write(&session, &[dir.path().join(target)])
                    .await,
                WriteDecision::Deny { .. }
            ),
            "expected deny for {target}"
        );
    }
    assert_eq!(
        broker
            .authorize_write(&session, &[dir.path().join("src/ok.rs")])
            .await,
        WriteDecision::Allow
    );
}
