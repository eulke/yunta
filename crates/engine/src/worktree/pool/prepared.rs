//! Single clean-checkout postcondition for every checkout handed out by
//! the pool: `clean -q -ffd`, removal of ignored protected paths and any
//! leftover scope-expansion request file, and verification that the clean
//! checkout round-trips its own `HEAD` before any session runs there.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use yunta_core::protected::Pathspecs;
use yunta_core::CommitSha;

use super::Lease;
use crate::git::{self, Effect};
use crate::process::Supervision;
use crate::worktree::capture::{clean_covered, ContentIndex};
use crate::worktree::WorktreeError;

/// Maximum number of drifted paths passed on the command line when diagnosing
/// why a checkout failed to round-trip `HEAD`.
const CLASSIFY_PATH_LIMIT: usize = 64;

/// A checkout that has satisfied the pool's single clean-checkout
/// postcondition and verified it round-trips its own `HEAD`.
pub(super) struct PreparedCheckout {
    path: PathBuf,
    lease: Lease,
}

impl PreparedCheckout {
    /// Enforces the pool's clean-checkout postcondition on `path` (`clean -q
    /// -ffd`, `clean_covered`, scope-request removal, and `HEAD` round-trip
    /// check).
    pub(super) async fn prepare(
        path: PathBuf,
        lease: Lease,
        covered: &Pathspecs,
        supervision: Supervision<'_>,
    ) -> Result<Self, WorktreeError> {
        Self::clean_in_place(&path, covered, supervision).await?;
        Ok(Self { path, lease })
    }

    /// Enforces the pool's clean-checkout postcondition on `path` (`clean -q
    /// -ffd`, `clean_covered`, and scope-request removal) without running the
    /// `HEAD` round-trip check; used for run checkouts whose pre-session drift
    /// check runs at node execution start once a run log exists.
    pub(super) async fn prepare_clean(
        path: PathBuf,
        lease: Lease,
        covered: &Pathspecs,
        supervision: Supervision<'_>,
    ) -> Result<Self, WorktreeError> {
        Self::clean_only(&path, covered, supervision).await?;
        Ok(Self { path, lease })
    }

    /// Switches `checkout` onto `branch` (cut anew at `base`) or detaches it
    /// at `base`, then enforces [`prepare`](Self::prepare).
    pub(super) async fn reset_to(
        checkout: PathBuf,
        lease: Lease,
        branch: Option<&str>,
        base: &CommitSha,
        covered: &Pathspecs,
        supervision: Supervision<'_>,
    ) -> Result<Self, WorktreeError> {
        Self::switch_to(&checkout, branch, base, supervision).await?;
        Self::prepare(checkout, lease, covered, supervision).await
    }

    /// Switches `checkout` onto `branch` (cut anew at `base`), then enforces
    /// [`prepare_clean`](Self::prepare_clean).
    pub(super) async fn reset_run_to(
        checkout: PathBuf,
        lease: Lease,
        branch: &str,
        base: &CommitSha,
        covered: &Pathspecs,
        supervision: Supervision<'_>,
    ) -> Result<Self, WorktreeError> {
        Self::switch_to(&checkout, Some(branch), base, supervision).await?;
        Self::prepare_clean(checkout, lease, covered, supervision).await
    }

    async fn switch_to(
        checkout: &Path,
        branch: Option<&str>,
        base: &CommitSha,
        supervision: Supervision<'_>,
    ) -> Result<(), WorktreeError> {
        let mut switch = vec!["switch", "--discard-changes", "-q"];
        match branch {
            Some(branch) => switch.extend(["-C", branch]),
            None => switch.push("--detach"),
        }
        switch.push(base.as_str());
        Self::switch_discarding_changes(checkout, &switch, supervision).await
    }

    /// Runs `git switch --discard-changes` on `checkout`, mapping required
    /// `clean` or `smudge` filter failures into [`WorktreeError::CheckoutDrift`].
    pub(super) async fn switch_discarding_changes(
        checkout: &Path,
        args: &[&str],
        supervision: Supervision<'_>,
    ) -> Result<(), WorktreeError> {
        if let Err(git_err) = git::change(checkout, Effect::Metadata, args, supervision).await {
            if let Some(drift) =
                Self::filter_failure_drift(checkout, checkout, &git_err, supervision).await
            {
                return Err(drift);
            }
            return Err(git_err.into());
        }
        Ok(())
    }

    /// Attributes a git checkout or status failure caused by a failing required
    /// filter (`clean` / `smudge` / external filter) as `CheckoutDrift`.
    pub(super) async fn filter_failure_drift(
        attr_root: &Path,
        report_path: &Path,
        git_err: &git::GitError,
        supervision: Supervision<'_>,
    ) -> Option<WorktreeError> {
        let files = filter_failure_files(attr_root, git_err, supervision).await?;
        let reason = filter_failure_reason(git_err).to_string();
        Some(WorktreeError::CheckoutDrift {
            path: report_path.to_path_buf(),
            files,
            reason,
        })
    }

    /// Cleans an already-switched checkout in place and verifies that it
    /// round-trips its own `HEAD`.
    pub(super) async fn clean_in_place(
        checkout: &Path,
        covered: &Pathspecs,
        supervision: Supervision<'_>,
    ) -> Result<(), WorktreeError> {
        Self::clean_only(checkout, covered, supervision).await?;
        verify_round_trip(checkout, supervision).await?;
        Ok(())
    }

    async fn clean_only(
        checkout: &Path,
        covered: &Pathspecs,
        supervision: Supervision<'_>,
    ) -> Result<(), WorktreeError> {
        git::change(
            checkout,
            Effect::Checkout,
            &["clean", "-q", "-ffd"],
            supervision,
        )
        .await?;
        clean_covered(checkout, covered, supervision).await?;
        remove_request_file(checkout).await?;
        Ok(())
    }

    pub(super) fn into_parts(self) -> (PathBuf, Lease) {
        (self.path, self.lease)
    }
}

/// Removes any leftover scope-expansion request file from `checkout`.
pub(super) async fn remove_request_file(checkout: &Path) -> Result<(), WorktreeError> {
    let request = checkout.join(crate::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE);
    match tokio::fs::remove_file(&request).await {
        Err(source) if source.kind() != std::io::ErrorKind::NotFound => Err(WorktreeError::Io {
            action: "clear the scope request a unit left".to_string(),
            path: request,
            source,
        }),
        _ => Ok(()),
    }
}

/// Verifies a freshly cleaned checkout round-trips its own `HEAD`, each
/// tracked file compared by content (see [`ContentIndex`]): a file git
/// wrote is otherwise taken as unchanged by its time, drifted or not.
pub(crate) async fn verify_round_trip(
    checkout: &Path,
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    let by_content = ContentIndex::of(checkout, supervision).await?;
    let read = supervision.with_env(by_content.env());
    let files = match git::dirty_paths(checkout, read).await {
        Ok(files) => files,
        Err(git_err) => {
            if let Some(drift) =
                PreparedCheckout::filter_failure_drift(checkout, checkout, &git_err, supervision)
                    .await
            {
                return Err(drift);
            }
            return Err(git_err.into());
        }
    };
    if files.is_empty() {
        return Ok(());
    }
    let reason = classify_drift(checkout, &files, supervision).await;
    Err(WorktreeError::CheckoutDrift {
        path: checkout.to_path_buf(),
        files,
        reason,
    })
}

/// Extracts drifted file paths when `git status` fails because a required
/// clean, smudge, or external filter exited non-zero. Returns `None` for any
/// other git error.
pub(super) fn filter_failure_files<'a>(
    checkout: &'a Path,
    git_err: &'a git::GitError,
    supervision: Supervision<'a>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<PathBuf>>> + Send + 'a>> {
    Box::pin(async move {
        let git::Cause::Exit { stderr, .. } = &git_err.cause else {
            return None;
        };
        if !stderr.contains("clean filter")
            && !stderr.contains("smudge filter")
            && !stderr.contains("external filter")
        {
            return None;
        }
        let mut files = parse_filter_failure_paths(stderr);
        if files.is_empty() {
            files = filtered_tracked_files(checkout, supervision).await;
        }
        Some(files)
    })
}

fn filter_failure_reason(git_err: &git::GitError) -> &'static str {
    let git::Cause::Exit { stderr, .. } = &git_err.cause else {
        return "filter fails on checked-out content";
    };
    if stderr.contains("smudge filter") {
        "smudge filter fails on checked-out content"
    } else if stderr.contains("clean filter") {
        "clean filter fails on checked-out content"
    } else {
        "filter fails on checked-out content"
    }
}

fn parse_filter_failure_paths(stderr: &str) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for line in stderr.lines() {
        let Some(rest) = line.strip_prefix("fatal: ") else {
            continue;
        };
        let path_str = rest
            .rsplit_once(": clean filter ")
            .or_else(|| rest.rsplit_once(": smudge filter "))
            .map(|(path, _)| path)
            .filter(|path| !path.is_empty());
        if let Some(path_str) = path_str {
            let path = PathBuf::from(path_str);
            if !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files
}

async fn filtered_tracked_files(checkout: &Path, supervision: Supervision<'_>) -> Vec<PathBuf> {
    let Ok(bytes) = git::read_bytes(checkout, &["ls-files", "-z"], supervision).await else {
        return Vec::new();
    };
    let tracked = crate::scope::nul_separated_paths(&bytes);
    let mut filtered = Vec::new();
    for chunk in tracked.chunks(CLASSIFY_PATH_LIMIT) {
        let sample: Vec<&str> = chunk.iter().filter_map(|path| path.to_str()).collect();
        if sample.is_empty() {
            continue;
        }
        let mut args = vec!["--literal-pathspecs", "check-attr", "-z", "filter", "--"];
        args.extend_from_slice(&sample);
        let Ok(out) = git::read_bytes(checkout, &args, supervision).await else {
            continue;
        };
        for path in parse_check_attr_z_filter(&out) {
            if !filtered.contains(&path) {
                filtered.push(path);
            }
        }
    }
    filtered
}

fn parse_check_attr_z_filter(bytes: &[u8]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let fields: Vec<&[u8]> = bytes.split(|byte| *byte == 0).collect();
    let mut paths = Vec::new();
    for &[path_bytes, _attr, val] in fields.as_chunks::<3>().0 {
        if !path_bytes.is_empty() && !val.is_empty() && val != b"unspecified" && val != b"unset" {
            let path = PathBuf::from(std::ffi::OsStr::from_bytes(path_bytes));
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

/// Classifies why a freshly cleaned checkout fails to round-trip `HEAD`. Runs
/// only on the error path so clean checkouts pay zero extra git calls.
pub(super) fn classify_drift<'a>(
    checkout: &'a Path,
    files: &'a [PathBuf],
    supervision: Supervision<'a>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 'a>> {
    Box::pin(async move {
        if has_case_collision(checkout, files, supervision).await {
            return "case collision on a case-insensitive filesystem".to_string();
        }
        let sample: Vec<&str> = files
            .iter()
            .take(CLASSIFY_PATH_LIMIT)
            .filter_map(|path| path.to_str())
            .collect();
        if !sample.is_empty() {
            if has_eol_mismatch(checkout, &sample, supervision).await {
                return "line ending mismatch between HEAD and git attributes".to_string();
            }
            if has_clean_filter(checkout, &sample, supervision).await {
                return "clean filter modifies checked-out content".to_string();
            }
        }
        "working tree differs from HEAD immediately after clean checkout".to_string()
    })
}

pub(super) async fn head_paths_by_lower(
    checkout: &Path,
    supervision: Supervision<'_>,
) -> HashMap<String, Vec<PathBuf>> {
    let Ok(bytes) = git::read_bytes(
        checkout,
        &["ls-tree", "-r", "--name-only", "-z", "HEAD"],
        supervision,
    )
    .await
    else {
        return HashMap::new();
    };
    let head_paths = crate::scope::nul_separated_paths(&bytes);
    let mut by_lower: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for path in head_paths {
        let lower = path.to_string_lossy().to_lowercase();
        by_lower.entry(lower).or_default().push(path);
    }
    by_lower
}

async fn has_case_collision(
    checkout: &Path,
    files: &[PathBuf],
    supervision: Supervision<'_>,
) -> bool {
    let by_lower = head_paths_by_lower(checkout, supervision).await;
    files.iter().any(|dirty| {
        let lower = dirty.to_string_lossy().to_lowercase();
        by_lower.get(&lower).is_some_and(|group| group.len() > 1)
    })
}

async fn has_eol_mismatch(checkout: &Path, sample: &[&str], supervision: Supervision<'_>) -> bool {
    let mut args = vec!["--literal-pathspecs", "ls-files", "--eol", "--"];
    args.extend_from_slice(sample);
    let Ok(out) = git::read(checkout, &args, supervision).await else {
        return false;
    };
    out.lines().any(|line| {
        (line.contains("i/crlf") && (line.contains("eol=lf") || line.contains("attr/text")))
            || (line.contains("i/lf") && line.contains("eol=crlf"))
    })
}

async fn has_clean_filter(checkout: &Path, sample: &[&str], supervision: Supervision<'_>) -> bool {
    let mut args = vec!["--literal-pathspecs", "check-attr", "filter", "--"];
    args.extend_from_slice(sample);
    let Ok(out) = git::read(checkout, &args, supervision).await else {
        return false;
    };
    out.lines().any(|line| {
        line.rsplit_once(": filter: ")
            .is_some_and(|(_, val)| !val.is_empty() && val != "unspecified" && val != "unset")
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_check_attr_z_filter, parse_filter_failure_paths};
    use std::path::PathBuf;

    #[test]
    fn parses_clean_and_smudge_filter_failure_paths_without_duplicates() {
        let stderr = "\
error: external filter 'sh -c '\''exit 1'\''' failed 1
fatal: config.secret: clean filter 'broken' failed
fatal: config.secret: clean filter 'broken' failed
fatal: dir/a:b.secret: smudge filter 'broken' failed
";
        assert_eq!(
            parse_filter_failure_paths(stderr),
            vec![
                PathBuf::from("config.secret"),
                PathBuf::from("dir/a:b.secret"),
            ]
        );
    }

    #[test]
    fn parses_nul_separated_check_attr_filter_paths_unquoted() {
        let raw = b"plain.rs\0filter\0unspecified\0\
            unset.rs\0filter\0unset\0\
            caf\xc3\xa9.secret\0filter\0broken\0\
            dir/\"quoted\".secret\0filter\0broken\0\
            caf\xc3\xa9.secret\0filter\0broken\0";
        assert_eq!(
            parse_check_attr_z_filter(raw),
            vec![
                PathBuf::from("café.secret"),
                PathBuf::from("dir/\"quoted\".secret"),
            ]
        );
    }
}
