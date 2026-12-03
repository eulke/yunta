//! Maps [`PermissionProfile`] and [`Confinement`] onto `claude` CLI flags
//! (`--tools`, `--permission-mode default`, `--permission-prompt-tool stdio`,
//! and `--settings`).
//!
//! Passing `--permission-mode default` with `--permission-prompt-tool stdio`
//! routes mutating file tools and shell commands through `can_use_tool` to
//! [`PolicyBroker`](yunta_core::port::PolicyBroker) instead of auto-approving
//! edits locally.

use std::path::{Path, PathBuf};

use yunta_core::port::PermissionProfile;
use yunta_core::{temp_dirs, Commands, Confinement, Unbuildable};

/// The built-in tools a profile allows; `None` leaves the CLI's whole tool set available.
pub(super) fn tools(profile: PermissionProfile, has_declared_files: bool) -> Option<&'static str> {
    match profile {
        PermissionProfile::ReadOnly if has_declared_files => {
            Some("Read,Grep,Glob,WebFetch,WebSearch,Bash,Write,Edit")
        }
        PermissionProfile::ReadOnly => Some("Read,Grep,Glob,WebFetch,WebSearch,Bash"),
        PermissionProfile::Edit => Some("Read,Grep,Glob,Bash,Edit,Write,MultiEdit,NotebookEdit"),
        PermissionProfile::Full => None,
    }
}

/// The CLI's `sandbox` setting for a session's commands under `conf`: `None`
/// only when commands run unconfined with an open network.
pub(super) fn settings(
    conf: &Confinement,
    cwd: &Path,
) -> Result<Option<serde_json::Value>, Unbuildable> {
    if conf.commands == Commands::Unconfined {
        return if conf.network {
            Ok(None)
        } else {
            Err(Unbuildable::NetworkUnclosable)
        };
    }
    let network = if conf.network {
        serde_json::json!({ "allowLocalBinding": true, "allowedDomains": ["*"] })
    } else {
        serde_json::json!({})
    };
    let mut deny = conf.protected_trees(cwd);
    if !conf.writes_worktree() {
        deny.push(cwd.to_path_buf());
    }
    let allow: Vec<PathBuf> = conf.roots.iter().cloned().chain(temp_dirs()).collect();
    Ok(Some(serde_json::json!({
        "enabled": true,
        "failIfUnavailable": true,
        "allowUnsandboxedCommands": false,
        "network": network,
        "filesystem": { "allowWrite": allow, "denyWrite": deny },
    })))
}

/// Permission flags for `claude`: optional `--tools`, plus `--permission-mode
/// default` and `--permission-prompt-tool stdio`.
pub(super) fn permission_args(profile: PermissionProfile, has_declared_files: bool) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(tools) = tools(profile, has_declared_files) {
        args.push("--tools".to_string());
        args.push(tools.to_string());
    }
    args.push("--permission-mode".to_string());
    args.push("default".to_string());
    args.push("--permission-prompt-tool".to_string());
    args.push("stdio".to_string());
    args
}
