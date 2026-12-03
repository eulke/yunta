use std::sync::Arc;

use super::*;
use yunta_core::fence::{Advice, Fence};
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{Budget, PermissionProfile};
use yunta_core::process::mark::SessionMark;
use yunta_core::process::SearchPath;
use yunta_core::protected::Protected;
use yunta_core::{CliConfig, Confinement, ConfinementInput, RunId};

fn test_req(cwd: PathBuf, profile: PermissionProfile, network: bool) -> SessionOpenRequest {
    let confinement = Confinement::of(ConfinementInput {
        profile,
        scoped: false,
        network,
        checkout: &cwd,
        artifact_dir: None,
        shared_dirs: &[],
        protected: Arc::new(Protected::default()),
        git_register: None,
    })
    .unwrap();
    SessionOpenRequest {
        cwd: cwd.clone(),
        model: None,
        agent: None,
        effort: None,
        confinement,
        cli_config: CliConfig::Inherit,
        env: SessionEnv::default(),
        search_path: SearchPath::default(),
        home: None,
        fence: Fence::everything(Advice::ReportFinding),
        budget: Budget::default(),
        provider_settings: Map::new(),
        skills: Vec::new(),
        run_tools_endpoint: None,
        artifact_dir: None,
        scratch_dir: cwd.join(".yunta-scratch"),
        mark: SessionMark::new(&RunId::from("01HZYXW8M6D4V2T0R9Q7P5N3K1")),
    }
}

#[test]
fn thread_params_uses_danger_full_access_when_os_handles_confinement() {
    let dir = tempfile::tempdir().unwrap();
    let id = ProviderId::from_static("codex");

    let req_closed = test_req(dir.path().to_path_buf(), PermissionProfile::Edit, false);
    let os = thread_params(
        &id,
        &req_closed,
        None,
        OsConfinement {
            filesystem: true,
            network: true,
        },
    )
    .unwrap();
    assert_eq!(os["sandbox"], json!("danger-full-access"));
    assert_eq!(os["approvalPolicy"], json!("untrusted"));
    assert!(os.get("permissions").is_none());

    let req_open = test_req(dir.path().to_path_buf(), PermissionProfile::Edit, true);
    let fs_only_net_open = thread_params(
        &id,
        &req_open,
        None,
        OsConfinement {
            filesystem: true,
            network: false,
        },
    )
    .unwrap();
    assert_eq!(fs_only_net_open["sandbox"], json!("danger-full-access"));
    assert!(fs_only_net_open.get("permissions").is_none());
}

#[test]
fn thread_params_falls_back_to_yunta_session_when_os_omits_confinement() {
    let dir = tempfile::tempdir().unwrap();
    let req = test_req(dir.path().to_path_buf(), PermissionProfile::Edit, false);
    let id = ProviderId::from_static("codex");

    for os in [
        OsConfinement {
            filesystem: true,
            network: false,
        },
        OsConfinement {
            filesystem: false,
            network: false,
        },
    ] {
        let fallback = thread_params(&id, &req, None, os).unwrap();
        assert_eq!(fallback["permissions"], json!(PERMISSION_PROFILE));
        assert!(fallback.get("sandbox").is_none());
        assert_eq!(
            fallback["config"]["permissions"][PERMISSION_PROFILE]["extends"],
            json!(":workspace")
        );
        assert_eq!(
            fallback["config"]["permissions"][PERMISSION_PROFILE]["network"]["enabled"],
            json!(false)
        );
    }
}
