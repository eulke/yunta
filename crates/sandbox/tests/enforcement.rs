use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use yunta_core::port::PermissionProfile;
use yunta_core::process::group::force_kill_group;
use yunta_core::process::mark::{SessionMark, MARK_VAR};
use yunta_core::process::signal::{liveness, Liveness};
use yunta_core::process::SearchPath;
use yunta_core::{Pid, RunId};
use yunta_sandbox::{SandboxOptions, SandboxPolicy};

use crate::support::{
    assert_python_ok, confinement, require_os_sandbox, run_confined_python,
    spawn_loopback_echo_server,
};

struct EditFixture {
    _base: tempfile::TempDir,
    cwd: PathBuf,
    artifacts: PathBuf,
    register: PathBuf,
    extra_dir: PathBuf,
    extra_file: PathBuf,
}

fn prepare_edit_fixture() -> EditFixture {
    let base = tempfile::tempdir().unwrap();
    let cwd = base.path().join("worktree");
    let artifacts = base.path().join("artifacts");
    let register = base.path().join("git-common");
    let extra_dir = base.path().join("extra-dir");
    let extra_file = base.path().join(".claude.json");
    for d in [
        &cwd,
        &artifacts,
        &register,
        &extra_dir,
        &cwd.join(".claude"),
        &cwd.join(".codex"),
        &cwd.join(".agents/skills/grill"),
        &cwd.join(".git"),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    for (rel, content) in [
        (".mcp.json", "{}"),
        (".claude/settings.json", "{}"),
        (".codex/config.toml", ""),
        (".agents/skills/grill/SKILL.md", "# grill"),
        (".git/config", ""),
    ] {
        std::fs::write(cwd.join(rel), content).unwrap();
    }
    std::fs::write(register.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(&extra_file, "{}").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(cwd.join(".claude"), cwd.join("link_claude")).unwrap();
        std::os::unix::fs::symlink(cwd.join(".mcp.json"), cwd.join("link_mcp")).unwrap();
    }
    EditFixture {
        _base: base,
        cwd,
        artifacts,
        register,
        extra_dir,
        extra_file,
    }
}

const EDIT_ENFORCEMENT_SCRIPT: &str = r#"
import os
def expect_ok(path, data="ok"):
    with open(path, "w") as f: f.write(data)
def expect_fail(path):
    try:
        with open(path, "w") as f: f.write("bad")
    except OSError:
        return
    raise AssertionError(f"expected write denial for {path}")
cwd = os.environ["SB_CWD"]
expect_ok(os.path.join(cwd, "src_ok.txt"))
expect_ok(os.path.join(os.environ["SB_ARTIFACTS"], "report.md"))
expect_ok(os.path.join(os.environ["SB_EXTRA_DIR"], "state.json"))
expect_ok(os.environ["SB_EXTRA_FILE"], '{"ok":true}')
expect_ok(os.environ["SB_TMP_FILE"])
expect_ok("/dev/null", "discard")
for rel in [".claude/settings.json", ".codex/config.toml", ".agents/skills/grill/SKILL.md", ".mcp.json", ".git/config", "link_claude/pwn.txt", "link_mcp"]:
    expect_fail(os.path.join(cwd, rel))
expect_fail(os.path.join(os.environ["SB_REGISTER"], "HEAD"))
expect_fail("/etc/yunta_sandbox_should_never_exist")
print("ALL_CHECKS_PASSED")
"#;

#[test]
fn edit_confinement_enforces_writable_roots_and_denies_protected_paths() {
    if !require_os_sandbox() {
        return;
    }
    let f = prepare_edit_fixture();
    let conf = confinement(
        &f.cwd,
        PermissionProfile::Edit,
        false,
        std::slice::from_ref(&f.artifacts),
        Some(&f.register),
    );
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: f.cwd.clone(),
            extra_writable: vec![f.extra_dir.clone(), f.extra_file.clone()],
            ..Default::default()
        },
    )
    .unwrap();
    let scratch_file =
        std::env::temp_dir().join(format!("yunta-sb-tmp-{}.txt", std::process::id()));
    let out = run_confined_python(
        &policy,
        &f.cwd,
        EDIT_ENFORCEMENT_SCRIPT,
        &[
            ("SB_CWD", &f.cwd.display().to_string()),
            ("SB_ARTIFACTS", &f.artifacts.display().to_string()),
            ("SB_EXTRA_DIR", &f.extra_dir.display().to_string()),
            ("SB_EXTRA_FILE", &f.extra_file.display().to_string()),
            ("SB_REGISTER", &f.register.display().to_string()),
            ("SB_TMP_FILE", &scratch_file.display().to_string()),
        ],
    );
    let _ = std::fs::remove_file(&scratch_file);
    assert_python_ok(&out, "ALL_CHECKS_PASSED");
}

#[test]
fn read_only_denies_cwd_even_inside_tmpdir_while_allowing_temp_outside_cwd() {
    if !require_os_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("worktree");
    std::fs::create_dir_all(&cwd).unwrap();
    let temp_outside = dir.path().join("outside-in-tmp.txt");
    let conf = confinement(&cwd, PermissionProfile::ReadOnly, false, &[], None);
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: cwd.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let script = r#"
import os
open(os.environ["SB_OUTSIDE"], "w").write("allowed")
try:
    open(os.path.join(os.environ["SB_CWD"], "blocked.txt"), "w").write("bad")
except OSError:
    print("READONLY_OK")
else:
    raise AssertionError("ReadOnly allowed write inside cwd under TMPDIR")
"#;
    let out = run_confined_python(
        &policy,
        &cwd,
        script,
        &[
            ("SB_CWD", &cwd.display().to_string()),
            ("SB_OUTSIDE", &temp_outside.display().to_string()),
        ],
    );
    assert_python_ok(&out, "READONLY_OK");
    assert!(!cwd.join("blocked.txt").exists());
    assert_eq!(std::fs::read_to_string(&temp_outside).unwrap(), "allowed");
}

#[test]
fn network_isolation_blocks_loopback_and_external_when_disallowed() {
    if !require_os_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (port, _server) = spawn_loopback_echo_server();
    let conf = confinement(dir.path(), PermissionProfile::Edit, false, &[], None);
    let closed = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            allow_loopback: false,
            ..Default::default()
        },
    )
    .unwrap();
    let script = format!(
        r#"
import socket
for addr in [("127.0.0.1", {port}), ("1.1.1.1", 80)]:
    s = socket.socket()
    s.settimeout(1.0)
    try:
        s.connect(addr)
    except OSError:
        s.close()
    else:
        s.close()
        raise AssertionError(addr)
print("NET_CLOSED_OK")
"#
    );
    let out = run_confined_python(&closed, dir.path(), &script, &[]);
    assert_python_ok(&out, "NET_CLOSED_OK");
}

fn loopback_probe_script(port: u16, check_ext: bool) -> String {
    let ext_flag = if check_ext { "True" } else { "False" };
    format!(
        r#"
import socket
s = socket.socket()
s.settimeout(2.0)
s.connect(("127.0.0.1", {port}))
s.sendall(b"ping")
assert s.recv(4) == b"pong"
s.close()
if {ext_flag}:
    for family, addr in [
        (socket.AF_INET, ("1.1.1.1", 80)),
        (socket.AF_INET6, ("2606:4700:4700::1111", 80)),
    ]:
        e = socket.socket(family, socket.SOCK_STREAM)
        e.settimeout(1.0)
        try:
            e.connect(addr)
        except OSError:
            e.close()
        else:
            e.close()
            raise AssertionError(f"leaked external TCP: {{addr}}")
print("LOOPBACK_OK")
"#
    )
}

#[test]
fn network_isolation_allows_loopback_when_enabled() {
    if !require_os_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (port, server) = spawn_loopback_echo_server();
    let conf = confinement(dir.path(), PermissionProfile::Edit, false, &[], None);
    let loopback = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.path().to_path_buf(),
            allow_loopback: true,
            ..Default::default()
        },
    )
    .unwrap();
    let wrapped = loopback
        .wrap_parts_or_degrade(Path::new("python3"), &[], &SearchPath::default())
        .unwrap();
    if cfg!(target_os = "macos") {
        assert!(
            wrapped.filesystem_confined && wrapped.network_confined && wrapped.degraded.is_none(),
            "{wrapped:?}"
        );
    } else {
        assert!(
            wrapped.filesystem_confined && !wrapped.network_confined && wrapped.degraded.is_some(),
            "{wrapped:?}"
        );
    }
    let script = loopback_probe_script(port, cfg!(target_os = "macos"));
    let out = run_confined_python(&loopback, dir.path(), &script, &[]);
    assert_python_ok(&out, "LOOPBACK_OK");
    let _ = server.join();
}

fn spawn_confined_grandchild(dir: &Path, fifo_path: &Path) -> tokio::process::Child {
    let conf = confinement(dir, PermissionProfile::Edit, false, &[], None);
    let policy = SandboxPolicy::from_confinement(
        &conf,
        SandboxOptions {
            cwd: dir.to_path_buf(),
            ..Default::default()
        },
    )
    .unwrap();
    let script = format!(
        "python3 -c 'import subprocess, sys; p = subprocess.Popen([\"sleep\", \"60\"]); open(sys.argv[1], \"w\").write(str(p.pid) + \"\\n\"); p.wait()' '{}'",
        fifo_path.display()
    );
    let (prog, wrapped_args) = policy
        .wrap_parts(
            Path::new("/bin/sh"),
            &["-c".to_string(), script],
            &SearchPath::default(),
        )
        .unwrap();
    let mark = SessionMark::new(&"01HZYXW8M6D4V2T0R9Q7P5N3K1".parse::<RunId>().unwrap());
    let mut std_cmd = Command::new(prog);
    std_cmd
        .args(wrapped_args)
        .current_dir(dir)
        .env(MARK_VAR, mark.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        std_cmd.process_group(0);
    }
    tokio::process::Command::from(std_cmd)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn process_group_cleanup_kills_confined_wrapper_and_grandchild() {
    if !require_os_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fifo_path = dir.path().join("pids.fifo");
    assert!(Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .unwrap()
        .success());
    let mut child = spawn_confined_grandchild(dir.path(), &fifo_path);
    let pgid = Pid::try_from(child.id().unwrap()).unwrap();
    let grandchild_raw = tokio::task::spawn_blocking(move || std::fs::read_to_string(fifo_path))
        .await
        .unwrap()
        .unwrap();
    let grandchild_pid = Pid::try_from(grandchild_raw.trim().parse::<u32>().unwrap()).unwrap();

    force_kill_group(pgid).await.unwrap();
    let _ = child.wait().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while liveness(grandchild_pid) != Liveness::Dead {
        assert!(
            std::time::Instant::now() < deadline,
            "grandchild {grandchild_pid} survived confined pgid kill"
        );
        tokio::task::yield_now().await;
    }
}
