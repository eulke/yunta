//! `providers.claude-code.settings`: the CLI-specific settings this
//! provider reads. `sandbox` is the mode the `Edit` profile's commands run
//! under — `workspace-write` unless a team narrows it to `read-only` or
//! widens it to `danger-full-access`, the same modes and the same key as
//! the `codex` provider's. Any other key is an unknown setting, reported by
//! `probe()`.

use serde::Deserialize;
use yunta_core::{EditSandbox, ProviderConfig, ProviderId, Result};

use crate::session::typed_settings;

/// The keys this provider reads. A key outside them is an unknown setting.
pub(crate) const KNOWN: &[&str] = &["sandbox"];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClaudeSettings {
    #[serde(default)]
    pub sandbox: Option<EditSandbox>,
}

impl ClaudeSettings {
    pub(super) fn read(id: &ProviderId, config: &ProviderConfig) -> Result<Self> {
        typed_settings(id, config.settings.as_ref(), KNOWN)
    }
}
