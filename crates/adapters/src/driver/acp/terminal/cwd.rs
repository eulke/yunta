//! Worktree-confined working directory resolution for ACP terminal commands.

use std::path::{Path, PathBuf};

use yunta_core::fence::lexical_absolute;
use yunta_core::port::policy_broker::{resolve_canonical_with_suffix, ResolvedTarget};
use yunta_core::{Commands, Confinement};

use super::super::wire::ERR_POLICY_DENIED;

/// Resolves `raw_cwd` against `ctx_cwd` and enforces `confinement` when
/// commands are confined.
pub(in crate::driver::acp) fn resolve_terminal_cwd(
    ctx_cwd: &Path,
    confinement: &Confinement,
    raw_cwd: Option<&str>,
) -> std::result::Result<PathBuf, (i64, String)> {
    let Some(raw) = raw_cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(ctx_cwd.to_path_buf());
    };
    let raw_path = Path::new(raw);
    if confinement.commands == Commands::Unconfined {
        return Ok(lexical_absolute(ctx_cwd, raw_path));
    }
    let resolved = ResolvedTarget::resolve(ctx_cwd, raw_path).map_err(|e| {
        (
            ERR_POLICY_DENIED,
            format!("cannot resolve terminal cwd: {e}"),
        )
    })?;
    if resolved.target_is_symlink {
        return Err((
            ERR_POLICY_DENIED,
            format!("refusing terminal cwd through symlink: {raw}"),
        ));
    }
    if resolved.symlink_before_parent_dir {
        return Err((
            ERR_POLICY_DENIED,
            format!("refusing terminal cwd traversing parent after symlink: {raw}"),
        ));
    }
    if resolved.escaped_cwd(ctx_cwd) {
        return Err((
            ERR_POLICY_DENIED,
            format!("terminal cwd escapes worktree: {raw}"),
        ));
    }
    let in_cwd = resolved.canonical.starts_with(&resolved.canonical_cwd);
    let in_root = confinement
        .roots
        .iter()
        .filter_map(|root| resolve_canonical_with_suffix(root).ok())
        .any(|root| resolved.canonical.starts_with(&root));
    if !in_cwd && !in_root {
        return Err((
            ERR_POLICY_DENIED,
            format!("terminal cwd outside session confinement: {raw}"),
        ));
    }
    Ok(resolved.canonical)
}
