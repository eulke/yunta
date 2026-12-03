//! Linux `bwrap` (bubblewrap) argument builder, discovery, and command wrapping.

use std::path::{Path, PathBuf};

use yunta_core::process::SearchPath;

use crate::{SandboxError, SandboxPolicy};

/// Fallback locations checked when the caller passes an empty [`SearchPath`].
const STANDARD_BWRAP_PATHS: &[&str] = &["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"];

/// Locates `bwrap` on `search_path`, checking standard system paths only when
/// `search_path` is empty.
pub fn find_bwrap(search_path: &SearchPath) -> Option<PathBuf> {
    if let Some(found) = search_path.find(Path::new("bwrap")) {
        return Some(found);
    }
    if search_path.is_empty() {
        return STANDARD_BWRAP_PATHS
            .iter()
            .map(Path::new)
            .find(|candidate| candidate.is_file())
            .map(Path::to_path_buf);
    }
    None
}

/// Builds the `bwrap` CLI arguments for `policy`, ending with `-- <program> <args...>`.
pub fn bwrap_args(policy: &SandboxPolicy, program: &Path, args: &[String]) -> Vec<String> {
    bwrap_args_with_net(
        policy,
        program,
        args,
        !policy.network() && !policy.allow_loopback(),
    )
}

/// Builds the `bwrap` CLI arguments for `policy` with explicit network
/// namespace unsharing (`unshare_net`), ending with `-- <program> <args...>`.
pub fn bwrap_args_with_net(
    policy: &SandboxPolicy,
    program: &Path,
    args: &[String],
    unshare_net: bool,
) -> Vec<String> {
    if !policy.is_confined() {
        let mut plain = Vec::with_capacity(args.len() + 1);
        plain.push(program.display().to_string());
        plain.extend(args.iter().cloned());
        return plain;
    }
    let mut bwrap = vec![
        "--unshare-user".to_string(),
        "--ro-bind".to_string(),
        "/".to_string(),
        "/".to_string(),
        "--dev-bind".to_string(),
        "/dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
    ];
    append_writable_binds(&mut bwrap, policy);
    append_ancestor_binds(&mut bwrap, policy);
    append_readonly_binds(&mut bwrap, policy);
    if unshare_net {
        bwrap.push("--unshare-net".to_string());
    }
    // Keep descendants in the caller's process group (`process_group(0)`) so `killpg`
    // terminates grandchildren instead of `--new-session` detaching them into a new group.
    bwrap.push("--die-with-parent".to_string());
    bwrap.push("--".to_string());
    bwrap.push(program.display().to_string());
    bwrap.extend(args.iter().cloned());
    bwrap
}

/// Wraps `program` and `args` in `bwrap` found via `search_path`.
pub fn wrap_parts(
    policy: &SandboxPolicy,
    program: &Path,
    args: &[String],
    search_path: &SearchPath,
) -> Result<(PathBuf, Vec<String>), SandboxError> {
    wrap_parts_with_net(
        policy,
        program,
        args,
        search_path,
        !policy.network() && !policy.allow_loopback(),
    )
}

/// Wraps `program` and `args` in `bwrap` found via `search_path`, controlling
/// whether `--unshare-net` is included.
pub fn wrap_parts_with_net(
    policy: &SandboxPolicy,
    program: &Path,
    args: &[String],
    search_path: &SearchPath,
    unshare_net: bool,
) -> Result<(PathBuf, Vec<String>), SandboxError> {
    let bin = find_bwrap(search_path).ok_or_else(|| SandboxError::Unavailable {
        detail: "`bwrap` (bubblewrap) was not found".to_string(),
    })?;
    Ok((bin, bwrap_args_with_net(policy, program, args, unshare_net)))
}

fn append_writable_binds(bwrap: &mut Vec<String>, policy: &SandboxPolicy) {
    for path in policy.writable_dirs().iter().chain(policy.writable_files()) {
        if path.exists() {
            let s = path.display().to_string();
            bwrap.push("--bind".to_string());
            bwrap.push(s.clone());
            bwrap.push(s);
        }
    }
}

fn append_ancestor_binds(bwrap: &mut Vec<String>, policy: &SandboxPolicy) {
    if !policy.writes_worktree() {
        return;
    }
    // Bind existing non-symlink ancestor directories shallow-to-deep before
    // `--ro-bind` denies so Linux VFS treats each ancestor as an active
    // writable mountpoint: sibling files stay writable while `rename`/`rmdir`
    // of the ancestor fails with `EBUSY` instead of moving protected submounts.
    let mut ancestors: Vec<PathBuf> = Vec::new();
    for path in policy.denied_ancestors() {
        if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir()) {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(path) else {
            continue;
        };
        if canon == policy.cwd()
            || !canon.starts_with(policy.cwd())
            || policy.writable_dirs().contains(&canon)
            || policy.denied_trees().contains(&canon)
            || policy.denied_files().contains(&canon)
        {
            continue;
        }
        if !ancestors.contains(&canon) {
            ancestors.push(canon);
        }
    }
    ancestors.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });
    for ancestor in ancestors {
        let s = ancestor.display().to_string();
        bwrap.push("--bind".to_string());
        bwrap.push(s.clone());
        bwrap.push(s);
    }
}

fn append_readonly_binds(bwrap: &mut Vec<String>, policy: &SandboxPolicy) {
    if !policy.writes_worktree() && policy.cwd().exists() {
        let s = policy.cwd().display().to_string();
        bwrap.push("--ro-bind".to_string());
        bwrap.push(s.clone());
        bwrap.push(s);
    }
    // Linux bind mounts require an existing mountpoint inode on disk: mounting a
    // placeholder over a missing subpath inside a writable `--bind` checkout
    // mutates the host checkout by creating empty directories or files, and
    // `--ro-bind /dev/null` on a file target fails with EACCES. Absent
    // protected paths are enforced by `PolicyBroker` and post-turn trespass
    // checks instead. Also never `--ro-bind` `denied_ancestors` here because
    // `--ro-bind` applies recursively to directories and would freeze `.agents/`.
    for path in policy.denied_trees().iter().chain(policy.denied_files()) {
        if path.exists() {
            let s = path.display().to_string();
            bwrap.push("--ro-bind".to_string());
            bwrap.push(s.clone());
            bwrap.push(s);
        }
    }
}
