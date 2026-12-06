//! Capturing the tree a run or a unit works in, as git hashes it: through an
//! ephemeral private index that never touches the checkout's own, and the tree
//! a checkout's `HEAD` names. The ignored paths a project protects belong to
//! the tree a close judges: a capture stages them, a commit never holds them,
//! and a checkout given back removes them.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use yunta_core::protected::Pathspecs;
use yunta_core::{InvalidId, TreeId};

use super::{git, Effect, WorktreeError};
use crate::process::Supervision;

/// The tree `cwd` stands at right now, as the starting point a later
/// audit measures against.
///
/// Captured through an ephemeral index (`GIT_INDEX_FILE` inside a fresh
/// temporary directory outside `cwd`), never the repository's `.git/index`:
/// a sibling unit working in the same checkout at the same moment must not
/// find this call holding `.git/index`, and this call must not see half of
/// what that sibling was mid-way through staging.
///
/// What git ignores under `covered`, the protected paths, is part of the
/// tree all the same, so it is staged too.
pub async fn capture_tree(
    cwd: &Path,
    covered: &Pathspecs,
    supervision: Supervision<'_>,
) -> Result<TreeId, WorktreeError> {
    let staging = tempfile::tempdir().map_err(|source| WorktreeError::Io {
        action: "create a temporary index directory".to_string(),
        path: cwd.to_path_buf(),
        source,
    })?;
    let index =
        std::path::absolute(staging.path().join("index")).map_err(|source| WorktreeError::Io {
            action: "resolve the temporary index path".to_string(),
            path: staging.path().join("index"),
            source,
        })?;
    // A private index begins as a copy of the checkout's own, so the
    // capture hashes only what changed since the checkout last staged
    // anything — not every file it holds.
    seed_index(cwd, &index, supervision).await?;
    // The index travels the way every other value this engine hands a
    // child does: through the supervision it is already governed by.
    let mut env: Vec<(String, String)> = supervision.env.to_vec();
    env.push(("GIT_INDEX_FILE".to_string(), index.display().to_string()));
    let private = supervision.with_env(&env);
    // `add -A` stages what is there, untracked included, so the tree is
    // the whole visible state and not only what git already followed.
    let exclude = request_file_pathspec();
    git::change(
        cwd,
        Effect::Objects,
        &["add", "-A", "--", ".", exclude.as_str()],
        private,
    )
    .await?;
    force_covered(cwd, covered, &staging.path().join("ignored"), private).await?;
    let printed = git::change(cwd, Effect::Objects, &["write-tree"], private).await?;
    printed
        .trim()
        .parse()
        .map_err(|source: InvalidId| WorktreeError::NotATree {
            args: "write-tree".to_string(),
            cwd: cwd.to_path_buf(),
            source,
        })
}

/// The pathspec that leaves the request file out of a staging call. The
/// engine reads that file and removes it, so no tree or commit holds it.
pub(super) fn request_file_pathspec() -> String {
    format!(
        ":(exclude){}",
        crate::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE
    )
}

/// The tree `cwd` stands at as git sees it, for a commit to hold. Captured
/// through an ephemeral index into which no capture forces an ignored path, so
/// a commit never holds what the project ignores. Nothing is committed, so a
/// caller can name the tree a commit would hold without making one.
pub(crate) async fn capture_for_commit(
    cwd: &Path,
    supervision: Supervision<'_>,
) -> Result<TreeId, WorktreeError> {
    capture_tree(cwd, &Pathspecs::default(), supervision).await
}

/// Force-adds the ignored paths `covered` reaches into the index the
/// supervision names, so the `write-tree` after it holds them.
///
/// The paths reach git through `listing`, since a git call here has no
/// stdin. Literal matching names each path as it is, so a name with glob
/// characters stays one path: a pathspec that matches nothing fails `add`,
/// which is why the paths are listed first and never passed as globs.
async fn force_covered(
    cwd: &Path,
    covered: &Pathspecs,
    listing: &Path,
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    let listed = covered_ignored(cwd, covered, supervision).await?;
    if listed.is_empty() {
        return Ok(());
    }
    tokio::fs::write(listing, &listed)
        .await
        .map_err(|source| WorktreeError::Io {
            action: "write the ignored paths to stage".to_string(),
            path: listing.to_path_buf(),
            source,
        })?;
    let from = format!("--pathspec-from-file={}", listing.display());
    let args = [
        "--literal-pathspecs",
        "add",
        "--force",
        from.as_str(),
        "--pathspec-file-nul",
    ];
    git::change(cwd, Effect::Objects, &args, supervision).await?;
    Ok(())
}

/// Removes from `checkout` what git ignores under `covered`, which the
/// plain `clean -ffd` leaves in place: all of it under a rooted pathspec,
/// each file a loose one reaches, and a link or a file at a point.
pub(super) async fn clean_covered(
    checkout: &Path,
    covered: &Pathspecs,
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    if !covered.rooted.is_empty() {
        let mut args = vec!["clean", "-q", "-ffdx", "--"];
        args.extend(covered.rooted.iter().map(String::as_str));
        git::change(checkout, Effect::Checkout, &args, supervision).await?;
    }
    let mut loose = ignored_under(checkout, &["--directory"], &covered.loose, supervision).await?;
    let points = standing(checkout, &covered.points).await;
    loose.extend(ignored_under(checkout, &[], &literal(&points), supervision).await?);
    for file in listed_files(&loose) {
        let path = checkout.join(std::ffi::OsStr::from_bytes(file));
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(WorktreeError::Io {
                    action: "remove an ignored protected file".to_string(),
                    path,
                    source,
                })
            }
        }
    }
    Ok(())
}

/// The ignored paths `covered` reaches, NUL-separated as git lists them:
/// every one under a rooted pathspec, and each file a loose one reaches
/// without entering a directory the project ignores whole.
async fn covered_ignored(
    cwd: &Path,
    covered: &Pathspecs,
    supervision: Supervision<'_>,
) -> Result<Vec<u8>, WorktreeError> {
    let mut listed = ignored_under(cwd, &[], &covered.rooted, supervision).await?;
    let loose = ignored_under(cwd, &["--directory"], &covered.loose, supervision).await?;
    for file in listed_files(&loose) {
        listed.extend_from_slice(file);
        listed.push(0);
    }
    for point in standing(cwd, &covered.points).await {
        listed.extend_from_slice(point.as_os_str().as_bytes());
        listed.push(0);
    }
    Ok(listed)
}

/// The points of `points` a link or a file stands at in `checkout`, below
/// directories that are real: there the close has something to judge, and a
/// directory at a point is never entered. A point under something that is no
/// directory is left to that path, a point of its own.
async fn standing(checkout: &Path, points: &[PathBuf]) -> Vec<PathBuf> {
    let mut standing = Vec::new();
    'points: for point in points {
        let above = point.ancestors().skip(1);
        for dir in above.filter(|dir| !dir.as_os_str().is_empty()) {
            let real = tokio::fs::symlink_metadata(checkout.join(dir)).await;
            if !real.is_ok_and(|meta| meta.is_dir()) {
                continue 'points;
            }
        }
        let here = tokio::fs::symlink_metadata(checkout.join(point)).await;
        if here.is_ok_and(|meta| !meta.is_dir()) {
            standing.push(point.clone());
        }
    }
    standing
}

/// `paths` as pathspecs that name each one as it is.
fn literal(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| format!(":(literal){}", path.display()))
        .collect()
}

/// What git ignores under `pathspecs`, listed with `extra` and
/// NUL-separated. Nothing runs for no pathspec, which would list every
/// ignored path in the checkout.
async fn ignored_under(
    cwd: &Path,
    extra: &[&str],
    pathspecs: &[String],
    supervision: Supervision<'_>,
) -> Result<Vec<u8>, WorktreeError> {
    if pathspecs.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
    ];
    args.extend_from_slice(extra);
    args.push("--");
    args.extend(pathspecs.iter().map(String::as_str));
    Ok(git::read_bytes(cwd, &args, supervision).await?)
}

/// The files of a NUL-separated listing. A directory entry, which
/// `--directory` names with a final `/` instead of entering it, is left out.
fn listed_files(listing: &[u8]) -> impl Iterator<Item = &[u8]> {
    listing
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty() && !entry.ends_with(b"/"))
}

/// Copies `cwd`'s own index to `index`. A checkout with no index of its own
/// starts from nothing; any other copy or lookup failure is propagated so a
/// broken index never silently hashes an empty index.
async fn seed_index(
    cwd: &Path,
    index: &Path,
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    let own = git::read(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        supervision,
    )
    .await?;
    match copy_keeping_time(Path::new(own.trim()), index).await {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(WorktreeError::Io {
            action: "seed the private index".to_string(),
            path: index.to_path_buf(),
            source,
        }),
    }
}

/// Copies the index `from` to `to`, the copy keeping the time `from` was
/// last written.
///
/// Git takes a file as unchanged when its time and size are the ones its
/// index entry recorded, except an entry no older than the index itself,
/// whose file it reads again. An index copied later than it was written
/// loses that exception: a file rewritten to the same size in the second
/// its index was written would be staged as it was. Not every platform's
/// copy keeps the time, so it is set here. The time is read before the
/// copy, so an index a sibling writes meanwhile is copied as older than it
/// is, and git reads again more files, never fewer.
async fn copy_keeping_time(from: &Path, to: &Path) -> std::io::Result<()> {
    let written = tokio::fs::metadata(from).await?.modified()?;
    tokio::fs::copy(from, to).await?;
    date(to, written).await
}

/// Gives the file at `path` the time `written` as the time it was last
/// written.
async fn date(path: &Path, written: SystemTime) -> std::io::Result<()> {
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await?
        .into_std()
        .await;
    tokio::task::spawn_blocking(move || file.set_modified(written))
        .await
        .map_err(std::io::Error::other)?
}

/// The time a [`ContentIndex`] is dated: one second past the epoch, which
/// is before any file a checkout holds and is not zero, the value git takes
/// for an index with no time.
const BEFORE_EVERY_FILE: Duration = Duration::from_secs(1);

/// A private copy of a checkout's index through which git compares every
/// tracked file by content, for the calls that ask whether the checkout
/// holds what its index says.
///
/// Git takes a file as unchanged when its time and size are the ones its
/// index entry recorded, and reads it again only while the entry is no
/// older than the index. A file whose content does not survive the way to
/// the index and back (a line ending its attributes rewrite, a filter) is
/// recorded with the time git wrote it, so a status through the checkout's
/// own index reports it only when it was written in the second the index
/// was: some of the drifted files, on some runs. This copy is dated before
/// every file, so each entry is read again and the answer is the same on
/// every run. It costs reading each tracked file once.
///
/// Not the private index a capture stages through, which keeps the time of
/// the index it copies so that git reads again exactly what it would have.
pub(super) struct ContentIndex {
    /// Holds the copy; removed with this value.
    _staging: tempfile::TempDir,
    env: Vec<(String, String)>,
}

impl ContentIndex {
    /// The copy for `cwd`, with the variables `supervision` already carries.
    /// A checkout with no index of its own has no entry to read again, and
    /// its calls go through no copy.
    pub(super) async fn of(
        cwd: &Path,
        supervision: Supervision<'_>,
    ) -> Result<Self, WorktreeError> {
        let staging = tempfile::tempdir().map_err(|source| WorktreeError::Io {
            action: "create a temporary index directory".to_string(),
            path: cwd.to_path_buf(),
            source,
        })?;
        let index = std::path::absolute(staging.path().join("index")).map_err(|source| {
            WorktreeError::Io {
                action: "resolve the temporary index path".to_string(),
                path: staging.path().join("index"),
                source,
            }
        })?;
        seed_index(cwd, &index, supervision).await?;
        let mut env: Vec<(String, String)> = supervision.env.to_vec();
        match date(&index, SystemTime::UNIX_EPOCH + BEFORE_EVERY_FILE).await {
            Ok(()) => env.push(("GIT_INDEX_FILE".to_string(), index.display().to_string())),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(WorktreeError::Io {
                    action: "date the private index".to_string(),
                    path: index,
                    source,
                })
            }
        }
        Ok(Self {
            _staging: staging,
            env,
        })
    }

    /// The variables of a git call that reads through this copy.
    pub(super) fn env(&self) -> &[(String, String)] {
        &self.env
    }
}

/// The tree `repo`'s `HEAD` points at — the same question
/// [`super::head_commit`] asks, answered as the object a diff takes as an end.
///
/// What a unit that was handed a clean checkout of its own started
/// from: the commit it was branched from is exactly what it began with,
/// so its starting tree needs no capture. A node sharing a tree it did
/// not receive clean uses [`capture_tree`](fn@capture_tree) instead.
pub async fn head_tree(repo: &Path, supervision: Supervision<'_>) -> Result<TreeId, WorktreeError> {
    let output = git::read(repo, &["rev-parse", "HEAD^{tree}"], supervision).await?;
    output
        .trim()
        .parse()
        .map_err(|source: InvalidId| WorktreeError::NotATree {
            args: "rev-parse HEAD^{tree}".to_string(),
            cwd: repo.to_path_buf(),
            source,
        })
}
