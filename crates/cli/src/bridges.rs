//! The bridges installed on this computer.
//!
//! A bridge is a program named `yunta-bridge-<name>`, whoever wrote it. The CLI accepts any name.
//! `yunta bridge install` leaves one in the person's data folder, from the release of this
//! version or from a file, and `yunta bridge <name>` runs the one with that name. None comes with
//! Yunta. The rejected alternative, bridges inside `yunta`, had everybody carry the ones they never
//! use, and left whoever writes another one with fewer means than ours.
//!
//! Settings entrusts credentials to a program. It authenticates the archive independently of the
//! mirror or checks both pins of a private package before running the support check.

mod trust;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use clap::CommandFactory as _;
use flate2::read::GzDecoder;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;
use url::Url;
use yunta_client::http::{http_client_builder, ClientCaBundle};
use yunta_domain::id::BridgeName;
use yunta_domain::network_address::is_canonical_loopback_host;

use crate::cli::Cli;

/// What the program of every bridge is called before the bridge's own name.
const PROGRAM: &str = "yunta-bridge-";

/// A cold start can take seconds, but the support check needs no network or credentials.
const SUPPORT_TIMEOUT: Duration = Duration::from_secs(5);

fn program_of(name: &BridgeName) -> String {
    format!("{PROGRAM}{name}")
}

fn bridge_of(program: &OsStr) -> Option<BridgeName> {
    let name = program.to_str()?.strip_prefix(PROGRAM)?;
    BridgeName::parse(name).ok()
}

/// The programs of bridges in the data folder of a person.
pub struct Installed {
    folder: PathBuf,
}

impl Installed {
    #[must_use]
    pub fn in_data(data: &Path) -> Self {
        Self {
            folder: data.join("bridges"),
        }
    }

    /// The bridges that are installed, in order.
    #[must_use]
    pub fn names(&self) -> Vec<BridgeName> {
        let files = std::fs::read_dir(&self.folder).into_iter().flatten();
        let mut names: Vec<_> = files
            .filter_map(|file| bridge_of(&file.ok()?.file_name()))
            .collect();
        names.sort();
        names
    }

    /// Removes the program of `name` and says whether it was there.
    pub fn remove(&self, name: &BridgeName) -> io::Result<bool> {
        match std::fs::remove_file(self.folder.join(program_of(name))) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Installs `bridge`, one of `release` by its name or a program by its path. Gives its name
    /// and where its program is.
    pub async fn install(
        &self,
        bridge: &str,
        release: &Release,
    ) -> Result<(BridgeName, PathBuf), String> {
        let (name, program) = if bridge.contains('/') {
            program_at(Path::new(bridge))?
        } else {
            let name = BridgeName::parse(bridge).map_err(|why| why.to_string())?;
            let program = release.program(&name, Verification::Checksum).await?;
            (name, program)
        };
        if is_a_command(&name) {
            return Err(format!(
                "`yunta bridge {name}` is a command of Yunta, so no bridge can have that name"
            ));
        }
        let kept = self.keep(&name, program, None).await;
        let place = kept.map_err(|why| {
            format!(
                "cannot install `{name}` in {}: {why}",
                self.folder.display()
            )
        })?;
        Ok((name, place))
    }

    /// Settings records the SHA-256 of the executable it installs for every subsequent launch.
    pub async fn install_managed(
        &self,
        name: &BridgeName,
        release: &Release,
        package: Option<yunta_server::connectors::ApprovedPackage>,
    ) -> Result<[u8; 32], String> {
        let version = package
            .as_ref()
            .map_or(release.version.as_str(), |p| p.version());
        let program = match &package {
            Some(package) => package.program().await?,
            None => release.program(name, Verification::Provenance).await?,
        };
        let digest = Sha256::digest(&program).into();
        self.keep(name, program, Some(version))
            .await
            .map(|_| digest)
            .map_err(|why| why.to_string())
    }

    /// Leaves `program` as the one of `name`. It is a new file, never the old one with other
    /// contents: a bridge at work goes on with its own, and macOS ends a program whose file
    /// changed.
    async fn keep(
        &self,
        name: &BridgeName,
        program: Vec<u8>,
        managed_version: Option<&str>,
    ) -> io::Result<PathBuf> {
        let folder = self.folder.clone();
        let new = tokio::task::spawn_blocking(move || -> io::Result<_> {
            std::fs::create_dir_all(&folder)?;
            let mut new = tempfile::NamedTempFile::new_in(folder)?;
            new.write_all(&program)?;
            new.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o755))?;
            new.as_file().sync_all()?;
            // Linux refuses to execute a file while a writer still holds it open.
            Ok(new.into_temp_path())
        })
        .await??;
        let program = program_of(name);
        if let Some(version) = managed_version {
            let expected = format!("managed {program} {version}\n");
            tokio::time::timeout(SUPPORT_TIMEOUT, self.check_support(&new, &expected)).await??;
        }
        let place = self.folder.join(program);
        new.persist(&place).map_err(|failed| failed.error)?;
        Ok(place)
    }

    async fn check_support(&self, program: &Path, expected: &str) -> io::Result<()> {
        let mut child = tokio::process::Command::new(program)
            .current_dir(&self.folder)
            .env_clear()
            .env("YUNTA_CONNECTOR_MODE", "support")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let unsupported = || io::Error::other("the release does not support managed connectors");
        let mut reply = Vec::new();
        child
            .stdout
            .take()
            .ok_or_else(unsupported)?
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut reply)
            .await?;
        if reply != expected.as_bytes() || !child.wait().await?.success() {
            return Err(unsupported());
        }
        Ok(())
    }

    /// The program of `name`: the installed one, or else the first in `folders`.
    fn program(
        &self,
        name: &BridgeName,
        folders: impl IntoIterator<Item = PathBuf>,
    ) -> Option<PathBuf> {
        let folders = std::iter::once(self.folder.clone()).chain(folders);
        let mut programs = folders.map(|folder| folder.join(program_of(name)));
        programs.find(|program| program.is_file())
    }
}

/// Where the files of every release of Yunta are.
const RELEASES: &str = "https://github.com/eulke/yunta/releases/download";

/// How long a download can go without a byte: enough for a slow network, and short enough for
/// somebody who waits for it.
const LONGEST_SILENCE: Duration = Duration::from_secs(30);

/// Bound bytes from an untrusted mirror while leaving room for archives of unstripped builds.
const MAX_CONNECTOR_ARCHIVE: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Verification {
    Checksum,
    Provenance,
}

/// The rest of the name that the files of a release have for this computer. Those for Linux
/// need no library of the system, so one serves every distribution.
const SYSTEM: &str = if cfg!(target_os = "macos") {
    "apple-darwin"
} else {
    "unknown-linux-musl"
};

/// A release of Yunta, for this computer.
pub struct Release {
    releases: String,
    version: String,
    target: String,
}

impl Release {
    /// The one this program is of, at `releases` when somebody has a copy of the files there.
    #[must_use]
    pub fn of_this_version(releases: Option<String>) -> Self {
        Self {
            releases: releases.unwrap_or_else(|| RELEASES.into()),
            version: env!("CARGO_PKG_VERSION").into(),
            target: format!("{}-{SYSTEM}", std::env::consts::ARCH),
        }
    }

    /// How the name of every file of the release ends.
    fn ending(&self) -> String {
        format!("-{}-{}.tar.gz", self.version, self.target)
    }

    /// The bridges among the files that `checksums` lists, each with the SHA-256 of its own.
    fn bridges(&self, checksums: &str) -> BTreeMap<BridgeName, String> {
        let ending = self.ending();
        let listed = checksums.lines().filter_map(|line| {
            let (digest, file) = line.split_once(char::is_whitespace)?;
            let file = file.trim_start().trim_start_matches('*');
            let bridge = bridge_of(OsStr::new(file.strip_suffix(&ending)?))?;
            Some((bridge, digest.to_ascii_lowercase()))
        });
        listed.collect()
    }

    async fn program(
        &self,
        name: &BridgeName,
        verification: Verification,
    ) -> Result<Vec<u8>, String> {
        let limit = match verification {
            Verification::Checksum => u64::MAX,
            Verification::Provenance => MAX_CONNECTOR_ARCHIVE,
        };
        let releases = self.releases.trim_end_matches('/');
        let address = Url::parse(releases);
        let address = address.map_err(|why| format!("`{releases}` is no address: {why}"))?;
        if address.scheme() == "file" {
            let local = || format!("`{releases}` must name an absolute local release folder");
            if !releases.starts_with("file:///")
                || address.query().is_some()
                || address.fragment().is_some()
            {
                return Err(local());
            }
            let root = address.to_file_path().map_err(|()| local())?;
            let folder = root.join(format!("v{}", self.version));
            return self
                .verified_program(name, verification, Some(&root), |file| {
                    let path = folder.join(file);
                    async move {
                        let read_error = |why| format!("cannot read {}: {why}", path.display());
                        let file = tokio::fs::File::open(&path).await.map_err(read_error)?;
                        let mut body = Vec::new();
                        file.take(limit.saturating_add(1))
                            .read_to_end(&mut body)
                            .await
                            .map_err(read_error)?;
                        if body.len() as u64 > limit {
                            return Err(
                                "the connector archive exceeds the release size limit".into()
                            );
                        }
                        Ok(body)
                    }
                })
                .await;
        }
        let is_here = address.scheme() == "http"
            && address.host_str().is_some_and(is_canonical_loopback_host);
        if !is_here && address.scheme() != "https" {
            return Err(format!(
                "`{releases}` does not use HTTPS, so somebody on the way could change what is installed"
            ));
        }
        let trusted = ClientCaBundle::from_env().await;
        let trusted = trusted.map_err(|why| format!("`YUNTA_CA_CERT`: {why}"))?;
        let http = http_client_builder(&trusted)
            .map(|http| http.https_only(!is_here))
            .and_then(|http| http.read_timeout(LONGEST_SILENCE).build())
            .map_err(|why| format!("cannot start a download: {why}"))?;
        let folder = format!("{releases}/v{}", self.version);
        self.verified_program(name, verification, None, |file| {
            let url = format!("{folder}/{file}");
            let http = &http;
            async move {
                let mut response = http
                    .get(&url)
                    .send()
                    .await
                    .and_then(|answer| answer.error_for_status())
                    .map_err(|why| format!("cannot download {url}: {}", why.without_url()))?;
                let mut body = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|why| format!("cannot download {url}: {}", why.without_url()))?
                {
                    if body.len() as u64 + chunk.len() as u64 > limit {
                        return Err("the connector archive exceeds the release size limit".into());
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(body)
            }
        })
        .await
    }

    async fn verified_program<Download: std::future::Future<Output = Result<Vec<u8>, String>>>(
        &self,
        name: &BridgeName,
        verification: Verification,
        local_mirror: Option<&Path>,
        download: impl Fn(&str) -> Download,
    ) -> Result<Vec<u8>, String> {
        let file = format!("{PROGRAM}{name}{}", self.ending());
        let archive = match verification {
            Verification::Provenance => {
                let archive = download(&file).await?;
                trust::verify(&self.version, &file, &archive, local_mirror).await?;
                archive
            }
            Verification::Checksum => {
                let sums = download("checksums.txt").await?;
                let expected = self.checksum(name, &sums)?;
                let archive = download(&file).await?;
                let found = const_hex::encode(Sha256::digest(&archive));
                if found != expected {
                    return Err(format!(
                        "{file} is not the one of the release: its SHA-256 is {found} and has to be {expected}"
                    ));
                }
                archive
            }
        };
        file_in(&archive, &program_of(name)).map_err(|why| format!("cannot open {file}: {why}"))
    }

    /// A sum from the same mirror detects transmission errors for a personal installation.
    fn checksum(&self, name: &BridgeName, checksums: &[u8]) -> Result<String, String> {
        let mut bridges = self.bridges(&String::from_utf8_lossy(checksums));
        let Some(expected) = bridges.remove(name) else {
            let has: Vec<_> = bridges.keys().map(BridgeName::as_str).collect();
            let has = if has.is_empty() {
                "no bridge".into()
            } else {
                has.join(", ")
            };
            return Err(format!(
                "Yunta {} has no bridge `{name}` for {}. It has {has}. To install a program that is here, give its path, such as `./{PROGRAM}{name}`.",
                self.version, self.target
            ));
        };
        Ok(expected)
    }
}

/// The file `name` of the compressed `archive`, in whichever folder it is. The folder itself can have
/// that name too.
fn file_in(archive: &[u8], name: &str) -> io::Result<Vec<u8>> {
    let mut archive = tar::Archive::new(GzDecoder::new(archive));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let is_file = entry.header().entry_type().is_file();
        if is_file && entry.path()?.file_name() == Some(OsStr::new(name)) {
            let mut file = Vec::new();
            entry.read_to_end(&mut file)?;
            return Ok(file);
        }
    }
    let missing = format!("it has no `{name}`");
    Err(io::Error::new(io::ErrorKind::NotFound, missing))
}

/// The program in the file `path`, and the bridge that its name says it is.
fn program_at(path: &Path) -> Result<(BridgeName, Vec<u8>), String> {
    let name = path.file_name().and_then(bridge_of).ok_or_else(|| {
        format!(
            "the program of a bridge is called `{PROGRAM}<name>`, and {} is not",
            path.display()
        )
    })?;
    let program = std::fs::read(path);
    let program = program.map_err(|why| format!("cannot read {}: {why}", path.display()))?;
    Ok((name, program))
}

/// Whether `yunta bridge <name>` does something else than run a bridge.
fn is_a_command(name: &BridgeName) -> bool {
    let mut yunta = Cli::command();
    yunta.build();
    let bridge = yunta.find_subcommand("bridge");
    bridge.is_some_and(|bridge| bridge.find_subcommand(name.as_str()).is_some())
}

/// Where the program of a bridge can be when it is not installed: beside `yunta`, and in the
/// folders of `PATH`.
fn other_folders() -> Vec<PathBuf> {
    let yunta = std::env::current_exe().ok();
    let beside = yunta.and_then(|yunta| Some(yunta.parent()?.to_path_buf()));
    let in_path = std::env::var_os("PATH").unwrap_or_default();
    let in_path = std::env::split_paths(&in_path);
    beside.into_iter().chain(in_path).collect()
}

/// Runs the bridge that `line` names first, with the rest of it as its options, and with
/// `server` and `token` when somebody gave them to `yunta` itself. It takes the place of this
/// process, so whoever watches over it watches the bridge, and comes back only with the reason
/// why nothing runs.
///
/// The credential that a person stored with `yunta login` is not among what a bridge gets: it
/// is theirs, and the program can be of anybody.
pub fn run(
    installed: &Installed,
    line: &[OsString],
    server: Option<&str>,
    token: Option<&str>,
) -> Result<Infallible, String> {
    let (name, options) = line.split_first().ok_or("name the bridge to run")?;
    let name = name.to_string_lossy();
    let name = BridgeName::parse(&name).map_err(|why| why.to_string())?;
    let Some(program) = installed.program(&name, other_folders()) else {
        return Err(format!(
            "`{name}` is not installed here. Install it with `yunta bridge install {name}`."
        ));
    };
    let mut bridge = Command::new(&program);
    bridge.args(options);
    let given = [("YUNTA_SERVER", server), ("YUNTA_TOKEN", token)];
    for (variable, value) in given {
        if let Some(value) = value {
            bridge.env(variable, value);
        }
    }
    let why = bridge.exec();
    Err(format!("cannot run {}: {why}", program.display()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn name(name: &str) -> BridgeName {
        BridgeName::parse(name).unwrap()
    }

    /// Files of other programs, of other computers and of other versions are in the same list.
    #[test]
    fn a_release_offers_its_bridges_for_this_computer() {
        let release = Release {
            releases: String::new(),
            version: "1.2.0".into(),
            target: "aarch64-apple-darwin".into(),
        };
        let checksums = "\
            aa11  yunta-1.2.0-aarch64-apple-darwin.tar.gz\n\
            bb22  yunta-bridge-chat-1.2.0-aarch64-apple-darwin.tar.gz\n\
            CC33 *yunta-bridge-on-call-1.2.0-aarch64-apple-darwin.tar.gz\n\
            dd44  yunta-bridge-chat-1.2.0-x86_64-unknown-linux-musl.tar.gz\n\
            ee55  yunta-bridge-old-1.1.0-aarch64-apple-darwin.tar.gz\n\
            not a line of it\n";
        let offered = [("chat", "bb22"), ("on-call", "cc33")];
        let offered = offered.map(|(bridge, digest)| (name(bridge), digest.to_owned()));
        assert_eq!(release.bridges(checksums), offered.into());
    }

    /// Whoever packages Yunta can put the bridges beside it, and somebody who writes one can
    /// have it in `PATH`.
    #[tokio::test]
    async fn an_installed_program_goes_before_any_other_of_its_name() {
        let folder = tempfile::tempdir().unwrap();
        let [first, second] = ["first", "second"].map(|name| folder.path().join(name));
        for place in [&first, &second] {
            std::fs::create_dir_all(place).unwrap();
            std::fs::write(place.join("yunta-bridge-chat"), "").unwrap();
        }
        let installed = Installed::in_data(folder.path());
        let found = || installed.program(&name("chat"), [first.clone(), second.clone()]);
        assert_eq!(found(), Some(first.join("yunta-bridge-chat")));
        let place = installed
            .keep(&name("chat"), Vec::new(), None)
            .await
            .unwrap();
        assert_eq!(found(), Some(place));
        assert_eq!(installed.program(&name("tracker"), [first.clone()]), None);
    }

    #[test]
    fn no_bridge_takes_the_name_of_a_command() {
        for taken in ["list", "catalog", "install", "remove", "forget", "help"] {
            assert!(is_a_command(&name(taken)), "{taken}");
        }
        assert!(!is_a_command(&name("chat")));
    }
}
