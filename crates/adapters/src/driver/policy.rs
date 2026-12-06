//! Shared write-target verification and [`PolicyBroker`] enforcement helpers
//! used across persistent protocol drivers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use yunta_core::port::policy_broker::{resolve_canonical_with_suffix, ResolvedTarget};
use yunta_core::port::{PolicyBroker, WriteDecision};
use yunta_core::protected::is_register;
use yunta_core::{Confinement, SessionId};

/// Resolves and verifies that `path` is a safe, non-symlink write target within
/// `confinement` and outside protected trees and the git register.
pub(super) fn verify_write_target(
    cwd: &Path,
    confinement: &Confinement,
    path: &Path,
) -> std::result::Result<PathBuf, String> {
    let resolved = ResolvedTarget::resolve(cwd, path)
        .map_err(|e| format!("cannot resolve write path: {e}"))?;
    if resolved.target_is_symlink {
        return Err(format!(
            "refusing write through symlink: {}",
            path.display()
        ));
    }
    if resolved.symlink_before_parent_dir {
        return Err(format!(
            "refusing write traversing parent after symlink: {}",
            path.display()
        ));
    }
    if resolved.escaped_cwd(cwd) {
        return Err(format!("write path escapes worktree: {}", path.display()));
    }
    check_target_confinement(confinement, path, &resolved)
}

fn check_target_confinement(
    confinement: &Confinement,
    path: &Path,
    resolved: &ResolvedTarget,
) -> std::result::Result<PathBuf, String> {
    if let Some(canon_reg) = confinement
        .git_register
        .as_deref()
        .and_then(|reg| resolve_canonical_with_suffix(reg).ok())
    {
        if resolved.canonical.starts_with(&canon_reg) {
            return Err(format!(
                "write path `{}` targets git register",
                path.display()
            ));
        }
    }
    if let Ok(rel) = resolved.canonical.strip_prefix(&resolved.canonical_cwd) {
        if !confinement.writes_worktree() {
            return Err(format!(
                "write path disallowed in read-only confinement: {}",
                path.display()
            ));
        }
        if confinement.protected.reason_of(rel).is_some() {
            return Err(format!("write path `{}` is protected", rel.display()));
        }
        if is_register(rel) {
            return Err(format!(
                "write path `{}` targets git register",
                rel.display()
            ));
        }
        return Ok(resolved.canonical.clone());
    }
    let in_root = confinement
        .roots
        .iter()
        .filter_map(|root| resolve_canonical_with_suffix(root).ok())
        .any(|root| resolved.canonical.starts_with(&root));
    if !in_root {
        return Err(format!(
            "write path outside session confinement: {}",
            path.display()
        ));
    }
    Ok(resolved.canonical.clone())
}

/// Authorizes `paths` through `broker` first (so refusals are logged in the run
/// log) and then verifies every path against [`verify_write_target`], returning
/// the first denial reason if rejected.
pub(super) async fn authorize_write_paths_checked(
    session_id: &SessionId,
    cwd: &Path,
    confinement: &Confinement,
    broker: &Arc<dyn PolicyBroker>,
    paths: &[PathBuf],
) -> std::result::Result<(), String> {
    if paths.is_empty() || paths.iter().any(|path| path.as_os_str().is_empty()) {
        return Err("missing write target paths".to_string());
    }
    if let WriteDecision::Deny { reason } = broker.authorize_write(session_id, paths).await {
        return Err(reason);
    }
    for path in paths {
        verify_write_target(cwd, confinement, path)?;
    }
    Ok(())
}

/// Boolean convenience wrapper around [`authorize_write_paths_checked`].
pub(super) async fn authorize_write_paths(
    session_id: &SessionId,
    cwd: &Path,
    confinement: &Confinement,
    broker: &Arc<dyn PolicyBroker>,
    paths: &[PathBuf],
) -> bool {
    authorize_write_paths_checked(session_id, cwd, confinement, broker, paths)
        .await
        .is_ok()
}
