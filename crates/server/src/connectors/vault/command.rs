//! Vendor tools receive credentials only on stdin. Clear the daemon environment before
//! selecting an owner's workload identity. Diagnostics can echo credentials and stay private.

use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use zeroize::Zeroizing;

use super::config::{private_directory, trusted_program};
use super::{unavailable, Result, Secret, MAX_GRANT};

/// A hung identity service must not hold the connection writer indefinitely.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Allow for base64 expansion, metadata and one CLI diagnostic without unbounded buffering.
const OUTPUT_LIMIT: usize = MAX_GRANT * 2;

#[derive(Clone, Copy)]
pub(super) enum Action<'a> {
    Read,
    Add(&'a [u8]),
    Delete,
}

pub(super) fn program(path: &Path, home: Option<&Path>) -> Result<Command> {
    if !trusted_program(path) || home.is_some_and(|path| !private_directory(path)) {
        return Err(unavailable());
    }
    let mut command = Command::new(path);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("NO_COLOR", "1")
        .current_dir(home.unwrap_or_else(|| Path::new("/")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(home) = home {
        command.env("HOME", home);
    }
    Ok(command)
}

pub(super) fn aws(executable: &Path, home: &Path, region: &str, role_arn: &str) -> Result<Command> {
    let mut command = program(executable, Some(home))?;
    command
        .env("AWS_ROLE_ARN", role_arn)
        .env("AWS_WEB_IDENTITY_TOKEN_FILE", home.join("token"))
        .env("AWS_CONFIG_FILE", "/dev/null")
        .env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("AWS_PAGER", "")
        .env("AWS_CLI_AUTO_PROMPT", "off")
        .env("AWS_IGNORE_CONFIGURED_ENDPOINT_URLS", "true")
        .args(["--region", region, "--output", "text"]);
    Ok(command)
}

pub(super) struct Response {
    status: ExitStatus,
    output: Secret,
    errors: Secret,
}

impl Response {
    pub(super) fn success(self) -> Result<Secret> {
        if self.status.success() {
            Ok(self.output)
        } else {
            Err(unavailable())
        }
    }

    pub(super) fn optional(
        self,
        missing: impl FnOnce(i32, &str) -> bool,
    ) -> Result<Option<Secret>> {
        if self.status.success() {
            return Ok(Some(self.output));
        }
        let code = self.status.code().ok_or_else(unavailable)?;
        let diagnostic = std::str::from_utf8(&self.errors).map_err(|_| unavailable())?;
        if self.output.is_empty() && missing(code, diagnostic.trim()) {
            Ok(None)
        } else {
            Err(unavailable())
        }
    }
}

async fn bounded(reader: impl AsyncRead + Unpin) -> io::Result<Secret> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(OUTPUT_LIMIT + 1));
    reader
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > OUTPUT_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let length = bytes.trim_ascii_end().len();
    bytes.truncate(length);
    Ok(bytes)
}

pub(super) async fn run(command: &mut Command, input: &[u8]) -> Result<Response> {
    let mut child = command.spawn().map_err(|_| unavailable())?;
    let mut stdin = child.stdin.take().ok_or_else(unavailable)?;
    let stdout = child.stdout.take().ok_or_else(unavailable)?;
    let stderr = child.stderr.take().ok_or_else(unavailable)?;
    let write = async move {
        stdin.write_all(input).await?;
        stdin.shutdown().await
    };
    tokio::time::timeout(TIMEOUT, async {
        let (status, (), output, errors) =
            tokio::try_join!(child.wait(), write, bounded(stdout), bounded(stderr))?;
        Ok::<_, io::Error>(Response {
            status,
            output,
            errors,
        })
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())
}
