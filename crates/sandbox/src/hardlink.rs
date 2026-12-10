//! Pre-session hardlink alias verification over protected paths.
//!
//! Because OS confinement rules are path-based, a pre-existing hard link inside
//! a writable path pointing to a protected file would allow writing through the
//! alternate name. Before starting any session, Yunta checks that no protected
//! file outside `.git/objects` has `nlink > 1`.

use std::path::{Path, PathBuf};

use crate::confinement::SandboxError;

/// Verifies that no regular file under `protected` (excluding `.git/objects`)
/// has more than one hard link (`nlink > 1`).
pub fn verify_no_hardlink_aliases(protected: &[PathBuf]) -> Result<(), SandboxError> {
    #[cfg(unix)]
    {
        for root in protected {
            if !root.exists() {
                continue;
            }
            check_path(root)?;
        }
    }
    #[cfg(not(unix))]
    {
        drop(protected);
    }
    Ok(())
}

#[cfg(unix)]
fn check_path(path: &Path) -> Result<(), SandboxError> {
    use std::os::unix::fs::MetadataExt;

    // Git packs/loose objects legitimately share hardlinks across clones.
    if is_git_objects_path(path) {
        return Ok(());
    }

    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(SandboxError::Io(err)),
    };

    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_file() {
        let nlink = meta.nlink();
        if nlink > 1 {
            return Err(SandboxError::HardlinkAlias {
                path: path.to_path_buf(),
                nlink,
            });
        }
        return Ok(());
    }
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let child = entry?.path();
            check_path(&child)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_git_objects_path(path: &Path) -> bool {
    let mut prev_git = false;
    for comp in path.components() {
        let name = comp.as_os_str();
        if prev_git && name == "objects" {
            return true;
        }
        prev_git = name == ".git";
    }
    false
}
