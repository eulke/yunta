//! Workflow roles as the editor sees them in the active project. The domain resolves an
//! assignment, a workflow default or a profile of the same name. The model lists supply
//! the version that a profile runs today. The picker always writes the role.

use std::collections::BTreeSet;
use yunta_domain::config::{provider_name, AgentProfile, AgentProfileIcon, Config, KnownCli};
use yunta_domain::id::AgentName;
use yunta_domain::model::{at_effort, ExactModel, ModelRule};
use yunta_domain::roles::{ChoiceSource, RoleChoice, RoleSource};
use yunta_domain::workflow::WorkflowDefaults;

use crate::model_picker::ModelLists;
use crate::words::listed;

/// The agent profiles a project resolves to.
#[derive(Debug, Clone, Default)]
pub struct ProjectAgentProfiles {
    /// `None` for the project of the place the app is on, when it has no name.
    project: Option<String>,
    config: Config,
}

/// A role and the profile that fills it, or the reason it cannot run here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRole {
    pub name: AgentName,
    pub label: String,
    pub profile: Result<ProjectAgentProfile, RoleProblem>,
}

/// A project can lack a role entirely, or its explicit choice can be broken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleProblem {
    Absent,
    Invalid(String),
}

impl RoleProblem {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Absent => "Not in this project",
            Self::Invalid(_) => "Check role",
        }
    }

    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Absent => self.label(),
            Self::Invalid(problem) => problem,
        }
    }
}

/// One agent profile of a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAgentProfile {
    pub name: AgentName,
    pub icon: Option<AgentProfileIcon>,
    /// The CLI that runs it, for its mark. Absent for an agent Yunta knows nothing about.
    pub cli: Option<KnownCli>,
    /// `Claude Code`, for who does not see the mark.
    pub provider: String,
    /// `Latest Opus · High`.
    pub rule: String,
    /// The version it stands for. `None` when nobody says which.
    pub today: Option<ExactModel>,
}

impl ProjectAgentProfile {
    /// `Opus 5.6 · High`, or the rule when nobody says which version it stands for.
    #[must_use]
    pub fn runs(&self) -> String {
        match &self.today {
            Some(exact) => exact.to_string(),
            None => self.rule.clone(),
        }
    }
}

impl ProjectAgentProfiles {
    #[must_use]
    pub const fn new(project: Option<String>, config: Config) -> Self {
        Self { project, config }
    }

    /// A role occurs once, even when it has a profile, a default and an assignment.
    #[must_use]
    pub fn roles(&self, defaults: &WorkflowDefaults, lists: &ModelLists) -> Vec<ProjectRole> {
        let run = &self.config.run;
        let names: BTreeSet<_> = run
            .agent_profiles
            .keys()
            .chain(run.assignments.keys())
            .chain(defaults.roles.keys())
            .collect();
        names
            .into_iter()
            .map(|name| self.role(name, defaults, lists))
            .collect()
    }

    /// A broken assignment stays visible even if the role has a usable default.
    #[must_use]
    pub fn role(
        &self,
        name: &AgentName,
        defaults: &WorkflowDefaults,
        lists: &ModelLists,
    ) -> ProjectRole {
        let host = &self.config.host;
        let choice = RoleChoice::of(name, defaults, &self.config.run, Some(host));
        let target = &choice.agent_profile;
        let label = match choice.source {
            ChoiceSource::Bound(RoleSource::Assignment(scope)) => {
                format!("{name} → {target}, {} assignment", scope.adjective())
            }
            ChoiceSource::Bound(RoleSource::Workflow) => format!("{name}, workflow default"),
            ChoiceSource::AgentProfile => name.to_string(),
        };
        let profile = match choice.problem {
            Some(problem) => Err(RoleProblem::Invalid(problem)),
            None if choice.source == ChoiceSource::Bound(RoleSource::Workflow) => defaults
                .roles
                .get(name)
                .ok_or(RoleProblem::Absent)
                .and_then(|recipe| recipe.definition(host).map_err(RoleProblem::Invalid))
                .map(|profile| self.read(name, &profile, lists)),
            None => self.find(target, lists).ok_or(RoleProblem::Absent),
        };
        ProjectRole {
            name: name.clone(),
            label,
            profile,
        }
    }

    /// `None` for a name this project gives to no agent profile.
    #[must_use]
    fn find(&self, name: &AgentName, lists: &ModelLists) -> Option<ProjectAgentProfile> {
        let agent_profile = self.config.run.agent_profiles.get(name)?;
        Some(self.read(name, agent_profile, lists))
    }

    /// What the agent profiles `named` by a step run here, and that it is only here. `None` when this
    /// project has none of them.
    #[must_use]
    pub fn hint(
        &self,
        named: &[AgentName],
        defaults: &WorkflowDefaults,
        lists: &ModelLists,
    ) -> Option<String> {
        let mut models: Vec<String> = Vec::new();
        let mut bindings = Vec::new();
        for name in named {
            let role = self.role(name, defaults, lists);
            let agent_profile = match role.profile {
                Ok(profile) => profile,
                Err(RoleProblem::Absent) => continue,
                Err(RoleProblem::Invalid(why)) => return Some(why),
            };
            if role.label != name.as_str() && !bindings.contains(&role.label) {
                bindings.push(role.label);
            }
            let model = match &agent_profile.today {
                Some(exact) => exact.name.clone(),
                None => agent_profile.rule,
            };
            if !models.contains(&model) {
                models.push(model);
            }
        }
        if models.is_empty() {
            return None;
        }
        if !bindings.is_empty() {
            return Some(bindings.join(" · "));
        }
        let models = listed(&models);
        let project = self.project.as_deref().unwrap_or("this project");
        let runs = if named.len() > 1 {
            "they run"
        } else {
            "it runs"
        };
        Some(format!(
            "In {project} {runs} {models}. Another project can use other models without touching \
             this workflow."
        ))
    }

    fn read(
        &self,
        name: &AgentName,
        agent_profile: &AgentProfile,
        lists: &ModelLists,
    ) -> ProjectAgentProfile {
        let offered = lists.offered(
            &agent_profile.provider,
            agent_profile.known_cli(&self.config),
        );
        let provider = match lists.of(&agent_profile.provider) {
            Some(list) => list.provider_name.clone(),
            None => provider_name(&agent_profile.provider, offered.cli),
        };
        let today = offered.exact(agent_profile);
        let effort = match &today {
            Some(exact) => exact.effort.as_deref(),
            None => agent_profile.effort.as_deref(),
        };
        let rule = ModelRule::read(agent_profile.model.as_deref(), &offered).label(&provider);
        let rule = at_effort(&rule, effort);
        ProjectAgentProfile {
            name: name.clone(),
            icon: agent_profile.icon,
            cli: offered.cli,
            provider,
            rule,
            today,
        }
    }
}

#[cfg(test)]
mod tests {
    use yunta_domain::config::{parse_config, ConfigScope};
    use yunta_domain::id::ProviderId;
    use yunta_domain::model::{Model, ModelFamily};
    use yunta_protocol::methods::Refresh;
    use yunta_protocol::views::{ModelListSource, ProviderModelsView};

    use super::*;

    fn named(names: &[&str]) -> Vec<AgentName> {
        let name = |name: &&str| AgentName::parse(name).unwrap();
        names.iter().map(name).collect()
    }

    fn project(name: Option<&str>) -> ProjectAgentProfiles {
        let source = "version: 1\nagent_profiles:\n  \
             builder: { provider: claude, model: opus, effort: high, icon: helmet }\n  \
             twin: { provider: claude, model: claude-opus-5-6, icon: owl }\n  \
             triage: { provider: claude, model: claude-haiku-5-5 }\n  \
             own: { provider: codex }\n";
        let layer = parse_config(source, ConfigScope::Project).unwrap();
        ProjectAgentProfiles::new(name.map(str::to_owned), layer.config)
    }

    fn lists() -> ModelLists {
        let model = |id: &str, name: &str, family: &str| Model {
            id: id.to_owned(),
            name: name.to_owned(),
            about: None,
            family: ModelFamily {
                id: family.to_lowercase(),
                name: family.to_owned(),
            },
            version: None,
            latest: true,
            efforts: Some(vec!["medium".to_owned(), "high".to_owned()]),
            default_effort: Some("medium".to_owned()),
        };
        let claude = ProviderModelsView {
            provider: ProviderId::parse("claude").unwrap(),
            provider_name: "Claude Code".to_owned(),
            aliases: Vec::new(),
            cli: Some(KnownCli::Claude),
            source: ModelListSource::Live,
            default_model: Some("claude-opus-5-6".to_owned()),
            models: vec![
                model("claude-opus-5-6", "Opus 5.6", "Opus"),
                model("claude-haiku-5-5", "Haiku 5.5", "Haiku"),
            ],
            refused: Vec::new(),
            checked_at: None,
            out_of_quota_at: None,
            note: None,
        };
        let mut lists = ModelLists::default();
        assert_eq!(lists.opened(), Some(Refresh::Never));
        assert_eq!(
            lists.listed(Refresh::Never, vec![claude]),
            Some(Refresh::WhenOld)
        );
        lists
    }

    /// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/model.rs`
    #[test]
    fn an_agent_profile_says_its_rule_and_what_it_runs_today() {
        let (project, lists) = (project(None), lists());
        let says = |name: &str| {
            let name = AgentName::parse(name).unwrap();
            let agent_profile = project.find(&name, &lists).unwrap();
            (
                agent_profile.provider.clone(),
                agent_profile.rule.clone(),
                agent_profile.runs(),
            )
        };
        let words = |of: [&str; 3]| (of[0].to_owned(), of[1].to_owned(), of[2].to_owned());
        assert_eq!(
            says("builder"),
            words(["Claude Code", "Latest Opus · High", "Opus 5.6 · High"])
        );
        assert_eq!(
            says("triage"),
            words(["Claude Code", "Haiku 5.5 · Medium", "Haiku 5.5 · Medium"])
        );
        // Nobody lists what Codex runs by default.
        assert_eq!(
            says("own"),
            words(["Codex", "Codex default", "Codex default"])
        );
        assert_eq!(project.find(&named(&["reviewer"])[0], &lists), None);
        assert_eq!(project.roles(&WorkflowDefaults::default(), &lists).len(), 4);
        let icon = |name: &str| project.find(&name.parse().unwrap(), &lists).unwrap().icon;
        assert_eq!(icon("builder"), Some(AgentProfileIcon::Helmet));
        assert_eq!(icon("twin"), Some(AgentProfileIcon::Owl));
        assert_eq!(icon("own"), None);
    }

    /// A broken assignment stops resolution even with both kinds of defaults available.
    /// Reached by: `crates/domain/src/roles.rs`
    #[test]
    fn a_broken_assignment_never_uses_a_workflow_default_or_matching_profile() {
        let layer = parse_config(
            "version: 1\nagent_profiles:\n  writer: {provider: claude}\nassignments:\n  writer: missing\n",
            ConfigScope::Project,
        ).unwrap();
        let project = ProjectAgentProfiles::new(None, layer.config);
        let defaults = WorkflowDefaults {
            roles: serde_json::from_value(serde_json::json!({
                "writer": {"cli": "codex", "model": "test"}
            }))
            .unwrap(),
            ..WorkflowDefaults::default()
        };
        let lists = lists();
        let roles = project.roles(&defaults, &lists);
        assert_eq!(roles.len(), 1);
        let problem = roles[0].profile.as_ref().unwrap_err();
        assert_eq!(problem.label(), "Check role");
        assert!(problem.reason().contains("missing"));
        assert_eq!(
            project
                .hint(&named(&["writer"]), &defaults, &lists)
                .as_deref(),
            Some(problem.reason())
        );
    }

    #[test]
    fn the_hint_names_each_model_once_and_the_project() {
        let lists = lists();
        let hint = |of: &ProjectAgentProfiles, names: &[&str]| {
            of.hint(&named(names), &WorkflowDefaults::default(), &lists)
        };
        let payments = project(Some("payments-api"));
        assert_eq!(
            hint(&payments, &["builder"]).unwrap(),
            "In payments-api it runs Opus 5.6. Another project can use other models without \
             touching this workflow."
        );
        let starts = |names: &[&str]| {
            let said = hint(&payments, names).unwrap();
            said.split(". Another").next().unwrap().to_owned()
        };
        assert_eq!(
            starts(&["builder", "triage"]),
            "In payments-api they run Opus 5.6 and Haiku 5.5"
        );
        assert_eq!(
            starts(&["builder", "twin", "triage", "own"]),
            "In payments-api they run Opus 5.6, Haiku 5.5 and Codex default"
        );
        assert_eq!(
            starts(&["builder", "twin"]),
            "In payments-api they run Opus 5.6"
        );
        assert_eq!(hint(&payments, &["reviewer"]), None);
        let unnamed = hint(&project(None), &["builder"]).unwrap();
        assert!(
            unnamed.starts_with("In this project it runs Opus 5.6"),
            "{unnamed}"
        );
    }
}
