//! What became of a pull request after its run ended.
//!
//! The log of a run that ended is closed: its receipt and the merge queue vouch for it as it
//! stands, and a fold ignores what comes after the end. The pull request goes on, though, and
//! whoever reads the run or starts the next one has to know whether it merged. That fact belongs
//! to the forge, so it is never an event of the run. The forge's last answer stays here, in
//! memory, and [`Engine::get_run`] shows it in place of what the log says. A daemon that restarts
//! shows what the log says until it asks again. While the forge does not answer, what it last said
//! still shows, and [`EndedPullRequests::is_stale`] tells whoever words it.
//!
//! [`Engine::sync_run`] asks when a person or a webhook of the forge says so, and before a run
//! that follows this one starts. [`Engine::follow_pull_request`] asks because somebody reads the
//! run. An answer that changes the view reaches whoever follows the run, at the revision it had.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::task::JoinHandle;
use yunta_domain::event::Actor;
use yunta_domain::id::{RunId, Timestamp};
use yunta_forge::port::{PullRequestRecord, PullRequestState};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::RunView;

use crate::engine::Engine;

/// What the forge last said of the pull request of each run that ended, whatever its project.
#[derive(Debug, Default)]
pub(crate) struct EndedPullRequests(Mutex<BTreeMap<RunId, Asked>>);

/// When the forge was last asked, and its last answer.
#[derive(Debug)]
struct Asked {
    at: Timestamp,
    /// The last question had no answer.
    unanswered: bool,
    said: Option<Said>,
}

#[derive(Debug)]
struct Said {
    state: PullRequestState,
    /// Only a merged pull request has one: before that, a forge may name the commit of a trial
    /// merge.
    merge_commit: Option<String>,
}

impl EndedPullRequests {
    /// Keeps an answer that came at `at`. A merge is the end of a pull request, so an answer that
    /// was on its way before it takes nothing back.
    fn keep(&self, run: &RunId, at: Timestamp, answer: &PullRequestRecord) {
        let Ok(mut by_run) = self.0.lock() else {
            return;
        };
        let merged = |said: &Said| said.state == PullRequestState::Merged;
        let known = by_run.get(run).and_then(|asked| asked.said.as_ref());
        if known.is_some_and(merged) && answer.state != PullRequestState::Merged {
            return;
        }
        let merge_commit = answer
            .merge_commit_sha
            .clone()
            .filter(|_| answer.state == PullRequestState::Merged);
        let said = Some(Said {
            state: answer.state,
            merge_commit,
        });
        let answered = Asked {
            at,
            unanswered: false,
            said,
        };
        by_run.insert(run.clone(), answered);
    }

    /// The forge did not answer about `run`. Returns whether that is news.
    fn went_unanswered(&self, run: &RunId) -> bool {
        let Ok(mut by_run) = self.0.lock() else {
            return false;
        };
        by_run
            .get_mut(run)
            .is_some_and(|asked| !std::mem::replace(&mut asked.unanswered, true))
    }

    /// Whether what is known of the pull request of `run` may no longer be so: the forge did not
    /// answer the last time somebody asked.
    pub(crate) fn is_stale(&self, run: &RunId) -> bool {
        let by_run = self.0.lock();
        by_run.is_ok_and(|by_run| by_run.get(run).is_some_and(|asked| asked.unanswered))
    }

    /// Takes the next question about `run`, unless one went out in the last `every` milliseconds:
    /// two readers at once send one.
    fn take_turn(&self, run: &RunId, at: Timestamp, every: i64) -> bool {
        let Ok(mut by_run) = self.0.lock() else {
            return false;
        };
        match by_run.get_mut(run) {
            Some(asked) if at.as_millis().saturating_sub(asked.at.as_millis()) < every => false,
            Some(asked) => {
                asked.at = at;
                true
            }
            None => {
                let first = Asked {
                    at,
                    unanswered: false,
                    said: None,
                };
                by_run.insert(run.clone(), first);
                true
            }
        }
    }

    /// Writes in the view of a run that ended what the forge last said of its pull request.
    pub(crate) fn show_in(&self, view: &mut RunView) {
        let Some(shown) = view
            .pull_request
            .as_mut()
            .filter(|_| view.status.is_final())
        else {
            return;
        };
        let Ok(by_run) = self.0.lock() else {
            return;
        };
        if let Some(said) = by_run.get(&view.id).and_then(|asked| asked.said.as_ref()) {
            shown.state = said.state.name().to_string();
            shown.merge_commit.clone_from(&said.merge_commit);
        }
    }

    pub(crate) fn forget(&self, run: &RunId) {
        if let Ok(mut by_run) = self.0.lock() {
            by_run.remove(run);
        }
    }
}

impl Engine {
    /// Keeps what the forge answered about the pull request of `run`, which ended, and tells
    /// whoever follows the run when that changes its view.
    pub(crate) fn keep_forge_answer(
        &self,
        run: &RunId,
        answer: &PullRequestRecord,
    ) -> Result<RunView, ProtocolError> {
        let mut view = self.get_run(run)?;
        let known = view.pull_request.clone();
        let was_stale = self.ended_pull_requests.is_stale(run);
        self.ended_pull_requests.keep(run, self.now(), answer);
        self.ended_pull_requests.show_in(&mut view);
        if was_stale || view.pull_request != known {
            self.emit_run_event(run);
        }
        Ok(view)
    }

    /// Asks the forge what became of the pull request of `run`, which somebody reads, when the
    /// run ended before the forge had the last word. The reader does not wait for the question it
    /// returns. One goes out per run every `forge.poll`, and none when that is zero.
    pub fn follow_pull_request(self: &Arc<Self>, run: &RunView) -> Option<JoinHandle<()>> {
        let shown = run.pull_request.as_ref()?;
        if !run.status.is_final() || shown.state == PullRequestState::Merged.name() {
            return None;
        }
        let seconds = self.load_config_arc().run.forge.poll.0;
        let every = i64::try_from(seconds.saturating_mul(1_000)).unwrap_or(i64::MAX);
        if every == 0
            || !self
                .ended_pull_requests
                .take_turn(&run.id, self.now(), every)
        {
            return None;
        }
        let engine = Arc::clone(self);
        let run = run.id.clone();
        Some(tokio::spawn(async move {
            let answer = engine.sync_run(&run, Actor::engine()).await;
            if answer.is_err() && engine.ended_pull_requests.went_unanswered(&run) {
                engine.emit_run_event(&run);
            }
        }))
    }
}
