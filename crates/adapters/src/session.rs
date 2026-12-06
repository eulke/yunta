//! What every driver in this crate shares: reading its own `settings` map.
//!
//! The port these drivers implement is `yunta_core::port`.

use yunta_core::{AdapterError, ProviderId, Result};

/// Reads a provider's `settings` map into its typed settings: every key must
/// be one of `known`, and the typed struct reads the values. The one place a
/// setting name is checked, so an unknown key is always the same error
/// whichever provider it reaches.
pub fn typed_settings<T: serde::de::DeserializeOwned>(
    provider: &ProviderId,
    raw: Option<&serde_json::Map<String, serde_json::Value>>,
    known: &'static [&'static str],
) -> Result<T> {
    let raw = raw.cloned().unwrap_or_default();
    if let Some(key) = raw.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(AdapterError::UnknownSetting {
            adapter: provider.clone(),
            key: key.clone(),
            known: known.to_vec(),
        });
    }
    serde_json::from_value(serde_json::Value::Object(raw)).map_err(|e| AdapterError::Adapter {
        adapter: provider.clone(),
        message: format!("cannot read its `settings`: {e}"),
    })
}
