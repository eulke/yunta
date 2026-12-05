//! A pack's tree, walked once ([`PackTree`]): every regular file under the pack's own
//! directory, `.git` passed over, and a symbolic link anywhere in it refused, by the entry's
//! own metadata, so a link to a directory is refused as a link to a file is. Whatever reads a
//! pack before a person confirms it reads through the tree walked: the audit, the roles a
//! setup proposes from it, and the vendoring that copies its files. A read stays inside the
//! pack's directory by its path's own parts, and the walk found no link there, so nothing of
//! a pack is read through a link or from outside it.
//!
//! Not the catalog's reading of the packs a repository vendors, which their content hash
//! holds to what was walked as each was installed.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Maximum number of regular files permitted inside a single pack tree.
pub const MAX_PACK_FILES: usize = 4_096;

/// Maximum byte size permitted for any individual file in a pack tree.
pub const MAX_PACK_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum cumulative byte size permitted across all files in a pack tree.
pub const MAX_PACK_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// A pack's directory and every regular file in it, walked once and found to hold no
/// symbolic link, hardlink, special file, or size limit violation. Not the directory alone,
/// which a link inside could lead out of.
#[derive(Debug, Clone)]
pub struct PackTree {
    root: PathBuf,
    /// Each file, by its path under `root`, in order.
    files: BTreeSet<PathBuf>,
}

/// Why a pack's tree could not be walked: a symbolic link, hardlink, special file,
/// limit violation, or an entry the disk would not read.
#[derive(Debug, thiserror::Error)]
pub enum PackWalkError {
    #[error("`{}` is a symbolic link", link.display())]
    Link { link: PathBuf },
    #[error("`{}` has {nlink} hardlinks", path.display())]
    Hardlink { path: PathBuf, nlink: u64 },
    #[error("`{}` is not a regular file", path.display())]
    SpecialFile { path: PathBuf },
    #[error("pack holds {found} files, exceeding the limit of {max}")]
    TooManyFiles { max: usize, found: usize },
    #[error("`{}` is {found} bytes, exceeding the single-file limit of {max} bytes", path.display())]
    FileTooLarge { path: PathBuf, max: u64, found: u64 },
    #[error("pack totals {found} bytes, exceeding the limit of {max} bytes")]
    TotalTooLarge { max: u64, found: u64 },
    #[error("failed to read `{}`: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl PackTree {
    /// The tree under `root`, a pack's own directory: every regular file in it, `.git`
    /// passed over; refused at the first symbolic link, hardlink, special file, or limit
    /// violation, never following links.
    pub fn walk(root: &Path) -> Result<PackTree, PackWalkError> {
        // blocking: verify the pack root itself is not a symbolic link before reading it.
        let root_meta = std::fs::symlink_metadata(root).map_err(|source| PackWalkError::Read {
            path: root.to_path_buf(),
            source,
        })?;
        if root_meta.file_type().is_symlink() {
            return Err(PackWalkError::Link {
                link: root.to_path_buf(),
            });
        }
        let mut budget = WalkBudget::default();
        collect(root, root, &mut budget)?;
        Ok(PackTree {
            root: root.to_path_buf(),
            files: budget.files,
        })
    }

    /// The pack's directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Each regular file of the pack, by its path under its directory, in order.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(PathBuf::as_path)
    }

    /// The text of the file at `path` under the pack's directory, its parts read as written:
    /// one that leaves the directory, or reaches into its `.git`, is no file of the pack and
    /// is not read. What the disk answers for any other path is its answer, a path the pack
    /// does not hold among it.
    pub fn read(&self, path: &Path) -> std::io::Result<String> {
        let Some(inside) = inside(path) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                NotOfThePack,
            ));
        };
        // blocking: one file of a pack, read as it is audited or proposed from, before a
        // person confirms it; no run waits on it.
        std::fs::read_to_string(self.root.join(inside))
    }
}

/// A path that leaves a pack's directory, or reaches into its `.git`: none of its files.
#[derive(Debug, thiserror::Error)]
#[error("not a file of the pack: it leaves the pack's directory")]
struct NotOfThePack;

/// `path` as a path under a pack's directory, its `.` parts dropped and each `..` taking
/// back the part before it; none where it leaves the directory, starts at a root, or passes
/// through `.git`, which the walk passes over.
fn inside(path: &Path) -> Option<PathBuf> {
    let mut inside = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) if name == ".git" => return None,
            Component::Normal(name) => inside.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !inside.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(inside)
}

#[derive(Default)]
struct WalkBudget {
    files: BTreeSet<PathBuf>,
    total_bytes: u64,
}

impl WalkBudget {
    fn record_file(
        &mut self,
        under: PathBuf,
        metadata: &fs::Metadata,
    ) -> Result<(), PackWalkError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let nlink = metadata.nlink();
            if nlink > 1 {
                return Err(PackWalkError::Hardlink { path: under, nlink });
            }
        }
        let len = metadata.len();
        if len > MAX_PACK_FILE_BYTES {
            return Err(PackWalkError::FileTooLarge {
                path: under,
                max: MAX_PACK_FILE_BYTES,
                found: len,
            });
        }
        if self.files.len() >= MAX_PACK_FILES {
            return Err(PackWalkError::TooManyFiles {
                max: MAX_PACK_FILES,
                found: self.files.len() + 1,
            });
        }
        let next_total = self
            .total_bytes
            .checked_add(len)
            .ok_or(PackWalkError::TotalTooLarge {
                max: MAX_PACK_TOTAL_BYTES,
                found: u64::MAX,
            })?;
        if next_total > MAX_PACK_TOTAL_BYTES {
            return Err(PackWalkError::TotalTooLarge {
                max: MAX_PACK_TOTAL_BYTES,
                found: next_total,
            });
        }
        self.total_bytes = next_total;
        self.files.insert(under);
        Ok(())
    }
}

/// Every regular file under `dir`, by its path under `root`, put in `budget`; `.git` passed
/// over and symlinks, hardlinks, special files, or oversized trees refused.
fn collect(root: &Path, dir: &Path, budget: &mut WalkBudget) -> Result<(), PackWalkError> {
    let unread = |path: &Path| {
        let path = path.to_path_buf();
        move |source| PackWalkError::Read { path, source }
    };
    // blocking: a pack's few directories, walked once as it is fetched or hashed; no run
    // waits on it.
    let entries = std::fs::read_dir(dir).map_err(unread(dir))?;
    for entry in entries {
        let path = entry.map_err(unread(dir))?.path();
        if path.file_name().is_some_and(|name| name == ".git") {
            continue;
        }
        // blocking: each entry's own metadata, which tells a link without following it.
        let metadata = std::fs::symlink_metadata(&path).map_err(unread(&path))?;
        let under = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        if metadata.file_type().is_symlink() {
            return Err(PackWalkError::Link { link: under });
        }
        if metadata.is_dir() {
            collect(root, &path, budget)?;
        } else if !metadata.is_file() {
            return Err(PackWalkError::SpecialFile { path: under });
        } else {
            budget.record_file(under, &metadata)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{inside, PackTree, PackWalkError};

    /// A path is read under the pack's directory by its own parts: `.` and a `..` that stays
    /// inside are taken as written; one that climbs out, starts at a root or reaches into
    /// `.git` is no file of the pack.
    #[test]
    fn a_path_is_inside_the_pack_by_its_own_parts() {
        let read = |path: &str| inside(Path::new(path));
        assert_eq!(
            read("workflows/../prompts/./review.md"),
            Some(PathBuf::from("prompts/review.md"))
        );
        assert_eq!(read("workflows/../../secret"), None);
        assert_eq!(read("/etc/passwd"), None);
        assert_eq!(read("workflows/.git/config"), None);
    }

    /// A link anywhere in the tree refuses the walk, by its path under the pack, whatever it
    /// points at; the files are listed by their paths under it, `.git` passed over.
    #[test]
    fn a_link_anywhere_in_the_tree_refuses_the_walk() {
        let pack = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(pack.path().join("workflows")).unwrap();
        std::fs::create_dir_all(pack.path().join(".git")).unwrap();
        std::fs::write(pack.path().join(".git/config"), "").unwrap();
        std::fs::write(pack.path().join("pack.yaml"), "name: a\n").unwrap();
        std::fs::write(pack.path().join("workflows/a.yaml"), "name: a\n").unwrap();

        let tree = PackTree::walk(pack.path()).unwrap();
        let files: Vec<&Path> = tree.files().collect();
        assert_eq!(
            files,
            [Path::new("pack.yaml"), Path::new("workflows/a.yaml")]
        );

        let elsewhere = tempfile::tempdir().unwrap();
        let link = pack.path().join("workflows/linked");
        std::os::unix::fs::symlink(elsewhere.path(), link).unwrap();
        let refused = PackTree::walk(pack.path());
        assert!(
            matches!(&refused, Err(PackWalkError::Link { link }) if link == Path::new("workflows/linked")),
            "{refused:?}"
        );
    }

    #[test]
    fn hardlinks_and_special_files_refuse_the_walk() {
        let pack = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(pack.path().join("sub")).unwrap();
        std::fs::write(pack.path().join("pack.yaml"), "name: a\n").unwrap();
        assert!(PackTree::walk(pack.path()).is_ok());

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "top secret").unwrap();
        std::fs::hard_link(&secret, pack.path().join("sub/leak.txt")).unwrap();
        let refused = PackTree::walk(pack.path());
        assert!(
            matches!(&refused, Err(PackWalkError::Hardlink { path, .. }) if path == Path::new("sub/leak.txt"))
        );
        std::fs::remove_file(pack.path().join("sub/leak.txt")).unwrap();

        let fifo = pack.path().join("sub/pipe");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let refused = PackTree::walk(pack.path());
        assert!(
            matches!(&refused, Err(PackWalkError::SpecialFile { path }) if path == Path::new("sub/pipe"))
        );
    }

    #[test]
    fn file_and_total_size_limits_refuse_the_walk() {
        let pack = tempfile::tempdir().unwrap();
        let big = pack.path().join("big.bin");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(super::MAX_PACK_FILE_BYTES + 1)
            .unwrap();
        let refused = PackTree::walk(pack.path());
        assert!(
            matches!(&refused, Err(PackWalkError::FileTooLarge { path, .. }) if path == Path::new("big.bin"))
        );
        std::fs::remove_file(&big).unwrap();

        for i in 0..5 {
            let chunk = pack.path().join(format!("chunk_{i}.bin"));
            std::fs::File::create(&chunk)
                .unwrap()
                .set_len(super::MAX_PACK_FILE_BYTES)
                .unwrap();
        }
        assert!(matches!(
            PackTree::walk(pack.path()),
            Err(PackWalkError::TotalTooLarge { .. })
        ));
    }

    #[test]
    fn too_many_files_refuses_the_walk() {
        let pack = tempfile::tempdir().unwrap();
        for i in 0..=super::MAX_PACK_FILES {
            std::fs::write(pack.path().join(format!("f_{i}")), b"").unwrap();
        }
        let refused = PackTree::walk(pack.path());
        assert!(
            matches!(&refused, Err(PackWalkError::TooManyFiles { max, .. }) if *max == super::MAX_PACK_FILES),
            "{refused:?}"
        );
    }
}
