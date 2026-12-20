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
//! no OS error, the daemon's own log learns both.

use std::path::Path;
use std::sync::Arc;

use yunta_domain::config::HostConfig;
use yunta_protocol::error::ProtocolError;
use yunta_sandbox::ca_bundle::{CaBundle, CaBundleError, CaBundleSite};

use crate::engine::InvalidLayer;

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

/// The refusal a caller reports for a bundle that cannot load or stage. A `remote` reader learns
/// no host path and no OS error.
#[must_use]
pub fn ca_bundle_refusal(err: &CaBundleError, remote: bool) -> ProtocolError {
    let message = err.message(remote);
    match err {
        CaBundleError::Invalid(_) | CaBundleError::Unreadable { .. } => {
            ProtocolError::invalid("network_ca_bundle_invalid", message)
        }
        CaBundleError::Forbidden(_) => {
            ProtocolError::refused("network_ca_bundle_forbidden", message)
        }
        CaBundleError::Staging(_) => ProtocolError::internal(message),
    }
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
    InvalidLayer(InvalidLayer),
    /// The bundle the layers name does not load.
    Bundle(CaBundleError),
    /// The task that reads the layers and the bundle did not finish.
    Task(tokio::task::JoinError),
}

impl NoTrustStore {
    fn refusal(&self, remote: bool) -> ProtocolError {
        match self {
            Self::InvalidLayer(layer) => layer.refusal(remote),
            Self::Bundle(err) => ca_bundle_refusal(err, remote),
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
    /// refused inside `repository`, its default project. `remote` says the daemon serves remote
    /// callers, who are told the refusal without the server's paths.
    pub async fn load(
        data_dir: &Path,
        person_root: Option<&Path>,
        repository: &Path,
        remote: bool,
    ) -> Self {
        let data_dir = data_dir.to_path_buf();
        let person_root = person_root.map(Path::to_path_buf);
        let repository = repository.to_path_buf();
        let roots = tokio::task::spawn_blocking(move || {
            let layers = crate::engine::read_trusted_host_layers(&data_dir, person_root.as_deref())
                .map_err(NoTrustStore::InvalidLayer)?;
            let host = yunta_domain::config::resolve_layers(&layers).host;
            load_ca_bundle(
                &host,
                &crate::exec_loop::confinement::host_home_dir(),
                &data_dir,
                &[&repository],
            )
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
            refusal.fix = format!(
                "the daemon has no trust store for its own HTTP clients: {}; repair it, then run `yunta daemon restart`",
                refusal.fix
            );
            refusal
        })
    }

    /// Why the daemon has no trust store, with the paths its own log may show. `None` when it
    /// has one.
    #[must_use]
    pub fn start_error(&self) -> Option<ProtocolError> {
        self.roots.as_ref().err().map(|none| none.refusal(false))
    }
}

/// The bundle `host` names for a launch in `repository`, or the system's roots alone when it
/// names none. It reads on the calling thread, like the layers the host config came from: one
/// file of at most 2 MiB.
pub fn load_ca_bundle(
    host: &HostConfig,
    home: &Path,
    data_dir: &Path,
    repository: &[&Path],
) -> Result<CaBundle, CaBundleError> {
    CaBundle::load(
        host.network_ca_bundle.as_deref(),
        &CaBundleSite {
            home,
            data_dir,
            repository,
            read_deny: &host.read.deny,
        },
    )
}
