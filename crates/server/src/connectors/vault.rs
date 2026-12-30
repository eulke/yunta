//! Each generation has one immutable secret. A reference names its deployment, owner and
//! connection by digest, so it can be journaled before a write and retired after a restart.
//! A managed secret store holds the grant itself. A key store holds only the data key for an
//! authenticated envelope, so a private key bundle need not fit in a desktop password item.

mod command;
mod config;
mod kms;
mod native;
mod stores;

#[cfg(all(test, unix))]
mod tests;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use zeroize::Zeroizing;

use config::{Backend, Config, Store};

type Secret = Zeroizing<Vec<u8>>;
type Result<T> = std::result::Result<T, ProtocolError>;

/// A confirmed missing generation. A locked or unreachable store keeps recovery pending.
pub(super) const MISSING: &str = "connector_credential_missing";

/// Bounds a grant even when a backend accepts arbitrarily large values.
const MAX_GRANT: usize = 128 * 1024;

pub(crate) struct Vault {
    config: Option<Config>,
    explicit: bool,
    directory: PathBuf,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reference {
    generation: String,
    binding: String,
}

fn unconfigured() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("connector_vault_config"),
        "This owner has no usable secret store. Check the host's connector store configuration or desktop keyring.",
    )
}

fn unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("connector_vault"),
        "Yunta cannot access the connector credentials. Check the owner's secret store, permissions and key.",
    )
}

fn digest(value: impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(&value).map_err(|_| unavailable())?;
    Ok(const_hex::encode(Sha256::digest(bytes)))
}

impl Vault {
    pub(crate) fn open(data: &Path) -> Self {
        let path = std::env::var_os("YUNTA_CONNECTOR_STORES").map(PathBuf::from);
        Self::configured(data, path.as_deref())
    }

    pub(super) fn configured(data: &Path, path: Option<&Path>) -> Self {
        Self {
            config: Config::load(data, path),
            explicit: path.is_some(),
            directory: data.join("connector-secrets"),
        }
    }

    pub(super) fn for_host(&self, remote: bool) -> Result<&Self> {
        if remote && !self.explicit {
            return Err(unconfigured());
        }
        Ok(self)
    }

    fn store(&self, organization: Option<&str>) -> Result<&Store> {
        let config = self.config.as_ref().ok_or_else(unconfigured)?;
        match organization {
            None => config.standalone.as_ref(),
            Some(id) => config.organizations.get(id),
        }
        .ok_or_else(unconfigured)
    }

    pub(crate) fn label(&self, organization: Option<&str>) -> &'static str {
        self.store(organization)
            .map_or("Unavailable", |store| store.backend.description().1)
    }

    pub(super) fn permits(&self, owner: Option<&str>, allowed: &[String]) -> bool {
        self.store(owner).is_ok_and(|store| {
            allowed.is_empty() || allowed.iter().any(|id| id == store.backend.description().0)
        })
    }

    pub(crate) fn reference(
        &self,
        organization: Option<&str>,
        connection: &str,
        generation: &str,
    ) -> Result<Reference> {
        let config = self.config.as_ref().ok_or_else(unconfigured)?;
        let store = self.store(organization)?;
        if connection.is_empty()
            || generation.len() != 32
            || !generation
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(unavailable());
        }
        // The shorter owner prefix fits Azure's name limit and supports per-owner IAM rules.
        let mut owner = digest((&config.deployment, organization))?;
        owner.truncate(32);
        let id = digest((
            &config.deployment,
            organization,
            connection,
            generation,
            &store.backend,
        ))?;
        Ok(Reference {
            generation: generation.to_owned(),
            binding: format!("yunta-{owner}-{id}"),
        })
    }

    fn bound(
        &self,
        organization: Option<&str>,
        connection: &str,
        reference: &Reference,
    ) -> Result<&Store> {
        if self.reference(organization, connection, &reference.generation)? != *reference {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("connector_binding"),
                "The credential reference does not match this connection and secret store.",
            ));
        }
        self.store(organization)
    }

    pub(crate) async fn put(
        &self,
        organization: Option<&str>,
        connection: &str,
        generation: &str,
        value: &[u8],
    ) -> Result<Reference> {
        if value.is_empty() || value.len() > MAX_GRANT {
            return Err(ProtocolError::invalid(
                "connector_grant_size",
                "The connector credential bundle is empty or too large.",
            ));
        }
        let reference = self.reference(organization, connection, generation)?;
        let store = self.store(organization)?;
        let _writer = store.writer.lock().await;
        let name = &reference.binding;
        let stored = match store.backend.read(&self.directory, name).await? {
            Some(stored) => stored,
            None => {
                match &store.backend {
                    Backend::Keys(keys) => keys.put(&self.directory, name, value).await?,
                    Backend::Secrets(secrets) => secrets.put(name, value).await?,
                }
                store
                    .backend
                    .read(&self.directory, name)
                    .await?
                    .ok_or_else(unavailable)?
            }
        };
        if !bool::from(stored.ct_eq(value)) {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("connector_generation"),
                "This generation holds different credentials. Start a new rotation.",
            ));
        }
        Ok(reference)
    }

    pub(crate) async fn read(
        &self,
        organization: Option<&str>,
        connection: &str,
        reference: &Reference,
    ) -> Result<Secret> {
        let store = self.bound(organization, connection, reference)?;
        store
            .backend
            .read(&self.directory, &reference.binding)
            .await?
            .ok_or_else(|| ProtocolError::new(
                ErrorCode::Unavailable,
                Some(MISSING),
                "The connection's saved credentials are missing. Restore the matching secret or reconnect the account.",
            ))
    }

    pub(crate) async fn retire(
        &self,
        organization: Option<&str>,
        connection: &str,
        reference: &Reference,
    ) -> Result<()> {
        let store = self.bound(organization, connection, reference)?;
        let _writer = store.writer.lock().await;
        match &store.backend {
            Backend::Keys(keys) => keys.retire(&self.directory, &reference.binding).await,
            Backend::Secrets(secrets) => secrets.retire(&reference.binding).await,
        }
    }
}

impl Backend {
    async fn read(&self, directory: &Path, name: &str) -> Result<Option<Secret>> {
        match self {
            Self::Keys(keys) => keys.read(directory, name).await,
            Self::Secrets(secrets) => secrets.read(name).await,
        }
    }
}
