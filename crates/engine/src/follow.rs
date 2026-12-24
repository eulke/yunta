//! Where a run that follows another one starts.
//!
//! A person corrects what stopped, or asks for the next thing after what finished, and names the
//! earlier run. [`Engine::followed_run`] reads that run and refuses one the request cannot
//! follow. `Engine::start_point` is the only place that says which commit the run starts from:
//! the launch report answers with it and the start records it, so the two cannot differ, and
//! replay reads the recorded answer without asking git or the forge.
//!
//! A change a run delivered is where the next run starts until the project's base has it. Git
//! alone cannot tell: a squash or a rebase leaves the change in the base under another commit. So
//! the forge's word that the pull request merged counts as much as the ancestry of the commit.

use yunta_domain::config::Config;
use yunta_domain::event::{RunFollows, RunOutcome, RunStatus};
use yunta_domain::id::{ProjectId, RunId};
use yunta_forge::port::PullRequestState;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunRequest;
use yunta_protocol::views::RunView;
use yunta_workspace::git::WorkspaceError;

use crate::engine::Engine;

/// The rule of every refusal about the run a request follows.
pub(crate) const RULE: &str = "followed_run";

/// The earlier run a request may follow, as its log and its forge leave it.
#[derive(Debug, Clone)]
pub struct FollowedRun {
    id: RunId,
    /// The repository it worked in, when its record says so.
    repository: Option<ProjectId>,
    /// The commit it delivered. A run that stopped or changed nothing delivered none.
    delivered: Option<String>,
    /// Whether the pull request with that commit merged, whatever commit the merge left.
    merged: bool,
}

impl FollowedRun {
    /// What the log records of a run that follows this one.
    pub(crate) fn link(&self, continues: bool) -> RunFollows {
        RunFollows {
            run: self.id.clone(),
            continues,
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
        let delivered = (earlier.status == RunStatus::Finished
            && earlier.outcome == Some(RunOutcome::Delivered))
        .then(|| earlier.head_commit.clone());
        let merged = delivered.is_some()
            && named_base(req.base.as_deref()).is_none()
            && self.pull_request_merged(&earlier).await;
        Ok(FollowedRun {
            id: earlier.id.clone(),
            repository: target.map(|target| target.repository_id.clone()),
            delivered,
            merged,
        })
    }

    /// Whether the pull request of `run` merged, by what its forge says now. While the forge does
    /// not answer, the state the log last recorded stands.
    async fn pull_request_merged(&self, run: &RunView) -> bool {
        let Some(recorded) = &run.pull_request else {
            return false;
        };
        let number = recorded.number;
        let forge = self.forge_arc();
        let read = tokio::task::spawn_blocking(move || forge.get_pull_request(number)).await;
        match read {
            Ok(Ok(pull_request)) => pull_request.state == PullRequestState::Merged,
            _ => Some(recorded.state.as_str()) == PullRequestState::Merged.gate_option_name(),
        }
    }

    /// The commit a run starts from. In order:
    ///
    /// - the base the request names;
    /// - the project's base, for a run that follows none, or one that stopped, changed nothing,
    ///   or whose change the project's base already has, by a merged pull request or by ancestry;
    /// - the commit the run followed delivered, which the new run then carries as well.
    ///
    /// Refused when that commit is no longer in the repository: starting from the project's base
    /// instead would drop a change the person counts on.
    pub(crate) fn start_point(
        &self,
        named: Option<&str>,
        followed: Option<&FollowedRun>,
        cfg: &Config,
    ) -> Result<StartPoint, NoStartPoint> {
        let named = named_base(named);
        let starts_from = |base_sha: String, continues: bool| StartPoint {
            base_sha,
            follows: followed.map(|followed| followed.link(continues)),
        };
        let base = self.resolve_effective_base_sha(named, cfg)?;
        let change = followed
            .filter(|followed| named.is_none() && !followed.merged)
            .and_then(|followed| followed.delivered.as_ref());
        let Some(change) = change else {
            return Ok(starts_from(base, false));
        };
        let git = self.workspace().git();
        if !git.commit_exists(self.project_root(), change)? {
            return Err(NoStartPoint::ChangeGone);
        }
        if git.is_ancestor(self.project_root(), change, &base)? {
            return Ok(starts_from(base, false));
        }
        Ok(starts_from(change.clone(), true))
    }
}

/// The base a request names. A blank one names none.
fn named_base(base: Option<&str>) -> Option<&str> {
    base.map(str::trim).filter(|base| !base.is_empty())
}
