//! Persistent product workspaces reference registered projects. A channel narrows the
//! candidates before the server checks the actor and token scope.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::id::RunId;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Read,
    Run,
    Approve,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Member {
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack_user_id: Option<String>,
    pub project: String,
    pub access: Access,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Channel {
    pub team_id: String,
    pub channel_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Operation {
    pub name: String,
    pub project: String,
    pub workflow: String,
    pub consumers: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub revision: u64,
    pub projects: Vec<String>,
    #[serde(default)]
    pub members: Vec<Member>,
    #[serde(default)]
    pub channels: Vec<Channel>,
    #[serde(default)]
    pub knowledge: Vec<String>,
    #[serde(default)]
    pub operations: Vec<Operation>,
    /// Derived for the caller. Only administrators see the full definitions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_operations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceListResult {
    pub items: Vec<Workspace>,
    pub can_manage: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceSaveParams {
    pub workspace: Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceRemoveParams {
    pub id: String,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SlackOrigin {
    pub team_id: String,
    pub channel_id: String,
    pub user_id: String,
    pub trigger_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_ts: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkSubmitParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub workflow: String,
    pub request: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<SlackOrigin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkAction {
    Select,
    Start,
    Accept,
    Decline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkRespondParams {
    pub id: String,
    pub action: WorkAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<SlackOrigin>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<SlackOrigin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkStatus {
    NeedsSelection,
    Ready,
    Requested,
    Running,
    Finished,
    Declined,
    Stopped,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<crate::event::RunTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiative_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::ingestion::WorkItemSource>,
    pub workspace: String,
    pub request: String,
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    pub choices: Vec<String>,
    pub actor: String,
    pub status: WorkStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub can_respond: bool,
}

impl WorkItem {
    /// Suggest a unique whole project name among visible candidates, without selecting it.
    pub fn suggest(&mut self) {
        let mut candidates = self.choices.iter().filter(|id| {
            self.request
                .split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '.' | '/'))
                .any(|word| word.trim_end_matches('.').eq_ignore_ascii_case(id))
        });
        let first = candidates.next();
        self.suggested_project = first.filter(|_| candidates.next().is_none()).cloned();
    }
}

impl Workspace {
    #[must_use]
    pub fn grant(&self, actor: &str, groups: &[String], project: &str) -> Option<Access> {
        self.members
            .iter()
            .filter(|m| {
                m.project == project
                    && match m.subject.strip_prefix("group:") {
                        Some(group) => groups.iter().any(|g| g == group),
                        None => m.subject == actor,
                    }
            })
            .map(|m| m.access)
            .max()
    }

    /// Checks references and uniqueness against the other workspaces in one catalog revision.
    pub fn validate(&self, others: &[Self]) -> Result<(), &'static str> {
        let slug = |s: &str| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        };
        let present = |s: &str| !s.is_empty() && s.trim() == s && !s.chars().any(char::is_control);
        if !slug(&self.id) || !present(&self.name) {
            return Err("provide a workspace name and a lowercase slug");
        }
        let projects = self.projects.iter().collect::<BTreeSet<_>>();
        if projects.is_empty()
            || projects.len() != self.projects.len()
            || projects.iter().any(|s| !present(s))
        {
            return Err("select distinct registered projects");
        }
        let mut grants = BTreeSet::new();
        let mut identities = std::collections::BTreeMap::new();
        for m in &self.members {
            if let Some(user) = &m.slack_user_id {
                if !present(user)
                    || m.subject.starts_with("group:")
                    || identities
                        .insert(user, &m.subject)
                        .is_some_and(|old| old != &m.subject)
                {
                    return Err("map each Slack user to a single individual subject");
                }
            }
            if !projects.contains(&m.project)
                || !present(&m.subject)
                || m.subject == "group:"
                || !grants.insert((&m.project, &m.subject))
            {
                return Err("each subject needs one grant per workspace project");
            }
        }
        if !identities.is_empty()
            && self
                .channels
                .iter()
                .map(|c| &c.team_id)
                .collect::<BTreeSet<_>>()
                .len()
                > 1
        {
            return Err(
                "Slack user grants require channels from a single Slack team per workspace",
            );
        }
        if self.knowledge.iter().any(|s| !present(s))
            || self.knowledge.iter().collect::<BTreeSet<_>>().len() != self.knowledge.len()
        {
            return Err("choose distinct knowledge source identifiers");
        }
        let mut channels = BTreeSet::new();
        let mut operations = BTreeSet::new();
        for w in others
            .iter()
            .filter(|w| w.id != self.id)
            .chain(std::iter::once(self))
        {
            for c in &w.channels {
                if !present(&c.team_id)
                    || !present(&c.channel_id)
                    || !channels.insert((&c.team_id, &c.channel_id))
                    || c.project.as_ref().is_some_and(|p| !w.projects.contains(p))
                {
                    return Err("bind each Slack team and channel once to a workspace and optional member project");
                }
            }
            for op in &w.operations {
                if !slug(&op.name)
                    || !operations.insert(&op.name)
                    || !w.projects.contains(&op.project)
                    || !present(&op.workflow)
                    || op.consumers.is_empty()
                    || op.consumers.iter().any(|id| {
                        id == &w.id || (!others.iter().any(|w| &w.id == id) && id != &self.id)
                    })
                {
                    return Err("publish a unique operation with a target workflow and existing consumer workspaces");
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Resolution {
    Unavailable,
    NeedsSelection { projects: Vec<String> },
    Ready { project: String },
}

/// Explicit destinations never fall through to an unrelated visible project.
#[must_use]
pub fn resolve_target(
    mut eligible: Vec<String>,
    explicit: Option<&str>,
    default: Option<&str>,
) -> Resolution {
    eligible.sort();
    eligible.dedup();
    if let Some(id) = explicit.or(default) {
        return if eligible.iter().any(|p| p == id) {
            Resolution::Ready {
                project: id.to_string(),
            }
        } else {
            Resolution::Unavailable
        };
    }
    match eligible.as_slice() {
        [] => Resolution::Unavailable,
        [p] => Resolution::Ready { project: p.clone() },
        _ => Resolution::NeedsSelection { projects: eligible },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_explicit_target_never_selects_the_channel_default() {
        assert_eq!(
            resolve_target(vec!["web".into()], Some("api"), Some("web")),
            Resolution::Unavailable
        );
        assert_eq!(
            resolve_target(vec!["web".into(), "api".into()], None, None),
            Resolution::NeedsSelection {
                projects: vec!["api".into(), "web".into()]
            }
        );
        assert_eq!(
            resolve_target(vec!["web".into(), "api".into()], Some("api"), Some("web")),
            Resolution::Ready {
                project: "api".into()
            }
        );
    }
}
