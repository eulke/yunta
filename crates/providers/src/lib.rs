//! Provider declarations and persistent bidirectional protocol drivers.
//!
//! Its map:
//!
//! - `declaration`: Declarative [`declaration::ProviderDeclaration`] profiles bound to the built-in CLI registry.
//! - `discovery`: Confined Codex model catalog discovery, passive ACP/Claude model caches, and provider binary canonicalization.
//! - `port`: [`port::ProviderRuntime`], [`port::Session`], [`port::SessionEvent`], [`port::PolicyBroker`], and error classification.
//! - `skills`: Session-scoped skill materialization (`loads: run`) and symlink-safe write-target checks.
//! - `claude`: Persistent Claude Code `stream-json` control protocol driver.
//! - `codex`: Persistent Codex `app-server --stdio` JSON-RPC driver.
//! - `codex_config`: Pure Codex `config.toml` allowlist projection and Mode B CLI override neutralization.
//! - `acp`: Persistent ACP JSON-RPC 2.0 driver (Antigravity and compatible agents) with zero `fs`/`terminal` client capabilities.
//! - `probe`: Confined zero-token session readiness probes (`provider.probe`) for Codex, Claude, and ACP CLIs.
//! - `transport`: Shared bounded stdio NDJSON transport, typed JSON-RPC 2.0 client, stderr tail capture, and watchdog wiring.

pub mod acp;
pub mod claude;
pub mod codex;
pub mod codex_config;
pub mod declaration;
pub mod discovery;
pub mod port;
pub mod probe;
pub mod skills;
mod transport;

use crate::acp::AcpDriver;
use crate::claude::ClaudeControlDriver;
use crate::codex::CodexAppServerDriver;
use crate::declaration::ProviderKind;
use crate::port::ProviderRuntime;

/// Constructs the built-in [`ProviderRuntime`] driver for `kind`.
pub fn driver_for_kind(kind: ProviderKind) -> Box<dyn ProviderRuntime> {
    match kind {
        ProviderKind::Claude => Box::new(ClaudeControlDriver),
        ProviderKind::Codex => Box::new(CodexAppServerDriver),
        ProviderKind::Acp => Box::new(AcpDriver),
    }
}
