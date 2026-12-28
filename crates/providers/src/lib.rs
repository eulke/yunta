//! Provider declarations and persistent bidirectional protocol drivers.
//!
//! Its map:
//!
//! - `declaration`: Declarative [`declaration::ProviderDeclaration`] profiles bound to the built-in CLI registry.
//! - `binary`: Where a provider's binary is, what of the home it needs to read, and which version is installed.
//! - `launch`: [`launch::resolve_provider`] and [`launch::derive_launch`], the one way a provider CLI's launch is decided and derived.
//! - `model_list`: [`model_list::list_models`], what a CLI says it offers: its models, their effort levels and its default.
//! - `machine`: [`machine::read_machine_settings`], what this machine's managed settings impose on a CLI, and the issue an undeclared base URL among them raises.
//! - `activity`: Redaction, text boundaries and bounded input and result previews for live tools.
//! - `port`: [`port::ProviderRuntime`], [`port::Session`], [`port::SessionEvent`], [`port::PolicyBroker`], and error classification.
//! - `question`: Asking a CLI something it answers without a turn, under the launch of a session.
//! - `quota`: What a CLI says is left of a person's plan, in its sessions and when [`quota::read_quota`] asks it.
//! - `skills`: Session-scoped skill materialization (`loads: run`) and symlink-safe write-target checks.
//! - `claude`: Persistent Claude Code `stream-json` control protocol driver.
//! - `codex`: Persistent Codex `app-server --stdio` JSON-RPC driver.
//! - `codex_config`: Pure Codex `config.toml` allowlist projection and the login store a person's config names.
//! - `acp`: Persistent ACP JSON-RPC 2.0 driver (Antigravity and compatible agents) with zero `fs`/`terminal` client capabilities.
//! - `probe`: The commands `provider.probe` runs: the CLI started inside the sandbox, its handshake, its offline login status, and a managed credential helper whose output is never kept.
//! - `tally`: What the requests of one turn add up to, by the model that answered each.
//! - `transport`: Shared bounded stdio NDJSON transport, typed JSON-RPC 2.0 client, stderr tail capture, and watchdog wiring.

pub mod acp;
mod activity;
pub mod binary;
pub mod claude;
pub mod codex;
pub mod codex_config;
pub mod declaration;
pub mod launch;
pub mod machine;
pub mod model_list;
pub mod port;
pub mod probe;
mod question;
pub mod quota;
pub mod skills;
mod tally;
mod transport;

use crate::acp::AcpDriver;
use crate::claude::ClaudeControlDriver;
use crate::codex::CodexAppServerDriver;
use crate::declaration::ProviderKind;
use crate::port::ProviderRuntime;

/// The whole of `file` when it holds at most `max` bytes, or `None` when it holds more: a file
/// read outside the sandbox is read no further than one byte past its bound.
pub(crate) fn read_at_most(file: std::fs::File, max: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;

    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= max).then_some(bytes))
}

/// Constructs the built-in [`ProviderRuntime`] driver for `kind`.
pub fn driver_for_kind(kind: ProviderKind) -> Box<dyn ProviderRuntime> {
    match kind {
        ProviderKind::Claude => Box::new(ClaudeControlDriver),
        ProviderKind::Codex => Box::new(CodexAppServerDriver),
        ProviderKind::Acp => Box::new(AcpDriver),
    }
}
