//! An opinionated review decides approval. An ordinary comment, review body
//! or inline reply can independently wake a gate. Their REST ids are local to
//! each collection, and an edit must never look like a new comment.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;
use url::Url;
use yunta_domain::id::Timestamp;
use yunta_domain::pull_request::{PullRequestComment, ReviewState};
use yunta_forge::port::ForgeError;

use super::{
    incomplete, text, AsyncGitHubClient, Snapshot, MAX_GITHUB_RESPONSE_BYTES, MAX_REVIEW_PAGES,
};
use crate::github::{eligible_human_reviewer, GhUser};

pub(super) fn review(snapshot: &Snapshot, rows: &[Value]) -> Result<ReviewState, ForgeError> {
    let decision = snapshot
        .raw
        .get("reviewDecision")
        .ok_or_else(|| incomplete("review decision"))?;
    match decision.as_str() {
        Some("CHANGES_REQUESTED") => return Ok(ReviewState::ChangesRequested),
        Some("APPROVED" | "REVIEW_REQUIRED") => {}
        None if decision.is_null() => {}
        _ => return Err(incomplete("review decision")),
    }
    let mut approver = None;
    let mut authors = BTreeSet::new();
    for row in rows {
        let state = text(row, "state")?;
        if state == "CHANGES_REQUESTED" {
            return Ok(ReviewState::ChangesRequested);
        }
        let Some(author) = row.get("author").filter(|author| !author.is_null()) else {
            continue;
        };
        if text(author, "__typename")? != "User" {
            continue;
        }
        let user = GhUser {
            login: text(author, "login")?.to_owned(),
            user_type: Some("User".to_owned()),
        };
        let Some(login) = eligible_human_reviewer(Some(&user)) else {
            continue;
        };
        if !authors.insert(login.to_ascii_lowercase()) {
            return Err(incomplete("latest reviews"));
        }
        if state == "APPROVED"
            && row.pointer("/commit/oid").and_then(Value::as_str)
                == Some(&snapshot.revision.head_ref_oid)
        {
            approver = Some(login.to_owned());
        }
    }
    if let Some(by) = approver {
        if decision.as_str() != Some("REVIEW_REQUIRED") {
            return Ok(ReviewState::Approved {
                head_sha: snapshot.revision.head_ref_oid.clone(),
                by,
            });
        }
    }
    Ok(ReviewState::Pending)
}

#[derive(Deserialize)]
struct Comment {
    id: u64,
    created_at: Option<String>,
    submitted_at: Option<String>,
    user: Option<GhUser>,
    body: Option<String>,
    html_url: Option<String>,
}

impl AsyncGitHubClient {
    pub(super) async fn comments(
        &mut self,
        number: u64,
        since: Timestamp,
    ) -> Result<Vec<PullRequestComment>, ForgeError> {
        // REST filters by modification time, exclusive to the second. Match creation time below.
        let earliest =
            jiff::Timestamp::from_second(since.as_millis().saturating_sub(1).div_euclid(1_000))
                .map_err(|_| incomplete("comment time"))?
                .to_string();
        let mut comments = BTreeMap::new();
        let mut bytes = 0usize;
        for (kind, route) in [
            ("comment", format!("/issues/{number}/comments")),
            ("review", format!("/pulls/{number}/reviews")),
            ("reply", format!("/pulls/{number}/comments")),
        ] {
            let mut url =
                Url::parse(&self.repo_url(&route)).map_err(|_| incomplete("comments URL"))?;
            url.query_pairs_mut().append_pair("per_page", "100");
            if kind != "review" {
                url.query_pairs_mut().append_pair("since", &earliest);
            }
            let mut seen = BTreeSet::new();
            let mut next = Some(url.to_string());
            while let Some(page) = next {
                if seen.len() >= MAX_REVIEW_PAGES || !seen.insert(page.clone()) {
                    return Err(incomplete("comment pages"));
                }
                let (body, following) = self.get_cached_page(&page, Some(number)).await?;
                bytes = bytes.saturating_add(body.len());
                if bytes > MAX_GITHUB_RESPONSE_BYTES {
                    return Err(incomplete("comments"));
                }
                let rows: Vec<Comment> =
                    serde_json::from_str(&body).map_err(|_| incomplete("comments"))?;
                for row in rows {
                    let created = if kind == "review" {
                        row.submitted_at
                    } else {
                        row.created_at
                    };
                    let Some(created) = created else {
                        // An unsubmitted review is private to its author.
                        continue;
                    };
                    let instant: jiff::Timestamp =
                        created.parse().map_err(|_| incomplete("comment date"))?;
                    let created_at = Timestamp::from_millis(instant.as_millisecond());
                    let Some(body) = row.body.filter(|body| !body.trim().is_empty()) else {
                        continue;
                    };
                    if created_at < since || body.contains(crate::BRIDGE_COMMENT_MARK) {
                        continue;
                    }
                    let id = format!("{kind}:{}", row.id);
                    comments.insert(
                        id.clone(),
                        PullRequestComment {
                            id,
                            created_at,
                            author: row.user.map(|user| user.login).unwrap_or_default(),
                            body,
                            url: row.html_url,
                        },
                    );
                }
                next = following;
            }
        }
        let mut comments: Vec<_> = comments.into_values().collect();
        comments.sort_by_key(|comment| comment.created_at);
        Ok(comments)
    }
}
