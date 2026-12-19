//! Pre-session hardlink alias verification over protected paths rooted inside
//! writable directories.
//!
//! Because OS confinement rules are path-based, a pre-existing hard link inside
//! a writable path pointing to a protected file would allow writing through the
//! alternate name. Before starting any session, `wrap_command` scopes this check
//! strictly to protected paths under `tree` or `writable` roots and rejects any
//! regular file outside `.git/objects` with `nlink > 1`.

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
            if std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_symlink()) {
                // In-tree symlinks (such as `CLAUDE.md -> notes.md`) must still have their
                // canonical target checked for hardlink aliases (`nlink > 1`).
                if let Ok(target) = std::fs::canonicalize(root) {
                    check_path(&target)?;
                }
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

    let mut it = walkdir::WalkDir::new(path).follow_links(false).into_iter();
    while let Some(entry_res) = it.next() {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                if err
                    .io_error()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                {
                    continue;
                }
                return Err(SandboxError::Io(
                    err.into_io_error()
                        .unwrap_or_else(|| std::io::Error::other("walkdir error")),
                ));
            }
        };

        // Git packs/loose objects legitimately share hardlinks across clones.
        if is_git_objects_path(entry.path()) {
            if entry.file_type().is_dir() {
                it.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_symlink() || !entry.file_type().is_file() {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(err) => {
                if err
                    .io_error()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                {
                    continue;
                }
                return Err(SandboxError::Io(err.into_io_error().unwrap_or_else(|| {
                    std::io::Error::other("walkdir metadata error")
                })));
            }
        };
        let nlink = meta.nlink();
        if nlink > 1 {
            return Err(SandboxError::HardlinkAlias {
                path: entry.path().to_path_buf(),
                nlink,
            });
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn verify_no_hardlink_aliases_catches_hardlinked_target_of_in_tree_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("notes.md");
        let alias = tmp.path().join("alias.md");
        let link = tmp.path().join("CLAUDE.md");
        std::fs::write(&target, "protected").expect("write");
        std::fs::hard_link(&target, &alias).expect("hard link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let err = verify_no_hardlink_aliases(&[link])
            .expect_err("symlinked protected file pointing to hardlinked target must fail");
        assert!(matches!(err, SandboxError::HardlinkAlias { nlink: 2, .. }));
    }
}
