//! A temporary machine for a driver test: a home, Yunta's data directory and a conversation
//! directory, from which a provider resolves and derives its launch the way a local session's
//! does, so a driver test runs the launch a session would hand it.

use std::path::{Path, PathBuf};

use yunta_domain::config::{Config, LoadsPolicy};
use yunta_domain::id::ProviderId;
use yunta_domain::launch::SandboxBackend;
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::confinement::{canonicalize_best_effort, Confinement};
use yunta_sandbox::host_paths::HostPaths;

use super::{
    check_provider, derive_launch, resolve_provider, LaunchSite, ProviderLaunch, ProviderRequest,
    ResolvedProvider, StateAccess,
};

/// The machine: its own home, data directory and conversation directory, removed on drop.
pub(crate) struct TestMachine {
    _root: tempfile::TempDir,
    pub(crate) root: PathBuf,
    pub(crate) host_paths: HostPaths,
    pub(crate) data_dir: PathBuf,
}

impl TestMachine {
    pub(crate) fn new() -> Self {
        let root_dir = tempfile::tempdir().unwrap();
        let root = canonicalize_best_effort(root_dir.path());
        let home = root.join("home");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        Self {
            _root: root_dir,
            host_paths: HostPaths {
                home,
                path_var: "/usr/bin:/bin".to_string(),
                system_root: root.join("system-root"),
                administrator_uid: 0,
            },
            root,
            data_dir,
        }
    }

    /// Resolves `provider` from `config` as a local session asks for it, under `loads`, and
    /// derives its launch in `confinement` for the conversation at `conversation_dir`.
    pub(crate) fn launch(
        &self,
        config: &Config,
        provider: &str,
        loads: LoadsPolicy,
        confinement: Confinement,
        conversation_dir: &Path,
    ) -> (ResolvedProvider, ProviderLaunch) {
        self.launch_with(
            StateAccess::ReadWrite,
            config,
            provider,
            loads,
            confinement,
            conversation_dir,
        )
    }

    /// Like [`Self::launch`], for a launch that writes what `state_access` says.
    pub(crate) fn launch_with(
        &self,
        state_access: StateAccess,
        config: &Config,
        provider: &str,
        loads: LoadsPolicy,
        confinement: Confinement,
        conversation_dir: &Path,
    ) -> (ResolvedProvider, ProviderLaunch) {
        let provider = ProviderId::parse(provider).unwrap();
        let request = ProviderRequest {
            provider: &provider,
            config,
            loads,
            state_access,
            host_paths: &self.host_paths,
            data_dir: &self.data_dir,
            backend: SandboxBackend::on_host(confinement.external).unwrap(),
            remote: false,
            policy: None,
            denied_loopback_ports: &[],
            builtin_gateway: None,
            ca_bundle: CaBundle::default(),
        };
        assert_eq!(check_provider(&request), Ok(None));
        let resolved = resolve_provider(&request, None).unwrap();
        let launch = derive_launch(
            &resolved,
            LaunchSite {
                confinement,
                conversation_dir,
                run_token: None,
            },
        )
        .unwrap();
        (resolved, launch)
    }
}
