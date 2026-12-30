//! GitHub prefers results on the test merge when it has checks. Verify both parents
//! before accepting them. Branch protection and active rulesets can require checks
//! that are still missing from the rollup.

use std::collections::BTreeSet;

use serde_json::Value;
use yunta_domain::pull_request::{CiState, PullRequestCheck, PullRequestCi};
use yunta_forge::port::ForgeError;

use super::{changed, incomplete, text, AsyncGitHubClient, Snapshot};

const ROLLUP: &str = "statusCheckRollup { state contexts(first:100,after:$after) {
    totalCount pageInfo { hasNextPage endCursor }
    nodes {
        __typename
        ... on CheckRun { id name status conclusion detailsUrl checkSuite { app { databaseId } } }
        ... on StatusContext { id context state targetUrl }
    }
}}";

const RULES: &str = "baseRef {
    branchProtectionRule { requiresStatusChecks requiredStatusChecks { context app { databaseId } } }
    rules(first:100,after:$after) {
        totalCount pageInfo { hasNextPage endCursor }
        nodes { id type parameters {
            ... on RequiredStatusChecksParameters { requiredStatusChecks { context integrationId } }
        } }
    }
}";

const HEAD_CHECKS: &str = "/statusCheckRollup/contexts";
const MERGE_CHECKS: &str = "/potentialMergeCommit/statusCheckRollup/contexts";

fn merge_selection() -> String {
    format!(
        "potentialMergeCommit {{ oid parents(first:2) {{ totalCount nodes {{ oid }} }} {ROLLUP} }}"
    )
}

pub(super) fn selection() -> String {
    format!("{RULES} {ROLLUP} {}", merge_selection())
}

pub(super) fn verify_rollup(first: &Value, next: &Value, path: &str) -> Result<(), ForgeError> {
    let state = path.replace("/contexts", "/state");
    if first.pointer(&state) != next.pointer(&state)
        || (path == MERGE_CHECKS
            && first.pointer("/potentialMergeCommit/oid")
                != next.pointer("/potentialMergeCommit/oid"))
    {
        return Err(changed());
    }
    Ok(())
}

fn status(state: &str) -> Result<CiState, ForgeError> {
    match state {
        "SUCCESS" => Ok(CiState::Passed),
        "PENDING" | "EXPECTED" => Ok(CiState::Pending),
        "FAILURE" | "ERROR" => Ok(CiState::Failed),
        _ => Err(incomplete("commit status")),
    }
}

fn check(row: &Value) -> Result<(PullRequestCheck, Option<u64>), ForgeError> {
    let (name, state, url, app) = match text(row, "__typename")? {
        "CheckRun" => {
            let state = match text(row, "status")? {
                "COMPLETED" => match text(row, "conclusion")? {
                    "SUCCESS" | "NEUTRAL" | "SKIPPED" => CiState::Passed,
                    "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "CANCELLED" | "STALE"
                    | "STARTUP_FAILURE" => CiState::Failed,
                    _ => return Err(incomplete("check run conclusion")),
                },
                "QUEUED" | "IN_PROGRESS" | "PENDING" | "WAITING" | "REQUESTED" => CiState::Pending,
                _ => return Err(incomplete("check run status")),
            };
            (
                text(row, "name")?,
                state,
                "detailsUrl",
                row.pointer("/checkSuite/app/databaseId")
                    .and_then(Value::as_u64),
            )
        }
        "StatusContext" => (
            text(row, "context")?,
            status(text(row, "state")?)?,
            "targetUrl",
            None,
        ),
        _ => return Err(incomplete("check type")),
    };
    if name.trim().is_empty() {
        return Err(incomplete("check name"));
    }
    Ok((
        PullRequestCheck {
            name: name.to_owned(),
            state,
            url: row.get(url).and_then(Value::as_str).map(str::to_owned),
        },
        app,
    ))
}

type Required = BTreeSet<(String, Option<u64>)>;

fn add_requirements(
    required: &mut Required,
    checks: &Value,
    app_path: &str,
) -> Result<(), ForgeError> {
    let rows = checks
        .as_array()
        .ok_or_else(|| incomplete("required status checks"))?;
    for row in rows {
        let name = text(row, "context")?;
        let app = match row.pointer(app_path) {
            Some(Value::Null) => None,
            Some(id) => Some(
                id.as_u64()
                    .ok_or_else(|| incomplete("required check provider"))?,
            ),
            None if row.get("app").is_some_and(Value::is_null) => None,
            None => return Err(incomplete("required check provider")),
        };
        required.insert((name.to_owned(), app));
    }
    Ok(())
}

impl AsyncGitHubClient {
    async fn requirements(&self, snapshot: &Snapshot) -> Result<Option<Required>, ForgeError> {
        let mut required = Required::new();
        let Some(protection) = snapshot.raw.pointer("/baseRef/branchProtectionRule") else {
            return Ok(None);
        };
        if !protection.is_null()
            && protection
                .get("requiresStatusChecks")
                .and_then(Value::as_bool)
                .ok_or_else(|| incomplete("base branch protection"))?
        {
            let checks = protection
                .get("requiredStatusChecks")
                .ok_or_else(|| incomplete("branch checks"))?;
            add_requirements(&mut required, checks, "/app/databaseId")?;
        }
        let Some(rules) = self.nodes(snapshot, "/baseRef/rules", RULES).await? else {
            return Ok(None);
        };
        for rule in rules {
            if text(&rule, "type")? == "REQUIRED_STATUS_CHECKS" {
                let checks = rule
                    .pointer("/parameters/requiredStatusChecks")
                    .ok_or_else(|| incomplete("ruleset checks"))?;
                add_requirements(&mut required, checks, "/integrationId")?;
            }
        }
        Ok(Some(required))
    }

    pub(super) async fn ci(
        &self,
        snapshot: &Snapshot,
    ) -> Result<Option<PullRequestCi>, ForgeError> {
        let raw = &snapshot.raw;
        let revision = &snapshot.revision;
        let (Some(merge), Some(mut rollup)) = (
            raw.get("potentialMergeCommit"),
            raw.get("statusCheckRollup"),
        ) else {
            return Ok(None);
        };
        let mut evaluated_sha = revision.head_ref_oid.clone();
        let mut path = HEAD_CHECKS;
        let mut selection = ROLLUP.to_owned();
        if !merge.is_null() {
            let result = merge
                .get("statusCheckRollup")
                .ok_or_else(|| incomplete("test merge checks"))?;
            if !result.is_null()
                && result
                    .pointer("/contexts/totalCount")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| incomplete("test merge checks"))?
                    > 0
            {
                if merge.pointer("/parents/totalCount").and_then(Value::as_u64) != Some(2)
                    || merge
                        .pointer("/parents/nodes/0/oid")
                        .and_then(Value::as_str)
                        != Some(&revision.base_ref_oid)
                    || merge
                        .pointer("/parents/nodes/1/oid")
                        .and_then(Value::as_str)
                        != Some(&revision.head_ref_oid)
                {
                    return Err(changed());
                }
                evaluated_sha = text(merge, "oid")?.to_owned();
                if evaluated_sha.is_empty() {
                    return Err(incomplete("test merge commit"));
                }
                path = MERGE_CHECKS;
                selection = merge_selection();
                rollup = result;
            }
        }

        let (mut required, rules_known) = match self.requirements(snapshot).await? {
            Some(required) => (required, true),
            None => (Required::new(), false),
        };
        let mut checks = Vec::new();
        let mut state = CiState::Passed;
        if !rollup.is_null() {
            state = status(text(rollup, "state")?)?;
            let Some(rows) = self.nodes(snapshot, path, &selection).await? else {
                return Ok(None);
            };
            for row in rows {
                let (item, app) = check(&row)?;
                required.remove(&(item.name.clone(), None));
                if app.is_some() {
                    required.remove(&(item.name.clone(), app));
                }
                checks.push(item);
            }
        }
        for (name, _) in required {
            checks.push(PullRequestCheck {
                name,
                state: CiState::Pending,
                url: None,
            });
        }
        if checks.iter().all(|item| item.name == "yunta/verified") {
            return Ok(None);
        }
        for check in &checks {
            state = match (state, check.state) {
                (CiState::Failed, _) | (_, CiState::Failed) => CiState::Failed,
                (CiState::Pending, _) | (_, CiState::Pending) => CiState::Pending,
                _ => CiState::Passed,
            };
        }
        if state == CiState::Passed && !rules_known {
            return Ok(None);
        }
        Ok(Some(PullRequestCi {
            head_sha: revision.head_ref_oid.clone(),
            evaluated_sha,
            state,
            checks,
        }))
    }
}
