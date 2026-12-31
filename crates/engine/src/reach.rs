//! The workflows a run reaches through its calls, and the sessions their steps open.
//!
//! A preflight, a start and the checks of a live run walk the same graph here, so what one of
//! them asks about a step the others ask too. The walk visits a called workflow once for each
//! depth, unless the request or the run says something of one path to it (an agent profile, a picked
//! model, a taken seat, the workflow a call recorded): that path is walked on its own.
//! [`ReachedWorkflows::places`] is the walk path by path, for whoever names a step.
//!
//! [`seats`] is the one answer to who has the seat of a step. The launch, the checks and every
//! view ask it, so what a person sees in a step is what starts there.
//!
//! [`ReachedWorkflows::sessions`] is what every check of a launch reads: the models each session
//! can launch with, a person's picks and the agent profiles' fallbacks included. A check that read
//! `agent_profiles:` by itself would judge an agent profile no session starts with.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};

use yunta_domain::check::CheckContext;
use yunta_domain::config::{Config, KnownCli, LoadsPolicy, RunConfig};
use yunta_domain::id::{AgentName, NodeId, NodePath};
use yunta_domain::model::{Candidate, ExactModel, RunModels};
use yunta_domain::roles::RoleChoices;
use yunta_domain::workflow::{Independence, Node, NodeKind, Seat, Workflow, WorkflowDefaults};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::Distinct;

use crate::engine::apply_call_overrides_raw;
use crate::workflows::WorkflowStore;

/// How many paths a branching call graph is expanded to, even if it has exponentially many.
const PATH_LIMIT: usize = 1024;

/// What decides which workflows a run reaches and which agent profile each of their steps asks for.
pub(crate) struct Reach<'a> {
    pub(crate) workflows: &'a WorkflowStore,
    /// A start walks the same sources its static check reads, even while files change.
    pub(crate) check: Option<&'a CheckContext>,
    pub(crate) allow_person: bool,
    pub(crate) config: &'a RunConfig,
    pub(crate) ask_always: bool,
    /// The agent profiles a request puts in place of a step's, by the step's path or `*`.
    pub(crate) agent_profiles: &'a BTreeMap<String, AgentName>,
    /// The steps people pick a model for.
    pub(crate) picked_steps: Vec<&'a NodePath>,
    /// The agent profiles people resumed a live run with, by the step whose seat they have.
    pub(crate) taken_seats: Option<&'a BTreeMap<NodePath, AgentName>>,
    /// The workflows the calls of a live run recorded, by the call's path and by name.
    pub(crate) recorded: Option<&'a RecordedCalls>,
}

/// The workflows a live run entered, as they were then.
#[derive(Debug, Default)]
pub(crate) struct RecordedCalls {
    pub(crate) by_path: BTreeMap<NodePath, Workflow>,
    pub(crate) by_name: BTreeMap<String, Workflow>,
}

/// The workflow a request names, then the ones it calls, with the request's agent profiles applied.
#[derive(Default)]
pub(crate) struct ReachedWorkflows {
    pub(crate) workflows: Vec<Workflow>,
    /// The first call that reaches the workflow at the same position; `None` for the root's.
    at: Vec<Option<NodePath>>,
    /// Each call of the workflow at the same position: its node and the position of the
    /// workflow it runs.
    calls: Vec<Vec<(NodeId, usize)>>,
    taken_seats: BTreeMap<NodePath, AgentName>,
    /// Why a call was not followed, in the order the walk met them.
    pub(crate) refusals: Vec<ProtocolError>,
}

/// A step that opens sessions, at one of the paths that lead to it.
#[derive(Debug)]
pub(crate) struct Place {
    pub(crate) path: NodePath,
    pub(crate) loads: LoadsPolicy,
    pub(crate) seats: Vec<Seat>,
    pub(crate) distinct: Option<Distinct>,
    /// The models that wrote each review that stays, by its reviewer's role: no pick reaches it,
    /// and the others must differ from it. Empty but in the check of a live run, which fills it.
    pub(crate) reviewed: BTreeMap<AgentName, Vec<ExactModel>>,
}

impl Place {
    /// What its session in `seat` can launch with, in order. Nothing takes over from a reviewer
    /// that must differ from the others: it could be what another one runs.
    pub(crate) fn line(&self, config: &Config, models: &RunModels, seat: &Seat) -> Vec<Candidate> {
        let mut line = models.line(config, self.loads, &self.path, seat);
        if self.distinct.is_some() {
            line.truncate(1);
        }
        line
    }
}

/// One session a step opens and the models it can launch with, in order.
pub(crate) struct ReachedSession {
    /// The first of the paths that lead to its step.
    pub(crate) step: NodePath,
    pub(crate) loads: LoadsPolicy,
    pub(crate) candidates: Vec<Candidate>,
}

impl RecordedCalls {
    /// The call at `path` ran `workflow`, named `name`. What an earlier visit of that call
    /// entered below it is over.
    pub(crate) fn enter(&mut self, path: &NodePath, name: &str, workflow: Workflow) {
        self.by_path
            .retain(|entered, _| entered != path && entered.strip_prefix(path).is_none());
        self.by_path.insert(path.clone(), workflow.clone());
        self.by_name.insert(name.to_owned(), workflow);
    }
}

impl Reach<'_> {
    /// The walk from `root`, which the run names `name` and reaches at `at`: nowhere for the
    /// workflow it started with, or the call that entered it.
    pub(crate) fn from(
        &self,
        root: Workflow,
        name: Option<&str>,
        at: Option<&NodePath>,
    ) -> ReachedWorkflows {
        let mut reached = ReachedWorkflows {
            taken_seats: self.taken_seats.cloned().unwrap_or_default(),
            ..ReachedWorkflows::default()
        };
        let depth = at.map_or(0, |path| u32::try_from(path.depth()).unwrap_or(u32::MAX));
        let stack: Vec<String> = name.into_iter().map(str::to_owned).collect();
        let mut positions = BTreeMap::new();
        let mut found = 1;
        let mut queue = VecDeque::from([(at.cloned(), root, stack, depth)]);
        while let Some((prefix, workflow, stack, depth)) = queue.pop_front() {
            let mut children = Vec::new();
            for (id, node) in &workflow.nodes {
                let NodeKind::Call(call) = &node.kind else {
                    continue;
                };
                let target = call.workflow.as_str().to_owned();
                if stack.contains(&target) {
                    continue;
                }
                let depth = depth.saturating_add(1);
                if depth > self.config.limits.call_depth {
                    reached.refusals.push(ProtocolError::invalid(
                        "call_depth_exceeded",
                        format!(
                            "workflow `call` depth {depth} exceeds `limits.call_depth` ({})",
                            self.config.limits.call_depth
                        ),
                    ));
                    continue;
                }
                let path = below(prefix.as_ref(), id);
                let own_path = self.says_something_of(&path).then(|| path.clone());
                let key = (own_path, target.clone(), depth);
                if let Some(&position) = positions.get(&key) {
                    children.push((id.clone(), position));
                    continue;
                }
                let called = match self.called(&target, &path) {
                    Ok(called) => called,
                    Err(refusal) => {
                        reached.refusals.push(refusal);
                        continue;
                    }
                };
                positions.insert(key, found);
                children.push((id.clone(), found));
                found += 1;
                let mut stack = stack.clone();
                stack.push(target);
                queue.push_back((Some(path), called, stack, depth));
            }
            reached.calls.push(children);
            reached.at.push(prefix);
            reached.workflows.push(workflow);
        }
        reached
    }

    /// Whether the request or the run says something of a step at or under the call `path`.
    fn says_something_of(&self, path: &NodePath) -> bool {
        let covers = |step: &NodePath| step == path || step.strip_prefix(path).is_some();
        let agent_profile_of = |key: &String| {
            let key = key.trim();
            let below = key.strip_prefix(path.as_str());
            below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        self.agent_profiles.keys().any(agent_profile_of)
            || self.picked_steps.iter().any(|step| covers(step))
            || (self.taken_seats).is_some_and(|taken| taken.keys().any(covers))
            || self
                .recorded
                .is_some_and(|calls| calls.by_path.keys().any(covers))
    }

    /// The workflow `target` as the call at `path` runs it. A live run runs the one its call
    /// recorded; one that no longer loads is the last of its name the run entered.
    fn called(&self, target: &str, path: &NodePath) -> Result<Workflow, ProtocolError> {
        let recorded = self.recorded;
        let mut called = match (recorded.and_then(|calls| calls.by_path.get(path)), self.check) {
            (Some(workflow), _) => workflow.clone(),
            (None, Some(ctx)) => ctx.called_workflows.get(target).cloned().ok_or_else(|| {
                ProtocolError::refused("policy_unresolved_call", format!("cannot evaluate called workflow `{target}`"))
            })?,
            (None, None) => match self.workflows.get_scoped(target, None, self.allow_person) {
                Ok((view, workflow)) => {
                    check_callee(self.config, target, &view.revision, &workflow)?;
                    workflow
                }
                Err(missing) => recorded
                    .and_then(|calls| calls.by_name.get(target).cloned())
                    .ok_or_else(|| {
                        ProtocolError::refused(
                            "policy_unresolved_call",
                            format!(
                                "cannot evaluate organization policy for called workflow `{target}`: {}",
                                missing.problem
                            ),
                        )
                    })?,
            },
        };
        apply_call_overrides_raw(
            &mut called,
            &mut BTreeMap::new(),
            path,
            self.ask_always,
            self.agent_profiles,
            self.config,
        )?;
        Ok(called)
    }
}

/// A run that chooses roles refuses a different source before a call can change the choice.
pub(crate) fn check_callee(
    config: &RunConfig,
    target: &str,
    revision: &str,
    workflow: &Workflow,
) -> Result<(), ProtocolError> {
    let plan = &config.role_plan;
    let matches = match plan.calls.get(target) {
        Some(expected) => expected == revision,
        None => plan.is_empty() && workflow.defaults.roles.is_empty(),
    };
    if matches {
        return Ok(());
    }
    Err(ProtocolError::refused(
        "role_workflow_changed",
        format!("called workflow `{target}` differs from the source used to select agent profiles. Restore its source or start a new run"),
    ))
}

impl ReachedWorkflows {
    pub(crate) fn has_roles(&self, config: &RunConfig) -> bool {
        !config.assignments.is_empty()
            || self
                .workflows
                .iter()
                .any(|workflow| !workflow.defaults.roles.is_empty())
    }

    /// Use the compact graph, never the display's path limit, to decide which definitions win.
    pub(crate) fn prepared<'a>(
        &self,
        config: &'a Config,
        check: &CheckContext,
    ) -> Result<Cow<'a, Config>, ProtocolError> {
        if !self.has_roles(&config.run) {
            return Ok(Cow::Borrowed(config));
        }
        let invalid = |why| {
            ProtocolError::invalid("agent_profile_binding", why).with_fix(
                "assign the role to an available configured agent profile or correct its workflow default",
            )
        };
        let mut roles = RoleChoices::default();
        for (workflow, prefix) in self.workflows.iter().zip(&self.at) {
            for (id, node) in &workflow.nodes {
                if node.agent_profile_overridden(&workflow.defaults) {
                    continue;
                }
                let path = below(prefix.as_ref(), id);
                for seat in node.seats(&workflow.defaults) {
                    roles
                        .observe(
                            &seat.agent_profile,
                            &workflow.defaults,
                            &path,
                            &config.run,
                            Some(&config.host),
                        )
                        .map_err(invalid)?;
                }
            }
        }
        let mut bound = config.clone();
        roles.prepare(&mut bound).map_err(invalid)?;
        bound
            .run
            .role_plan
            .calls
            .clone_from(&check.called_revisions);
        Ok(Cow::Owned(bound))
    }
    /// Every step that opens sessions, at every path that leads to it, the workflow that calls
    /// before the ones it calls. The answer says too whether a graph with too many paths was cut.
    pub(crate) fn places(&self, config: &RunConfig) -> (Vec<Place>, bool) {
        let mut places = Vec::new();
        let mut paths = 1;
        let mut queue = VecDeque::from([(self.at.first().cloned().flatten(), 0)]);
        while let Some((prefix, position)) = queue.pop_front() {
            let (Some(workflow), Some(calls)) =
                (self.workflows.get(position), self.calls.get(position))
            else {
                return (places, true);
            };
            for (id, node) in &workflow.nodes {
                let path = below(prefix.as_ref(), id);
                let taken = &self.taken_seats;
                let Some(place) = place(path, node, workflow, config, taken) else {
                    continue;
                };
                if places.len() == PATH_LIMIT {
                    return (places, true);
                }
                places.push(place);
            }
            for (id, called) in calls {
                if paths == PATH_LIMIT {
                    return (places, true);
                }
                paths += 1;
                queue.push_back((Some(below(prefix.as_ref(), id)), *called));
            }
        }
        (places, false)
    }

    /// Each session these workflows open, a workflow walked once counted once, with what it can
    /// launch with: `models` over the agent profiles `config` defines.
    pub(crate) fn sessions(&self, config: &Config, models: &RunModels) -> Vec<ReachedSession> {
        let mut sessions = Vec::new();
        for (workflow, prefix) in self.workflows.iter().zip(&self.at) {
            for (id, node) in &workflow.nodes {
                let path = below(prefix.as_ref(), id);
                let taken = &self.taken_seats;
                let Some(place) = place(path, node, workflow, &config.run, taken) else {
                    continue;
                };
                sessions.extend(place.seats.iter().map(|seat| ReachedSession {
                    step: place.path.clone(),
                    loads: place.loads,
                    candidates: place.line(config, models, seat),
                }));
            }
        }
        sessions
    }
}

/// `node` of `workflow` at `path`, when it opens sessions. `taken` as [`seats`] reads it.
pub(crate) fn place(
    path: NodePath,
    node: &Node,
    workflow: &Workflow,
    config: &RunConfig,
    taken: &BTreeMap<NodePath, AgentName>,
) -> Option<Place> {
    node.runs_session().then(|| Place {
        loads: loads(node, &workflow.defaults, config),
        seats: seats(&path, node, &workflow.defaults, config, taken),
        path,
        distinct: distinct(&node.kind),
        reviewed: BTreeMap::new(),
    })
}

/// What the sessions of `node` load: what the step says, else its workflow, else `config`.
pub(crate) fn loads(node: &Node, defaults: &WorkflowDefaults, config: &RunConfig) -> LoadsPolicy {
    let of_step = match &node.kind {
        NodeKind::Agent(agent) => agent.loads,
        NodeKind::Tasks(tasks) => tasks.loads,
        NodeKind::Call(_) | NodeKind::Command(_) | NodeKind::Gate(_) | NodeKind::PullRequest(_) => {
            None
        }
    };
    of_step.or(defaults.loads).unwrap_or(config.default_loads)
}

/// The sessions a visit of `node`, at `path`, opens: the one of the agent profile a person resumed with
/// when it has `taken` that step, else the ones the workflow says, and the default one when it
/// names no agent profile.
pub(crate) fn seats(
    path: &NodePath,
    node: &Node,
    defaults: &WorkflowDefaults,
    config: &RunConfig,
    taken: &BTreeMap<NodePath, AgentName>,
) -> Vec<Seat> {
    if let Some(agent_profile) = taken.get(path) {
        return vec![Seat::alone(agent_profile.clone())];
    }
    let named = config.declared_seats(node, defaults);
    if !named.is_empty() || !node.runs_session() {
        return named;
    }
    default_seat(config).into_iter().collect()
}

/// The session of a step nobody names an agent profile for: on the first one `config` defines, or on the
/// default CLI.
pub(crate) fn default_seat(config: &RunConfig) -> Option<Seat> {
    let first = config
        .agent_profiles
        .keys()
        .find(|name| config.configured_agent_profile(name))
        .cloned();
    let default_cli = || AgentName::parse(KnownCli::DEFAULT.profile().id).ok();
    first.or_else(default_cli).map(Seat::alone)
}

/// What the reviewers of a node must not share.
pub(crate) fn distinct(kind: &NodeKind) -> Option<Distinct> {
    let NodeKind::Agent(agent) = kind else {
        return None;
    };
    match agent.independence {
        Independence::Session => None,
        Independence::Provider => Some(Distinct::Provider),
        Independence::Model => Some(Distinct::Model),
    }
}

fn below(prefix: Option<&NodePath>, id: &NodeId) -> NodePath {
    prefix.map_or_else(|| NodePath::from_node(id), |prefix| prefix.join(id))
}
