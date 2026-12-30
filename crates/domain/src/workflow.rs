//! Workflow AST and span-preserving YAML parser for `.yunta/workflows/*.yaml`.
//!
//! Every node kind (`agent`, `command`, `tasks`, `gate`, `call`, `pull_request`)
//! is strongly typed and rejects unknown keys at parse time with exact line and
//! column spans.

use indexmap::IndexMap;

use crate::config::{
    parse_ask_policy, parse_duration_node, parse_loads_policy, AskPolicy, LoadsPolicy,
};
use crate::document::DocumentKind;
use crate::expr::{collect_refs, parse_expr, Expr};
use crate::id::{
    AgentName, CommandName, DurationSpec, EnvName, InputName, McpServerName, NodeId, OptionId,
    OutputName, SecretName, SkillName, SourceId, WorkflowName,
};
use crate::limit_keys::{refuse_renamed, LimitKeys, Place};
use crate::network::NetworkSpec;
use crate::outside_plan::OutsidePlan;
use crate::pull_request::{PullRequestSettings, PullRequestSignal};
use crate::roles::{PortableAgentProfile, RoleBinding};
use crate::spend::SpendLimit;
use crate::yaml::{parse_yaml, reject_unknown_keys, SourceSpan, YamlError, YamlNode, YamlValue};

/// Default live-session judgment retry attempts before failing an `agent` or `tasks` node.
pub const DEFAULT_NODE_ATTEMPTS: u32 = 3;

/// Parsed workflow definition before static checking.
#[derive(Debug, Clone)]
pub struct Workflow {
    pub version: i64,
    pub description: Option<String>,
    pub inputs: IndexMap<InputName, WorkflowInput>,
    pub outputs: IndexMap<OutputName, (SourceSpan, String)>,
    pub defaults: WorkflowDefaults,
    /// What one run of it may use: `max_cost`, `max_tokens`. It holds for a run that starts here,
    /// and not for this workflow inside the run of one that calls it.
    pub limit: SpendLimit,
    pub nodes: IndexMap<NodeId, Node>,
}

impl Workflow {
    /// Whether an agent may read what a person writes to a run of it: a step that runs one, or a
    /// call, whose workflow says its own.
    #[must_use]
    pub fn has_agents(&self) -> bool {
        let mut nodes = self.nodes.values();
        nodes.any(|node| node.runs_session() || matches!(node.kind, NodeKind::Call(_)))
    }
}

/// Workflow-level defaults inherited by nodes that do not override them.
#[derive(Debug, Clone, Default)]
pub struct WorkflowDefaults {
    pub role: Option<AgentName>,
    pub roles: std::collections::BTreeMap<AgentName, PortableAgentProfile>,
    /// A request that replaces the default names an actual agent profile.
    pub agent_profile_override: bool,
    pub ask: Option<AskPolicy>,
    pub loads: Option<LoadsPolicy>,
    pub outside_plan: Option<OutsidePlan>,
    pub on_failure: IndexMap<String, (SourceSpan, FailureRoute)>,
}

/// Typed workflow input declaration.
#[derive(Debug, Clone)]
pub struct WorkflowInput {
    pub span: SourceSpan,
    pub kind: InputType,
    pub values: Vec<String>,
    pub required: bool,
    pub default: Option<String>,
    pub description: Option<String>,
    pub request: Option<bool>,
}

/// Closed set of workflow input types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputType {
    Text,
    Bool,
    Int,
    Enum,
    Document(DocumentKind),
}

/// Closed set of node output types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputType {
    Text,
    Bool,
    Int,
    Paths,
    Document(DocumentKind),
}

/// Node write permission mode (`read` or `edit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionsMode {
    #[default]
    Read,
    Edit,
}

/// Write scope for an `edit` node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeSpec {
    Globs(Vec<String>),
    Tree,
    Run,
    TestPaths,
}

/// Missing-command policy for a `command` node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IfMissing {
    #[default]
    Fail,
    Skip,
}

/// Task concurrency setting on a `tasks` node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Concurrency {
    Fixed(u32),
    Auto,
}

/// Where a `tasks` node obtains its plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskPlanSource {
    Ref(String),
    SelfPlan,
}

/// External forge kind answering a gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalGateKind {
    PullRequest,
}

/// Prompt source on an `agent` or `tasks` node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptSource {
    Inline(String),
    File(String),
}

/// Skill reference with optional condition.
#[derive(Debug, Clone)]
pub struct SkillRef {
    pub span: SourceSpan,
    pub name: SkillName,
    pub when: Option<Expr>,
}

/// One item a step reads from `context` or a gate presents under `shows`.
#[derive(Debug, Clone)]
pub struct ReadSpec {
    pub span: SourceSpan,
    pub kind: ReadKind,
    pub when: Option<Expr>,
}

/// Kind of data read in `context:` or `shows:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadKind {
    NodeOutput {
        node: NodeId,
        output: OutputName,
        optional: bool,
    },
    Input {
        name: InputName,
        optional: bool,
    },
    File {
        path: String,
        optional: bool,
    },
    Files {
        glob: String,
        optional: bool,
    },
    Command(CommandName),
    Findings,
    Changes,
    Failure,
    /// The run's recorded pull request evidence for an agent or a task.
    PullRequest,
}

/// Criterion declared on an `agent` node.
#[derive(Debug, Clone)]
pub enum NodeCriterion {
    Run {
        span: SourceSpan,
        run: CommandName,
        proves: String,
    },
    Cmd {
        span: SourceSpan,
        cmd: String,
        proves: String,
    },
    Expect {
        span: SourceSpan,
        expr: Expr,
        raw: String,
        proves: String,
    },
}

/// Action declared in `on_failure`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FailureRoute {
    Retry { max: u32 },
    To { target: NodeId, max: u32 },
    Ask,
}

/// Keys shared by all six node kinds.
#[derive(Debug, Clone)]
pub struct NodeCommon {
    pub id: NodeId,
    /// Whether the agent profile comes from a request for this step.
    pub agent_profile_override: bool,
    pub span: SourceSpan,
    pub when: Option<(SourceSpan, Expr, String)>,
    pub after: Vec<(SourceSpan, NodeId)>,
    pub standby: bool,
    pub on_failure: IndexMap<String, (SourceSpan, FailureRoute)>,
    pub timeout: Option<DurationSpec>,
    pub repeatable: bool,
    pub description: Option<String>,
}

/// Tagged node payload for the closed set of six node kinds.
#[derive(Debug, Clone)]
pub enum NodeKind {
    Agent(AgentNode),
    Command(CommandNode),
    Tasks(TasksNode),
    Gate(GateNode),
    Call(CallNode),
    PullRequest(PullRequestNode),
}

/// Full parsed workflow node.
#[derive(Debug, Clone)]
pub struct Node {
    pub common: NodeCommon,
    pub kind: NodeKind,
}

impl Node {
    /// The direct gate whose recorded human answer can authorize this step to enable auto-merge.
    /// A dependency names where to look for consent. The run still checks who answered and how.
    #[must_use]
    pub fn auto_merge_approval(&self, workflow: &Workflow) -> Option<NodeId> {
        if !matches!(&self.kind, NodeKind::PullRequest(pr) if pr.enables_auto_merge()) {
            return None;
        }
        let mut references = Vec::new();
        if let Some((_, expr, _)) = &self.common.when {
            collect_refs(expr, &mut references);
        }
        let in_condition = references
            .iter()
            .filter(|reference| reference.root == "gates")
            .filter_map(|reference| NodeId::parse(reference.segments.first()?).ok());
        let preceding = self.common.after.iter().map(|(_, id)| id.clone());
        let mut approval = None;
        for id in preceding.chain(in_condition) {
            let Some(Node {
                kind: NodeKind::Gate(gate),
                ..
            }) = workflow.nodes.get(&id)
            else {
                continue;
            };
            if !gate.can_approve_auto_merge() {
                continue;
            }
            if approval.as_ref().is_some_and(|previous| previous != &id) {
                return None;
            }
            approval = Some(id);
        }
        approval
    }

    /// What each session of this step may use by the workflow alone: its `max_cost` and
    /// `max_tokens`. Not all that holds for one, which the run's configuration limits too.
    #[must_use]
    pub const fn session_limit(&self) -> SpendLimit {
        match &self.kind {
            NodeKind::Agent(agent) => agent.limit,
            NodeKind::Tasks(tasks) => tasks.limit,
            NodeKind::Command(_)
            | NodeKind::Gate(_)
            | NodeKind::Call(_)
            | NodeKind::PullRequest(_) => SpendLimit::NONE,
        }
    }

    /// Returns whether this node can modify the worktree.
    pub fn writes_tree(&self) -> bool {
        match &self.kind {
            NodeKind::Agent(a) => a.permissions == PermissionsMode::Edit,
            NodeKind::Command(c) => c.permissions == PermissionsMode::Edit,
            NodeKind::Tasks(_) => true,
            NodeKind::Gate(_) | NodeKind::Call(_) | NodeKind::PullRequest(_) => false,
        }
    }

    /// Whether agents look at what the run changed and write nothing, so they answer for each
    /// test it changed. An agent that edits reads the changes to go on with them.
    #[must_use]
    pub fn is_a_review(&self) -> bool {
        matches!(&self.kind, NodeKind::Agent(agent)
            if agent.permissions != PermissionsMode::Edit
                && agent.context.iter().any(|read| read.kind == ReadKind::Changes))
    }

    /// Whether a visit of this node runs a provider session, so its agent profile's definition decides
    /// how the visit launches.
    pub fn runs_session(&self) -> bool {
        matches!(self.kind, NodeKind::Agent(_) | NodeKind::Tasks(_))
    }

    #[must_use]
    pub fn inherits_role(&self) -> bool {
        match &self.kind {
            NodeKind::Agent(agent) => agent.role.is_none() && agent.roles.is_empty(),
            NodeKind::Tasks(tasks) => tasks.role.is_none(),
            _ => false,
        }
    }

    #[must_use]
    pub fn agent_profile_overridden(&self, defaults: &WorkflowDefaults) -> bool {
        self.common.agent_profile_override
            || defaults.agent_profile_override && self.inherits_role()
    }

    /// The sessions a visit of this node opens, by the role the workflow asks each for: one for
    /// each reviewer, or one. Empty for a node that runs no session or names no role, which the
    /// check of a workflow refuses.
    pub fn seats(&self, defaults: &WorkflowDefaults) -> Vec<Seat> {
        let named = match &self.kind {
            NodeKind::Agent(agent) if agent.roles.len() > 1 => return agent.review_seats(),
            NodeKind::Agent(agent) => agent.role.as_ref().or(agent.roles.first()),
            NodeKind::Tasks(tasks) => tasks.role.as_ref(),
            NodeKind::Command(_)
            | NodeKind::Gate(_)
            | NodeKind::Call(_)
            | NodeKind::PullRequest(_) => return Vec::new(),
        };
        let role = named.or(defaults.role.as_ref());
        role.cloned().map(Seat::alone).into_iter().collect()
    }

    /// Returns whether this node is an invariant (`command` with `invariant: true`).
    pub fn is_invariant(&self) -> bool {
        matches!(&self.kind, NodeKind::Command(c) if c.invariant)
    }

    /// Returns the map of declared outputs for this node.
    pub fn declared_outputs(&self) -> IndexMap<OutputName, OutputType> {
        match &self.kind {
            NodeKind::Agent(a) => a.outputs.clone(),
            NodeKind::Command(c) => c.outputs.clone(),
            NodeKind::Tasks(t) => {
                let mut m = IndexMap::new();
                if matches!(t.plan, TaskPlanSource::SelfPlan) {
                    if let Ok(name) = OutputName::parse("tasks") {
                        m.insert(name, OutputType::Document(DocumentKind::Tasks));
                    }
                }
                m
            }
            NodeKind::PullRequest(_) => {
                let mut m = IndexMap::new();
                if let Ok(url) = OutputName::parse("url") {
                    m.insert(url, OutputType::Text);
                }
                if let Ok(num) = OutputName::parse("number") {
                    m.insert(num, OutputType::Int);
                }
                m
            }
            NodeKind::Gate(_) | NodeKind::Call(_) => IndexMap::new(),
        }
    }
}

/// The place of one session in a step: the step's only one, or that of one of its reviewers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    /// What its evidence is filed under: its role's name, or `review-2` for the second reviewer
    /// of a step that names one role twice.
    pub role: AgentName,
    /// The agent profile that takes this seat, initially the name in the workflow.
    pub agent_profile: AgentName,
    /// How the name in the workflow selects this agent profile, when it has a binding.
    pub binding: Option<RoleBinding>,
}

impl Seat {
    /// The only one of a step.
    #[must_use]
    pub fn alone(agent_profile: AgentName) -> Self {
        Self {
            role: agent_profile.clone(),
            agent_profile,
            binding: None,
        }
    }

    /// The name that a model pick can use across steps, including a repeated reviewer's name.
    #[must_use]
    pub fn requested(&self) -> &AgentName {
        self.binding
            .as_ref()
            .map_or(&self.agent_profile, |binding| &binding.role)
    }
}

/// Required independence between the declared read-only roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Independence {
    Session,
    Provider,
    Model,
}

/// Read-only or editing agent configuration.
#[derive(Debug, Clone)]
pub struct AgentNode {
    pub role: Option<AgentName>,
    pub roles: Vec<AgentName>,
    pub independence: Independence,
    pub prompt: Option<(SourceSpan, PromptSource)>,
    pub skills: Vec<SkillRef>,
    pub context: Vec<ReadSpec>,
    pub outputs: IndexMap<OutputName, OutputType>,
    pub permissions: PermissionsMode,
    pub scope: Option<(SourceSpan, ScopeSpec)>,
    pub criteria: Vec<NodeCriterion>,
    pub attempts: u32,
    pub ask: Option<AskPolicy>,
    pub outside_plan: Option<OutsidePlan>,
    pub loads: Option<LoadsPolicy>,
    pub network: Option<NetworkSpec>,
    pub secrets: Vec<SecretName>,
    pub mcp: Vec<McpServerName>,
    pub environment: Option<EnvName>,
    pub attributes: IndexMap<String, Vec<String>>,
    pub knowledge_rag: Vec<SourceId>,
    /// What each session of the step may use: `max_cost`, `max_tokens`.
    pub limit: SpendLimit,
    pub allows_protected_proposal: Vec<String>,
}

impl AgentNode {
    /// Distinct names are stable roles. Repeated profiles require positional
    /// seats so both sessions have independent evidence after replay.
    #[must_use]
    pub fn review_seats(&self) -> Vec<Seat> {
        let names: std::collections::BTreeSet<_> = self.roles.iter().collect();
        let repeats = names.len() < self.roles.len();
        let role = |(at, requested): (usize, &AgentName)| {
            let role = if repeats {
                AgentName::parse(format!("review-{}", at + 1)).ok()?
            } else {
                requested.clone()
            };
            Some(Seat {
                role,
                agent_profile: requested.clone(),
                binding: None,
            })
        };
        self.roles.iter().enumerate().filter_map(role).collect()
    }
}

/// `command` node fields.
#[derive(Debug, Clone)]
pub struct CommandNode {
    pub run: Option<(SourceSpan, CommandName)>,
    pub script: Option<(SourceSpan, String)>,
    pub if_missing: IfMissing,
    pub if_missing_explicit: bool,
    pub context: Vec<ReadSpec>,
    pub outputs: IndexMap<OutputName, OutputType>,
    pub invariant: bool,
    pub permissions: PermissionsMode,
    pub scope: Option<(SourceSpan, ScopeSpec)>,
    pub network: Option<NetworkSpec>,
    pub secrets: Vec<SecretName>,
    pub environment: Option<EnvName>,
}

/// `tasks` node fields.
#[derive(Debug, Clone)]
pub struct TasksNode {
    pub plan: TaskPlanSource,
    pub plan_span: SourceSpan,
    pub spec: Option<(SourceSpan, ReadKind)>,
    pub role: Option<AgentName>,
    pub prompt: Option<(SourceSpan, PromptSource)>,
    pub skills: Vec<SkillRef>,
    pub context: Vec<ReadSpec>,
    pub outside_plan: Option<OutsidePlan>,
    pub loads: Option<LoadsPolicy>,
    pub network: Option<NetworkSpec>,
    pub secrets: Vec<SecretName>,
    pub mcp: Vec<McpServerName>,
    pub attempts: u32,
    pub concurrency: Concurrency,
    pub environment: Option<EnvName>,
    pub knowledge_rag: Vec<SourceId>,
    /// What each session of the step may use: `max_cost`, `max_tokens`.
    pub limit: SpendLimit,
}

/// One option on a `gate` node.
#[derive(Debug, Clone)]
pub struct GateOption {
    pub id: OptionId,
    pub span: SourceSpan,
    pub label: String,
    pub to: Option<(SourceSpan, NodeId)>,
    pub max: Option<u32>,
    pub requires: Option<(SourceSpan, Expr, String)>,
    pub fits: Option<(SourceSpan, Expr, String)>,
    /// Pull request signals that must hold together. Empty when the option omits `on`.
    pub on: Vec<PullRequestSignal>,
}

impl GateOption {
    /// Review routes can omit `on` alongside explicit conditions on the same gate.
    #[must_use]
    pub fn pull_request_signals(&self) -> &[PullRequestSignal] {
        match (self.on.is_empty(), self.id.as_str()) {
            (true, "approved") => &[PullRequestSignal::Approved],
            (true, "changes_requested") => &[PullRequestSignal::ChangesRequested],
            _ => &self.on,
        }
    }
}

/// `gate` node fields.
#[derive(Debug, Clone)]
pub struct GateNode {
    pub message: Option<String>,
    pub options: Vec<GateOption>,
    pub shows: Vec<ReadSpec>,
    pub recommended_by: Option<(SourceSpan, NodeId)>,
    pub ask: Option<AskPolicy>,
    pub external: Option<ExternalGateKind>,
    pub expires: Option<DurationSpec>,
    pub on_expiry: Option<(SourceSpan, OptionId)>,
    pub approvers: Vec<String>,
}

impl GateNode {
    /// A person chooses this option to let the forge merge when its conditions hold.
    pub const ENABLE_AUTO_MERGE: &str = "enable_auto_merge";

    fn can_approve_auto_merge(&self) -> bool {
        let mut choices = self
            .options
            .iter()
            .filter(|option| option.id.as_str() == Self::ENABLE_AUTO_MERGE);
        self.external.is_none()
            && self.ask == Some(AskPolicy::Always)
            && self.recommended_by.is_none()
            && self
                .on_expiry
                .as_ref()
                .is_none_or(|(_, id)| id.as_str() != Self::ENABLE_AUTO_MERGE)
            && choices
                .next()
                .is_some_and(|option| option.to.is_none() && option.fits.is_none())
            && choices.next().is_none()
    }

    /// Whether the gate waits for explicit evidence beyond the original state-based options.
    #[must_use]
    pub fn observes_pull_request(&self) -> bool {
        self.external == Some(ExternalGateKind::PullRequest)
            && self.options.iter().any(|option| !option.on.is_empty())
    }

    /// What its author wrote for it to ask, when they wrote anything.
    #[must_use]
    pub fn says(&self) -> Option<&str> {
        let message = self.message.as_deref()?.trim();
        (!message.is_empty()).then_some(message)
    }
}

/// `call` node fields.
#[derive(Debug, Clone)]
pub struct CallNode {
    pub workflow: WorkflowName,
    pub inputs: IndexMap<InputName, String>,
    pub gates: IndexMap<NodeId, String>,
}

/// `pull_request` node fields.
#[derive(Debug, Clone)]
pub struct PullRequestNode {
    pub title: Option<String>,
    pub draft: bool,
    pub base: Option<String>,
    /// An update to the pull request the run tracks. Absent when this step publishes it.
    pub set: Option<PullRequestSettings>,
}

impl PullRequestNode {
    /// Whether this step requires a person's permission to merge the pull request later.
    #[must_use]
    pub fn enables_auto_merge(&self) -> bool {
        self.set
            .is_some_and(|settings| settings.auto_merge == Some(true))
    }

    /// Whether this step publishes the work on the run's branch.
    #[must_use]
    pub const fn publishes(&self) -> bool {
        self.set.is_none()
    }
}

/// Parses a workflow YAML file into a typed [`Workflow`] AST.
pub fn parse_workflow(src: &str) -> Result<Workflow, YamlError> {
    parse_workflow_node(&parse_yaml(src)?)
}

/// Converts parsed YAML to a workflow without reparsing the source for inspection.
pub fn parse_workflow_node(root: &YamlNode) -> Result<Workflow, YamlError> {
    let map = root.as_mapping("workflow")?;
    reject_unknown_keys(map, node_keys("workflow"), "workflow")?;

    let ver_node = map.get("version").ok_or_else(|| {
        YamlError::at(
            "missing-key",
            root.span,
            "workflow requires `version: 1`",
            None,
        )
    })?;
    let version = ver_node.1.as_i64("version")?;
    if version != 1 {
        return Err(YamlError::at(
            "workflow-version",
            ver_node.1.span,
            format!("unsupported workflow version `{version}`; expected `1`"),
            Some("set `version: 1`".to_string()),
        ));
    }

    let description = match map.get("description") {
        Some((_, d)) => Some(d.as_str("description")?.to_string()),
        None => None,
    };

    let mut inputs = IndexMap::new();
    if let Some((_, ins)) = map.get("inputs") {
        for (name, (kspan, node)) in ins.as_mapping("inputs")? {
            let id = InputName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            inputs.insert(id, parse_input(node)?);
        }
    }

    let mut outputs = IndexMap::new();
    if let Some((_, outs)) = map.get("outputs") {
        for (name, (kspan, node)) in outs.as_mapping("outputs")? {
            let id = OutputName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            outputs.insert(
                id,
                (
                    node.span,
                    node.as_str("workflow output reference")?.to_string(),
                ),
            );
        }
    }

    let defaults = match map.get("defaults") {
        Some((_, d)) => parse_defaults(d)?,
        None => WorkflowDefaults::default(),
    };
    let limit = LimitKeys::WORKFLOW.read(map, "")?;

    let nodes_entry = map.get("nodes").ok_or_else(|| {
        YamlError::at("missing-key", root.span, "workflow requires `nodes`", None)
    })?;
    let nodes_map = nodes_entry.1.as_mapping("nodes")?;
    let mut nodes = IndexMap::new();
    for (name, (kspan, node_yaml)) in nodes_map {
        let id = NodeId::parse(name)
            .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
        nodes.insert(id.clone(), parse_node(id, node_yaml)?);
    }

    Ok(Workflow {
        version,
        description,
        inputs,
        outputs,
        defaults,
        limit,
        nodes,
    })
}

fn parse_input(node: &YamlNode) -> Result<WorkflowInput, YamlError> {
    let map = node.as_mapping("input")?;
    reject_unknown_keys(
        map,
        &[
            "type",
            "values",
            "required",
            "default",
            "description",
            "request",
        ],
        "input",
    )?;
    let ty_node = map
        .get("type")
        .ok_or_else(|| YamlError::at("missing-key", node.span, "input requires `type`", None))?;
    let kind = match ty_node.1.as_str("input.type")? {
        "text" => InputType::Text,
        "bool" => InputType::Bool,
        "int" => InputType::Int,
        "enum" => InputType::Enum,
        "tasks" => InputType::Document(DocumentKind::Tasks),
        "spec" => InputType::Document(DocumentKind::Spec),
        "findings" => InputType::Document(DocumentKind::Findings),
        "questions" => InputType::Document(DocumentKind::Questions),
        "recommendation" => InputType::Document(DocumentKind::Recommendation),
        other => {
            return Err(YamlError::at(
                "invalid-input-type",
                ty_node.1.span,
                format!("unknown input type `{other}`"),
                None,
            ));
        }
    };
    let mut values = Vec::new();
    if let Some((_, v)) = map.get("values") {
        for item in v.as_seq("input.values")? {
            values.push(item.as_scalar_string("input enum value")?);
        }
    }
    let default = match map.get("default") {
        Some((_, d)) => Some(d.as_scalar_string("input.default")?),
        None => None,
    };
    let required = match map.get("required") {
        Some((_, r)) => r.as_bool("input.required")?,
        None => default.is_none(),
    };
    let description = match map.get("description") {
        Some((_, d)) => Some(d.as_str("input.description")?.to_string()),
        None => None,
    };
    let request = match map.get("request") {
        Some((_, r)) => Some(r.as_bool("input.request")?),
        None => None,
    };
    Ok(WorkflowInput {
        span: node.span,
        kind,
        values,
        required,
        default,
        description,
        request,
    })
}

fn parse_defaults(node: &YamlNode) -> Result<WorkflowDefaults, YamlError> {
    let map = node.as_mapping("defaults")?;
    reject_unknown_keys(
        map,
        &[
            "role",
            "roles",
            "ask",
            "loads",
            "outside_plan",
            "on_failure",
        ],
        "defaults",
    )?;
    let role = match map.get("role") {
        Some((_, r)) => Some(
            AgentName::parse(r.as_str("defaults.role")?)
                .map_err(|e| YamlError::at("invalid-id", r.span, e.to_string(), None))?,
        ),
        None => None,
    };
    let mut roles = std::collections::BTreeMap::new();
    if let Some((_, values)) = map.get("roles") {
        for (name, (span, value)) in values.as_mapping("defaults.roles")? {
            let name = AgentName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *span, e.to_string(), None))?;
            roles.insert(name, PortableAgentProfile::parse(value)?);
        }
    }
    let ask = match map.get("ask") {
        Some((_, a)) => Some(parse_ask_policy(a)?),
        None => None,
    };
    let loads = match map.get("loads") {
        Some((_, l)) => Some(parse_loads_policy(l)?),
        None => None,
    };
    let on_failure = match map.get("on_failure") {
        Some((_, f)) => parse_on_failure(f)?,
        None => IndexMap::new(),
    };
    Ok(WorkflowDefaults {
        role,
        roles,
        agent_profile_override: false,
        ask,
        loads,
        outside_plan: parse_outside_plan(map)?,
        on_failure,
    })
}

fn parse_outside_plan(
    map: &IndexMap<String, (SourceSpan, YamlNode)>,
) -> Result<Option<OutsidePlan>, YamlError> {
    let said = map.get("outside_plan");
    said.map(|(_, said)| OutsidePlan::read(said)).transpose()
}

fn parse_on_failure(
    node: &YamlNode,
) -> Result<IndexMap<String, (SourceSpan, FailureRoute)>, YamlError> {
    let map = node.as_mapping("on_failure")?;
    let mut out = IndexMap::new();
    for (k, (kspan, v)) in map {
        let route = match &v.value {
            YamlValue::String(s) if s == "ask" => FailureRoute::Ask,
            YamlValue::Mapping(rmap) => {
                reject_unknown_keys(rmap, &["retry", "to", "max"], "on_failure route")?;
                if let Some((_, retry)) = rmap.get("retry") {
                    let max = u32::try_from(retry.as_u64("retry")?).map_err(|_| {
                        YamlError::at("invalid-value", retry.span, "retry exceeds u32", None)
                    })?;
                    FailureRoute::Retry { max }
                } else if let Some((_, to)) = rmap.get("to") {
                    let target = NodeId::parse(to.as_str("on_failure.to")?)
                        .map_err(|e| YamlError::at("invalid-id", to.span, e.to_string(), None))?;
                    let max_node = rmap.get("max").ok_or_else(|| {
                        YamlError::at(
                            "bounded-routes",
                            v.span,
                            "failure route with `to` requires `max`",
                            Some("add `max: <n>` to bound automatic rounds".to_string()),
                        )
                    })?;
                    let max = u32::try_from(max_node.1.as_u64("max")?).map_err(|_| {
                        YamlError::at("invalid-value", max_node.1.span, "max exceeds u32", None)
                    })?;
                    FailureRoute::To { target, max }
                } else {
                    return Err(YamlError::at(
                        "invalid-route",
                        v.span,
                        "failure route must be `ask`, `{ retry: n }`, or `{ to: <node>, max: n }`",
                        None,
                    ));
                }
            }
            _ => {
                return Err(YamlError::at(
                    "invalid-route",
                    v.span,
                    "failure route must be `ask`, `{ retry: n }`, or `{ to: <node>, max: n }`",
                    None,
                ));
            }
        };
        out.insert(k.clone(), (*kspan, route));
    }
    Ok(out)
}

/// Keys accepted by the parser and available to workflow editors.
#[must_use]
pub fn node_keys(kind: &str) -> &'static [&'static str] {
    match kind {
        "workflow" => &[
            "version",
            "description",
            "inputs",
            "outputs",
            "defaults",
            "max_cost",
            "max_tokens",
            "nodes",
        ],
        "agent" => &[
            "kind",
            "when",
            "after",
            "standby",
            "on_failure",
            "timeout",
            "repeatable",
            "description",
            "role",
            "roles",
            "independence",
            "prompt",
            "skills",
            "context",
            "outputs",
            "permissions",
            "scope",
            "criteria",
            "attempts",
            "ask",
            "outside_plan",
            "loads",
            "network",
            "secrets",
            "mcp",
            "environment",
            "attributes",
            "knowledge_rag",
            "max_cost",
            "max_tokens",
            "allows_protected_proposal",
        ],
        "command" => &[
            "kind",
            "when",
            "after",
            "standby",
            "on_failure",
            "timeout",
            "repeatable",
            "description",
            "run",
            "script",
            "if_missing",
            "context",
            "outputs",
            "invariant",
            "permissions",
            "scope",
            "network",
            "secrets",
            "environment",
            "attributes",
        ],
        "tasks" => &[
            "kind",
            "when",
            "after",
            "standby",
            "on_failure",
            "timeout",
            "repeatable",
            "description",
            "plan",
            "spec",
            "role",
            "prompt",
            "skills",
            "context",
            "outside_plan",
            "loads",
            "network",
            "secrets",
            "mcp",
            "attempts",
            "concurrency",
            "environment",
            "attributes",
            "knowledge_rag",
            "max_cost",
            "max_tokens",
        ],
        "gate" => &[
            "kind",
            "when",
            "after",
            "standby",
            "on_failure",
            "timeout",
            "repeatable",
            "description",
            "message",
            "options",
            "shows",
            "recommended_by",
            "ask",
            "external",
            "expires",
            "on_expiry",
            "approvers",
        ],
        "call" => &[
            "kind",
            "when",
            "after",
            "standby",
            "on_failure",
            "timeout",
            "repeatable",
            "description",
            "workflow",
            "inputs",
            "gates",
        ],
        "pull_request" => &[
            "kind",
            "when",
            "after",
            "standby",
            "on_failure",
            "timeout",
            "repeatable",
            "description",
            "title",
            "draft",
            "base",
            "set",
        ],
        _ => &[],
    }
}

fn flow_value(node: &YamlNode) -> String {
    let quote = |text: &str| serde_json::to_string(text).unwrap_or_default();
    match &node.value {
        YamlValue::Null => "null".into(),
        YamlValue::Bool(b) => b.to_string(),
        YamlValue::Int(n) => n.to_string(),
        YamlValue::String(text) => quote(text),
        YamlValue::Sequence(items) => format!(
            "[{}]",
            items.iter().map(flow_value).collect::<Vec<_>>().join(", ")
        ),
        YamlValue::Mapping(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, (_, val))| format!("{}: {}", quote(k), flow_value(val)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Returns explicitly set values in the form accepted by the structural key editor.
/// Missing keys remain distinct from defaults and empty strings.
#[must_use]
pub fn node_properties(kind: &str, node: &YamlNode) -> Vec<(String, Option<String>)> {
    let YamlValue::Mapping(map) = &node.value else {
        return Vec::new();
    };
    node_keys(kind)
        .iter()
        .filter(|&&key| {
            !matches!(
                key,
                "kind" | "after" | "options" | "on_failure" | "version" | "nodes"
            )
        })
        .map(|&key| {
            let value = map.get(key).map(|(_, n)| match &n.value {
                YamlValue::String(s) => s.clone(),
                _ => flow_value(n),
            });
            (key.to_string(), value)
        })
        .collect()
}

fn parse_node(id: NodeId, node: &YamlNode) -> Result<Node, YamlError> {
    let map = node.as_mapping(&format!("node `{id}`"))?;
    let kind_node = map.get("kind").ok_or_else(|| {
        YamlError::at(
            "missing-key",
            node.span,
            format!("node `{id}` requires `kind`"),
            None,
        )
    })?;
    let kind_str = kind_node.1.as_str("node.kind")?;

    let when = match map.get("when") {
        Some((_, w)) => {
            let raw = w.as_str("when")?.to_string();
            let expr = parse_expr(&raw)
                .map_err(|e| YamlError::at("expr-syntax", w.span, e.to_string(), None))?;
            Some((w.span, expr, raw))
        }
        None => None,
    };
    let mut after = Vec::new();
    if let Some((_, a)) = map.get("after") {
        for item in a.as_seq("after")? {
            let target = NodeId::parse(item.as_str("after node id")?)
                .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?;
            after.push((item.span, target));
        }
    }
    let standby = match map.get("standby") {
        Some((_, s)) => s.as_bool("standby")?,
        None => false,
    };
    let on_failure = match map.get("on_failure") {
        Some((_, f)) => parse_on_failure(f)?,
        None => IndexMap::new(),
    };
    let timeout = match map.get("timeout") {
        Some((_, t)) => Some(parse_duration_node(t, "timeout")?),
        None => None,
    };
    let repeatable = match map.get("repeatable") {
        Some((_, r)) => r.as_bool("repeatable")?,
        None => false,
    };
    let description = match map.get("description") {
        Some((_, d)) => Some(d.as_str("description")?.to_string()),
        None => None,
    };

    let common = NodeCommon {
        id: id.clone(),
        agent_profile_override: false,
        span: node.span,
        when,
        after,
        standby,
        on_failure,
        timeout,
        repeatable,
        description,
    };

    let kind = match kind_str {
        "agent" => NodeKind::Agent(parse_agent_node(&id, map, node.span)?),
        "command" => NodeKind::Command(parse_command_node(&id, map, node.span)?),
        "tasks" => NodeKind::Tasks(parse_tasks_node(&id, map, node.span)?),
        "gate" => NodeKind::Gate(parse_gate_node(&id, map, node.span)?),
        "call" => NodeKind::Call(parse_call_node(&id, map, node.span)?),
        "pull_request" => NodeKind::PullRequest(parse_pr_node(&id, map)?),
        other => {
            return Err(YamlError::at(
                "unknown-node-kind",
                kind_node.1.span,
                format!("unknown node kind `{other}`; expected agent, command, tasks, gate, call, or pull_request"),
                None,
            ));
        }
    };

    Ok(Node { common, kind })
}

fn parse_agent_node(
    id: &NodeId,
    map: &IndexMap<String, (SourceSpan, YamlNode)>,
    span: SourceSpan,
) -> Result<AgentNode, YamlError> {
    refuse_renamed(Place::Step, map)?;
    reject_unknown_keys(map, node_keys("agent"), &format!("agent node `{id}`"))?;
    let role = match map.get("role") {
        Some((_, r)) => Some(
            AgentName::parse(r.as_str("role")?)
                .map_err(|e| YamlError::at("invalid-id", r.span, e.to_string(), None))?,
        ),
        None => None,
    };
    let mut roles = Vec::new();
    if let Some((_, rs)) = map.get("roles") {
        for item in rs.as_seq("roles")? {
            roles.push(
                AgentName::parse(item.as_str("role name")?)
                    .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?,
            );
        }
    }
    let permissions = match map.get("permissions") {
        Some((_, p)) => parse_permissions_mode(p)?,
        None => PermissionsMode::Read,
    };
    let independence = match map.get("independence") {
        None => Independence::Session,
        Some((_, val)) => match val.as_str("independence")? {
            "session" if roles.len() > 1 => Independence::Session,
            "provider" if roles.len() > 1 => Independence::Provider,
            "model" if roles.len() > 1 => Independence::Model,
            _ => {
                return Err(YamlError::at(
                    "review-independence",
                    val.span,
                    "Choose session, provider or model independence for at least two roles"
                        .to_string(),
                    None,
                ))
            }
        },
    };
    if !roles.is_empty() && permissions == PermissionsMode::Edit {
        return Err(YamlError::at(
            "parallel-roles-read-only",
            span,
            format!("agent node `{id}` uses `roles` and must have `permissions: read`"),
            Some("remove `permissions: edit` or use a single `role`".to_string()),
        ));
    }
    let prompt = match map.get("prompt") {
        Some((_, p)) => Some((p.span, parse_prompt(p)?)),
        None => None,
    };
    let skills = match map.get("skills") {
        Some((_, s)) => parse_skills(s)?,
        None => Vec::new(),
    };
    let context = match map.get("context") {
        Some((_, c)) => parse_reads(c)?,
        None => Vec::new(),
    };
    let outputs = match map.get("outputs") {
        Some((_, o)) => parse_outputs_map(o)?,
        None => IndexMap::new(),
    };
    let scope = match map.get("scope") {
        Some((_, s)) => Some((s.span, parse_scope(s)?)),
        None => None,
    };
    let criteria = match map.get("criteria") {
        Some((_, c)) => parse_node_criteria(c)?,
        None => Vec::new(),
    };
    let attempts = match map.get("attempts") {
        Some((_, a)) => u32::try_from(a.as_u64("attempts")?)
            .map_err(|_| YamlError::at("invalid-value", a.span, "attempts exceeds u32", None))?,
        None => DEFAULT_NODE_ATTEMPTS,
    };
    let ask = match map.get("ask") {
        Some((_, a)) => Some(parse_ask_policy(a)?),
        None => None,
    };
    let loads = match map.get("loads") {
        Some((_, l)) => Some(parse_loads_policy(l)?),
        None => None,
    };
    let network = match map.get("network") {
        Some((_, n)) => Some(NetworkSpec::parse(n)?),
        None => None,
    };
    let secrets = parse_secret_names_opt(map.get("secrets"))?;
    let mcp = parse_mcp_names_opt(map.get("mcp"))?;
    let environment = match map.get("environment") {
        Some((_, e)) => Some(
            EnvName::parse(e.as_str("environment")?)
                .map_err(|err| YamlError::at("invalid-id", e.span, err.to_string(), None))?,
        ),
        None => None,
    };
    let mut attributes = IndexMap::new();
    if let Some((_, attrs)) = map.get("attributes") {
        for (k, (_, v)) in attrs.as_mapping("attributes")? {
            let vals = match &v.value {
                YamlValue::String(s) => vec![s.clone()],
                YamlValue::Sequence(items) => {
                    let mut list = Vec::new();
                    for item in items {
                        list.push(item.as_scalar_string("attribute item")?);
                    }
                    list
                }
                _ => {
                    return Err(YamlError::at(
                        "yaml-type",
                        v.span,
                        "attribute value must be a string or list of strings",
                        None,
                    ));
                }
            };
            attributes.insert(k.clone(), vals);
        }
    }
    let knowledge_rag = parse_source_ids_opt(map.get("knowledge_rag"))?;
    let limit = LimitKeys::WORKFLOW.read(map, "")?;
    let mut allows_protected_proposal = Vec::new();
    if let Some((_, a)) = map.get("allows_protected_proposal") {
        for item in a.as_seq("allows_protected_proposal")? {
            allows_protected_proposal.push(item.as_str("glob")?.to_string());
        }
    }

    Ok(AgentNode {
        role,
        roles,
        independence,
        prompt,
        skills,
        context,
        outputs,
        permissions,
        scope,
        criteria,
        attempts,
        ask,
        outside_plan: parse_outside_plan(map)?,
        loads,
        network,
        secrets,
        mcp,
        environment,
        attributes,
        knowledge_rag,
        limit,
        allows_protected_proposal,
    })
}

fn parse_command_node(
    id: &NodeId,
    map: &IndexMap<String, (SourceSpan, YamlNode)>,
    span: SourceSpan,
) -> Result<CommandNode, YamlError> {
    reject_unknown_keys(map, node_keys("command"), &format!("command node `{id}`"))?;
    let run = match map.get("run") {
        Some((_, r)) => Some((
            r.span,
            CommandName::parse(r.as_str("run")?)
                .map_err(|e| YamlError::at("invalid-id", r.span, e.to_string(), None))?,
        )),
        None => None,
    };
    let script = match map.get("script") {
        Some((_, s)) => Some((s.span, s.as_str("script")?.to_string())),
        None => None,
    };
    if run.is_some() == script.is_some() {
        return Err(YamlError::at(
            "command-body",
            span,
            format!("command node `{id}` must declare exactly one of `run` or `script`"),
            None,
        ));
    }
    let (if_missing, if_missing_explicit) = match map.get("if_missing") {
        Some((_, im)) => (
            match im.as_str("if_missing")? {
                "fail" => IfMissing::Fail,
                "skip" => IfMissing::Skip,
                other => {
                    return Err(YamlError::at(
                        "invalid-value",
                        im.span,
                        format!("unknown `if_missing` value `{other}`; expected `fail` or `skip`"),
                        None,
                    ));
                }
            },
            true,
        ),
        None => (IfMissing::Fail, false),
    };
    let context = match map.get("context") {
        Some((_, c)) => parse_reads(c)?,
        None => Vec::new(),
    };
    let outputs = match map.get("outputs") {
        Some((_, o)) => parse_outputs_map(o)?,
        None => IndexMap::new(),
    };
    let invariant = match map.get("invariant") {
        Some((_, inv)) => inv.as_bool("invariant")?,
        None => false,
    };
    let permissions = match map.get("permissions") {
        Some((_, p)) => parse_permissions_mode(p)?,
        None => PermissionsMode::Read,
    };
    let scope = match map.get("scope") {
        Some((_, s)) => Some((s.span, parse_scope(s)?)),
        None => None,
    };
    let network = match map.get("network") {
        Some((_, n)) => Some(NetworkSpec::parse(n)?),
        None => None,
    };
    let secrets = parse_secret_names_opt(map.get("secrets"))?;
    let environment = match map.get("environment") {
        Some((_, e)) => Some(
            EnvName::parse(e.as_str("environment")?)
                .map_err(|err| YamlError::at("invalid-id", e.span, err.to_string(), None))?,
        ),
        None => None,
    };
    Ok(CommandNode {
        run,
        script,
        if_missing,
        if_missing_explicit,
        context,
        outputs,
        invariant,
        permissions,
        scope,
        network,
        secrets,
        environment,
    })
}

fn parse_tasks_node(
    id: &NodeId,
    map: &IndexMap<String, (SourceSpan, YamlNode)>,
    span: SourceSpan,
) -> Result<TasksNode, YamlError> {
    refuse_renamed(Place::Step, map)?;
    reject_unknown_keys(map, node_keys("tasks"), &format!("tasks node `{id}`"))?;
    let plan_node = map.get("plan").ok_or_else(|| {
        YamlError::at(
            "missing-key",
            span,
            format!("tasks node `{id}` requires `plan`"),
            None,
        )
    })?;
    let plan_raw = plan_node.1.as_str("tasks.plan")?;
    let plan = if plan_raw == "self" {
        TaskPlanSource::SelfPlan
    } else {
        TaskPlanSource::Ref(plan_raw.to_string())
    };
    let spec = match map.get("spec") {
        Some((_, s)) => {
            let kind = parse_read_string(s.as_str("tasks.spec")?, s.span)?;
            Some((s.span, kind))
        }
        None => None,
    };
    let concurrency = match map.get("concurrency") {
        Some((_, c)) => match &c.value {
            YamlValue::String(s) if s == "auto" => Concurrency::Auto,
            YamlValue::Int(i) if *i >= 1 => Concurrency::Fixed(u32::try_from(*i).unwrap_or(1)),
            _ => {
                return Err(YamlError::at(
                    "invalid-value",
                    c.span,
                    "`concurrency` must be a positive integer or `auto`",
                    None,
                ));
            }
        },
        None => Concurrency::Fixed(1),
    };
    if matches!(plan, TaskPlanSource::SelfPlan) {
        if spec.is_some() {
            return Err(YamlError::at(
                "self-plan-spec",
                span,
                format!("tasks node `{id}` with `plan: self` cannot declare `spec`"),
                Some("remove `spec` or read the plan from a separate planning node".to_string()),
            ));
        }
        if concurrency != Concurrency::Fixed(1) {
            return Err(YamlError::at(
                "self-plan-concurrency",
                span,
                format!("tasks node `{id}` with `plan: self` requires `concurrency: 1`"),
                Some("set `concurrency: 1` or omit `concurrency`".to_string()),
            ));
        }
    }
    let role = match map.get("role") {
        Some((_, r)) => Some(
            AgentName::parse(r.as_str("role")?)
                .map_err(|e| YamlError::at("invalid-id", r.span, e.to_string(), None))?,
        ),
        None => None,
    };
    let prompt = match map.get("prompt") {
        Some((_, p)) => Some((p.span, parse_prompt(p)?)),
        None => None,
    };
    let skills = match map.get("skills") {
        Some((_, s)) => parse_skills(s)?,
        None => Vec::new(),
    };
    let context = match map.get("context") {
        Some((_, c)) => parse_reads(c)?,
        None => Vec::new(),
    };
    let loads = match map.get("loads") {
        Some((_, l)) => Some(parse_loads_policy(l)?),
        None => None,
    };
    let network = match map.get("network") {
        Some((_, n)) => Some(NetworkSpec::parse(n)?),
        None => None,
    };
    let secrets = parse_secret_names_opt(map.get("secrets"))?;
    let mcp = parse_mcp_names_opt(map.get("mcp"))?;
    let attempts = match map.get("attempts") {
        Some((_, a)) => u32::try_from(a.as_u64("attempts")?)
            .map_err(|_| YamlError::at("invalid-value", a.span, "attempts exceeds u32", None))?,
        None => DEFAULT_NODE_ATTEMPTS,
    };
    let environment = match map.get("environment") {
        Some((_, e)) => Some(
            EnvName::parse(e.as_str("environment")?)
                .map_err(|err| YamlError::at("invalid-id", e.span, err.to_string(), None))?,
        ),
        None => None,
    };
    let knowledge_rag = parse_source_ids_opt(map.get("knowledge_rag"))?;
    let limit = LimitKeys::WORKFLOW.read(map, "")?;

    Ok(TasksNode {
        plan,
        plan_span: plan_node.1.span,
        spec,
        role,
        prompt,
        skills,
        context,
        outside_plan: parse_outside_plan(map)?,
        loads,
        network,
        secrets,
        mcp,
        attempts,
        concurrency,
        environment,
        knowledge_rag,
        limit,
    })
}

fn parse_gate_node(
    id: &NodeId,
    map: &IndexMap<String, (SourceSpan, YamlNode)>,
    span: SourceSpan,
) -> Result<GateNode, YamlError> {
    reject_unknown_keys(map, node_keys("gate"), &format!("gate node `{id}`"))?;
    let message = match map.get("message") {
        Some((_, m)) => Some(m.as_str("gate.message")?.to_string()),
        None => None,
    };
    let opts_node = map.get("options").ok_or_else(|| {
        YamlError::at(
            "missing-key",
            span,
            format!("gate `{id}` requires `options`"),
            None,
        )
    })?;
    let mut options = Vec::new();
    for item in opts_node.1.as_seq("gate.options")? {
        options.push(parse_gate_option(item)?);
    }
    let shows = match map.get("shows") {
        Some((_, s)) => parse_reads(s)?,
        None => Vec::new(),
    };
    let recommended_by = match map.get("recommended_by") {
        Some((_, r)) => Some((
            r.span,
            NodeId::parse(r.as_str("recommended_by")?)
                .map_err(|e| YamlError::at("invalid-id", r.span, e.to_string(), None))?,
        )),
        None => None,
    };
    let ask = match map.get("ask") {
        Some((_, a)) => Some(parse_ask_policy(a)?),
        None => None,
    };
    let external = match map.get("external") {
        Some((_, e)) => match e.as_str("gate.external")? {
            "pull_request" => Some(ExternalGateKind::PullRequest),
            other => {
                return Err(YamlError::at(
                    "invalid-value",
                    e.span,
                    format!("unknown `external` value `{other}`; expected `pull_request`"),
                    None,
                ));
            }
        },
        None => None,
    };
    let expires = match map.get("expires") {
        Some((_, e)) => Some(parse_duration_node(e, "gate.expires")?),
        None => None,
    };
    let on_expiry = match map.get("on_expiry") {
        Some((_, oe)) => Some((
            oe.span,
            OptionId::parse(oe.as_str("gate.on_expiry")?)
                .map_err(|e| YamlError::at("invalid-id", oe.span, e.to_string(), None))?,
        )),
        None => None,
    };
    let mut approvers = Vec::new();
    if let Some((_, a)) = map.get("approvers") {
        for item in a.as_seq("gate.approvers")? {
            approvers.push(item.as_str("approver")?.to_string());
        }
    }

    Ok(GateNode {
        message,
        options,
        shows,
        recommended_by,
        ask,
        external,
        expires,
        on_expiry,
        approvers,
    })
}

fn parse_gate_option(node: &YamlNode) -> Result<GateOption, YamlError> {
    let map = node.as_mapping("gate option")?;
    reject_unknown_keys(
        map,
        &["id", "label", "to", "max", "requires", "fits", "on"],
        "gate option",
    )?;
    let id_node = map.get("id").ok_or_else(|| {
        YamlError::at("missing-key", node.span, "gate option requires `id`", None)
    })?;
    let id = OptionId::parse(id_node.1.as_str("option.id")?)
        .map_err(|e| YamlError::at("invalid-id", id_node.1.span, e.to_string(), None))?;
    let label = match map.get("label") {
        Some((_, l)) => l.as_str("option.label")?.to_string(),
        None => id.as_str().to_string(),
    };
    let to = match map.get("to") {
        Some((_, t)) => Some((
            t.span,
            NodeId::parse(t.as_str("option.to")?)
                .map_err(|e| YamlError::at("invalid-id", t.span, e.to_string(), None))?,
        )),
        None => None,
    };
    let max =
        match map.get("max") {
            Some((_, m)) => Some(u32::try_from(m.as_u64("option.max")?).map_err(|_| {
                YamlError::at("invalid-value", m.span, "option.max exceeds u32", None)
            })?),
            None => None,
        };
    let requires = match map.get("requires") {
        Some((_, r)) => {
            let raw = r.as_str("option.requires")?.to_string();
            let expr = parse_expr(&raw)
                .map_err(|e| YamlError::at("expr-syntax", r.span, e.to_string(), None))?;
            Some((r.span, expr, raw))
        }
        None => None,
    };
    let fits = match map.get("fits") {
        Some((_, f)) => {
            let raw = f.as_str("option.fits")?.to_string();
            let expr = parse_expr(&raw)
                .map_err(|e| YamlError::at("expr-syntax", f.span, e.to_string(), None))?;
            Some((f.span, expr, raw))
        }
        None => None,
    };
    let on = match map.get("on") {
        Some((_, value)) => {
            let items = match &value.value {
                YamlValue::Sequence(items) => items.as_slice(),
                _ => std::slice::from_ref(value),
            };
            let mut signals = Vec::with_capacity(items.len());
            for item in items {
                let signal = item
                    .as_str("option.on")?
                    .parse::<PullRequestSignal>()
                    .map_err(|why| YamlError::at("invalid-value", item.span, why, None))?;
                signals.push(signal);
            }
            PullRequestSignal::validate_all(&signals)
                .map_err(|why| YamlError::at("invalid-value", value.span, why, None))?;
            signals
        }
        None => Vec::new(),
    };
    Ok(GateOption {
        id,
        span: node.span,
        label,
        to,
        max,
        requires,
        fits,
        on,
    })
}

fn parse_call_node(
    id: &NodeId,
    map: &IndexMap<String, (SourceSpan, YamlNode)>,
    span: SourceSpan,
) -> Result<CallNode, YamlError> {
    reject_unknown_keys(map, node_keys("call"), &format!("call node `{id}`"))?;
    let wf_node = map.get("workflow").ok_or_else(|| {
        YamlError::at(
            "missing-key",
            span,
            format!("call node `{id}` requires `workflow`"),
            None,
        )
    })?;
    let workflow = WorkflowName::parse(wf_node.1.as_str("call.workflow")?)
        .map_err(|e| YamlError::at("invalid-id", wf_node.1.span, e.to_string(), None))?;
    let mut inputs = IndexMap::new();
    if let Some((_, ins)) = map.get("inputs") {
        for (k, (kspan, v)) in ins.as_mapping("call.inputs")? {
            let in_name = InputName::parse(k)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            inputs.insert(in_name, v.as_scalar_string("call input value")?);
        }
    }
    let mut gates = IndexMap::new();
    if let Some((_, gs)) = map.get("gates") {
        for (k, (kspan, v)) in gs.as_mapping("call.gates")? {
            let g_id = NodeId::parse(k)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            gates.insert(g_id, v.as_scalar_string("call gate binding")?);
        }
    }
    Ok(CallNode {
        workflow,
        inputs,
        gates,
    })
}

fn parse_pr_node(
    id: &NodeId,
    map: &IndexMap<String, (SourceSpan, YamlNode)>,
) -> Result<PullRequestNode, YamlError> {
    reject_unknown_keys(
        map,
        node_keys("pull_request"),
        &format!("pull_request node `{id}`"),
    )?;
    let title = match map.get("title") {
        Some((_, t)) => Some(t.as_str("pull_request.title")?.to_string()),
        None => None,
    };
    let draft = match map.get("draft") {
        Some((_, d)) => d.as_bool("pull_request.draft")?,
        None => false,
    };
    let base = match map.get("base") {
        Some((_, b)) => Some(b.as_str("pull_request.base")?.to_string()),
        None => None,
    };
    let set = match map.get("set") {
        Some((span, _)) if title.is_some() || base.is_some() || map.contains_key("draft") => {
            return Err(YamlError::at(
                "invalid-value",
                *span,
                format!("pull request step `{id}` combines `set` with publication fields"),
                Some("use `set` alone to update a PR, or omit it to publish one".to_string()),
            ));
        }
        Some((_, value)) => Some(parse_pr_settings(value)?),
        None => None,
    };
    Ok(PullRequestNode {
        title,
        draft,
        base,
        set,
    })
}

fn parse_pr_settings(node: &YamlNode) -> Result<PullRequestSettings, YamlError> {
    let map = node.as_mapping("pull_request.set")?;
    reject_unknown_keys(
        map,
        &["draft", "wip", "auto_merge", "queued"],
        "pull_request.set",
    )?;
    let read = |key: &str| {
        map.get(key)
            .map(|(_, value)| value.as_bool(&format!("pull_request.set.{key}")))
            .transpose()
    };
    let settings = PullRequestSettings {
        draft: read("draft")?,
        wip: read("wip")?,
        auto_merge: read("auto_merge")?,
        queued: read("queued")?,
    };
    settings
        .validate()
        .map_err(|why| YamlError::at("invalid-value", node.span, why, None))?;
    Ok(settings)
}

fn parse_permissions_mode(node: &YamlNode) -> Result<PermissionsMode, YamlError> {
    match node.as_str("permissions")? {
        "read" => Ok(PermissionsMode::Read),
        "edit" => Ok(PermissionsMode::Edit),
        other => Err(YamlError::at(
            "invalid-value",
            node.span,
            format!("unknown `permissions` value `{other}`; expected `read` or `edit`"),
            None,
        )),
    }
}

fn parse_scope(node: &YamlNode) -> Result<ScopeSpec, YamlError> {
    match &node.value {
        YamlValue::String(s) => match s.as_str() {
            "tree" => Ok(ScopeSpec::Tree),
            "run" => Ok(ScopeSpec::Run),
            "test_paths" => Ok(ScopeSpec::TestPaths),
            other => Err(YamlError::at(
                "invalid-scope",
                node.span,
                format!("unknown `scope` `{other}`; expected a list of globs, `tree`, `run`, or `test_paths`"),
                None,
            )),
        },
        YamlValue::Sequence(items) => {
            let mut globs = Vec::new();
            for item in items {
                globs.push(item.as_str("scope glob")?.to_string());
            }
            Ok(ScopeSpec::Globs(globs))
        }
        _ => Err(YamlError::at(
            "yaml-type",
            node.span,
            "scope must be a list of globs, `tree`, `run`, or `test_paths`",
            None,
        )),
    }
}

fn parse_prompt(node: &YamlNode) -> Result<PromptSource, YamlError> {
    match &node.value {
        YamlValue::String(s) => Ok(PromptSource::Inline(s.clone())),
        YamlValue::Mapping(map) => {
            reject_unknown_keys(map, &["file"], "prompt")?;
            let f = map.get("file").ok_or_else(|| {
                YamlError::at(
                    "missing-key",
                    node.span,
                    "prompt mapping requires `file`",
                    None,
                )
            })?;
            Ok(PromptSource::File(f.1.as_str("prompt.file")?.to_string()))
        }
        _ => Err(YamlError::at(
            "yaml-type",
            node.span,
            "prompt must be text or `{ file: <path> }`",
            None,
        )),
    }
}

fn parse_skills(node: &YamlNode) -> Result<Vec<SkillRef>, YamlError> {
    let mut out = Vec::new();
    for item in node.as_seq("skills")? {
        match &item.value {
            YamlValue::String(s) => {
                let name = SkillName::parse(s)
                    .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?;
                out.push(SkillRef {
                    span: item.span,
                    name,
                    when: None,
                });
            }
            YamlValue::Mapping(map) => {
                reject_unknown_keys(map, &["use", "when"], "skill entry")?;
                let u = map.get("use").ok_or_else(|| {
                    YamlError::at("missing-key", item.span, "skill entry requires `use`", None)
                })?;
                let name = SkillName::parse(u.1.as_str("skill.use")?)
                    .map_err(|e| YamlError::at("invalid-id", u.1.span, e.to_string(), None))?;
                let when =
                    match map.get("when") {
                        Some((_, w)) => Some(parse_expr(w.as_str("skill.when")?).map_err(|e| {
                            YamlError::at("expr-syntax", w.span, e.to_string(), None)
                        })?),
                        None => None,
                    };
                out.push(SkillRef {
                    span: item.span,
                    name,
                    when,
                });
            }
            _ => {
                return Err(YamlError::at(
                    "yaml-type",
                    item.span,
                    "skill entry must be a skill name or `{ use: <name>, when: <expr> }`",
                    None,
                ));
            }
        }
    }
    Ok(out)
}

fn parse_reads(node: &YamlNode) -> Result<Vec<ReadSpec>, YamlError> {
    let mut out = Vec::new();
    for item in node.as_seq("reads")? {
        out.push(parse_read(item)?);
    }
    Ok(out)
}

fn parse_read(node: &YamlNode) -> Result<ReadSpec, YamlError> {
    match &node.value {
        YamlValue::String(s) => Ok(ReadSpec {
            span: node.span,
            kind: parse_read_string(s, node.span)?,
            when: None,
        }),
        YamlValue::Mapping(map) => {
            if let Some((_, inner)) = map.get("read") {
                reject_unknown_keys(map, &["read", "when"], "conditioned read")?;
                let mut base = parse_read(inner)?;
                if let Some((_, w)) = map.get("when") {
                    base.when =
                        Some(parse_expr(w.as_str("read.when")?).map_err(|e| {
                            YamlError::at("expr-syntax", w.span, e.to_string(), None)
                        })?);
                }
                return Ok(base);
            }
            if let Some((_, f)) = map.get("file") {
                reject_unknown_keys(map, &["file", "optional"], "file read")?;
                let optional = match map.get("optional") {
                    Some((_, o)) => o.as_bool("optional")?,
                    None => false,
                };
                return Ok(ReadSpec {
                    span: node.span,
                    kind: ReadKind::File {
                        path: f.as_str("file")?.to_string(),
                        optional,
                    },
                    when: None,
                });
            }
            if let Some((_, fs)) = map.get("files") {
                reject_unknown_keys(map, &["files", "optional"], "files read")?;
                let optional = match map.get("optional") {
                    Some((_, o)) => o.as_bool("optional")?,
                    None => false,
                };
                return Ok(ReadSpec {
                    span: node.span,
                    kind: ReadKind::Files {
                        glob: fs.as_str("files")?.to_string(),
                        optional,
                    },
                    when: None,
                });
            }
            if let Some((_, c)) = map.get("command") {
                reject_unknown_keys(map, &["command"], "command read")?;
                let cmd = CommandName::parse(c.as_str("command")?)
                    .map_err(|e| YamlError::at("invalid-id", c.span, e.to_string(), None))?;
                return Ok(ReadSpec {
                    span: node.span,
                    kind: ReadKind::Command(cmd),
                    when: None,
                });
            }
            Err(YamlError::at(
                "invalid-read",
                node.span,
                "unknown read mapping; expected `file`, `files`, `command`, or `read`",
                None,
            ))
        }
        _ => Err(YamlError::at(
            "yaml-type",
            node.span,
            "read must be a reference string or mapping",
            None,
        )),
    }
}

pub(crate) fn parse_read_string(raw: &str, span: SourceSpan) -> Result<ReadKind, YamlError> {
    match raw {
        "findings" => return Ok(ReadKind::Findings),
        "changes" => return Ok(ReadKind::Changes),
        "failure" => return Ok(ReadKind::Failure),
        "pull_request" => return Ok(ReadKind::PullRequest),
        _ => {}
    }
    let (trimmed, optional) = match raw.strip_suffix('?') {
        Some(t) => (t, true),
        None => (raw, false),
    };
    if let Some(rest) = trimmed.strip_prefix("nodes.") {
        let Some((node_s, out_s)) = rest.split_once('.') else {
            return Err(YamlError::at(
                "invalid-read",
                span,
                format!("node output read `{raw}` must have form `nodes.<node>.<output>[?]`"),
                None,
            ));
        };
        let node = NodeId::parse(node_s)
            .map_err(|e| YamlError::at("invalid-id", span, e.to_string(), None))?;
        let output = OutputName::parse(out_s)
            .map_err(|e| YamlError::at("invalid-id", span, e.to_string(), None))?;
        return Ok(ReadKind::NodeOutput {
            node,
            output,
            optional,
        });
    }
    if let Some(in_s) = trimmed.strip_prefix("inputs.") {
        let name = InputName::parse(in_s)
            .map_err(|e| YamlError::at("invalid-id", span, e.to_string(), None))?;
        return Ok(ReadKind::Input { name, optional });
    }
    Err(YamlError::at(
        "invalid-read",
        span,
        format!("unknown read `{raw}`"),
        None,
    ))
}

fn parse_outputs_map(node: &YamlNode) -> Result<IndexMap<OutputName, OutputType>, YamlError> {
    let mut out = IndexMap::new();
    for (name, (kspan, ty_node)) in node.as_mapping("outputs")? {
        let id = OutputName::parse(name)
            .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
        let ty = match ty_node.as_str("output type")? {
            "text" => OutputType::Text,
            "bool" => OutputType::Bool,
            "int" => OutputType::Int,
            "paths" => OutputType::Paths,
            "tasks" => OutputType::Document(DocumentKind::Tasks),
            "spec" => OutputType::Document(DocumentKind::Spec),
            "findings" => OutputType::Document(DocumentKind::Findings),
            "questions" => OutputType::Document(DocumentKind::Questions),
            "recommendation" => OutputType::Document(DocumentKind::Recommendation),
            other => {
                return Err(YamlError::at(
                    "invalid-output-type",
                    ty_node.span,
                    format!("unknown output type `{other}`"),
                    None,
                ));
            }
        };
        out.insert(id, ty);
    }
    Ok(out)
}

fn parse_node_criteria(node: &YamlNode) -> Result<Vec<NodeCriterion>, YamlError> {
    let mut out = Vec::new();
    for item in node.as_seq("criteria")? {
        let map = item.as_mapping("criterion")?;
        reject_unknown_keys(map, &["run", "cmd", "expect", "proves"], "node criterion")?;
        let proves = map
            .get("proves")
            .ok_or_else(|| {
                YamlError::at(
                    "missing-key",
                    item.span,
                    "criterion requires `proves`",
                    None,
                )
            })?
            .1
            .as_str("criterion.proves")?
            .to_string();
        let count = usize::from(map.contains_key("run"))
            + usize::from(map.contains_key("cmd"))
            + usize::from(map.contains_key("expect"));
        if count != 1 {
            return Err(YamlError::at(
                "invalid-criterion",
                item.span,
                "criterion must declare exactly one of `run`, `cmd`, or `expect`",
                None,
            ));
        }
        if let Some((_, r)) = map.get("run") {
            let run = CommandName::parse(r.as_str("criterion.run")?)
                .map_err(|e| YamlError::at("invalid-id", r.span, e.to_string(), None))?;
            out.push(NodeCriterion::Run {
                span: item.span,
                run,
                proves,
            });
        } else if let Some((_, c)) = map.get("cmd") {
            out.push(NodeCriterion::Cmd {
                span: item.span,
                cmd: c.as_str("criterion.cmd")?.to_string(),
                proves,
            });
        } else if let Some((_, e)) = map.get("expect") {
            let raw = e.as_str("criterion.expect")?.to_string();
            let expr = parse_expr(&raw)
                .map_err(|err| YamlError::at("expr-syntax", e.span, err.to_string(), None))?;
            out.push(NodeCriterion::Expect {
                span: item.span,
                expr,
                raw,
                proves,
            });
        }
    }
    Ok(out)
}

fn parse_secret_names_opt(
    entry: Option<&(SourceSpan, YamlNode)>,
) -> Result<Vec<SecretName>, YamlError> {
    let mut out = Vec::new();
    if let Some((_, node)) = entry {
        for item in node.as_seq("secrets")? {
            out.push(
                SecretName::parse(item.as_str("secret name")?)
                    .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?,
            );
        }
    }
    Ok(out)
}

fn parse_mcp_names_opt(
    entry: Option<&(SourceSpan, YamlNode)>,
) -> Result<Vec<McpServerName>, YamlError> {
    let mut out = Vec::new();
    if let Some((_, node)) = entry {
        for item in node.as_seq("mcp")? {
            out.push(
                McpServerName::parse(item.as_str("mcp server name")?)
                    .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?,
            );
        }
    }
    Ok(out)
}

fn parse_source_ids_opt(
    entry: Option<&(SourceSpan, YamlNode)>,
) -> Result<Vec<SourceId>, YamlError> {
    let mut out = Vec::new();
    if let Some((_, node)) = entry {
        for item in node.as_seq("knowledge_rag")? {
            out.push(
                SourceId::parse(item.as_str("source id")?)
                    .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?,
            );
        }
    }
    Ok(out)
}

/// Renders a valid starter workflow skeleton for `yunta new <name> --shape <shape>`.
///
/// Single source of truth shared across CLI, engine, and tests.
fn yaml_scalar(text: &str) -> String {
    serde_saphyr::to_string(&text)
        .map(|s| s.trim_end().to_string())
        .unwrap_or_else(|_| serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string()))
}

#[must_use]
pub fn workflow_skeleton(name: &str, shape: &str) -> String {
    match shape {
        "lint-fix" => {
            let desc = yaml_scalar(&format!("Run check and fix failures ({name})."));
            format!(
                "version: 1\n\
                 description: {desc}\n\
                 defaults:\n\
                 \x20 role: builder\n\
                 \x20 on_failure: {{ \"*\": ask }}\n\
                 nodes:\n\
                 \x20 check:\n\
                 \x20   kind: command\n\
                 \x20   run: test\n\
                 \x20   on_failure:\n\
                 \x20     command: {{ to: fix, max: 3 }}\n\
                 \x20 fix:\n\
                 \x20   kind: agent\n\
                 \x20   standby: true\n\
                 \x20   permissions: edit\n\
                 \x20   scope: tree\n\
                 \x20   prompt: Fix the failing check.\n"
            )
        }
        "tasks" => {
            let desc = yaml_scalar(&format!("Plan, approve, and execute tasks ({name})."));
            format!(
                "version: 1\n\
                 description: {desc}\n\
                 defaults:\n\
                 \x20 role: builder\n\
                 \x20 on_failure: {{ \"*\": ask }}\n\
                 nodes:\n\
                 \x20 plan:\n\
                 \x20   kind: agent\n\
                 \x20   prompt: Write a verified task plan.\n\
                 \x20   outputs:\n\
                 \x20     tasks: tasks\n\
                 \x20 approve:\n\
                 \x20   kind: gate\n\
                 \x20   shows: [nodes.plan.tasks]\n\
                 \x20   options:\n\
                 \x20     - {{ id: approve, label: Approve plan }}\n\
                 \x20     - {{ id: adjust, label: Adjust plan, to: plan, max: 3 }}\n\
                 \x20 implement:\n\
                 \x20   kind: tasks\n\
                 \x20   plan: nodes.plan.tasks\n\
                 \x20   after: [approve]\n\
                 \x20   prompt: Implement the assigned task.\n"
            )
        }
        _ => {
            let desc = yaml_scalar(&format!("Single-node workflow ({name})."));
            format!(
                "version: 1\n\
                 description: {desc}\n\
                 defaults:\n\
                 \x20 role: builder\n\
                 \x20 on_failure: {{ \"*\": ask }}\n\
                 nodes:\n\
                 \x20 work:\n\
                 \x20   kind: agent\n\
                 \x20   permissions: edit\n\
                 \x20   scope: tree\n\
                 \x20   prompt: Complete the requested change.\n"
            )
        }
    }
}

#[cfg(test)]
mod pull_request_tests {
    use super::*;

    /// Reached by: `crates/domain/src/pull_request.rs`
    #[test]
    fn pull_request_settings_have_one_unambiguous_effect() {
        let parse = |fields: &str| {
            parse_workflow(&format!(
                "version: 1\nnodes:\n  pr: {{kind: pull_request, {fields}}}\n"
            ))
        };
        for fields in [
            "set: {}",
            "set: false",
            "set: {draft: 'true'}",
            "set: {priority: true}",
            "set: {queued: true}",
            "set: {auto_merge: true, draft: true}",
            "set: {auto_merge: true, wip: true}",
            "set: {draft: false}, draft: false",
            "set: {draft: true}, title: New",
            "set: {draft: false}, base: main",
        ] {
            let error = parse(fields).unwrap_err();
            assert_eq!(error.line, 3, "{fields}: {error}");
        }
        parse("set: {draft: false, wip: false, auto_merge: true}").unwrap();
        parse("set: {draft: true, wip: true, auto_merge: false, queued: false}").unwrap();
        parse("draft: false, base: main, title: New").unwrap();
    }

    /// Reached by: `crates/domain/src/pull_request.rs`
    #[test]
    fn pull_request_signal_errors_point_to_the_option() {
        for on in [
            "[]",
            "unknown",
            "null",
            "true",
            "[ci_passed, ci_passed]",
            "[ci_passed, ci_failed]",
        ] {
            let source = format!(
                "version: 1\nnodes:\n  watch:\n    kind: gate\n    external: pull_request\n    options:\n      - {{id: go, on: {on}}}\n"
            );
            let error = parse_workflow(&source).unwrap_err();
            assert_eq!(error.line, 7, "{on}: {error}");
        }
    }
}

#[cfg(test)]
mod skeleton_tests {
    use super::*;
    use crate::check::{check_workflow, CheckContext};
    use crate::config::{parse_config, resolve_layers, ConfigScope};

    #[test]
    fn every_workflow_skeleton_parses_and_passes_static_check() {
        let cfg_layer = parse_config(
            "version: 1\nagent_profiles:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\ncommands:\n  test:\n    cmd: \"cargo test\"\n",
            ConfigScope::Project,
        )
        .unwrap();
        let cfg = resolve_layers(&[cfg_layer]);
        for shape in ["one-node", "lint-fix", "tasks"] {
            let yaml = workflow_skeleton("demo", shape);
            let wf = parse_workflow(&yaml)
                .unwrap_or_else(|e| panic!("skeleton `{shape}` failed to parse: {e}"));
            let checked = check_workflow(wf, &cfg, &CheckContext::default());
            assert!(
                checked.is_ok(),
                "skeleton `{shape}` failed static check: {:?}",
                checked.err()
            );
        }
    }
}
