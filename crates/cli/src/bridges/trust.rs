//! Trust for a connector archive comes from the host or the release workflow.
//!
//! A host pin set replaces online verification. An invalid set or a missing pin stops the install.
//! Online, the workflow signs on main and creates the release tag afterwards. The tag's commit
//! binds that signature to this release. The signed subject binds it to this provider and target.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;

/// Even a pin set for hundreds of bridge archives fits in this many bytes.
const MAX_PINS: u64 = 128 * 1024;

/// A verification response includes the signed bundle and certificate as well as the subjects.
const MAX_RESPONSE: u64 = 1024 * 1024;

/// Bound both GitHub calls together so an unavailable verifier cannot hold an install open.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(45);

const GH_ERROR: &str = "cannot verify connector provenance with GitHub CLI. Check the host's GitHub access and release attestations or configure YUNTA_CONNECTOR_TRUST";

pub(super) async fn verify(
    version: &str,
    file: &str,
    archive: &[u8],
    local_mirror: Option<&Path>,
) -> Result<(), String> {
    let digest: [u8; 32] = Sha256::digest(archive).into();
    if let Some(path) = std::env::var_os("YUNTA_CONNECTOR_TRUST") {
        if pin(Path::new(&path), file, local_mirror).await? != digest {
            return Err(format!("the SHA-256 of {file} differs from the host's pin"));
        }
        return Ok(());
    }

    let signed = attested(version, file, archive, const_hex::encode(digest));
    tokio::time::timeout(VERIFY_TIMEOUT, signed)
        .await
        .map_err(|_| "the connector provenance check timed out")?
}

fn protected_file(info: &std::fs::Metadata) -> bool {
    info.is_file()
        && (info.uid() == 0 || info.uid() == nix::unistd::geteuid().as_raw())
        && info.mode() & 0o022 == 0
}

async fn pin(path: &Path, file: &str, local_mirror: Option<&Path>) -> Result<[u8; 32], String> {
    let invalid = "YUNTA_CONNECTOR_TRUST must name an absolute, protected file of SHA-256 pins";
    if !path.is_absolute() {
        return Err(invalid.into());
    }
    let input = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .await
        .map_err(|_| invalid)?;
    let metadata = input.metadata().await.map_err(|_| invalid)?;
    if !protected_file(&metadata) || metadata.nlink() != 1 {
        return Err(invalid.into());
    }
    if let Some(mirror) = local_mirror {
        let mirror = tokio::fs::canonicalize(mirror).await.map_err(|_| invalid)?;
        let source = tokio::fs::canonicalize(path).await.map_err(|_| invalid)?;
        if source.starts_with(mirror) {
            return Err("keep YUNTA_CONNECTOR_TRUST outside the release mirror".into());
        }
    }
    let mut text = String::new();
    input
        .take(MAX_PINS + 1)
        .read_to_string(&mut text)
        .await
        .map_err(|_| invalid)?;
    if text.len() as u64 > MAX_PINS {
        return Err(invalid.into());
    }
    let mut pins = BTreeMap::new();
    for line in text.lines() {
        let (hex, name) = line.split_once("  ").ok_or(invalid)?;
        if hex.len() != 64
            || !name.starts_with(super::PROGRAM)
            || !name.ends_with(".tar.gz")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        {
            return Err(invalid.into());
        }
        let hash = const_hex::decode_to_array(hex).map_err(|_| invalid)?;
        if pins.insert(name, hash).is_some() {
            return Err(format!("YUNTA_CONNECTOR_TRUST repeats a pin for {name}"));
        }
    }
    pins.remove(file)
        .ok_or_else(|| format!("YUNTA_CONNECTOR_TRUST has no pin for {file}"))
}

async fn attested(version: &str, file: &str, archive: &[u8], digest: String) -> Result<(), String> {
    // A repository's PATH must never select the program that decides which releases to trust.
    let gh = match std::env::var_os("YUNTA_CONNECTOR_GH") {
        Some(path) => PathBuf::from(path),
        None => ["/usr/bin/gh", "/usr/local/bin/gh", "/opt/homebrew/bin/gh"]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
            .ok_or(GH_ERROR)?,
    };
    if !gh.is_absolute()
        || !tokio::fs::metadata(&gh)
            .await
            .is_ok_and(|m| protected_file(&m) && m.mode() & 0o111 != 0)
    {
        return Err(
            "YUNTA_CONNECTOR_GH must name an absolute path to a protected GitHub CLI".into(),
        );
    }
    let dir = tempfile::tempdir().map_err(|_| GH_ERROR)?;
    let tag = format!("tags/v{version}");
    let endpoint = format!("repos/eulke/yunta/git/ref/{tag}");
    let reference = github(&gh, dir.path(), &["api", &endpoint]).await?;
    let sha = reference
        .pointer("/object/sha")
        .and_then(Value::as_str)
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(GH_ERROR)?;
    if reference.get("ref").and_then(Value::as_str) != Some(&format!("refs/{tag}"))
        || reference.pointer("/object/type").and_then(Value::as_str) != Some("commit")
    {
        return Err(GH_ERROR.into());
    }

    tokio::fs::write(dir.path().join(file), archive)
        .await
        .map_err(|_| GH_ERROR)?;
    let verified = github(
        &gh,
        dir.path(),
        &[
            "attestation",
            "verify",
            file,
            "--repo",
            "eulke/yunta",
            "--cert-identity",
            "https://github.com/eulke/yunta/.github/workflows/release.yml@refs/heads/main",
            "--source-ref",
            "refs/heads/main",
            "--source-digest",
            sha,
            "--deny-self-hosted-runners",
            "--format",
            "json",
        ],
    )
    .await?;
    // One attestation covers multiple archives. Name and digest must match in the same subject.
    if verified.as_array().ok_or(GH_ERROR)?.iter().any(|result| {
        result
            .pointer("/verificationResult/statement/subject")
            .and_then(Value::as_array)
            .is_some_and(|subjects| {
                subjects.iter().any(|subject| {
                    subject.get("name").and_then(Value::as_str) == Some(file)
                        && subject.pointer("/digest/sha256").and_then(Value::as_str)
                            == Some(&digest)
                })
            })
    }) {
        Ok(())
    } else {
        Err(format!(
            "the release attestation does not cover {file} and its SHA-256"
        ))
    }
}

async fn github(gh: &Path, dir: &Path, args: &[&str]) -> Result<Value, String> {
    let mut command = tokio::process::Command::new(gh);
    command
        .current_dir(dir)
        .env_clear()
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .args(args)
        .args(["--hostname", "github.com"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for name in ["GH_TOKEN", "GH_CONFIG_DIR", "HOME"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command.spawn().map_err(|_| GH_ERROR)?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .ok_or(GH_ERROR)?
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut output)
        .await
        .map_err(|_| GH_ERROR)?;
    if output.len() as u64 > MAX_RESPONSE || !child.wait().await.map_err(|_| GH_ERROR)?.success() {
        return Err(GH_ERROR.into());
    }
    serde_json::from_slice(&output).map_err(|_| GH_ERROR.into())
}
