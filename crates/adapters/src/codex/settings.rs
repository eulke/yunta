//! `providers.codex.settings`: the CLI-specific settings this
//! provider reads. `sandbox` is the mode the `Edit` profile runs under —
//! `workspace-write` unless a team narrows it to `read-only` or widens it
//! to `danger-full-access`; `ReadOnly` and `Full` map to their own modes
//! regardless. Any other key is an unknown setting, reported by
//! `probe()`.

use serde::Deserialize;
use yunta_core::{EditSandbox, ProviderConfig, ProviderId, Result};

use crate::session::typed_settings;

/// The keys `settings` may carry for this CLI.
pub(crate) const KNOWN: &[&str] = &["sandbox"];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CodexSettings {
    #[serde(default)]
    pub sandbox: Option<EditSandbox>,
}

impl CodexSettings {
    pub(super) fn read(id: &ProviderId, config: &ProviderConfig) -> Result<Self> {
        typed_settings(id, config.settings.as_ref(), KNOWN)
    }
}
