//! Taking a checkout of the pool for a user: the most fitting one, from
//! one survey of the pool, held and looked at again before it is handed
//! out.

use std::path::Path;

use yunta_core::CommitSha;

use super::{fit, slot, space, survey, CheckoutPool, Taken};
use crate::lock::Contention;
use crate::process::Supervision;
use crate::worktree::WorktreeError;

impl CheckoutPool {
    /// The most fitting checkout for `user` to start from `target`, held
    /// for it and kept for nobody until its user says otherwise: ranked
    /// from one survey of the pool, the best few told apart by how many
    /// paths separate each from `target`, and looked at once held —
    /// another process may have changed it since the survey.
    pub(super) async fn take(
        &self,
        user: fit::User<'_>,
        target: &CommitSha,
        supervision: Supervision<'_>,
    ) -> Result<Taken, WorktreeError> {
        let home = self.home(supervision).await?;
        let mut slots = survey::survey(&home, &self.repo, supervision).await?;
        space::learn(&home, &mut slots, &self.walking, supervision).await?;
        let listed = slots
            .iter()
            .filter(|slot| slot.standing.is_some())
            .map(|slot| slot.number)
            .collect();
        space::count_pending(&home, &slots, &self.walking);
        let ranked = self
            .ranked_with_room(slots, user, target, supervision)
            .await?;
        let ordered = nearest_first(ranked, target, supervision).await?;
        for candidate in ordered {
            let between = self.walking.between_records().await;
            let held = slot::hold(
                &home,
                candidate.slot.number,
                Contention::Refuse,
                self.holder.as_deref(),
                supervision,
            )
            .await;
            drop(between);
            let Some(lease) = held? else {
                continue;
            };
            let (number, path) = (candidate.slot.number, candidate.slot.path);
            if still_fits(&home, number, &path, user, target, supervision).await? {
                clear_stopped_git(&path, supervision).await?;
                slot::owned(&home, number, None).await;
                return Ok(Taken::Held(path, lease));
            }
        }
        Ok(Taken::Nothing { listed })
    }
}

/// Clears the lock a git stopped mid-way left in `checkout`, which would
/// refuse every git after it. Nothing else runs git in a checkout while it is
/// held, so a lock found now is nobody's. One that will not go is met by the
/// next git, which says so.
///
/// Reads `.git` directly so taking a held checkout spends no extra git
/// subprocess; falls back to `git rev-parse --git-path index.lock` when `.git`
/// cannot be read directly.
pub(super) async fn clear_stopped_git(
    checkout: &Path,
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    let lock_path = match dot_git_index_lock(checkout).await {
        Some(path) => path,
        None => {
            let lock = crate::git::read(
                checkout,
                &["rev-parse", "--git-path", "index.lock"],
                supervision,
            )
            .await?;
            checkout.join(lock.trim())
        }
    };
    if let Err(error) = tokio::fs::remove_file(&lock_path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%error, "failed to clear a stopped git's index lock");
        }
    }
    Ok(())
}

/// Resolves `index.lock` directly from `checkout/.git` without spawning git.
async fn dot_git_index_lock(checkout: &Path) -> Option<std::path::PathBuf> {
    let dot_git = checkout.join(".git");
    if let Ok(pointer) = tokio::fs::read_to_string(&dot_git).await {
        let admin = pointer.strip_prefix("gitdir:")?.trim();
        return Some(checkout.join(admin).join("index.lock"));
    }
    if tokio::fs::metadata(&dot_git).await.ok()?.is_dir() {
        return Some(dot_git.join("index.lock"));
    }
    None
}

/// `ranked` with its best few told apart by how many paths separate each
/// from `target` — what the survey could not tell; with one, there is
/// nothing to tell apart.
async fn nearest_first(
    mut ranked: Vec<fit::Candidate>,
    target: &CommitSha,
    supervision: Supervision<'_>,
) -> Result<impl Iterator<Item = fit::Candidate>, WorktreeError> {
    let best = match ranked.len() {
        0 | 1 => 0,
        many => many.min(3),
    };
    let mut nearest = Vec::with_capacity(best);
    for candidate in ranked.drain(..best) {
        let away = match candidate.at_target() {
            true => 0,
            false => distance(&candidate.slot.path, target, supervision).await?,
        };
        nearest.push((candidate, away));
    }
    nearest.sort_by_key(|(candidate, away)| candidate.rank(*away));
    Ok(nearest
        .into_iter()
        .map(|(candidate, _)| candidate)
        .chain(ranked))
}

/// Whether `checkout` — checkout `number` of the pool at `home`, held —
/// is still one `user` may take: clean, and its user's own, free, or
/// kept for another unit whose work is in `target`, which only here is
/// asked of git. What git cannot answer is an error, not a checkout that
/// does not fit.
async fn still_fits(
    home: &Path,
    number: u32,
    checkout: &Path,
    user: fit::User<'_>,
    target: &CommitSha,
    supervision: Supervision<'_>,
) -> Result<bool, WorktreeError> {
    let status = crate::git::tree_state(
        checkout,
        &[crate::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE],
        supervision,
    )
    .await?;
    if !status.clean {
        return Ok(false);
    }
    let standing = survey::Standing {
        head: status.head,
        branch: status.branch,
    };
    let unit = slot::last_held(home, number)
        .await
        .and_then(|held| held.unit);
    Ok(match fit::claim(&standing, unit.as_deref(), user) {
        Some(fit::Claim::Own | fit::Claim::Free) => true,
        Some(fit::Claim::Landed) => {
            crate::git::ask(
                checkout,
                &["merge-base", "--is-ancestor", "HEAD", target.as_str()],
                crate::git::IS_ANCESTOR,
                supervision,
            )
            .await?
        }
        None => false,
    })
}

/// How many paths differ between what `checkout` holds and `target`: what
/// a build there has to redo.
async fn distance(
    checkout: &Path,
    target: &CommitSha,
    supervision: Supervision<'_>,
) -> Result<usize, WorktreeError> {
    let bytes = crate::git::read_bytes(
        checkout,
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-only",
            "-z",
            "HEAD",
            target.as_str(),
        ],
        supervision,
    )
    .await?;
    Ok(bytes
        .split(|byte| *byte == 0)
        .filter(|s| !s.is_empty())
        .count())
}
