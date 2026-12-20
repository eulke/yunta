//! One trust store: the roots every TLS client Yunta starts or builds trusts.
//!
//! A [`CaBundle`] is the system's roots plus the certificates of the PEM file
//! `network.ca_bundle` names. [`CaBundle::load`] reads that file once, refusing a path a session
//! can write or must not read, and content that is not PEM certificates. The same value then
//! reaches both kinds of client:
//!
//! - A launched process: [`CaBundle::stage`] writes the bundle alone and the system's roots plus
//!   the bundle as two read-only files in its session directory, protects them, and points the
//!   process's TLS variables at them. The host path never enters the confinement.
//! - An HTTP client the daemon builds: [`CaBundle::extra_roots`] hands the bundle's certificates to
//!   the client builder, whose platform verifier supplies the system's roots.
//!
//! The variables a launched process reads its roots from are a closed set owned here, so no other
//! layer may set them. Not one CA setting per client: one bundle holds every root, so a person
//! configures it in one place and every client agrees.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls_pki_types::pem::PemObject as _;
use rustls_pki_types::CertificateDer;

use crate::confinement::{
    canonicalize_best_effort, expand_home_path, is_safe_readable_override, matches_read_deny,
    open_nofollow_regular_file, Confinement,
};

/// 2 MiB bounds the bundle a person configures: thousands of roots fit, a runaway file does not.
const MAX_CA_BUNDLE_BYTES: u64 = 2 * 1024 * 1024;

/// Where the system keeps its roots as one PEM file on macOS and the common Linux families; the
/// first one present is staged with the bundle for tools that replace their own roots. On a
/// machine that has none, the staged file holds the bundle alone.
const SYSTEM_ROOTS_FILES: &[&str] = &[
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
];

/// The staged file holding the bundle alone.
const BUNDLE_FILE: &str = "corp-ca.pem";

/// The staged file holding the system's roots followed by the bundle.
const SYSTEM_AND_BUNDLE_FILE: &str = "ca-bundle.pem";

/// What a TLS variable names in a launched process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrustVariable {
    /// The tool adds these roots to its own, so it names the bundle alone.
    AddsToOwnRoots,
    /// The tool replaces its own roots, so it names the system's roots plus the bundle.
    ReplacesOwnRoots,
    /// Never set, because staging writes files, not a directory; reserved so no layer points a
    /// tool at roots of its own.
    Reserved,
}

/// Every variable that tells a launched process which roots to trust, and what it names.
const TRUST_VARIABLES: &[(&str, TrustVariable)] = &[
    ("NODE_EXTRA_CA_CERTS", TrustVariable::AddsToOwnRoots),
    ("SSL_CERT_FILE", TrustVariable::ReplacesOwnRoots),
    ("REQUESTS_CA_BUNDLE", TrustVariable::ReplacesOwnRoots),
    ("CURL_CA_BUNDLE", TrustVariable::ReplacesOwnRoots),
    ("GIT_SSL_CAINFO", TrustVariable::ReplacesOwnRoots),
    ("CARGO_HTTP_CAINFO", TrustVariable::ReplacesOwnRoots),
    ("CODEX_CA_CERTIFICATE", TrustVariable::ReplacesOwnRoots),
    ("SSL_CERT_DIR", TrustVariable::Reserved),
];

/// The names of every variable that tells a launched process which roots to trust. Only
/// [`CaBundle::stage`] sets them; `env.pass`, provider env, secrets and cache bindings may not.
pub fn tls_trust_variables() -> impl Iterator<Item = &'static str> {
    TRUST_VARIABLES.iter().map(|(name, _)| *name)
}

/// Whether `name` is one of [`tls_trust_variables`], ignoring case.
#[must_use]
pub fn is_tls_trust_variable(name: &str) -> bool {
    tls_trust_variables().any(|var| var.eq_ignore_ascii_case(name))
}

/// The roots every TLS client Yunta starts or builds trusts: the system's plus the certificates
/// `network.ca_bundle` names. The default is the system's roots alone.
/// Not a file path: the bundle is read and checked once, and travels as its content.
#[derive(Debug, Clone, Default)]
pub struct CaBundle {
    extra: Option<Arc<ExtraRoots>>,
}

/// The certificates of a bundle, as read and as parsed.
#[derive(Debug)]
struct ExtraRoots {
    /// The bundle's bytes ending in a newline: what a launched process reads.
    pem: Vec<u8>,
    /// Each certificate of `pem`: what an HTTP client adds to its verifier.
    certs: Vec<CertificateDer<'static>>,
}

/// The places a bundle may not be read from.
#[derive(Debug, Clone, Copy)]
pub struct CaBundleSite<'a> {
    /// The home a leading `~/` expands to.
    pub home: &'a Path,
    /// Yunta's data directory: a confined process never reads from it.
    pub data_dir: &'a Path,
    /// The repository and the active tree: a session can write there, so roots from there would be
    /// roots a session chose.
    pub repository: &'a [&'a Path],
    /// `permissions.read.deny`: what a person hid from every launched process.
    pub read_deny: &'a [String],
}

/// Why a bundle cannot be loaded or staged. What it may say depends on who reads it, so it has
/// no `Display`: [`CaBundleError::message`] renders it for its reader.
#[derive(Debug)]
pub enum CaBundleError {
    /// The path or the content cannot be a CA bundle. The text names nothing of the host.
    Invalid(String),
    /// The path names a place a launched process must not be handed roots from.
    Forbidden(String),
    /// The file the path names cannot be reached on this machine.
    Unreadable {
        /// The path as `network.ca_bundle` writes it.
        path: String,
        /// The step that failed.
        step: ReadStep,
        /// What the operating system answered.
        error: std::io::Error,
    },
    /// The session directory refused the staged files.
    Staging(std::io::Error),
}

/// The step of reading a bundle's file that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStep {
    /// The path does not resolve to a file.
    Resolve,
    /// The resolved file cannot be read as a regular file.
    Read,
}

impl CaBundleError {
    /// What the error says to its reader. A remote reader learns no host path and no OS error.
    #[must_use]
    pub fn message(&self, remote: bool) -> String {
        match self {
            Self::Invalid(message) | Self::Forbidden(message) => message.clone(),
            Self::Unreadable { path, step, error } => {
                let what = match step {
                    ReadStep::Resolve => "cannot be resolved",
                    ReadStep::Read => "cannot be read as a regular file",
                };
                if remote {
                    format!("`network.ca_bundle` {what}")
                } else {
                    format!("`network.ca_bundle` `{path}` {what}: {error}")
                }
            }
            Self::Staging(error) => {
                if remote {
                    "cannot stage the CA bundle".to_string()
                } else {
                    format!("cannot stage the CA bundle: {error}")
                }
            }
        }
    }
}

impl CaBundle {
    /// The bundle `path` names, or the system's roots alone when `path` is absent or blank.
    ///
    /// Refuses a path that is not absolute or `~/`, or holds `..`, a glob or a control character;
    /// one inside the repository or the active tree; one `permissions.read.deny` hides, or that
    /// names a credential location, the home, the data directory or an ancestor of them; a file
    /// that is not a regular file of at most `MAX_CA_BUNDLE_BYTES`; and content that is not PEM
    /// certificates a TLS client accepts as roots.
    pub fn load(path: Option<&str>, site: &CaBundleSite<'_>) -> Result<Self, CaBundleError> {
        let Some(raw) = path.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Ok(Self::default());
        };
        let unreadable = |step: ReadStep| {
            move |error: std::io::Error| CaBundleError::Unreadable {
                path: raw.to_string(),
                step,
                error,
            }
        };
        if !yunta_domain::config::is_valid_ca_bundle_path_lexical(raw) {
            return Err(CaBundleError::Invalid(
                "`network.ca_bundle` must be an absolute or `~/` path without `..`, globs, or control characters".to_string(),
            ));
        }
        let hidden = || {
            CaBundleError::Forbidden(
                "`network.ca_bundle` points to a protected, credential, or read-denied host location"
                    .to_string(),
            )
        };
        let expanded = expand_home_path(raw, site.home);
        if matches_read_deny(&expanded, site.read_deny, site.home) {
            return Err(hidden());
        }
        let canon = std::fs::canonicalize(&expanded).map_err(unreadable(ReadStep::Resolve))?;
        if site
            .repository
            .iter()
            .any(|root| canon.starts_with(canonicalize_best_effort(root)))
        {
            return Err(CaBundleError::Forbidden(
                "`network.ca_bundle` cannot reside inside the repository or active worktree"
                    .to_string(),
            ));
        }
        if !is_safe_readable_override(&canon, site.home, site.data_dir)
            || matches_read_deny(&canon, site.read_deny, site.home)
        {
            return Err(hidden());
        }
        let bytes = read_bounded_regular_file(&canon).map_err(unreadable(ReadStep::Read))?;
        Self::from_pem(&bytes)
    }

    /// A bundle of the certificates in `pem`.
    ///
    /// Refuses content larger than `MAX_CA_BUNDLE_BYTES`, with no certificate, or with one a TLS
    /// client would not accept as a root.
    pub fn from_pem(pem: &[u8]) -> Result<Self, CaBundleError> {
        if u64::try_from(pem.len()).unwrap_or(u64::MAX) > MAX_CA_BUNDLE_BYTES {
            return Err(CaBundleError::Invalid(format!(
                "`network.ca_bundle` exceeds maximum size of {MAX_CA_BUNDLE_BYTES} bytes"
            )));
        }
        let certs = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| {
                CaBundleError::Invalid(format!(
                    "`network.ca_bundle` holds a malformed PEM certificate: {err}"
                ))
            })?;
        if certs.is_empty() {
            return Err(CaBundleError::Invalid(
                "`network.ca_bundle` must contain at least one PEM certificate (`-----BEGIN CERTIFICATE-----`)".to_string(),
            ));
        }
        let mut roots = rustls::RootCertStore::empty();
        for cert in &certs {
            roots.add(cert.clone()).map_err(|err| {
                CaBundleError::Invalid(format!(
                    "`network.ca_bundle` holds a certificate a TLS client cannot trust as a root: {err}"
                ))
            })?;
        }
        let mut pem = pem.to_vec();
        if !pem.ends_with(b"\n") {
            pem.push(b'\n');
        }
        Ok(Self {
            extra: Some(Arc::new(ExtraRoots { pem, certs })),
        })
    }

    /// Whether `network.ca_bundle` adds roots to the system's.
    #[must_use]
    pub fn has_extra_roots(&self) -> bool {
        self.extra.is_some()
    }

    /// The roots the bundle adds to the system's, for an HTTP client builder; empty for the
    /// system's roots alone.
    #[must_use]
    pub fn extra_roots(&self) -> &[CertificateDer<'static>] {
        self.extra
            .as_ref()
            .map_or(&[], |extra| extra.certs.as_slice())
    }

    /// Stages the bundle for the process `confinement` launches: writes the bundle alone and the
    /// system's roots plus the bundle read-only (`0444`) into `session_dir`, protects both files,
    /// and points every TLS variable at the file it names. Changes nothing for the system's roots
    /// alone, so the process keeps its own.
    pub async fn stage(
        &self,
        session_dir: &Path,
        confinement: &mut Confinement,
    ) -> Result<(), CaBundleError> {
        let Some(extra) = self.extra.clone() else {
            return Ok(());
        };
        let dir = session_dir.to_path_buf();
        let (bundle_file, system_and_bundle_file) =
            tokio::task::spawn_blocking(move || write_staged_files(&dir, &extra.pem))
                .await
                .map_err(std::io::Error::other)
                .and_then(std::convert::identity)
                .map_err(CaBundleError::Staging)?;
        for (name, names) in TRUST_VARIABLES {
            let file = match names {
                TrustVariable::AddsToOwnRoots => &bundle_file,
                TrustVariable::ReplacesOwnRoots => &system_and_bundle_file,
                TrustVariable::Reserved => continue,
            };
            confinement
                .env
                .insert((*name).to_string(), file.to_string_lossy().into_owned());
        }
        confinement.protected.push(bundle_file);
        confinement.protected.push(system_and_bundle_file);
        Ok(())
    }
}

fn read_bounded_regular_file(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;

    let file = open_nofollow_regular_file(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_CA_BUNDLE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn write_staged_files(session_dir: &Path, bundle: &[u8]) -> std::io::Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(session_dir)?;
    let mut system_and_bundle = SYSTEM_ROOTS_FILES
        .iter()
        .find_map(|path| std::fs::read(path).ok().filter(|bytes| !bytes.is_empty()))
        .unwrap_or_default();
    if !system_and_bundle.is_empty() && !system_and_bundle.ends_with(b"\n") {
        system_and_bundle.push(b'\n');
    }
    system_and_bundle.extend_from_slice(bundle);
    let bundle_file = session_dir.join(BUNDLE_FILE);
    let system_and_bundle_file = session_dir.join(SYSTEM_AND_BUNDLE_FILE);
    write_read_only(session_dir, &bundle_file, bundle)?;
    write_read_only(session_dir, &system_and_bundle_file, &system_and_bundle)?;
    Ok((bundle_file, system_and_bundle_file))
}

/// Writes `bytes` to a temporary file in `dir`, makes it read-only, and renames it over `dest`,
/// so a reader never sees a partial file.
fn write_read_only(dir: &Path, dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o444))?;
    }
    tmp.persist(dest).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::confinement::{Network, ResourceLimits};

    fn root_pem(name: &str) -> String {
        let mut params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().pem()
    }

    fn confinement(tree: &Path) -> Confinement {
        Confinement {
            tree: tree.to_path_buf(),
            writable: Vec::new(),
            replaceable: Vec::new(),
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            marker_dir: None,
        }
    }

    struct Machine {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        data_dir: PathBuf,
        project: PathBuf,
        tree: PathBuf,
        certs: PathBuf,
    }

    impl Machine {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let at = |name: &str| {
                let dir = tmp.path().join(name);
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
            Self {
                home: at("home"),
                data_dir: at("data"),
                project: at("project"),
                tree: at("tree"),
                certs: at("certs"),
                _tmp: tmp,
            }
        }

        fn load(&self, path: &Path, read_deny: &[String]) -> Result<CaBundle, CaBundleError> {
            CaBundle::load(
                Some(&path.to_string_lossy()),
                &CaBundleSite {
                    home: &self.home,
                    data_dir: &self.data_dir,
                    repository: &[&self.project, &self.tree],
                    read_deny,
                },
            )
        }
    }

    #[test]
    fn load_reads_real_roots_and_refuses_repository_read_deny_and_non_pem() {
        let m = Machine::new();
        let good = m.certs.join("corp-ca.pem");
        std::fs::write(&good, root_pem("corp-root")).unwrap();
        let bundle = m.load(&good, &[]).unwrap();
        assert!(bundle.has_extra_roots());
        assert_eq!(bundle.extra_roots().len(), 1);

        let unset = CaBundle::load(
            None,
            &CaBundleSite {
                home: &m.home,
                data_dir: &m.data_dir,
                repository: &[],
                read_deny: &[],
            },
        )
        .unwrap();
        assert!(
            !unset.has_extra_roots(),
            "no path is the system's roots alone"
        );

        for inside in [m.tree.join("evil-ca.pem"), m.project.join("evil-ca.pem")] {
            std::fs::write(&inside, root_pem("evil")).unwrap();
            assert!(matches!(
                m.load(&inside, &[]),
                Err(CaBundleError::Forbidden(_))
            ));
        }

        let deny = vec![m.certs.join("*.pem").to_string_lossy().into_owned()];
        assert!(matches!(
            m.load(&good, &deny),
            Err(CaBundleError::Forbidden(_))
        ));

        let not_pem = m.certs.join("not-a-cert.pem");
        std::fs::write(&not_pem, "plain text without pem header\n").unwrap();
        let err = m.load(&not_pem, &[]).unwrap_err();
        assert!(matches!(err, CaBundleError::Invalid(_)));
        let message = err.message(false);
        assert!(message.contains("BEGIN CERTIFICATE"), "got: {message}");

        let not_a_root = m.certs.join("fake.pem");
        std::fs::write(
            &not_a_root,
            "-----BEGIN CERTIFICATE-----\nFAKE\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        assert!(matches!(
            m.load(&not_a_root, &[]),
            Err(CaBundleError::Invalid(_))
        ));

        assert!(matches!(
            m.load(Path::new("relative/ca.pem"), &[]),
            Err(CaBundleError::Invalid(_))
        ));
    }

    #[test]
    fn a_remote_caller_never_learns_the_path_or_the_os_error() {
        let m = Machine::new();
        let missing = m.certs.join("missing.pem");
        let err = m.load(&missing, &[]).unwrap_err();
        let told = err.message(true);
        assert!(!told.contains("missing.pem"), "got: {told}");
        let local = err.message(false);
        assert!(
            local.contains("missing.pem") && local.contains("os error"),
            "a local reader learns the path and the OS error: {local}"
        );
    }

    #[tokio::test]
    async fn stage_writes_every_root_read_only_and_points_seven_variables_at_them() {
        let m = Machine::new();
        let session = m.tree.join("session");
        let net_ca = m.certs.join("net-ca.pem");
        // One bundle holds many roots: the network's and the gateway's.
        std::fs::write(
            &net_ca,
            format!("{}{}", root_pem("net-root"), root_pem("gateway-root")),
        )
        .unwrap();
        let bundle = m.load(&net_ca, &[]).unwrap();
        assert_eq!(bundle.extra_roots().len(), 2);

        let mut conf = confinement(&m.tree);
        bundle.stage(&session, &mut conf).await.unwrap();

        let bundle_file = session.join(BUNDLE_FILE);
        let system_and_bundle_file = session.join(SYSTEM_AND_BUNDLE_FILE);
        let staged = std::fs::read(&bundle_file).unwrap();
        assert_eq!(
            CertificateDer::pem_slice_iter(&staged).count(),
            2,
            "the staged bundle holds both roots"
        );
        let combined = std::fs::read_to_string(&system_and_bundle_file).unwrap();
        assert!(combined.ends_with(&std::fs::read_to_string(&net_ca).unwrap()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for file in [&bundle_file, &system_and_bundle_file] {
                assert_eq!(
                    std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                    0o444
                );
            }
        }
        assert!(
            conf.readable.is_empty(),
            "the host path never enters readable"
        );
        assert!(conf.protected.contains(&bundle_file));
        assert!(conf.protected.contains(&system_and_bundle_file));
        assert_eq!(
            conf.env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
            Some(bundle_file.to_string_lossy().as_ref())
        );
        for var in [
            "SSL_CERT_FILE",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "GIT_SSL_CAINFO",
            "CARGO_HTTP_CAINFO",
            "CODEX_CA_CERTIFICATE",
        ] {
            assert_eq!(
                conf.env.get(var).map(String::as_str),
                Some(system_and_bundle_file.to_string_lossy().as_ref()),
                "{var}"
            );
        }
        assert!(!conf.env.contains_key("SSL_CERT_DIR"));

        let mut untouched = confinement(&m.tree);
        CaBundle::default()
            .stage(&m.tree.join("other"), &mut untouched)
            .await
            .unwrap();
        assert_eq!(untouched, confinement(&m.tree));
        assert!(!m.tree.join("other").exists());
    }

    #[test]
    fn every_trust_variable_is_refused_from_provider_env_at_configuration() {
        for var in tls_trust_variables() {
            assert!(
                !yunta_domain::config::is_safe_provider_env_var(var),
                "{var} must be refused in `providers.<id>.env`"
            );
            assert!(crate::env::is_confinement_owned_env_var(var));
        }
    }
}
