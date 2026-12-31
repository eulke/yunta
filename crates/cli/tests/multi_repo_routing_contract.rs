//! End-to-end CLI tests verifying that a single local daemon spawned from `repo-a`
//! serves `repo-b`, nested subdirectories, local path absolutization, `$HOME` / `/`
//! `yunta init` safety refusal, and per-project `yunta migrate --check`.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use tempfile::TempDir;
use yunta_server::socket::DaemonLock;

fn yunta_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_yunta"))
}

struct DaemonCleanupGuard {
    socket: PathBuf,
    home: PathBuf,
}

impl Drop for DaemonCleanupGuard {
    fn drop(&mut self) {
        let _ = Command::new(yunta_bin())
            .args(["--socket", &self.socket.to_string_lossy(), "daemon", "stop"])
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(meta) = DaemonLock::read_metadata(&self.socket) {
            if meta.pid != std::process::id() && DaemonLock::is_locked(&self.socket) {
                let _ = Command::new("kill")
                    .args(["-TERM", &meta.pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

fn init_git(dir: &Path, home: &Path) {
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }
}

fn run_yunta(cwd: &Path, home: &Path, sock: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(yunta_bin());
    cmd.args(["--json", "--socket", &sock.to_string_lossy()])
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("YUNTA_DAEMON_IDLE_EXIT", "5m")
        .env_remove("YUNTA_SERVER")
        .env_remove("YUNTA_TOKEN");
    cmd.output().expect("spawn yunta")
}

#[test]
fn single_local_daemon_routes_multi_repo_cli_commands_and_guards_home_and_root() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let sock = tmp.path().join("daemon.sock");
    std::fs::create_dir_all(home.join(".yunta/data")).unwrap();
    yunta_testkit::host::stay_offline(&home);
    let person_config = std::fs::read(home.join(".yunta/config.yaml")).unwrap();
    let _cleanup = DaemonCleanupGuard {
        socket: sock.clone(),
        home: home.clone(),
    };

    // repo-a: initialized with workflow `wf-a` and nested subdirectory `sub/deep`.
    let repo_a = tmp.path().join("repo-a");
    let repo_a_sub = repo_a.join("sub/deep");
    std::fs::create_dir_all(repo_a.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&repo_a_sub).unwrap();
    std::fs::write(
        repo_a.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok-a: \"true\"\n",
    )
    .unwrap();
    std::fs::write(
        repo_a.join(".yunta/workflows/wf-a.yaml"),
        "version: 1\ndescription: Repo A workflow\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step-a:\n    kind: command\n    run: ok-a\n",
    )
    .unwrap();
    std::fs::write(repo_a.join("README.md"), "repo-a\n").unwrap();
    init_git(&repo_a, &home);

    // repo-b: fresh git repo WITHOUT `.yunta/config.yaml` yet (only a workflow `wf-b`).
    let repo_b = tmp.path().join("repo-b");
    std::fs::create_dir_all(repo_b.join(".yunta/workflows")).unwrap();
    std::fs::write(
        repo_b.join(".yunta/workflows/wf-b.yaml"),
        "version: 1\ndescription: Repo B workflow\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step-b:\n    kind: command\n    run: ok-b\n",
    )
    .unwrap();
    std::fs::write(repo_b.join("README.md"), "repo-b\n").unwrap();
    init_git(&repo_b, &home);

    // 1. Auto-spawn the daemon from `repo-a` via `yunta list`.
    let list_a = run_yunta(&repo_a, &home, &sock, &["list"]);
    assert!(
        list_a.status.success(),
        "repo-a list failed: {}",
        String::from_utf8_lossy(&list_a.stderr)
    );
    let list_a_json: Value = serde_json::from_slice(&list_a.stdout).unwrap();
    let names_a: Vec<&str> = list_a_json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(names_a.contains(&"wf-a"), "expected wf-a: {names_a:?}");
    assert!(!names_a.contains(&"wf-b"), "unexpected wf-b: {names_a:?}");

    // 2. From `repo-a/sub/deep`, `yunta list` walks up to `repo-a` git toplevel!
    let list_sub = run_yunta(&repo_a_sub, &home, &sock, &["list"]);
    assert!(
        list_sub.status.success(),
        "repo-a subdir list failed: {}",
        String::from_utf8_lossy(&list_sub.stderr)
    );
    let list_sub_json: Value = serde_json::from_slice(&list_sub.stdout).unwrap();
    let names_sub: Vec<&str> = list_sub_json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(names_sub.contains(&"wf-a"), "subdir must resolve to repo-a");

    // 3. From `repo-b`, `yunta init` writes `repo-b/.yunta/config.yaml` (not `repo-a`!).
    let init_b = run_yunta(&repo_b, &home, &sock, &["init"]);
    assert!(
        init_b.status.success(),
        "repo-b init failed: stdout={} stderr={}",
        String::from_utf8_lossy(&init_b.stdout),
        String::from_utf8_lossy(&init_b.stderr)
    );
    assert!(
        repo_b.join(".yunta/config.yaml").is_file(),
        "yunta init from repo-b must write repo-b/.yunta/config.yaml"
    );

    // 4. From `repo-b`, `yunta list` lists `wf-b` (and NOT `wf-a`!).
    let list_b = run_yunta(&repo_b, &home, &sock, &["list"]);
    assert!(
        list_b.status.success(),
        "repo-b list failed: {}",
        String::from_utf8_lossy(&list_b.stderr)
    );
    let list_b_json: Value = serde_json::from_slice(&list_b.stdout).unwrap();
    let names_b: Vec<&str> = list_b_json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(names_b.contains(&"wf-b"), "expected wf-b: {names_b:?}");
    assert!(!names_b.contains(&"wf-a"), "unexpected wf-a: {names_b:?}");

    // 5. Add `ok_b` + a starter pinned model to `repo-b/.yunta/config.yaml` and run BOTH
    //    `yunta run wf-b` AND `yunta migrate --check` from `repo-b`.
    std::fs::write(
        repo_b.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok-b: \"true\"\nagent_profiles:\n  worker:\n    provider: claude\n    model: claude-sonnet-4-6\n",
    )
    .unwrap();
    let run_b = run_yunta(&repo_b, &home, &sock, &["run", "wf-b"]);
    assert!(
        run_b.status.success(),
        "repo-b run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run_b.stdout),
        String::from_utf8_lossy(&run_b.stderr)
    );
    let run_b_json: Value = serde_json::from_slice(&run_b.stdout).unwrap();
    assert_eq!(run_b_json["workflow"].as_str(), Some("wf-b"));

    // `yunta migrate --check` from `repo-b` inspects `repo-b/.yunta/config.yaml` (not `repo-a`!).
    let mig_b = run_yunta(&repo_b, &home, &sock, &["migrate", "--check"]);
    let mig_b_json: Value = serde_json::from_slice(&mig_b.stdout).unwrap();
    let mig_b_items = mig_b_json["items"].as_array().unwrap();
    assert!(
        mig_b_items
            .iter()
            .any(|item| item["id"].as_str() == Some("config.project.auto_models")),
        "migrate --check in repo-b must inspect repo-b/.yunta/config.yaml: {mig_b_json}"
    );
    let mig_a = run_yunta(&repo_a, &home, &sock, &["migrate", "--check"]);
    let mig_a_json: Value = serde_json::from_slice(&mig_a.stdout).unwrap();
    let mig_a_items = mig_a_json["items"].as_array().unwrap();
    assert!(
        !mig_a_items
            .iter()
            .any(|item| item["id"].as_str() == Some("config.project.auto_models")),
        "migrate --check in repo-a must inspect repo-a/.yunta/config.yaml (no pinned model): {mig_a_json}"
    );

    // 6. Relative path absolutization from `repo-b` resolves against `repo-b`, NOT `repo-a`!
    let backup_rel = run_yunta(&repo_b, &home, &sock, &["backup", "./local-bak.tar.gz"]);
    assert!(
        backup_rel.status.success(),
        "backup relative path from repo-b failed: {}",
        String::from_utf8_lossy(&backup_rel.stderr)
    );
    assert!(
        repo_b.join("local-bak.tar.gz").is_file(),
        "relative backup path must write inside caller cwd (repo-b), not daemon cwd (repo-a)"
    );
    assert!(!repo_a.join("local-bak.tar.gz").exists());

    let extra_dir = repo_b.join("extra-proj");
    std::fs::create_dir_all(&extra_dir).unwrap();
    let add_rel = run_yunta(
        &repo_b,
        &home,
        &sock,
        &["project", "add", "extra", "./extra-proj"],
    );
    assert!(
        add_rel.status.success(),
        "project add relative path failed: {}",
        String::from_utf8_lossy(&add_rel.stderr)
    );
    let show_extra = run_yunta(&repo_b, &home, &sock, &["project", "show", "extra"]);
    assert!(show_extra.status.success());
    let extra_json: Value = serde_json::from_slice(&show_extra.stdout).unwrap();
    let expected_extra = std::fs::canonicalize(&extra_dir)
        .unwrap()
        .display()
        .to_string();
    assert_eq!(extra_json["path"].as_str(), Some(expected_extra.as_str()));

    // 7. `yunta init` from `$HOME` (no `.git`) and `/` MUST fail closed with `unsafe_project_root`
    //    and write ZERO project config files!
    let init_home = run_yunta(&home, &home, &sock, &["init"]);
    assert!(
        !init_home.status.success(),
        "yunta init from $HOME must be refused"
    );
    assert_eq!(
        std::fs::read(home.join(".yunta/config.yaml")).unwrap(),
        person_config,
        "yunta init from $HOME must never write $HOME/.yunta/config.yaml"
    );

    let init_root = run_yunta(Path::new("/"), &home, &sock, &["init"]);
    assert!(
        !init_root.status.success(),
        "yunta init from `/` must be refused"
    );
}
