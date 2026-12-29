//! Domain-backed models, projection helpers, validation wrappers, and UI draft
//! state for native desktop organization, team, workspace administration, the
//! Work Items inbox, and multi-repository initiative authoring.
//!
//! Uses `yunta_domain` and `yunta_protocol` wire types directly and keeps only
//! interactive editor drafts, permission projection helpers, and reactive UI
//! state specific to Desktop.

mod bridges;
mod rule_draft;

use std::collections::{BTreeMap, BTreeSet};

pub use self::bridges::{
    account_holder, bridge_description, bridge_title, offered_bridges, source_title, unlink_first,
    AccountDraft, BridgePick,
};
pub use self::rule_draft::{rule_line, FactDraft, RuleDraft, SourceDraft};
pub use yunta_domain::bridges::{AccountLink, KnownBridge};

pub use yunta_domain::initiative::{
    check_initiative_spec, initial_initiative_view, InitiativeSpec, InitiativeStageRuntime,
    InitiativeStageSpec, InitiativeStageStatus, InitiativeState, InitiativeView, StageWaitFor,
    UpstreamNoChangesPolicy,
};
pub use yunta_domain::organizations::{
    is_valid_directory_subject, is_valid_label, is_valid_slug, is_valid_workspace_subject,
    Organization, OrganizationListResult, Team, TeamListResult, MAX_SLUG_LEN,
};
pub use yunta_domain::routing::{
    AutomationConditions, AutomationRule, DiagnosisMode, WorkDiagnoseParams, WorkDiagnoseResult,
    WorkDiagnosisSuggestion, WorkspaceWorkflowEntry, WorkspaceWorkflowsParams,
    WorkspaceWorkflowsResult,
};
pub use yunta_domain::workspaces::{
    Access, Member, Operation, OperationContract, WorkAction, WorkExplanation, WorkHistoryEntry,
    WorkItem, WorkListParams, WorkRespondParams, WorkRunSummary, WorkStatus, WorkSubmitParams,
    Workspace, WorkspaceListResult, WorkspaceRemoveParams, WorkspaceSaveParams,
};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{InitiativeCheckResult, Role};
use yunta_protocol::views::PreflightReport;

use crate::workspace::is_read_only_role;

/// Converts a human-readable name into a valid lowercase slug.
#[must_use]
pub fn slugify_id(name: &str) -> String {
    let mut slug: String = name
        .trim()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    while slug.starts_with('-') {
        slug.remove(0);
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug.truncate(MAX_SLUG_LEN);
    slug
}

/// Cycles `StageWaitFor` between `Merged` and `PrOpened`.
#[must_use]
pub const fn cycle_stage_wait_for(wait_for: StageWaitFor) -> StageWaitFor {
    match wait_for {
        StageWaitFor::Merged => StageWaitFor::PrOpened,
        StageWaitFor::PrOpened => StageWaitFor::Merged,
    }
}

/// Cycles `UpstreamNoChangesPolicy` across `Skip -> Fail -> Continue -> Skip`.
#[must_use]
pub const fn cycle_no_changes_policy(policy: UpstreamNoChangesPolicy) -> UpstreamNoChangesPolicy {
    match policy {
        UpstreamNoChangesPolicy::Skip => UpstreamNoChangesPolicy::Fail,
        UpstreamNoChangesPolicy::Fail => UpstreamNoChangesPolicy::Continue,
        UpstreamNoChangesPolicy::Continue => UpstreamNoChangesPolicy::Skip,
    }
}

/// Returns the caller's server-projected effective [`Access`] for `project` inside `workspace`.
///
/// Honors `workspace.project_access` strictly when present (an explicit empty map means no access).
/// Never infers run authority from administration flags (`can_manage`, `can_configure`) or from
/// another member's grant in an unredacted member list.
#[must_use]
pub fn effective_project_access(workspace: &Workspace, project: &str) -> Option<Access> {
    if !workspace.projects.iter().any(|p| p == project) {
        return None;
    }
    if let Some(ref access_map) = workspace.project_access {
        return access_map.get(project).copied();
    }
    // Without `project_access`, `members` is only safe to inspect on non-managed workspaces where
    // the server redacted `members` to the caller's own capped grants.
    if workspace.can_manage == Some(true) || workspace.can_configure == Some(true) {
        return None;
    }
    workspace
        .members
        .iter()
        .filter(|m| m.project == project)
        .map(|m| m.access)
        .max()
}

/// Returns the caller's highest effective [`Access`] across all projects in `workspace`.
#[must_use]
pub fn max_effective_project_access(workspace: &Workspace) -> Option<Access> {
    workspace
        .projects
        .iter()
        .filter_map(|p| effective_project_access(workspace, p))
        .max()
}

/// Returns projects in `workspace` where the caller holds at least [`Access::Run`].
#[must_use]
pub fn runnable_projects(workspace: &Workspace) -> Vec<String> {
    workspace
        .projects
        .iter()
        .filter(|project| {
            effective_project_access(workspace, project).is_some_and(|access| access >= Access::Run)
        })
        .cloned()
        .collect()
}

/// Returns the deduplicated list of published operation names callable from `workspace`.
#[must_use]
pub fn available_operation_names(workspace: &Workspace) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = BTreeSet::new();
    for name in &workspace.available_operations {
        if seen.insert(name.as_str()) {
            names.push(name.clone());
        }
    }
    for contract in &workspace.available_contracts {
        if seen.insert(contract.name.as_str()) {
            names.push(contract.name.clone());
        }
    }
    names
}

/// Looks up the public [`OperationContract`] for `operation` on the selected consumer `workspace`.
///
/// Reads only `workspace.available_contracts` so private owner definitions are never consulted.
#[must_use]
pub fn operation_contract<'a>(
    workspace: &'a Workspace,
    operation: &str,
) -> Option<&'a OperationContract> {
    workspace
        .available_contracts
        .iter()
        .find(|contract| contract.name == operation)
}

/// Returns a clean [`Organization`] payload ready for `organization.save`.
#[must_use]
pub fn normalize_organization_for_save(org: &Organization) -> Organization {
    Organization {
        id: org.id.trim().to_string(),
        name: org.name.trim().to_string(),
        revision: org.revision,
        owners: normalize_string_list(&org.owners),
        projects: normalize_string_list(&org.projects),
    }
}

/// Returns a clean [`Team`] payload ready for `team.save`.
#[must_use]
pub fn normalize_team_for_save(team: &Team) -> Team {
    Team {
        id: team.id.trim().to_string(),
        name: team.name.trim().to_string(),
        revision: team.revision,
        organization: team.organization.trim().to_string(),
        members: normalize_string_list(&team.members),
        projects: normalize_string_list(&team.projects),
    }
}

/// Returns a clean [`Workspace`] payload ready for `workspace.save` with derived fields cleared.
#[must_use]
pub fn normalize_workspace_for_save(ws: &Workspace) -> Workspace {
    let mut out = Workspace {
        id: ws.id.trim().to_string(),
        name: ws.name.trim().to_string(),
        revision: ws.revision,
        organization: ws
            .organization
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        projects: normalize_string_list(&ws.projects),
        members: ws
            .members
            .iter()
            .map(|m| Member {
                subject: m.subject.trim().to_string(),
                project: m.project.trim().to_string(),
                access: m.access,
            })
            .collect(),
        administrators: normalize_string_list(&ws.administrators),
        knowledge: normalize_string_list(&ws.knowledge),
        operations: ws
            .operations
            .iter()
            .map(|op| Operation {
                name: op.name.trim().to_string(),
                project: op.project.trim().to_string(),
                workflow: op.workflow.trim().to_string(),
                consumers: normalize_string_list(&op.consumers),
                inputs: normalize_string_list(&op.inputs),
                outputs: normalize_string_list(&op.outputs),
            })
            .collect(),
        automations: ws.automations.clone(),
        available_operations: Vec::new(),
        available_contracts: Vec::new(),
        can_manage: None,
        can_configure: None,
        project_access: None,
    };
    out.clear_derived();
    out
}

/// Active subtab inside the `Workspaces` control-plane administration view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum WorkspaceAdminTab {
    #[default]
    Workspaces,
    Organizations,
    Teams,
    /// Whose account in the tool of a bridge is whose. It holds in every workspace, so only an
    /// administrator without a project scope has it.
    LinkedAccounts,
}

impl WorkspaceAdminTab {
    /// Ordered list of administration subtabs.
    pub const ALL: [Self; 4] = [
        Self::Workspaces,
        Self::Organizations,
        Self::Teams,
        Self::LinkedAccounts,
    ];

    /// Short display title for the subtab bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Workspaces => "Workspaces",
            Self::Organizations => "Organizations",
            Self::Teams => "Teams",
            Self::LinkedAccounts => "Linked accounts",
        }
    }

    /// Stable slug used in element IDs.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Workspaces => "workspaces",
            Self::Organizations => "organizations",
            Self::Teams => "teams",
            Self::LinkedAccounts => "linked-accounts",
        }
    }
}

/// Editing mode for workspace, organization, team, and initiative editors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AdminEditorMode {
    #[default]
    Form,
    Json,
}

/// Active workspace creation or edit draft inside `FactorySection::Workspaces`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEditorDraft {
    pub is_new: bool,
    pub custom_id: bool,
    pub draft_epoch: u64,
    pub mode: AdminEditorMode,
    /// When `true`, the caller is a delegated workspace administrator who may edit ONLY the
    /// members of an existing workspace and its defaults, the rules without a workflow. The
    /// server does not send them the rules that start work by themselves.
    pub members_and_defaults_only: bool,
    /// Clean snapshot of the server record when editing an existing workspace.
    pub original_record: Option<Workspace>,
    /// The workspace but for its rules, which are in `rules` while they are edited.
    pub record: Workspace,
    pub rules: Vec<RuleDraft>,
    pub json_source: String,
    pub json_error: Option<String>,
    pub pending_admin: String,
    pub pending_knowledge: String,
    pub conflict_notice: Option<String>,
}

impl WorkspaceEditorDraft {
    /// Starts a new workspace draft, optionally pre-bound to `default_org`.
    #[must_use]
    pub fn new_draft(default_org: Option<String>, draft_epoch: u64) -> Self {
        let record = Workspace {
            organization: default_org,
            ..Default::default()
        };
        let json_source = serde_json::to_string_pretty(&normalize_workspace_for_save(&record))
            .unwrap_or_else(|_| "{}".to_string());
        Self {
            is_new: true,
            custom_id: false,
            draft_epoch,
            mode: AdminEditorMode::Form,
            members_and_defaults_only: false,
            original_record: None,
            record,
            rules: Vec::new(),
            json_source,
            json_error: None,
            pending_admin: String::new(),
            pending_knowledge: String::new(),
            conflict_notice: None,
        }
    }

    /// Starts editing an existing workspace record with `can_configure` deciding full edit
    /// vs delegated members-and-defaults-only scope.
    #[must_use]
    pub fn edit_existing(mut record: Workspace, can_configure: bool, draft_epoch: u64) -> Self {
        let clean = normalize_workspace_for_save(&record);
        let rules = drafts_of(std::mem::take(&mut record.automations));
        let json_source = serde_json::to_string_pretty(&clean).unwrap_or_else(|_| "{}".to_string());
        Self {
            is_new: false,
            custom_id: true,
            draft_epoch,
            mode: AdminEditorMode::Form,
            members_and_defaults_only: !can_configure,
            original_record: Some(clean),
            record,
            rules,
            json_source,
            json_error: None,
            pending_admin: String::new(),
            pending_knowledge: String::new(),
            conflict_notice: None,
        }
    }

    /// The workspace the form holds, or what in one of its rules cannot be a rule.
    fn workspace(&self) -> Result<Workspace, String> {
        let mut workspace = normalize_workspace_for_save(&self.record);
        let rules = self.rules.iter().map(RuleDraft::rule);
        workspace.automations = rules.collect::<Result<_, _>>()?;
        Ok(workspace)
    }

    /// Passes to the JSON of what the form holds. The form stays when a rule cannot be written as
    /// one yet, because the JSON would leave out what the person is in the middle of.
    pub fn show_json(&mut self) -> Result<(), String> {
        let workspace = self.workspace()?;
        self.json_source =
            serde_json::to_string_pretty(&workspace).unwrap_or_else(|_| "{}".to_string());
        self.json_error = None;
        self.mode = AdminEditorMode::Json;
        Ok(())
    }

    /// Parses and validates `json_source`, updating `record` on success.
    pub fn parse_json_into_record(
        &mut self,
        others: &[Workspace],
        orgs: &[Organization],
        teams: &[Team],
        validate_directory_refs: bool,
    ) -> Result<Workspace, String> {
        let mut parsed: Workspace = decode_editor_json(&self.json_source, "workspace")?;
        if !self.is_new {
            parsed.id = self.record.id.clone();
            if parsed.revision == 0 {
                parsed.revision = self.record.revision;
            }
        }
        let clean = normalize_workspace_for_save(&parsed);
        self.validate_payload(&clean, others, orgs, teams, validate_directory_refs)?;
        self.record = clean.clone();
        self.rules = drafts_of(std::mem::take(&mut self.record.automations));
        self.json_error = None;
        Ok(clean)
    }

    /// Returns the validated save payload from the active mode (`Form` or `Json`).
    pub fn build_save_payload(
        &mut self,
        others: &[Workspace],
        orgs: &[Organization],
        teams: &[Team],
        validate_directory_refs: bool,
    ) -> Result<Workspace, String> {
        match self.mode {
            AdminEditorMode::Form => {
                if self.is_new && !self.custom_id {
                    self.record.id = slugify_id(&self.record.name);
                }
                let mut payload = self.workspace()?;
                if self.members_and_defaults_only {
                    if let Some(ref orig) = self.original_record {
                        let mut scoped = orig.clone();
                        scoped.members = payload.members;
                        scoped.automations = payload.automations;
                        payload = scoped;
                    }
                }
                self.validate_payload(&payload, others, orgs, teams, validate_directory_refs)?;
                Ok(payload)
            }
            AdminEditorMode::Json => {
                self.parse_json_into_record(others, orgs, teams, validate_directory_refs)
            }
        }
    }

    fn validate_payload(
        &self,
        payload: &Workspace,
        others: &[Workspace],
        orgs: &[Organization],
        teams: &[Team],
        validate_directory_refs: bool,
    ) -> Result<(), String> {
        if self.is_new && others.iter().any(|w| w.id == payload.id) {
            return Err("A workspace already uses this ID.".to_string());
        }
        if self.members_and_defaults_only {
            let Some(ref orig) = self.original_record else {
                return Err("Missing original workspace snapshot for delegated edit.".to_string());
            };
            let mut allowed_shape = orig.clone();
            allowed_shape.revision = payload.revision;
            allowed_shape.members = payload.members.clone();
            allowed_shape.automations = payload.automations.clone();
            if *payload != allowed_shape
                || !payload.automations.iter().all(AutomationRule::is_default)
            {
                return Err(
                    "Workspace administrators can only update the members of their workspace and \
                     its defaults, the rules without a workflow."
                        .to_string(),
                );
            }
            payload.validate(others).map_err(str::to_string)?;
            return Ok(());
        }
        if validate_directory_refs {
            payload
                .validate_directory(others, orgs, teams)
                .map_err(str::to_string)
        } else {
            payload.validate(others).map_err(str::to_string)
        }
    }
}

fn drafts_of(rules: Vec<AutomationRule>) -> Vec<RuleDraft> {
    rules.iter().map(RuleDraft::from).collect()
}

/// Active organization creation or edit draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationEditorDraft {
    pub is_new: bool,
    pub custom_id: bool,
    pub draft_epoch: u64,
    pub mode: AdminEditorMode,
    /// When `true` (organization owner, not unscoped global admin), registered project
    /// assignments are locked and only `name` and `owners` may be modified.
    pub projects_locked: bool,
    pub original_projects: Vec<String>,
    pub record: Organization,
    pub json_source: String,
    pub json_error: Option<String>,
    pub pending_owner: String,
    pub conflict_notice: Option<String>,
}

impl OrganizationEditorDraft {
    /// Starts a new organization draft.
    #[must_use]
    pub fn new_draft(draft_epoch: u64) -> Self {
        let record = Organization::default();
        let json_source = serde_json::to_string_pretty(&normalize_organization_for_save(&record))
            .unwrap_or_else(|_| "{}".to_string());
        Self {
            is_new: true,
            custom_id: false,
            draft_epoch,
            mode: AdminEditorMode::Form,
            projects_locked: false,
            original_projects: Vec::new(),
            record,
            json_source,
            json_error: None,
            pending_owner: String::new(),
            conflict_notice: None,
        }
    }

    /// Starts editing an existing organization record; `can_edit_projects` is `true` only
    /// for unscoped global server administrators.
    #[must_use]
    pub fn edit_existing(record: Organization, can_edit_projects: bool, draft_epoch: u64) -> Self {
        let clean = normalize_organization_for_save(&record);
        let original_projects = clean.projects.clone();
        let json_source = serde_json::to_string_pretty(&clean).unwrap_or_else(|_| "{}".to_string());
        Self {
            is_new: false,
            custom_id: true,
            draft_epoch,
            mode: AdminEditorMode::Form,
            projects_locked: !can_edit_projects,
            original_projects,
            record,
            json_source,
            json_error: None,
            pending_owner: String::new(),
            conflict_notice: None,
        }
    }

    /// Synchronizes `json_source` from `record`.
    pub fn sync_json_from_record(&mut self) {
        self.json_source =
            serde_json::to_string_pretty(&normalize_organization_for_save(&self.record))
                .unwrap_or_else(|_| "{}".to_string());
        self.json_error = None;
    }

    /// Validates and builds the save payload from the active mode.
    pub fn build_save_payload(
        &mut self,
        others: &[Organization],
        teams: &[Team],
        workspaces: &[Workspace],
    ) -> Result<Organization, String> {
        let payload = match self.mode {
            AdminEditorMode::Form => {
                if self.is_new && !self.custom_id {
                    self.record.id = slugify_id(&self.record.name);
                }
                let mut clean = normalize_organization_for_save(&self.record);
                if self.projects_locked {
                    clean.projects = self.original_projects.clone();
                }
                clean
            }
            AdminEditorMode::Json => {
                let mut parsed: Organization =
                    decode_editor_json(&self.json_source, "organization")?;
                if !self.is_new {
                    parsed.id = self.record.id.clone();
                    if parsed.revision == 0 {
                        parsed.revision = self.record.revision;
                    }
                }
                normalize_organization_for_save(&parsed)
            }
        };
        if self.is_new && others.iter().any(|org| org.id == payload.id) {
            return Err(format!("Organization `{}` already exists.", payload.id));
        }
        if self.projects_locked && payload.projects != self.original_projects {
            return Err(
                "Organization owners cannot change registered project assignments.".to_string(),
            );
        }
        payload
            .validate(others, teams, workspaces)
            .map_err(str::to_string)?;
        if self.mode == AdminEditorMode::Json {
            self.record = payload.clone();
            self.json_error = None;
        }
        Ok(payload)
    }
}

/// Active team creation or edit draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamEditorDraft {
    pub is_new: bool,
    pub custom_id: bool,
    pub draft_epoch: u64,
    pub mode: AdminEditorMode,
    pub record: Team,
    pub json_source: String,
    pub json_error: Option<String>,
    pub pending_member: String,
    pub conflict_notice: Option<String>,
}

impl TeamEditorDraft {
    /// Starts a new team draft optionally pre-selecting `default_org`.
    #[must_use]
    pub fn new_draft(default_org: Option<String>, draft_epoch: u64) -> Self {
        let record = Team {
            organization: default_org.unwrap_or_default(),
            ..Default::default()
        };
        let json_source = serde_json::to_string_pretty(&normalize_team_for_save(&record))
            .unwrap_or_else(|_| "{}".to_string());
        Self {
            is_new: true,
            custom_id: false,
            draft_epoch,
            mode: AdminEditorMode::Form,
            record,
            json_source,
            json_error: None,
            pending_member: String::new(),
            conflict_notice: None,
        }
    }

    /// Starts editing an existing team record.
    #[must_use]
    pub fn edit_existing(record: Team, draft_epoch: u64) -> Self {
        let json_source = serde_json::to_string_pretty(&normalize_team_for_save(&record))
            .unwrap_or_else(|_| "{}".to_string());
        Self {
            is_new: false,
            custom_id: true,
            draft_epoch,
            mode: AdminEditorMode::Form,
            record,
            json_source,
            json_error: None,
            pending_member: String::new(),
            conflict_notice: None,
        }
    }

    /// Synchronizes `json_source` from `record`.
    pub fn sync_json_from_record(&mut self) {
        self.json_source = serde_json::to_string_pretty(&normalize_team_for_save(&self.record))
            .unwrap_or_else(|_| "{}".to_string());
        self.json_error = None;
    }

    /// Validates and builds the save payload from the active mode.
    pub fn build_save_payload(
        &mut self,
        orgs: &[Organization],
        others: &[Team],
    ) -> Result<Team, String> {
        let payload = match self.mode {
            AdminEditorMode::Form => {
                if self.is_new && !self.custom_id {
                    self.record.id = slugify_id(&self.record.name);
                }
                normalize_team_for_save(&self.record)
            }
            AdminEditorMode::Json => {
                let mut parsed: Team = decode_editor_json(&self.json_source, "team")?;
                if !self.is_new {
                    parsed.id = self.record.id.clone();
                    if parsed.revision == 0 {
                        parsed.revision = self.record.revision;
                    }
                }
                normalize_team_for_save(&parsed)
            }
        };
        if self.is_new && others.iter().any(|team| team.id == payload.id) {
            return Err(format!("Team `{}` already exists.", payload.id));
        }
        payload.validate(orgs, others).map_err(str::to_string)?;
        if self.mode == AdminEditorMode::Json {
            self.record = payload.clone();
            self.json_error = None;
        }
        Ok(payload)
    }
}

/// Reactive state for the `Workspaces` administration view (organizations, teams, workspaces).
#[derive(Debug, Clone, Default)]
pub struct WorkspaceAdminState {
    pub active_tab: WorkspaceAdminTab,
    pub organizations: Vec<Organization>,
    pub can_manage_organizations: bool,
    /// Derived from `OrganizationListResult.can_create` (`true` only for unscoped global admins).
    pub can_create_organizations: bool,
    /// Derived from `OrganizationListResult.managed_ids`.
    pub managed_organization_ids: Vec<String>,
    pub organizations_loaded: bool,
    pub organizations_supported: bool,
    pub organizations_error: Option<String>,
    pub teams: Vec<Team>,
    pub can_manage_teams: bool,
    pub teams_supported: bool,
    pub teams_error: Option<String>,
    pub workspaces: Vec<Workspace>,
    pub can_manage_workspaces: bool,
    pub workspaces_error: Option<String>,
    pub loading: bool,
    pub saving: bool,
    pub removing: bool,
    pub error: Option<String>,
    pub next_draft_epoch: u64,
    pub workspace_draft: Option<WorkspaceEditorDraft>,
    pub org_draft: Option<OrganizationEditorDraft>,
    pub team_draft: Option<TeamEditorDraft>,
    pub workspace_workflows: BTreeMap<String, Vec<WorkspaceWorkflowEntry>>,
    pub workspace_workflows_loading: bool,
    pub workspace_workflows_error: Option<String>,
    /// The bridges that presented themselves to the server.
    pub bridges: Vec<KnownBridge>,
    /// `None` until the server says them, which it does only to whoever can link accounts.
    pub account_links: Option<Vec<AccountLink>>,
    pub account_links_error: Option<String>,
    pub account_draft: AccountDraft,
}

impl WorkspaceAdminState {
    /// Whether the caller links the accounts people have in the tools of the bridges. A link holds
    /// in every workspace, so the server takes one only from an administrator of all of it.
    #[must_use]
    pub fn can_link_accounts(&self, role: Option<Role>, in_maintenance: bool) -> bool {
        role == Some(Role::Admin) && self.is_unscoped_global_admin(role, in_maintenance)
    }

    /// Allocates the next monotonic draft epoch so `TextInput` sync detects draft switches.
    pub fn allocate_draft_epoch(&mut self) -> u64 {
        self.next_draft_epoch = self.next_draft_epoch.saturating_add(1);
        self.next_draft_epoch
    }

    /// Returns `true` when the caller is an unscoped global server administrator.
    #[must_use]
    pub fn is_unscoped_global_admin(&self, role: Option<Role>, in_maintenance: bool) -> bool {
        if in_maintenance || is_read_only_role(role) {
            return false;
        }
        if self.organizations_loaded && self.organizations_supported {
            return self.can_create_organizations;
        }
        role == Some(Role::Admin) && self.can_manage_workspaces
    }

    /// Returns `true` when the caller may create a new workspace (either unbound as global admin
    /// or inside a managed organization as an organization owner).
    #[must_use]
    pub fn can_create_workspace(&self, role: Option<Role>, in_maintenance: bool) -> bool {
        if in_maintenance || is_read_only_role(role) {
            return false;
        }
        if self.organizations_loaded && self.organizations_supported {
            return self.can_create_organizations || !self.managed_organization_ids.is_empty();
        }
        self.can_manage_workspaces
    }

    /// Returns `true` when the caller may create a workspace bound to `organization`.
    #[must_use]
    pub fn can_create_workspace_in_org(
        &self,
        organization: Option<&str>,
        role: Option<Role>,
        in_maintenance: bool,
    ) -> bool {
        if in_maintenance || is_read_only_role(role) {
            return false;
        }
        if self.is_unscoped_global_admin(role, in_maintenance) {
            return true;
        }
        match organization {
            Some(org_id) => self.managed_organization_ids.iter().any(|id| id == org_id),
            None => false,
        }
    }

    /// Returns `true` when the caller has full configuration and deletion permission on `workspace`.
    #[must_use]
    pub fn can_configure_workspace(
        &self,
        workspace: &Workspace,
        role: Option<Role>,
        in_maintenance: bool,
    ) -> bool {
        if in_maintenance || is_read_only_role(role) {
            return false;
        }
        if let Some(can_cfg) = workspace.can_configure {
            return can_cfg;
        }
        if self.is_unscoped_global_admin(role, in_maintenance) {
            return true;
        }
        workspace
            .organization
            .as_deref()
            .is_some_and(|oid| self.managed_organization_ids.iter().any(|id| id == oid))
    }

    /// Returns `true` when the caller may edit `workspace` (full configuration or delegated
    /// members-and-defaults-only administration).
    #[must_use]
    pub fn can_manage_workspace(
        &self,
        workspace: &Workspace,
        role: Option<Role>,
        in_maintenance: bool,
    ) -> bool {
        if in_maintenance || is_read_only_role(role) {
            return false;
        }
        self.can_configure_workspace(workspace, role, in_maintenance)
            || workspace.can_manage == Some(true)
    }

    /// Returns `true` when the caller may delete `workspace` (requires full configuration scope).
    #[must_use]
    pub fn can_remove_workspace(
        &self,
        workspace: &Workspace,
        role: Option<Role>,
        in_maintenance: bool,
    ) -> bool {
        self.can_configure_workspace(workspace, role, in_maintenance)
    }

    /// Returns a human-readable scope badge describing the caller's permission on `workspace`.
    #[must_use]
    pub fn workspace_scope_label(&self, workspace: &Workspace, role: Option<Role>) -> String {
        if is_read_only_role(role) {
            return "Read-only".to_string();
        }
        if self.is_unscoped_global_admin(role, false) {
            return "Server admin".to_string();
        }
        if self.can_configure_workspace(workspace, role, false) {
            return "Org owner".to_string();
        }
        if workspace.can_manage == Some(true) {
            return "Workspace admin".to_string();
        }
        match max_effective_project_access(workspace) {
            Some(Access::Approve) => "Approver".to_string(),
            Some(Access::Run) => "Runner".to_string(),
            Some(Access::Read) => "Reader".to_string(),
            None => "No project access".to_string(),
        }
    }

    /// Returns `true` when the caller may create a new organization (unscoped global admin only).
    #[must_use]
    pub fn can_create_organization(&self, role: Option<Role>, in_maintenance: bool) -> bool {
        !in_maintenance && !is_read_only_role(role) && self.can_create_organizations
    }

    /// Returns `true` when the caller may delete an organization (unscoped global admin only).
    #[must_use]
    pub fn can_remove_organization(&self, role: Option<Role>, in_maintenance: bool) -> bool {
        self.can_create_organization(role, in_maintenance)
    }

    /// Returns `true` when the caller may edit registered project assignments on an organization.
    #[must_use]
    pub fn can_edit_organization_projects(&self, role: Option<Role>, in_maintenance: bool) -> bool {
        self.can_create_organization(role, in_maintenance)
    }

    /// Returns `true` when the caller may edit `org` (global admin or owner listed in `managed_ids`).
    #[must_use]
    pub fn can_manage_organization(
        &self,
        org: &Organization,
        role: Option<Role>,
        in_maintenance: bool,
    ) -> bool {
        !in_maintenance
            && !is_read_only_role(role)
            && (self.can_create_organizations
                || self.managed_organization_ids.iter().any(|id| id == &org.id))
    }

    /// Returns the organizations this caller may manage (all organizations for global admins,
    /// otherwise only those listed in `managed_organization_ids`).
    #[must_use]
    pub fn manageable_organizations(
        &self,
        role: Option<Role>,
        in_maintenance: bool,
    ) -> Vec<&Organization> {
        if in_maintenance || is_read_only_role(role) {
            return Vec::new();
        }
        self.organizations
            .iter()
            .filter(|org| self.can_manage_organization(org, role, in_maintenance))
            .collect()
    }

    /// Returns `true` when the caller may create a new team in at least one organization.
    #[must_use]
    pub fn can_create_team(&self, role: Option<Role>, in_maintenance: bool) -> bool {
        if in_maintenance || is_read_only_role(role) {
            return false;
        }
        if self.organizations_loaded && self.organizations_supported {
            return self.can_create_organizations || !self.managed_organization_ids.is_empty();
        }
        self.can_manage_teams
    }

    /// Returns `true` when the caller may create or modify a team belonging to `organization_id`.
    #[must_use]
    pub fn can_manage_team_in_org(
        &self,
        organization_id: &str,
        role: Option<Role>,
        in_maintenance: bool,
    ) -> bool {
        if in_maintenance || is_read_only_role(role) {
            return false;
        }
        if self.can_create_organizations {
            return true;
        }
        if self.organizations_loaded && self.organizations_supported {
            return self
                .managed_organization_ids
                .iter()
                .any(|id| id == organization_id);
        }
        self.can_manage_teams
    }

    /// Returns `true` when the caller may edit or remove `team`.
    #[must_use]
    pub fn can_manage_team(&self, team: &Team, role: Option<Role>, in_maintenance: bool) -> bool {
        self.can_manage_team_in_org(&team.organization, role, in_maintenance)
    }

    /// Returns `true` when the caller has any management capability across workspaces,
    /// organizations, or teams (including delegated per-item permissions).
    #[must_use]
    pub fn has_any_management_scope(&self, role: Option<Role>, in_maintenance: bool) -> bool {
        if in_maintenance || is_read_only_role(role) {
            return false;
        }
        self.can_create_organizations
            || !self.managed_organization_ids.is_empty()
            || self.can_manage_workspaces
            || self.can_manage_organizations
            || self.can_manage_teams
            || self
                .workspaces
                .iter()
                .any(|w| w.can_manage == Some(true) || w.can_configure == Some(true))
    }

    /// Revalidates all active editor drafts against the latest role, maintenance mode, and
    /// catalog permissions, dropping any draft the caller is no longer permitted to save.
    pub fn revalidate_permissions(&mut self, role: Option<Role>, in_maintenance: bool) {
        if !in_maintenance && !self.can_link_accounts(role, in_maintenance) {
            self.account_links = None;
            self.account_draft = AccountDraft::default();
            if self.active_tab == WorkspaceAdminTab::LinkedAccounts {
                self.active_tab = WorkspaceAdminTab::default();
            }
        }
        if let Some(ref draft) = self.workspace_draft {
            let allowed = if draft.is_new {
                self.can_create_workspace(role, in_maintenance)
            } else {
                self.workspaces
                    .iter()
                    .find(|w| w.id == draft.record.id)
                    .is_some_and(|w| self.can_manage_workspace(w, role, in_maintenance))
            };
            if !allowed {
                self.workspace_draft = None;
                self.error = Some(
                    "Workspace edit closed because your role or delegated permissions changed."
                        .to_string(),
                );
            } else if !draft.is_new {
                if let Some(existing) = self.workspaces.iter().find(|w| w.id == draft.record.id) {
                    let can_cfg = self.can_configure_workspace(existing, role, in_maintenance);
                    if let Some(ref mut d) = self.workspace_draft {
                        d.members_and_defaults_only = !can_cfg;
                    }
                }
            }
        }
        if let Some(ref draft) = self.org_draft {
            let allowed = if draft.is_new {
                self.can_create_organization(role, in_maintenance)
            } else {
                self.organizations
                    .iter()
                    .find(|o| o.id == draft.record.id)
                    .is_some_and(|o| self.can_manage_organization(o, role, in_maintenance))
            };
            if !allowed {
                self.org_draft = None;
                self.error =
                    Some("Organization edit closed because your permissions changed.".to_string());
            } else if !draft.is_new {
                let locked = !self.can_edit_organization_projects(role, in_maintenance);
                if let Some(ref mut d) = self.org_draft {
                    d.projects_locked = locked;
                }
            }
        }
        if let Some(ref draft) = self.team_draft {
            let allowed = if draft.is_new {
                self.can_create_team(role, in_maintenance)
            } else {
                self.teams
                    .iter()
                    .find(|t| t.id == draft.record.id)
                    .is_some_and(|t| self.can_manage_team(t, role, in_maintenance))
            };
            if !allowed {
                self.team_draft = None;
                self.error = Some("Team edit closed because your permissions changed.".to_string());
            }
        }
    }
}

/// Several places fit a request, and the server asks which one it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceChoice {
    Workspaces(Vec<String>),
    Projects(Vec<String>),
}

/// The one a person says of a [`PlaceChoice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacePick {
    Workspace(String),
    Project(String),
}

impl PlaceChoice {
    /// The places `error` names, for any refusal that has them as data. One that names none has
    /// only its text to show.
    fn offered_by(error: &ProtocolError) -> Option<Self> {
        let ids = |kind: &str| {
            let ids = serde_json::from_value(error.data.get(kind)?.clone());
            ids.ok().filter(|ids: &Vec<String>| !ids.is_empty())
        };
        ids("workspaces")
            .map(Self::Workspaces)
            .or_else(|| ids("projects").map(Self::Projects))
    }

    /// Each place to choose from.
    #[must_use]
    pub fn picks(&self) -> Vec<PlacePick> {
        match self {
            Self::Workspaces(ids) => ids.iter().cloned().map(PlacePick::Workspace).collect(),
            Self::Projects(ids) => ids.iter().cloned().map(PlacePick::Project).collect(),
        }
    }

    /// What the person is asked.
    #[must_use]
    pub const fn question(&self) -> &'static str {
        match self {
            Self::Workspaces(_) => "Several workspaces can take this request. Send it to:",
            Self::Projects(_) => "Several projects can take this request. Send it to:",
        }
    }
}

/// Why a request was not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitRefusal {
    Said(String),
    /// The person says which place, and the same request goes there.
    WhichPlace(PlaceChoice),
}

impl From<String> for SubmitRefusal {
    fn from(why: String) -> Self {
        Self::Said(why)
    }
}

impl From<&ProtocolError> for SubmitRefusal {
    fn from(error: &ProtocolError) -> Self {
        PlaceChoice::offered_by(error).map_or_else(
            || Self::Said(crate::errors::present_protocol_inline(error)),
            Self::WhichPlace,
        )
    }
}

/// Draft state for creating a new Work Item inside `Work -> Work Items`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkSubmitDraft {
    /// Empty when the rules of the workspaces say which one the request is for.
    pub workspace: String,
    pub operation: Option<String>,
    pub continue_locally: bool,
    pub project: Option<String>,
    pub workflow: String,
    pub request: String,
    /// Typed scalar inputs for the selected published operation contract.
    pub inputs: BTreeMap<String, String>,
    /// Monotonic epoch bumped whenever workspace, operation, or daemon changes so UI input
    /// entities drop stale values cleanly.
    pub input_epoch: u64,
    pub prior_intent: Option<(String, String)>,
    pub key_counter: u64,
    pub submitting: bool,
    pub refusal: Option<SubmitRefusal>,
}

impl WorkSubmitDraft {
    /// Returns whether a local workflow and optional project are needed for submission.
    #[must_use]
    pub fn needs_local_workflow(&self) -> bool {
        self.operation.is_none() || self.continue_locally
    }

    /// Switches the target consumer workspace and clears stale operation, project, and input values.
    pub fn set_workspace(&mut self, workspace: String) {
        if self.workspace != workspace {
            self.workspace = workspace;
            self.operation = None;
            self.continue_locally = false;
            self.project = None;
            self.clear_inputs();
        }
        self.refusal = None;
    }

    /// Switches the selected published operation and clears stale operation inputs.
    pub fn set_operation(&mut self, operation: Option<String>) {
        if self.operation != operation {
            self.operation = operation;
            if self.operation.is_none() {
                self.continue_locally = false;
            }
            self.clear_inputs();
        }
        self.refusal = None;
    }

    /// Clears all typed operation inputs and bumps `input_epoch`.
    pub fn clear_inputs(&mut self) {
        self.inputs.clear();
        self.input_epoch = self.input_epoch.saturating_add(1);
        self.prior_intent = None;
    }

    /// Drops stale operation or input keys when the workspace catalog updates.
    pub fn reconcile_with_workspaces(&mut self, workspaces: &[Workspace]) {
        if self.workspace.is_empty() {
            return;
        }
        let Some(ws) = workspaces.iter().find(|w| w.id == self.workspace) else {
            self.workspace.clear();
            self.operation = None;
            self.continue_locally = false;
            self.project = None;
            self.clear_inputs();
            return;
        };
        if let Some(ref op) = self.operation {
            let available = available_operation_names(ws);
            if !available.iter().any(|name| name == op) {
                self.operation = None;
                self.continue_locally = false;
                self.clear_inputs();
            } else if let Some(contract) = operation_contract(ws, op) {
                let before = self.inputs.len();
                self.inputs
                    .retain(|k, _| contract.inputs.iter().any(|decl| decl == k));
                if self.inputs.len() != before {
                    self.input_epoch = self.input_epoch.saturating_add(1);
                    self.prior_intent = None;
                }
            } else if !self.inputs.is_empty() {
                self.clear_inputs();
            }
        } else if !self.inputs.is_empty() {
            self.clear_inputs();
        }
    }

    /// Builds the validated `inputs` payload for `work.submit` against the selected consumer
    /// workspace's `available_contracts`. Preserves empty inputs for historical empty-input
    /// operations and local-only submissions.
    pub fn build_inputs_payload(
        &self,
        workspace: &Workspace,
    ) -> Result<BTreeMap<String, String>, String> {
        let Some(ref op_name) = self.operation else {
            return Ok(BTreeMap::new());
        };
        let Some(contract) = operation_contract(workspace, op_name) else {
            return Ok(BTreeMap::new());
        };
        if contract.inputs.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut out = BTreeMap::new();
        for key in &contract.inputs {
            let trimmed = self.inputs.get(key).map(|v| v.trim()).unwrap_or_default();
            if trimmed.is_empty() {
                return Err(format!(
                    "Provide a value for operation input `{key}` before submitting."
                ));
            }
            out.insert(key.clone(), trimmed.to_string());
        }
        Ok(out)
    }

    /// Computes a deterministic intent fingerprint and reuses the idempotency key on retries
    /// of the exact same intent while minting a fresh key whenever fields or inputs change.
    pub fn idempotency_key_for_current_intent(
        &mut self,
        inputs: &BTreeMap<String, String>,
    ) -> String {
        let local = self.needs_local_workflow();
        let inputs_sig: String = inputs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let intent = format!(
            "{}|{}|{}|{}|{}|{}",
            self.workspace.trim(),
            self.operation.as_deref().unwrap_or(""),
            if local {
                self.project.as_deref().unwrap_or("")
            } else {
                ""
            },
            if local { self.workflow.trim() } else { "" },
            self.request.trim(),
            inputs_sig
        );
        if let Some((ref prev_intent, ref key)) = self.prior_intent {
            if prev_intent == &intent {
                return key.clone();
            }
        }
        self.key_counter = self.key_counter.saturating_add(1);
        let key = format!("desktop-wi-{}-{}", self.workspace.trim(), self.key_counter);
        self.prior_intent = Some((intent, key.clone()));
        key
    }

    /// Validates that the draft is ready to submit under the server grants of `workspace`, the one
    /// it names. What it leaves out of the destination is for the server to find, or to ask.
    pub fn validate(
        &self,
        workspace: Option<&Workspace>,
    ) -> Result<BTreeMap<String, String>, String> {
        if self.request.trim().is_empty() {
            return Err("Describe the request before submitting.".to_string());
        }
        let Some(workspace) = workspace else {
            return Ok(BTreeMap::new());
        };
        let runnable = runnable_projects(workspace);
        if runnable.is_empty() {
            return Err("You do not have run access to any project in this workspace.".to_string());
        }
        if let Some(ref op) = self.operation {
            let available = available_operation_names(workspace);
            if !available.iter().any(|a| a == op) {
                return Err(format!(
                    "Operation `{op}` is not available on this workspace."
                ));
            }
        }
        let inputs = self.build_inputs_payload(workspace)?;
        if self.needs_local_workflow() {
            if self.operation.is_some() && self.workflow.trim().is_empty() {
                return Err("Choose or enter a local workflow.".to_string());
            }
            if let Some(ref project) = self.project {
                if !runnable.iter().any(|p| p == project) {
                    return Err(format!(
                        "You do not have run access to project `{project}` in this workspace."
                    ));
                }
            } else if self.operation.is_some() {
                return Err(
                    "Choose a target project to continue locally after the team operation."
                        .to_string(),
                );
            }
        }
        Ok(inputs)
    }
}

/// Reactive state for the `Work -> Work Items` inbox.
#[derive(Debug, Clone, Default)]
pub struct WorkInboxState {
    pub items: Vec<WorkItem>,
    pub loading: bool,
    pub error: Option<String>,
    pub workspace_filter: Option<String>,
    pub selected_id: Option<String>,
    pub selected_detail: Option<WorkItem>,
    pub detail_loading: bool,
    pub detail_error: Option<String>,
    pub submit_open: bool,
    pub submit_draft: WorkSubmitDraft,
    pub diagnose_loading: bool,
    pub diagnose_error: Option<String>,
    pub diagnose_suggestions: Vec<WorkDiagnosisSuggestion>,
    pub diagnose_for_item: Option<String>,
    pub diagnose_context: Option<(String, String)>,
    pub review_item_id: Option<String>,
    pub review_preflight: Option<PreflightReport>,
    pub review_preflight_loading: bool,
    pub review_preflight_error: Option<String>,
    pub responding_id: Option<String>,
    pub respond_error: Option<String>,
    pub highlighted_initiative_id: Option<String>,
}

impl WorkInboxState {
    /// Returns `true` when the connected role allows submitting or responding to work items.
    #[must_use]
    pub fn role_can_mutate(role: Option<Role>, in_maintenance: bool) -> bool {
        !in_maintenance && !is_read_only_role(role)
    }

    /// Returns the detailed Work Item if loaded for `selected_id`, falling back to the summary row.
    #[must_use]
    pub fn active_item(&self) -> Option<&WorkItem> {
        let id = self.selected_id.as_deref()?;
        if let Some(ref detail) = self.selected_detail {
            if detail.id == id {
                return Some(detail);
            }
        }
        self.items.iter().find(|item| item.id == id)
    }

    /// Updates or inserts a Work Item in both the summary list and active detail cache.
    ///
    /// Authoritative `operation_inputs` are always taken from the incoming snapshot and
    /// never carried forward from an earlier cached item.
    pub fn upsert_item(&mut self, item: WorkItem) {
        let id = item.id.clone();
        if let Some(existing) = self.items.iter_mut().find(|entry| entry.id == id) {
            let prev_history = existing.history.clone();
            let prev_runs = existing.runs.clone();
            let prev_explanation = existing.explanation.clone();
            *existing = item.clone();
            if existing.history.is_empty() && !prev_history.is_empty() {
                existing.history = prev_history;
            }
            if existing.runs.is_empty() && !prev_runs.is_empty() {
                existing.runs = prev_runs;
            }
            if existing.explanation.is_none() && prev_explanation.is_some() {
                existing.explanation = prev_explanation;
            }
        } else {
            self.items.insert(0, item.clone());
        }
        if self.selected_id.as_deref() == Some(id.as_str()) {
            let mut next_detail = item;
            if let Some(ref prev) = self.selected_detail {
                if prev.id == id {
                    if next_detail.history.is_empty() && !prev.history.is_empty() {
                        next_detail.history = prev.history.clone();
                    }
                    if next_detail.runs.is_empty() && !prev.runs.is_empty() {
                        next_detail.runs = prev.runs.clone();
                    }
                    if next_detail.explanation.is_none() && prev.explanation.is_some() {
                        next_detail.explanation = prev.explanation.clone();
                    }
                }
            }
            self.selected_detail = Some(next_detail);
        }
    }

    /// Applies an authoritative `work.list { target }` detail snapshot without carrying
    /// forward stale or previously redacted `operation_inputs`, `history`, `runs`, or
    /// `explanation` fields.
    pub fn apply_detail(&mut self, detail: WorkItem) {
        let id = detail.id.clone();
        if let Some(existing) = self.items.iter_mut().find(|entry| entry.id == id) {
            *existing = detail.clone();
        } else {
            self.items.insert(0, detail.clone());
        }
        if self.selected_id.as_deref() == Some(id.as_str()) {
            self.selected_detail = Some(detail);
        }
    }

    /// Clears stale detail, cached summary entry, and any active review panel when a
    /// selected work item is missing, revoked, or unauthorized.
    pub fn clear_unavailable_detail(&mut self, id: &str, error: String) {
        self.selected_detail = None;
        self.items.retain(|entry| entry.id != id);
        if self.review_item_id.as_deref() == Some(id) {
            self.close_review();
        }
        self.detail_error = Some(error);
    }

    /// Clears stale diagnosis suggestions whenever the composer request or workspace changes.
    pub fn invalidate_diagnose(&mut self) {
        self.diagnose_loading = false;
        self.diagnose_error = None;
        self.diagnose_suggestions.clear();
        self.diagnose_for_item = None;
        self.diagnose_context = None;
    }

    /// Closes any active review modal/panel and clears its preflight snapshot.
    pub fn close_review(&mut self) {
        self.review_item_id = None;
        self.review_preflight = None;
        self.review_preflight_loading = false;
        self.review_preflight_error = None;
    }

    /// Revalidates open submission and review flows after a role, catalog, or maintenance change.
    pub fn revalidate_permissions(&mut self, role: Option<Role>, in_maintenance: bool) {
        if !Self::role_can_mutate(role, in_maintenance) {
            self.submit_open = false;
            self.submit_draft.submitting = false;
            self.close_review();
            self.responding_id = None;
        } else if let Some(ref review_id) = self.review_item_id {
            let still_reviewable =
                self.items
                    .iter()
                    .find(|i| &i.id == review_id)
                    .is_some_and(|i| {
                        i.can_respond
                            && matches!(i.status, WorkStatus::Ready | WorkStatus::Requested)
                    });
            if !still_reviewable {
                self.close_review();
            }
        }
        if let Some(ref detail) = self.selected_detail {
            let stale = self
                .items
                .iter()
                .find(|i| i.id == detail.id)
                .is_some_and(|summary| {
                    summary.operation_inputs != detail.operation_inputs
                        || summary.can_respond != detail.can_respond
                        || summary.status != detail.status
                });
            if stale {
                self.selected_detail = None;
            }
        }
    }
}

/// Interactive draft for defining and validating a multi-repository [`InitiativeSpec`]
/// with published-operation and local-workflow stages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitiativeEditorDraft {
    pub draft_epoch: u64,
    pub mode: AdminEditorMode,
    /// Optional consumer workspace passed to `initiative.check` and `initiative.define`.
    pub workspace: Option<String>,
    pub spec: InitiativeSpec,
    /// Pending `key` text per stage index when adding custom workflow-stage input entries.
    pub pending_input_key: BTreeMap<usize, String>,
    pub json_source: String,
    pub json_error: Option<String>,
    pub check_result: Option<InitiativeCheckResult>,
    pub checking: bool,
    pub defining: bool,
    pub error: Option<String>,
}

impl InitiativeEditorDraft {
    /// Creates a new initiative draft seeded with one stage targeting `default_project`.
    #[must_use]
    pub fn new_draft(
        default_workspace: Option<String>,
        default_project: Option<String>,
        draft_epoch: u64,
    ) -> Self {
        let spec = InitiativeSpec {
            id: String::new(),
            description: String::new(),
            stages: vec![InitiativeStageSpec {
                id: "stage-1".to_string(),
                project_id: default_project.unwrap_or_default(),
                workflow: String::new(),
                operation: None,
                wait_for: StageWaitFor::Merged,
                after: Vec::new(),
                on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                inputs: BTreeMap::new(),
            }],
        };
        let json_source = serde_json::to_string_pretty(&spec).unwrap_or_else(|_| "{}".to_string());
        Self {
            draft_epoch,
            mode: AdminEditorMode::Form,
            workspace: default_workspace,
            spec,
            pending_input_key: BTreeMap::new(),
            json_source,
            json_error: None,
            check_result: None,
            checking: false,
            defining: false,
            error: None,
        }
    }

    /// Synchronizes `json_source` from `spec`.
    pub fn sync_json_from_spec(&mut self) {
        self.json_source =
            serde_json::to_string_pretty(&self.spec).unwrap_or_else(|_| "{}".to_string());
        self.json_error = None;
    }

    /// Parses `json_source` into `spec` and runs static domain validation.
    pub fn parse_json_into_spec(&mut self) -> Result<InitiativeSpec, String> {
        let parsed: InitiativeSpec = decode_editor_json(&self.json_source, "initiative")?;
        let normalized = normalize_initiative_spec(&parsed);
        if let Err(errors) = check_initiative_spec(&normalized) {
            return Err(errors.join("; "));
        }
        self.spec = normalized.clone();
        self.json_error = None;
        Ok(normalized)
    }

    /// Builds and statically validates the [`InitiativeSpec`] from the active editor mode.
    pub fn build_checked_spec(&mut self) -> Result<InitiativeSpec, String> {
        let spec = match self.mode {
            AdminEditorMode::Form => normalize_initiative_spec(&self.spec),
            AdminEditorMode::Json => return self.parse_json_into_spec(),
        };
        if let Err(errors) = check_initiative_spec(&spec) {
            return Err(errors.join("; "));
        }
        Ok(spec)
    }

    /// Resets stage inputs when switching a stage between workflow and operation mode.
    pub fn set_stage_operation(&mut self, stage_idx: usize, operation: Option<String>) {
        if let Some(stage) = self.spec.stages.get_mut(stage_idx) {
            if stage.operation != operation {
                stage.operation = operation;
                if stage.operation.is_some() {
                    stage.workflow.clear();
                }
                stage.inputs.clear();
                self.check_result = None;
                self.error = None;
            }
        }
    }

    /// Clears stale operation selections when the consumer workspace changes.
    pub fn set_workspace(&mut self, workspace: Option<String>, ws_obj: Option<&Workspace>) {
        if self.workspace != workspace {
            self.workspace = workspace;
            let available_ops = ws_obj.map(available_operation_names).unwrap_or_default();
            for stage in &mut self.spec.stages {
                if let Some(ref op) = stage.operation {
                    if !available_ops.iter().any(|name| name == op) {
                        stage.operation = None;
                        stage.inputs.clear();
                    }
                }
            }
            self.check_result = None;
            self.error = None;
        }
    }
}

/// Normalizes whitespace on an [`InitiativeSpec`] before static checks or RPC dispatch.
#[must_use]
pub fn normalize_initiative_spec(spec: &InitiativeSpec) -> InitiativeSpec {
    InitiativeSpec {
        id: spec.id.trim().to_string(),
        description: spec.description.trim().to_string(),
        stages: spec
            .stages
            .iter()
            .map(|st| {
                let operation = st
                    .operation
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let workflow = if operation.is_some() {
                    String::new()
                } else {
                    st.workflow.trim().to_string()
                };
                let inputs = st
                    .inputs
                    .iter()
                    .filter_map(|(k, v)| {
                        let key = k.trim();
                        let val = v.trim();
                        (!key.is_empty() && !val.is_empty())
                            .then(|| (key.to_string(), val.to_string()))
                    })
                    .collect();
                InitiativeStageSpec {
                    id: st.id.trim().to_string(),
                    project_id: st.project_id.trim().to_string(),
                    workflow,
                    operation,
                    wait_for: st.wait_for,
                    after: normalize_string_list(&st.after),
                    on_upstream_no_changes: st.on_upstream_no_changes,
                    inputs,
                }
            })
            .collect(),
    }
}

/// Reactive state for defining, validating, and launching initiatives (including continuing
/// an existing Work Item into a defined initiative).
#[derive(Debug, Clone, Default)]
pub struct InitiativePanelState {
    pub next_draft_epoch: u64,
    pub draft: Option<InitiativeEditorDraft>,
    pub starting_id: Option<String>,
    /// Selected workspace override per `Defined` initiative ID before clicking Start.
    pub start_workspace: BTreeMap<String, String>,
    /// Selected existing Work Item ID per `Defined` initiative ID before clicking Start.
    pub start_work_item: BTreeMap<String, String>,
    pub error: Option<String>,
}

impl InitiativePanelState {
    /// Allocates the next monotonic draft epoch for initiative form inputs.
    pub fn allocate_draft_epoch(&mut self) -> u64 {
        self.next_draft_epoch = self.next_draft_epoch.saturating_add(1);
        self.next_draft_epoch
    }

    /// Revalidates open initiative authoring/launch drafts after role or maintenance changes.
    pub fn revalidate_permissions(&mut self, role: Option<Role>, in_maintenance: bool) {
        if !WorkInboxState::role_can_mutate(role, in_maintenance) {
            self.draft = None;
            self.starting_id = None;
        }
    }
}

/// One sanitized `(key, value)` row prepared for read-only display of authoritative
/// server-derived `operation_inputs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayOperationInput {
    /// Control-character-safe input key label.
    pub key: String,
    /// Control-character-safe input value with printable characters (`=`, quotes, spaces)
    /// preserved verbatim and control/directional characters visibly escaped.
    pub value: String,
    /// `true` when the raw key or value contained escaped control or directional characters.
    pub had_control_chars: bool,
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Escapes ASCII/Unicode control and bidirectional override characters so untrusted
/// operation inputs render safely without spoofing or layout corruption while preserving
/// printable characters (`=`, quotes, spaces) verbatim.
#[must_use]
pub fn sanitize_operation_input_text(raw: &str, allow_newlines: bool) -> (String, bool) {
    let mut out = String::with_capacity(raw.len());
    let mut escaped = false;
    for ch in raw.chars() {
        match ch {
            '\n' if allow_newlines => out.push('\n'),
            '\n' => {
                out.push_str("\\n");
                escaped = true;
            }
            '\r' => {
                out.push_str("\\r");
                escaped = true;
            }
            '\t' => {
                out.push_str("\\t");
                escaped = true;
            }
            c if c.is_control() || is_bidi_control(c) => {
                out.push_str(&format!("\\u{{{:04x}}}", c as u32));
                escaped = true;
            }
            c => out.push(c),
        }
    }
    (out, escaped)
}

/// Formats authoritative `operation_inputs` in deterministic key order for read-only display.
#[must_use]
pub fn format_operation_inputs_for_display(
    inputs: &BTreeMap<String, String>,
) -> Vec<DisplayOperationInput> {
    inputs
        .iter()
        .map(|(k, v)| {
            let (key, key_escaped) = sanitize_operation_input_text(k, false);
            let (value, val_escaped) = sanitize_operation_input_text(v, true);
            DisplayOperationInput {
                key,
                value,
                had_control_chars: key_escaped || val_escaped,
            }
        })
        .collect()
}

/// Returns `true` when `item` can be continued into a `Defined` initiative via `initiative.start`.
#[must_use]
pub fn work_item_can_continue_in_initiative(item: &WorkItem) -> bool {
    item.initiative_id.is_none()
        && item.operation.is_none()
        && matches!(item.status, WorkStatus::NeedsSelection | WorkStatus::Ready)
}

/// Human-readable label for a workspace [`Access`] grant.
#[must_use]
pub const fn format_access(access: Access) -> &'static str {
    match access {
        Access::Read => "Read",
        Access::Run => "Run",
        Access::Approve => "Approve",
    }
}

/// Cycles `Read -> Run -> Approve -> Read` for compact GPUI inline selectors.
#[must_use]
pub const fn cycle_access(access: Access) -> Access {
    match access {
        Access::Read => Access::Run,
        Access::Run => Access::Approve,
        Access::Approve => Access::Read,
    }
}

/// Splits a comma- or newline-separated list into deduplicated trimmed strings.
#[must_use]
pub fn parse_csv_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for token in raw.split([',', '\n']) {
        let trimmed = token.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn normalize_string_list(items: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn decode_editor_json<T: serde::de::DeserializeOwned>(
    source: &str,
    subject: &str,
) -> Result<T, String> {
    serde_json::from_str(source).map_err(|err| {
        eprintln!("yunta-desktop: failed to parse {subject} JSON: {err}");
        format!(
            "Could not parse the {subject} JSON. Check the syntax and field types, then try again."
        )
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn effective_project_access_never_infers_run_from_admin_or_other_member_grants() {
        let ws_empty_projection = Workspace {
            id: "checkout".into(),
            name: "Checkout".into(),
            projects: vec!["shop".into(), "mobile".into()],
            members: vec![Member {
                subject: "other-user".into(),
                project: "shop".into(),
                access: Access::Approve,
            }],
            can_manage: Some(true),
            can_configure: Some(true),
            project_access: Some(BTreeMap::new()),
            ..Default::default()
        };
        assert_eq!(effective_project_access(&ws_empty_projection, "shop"), None);
        assert!(runnable_projects(&ws_empty_projection).is_empty());

        let ws_read_only_projection = Workspace {
            project_access: Some(BTreeMap::from([("shop".into(), Access::Read)])),
            ..ws_empty_projection.clone()
        };
        assert_eq!(
            effective_project_access(&ws_read_only_projection, "shop"),
            Some(Access::Read)
        );
        assert!(runnable_projects(&ws_read_only_projection).is_empty());

        let ws_missing_projection_manager = Workspace {
            project_access: None,
            ..ws_empty_projection
        };
        assert_eq!(
            effective_project_access(&ws_missing_projection_manager, "shop"),
            None
        );
        assert!(runnable_projects(&ws_missing_projection_manager).is_empty());

        let ws_run_projection = Workspace {
            id: "checkout".into(),
            name: "Checkout".into(),
            projects: vec!["shop".into(), "mobile".into()],
            can_manage: Some(false),
            can_configure: Some(false),
            project_access: Some(BTreeMap::from([
                ("shop".into(), Access::Run),
                ("mobile".into(), Access::Read),
            ])),
            ..Default::default()
        };
        assert_eq!(runnable_projects(&ws_run_projection), vec!["shop"]);
    }

    #[test]
    fn a_delegated_admin_saves_members_and_defaults_only() {
        let existing = Workspace {
            id: "checkout".into(),
            name: "Checkout".into(),
            revision: 2,
            projects: vec!["shop".into()],
            administrators: vec!["alice".into()],
            can_manage: Some(true),
            can_configure: Some(false),
            ..Default::default()
        };
        let mut draft = WorkspaceEditorDraft::edit_existing(existing.clone(), false, 1);
        assert!(draft.members_and_defaults_only);

        // A member and a default go through, and nothing else of the workspace changes.
        draft.record.members.push(Member {
            subject: "bob".into(),
            project: "shop".into(),
            access: Access::Run,
        });
        draft.record.name = "Renamed".into();
        let mut room = RuleDraft::new(&draft.rules, "default", "shop".into());
        room.pattern = "*".into();
        draft.rules.push(room);
        let catalog = std::slice::from_ref(&existing);
        let payload = draft.build_save_payload(catalog, &[], &[], false).unwrap();
        assert_eq!(payload.members.len(), 1);
        assert_eq!(payload.name, "Checkout");
        let saved = &payload.automations;
        assert_eq!(saved.len(), 1);
        assert!(saved[0].is_default() && saved[0].project.as_deref() == Some("shop"));

        // A rule that starts work by itself does not, and neither does any other field.
        draft.show_json().unwrap();
        let mut starts_work = payload.clone();
        starts_work.automations[0].workflow = Some("review".into());
        starts_work.automations[0].pattern = "retry".into();
        let renamed = Workspace {
            name: "Tampered".into(),
            ..payload
        };
        for tampered in [starts_work, renamed] {
            draft.json_source = serde_json::to_string(&tampered).unwrap();
            let refused = draft.build_save_payload(catalog, &[], &[], false);
            assert!(refused.unwrap_err().contains("defaults"));
        }
    }

    /// The JSON is of the whole form, so a rule that cannot be one yet keeps the person in it.
    #[test]
    fn a_half_written_rule_keeps_the_form() {
        let mut draft = WorkspaceEditorDraft::new_draft(None, 1);
        let mut rule = RuleDraft::new(&[], "auto", "shop".into());
        rule.facts.push(FactDraft {
            name: "Board Name".into(),
            value: "PAY".into(),
        });
        draft.rules.push(rule);
        assert!(draft.show_json().unwrap_err().contains("Board Name"));
        assert_eq!(draft.mode, AdminEditorMode::Form);

        draft.rules[0].facts[0].name = "board".into();
        draft.show_json().unwrap();
        assert_eq!(draft.mode, AdminEditorMode::Json);
        assert!(draft.json_source.contains("\"board\": \"PAY\""));
    }

    #[test]
    fn a_refusal_offers_the_places_it_names() {
        let refused = |data| {
            let error = ProtocolError::invalid("workspace_required", "which one?").with_data(data);
            SubmitRefusal::from(&error)
        };
        let ids = vec!["checkout".to_string(), "billing".to_string()];
        assert_eq!(
            refused(serde_json::json!({ "workspaces": ids })),
            SubmitRefusal::WhichPlace(PlaceChoice::Workspaces(ids.clone()))
        );
        assert_eq!(
            refused(serde_json::json!({ "projects": ids })),
            SubmitRefusal::WhichPlace(PlaceChoice::Projects(ids))
        );
        for nowhere in [
            serde_json::Value::Null,
            serde_json::json!({ "workspaces": [] }),
        ] {
            let told = refused(nowhere);
            assert!(matches!(told, SubmitRefusal::Said(why) if why.contains("which one?")));
        }
    }

    #[test]
    fn org_owner_scope_locks_projects_and_limits_teams_and_workspaces_to_managed_org() {
        let org_acme = Organization {
            id: "acme".into(),
            name: "Acme".into(),
            revision: 1,
            owners: vec!["olivia".into()],
            projects: vec!["shop".into()],
        };
        let org_beta = Organization {
            id: "beta".into(),
            name: "Beta".into(),
            revision: 1,
            owners: vec!["bob".into()],
            projects: vec!["billing".into()],
        };
        let admin = WorkspaceAdminState {
            organizations: vec![org_acme.clone(), org_beta.clone()],
            can_manage_organizations: true,
            can_create_organizations: false,
            managed_organization_ids: vec!["acme".into()],
            organizations_loaded: true,
            organizations_supported: true,
            can_manage_teams: true,
            can_manage_workspaces: true,
            ..Default::default()
        };
        assert!(!admin.can_create_organization(Some(Role::Runner), false));
        assert!(!admin.can_remove_organization(Some(Role::Runner), false));
        assert!(!admin.can_edit_organization_projects(Some(Role::Runner), false));
        assert!(admin.can_manage_organization(&org_acme, Some(Role::Runner), false));
        assert!(!admin.can_manage_organization(&org_beta, Some(Role::Runner), false));
        assert!(!admin.can_create_workspace_in_org(None, Some(Role::Runner), false));
        assert!(admin.can_create_workspace_in_org(Some("acme"), Some(Role::Runner), false));
        assert!(!admin.can_create_workspace_in_org(Some("beta"), Some(Role::Runner), false));
        assert!(admin.can_manage_team_in_org("acme", Some(Role::Runner), false));
        assert!(!admin.can_manage_team_in_org("beta", Some(Role::Runner), false));

        // Org owner edit locks projects even in JSON mode.
        let mut org_draft = OrganizationEditorDraft::edit_existing(org_acme.clone(), false, 1);
        org_draft.mode = AdminEditorMode::Json;
        let mut changed = org_acme.clone();
        changed.projects.push("extra".into());
        org_draft.json_source = serde_json::to_string_pretty(&changed).unwrap_or_default();
        assert!(org_draft
            .build_save_payload(&[org_acme, org_beta], &[], &[])
            .is_err());
    }

    #[test]
    fn work_submit_draft_validates_contract_inputs_clears_stale_and_preserves_empty_ops() {
        let ws = Workspace {
            id: "checkout".into(),
            name: "Checkout".into(),
            projects: vec!["shop".into()],
            available_operations: vec!["rotate-keys".into(), "health-check".into()],
            available_contracts: vec![
                OperationContract {
                    name: "rotate-keys".into(),
                    inputs: vec!["service".into(), "env".into()],
                    outputs: vec!["receipt-id".into()],
                },
                OperationContract {
                    name: "health-check".into(),
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                },
            ],
            project_access: Some(BTreeMap::from([("shop".into(), Access::Run)])),
            ..Default::default()
        };

        let mut draft = WorkSubmitDraft {
            workspace: "checkout".into(),
            operation: Some("rotate-keys".into()),
            request: "Rotate staging keys".into(),
            ..Default::default()
        };
        // Missing declared inputs fails validation.
        assert!(draft.validate(Some(&ws)).is_err());

        draft.inputs.insert("service".into(), "  payments ".into());
        draft.inputs.insert("env".into(), "staging".into());
        draft.inputs.insert("stale-key".into(), "ignored".into());
        let inputs = draft.validate(Some(&ws)).expect("typed inputs must pass");
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs.get("service").map(String::as_str), Some("payments"));
        assert_eq!(inputs.get("env").map(String::as_str), Some("staging"));

        let k1 = draft.idempotency_key_for_current_intent(&inputs);
        let mut changed_inputs = inputs.clone();
        changed_inputs.insert("env".into(), "prod".into());
        let k2 = draft.idempotency_key_for_current_intent(&changed_inputs);
        assert_ne!(k1, k2);

        // Switching to a historical empty-input operation clears stale inputs and submits empty map.
        draft.set_operation(Some("health-check".into()));
        assert!(draft.inputs.is_empty());
        let empty = draft
            .validate(Some(&ws))
            .expect("empty-input operation must succeed");
        assert!(empty.is_empty());

        // What a request leaves out is for the rules to say. What follows an operation is not.
        draft.set_operation(None);
        assert_eq!(draft.validate(Some(&ws)), Ok(BTreeMap::new()));
        assert_eq!(draft.validate(None), Ok(BTreeMap::new()));
        draft.set_operation(Some("health-check".into()));
        draft.continue_locally = true;
        assert!(draft.validate(Some(&ws)).is_err());
    }

    #[test]
    fn initiative_editor_draft_validates_operation_and_workflow_stage_refs() {
        let mut draft =
            InitiativeEditorDraft::new_draft(Some("checkout".into()), Some("shop".into()), 1);
        draft.spec.id = "q4-rollout".into();
        draft.spec.description = "Audit then deploy".into();
        draft.spec.stages = vec![
            InitiativeStageSpec {
                id: "audit".into(),
                project_id: "shop".into(),
                workflow: String::new(),
                operation: Some("security-audit".into()),
                wait_for: StageWaitFor::Merged,
                after: Vec::new(),
                on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                inputs: BTreeMap::from([("service".into(), "checkout".into())]),
            },
            InitiativeStageSpec {
                id: "deploy".into(),
                project_id: "shop".into(),
                workflow: "review".into(),
                operation: None,
                wait_for: StageWaitFor::Merged,
                after: vec!["audit".into()],
                on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                inputs: BTreeMap::from([(
                    "audit-ref".into(),
                    "${stages.audit.outputs.audit-report}".into(),
                )]),
            },
        ];
        assert!(draft.build_checked_spec().is_ok());

        // Referencing an operation stage output without `after` fails static check.
        if let Some(deploy) = draft.spec.stages.get_mut(1) {
            deploy.after.clear();
        }
        assert!(draft.build_checked_spec().is_err());
    }

    #[test]
    fn operation_inputs_display_preserves_quotes_equals_long_values_and_escapes_controls() {
        let long_val = "segment=".repeat(512);
        let inputs = BTreeMap::from([
            (
                "a-clean".into(),
                "service=\"payments\" env='prod' k=v=2".into(),
            ),
            ("b-long".into(), long_val.clone()),
            (
                "c-ctrl\nkey".into(),
                "line1\nline2\r\t\x1b[31mRED\x1b[0m\0\u{202e}spoof".into(),
            ),
        ]);
        let rows = format_operation_inputs_for_display(&inputs);
        assert_eq!(rows.len(), 3);

        assert_eq!(rows[0].key, "a-clean");
        assert_eq!(rows[0].value, "service=\"payments\" env='prod' k=v=2");
        assert!(!rows[0].had_control_chars);

        assert_eq!(rows[1].key, "b-long");
        assert_eq!(rows[1].value, long_val);
        assert!(!rows[1].had_control_chars);

        assert_eq!(rows[2].key, "c-ctrl\\nkey");
        assert!(rows[2].had_control_chars);
        assert!(rows[2].value.contains("line1\nline2"));
        assert!(rows[2].value.contains("\\r"));
        assert!(rows[2].value.contains("\\t"));
        assert!(rows[2].value.contains("\\u{001b}[31mRED\\u{001b}[0m"));
        assert!(rows[2].value.contains("\\u{0000}"));
        assert!(rows[2].value.contains("\\u{202e}spoof"));
        assert!(
            rows[2].value.chars().all(|c| !c.is_control() || c == '\n'),
            "only raw newlines may remain in sanitized multi-line values"
        );
        assert!(
            rows[2].key.chars().all(|c| !c.is_control()),
            "sanitized keys must contain no control characters at all"
        );
    }

    #[test]
    fn work_inbox_never_carries_forward_stale_operation_inputs() {
        let mut inbox = WorkInboxState::default();
        let owner_item = WorkItem {
            id: "wi-op-1".into(),
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: None,
            external_ref: None,
            workspace: "security".into(),
            request: "Rotate vault key".into(),
            workflow: "vault-rotate".into(),
            project: Some("vault".into()),
            operation: Some("rotate-keys".into()),
            choices: Vec::new(),
            actor: "alice".into(),
            status: WorkStatus::Requested,
            run_id: None,
            can_respond: true,
            operation_inputs: BTreeMap::from([("service".into(), "payments".into())]),
            outputs: BTreeMap::new(),
            history: Vec::new(),
            runs: Vec::new(),
            explanation: None,
        };
        inbox.selected_id = Some("wi-op-1".into());
        inbox.apply_detail(owner_item.clone());
        assert_eq!(
            inbox
                .active_item()
                .and_then(|i| i.operation_inputs.get("service"))
                .map(String::as_str),
            Some("payments")
        );

        let mut redacted = owner_item;
        redacted.operation_inputs.clear();
        redacted.can_respond = false;
        inbox.upsert_item(redacted);
        assert!(
            inbox
                .active_item()
                .is_some_and(|i| i.operation_inputs.is_empty()),
            "upsert_item must never preserve prior operation_inputs once redacted"
        );
    }

    #[test]
    fn json_editors_return_plain_english_without_serde_diagnostics() {
        let bad_json = "{bad json: [1,}";

        let mut ws_draft = WorkspaceEditorDraft::new_draft(None, 1);
        ws_draft.mode = AdminEditorMode::Json;
        ws_draft.json_source = bad_json.to_string();
        let ws_err = ws_draft
            .parse_json_into_record(&[], &[], &[], false)
            .expect_err("malformed workspace JSON must fail");
        assert!(
            ws_err.contains("Check the syntax")
                && !ws_err.contains("key must be a string")
                && !ws_err.contains("line 1"),
            "unexpected workspace JSON error: {ws_err}"
        );

        let mut org_draft = OrganizationEditorDraft::new_draft(2);
        org_draft.mode = AdminEditorMode::Json;
        org_draft.json_source = bad_json.to_string();
        let org_err = org_draft
            .build_save_payload(&[], &[], &[])
            .expect_err("malformed organization JSON must fail");
        assert!(
            org_err.contains("Check the syntax")
                && !org_err.contains("key must be a string")
                && !org_err.contains("line 1"),
            "unexpected organization JSON error: {org_err}"
        );

        let mut team_draft = TeamEditorDraft::new_draft(None, 3);
        team_draft.mode = AdminEditorMode::Json;
        team_draft.json_source = bad_json.to_string();
        let team_err = team_draft
            .build_save_payload(&[], &[])
            .expect_err("malformed team JSON must fail");
        assert!(
            team_err.contains("Check the syntax")
                && !team_err.contains("key must be a string")
                && !team_err.contains("line 1"),
            "unexpected team JSON error: {team_err}"
        );

        let mut init_draft = InitiativeEditorDraft::new_draft(None, None, 4);
        init_draft.mode = AdminEditorMode::Json;
        init_draft.json_source = bad_json.to_string();
        let init_err = init_draft
            .parse_json_into_spec()
            .expect_err("malformed initiative JSON must fail");
        assert!(
            init_err.contains("Check the syntax")
                && !init_err.contains("key must be a string")
                && !init_err.contains("line 1"),
            "unexpected initiative JSON error: {init_err}"
        );
    }
}
