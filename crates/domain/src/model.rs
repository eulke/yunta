//! Models: what a provider offers, what an agent profile's configuration says, and what a run fixes.
//!
//! Three levels, one type each. A workflow names a role and can give it a fixed default. The
//! configuration gives an agent profile a [`ModelRule`]: whatever its provider runs by default, the
//! newest version of a family, or one version. A run turns every rule into an [`ExactModel`] when
//! it starts and keeps it until it ends, so a version that comes out meanwhile changes nothing of
//! it. A person can also pick exact models for one run ([`ModelPick`]), when it starts or while
//! it lives. [`RunModels::line`] is the one reading of both: every check, plan and launch asks it
//! what a session runs with, and what takes over.
//!
//! What a provider runs by default depends on the settings a session reads, and a person's own
//! can name another model. So a version stands for it only in the sessions that read what the
//! run's do by default, under which its CLI said it ([`RunModels::fixed`]).
//!
//! A CLI lists its models one by one ([`ListedModel`]) and says nothing about families. An ID
//! says it: `claude-opus-5-6` is version 5.6 of `opus`. [`models`] reads the IDs, groups the
//! versions and marks the newest of each family, for every CLI alike. The rejected alternative, a
//! table of models in Yunta, is out of date the day a provider publishes one.
//!
//! An organization can allow some versions and not others, and a company takes its time to try a
//! new one. So the policy narrows what a provider offers before any rule is read against it
//! ([`ProviderModels::allowing`]): "the latest Opus" is the newest one people may run, and a
//! version that comes out stops nobody.
//!
//! A person writes a pick as one text wherever they type a command, `fix=claude/opus:high`, and
//! [`ModelPick::from_str`] is its one reader.
//!
//! What takes over from an agent profile is another agent profile or one model ([`Fallback`]). A model in a list
//! is read as the agent profile it would be in its holder's place ([`FallbackModel::in_place_of`]), so
//! whatever judges an agent profile judges it too, and nothing else has to know the two apart. The
//! rejected alternative, an agent profile defined for each model someone wants to fall back to, asks
//! people to name what they never use by its name.
//!
//! An ID no list has is not a mistake: a provider can take more than it lists. It stays as it was
//! written, and the CLI answers for it.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use yunta_provider_catalog::KnownCli;

use crate::config::{AgentProfile, Config, HostConfig, LoadsPolicy, RunConfig};
use crate::id::{AgentName, IdError, NodePath, ProviderId};
use crate::workflow::Seat;

/// The effort that chooses a level for each task, which is no level of any model.
pub const ADAPTIVE: &str = "adaptive";

/// What a pick says for the level the model uses when none is asked for.
pub const OWN_EFFORT: &str = "default";

/// What a `model:` says to leave the model to its provider.
const PROVIDER_DEFAULT: &str = "auto";

/// The levels [`ADAPTIVE`] chooses among: a model that lacks one cannot follow it.
const ADAPTIVE_LEVELS: [&str; 3] = ["low", "medium", "high"];

/// The digits of a date in an ID, as `20251001`. No version has as many.
const DATE_DIGITS: usize = 8;

/// One model a provider offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Model {
    /// What its CLI takes: `claude-opus-5-6`.
    pub id: String,
    /// What people call it: `Opus 5.6`.
    pub name: String,
    /// What it is for, in its provider's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    pub family: ModelFamily,
    /// The version its name shows: `5.6`. Absent when the name shows none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Whether it is the newest of its family that the organization allows.
    pub latest: bool,
    /// The effort levels it takes, weakest first. Empty when it takes none, and absent when
    /// nobody says, as with a model only a session reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efforts: Option<Vec<String>>,
    /// The level it uses when none is asked for. Absent when its CLI does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

/// Models that replace one another as versions come out. Not a tier or a size: `Opus 5.6` and
/// `Opus 5.5` are one family, `Opus` and `Sonnet` are two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelFamily {
    /// What an agent profile's `model:` says to follow it: `opus`, `gpt-astra`.
    pub id: String,
    /// `Opus`, `GPT Astra`.
    pub name: String,
}

/// A model as a CLI lists it, before [`models`] sorts it into its family.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    /// The CLI's name for it. Absent when it only gives the ID.
    pub name: Option<String>,
    pub about: Option<String>,
    /// As [`Model::efforts`].
    pub efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
    /// Whether the CLI's own name for the newest of a family leads to it, as `opus` does.
    pub newest: bool,
}

/// The models one provider offers, as its CLI last listed them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModels {
    /// The CLI that runs them. Absent for an agent Yunta knows nothing about.
    pub cli: Option<KnownCli>,
    /// The ID a session runs when none is asked for. Absent when the CLI does not say.
    pub default_model: Option<String>,
    pub models: Vec<Model>,
}

/// What a text that names no model was meant to ask for: `opus:hgih` is Opus at a level that
/// was written wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeantAsLevel<'a> {
    pub model: &'a Model,
    /// How the text names the model: `opus`.
    pub model_as_written: &'a str,
    /// The level it asks for, in lowercase. It can be one the model has.
    pub level: String,
}

/// What the configuration of an agent profile says about its model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelRule {
    /// The provider decides: there is no `model:`, or it is `auto`.
    ProviderDefault,
    /// The newest version of a family that the organization allows, whatever comes out.
    Latest { family: ModelFamily },
    /// One model until someone changes it.
    Fixed { id: String, name: String },
}

/// One version of one model at one effort: what a run fixes for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExactModel {
    pub provider: ProviderId,
    /// The CLI that runs it, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    pub id: String,
    /// What people call it: `Opus 5.6`.
    pub name: String,
    /// Absent when nobody asked for a level or the model takes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// A model a person asks for in one run, as a request writes it. The most specific pick of a
/// request wins: one reviewer of a step, a step and its role, a step, a role, every step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelPick {
    /// The step it is for, by its path: `fix`, or `fix/implement` inside a called workflow.
    /// Absent for every step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<NodePath>,
    /// The role whose sessions it is for, as the workflow names it, or one reviewer of `step`
    /// by its role. Absent for every one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<AgentName>,
    /// The provider that runs it, by its ID. It can be left out when only one provider lists the
    /// model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    /// The ID its provider lists, as `claude-opus-5-6`, a family, as `opus`, for its newest
    /// version, or `auto` for what the provider runs by default. The run keeps the version it is
    /// at that moment.
    pub model: String,
    /// One of the levels the model lists, or `default` for the model's own. Absent for the level
    /// the agent profile asks for when the model has it, else the model's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// A [`ModelPick`] as a run keeps it: which agent profile it replaces, and the version it stood for when
/// the person made it. One pick of every step is one of these for each agent profile of the workflow,
/// because each agent profile asks for its own effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PickedModel {
    /// Absent for every step that asks for the agent profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<NodePath>,
    /// The agent profile the workflow asks for.
    pub agent_profile: AgentName,
    /// One of the reviewers a step takes from the same agent profile. Absent for every one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<AgentName>,
    pub model: ExactModel,
}

/// What takes over from an agent profile that cannot run, as the agent profile's `fallback:` writes it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub enum Fallback {
    /// Another agent profile, with the model it stands for and its own list.
    AgentProfile(AgentName),
    /// One model in the agent profile's own place: `codex/gpt-6.3-astra:high`.
    Model(FallbackModel),
}

/// One model that takes over from the agent profile whose list has it. Not a [`ModelPick`], which a
/// person makes for one run: this is of the configuration, and always names its provider.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct FallbackModel {
    pub provider: ProviderId,
    /// As the `model:` of a role: an ID, a family for its newest version, or `auto`.
    pub model: String,
    /// [`OWN_EFFORT`] for the model's own. Absent for the level of the agent profile it takes over
    /// from, when the model has it.
    pub effort: Option<String>,
}

/// The versions the definition of one agent profile stands for: a run fixes them together, and another
/// definition replaces them together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentProfileVersions {
    /// Its own. Absent when no list resolved its rule, which launches as it is written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<ExactModel>,
    /// Those of the models in its list, by how the list writes each one, at the level it runs in
    /// this agent profile's place. One no list resolved is absent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fallback: BTreeMap<FallbackModel, ExactModel>,
}

/// The models of one run: the versions it fixed for each agent profile, and what people picked instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunModels {
    /// By agent profile, for a session that loads what the run's do by default. One of which no list
    /// resolved anything is absent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_profiles: BTreeMap<AgentName, AgentProfileVersions>,
    /// Oldest first. The last one that names a session is the one it runs with.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picks: Vec<PickedModel>,
}

/// One model a session can launch with. A session starts with the first of its candidates and
/// moves to the next when one cannot run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The agent profile that names it: the one the step asks for, or one that takes over from it. A
    /// model in a list goes by the agent profile whose list it is.
    pub agent_profile: AgentName,
    pub provider: ProviderId,
    /// What the CLI is asked for. Absent when the provider decides.
    pub model: Option<String>,
    /// What people call it, when the run fixed the version.
    pub name: Option<String>,
    pub effort: Option<String>,
    pub origin: Origin,
}

/// What puts a [`Candidate`] in the line of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A person picked it for this run, in place of what its agent profile stands for.
    Pick,
    /// Its agent profile stands for it.
    AgentProfile,
    /// The list of its agent profile has it.
    Fallback(FallbackModel),
}

impl Candidate {
    fn of(agent_profile: &AgentName, exact: &ExactModel, origin: Origin) -> Self {
        Self {
            agent_profile: agent_profile.clone(),
            provider: exact.provider.clone(),
            model: Some(exact.id.clone()),
            name: Some(exact.name.clone()),
            effort: exact.effort.clone(),
            origin,
        }
    }

    /// `definition` as it is written, which no list resolved.
    fn written(agent_profile: &AgentName, definition: AgentProfile, origin: Origin) -> Self {
        Self {
            agent_profile: agent_profile.clone(),
            provider: definition.provider,
            model: definition.model.filter(|text| !says_default(text)),
            name: None,
            effort: definition.effort,
            origin,
        }
    }

    /// Whether a session launched with either asks the same of the same provider of `host`,
    /// which a configuration can call by more than one name.
    fn launches_like(&self, other: &Self, host: &HostConfig) -> bool {
        (&self.model, &self.effort) == (&other.model, &other.effort)
            && host.launches_as(&self.provider) == host.launches_as(&other.provider)
    }

    /// What `config` defines this candidate with, for what judges a definition. `None` for one a
    /// person picked, and for an agent profile `config` does not define.
    #[must_use]
    pub fn definition(&self, config: &Config) -> Option<AgentProfile> {
        let agent_profile = config.run.agent_profiles.get(&self.agent_profile)?;
        match &self.origin {
            Origin::Pick => None,
            Origin::AgentProfile => Some(agent_profile.clone()),
            Origin::Fallback(model) => Some(model.in_place_of(agent_profile, &config.host)),
        }
    }
}

impl fmt::Display for ExactModel {
    /// `Opus 5.6 · High`, or the name alone without an effort.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&at_effort(&self.name, self.effort.as_deref()))
    }
}

/// Why a text a person wrote is no [`ModelPick`], with the form it takes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "`{text}` is not a model to pick: {why}. Write [<where>=][<provider>/]<model>[:<effort>], \
     as opus:high or review@reviewer=codex/gpt-6.3-astra, where <where> is a step (fix/implement), \
     a role (@builder) or a role in a step (review@reviewer)."
)]
pub struct NotAPick {
    text: String,
    why: String,
}

impl FromStr for ModelPick {
    type Err = NotAPick;

    /// Reads `[<where>=][<provider>/]<model>[:<effort>]`. An ID can have a `:` of its own, so
    /// what follows the last one is an effort only when it is a level some CLI knows,
    /// [`ADAPTIVE`] or [`OWN_EFFORT`]. The provider's list says whether the rest is a level
    /// written wrong.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let wrong = |why: String| NotAPick {
            text: text.to_owned(),
            why,
        };
        let (place, wants) = match text.trim().split_once('=') {
            Some((place, wants)) => (Some(place), wants),
            None => (None, text.trim()),
        };
        let (step, role) = match place.map(|place| (place, place.split_once('@'))) {
            None => (None, None),
            Some((step, None)) => (Some(step), None),
            Some((_, Some(("", role)))) => (None, Some(role)),
            Some((_, Some((step, role)))) => (Some(step), Some(role)),
        };
        let (provider, model) = match wants.split_once('/') {
            Some((provider, model)) => (Some(provider), model),
            None => (None, wants),
        };
        let (model, effort) = match model.rsplit_once(':') {
            Some((model, level)) if is_a_level(level) => (model, Some(level.to_lowercase())),
            _ => (model, None),
        };
        if model.is_empty() || model.ends_with(':') {
            return Err(wrong("it names no model".to_owned()));
        }
        let step = step.map(|step| {
            NodePath::parse(step).map_err(|why| wrong(format!("its step is not a path, {why}")))
        });
        let role = role.map(|role| {
            AgentName::parse(role).map_err(|why| wrong(format!("its role name is invalid, {why}")))
        });
        let provider = provider.map(|provider| {
            ProviderId::parse(provider)
                .map_err(|why| wrong(format!("its provider is no name, {why}")))
        });
        Ok(Self {
            step: step.transpose()?,
            role: role.transpose()?,
            provider: provider.transpose()?,
            model: model.to_owned(),
            effort,
        })
    }
}

impl fmt::Display for ModelPick {
    /// The form [`FromStr`] reads: `fix/implement=codex/gpt-6.3-astra:high`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(step) = &self.step {
            write!(f, "{step}")?;
        }
        if let Some(role) = &self.role {
            write!(f, "@{role}")?;
        }
        if self.step.is_some() || self.role.is_some() {
            f.write_str("=")?;
        }
        if let Some(provider) = &self.provider {
            write!(f, "{provider}/")?;
        }
        f.write_str(&self.model)?;
        match &self.effort {
            Some(effort) => write!(f, ":{effort}"),
            None => Ok(()),
        }
    }
}

/// Why a text is no [`Fallback`], with the two forms one takes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "`{text}` cannot take over from a role: {why}. Write the name of an agent profile, as reviewer, or \
     <provider>/<model>[:<effort>], as codex/gpt-6.3-astra:high."
)]
pub struct NotAFallback {
    text: String,
    why: String,
}

impl NotAFallback {
    fn new(text: &str, why: impl Into<String>) -> Self {
        Self {
            text: text.to_owned(),
            why: why.into(),
        }
    }
}

impl FromStr for Fallback {
    type Err = NotAFallback;

    /// The name of an agent profile holds no `/`, so a text with one is a model.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if text.contains('/') {
            return text.parse().map(Self::Model);
        }
        let named = AgentName::parse(text).map_err(|why| match why {
            IdError::Invalid { reason, .. } => format!("an agent profile's name {reason}"),
            IdError::TooLarge { .. } => why.to_string(),
        });
        named
            .map(Self::AgentProfile)
            .map_err(|why| NotAFallback::new(text, why))
    }
}

impl FromStr for FallbackModel {
    type Err = NotAFallback;

    /// Reads a [`ModelPick`] that names its provider and no place.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let pick = ModelPick::from_str(text).map_err(|not| NotAFallback::new(text, not.why))?;
        if pick.step.is_some() || pick.role.is_some() {
            return Err(NotAFallback::new(text, "it says where it goes"));
        }
        let Some(provider) = pick.provider else {
            return Err(NotAFallback::new(text, "it names no provider"));
        };
        Ok(Self {
            provider,
            model: pick.model,
            effort: pick.effort,
        })
    }
}

impl fmt::Display for Fallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AgentProfile(name) => name.fmt(f),
            Self::Model(model) => model.fmt(f),
        }
    }
}

impl fmt::Display for FallbackModel {
    /// The form [`FromStr`] reads: `codex/gpt-6.3-astra:high`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)?;
        match &self.effort {
            Some(effort) => write!(f, ":{effort}"),
            None => Ok(()),
        }
    }
}

impl TryFrom<String> for Fallback {
    type Error = NotAFallback;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl TryFrom<String> for FallbackModel {
    type Error = NotAFallback;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<Fallback> for String {
    fn from(fallback: Fallback) -> Self {
        fallback.to_string()
    }
}

impl From<FallbackModel> for String {
    fn from(model: FallbackModel) -> Self {
        model.to_string()
    }
}

impl FallbackModel {
    /// What `provider` runs when nobody says which model, at its own level.
    #[must_use]
    pub fn default_of(provider: ProviderId) -> Self {
        Self {
            provider,
            model: PROVIDER_DEFAULT.to_owned(),
            effort: Some(OWN_EFFORT.to_owned()),
        }
    }

    /// The level it names. `None` when it runs at the model's own or at the one of its holder.
    #[must_use]
    pub fn level(&self) -> Option<&str> {
        self.effort.as_deref().filter(|level| *level != OWN_EFFORT)
    }

    /// The agent profile this model is while it takes over from `holder`, whose list has it: at its own
    /// level or else at the holder's, when the CLI `host` runs it on has that one, and with no
    /// list.
    #[must_use]
    pub fn in_place_of(&self, holder: &AgentProfile, host: &HostConfig) -> AgentProfile {
        let is_known = |level: &String| host.knows_effort(&self.provider, level);
        AgentProfile {
            provider: self.provider.clone(),
            model: Some(self.model.clone()).filter(|text| !says_default(text)),
            effort: match self.effort {
                None => holder.effort.clone().filter(is_known),
                Some(_) => self.level().map(str::to_owned),
            },
            fallback: Vec::new(),
            icon: holder.icon,
            personality: holder.personality.clone(),
        }
    }
}

impl AgentProfile {
    pub fn fallback_models(&self) -> impl Iterator<Item = &FallbackModel> {
        self.fallback.iter().filter_map(|each| match each {
            Fallback::AgentProfile(_) => None,
            Fallback::Model(model) => Some(model),
        })
    }

    pub fn fallback_agent_profiles(&self) -> impl Iterator<Item = &AgentName> {
        self.fallback.iter().filter_map(|each| match each {
            Fallback::AgentProfile(name) => Some(name),
            Fallback::Model(_) => None,
        })
    }
}

impl AgentProfileVersions {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.own.is_none() && self.fallback.is_empty()
    }
}

/// Whether `text` is what a pick can say after its model.
fn is_a_level(text: &str) -> bool {
    let of_a_cli = KnownCli::ALL.iter().flat_map(|cli| cli.profile().efforts);
    let mut levels = of_a_cli.copied().chain([ADAPTIVE, OWN_EFFORT]);
    levels.any(|level| level.eq_ignore_ascii_case(text))
}

impl Model {
    /// The effort a session of this model runs at when `wanted` is asked for: `wanted` unless the
    /// model lacks it, else the model's own level, which is `None` when its CLI does not say it.
    #[must_use]
    pub fn effort_for<'a>(&'a self, wanted: Option<&'a str>) -> Option<&'a str> {
        wanted
            .filter(|level| self.takes(level) != Some(false))
            .or(self.default_effort.as_deref())
    }

    /// Whether it takes `level`, a level of its own or [`ADAPTIVE`]. `None` when nobody says
    /// which levels it has.
    #[must_use]
    pub fn takes(&self, level: &str) -> Option<bool> {
        let efforts = self.efforts.as_deref()?;
        Some(efforts.iter().any(|each| each == level) || (level == ADAPTIVE && adapts(efforts)))
    }
}

impl ModelRule {
    /// What `text`, an agent profile's `model:`, says for a provider that offers `offered`. A provider
    /// that lists nothing is read by the text alone: a family has no version in it.
    #[must_use]
    pub fn read(text: Option<&str>, offered: &ProviderModels) -> Self {
        let Some(text) = text.map(str::trim).filter(|text| !says_default(text)) else {
            return Self::ProviderDefault;
        };
        if let Some(listed) = offered.model(text) {
            return Self::Fixed {
                id: listed.id.clone(),
                name: listed.name.clone(),
            };
        }
        let of_family = |model: &&Model| model.family.id == text;
        if let Some(listed) = offered.models.iter().find(of_family) {
            return Self::Latest {
                family: listed.family.clone(),
            };
        }
        let id = ModelId::read(offered.cli, text);
        if offered.cli.is_some() && id.names_a_family(text) {
            return Self::Latest {
                family: id.family(None),
            };
        }
        Self::Fixed {
            id: text.to_owned(),
            name: id.name(),
        }
    }

    /// `Claude Code default`, `Latest Opus` or `Opus 5.5`, where `provider` is what people call
    /// the provider.
    #[must_use]
    pub fn label(&self, provider: &str) -> String {
        match self {
            Self::ProviderDefault => format!("{provider} default"),
            Self::Latest { family } => format!("Latest {}", family.name),
            Self::Fixed { name, .. } => name.clone(),
        }
    }
}

impl ProviderModels {
    #[must_use]
    pub fn model(&self, id: &str) -> Option<&Model> {
        self.models.iter().find(|model| model.id == id)
    }

    /// The model that `id` is, by any of the IDs a model goes by.
    #[must_use]
    pub fn known_as(&self, id: &str) -> Option<&Model> {
        let is_it = |model: &&Model| same_model(self.cli, &model.id, id) == Some(true);
        self.model(id).or_else(|| self.models.iter().find(is_it))
    }

    /// The model `rule` stands for today. `None` when the provider does not list it.
    #[must_use]
    pub fn today(&self, rule: &ModelRule) -> Option<&Model> {
        match rule {
            ModelRule::ProviderDefault => self.model(self.default_model.as_deref()?),
            ModelRule::Latest { family } => self.newest_of(&family.id),
            ModelRule::Fixed { id, .. } => self.model(id),
        }
    }

    /// What `text`, as an agent profile's `model:` or an entry of a list writes it, was meant to ask for
    /// when it is no model listed here and what stands before its last `:` is one: the rest would
    /// reach the CLI as part of an ID. `None` too for an agent whose levels nobody says, which
    /// may well have an ID like it.
    #[must_use]
    pub fn meant_as_level<'a>(&'a self, text: &'a str) -> Option<MeantAsLevel<'a>> {
        let listed = |text| self.today(&ModelRule::read(Some(text), self));
        if listed(text).is_some() {
            return None;
        }
        let (model_as_written, level) = text.rsplit_once(':')?;
        let model = listed(model_as_written)?;
        (model.efforts.is_some() || self.cli.is_some()).then(|| MeantAsLevel {
            model,
            model_as_written,
            level: level.trim().to_lowercase(),
        })
    }

    /// The newest version of the family of a fixed model, when that model is an older one.
    #[must_use]
    pub fn newer_than(&self, rule: &ModelRule) -> Option<&Model> {
        let ModelRule::Fixed { id, .. } = rule else {
            return None;
        };
        let fixed = self.model(id)?;
        let newest = self.newest_of(&fixed.family.id)?;
        (self.version_of(newest) > self.version_of(fixed)).then_some(newest)
    }

    /// What it offers while an organization lets run only the models `allows` says: the newest of
    /// a family is the newest allowed, and so is the default when its own is refused. A family
    /// with none allowed stays as it is, so what refuses it names a version.
    ///
    /// The refused models stay in the list, and the two that change places keep every family
    /// where its CLI has it.
    #[must_use]
    pub fn allowing(mut self, allows: impl Fn(&Model) -> bool) -> Self {
        let models = self.models.iter().enumerate();
        let refused = models.filter(|(_, model)| model.latest && !allows(model));
        let refused: Vec<usize> = refused.map(|(at, _)| at).collect();
        for at in refused {
            let family = self.models.get(at).map(|model| &model.family.id);
            let models = self.models.iter().enumerate().rev();
            let allowed = models.filter(|(_, model)| Some(&model.family.id) == family);
            let newest = allowed
                .filter(|(_, model)| allows(model))
                .max_by_key(|(_, model)| self.version_of(model));
            let Some((newest, _)) = newest else {
                continue;
            };
            self.models.swap(at, newest);
            for (place, is_latest) in [(at, true), (newest, false)] {
                if let Some(model) = self.models.get_mut(place) {
                    model.latest = is_latest;
                }
            }
        }
        let own = self.default_model.as_deref().and_then(|id| self.model(id));
        let refused = own.filter(|model| !allows(model));
        let instead = refused.and_then(|model| self.newest_of(&model.family.id));
        if let Some(newest) = instead.filter(|model| allows(model)) {
            self.default_model = Some(newest.id.clone());
        }
        self
    }

    /// The version and effort `agent_profile` runs at today. A fixed model the provider does not list
    /// is itself, at the effort the agent profile asks for. `None` when nothing says which version the
    /// rule stands for.
    #[must_use]
    pub fn exact(&self, agent_profile: &AgentProfile) -> Option<ExactModel> {
        let asked = agent_profile.effort.as_deref();
        let rule = ModelRule::read(agent_profile.model.as_deref(), self);
        let (id, name, effort) = match (self.today(&rule), rule) {
            (Some(model), _) => {
                let effort = model.effort_for(asked);
                (model.id.clone(), model.name.clone(), effort)
            }
            (None, ModelRule::Fixed { id, name }) => (id, name, asked),
            (None, _) => return None,
        };
        Some(ExactModel {
            provider: agent_profile.provider.clone(),
            cli: self.cli,
            id,
            name,
            effort: effort.map(str::to_owned),
        })
    }

    /// The newest version of `family`, by its ID.
    #[must_use]
    pub fn newest_of(&self, family: &str) -> Option<&Model> {
        let newest = |model: &&Model| model.latest && model.family.id == family;
        self.models.iter().find(newest)
    }

    fn version_of(&self, model: &Model) -> Vec<u32> {
        ModelId::read(self.cli, &model.id).version
    }
}

impl RunModels {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.agent_profiles.is_empty() && self.picks.is_empty()
    }

    /// The version the run fixed for `agent_profile` in a session that loads `loads`. A provider's
    /// default is the one thing `loads:` changes of an agent profile, so nothing is fixed for it in a
    /// session that loads anything but what the configuration `run` froze says by default.
    #[must_use]
    pub fn fixed(
        &self,
        run: &RunConfig,
        loads: LoadsPolicy,
        agent_profile: &AgentName,
    ) -> Option<&ExactModel> {
        let asks = run
            .agent_profiles
            .get(agent_profile)
            .and_then(|it| it.model.as_deref());
        let own = self.agent_profiles.get(agent_profile)?.own.as_ref();
        own.filter(|_| loads == run.default_loads || !asks.is_none_or(says_default))
    }

    /// [`Self::fixed`] for `model` of the list of `holder`.
    fn fixed_in_list(
        &self,
        run: &RunConfig,
        loads: LoadsPolicy,
        holder: &AgentName,
        model: &FallbackModel,
    ) -> Option<&ExactModel> {
        let exact = self.agent_profiles.get(holder)?.fallback.get(model);
        exact.filter(|_| loads == run.default_loads || !says_default(&model.model))
    }

    /// What a session in `seat` of `step` that loads `loads` starts with: the model a person
    /// picked, or the one its agent profile stands for. `run` is the configuration the run froze. `None`
    /// when nobody picked one for an agent profile that `run` does not define and no provider can be
    /// called like.
    #[must_use]
    pub fn start(
        &self,
        run: &RunConfig,
        loads: LoadsPolicy,
        step: &NodePath,
        seat: &Seat,
    ) -> Option<Candidate> {
        let picked = self.picked_for(step, seat);
        let picked = picked.map(|model| Candidate::of(&seat.agent_profile, model, Origin::Pick));
        picked.or_else(|| self.of_an_agent_profile(run, loads, &seat.agent_profile))
    }

    /// What the session of [`Self::start`] can launch with, in order: what it starts with, then
    /// what takes over from it.
    #[must_use]
    pub fn line(
        &self,
        config: &Config,
        loads: LoadsPolicy,
        step: &NodePath,
        seat: &Seat,
    ) -> Vec<Candidate> {
        let start = self.start(&config.run, loads, step, seat);
        self.line_from(config, loads, &seat.agent_profile, start)
    }

    /// [`Self::line`] of a session that starts from `agent_profile` when nobody picked a model for it.
    #[must_use]
    pub fn line_of_an_agent_profile(
        &self,
        config: &Config,
        loads: LoadsPolicy,
        agent_profile: &AgentName,
    ) -> Vec<Candidate> {
        let start = self.of_an_agent_profile(&config.run, loads, agent_profile);
        self.line_from(config, loads, agent_profile, start)
    }

    /// `start`, what a session of `agent_profile` starts with, and what takes over from it: the whole
    /// list of an agent profile goes before the lists of the agent profiles in it. No two of a line launch the
    /// same, because what refused the first one refuses the second too.
    fn line_from(
        &self,
        config: &Config,
        loads: LoadsPolicy,
        agent_profile: &AgentName,
        start: Option<Candidate>,
    ) -> Vec<Candidate> {
        let mut line = Vec::from_iter(start);
        for (holder, definition) in config.run.agent_profiles_from([agent_profile]) {
            let next = definition.fallback.iter().filter_map(|each| match each {
                Fallback::AgentProfile(name) if name == agent_profile => None,
                Fallback::AgentProfile(name) => self.of_an_agent_profile(&config.run, loads, name),
                Fallback::Model(model) => {
                    Some(self.of_a_list(config, loads, (holder, definition), model))
                }
            });
            for next in next {
                if !line
                    .iter()
                    .any(|tried| next.launches_like(tried, &config.host))
                {
                    line.push(next);
                }
            }
        }
        line
    }

    /// What `model` launches in the place of `holder`, whose definition lists it.
    fn of_a_list(
        &self,
        config: &Config,
        loads: LoadsPolicy,
        (holder, definition): (&AgentName, &AgentProfile),
        model: &FallbackModel,
    ) -> Candidate {
        let origin = Origin::Fallback(model.clone());
        match self.fixed_in_list(&config.run, loads, holder, model) {
            Some(exact) => Candidate::of(holder, exact, origin),
            None => {
                let runs = model.in_place_of(definition, &config.host);
                Candidate::written(holder, runs, origin)
            }
        }
    }

    /// What the agent profile called `name` launches while nobody picks a model for it. `None` when the
    /// name is of no agent profile and of no provider.
    fn of_an_agent_profile(
        &self,
        run: &RunConfig,
        loads: LoadsPolicy,
        name: &AgentName,
    ) -> Option<Candidate> {
        if let Some(own) = self.fixed(run, loads, name) {
            return Some(Candidate::of(name, own, Origin::AgentProfile));
        }
        let definition = run.definition_of(name)?;
        Some(Candidate::written(name, definition, Origin::AgentProfile))
    }

    /// The model a person picked for `seat` of `step`.
    #[must_use]
    pub fn picked_for(&self, step: &NodePath, seat: &Seat) -> Option<&ExactModel> {
        let names = |pick: &&PickedModel| {
            pick.agent_profile == seat.agent_profile
                && pick.step.as_ref().is_none_or(|path| path == step)
                && pick.role.as_ref().is_none_or(|role| *role == seat.role)
        };
        let last = self.picks.iter().rev().find(names);
        last.map(|pick| &pick.model)
    }

    /// Fixes what the run lacks of `versions` and gives back what it fixed: a version stays until
    /// its agent profile is redefined.
    pub fn fix(
        &mut self,
        mut versions: BTreeMap<AgentName, AgentProfileVersions>,
    ) -> BTreeMap<AgentName, AgentProfileVersions> {
        versions.retain(|agent_profile, lacked| {
            if let Some(had) = self.agent_profiles.get(agent_profile) {
                lacked.own = lacked.own.take().filter(|_| had.own.is_none());
                (lacked.fallback).retain(|model, _| !had.fallback.contains_key(model));
            }
            !lacked.is_empty()
        });
        for (agent_profile, lacked) in &versions {
            let has = self
                .agent_profiles
                .entry(agent_profile.clone())
                .or_default();
            has.own = has.own.take().or_else(|| lacked.own.clone());
            has.fallback.extend(lacked.fallback.clone());
        }
        versions
    }

    /// Forgets what `agent_profile` stood for, and what people picked in its place: it has another
    /// definition from here on, whose versions [`Self::fix`] brings.
    pub fn redefine(&mut self, agent_profile: &AgentName) {
        self.picks
            .retain(|pick| pick.agent_profile != *agent_profile);
        self.agent_profiles.remove(agent_profile);
    }
}

impl PickedModel {
    /// What a session it covers launches with.
    #[must_use]
    pub fn candidate(&self) -> Candidate {
        Candidate::of(&self.agent_profile, &self.model, Origin::Pick)
    }

    /// How closely it names a session. The picks of one request are kept in this order, so the
    /// closest one is the last.
    #[must_use]
    pub fn closeness(&self) -> (bool, bool) {
        (self.step.is_some(), self.role.is_some())
    }
}

/// The models `listed` by `cli`, each in its family: the newest of every family first, then the
/// others, both in the order the CLI gives. A provider that is no known CLI keeps each model as
/// its own family, because nothing says how it writes its IDs.
#[must_use]
pub fn models(cli: Option<KnownCli>, listed: Vec<ListedModel>) -> Vec<Model> {
    let mut seen = BTreeSet::new();
    let read: Vec<(ListedModel, ModelId)> = listed
        .into_iter()
        .filter(|model| seen.insert(model.id.clone()))
        .map(|model| {
            let id = ModelId::read(cli, &model.id);
            (model, id)
        })
        .collect();
    let mut newest: BTreeMap<String, (usize, Reverse<bool>, Vec<u32>)> = BTreeMap::new();
    for (at, (model, id)) in read.iter().enumerate() {
        let this = (at, Reverse(!model.newest), id.version.clone());
        let best = newest.entry(id.family_id()).or_insert_with(|| this.clone());
        if (this.1, &this.2) > (best.1, &best.2) {
            *best = this;
        }
    }
    let sorted: Vec<Model> = read
        .iter()
        .enumerate()
        .map(|(at, (model, id))| {
            let name = called(model, id);
            Model {
                id: model.id.clone(),
                family: id.family(Some(&name)),
                version: id.version_text().filter(|version| shows(&name, version)),
                latest: newest.get(&id.family_id()).is_some_and(|best| best.0 == at),
                about: model.about.clone(),
                efforts: model.efforts.clone(),
                default_effort: model.default_effort.clone(),
                name,
            }
        })
        .collect();
    let (latest, older): (Vec<_>, Vec<_>) = sorted.into_iter().partition(|model| model.latest);
    latest.into_iter().chain(older).collect()
}

/// What people call the model `id` of a provider of `cli` when nothing lists it: `Opus 5.6` for
/// `claude-opus-5-6`, and for the longer ID a cloud writes it with.
#[must_use]
pub fn name_of(cli: Option<KnownCli>, id: &str) -> String {
    let placed = cli.and_then(|cli| ModelId::placed(cli, id));
    placed.unwrap_or_else(|| ModelId::read(cli, id)).name()
}

/// Whether `one` and `other`, two IDs of a provider of `cli`, are the same model. `None` when
/// nobody can tell, as with the alias of a gateway.
///
/// One model goes by many IDs: with its date, with the prefix of a cloud or a gateway, with the
/// size of its context. An agent that is neither Claude Code nor Codex names every model from the
/// one list it gives, so two of its IDs are two models.
#[must_use]
pub fn same_model(cli: Option<KnownCli>, one: &str, other: &str) -> Option<bool> {
    if one == other {
        return Some(true);
    }
    let Some(cli) = cli.filter(|cli| tells_models_by_shape(*cli)) else {
        return Some(false);
    };
    let (one, other) = (ModelId::placed(cli, one)?, ModelId::placed(cli, other)?);
    if one.release() != other.release() {
        return Some(false);
    }
    let adds_to = |more: &ModelId, less: &ModelId| {
        let has = |word| more.words.contains(word);
        more.words.len() > less.words.len() && less.words.iter().all(has)
    };
    if adds_to(&one, &other) || adds_to(&other, &one) {
        // The words one has over the other can be a size, or what a gateway adds to a name.
        return None;
    }
    Some(one.words == other.words)
}

/// Whether `id` says which model of a provider of `cli` it is, as neither `auto`, a family nor
/// the alias of a gateway does.
#[must_use]
pub fn names_a_model(cli: Option<KnownCli>, id: &str) -> bool {
    match cli.filter(|cli| tells_models_by_shape(*cli)) {
        Some(cli) => ModelId::placed(cli, id).is_some(),
        None => !says_default(id),
    }
}

/// Whether the CLI can identify one model without a list from the receiving installation.
/// This rules out a family even when a CLI's model IDs have no common shape.
pub(crate) fn fixed_without_a_list(cli: KnownCli, id: &str) -> bool {
    // A portable ID is the CLI's own. Prefixes and suffixes that route through a gateway,
    // and the effort suffix of a command-line pick, belong to their respective owners.
    let simple = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'[' | b']');
    let base = id.split('[').next().unwrap_or_default();
    id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.bytes().all(simple)
        && !base.ends_with("-latest")
        && if tells_models_by_shape(cli) {
            names_a_model(Some(cli), id)
        } else {
            !ModelId::read(Some(cli), id).version.is_empty()
        }
}

/// Whether the shape of an ID of `cli` says which model it is, wherever it comes from. The IDs
/// of the others have none, and come from one list.
const fn tells_models_by_shape(cli: KnownCli) -> bool {
    match cli {
        KnownCli::Claude | KnownCli::Codex => true,
        KnownCli::Antigravity => false,
    }
}

/// Whether the family of the model `id` of a provider of `cli` is `family`, however a cloud or a
/// gateway writes the ID.
#[must_use]
pub fn is_of_family(cli: Option<KnownCli>, id: &str, family: &str) -> bool {
    let plain = cli.and_then(|cli| ModelId::plain(cli, id));
    ModelId::read(cli, plain.as_deref().unwrap_or(id)).family_id() == family
}

/// Whether `id` is `plain`, an ID of a provider of `cli`, as a cloud or a gateway writes it:
/// `us.anthropic.claude-opus-4-8-v1:0` for `claude-opus-4-8`. Not [`same_model`], which also
/// holds between two sizes of the context of one model.
#[must_use]
pub fn is_written_as(cli: Option<KnownCli>, id: &str, plain: &str) -> bool {
    cli.and_then(|cli| ModelId::plain(cli, id)).as_deref() == Some(plain)
}

/// Whether [`ADAPTIVE`] finds in `efforts` every level it chooses among.
#[must_use]
pub fn adapts(efforts: &[String]) -> bool {
    let has = |level: &&str| efforts.iter().any(|each| each == level);
    ADAPTIVE_LEVELS.iter().all(has)
}

/// What people call an effort level: `Extra high` for `xhigh`.
#[must_use]
pub fn effort_name(level: &str) -> String {
    if level == "xhigh" {
        return "Extra high".to_owned();
    }
    capital(level)
}

/// `Opus 5.6 · High`: what `name` reads at `effort`, or alone without one.
#[must_use]
pub fn at_effort(name: &str, effort: Option<&str>) -> String {
    match effort {
        Some(effort) => format!("{name} · {}", effort_name(effort)),
        None => name.to_owned(),
    }
}

/// Whether `text`, an agent profile's `model:`, leaves the model to the provider.
#[must_use]
pub fn says_default(text: &str) -> bool {
    text.is_empty() || text.eq_ignore_ascii_case(PROVIDER_DEFAULT)
}

/// The name `model` goes by: the CLI's, with its hyphens read as spaces, else the ID's. One that
/// says no version gets the ID's: the next version of the model would have the same name.
fn called(model: &ListedModel, id: &ModelId) -> String {
    let name = model.name.as_deref().map(str::trim).unwrap_or_default();
    if name.is_empty() {
        return id.name();
    }
    let name = name.replace('-', " ");
    let is_number = |word: &str| word.starts_with(|first: char| first.is_ascii_digit());
    match id.version_text() {
        Some(_) if name == id.words_with("") => id.name(),
        Some(version) if !name.split(' ').any(is_number) => format!("{name} {version}"),
        _ => name,
    }
}

/// Whether one of the words of `name` is `version`.
fn shows(name: &str, version: &str) -> bool {
    name.split(' ').any(|word| word == version)
}

/// `text` with a capital first.
#[must_use]
pub fn capital(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

/// An ID taken apart: `claude-opus-5-6` is the word `opus`, then version 5.6.
struct ModelId {
    /// The words that name the family, without the prefix every ID of the CLI has.
    words: Vec<String>,
    version: Vec<u32>,
    /// How many of `words` stand before the version.
    before_version: usize,
    /// What a bracket at the end asks for, as `[1m]` does.
    variant: String,
    /// Whether nothing says how the ID is written, so it is its own name.
    opaque: bool,
}

impl ModelId {
    fn read(cli: Option<KnownCli>, id: &str) -> Self {
        let whole = Self {
            words: vec![id.to_owned()],
            version: Vec::new(),
            before_version: 1,
            variant: String::new(),
            opaque: true,
        };
        let Some(cli) = cli else {
            return whole;
        };
        let (base, variant) = id.split_at(id.find('[').unwrap_or(id.len()));
        let prefix = cli.profile().model_prefix;
        let base = base.strip_prefix(prefix).unwrap_or(base);
        let mut words = Vec::new();
        let mut version = Vec::new();
        let mut before_version = 0;
        for part in undated(base) {
            let numbers: Option<Vec<u32>> = part.split('.').map(|n| n.parse().ok()).collect();
            match numbers {
                Some(numbers) if version.is_empty() || before_version == words.len() => {
                    before_version = words.len();
                    version.extend(numbers);
                }
                _ => words.push(part.to_owned()),
            }
        }
        if words.is_empty() {
            return whole;
        }
        Self {
            words,
            version,
            before_version,
            variant: variant.to_owned(),
            opaque: false,
        }
    }

    /// `id`, an ID of Claude Code or Codex, without what a cloud or a gateway writes around it:
    /// `us.anthropic.claude-opus-4-8-v1:0` is `claude-opus-4-8`. `None` when nothing in it is
    /// written as their IDs are.
    fn plain(cli: KnownCli, id: &str) -> Option<String> {
        let id = id.rsplit('/').next().unwrap_or(id);
        let (base, variant) = id.split_at(id.find('[').unwrap_or(id.len()));
        let base = base.split(['@', ':']).next().unwrap_or(base);
        let base = base.strip_suffix("-latest").unwrap_or(base);
        let base = match base.rsplit_once("-v") {
            Some((rest, revision)) if is_digits(revision) => rest,
            _ => base,
        };
        match cli {
            KnownCli::Claude => {
                let inside = base.rsplit_once(".claude-").map(|(_, rest)| rest);
                let rest = inside.or_else(|| base.strip_prefix("claude-"))?;
                Some(format!("claude-{rest}{variant}"))
            }
            KnownCli::Codex => Some(format!("{base}{variant}")),
            KnownCli::Antigravity => None,
        }
    }

    /// `id` taken apart when it says which model of Claude Code or Codex it is.
    fn placed(cli: KnownCli, id: &str) -> Option<Self> {
        let read = Self::read(Some(cli), &Self::plain(cli, id)?);
        let mut words = read.words.iter().map(String::as_str);
        let has_a_digit = |word: &str| word.contains(|c: char| c.is_ascii_digit());
        let names_one = match cli {
            KnownCli::Claude => !read.opaque && !read.version.is_empty(),
            KnownCli::Codex => match words.next() {
                Some("gpt") => !read.version.is_empty() || words.any(has_a_digit),
                Some(first) => first.strip_prefix('o').is_some_and(is_digits),
                None => false,
            },
            KnownCli::Antigravity => false,
        };
        names_one.then_some(read)
    }

    /// The version, as one number of it says the same as with a zero after it: `4` is `4.0`.
    fn release(&self) -> &[u32] {
        let mut version = self.version.as_slice();
        while let [rest @ .., 0] = version {
            version = rest;
        }
        version
    }

    fn family_id(&self) -> String {
        format!("{}{}", self.words.join("-"), self.variant)
    }

    /// The family, called as `name` is without its version, or as the ID says without a name.
    fn family(&self, name: Option<&str>) -> ModelFamily {
        let version = self.version_text().unwrap_or_default();
        let name = name.map_or_else(
            || self.words_with(""),
            |name| {
                let words = name.split(' ').filter(|word| *word != version);
                words.collect::<Vec<_>>().join(" ")
            },
        );
        ModelFamily {
            id: self.family_id(),
            name,
        }
    }

    fn version_text(&self) -> Option<String> {
        let numbers: Vec<String> = self.version.iter().map(u32::to_string).collect();
        (!numbers.is_empty()).then(|| numbers.join("."))
    }

    fn name(&self) -> String {
        self.words_with(&self.version_text().unwrap_or_default())
    }

    /// The words as people read them, with `version` where the ID has it.
    fn words_with(&self, version: &str) -> String {
        if self.opaque {
            return self.words.concat();
        }
        let words = self.words.iter().map(|word| match word.as_str() {
            "gpt" => "GPT".to_owned(),
            word => capital(word),
        });
        let mut words: Vec<String> = words.collect();
        words.insert(self.before_version.min(words.len()), version.to_owned());
        words.push(self.variant.clone());
        words.retain(|word| !word.is_empty());
        words.join(" ")
    }

    /// Whether `text`, which was read into this, is a family and not one model: it has no version
    /// and is written as families are.
    fn names_a_family(&self, text: &str) -> bool {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        self.version.is_empty() && text.chars().all(plain)
    }
}

/// The parts of `base` but for the date it came out, `20251001` or `2025-10-01`.
fn undated(base: &str) -> Vec<&str> {
    let of = |part: &str, digits: usize| part.len() == digits && is_digits(part);
    let mut parts: Vec<&str> = base
        .split('-')
        .filter(|part| !of(part, DATE_DIGITS))
        .collect();
    let is_date = |at: &[&str]| matches!(at, [y, m, d] if of(y, 4) && of(m, 2) && of(d, 2));
    if let Some(at) = parts.windows(3).position(is_date) {
        parts.drain(at..at + 3);
    }
    parts
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse_config, resolve_layers, ConfigScope};

    const CLAUDE: Option<KnownCli> = Some(KnownCli::Claude);
    const CODEX: Option<KnownCli> = Some(KnownCli::Codex);
    const ANTIGRAVITY: Option<KnownCli> = Some(KnownCli::Antigravity);

    fn listed(id: &str, name: &str, efforts: &[&str]) -> ListedModel {
        ListedModel {
            id: id.into(),
            name: (!name.is_empty()).then(|| name.into()),
            efforts: Some(efforts.iter().map(ToString::to_string).collect()),
            ..ListedModel::default()
        }
    }

    fn claude() -> ProviderModels {
        let all = ["low", "medium", "high", "xhigh", "max"];
        let newest = |id: &str, name: &str| ListedModel {
            newest: true,
            ..listed(id, name, &all)
        };
        ProviderModels {
            cli: CLAUDE,
            default_model: Some("claude-opus-5-6".into()),
            models: models(
                CLAUDE,
                vec![
                    newest("claude-opus-5-6", "Opus 5.6"),
                    newest("claude-haiku-5-5", "Haiku 5.5"),
                    listed("claude-opus-5-5", "Opus 5.5", &all),
                    listed("claude-haiku-4-5-20251001", "Haiku 4.5", &[]),
                    listed("claude-opus-5", "Opus 5", &all),
                ],
            ),
        }
    }

    /// One model goes by many IDs, and a name nobody can place is no other model.
    #[test]
    fn two_ids_are_one_model_when_they_say_the_same() {
        let (yes, no, nobody_can_tell) = (Some(true), Some(false), None);
        for (cli, one, others, expected) in [
            (
                CLAUDE,
                "claude-opus-5-6",
                &["claude-opus-5-6-20260115", "claude-opus-5-6[1m]"][..],
                yes,
            ),
            (
                CLAUDE,
                "claude-opus-4",
                &["claude-opus-4-0", "claude-opus-4-20250514"],
                yes,
            ),
            (
                CLAUDE,
                "claude-opus-4-8",
                &[
                    "us.anthropic.claude-opus-4-8-v1:0",
                    "claude-opus-4-8@20260101",
                    "anthropic/claude-opus-4.8",
                    "claude-opus-4-8-latest",
                ],
                yes,
            ),
            (
                CLAUDE,
                "claude-opus-5-6",
                &[
                    "claude-haiku-5-5",
                    "claude-opus-5-5",
                    "anthropic/claude-haiku-4-5",
                ],
                no,
            ),
            (
                CLAUDE,
                "claude-opus-4-8",
                &[
                    "corp-default",
                    "claude-corp",
                    "opus",
                    "claude-opus-4-8-corp",
                    "arn:aws:bedrock:eu-west-1:000000000000:application-inference-profile/abc123",
                ],
                nobody_can_tell,
            ),
            (
                CODEX,
                "gpt-6.3-astra",
                &["gpt-6.3-astra-2026-10-01", "openai/gpt-6.3-astra"],
                yes,
            ),
            (CODEX, "gpt-6.3-astra", &["gpt-6.2-sol", "o3"], no),
            (
                CODEX,
                "gpt-6.3-astra",
                &["corp-code", "gpt-astra"],
                nobody_can_tell,
            ),
            (ANTIGRAVITY, "gemini-4-neon", &["gemini-helium", "auto"], no),
            (None, "large", &["small"], no),
        ] {
            assert_eq!(same_model(cli, one, one), yes, "{one} is itself");
            for other in others {
                assert_eq!(same_model(cli, one, other), expected, "{one} and {other}");
                assert_eq!(same_model(cli, other, one), expected, "{other} and {one}");
            }
        }
        assert_eq!(same_model(CLAUDE, "corp-default", "corp-default"), yes);
    }

    #[test]
    fn an_id_goes_by_the_same_name_wherever_it_comes_from() {
        for (cli, id, name) in [
            (CLAUDE, "us.anthropic.claude-opus-4-8-v1:0", "Opus 4.8"),
            (CLAUDE, "claude-opus-5-6[1m]", "Opus 5.6 [1m]"),
            (CODEX, "gpt-5.2-2025-12-11", "GPT 5.2"),
            (CODEX, "openai/gpt-6.3-astra", "GPT 6.3 Astra"),
            (CODEX, "corp-code", "Corp Code"),
            (None, "team/large", "team/large"),
        ] {
            assert_eq!(name_of(cli, id), name, "{id}");
        }
    }

    fn name(raw: &str) -> AgentName {
        AgentName::parse(raw).unwrap()
    }

    fn step(raw: &str) -> NodePath {
        NodePath::parse(raw).unwrap()
    }

    fn seat(role: &str, agent_profile: &str) -> Seat {
        Seat {
            role: name(role),
            agent_profile: name(agent_profile),
            binding: None,
        }
    }

    fn exact(id: &str) -> ExactModel {
        ExactModel {
            provider: ProviderId::parse("claude").unwrap(),
            cli: CLAUDE,
            id: id.into(),
            name: name_of(CLAUDE, id),
            effort: None,
        }
    }

    fn stands_for(id: &str) -> AgentProfileVersions {
        AgentProfileVersions {
            own: Some(exact(id)),
            ..AgentProfileVersions::default()
        }
    }

    fn picked(on: Option<&str>, agent_profile: &str, role: Option<&str>, id: &str) -> PickedModel {
        PickedModel {
            step: on.map(step),
            agent_profile: name(agent_profile),
            role: role.map(name),
            model: exact(id),
        }
    }

    fn agent_profile(model: Option<&str>, effort: Option<&str>, fallback: &[&str]) -> AgentProfile {
        AgentProfile {
            model: model.map(Into::into),
            effort: effort.map(Into::into),
            fallback: fallback.iter().map(|each| each.parse().unwrap()).collect(),
            ..AgentProfile::new(ProviderId::parse("claude").unwrap())
        }
    }

    fn configured(agent_profiles: BTreeMap<AgentName, AgentProfile>) -> Config {
        let run = RunConfig {
            agent_profiles,
            ..RunConfig::default()
        };
        Config {
            run,
            ..Config::default()
        }
    }

    /// Every way the three CLIs write an ID, with the family and the name people know it by.
    #[test]
    fn an_id_says_its_family_and_its_name() {
        for (cli, id, family, name) in [
            (CLAUDE, "claude-opus-5-6", "opus", "Opus 5.6"),
            (CLAUDE, "claude-sonnet-5", "sonnet", "Sonnet 5"),
            (CLAUDE, "claude-haiku-4-5-20251001", "haiku", "Haiku 4.5"),
            (CLAUDE, "claude-3-5-sonnet-20241022", "sonnet", "3.5 Sonnet"),
            (CLAUDE, "claude-opus-5-5[1m]", "opus[1m]", "Opus 5.5 [1m]"),
            (CODEX, "gpt-6.3-astra", "gpt-astra", "GPT 6.3 Astra"),
            (CODEX, "gpt-6-sol", "gpt-sol", "GPT 6 Sol"),
            (CODEX, "gpt-5.2", "gpt", "GPT 5.2"),
            (CODEX, "gpt-4o", "gpt-4o", "GPT 4o"),
            (ANTIGRAVITY, "gemini-4-neon", "gemini-neon", "Gemini 4 Neon"),
            (
                ANTIGRAVITY,
                "gemini-helium",
                "gemini-helium",
                "Gemini Helium",
            ),
            (
                ANTIGRAVITY,
                "claude-opus-5-5",
                "claude-opus",
                "Claude Opus 5.5",
            ),
            (
                None,
                "claude-opus-5-5",
                "claude-opus-5-5",
                "claude-opus-5-5",
            ),
        ] {
            assert_eq!(ModelId::read(cli, id).family_id(), family, "{id}");
            assert_eq!(name_of(cli, id), name, "{id}");
        }
    }

    #[test]
    fn the_newest_of_each_family_comes_first() {
        let models = claude().models;
        let read: Vec<(&str, &str, bool)> = models
            .iter()
            .map(|model| {
                (
                    model.name.as_str(),
                    model.family.name.as_str(),
                    model.latest,
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                ("Opus 5.6", "Opus", true),
                ("Haiku 5.5", "Haiku", true),
                ("Opus 5.5", "Opus", false),
                ("Haiku 4.5", "Haiku", false),
                ("Opus 5", "Opus", false),
            ]
        );
    }

    /// A pick as a person writes it, back in the parts of a request.
    #[test]
    fn a_pick_reads_where_it_goes_its_provider_its_model_and_its_effort() {
        for (text, at, agent_profile, provider, model, effort) in [
            ("opus", "", "", "", "opus", ""),
            ("opus:high", "", "", "", "opus", "high"),
            (" claude/opus:XHigh ", "", "", "claude", "opus", "xhigh"),
            ("codex/gpt-6.3-astra", "", "", "codex", "gpt-6.3-astra", ""),
            (
                "codex/gpt-astra:persistent",
                "",
                "",
                "codex",
                "gpt-astra",
                "persistent",
            ),
            ("opus:adaptive", "", "", "", "opus", "adaptive"),
            ("opus:default", "", "", "", "opus", "default"),
            ("fix/implement=opus", "fix/implement", "", "", "opus", ""),
            ("@builder=claude/opus", "", "builder", "claude", "opus", ""),
            (
                "review@review-2=codex/gpt-6.3-astra:low",
                "review",
                "review-2",
                "codex",
                "gpt-6.3-astra",
                "low",
            ),
            (
                "myagent/vendor/model",
                "",
                "",
                "myagent",
                "vendor/model",
                "",
            ),
            ("llama3:8b", "", "", "", "llama3:8b", ""),
            ("local/llama3:8b:high", "", "", "local", "llama3:8b", "high"),
            (
                "claude/claude-opus-5-5[1m]:max",
                "",
                "",
                "claude",
                "claude-opus-5-5[1m]",
                "max",
            ),
            ("opus:hgih", "", "", "", "opus:hgih", ""),
        ] {
            let said = |text: &str| (!text.is_empty()).then(|| text.to_owned());
            let pick: ModelPick = text.parse().unwrap();
            assert_eq!(pick.to_string().parse(), Ok(pick.clone()), "{text}");
            let read = (
                pick.step.map(|step| step.to_string()),
                pick.role.map(|role| role.to_string()),
                pick.provider.map(|provider| provider.to_string()),
                pick.model,
                pick.effort,
            );
            let parts = (
                said(at),
                said(agent_profile),
                said(provider),
                model.to_owned(),
                said(effort),
            );
            assert_eq!(read, parts, "{text}");
        }
    }

    #[test]
    fn a_text_that_is_no_pick_says_the_form_with_an_example() {
        for (text, why) in [
            ("", "it names no model"),
            ("claude/", "it names no model"),
            ("fix=", "it names no model"),
            ("claude/:high", "it names no model"),
            ("opus:", "it names no model"),
            ("=opus", "its step is not a path"),
            ("@=opus", "its role name is invalid"),
            ("fix@=opus", "its role name is invalid"),
            ("Fix it=opus", "its step is not a path"),
            ("/opus", "its provider is no name"),
            ("My Agent/opus", "its provider is no name"),
        ] {
            let said = text.parse::<ModelPick>().unwrap_err().to_string();
            assert!(
                said.starts_with(&format!("`{text}` is not a model to pick: {why}")),
                "{said}"
            );
            assert!(
                said.contains("[<where>=][<provider>/]<model>[:<effort>], as opus:high"),
                "{said}"
            );
        }
    }

    /// The CLI's own name for a family wins over the numbers, and without one the numbers decide
    /// whatever the order of the list.
    #[test]
    fn the_newest_is_what_the_cli_says_or_the_greatest_version() {
        let mut behind = listed("claude-opus-5-5", "Opus 5.5", &[]);
        behind.newest = true;
        let ahead = listed("claude-opus-5-6", "Opus 5.6", &[]);
        let read = models(CLAUDE, vec![ahead, behind]);
        assert_eq!(read[0].id, "claude-opus-5-5");

        let read = models(
            CODEX,
            vec![
                listed("gpt-6-sol", "GPT-6-Sol", &[]),
                listed("gpt-6.2-sol", "GPT-6.2-Sol", &[]),
                listed("gpt-6.10-sol", "GPT-6.10-Sol", &[]),
            ],
        );
        assert_eq!(read[0].name, "GPT 6.10 Sol");
        assert_eq!(read[0].family.name, "GPT Sol");
        assert!(read[1..].iter().all(|model| !model.latest));
    }

    /// Antigravity calls `gemini-4-neon` Gemini Neon, and will call the next one the same.
    #[test]
    fn a_name_says_the_version_its_cli_leaves_out() {
        for (id, called, name, family, version) in [
            (
                "gemini-4-neon",
                "Gemini Neon",
                "Gemini 4 Neon",
                "Gemini Neon",
                Some("4"),
            ),
            (
                "gemini-4-neon",
                "Neon (Preview)",
                "Neon (Preview) 4",
                "Neon (Preview)",
                Some("4"),
            ),
            (
                "gemini-helium",
                "Gemini Helium",
                "Gemini Helium",
                "Gemini Helium",
                None,
            ),
            (
                "claude-opus-5-0",
                "Claude Opus 5",
                "Claude Opus 5",
                "Claude Opus 5",
                None,
            ),
        ] {
            let read = models(ANTIGRAVITY, vec![listed(id, called, &[])]);
            assert_eq!(read[0].name, name);
            assert_eq!(read[0].family.name, family, "{name}");
            assert_eq!(read[0].version.as_deref(), version, "{name}");
        }
    }

    #[test]
    fn a_rule_reads_with_a_list_and_without_one() {
        let unlisted = ProviderModels {
            cli: CLAUDE,
            ..ProviderModels::default()
        };
        for offered in [&claude(), &unlisted] {
            let label = |text| ModelRule::read(text, offered).label("Claude Code");
            assert_eq!(label(None), "Claude Code default");
            assert_eq!(label(Some("auto")), "Claude Code default");
            assert_eq!(label(Some("opus")), "Latest Opus");
            assert_eq!(label(Some("claude-opus-5-5")), "Opus 5.5");
            assert_eq!(label(Some("claude-opus-9")), "Opus 9");
        }
        assert_eq!(
            ModelRule::read(Some("my-model"), &ProviderModels::default()),
            ModelRule::Fixed {
                id: "my-model".into(),
                name: "my-model".into()
            },
            "an agent Yunta knows nothing about names its models as it likes"
        );
        let helium = ProviderModels {
            cli: ANTIGRAVITY,
            default_model: None,
            models: models(
                ANTIGRAVITY,
                vec![listed("gemini-helium", "Gemini Helium", &[])],
            ),
        };
        assert_eq!(
            ModelRule::read(Some("gemini-helium"), &helium).label("Antigravity"),
            "Gemini Helium",
            "an ID with no version is one model when the list has it"
        );
    }

    #[test]
    fn a_rule_stands_for_a_model_of_the_list() {
        let mut offered = claude();
        let id = |offered: &ProviderModels, text: Option<&str>| {
            let rule = ModelRule::read(text, offered);
            offered.today(&rule).map(|model| model.id.clone())
        };
        let found = |id: &str| Some(id.to_owned());
        assert_eq!(id(&offered, None), found("claude-opus-5-6"));
        assert_eq!(id(&offered, Some("haiku")), found("claude-haiku-5-5"));
        assert_eq!(id(&offered, Some("claude-opus-5")), found("claude-opus-5"));
        assert_eq!(id(&offered, Some("claude-opus-9")), None);
        offered.default_model = None;
        assert_eq!(id(&offered, None), None);
    }

    #[test]
    fn a_fixed_model_says_when_a_newer_one_is_out() {
        let offered = claude();
        let newer = |text: &str| {
            let rule = ModelRule::read(Some(text), &offered);
            offered.newer_than(&rule).map(|model| model.name.as_str())
        };
        assert_eq!(newer("claude-opus-5"), Some("Opus 5.6"));
        assert_eq!(newer("claude-opus-5-6"), None);
        assert_eq!(newer("opus"), None);
        assert_eq!(newer("claude-opus-9"), None);
    }

    /// A company that has not allowed a new version yet goes on with the newest it allows: the
    /// rules that follow a family or the provider's default take it, and nothing calls the
    /// refused one newer.
    #[test]
    fn the_newest_is_the_newest_an_organization_allows() {
        let limited = |allowed: &[&str]| claude().allowing(|model| allowed.contains(&&*model.id));
        let id = |offered: &ProviderModels, text: Option<&str>| {
            let rule = ModelRule::read(text, offered);
            offered.today(&rule).map(|model| model.id.clone())
        };
        let order = |offered: &ProviderModels| -> Vec<String> {
            let shown = offered.models.iter().map(|model| {
                let mark = if model.latest { "*" } else { "" };
                format!("{}{mark}", model.name)
            });
            shown.collect()
        };
        let found = |id: &str| Some(id.to_owned());

        let older = limited(&["claude-opus-5", "claude-opus-5-5", "claude-haiku-5-5"]);
        assert_eq!(id(&older, Some("opus")), found("claude-opus-5-5"));
        assert_eq!(id(&older, None), found("claude-opus-5-5"));
        assert_eq!(
            id(&older, Some("claude-opus-5-6")),
            found("claude-opus-5-6")
        );
        assert_eq!(
            order(&older),
            ["Opus 5.5*", "Haiku 5.5*", "Opus 5.6", "Haiku 4.5", "Opus 5"]
        );
        let newer = |text: &str| {
            let rule = ModelRule::read(Some(text), &older);
            older.newer_than(&rule).map(|model| model.name.as_str())
        };
        assert_eq!(newer("claude-opus-5"), Some("Opus 5.5"));
        assert_eq!(newer("claude-opus-5-5"), None);
        assert_eq!(newer("claude-opus-5-6"), None);

        let no_opus = limited(&["claude-haiku-5-5"]);
        assert_eq!(
            no_opus,
            claude(),
            "nothing takes the place of a whole family"
        );
        assert_eq!(claude().allowing(|_| true), claude());
    }

    #[test]
    fn an_effort_a_model_lacks_falls_to_its_own() {
        let mut offered = claude();
        offered.models[0].default_effort = Some("medium".into());
        let (opus, haiku) = (&offered.models[0], &offered.models[3]);
        assert_eq!(opus.effort_for(Some("max")), Some("max"));
        assert_eq!(opus.effort_for(Some("ultra")), Some("medium"));
        assert_eq!(opus.effort_for(Some(ADAPTIVE)), Some(ADAPTIVE));
        assert_eq!(opus.effort_for(None), Some("medium"));
        assert_eq!(haiku.name, "Haiku 4.5");
        assert_eq!(haiku.effort_for(Some("high")), None);
        assert_eq!(haiku.effort_for(Some(ADAPTIVE)), None);
        let exact = |model, effort| offered.exact(&agent_profile(model, effort, &[])).unwrap();
        assert_eq!(
            exact(Some("opus"), Some("xhigh")).to_string(),
            "Opus 5.6 · Extra high"
        );
        assert_eq!(exact(None, None).to_string(), "Opus 5.6 · Medium");
        assert_eq!(
            exact(Some("claude-haiku-4-5-20251001"), Some("high")).to_string(),
            "Haiku 4.5"
        );
        assert_eq!(
            exact(Some("claude-opus-9"), Some("ultra")).to_string(),
            "Opus 9 · Ultra",
            "a model no list has runs as its agent profile says"
        );
        offered.default_model = None;
        assert_eq!(offered.exact(&agent_profile(None, Some("high"), &[])), None);
    }

    /// An agent Yunta knows nothing about says which model a session runs and never its levels.
    #[test]
    fn an_effort_stays_on_a_model_whose_levels_nobody_says() {
        let reported = ListedModel {
            id: "my-model".into(),
            ..ListedModel::default()
        };
        let offered = ProviderModels {
            models: models(None, vec![reported]),
            ..ProviderModels::default()
        };
        assert_eq!(offered.models[0].takes("thorough"), None);
        let asks = agent_profile(Some("my-model"), Some("thorough"), &[]);
        assert_eq!(offered.exact(&asks).unwrap().effort, asks.effort);
    }

    /// The last pick that names a session wins, whether it came with the start or later.
    #[test]
    fn the_last_pick_that_names_a_session_is_its_model() {
        let mut run = RunModels {
            picks: vec![
                picked(None, "reviewer", None, "claude-opus-5-1"),
                picked(Some("review"), "reviewer", None, "claude-opus-5-2"),
                picked(
                    Some("review"),
                    "reviewer",
                    Some("review-2"),
                    "claude-opus-5-3",
                ),
            ],
            ..RunModels::default()
        };
        let model = |run: &RunModels, on: &str, role: &str, agent_profile: &str| {
            let picked = run.picked_for(&step(on), &seat(role, agent_profile));
            picked.map(|model| model.name.clone())
        };
        let opus = |version: &str| Some(format!("Opus {version}"));
        assert_eq!(model(&run, "plan", "builder", "builder"), None);
        assert_eq!(model(&run, "plan", "reviewer", "reviewer"), opus("5.1"));
        assert_eq!(model(&run, "review", "review-1", "reviewer"), opus("5.2"));
        assert_eq!(model(&run, "review", "review-2", "reviewer"), opus("5.3"));

        run.picks
            .push(picked(None, "reviewer", None, "claude-opus-5-4"));
        assert_eq!(model(&run, "review", "review-2", "reviewer"), opus("5.4"));

        run.redefine(&name("reviewer"));
        assert_eq!(model(&run, "review", "review-2", "reviewer"), None);
    }

    /// A run that lacks a version fixes the one it is told, and one it has stays until its agent profile
    /// is redefined. What it gives back is what it fixed, and that alone.
    #[test]
    fn a_fixed_version_stays_until_its_agent_profile_is_redefined() {
        let fallback = |text: &str, id: &str| (text.parse::<FallbackModel>().unwrap(), exact(id));
        let astra = fallback("codex/gpt-astra", "gpt-6.3-astra");
        let mut run = RunModels::default();
        run.fix(BTreeMap::from([
            (name("builder"), stands_for("claude-opus-5-5")),
            (name("spare"), AgentProfileVersions::default()),
        ]));
        let fixed: Vec<_> = run.agent_profiles.keys().map(AgentName::as_str).collect();
        assert_eq!(fixed, ["builder"], "nothing says a version of spare");

        let today = AgentProfileVersions {
            fallback: BTreeMap::from([astra.clone()]),
            ..stands_for("claude-opus-5-6")
        };
        let told = BTreeMap::from([
            (name("builder"), today.clone()),
            (name("spare"), stands_for("gpt-6.3-astra")),
        ]);
        let of_the_list = AgentProfileVersions {
            own: None,
            fallback: BTreeMap::from([astra.clone()]),
        };
        let lacked = BTreeMap::from([
            (name("builder"), of_the_list),
            (name("spare"), stands_for("gpt-6.3-astra")),
        ]);
        assert_eq!(run.fix(told.clone()), lacked);
        let builder = &run.agent_profiles[&name("builder")];
        assert_eq!(builder.own, stands_for("claude-opus-5-5").own);
        assert_eq!(builder.fallback, BTreeMap::from([astra]));
        assert_eq!(run.fix(told.clone()), BTreeMap::new());

        run.redefine(&name("builder"));
        let again = BTreeMap::from([(name("builder"), today)]);
        assert_eq!(run.fix(told), again);
    }

    /// A pick replaces the model of the agent profile the step asks for and never a fallback's, so the
    /// run goes on with the fallback when the picked model cannot run. A list that names the
    /// agent profile it takes over from does not bring back the model the person changed.
    #[test]
    fn a_session_falls_from_its_pick_to_the_fallbacks_of_its_agent_profile() {
        let agent_profiles = BTreeMap::from([
            (
                name("builder"),
                agent_profile(Some("opus"), Some("high"), &["spare"]),
            ),
            (
                name("spare"),
                agent_profile(None, None, &["last", "builder"]),
            ),
            (name("last"), agent_profile(Some("auto"), Some("low"), &[])),
        ]);
        let config = configured(agent_profiles);
        let mut run = RunModels {
            agent_profiles: BTreeMap::from([(name("spare"), stands_for("claude-haiku-5-5"))]),
            picks: Vec::new(),
        };
        let builder = seat("builder", "builder");
        let launches = |run: &RunModels| -> Vec<(String, Option<String>, Option<String>, bool)> {
            run.line(&config, config.run.default_loads, &step("build"), &builder)
                .into_iter()
                .map(|each| {
                    let agent_profile = each.agent_profile.as_str().to_owned();
                    (
                        agent_profile,
                        each.model,
                        each.effort,
                        each.origin == Origin::Pick,
                    )
                })
                .collect()
        };
        let row = |agent_profile: &str, model: Option<&str>, effort: Option<&str>, picked| {
            let owned = |text: Option<&str>| text.map(str::to_owned);
            (
                agent_profile.to_owned(),
                owned(model),
                owned(effort),
                picked,
            )
        };
        let rest = [
            row("spare", Some("claude-haiku-5-5"), None, false),
            row("last", None, Some("low"), false),
        ];
        let first = row("builder", Some("opus"), Some("high"), false);
        assert_eq!(launches(&run), [&[first], rest.as_slice()].concat());

        run.picks
            .push(picked(None, "builder", None, "claude-opus-5-5"));
        let first = row("builder", Some("claude-opus-5-5"), None, true);
        assert_eq!(launches(&run), [&[first], rest.as_slice()].concat());
    }

    /// The CLI said what it runs by default to a session that read the run's settings. One that
    /// reads the person's can run another model, whose name nobody knows until it opens. What a
    /// agent profile or a person names is the same in both.
    #[test]
    fn a_default_is_fixed_only_where_its_cli_said_it() {
        let agent_profiles = BTreeMap::from([
            (name("any"), agent_profile(None, None, &["latest"])),
            (name("latest"), agent_profile(Some("haiku"), None, &[])),
        ]);
        let config = configured(agent_profiles);
        let fixed = [("any", "claude-opus-5-6"), ("latest", "claude-haiku-5-5")];
        let mut run = RunModels {
            agent_profiles: BTreeMap::from(fixed.map(|(of, id)| (name(of), stands_for(id)))),
            picks: Vec::new(),
        };
        let models = |run: &RunModels, loads| -> Vec<Option<String>> {
            let line = run.line(&config, loads, &step("build"), &seat("any", "any"));
            line.into_iter().map(|each| each.model).collect()
        };
        let [opus, haiku] = fixed.map(|(_, id)| Some(id.to_owned()));
        assert_eq!(config.run.default_loads, LoadsPolicy::Run);
        assert_eq!(models(&run, LoadsPolicy::Run), [opus, haiku.clone()]);
        assert_eq!(models(&run, LoadsPolicy::Person), [None, haiku]);

        run.picks.push(picked(None, "any", None, "claude-opus-5-5"));
        let first = models(&run, LoadsPolicy::Person).swap_remove(0);
        assert_eq!(first.as_deref(), Some("claude-opus-5-5"));
    }

    /// What each text of a list reads as, and back. A name without a provider is an agent profile's, and
    /// only a level some CLI knows is one.
    #[test]
    fn a_list_reads_roles_and_models() {
        let model = |provider: &str, id: &str, effort: Option<&str>| {
            Fallback::Model(FallbackModel {
                provider: ProviderId::parse(provider).unwrap(),
                model: id.into(),
                effort: effort.map(Into::into),
            })
        };
        for (text, expected) in [
            ("reviewer", Fallback::AgentProfile(name("reviewer"))),
            ("codex", Fallback::AgentProfile(name("codex"))),
            (
                "codex/gpt-6.3-astra:high",
                model("codex", "gpt-6.3-astra", Some("high")),
            ),
            ("claude/opus", model("claude", "opus", None)),
            ("team/auto:default", model("team", "auto", Some("default"))),
            (
                "team/vendor/large:free",
                model("team", "vendor/large:free", None),
            ),
        ] {
            let read: Fallback = text.parse().unwrap();
            assert_eq!(read, expected, "{text}");
            assert_eq!(read.to_string(), text);
            assert_eq!(serde_json::to_value(&read).unwrap(), text);
            assert_eq!(
                serde_json::from_value::<Fallback>(text.into()).unwrap(),
                read
            );
        }
        for (text, why) in [
            ("", "an agent profile's name must not be empty"),
            (
                "Reviewer",
                "an agent profile's name must start with a lowercase ASCII letter",
            ),
            ("codex/", "it names no model"),
            ("codex/:high", "it names no model"),
            ("build=codex/gpt-6.3-astra", "it says where it goes"),
        ] {
            let refused = text.parse::<Fallback>().unwrap_err().to_string();
            let expected = format!("`{text}` cannot take over from a role: {why}. Write");
            assert!(refused.starts_with(&expected), "{refused}");
        }
    }

    /// A level written for a model is one its provider knows. The one it takes from its agent profile is
    /// no mistake of the list.
    #[test]
    fn a_level_in_a_list_is_one_of_its_provider() {
        let read = |list: &str| {
            let yaml = format!(
                "version: 1\nagent_profiles:\n  builder: {{ provider: claude, effort: max, \
                 fallback: [{list}] }}"
            );
            parse_config(&yaml, ConfigScope::Project).map_err(|why| (why.rule, why.message))
        };
        for list in ["antigravity/gemini-neon", "antigravity/gemini-neon:default"] {
            assert_eq!(read(list).err(), None, "{list}");
        }
        let (rule, message) = read("antigravity/gemini-neon:max").unwrap_err();
        assert_eq!(rule, "invalid-effort");
        assert!(
            message.starts_with("unsupported effort `max` for provider `antigravity`"),
            "{message}"
        );
    }

    /// The configuration of `agent_profiles`, the lines under `agent_profiles:`.
    fn frozen(agent_profiles: &str) -> Config {
        of_yaml(&format!("version: 1\nagent_profiles:\n{agent_profiles}"))
    }

    fn of_yaml(yaml: &str) -> Config {
        let layer = parse_config(yaml, ConfigScope::Person);
        resolve_layers(&[layer.unwrap_or_else(|why| panic!("{yaml}\n{why:?}"))])
    }

    /// What a session of `builder` launches with in a run of `config`, in order:
    /// `builder: claude opus high`.
    fn line(config: &Config, run: &RunModels) -> Vec<String> {
        let seat = seat("builder", "builder");
        let launches = run.line(config, config.run.default_loads, &step("build"), &seat);
        let said = |each: &Candidate| {
            let words = [each.model.as_deref(), each.effort.as_deref()];
            let launch: Vec<&str> = words.into_iter().flatten().collect();
            format!(
                "{}: {} {}",
                each.agent_profile,
                each.provider,
                launch.join(" ")
            )
        };
        launches.iter().map(said).collect()
    }

    /// The list of an agent profile holds roles and models. A model takes over in the agent profile's own place,
    /// at the agent profile's level unless it says one, and has no list of its own.
    #[test]
    fn a_model_in_a_list_takes_over_in_the_place_of_its_agent_profile() {
        for (agent_profiles, expected) in [
            (
                "  builder: { provider: claude, model: opus, effort: high, \
                 fallback: [codex/gpt-6.3-astra, spare, antigravity/gemini-neon:low] }
  spare: { provider: codex, model: gpt-sol, fallback: [claude/haiku] }",
                &[
                    "builder: claude opus high",
                    "builder: codex gpt-6.3-astra high",
                    "spare: codex gpt-sol",
                    "builder: antigravity gemini-neon low",
                    "spare: claude haiku",
                ][..],
            ),
            (
                "  builder: { provider: claude, model: opus, effort: high, \
                 fallback: [claude/opus, claude/opus:low, spare, codex/gpt-astra:default] }
  spare: { provider: codex, model: gpt-astra }",
                &[
                    "builder: claude opus high",
                    "builder: claude opus low",
                    "spare: codex gpt-astra",
                ],
            ),
        ] {
            assert_eq!(
                line(&frozen(agent_profiles), &RunModels::default()),
                expected
            );
        }
    }

    /// The level a model takes from its agent profile is one its own CLI can be asked for, whichever
    /// provider it is of.
    #[test]
    fn a_model_takes_the_level_of_its_agent_profile_when_its_cli_has_it() {
        let config = of_yaml(
            "version: 1
providers:
  corp-agy: { cli: antigravity }
  mine: { acp: [mine] }
agent_profiles:
  builder:
    provider: claude
    effort: max
    fallback: [antigravity/gemini-neon, corp-agy/gemini-neon, claude/haiku, mine/large]
",
        );
        assert_eq!(
            line(&config, &RunModels::default()),
            [
                "builder: claude max",
                "builder: antigravity gemini-neon",
                "builder: corp-agy gemini-neon",
                "builder: claude haiku max",
                "builder: mine large max",
            ]
        );
    }

    /// No two of a line launch the same, whether a list has them as roles or as models: what
    /// refused the first one refuses the second. A role left out still brings its own list.
    #[test]
    fn no_two_of_a_line_launch_the_same() {
        let one_provider = of_yaml(
            "version: 1
providers:
  corp: { cli: codex, gateway: \"https://gw.example.com\" }
agent_profiles:
  builder:
    provider: antigravity
    model: gemini-neon
    fallback: [agy/gemini-neon, codex/gpt-astra, corp/gpt-astra, agy, antigravity/auto:default]
",
        );
        assert_eq!(
            line(&one_provider, &RunModels::default()),
            [
                "builder: antigravity gemini-neon",
                "builder: codex gpt-astra",
                "builder: agy ",
            ],
            "a provider is one by any of its names"
        );
        let config = frozen(
            "  builder: { provider: claude, model: opus, effort: high, \
             fallback: [twin, codex/gpt-astra] }
  twin: { provider: claude, model: opus, effort: high, fallback: [spare, last] }
  spare: { provider: codex, model: gpt-astra, effort: high }
  last: { provider: antigravity, model: gemini-neon }",
        );
        assert_eq!(
            line(&config, &RunModels::default()),
            [
                "builder: claude opus high",
                "builder: codex gpt-astra high",
                "last: antigravity gemini-neon",
            ]
        );
    }

    /// A run keeps the versions the models of a list stood for, at the level each one runs. What
    /// a provider runs by default holds only in the sessions its CLI said it for.
    #[test]
    fn a_run_keeps_the_versions_of_a_list() {
        let config = frozen(
            "  builder: { provider: claude, model: opus, effort: high, \
             fallback: [claude/haiku:low, claude/auto, claude/claude-opus-5-6] }",
        );
        let at = |id: &str, effort: Option<&str>| ExactModel {
            effort: effort.map(Into::into),
            ..exact(id)
        };
        let fallback = [
            ("claude/haiku:low", at("claude-haiku-5-5", Some("low"))),
            ("claude/auto", at("claude-sonnet-5-6", Some("high"))),
            (
                "claude/claude-opus-5-6",
                at("claude-opus-5-6", Some("high")),
            ),
        ];
        let versions = AgentProfileVersions {
            own: Some(at("claude-opus-5-6", Some("high"))),
            fallback: BTreeMap::from(fallback.map(|(text, model)| (text.parse().unwrap(), model))),
        };
        let mut run = RunModels::default();
        run.fix(BTreeMap::from([(name("builder"), versions)]));
        let expected = [
            "builder: claude claude-opus-5-6 high",
            "builder: claude claude-haiku-5-5 low",
            "builder: claude claude-sonnet-5-6 high",
        ];
        assert_eq!(line(&config, &run), expected);
        let round_tripped = serde_json::to_string(&run).unwrap();
        assert_eq!(
            serde_json::from_str::<RunModels>(&round_tripped).unwrap(),
            run
        );

        let builder = seat("builder", "builder");
        let person = run.line(&config, LoadsPolicy::Person, &step("build"), &builder);
        let asked: Vec<_> = person.iter().map(|each| each.model.as_deref()).collect();
        let (opus, haiku) = (Some("claude-opus-5-6"), Some("claude-haiku-5-5"));
        assert_eq!(asked, [opus, haiku, None]);

        run.redefine(&name("builder"));
        assert!(run.is_empty());
        assert_eq!(
            line(&config, &run),
            [
                "builder: claude opus high",
                "builder: claude haiku low",
                "builder: claude high",
                "builder: claude claude-opus-5-6 high",
            ]
        );
    }

    /// A pick replaces what the agent profile stands for. The models of its list keep the level the
    /// configuration gives them, and one that launches what the person picked is not tried twice.
    #[test]
    fn a_pick_goes_before_the_models_of_the_list() {
        let config = frozen(
            "  builder: { provider: claude, model: opus, effort: high, \
             fallback: [claude/claude-haiku-5-5, claude/claude-haiku-5-5:default] }",
        );
        let run = RunModels {
            picks: vec![picked(None, "builder", None, "claude-haiku-5-5")],
            ..RunModels::default()
        };
        assert_eq!(
            line(&config, &run),
            [
                "builder: claude claude-haiku-5-5",
                "builder: claude claude-haiku-5-5 high"
            ]
        );
    }

    /// The name of a provider runs its default: as an agent profile that nobody defines, and in a list,
    /// where the run keeps the version it stands for as it does for any model.
    #[test]
    fn a_provider_named_alone_runs_its_default() {
        let config = frozen("  builder: { provider: claude, effort: high, fallback: [codex] }");
        let run = RunModels::default();
        assert_eq!(
            line(&config, &run),
            ["builder: claude high", "builder: codex "]
        );
        let nobodys = run.start(
            &config.run,
            LoadsPolicy::Run,
            &step("build"),
            &seat("agy", "agy"),
        );
        let nobodys = nobodys.map(|start| (start.provider, start.model, start.effort));
        assert_eq!(
            nobodys,
            Some((ProviderId::parse("agy").unwrap(), None, None))
        );

        let default = FallbackModel::default_of(ProviderId::parse("codex").unwrap());
        let astra = ExactModel {
            provider: default.provider.clone(),
            ..exact("gpt-6.3-astra")
        };
        let mut run = run;
        let versions = AgentProfileVersions {
            own: None,
            fallback: BTreeMap::from([(default, astra)]),
        };
        run.fix(BTreeMap::from([(name("builder"), versions)]));
        assert_eq!(
            line(&config, &run),
            ["builder: claude high", "builder: codex gpt-6.3-astra"]
        );
    }
}
