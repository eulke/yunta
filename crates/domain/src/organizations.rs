//! Persistent organizations and teams bind registered projects to one owning
//! organization and one responsible team. Workspaces within the same organization
//! share those projects and grant project access through unambiguous `team:<id>`
//! subjects alongside individual users and `group:<name>` identity groups.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::workspaces::Workspace;

/// Maximum byte length for organization, team, workspace, and operation slugs,
/// matching the workspace identifier limit.
pub const MAX_SLUG_LEN: usize = 64;

/// Persistent organization owning a disjoint set of registered projects.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Organization {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
}

/// Persistent team belonging to one organization with user or OIDC-group members
/// and exclusive ownership of registered projects inside that organization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Team {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub revision: u64,
    pub organization: String,
    #[serde(default)]
    pub members: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
}

/// Result of `organization.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OrganizationListResult {
    pub items: Vec<Organization>,
    pub can_manage: bool,
    /// Derived for the caller. `true` only for an unscoped global administrator.
    #[serde(default)]
    pub can_create: bool,
    /// Derived for the caller. Sorted organization IDs this caller may manage.
    #[serde(default)]
    pub managed_ids: Vec<String>,
}

/// Parameters for `organization.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OrganizationSaveParams {
    pub organization: Organization,
}

/// Parameters for `organization.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OrganizationRemoveParams {
    pub id: String,
    pub revision: u64,
}

/// Parameters for `team.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TeamListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
}

/// Result of `team.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TeamListResult {
    pub items: Vec<Team>,
    pub can_manage: bool,
}

/// Parameters for `team.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TeamSaveParams {
    pub team: Team,
}

/// Parameters for `team.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TeamRemoveParams {
    pub id: String,
    pub revision: u64,
}

/// Returns `true` when `s` is a lowercase ASCII slug within [`MAX_SLUG_LEN`].
#[must_use]
pub fn is_valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_SLUG_LEN
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Returns `true` when `s` is a non-empty trimmed display string with no control characters.
#[must_use]
pub fn is_valid_label(s: &str) -> bool {
    !s.is_empty() && s.trim() == s && !s.chars().any(char::is_control)
}

/// Validates a subject entry in an organization owner list or team member list.
/// Accepts individual actor identifiers and `group:<name>` OIDC groups; rejects nested `team:` references.
#[must_use]
pub fn is_valid_directory_subject(s: &str) -> bool {
    if !is_valid_label(s) || s.starts_with("team:") {
        return false;
    }
    match s.strip_prefix("group:") {
        Some(group) => is_valid_label(group),
        None => true,
    }
}

/// Validates a subject entry in a workspace member grant or workspace administrator list.
/// Accepts individual actor identifiers, `group:<name>` OIDC groups, and `team:<slug>` teams.
#[must_use]
pub fn is_valid_workspace_subject(s: &str) -> bool {
    if let Some(team_id) = s.strip_prefix("team:") {
        return is_valid_slug(team_id);
    }
    is_valid_directory_subject(s)
}

/// Matches an individual user or `group:<name>` subject against `(actor, groups)`.
/// Never matches a `team:<id>` subject directly against a literal actor identifier.
#[must_use]
pub fn subject_matches_principal(subject: &str, actor: &str, groups: &[String]) -> bool {
    if subject.starts_with("team:") {
        return false;
    }
    match subject.strip_prefix("group:") {
        Some(group) => groups.iter().any(|g| g == group),
        None => subject == actor,
    }
}

impl Organization {
    /// Returns `true` when `(actor, groups)` matches any owner of this organization.
    #[must_use]
    pub fn has_owner(&self, actor: &str, groups: &[String]) -> bool {
        self.owners
            .iter()
            .any(|subject| subject_matches_principal(subject, actor, groups))
    }

    /// Validates this organization against the remaining catalog state in one atomic revision.
    pub fn validate(
        &self,
        others: &[Self],
        teams: &[Team],
        workspaces: &[Workspace],
    ) -> Result<(), &'static str> {
        if !is_valid_slug(&self.id) || !is_valid_label(&self.name) {
            return Err("provide an organization name and a lowercase slug");
        }
        let mut owners = BTreeSet::new();
        for owner in &self.owners {
            if !is_valid_directory_subject(owner) || !owners.insert(owner.as_str()) {
                return Err("list distinct user or group: subjects as organization owners");
            }
        }
        let mut projects = BTreeSet::new();
        for project in &self.projects {
            if !is_valid_label(project) || !projects.insert(project.as_str()) {
                return Err("select distinct registered projects for the organization");
            }
        }
        for other in others.iter().filter(|o| o.id != self.id) {
            if other.projects.iter().any(|p| projects.contains(p.as_str())) {
                return Err("each registered project belongs to at most one organization");
            }
        }
        for workspace in workspaces {
            if workspace.organization.as_deref() == Some(self.id.as_str()) {
                if workspace
                    .projects
                    .iter()
                    .any(|p| !projects.contains(p.as_str()))
                {
                    return Err(
                        "remove workspace references before unbinding an organization project",
                    );
                }
            } else if workspace
                .projects
                .iter()
                .any(|p| projects.contains(p.as_str()))
            {
                return Err(
                    "cannot assign a project referenced by a workspace outside this organization",
                );
            }
        }
        for team in teams.iter().filter(|t| t.organization == self.id) {
            if team.projects.iter().any(|p| !projects.contains(p.as_str())) {
                return Err("remove team ownership before unbinding an organization project");
            }
        }
        Ok(())
    }
}

impl Team {
    /// Returns `true` when `(actor, groups)` matches any member of this team.
    #[must_use]
    pub fn has_member(&self, actor: &str, groups: &[String]) -> bool {
        self.members
            .iter()
            .any(|subject| subject_matches_principal(subject, actor, groups))
    }

    /// Validates this team against organizations and other teams in one atomic catalog revision.
    pub fn validate(
        &self,
        organizations: &[Organization],
        others: &[Self],
    ) -> Result<(), &'static str> {
        if !is_valid_slug(&self.id) || !is_valid_label(&self.name) {
            return Err("provide a team name and a lowercase slug");
        }
        let Some(org) = organizations.iter().find(|o| o.id == self.organization) else {
            return Err("bind each team to an existing organization");
        };
        if let Some(existing) = others.iter().find(|t| t.id == self.id) {
            if existing.organization != self.organization {
                return Err("cannot reassign a team to a different organization");
            }
        }
        let mut members = BTreeSet::new();
        for member in &self.members {
            if !is_valid_directory_subject(member) || !members.insert(member.as_str()) {
                return Err("list distinct user or group: subjects as team members");
            }
        }
        let mut projects = BTreeSet::new();
        for project in &self.projects {
            if !is_valid_label(project) || !projects.insert(project.as_str()) {
                return Err("select distinct registered projects owned by the team");
            }
            if !org.projects.iter().any(|p| p == project) {
                return Err("team projects must belong to the team's organization");
            }
        }
        for other in others.iter().filter(|t| t.id != self.id) {
            if other.projects.iter().any(|p| projects.contains(p.as_str())) {
                return Err("each project can have at most one responsible team");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspaces::{Access, Member, Operation};

    #[test]
    fn subjects_reject_empty_prefixes_and_nested_teams() {
        assert!(is_valid_directory_subject("alice"));
        assert!(is_valid_directory_subject("group:eng"));
        assert!(!is_valid_directory_subject("group:"));
        assert!(!is_valid_directory_subject("group: "));
        assert!(!is_valid_directory_subject("team:core"));

        assert!(is_valid_workspace_subject("alice"));
        assert!(is_valid_workspace_subject("group:eng"));
        assert!(is_valid_workspace_subject("team:core-1"));
        assert!(!is_valid_workspace_subject("team:"));
        assert!(!is_valid_workspace_subject("team:Upper"));

        assert!(!subject_matches_principal("team:core", "team:core", &[]));
        assert!(subject_matches_principal("alice", "alice", &[]));
        assert!(subject_matches_principal(
            "group:eng",
            "bob",
            &["eng".into()]
        ));
    }

    #[test]
    fn organization_and_team_validation_blocks_cross_references_and_reassignment() {
        let org_a = Organization {
            id: "acme".into(),
            name: "Acme".into(),
            revision: 1,
            owners: vec!["olivia".into(), "group:acme-admins".into()],
            projects: vec!["shop".into(), "mobile".into()],
        };
        let org_b = Organization {
            id: "beta".into(),
            name: "Beta".into(),
            revision: 2,
            owners: vec!["bruce".into()],
            projects: vec!["vault".into()],
        };
        assert!(org_a
            .validate(std::slice::from_ref(&org_b), &[], &[])
            .is_ok());

        let dup_proj_org = Organization {
            projects: vec!["shop".into()],
            ..org_b.clone()
        };
        assert!(dup_proj_org
            .validate(std::slice::from_ref(&org_a), &[], &[])
            .is_err());

        let team_a = Team {
            id: "checkout".into(),
            name: "Checkout".into(),
            revision: 3,
            organization: "acme".into(),
            members: vec!["alice".into(), "group:web".into()],
            projects: vec!["shop".into()],
        };
        assert!(team_a
            .validate(&[org_a.clone(), org_b.clone()], &[])
            .is_ok());

        let cross_proj = Team {
            projects: vec!["vault".into()],
            ..team_a.clone()
        };
        assert!(cross_proj
            .validate(&[org_a.clone(), org_b.clone()], &[])
            .is_err());

        let moved = Team {
            organization: "beta".into(),
            projects: vec!["vault".into()],
            ..team_a.clone()
        };
        assert!(moved
            .validate(
                &[org_a.clone(), org_b.clone()],
                std::slice::from_ref(&team_a)
            )
            .is_err());

        let shrunk_org = Organization {
            projects: vec!["mobile".into()],
            ..org_a.clone()
        };
        assert!(shrunk_org
            .validate(
                std::slice::from_ref(&org_b),
                std::slice::from_ref(&team_a),
                &[]
            )
            .is_err());

        let ws_a = Workspace {
            id: "acme-ws".into(),
            name: "Acme WS".into(),
            organization: Some("acme".into()),
            projects: vec!["shop".into()],
            members: vec![Member {
                subject: "team:checkout".into(),
                slack_user_id: None,
                project: "shop".into(),
                access: Access::Run,
            }],
            ..Default::default()
        };
        let ws_b = Workspace {
            id: "beta-ws".into(),
            name: "Beta WS".into(),
            organization: Some("beta".into()),
            projects: vec!["vault".into()],
            operations: vec![serde_json::from_value::<Operation>(serde_json::json!({
                "name": "cross",
                "project": "vault",
                "workflow": "review",
                "consumers": ["acme-ws"]
            }))
            .expect("valid operation JSON")],
            ..Default::default()
        };
        assert!(ws_b
            .validate_directory(
                std::slice::from_ref(&ws_a),
                &[org_a.clone(), org_b.clone()],
                std::slice::from_ref(&team_a),
            )
            .is_err());
    }
}
