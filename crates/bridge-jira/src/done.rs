//! When an issue is done.
//!
//! An issue can have a run in each of several projects, so the end of one run does not say that the
//! issue is done. It is when no other run of it is open and one of them finished.
//!
//! A person can close the last run. The issue is done then when a run finished after the closed one
//! had started, because the two were work of the same time. A run that finished before says nothing:
//! somebody opened the issue again, started a run and closed it, and the issue stays as they left it.
//!
//! The daemon is asked each time an event can be the last one, so the answer is right after a
//! restart too. It does not tell a run that it is about to start, and one request can start several,
//! so [`Requests`] counts those that wait for its answer and Done waits for them, in a task of its
//! own. A connector that stops in between leaves that issue where it is.

use std::sync::Arc;

use tokio::sync::watch;
use yunta_client::bridge::runs_of_ticket;
use yunta_client::http::HttpClient;
use yunta_domain::document::Receipt;
use yunta_domain::event::RunStatus;
use yunta_domain::id::RunId;
use yunta_domain::ingestion::WorkItemEnvelope;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::RunIdParams;
use yunta_protocol::views::RunView;

/// What is left of an issue when a run of it ends.
#[derive(Default)]
pub(super) struct RestOfIssue {
    /// The other runs that are not over.
    pub(super) open: Vec<RunView>,
    pub(super) done: Done,
}

/// Whether an issue is done.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Done {
    Yes,
    #[default]
    No,
    /// Yes, unless a request of the issue that waits for its answer brings another run.
    Waits,
}

impl RestOfIssue {
    /// Asks the daemon for the other runs of `issue`, of the site `site_id`, now that `run` is over.
    /// `was_closed` when a person closed it. `requests` are the ones that wait for an answer.
    pub(super) async fn after(
        run: &RunId,
        was_closed: bool,
        client: &HttpClient,
        requests: &Requests,
        (site_id, issue): (&str, &str),
    ) -> Result<Self, ProtocolError> {
        // Before the runs are read and after: a request that gets its answer in between brought a run
        // that is not among them.
        let requested = requests.has(issue);
        let fingerprint = WorkItemEnvelope::jira_fingerprint(site_id, issue);
        let mut others = runs_of_ticket(client, fingerprint, None).await?;
        others.retain(|other| other.id != *run);
        let (over, open): (Vec<_>, Vec<_>) =
            (others.into_iter()).partition(|other| other.status.is_final());
        let is_done =
            open.is_empty() && (!was_closed || one_finished_since(client, &over, run).await?);
        let done = match (is_done, requested || requests.has(issue)) {
            (false, _) => Done::No,
            (true, true) => Done::Waits,
            (true, false) => Done::Yes,
        };
        Ok(Self { open, done })
    }
}

/// Whether one of `others` finished after `run` had started.
async fn one_finished_since(
    client: &HttpClient,
    others: &[RunView],
    run: &RunId,
) -> Result<bool, ProtocolError> {
    let finished = (others.iter()).filter(|other| other.status == RunStatus::Finished);
    for other in finished {
        // The id of a run begins with the time it started.
        if other.id > *run {
            return Ok(true);
        }
        let of_other = RunIdParams {
            run_id: other.id.clone(),
        };
        let receipt: Receipt = match client.call("run.receipt", &of_other).await {
            Ok(receipt) => receipt,
            Err(error) if error.code == ErrorCode::Unavailable => return Err(error),
            // An issue left open is moved by hand. One moved by mistake goes unseen.
            Err(_) => continue,
        };
        let finished_at = u64::try_from(receipt.created_at.as_millis()).unwrap_or_default();
        if *run <= RunId::from_parts(finished_at, u128::MAX) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The issue of each request that waits for the daemon's answer.
#[derive(Clone, Default)]
pub(super) struct Requests(Arc<watch::Sender<Vec<String>>>);

impl Requests {
    /// Counts a request of `issue` until what it returns is dropped.
    pub(super) fn begin(&self, issue: &str) -> Request {
        self.0.send_modify(|waiting| waiting.push(issue.into()));
        Request {
            all: self.clone(),
            issue: issue.into(),
        }
    }

    pub(super) fn has(&self, issue: &str) -> bool {
        self.0.borrow().iter().any(|waiting| waiting == issue)
    }

    /// Waits until no request of `issue` waits.
    pub(super) async fn answered(&self, issue: &str) {
        let mut waiting = self.0.subscribe();
        let answered = waiting.wait_for(|waiting| !waiting.iter().any(|other| other == issue));
        // best-effort: it fails only without a sender, and `self` holds one.
        let _ = answered.await;
    }
}

/// A request that waits for the daemon's answer.
pub(super) struct Request {
    all: Requests,
    issue: String,
}

impl Drop for Request {
    fn drop(&mut self) {
        self.all.0.send_modify(|waiting| {
            if let Some(at) = waiting.iter().position(|issue| *issue == self.issue) {
                waiting.swap_remove(at);
            }
        });
    }
}
