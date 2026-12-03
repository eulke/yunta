use std::path::{Path, PathBuf};
use std::sync::Arc;

use yunta_core::port::PermissionProfile;
use yunta_core::process::SearchPath;
use yunta_core::protected::Protected;
use yunta_core::{Confinement, ConfinementInput, ScopeGlob, Unbuildable};
use yunta_sandbox::{SandboxOptions, SandboxPolicy};

use crate::support::confinement;

#[test]
fn unconfined_with_closed_network_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let err = Confinement::of(ConfinementInput {
        profile: PermissionProfile::Full,
        scoped: false,
        network: false,
        checkout: dir.path(),
        artifact_dir: None,
        shared_dirs: &[],
        protected: Arc::new(Protected::default()),
        git_register: None,
    })
    .unwrap_err();
    assert_eq!(err, Unbuildable::NetworkUnclosable);
}

#[test]
fn unconfined_with_open_network_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let conf = confinement(dir.path(), PermissionProfile::Full, true, &[], None);
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!policy.is_confined());
    let orig_args = vec!["--version".to_string()];
    let (prog, args) = policy
        .wrap_parts(
            Path::new("/usr/bin/true"),
            &orig_args,
            &SearchPath::default(),
        )
        .unwrap();
    assert_eq!(prog, PathBuf::from("/usr/bin/true"));
    assert_eq!(args, orig_args);
}

#[test]
fn sbpl_orders_allows_before_denies_and_splits_loopback_rules() {
    let dir = tempfile::tempdir().unwrap();
    let mut conf = confinement(dir.path(), PermissionProfile::ReadOnly, false, &[], None);
    conf.protected = Arc::new(
        Protected::new(&["config/secrets.yaml".parse::<ScopeGlob>().unwrap()], &[]).unwrap(),
    );
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            extra_writable: vec![dir.path().join("../.claude.json")],
            extra_readable: Vec::new(),
            allow_loopback: true,
        },
    )
    .unwrap();
    let sbpl = policy.render_sbpl();
    let allow_dev_null = sbpl
        .find("(allow file-write* (literal \"/dev/null\"))")
        .unwrap();
    let deny_cwd = sbpl
        .find(&format!(
            "(deny file-write* (subpath \"{}\"))",
            policy.cwd().display()
        ))
        .unwrap();
    assert!(allow_dev_null < deny_cwd);
    assert!(deny_cwd < sbpl.find(".mcp.json\"))").unwrap());
    assert!(deny_cwd < sbpl.find("config/secrets.yaml\"))").unwrap());
    assert!(sbpl.contains(&format!(
        "(deny file-write* (literal \"{}/config\"))",
        policy.cwd().display()
    )));
    assert!(sbpl.contains(&format!(
        "(deny file-write* (literal \"{}/.agents\"))",
        policy.cwd().display()
    )));
    assert!(sbpl.contains("(allow file-write* (literal \""));
    assert!(sbpl.contains("(deny network*)"));
    assert!(sbpl.contains("(allow network-outbound (remote ip \"localhost:*\"))"));
    assert!(sbpl.contains("(allow network-inbound (local ip \"localhost:*\"))"));
    assert!(sbpl.contains("(allow network-bind (local ip \"localhost:*\"))"));
    assert!(!sbpl.contains("(local ip \"localhost:*\") (remote ip \"localhost:*\")"));
}

#[test]
fn bwrap_args_include_podman_compatible_flags_and_skip_missing_binds() {
    let dir = tempfile::tempdir().unwrap();
    let existing_protected = dir.path().join(".claude");
    std::fs::create_dir_all(&existing_protected).unwrap();
    let conf = confinement(dir.path(), PermissionProfile::Edit, false, &[], None);
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        },
    )
    .unwrap();
    let args = policy.bwrap_args(Path::new("/usr/bin/env"), &["sh".to_string()]);
    assert!(args.windows(2).any(|w| w == ["--dev-bind", "/dev"]));
    assert!(args.contains(&"--unshare-user".to_string()));
    assert!(args.contains(&"--unshare-net".to_string()));
    assert!(args.contains(&"--die-with-parent".to_string()));
    assert!(!args.contains(&"--new-session".to_string()));
    let canon_claude = std::fs::canonicalize(&existing_protected)
        .unwrap()
        .display()
        .to_string();
    assert!(args
        .windows(2)
        .any(|w| w == ["--ro-bind", canon_claude.as_str()]));
    assert!(!args.iter().any(|a| a.contains(".codex")));

    let loopback_policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            allow_loopback: true,
            ..Default::default()
        },
    )
    .unwrap();
    let loopback_args = loopback_policy.bwrap_args(Path::new("/usr/bin/env"), &[]);
    assert!(!loopback_args.contains(&"--unshare-net".to_string()));
}

fn find_flag_pair_index(args: &[String], flag: &str, target: &Path) -> Option<usize> {
    let s = target.display().to_string();
    args.windows(3)
        .position(|w| w[0] == flag && w[1] == s && w[2] == s)
}

fn count_flag_pair(args: &[String], flag: &str, target: &Path) -> usize {
    let s = target.display().to_string();
    args.windows(3)
        .filter(|w| w[0] == flag && w[1] == s && w[2] == s)
        .count()
}

fn build_nested_ancestor_policy(
    dir: &Path,
    profile: PermissionProfile,
) -> (PathBuf, PathBuf, SandboxPolicy) {
    let cwd = dir.join("worktree");
    let outside = dir.join("outside");
    std::fs::create_dir_all(cwd.join("deep/a/b")).unwrap();
    std::fs::create_dir_all(cwd.join(".agents/skills/grill")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(cwd.join("deep/a/b/secrets.yaml"), "secret").unwrap();
    std::fs::write(cwd.join(".agents/skills/grill/SKILL.md"), "# grill").unwrap();
    std::fs::write(outside.join("ext.txt"), "ext").unwrap();
    #[cfg(unix)]
    if !cwd.join("sym_outside").exists() {
        std::os::unix::fs::symlink(&outside, cwd.join("sym_outside")).unwrap();
    }

    let mut conf = confinement(&cwd, profile, false, &[], None);
    conf.protected = Arc::new(
        Protected::new(
            &[
                "deep/a/b/secrets.yaml".parse::<ScopeGlob>().unwrap(),
                "sym_outside/ext.txt".parse::<ScopeGlob>().unwrap(),
            ],
            &[],
        )
        .unwrap(),
    );
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: cwd.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    (
        std::fs::canonicalize(&cwd).unwrap(),
        std::fs::canonicalize(&outside).unwrap(),
        policy,
    )
}

#[test]
fn bwrap_args_bind_existing_ancestors_shallow_to_deep_before_denies() {
    let dir = tempfile::tempdir().unwrap();
    let (cwd, outside, policy) = build_nested_ancestor_policy(dir.path(), PermissionProfile::Edit);
    let args = policy.bwrap_args(Path::new("/usr/bin/env"), &[]);

    let idx_cwd = find_flag_pair_index(&args, "--bind", &cwd).unwrap();
    let idx_deep = find_flag_pair_index(&args, "--bind", &cwd.join("deep")).unwrap();
    let idx_a = find_flag_pair_index(&args, "--bind", &cwd.join("deep/a")).unwrap();
    let idx_b = find_flag_pair_index(&args, "--bind", &cwd.join("deep/a/b")).unwrap();
    let idx_agents = find_flag_pair_index(&args, "--bind", &cwd.join(".agents")).unwrap();
    let idx_skills = find_flag_pair_index(&args, "--ro-bind", &cwd.join(".agents/skills")).unwrap();
    let idx_secrets =
        find_flag_pair_index(&args, "--ro-bind", &cwd.join("deep/a/b/secrets.yaml")).unwrap();

    assert!(idx_cwd < idx_deep && idx_deep < idx_a && idx_a < idx_b);
    assert!(idx_b < idx_skills && idx_b < idx_secrets && idx_agents < idx_skills);
    for anc in ["deep", "deep/a", "deep/a/b", ".agents"] {
        assert_eq!(count_flag_pair(&args, "--bind", &cwd.join(anc)), 1);
    }
    assert_eq!(count_flag_pair(&args, "--bind", &outside), 0);
    #[cfg(unix)]
    assert_eq!(
        count_flag_pair(&args, "--bind", &cwd.join("sym_outside")),
        0
    );
}

#[test]
fn bwrap_args_omit_ancestor_binds_when_not_writing_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let (cwd, _, policy) = build_nested_ancestor_policy(dir.path(), PermissionProfile::ReadOnly);
    let args = policy.bwrap_args(Path::new("/usr/bin/env"), &[]);

    assert!(find_flag_pair_index(&args, "--ro-bind", &cwd).is_some());
    for anc in ["deep", "deep/a", "deep/a/b", ".agents"] {
        assert_eq!(count_flag_pair(&args, "--bind", &cwd.join(anc)), 0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn wrap_parts_strict_errors_when_bwrap_not_in_search_path() {
    let dir = tempfile::tempdir().unwrap();
    let empty_bin = dir.path().join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let conf = confinement(dir.path(), PermissionProfile::Edit, false, &[], None);
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        },
    )
    .unwrap();
    let err = policy
        .wrap_parts(
            Path::new("/bin/true"),
            &[],
            &SearchPath::new(vec![empty_bin]),
        )
        .unwrap_err();
    assert!(
        matches!(err, yunta_sandbox::SandboxError::Unavailable { .. }),
        "{err:?}"
    );
}

#[cfg(target_os = "linux")]
fn write_stub_bwrap(bin_dir: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin_dir).unwrap();
    let path = bin_dir.join("bwrap");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

#[cfg(target_os = "linux")]
#[test]
fn linux_probe_and_degrade_when_bwrap_userns_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    write_stub_bwrap(
        &bin_dir,
        "#!/bin/sh\necho 'setting up uid map: Permission denied' >&2\nexit 1\n",
    );
    let search_path = SearchPath::new(vec![bin_dir]);
    let avail = yunta_sandbox::probe(&search_path);
    assert_eq!(avail.kind, yunta_sandbox::SandboxKind::Bubblewrap);
    assert!(!avail.filesystem_isolation);
    assert!(!avail.network_isolation);
    assert!(avail
        .diagnostic
        .as_deref()
        .is_some_and(|d| d.contains("cannot create user namespaces")));

    let conf = confinement(dir.path(), PermissionProfile::Edit, false, &[], None);
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        },
    )
    .unwrap();
    let wrapped = policy
        .wrap_parts_or_degrade(Path::new("/bin/true"), &[], &search_path)
        .unwrap();
    assert!(!wrapped.filesystem_confined);
    assert!(!wrapped.network_confined);
    assert!(wrapped.degraded.is_some());
    assert_eq!(wrapped.program, PathBuf::from("/bin/true"));

    let mut cmd = std::process::Command::new("/bin/true");
    let degraded = policy
        .wrap_command_or_degrade(&mut cmd, &search_path)
        .unwrap();
    assert!(degraded.is_some());
    assert_eq!(cmd.get_program(), Path::new("/bin/true"));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_probe_and_degrade_when_bwrap_netns_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    let stub = write_stub_bwrap(
        &bin_dir,
        "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"--unshare-net\" ]; then\n    echo 'netns blocked' >&2\n    exit 1\n  fi\ndone\nexit 0\n",
    );
    let search_path = SearchPath::new(vec![bin_dir]);
    let avail = yunta_sandbox::probe(&search_path);
    assert_eq!(avail.kind, yunta_sandbox::SandboxKind::Bubblewrap);
    assert!(avail.filesystem_isolation);
    assert!(!avail.network_isolation);
    assert!(avail
        .diagnostic
        .as_deref()
        .is_some_and(|d| d.contains("cannot unshare network namespaces")));

    let conf = confinement(dir.path(), PermissionProfile::Edit, false, &[], None);
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            allow_loopback: false,
            ..Default::default()
        },
    )
    .unwrap();
    let wrapped = policy
        .wrap_parts_or_degrade(Path::new("/bin/true"), &[], &search_path)
        .unwrap();
    assert!(wrapped.filesystem_confined);
    assert!(!wrapped.network_confined);
    assert!(wrapped.degraded.is_some());
    assert_eq!(wrapped.program, stub);
    assert!(wrapped.args.contains(&"--unshare-user".to_string()));
    assert!(!wrapped.args.contains(&"--unshare-net".to_string()));

    let mut cmd = std::process::Command::new("/bin/true");
    let degraded = policy
        .wrap_command_or_degrade(&mut cmd, &search_path)
        .unwrap();
    assert!(degraded.is_some());
    assert_eq!(cmd.get_program(), stub.as_os_str());
    let cmd_args: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(!cmd_args.contains(&"--unshare-net".to_string()));
}
