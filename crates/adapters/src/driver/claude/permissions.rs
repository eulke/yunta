//! Maps [`PermissionProfile`] onto `claude` CLI flags (`--tools`,
//! `--permission-mode default`, and `--permission-prompt-tool stdio`).
//!
//! Passing `--permission-mode default` with `--permission-prompt-tool stdio`
//! routes mutating file tools and shell commands through `can_use_tool` to
//! [`PolicyBroker`](yunta_core::port::PolicyBroker) instead of auto-approving
//! edits locally.

use yunta_core::port::PermissionProfile;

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
