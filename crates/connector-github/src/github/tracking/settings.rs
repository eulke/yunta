//! Apply one setting at a time and observe the result before the next write.
//! GitHub only offers an expected head on the auto-merge request. Every other
//! mutation uses the node id from a fresh read and checks the target again after it.

use serde_json::{json, Map, Value};
use yunta_domain::pull_request::PullRequestSettings;
use yunta_forge::port::{ForgeError, PullRequestNeeds, PullRequestObservation, PullRequestTarget};

use super::{incomplete, AsyncGitHubClient, RetryPolicy, Snapshot};

/// GitHub has no separate WIP flag. Recognize only an explicit marker at the start.
pub(super) fn without_wip(title: &str) -> Option<&str> {
    let title = title.trim_start();
    for marker in ["WIP:", "[WIP]"] {
        if title
            .get(..marker.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(marker))
        {
            return title.get(marker.len()..).map(str::trim_start);
        }
    }
    None
}

enum Setting {
    AutoMerge,
    Queue,
    Draft,
    Wip,
}

impl Setting {
    fn current(&self, snapshot: &Snapshot) -> Result<bool, ForgeError> {
        let facts = &snapshot.observation.facts;
        match self {
            Self::AutoMerge => facts.auto_merge,
            Self::Queue => facts.queued,
            Self::Draft => facts.draft,
            Self::Wip => facts.wip,
        }
        .ok_or_else(|| incomplete("current setting"))
    }

    fn mutation(
        &self,
        snapshot: &Snapshot,
        desired: bool,
    ) -> Result<(&'static str, Value), ForgeError> {
        let revision = &snapshot.revision;
        let mut input = Map::new();
        let id = if matches!(self, Self::Queue) {
            "id"
        } else {
            "pullRequestId"
        };
        input.insert(id.into(), json!(revision.id));
        let name = match self {
            Self::AutoMerge if !desired => "DisablePullRequestAutoMerge",
            Self::AutoMerge => {
                if snapshot.observation.facts.draft != Some(false)
                    || snapshot.observation.facts.wip != Some(false)
                {
                    return Err(ForgeError::Conflict(
                        "mark the pull request ready and remove its WIP marker before enabling automatic merge".into()
                    ));
                }
                input.insert("expectedHeadOid".into(), json!(revision.head_ref_oid));
                let repository = snapshot
                    .raw
                    .get("baseRepository")
                    .ok_or_else(|| incomplete("base repository"))?;
                for (enabled, method) in [
                    ("mergeCommitAllowed", "MERGE"),
                    ("squashMergeAllowed", "SQUASH"),
                    ("rebaseMergeAllowed", "REBASE"),
                ] {
                    if repository.get(enabled).and_then(Value::as_bool) == Some(true) {
                        input.insert("mergeMethod".into(), json!(method));
                        break;
                    }
                }
                "EnablePullRequestAutoMerge"
            }
            Self::Queue => "DequeuePullRequest",
            Self::Draft if desired => "ConvertPullRequestToDraft",
            Self::Draft => "MarkPullRequestReadyForReview",
            Self::Wip => {
                let mut title = snapshot.observation.record.title.as_str();
                if desired {
                    input.insert("title".into(), json!(format!("WIP: {title}")));
                } else {
                    while let Some(rest) = without_wip(title) {
                        title = rest;
                    }
                    if title.trim().is_empty() {
                        return Err(ForgeError::Conflict(
                            "removing the WIP marker leaves an empty title".into(),
                        ));
                    }
                    input.insert("title".into(), json!(title));
                }
                "UpdatePullRequest"
            }
        };
        Ok((name, Value::Object(input)))
    }
}

impl AsyncGitHubClient {
    pub(in crate::github) async fn reconcile(
        &self,
        target: &PullRequestTarget,
        settings: PullRequestSettings,
    ) -> Result<PullRequestObservation, ForgeError> {
        settings.validate().map_err(ForgeError::Conflict)?;
        let needs = PullRequestNeeds {
            auto_merge: settings.auto_merge.is_some(),
            queue: settings.queued.is_some(),
            ..PullRequestNeeds::default()
        };
        let mut snapshot = self.snapshot(target.number, needs).await?;
        target.check_open(&snapshot.observation.record)?;
        let changes = [
            (Setting::AutoMerge, settings.auto_merge.filter(|on| !on)),
            (Setting::Queue, settings.queued),
            (Setting::Draft, settings.draft),
            (Setting::Wip, settings.wip),
            (Setting::AutoMerge, settings.auto_merge.filter(|on| *on)),
        ];
        // Avoid making a partial change when a requested setting is already unreadable.
        for (setting, desired) in &changes {
            if desired.is_some() {
                setting.current(&snapshot)?;
            }
        }
        for (setting, desired) in changes {
            let Some(desired) = desired else {
                continue;
            };
            if setting.current(&snapshot)? == desired {
                continue;
            }
            let (operation, input) = setting.mutation(&snapshot, desired)?;
            let mut field = operation.to_owned();
            field
                .get_mut(..1)
                .ok_or_else(|| incomplete("mutation name"))?
                .make_ascii_lowercase();
            let query = format!(
                "mutation {operation}($input:{operation}Input!) {{
                    {field}(input:$input) {{ clientMutationId }}
                }}"
            );
            let result = self
                .graphql(&query, json!({"input":input}), RetryPolicy::Never)
                .await?;
            if !result.get(&field).is_some_and(Value::is_object) {
                return Err(incomplete("mutation"));
            }
            let after = self.snapshot(target.number, needs).await?;
            target.check_open(&after.observation.record)?;
            if after.revision.id != snapshot.revision.id || setting.current(&after)? != desired {
                return Err(ForgeError::Conflict(
                    "GitHub did not confirm the requested setting".into(),
                ));
            }
            snapshot = after;
        }
        if !snapshot.observation.facts.confirms(&settings) {
            return Err(ForgeError::Conflict(
                "the pull request settings changed during the update".into(),
            ));
        }
        Ok(snapshot.observation)
    }
}
