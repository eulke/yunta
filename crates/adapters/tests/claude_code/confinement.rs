//! What a Claude Code session's OS sandbox lets its commands write and reach:
//! the roots and the temporary directories a session's commands may write,
//! what a read-only session keeps out of their reach, and the coverage each
//! profile reports for them.

use super::*;
use yunta_core::fence::Coverage;
use yunta_core::process::SearchPath;
use yunta_sandbox::{SandboxOptions, SandboxPolicy};

/// The commands of a session write the roots the CLI may write, and the
/// temporary directories beside them, while omitting `--settings` sandbox JSON.
#[tokio::test]
async fn a_claude_session_lets_its_commands_write_the_roots_and_temp() {
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let artifacts = dir.path().join("run/artifacts");
    let mut req = request(worktree.clone());
    req.artifact_dir = Some(artifacts.clone());
    confine(&mut req, PermissionProfile::Edit, true, true).unwrap();

    let policy = SandboxPolicy::from_confinement(
        &req.confinement,
        SandboxOptions {
            cwd: worktree,
            extra_writable: Vec::new(),
            extra_readable: Vec::new(),
            allow_loopback: false,
        },
    )
    .unwrap();
    let canon_artifacts = std::fs::canonicalize(dir.path())
        .unwrap()
        .join("run/artifacts");
    assert!(policy.writable_dirs().contains(&canon_artifacts));
    assert!(req
        .confinement
        .command_may_write(&req.cwd, &artifacts.join("out.md")));

    let args = argv_for(dir.path(), req).await;
    assert!(!args.iter().any(|a| a == "--settings"), "{args:?}");
}

/// A read-only session's commands write the temporary directories outside the
/// checkout and nothing of the checkout itself.
#[tokio::test]
async fn a_read_only_claude_session_writes_temp_and_nothing_of_the_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let mut req = request(worktree.clone());
    confine(&mut req, PermissionProfile::ReadOnly, false, true).unwrap();

    let policy = SandboxPolicy::from_confinement(
        &req.confinement,
        SandboxOptions {
            cwd: worktree.clone(),
            extra_writable: Vec::new(),
            extra_readable: Vec::new(),
            allow_loopback: false,
        },
    )
    .unwrap();
    assert!(!policy.writes_worktree());
    assert!(!policy
        .writable_dirs()
        .contains(&std::fs::canonicalize(&worktree).unwrap()));

    // Stub logs sit in `dir.path()` (outside `worktree`), so real OS
    // sandboxing lets the stub write them while `worktree` stays read-only.
    let args = argv_for(dir.path(), req).await;
    assert_default_control_flags(&args);

    if yunta_sandbox::probe(&SearchPath::default()).filesystem_isolation {
        // Putting ARGS_FILE inside ReadOnly `worktree` must fail to write under OS confinement.
        let mut inside_req = request(worktree.clone());
        confine(&mut inside_req, PermissionProfile::ReadOnly, false, true).unwrap();
        let inside_args = worktree.join("blocked-args.txt");
        let lines = write_lines(dir.path(), "lines-ro.jsonl", &[]);
        inside_req.env.plain.insert(
            "CLAUDE_STUB_ARGS_FILE".into(),
            inside_args.display().to_string(),
        );
        inside_req
            .env
            .plain
            .insert("CLAUDE_STUB_LINES_FILE".into(), lines.display().to_string());
        let res = adapter().open_session(inside_req, allow_all_broker()).await;
        if let Ok(mut session) = res {
            let _ = yunta_testkit_core::adapter::run_turn(&mut *session, "check").await;
        }
        assert!(
            !inside_args.exists(),
            "OS sandbox must block writes inside ReadOnly worktree"
        );
    }
}

/// The run's git register is denied to the session's commands wherever it
/// lies, so a register under a temporary directory still takes no commit
/// but the engine's.
#[tokio::test]
async fn the_runs_git_register_is_denied_to_the_commands_even_under_temp() {
    let dir = tempfile::tempdir().unwrap();
    let register = std::env::temp_dir().join("repo/.git");
    let mut req = request(dir.path().to_path_buf());
    confine(&mut req, PermissionProfile::Edit, false, true).unwrap();
    req.confinement.git_register = Some(register.clone());

    let policy = SandboxPolicy::from_confinement(
        &req.confinement,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            extra_writable: Vec::new(),
            extra_readable: Vec::new(),
            allow_loopback: false,
        },
    )
    .unwrap();
    let canon_reg =
        yunta_core::port::policy_broker::resolve_canonical_with_suffix(&register).unwrap();
    assert!(policy.denied_trees().contains(&canon_reg));

    let args = argv_for(dir.path(), req).await;
    assert_default_control_flags(&args);
}

/// Commands write the temporary directories, and an edit session's commands
/// write its checkout as well. So a read-only session's coverage names temp
/// and not its checkout, an edit session's names its checkout and temp, and
/// a full session's commands are not confined at all.
#[tokio::test]
async fn coverage_follows_what_the_sandbox_leaves_commands() {
    for profile in [
        PermissionProfile::ReadOnly,
        PermissionProfile::Edit,
        PermissionProfile::Full,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let mut req = request(worktree.clone());
        confine(&mut req, profile, false, true).unwrap();
        let events = spawn_with(&dir, req, &[INIT_LINE, RESULT_LINE]).await;

        let AgentEvent::SessionOpened { fence, .. } = &events[0] else {
            panic!("a session opens first: {events:?}");
        };
        if profile == PermissionProfile::ReadOnly {
            assert!(
                matches!(
                    fence,
                    Some(Coverage::WidenedToRoots { roots }) if roots.contains(&PathBuf::from("/tmp"))
                ),
                "a read-only session's commands write temp: {fence:?}"
            );
        } else {
            let expected = match profile {
                PermissionProfile::Edit => Coverage::WidenedToRoots {
                    roots: [vec![worktree], yunta_core::temp_dirs()].concat(),
                },
                _ => Coverage::ToolsOnly,
            };
            assert_eq!(fence.as_ref(), Some(&expected), "under {profile:?}");
        }
    }
}

/// The sandbox denies the skills root Codex scans to an edit session's
/// commands, and leaves the rest of `.agents/` to the checkout's write.
#[tokio::test]
async fn the_sandbox_denies_only_the_skills_root_of_agents() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = request(dir.path().to_path_buf());
    confine(&mut req, PermissionProfile::Edit, false, true).unwrap();
    req.confinement.protected =
        std::sync::Arc::new(yunta_core::protected::Protected::new(&[], &[]).unwrap());
    let policy = SandboxPolicy::from_confinement(
        &req.confinement,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            extra_writable: Vec::new(),
            extra_readable: Vec::new(),
            allow_loopback: false,
        },
    )
    .unwrap();
    let canon_cwd = std::fs::canonicalize(dir.path()).unwrap();
    assert!(policy
        .denied_trees()
        .contains(&canon_cwd.join(".agents/skills")));
    assert!(!policy.denied_trees().contains(&canon_cwd.join(".agents")));
    assert!(policy
        .denied_ancestors()
        .contains(&canon_cwd.join(".agents")));
}

#[tokio::test]
async fn closed_network_with_run_tools_degrades_network_isolation_on_linux_and_keeps_it_on_macos() {
    let dir = tempfile::tempdir().unwrap();
    let lines = write_lines(dir.path(), "lines.jsonl", &[INIT_LINE, RESULT_LINE]);
    let mut req = request(dir.path().to_path_buf());
    req.env.plain.insert(
        "CLAUDE_STUB_LINES_FILE".to_string(),
        lines.display().to_string(),
    );
    req.run_tools_endpoint = Some(yunta_core::port::RunToolsEndpoint {
        url: "http://127.0.0.1:43216/mcp".to_string(),
        token: "claude-loopback-tok".to_string().into(),
    });
    confine(&mut req, PermissionProfile::Edit, false, false).unwrap();

    let drv = adapter();
    let mut session = drv.open_session(req, allow_all_broker()).await.unwrap();
    let negotiated = session.capabilities().expect("negotiated");
    let minimum = drv.tiered_capabilities().minimum;
    let _ = yunta_testkit_core::adapter::run_turn(&mut *session, "check")
        .await
        .unwrap();
    let _ = session.kill().await;
    let _ = session.release().await;

    let tiered = yunta_core::TieredCapabilities {
        minimum,
        negotiated: Some(negotiated),
    };
    if cfg!(target_os = "macos") {
        assert!(negotiated.network_isolation);
        assert!(!tiered
            .degraded()
            .contains(&yunta_core::Capability::NetworkIsolation));
    } else {
        assert!(!negotiated.network_isolation);
        if yunta_sandbox::probe(&SearchPath::default()).network_isolation {
            assert!(tiered
                .degraded()
                .contains(&yunta_core::Capability::NetworkIsolation));
        }
    }
}
