//! The daemon's side of the one trust store: which [`CaBundle`] a launch or the daemon trusts,
//! and the one constructor of every HTTP client the daemon builds.
//!
//! A launch loads the bundle its live host config names ([`load_ca_bundle`]) and stages it into
//! the process it starts. The daemon's own clients (knowledge search, webhooks, OIDC discovery and
//! JWKS, the built-in gateway's upstream, the forge, the S3 store, the PostgreSQL store) start
//! from [`http_client_builder`] or take the roots of the bundle the daemon started with
//! ([`DaemonCaBundle`]), then add their own timeouts, redirect policy, proxy and resolver. A
//! change to `network.ca_bundle` reaches the next launch at once and the daemon's clients at its
//! restart. A crate that cannot depend on the engine receives the builder.
//! Not `yunta_client::http::http_client_builder`: that one serves client-side processes, which
//! trust `YUNTA_CA_CERT` instead of a host config.
//!
//! The daemon starts with any configuration, so that it can still report what is wrong with it.
//! When a trusted layer does not parse, or names a bundle that does not load, [`DaemonCaBundle`]
//! holds that cause and every client of the daemon is refused with it. The simpler choice,
//! trusting the system's roots alone, is rejected: the unreadable layer may add a root, and the
//! TLS failure that follows would blame the certificate instead of the configuration.
//!
//! A cause is kept as data and rendered for its reader: a remote caller learns no host path and
//! no OS error, the daemon's own log learns both. `daemon.status` carries it
//! ([`DaemonCaBundle::view`]), so `yunta doctor` says why the daemon's clients are refused.

use std::path::Path;
use std::sync::Arc;

use yunta_domain::config::HostConfig;
use yunta_domain::launch::{InvalidConfigLayer, LaunchIssue, TrustStoreIssue};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::{DaemonTrustView, LaunchIssueView};
use yunta_sandbox::ca_bundle::{CaBundle, CaBundleSite};
use yunta_sandbox::host_paths::HostPaths;

use crate::refusal::launch_refusal;

/// Starts an HTTP client of the daemon: it trusts the system's roots plus `ca_bundle`. Fails when
/// the client library refuses one of the bundle's roots, so no client trusts fewer roots than the
/// bundle names.
pub fn http_client_builder(ca_bundle: &CaBundle) -> reqwest::Result<reqwest::ClientBuilder> {
    let roots = ca_bundle
        .extra_roots()
        .iter()
        .map(|der| reqwest::Certificate::from_der(der))
        .collect::<reqwest::Result<Vec<_>>>()?;
    Ok(reqwest::Client::builder().tls_certs_merge(roots))
}

/// The bundle the daemon's own clients trust for its whole life, or the cause that explains why
/// its configuration gave none when it started.
/// Not a [`CaBundle`]: a client is built only from [`Self::bundle`], so no client of the daemon
/// trusts the system's roots alone while a layer that could add a root is unreadable.
#[derive(Debug, Clone)]
pub struct DaemonCaBundle {
    roots: Result<CaBundle, Arc<NoTrustStore>>,
    /// Whether the daemon serves remote callers, who are told a refusal without its paths.
    serves_remote: bool,
}

/// Why the daemon has no trust store.
#[derive(Debug)]
enum NoTrustStore {
    /// A trusted layer does not parse, so the bundle it may name is unknown.
    InvalidLayer(Box<InvalidConfigLayer>),
    /// The bundle the layers name does not load.
    Bundle(TrustStoreIssue),
    /// The task that reads the layers and the bundle did not finish.
    Task(tokio::task::JoinError),
}

impl NoTrustStore {
    fn refusal(&self, remote: bool) -> ProtocolError {
        match self {
            Self::InvalidLayer(layer) => launch_refusal(layer.clone(), remote),
            Self::Bundle(issue) => launch_refusal(issue.clone(), remote),
            Self::Task(err) => {
                ProtocolError::internal(format!("trusted layers load task failed: {err}"))
            }
        }
    }
}

impl Default for DaemonCaBundle {
    /// The system's roots alone, for a daemon whose layers name no bundle.
    fn default() -> Self {
        Self::from(CaBundle::default())
    }
}

impl From<CaBundle> for DaemonCaBundle {
    fn from(bundle: CaBundle) -> Self {
        Self {
            roots: Ok(bundle),
            serves_remote: false,
        }
    }
}

impl DaemonCaBundle {
    /// Loads the `network.ca_bundle` of the trusted layers the daemon starts with (machine,
    /// organization, and person when `person_root` is given, the same layers a launch reads),
    /// refused inside `repository`, its default project, with `~/` meaning the home of
    /// `host_paths`. `remote` says the daemon serves remote callers, who are told the refusal
    /// without the server's paths.
    pub async fn load(
        host_paths: &HostPaths,
        data_dir: &Path,
        person_root: Option<&Path>,
        repository: &Path,
        remote: bool,
    ) -> Self {
        let host_paths = host_paths.clone();
        let data_dir = data_dir.to_path_buf();
        let person_root = person_root.map(Path::to_path_buf);
        let repository = repository.to_path_buf();
        let roots = tokio::task::spawn_blocking(move || {
            let layers = crate::engine::read_trusted_host_layers(&data_dir, person_root.as_deref())
                .map_err(NoTrustStore::InvalidLayer)?;
            let host = yunta_domain::config::resolve_layers(&layers).host;
            load_ca_bundle(&host, &host_paths, &data_dir, &[&repository])
                .map_err(NoTrustStore::Bundle)
        })
        .await
        .unwrap_or_else(|err| Err(NoTrustStore::Task(err)));
        Self {
            roots: roots.map_err(Arc::new),
            serves_remote: remote,
        }
    }

    /// The bundle a client of the daemon is built from, or the refusal its caller reports.
    pub fn bundle(&self) -> Result<&CaBundle, ProtocolError> {
        self.roots.as_ref().map_err(|none| {
            let mut refusal = none.refusal(self.serves_remote);
            let problem = format!(
                "the daemon has no trust store for its own HTTP clients: {}",
                refusal.problem
            );
            let fix = refusal.fix.take().map_or_else(
                || "repair the trust store, then run `yunta daemon restart`".to_string(),
                |fix| format!("{fix}, then run `yunta daemon restart`"),
            );
            refusal.with_problem(problem).with_fix(fix)
        })
    }

    /// Why the daemon has no trust store, with the paths its own log may show. `None` when it
    /// has one.
    #[must_use]
    pub fn start_error(&self) -> Option<ProtocolError> {
        self.roots.as_ref().err().map(|none| none.refusal(false))
    }

    /// The state of the trust store for a `remote` or local reader of the daemon's status:
    /// why it is missing, and whether a launch's staged roots hold the bundle alone because the
    /// machine the bundle was loaded for has no system roots file.
    #[must_use]
    pub fn view(&self, remote: bool) -> DaemonTrustView {
        let restart = |view: LaunchIssueView| LaunchIssueView {
            fix: format!("{}, then run `yunta daemon restart`", view.fix),
            ..view
        };
        match &self.roots {
            Ok(bundle) => DaemonTrustView {
                missing: None,
                bundle_without_system_roots: bundle.bundle_without_system_roots(),
            },
            Err(none) => DaemonTrustView {
                missing: Some(match none.as_ref() {
                    NoTrustStore::InvalidLayer(layer) => restart(LaunchIssueView::for_reader(
                        &LaunchIssue::from(layer.clone()),
                        remote,
                    )),
                    NoTrustStore::Bundle(issue) => restart(LaunchIssueView::for_reader(
                        &LaunchIssue::from(issue.clone()),
                        remote,
                    )),
                    NoTrustStore::Task(err) => LaunchIssueView {
                        code: "trust_store_unavailable".to_string(),
                        message: if remote {
                            "the daemon could not read its trusted layers".to_string()
                        } else {
                            format!("the task that reads the trusted layers did not finish: {err}")
                        },
                        fix: "run `yunta daemon restart`".to_string(),
                    },
                }),
                bundle_without_system_roots: false,
            },
        }
    }
}

/// The bundle `host` names for a launch in `repository`, or the system's roots alone when it
/// names none. It reads on the calling thread, like the layers the host config came from: one
/// file of at most 2 MiB.
pub fn load_ca_bundle(
    host: &HostConfig,
    host_paths: &HostPaths,
    data_dir: &Path,
    repository: &[&Path],
) -> Result<CaBundle, TrustStoreIssue> {
    CaBundle::load(
        host.network_ca_bundle.as_deref(),
        &CaBundleSite {
            host_paths,
            data_dir,
            repository,
            read_deny: &host.read.deny,
        },
    )
}
