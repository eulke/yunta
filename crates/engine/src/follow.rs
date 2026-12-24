//! Where a run that follows another one starts.
//!
//! A person corrects what stopped, or asks for the next thing after what finished, and names the
//! earlier run. [`Engine::followed_run`] reads that run, refuses one the request cannot follow
//! and says which change it leaves. `Engine::start_point` is the only place that says which
//! commit the run starts from: the launch report answers with it and the start records it, so
//! the two cannot differ, and replay reads the recorded answer without asking git or the forge.
//!
//! A run leaves the change it delivered. One that stopped or changed nothing leaves the change it
//! started from: what it did itself is not kept, but what the person asks for is about that
//! change. The next run starts there until the project's base has it, and ancestry alone cannot
//! tell: a squash or a rebase leaves the change in the base under another commit, which only the
//! forge knows. A person who has not pulled that commit yet starts from the branch of the remote
//! that has it, and their own branch stays where they left it.

use std::time::Duration;

use yunta_domain::config::Config;
use yunta_domain::event::{Actor, RunFollows, RunOutcome, RunStatus};
use yunta_domain::fold::RunState;
use yunta_domain::id::{ProjectId, RunId};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunRequest;
use yunta_protocol::views::RunView;
use yunta_workspace::git::{tracking_branch, WorkspaceError};

use crate::engine::Engine;

/// The rule of every refusal about the run a request follows.
pub(crate) const RULE: &str = "followed_run";

/// How long a start waits for the remote to hand over a merged change: enough for a slow
/// connection, and short for a person who watches when the remote does not answer. The run then
/// starts from the change itself.
const MERGE_FETCH_WAIT: Duration = Duration::from_secs(10);

/// The earlier run a request may follow, as its log and its forge leave it.
#[derive(Debug, Clone)]
pub struct FollowedRun {
    id: RunId,
    /// The repository it worked in, when its record says so.
    repository: Option<ProjectId>,
    /// What the next run is about, if this one or the one it started from changed anything.
    change: Option<Change>,
}

/// The change a followed run leaves.
#[derive(Debug, Clone)]
struct Change {
    /// The run that made it.
    by: RunId,
    /// The commit that run delivered.
    commit: String,
    /// The commit its pull request left on the branch that took it.
    merge: Option<String>,
}

impl FollowedRun {
    /// What the log records of a run that follows this one.
    pub(crate) fn link(&self, includes: Option<RunId>) -> RunFollows {
        RunFollows {
            run: self.id.clone(),
            includes,
        }
    }

    /// Refuses a start in `repository` when the run followed worked in another one: the project's
    /// name can be registered for a different repository meanwhile.
    pub(crate) fn check_repository(&self, repository: &ProjectId) -> Result<(), ProtocolError> {
        match &self.repository {
            Some(own) if own != repository => Err(ProtocolError::invalid(
                RULE,
                "This project now points to a different repository. Start a separate run.",
            )),
            _ => Ok(()),
        }
    }
}

/// The commit a run starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartPoint {
    pub(crate) base_sha: String,
    /// The earlier run the request follows, as the log records it.
    pub(crate) follows: Option<RunFollows>,
}

/// Why no commit is there to start from.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NoStartPoint {
    #[error(transparent)]
    Base(#[from] WorkspaceError),
    #[error("The change of that run is no longer in this repository.")]
    ChangeGone,
}

impl NoStartPoint {
    /// What a person does when the change of the run they follow is gone.
    pub(crate) const CHANGE_GONE_FIX: &str = "Start from a branch or from the project's base.";
}

impl Engine {
    /// The run `follows` names, for a start of `req` in `project`. Refuses one that is still
    /// open, or that ran another workflow or in another workspace. A run of another project is
    /// refused as one that does not exist.
    ///
    /// The forge is asked about the pull request only when the answer can move the start: a base
    /// the request names wins over whatever that run left.
    pub async fn followed_run(
        &self,
        follows: &RunId,
        req: &RunRequest,
        project: &str,
    ) -> Result<FollowedRun, ProtocolError> {
        let mut followed = self.run_to_follow(follows, req, project)?;
        if named_base(req.base.as_deref()).is_none() {
            if let Some(change) = &mut followed.change {
                // Boxed because every start has room for this question, also the ones that follow
                // nothing, and asking the forge can go as far as driving the run it is about.
                change.merge = Box::pin(self.merge_of(change)).await;
            }
        }
        Ok(followed)
    }

    /// The run `follows` names, before anybody asks whether its change merged.
    fn run_to_follow(
        &self,
        follows: &RunId,
        req: &RunRequest,
        project: &str,
    ) -> Result<FollowedRun, ProtocolError> {
        let earlier = self.get_run(follows)?;
        if earlier.project.as_deref() != Some(project) {
            return Err(ProtocolError::not_found("run", follows.as_str()));
        }
        let ended = matches!(earlier.status, RunStatus::Stopped | RunStatus::Finished);
        if !ended || earlier.workflow != req.workflow {
            return Err(ProtocolError::invalid(
                RULE,
                "Choose a stopped or a finished run of this workflow.",
            ));
        }
        let target = earlier.target.as_ref();
        let workspace = target.and_then(|target| target.workspace.as_ref());
        if workspace != req.workspace.as_ref() {
            return Err(ProtocolError::invalid(
                RULE,
                match workspace {
                    Some(_) => "Select the workspace of the run you follow.",
                    None => "The run you follow has no workspace. Start without one.",
                },
            ));
        }
        Ok(FollowedRun {
            id: earlier.id.clone(),
            repository: target.map(|target| target.repository_id.clone()),
            change: self.change_left_by(&earlier)?,
        })
    }

    /// The change `run` leaves to the one that follows it.
    fn change_left_by(&self, run: &RunView) -> Result<Option<Change>, ProtocolError> {
        let state = self.fold_run_state(&run.id)?;
        Ok(whose_change_is_left(&run.id, &state).map(|by| {
            let commit = if by == run.id {
                run.head_commit.clone()
            } else {
                // Once the run that made it is deleted, its change is what this one started from.
                self.get_run(&by)
                    .map_or_else(|_| run.base_sha.clone(), |by| by.head_commit)
            };
            Change {
                by,
                commit,
                merge: None,
            }
        }))
    }

    /// The commit the pull request with `change` left on the branch that took it, by what the
    /// forge says now, or said last while it does not answer. Unless the project's base has that
    /// commit, its branch is read again from the remote.
    async fn merge_of(&self, change: &Change) -> Option<String> {
        // best-effort: a forge that does not answer leaves what it last said.
        let _ = self.sync_run(&change.by, Actor::engine()).await;
        let merge = self.get_run(&change.by).ok()?.pull_request?.merge_commit?;
        let cfg = self.load_config_arc();
        let bases = self.project_bases(&cfg);
        if self.any_holds(&bases, &merge).unwrap_or(false) {
            return Some(merge);
        }
        let git = self.workspace().git().clone();
        let root = self.project_root().to_path_buf();
        let remote = cfg.run.forge.remote.clone();
        let base = self.base_branch(&cfg);
        let auth = self.remote_git_auth();
        let fetch = tokio::task::spawn_blocking(move || {
            git.fetch_branch_with_auth(&root, &remote, &base, &auth)
        });
        // best-effort: without the merge, the run starts from the change itself.
        let _ = tokio::time::timeout(MERGE_FETCH_WAIT, fetch).await;
        Some(merge)
    }

    /// The commit a run starts from. In order:
    ///
    /// - the base the request names;
    /// - the project's base, for a run that follows none, one that left no change, or one whose
    ///   change that base has;
    /// - the remote's branch of that base, when it has the change and everything the person's has;
    /// - the change the followed run left, which the new run then delivers as well.
    ///
    /// Refused when that change is no longer in the repository: starting from the project's base
    /// instead would drop a change the person counts on.
    pub(crate) fn start_point(
        &self,
        named: Option<&str>,
        followed: Option<&FollowedRun>,
        cfg: &Config,
    ) -> Result<StartPoint, NoStartPoint> {
        let named = named_base(named);
        let base = self.resolve_effective_base_sha(named, cfg)?;
        let Some(followed) = followed else {
            return Ok(StartPoint {
                base_sha: base,
                follows: None,
            });
        };
        let Some(change) = &followed.change else {
            return Ok(StartPoint {
                base_sha: base,
                follows: Some(followed.link(None)),
            });
        };
        let bases = self.project_bases(cfg);
        let base_sha = match named {
            Some(_) => base,
            None => self.start_with(change, &base, &bases)?,
        };
        let includes =
            self.holds(&base_sha, &change.commit)? && !self.any_holds(&bases, &change.commit)?;
        Ok(StartPoint {
            base_sha,
            follows: Some(followed.link(includes.then(|| change.by.clone()))),
        })
    }

    /// The first of `bases` that has `change` and everything `base` has, or else the change.
    fn start_with(
        &self,
        change: &Change,
        base: &str,
        bases: &[String],
    ) -> Result<String, NoStartPoint> {
        for candidate in bases {
            for commit in [Some(&change.commit), change.merge.as_ref()]
                .into_iter()
                .flatten()
            {
                if self.holds(candidate, commit)? && self.holds(candidate, base)? {
                    return Ok(candidate.clone());
                }
            }
        }
        let git = self.workspace().git();
        if !git.commit_exists(self.project_root(), &change.commit)? {
            return Err(NoStartPoint::ChangeGone);
        }
        Ok(change.commit.clone())
    }

    /// Where the project's base is: the person's own first, then the remote's as last read.
    fn project_bases(&self, cfg: &Config) -> Vec<String> {
        let own = self.resolve_effective_base_sha(None, cfg);
        let tracking = tracking_branch(&cfg.run.forge.remote, &self.base_branch(cfg));
        let git = self.workspace().git();
        let remote = git.rev_parse(self.project_root(), &tracking);
        [own, remote].into_iter().flatten().collect()
    }

    /// Whether `commit` is in the repository and in the history of `holder`.
    fn holds(&self, holder: &str, commit: &str) -> Result<bool, WorkspaceError> {
        let git = self.workspace().git();
        let root = self.project_root();
        Ok(git.commit_exists(root, commit)? && git.is_ancestor(root, commit, holder)?)
    }

    fn any_holds(&self, holders: &[String], commit: &str) -> Result<bool, WorkspaceError> {
        for holder in holders {
            if self.holds(holder, commit)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The run whose change `run` leaves to the one that follows it: its own, once it delivered one,
/// or else the one it started from.
pub(crate) fn whose_change_is_left(run: &RunId, state: &RunState) -> Option<RunId> {
    if state.status == RunStatus::Finished && state.outcome == Some(RunOutcome::Delivered) {
        return Some(run.clone());
    }
    state.follows.as_ref()?.includes.clone()
}

/// The base a request names. A blank one names none.
fn named_base(base: Option<&str>) -> Option<&str> {
    base.map(str::trim).filter(|base| !base.is_empty())
}
