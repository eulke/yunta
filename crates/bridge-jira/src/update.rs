//! What happens in the runs, told on the issue that asked for them.
//!
//! An event brings a comment, a transition of the issue, a link to a pull request, or several of
//! them. The comment goes first and counts: an issue that has it has had the rest too, so an event
//! that is heard again changes nothing. A transition that Jira refuses, because the status of the
//! issue does not offer it, would be refused again, so the event is not held for it.

use std::sync::Arc;

use serde_json::Value;
use yunta_bridge::deliveries::Deliveries;
use yunta_bridge::domain::event::RunStatus;
use yunta_bridge::domain::id::{DecisionId, RunId};
use yunta_bridge::event_name;
use yunta_bridge::links::{self, Anchor};
use yunta_bridge::protocol::error::ProtocolError;
use yunta_bridge::protocol::methods::{DecisionGetParams, PublicEventRecord, RunIdParams};
use yunta_bridge::protocol::views::{DecisionView, RunView};
use yunta_bridge::refusal::is_for_later;
use yunta_bridge::written_command::run_name;

use crate::adf::markdown_to_adf;
use crate::api::{CommentCause, JiraApiClient};
use crate::comment::{jira_review, jira_status, linked_jira_update, receipt_markdown, still_going};
use crate::done::{Done, RestOfIssue};
use crate::issue::Issue;
use crate::Jira;

/// Comment, remote link and transition that an event of a run brings to its issue.
struct IssueUpdate {
    run_id: RunId,
    /// The name of the event.
    event: String,
    issue: Issue,
    /// The comment, in ADF. `None` when the event only moves the issue.
    comment: Option<Value>,
    transition_id: Option<String>,
    /// Whether the issue is done once the requests of it that wait for an answer bring no other run.
    done_waits: bool,
    pr_url: Option<String>,
}

impl Jira {
    /// Tells what `event` brings to the people who read its issue.
    pub(crate) async fn tell(
        self: Arc<Self>,
        event: PublicEventRecord,
    ) -> Result<(), ProtocolError> {
        let Some(api) = self.api.clone() else {
            return Ok(());
        };
        let Some(update) = self.update(&event).await? else {
            return Ok(());
        };
        let did = deliver(&api, &self.deliveries, &update).await?;
        if did && update.done_waits {
            // The next events do not wait for it.
            let was_closed = event.kind == "run_closed";
            let mut stopping = self.stopping.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = self.move_to_done_later(&api, &update, was_closed) => {}
                    _ = stopping.wait_for(|stopping| *stopping) => {}
                }
            });
        }
        Ok(())
    }

    /// The issue that started `run`, when it is one of the site of this bridge.
    fn issue_of(&self, run: &RunView) -> Option<Issue> {
        let mut issues = self.bridge.things_of(run).filter_map(Issue::parse);
        issues.find(|issue| {
            issue.site() == self.config.site_id
                && self
                    .config
                    .projects
                    .as_ref()
                    .is_none_or(|projects| projects.contains(issue.project()))
        })
    }

    /// What an event of a run changes in the issue that started it, or `None` when it changes
    /// nothing. The run of a team changes nothing, also when the team lets this bridge read it: more
    /// people read the issue than work in the team.
    ///
    /// An event that can be the last one of the issue moves it to Done, when [`done`] says so. An
    /// event can be read long after it happened, so what a run that is over did before its end no
    /// longer moves the issue. What the merge queue says always comes after that end.
    ///
    /// [`done`]: crate::done
    async fn update(&self, ev: &PublicEventRecord) -> Result<Option<IssueUpdate>, ProtocolError> {
        let transitions = &self.config.transitions;
        let can_be_done = matches!(
            ev.kind.as_str(),
            "run_finished" | "run_closed" | "merge_queue_merged"
        );
        let transition_id = match ev.kind.as_str() {
            _ if can_be_done => transitions.done.clone(),
            "pull_request_opened" => transitions.in_review.clone(),
            "decision_opened" | "run_stopped" | "merge_queue_evicted" => {
                transitions.needs_human.clone()
            }
            "run_resumed" => None,
            _ => return Ok(None),
        };
        if self.bridge.has_workspaces().await? {
            return Ok(None);
        }
        let params = RunIdParams {
            run_id: ev.run_id.clone(),
        };
        let run: RunView = self.bridge.call("run.get", &params).await?;
        let Some(issue) = self.issue_of(&run) else {
            return Ok(None);
        };
        let was_closed = ev.kind == "run_closed";
        let mut rest = RestOfIssue::default();
        let moves = if can_be_done {
            rest = self.rest_of(&issue, &run.id, was_closed).await?;
            rest.done == Done::Yes
        } else {
            ev.kind == "merge_queue_evicted" || !run.status.is_final()
        };
        let mut update = IssueUpdate {
            run_id: ev.run_id.clone(),
            event: event_name(ev),
            issue,
            comment: None,
            transition_id: transition_id.filter(|_| moves),
            done_waits: rest.done == Done::Waits,
            pr_url: None,
        };
        if was_closed {
            // Who closed the run knows it, so the issue moves without a comment.
            return Ok((update.transition_id.is_some() || update.done_waits).then_some(update));
        }
        let link = || self.link(|at| links::run(at, &run.id));
        let markdown = match ev.kind.as_str() {
            "decision_opened" => match self.question(&run, ev).await? {
                Some(question) => question,
                None => return Ok(None),
            },
            "run_finished" if run.status == RunStatus::Finished => {
                let mut message = format!("Run {} finished.", run_name(&run));
                message.push_str(&still_going(&rest.open));
                match self.bridge.receipt(&run.id).await? {
                    Some(receipt) => {
                        message.push_str("\n\n");
                        message.push_str(&receipt_markdown(&receipt));
                    }
                    None => message.push_str(" The bridge cannot read the receipt."),
                }
                let link = self.link(|at| links::receipt(at, &run.id));
                linked_jira_update(&message, "Open receipt in Yunta", link.as_deref())
            }
            "pull_request_opened" => {
                let Some(url) = ev
                    .payload
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(|url| url::Url::parse(url).ok())
                    .filter(|url| {
                        matches!(url.scheme(), "http" | "https")
                            && url.username().is_empty()
                            && url.password().is_none()
                    })
                else {
                    return Ok(None);
                };
                let message = format!(
                    "Yunta opened a [pull request]({url}) for run {}.",
                    run_name(&run)
                );
                update.pr_url = Some(url.to_string());
                linked_jira_update(&message, "Inspect run in Yunta", link().as_deref())
            }
            _ => {
                let Some(mut message) = jira_status(&run, &ev.kind) else {
                    return Ok(None);
                };
                message.push_str(&still_going(&rest.open));
                linked_jira_update(&message, "Inspect run in Yunta", link().as_deref())
            }
        };
        update.comment = Some(markdown_to_adf(&markdown));
        Ok(Some(update))
    }

    /// What the decision that `opened` names asks, while it can be answered.
    async fn question(
        &self,
        run: &RunView,
        opened: &PublicEventRecord,
    ) -> Result<Option<String>, ProtocolError> {
        if run.status.is_final() || run.status == RunStatus::Stopped {
            return Ok(None);
        }
        let named = opened.payload.get("decision").and_then(Value::as_str);
        let Some(decision_id) = named.and_then(|id| DecisionId::parse(id).ok()) else {
            return Ok(None);
        };
        let of_run = DecisionGetParams {
            run_id: run.id.clone(),
            decision_id,
            text: None,
            notes: Vec::new(),
        };
        let decision: DecisionView = self.bridge.call("decision.get", &of_run).await?;
        if !decision.asks_person() {
            return Ok(None);
        }
        let anchor = Anchor::of(&decision);
        let link = self.link(|at| links::decision(at, &run.id, &decision.id, &anchor));
        Ok(Some(jira_review(&decision, run, link.as_deref())))
    }

    /// The address `to` builds, when somebody said where people open Yunta.
    fn link(&self, to: impl FnOnce(&str) -> Result<String, ProtocolError>) -> Option<String> {
        to(self.config.public_url.as_deref()?).ok()
    }

    async fn rest_of(
        &self,
        issue: &Issue,
        run: &RunId,
        was_closed: bool,
    ) -> Result<RestOfIssue, ProtocolError> {
        RestOfIssue::after(run, was_closed, &self.bridge, &self.requests, issue).await
    }

    /// Moves the issue of `update` to Done once no request of it waits, when it is done then too.
    /// `was_closed` when a person closed the run of `update`.
    async fn move_to_done_later(
        &self,
        api: &JiraApiClient,
        update: &IssueUpdate,
        was_closed: bool,
    ) {
        let IssueUpdate { issue, run_id, .. } = update;
        loop {
            self.requests.answered(issue.key()).await;
            let rest = self.rest_of(issue, run_id, was_closed).await;
            match rest.map(|rest| rest.done) {
                Ok(Done::Waits) => {}
                Ok(Done::No) => return,
                Ok(Done::Yes) => {
                    if let Some(done) = &self.config.transitions.done {
                        move_issue(api, update, done).await;
                    }
                    return;
                }
                Err(error) if is_for_later(&error) => {
                    tokio::time::sleep(self.config.poll_interval).await;
                }
                Err(error) => {
                    tracing::warn!(
                        issue_key = %issue.key(),
                        %run_id,
                        %error,
                        "The bridge cannot tell whether the issue is done, so it stays where it is."
                    );
                    return;
                }
            }
        }
    }
}

/// Does what `update` says and tells whether it did: an event that the issue has already does
/// nothing.
async fn deliver(
    api: &JiraApiClient,
    deliveries: &Deliveries,
    update: &IssueUpdate,
) -> Result<bool, ProtocolError> {
    let IssueUpdate { run_id, event, .. } = update;
    let issue_key = update.issue.key();
    if let Some(comment) = &update.comment {
        let cause = CommentCause::Event { name: event };
        let mut is_posted = false;
        let posted = async {
            // Right also after a restart that lost the file of what was posted.
            if !api.has_delivery_comment(issue_key, cause).await? {
                api.post_comment(issue_key, comment, cause).await?;
                is_posted = true;
            }
            Ok(())
        };
        let kept = deliveries.once(&format!("comment/{event}"), posted).await;
        if !is_posted {
            return kept.map(|()| false);
        }
        if let Err(error) = kept {
            // The comment is there, so the event does not come again and the rest goes with it.
            tracing::warn!(%issue_key, %run_id, %error, "a comment is posted and not written down");
        }
    }

    // A transition that is set up wrong, or that fails now, neither repeats the comment nor holds
    // the events after this one.
    if let Some(pr_url) = &update.pr_url {
        let title = format!("Yunta PR ({run_id})");
        if let Err(error) = api.add_remote_link(issue_key, pr_url, &title).await {
            tracing::warn!(%issue_key, %run_id, %error, "failed adding Jira PR remote link");
        }
    }
    if let Some(transition) = &update.transition_id {
        move_issue(api, update, transition).await;
    }
    Ok(true)
}

async fn move_issue(api: &JiraApiClient, update: &IssueUpdate, transition: &str) {
    let issue_key = update.issue.key();
    if let Err(error) = api.transition_issue(issue_key, transition).await {
        tracing::warn!(
            %issue_key,
            run_id = %update.run_id,
            transition_id = %transition,
            %error,
            "Jira keeps the update. Check the issue transition and permissions, then move the issue manually."
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::api::tests::jira;
    use crate::api::JIRA_BRIDGE_PROPERTY_KEY;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn update() -> IssueUpdate {
        IssueUpdate {
            run_id: RunId::example(),
            event: "the stop".into(),
            issue: Issue::new("acme", "PAY-10"),
            comment: None,
            transition_id: None,
            done_waits: false,
            pr_url: None,
        }
    }

    /// Jira refuses a transition the status of an issue does not offer, such as Done from Done. The
    /// event is delivered all the same, because Jira would refuse it again.
    #[tokio::test]
    async fn a_transition_that_jira_refuses_leaves_the_event_delivered() {
        let refused = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&refused);
        let app = Router::new().route(
            "/rest/api/3/issue/PAY-10/transitions",
            post(move || async move {
                count.fetch_add(1, Ordering::SeqCst);
                StatusCode::BAD_REQUEST
            }),
        );
        let last_run_closed = IssueUpdate {
            transition_id: Some("41".into()),
            ..update()
        };
        let deliveries = Deliveries::open(None).await;
        let did = deliver(&jira(app).await, &deliveries, &last_run_closed).await;
        assert!(did.unwrap());
        assert_eq!(refused.load(Ordering::SeqCst), 1);
    }

    /// The issue can have moved on since, so an event that it has already moves it no more, also when
    /// only Jira remembers.
    #[tokio::test]
    async fn replay_after_restart_keeps_the_newer_issue_status() {
        let prior = json!({"properties": [{"key": JIRA_BRIDGE_PROPERTY_KEY, "value": {
            "origin": "bridge-jira", "run_event": "the stop",
        }}]});
        let writes = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&writes);
        let app = Router::new()
            .route(
                "/rest/api/3/issue/PAY-10/comment",
                get(|| async move { Json(json!({"comments": [prior], "total": 1})) }),
            )
            .fallback(move || async move {
                count.fetch_add(1, Ordering::SeqCst);
                StatusCode::NO_CONTENT
            });
        let review = IssueUpdate {
            comment: Some(markdown_to_adf("Review")),
            transition_id: Some("21".into()),
            pr_url: Some("https://review.example/pull/1".into()),
            ..update()
        };
        let deliveries = Deliveries::open(None).await;
        let did = deliver(&jira(app).await, &deliveries, &review).await;
        assert!(!did.unwrap());
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }

    /// A comment that is posted is not posted again, so whatever goes with it goes then or never.
    #[tokio::test]
    async fn an_event_moves_its_issue_when_its_comment_cannot_be_written_down() {
        let writes = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&writes);
        let app = Router::new()
            .route(
                "/rest/api/3/issue/PAY-10/comment",
                get(|| async { Json(json!({"comments": [], "total": 0})) })
                    .post(|| async { StatusCode::CREATED }),
            )
            .fallback(move || async move {
                count.fetch_add(1, Ordering::SeqCst);
                StatusCode::NO_CONTENT
            });
        let folder = tempfile::tempdir().unwrap();
        let taken = folder.path().join("taken");
        std::fs::write(&taken, "a file, not a folder").unwrap();
        let deliveries = Deliveries::open(Some(taken.join("deliveries.log"))).await;
        let review = IssueUpdate {
            comment: Some(markdown_to_adf("Review")),
            transition_id: Some("21".into()),
            ..update()
        };
        let api = jira(app).await;
        for did in [true, false] {
            assert_eq!(deliver(&api, &deliveries, &review).await.unwrap(), did);
        }
        assert_eq!(writes.load(Ordering::SeqCst), 1);
    }
}
