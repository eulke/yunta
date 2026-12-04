use super::*;
use std::ffi::OsStr;
use yunta_core::port::PermissionProfile;
use yunta_core::protected::Protected;
use yunta_core::{ConfinementInput, EditSandbox, RunId};

fn confined_for(cwd: &Path, roots: &[PathBuf]) -> Confinement {
    Confinement::of(ConfinementInput {
        profile: PermissionProfile::Edit,
        edit: EditSandbox::WorkspaceWrite,
        scoped: false,
        network: false,
        checkout: cwd,
        artifact_dir: None,
        shared_dirs: roots,
        protected: Arc::new(Protected::default()),
        git_register: None,
    })
    .unwrap()
}

#[test]
fn terminal_command_keeps_the_session_mark_over_a_requested_one() {
    let dir = tempfile::tempdir().unwrap();
    let env = SessionEnv::default();
    let run_id: RunId = "01HZYXW8M6D4V2T0R9Q7P5N3M5".parse().unwrap();
    let mark = SessionMark::new(&run_id);
    let req_env = vec![
        NameValue {
            name: MARK_VAR.to_string(),
            value: "forged-mark".to_string(),
        },
        NameValue {
            name: "SAFE_VAR".to_string(),
            value: "ok".to_string(),
        },
    ];
    let cmd = terminal_command(
        std::path::Path::new("/bin/sh"),
        &[],
        &dir.path().to_path_buf(),
        &env,
        &req_env,
        &mark,
    );
    let envs: Vec<_> = cmd.get_envs().collect();
    assert!(envs.contains(&(OsStr::new(MARK_VAR), Some(OsStr::new(mark.as_str())))));
    assert!(envs.contains(&(OsStr::new("SAFE_VAR"), Some(OsStr::new("ok")))));
}

#[test]
fn resolve_terminal_cwd_resolves_empty_relative_and_shared_roots() {
    let root = tempfile::tempdir().unwrap();
    let worktree = root.path().join("worktree");
    let subdir = worktree.join("subdir");
    let shared = root.path().join("shared");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::create_dir_all(&shared).unwrap();

    let confined = confined_for(&worktree, std::slice::from_ref(&shared));
    assert_eq!(
        resolve_terminal_cwd(&worktree, &confined, None).unwrap(),
        worktree
    );
    assert_eq!(
        resolve_terminal_cwd(&worktree, &confined, Some("   ")).unwrap(),
        worktree
    );
    assert_eq!(
        resolve_terminal_cwd(&worktree, &confined, Some("subdir")).unwrap(),
        std::fs::canonicalize(&subdir).unwrap()
    );
    assert_eq!(
        resolve_terminal_cwd(&worktree, &confined, Some(&shared.display().to_string())).unwrap(),
        std::fs::canonicalize(&shared).unwrap()
    );
}

#[test]
fn resolve_terminal_cwd_rejects_escapes_and_allows_unconfined_relative() {
    let root = tempfile::tempdir().unwrap();
    let worktree = root.path().join("worktree");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, worktree.join("escape_link")).unwrap();

    let confined = confined_for(&worktree, &[]);
    for escape in ["../outside", "../../outside"] {
        assert_eq!(
            resolve_terminal_cwd(&worktree, &confined, Some(escape))
                .unwrap_err()
                .0,
            ERR_POLICY_DENIED
        );
    }
    #[cfg(unix)]
    assert_eq!(
        resolve_terminal_cwd(&worktree, &confined, Some("escape_link"))
            .unwrap_err()
            .0,
        ERR_POLICY_DENIED
    );

    let unconfined = Confinement::of(ConfinementInput {
        profile: PermissionProfile::Full,
        edit: EditSandbox::WorkspaceWrite,
        scoped: false,
        network: true,
        checkout: &worktree,
        artifact_dir: None,
        shared_dirs: &[],
        protected: Arc::new(Protected::default()),
        git_register: None,
    })
    .unwrap();
    assert_eq!(
        resolve_terminal_cwd(&worktree, &unconfined, Some("subdir")).unwrap(),
        worktree.join("subdir")
    );
}
