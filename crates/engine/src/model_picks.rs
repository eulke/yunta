//! The models of one run: what people pick, read against the sessions the run opens and the
//! models its providers offer, and what each agent profile stands for.
//!
//! A pick is short and can cover many sessions ([`ModelPick`]). [`read`] says which sessions,
//! which version and which effort, once, so a preflight, a start, a resume and a retry agree. It
//! asks no CLI and says every problem it finds, each with what to write instead: a person who
//! changes three models does not fix them one refusal at a time.
//!
//! The closest pick wins a session. A pick that names no agent profile leaves alone a step whose
//! reviewers must differ, because one model for all of them is what that step refuses.
//! [`Reviewers::alike`] is the one judge of that, for the checks before a run and for the launch.
//! In a live run a reviewer whose review stays opens no session: no pick covers it, and it counts
//! as what it ran ([`Place::reviewed`]).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::config::{
    provider_name, AgentProfile, Config, HostConfig, KnownCli, ProviderLookupError, RunConfig,
};
use yunta_domain::id::{AgentName, NodePath, ProviderId};
use yunta_domain::model::{
    effort_name, name_of, says_default, AgentProfileVersions, Candidate, ExactModel, FallbackModel,
    Model, ModelPick, ModelRule, Origin, PickedModel, ProviderModels, RunModels, OWN_EFFORT,
};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::workflow::Seat;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::{Distinct, PreflightIssue, PreflightIssueKind, WorkflowDiagnosticView};

use crate::engine::{provider_bindings, Engine, ProviderBinding, POLICY_REFUSAL_FIX};
use crate::model_views::is_one_model;
use crate::prices::Pricing;
use crate::reach::Place;

/// The rule of a refusal that a new list can change: nothing says which version a rule stands
/// for.
pub(crate) const MODELS_NOT_LISTED: &str = "models_not_listed";

/// The rule of a refusal of a model whose name holds an effort it has.
const EFFORT_IN_THE_MODEL: &str = "effort_in_the_model";

/// Why a run cannot go with a model, and what to do instead. Not a launch issue, which is about
/// this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Problem {
    pub(crate) kind: ProblemKind,
    pub(crate) rule: &'static str,
    pub(crate) message: String,
    pub(crate) fix: String,
}

/// Whose a [`Problem`] is to repair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProblemKind {
    /// The request's: it picks something the run or a provider does not have, or leaves two
    /// reviewers with what they must not share.
    Request,
    Policy,
    /// The provider's, which has not listed what an agent profile's rule needs, or lacks the level an
    /// entry of a list asks for.
    Provider(ProviderId),
}

impl Problem {
    fn of_request(rule: &'static str, message: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            kind: ProblemKind::Request,
            rule,
            message: message.into(),
            fix: fix.into(),
        }
    }

    pub(crate) fn issue(&self) -> PreflightIssue {
        let rule = self.rule.to_owned();
        PreflightIssue {
            kind: match &self.kind {
                ProblemKind::Request => PreflightIssueKind::OverrideInvalid { rule },
                ProblemKind::Policy => PreflightIssueKind::PolicyDenied { rule },
                ProblemKind::Provider(provider) => PreflightIssueKind::Provider {
                    provider: provider.to_string(),
                    issue: rule,
                    binary: None,
                },
            },
            message: self.message.clone(),
            fix: self.fix.clone(),
            remediation: None,
        }
    }

    pub(crate) fn refusal(&self) -> ProtocolError {
        match self.kind {
            // The policy's words already say who refuses, and its own fix is for a report.
            ProblemKind::Policy => {
                ProtocolError::new(ErrorCode::Refused, Some(self.rule), &self.message)
            }
            ProblemKind::Request => {
                ProtocolError::new(ErrorCode::Invalid, Some(self.rule), &self.message)
                    .with_fix(&self.fix)
            }
            ProblemKind::Provider(_) => {
                ProtocolError::new(ErrorCode::Refused, Some(self.rule), &self.message)
                    .with_fix(&self.fix)
            }
        }
    }
}

/// The providers a host can launch, each with the models it offers: one reading for one request.
pub(crate) struct Providers<'a> {
    host: &'a HostConfig,
    all: Vec<Provider>,
}

struct Provider {
    id: ProviderId,
    name: String,
    offered: ProviderModels,
}

impl Provider {
    /// The version `text` stands for today, read as the `model:` of an agent profile is: an ID, a family
    /// or the word for what the provider runs by default.
    fn listed(&self, text: &str) -> Option<&Model> {
        let rule = ModelRule::read(Some(text), &self.offered);
        self.offered.today(&rule)
    }

    /// The levels of `listed`, or those its CLI knows when nobody says them.
    fn levels_of(&self, listed: Option<&Model>) -> Vec<String> {
        let said = listed.and_then(|model| model.efforts.clone());
        said.unwrap_or_else(|| {
            let known = self.offered.cli.map(|cli| cli.profile().efforts);
            let known = known.into_iter().flatten();
            known.map(ToString::to_string).collect()
        })
    }

    fn lists_models(&self) -> bool {
        !self.offered.models.is_empty()
    }

    /// Whether `text` is a family whose newest version nothing here says.
    fn lacks_the_version_of(&self, text: &str) -> Option<String> {
        match ModelRule::read(Some(text), &self.offered) {
            ModelRule::Latest { family } if self.listed(text).is_none() => Some(family.name),
            _ => None,
        }
    }
}

impl<'a> Providers<'a> {
    pub(crate) fn new(
        host: &'a HostConfig,
        offered: impl Fn(&ProviderId) -> ProviderModels,
    ) -> Self {
        let bound = |binding: ProviderBinding<'_>| Provider {
            name: provider_name(&binding.id, binding.cli),
            offered: ProviderModels {
                cli: binding.cli,
                ..offered(&binding.id)
            },
            id: binding.id,
        };
        Self {
            host,
            all: provider_bindings(host).map(bound).collect(),
        }
    }

    /// The provider `id` launches as. `None` for one the host does not know, and for the bare
    /// name of a CLI several gateway profiles bind, which its launch reports.
    fn get(&self, id: &ProviderId) -> Option<&Provider> {
        let id = self.host.launches_as(id);
        self.all.iter().find(|provider| provider.id == id)
    }

    /// What `agent_profile` launches with today, when a list or the agent profile itself says the version.
    pub(crate) fn exact(&self, agent_profile: &AgentProfile) -> Option<ExactModel> {
        let unlisted = || ProviderModels {
            cli: self.host.cli_of(&agent_profile.provider),
            ..ProviderModels::default()
        };
        let provider = self.get(&agent_profile.provider);
        let exact = match provider {
            Some(provider) => provider.offered.exact(agent_profile),
            None => unlisted().exact(agent_profile),
        }?;
        let listed = provider.and_then(|provider| provider.listed(&exact.id));
        let effort = exact
            .effort
            .filter(|level| self.takes(&agent_profile.provider, listed, level));
        Some(ExactModel { effort, ..exact })
    }

    /// The lowest level a session of `provider` can ask of `model`. `None` when nobody knows one.
    pub(crate) fn least_effort(
        &self,
        provider: &ProviderId,
        model: Option<&str>,
    ) -> Option<&'static str> {
        let known = self.host.cli_of(provider)?.profile().efforts;
        let listed = self.get(provider).zip(model);
        let listed = listed.and_then(|(provider, model)| provider.listed(model));
        let mut levels = known.iter().copied();
        levels.find(|level| self.takes(provider, listed, level))
    }

    /// What `agent_profile` asks for, in words: `Latest Opus`, or `Codex default`.
    pub(crate) fn rule_of(&self, agent_profile: &AgentProfile) -> String {
        let cli = self.host.cli_of(&agent_profile.provider);
        let unlisted = ProviderModels {
            cli,
            ..ProviderModels::default()
        };
        let provider = self.get(&agent_profile.provider);
        let offered = provider.map_or(&unlisted, |provider| &provider.offered);
        let rule = ModelRule::read(agent_profile.model.as_deref(), offered);
        let name = provider.map(|provider| provider.name.clone());
        rule.label(&name.unwrap_or_else(|| provider_name(&agent_profile.provider, cli)))
    }

    /// What the lists say today of `agent_profile` and of the models in its list.
    pub(crate) fn versions(&self, agent_profile: &AgentProfile) -> AgentProfileVersions {
        let exact = |model: &FallbackModel| {
            let exact = self.exact(&model.in_place_of(agent_profile, self.host))?;
            Some((model.clone(), exact))
        };
        AgentProfileVersions {
            own: self.exact(agent_profile),
            fallback: agent_profile.fallback_models().filter_map(exact).collect(),
        }
    }

    /// What the lists say of every agent profile of `config`, and what people picked.
    pub(crate) fn fixed(&self, config: &Config, picks: Vec<PickedModel>) -> RunModels {
        let agent_profiles = config.run.agent_profiles.iter();
        RunModels {
            agent_profiles: agent_profiles
                .map(|(name, agent_profile)| (name.clone(), self.versions(agent_profile)))
                .filter(|(_, versions)| !versions.is_empty())
                .collect(),
            picks,
        }
    }

    /// What the lists say today of `agent_profile` and of everyone in its line, as `run` defines them.
    pub(crate) fn versions_of_a_line(
        &self,
        run: &RunConfig,
        agent_profile: &AgentName,
    ) -> BTreeMap<AgentName, AgentProfileVersions> {
        let line = run
            .agent_profiles_from([agent_profile])
            .into_iter()
            .map(|(name, _)| name);
        let versions = |name: &AgentName| {
            let definition = run.definition_of(name)?;
            Some((name.clone(), self.versions(&definition)))
        };
        line.chain([agent_profile]).filter_map(versions).collect()
    }

    /// Whether a model of `provider` takes `level`, where `listed` is what its list says of the
    /// model. One whose levels nobody says takes any that its CLI knows.
    fn takes(&self, provider: &ProviderId, listed: Option<&Model>, level: &str) -> bool {
        let says = listed.and_then(|model| model.takes(level));
        says.unwrap_or_else(|| self.host.knows_effort(provider, level))
    }

    /// What is wrong with `text`, a model nobody lists, when the rest after its last `:` was
    /// meant as the effort of a model of `provider`.
    fn no_such_level(&self, provider: &Provider, text: &str) -> Option<Problem> {
        let meant = provider.offered.meant_as_level(text)?;
        let (model, level) = (meant.model, &meant.level);
        if self.takes(&provider.id, Some(model), level) {
            return Some(Problem::of_request(
                EFFORT_IN_THE_MODEL,
                format!(
                    "`{text}` is not a model: `{level}` is an effort of {}.",
                    model.name
                ),
                format!(
                    "Ask for the model `{}` with the effort `{level}`.",
                    meant.model_as_written
                ),
            ));
        }
        let levels = provider.levels_of(Some(model));
        Some(effort_not_offered(&model.name, &levels, level))
    }

    /// [`Self::no_such_level`] for `entry`, which the list of `holder` has. Of its provider and
    /// not of a request: the configuration is what to repair. A level that an entry cannot write
    /// needs an agent profile of its own.
    fn no_such_level_in_a_list(
        &self,
        holder: &AgentName,
        entry: &FallbackModel,
    ) -> Option<Problem> {
        let provider = self.get(&entry.provider)?;
        let problem = self.no_such_level(provider, &entry.model)?;
        Some(Problem {
            kind: ProblemKind::Provider(provider.id.clone()),
            message: format!("{holder} falls back to `{entry}`, and {}", problem.message),
            fix: match problem.rule {
                EFFORT_IN_THE_MODEL => {
                    "Put an agent profile with that model and that effort in the list.".to_owned()
                }
                _ => problem.fix,
            },
            ..problem
        })
    }

    fn ids(&self) -> String {
        let ids: Vec<&str> = self.all.iter().map(|each| each.id.as_str()).collect();
        ids.join(", ")
    }
}

impl Engine {
    /// Each entry of a list of `config` whose level is written wrong, for a check that launches
    /// nothing. A provider that listed no models says nothing of its entries.
    #[must_use]
    pub fn levels_written_wrong(&self, config: &Config) -> Vec<WorkflowDiagnosticView> {
        let providers = self.providers(config);
        let entries = config
            .run
            .agent_profiles
            .iter()
            .flat_map(|(holder, agent_profile)| {
                let models = agent_profile.fallback_models();
                models.map(move |entry| (holder, entry))
            });
        let wrong =
            entries.filter_map(|(holder, entry)| providers.no_such_level_in_a_list(holder, entry));
        wrong
            .map(|problem| WorkflowDiagnosticView {
                rule: problem.rule.to_owned(),
                message: problem.message,
                fix: problem.fix,
                line: None,
                column: None,
                length: None,
            })
            .collect()
    }

    /// The providers `config` can launch, each with the models it offers now.
    pub(crate) fn providers<'a>(&self, config: &'a Config) -> Providers<'a> {
        let host = &config.host;
        let offered = self.offered_models(config);
        Providers::new(host, |id| offered.of(host, id))
    }
}

/// What people ask for in one request, and what it is read against.
pub(crate) struct Asked<'a> {
    pub(crate) picks: &'a [ModelPick],
    /// Every step the run can reach that opens sessions.
    pub(crate) places: &'a [Place],
    pub(crate) config: &'a Config,
    pub(crate) providers: &'a Providers<'a>,
    pub(crate) policy: Option<&'a OrgPolicy>,
}

/// The picks of a request as a run keeps them, or why it cannot.
#[derive(Debug, Default)]
pub(crate) struct ReadPicks {
    pub(crate) picks: Vec<PickedModel>,
    pub(crate) warnings: Vec<String>,
    pub(crate) problems: Vec<Problem>,
}

impl ReadPicks {
    /// Keeps `problem` unless it is said already: a pick for every step meets the same one in
    /// each, with the fix written for the provider of that step.
    fn problem(&mut self, problem: Problem) {
        let said = |known: &Problem| known.rule == problem.rule && known.message == problem.message;
        if !self.problems.iter().any(said) {
            self.problems.push(problem);
        }
    }

    fn warn(&mut self, warning: String) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }
}

/// One session of the run: a seat of one of its steps. Two are the same when their seat is the
/// same one, not one that reads alike.
#[derive(Clone, Copy)]
struct Session<'a> {
    place: &'a Place,
    seat: &'a Seat,
}

impl Session<'_> {
    fn has_reviewed(&self) -> bool {
        self.place.reviewed.contains_key(&self.seat.role)
    }
}

impl PartialEq for Session<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.seat, other.seat)
    }
}

/// Reads the picks of `asked`.
pub(crate) fn read(asked: &Asked<'_>) -> ReadPicks {
    let mut out = ReadPicks::default();
    let mut read: Vec<(&ModelPick, Vec<Session<'_>>)> = Vec::new();
    for pick in asked.picks {
        let same =
            |(other, _): &(&ModelPick, _)| other.step == pick.step && other.role == pick.role;
        if read.iter().any(same) {
            out.problem(Problem::of_request(
                "model_picked_twice",
                format!("Two models are picked for {}.", covered_by(pick)),
                "Keep one.",
            ));
            continue;
        }
        match asked.covered(pick) {
            Ok(sessions) => read.push((pick, sessions)),
            Err(problem) => out.problem(problem),
        }
    }
    let winner = |session: &Session<'_>| {
        let of_session = read.iter().enumerate();
        let naming = of_session.filter(|(_, (_, sessions))| sessions.contains(session));
        naming.max_by_key(|(index, (pick, _))| (closeness(pick, session), Reverse(*index)))
    };
    let mut picks = Vec::new();
    for (index, (pick, sessions)) in read.iter().enumerate() {
        for place in asked.places {
            let Some(distinct) = leaves_alone(pick, place) else {
                continue;
            };
            if place.sessions().any(|session| winner(&session).is_none()) {
                let shared = match distinct {
                    Distinct::Model => "must not share one",
                    Distinct::Provider => "must not share a provider",
                };
                let path = &place.path;
                out.warn(format!(
                    "{path} keeps its own models: its reviewers {shared}."
                ));
            }
        }
        for agent_profile in agent_profiles_of(sessions) {
            let model = match asked.model(pick, agent_profile, &mut out) {
                Ok(model) => model,
                Err(problem) => {
                    out.problem(problem);
                    continue;
                }
            };
            for (entry, covers) in asked.entries(sessions, agent_profile, &model) {
                let wins =
                    |session: &Session<'_>| winner(session).is_some_and(|(of, _)| of == index);
                if covers.iter().any(wins) {
                    picks.push(entry);
                }
            }
        }
    }
    picks.sort_by_key(PickedModel::closeness);
    if let Some(policy) = asked.policy {
        for problem in picks.iter().filter_map(|pick| asked.refused(policy, pick)) {
            out.problem(problem);
        }
    }
    out.picks = picks;
    out
}

/// How a pick names a session of its step, the closest last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Named {
    WithEveryAgentProfile,
    ByAgentProfile,
    /// One reviewer of the several its agent profile gives the step.
    Alone,
}

/// How closely `pick` names `session`: a step deeper in the calls is closer than the call.
fn closeness(pick: &ModelPick, session: &Session<'_>) -> (usize, Named) {
    let depth = pick.step.as_ref().map_or(0, NodePath::depth);
    let named = match &pick.role {
        None => Named::WithEveryAgentProfile,
        Some(name) if name == session.seat.requested() => Named::ByAgentProfile,
        Some(_) => Named::Alone,
    };
    (depth, named)
}

fn covered_by(pick: &ModelPick) -> String {
    match (&pick.step, &pick.role) {
        (Some(step), Some(agent_profile)) => format!("`{agent_profile}` in `{step}`"),
        (Some(step), None) => format!("`{step}`"),
        (None, Some(agent_profile)) => format!("`{agent_profile}`"),
        (None, None) => "every step".to_owned(),
    }
}

/// What the reviewers of `place` must not share, when `pick` would give them all one model and so
/// leaves the step alone.
fn leaves_alone(pick: &ModelPick, place: &Place) -> Option<Distinct> {
    let gives_them_all_one = pick.role.is_none()
        && place.seats.len() > 1
        && pick.step.as_ref() != Some(&place.path)
        && names_step(pick, place);
    place.distinct.filter(|_| gives_them_all_one)
}

/// The agent profiles `sessions` ask for, each once, in the order the run meets them.
fn agent_profiles_of<'a>(sessions: &[Session<'a>]) -> Vec<&'a AgentName> {
    let mut seen = BTreeSet::new();
    let agent_profiles = sessions.iter().map(|session| &session.seat.agent_profile);
    agent_profiles
        .filter(|agent_profile| seen.insert(*agent_profile))
        .collect()
}

impl Place {
    fn sessions(&self) -> impl Iterator<Item = Session<'_>> {
        self.seats.iter().map(|seat| Session { place: self, seat })
    }
}

impl<'a> Asked<'a> {
    fn sessions(&self) -> impl Iterator<Item = Session<'a>> {
        self.places.iter().flat_map(Place::sessions)
    }

    /// The sessions `pick` names that the run still opens.
    fn covered(&self, pick: &ModelPick) -> Result<Vec<Session<'a>>, Problem> {
        let (over, open): (Vec<_>, Vec<_>) =
            (self.named(pick)?.into_iter()).partition(Session::has_reviewed);
        let Some(Session { place, seat }) = over.first().filter(|_| open.is_empty()) else {
            return Ok(open);
        };
        let left = place.sessions().filter(|session| !session.has_reviewed());
        Err(Problem::of_request(
            "review_finished",
            format!(
                "`{}` finished its review in `{}`, and it stays.",
                seat.role, place.path
            ),
            pick_one_of(left.map(|session| session.seat.role.as_str())),
        ))
    }

    fn named(&self, pick: &ModelPick) -> Result<Vec<Session<'a>>, Problem> {
        let in_step = |place: &Place| names_step(pick, place);
        if let (Some(step), false) = (&pick.step, self.places.iter().any(in_step)) {
            let steps = self.places.iter().map(|place| place.path.as_str());
            return Err(Problem::of_request(
                "unknown_node",
                format!("No step `{step}` opens a session in this workflow."),
                pick_one_of(steps),
            ));
        }
        let sessions = || self.sessions().filter(|session| in_step(session.place));
        let Some(name) = &pick.role else {
            return Ok(sessions()
                .filter(|session| leaves_alone(pick, session.place).is_none())
                .collect());
        };
        let on_agent_profile: Vec<_> = sessions()
            .filter(|session| session.seat.requested() == name)
            .collect();
        if !on_agent_profile.is_empty() {
            return Ok(on_agent_profile);
        }
        let Some(step) = &pick.step else {
            let agent_profiles = sessions().map(|session| session.seat.requested().as_str());
            return Err(Problem::of_request(
                "unknown_role",
                format!("No step uses the workflow role `{name}`."),
                pick_one_of(agent_profiles),
            ));
        };
        let one: Vec<_> = sessions()
            .filter(|session| session.seat.role == *name)
            .collect();
        if one.is_empty() {
            let names = sessions().flat_map(|Session { seat, .. }| [seat.requested(), &seat.role]);
            return Err(Problem::of_request(
                "unknown_role",
                format!("Step `{step}` has no agent profile `{name}`."),
                pick_one_of(names.map(AgentName::as_str)),
            ));
        }
        Ok(one)
    }

    /// What a run keeps of a pick of `model` that covers `sessions`, for those on `agent_profile`: one
    /// entry when they are all the sessions the run gives it, else one for each step, or for each
    /// reviewer when a step gives it others. Each with the sessions it covers.
    fn entries(
        &self,
        sessions: &[Session<'a>],
        agent_profile: &AgentName,
        model: &ExactModel,
    ) -> Vec<(PickedModel, Vec<Session<'a>>)> {
        let on_agent_profile = |session: &Session<'_>| session.seat.agent_profile == *agent_profile;
        let covered: Vec<_> = sessions.iter().copied().filter(on_agent_profile).collect();
        let entry = |step: Option<&NodePath>, role: Option<&AgentName>| PickedModel {
            step: step.cloned(),
            agent_profile: agent_profile.clone(),
            role: role.cloned(),
            model: model.clone(),
        };
        let mut all = self.sessions().filter(on_agent_profile);
        if all.all(|session| covered.contains(&session)) {
            return vec![(entry(None, None), covered)];
        }
        let mut entries = Vec::new();
        for place in self.places {
            let in_step = |session: &Session<'_>| place.sessions().any(|its| its == *session);
            let own: Vec<_> = covered.iter().copied().filter(in_step).collect();
            if own.is_empty() {
                continue;
            }
            if own.len() == place.sessions().filter(on_agent_profile).count() {
                entries.push((entry(Some(&place.path), None), own));
                continue;
            }
            for session in own {
                let role = &session.seat.role;
                entries.push((entry(Some(&place.path), Some(role)), vec![session]));
            }
        }
        entries
    }

    /// The version and the effort `pick` stands for in place of `agent_profile`.
    fn model(
        &self,
        pick: &ModelPick,
        agent_profile: &AgentName,
        out: &mut ReadPicks,
    ) -> Result<ExactModel, Problem> {
        let definition = self.config.run.agent_profiles.get(agent_profile);
        let (provider, id, listed) = self.provider_and_id(pick, agent_profile, definition)?;
        if let (None, true) = (listed, provider.lists_models()) {
            out.warn(unlisted_warning(&provider.name, &id));
        }
        let cli = provider.offered.cli;
        let name = listed.map_or_else(|| name_of(cli, &id), |model| model.name.clone());
        let effort = self.effort(pick, definition, provider, &name, listed)?;
        Ok(ExactModel {
            provider: provider.id.clone(),
            cli,
            id,
            name,
            effort,
        })
    }

    fn provider_and_id(
        &self,
        pick: &ModelPick,
        agent_profile: &AgentName,
        definition: Option<&AgentProfile>,
    ) -> Result<(&Provider, String, Option<&Model>), Problem> {
        let text = pick.model.trim();
        if text.is_empty() || text.starts_with(':') {
            return Err(Problem::of_request(
                "model_missing",
                "A pick names no model.",
                "Write the ID of one, or its family.",
            ));
        }
        let own = match definition {
            Some(definition) => Some(definition.provider.clone()),
            None => ProviderId::parse(agent_profile.as_str()).ok(),
        };
        let own = own.and_then(|own| self.providers.get(&own));
        // What a provider runs by default is no model of another one.
        let of_own = own.filter(|_| says_default(text)).map(|own| &own.id);
        if let Some(asked) = pick.provider.as_ref().or(of_own) {
            return self.model_of(asked, text);
        }
        let providers = self.providers.all.iter();
        let listing: Vec<(&Provider, &Model)> = providers
            .filter_map(|provider| Some((provider, provider.listed(text)?)))
            .collect();
        if let [(provider, model)] = listing[..] {
            return Ok((provider, model.id.clone(), Some(model)));
        }
        let of_agent_profile =
            |(provider, _): &&(&Provider, &Model)| own.is_some_and(|own| own.id == provider.id);
        if let Some((provider, model)) = listing.iter().find(of_agent_profile) {
            return Ok((provider, model.id.clone(), Some(model)));
        }
        if let [(first, _), ..] = listing[..] {
            let names: Vec<&str> = listing.iter().map(|(each, _)| each.name.as_str()).collect();
            let all = if names.len() == 2 { "both" } else { "all" };
            return Err(Problem::of_request(
                "model_of_several_providers",
                format!("{} {all} have `{text}`.", listed_with("and", &names)),
                format!("Write the provider: `{}/{text}`.", first.id),
            ));
        }
        let written = text.split_once('/').and_then(|(provider, model)| {
            let provider = ProviderId::parse(provider).ok()?;
            self.is_known(&provider).then_some((provider, model))
        });
        if let Some((provider, model)) = written {
            return self.model_of(&provider, model);
        }
        let mut own_first = own.into_iter().chain(&self.providers.all);
        if let Some(problem) = own_first.find_map(|each| self.providers.no_such_level(each, text)) {
            return Err(problem);
        }
        if let Some(own) = own {
            // The fix below has to be one that is taken.
            self.model_of(&own.id, text)?;
        }
        let own = own.map_or(KnownCli::DEFAULT.profile().id, |own| own.id.as_str());
        Err(Problem::of_request(
            "unknown_model",
            format!("No provider lists `{text}`."),
            format!("To use it anyway, write its provider: `{own}/{text}`."),
        ))
    }

    fn is_known(&self, provider: &ProviderId) -> bool {
        !matches!(
            self.providers.host.resolve_provider_config(provider),
            Err(ProviderLookupError::UnknownProvider(_))
        )
    }

    /// The model `text` names in `provider`, which the request names.
    fn model_of(
        &self,
        provider: &ProviderId,
        text: &str,
    ) -> Result<(&Provider, String, Option<&Model>), Problem> {
        let Some(found) = self.providers.get(provider) else {
            return Err(Problem::of_request(
                "unknown_provider",
                format!("There is no provider `{provider}`."),
                format!("Use one of: {}.", self.providers.ids()),
            ));
        };
        if let Some(model) = found.listed(text) {
            return Ok((found, model.id.clone(), Some(model)));
        }
        if let Some(problem) = self.providers.no_such_level(found, text) {
            return Err(problem);
        }
        if says_default(text) {
            return Err(Problem::of_request(
                MODELS_NOT_LISTED,
                format!("Nothing says which model {} runs by default.", found.name),
                "Pick a version.",
            ));
        }
        let family = found.lacks_the_version_of(text);
        if let (Some(family), false) = (family, found.lists_models()) {
            let known = self
                .config
                .run
                .agent_profiles
                .values()
                .find_map(|agent_profile| {
                    let id = agent_profile.model.as_deref()?;
                    let own = self.providers.get(&agent_profile.provider)?;
                    let of_family = yunta_domain::model::is_of_family(found.offered.cli, id, text);
                    (own.id == found.id && id != text && of_family).then_some(id)
                });
            let example = known.map_or_else(String::new, |id| format!(", for example {id},"));
            return Err(Problem::of_request(
                MODELS_NOT_LISTED,
                newest_unknown(&found.name, &family),
                format!("Pick a version{example} or look for new models and try again."),
            ));
        }
        Ok((found, text.to_owned(), None))
    }

    fn effort(
        &self,
        pick: &ModelPick,
        agent_profile: Option<&AgentProfile>,
        provider: &Provider,
        name: &str,
        listed: Option<&Model>,
    ) -> Result<Option<String>, Problem> {
        let takes = |level: &String| self.providers.takes(&provider.id, listed, level);
        let own = || listed.and_then(|model| model.default_effort.clone());
        let asked = pick.effort.as_deref().map(str::trim).map(str::to_lowercase);
        let Some(level) = asked else {
            let inherited = agent_profile.and_then(|agent_profile| agent_profile.effort.clone());
            return Ok(inherited.filter(takes).or_else(own));
        };
        if level == OWN_EFFORT {
            return Ok(own());
        }
        if takes(&level) {
            return Ok(Some(level));
        }
        Err(effort_not_offered(
            name,
            &provider.levels_of(listed),
            &level,
        ))
    }

    fn refused(&self, policy: &OrgPolicy, pick: &PickedModel) -> Option<Problem> {
        let ExactModel {
            provider, cli, id, ..
        } = &pick.model;
        let refusal = policy.check_provider_and_model(provider.as_str(), *cli, Some(id));
        let (rule, message) = refusal.err()?;
        Some(Problem {
            kind: ProblemKind::Policy,
            rule,
            message,
            fix: POLICY_REFUSAL_FIX.to_owned(),
        })
    }
}

fn names_step(pick: &ModelPick, place: &Place) -> bool {
    pick.step
        .as_ref()
        .is_none_or(|step| place.path == *step || place.path.strip_prefix(step).is_some())
}

/// The refusal of `level` for the model called `name`, which has `levels`. A level whose name is
/// not what a request writes says both.
fn effort_not_offered(name: &str, levels: &[String], level: &str) -> Problem {
    let written = |level: &String| match effort_name(level) {
        name if name.eq_ignore_ascii_case(level) => name,
        name => format!("{name} (`{level}`)"),
    };
    let levels: Vec<String> = levels.iter().map(written).collect();
    let levels: Vec<&str> = levels.iter().map(String::as_str).collect();
    Problem::of_request(
        "effort_not_offered",
        format!("{name} has no {}.", effort_name(level)),
        if levels.is_empty() {
            "It takes no effort level.".to_owned()
        } else {
            format!("Use {}.", listed_with("or", &levels))
        },
    )
}

fn unlisted_warning(provider: &str, id: &str) -> String {
    format!("{provider} does not list `{id}`. Yunta passes it as you wrote it.")
}

fn newest_unknown(provider: &str, family: &str) -> String {
    format!("{provider} has not listed its models, so the newest {family} is not known.")
}

fn pick_one_of<'n>(names: impl Iterator<Item = &'n str>) -> String {
    let mut seen = BTreeSet::new();
    let names: Vec<&str> = names.filter(|name| seen.insert(*name)).collect();
    format!("Pick one of: {}.", names.join(", "))
}

/// `Low, Medium or High`.
fn listed_with(last: &str, words: &[&str]) -> String {
    match words {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first @ .., end] => format!("{} {last} {end}", first.join(", ")),
    }
}

/// The agent profiles the steps in `places` ask for that `config` does not define and people picked a
/// model for in every session: the run defines each one with that model.
pub(crate) fn agent_profiles_picks_define(
    places: &[Place],
    config: &Config,
    models: &RunModels,
) -> Vec<(AgentName, AgentProfile)> {
    let sessions = || places.iter().flat_map(Place::sessions);
    let unknown: BTreeSet<&AgentName> = sessions()
        .map(|session| &session.seat.agent_profile)
        .filter(|agent_profile| !config.run.agent_profiles.contains_key(*agent_profile))
        .collect();
    let defined = |agent_profile: &AgentName| {
        let own = sessions().filter(|session| session.seat.agent_profile == *agent_profile);
        let picked: Option<Vec<&ExactModel>> = own
            .map(|Session { place, seat }| models.picked_for(&place.path, seat))
            .collect();
        let model = picked?.into_iter().next()?;
        let definition = AgentProfile {
            model: Some(model.id.clone()),
            effort: model.effort.clone(),
            ..AgentProfile::new(model.provider.clone())
        };
        Some((agent_profile.clone(), definition))
    };
    unknown.into_iter().filter_map(defined).collect()
}

/// The models of `line` that nobody has a price for, each said once: what they use counts nothing
/// of a limit of cost. A candidate whose version only its session will know says nothing.
pub(crate) fn unpriced_warnings<'c>(
    line: impl IntoIterator<Item = &'c Candidate>,
    providers: &Providers<'_>,
    pricing: &Pricing,
) -> Vec<String> {
    let mut unpriced: Vec<String> = Vec::new();
    for candidate in line {
        let Some(provider) = providers.get(&candidate.provider) else {
            continue;
        };
        let rule = ModelRule::read(candidate.model.as_deref(), &provider.offered);
        let ModelRule::Fixed { id, name } = rule else {
            continue;
        };
        if !unpriced.contains(&name) && !pricing.has_a_price(&id) {
            unpriced.push(name);
        }
    }
    unpriced
        .into_iter()
        .map(|model| {
            format!(
                "{model} has no price, so the cost limit does not count it. Set a price, or a limit in tokens."
            )
        })
        .collect()
}

/// What a person should know of `line`, the candidates `config` puts there, and does not stop a
/// run that launches with them: an effort the model lacks, a model its provider does not list.
/// Each sentence once, whoever it is about. What a person picked is judged as it is read
/// ([`read`]), and what stops a launch is no warning ([`what_stops`]). An effort is judged by the
/// version that launches: a run that goes on keeps the one it fixed, whatever its provider lists
/// since then, and nothing is said of a default that only the session will know.
pub(crate) fn agent_profile_warnings<'c>(
    line: impl IntoIterator<Item = &'c Candidate>,
    config: &Config,
    providers: &Providers<'_>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut warn = |warning: String| {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    };
    for candidate in line {
        let Some(agent_profile) = candidate.definition(config) else {
            continue;
        };
        if level_written_wrong(candidate, providers).is_some() {
            continue;
        }
        // A model takes the level of its agent profile only when it has it, so only a level the list
        // names can be one it lacks.
        let (whose, asked) = match &candidate.origin {
            Origin::Fallback(model) => (format!("`{model}`"), model.level()),
            Origin::Pick | Origin::AgentProfile => (
                config
                    .run
                    .agent_profile_label(&candidate.agent_profile)
                    .to_string(),
                agent_profile.effort.as_deref(),
            ),
        };
        let Some(provider) = providers.get(&agent_profile.provider) else {
            continue;
        };
        if !provider.lists_models() {
            continue;
        }
        let rule = ModelRule::read(agent_profile.model.as_deref(), &provider.offered);
        if provider.offered.today(&rule).is_none() {
            if let ModelRule::Fixed { id, .. } = &rule {
                warn(unlisted_warning(&provider.name, id));
            }
            continue;
        }
        let (Some(asked), Some(model)) = (asked, &candidate.name) else {
            continue;
        };
        let runs = candidate.effort.as_deref();
        if runs == Some(asked) {
            continue;
        }
        let at = runs.map_or_else(|| "its own level".to_owned(), effort_name);
        warn(format!(
            "{whose} asks for {}, which {model} does not have. It runs at {at}.",
            effort_name(asked)
        ));
    }
    warnings
}

/// Why `candidate` cannot launch when it is a model of a list with a level written wrong, which
/// would reach its CLI as part of an ID.
fn level_written_wrong(candidate: &Candidate, providers: &Providers<'_>) -> Option<Problem> {
    let Origin::Fallback(entry) = &candidate.origin else {
        return None;
    };
    providers.no_such_level_in_a_list(&candidate.agent_profile, entry)
}

/// Why `candidate` cannot launch as it is written.
fn stops_a_launch(
    candidate: &Candidate,
    providers: &Providers<'_>,
    policy: Option<&OrgPolicy>,
) -> Option<Problem> {
    let wrong = level_written_wrong(candidate, providers);
    wrong.or_else(|| unknown_version(candidate, providers, policy))
}

/// Why `candidate` cannot launch as its agent profile's rule is written: nothing says which version it
/// stands for, and either its CLI takes only versions, or its provider never listed its models
/// while `policy` allows only some. The policy has nothing to say of that last one yet, so a
/// start is told to get the list ([`launches_judged`]).
fn unknown_version(
    candidate: &Candidate,
    providers: &Providers<'_>,
    policy: Option<&OrgPolicy>,
) -> Option<Problem> {
    if candidate.name.is_some() {
        return None;
    }
    let provider = providers.get(&candidate.provider)?;
    let cli = provider.offered.cli?;
    let text = candidate.model.as_deref();
    let family = text.and_then(|text| provider.lacks_the_version_of(text));
    // The name of a family says no version, and the settings of a machine can give it another
    // model, so not even an entry for the family settles it.
    let limited = |policy: &OrgPolicy| {
        let id = provider.id.as_str();
        let of_model = policy.check_provider_and_model(id, Some(cli), None);
        policy.leaving_out(id, Some(cli)).is_none() && of_model.is_err()
    };
    let takes_the_rule = family.is_none() || cli.profile().takes_families;
    let unlisted = !provider.lists_models();
    if takes_the_rule && !(unlisted && policy.is_some_and(limited)) {
        return None;
    }
    let message = match family {
        Some(family) if unlisted => newest_unknown(&provider.name, &family),
        Some(family) => format!("{} does not list any {family}.", provider.name),
        None => format!(
            "{} has not listed its models, so its default is not known.",
            provider.name
        ),
    };
    Some(Problem {
        kind: ProblemKind::Provider(provider.id.clone()),
        rule: MODELS_NOT_LISTED,
        message,
        fix: "Pick a version, or look for new models and try again.".to_owned(),
    })
}

/// What of `launches` the organization's `policy` can judge: not one that cannot launch as it is
/// written, whose own words say what is wrong with it.
pub(crate) fn launches_judged(
    mut launches: Vec<Candidate>,
    providers: &Providers<'_>,
    policy: &OrgPolicy,
) -> Vec<Candidate> {
    launches.retain(|launch| stops_a_launch(launch, providers, Some(policy)).is_none());
    launches
}

/// The reviewers of a step that asks them to differ, each with what it starts with, or with every
/// model that wrote its review when that one stays.
pub(crate) struct Reviewers<'a> {
    step: &'a NodePath,
    distinct: Distinct,
    starts: Vec<(&'a AgentName, Candidate)>,
}

impl<'a> Reviewers<'a> {
    /// Those of `place`, with what `models` gives each one. `None` when they may be alike.
    pub(crate) fn of(place: &'a Place, config: &Config, models: &RunModels) -> Option<Self> {
        let start = |seat: &'a Seat| {
            let start = models.start(&config.run, place.loads, &place.path, seat);
            let Some(start) = start else {
                return Vec::new();
            };
            let Some(ran) = place.reviewed.get(&seat.role) else {
                return vec![(&seat.role, start)];
            };
            let ran = ran.iter().map(|ran| Candidate {
                provider: ran.provider.clone(),
                model: Some(ran.id.clone()),
                name: Some(ran.name.clone()),
                ..start.clone()
            });
            ran.map(|ran| (&seat.role, ran)).collect()
        };
        Some(Self {
            step: &place.path,
            distinct: place.distinct?,
            starts: place.seats.iter().flat_map(start).collect(),
        })
    }

    /// Why they cannot run beside each other: two share what the step says they must not, or
    /// nothing says what one of them is.
    pub(crate) fn alike(&self, host: &HostConfig) -> Option<Problem> {
        let step = self.step;
        let (asked, both) = match self.distinct {
            Distinct::Provider => ("different providers", "run on"),
            Distinct::Model => ("different models", "use"),
        };
        let mut seen: Vec<(&AgentName, Option<KnownCli>, String)> = Vec::new();
        for (role, candidate) in &self.starts {
            let Some((id, name)) = self.identity(candidate, host) else {
                return Some(Problem::of_request(
                    "reviewer_model_unknown",
                    format!(
                        "Nothing says which model {role} would use in {step}, and this step asks for {asked}."
                    ),
                    "Pick a model for it.",
                ));
            };
            let cli = host.cli_of(&candidate.provider);
            let shares = |(_, its_cli, its): &&(_, Option<KnownCli>, String)| match self.distinct {
                Distinct::Provider => *its == id,
                Distinct::Model => is_one_model((*its_cli, its), (cli, &id)),
            };
            let mut others = seen.iter().filter(|(other, ..)| other != role);
            if let Some((other, ..)) = others.find(shares) {
                return Some(Problem::of_request(
                    match self.distinct {
                        Distinct::Provider => "reviewers_share_provider",
                        Distinct::Model => "reviewers_share_model",
                    },
                    format!(
                        "{other} and {role} would both {both} {name} in {step}, and this step asks for {asked}."
                    ),
                    "Pick another model for one of them.",
                ));
            }
            seen.push((role, cli, id));
        }
        None
    }

    /// What must differ of `candidate`, and what people call it. Two profiles of one CLI are one
    /// provider.
    fn identity(&self, candidate: &Candidate, host: &HostConfig) -> Option<(String, String)> {
        let cli = host.cli_of(&candidate.provider);
        match self.distinct {
            Distinct::Provider => Some(match cli.map(KnownCli::profile) {
                Some(profile) => (profile.id.to_owned(), profile.name.to_owned()),
                None => {
                    let id = host.launches_as(&candidate.provider).to_string();
                    (id.clone(), id)
                }
            }),
            Distinct::Model => {
                let id = candidate.model.clone()?;
                let name = candidate.name.clone().unwrap_or_else(|| name_of(cli, &id));
                Some((id, name))
            }
        }
    }
}

/// What the start of one request goes with.
pub(crate) struct StartModels {
    /// The configuration the run freezes: the one in force, and the agent profiles only picks define.
    pub(crate) config: Config,
    pub(crate) models: RunModels,
    pub(crate) warnings: Vec<String>,
    pub(crate) problems: Vec<Problem>,
}

/// The models of a start that asks for `asked`.
pub(crate) fn of_a_start(asked: &Asked<'_>) -> StartModels {
    let ReadPicks {
        picks,
        warnings,
        problems,
    } = read(asked);
    let picked = RunModels {
        picks,
        ..RunModels::default()
    };
    let mut config = asked.config.clone();
    let definitions = agent_profiles_picks_define(asked.places, &config, &picked);
    config.run.agent_profiles.extend(definitions);
    StartModels {
        models: asked.providers.fixed(&config, picked.picks),
        config,
        warnings,
        problems,
    }
}

/// Why `launches` and the reviewers of `places` cannot go with `models`: a version nothing says,
/// a level written wrong in a list, or reviewers that would be alike. Not why a provider cannot
/// launch, which its launch says.
///
/// A start asks it of everything the run reaches, and a live run of what a person gives it
/// (`Engine::check_to_go_on`).
pub(crate) fn what_stops<'c>(
    launches: impl IntoIterator<Item = &'c Candidate>,
    places: &[Place],
    config: &Config,
    models: &RunModels,
    providers: &Providers<'_>,
    policy: Option<&OrgPolicy>,
) -> Vec<Problem> {
    let mut problems: Vec<Problem> = Vec::new();
    let launches = launches.into_iter();
    for problem in launches.filter_map(|launch| stops_a_launch(launch, providers, policy)) {
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    }
    let alike = |place: &Place| Reviewers::of(place, config, models)?.alike(&config.host);
    problems.extend(places.iter().filter_map(alike));
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    use yunta_domain::config::{parse_config, ConfigScope, LoadsPolicy};
    use yunta_domain::model::{models, ListedModel};

    const CONFIG: &str = r#"
version: 1
agent_profiles:
  builder: {provider: claude, model: opus, effort: high, fallback: [backup]}
  backup: {provider: codex, model: gpt-6.3-astra}
  reviewer: {provider: claude, model: opus}
  reviewer-alt: {provider: antigravity}
  triage: {provider: claude, model: haiku, effort: max}
"#;

    fn config(yaml: &str) -> Config {
        parse_config(yaml, ConfigScope::Project).unwrap().config
    }

    fn listed(id: &str, efforts: &[&str], default_effort: Option<&str>) -> ListedModel {
        ListedModel {
            id: id.to_owned(),
            efforts: Some(efforts.iter().map(ToString::to_string).collect()),
            default_effort: default_effort.map(str::to_owned),
            ..ListedModel::default()
        }
    }

    /// Claude Code and Antigravity gave a list that shares one ID. Codex gave none.
    fn offered(provider: &ProviderId) -> ProviderModels {
        const FIVE: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
        const THREE: [&str; 3] = ["low", "medium", "high"];
        let (cli, default_model, list) = match provider.as_str() {
            "claude" => (
                KnownCli::Claude,
                Some("claude-opus-5-6"),
                vec![
                    listed("claude-opus-5-6", &FIVE, Some("high")),
                    listed("claude-opus-5-5", &FIVE, Some("high")),
                    listed("claude-haiku-5-5", &THREE, Some("high")),
                    listed("claude-haiku-4-5", &[], None),
                ],
            ),
            "antigravity" => (
                KnownCli::Antigravity,
                None,
                vec![
                    listed("gemini-carbon", &THREE, Some("medium")),
                    listed("claude-opus-5-5", &THREE, None),
                ],
            ),
            _ => return ProviderModels::default(),
        };
        ProviderModels {
            cli: Some(cli),
            default_model: default_model.map(str::to_owned),
            models: models(Some(cli), list),
        }
    }

    fn name(text: &str) -> AgentName {
        AgentName::parse(text).unwrap()
    }

    fn step(path: &str) -> NodePath {
        NodePath::parse(path).unwrap()
    }

    fn place(path: &str, agent_profiles: &[&str], distinct: Option<Distinct>) -> Place {
        let repeated =
            agent_profiles.len() > 1 && agent_profiles.iter().collect::<BTreeSet<_>>().len() == 1;
        let seat = |(at, agent_profile): (usize, &&str)| Seat {
            binding: None,
            role: name(&if repeated {
                format!("review-{}", at + 1)
            } else {
                (*agent_profile).to_owned()
            }),
            agent_profile: name(agent_profile),
        };
        Place {
            path: step(path),
            loads: LoadsPolicy::Run,
            seats: agent_profiles.iter().enumerate().map(seat).collect(),
            distinct,
            reviewed: BTreeMap::new(),
        }
    }

    /// `triage`, then `fix` (a call that builds and reviews), then two pairs of reviewers.
    fn places() -> Vec<Place> {
        vec![
            place("sort", &["triage"], None),
            place(
                "review",
                &["reviewer", "reviewer-alt"],
                Some(Distinct::Model),
            ),
            place("second-look", &["reviewer", "reviewer"], None),
            place("fix/implement", &["builder"], None),
            place("fix/polish", &["builder"], None),
        ]
    }

    fn reading(config: &Config, picks: &[&str], policy: Option<&OrgPolicy>) -> ReadPicks {
        let picks: Vec<ModelPick> = picks.iter().map(|text| text.parse().unwrap()).collect();
        reading_picks(config, &picks, policy)
    }

    fn reading_picks(
        config: &Config,
        picks: &[ModelPick],
        policy: Option<&OrgPolicy>,
    ) -> ReadPicks {
        read(&Asked {
            picks,
            places: &places(),
            config,
            providers: &Providers::new(&config.host, offered),
            policy,
        })
    }

    /// The entries a run keeps, as `agent profile/role@step: provider model`.
    fn kept(picks: &[&str]) -> Vec<String> {
        let read = reading(&config(CONFIG), picks, None);
        assert_eq!(read.problems, []);
        let entry = |pick: &PickedModel| {
            let role = pick.role.as_ref().map(|role| format!("/{role}"));
            let step = pick.step.as_ref().map(|step| format!("@{step}"));
            format!(
                "{}{}{}: {} {}",
                pick.agent_profile,
                role.unwrap_or_default(),
                step.unwrap_or_default(),
                pick.model.provider,
                pick.model
            )
        };
        read.picks.iter().map(entry).collect()
    }

    fn problem(picks: &[&str]) -> (String, String) {
        let read = reading(&config(CONFIG), picks, None);
        assert_eq!(read.problems.len(), 1, "{:?}", read.problems);
        let problem = &read.problems[0];
        assert_eq!(problem.refusal().problem, problem.message);
        assert_eq!(problem.refusal().fix.as_deref(), Some(problem.fix.as_str()));
        (problem.message.clone(), problem.fix.clone())
    }

    #[test]
    fn a_pick_of_every_step_leaves_alone_reviewers_that_must_differ() {
        let picks = ["claude/claude-opus-5-5"];
        assert_eq!(
            kept(&picks),
            [
                "triage: claude Opus 5.5 · Max",
                "builder: claude Opus 5.5 · High",
                "reviewer@second-look: claude Opus 5.5 · High",
            ]
        );
        let read = reading(&config(CONFIG), &picks, None);
        assert_eq!(
            read.warnings,
            ["review keeps its own models: its reviewers must not share one."]
        );
        let closer = [
            "claude/claude-opus-5-5",
            "review@reviewer=opus",
            "review@reviewer-alt=gemini-carbon",
        ];
        assert_eq!(reading(&config(CONFIG), &closer, None).warnings, [""; 0]);
    }

    #[test]
    fn a_pick_covers_the_sessions_it_names_and_the_closest_one_wins() {
        let builder = "builder: claude Opus 5.6 · High";
        assert_eq!(kept(&["@builder=opus"]), [builder]);
        assert_eq!(kept(&["fix=opus"]), [builder], "a call covers its steps");
        assert_eq!(
            kept(&["fix/implement=opus"]),
            ["builder@fix/implement: claude Opus 5.6 · High"]
        );
        assert_eq!(
            kept(&["review@reviewer=opus"]),
            ["reviewer@review: claude Opus 5.6 · High"]
        );
        assert_eq!(
            kept(&["second-look@review-2=opus"]),
            ["reviewer/review-2@second-look: claude Opus 5.6 · High"]
        );
        assert_eq!(
            kept(&[
                "fix/polish=haiku",
                "fix=claude/claude-opus-5-5",
                "gemini-carbon",
                "second-look@review-1=opus",
                "second-look=claude/claude-opus-5-5",
            ]),
            [
                "builder: claude Opus 5.5 · High",
                "triage: antigravity Gemini Carbon · Medium",
                "builder@fix/polish: claude Haiku 5.5 · High",
                "reviewer@second-look: claude Opus 5.5 · High",
                "reviewer/review-1@second-look: claude Opus 5.6 · High",
            ]
        );
        let mut of_the_step = ["second-look@reviewer=opus", "second-look@review-2=haiku"];
        for _ in 0..2 {
            assert_eq!(
                kept(&of_the_step),
                [
                    "reviewer@second-look: claude Opus 5.6 · High",
                    "reviewer/review-2@second-look: claude Haiku 5.5 · High",
                ],
                "{of_the_step:?}"
            );
            of_the_step.reverse();
        }
    }

    #[test]
    fn the_model_of_a_pick_is_the_one_its_provider_lists() {
        for (asked, model) in [
            ("claude-opus-5-6", "claude Opus 5.6 · High"),
            ("opus", "claude Opus 5.6 · High"),
            ("claude-opus-5-5", "claude Opus 5.5 · High"),
            (
                "antigravity/claude-opus-5-5",
                "antigravity Claude Opus 5.5 · High",
            ),
            ("codex/gpt-6.3-astra", "codex GPT 6.3 Astra · High"),
        ] {
            assert_eq!(
                kept(&[&format!("@builder={asked}")]),
                [format!("builder: {model}")],
                "{asked}"
            );
        }
        let picks = ["@builder=claude/claude-opus-6-0"];
        assert_eq!(kept(&picks), ["builder: claude Opus 6.0 · High"]);
        assert_eq!(
            reading(&config(CONFIG), &picks, None).warnings,
            ["Claude Code does not list `claude-opus-6-0`. Yunta passes it as you wrote it."]
        );
    }

    #[test]
    fn the_effort_of_a_pick_is_the_one_asked_for_or_the_agent_profile_s_or_the_model_s() {
        for (asked, model) in [
            ("@triage=opus", "triage: claude Opus 5.6 · Max"),
            ("@triage=haiku", "triage: claude Haiku 5.5 · High"),
            ("@builder=opus:default", "builder: claude Opus 5.6 · High"),
            (
                "@builder=opus:xhigh",
                "builder: claude Opus 5.6 · Extra high",
            ),
            (
                "@builder=opus:adaptive",
                "builder: claude Opus 5.6 · Adaptive",
            ),
            ("@builder=claude-haiku-4-5", "builder: claude Haiku 4.5"),
            (
                "@builder=codex/gpt-6.3-astra:ultra",
                "builder: codex GPT 6.3 Astra · Ultra",
            ),
            (
                "@builder=codex/gpt-6.3-astra:default",
                "builder: codex GPT 6.3 Astra",
            ),
        ] {
            assert_eq!(kept(&[asked]), [model], "{asked}");
        }
        assert_eq!(
            problem(&["@builder=gemini-carbon:max"]),
            (
                "Gemini Carbon has no Max.".to_owned(),
                "Use Low, Medium or High.".to_owned()
            )
        );
        assert_eq!(
            problem(&["@builder=claude-haiku-4-5:low"]),
            (
                "Haiku 4.5 has no Low.".to_owned(),
                "It takes no effort level.".to_owned()
            )
        );
        assert_eq!(
            problem(&["@builder=claude/claude-opus-7-0:ultra"]),
            (
                "Opus 7.0 has no Ultra.".to_owned(),
                "Use Low, Medium, High, Extra high (`xhigh`) or Max.".to_owned()
            )
        );
    }

    /// A level written wrong never reaches a CLI as part of an ID, and the ID of an agent whose
    /// levels nobody says is never taken for one.
    #[test]
    fn what_follows_a_listed_model_is_its_effort() {
        for (picked, message, fix) in [
            (
                "opus:hgih",
                "Opus 5.6 has no Hgih.",
                "Use Low, Medium, High, Extra high (`xhigh`) or Max.",
            ),
            (
                "claude/claude-opus-5-5:hgih",
                "Opus 5.5 has no Hgih.",
                "Use Low, Medium, High, Extra high (`xhigh`) or Max.",
            ),
            (
                "claude-haiku-4-5:hgih",
                "Haiku 4.5 has no Hgih.",
                "It takes no effort level.",
            ),
        ] {
            let said = problem(&[picked]);
            assert_eq!((said.0.as_str(), said.1.as_str()), (message, fix));
        }
        let local = config(
            "version: 1\nproviders: {local: {acp: [local-agent]}}\nagent_profiles: {builder: {provider: local}}\n",
        );
        let of_request = |model: &str, efforts: Option<Vec<String>>| {
            let agent = ListedModel {
                id: "llama3".to_owned(),
                efforts,
                ..ListedModel::default()
            };
            let lists = |provider: &ProviderId| match provider.as_str() {
                "local" => ProviderModels {
                    models: models(None, vec![agent.clone()]),
                    ..ProviderModels::default()
                },
                _ => offered(provider),
            };
            let pick = ModelPick {
                role: Some(name("builder")),
                model: model.to_owned(),
                ..ModelPick::default()
            };
            let provider = model
                .starts_with("llama3")
                .then(|| ProviderId::parse("local"));
            let read = read(&Asked {
                picks: &[ModelPick {
                    provider: provider.transpose().unwrap(),
                    ..pick
                }],
                places: &places(),
                config: &local,
                providers: &Providers::new(&local.host, lists),
                policy: None,
            });
            let said = read.problems.iter().map(|problem| {
                let r = problem.refusal();
                let r = r.into_inner();
                match r.fix {
                    Some(fix) => format!("{} {fix}", r.problem),
                    None => r.problem,
                }
            });
            let kept = read.picks.iter().map(|pick| pick.model.id.clone());
            said.chain(kept).collect::<Vec<_>>()
        };
        assert_eq!(of_request("llama3:8b", None), ["llama3:8b"]);
        assert_eq!(
            of_request("llama3:8b", Some(vec!["low".to_owned()])),
            ["llama3 has no 8b. Use Low."]
        );
        assert_eq!(
            of_request("opus:High", None),
            ["`opus:High` is not a model: `high` is an effort of Opus 5.6. Ask for the model `opus` with the effort `high`."]
        );
    }

    /// An entry of a list writes the levels a CLI of Yunta has, and no other: the level that only
    /// an agent of the configuration knows goes in an agent profile.
    #[test]
    fn a_level_an_entry_cannot_write_goes_in_an_agent_profile() {
        let config = config(
            "version: 1\nproviders: {local: {acp: [local-agent]}}\nagent_profiles: {builder: {provider: claude, fallback: [\"local/llama3:turbo\", \"local/llama3:trubo\"]}}\n",
        );
        let agent = ListedModel {
            id: "llama3".to_owned(),
            efforts: Some(vec!["turbo".to_owned()]),
            ..ListedModel::default()
        };
        let providers = Providers::new(&config.host, |_| ProviderModels {
            models: models(None, vec![agent.clone()]),
            ..ProviderModels::default()
        });
        let holder = name("builder");
        let entries = config.run.agent_profiles[&holder].fallback_models();
        let wrong = entries.filter_map(|entry| providers.no_such_level_in_a_list(&holder, entry));
        let said: Vec<_> = wrong
            .map(|problem| (problem.message, problem.fix))
            .collect();
        let said: Vec<_> = said
            .iter()
            .map(|(message, fix)| (message.as_str(), fix.as_str()))
            .collect();
        assert_eq!(
            said,
            [
                (
                    "builder falls back to `local/llama3:turbo`, and `llama3:turbo` is not a \
                     model: `turbo` is an effort of llama3.",
                    "Put an agent profile with that model and that effort in the list."
                ),
                (
                    "builder falls back to `local/llama3:trubo`, and llama3 has no Trubo.",
                    "Use Turbo."
                ),
            ]
        );
    }

    #[test]
    fn a_pick_that_names_nothing_says_what_it_can_name() {
        for (picks, message, fix) in [
            (
                &["x=opus"][..],
                "No step `x` opens a session in this workflow.",
                "Pick one of: sort, review, second-look, fix/implement, fix/polish.",
            ),
            (
                &["second-look@x=opus"],
                "Step `second-look` has no agent profile `x`.",
                "Pick one of: reviewer, review-1, review-2.",
            ),
            (
                &["@x=opus"],
                "No step uses the workflow role `x`.",
                "Pick one of: triage, reviewer, reviewer-alt, builder.",
            ),
            (
                &["sort=opus", "sort=haiku"],
                "Two models are picked for `sort`.",
                "Keep one.",
            ),
            (
                &["@builder=x/opus"],
                "There is no provider `x`.",
                "Use one of: claude, codex, antigravity.",
            ),
            (
                &["@builder=opsu"],
                "No provider lists `opsu`.",
                "To use it anyway, write its provider: `claude/opsu`.",
            ),
            (
                &["@builder=codex/gpt-astra"],
                "Codex has not listed its models, so the newest GPT Astra is not known.",
                "Pick a version, for example gpt-6.3-astra, or look for new models and try again.",
            ),
            (
                &["@builder=codex/gpt-nova"],
                "Codex has not listed its models, so the newest GPT Nova is not known.",
                "Pick a version or look for new models and try again.",
            ),
        ] {
            let said = problem(picks);
            assert_eq!((said.0.as_str(), said.1.as_str()), (message, fix));
        }
        let several = config(
            "version: 1\nagent_profiles: {triage: {provider: codex}, builder: {provider: claude}, reviewer: {provider: claude}}\n",
        );
        let read = reading(&several, &["claude-opus-5-5"], None);
        let said: Vec<_> = (read.problems.iter())
            .map(|problem| (problem.message.as_str(), problem.fix.as_str()))
            .collect();
        assert_eq!(
            said,
            [(
                "Claude Code and Antigravity both have `claude-opus-5-5`.",
                "Write the provider: `claude/claude-opus-5-5`."
            )],
            "the agent profiles that run on one of them keep it"
        );
        let unlisted = reading(&several, &["@triage=gpt-nova"], None);
        let said = unlisted.problems.iter().map(|problem| &problem.message);
        assert_eq!(
            said.collect::<Vec<_>>(),
            ["Codex has not listed its models, so the newest GPT Nova is not known."],
            "writing the provider would meet this same answer"
        );
    }

    /// The command line cannot write such a pick, and a request can. Its rule is its own, because
    /// a new list gets a model nobody lists and never this one.
    #[test]
    fn a_pick_that_names_no_model_is_refused() {
        for (provider, model) in [
            (None, ""),
            (None, " "),
            (Some("claude"), ""),
            (Some("claude"), ":high"),
        ] {
            let pick = ModelPick {
                provider: provider.map(|id| ProviderId::parse(id).unwrap()),
                model: model.to_owned(),
                ..ModelPick::default()
            };
            let read = reading_picks(&config(CONFIG), &[pick], None);
            let rules: Vec<_> = read.problems.iter().map(|problem| problem.rule).collect();
            assert_eq!(rules, ["model_missing"], "{provider:?} {model:?}");
        }
    }

    #[test]
    fn a_model_nobody_lists_is_said_once_for_steps_of_several_providers() {
        let read = reading(&config(CONFIG), &["opsu"], None);
        let said: Vec<_> = (read.problems.iter())
            .map(|problem| (problem.message.as_str(), problem.fix.as_str()))
            .collect();
        assert_eq!(
            said,
            [(
                "No provider lists `opsu`.",
                "To use it anyway, write its provider: `claude/opsu`."
            )]
        );
    }

    #[test]
    fn every_problem_of_a_request_is_said() {
        let policy = OrgPolicy {
            models_allow: vec!["haiku".to_owned()],
            ..OrgPolicy::default()
        };
        let picks = ["x=opus", "@builder=opus", "@triage=gemini-carbon:max"];
        let read = reading(&config(CONFIG), &picks, Some(&policy));
        let rules: Vec<_> = (read.problems.iter())
            .map(|problem| (problem.rule, problem.kind.clone()))
            .collect();
        assert_eq!(
            rules,
            [
                ("unknown_node", ProblemKind::Request),
                ("effort_not_offered", ProblemKind::Request),
                ("policy_model_denied", ProblemKind::Policy),
            ]
        );
    }

    #[test]
    fn an_agent_profile_nobody_defines_gets_the_model_picked_for_all_its_sessions() {
        let bare = config("version: 1\nagent_profiles: {builder: {provider: claude}}\n");
        let defined = |picks: &[&str]| -> Vec<String> {
            let read = reading(&bare, picks, None);
            assert_eq!(read.problems, []);
            let providers = Providers::new(&bare.host, offered);
            let models = providers.fixed(&bare, read.picks);
            let definitions = agent_profiles_picks_define(&places(), &bare, &models);
            let say = |(name, agent_profile): &(AgentName, AgentProfile)| {
                let effort = agent_profile.effort.as_deref().unwrap_or("none");
                format!(
                    "{name}: {} {} {effort}",
                    agent_profile.provider,
                    agent_profile.model.as_deref().unwrap()
                )
            };
            definitions.iter().map(say).collect()
        };
        assert_eq!(
            defined(&["@triage=haiku", "review@reviewer=opus"]),
            ["triage: claude claude-haiku-5-5 high"],
            "one of the reviewer's sessions still asks for an agent profile nobody defines"
        );
        assert_eq!(
            defined(&["@reviewer=opus:max"]),
            ["reviewer: claude claude-opus-5-6 max"]
        );
    }

    #[test]
    fn an_agent_profile_whose_model_lacks_its_effort_or_its_list_is_a_warning() {
        let warnings = |yaml: &str, agent_profile: &str| {
            let config = config(yaml);
            let providers = Providers::new(&config.host, offered);
            let models = providers.fixed(&config, Vec::new());
            let line = models.line_of_an_agent_profile(
                &config,
                config.run.default_loads,
                &name(agent_profile),
            );
            agent_profile_warnings(&line, &config, &providers)
        };
        assert_eq!(
            warnings(CONFIG, "triage"),
            ["triage asks for Max, which Haiku 5.5 does not have. It runs at High."]
        );
        assert_eq!(warnings(CONFIG, "builder"), [""; 0]);
        let odd = r#"
version: 1
agent_profiles:
  small: {provider: claude, model: claude-haiku-4-5, effort: low, fallback: [own]}
  own: {provider: claude, model: claude-opus-7-0, effort: low}
"#;
        assert_eq!(
            warnings(odd, "small"),
            [
                "small asks for Low, which Haiku 4.5 does not have. It runs at its own level.",
                "Claude Code does not list `claude-opus-7-0`. Yunta passes it as you wrote it.",
            ]
        );
        let models = r#"
version: 1
agent_profiles:
  small:
    provider: claude
    model: opus
    effort: max
    fallback:
      - claude/claude-haiku-4-5
      - claude/haiku:max
      - claude/opus:default
      - claude/claude-opus-7-0
      - claude/opus:hihg
"#;
        assert_eq!(
            warnings(models, "small"),
            [
                "`claude/haiku:max` asks for Max, which Haiku 5.5 does not have. It runs at High.",
                "Claude Code does not list `claude-opus-7-0`. Yunta passes it as you wrote it.",
            ],
            "a level it takes from its agent profile and its own are no mistake of the list, and one \
             written wrong is refused"
        );
    }

    /// A run that goes on launches the version and the level it fixed, whatever its provider lists
    /// since then.
    #[test]
    fn a_warning_is_of_the_version_that_launches() {
        let config = config(
            "version: 1\nagent_profiles: {builder: {provider: claude, model: opus, effort: high}}\n",
        );
        let models_then = Providers::new(&config.host, offered).fixed(&config, Vec::new());
        let loads = config.run.default_loads;
        let line = models_then.line_of_an_agent_profile(&config, loads, &name("builder"));
        let cli = Some(KnownCli::Claude);
        for since in ["claude-opus-5-7", "claude-opus-5-6"] {
            let now = |_: &ProviderId| ProviderModels {
                cli,
                default_model: None,
                models: models(cli, vec![listed(since, &["low", "medium"], None)]),
            };
            let providers = Providers::new(&config.host, now);
            let said = agent_profile_warnings(&line, &config, &providers);
            assert_eq!(said, [""; 0], "{since}");
        }
    }

    /// The default of a provider is another one in a session that loads otherwise, and nobody knows
    /// it before that session opens.
    #[test]
    fn nothing_is_said_of_a_default_that_only_the_session_will_know() {
        let config =
            config("version: 1\nagent_profiles: {builder: {provider: claude, effort: max}}\n");
        let cli = Some(KnownCli::Claude);
        let lists = |_: &ProviderId| ProviderModels {
            cli,
            default_model: Some("claude-haiku-5-5".to_owned()),
            models: models(
                cli,
                vec![listed("claude-haiku-5-5", &["high"], Some("high"))],
            ),
        };
        let providers = Providers::new(&config.host, lists);
        let fixed = providers.fixed(&config, Vec::new());
        let warnings = |loads| {
            let line = fixed.line_of_an_agent_profile(&config, loads, &name("builder"));
            agent_profile_warnings(&line, &config, &providers)
        };
        assert_eq!(config.run.default_loads, LoadsPolicy::Run);
        assert_eq!(
            warnings(LoadsPolicy::Run),
            ["builder asks for Max, which Haiku 5.5 does not have. It runs at High."]
        );
        assert_eq!(warnings(LoadsPolicy::Person), [""; 0]);
    }

    /// Two agent profiles can ask for the same model, and the sentence about it names neither.
    #[test]
    fn a_warning_is_said_once() {
        let config = config(
            "version: 1\nagent_profiles:\n  builder: {provider: claude, model: claude-opus-7-0}\n  reviewer: {provider: claude, model: claude-opus-7-0}\n",
        );
        let providers = Providers::new(&config.host, offered);
        let models = providers.fixed(&config, Vec::new());
        let loads = config.run.default_loads;
        let line =
            |agent_profile| models.line_of_an_agent_profile(&config, loads, &name(agent_profile));
        let launches = [line("builder"), line("reviewer")].concat();
        assert_eq!(
            agent_profile_warnings(&launches, &config, &providers),
            ["Claude Code does not list `claude-opus-7-0`. Yunta passes it as you wrote it."]
        );
    }

    #[test]
    fn a_family_nothing_lists_launches_only_on_a_cli_that_takes_families() {
        let config = config(
            "version: 1\nagent_profiles:\n  a: {provider: codex, model: gpt-astra}\n  b: {provider: antigravity, model: gemini-flash}\n  c: {provider: claude, model: opus}\n",
        );
        let said = |agent_profile: &str, lists: bool| {
            let nothing = |_: &ProviderId| ProviderModels::default();
            let providers = if lists {
                Providers::new(&config.host, offered)
            } else {
                Providers::new(&config.host, nothing)
            };
            let models = providers.fixed(&config, Vec::new());
            let line = models.line_of_an_agent_profile(
                &config,
                config.run.default_loads,
                &name(agent_profile),
            );
            unknown_version(&line[0], &providers, None).map(|problem| problem.message)
        };
        assert_eq!(
            said("a", false).as_deref(),
            Some("Codex has not listed its models, so the newest GPT Astra is not known.")
        );
        assert_eq!(
            said("b", true).as_deref(),
            Some("Antigravity does not list any Gemini Flash.")
        );
        assert_eq!(said("c", false), None);
        assert_eq!(said("c", true), None);
    }

    /// Where the organization allows only some versions, a rule nobody listed a version for
    /// cannot be judged yet, not even by an entry for its family: the settings of a machine can
    /// give that name another model. An ID can be, and so can a provider the organization leaves
    /// out.
    #[test]
    fn a_limited_rule_waits_for_the_list_that_says_its_version() {
        let config = config(
            "version: 1\nagent_profiles:\n  latest: {provider: claude, model: opus}\n  own: {provider: claude}\n  fixed: {provider: claude, model: claude-opus-5-6}\n",
        );
        for (allowed, agent_profile, listed, waits) in [
            ("claude-opus-5-5", "latest", false, true),
            ("claude-opus-5-5", "own", false, true),
            ("claude-opus-5-5", "latest", true, false),
            ("claude-opus-5-5", "own", true, false),
            ("claude-opus-5-5", "fixed", false, false),
            ("opus", "latest", false, true),
            ("opus", "latest", true, false),
            ("claude/*", "latest", false, false),
            ("claude/*", "own", false, false),
            ("codex/*", "latest", false, false),
        ] {
            let policy = OrgPolicy {
                models_allow: vec![allowed.to_owned()],
                ..OrgPolicy::default()
            };
            let list = |provider: &ProviderId| match listed {
                true => offered(provider),
                false => ProviderModels::default(),
            };
            let providers = Providers::new(&config.host, list);
            let models = providers.fixed(&config, Vec::new());
            let line = models.line_of_an_agent_profile(
                &config,
                config.run.default_loads,
                &name(agent_profile),
            );
            let problem = unknown_version(&line[0], &providers, Some(&policy));
            let rule = problem.map(|problem| problem.rule);
            let expected = waits.then_some("models_not_listed");
            assert_eq!(
                rule, expected,
                "{allowed} for {agent_profile}, listed {listed}"
            );
            let judged = launches_judged(line, &providers, &policy);
            assert_eq!(judged.is_empty(), waits, "{allowed} for {agent_profile}");
        }
    }

    #[test]
    fn reviewers_that_must_differ_are_named_with_what_they_share() {
        let config = config(CONFIG);
        let providers = Providers::new(&config.host, offered);
        let shared = |distinct, picks: &[&str]| -> Vec<String> {
            let read = reading(&config, picks, None);
            assert_eq!(read.problems, []);
            let mut places = places();
            places[1].distinct = Some(distinct);
            let models = providers.fixed(&config, read.picks);
            let found = what_stops([], &places, &config, &models, &providers, None);
            assert!(found
                .iter()
                .all(|problem| problem.kind == ProblemKind::Request));
            found.into_iter().map(|problem| problem.message).collect()
        };
        assert_eq!(
            shared(Distinct::Model, &["review@reviewer-alt=opus"]),
            ["reviewer and reviewer-alt would both use Opus 5.6 in review, and this step asks for different models."]
        );
        assert_eq!(
            shared(Distinct::Provider, &["review@reviewer-alt=haiku"]),
            ["reviewer and reviewer-alt would both run on Claude Code in review, and this step asks for different providers."]
        );
        assert_eq!(
            shared(Distinct::Model, &[]),
            ["Nothing says which model reviewer-alt would use in review, and this step asks for different models."]
        );
        assert_eq!(shared(Distinct::Provider, &[]), [""; 0]);
        assert_eq!(
            shared(Distinct::Model, &["review@reviewer-alt=haiku"]),
            [""; 0]
        );
    }
}
