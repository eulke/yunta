//! A desktop password item holds one data key. Only an explicit item-not-found result
//! permits creation. A locked keyring or a denied access prompt keeps the old key intact.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use zeroize::Zeroizing;

use super::command::{program, run, Action};
use super::config::Keys;
use super::{unavailable, Result, Secret};

impl Keys {
    pub(super) async fn native(&self, name: &str, action: Action<'_>) -> Result<Option<Secret>> {
        let executable = match self {
            #[cfg(target_os = "macos")]
            Self::Keychain {} => return yunta_blocking::run(|| keychain(name, action)),
            Self::SecretService { executable } => executable,
            Self::AwsKms { .. } => return Err(unavailable()),
        };
        let mut command = program(executable, None)?;
        for key in ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let missing = |code, error: &str| code == 1 && error.is_empty();
        let attribute = ["yunta-connector", name];
        match action {
            Action::Read => {
                let bytes = run(command.arg("lookup").args(attribute), &[])
                    .await?
                    .optional(missing)?;
                bytes
                    .map(|data| {
                        STANDARD
                            .decode(&*data)
                            .map(Zeroizing::new)
                            .map_err(|_| unavailable())
                    })
                    .transpose()
            }
            Action::Add(key) => {
                let encoded = Zeroizing::new(STANDARD.encode(key));
                run(
                    command.args(["store", "--label=Yunta"]).args(attribute),
                    encoded.as_bytes(),
                )
                .await?
                .success()?;
                Ok(None)
            }
            Action::Delete => {
                run(command.arg("clear").args(attribute), &[])
                    .await?
                    .optional(missing)?;
                Ok(None)
            }
        }
    }
}

#[cfg(all(target_os = "macos", not(test)))]
fn keychain(name: &str, action: Action<'_>) -> Result<Option<Secret>> {
    use security_framework::os::macos::keychain::SecKeychain;
    use security_framework::passwords::{delete_generic_password, get_generic_password};

    const SERVICE: &str = "org.yunta.connector";
    /// Security.framework reports errSecItemNotFound with this OSStatus.
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    let result = match action {
        Action::Add(key) => {
            SecKeychain::default()
                .and_then(|chain| chain.add_generic_password(SERVICE, name, key))
                .map_err(|_| unavailable())?;
            return Ok(None);
        }
        Action::Read => {
            get_generic_password(SERVICE, name).map(|bytes| Some(Zeroizing::new(bytes)))
        }
        Action::Delete => delete_generic_password(SERVICE, name).map(|()| None),
    };
    match result {
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        other => other.map_err(|_| unavailable()),
    }
}

#[cfg(all(target_os = "macos", test))]
fn keychain(name: &str, action: Action<'_>) -> Result<Option<Secret>> {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    static ITEMS: Mutex<BTreeMap<String, Secret>> = Mutex::new(BTreeMap::new());
    let mut items = ITEMS.lock().map_err(|_| unavailable())?;
    match action {
        Action::Read => return Ok(items.get(name).cloned()),
        Action::Add(_) if items.contains_key(name) => return Err(unavailable()),
        Action::Add(key) => {
            items.insert(name.to_owned(), Zeroizing::new(key.to_vec()));
        }
        Action::Delete => {
            items.remove(name);
        }
    }
    Ok(None)
}
