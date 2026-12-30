//! Only a sealed envelope enters the filesystem, including during publication. KMS wraps
//! the data key with the same context that AES-GCM authenticates. Desktop key stores keep
//! the data key themselves, so deleting a password item also retires old ciphertext copies.

use std::fs::{self, File};
use std::io;
use std::path::Path;

use aws_lc_rs::aead::{Aad, Nonce, RandomizedNonceKey, AES_256_GCM, NONCE_LEN};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use super::command::{aws, run, Action};
use super::config::{private_directory, read_private, Keys};
use super::{unavailable, Result, Secret, MAX_GRANT};

/// AWS KMS limits ciphertext blobs for GenerateDataKey and Decrypt to 6144 bytes.
const MAX_WRAPPED: usize = 6144;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    wrapped: Option<String>,
    nonce: [u8; NONCE_LEN],
    ciphertext: String,
}

fn cipher(bytes: &[u8]) -> Result<RandomizedNonceKey> {
    RandomizedNonceKey::new(&AES_256_GCM, bytes).map_err(|_| unavailable())
}

fn wrapped_key(encoded: &str) -> Result<Secret> {
    let blob = Zeroizing::new(STANDARD.decode(encoded).map_err(|_| unavailable())?);
    if blob.len() <= AES_256_GCM.key_len() || blob.len() > MAX_WRAPPED {
        return Err(unavailable());
    }
    Ok(blob)
}

fn sync(directory: &Path) -> Result<()> {
    File::open(directory)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| unavailable())
}

impl Keys {
    fn directory<'a>(&'a self, local: &'a Path) -> Result<&'a Path> {
        let directory = if let Self::AwsKms { directory, .. } = self {
            directory.as_path()
        } else {
            super::super::storage::private_dir(local)?;
            local
        };
        private_directory(directory)
            .then_some(directory)
            .ok_or_else(unavailable)
    }

    async fn create(&self, name: &str) -> Result<(RandomizedNonceKey, Option<String>)> {
        if let Self::AwsKms {
            executable,
            home,
            region,
            key_id,
            role_arn,
            ..
        } = self
        {
            let mut command = aws(executable, home, region, role_arn)?;
            command.args([
                "kms",
                "generate-data-key",
                "--key-id",
                key_id,
                "--key-spec",
                "AES_256",
                "--encryption-context",
                &format!("YuntaConnector={name}"),
                "--query",
                "[Plaintext,CiphertextBlob]",
            ]);
            let result = run(&mut command, &[]).await?.success()?;
            let (key, wrapped) = std::str::from_utf8(&result)
                .ok()
                .and_then(|line| line.split_once('\t'))
                .ok_or_else(unavailable)?;
            let key = Zeroizing::new(STANDARD.decode(key).map_err(|_| unavailable())?);
            let data_key = cipher(&key)?;
            let blob = wrapped_key(wrapped)?;
            if blob
                .windows(AES_256_GCM.key_len())
                .any(|part| bool::from(part.ct_eq(&key)))
            {
                return Err(unavailable());
            }
            return Ok((data_key, Some(wrapped.to_owned())));
        }
        // A previous attempt may have saved the password item just before a crash.
        let key = match self.native(name, Action::Read).await? {
            Some(key) => key,
            None => {
                let mut key = Zeroizing::new(vec![0; AES_256_GCM.key_len()]);
                getrandom::fill(&mut key).map_err(|_| unavailable())?;
                self.native(name, Action::Add(&key)).await?;
                let stored = self
                    .native(name, Action::Read)
                    .await?
                    .ok_or_else(unavailable)?;
                if !bool::from(key.ct_eq(&stored)) {
                    return Err(unavailable());
                }
                key
            }
        };
        Ok((cipher(&key)?, None))
    }

    async fn open(&self, name: &str, wrapped: Option<&str>) -> Result<RandomizedNonceKey> {
        let key = match (self, wrapped) {
            (
                Self::AwsKms {
                    executable,
                    home,
                    region,
                    key_id,
                    role_arn,
                    ..
                },
                Some(wrapped),
            ) => {
                let mut command = aws(executable, home, region, role_arn)?;
                command.args([
                    "kms",
                    "decrypt",
                    "--key-id",
                    key_id,
                    "--ciphertext-blob",
                    "fileb:///dev/stdin",
                    "--encryption-context",
                    &format!("YuntaConnector={name}"),
                    "--query",
                    "Plaintext",
                ]);
                let blob = wrapped_key(wrapped)?;
                let result = run(&mut command, &blob).await?.success()?;
                Zeroizing::new(STANDARD.decode(&*result).map_err(|_| unavailable())?)
            }
            (Self::AwsKms { .. }, None) | (_, Some(_)) => return Err(unavailable()),
            (_, None) => self
                .native(name, Action::Read)
                .await?
                .ok_or_else(unavailable)?,
        };
        cipher(&key)
    }

    pub(super) async fn put(&self, local: &Path, name: &str, value: &[u8]) -> Result<()> {
        let (key, wrapped) = self.create(name).await?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(value.len() + AES_256_GCM.tag_len()));
        bytes.extend_from_slice(value);
        let nonce = key
            .seal_in_place_append_tag(Aad::from(name), &mut *bytes)
            .map_err(|_| unavailable())?;
        let envelope = Envelope {
            wrapped,
            nonce: *nonce.as_ref(),
            ciphertext: STANDARD.encode(&*bytes),
        };
        yunta_blocking::run(|| {
            let directory = self.directory(local)?;
            let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(|_| unavailable())?;
            serde_json::to_writer(&mut temp, &envelope).map_err(|_| unavailable())?;
            temp.as_file().sync_all().map_err(|_| unavailable())?;
            match temp.persist_noclobber(directory.join(name)) {
                Ok(_) => sync(directory),
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                Err(_) => Err(unavailable()),
            }
        })
    }

    pub(super) async fn read(&self, local: &Path, name: &str) -> Result<Option<Secret>> {
        let bytes = yunta_blocking::run(|| {
            read_private(&self.directory(local)?.join(name), MAX_GRANT as u64 * 2)
        })?;
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        let key = self.open(name, envelope.wrapped.as_deref()).await?;
        let mut value = Zeroizing::new(
            STANDARD
                .decode(envelope.ciphertext)
                .map_err(|_| unavailable())?,
        );
        let len = key
            .open_in_place(Nonce::from(&envelope.nonce), Aad::from(name), &mut value)
            .map_err(|_| unavailable())?
            .len();
        value.truncate(len);
        Ok(Some(value))
    }

    pub(super) async fn retire(&self, local: &Path, name: &str) -> Result<()> {
        if !matches!(self, Self::AwsKms { .. }) {
            self.native(name, Action::Delete).await?;
        }
        yunta_blocking::run(|| {
            let directory = self.directory(local)?;
            match fs::remove_file(directory.join(name)) {
                Ok(()) => sync(directory),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(unavailable()),
            }
        })
    }
}
