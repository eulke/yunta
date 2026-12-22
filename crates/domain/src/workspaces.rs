//! Persistent product workspaces reference registered projects. A channel narrows the
//! candidates before the server checks the actor and token scope.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::id::RunId;
pub use crate::organizations::{
    is_valid_directory_subject, is_valid_label, is_valid_slug, is_valid_workspace_subject,
    subject_matches_principal, Organization, OrganizationListResult, OrganizationRemoveParams,
    OrganizationSaveParams, Team, TeamListParams, TeamListResult, TeamRemoveParams, TeamSaveParams,
};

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
    /// Declared input keys accepted from authorized consumer workspaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    /// Declared scalar output keys exported back to consumers after success.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
}

/// Consumer-visible contract for a published operation targeting this workspace.
/// Exposes only the operation slug and declared input/output keys, never the owning
/// workspace, target project, workflow name, or sibling consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperationContract {
    pub name: String,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    pub projects: Vec<String>,
    #[serde(default)]
    pub members: Vec<Member>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub administrators: Vec<String>,
    #[serde(default)]
    pub channels: Vec<Channel>,
    #[serde(default)]
    pub knowledge: Vec<String>,
    #[serde(default)]
    pub operations: Vec<Operation>,
    /// Declarative workspace routing and automation rules. Only callers with configuration permission view or modify them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automations: Vec<crate::routing::AutomationRule>,
    /// Derived for the caller. Only administrators see the full definitions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_operations: Vec<String>,
    /// Derived for the caller. Published operation contracts targeting this workspace without
    /// revealing owner workspaces, projects, workflows, or sibling consumers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_contracts: Vec<OperationContract>,
    /// Derived for the caller. Indicates whether the caller can edit members and channels on this workspace.
    /// Not `can_configure`, which covers full workspace configuration and deletion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_manage: Option<bool>,
    /// Derived for the caller. Indicates whether the caller can configure all workspace fields and delete this workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_configure: Option<bool>,
    /// Derived for the caller. Effective access per project after global role, token scope, and
    /// expanded team/group grants. Omitted entries carry no access; managers with zero grants
    /// receive an explicit empty map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_access: Option<BTreeMap<String, Access>>,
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, String>,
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

/// One chronological revision or transition of a work item, projected for the caller's audience.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkHistoryEntry {
    pub revision: u64,
    pub status: WorkStatus,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiative_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_revision: Option<u64>,
}

/// Audience-filtered summary of one run related to a work item or its initiative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkRunSummary {
    pub run_id: RunId,
    pub project: String,
    pub workflow: String,
    pub status: crate::event::RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<crate::event::RunOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<crate::id::Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
}

/// Audience-safe explanation of a work item's origin, destination decision, and live grants.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkExplanation {
    pub audience: String,
    pub origin: String,
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_access: Option<Access>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub granted_projects: Vec<String>,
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
    /// Server-derived validated inputs for a published operation handoff, shown only to authorized owner approvers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub operation_inputs: BTreeMap<String, String>,
    /// Declared safe outputs returned by a completed published operation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, String>,
    /// Chronological revisions and lifecycle milestones (populated on detail queries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<WorkHistoryEntry>,
    /// Audience-authorized runs linked to this work item or its initiative (populated on detail queries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<WorkRunSummary>,
    /// Origin and decision explanation under the caller's live grants (populated on detail queries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<WorkExplanation>,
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
    /// Strips caller-derived response projections so they are never persisted or trusted on save.
    pub fn clear_derived(&mut self) {
        self.available_operations.clear();
        self.available_contracts.clear();
        self.can_manage = None;
        self.can_configure = None;
        self.project_access = None;
    }

    #[must_use]
    pub fn grant(&self, actor: &str, groups: &[String], project: &str) -> Option<Access> {
        self.members
            .iter()
            .filter(|m| {
                m.project == project && subject_matches_principal(&m.subject, actor, groups)
            })
            .map(|m| m.access)
            .max()
    }

    /// Checks references and uniqueness against the other workspaces in one catalog revision.
    pub fn validate(&self, others: &[Self]) -> Result<(), &'static str> {
        if !is_valid_slug(&self.id) || !is_valid_label(&self.name) {
            return Err("provide a workspace name and a lowercase slug");
        }
        if let Some(org) = &self.organization {
            if !is_valid_slug(org) {
                return Err("provide a lowercase organization slug");
            }
        }
        let projects = self.projects.iter().collect::<BTreeSet<_>>();
        if projects.is_empty()
            || projects.len() != self.projects.len()
            || projects.iter().any(|s| !is_valid_label(s))
        {
            return Err("select distinct registered projects");
        }
        let mut admins = BTreeSet::new();
        for admin in &self.administrators {
            if !is_valid_workspace_subject(admin) || !admins.insert(admin.as_str()) {
                return Err(
                    "list distinct user, group:, or team: subjects as workspace administrators",
                );
            }
        }
        let mut grants = BTreeSet::new();
        let mut identities = std::collections::BTreeMap::new();
        for m in &self.members {
            if let Some(user) = &m.slack_user_id {
                if !is_valid_label(user)
                    || m.subject.starts_with("group:")
                    || m.subject.starts_with("team:")
                    || identities
                        .insert(user, &m.subject)
                        .is_some_and(|old| old != &m.subject)
                {
                    return Err("map each Slack user to a single individual subject");
                }
            }
            if !projects.contains(&m.project)
                || !is_valid_workspace_subject(&m.subject)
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
        if self.knowledge.iter().any(|s| !is_valid_label(s))
            || self.knowledge.iter().collect::<BTreeSet<_>>().len() != self.knowledge.len()
        {
            return Err("choose distinct knowledge source identifiers");
        }
        let mut channels = BTreeSet::new();
        let mut operations = BTreeSet::new();
        let all: Vec<&Self> = others
            .iter()
            .filter(|w| w.id != self.id)
            .chain(std::iter::once(self))
            .collect();
        for w in &all {
            for c in &w.channels {
                if !is_valid_label(&c.team_id)
                    || !is_valid_label(&c.channel_id)
                    || !channels.insert((&c.team_id, &c.channel_id))
                    || c.project.as_ref().is_some_and(|p| !w.projects.contains(p))
                {
                    return Err("bind each Slack team and channel once to a workspace and optional member project");
                }
            }
            for op in &w.operations {
                if !is_valid_slug(&op.name)
                    || !operations.insert(&op.name)
                    || !w.projects.contains(&op.project)
                    || !is_valid_label(&op.workflow)
                    || op.consumers.is_empty()
                    || op.consumers.iter().any(|id| {
                        id == &w.id
                            || !all.iter().any(|target| {
                                &target.id == id && target.organization == w.organization
                            })
                    })
                {
                    return Err("publish a unique operation with a target workflow and same-organization consumer workspaces");
                }
                let mut seen_inputs = BTreeSet::new();
                for key in &op.inputs {
                    if crate::id::InputName::parse(key).is_err()
                        || !seen_inputs.insert(key.as_str())
                    {
                        return Err(
                            "declare distinct kebab-case input names on published operations",
                        );
                    }
                }
                let mut seen_outputs = BTreeSet::new();
                for key in &op.outputs {
                    if crate::id::OutputName::parse(key).is_err()
                        || !seen_outputs.insert(key.as_str())
                    {
                        return Err(
                            "declare distinct kebab-case output names on published operations",
                        );
                    }
                }
            }
        }
        crate::routing::validate_automations(self)?;
        Ok(())
    }

    /// Validates workspace organization membership, project ownership, team grants, and
    /// administrator references against organizations and teams in the same catalog revision.
    pub fn validate_directory(
        &self,
        others: &[Self],
        organizations: &[Organization],
        teams: &[Team],
    ) -> Result<(), &'static str> {
        self.validate(others)?;
        if let Some(existing) = others.iter().find(|w| w.id == self.id) {
            if existing.organization.is_some() && existing.organization != self.organization {
                return Err("cannot reassign a workspace to a different organization");
            }
        }
        if let Some(org_id) = &self.organization {
            let Some(org) = organizations.iter().find(|o| o.id == *org_id) else {
                return Err("bind each workspace to an existing organization");
            };
            if self
                .projects
                .iter()
                .any(|p| !org.projects.iter().any(|op| op == p))
            {
                return Err("workspace projects must belong to the workspace's organization");
            }
            for subject in self
                .members
                .iter()
                .map(|m| m.subject.as_str())
                .chain(self.administrators.iter().map(String::as_str))
            {
                if let Some(team_id) = subject.strip_prefix("team:") {
                    let Some(team) = teams.iter().find(|t| t.id == team_id) else {
                        return Err("reference an existing team in team: subjects");
                    };
                    if team.organization != *org_id {
                        return Err("team: subjects must belong to the workspace's organization");
                    }
                }
            }
        } else {
            if self.projects.iter().any(|p| {
                organizations
                    .iter()
                    .any(|org| org.projects.iter().any(|op| op == p))
            }) {
                return Err("bind the workspace to the organization that owns its projects");
            }
            if self
                .members
                .iter()
                .map(|m| m.subject.as_str())
                .chain(self.administrators.iter().map(String::as_str))
                .any(|s| s.starts_with("team:"))
            {
                return Err("team: subjects require a workspace bound to an organization");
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
