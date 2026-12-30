//! The daemon reads operator configuration once. An explicit file replaces every desktop
//! default. Workload CLIs get a private home per owner, including their identity configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use tokio::sync::Mutex;

use super::{digest, unavailable, Result};

/// Room for several thousand owners while bounding startup reads of a damaged file.
const MAX_CONFIG: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub deployment: String,
    pub standalone: Option<Store>,
    #[serde(default, deserialize_with = "owners")]
    pub organizations: BTreeMap<String, Store>,
}

fn owners<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<BTreeMap<String, Store>, D::Error> {
    struct Owners;

    impl<'de> Visitor<'de> for Owners {
        type Value = BTreeMap<String, Store>;

        fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            fmt.write_str("one secret store per organization")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut entries: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut by_owner = BTreeMap::new();
            while let Some((id, store)) = entries.next_entry::<String, Store>()? {
                if id.trim().is_empty() || by_owner.insert(id, store).is_some() {
                    return Err(A::Error::custom("Missing or duplicate organization ID"));
                }
            }
            Ok(by_owner)
        }
    }

    de.deserialize_map(Owners)
}

#[derive(Deserialize)]
#[serde(transparent)]
pub(super) struct Store {
    pub backend: Backend,
    #[serde(skip)]
    pub writer: Mutex<()>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum Backend {
    Keys(Keys),
    Secrets(Secrets),
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Keys {
    #[cfg(target_os = "macos")]
    Keychain {},
    SecretService {
        #[serde(skip_serializing)]
        executable: PathBuf,
    },
    AwsKms {
        #[serde(skip_serializing)]
        executable: PathBuf,
        #[serde(skip_serializing)]
        home: PathBuf,
        region: String,
        key_id: String,
        #[serde(skip_serializing)]
        role_arn: String,
        directory: PathBuf,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Secrets {
    Vault {
        #[serde(skip_serializing)]
        executable: PathBuf,
        #[serde(skip_serializing)]
        home: PathBuf,
        #[serde(skip_serializing)]
        ca_certificate: Option<PathBuf>,
        address: String,
        mount: String,
    },
    AwsSecretsManager {
        #[serde(skip_serializing)]
        executable: PathBuf,
        #[serde(skip_serializing)]
        home: PathBuf,
        region: String,
        key_id: String,
        #[serde(skip_serializing)]
        role_arn: String,
    },
    AzureKeyVault {
        #[serde(skip_serializing)]
        executable: PathBuf,
        #[serde(skip_serializing)]
        home: PathBuf,
        vault: String,
        subscription: String,
    },
    GoogleSecretManager {
        #[serde(skip_serializing)]
        executable: PathBuf,
        #[serde(skip_serializing)]
        home: PathBuf,
        project: String,
    },
}

impl Config {
    pub(super) fn load(data: &Path, path: Option<&Path>) -> Option<Self> {
        let config = match path {
            Some(path) => {
                let contents = read_private(path, MAX_CONFIG).ok()??;
                serde_json::from_slice::<Self>(&contents).ok()?
            }
            None => Self {
                deployment: digest(data.canonicalize().ok()?).ok()?,
                standalone: Some(Store {
                    backend: Backend::Keys(desktop()?),
                    writer: Mutex::default(),
                }),
                organizations: BTreeMap::new(),
            },
        };
        let mut homes = BTreeSet::new();
        let valid = identifier(&config.deployment)
            && config
                .standalone
                .iter()
                .chain(config.organizations.values())
                .all(|store| store.backend.valid(&mut homes));
        valid.then_some(config)
    }
}

fn desktop() -> Option<Keys> {
    #[cfg(target_os = "macos")]
    {
        Some(Keys::Keychain {})
    }
    #[cfg(target_os = "linux")]
    {
        Some(Keys::SecretService {
            executable: "/usr/bin/secret-tool".into(),
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

fn identifier(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

impl Backend {
    pub(super) fn description(&self) -> (&'static str, &'static str) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Keys(Keys::Keychain {}) => ("keychain", "macOS Keychain"),
            Self::Keys(Keys::SecretService { .. }) => ("secret_service", "Linux Secret Service"),
            Self::Keys(Keys::AwsKms { .. }) => ("aws_kms", "AWS KMS"),
            Self::Secrets(Secrets::Vault { .. }) => ("vault", "HashiCorp Vault"),
            Self::Secrets(Secrets::AwsSecretsManager { .. }) => {
                ("aws_secrets_manager", "AWS Secrets Manager")
            }
            Self::Secrets(Secrets::AzureKeyVault { .. }) => ("azure_key_vault", "Azure Key Vault"),
            Self::Secrets(Secrets::GoogleSecretManager { .. }) => {
                ("google_secret_manager", "Google Secret Manager")
            }
        }
    }

    fn valid(&self, homes: &mut BTreeSet<PathBuf>) -> bool {
        let (executable, home) = match self {
            #[cfg(target_os = "macos")]
            Self::Keys(Keys::Keychain {}) => return true,
            Self::Keys(Keys::SecretService { executable }) => return trusted_program(executable),
            Self::Keys(Keys::AwsKms { directory, .. }) if !private_directory(directory) => {
                return false
            }
            Self::Keys(Keys::AwsKms {
                executable,
                home,
                region,
                key_id,
                role_arn,
                ..
            })
            | Self::Secrets(Secrets::AwsSecretsManager {
                executable,
                home,
                region,
                key_id,
                role_arn,
            }) => {
                if !identifier(region)
                    || !arn(key_id, "kms", region, "key/")
                    || !arn(role_arn, "iam", "", "role/")
                {
                    return false;
                }
                (executable, home)
            }
            Self::Secrets(Secrets::Vault {
                executable,
                home,
                ca_certificate,
                mount,
                address,
            }) => {
                let Ok(url) = url::Url::parse(address) else {
                    return false;
                };
                if url.scheme() != "https"
                    || url.host_str().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || url.path() != "/"
                    || !identifier(mount)
                    || ca_certificate
                        .as_deref()
                        .is_some_and(|ca| !trusted_certificate(ca))
                {
                    return false;
                }
                (executable, home)
            }
            Self::Secrets(Secrets::AzureKeyVault {
                executable,
                home,
                vault,
                subscription,
            }) => {
                if !identifier(vault) || !identifier(subscription) {
                    return false;
                }
                (executable, home)
            }
            Self::Secrets(Secrets::GoogleSecretManager {
                executable,
                home,
                project,
            }) => {
                if !identifier(project) {
                    return false;
                }
                (executable, home)
            }
        };
        trusted_program(executable)
            && private_directory(home)
            && home.canonicalize().is_ok_and(|path| homes.insert(path))
    }
}

fn arn(value: &str, service: &str, region: &str, prefix: &str) -> bool {
    let fields: Vec<_> = value.split(':').collect();
    let ["arn", partition, actual_service, actual_region, account, resource] = fields.as_slice()
    else {
        return false;
    };
    identifier(partition)
        && *actual_service == service
        && *actual_region == region
        && account.len() == 12
        && account.bytes().all(|b| b.is_ascii_digit())
        && resource
            .strip_prefix(prefix)
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_graphic()))
}

#[cfg(unix)]
fn trusted(info: &fs::Metadata, mask: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    (info.uid() == 0 || info.uid() == nix::unistd::geteuid().as_raw()) && info.mode() & mask == 0
}

#[cfg(not(unix))]
fn trusted(_: &fs::Metadata, _: u32) -> bool {
    false
}

pub(super) fn trusted_program(path: &Path) -> bool {
    path.is_absolute()
        && fs::metadata(path).is_ok_and(|info| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if info.mode() & 0o111 == 0 {
                    return false;
                }
            }
            info.is_file() && trusted(&info, 0o022)
        })
}

pub(super) fn trusted_certificate(path: &Path) -> bool {
    path.is_absolute()
        && fs::symlink_metadata(path).is_ok_and(|info| info.is_file() && trusted(&info, 0o022))
}

pub(super) fn private_directory(path: &Path) -> bool {
    path.is_absolute()
        && fs::symlink_metadata(path).is_ok_and(|info| info.is_dir() && trusted(&info, 0o077))
}

pub(super) fn read_private(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    if !path.is_absolute() {
        return Err(unavailable());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file: File = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unavailable()),
    };
    let info = file.metadata().map_err(|_| unavailable())?;
    if !info.is_file() || !trusted(&info, 0o077) || info.len() > limit {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    if file
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable())? as u64
        > limit
    {
        return Err(unavailable());
    }
    Ok(Some(bytes))
}
