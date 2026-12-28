//! One trust store: the roots every TLS client Yunta starts or builds trusts.
//!
//! A [`CaBundle`] is the system's roots plus the certificates of the PEM file
//! `network.ca_bundle` names. [`CaBundle::load`] reads that file once, refusing a path a session
//! can write or must not read, and content that is not PEM certificates. The same value then
//! reaches both kinds of client:
//!
//! - A launched process: [`CaBundle::stage`] writes the bundle alone and the system's roots plus
//!   the bundle as two read-only files in its session directory, protects them, and points the
//!   process's TLS variables at them. The host path never enters the confinement, and neither does
//!   the file's text: the bundle is staged as its certificates alone, written again from the
//!   parsed ones, because the file may also hold a private key or notes, and every process of
//!   every session reads the staged files.
//! - An HTTP client the daemon builds: [`CaBundle::extra_roots`] hands the bundle's certificates to
//!   the client builder, whose platform verifier supplies the system's roots.
//! - A handshake the daemon makes to judge an endpoint as a session would: [`CaBundle::root_store`]
//!   holds the system's roots file staging reads plus the bundle, and nothing the platform adds.
//!
//! The system's roots file is looked up once, by [`CaBundle::load`], under the machine's
//! [`HostPaths::system_root`]: staging, the root store and `daemon.status` read that one answer,
//! so a test's machine and the real one are told apart in one place.
//!
//! The variables a launched process reads its roots from are a closed set owned here, so no other
//! layer may set them. Not one CA setting per client: one bundle holds every root, so a person
//! configures it in one place and every client agrees.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls_pki_types::pem::PemObject as _;
use rustls_pki_types::CertificateDer;
use yunta_domain::launch::{ReadStep, TrustStoreIssue};

use crate::confinement::{
    canonicalize_best_effort, is_safe_readable_override, matches_read_deny,
    open_nofollow_regular_file, Confinement,
};
use crate::host_paths::HostPaths;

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
/// `network.ca_bundle` names. The default adds no roots and knows no system roots file: a launch
/// takes [`CaBundle::load`]'s, which finds that file on the machine it launches on.
/// Not a file path: the bundle is read and checked once, and travels as its content.
#[derive(Debug, Clone, Default)]
pub struct CaBundle {
    /// The system's roots file on the machine the bundle was loaded for; `None` on a machine with
    /// none.
    system_roots: Option<PathBuf>,
    extra: Option<Arc<ExtraRoots>>,
}

/// The certificates of a bundle, as parsed and as staged.
#[derive(Debug)]
struct ExtraRoots {
    /// Each certificate of `certs` as one PEM block: what a launched process reads.
    pem: Vec<u8>,
    /// Each certificate of `pem`: what an HTTP client adds to its verifier.
    certs: Vec<CertificateDer<'static>>,
}

/// The places a bundle may not be read from.
#[derive(Debug, Clone, Copy)]
pub struct CaBundleSite<'a> {
    /// The account whose home a leading `~/` expands to.
    pub host_paths: &'a HostPaths,
    /// Yunta's data directory: a confined process never reads from it.
    pub data_dir: &'a Path,
    /// The repository and the active tree: a session can write there, so roots from there would be
    /// roots a session chose.
    pub repository: &'a [&'a Path],
    /// `permissions.read.deny`: what a person hid from every launched process.
    pub read_deny: &'a [String],
}

impl CaBundle {
    /// The bundle `path` names, or the system's roots alone when `path` is absent or blank.
    ///
    /// Refuses a path that is not absolute or `~/`, or holds `..`, a glob or a control character;
    /// one inside the repository or the active tree; one `permissions.read.deny` hides, or that
    /// names a credential location, the home, the data directory or an ancestor of them; a file
    /// that is not a regular file of at most `MAX_CA_BUNDLE_BYTES`; and content that is not PEM
    /// certificates a TLS client accepts as roots.
    pub fn load(path: Option<&str>, site: &CaBundleSite<'_>) -> Result<Self, TrustStoreIssue> {
        let system_roots = system_roots_file(&site.host_paths.system_root);
        let Some(raw) = path.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Ok(Self {
                system_roots,
                extra: None,
            });
        };
        let unreadable = |step: ReadStep| {
            move |error: std::io::Error| TrustStoreIssue::Unreadable {
                path: raw.to_string(),
                step,
                error: error.to_string(),
            }
        };
        if !yunta_domain::config::is_valid_ca_bundle_path_lexical(raw) {
            return Err(TrustStoreIssue::Invalid {
                detail: "`network.ca_bundle` must be an absolute or `~/` path without `..`, globs, or control characters".to_string(),
            });
        }
        let hidden = || {
            TrustStoreIssue::Forbidden {
                detail: "`network.ca_bundle` points to a protected, credential, or read-denied host location"
                    .to_string(),
            }
        };
        let expanded = site.host_paths.expand_tilde(raw);
        if matches_read_deny(&expanded, site.read_deny, site.host_paths) {
            return Err(hidden());
        }
        let canon = std::fs::canonicalize(&expanded).map_err(unreadable(ReadStep::Resolve))?;
        if site
            .repository
            .iter()
            .any(|root| canon.starts_with(canonicalize_best_effort(root)))
        {
            return Err(TrustStoreIssue::Forbidden {
                detail:
                    "`network.ca_bundle` cannot reside inside the repository or active worktree"
                        .to_string(),
            });
        }
        if !is_safe_readable_override(&canon, &site.host_paths.home, site.data_dir)
            || matches_read_deny(&canon, site.read_deny, site.host_paths)
        {
            return Err(hidden());
        }
        let bytes = read_bounded_regular_file(&canon).map_err(unreadable(ReadStep::Read))?;
        Ok(Self {
            system_roots,
            ..Self::from_pem(&bytes)?
        })
    }

    /// A bundle of the certificates in `pem`, on a machine with no system roots file. It keeps
    /// the certificates and nothing else of `pem`: staging writes each one again as a PEM block,
    /// so a block of another kind, such as a private key, and any text between blocks never reach
    /// a launched process.
    ///
    /// Refuses content larger than `MAX_CA_BUNDLE_BYTES`, with no certificate, or with one a TLS
    /// client would not accept as a root.
    pub fn from_pem(pem: &[u8]) -> Result<Self, TrustStoreIssue> {
        if u64::try_from(pem.len()).unwrap_or(u64::MAX) > MAX_CA_BUNDLE_BYTES {
            return Err(TrustStoreIssue::Invalid {
                detail: format!(
                    "`network.ca_bundle` exceeds maximum size of {MAX_CA_BUNDLE_BYTES} bytes"
                ),
            });
        }
        let certs = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| TrustStoreIssue::Invalid {
                detail: format!("`network.ca_bundle` holds a malformed PEM certificate: {err}"),
            })?;
        if certs.is_empty() {
            return Err(TrustStoreIssue::Invalid {
                detail: "`network.ca_bundle` must contain at least one PEM certificate (`-----BEGIN CERTIFICATE-----`)".to_string(),
            });
        }
        let mut roots = rustls::RootCertStore::empty();
        for cert in &certs {
            roots.add(cert.clone()).map_err(|err| {
                TrustStoreIssue::Invalid {
                    detail: format!(
                    "`network.ca_bundle` holds a certificate a TLS client cannot trust as a root: {err}"
                    ),
                }
            })?;
        }
        let pem = certs.iter().flat_map(certificate_pem).collect();
        Ok(Self {
            system_roots: None,
            extra: Some(Arc::new(ExtraRoots { pem, certs })),
        })
    }

    /// Whether `network.ca_bundle` adds roots to the system's.
    #[must_use]
    pub fn has_extra_roots(&self) -> bool {
        self.extra.is_some()
    }

    /// Whether the bundle adds roots on a machine with no system roots file, so the staged file a
    /// tool that replaces its own roots reads holds the bundle alone.
    #[must_use]
    pub fn bundle_without_system_roots(&self) -> bool {
        self.extra.is_some() && self.system_roots.is_none()
    }

    /// The roots the bundle adds to the system's, for an HTTP client builder; empty for the
    /// system's roots alone.
    #[must_use]
    pub fn extra_roots(&self) -> &[CertificateDer<'static>] {
        self.extra
            .as_ref()
            .map_or(&[], |extra| extra.certs.as_slice())
    }

    /// The roots a launched process is given, as a TLS client verifier holds them: the system's
    /// roots file staging reads, plus the bundle's certificates. A certificate of the system's
    /// file that a verifier cannot use is skipped, as a launched process skips it.
    /// Not the platform verifier: a handshake checked against this store trusts exactly what a
    /// session trusts.
    #[must_use]
    pub fn root_store(&self) -> rustls::RootCertStore {
        let mut roots = rustls::RootCertStore::empty();
        let system = self.system_roots_pem();
        roots.add_parsable_certificates(
            CertificateDer::pem_slice_iter(&system).filter_map(Result::ok),
        );
        roots.add_parsable_certificates(self.extra_roots().iter().cloned());
        roots
    }

    /// Stages the bundle for the process `confinement` launches: writes the bundle alone and the
    /// system's roots plus the bundle read-only (`0444`) into `session_dir`, protects both files,
    /// and points every TLS variable at the file it names. Changes nothing for the system's roots
    /// alone, so the process keeps its own.
    pub async fn stage(
        &self,
        session_dir: &Path,
        confinement: &mut Confinement,
    ) -> Result<(), TrustStoreIssue> {
        let Some(extra) = self.extra.clone() else {
            return Ok(());
        };
        let dir = session_dir.to_path_buf();
        let system = self.clone();
        let (bundle_file, system_and_bundle_file) = tokio::task::spawn_blocking(move || {
            write_staged_files(&dir, &system.system_roots_pem(), &extra.pem)
        })
        .await
        .map_err(std::io::Error::other)
        .and_then(std::convert::identity)
        .map_err(|error| TrustStoreIssue::Staging {
            error: error.to_string(),
        })?;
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

    /// The content of the system's roots file [`CaBundle::load`] found, or nothing on a machine
    /// with none.
    fn system_roots_pem(&self) -> Vec<u8> {
        self.system_roots
            .as_deref()
            .and_then(|path| std::fs::read(path).ok())
            .unwrap_or_default()
    }
}

/// Base64 characters on each line of a PEM block, as RFC 7468 writes them.
const PEM_LINE_CHARS: usize = 64;

/// `cert` as one PEM `CERTIFICATE` block: standard base64 in lines of `PEM_LINE_CHARS`, each
/// ending in `\n`.
fn certificate_pem(cert: &CertificateDer<'_>) -> Vec<u8> {
    use base64::Engine as _;

    let body = base64::engine::general_purpose::STANDARD.encode(cert.as_ref());
    let mut pem = b"-----BEGIN CERTIFICATE-----\n".to_vec();
    for line in body.as_bytes().chunks(PEM_LINE_CHARS) {
        pem.extend_from_slice(line);
        pem.push(b'\n');
    }
    pem.extend_from_slice(b"-----END CERTIFICATE-----\n");
    pem
}

fn read_bounded_regular_file(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;

    let file = open_nofollow_regular_file(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_CA_BUNDLE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The system roots file staging puts before a bundle: the first of `SYSTEM_ROOTS_FILES` present
/// and not empty under `system_root`. `None` on a machine with none, where the staged file a tool
/// that replaces its own roots reads holds the bundle alone.
fn system_roots_file(system_root: &Path) -> Option<PathBuf> {
    SYSTEM_ROOTS_FILES
        .iter()
        .map(|file| system_root.join(file.trim_start_matches('/')))
        .find(|path| std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0))
}

fn write_staged_files(
    session_dir: &Path,
    system: &[u8],
    bundle: &[u8],
) -> std::io::Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(session_dir)?;
    let mut system_and_bundle = system.to_vec();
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

    /// The certificates a staged file holds, in order.
    fn certificates_in(file: &Path) -> Vec<CertificateDer<'static>> {
        CertificateDer::pem_slice_iter(&std::fs::read(file).unwrap())
            .collect::<Result<_, _>>()
            .unwrap()
    }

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
            system: Vec::new(),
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
            tools_home: None,
            marker_dir: None,
        }
    }

    struct Machine {
        _tmp: tempfile::TempDir,
        host_paths: HostPaths,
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
                host_paths: HostPaths {
                    home: at("home"),
                    path_var: String::new(),
                    system_root: at("system-root"),
                    administrator_uid: 0,
                },
                data_dir: at("data"),
                project: at("project"),
                tree: at("tree"),
                certs: at("certs"),
                _tmp: tmp,
            }
        }

        fn load(&self, path: &Path, read_deny: &[String]) -> Result<CaBundle, TrustStoreIssue> {
            CaBundle::load(
                Some(&path.to_string_lossy()),
                &CaBundleSite {
                    host_paths: &self.host_paths,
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
                host_paths: &m.host_paths,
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
                Err(TrustStoreIssue::Forbidden { .. })
            ));
        }

        let deny = vec![m.certs.join("*.pem").to_string_lossy().into_owned()];
        assert!(matches!(
            m.load(&good, &deny),
            Err(TrustStoreIssue::Forbidden { .. })
        ));

        let not_pem = m.certs.join("not-a-cert.pem");
        std::fs::write(&not_pem, "plain text without pem header\n").unwrap();
        let err = m.load(&not_pem, &[]).unwrap_err();
        assert!(matches!(err, TrustStoreIssue::Invalid { .. }));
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
            Err(TrustStoreIssue::Invalid { .. })
        ));

        assert!(matches!(
            m.load(Path::new("relative/ca.pem"), &[]),
            Err(TrustStoreIssue::Invalid { .. })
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
        assert_eq!(
            certificates_in(&bundle_file),
            bundle.extra_roots(),
            "the staged bundle holds both roots"
        );
        assert_eq!(
            certificates_in(&system_and_bundle_file),
            bundle.extra_roots()
        );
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

    /// Staging puts the roots file found under the machine's system root before the bundle; on
    /// a machine with none the staged file holds the bundle alone, and the bundle says so.
    #[tokio::test]
    async fn staging_reads_the_system_roots_under_the_machines_system_root() {
        let m = Machine::new();
        let bundle_pem = root_pem("corp-root");
        let net_ca = m.certs.join("net-ca.pem");
        std::fs::write(&net_ca, &bundle_pem).unwrap();

        let bare = m.load(&net_ca, &[]).unwrap();
        assert!(bare.bundle_without_system_roots());
        let alone = m.tree.join("alone");
        bare.stage(&alone, &mut confinement(&m.tree)).await.unwrap();
        assert_eq!(
            certificates_in(&alone.join(SYSTEM_AND_BUNDLE_FILE)),
            bare.extra_roots()
        );

        let system_pem = root_pem("system-root");
        let roots_file = m.host_paths.system_root.join("etc/ssl/cert.pem");
        std::fs::create_dir_all(roots_file.parent().unwrap()).unwrap();
        std::fs::write(&roots_file, &system_pem).unwrap();
        let with_system = m.load(&net_ca, &[]).unwrap();
        assert!(!with_system.bundle_without_system_roots());
        let session = m.tree.join("with-system");
        with_system
            .stage(&session, &mut confinement(&m.tree))
            .await
            .unwrap();
        let combined = std::fs::read_to_string(session.join(SYSTEM_AND_BUNDLE_FILE)).unwrap();
        assert!(combined.starts_with(&system_pem), "{combined}");
        assert_eq!(
            certificates_in(&session.join(SYSTEM_AND_BUNDLE_FILE)).last(),
            with_system.extra_roots().last()
        );
        assert_eq!(with_system.root_store().len(), 2);
    }

    /// What is staged is the bundle's certificates, in order, each one `CERTIFICATE` block of
    /// 64-column base64 with `\n` line ends: a private key block the file also holds, a comment,
    /// and the text between blocks reach neither file a launched process reads.
    #[tokio::test]
    async fn staging_writes_the_certificates_and_nothing_else_the_file_holds() {
        let m = Machine::new();
        let first = root_pem("first-root");
        let second = root_pem("second-root");
        let key = rcgen::KeyPair::generate().unwrap().serialize_pem();
        let key_line = key.lines().nth(1).unwrap().to_string();
        let canonical = |pem: &str| pem.replace("\r\n", "\n");
        let net_ca = m.certs.join("net-ca.pem");
        std::fs::write(
            &net_ca,
            format!(
                "# issued by the platform team\n{}{key}between the blocks\n{second}",
                canonical(&first).replace('\n', "\r\n")
            ),
        )
        .unwrap();
        let bundle = m.load(&net_ca, &[]).unwrap();
        let session = m.tree.join("session");
        bundle
            .stage(&session, &mut confinement(&m.tree))
            .await
            .unwrap();

        let staged = std::fs::read_to_string(session.join(BUNDLE_FILE)).unwrap();
        assert_eq!(staged, canonical(&format!("{first}{second}")));
        let combined = std::fs::read_to_string(session.join(SYSTEM_AND_BUNDLE_FILE)).unwrap();
        for file in [&staged, &combined] {
            for left_out in [
                "PRIVATE KEY",
                &key_line,
                "platform team",
                "between the blocks",
            ] {
                assert!(!file.contains(left_out), "`{left_out}` is staged: {file}");
            }
        }
        assert!(combined.ends_with(&staged), "{combined}");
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
