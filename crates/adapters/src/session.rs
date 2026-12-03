//! What every driver in this crate shares: reading its own `settings` map
//! and staging scratch files before spawning a CLI session.
//!
//! The port these drivers implement is `yunta_core::port`.

use std::path::PathBuf;

use yunta_core::durable::{self, Durability};
use yunta_core::fence::Coverage;
use yunta_core::port::session::SessionEnv;
use yunta_core::{AdapterError, ProviderId, Result};

use crate::action::Checkout;
use crate::mount::MountPlan;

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

/// One launch as data: what a CLI session is asked before anything is written.
pub(crate) struct Plan {
    pub args: Vec<String>,
    pub env: SessionEnv,
    /// The files the launch writes first, each with the bytes it holds.
    pub scratch: Vec<(PathBuf, Vec<u8>)>,
    pub mounts: MountPlan,
    pub coverage: Coverage,
    /// The tree the session works in, which the reader of its stream reads paths against.
    pub checkout: Checkout,
}

impl Plan {
    /// Writes the scratch files, each atomically under its own name, after
    /// creating the directory above it when that is missing. The mounts are
    /// not written here: `MountPlan::install` makes them.
    pub(crate) fn write_scratch(&self, provider: &ProviderId) -> Result<()> {
        for (path, bytes) in &self.scratch {
            let io = |source: std::io::Error| AdapterError::Adapter {
                adapter: provider.clone(),
                message: format!("could not write {}: {source}", path.display()),
            };
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(io)?;
            }
            // blocking: one small write by the launching task, before the CLI
            // that reads the file starts.
            durable::replace(path, bytes, Durability::Atomic).map_err(io)?;
        }
        Ok(())
    }
}
