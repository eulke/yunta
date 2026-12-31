//! A workflow names roles. A destination assigns them to configured agent profiles by name, and
//! each workflow can supply a default for a role the destination leaves unassigned.
//!
//! An inherited assignment keeps the meaning it has where it is written. A nearer file can
//! replace the assignment, but cannot redirect it by defining its target or a fallback again.
//! Checking just the merged map would also let that file supply a missing target.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{
    resolve_settings, scope_rank, validate_agent_profile_effort, AgentProfile,
    CliGatewayResolution, Config, ConfigLayer, ConfigScope, HostConfig, KnownCli, RunConfig,
};
use crate::id::{AgentName, NodePath, ProviderId};
use crate::model::fixed_without_a_list;
use crate::workflow::{Node, Seat, WorkflowDefaults};
use crate::yaml::{reject_unknown_keys, SourceSpan, YamlError, YamlNode};

/// Why a step runs on an agent profile other than the one its name alone suggests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoleBinding {
    pub role: AgentName,
    pub source: RoleSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoleSource {
    Workflow,
    #[serde(untagged)]
    Assignment(ConfigScope),
}

/// The non-secret identity of a provider. A profile that disappears must not turn into an
/// implicit built-in with another login when work continues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct ProviderRoute {
    id: ProviderId,
    cli: Option<KnownCli>,
    profile: bool,
    scope: Option<ConfigScope>,
    gateway: bool,
    custom_command: bool,
}

impl ProviderRoute {
    fn read(host: &HostConfig, provider: &ProviderId) -> Result<Self, String> {
        let profile = host
            .resolve_provider_config(provider)
            .map_err(|e| e.to_string())?
            .map(|(_, cfg)| cfg);
        Ok(Self {
            id: host.launches_as(provider),
            cli: host.cli_of(provider),
            profile: profile.is_some(),
            scope: profile.and_then(|cfg| cfg.source_scope),
            gateway: profile.is_some_and(|cfg| cfg.gateway.is_some()),
            custom_command: profile.is_some_and(|cfg| !cfg.launch_command().is_empty()),
        })
    }
}

/// Bindings private to one run. A workflow default has its own agent profile key so that a
/// same-name configured agent profile remains available for explicit requests and fallbacks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FrozenRoles {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    workflow: BTreeMap<AgentName, AgentName>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    providers: BTreeMap<ProviderId, ProviderRoute>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub calls: BTreeMap<String, String>,
}

impl FrozenRoles {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.workflow.is_empty() && self.providers.is_empty() && self.calls.is_empty()
    }

    #[must_use]
    pub fn workflow_role(&self, agent_profile: &AgentName) -> Option<&AgentName> {
        self.workflow
            .iter()
            .find_map(|(role, key)| (key == agent_profile).then_some(role))
    }

    /// Check the live destination without persisting any provider settings.
    pub fn check_host(&self, host: &HostConfig) -> Result<(), String> {
        for (id, frozen) in &self.providers {
            if ProviderRoute::read(host, id).as_ref() != Ok(frozen) {
                return Err(format!("provider `{id}` no longer has the binding the role started with. Restore that binding or start a new run"));
            }
        }
        Ok(())
    }
}

impl RunConfig {
    /// The agent profile named to a person. A workflow's internal name belongs only in the log.
    #[must_use]
    pub fn agent_profile_label<'a>(&'a self, name: &'a AgentName) -> &'a AgentName {
        self.role_plan.workflow_role(name).unwrap_or(name)
    }

    /// Whether a literal choice can name this agent profile.
    #[must_use]
    pub fn configured_agent_profile(&self, name: &AgentName) -> bool {
        self.agent_profiles.contains_key(name) && self.role_plan.workflow_role(name).is_none()
    }

    /// A rebind updates a configured agent profile's definition. It cannot authorize a new
    /// assignment or turn a literal fallback into a workflow's private default.
    pub fn check_role_rebind(
        &self,
        now: &Self,
        change: &BTreeMap<AgentName, AgentProfile>,
    ) -> Result<(), String> {
        let mut fallbacks = change
            .values()
            .flat_map(AgentProfile::fallback_agent_profiles);
        if fallbacks.any(|name| self.role_plan.workflow_role(name).is_some()) {
            return Err("A fallback now names a workflow default. Choose a different configured agent profile or start a new run.".into());
        }
        for (role, assigned) in &self.assignments {
            if assigned.problem.is_some() || now.assignments.get(role) == Some(assigned) {
                continue;
            }
            let affected = self.agent_profiles_from([&assigned.agent_profile]);
            if affected
                .iter()
                .any(|(agent_profile, _)| change.contains_key(*agent_profile))
            {
                return Err(format!("The assignment of `{role}` to `{}` changed. Restore that assignment or start a new run.", assigned.agent_profile));
            }
        }
        Ok(())
    }

    /// Bind the workflow name only after the workflow has given each reviewer its evidence key.
    #[must_use]
    pub fn declared_seats(&self, node: &Node, defaults: &WorkflowDefaults) -> Vec<Seat> {
        let mut seats = node.seats(defaults);
        if !node.agent_profile_overridden(defaults) {
            for seat in &mut seats {
                self.bind_seat(seat);
            }
        }
        seats
    }

    fn bind_seat(&self, seat: &mut Seat) {
        let role = &seat.agent_profile;
        let (target, source) = if let Some(assigned) = self.assignments.get(role) {
            (
                &assigned.agent_profile,
                RoleSource::Assignment(assigned.source),
            )
        } else if let Some(name) = self.role_plan.workflow.get(role) {
            (name, RoleSource::Workflow)
        } else {
            return;
        };
        seat.binding = Some(RoleBinding {
            role: role.clone(),
            source,
        });
        seat.agent_profile = target.clone();
    }
}

/// A role as seen by a workflow editor, before the run allocates any private agent profile keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleChoice {
    pub role: AgentName,
    pub agent_profile: AgentName,
    pub source: ChoiceSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceSource {
    AgentProfile,
    #[serde(untagged)]
    Bound(RoleSource),
}

impl RoleChoice {
    pub(crate) fn selected(self) -> Result<Option<AgentName>, String> {
        if let Some(problem) = self.problem {
            return Err(problem);
        }
        Ok(
            (self.source != ChoiceSource::Bound(RoleSource::Workflow))
                .then_some(self.agent_profile),
        )
    }

    #[must_use]
    pub fn of(
        role: &AgentName,
        defaults: &WorkflowDefaults,
        run: &RunConfig,
        host: Option<&HostConfig>,
    ) -> Self {
        let (agent_profile, source, problem) = if let Some(assignment) = run.assignments.get(role) {
            let agent_profile = &assignment.agent_profile;
            let problem = assignment.problem.clone().or_else(|| {
                (!run.configured_agent_profile(agent_profile)).then(|| {
                    format!("assignment `{role}` names missing agent profile `{agent_profile}`")
                })
            });
            (
                agent_profile,
                ChoiceSource::Bound(RoleSource::Assignment(assignment.source)),
                problem,
            )
        } else if let Some(recipe) = defaults.roles.get(role) {
            let problem = host
                .and_then(|host| recipe.provider(host).err())
                .map(|why| format!("workflow role `{role}`: {why}"));
            (role, ChoiceSource::Bound(RoleSource::Workflow), problem)
        } else {
            (role, ChoiceSource::AgentProfile, None)
        };
        Self {
            role: role.clone(),
            agent_profile: agent_profile.clone(),
            source,
            problem,
        }
    }
}

/// A single choice for every logical role in the reachable call graph. Seeing a bare use and
/// seeing a workflow default are different choices even if a same-name agent profile exists.
#[derive(Default)]
pub struct RoleChoices {
    seen: BTreeMap<AgentName, (Option<PortableAgentProfile>, NodePath)>,
}

impl RoleChoices {
    /// Returns a configured agent profile name, or `None` when the workflow supplies the definition.
    /// The caller still checks ordinary missing names because a model pick can supply one.
    pub fn observe(
        &mut self,
        role: &AgentName,
        defaults: &WorkflowDefaults,
        at: &NodePath,
        run: &RunConfig,
        host: Option<&HostConfig>,
    ) -> Result<Option<AgentName>, String> {
        let selected = RoleChoice::of(role, defaults, run, host).selected()?;
        let own = defaults.roles.get(role).filter(|_| selected.is_none());
        if let Some((earlier, path)) = self.seen.get(role) {
            if own != earlier.as_ref() {
                return Err(format!("role `{role}` has incompatible defaults at `{path}` and `{at}`. Assign `{role}` to one configured agent profile or give both workflows the same default"));
            }
        } else {
            self.seen.insert(role.clone(), (own.cloned(), at.clone()));
        }
        Ok(selected)
    }

    /// Materialize only defaults that win, in the copy a run keeps. A literal choice of agent profile
    /// and every name in a fallback list continue to read the original catalog.
    pub fn prepare(self, config: &mut Config) -> Result<(), String> {
        let run = &mut config.run;
        let mut reserved: BTreeSet<_> = run
            .agent_profiles
            .keys()
            .chain(self.seen.keys())
            .cloned()
            .collect();
        reserved.extend(
            run.agent_profiles
                .values()
                .flat_map(AgentProfile::fallback_agent_profiles)
                .cloned(),
        );
        let mut keys = (1..)
            .filter_map(|n| AgentName::parse(format!("workflow-role-{n}")).ok())
            .filter(|key| !reserved.contains(key));
        for (role, (recipe, _)) in self.seen {
            let target = if let Some(recipe) = recipe {
                let definition = recipe.definition(&config.host)?;
                let key = keys
                    .next()
                    .ok_or_else(|| format!("cannot allocate an agent profile for role `{role}`"))?;
                run.agent_profiles.insert(key.clone(), definition);
                run.role_plan.workflow.insert(role, key.clone());
                key
            } else if let Some(assigned) = run.assignments.get(&role) {
                assigned.agent_profile.clone()
            } else {
                continue;
            };
            let mut providers = BTreeMap::new();
            for (_, agent_profile) in run.agent_profiles_from([&target]) {
                let line = std::iter::once(&agent_profile.provider)
                    .chain(agent_profile.fallback_models().map(|model| &model.provider));
                for id in line {
                    providers.insert(id.clone(), ProviderRoute::read(&config.host, id)?);
                }
            }
            run.role_plan.providers.extend(providers);
        }
        Ok(())
    }
}

/// An explicit choice of a configured agent profile. A broken choice stays visible and stops a step
/// that asks for it, even when that step has a working default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoleAssignment {
    pub agent_profile: AgentName,
    pub source: ConfigScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// The built-in CLI and one model a workflow author tests. No provider profile, executable,
/// secret, fallback or permission comes from the workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableAgentProfile {
    pub cli: KnownCli,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl PortableAgentProfile {
    pub(crate) fn parse(node: &YamlNode) -> Result<Self, YamlError> {
        let fields = node.as_mapping("workflow role")?;
        reject_unknown_keys(fields, &["cli", "model", "effort"], "workflow role")?;
        let required = |key: &str| {
            fields.get(key).map(|(_, field)| field).ok_or_else(|| {
                YamlError::at(
                    "missing-key",
                    node.span,
                    format!("workflow role requires `{key}`"),
                    None,
                )
            })
        };
        let cli = required("cli")?;
        let cli = KnownCli::from_id(cli.as_str("role.cli")?).ok_or_else(|| {
            YamlError::at(
                "invalid-cli",
                cli.span,
                "a workflow role requires a built-in CLI id",
                None,
            )
        })?;
        let model = required("model")?;
        let effort = fields.get("effort").map(|(_, field)| field);
        let agent_profile = Self {
            cli,
            model: model.as_str("role.model")?.to_owned(),
            effort: effort
                .map(|field| field.as_str("role.effort").map(str::to_owned))
                .transpose()?,
        };
        agent_profile.normalized(model.span, effort.map_or(node.span, |field| field.span))
    }

    pub(crate) fn normalized(
        mut self,
        model: SourceSpan,
        effort: SourceSpan,
    ) -> Result<Self, YamlError> {
        self.model = self.model.trim().to_owned();
        if !fixed_without_a_list(self.cli, &self.model) {
            return Err(YamlError::at(
                "invalid-model",
                model,
                "a workflow role requires a fixed model id",
                Some("use the full model id for this CLI, including its version".to_owned()),
            ));
        }
        if let Some(level) = &self.effort {
            let valid = validate_agent_profile_effort(self.cli.profile().id, None, level).map_err(
                |(message, fix)| YamlError::at("invalid-effort", effort, message, Some(fix)),
            )?;
            self.effort = Some(valid);
        }
        Ok(self)
    }

    /// A trusted login can configure the same CLI. Only its unique gateway can change its route.
    fn provider(&self, host: &HostConfig) -> Result<ProviderId, String> {
        let id = self.cli.profile().id;
        let provider = ProviderId::parse(id).map_err(|e| e.to_string())?;
        if let Some((name, profile)) = host
            .resolve_provider_config(&provider)
            .map_err(|e| e.to_string())?
        {
            let allowed = match host.cli_gateway_bindings.get(&self.cli) {
                Some(CliGatewayResolution::Unique { provider, .. }) => provider == name,
                Some(CliGatewayResolution::Ambiguous { .. }) => false,
                None => {
                    name == &provider
                        && scope_rank(profile.source_scope) > 0
                        && profile.launch_command().is_empty()
                        && profile.gateway.is_none()
                }
            };
            if !allowed || profile.cli != Some(self.cli) {
                return Err(format!(
                    "provider profile `{name}` hides the built-in CLI `{id}`"
                ));
            }
        }
        Ok(provider)
    }

    /// Resolve a portable default through the same trusted provider route in editors and runs.
    pub fn definition(&self, host: &HostConfig) -> Result<AgentProfile, String> {
        Ok(AgentProfile {
            model: Some(self.model.clone()),
            effort: self.effort.clone(),
            ..AgentProfile::new(self.provider(host)?)
        })
    }
}

pub(crate) fn assignments(
    layers: &[ConfigLayer],
    effective: &Config,
) -> BTreeMap<AgentName, RoleAssignment> {
    let mut found = BTreeMap::new();
    for (at, layer) in layers.iter().enumerate().rev() {
        if layer.config.run.assignments.is_empty() {
            continue;
        }
        let above = layers.get(..=at).unwrap_or(layers);
        let below = layers.get(at + 1..).unwrap_or_default();
        let catalog = (!below.is_empty()).then(|| resolve_settings(above));
        for (role, assignment) in &layer.config.run.assignments {
            found.entry(role.clone()).or_insert_with(|| {
                let mut assignment = assignment.clone();
                let checked =
                    assignment.check(catalog.as_ref().unwrap_or(effective), below, effective);
                assignment.problem = checked.err().map(|problem| {
                    format!(
                        "The {} assignment `{role}` → `{}` cannot run: {problem}",
                        assignment.source.adjective(),
                        assignment.agent_profile
                    )
                });
                assignment
            });
        }
    }
    found
}

impl RoleAssignment {
    fn check(
        &self,
        catalog: &Config,
        below: &[ConfigLayer],
        effective: &Config,
    ) -> Result<(), String> {
        if !catalog.run.agent_profiles.contains_key(&self.agent_profile) {
            return Err(format!(
                "agent profile `{}` is not defined at that scope or above",
                self.agent_profile
            ));
        }
        for (name, agent_profile) in catalog.run.agent_profiles_from([&self.agent_profile]) {
            if let Some(scope) = below.iter().rev().find_map(|layer| {
                layer
                    .scope
                    .filter(|_| layer.config.run.agent_profiles.contains_key(name))
            }) {
                return Err(format!("the {} layer defines agent profile `{name}` again. Set an explicit assignment there or rename that agent profile", scope.adjective()));
            }
            if let Some(missing) = agent_profile
                .fallback_agent_profiles()
                .find(|next| !catalog.run.agent_profiles.contains_key(*next))
            {
                return Err(format!(
                    "agent profile `{name}` names unknown fallback `{missing}`"
                ));
            }
            let providers = std::iter::once(&agent_profile.provider)
                .chain(agent_profile.fallback_models().map(|model| &model.provider));
            for provider in providers {
                let before = catalog
                    .host
                    .resolve_provider_config(provider)
                    .map_err(|e| e.to_string())?;
                let after = effective
                    .host
                    .resolve_provider_config(provider)
                    .map_err(|e| e.to_string())?;
                if before != after {
                    let scope = after.and_then(|(_, cfg)| cfg.source_scope);
                    let source = scope.map_or("nearer", ConfigScope::adjective);
                    return Err(format!("the {source} layer changes provider `{provider}` of agent profile `{name}`. Set an explicit assignment there or rename that profile"));
                }
            }
            if effective.run.agent_profiles.get(name) != Some(agent_profile) {
                return Err(format!(
                    "a nearer layer changes the fallback or model of agent profile `{name}`"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
