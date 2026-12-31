//! The first GraphQL read selects just the requested evidence. Every additional
//! page repeats the identity of the revision it describes. REST comparisons and
//! discussions are bracketed by reads of the pull request so a push or retarget
//! cannot combine facts about two revisions.

mod ci;
mod discussion;
mod settings;

use std::collections::BTreeSet;

use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use yunta_domain::pull_request::{PullRequestFacts, ReviewState};
use yunta_forge::port::{
    ForgeError, PullRequestNeeds, PullRequestObservation, PullRequestRecord, PullRequestState,
};

use super::{
    map_github_error, AsyncGitHubClient, RetryPolicy, MAX_GITHUB_RESPONSE_BYTES, MAX_REVIEW_PAGES,
};

/// Every page must identify the same publication, even if the pull request number stays put.
const IDENTITY: &str = "id number state updatedAt baseRefName baseRefOid headRefName headRefOid";

/// Ask for at most GitHub's limit per page. Cursors belong to one connection at a time.
const THREADS: &str = "reviewThreads(first:100,after:$after) {
    totalCount pageInfo { hasNextPage endCursor }
    nodes { id isResolved }
}";

const REVIEWS: &str = "latestOpinionatedReviews(first:100,after:$after) {
    totalCount pageInfo { hasNextPage endCursor }
    nodes { id state author { __typename login } commit { oid } }
}";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Revision {
    id: String,
    number: u64,
    state: String,
    updated_at: String,
    base_ref_name: String,
    base_ref_oid: String,
    head_ref_name: String,
    head_ref_oid: String,
}

/// Raw fields distinguish an explicit null from a field the provider omits.
struct Snapshot {
    revision: Revision,
    raw: Value,
    observation: PullRequestObservation,
}

fn incomplete(field: &str) -> ForgeError {
    ForgeError::Transport(format!(
        "GitHub returned incomplete pull request data for {field}"
    ))
}

fn changed() -> ForgeError {
    ForgeError::Conflict("the pull request changed while GitHub was reporting its status".into())
}

fn refused(error: &Value) -> bool {
    matches!(
        error.get("type").and_then(Value::as_str),
        Some("FORBIDDEN" | "UNAUTHORIZED")
    )
}

/// A field error invalidates the entire affected collection, even if GitHub includes
/// some rows. Errors in the identity or lifecycle still invalidate the whole read.
fn optional_field(error: &Value) -> Option<&str> {
    let [repo, pull, field, ..] = error.get("path")?.as_array()?.as_slice() else {
        return None;
    };
    if repo != "repository" || pull != "pullRequest" {
        return None;
    }
    match field.as_str()? {
        "baseRef"
        | "potentialMergeCommit"
        | "statusCheckRollup"
        | "latestOpinionatedReviews"
        | "reviewDecision"
        | "reviewThreads"
        | "mergeable"
        | "autoMergeRequest"
        | "isInMergeQueue" => field.as_str(),
        _ => None,
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, ForgeError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| incomplete(key))
}

impl Revision {
    fn read(raw: &Value) -> Result<Self, ForgeError> {
        let revision: Self = Self::deserialize(raw).map_err(|_| incomplete("revision"))?;
        if revision.id.is_empty()
            || revision.updated_at.is_empty()
            || revision.head_ref_oid.is_empty()
            || revision.base_ref_oid.is_empty()
            || revision.head_ref_name.is_empty()
            || revision.base_ref_name.is_empty()
        {
            return Err(incomplete("revision"));
        }
        Ok(revision)
    }

    fn verify(&self, raw: &Value) -> Result<(), ForgeError> {
        if *self != Self::read(raw)? {
            return Err(changed());
        }
        Ok(())
    }
}

impl AsyncGitHubClient {
    /// Enterprise Server exposes REST at /api/v3 and GraphQL at /api/graphql.
    fn graphql_url(&self) -> String {
        let root = self.config.api_base_url.trim_end_matches('/');
        let prefix = root
            .strip_suffix("/api/v3")
            .map_or_else(|| root.to_owned(), |host| format!("{host}/api"));
        format!("{prefix}/graphql")
    }

    async fn graphql(
        &self,
        query: &str,
        variables: Value,
        policy: RetryPolicy,
    ) -> Result<Value, ForgeError> {
        let body = json!({"query":query,"variables":variables});
        let (status, headers, response) = self
            .send_request(Method::POST, &self.graphql_url(), Some(&body), None, policy)
            .await?;
        if !status.is_success() {
            return Err(map_github_error(status, &headers, &response, None));
        }
        let mut envelope: Value =
            serde_json::from_str(&response).map_err(|_| incomplete("GraphQL response"))?;
        if let Some(errors) = envelope
            .as_object_mut()
            .and_then(|object| object.remove("errors"))
        {
            let errors = errors
                .as_array()
                .ok_or_else(|| incomplete("GraphQL errors"))?;
            for error in errors {
                if policy == RetryPolicy::IdempotentRead {
                    if let Some(field) = optional_field(error) {
                        let pull = envelope
                            .pointer_mut("/data/repository/pullRequest")
                            .and_then(Value::as_object_mut)
                            .ok_or_else(|| incomplete("pull request"))?;
                        pull.remove(field);
                        continue;
                    }
                }
                if refused(error) {
                    return Err(ForgeError::AuthRefused(
                        "GitHub denied access to pull request data".into(),
                    ));
                }
                return Err(incomplete("GraphQL operation"));
            }
        }
        envelope
            .get_mut("data")
            .filter(|data| data.is_object())
            .map(Value::take)
            .ok_or_else(|| incomplete("GraphQL data"))
    }

    async fn read_pull(
        &self,
        number: u64,
        selection: &str,
        cursor: Option<&str>,
    ) -> Result<Value, ForgeError> {
        let mut vars = Map::from_iter([
            ("owner".into(), json!(self.config.owner)),
            ("repo".into(), json!(self.config.repo)),
            ("number".into(), json!(number)),
        ]);
        let after = if selection.contains("$after") {
            vars.insert("after".into(), json!(cursor));
            ",$after:String"
        } else {
            ""
        };
        let query = format!(
            "query ObservePullRequest($owner:String!,$repo:String!,$number:Int!{after}) {{
                repository(owner:$owner,name:$repo) {{
                    pullRequest(number:$number) {{ {IDENTITY} {selection} }}
                }}
            }}"
        );
        let mut data = self
            .graphql(&query, Value::Object(vars), RetryPolicy::IdempotentRead)
            .await?;
        let raw = data
            .pointer_mut("/repository/pullRequest")
            .ok_or_else(|| incomplete("pull request"))?;
        if raw.is_null() {
            return Err(ForgeError::NotFound { number });
        }
        Ok(raw.take())
    }

    async fn snapshot(&self, number: u64, needs: PullRequestNeeds) -> Result<Snapshot, ForgeError> {
        let mut fields = String::from(
            "url title body isDraft mergeCommit { oid } headRepository { nameWithOwner }
             baseRepository { nameWithOwner } ",
        );
        if needs.auto_merge {
            fields.push_str(
                "autoMergeRequest(includeStack:true) { enabledAt }
                baseRepository { mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed } ",
            );
        }
        if needs.queue {
            fields.push_str("isInMergeQueue ");
        }
        if needs.mergeability {
            fields.push_str("mergeable ");
        }
        if needs.reviews {
            fields.push_str("reviewDecision ");
            fields.push_str(REVIEWS);
        }
        if needs.threads {
            fields.push_str(THREADS);
        }
        if needs.ci {
            fields.push_str(&ci::selection());
        }
        let raw = self.read_pull(number, &fields, None).await?;
        let revision = Revision::read(&raw)?;
        if revision.number != number {
            return Err(changed());
        }
        let state = match revision.state.as_str() {
            "OPEN" => PullRequestState::Open,
            "CLOSED" => PullRequestState::Closed,
            "MERGED" => PullRequestState::Merged,
            _ => return Err(incomplete("state")),
        };
        let expected = format!("{}/{}", self.config.owner, self.config.repo);
        let is_fork = [
            "/headRepository/nameWithOwner",
            "/baseRepository/nameWithOwner",
        ]
        .iter()
        .any(|path| {
            !raw.pointer(path)
                .and_then(Value::as_str)
                .is_some_and(|repo| repo.eq_ignore_ascii_case(&expected))
        });
        let record = PullRequestRecord {
            number,
            url: text(&raw, "url")?.to_owned(),
            head_branch: revision.head_ref_name.clone(),
            base_branch: revision.base_ref_name.clone(),
            head_sha: revision.head_ref_oid.clone(),
            title: text(&raw, "title")?.to_owned(),
            body: text(&raw, "body")?.to_owned(),
            state,
            draft: raw
                .get("isDraft")
                .and_then(Value::as_bool)
                .ok_or_else(|| incomplete("isDraft"))?,
            approved_head_sha: None,
            approved_by: None,
            is_fork,
            merge_commit_sha: raw
                .pointer("/mergeCommit/oid")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let mut facts = PullRequestFacts {
            head_sha: record.head_sha.clone(),
            base_sha: Some(revision.base_ref_oid.clone()),
            draft: Some(record.draft),
            wip: Some(settings::without_wip(&record.title).is_some()),
            ..PullRequestFacts::default()
        };
        if needs.auto_merge {
            facts.auto_merge = match raw.get("autoMergeRequest") {
                Some(Value::Null) => Some(false),
                Some(Value::Object(_)) => Some(true),
                _ => None,
            };
        }
        if needs.queue {
            facts.queued = raw.get("isInMergeQueue").and_then(Value::as_bool);
        }
        if needs.mergeability {
            facts.mergeable = match raw.get("mergeable").and_then(Value::as_str) {
                Some("MERGEABLE") => Some(true),
                Some("CONFLICTING") => Some(false),
                _ => None,
            };
        }
        Ok(Snapshot {
            revision,
            raw,
            observation: PullRequestObservation { record, facts },
        })
    }

    /// An inaccessible collection is unknown, distinct from a known empty collection.
    /// Reject repeated rows, changed totals and cycles during traversal.
    async fn nodes(
        &self,
        snapshot: &Snapshot,
        path: &str,
        selection: &str,
    ) -> Result<Option<Vec<Value>>, ForgeError> {
        let mut response = &snapshot.raw;
        let mut tail;
        let mut cursors = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut nodes = Vec::new();
        let mut bytes = 0usize;
        let mut expected = None;
        for _ in 0..MAX_REVIEW_PAGES {
            let Some(page) = response.pointer(path).filter(|value| !value.is_null()) else {
                return Ok(None);
            };
            let count = page
                .get("totalCount")
                .and_then(Value::as_u64)
                .ok_or_else(|| incomplete(path))?;
            if expected.replace(count).is_some_and(|prior| prior != count) {
                return Err(changed());
            }
            let rows = page
                .get("nodes")
                .and_then(Value::as_array)
                .ok_or_else(|| incomplete(path))?;
            for row in rows {
                let id = text(row, "id")?;
                if id.is_empty() || !ids.insert(id.to_owned()) {
                    return Err(incomplete(path));
                }
                bytes = bytes.saturating_add(row.to_string().len());
                if bytes > MAX_GITHUB_RESPONSE_BYTES {
                    return Err(incomplete(path));
                }
                nodes.push(row.clone());
            }
            let more = page
                .pointer("/pageInfo/hasNextPage")
                .and_then(Value::as_bool)
                .ok_or_else(|| incomplete(path))?;
            if !more {
                return (nodes.len() as u64 == count)
                    .then_some(Some(nodes))
                    .ok_or_else(|| incomplete(path));
            }
            let cursor = page
                .pointer("/pageInfo/endCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| incomplete(path))?;
            if rows.is_empty() || !cursors.insert(cursor.to_owned()) || nodes.len() as u64 >= count
            {
                return Err(incomplete(path));
            }
            let page = self
                .read_pull(snapshot.revision.number, selection, Some(cursor))
                .await?;
            snapshot.revision.verify(&page)?;
            if path.ends_with("/contexts") && page.pointer(path).is_some_and(|v| !v.is_null()) {
                ci::verify_rollup(&snapshot.raw, &page, path)?;
            }
            tail = page;
            response = &tail;
        }
        Err(incomplete(path))
    }

    pub(super) async fn observe(
        &mut self,
        number: u64,
        needs: PullRequestNeeds,
    ) -> Result<PullRequestObservation, ForgeError> {
        let mut snapshot = self.snapshot(number, needs).await?;
        if snapshot.observation.record.state != PullRequestState::Open {
            return Ok(snapshot.observation);
        }
        if needs.reviews && snapshot.raw.get("reviewDecision").is_some() {
            let review = self
                .nodes(&snapshot, "/latestOpinionatedReviews", REVIEWS)
                .await?
                .map(|rows| discussion::review(&snapshot, &rows))
                .transpose()?;
            let record = &mut snapshot.observation.record;
            match &review {
                Some(ReviewState::ChangesRequested) => {
                    record.state = PullRequestState::ChangesRequested
                }
                Some(ReviewState::Approved { head_sha, by }) => {
                    record.state = PullRequestState::Approved;
                    record.approved_head_sha = Some(head_sha.clone());
                    record.approved_by = Some(by.clone());
                }
                Some(ReviewState::Pending) | None => {}
            }
            snapshot.observation.facts.review = review;
        }
        if needs.threads {
            if let Some(threads) = self.nodes(&snapshot, "/reviewThreads", THREADS).await? {
                let mut unresolved = 0;
                for thread in threads {
                    if !thread
                        .get("isResolved")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| incomplete("isResolved"))?
                    {
                        unresolved += 1;
                    }
                }
                snapshot.observation.facts.unresolved_threads = Some(unresolved);
            }
        }
        if needs.ci {
            snapshot.observation.facts.ci = self.ci(&snapshot).await?;
        }
        if needs.mergeability {
            let revision = &snapshot.revision;
            let mut url = self.api_base.clone();
            url.path_segments_mut()
                .map_err(|_| incomplete("comparison URL"))?
                .pop_if_empty()
                .extend([
                    "repos",
                    &self.config.owner,
                    &self.config.repo,
                    "compare",
                    &format!("{}...{}", revision.base_ref_oid, revision.head_ref_oid),
                ]);
            url.query_pairs_mut().append_pair("per_page", "1");
            let (body, _) = self.get_cached_page(url.as_str(), None).await?;
            let compare: Value =
                serde_json::from_str(&body).map_err(|_| incomplete("comparison"))?;
            if compare.pointer("/base_commit/sha").and_then(Value::as_str)
                != Some(&revision.base_ref_oid)
            {
                return Err(changed());
            }
            snapshot.observation.facts.up_to_date = compare
                .get("behind_by")
                .and_then(Value::as_u64)
                .map(|n| n == 0);
        }
        if let Some(since) = needs.comments_since {
            snapshot.observation.facts.comments = self.comments(number, since).await?;
        }
        if needs.mergeability || needs.comments_since.is_some() {
            snapshot
                .revision
                .verify(&self.read_pull(number, "", None).await?)?;
        }
        Ok(snapshot.observation)
    }
}
