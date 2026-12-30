//! A managed secret is one generation, never a shared mutable "current" value. Each vendor
//! receives ASCII over a pipe. Verify its embedded binding even if a remote item is copied.

use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use tokio::process::Command;
use zeroize::Zeroizing;

use super::command::{aws, program, run, Action};
use super::config::{trusted_certificate, Secrets};
use super::{unavailable, Result, Secret, MAX_GRANT};

fn google(executable: &Path, home: &Path, project: &str) -> Result<Command> {
    let mut cmd = program(executable, Some(home))?;
    cmd.env("CLOUDSDK_CONFIG", home.join(".config/gcloud"))
        .env(
            "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
            home.join("workload.json"),
        )
        .env("CLOUDSDK_CORE_DISABLE_FILE_LOGGING", "true")
        .env("CLOUDSDK_CORE_DISABLE_USAGE_REPORTING", "true")
        .env("CLOUDSDK_COMPONENT_MANAGER_DISABLE_UPDATE_CHECK", "true")
        .args(["--quiet", "--project", project, "secrets"]);
    Ok(cmd)
}

impl Secrets {
    fn command(&self, name: &str, action: Action<'_>) -> Result<Command> {
        match self {
            Self::Vault {
                executable,
                home,
                ca_certificate,
                address,
                mount,
            } => {
                let mut cmd = program(executable, Some(home))?;
                if let Some(ca) = ca_certificate {
                    if !trusted_certificate(ca) {
                        return Err(unavailable());
                    }
                    cmd.env("VAULT_CACERT", ca);
                }
                cmd.env("VAULT_ADDR", address)
                    .env("VAULT_DISABLE_REDIRECTS", "true")
                    .env("VAULT_FORMAT", "table")
                    .arg("kv");
                let mount = format!("-mount={mount}");
                match action {
                    Action::Read => cmd.args(["get", &mount, "-field=payload", name]),
                    Action::Add(_) => cmd.args(["put", &mount, "-cas=0", name, "payload=-"]),
                    Action::Delete => cmd.args(["metadata", "delete", &mount, name]),
                };
                Ok(cmd)
            }
            Self::AwsSecretsManager {
                executable,
                home,
                region,
                key_id,
                role_arn,
            } => {
                let mut cmd = aws(executable, home, region, role_arn)?;
                cmd.arg("secretsmanager");
                match action {
                    Action::Read => cmd.args([
                        "get-secret-value",
                        "--secret-id",
                        name,
                        "--query",
                        "SecretString",
                    ]),
                    Action::Add(_) => cmd.args([
                        "create-secret",
                        "--name",
                        name,
                        "--kms-key-id",
                        key_id,
                        "--secret-string",
                        "file:///dev/stdin",
                    ]),
                    Action::Delete => cmd.args(["delete-secret", "--secret-id", name]),
                };
                Ok(cmd)
            }
            Self::AzureKeyVault {
                executable,
                home,
                vault,
                subscription,
            } => {
                let mut cmd = program(executable, Some(home))?;
                cmd.env("AZURE_CONFIG_DIR", home.join(".azure"))
                    .env("AZURE_LOGGING_ENABLE_LOG_FILE", "false")
                    .env("AZURE_CORE_COLLECT_TELEMETRY", "false")
                    .env("AZURE_EXTENSION_USE_DYNAMIC_INSTALL", "no")
                    .args(["keyvault", "secret"]);
                match action {
                    Action::Read => cmd.args(["show", "--query", "value", "--output", "tsv"]),
                    Action::Add(_) => cmd.args([
                        "set",
                        "--file",
                        "/dev/stdin",
                        "--encoding",
                        "utf-8",
                        "--output",
                        "none",
                    ]),
                    Action::Delete => cmd.args(["delete", "--output", "none"]),
                };
                cmd.args([
                    "--only-show-errors",
                    "--vault-name",
                    vault,
                    "--subscription",
                    subscription,
                    "--name",
                    name,
                ]);
                Ok(cmd)
            }
            Self::GoogleSecretManager {
                executable,
                home,
                project,
            } => {
                let mut cmd = google(executable, home, project)?;
                match action {
                    Action::Read => cmd.args(["versions", "access", "1", "--secret", name]),
                    Action::Add(_) => cmd.args(["versions", "add", name, "--data-file=-"]),
                    Action::Delete => cmd.args(["delete", name]),
                };
                Ok(cmd)
            }
        }
    }

    async fn invoke(&self, name: &str, action: Action<'_>) -> Result<Option<Secret>> {
        let mut command = self.command(name, action)?;
        if let Action::Add(payload) = action {
            return run(&mut command, payload).await?.success().map(Some);
        }
        run(&mut command, &[])
            .await?
            .optional(|_, diagnostic| match self {
                Self::Vault { .. } => diagnostic.starts_with("No value found at "),
                Self::AwsSecretsManager { .. } => {
                    diagnostic.contains("(ResourceNotFoundException)")
                        || (matches!(action, Action::Delete)
                            && diagnostic.contains("(InvalidRequestException)")
                            && (diagnostic.contains("scheduled for deletion")
                                || diagnostic.contains("marked for deletion")))
                }
                Self::AzureKeyVault { .. } => diagnostic.contains("(SecretNotFound)"),
                Self::GoogleSecretManager { .. } => diagnostic.contains(" NOT_FOUND:"),
            })
    }

    pub(super) async fn read(&self, name: &str) -> Result<Option<Secret>> {
        let Some(raw) = self.invoke(name, Action::Read).await? else {
            return Ok(None);
        };
        let encoded = raw
            .strip_prefix(name.as_bytes())
            .and_then(|rest| rest.strip_prefix(b":"))
            .ok_or_else(unavailable)?;
        let bytes = Zeroizing::new(STANDARD.decode(encoded).map_err(|_| unavailable())?);
        if bytes.is_empty() || bytes.len() > MAX_GRANT {
            return Err(unavailable());
        }
        Ok(Some(bytes))
    }

    pub(super) async fn put(&self, name: &str, value: &[u8]) -> Result<()> {
        let encoded_size = base64::encoded_len(value.len(), true).ok_or_else(unavailable)?;
        let mut payload = Zeroizing::new(String::with_capacity(name.len() + 1 + encoded_size));
        payload.push_str(name);
        payload.push(':');
        STANDARD.encode_string(value, &mut payload);
        let limit = match self {
            Self::AzureKeyVault { .. } => 25 * 1024,
            Self::AwsSecretsManager { .. } | Self::GoogleSecretManager { .. } => 64 * 1024,
            Self::Vault { .. } => MAX_GRANT * 2,
        };
        if payload.len() > limit {
            return Err(yunta_protocol::error::ProtocolError::invalid(
                "connector_grant_size",
                "The connector credentials exceed this secret store's size limit.",
            ));
        }
        if let Self::GoogleSecretManager {
            executable,
            home,
            project,
        } = self
        {
            // Creating the container and adding its first version are separate API calls.
            // A retry can complete an empty container, but never append to an occupied one.
            let command = || google(executable, home, project);
            let created = run(command()?.args(["create", name]), &[])
                .await?
                .optional(|_, diagnostic| diagnostic.contains(" ALREADY_EXISTS:"))?;
            if created.is_none() {
                let versions = run(
                    command()?.args([
                        "versions",
                        "list",
                        name,
                        "--limit=1",
                        "--format=value(name)",
                    ]),
                    &[],
                )
                .await?
                .success()?;
                if !versions.is_empty() {
                    return Err(unavailable());
                }
            }
        }
        self.invoke(name, Action::Add(payload.as_bytes())).await?;
        Ok(())
    }

    pub(super) async fn retire(&self, name: &str) -> Result<()> {
        self.invoke(name, Action::Delete).await?;
        Ok(())
    }
}
