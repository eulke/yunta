//! Where a checkout stands, read from one `git status`: its commit, its
//! branch, and whether anything in it is uncommitted.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use yunta_core::CommitSha;

use super::{read, read_bytes, GitError};
use crate::process::Supervision;

/// Where a checkout stands, and whether anything in it is uncommitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The commit `HEAD` names; `None` when the status lists none.
    pub head: Option<CommitSha>,
    /// The branch `HEAD` names; `None` on a detached `HEAD`.
    pub branch: Option<String>,
    /// Whether the status lists no entry beyond its headers: nothing
    /// uncommitted outside the paths the call excluded.
    pub clean: bool,
}

/// Where the checkout at `dir` stands and whether it is clean, from one
/// `status --porcelain=v2 --branch`. Each name in `excluding` is a path the
/// answer leaves out, such as the request file a session writes for the
/// engine to read.
pub async fn tree_state(
    dir: &Path,
    excluding: &[&str],
    sup: Supervision<'_>,
) -> Result<Status, GitError> {
    let excluded: Vec<String> = excluding
        .iter()
        .map(|name| format!(":(exclude){name}"))
        .collect();
    let mut args = vec![
        "status",
        "--porcelain=v2",
        "--branch",
        "--untracked-files=normal",
        "--",
        ".",
    ];
    args.extend(excluded.iter().map(String::as_str));
    Ok(read_status(&read(dir, &args, sup).await?))
}

/// What `git status --porcelain=v2 --branch` printed, read.
fn read_status(printed: &str) -> Status {
    let mut head = None;
    let mut branch = None;
    let mut clean = true;
    for line in printed.lines() {
        if let Some(oid) = line.strip_prefix("# branch.oid ") {
            head = oid.parse().ok();
        } else if let Some(named) = line.strip_prefix("# branch.head ") {
            branch = (named != "(detached)").then(|| named.to_string());
        } else if !line.starts_with('#') && !line.is_empty() {
            clean = false;
        }
    }
    Status {
        head,
        branch,
        clean,
    }
}

/// What kind of uncommitted entry `git status --porcelain=v2` reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyKind {
    /// Ordinary tracked entry (`1 <XY> ...`).
    Ordinary {
        index: u8,
        worktree: u8,
        submodule: bool,
        mode_head: String,
        mode_worktree: String,
        head_object: String,
    },
    /// Renamed or copied tracked entry (`2 <XY> ...`).
    RenamedOrCopied,
    /// Unmerged entry (`u <XY> ...`).
    Unmerged,
    /// Untracked path (`? <path>`).
    Untracked,
}

/// One uncommitted entry returned by [`dirty_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyEntry {
    pub kind: DirtyKind,
    pub path: PathBuf,
}

/// Every uncommitted path in `dir` — modified, staged, renamed, unmerged, or
/// untracked — read with `status --porcelain=v2 -z --untracked-files=normal`
/// so non-ASCII paths stay unescaped and repo config cannot hide untracked
/// files.
pub async fn dirty_paths(dir: &Path, sup: Supervision<'_>) -> Result<Vec<PathBuf>, GitError> {
    Ok(dirty_entries(dir, sup)
        .await?
        .into_iter()
        .map(|entry| entry.path)
        .collect())
}

/// Every uncommitted entry in `dir` — its status record kind, modes, `HEAD`
/// object id when ordinary, and unescaped path — from one `status
/// --porcelain=v2 -z --untracked-files=normal`.
pub async fn dirty_entries(dir: &Path, sup: Supervision<'_>) -> Result<Vec<DirtyEntry>, GitError> {
    let bytes = read_bytes(
        dir,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=normal",
            "--",
            ".",
        ],
        sup,
    )
    .await?;
    Ok(parse_dirty_entries(&bytes))
}

/// Parses `status --porcelain=v2 -z` output into structured dirty entries.
fn parse_dirty_entries(bytes: &[u8]) -> Vec<DirtyEntry> {
    let mut entries = Vec::new();
    let mut records = bytes.split(|&byte| byte == 0);
    while let Some(record) = records.next() {
        if let Some(entry) = parse_dirty_record(record, &mut records) {
            entries.push(entry);
        }
    }
    entries
}

fn parse_dirty_record<'a>(
    record: &[u8],
    records: &mut impl Iterator<Item = &'a [u8]>,
) -> Option<DirtyEntry> {
    if record.starts_with(b"1 ") {
        let parts: Vec<&[u8]> = record.splitn(9, |&byte| byte == b' ').collect();
        let [_, xy, sub, mode_head, _, mode_worktree, head_object, _, raw] = parts.as_slice()
        else {
            return None;
        };
        let &[index, worktree] = *xy else {
            return None;
        };
        if raw.is_empty() {
            return None;
        }
        return Some(DirtyEntry {
            kind: DirtyKind::Ordinary {
                index,
                worktree,
                submodule: sub.starts_with(b"S"),
                mode_head: String::from_utf8_lossy(mode_head).into_owned(),
                mode_worktree: String::from_utf8_lossy(mode_worktree).into_owned(),
                head_object: String::from_utf8_lossy(head_object).into_owned(),
            },
            path: PathBuf::from(OsStr::from_bytes(raw)),
        });
    }
    if record.starts_with(b"2 ") {
        let new_path = record.splitn(10, |&byte| byte == b' ').nth(9);
        // A rename/copy record is followed by a separate NUL-terminated origPath.
        records.next();
        let raw = new_path.filter(|raw| !raw.is_empty())?;
        return Some(DirtyEntry {
            kind: DirtyKind::RenamedOrCopied,
            path: PathBuf::from(OsStr::from_bytes(raw)),
        });
    }
    if record.starts_with(b"u ") {
        let raw = record
            .splitn(11, |&byte| byte == b' ')
            .nth(10)
            .filter(|raw| !raw.is_empty())?;
        return Some(DirtyEntry {
            kind: DirtyKind::Unmerged,
            path: PathBuf::from(OsStr::from_bytes(raw)),
        });
    }
    let raw = record.strip_prefix(b"? ").filter(|raw| !raw.is_empty())?;
    Some(DirtyEntry {
        kind: DirtyKind::Untracked,
        path: PathBuf::from(OsStr::from_bytes(raw)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "1111111111111111111111111111111111111111";

    #[test]
    fn a_status_reads_where_a_checkout_stands_and_whether_it_is_clean() {
        let detached = format!("# branch.oid {AT}\n# branch.head (detached)\n");
        let dirty = format!("# branch.oid {AT}\n# branch.head yunta/run/r\n? new.txt\n");

        let detached = read_status(&detached);
        let dirty = read_status(&dirty);

        assert_eq!(detached.head.unwrap().as_str(), AT);
        assert_eq!(detached.branch, None);
        assert!(detached.clean);
        assert_eq!(dirty.branch.as_deref(), Some("yunta/run/r"));
        assert!(!dirty.clean);
    }

    #[test]
    fn dirty_paths_parses_all_porcelain_v2_record_kinds_and_non_ascii() {
        let output = [
            &b"1 .M N... 100644 100644 100644 a b changed.txt\0"[..],
            b"2 R. N... 100644 100644 100644 a b R100 new name.txt\0old name.txt\0",
            b"u UU N... 100644 100644 100644 100644 a b c conflict.txt\0",
            b"? untracked/caf\xc3\xa9.rs\0",
        ]
        .concat();

        let parsed = parse_dirty_entries(&output);
        let paths: Vec<PathBuf> = parsed.iter().map(|entry| entry.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("changed.txt"),
                PathBuf::from("new name.txt"),
                PathBuf::from("conflict.txt"),
                PathBuf::from("untracked/café.rs"),
            ]
        );
        assert_eq!(
            parsed[0].kind,
            DirtyKind::Ordinary {
                index: b'.',
                worktree: b'M',
                submodule: false,
                mode_head: "100644".to_string(),
                mode_worktree: "100644".to_string(),
                head_object: "a".to_string(),
            }
        );
        assert_eq!(parsed[1].kind, DirtyKind::RenamedOrCopied);
        assert_eq!(parsed[2].kind, DirtyKind::Unmerged);
        assert_eq!(parsed[3].kind, DirtyKind::Untracked);
    }
}
