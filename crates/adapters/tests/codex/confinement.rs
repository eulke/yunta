//! Confinement, probe version floor, and `thread/start` sandbox/profile mapping tests.

use super::*;

use yunta_core::port::ProbeReport;
use yunta_core::process::SearchPath;
use yunta_core::{AdapterError, Unbuildable};

#[tokio::test]
async fn a_codex_older_than_the_profile_floor_is_unhealthy_at_probe() {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("codex");
    yunta_testkit_core::program::write(&binary, "#!/bin/sh\necho codex-cli 0.156.0\n");
    let drv = CodexAppServerDriver::new(&ProviderConfig {
        command: Some(binary),
        ..ProviderConfig::default()
    });
    assert!(matches!(
        drv.probe(&SearchPath::default()).await.unwrap(),
        ProbeReport::Unhealthy { .. }
    ));

    let ok_bin = dir.path().join("codex-157");
    yunta_testkit_core::program::write(&ok_bin, "#!/bin/sh\necho codex-cli 0.157.0\n");
    let drv_ok = CodexAppServerDriver::new(&ProviderConfig {
        command: Some(ok_bin),
        ..ProviderConfig::default()
    });
    assert!(matches!(
        drv_ok.probe(&SearchPath::default()).await.unwrap(),
        ProbeReport::Healthy { .. }
    ));
}

#[tokio::test]
async fn an_unconfined_session_that_closes_its_network_is_refused() {
    let drv = CodexAppServerDriver::new(&ProviderConfig {
        command: Some(stub_path()),
        ..ProviderConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let mut req = request(dir.path().to_path_buf());
    confine(&mut req, PermissionProfile::Full, false, true).unwrap();
    req.confinement.network = false;
    let Err(refusal) = drv.open_session(req, allow_all_broker()).await else {
        panic!("an unconfined session with its network closed opened");
    };
    assert!(
        matches!(
            refusal,
            AdapterError::FenceUnbuildable {
                source: Unbuildable::NetworkUnclosable,
                ..
            }
        ),
        "{refusal:?}"
    );
}

async fn assert_thread_start_confinement(profile: PermissionProfile, network: bool) {
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let artifacts = dir.path().join("run/artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let script_path = write_script(dir.path(), &json!([{}]));
    let rpc_log = dir.path().join("rpc.jsonl");

    let drv = CodexAppServerDriver::new(&ProviderConfig {
        command: Some(stub_path()),
        ..Default::default()
    });
    let mut req = base_request(&worktree, &script_path, &rpc_log);
    req.scratch_dir = dir.path().join("scratch");
    req.artifact_dir = Some(artifacts.clone());
    confine(&mut req, profile, false, network).unwrap();

    let mut session = drv.open_session(req, allow_all_broker()).await.unwrap();
    let _ = run_turn(&mut *session, "check").await.unwrap();
    close_session(session).await;

    let log = read_rpc_log(&rpc_log);
    let start = log
        .iter()
        .find(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("thread/start"))
        .unwrap();
    verify_thread_start_payload(start, profile, &artifacts, network);
}

fn verify_thread_start_payload(
    start: &serde_json::Value,
    profile: PermissionProfile,
    artifacts: &std::path::Path,
    network: bool,
) {
    assert_eq!(
        start.pointer("/msg/params/approvalPolicy"),
        Some(&json!("untrusted"))
    );
    let avail = yunta_sandbox::probe(&SearchPath::default());
    let os_handles = avail.filesystem_isolation && (network || avail.network_isolation);
    if profile == PermissionProfile::Full || os_handles {
        // When `yunta-sandbox` confines at OS level (or profile is Full), Codex
        // runs with `sandbox: "danger-full-access"` to avoid nested sandboxes.
        assert_eq!(
            start.pointer("/msg/params/sandbox"),
            Some(&json!("danger-full-access"))
        );
        assert!(start.pointer("/msg/params/permissions").is_none());
        return;
    }
    let expected_mode = match profile {
        PermissionProfile::ReadOnly => ":read-only",
        PermissionProfile::Edit => ":workspace",
        PermissionProfile::Full => unreachable!(),
    };
    assert_eq!(
        start.pointer("/msg/params/permissions"),
        Some(&json!("yunta-session"))
    );
    assert!(start.pointer("/msg/params/sandbox").is_none());
    assert_eq!(
        start.pointer("/msg/params/config/permissions/yunta-session/extends"),
        Some(&json!(expected_mode))
    );
    assert_eq!(
        start.pointer("/msg/params/config/permissions/yunta-session/network/enabled"),
        Some(&json!(network))
    );
    let fs = start
        .pointer("/msg/params/config/permissions/yunta-session/filesystem")
        .and_then(|v| v.as_object())
        .unwrap();
    assert_eq!(
        fs.get(&artifacts.display().to_string()),
        Some(&json!("write"))
    );
}

#[tokio::test]
async fn permission_profiles_configure_thread_start_cleanly() {
    for (profile, network) in [
        (PermissionProfile::ReadOnly, false),
        (PermissionProfile::Edit, true),
        (PermissionProfile::Edit, false),
        (PermissionProfile::Full, true),
    ] {
        assert_thread_start_confinement(profile, network).await;
    }
}

async fn run_isolated_auth_probe(
    dir: &std::path::Path,
    provider_home: Option<&std::path::Path>,
    req_home: Option<std::path::PathBuf>,
) -> std::path::PathBuf {
    let env_file = dir.join("env.txt");
    let script_path = write_script(dir, &json!([{}]));
    let rpc_log = dir.join("rpc.jsonl");
    let drv_env = provider_home
        .map(|h| std::collections::HashMap::from([("HOME".into(), h.display().to_string())]))
        .unwrap_or_default();
    let mut req = base_request(dir, &script_path, &rpc_log);
    req.cli_config = yunta_core::CliConfig::Isolated;
    req.home = req_home;
    req.env
        .plain
        .insert("CODEX_STUB_ENV_FILE".into(), env_file.display().to_string());
    let mut session = driver_with_env(drv_env)
        .open_session(req, allow_all_broker())
        .await
        .unwrap();
    let _ = run_turn(&mut *session, "isolated").await.unwrap();
    close_session(session).await;
    let env_txt = std::fs::read_to_string(&env_file).unwrap();
    let expected = dir.join(".yunta-scratch/codex-home");
    assert!(env_txt.contains(&format!("CODEX_HOME={}", expected.display())));
    expected
}

#[tokio::test]
async fn isolated_session_copies_auth_from_req_home_and_respects_provider_home_precedence() {
    let dir1 = tempfile::tempdir().unwrap();
    let ambient_home = dir1.path().join("ambient-home");
    std::fs::create_dir_all(ambient_home.join(".codex")).unwrap();
    std::fs::write(ambient_home.join(".codex/auth.json"), "{\"src\":\"req\"}").unwrap();
    let codex_home1 = run_isolated_auth_probe(dir1.path(), None, Some(ambient_home)).await;
    assert_eq!(
        std::fs::read_to_string(codex_home1.join("auth.json")).unwrap(),
        "{\"src\":\"req\"}"
    );

    let dir2 = tempfile::tempdir().unwrap();
    let fallback_home = dir2.path().join("fallback-home");
    let provider_home = dir2.path().join("provider-home");
    for (home, body) in [
        (&fallback_home, "{\"src\":\"fallback\"}"),
        (&provider_home, "{\"src\":\"provider\"}"),
    ] {
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/auth.json"), body).unwrap();
    }
    let codex_home2 =
        run_isolated_auth_probe(dir2.path(), Some(&provider_home), Some(fallback_home)).await;
    assert_eq!(
        std::fs::read_to_string(codex_home2.join("auth.json")).unwrap(),
        "{\"src\":\"provider\"}"
    );
}

#[tokio::test]
async fn run_tools_with_closed_network_falls_back_to_yunta_session_on_linux() {
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let script_path = write_script(dir.path(), &json!([{}]));
    let rpc_log = dir.path().join("rpc.jsonl");

    let drv = CodexAppServerDriver::new(&ProviderConfig {
        command: Some(stub_path()),
        ..Default::default()
    });
    let mut req = base_request(&worktree, &script_path, &rpc_log);
    req.scratch_dir = dir.path().join("scratch");
    req.run_tools_endpoint = Some(RunToolsEndpoint {
        url: "http://127.0.0.1:43215/mcp".to_string(),
        token: Secret::new("codex-loopback-tok".to_string()),
    });
    confine(&mut req, PermissionProfile::Edit, false, false).unwrap();

    let mut session = drv.open_session(req, allow_all_broker()).await.unwrap();
    let _ = run_turn(&mut *session, "check").await.unwrap();
    close_session(session).await;

    let log = read_rpc_log(&rpc_log);
    let start = log
        .iter()
        .find(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("thread/start"))
        .unwrap();
    if cfg!(target_os = "macos") {
        assert_eq!(
            start.pointer("/msg/params/sandbox"),
            Some(&json!("danger-full-access"))
        );
        assert!(start.pointer("/msg/params/permissions").is_none());
    } else {
        assert_eq!(
            start.pointer("/msg/params/permissions"),
            Some(&json!("yunta-session"))
        );
        assert!(start.pointer("/msg/params/sandbox").is_none());
        assert_eq!(
            start.pointer("/msg/params/config/permissions/yunta-session/network/enabled"),
            Some(&json!(false))
        );
    }
}
