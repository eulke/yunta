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
use yunta_domain::event::{RunFollows, RunOutcome, RunStatus};
use yunta_domain::fold::RunState;
use yunta_domain::id::{ProjectId, RunId};
use yunta_forge::port::PullRequestState;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunRequest;
use yunta_protocol::views::PullRequestView;
use yunta_workspace::git::{tracking_branch, WorkspaceError};

use crate::engine::Engine;

pub(crate) const RULE: &str = "followed_run";

/// How long a start waits for the remote to hand over a merged change: enough for a slow
/// connection, and short for a person who watches when the remote does not answer. The run then
/// starts from the change itself.
const MERGE_FETCH_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct FollowedRun {
    id: RunId,
    repository: Option<ProjectId>,
    /// What the next run is about, if this one or the one it started from changed anything.
    change: Option<Change>,
}

#[derive(Debug, Clone)]
struct Change {
    /// The run that made it.
    by: RunId,
    commit: String,
    /// The commit its pull request left on the branch that took it.
    merge: Option<String>,
}

impl FollowedRun {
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

/// Where a run that follows another one starts, for the window that offers it.
#[derive(Default)]
pub(crate) enum NextStart {
    /// The project's base, with nothing of the earlier run in it.
    #[default]
    Fresh,
    /// The project's base, which this branch names and which has the change that run leaves.
    Merged(String),
    /// The change of that run.
    ThisChange(RunId),
    /// The change that run started from, and leaves as it found it.
    PassedOn(RunId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartPoint {
    pub(crate) base_sha: String,
    pub(crate) follows: Option<RunFollows>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum NoStartPoint {
    #[error(transparent)]
    Base(#[from] WorkspaceError),
    #[error("The change of that run is no longer in this repository.")]
    ChangeGone,
}

impl NoStartPoint {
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
        // The launch report and merge lookup both precede the final target check.
        // Neither may look up the previous change in a different repository.
        let (repository, _) = self.remote_or_local_origin(&self.load_config_arc().run.forge);
        followed.check_repository(&repository)?;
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
            change: self.change_left_by(&earlier.id, &self.fold_run_state(&earlier.id)?),
        })
    }

    fn change_left_by(&self, run: &RunId, state: &RunState) -> Option<Change> {
        let by = whose_change_is_left(run, state)?;
        let commit = if by == *run {
            state.head_commit.clone()
        } else {
            // Once the run that made it is deleted, its change is what this one started from.
            self.get_run(&by)
                .map_or_else(|_| state.base_sha.clone(), |by| by.head_commit)
        };
        Some(Change {
            by,
            commit,
            merge: None,
        })
    }

    /// Where a run that follows `run` starts, by what is known here: the start itself asks the
    /// forge and the remote, and may learn more. `pull_request` is the one `run` opened.
    pub(crate) fn next_start(
        &self,
        run: &RunId,
        state: &RunState,
        pull_request: Option<&PullRequestView>,
    ) -> NextStart {
        let Some(mut change) = self.change_left_by(run, state) else {
            return NextStart::Fresh;
        };
        let passed_on = change.by != *run;
        let theirs = if passed_on {
            self.get_run(&change.by).ok().and_then(|by| by.pull_request)
        } else {
            pull_request.cloned()
        };
        let merged = theirs.filter(|known| known.state == PullRequestState::Merged.name());
        change.merge = merged.as_ref().and_then(|known| known.merge_commit.clone());
        let cfg = self.load_config_arc();
        let base = self.base_branch(&cfg);
        let has_it = matches!(
            self.base_with(&change, &self.project_bases(&cfg, &base)),
            Ok(Some(_))
        );
        let is_here = |commit: &str| {
            let git = self.workspace().git();
            matches!(git.commit_exists(self.project_root(), commit), Ok(true))
        };
        // The start reads from the remote a merge that is not here yet.
        let is_on_its_way = merged.is_some_and(|known| known.base_branch == base)
            && !change.merge.as_deref().is_some_and(is_here);
        if has_it || is_on_its_way {
            NextStart::Merged(base)
        } else if passed_on {
            NextStart::PassedOn(change.by)
        } else {
            NextStart::ThisChange(change.by)
        }
    }

    /// The commit the pull request with `change` left on the branch that took it, by what the
    /// forge says now, or said last while it does not answer. Unless the project's base has that
    /// commit, its branch is read again from the remote.
    async fn merge_of(&self, change: &Change) -> Option<String> {
        // best-effort: a forge that does not answer leaves what it last said.
        let _ = self.hear_from_the_forge(&change.by).await;
        let merge = self.get_run(&change.by).ok()?.pull_request?.merge_commit?;
        let cfg = self.load_config_arc();
        let base = self.base_branch(&cfg);
        let bases = self.project_bases(&cfg, &base);
        if self.any_holds(&bases, &merge).unwrap_or(false) {
            return Some(merge);
        }
        let git = self.workspace().git().clone();
        let root = self.project_root().to_path_buf();
        let remote = cfg.run.forge.remote.clone();
        let auth = self.remote_git_auth();
        let fetch = tokio::task::spawn_blocking(move || {
            // Without a named remote Git treats the alias as a path.
            git.run(&root, &["remote", "get-url", "--", &remote])?;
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
        let bases = self.project_bases(cfg, &self.base_branch(cfg));
        let with_it = self.base_with(change, &bases)?;
        let base_sha = match (named, &with_it) {
            (Some(_), _) => base,
            (None, Some(with_it)) => with_it.clone(),
            (None, None) => self.commit_of(change)?,
        };
        // A base the change is in, but that no run starts from, does not carry it to the next
        // run: only this one does.
        let includes = with_it.is_none() && self.holds(&base_sha, &change.commit)?;
        Ok(StartPoint {
            base_sha,
            follows: Some(followed.link(includes.then(|| change.by.clone()))),
        })
    }

    /// The first of `bases` that has `change` and everything the first of them has.
    fn base_with(
        &self,
        change: &Change,
        bases: &[String],
    ) -> Result<Option<String>, WorkspaceError> {
        let Some(own) = bases.first() else {
            return Ok(None);
        };
        for candidate in bases {
            for commit in [Some(&change.commit), change.merge.as_ref()]
                .into_iter()
                .flatten()
            {
                if self.holds(candidate, commit)? && self.holds(candidate, own)? {
                    return Ok(Some(candidate.clone()));
                }
            }
        }
        Ok(None)
    }

    fn commit_of(&self, change: &Change) -> Result<String, NoStartPoint> {
        let git = self.workspace().git();
        if !git.commit_exists(self.project_root(), &change.commit)? {
            return Err(NoStartPoint::ChangeGone);
        }
        Ok(change.commit.clone())
    }

    /// Where the project's base is: the person's own first, then the remote's as last read when
    /// it is somewhere else. `branch` is what [`Self::base_branch`] calls it.
    fn project_bases(&self, cfg: &Config, branch: &str) -> Vec<String> {
        let own = self.resolve_effective_base_sha(None, cfg);
        let git = self.workspace().git();
        let tracking = tracking_branch(&cfg.run.forge.remote, branch);
        let remote = git.rev_parse(self.project_root(), &tracking);
        let mut bases: Vec<String> = [own, remote].into_iter().flatten().collect();
        bases.dedup();
        bases
    }

    /// Whether `commit` is in the repository and in the history of `holder`.
    fn holds(&self, holder: &str, commit: &str) -> Result<bool, WorkspaceError> {
        let git = self.workspace().git();
        let root = self.project_root();
        match git.is_ancestor(root, commit, holder) {
            // Git fails on a commit it does not have.
            Err(_) if !git.commit_exists(root, commit)? => Ok(false),
            answer => answer,
        }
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
fn whose_change_is_left(run: &RunId, state: &RunState) -> Option<RunId> {
    if state.status == RunStatus::Finished && state.outcome == Some(RunOutcome::Delivered) {
        return Some(run.clone());
    }
    state.follows.as_ref()?.includes.clone()
}

/// A blank base names none.
fn named_base(base: Option<&str>) -> Option<&str> {
    base.map(str::trim).filter(|base| !base.is_empty())
}
