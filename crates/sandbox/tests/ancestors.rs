use yunta_core::port::PermissionProfile;
use yunta_sandbox::{SandboxOptions, SandboxPolicy};

use crate::support::{assert_python_ok, confinement, require_os_sandbox, run_confined_python};

const ANCESTOR_SIBLING_SCRIPT: &str = r#"
import os
with open(".agents/notes.md", "w") as f:
    f.write("updated")
os.makedirs(".agents/other", exist_ok=True)
with open(".agents/other/note.txt", "w") as f:
    f.write("ok")
try:
    with open(".agents/skills/grill/SKILL.md", "w") as f:
        f.write("pwned")
except OSError:
    pass
else:
    raise AssertionError("allowed write into .agents/skills")
try:
    os.rename(".agents", ".agents_tmp")
except OSError:
    pass
else:
    raise AssertionError("allowed rename of .agents ancestor")
print("ANCESTOR_OK")
"#;

#[test]
fn protected_ancestor_allows_sibling_writes_while_protecting_subpath() {
    if !require_os_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("worktree");
    std::fs::create_dir_all(cwd.join(".agents/skills/grill")).unwrap();
    std::fs::write(cwd.join(".agents/skills/grill/SKILL.md"), "# grill").unwrap();
    std::fs::write(cwd.join(".agents/notes.md"), "# agents").unwrap();

    let conf = confinement(&cwd, PermissionProfile::Edit, false, &[], None);
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: cwd.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let out = run_confined_python(&policy, &cwd, ANCESTOR_SIBLING_SCRIPT, &[]);
    assert_python_ok(&out, "ANCESTOR_OK");
    assert_eq!(
        std::fs::read_to_string(cwd.join(".agents/notes.md")).unwrap(),
        "updated"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join(".agents/skills/grill/SKILL.md")).unwrap(),
        "# grill"
    );
    assert!(!cwd.join(".agents_tmp").exists());
}

const NESTED_ANCESTOR_SCRIPT: &str = r#"
import os
for writable in ["config/other.txt", "deep/top.txt", "deep/a/other.txt", "deep/a/b/other.txt"]:
    with open(writable, "w") as f:
        f.write("ok")
for protected in ["config/secrets.yaml", "deep/a/b/secrets.yaml"]:
    try:
        with open(protected, "w") as f:
            f.write("pwned")
    except OSError:
        pass
    else:
        raise AssertionError(f"allowed write to {protected}")
for anc in ["config", "deep", "deep/a", "deep/a/b"]:
    try:
        os.rename(anc, anc + "_tmp")
    except OSError:
        pass
    else:
        raise AssertionError(f"allowed rename of {anc}")
print("NESTED_ANCESTOR_OK")
"#;

fn policy_with_protected(cwd: &std::path::Path, globs: &[&str]) -> SandboxPolicy {
    let parsed: Vec<yunta_core::ScopeGlob> = globs.iter().map(|g| g.parse().unwrap()).collect();
    let mut conf = confinement(cwd, PermissionProfile::Edit, false, &[], None);
    conf.protected =
        std::sync::Arc::new(yunta_core::protected::Protected::new(&parsed, &[]).unwrap());
    SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: cwd.to_path_buf(),
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn nested_protected_ancestors_block_renames_while_allowing_sibling_writes() {
    if !require_os_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("worktree");
    std::fs::create_dir_all(cwd.join("config")).unwrap();
    std::fs::create_dir_all(cwd.join("deep/a/b")).unwrap();
    std::fs::write(cwd.join("config/secrets.yaml"), "secret-config").unwrap();
    std::fs::write(cwd.join("deep/a/b/secrets.yaml"), "secret-deep").unwrap();

    let policy = policy_with_protected(&cwd, &["config/secrets.yaml", "deep/a/b/secrets.yaml"]);
    let out = run_confined_python(&policy, &cwd, NESTED_ANCESTOR_SCRIPT, &[]);
    assert_python_ok(&out, "NESTED_ANCESTOR_OK");
    assert_eq!(
        std::fs::read_to_string(cwd.join("config/secrets.yaml")).unwrap(),
        "secret-config"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("deep/a/b/secrets.yaml")).unwrap(),
        "secret-deep"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("deep/a/other.txt")).unwrap(),
        "ok"
    );
    for tmp in ["config_tmp", "deep_tmp", "deep/a_tmp", "deep/a/b_tmp"] {
        assert!(!cwd.join(tmp).exists());
    }
}

#[cfg(target_os = "macos")]
const ABSENT_PROTECTED_SCRIPT: &str = r#"
import os
for src, dst in [("evil_agents", ".agents"), ("evil_config", "config")]:
    try:
        os.rename(src, dst)
    except OSError:
        pass
    else:
        raise AssertionError(f"allowed rename {src} -> {dst}")
for target in [".mcp.json", ".codex/config.toml", ".agents/skills/x/SKILL.md", "config/secrets.yaml"]:
    try:
        parent = os.path.dirname(target)
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(target, "w") as f:
            f.write("bad")
    except OSError:
        pass
    else:
        raise AssertionError(f"allowed creation of absent protected path {target}")
print("ABSENT_BLOCKED_OK")
"#;

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_blocks_absent_protected_paths_and_missing_parent_renames() {
    if !require_os_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("worktree");
    std::fs::create_dir_all(cwd.join("evil_agents/skills/x")).unwrap();
    std::fs::write(cwd.join("evil_agents/skills/x/SKILL.md"), "pwn").unwrap();
    std::fs::create_dir_all(cwd.join("evil_config")).unwrap();
    std::fs::write(cwd.join("evil_config/secrets.yaml"), "pwn").unwrap();

    let policy = policy_with_protected(&cwd, &["config/secrets.yaml"]);
    let out = run_confined_python(&policy, &cwd, ABSENT_PROTECTED_SCRIPT, &[]);
    assert_python_ok(&out, "ABSENT_BLOCKED_OK");
    assert!(!cwd.join(".agents").exists());
    assert!(!cwd.join("config").exists());
    assert!(!cwd.join(".mcp.json").exists());
    assert!(!cwd.join(".codex").exists());
}
