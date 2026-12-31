//! Static workflow checker (`check`), pack-contents validator, and walk simulator.
//!
//! Enforces every closed rule in [`CheckRule`] before a single token is spent,
//! enumerating gate combinations (capped at 10,000) to prove reads, routes,
//! findings settlement, invariants, `fits` ceilings, visit budgets, and
//! `untrusted-safe` boundaries across every reachable walk.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use indexmap::IndexMap;
use serde::Serialize;

use crate::breakdown::counted;
use crate::config::{AskPolicy, Config, HostConfig, RunConfig};
use crate::document::{DocumentKind, PackManifest};
use crate::event::FailureKind;
use crate::expr::{
    collect_refs, eval_expr, eval_fits, expr_calls_open, extract_templates, gate_enum_type,
    type_check_expr, Expr, ExprType, ExprValue, FitsOutcome, MapValueEnv, RefPath, TypeEnv,
};
use crate::id::{AgentName, FactName, NodeId, NodePath, OptionId, OutputName};
use crate::network::NetworkSpec;
use crate::workflow::{
    FailureRoute, GateNode, GateOption, IfMissing, Independence, InputType, Node, NodeCriterion,
    NodeKind, OutputType, PermissionsMode, PromptSource, ReadKind, ScopeSpec, TaskPlanSource,
    Workflow,
};
use crate::yaml::SourceSpan;

/// Maximum gate answer combinations enumerated by `check` before refusing.
pub const MAX_GATE_COMBINATIONS: usize = 10_000;

/// Checking security profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CheckProfile {
    #[default]
    Standard,
    UntrustedSafe,
}

/// Closed set of static workflow validation rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckRule {
    ForwardAcyclic,
    BoundedRoutes,
    FailureRouted,
    FindingsAreSettled,
    ReadsResolve,
    WhenReadsEarlier,
    InvariantStandalone,
    RouteTargetValid,
    RouteTargetBuilds,
    StandbyReady,
    FitsReadsOnRoute,
    FitsHasCeiling,
    ExternalOptions,
    ExpiryOptionExists,
    RecommenderMatches,
    MenuCanHold,
    WritersHaveScope,
    KnownNames,
    CapsDeclared,
    PackContentsListed,
    UntrustedSafe,
    ExprType,
    GateCombinations,
}

impl CheckRule {
    /// Canonical kebab-case rule name printed in diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ForwardAcyclic => "forward-acyclic",
            Self::BoundedRoutes => "bounded-routes",
            Self::FailureRouted => "failure-routed",
            Self::FindingsAreSettled => "findings-are-settled",
            Self::ReadsResolve => "reads-resolve",
            Self::WhenReadsEarlier => "when-reads-earlier",
            Self::InvariantStandalone => "invariant-standalone",
            Self::RouteTargetValid => "route-target-valid",
            Self::RouteTargetBuilds => "route-target-builds",
            Self::StandbyReady => "standby-ready",
            Self::FitsReadsOnRoute => "fits-reads-on-route",
            Self::FitsHasCeiling => "fits-has-ceiling",
            Self::ExternalOptions => "external-options",
            Self::ExpiryOptionExists => "expiry-option-exists",
            Self::RecommenderMatches => "recommender-matches",
            Self::MenuCanHold => "menu-can-hold",
            Self::WritersHaveScope => "writers-have-scope",
            Self::KnownNames => "known-names",
            Self::CapsDeclared => "caps-declared",
            Self::PackContentsListed => "pack-contents-listed",
            Self::UntrustedSafe => "untrusted-safe",
            Self::ExprType => "expr-type",
            Self::GateCombinations => "gate-combinations",
        }
    }
}

/// One static validation failure carrying rule, source location, explanation, and fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckDiagnostic {
    pub rule: CheckRule,
    pub span: SourceSpan,
    pub node: Option<NodeId>,
    pub message: String,
    pub fix: String,
}

impl std::fmt::Display for CheckDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let where_str = match &self.node {
            Some(n) => format!(
                "node `{n}` at line {}:{}",
                self.span.start_line.max(1),
                self.span.start_col.max(1)
            ),
            None => format!(
                "line {}:{}",
                self.span.start_line.max(1),
                self.span.start_col.max(1)
            ),
        };
        write!(
            f,
            "[{}] ({where_str}): {}; fix: {}",
            self.rule.as_str(),
            self.message,
            self.fix
        )
    }
}

/// A validated workflow paired with its precomputed forward DAG and invariant list.
#[derive(Debug, Clone)]
pub struct CheckedWorkflow {
    pub workflow: Workflow,
    /// Direct forward dependencies (`node -> dependencies that must finish before it`).
    pub forward_deps: IndexMap<NodeId, BTreeSet<NodeId>>,
    /// Topological order of all non-invariant, non-standby nodes (plus standby nodes).
    pub topo_order: Vec<NodeId>,
    /// Invariant node ids (run in delivery judgment, never part of the forward walk).
    pub invariants: Vec<NodeId>,
    /// Required node reads per node (including prompt files, tasks prompts, and pull request titles).
    pub required_reads: IndexMap<NodeId, BTreeSet<NodeId>>,
    /// When `true` (for example under active `OrgPolicy::no_self_approval`), pre-supplied
    /// `RunState.given_gates` answers and fit-based auto-reopenings are ignored so every
    /// gate requires fresh human confirmation.
    pub ignore_given_gates: bool,
    /// Resolved outputs for `NodeKind::Call` nodes inferred from their target workflows.
    pub call_outputs: IndexMap<NodeId, IndexMap<OutputName, OutputType>>,
    /// Calls whose forward walk can edit, including through a nested call.
    writing_calls: BTreeSet<NodeId>,
    /// Calls whose workflow has a gate a person may have to answer, also in a nested call.
    asking_calls: BTreeSet<NodeId>,
    /// Calls whose workflow has a step that builds a plan, also in a nested call.
    building_calls: BTreeSet<NodeId>,
    /// Calls whose workflow has a review of the changes, also in a nested call.
    reviewing_calls: BTreeSet<NodeId>,
    scalar_outputs: BTreeSet<OutputName>,
}

/// Traverse either the structural graph or the graph including predicate producers.
fn graph_ancestors(deps: &IndexMap<NodeId, BTreeSet<NodeId>>, node: &NodeId) -> BTreeSet<NodeId> {
    let mut seen = BTreeSet::new();
    let mut stack: Vec<_> = deps.get(node).into_iter().flatten().collect();
    while let Some(current) = stack.pop() {
        if seen.insert(current.clone()) {
            stack.extend(deps.get(current).into_iter().flatten());
        }
    }
    seen
}

impl CheckedWorkflow {
    /// Calls contribute the capabilities of their checked workflows to delivery ordering.
    pub(crate) fn can_edit(&self, id: &NodeId, node: &Node) -> bool {
        node.writes_tree() || self.writing_calls.contains(id)
    }

    pub(crate) fn may_ask_inside(&self, call: &NodeId) -> bool {
        self.asking_calls.contains(call)
    }

    /// Whether a workflow `call` runs has a step that builds a plan.
    #[cfg(feature = "full")]
    pub(crate) fn builds_a_plan_inside(&self, call: &NodeId) -> bool {
        self.building_calls.contains(call)
    }

    /// Whether agents look at the changes of the run in this step or in a workflow it calls.
    #[cfg(feature = "full")]
    pub(crate) fn reviews(&self, id: &NodeId, node: &Node) -> bool {
        node.is_a_review() || self.reviewing_calls.contains(id)
    }

    /// Whether agents build a plan in this workflow or in one it calls.
    pub fn builds_a_plan(&self) -> bool {
        let mut kinds = self.workflow.nodes.values().map(|node| &node.kind);
        !self.building_calls.is_empty() || kinds.any(|kind| matches!(kind, NodeKind::Tasks(_)))
    }

    /// Whether `node` is an agent that changes files with a plan that `writer` gives in front of it.
    pub(crate) fn works_from_a_plan(&self, node: &Node, writer: &NodeId) -> bool {
        let NodeKind::Agent(agent) = &node.kind else {
            return false;
        };
        let given = self.declared_outputs_for(writer);
        let is_a_plan = |read: &ReadKind| match read {
            ReadKind::NodeOutput { node, output, .. } => {
                let given = given.get(output);
                node == writer && given == Some(&OutputType::Document(DocumentKind::Tasks))
            }
            _ => false,
        };
        agent.permissions == PermissionsMode::Edit
            && agent.context.iter().any(|read| is_a_plan(&read.kind))
    }

    /// Whether an agent of this workflow works from a plan that `writer` gives.
    #[must_use]
    pub fn is_worked_from(&self, writer: &NodeId) -> bool {
        let mut nodes = self.workflow.nodes.values();
        nodes.any(|node| self.works_from_a_plan(node, writer))
    }

    /// Returns declared outputs for `node`, including resolved outputs of `NodeKind::Call` nodes.
    pub fn declared_outputs_for(&self, id: &NodeId) -> IndexMap<OutputName, OutputType> {
        if let Some(call_outs) = self.call_outputs.get(id) {
            return call_outs.clone();
        }
        self.workflow
            .nodes
            .get(id)
            .map(Node::declared_outputs)
            .unwrap_or_default()
    }
    /// Returns all transitive forward ancestors of `node`.
    pub fn ancestors(&self, node: &NodeId) -> BTreeSet<NodeId> {
        graph_ancestors(&self.forward_deps, node)
    }

    /// Returns whether `node` has a required read of `producer`.
    pub fn has_required_read(&self, node: &NodeId, producer: &NodeId) -> bool {
        self.required_reads
            .get(node)
            .is_some_and(|reqs| reqs.contains(producer))
    }

    /// Returns whether `name` is a declared workflow output whose statically checked type is a
    /// publishable scalar (`bool`, `int`, `text`, or `enum`, including optional scalar
    /// expressions). Returns `false` for undeclared outputs and non-scalar types (`paths`,
    /// `list<text>`, or documents).
    pub fn is_scalar_output(&self, name: &OutputName) -> bool {
        self.scalar_outputs.contains(name)
    }
}

/// Prompt file validation metadata for a workflow: `(known_prompt_files, prompt_file_contents)`.
pub type PromptFilesMetadata = (Option<BTreeSet<String>>, BTreeMap<String, String>);

/// Context passed into [`check_workflow`] beyond the workflow and config.
#[derive(Debug, Clone, Default)]
pub struct CheckContext {
    pub profile: CheckProfile,
    /// Known workflow names available for `call` nodes.
    pub known_workflows: BTreeSet<String>,
    /// When `true`, `known_workflows` is exhaustive even if empty (unknown called workflows fail closed).
    pub known_workflows_authoritative: bool,
    /// Known prompt files relative to the workflow directory (when checked on disk).
    pub known_prompt_files: Option<BTreeSet<String>>,
    /// Loaded contents of prompt files relative to the workflow directory for `${...}` checking.
    pub prompt_file_contents: BTreeMap<String, String>,
    /// Current nested `call` depth (0 for top-level workflow).
    pub call_depth: u32,
    /// Name of the workflow currently being checked (when known), used for static cycle rejection.
    pub current_workflow: Option<String>,
    /// Active workflow names along the static `call` stack leading to this check.
    pub call_stack: Vec<String>,
    /// Preloaded workflows reachable via `NodeKind::Call`, keyed by workflow name.
    pub called_workflows: BTreeMap<String, Workflow>,
    /// The source revisions that supplied the preloaded definitions, when read from a store.
    pub called_revisions: BTreeMap<String, String>,
    /// Prompt file validation metadata per called workflow name.
    pub called_workflow_prompts: BTreeMap<String, PromptFilesMetadata>,
    /// Parse errors for reachable called workflows that exist on disk but failed YAML parsing.
    pub called_workflow_errors: BTreeMap<String, String>,
    /// Current hierarchical call path prefix when statically checking a called sub-workflow.
    pub call_path_prefix: Option<NodePath>,
    /// Run-level agent profile overrides (including hierarchical `call/node` keys) applied per invocation path.
    pub agent_profile_overrides: BTreeMap<String, AgentName>,
    /// Rehydrated called workflows pinned by exact invocation [`NodePath`] (takes precedence over
    /// `called_workflows` by name during replay when two calls resolved different digests).
    pub called_workflows_by_path: BTreeMap<NodePath, Workflow>,
    /// Rehydrated prompt file metadata pinned by exact invocation [`NodePath`].
    pub called_workflow_prompts_by_path: BTreeMap<NodePath, PromptFilesMetadata>,
}

/// Validates `workflow` against `config` and `ctx`, returning a [`CheckedWorkflow`]
/// or all collected [`CheckDiagnostic`]s in one pass.
pub fn check_workflow(
    workflow: Workflow,
    config: &Config,
    ctx: &CheckContext,
) -> Result<CheckedWorkflow, Vec<CheckDiagnostic>> {
    check_workflow_with_callees::<true>(workflow, config, ctx)
}

/// Validates a workflow a run recorded against the run config it froze. Leaves out the checks
/// that read the host config (declared secrets, provider efforts): they ran when the run
/// started, and each launch resolves them again from the live host config.
pub fn check_recorded_workflow(
    workflow: Workflow,
    config: &RunConfig,
    ctx: &CheckContext,
) -> Result<CheckedWorkflow, Vec<CheckDiagnostic>> {
    let output_memo = std::cell::RefCell::new(MemoTable::default());
    let checked_memo = std::cell::RefCell::new(CheckedCallMemo::default());
    let frame = CallFrame::from(ctx);
    let (res, _reachable, _cycle_targets) = check_workflow_inner::<true>(
        &workflow,
        config,
        None,
        ctx,
        &frame,
        &output_memo,
        &checked_memo,
    );
    res.map(|analysis| analysis.bind(workflow))
}

/// Validates a standalone `workflow` against `config` at `profile` with no called
/// sub-workflow context. Produces the same result as [`check_workflow`] with an empty
/// [`CheckContext`] while letting single-file callers omit callee recursion.
pub fn check_local_workflow(
    workflow: Workflow,
    config: &Config,
    profile: CheckProfile,
) -> Result<CheckedWorkflow, Vec<CheckDiagnostic>> {
    let ctx = CheckContext {
        profile,
        ..CheckContext::default()
    };
    check_workflow_with_callees::<false>(workflow, config, &ctx)
}

fn check_workflow_with_callees<const WITH_CALLEES: bool>(
    workflow: Workflow,
    config: &Config,
    ctx: &CheckContext,
) -> Result<CheckedWorkflow, Vec<CheckDiagnostic>> {
    let output_memo = std::cell::RefCell::new(MemoTable::default());
    let checked_memo = std::cell::RefCell::new(CheckedCallMemo::default());
    let frame = CallFrame::from(ctx);
    let (res, _reachable, _cycle_targets) = check_workflow_inner::<WITH_CALLEES>(
        &workflow,
        &config.run,
        Some(&config.host),
        ctx,
        &frame,
        &output_memo,
        &checked_memo,
    );
    res.map(|analysis| analysis.bind(workflow))
}

struct WorkflowAnalysis {
    pull_request: PullRequestUse,
    calls_without_publication: BTreeSet<NodeId>,
    calls_needing_publication: BTreeSet<NodeId>,
    writing_calls: BTreeSet<NodeId>,
    asking_calls: BTreeSet<NodeId>,
    building_calls: BTreeSet<NodeId>,
    reviewing_calls: BTreeSet<NodeId>,
    forward_deps: IndexMap<NodeId, BTreeSet<NodeId>>,
    topo_order: Vec<NodeId>,
    invariants: Vec<NodeId>,
    required_reads: IndexMap<NodeId, BTreeSet<NodeId>>,
    call_outputs: IndexMap<NodeId, IndexMap<OutputName, OutputType>>,
    scalar_outputs: BTreeSet<OutputName>,
    call_non_scalar_outputs: BTreeMap<NodeId, BTreeSet<OutputName>>,
}

/// A call can need a PR from its caller, publish one for later steps, or do both.
/// Its caller supplies the incoming dependency, so this summary also holds on a memo hit.
#[derive(Clone, Copy, Default)]
struct PullRequestUse {
    needs_existing: bool,
    publishes: bool,
}

impl WorkflowAnalysis {
    fn record_publication(&mut self, id: &NodeId, usage: PullRequestUse) {
        if !usage.publishes {
            self.calls_without_publication.insert(id.clone());
        }
        if usage.needs_existing {
            self.calls_needing_publication.insert(id.clone());
        }
    }

    fn bind(self, workflow: Workflow) -> CheckedWorkflow {
        CheckedWorkflow {
            workflow,
            forward_deps: self.forward_deps,
            topo_order: self.topo_order,
            invariants: self.invariants,
            required_reads: self.required_reads,
            ignore_given_gates: false,
            call_outputs: self.call_outputs,
            writing_calls: self.writing_calls,
            asking_calls: self.asking_calls,
            building_calls: self.building_calls,
            reviewing_calls: self.reviewing_calls,
            scalar_outputs: self.scalar_outputs,
        }
    }

    fn is_call_non_scalar_output(&self, node: &NodeId, output: &OutputName) -> bool {
        self.call_non_scalar_outputs
            .get(node)
            .is_some_and(|outs| outs.contains(output))
    }

    fn declared_outputs_for(
        &self,
        workflow: &Workflow,
        id: &NodeId,
    ) -> IndexMap<OutputName, OutputType> {
        if let Some(call_outs) = self.call_outputs.get(id) {
            return call_outs.clone();
        }
        workflow
            .nodes
            .get(id)
            .map(Node::declared_outputs)
            .unwrap_or_default()
    }

    fn ancestors(&self, node: &NodeId) -> BTreeSet<NodeId> {
        graph_ancestors(&self.forward_deps, node)
    }
}

struct CallFrame<'a> {
    call_depth: u32,
    current_workflow: Option<&'a str>,
    call_stack: &'a [String],
    call_path_prefix: Option<&'a NodePath>,
    known_prompt_files: Option<&'a BTreeSet<String>>,
    prompt_file_contents: &'a BTreeMap<String, String>,
}

/// String-keyed bucketed memo table sharing a single `BTreeMap<String, usize>` index across
/// all memoized value types to avoid redundant `BTreeMap` monomorphization in `wasm32`.
struct MemoTable<V> {
    index: BTreeMap<String, usize>,
    buckets: Vec<Vec<V>>,
}

impl<V> Default for MemoTable<V> {
    fn default() -> Self {
        Self {
            index: BTreeMap::new(),
            buckets: Vec::new(),
        }
    }
}

impl<V> MemoTable<V> {
    fn get(&self, key: &str) -> Option<&[V]> {
        let &slot = self.index.get(key)?;
        self.buckets.get(slot).map(Vec::as_slice)
    }

    fn bucket_mut(&mut self, key: String) -> &mut Vec<V> {
        let slot = if let Some(&slot) = self.index.get(&key) {
            slot
        } else {
            let slot = self.buckets.len();
            self.buckets.push(Vec::new());
            self.index.insert(key, slot);
            slot
        };
        match self.buckets.get_mut(slot) {
            Some(bucket) => bucket,
            None => unreachable!(),
        }
    }
}

fn call_memo_key(path: Option<&NodePath>, target: &str, depth: u32) -> String {
    let p = path.map_or("", NodePath::as_str);
    format!("{depth}\0{p}\0{target}")
}

#[derive(Clone)]
struct CachedCallCheck {
    pull_request: PullRequestUse,
    can_edit: bool,
    can_ask: bool,
    can_build: bool,
    can_review: bool,
    non_scalar_outputs: BTreeSet<OutputName>,
    reachable: BTreeSet<String>,
    required_ancestors: BTreeSet<String>,
}

#[derive(Default)]
struct CheckedCallMemo {
    calls: MemoTable<CachedCallCheck>,
    roles: crate::roles::RoleChoices,
}

fn has_path_specific_called_workflow(
    child_path: &NodePath,
    called_workflows_by_path: &BTreeMap<NodePath, Workflow>,
) -> bool {
    if called_workflows_by_path.is_empty() {
        return false;
    }
    let sub_prefix = format!("{}/", child_path.as_str());
    called_workflows_by_path
        .keys()
        .any(|p| p == child_path || p.as_str().starts_with(&sub_prefix))
}

fn has_path_specific_call_context(child_path: &NodePath, ctx: &CheckContext) -> bool {
    if has_path_specific_called_workflow(child_path, &ctx.called_workflows_by_path) {
        return true;
    }
    let sub_prefix = format!("{}/", child_path.as_str());
    if ctx
        .called_workflow_prompts_by_path
        .keys()
        .any(|p| p == child_path || p.as_str().starts_with(&sub_prefix))
    {
        return true;
    }
    ctx.agent_profile_overrides.keys().any(|k| {
        let trimmed = k.trim();
        trimmed != "*"
            && trimmed != "default"
            && (trimmed == child_path.as_str() || trimmed.starts_with(&sub_prefix))
    })
}

impl<'a> From<&'a CheckContext> for CallFrame<'a> {
    fn from(ctx: &'a CheckContext) -> Self {
        CallFrame {
            call_depth: ctx.call_depth,
            current_workflow: ctx.current_workflow.as_deref(),
            call_stack: &ctx.call_stack,
            call_path_prefix: ctx.call_path_prefix.as_ref(),
            known_prompt_files: ctx.known_prompt_files.as_ref(),
            prompt_file_contents: &ctx.prompt_file_contents,
        }
    }
}

/// The workflow of a run as its log recorded it, to replay it at one of its decisions. It
/// passes validation at run start. Later calls have no recorded definition yet,
/// so replay only derives dependencies and the types of available outputs.
pub fn recorded_plan(
    workflow: &Workflow,
    config: &RunConfig,
    ctx: &CheckContext,
) -> Result<CheckedWorkflow, Vec<CheckDiagnostic>> {
    let output_memo = std::cell::RefCell::new(MemoTable::default());
    let graph = workflow_graph::<true>(workflow, config, ctx, &CallFrame::from(ctx), &output_memo);
    if !graph.diags.is_empty() {
        return Err(graph.diags);
    }
    Ok(graph.analysis.bind(workflow.clone()))
}

struct WorkflowGraph<'a, const WITH_CALLEES: bool> {
    analysis: WorkflowAnalysis,
    structural_deps: IndexMap<NodeId, BTreeSet<NodeId>>,
    type_env: WorkflowTypeEnv<'a, WITH_CALLEES>,
    diags: Vec<CheckDiagnostic>,
}

fn workflow_graph<'a, const WITH_CALLEES: bool>(
    workflow: &'a Workflow,
    config: &RunConfig,
    ctx: &'a CheckContext,
    frame: &CallFrame<'a>,
    output_memo: &'a std::cell::RefCell<OutputInferenceMemo>,
) -> WorkflowGraph<'a, WITH_CALLEES> {
    let mut diags = Vec::new();
    let mut invariants = Vec::new();

    // 1. Validate invariants and build forward edges.
    for (id, node) in &workflow.nodes {
        if node.is_invariant() {
            invariants.push(id.clone());
            check_invariant_standalone(id, node, &mut diags);
        }
    }
    let inv_set: BTreeSet<NodeId> = invariants.iter().cloned().collect();

    // Keep structural dependencies (before `when` edges) so `when-reads-earlier` can
    // distinguish a `when` reading a downstream node from an ordinary forward cycle.
    let mut structural_deps: IndexMap<NodeId, BTreeSet<NodeId>> = IndexMap::new();
    let mut forward_deps: IndexMap<NodeId, BTreeSet<NodeId>> = IndexMap::new();
    let mut required_reads: IndexMap<NodeId, BTreeSet<NodeId>> = IndexMap::new();
    for (id, node) in &workflow.nodes {
        let mut deps = BTreeSet::new();
        let mut req_deps = BTreeSet::new();
        for (span, target) in &node.common.after {
            if !workflow.nodes.contains_key(target) {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::KnownNames,
                    span: *span,
                    node: Some(id.clone()),
                    message: format!("`after` references unknown node `{target}`"),
                    fix: format!("declare node `{target}` or remove it from `after`"),
                });
                continue;
            }
            if inv_set.contains(target) {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::InvariantStandalone,
                    span: *span,
                    node: Some(id.clone()),
                    message: format!("node `{id}` cannot wait on invariant `{target}`"),
                    fix: "invariants run in delivery judgment and cannot be named in `after`"
                        .to_string(),
                });
                continue;
            }
            deps.insert(target.clone());
        }
        for (span, target, opt) in referenced_node_reads(node, frame.prompt_file_contents) {
            if !workflow.nodes.contains_key(&target) {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::ReadsResolve,
                    span,
                    node: Some(id.clone()),
                    message: format!("read references unknown node `{target}`"),
                    fix: format!("declare node `{target}` or fix the read reference"),
                });
                continue;
            }
            if inv_set.contains(&target) {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::InvariantStandalone,
                    span,
                    node: Some(id.clone()),
                    message: format!("node `{id}` cannot read invariant `{target}`"),
                    fix: "use a plain `command` node instead of an invariant when another node reads its outputs".to_string(),
                });
                continue;
            }
            if !opt {
                req_deps.insert(target.clone());
            }
            deps.insert(target);
        }
        required_reads.insert(id.clone(), req_deps);
        // `recommended_by` creates an ordering edge from recommender to gate.
        if let NodeKind::Gate(g) = &node.kind {
            if let Some((span, rec)) = &g.recommended_by {
                if !workflow.nodes.contains_key(rec) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::RecommenderMatches,
                        span: *span,
                        node: Some(id.clone()),
                        message: format!("`recommended_by` names unknown node `{rec}`"),
                        fix: format!("declare agent node `{rec}` with a `recommendation` output"),
                    });
                } else {
                    deps.insert(rec.clone());
                }
            }
        }
        structural_deps.insert(id.clone(), deps.clone());
        deps.extend(predicate_producers(node).filter(|target| workflow.nodes.contains_key(target)));
        forward_deps.insert(id.clone(), deps);
    }

    // 2. Forward acyclicity (Kahn's algorithm) & topological order.
    let topo_order = match topo_sort(workflow, &forward_deps) {
        Ok(order) => order,
        Err(cycle_nodes) => {
            let first = cycle_nodes.first().cloned();
            let span = first
                .as_ref()
                .and_then(|n| workflow.nodes.get(n))
                .map_or_else(SourceSpan::default, |n| n.common.span);
            diags.push(CheckDiagnostic {
                rule: CheckRule::ForwardAcyclic,
                span,
                node: first,
                message: format!(
                    "forward dependency graph contains a cycle involving: {}",
                    cycle_nodes
                        .iter()
                        .map(NodeId::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                fix: "remove one forward edge (`after`, read, or `when`) or use a `to:` route back"
                    .to_string(),
            });
            workflow.nodes.keys().cloned().collect()
        }
    };

    let mut base_visited: BTreeSet<String> = frame.call_stack.iter().cloned().collect();
    if let Some(cur) = frame.current_workflow {
        base_visited.insert(cur.to_string());
    }
    let remaining_depth = config.limits.call_depth.saturating_sub(frame.call_depth);
    let mut call_outputs: IndexMap<NodeId, IndexMap<OutputName, OutputType>> = IndexMap::new();
    for (id, node) in &workflow.nodes {
        if matches!(node.kind, NodeKind::Call(_)) {
            let outputs = if WITH_CALLEES {
                let child_path = match frame.call_path_prefix {
                    Some(prefix) => prefix.join(id),
                    None => NodePath::from_node(id),
                };
                let mut local_reachable = BTreeSet::new();
                let mut local_cycle_targets = BTreeSet::new();
                resolve_node_outputs_for_path(
                    node,
                    Some(&child_path),
                    &ctx.called_workflows,
                    &ctx.called_workflows_by_path,
                    &mut base_visited.clone(),
                    remaining_depth,
                    output_memo,
                    &mut local_reachable,
                    &mut local_cycle_targets,
                )
            } else {
                IndexMap::new()
            };
            call_outputs.insert(id.clone(), outputs);
        }
    }

    let analysis = WorkflowAnalysis {
        pull_request: PullRequestUse::default(),
        calls_without_publication: BTreeSet::new(),
        calls_needing_publication: BTreeSet::new(),
        writing_calls: BTreeSet::new(),
        asking_calls: BTreeSet::new(),
        building_calls: BTreeSet::new(),
        reviewing_calls: BTreeSet::new(),
        forward_deps,
        topo_order,
        invariants,
        required_reads,
        call_outputs,
        scalar_outputs: BTreeSet::new(),
        call_non_scalar_outputs: BTreeMap::new(),
    };

    let type_env = WorkflowTypeEnv::<WITH_CALLEES>::new(
        workflow,
        &ctx.called_workflows,
        &ctx.called_workflows_by_path,
        frame.call_path_prefix,
        base_visited,
        remaining_depth,
        output_memo,
    );
    WorkflowGraph {
        analysis,
        structural_deps,
        type_env,
        diags,
    }
}

/// `host` is absent when a recorded workflow is replayed: replay never reads the host config, so
/// the checks that need it (declared secrets, provider efforts) ran when the run started.
fn check_workflow_inner<const WITH_CALLEES: bool>(
    workflow: &Workflow,
    config: &RunConfig,
    host: Option<&HostConfig>,
    ctx: &CheckContext,
    frame: &CallFrame<'_>,
    output_memo: &std::cell::RefCell<OutputInferenceMemo>,
    checked_memo: &std::cell::RefCell<CheckedCallMemo>,
) -> (
    Result<WorkflowAnalysis, Vec<CheckDiagnostic>>,
    BTreeSet<String>,
    BTreeSet<String>,
) {
    let mut subtree_reachable = BTreeSet::new();
    let mut cycle_targets = BTreeSet::new();
    let WorkflowGraph {
        analysis: mut checked_stub,
        structural_deps,
        type_env,
        mut diags,
    } = workflow_graph::<WITH_CALLEES>(workflow, config, ctx, frame, output_memo);
    // 3. Per-node static checks: types, known names, scope, gate rules, failure routing.
    for (id, node) in &workflow.nodes {
        check_node_expressions(id, node, &type_env, &checked_stub, frame, &mut diags);
        check_writers_have_scope(id, node, &mut diags);
        check_known_names::<WITH_CALLEES>(
            id,
            node,
            workflow,
            &mut checked_stub,
            config,
            host,
            ctx,
            frame,
            output_memo,
            checked_memo,
            &mut subtree_reachable,
            &mut cycle_targets,
            &mut diags,
        );
        check_gate_rules(id, node, workflow, &checked_stub, &mut diags);
        check_failure_routed::<WITH_CALLEES>(id, node, workflow, ctx, frame, &mut diags);
    }
    check_workflow_outputs(workflow, &mut checked_stub, &type_env, &mut diags);

    // Check `when` reads only earlier nodes (no self, standby, invariant, or downstream read).
    for (id, node) in &workflow.nodes {
        if let Some((span, expr, _)) = &node.common.when {
            let mut refs = Vec::new();
            collect_refs(expr, &mut refs);
            for r in refs {
                if r.root == "nodes" || r.root == "gates" {
                    if let Some(target_s) = r.segments.first() {
                        if let Ok(target) = NodeId::parse(target_s) {
                            if target == *id {
                                diags.push(CheckDiagnostic {
                                    rule: CheckRule::WhenReadsEarlier,
                                    span: *span,
                                    node: Some(id.clone()),
                                    message: format!("`when` on `{id}` cannot read itself"),
                                    fix: "read only inputs, earlier gates, or earlier nodes in `when`"
                                        .to_string(),
                                });
                            } else if let Some(target_node) = workflow.nodes.get(&target) {
                                if target_node.is_invariant() {
                                    diags.push(CheckDiagnostic {
                                        rule: CheckRule::WhenReadsEarlier,
                                        span: *span,
                                        node: Some(id.clone()),
                                        message: format!(
                                            "`when` on `{id}` cannot read invariant `{target}`"
                                        ),
                                        fix: "invariants run at delivery judgment; read only earlier walk nodes in `when`"
                                            .to_string(),
                                    });
                                } else if target_node.common.standby {
                                    diags.push(CheckDiagnostic {
                                        rule: CheckRule::WhenReadsEarlier,
                                        span: *span,
                                        node: Some(id.clone()),
                                        message: format!(
                                            "`when` on `{id}` cannot read standby node `{target}`"
                                        ),
                                        fix: "standby nodes only run when routed to; remove the read from `when`"
                                            .to_string(),
                                    });
                                } else if graph_ancestors(&structural_deps, &target).contains(id) {
                                    diags.push(CheckDiagnostic {
                                        rule: CheckRule::WhenReadsEarlier,
                                        span: *span,
                                        node: Some(id.clone()),
                                        message: format!(
                                            "`when` on `{id}` reads later node `{target}`, which depends on `{id}`"
                                        ),
                                        fix: "read only inputs, earlier gates, or nodes that run before this one"
                                            .to_string(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Enumerate gate combinations (bounded at MAX_GATE_COMBINATIONS).
    let gate_combos = enumerate_gate_combinations(workflow, &mut diags);

    // 5. Route checks: route-target-valid, route-target-builds, standby-ready, bounded-routes.
    let standby_routes = check_routes::<WITH_CALLEES>(
        workflow,
        &checked_stub,
        ctx,
        frame,
        &gate_combos,
        &mut diags,
    );

    // 6. Walk-level checks across every gate combination:
    //    reads-resolve, findings-are-settled, fits-reads-on-route, menu-can-hold, caps-declared, untrusted-safe.
    let (publishes, needs_existing) = check_walks(
        workflow,
        &checked_stub,
        config,
        ctx,
        &gate_combos,
        &standby_routes,
        &mut diags,
    );
    checked_stub.pull_request = PullRequestUse {
        publishes,
        needs_existing: !needs_existing.is_empty(),
    };
    if frame.call_depth == 0 && frame.call_path_prefix.is_none() {
        for id in needs_existing {
            let Some(node) = workflow.nodes.get(&id) else {
                continue;
            };
            diags.push(CheckDiagnostic {
                rule: CheckRule::ReadsResolve,
                span: node.common.span,
                message: format!("step `{id}` needs a pull request but no earlier step publishes one on this path"),
                fix: "use `after` to depend on a publication step and guard both steps on the same path".to_string(),
                node: Some(id),
            });
        }
    }

    // 7. Call depth cap.
    if frame.call_depth > config.limits.call_depth {
        diags.push(CheckDiagnostic {
            rule: CheckRule::CapsDeclared,
            span: SourceSpan::default(),
            node: None,
            message: format!(
                "workflow `call` depth {} exceeds `limits.call_depth` ({})",
                frame.call_depth, config.limits.call_depth
            ),
            fix: "flatten nested `call` workflows or raise `limits.call_depth`".to_string(),
        });
    }

    let res = if diags.is_empty() {
        Ok(checked_stub)
    } else {
        Err(diags)
    };
    (res, subtree_reachable, cycle_targets)
}

fn output_type_is_scalar(ty: OutputType) -> bool {
    match ty {
        OutputType::Text | OutputType::Bool | OutputType::Int => true,
        OutputType::Paths | OutputType::Document(_) => false,
    }
}

fn input_type_is_scalar(ty: InputType) -> bool {
    match ty {
        InputType::Text | InputType::Bool | InputType::Int | InputType::Enum => true,
        InputType::Document(_) => false,
    }
}

fn expr_type_is_scalar(ty: &ExprType) -> bool {
    match ty {
        ExprType::Bool | ExprType::Int | ExprType::Text | ExprType::Enum(_) => true,
        ExprType::Paths | ExprType::ListText | ExprType::Document(_) => false,
        ExprType::Optional(inner) => expr_type_is_scalar(inner),
    }
}

fn check_workflow_outputs<const WITH_CALLEES: bool>(
    workflow: &Workflow,
    checked: &mut WorkflowAnalysis,
    type_env: &WorkflowTypeEnv<'_, WITH_CALLEES>,
    diags: &mut Vec<CheckDiagnostic>,
) {
    for (out_name, (span, target_ref)) in &workflow.outputs {
        let trimmed = target_ref.trim().trim_end_matches('?');
        if trimmed.is_empty() {
            diags.push(CheckDiagnostic {
                rule: CheckRule::ReadsResolve,
                span: *span,
                node: None,
                message: format!("workflow output `{out_name}` cannot be empty"),
                fix: "point the output to `nodes.<id>.<output>`, `inputs.<name>`, `gates.<id>`, or a valid expression"
                    .to_string(),
            });
            continue;
        }
        let is_plain_ref = trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if is_plain_ref {
            if let Some(rest) = trimmed.strip_prefix("nodes.") {
                let resolved = rest.split_once('.').and_then(|(nid_s, out_s)| {
                    let nid = NodeId::parse(nid_s).ok()?;
                    let on = OutputName::parse(out_s).ok()?;
                    let ty = checked
                        .declared_outputs_for(workflow, &nid)
                        .get(&on)
                        .copied()?;
                    Some((nid, on, ty))
                });
                match resolved {
                    Some((nid, on, ty)) => {
                        if output_type_is_scalar(ty)
                            && !checked.is_call_non_scalar_output(&nid, &on)
                        {
                            checked.scalar_outputs.insert(out_name.clone());
                        }
                    }
                    None => {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::ReadsResolve,
                            span: *span,
                            node: None,
                            message: format!(
                                "workflow output `{out_name}` references unknown node output `{trimmed}`"
                            ),
                            fix: "reference an existing node and declared output in `outputs:`"
                                .to_string(),
                        });
                    }
                }
                continue;
            }
            if let Some(in_s) = trimmed.strip_prefix("inputs.") {
                let resolved = crate::id::InputName::parse(in_s)
                    .ok()
                    .and_then(|in_id| workflow.inputs.get(&in_id));
                match resolved {
                    Some(inp) => {
                        if input_type_is_scalar(inp.kind) {
                            checked.scalar_outputs.insert(out_name.clone());
                        }
                    }
                    None => {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: *span,
                            node: None,
                            message: format!(
                                "workflow output `{out_name}` references unknown input `{in_s}`"
                            ),
                            fix: format!(
                                "declare `{in_s}` under `inputs:` or update `outputs.{out_name}`"
                            ),
                        });
                    }
                }
                continue;
            }
            if let Some(gate_s) = trimmed.strip_prefix("gates.") {
                let valid = NodeId::parse(gate_s)
                    .ok()
                    .and_then(|nid| workflow.nodes.get(&nid))
                    .is_some_and(|n| matches!(n.kind, NodeKind::Gate(_)));
                if valid {
                    checked.scalar_outputs.insert(out_name.clone());
                } else {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: *span,
                        node: None,
                        message: format!(
                            "workflow output `{out_name}` references unknown gate `{gate_s}`"
                        ),
                        fix: format!("declare gate `{gate_s}` or update `outputs.{out_name}`"),
                    });
                }
                continue;
            }
        }
        match crate::expr::parse_expr(trimmed) {
            Ok(expr) => match type_check_expr(&expr, type_env) {
                Ok(ty) if matches!(ty.unwrap_optional(), ExprType::Document(_)) => {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::ExprType,
                        span: *span,
                        node: None,
                        message: format!(
                            "workflow output `{out_name}` expression `{trimmed}` produces a document without preserving provenance"
                        ),
                        fix: "export document outputs directly as `nodes.<id>.<output>` or `inputs.<name>`"
                            .to_string(),
                    });
                }
                Ok(ty) => {
                    let call_non_scalar = matches!(
                        &expr,
                        Expr::Ref(path)
                            if path.root == "nodes"
                                && matches!(
                                    path.segments.as_slice(),
                                    [nid_s, out_s]
                                        if NodeId::parse(nid_s)
                                            .ok()
                                            .zip(OutputName::parse(out_s).ok())
                                            .is_some_and(|(nid, on)| {
                                                checked.is_call_non_scalar_output(&nid, &on)
                                            })
                                )
                    );
                    if expr_type_is_scalar(&ty) && !call_non_scalar {
                        checked.scalar_outputs.insert(out_name.clone());
                    }
                }
                Err(err) => {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::ExprType,
                        span: *span,
                        node: None,
                        message: format!(
                            "workflow output `{out_name}` expression `{trimmed}` failed type check: {err}"
                        ),
                        fix: "reference a declared node output, input, gate, or valid expression"
                            .to_string(),
                    });
                }
            },
            Err(err) => {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::ExprType,
                    span: *span,
                    node: None,
                    message: format!(
                        "workflow output `{out_name}` has invalid expression `{trimmed}`: {err}"
                    ),
                    fix: "use `nodes.<id>.<output>`, `inputs.<name>`, `gates.<id>`, or a valid expression"
                        .to_string(),
                });
            }
        }
    }
}

fn check_invariant_standalone(id: &NodeId, node: &Node, diags: &mut Vec<CheckDiagnostic>) {
    let NodeKind::Command(cmd) = &node.kind else {
        return;
    };
    if node.common.when.is_some()
        || node.common.standby
        || !node.common.after.is_empty()
        || !cmd.context.is_empty()
    {
        diags.push(CheckDiagnostic {
            rule: CheckRule::InvariantStandalone,
            span: node.common.span,
            node: Some(id.clone()),
            message: format!("invariant `{id}` must have no `when`, `standby`, `after`, or `context` reads"),
            fix: "remove edges and reads from the invariant node; invariants run at delivery judgment".to_string(),
        });
    }
    if cmd.permissions == PermissionsMode::Edit {
        diags.push(CheckDiagnostic {
            rule: CheckRule::InvariantStandalone,
            span: node.common.span,
            node: Some(id.clone()),
            message: format!("invariant `{id}` cannot write to the worktree (`permissions: edit`)"),
            fix: "remove `permissions: edit` from the invariant".to_string(),
        });
    }
    if cmd.if_missing == IfMissing::Skip {
        diags.push(CheckDiagnostic {
            rule: CheckRule::InvariantStandalone,
            span: node.common.span,
            node: Some(id.clone()),
            message: format!("invariant `{id}` cannot declare `if_missing: skip`"),
            fix: "remove `if_missing: skip` so missing invariant commands fail preflight"
                .to_string(),
        });
    }
}

fn topo_sort(
    workflow: &Workflow,
    deps: &IndexMap<NodeId, BTreeSet<NodeId>>,
) -> Result<Vec<NodeId>, Vec<NodeId>> {
    let mut in_deg: IndexMap<NodeId, usize> = IndexMap::new();
    let mut dependents: BTreeMap<NodeId, Vec<NodeId>> = BTreeMap::new();
    for id in workflow.nodes.keys() {
        let d = deps.get(id).map_or(0, BTreeSet::len);
        in_deg.insert(id.clone(), d);
        if let Some(parents) = deps.get(id) {
            for p in parents {
                dependents.entry(p.clone()).or_default().push(id.clone());
            }
        }
    }
    let mut q: VecDeque<NodeId> = in_deg
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(k, _)| k.clone())
        .collect();
    let mut order = Vec::new();
    while let Some(curr) = q.pop_front() {
        order.push(curr.clone());
        if let Some(children) = dependents.get(&curr) {
            for child in children {
                if let Some(deg) = in_deg.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        q.push_back(child.clone());
                    }
                }
            }
        }
    }
    if order.len() != workflow.nodes.len() {
        let cycle: Vec<NodeId> = in_deg
            .into_iter()
            .filter_map(|(k, deg)| (deg > 0).then_some(k))
            .collect();
        return Err(cycle);
    }
    Ok(order)
}

#[derive(Clone)]
struct CachedOutputInference {
    outputs: IndexMap<OutputName, OutputType>,
    reachable: BTreeSet<String>,
    required_ancestors: BTreeSet<String>,
}

type OutputInferenceMemo = MemoTable<CachedOutputInference>;

/// Resolves declared outputs of `node`, inferring `NodeKind::Call` outputs from preloaded
/// called workflows while guarding against static cycles via `visited`.
pub fn resolve_node_outputs(
    node: &Node,
    called_workflows: &BTreeMap<String, Workflow>,
) -> IndexMap<OutputName, OutputType> {
    let mut visited = BTreeSet::new();
    let empty_by_path = BTreeMap::new();
    let memo = std::cell::RefCell::new(MemoTable::default());
    let mut reachable = BTreeSet::new();
    let mut cycle_targets = BTreeSet::new();
    resolve_node_outputs_for_path(
        node,
        None,
        called_workflows,
        &empty_by_path,
        &mut visited,
        crate::config::LimitsConfig::default().call_depth,
        &memo,
        &mut reachable,
        &mut cycle_targets,
    )
}

/// Resolves declared outputs of `node` using per-call-path rehydrated workflows in `ctx`
/// (falling back to name-keyed `ctx.called_workflows`), guarding against static cycles and
/// honoring the effective configured `max_call_depth`.
pub fn resolve_node_outputs_in_context(
    node: &Node,
    call_path: Option<&NodePath>,
    ctx: &CheckContext,
    max_call_depth: u32,
) -> IndexMap<OutputName, OutputType> {
    let mut visited: BTreeSet<String> = ctx.call_stack.iter().cloned().collect();
    if let Some(cur) = &ctx.current_workflow {
        visited.insert(cur.clone());
    }
    let remaining_depth = max_call_depth.saturating_sub(ctx.call_depth);
    let memo = std::cell::RefCell::new(MemoTable::default());
    let mut reachable = BTreeSet::new();
    let mut cycle_targets = BTreeSet::new();
    resolve_node_outputs_for_path(
        node,
        call_path,
        &ctx.called_workflows,
        &ctx.called_workflows_by_path,
        &mut visited,
        remaining_depth,
        &memo,
        &mut reachable,
        &mut cycle_targets,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_node_outputs_for_path(
    node: &Node,
    call_path: Option<&NodePath>,
    called_workflows: &BTreeMap<String, Workflow>,
    called_workflows_by_path: &BTreeMap<NodePath, Workflow>,
    visited: &mut BTreeSet<String>,
    remaining_depth: u32,
    memo: &std::cell::RefCell<OutputInferenceMemo>,
    reachable: &mut BTreeSet<String>,
    cycle_targets: &mut BTreeSet<String>,
) -> IndexMap<OutputName, OutputType> {
    match &node.kind {
        NodeKind::Call(c) => {
            if remaining_depth == 0 {
                return IndexMap::new();
            }
            let wf_name = c.workflow.as_str().to_string();
            reachable.insert(wf_name.clone());
            if visited.contains(&wf_name) {
                cycle_targets.insert(wf_name);
                return IndexMap::new();
            }
            let path_key = call_path
                .filter(|cp| has_path_specific_called_workflow(cp, called_workflows_by_path));
            let cache_key = call_memo_key(path_key, &wf_name, remaining_depth);
            if let Some(cached_entries) = memo.borrow().get(&cache_key) {
                if let Some(cached) = cached_entries.iter().find(|entry| {
                    entry.required_ancestors.is_subset(visited)
                        && visited.iter().all(|w| {
                            entry.required_ancestors.contains(w) || !entry.reachable.contains(w)
                        })
                }) {
                    reachable.extend(cached.reachable.iter().cloned());
                    cycle_targets.extend(cached.required_ancestors.iter().cloned());
                    return cached.outputs.clone();
                }
            }
            let mut out = IndexMap::new();
            let mut local_reachable = BTreeSet::from([wf_name.clone()]);
            let mut local_cycle_targets = BTreeSet::new();
            visited.insert(wf_name.clone());
            let callee = call_path
                .and_then(|cp| called_workflows_by_path.get(cp))
                .or_else(|| called_workflows.get(&wf_name));
            if let Some(callee) = callee {
                let next_depth = remaining_depth - 1;
                for (out_name, (_, target_ref)) in &callee.outputs {
                    let ty = infer_workflow_output_type(
                        callee,
                        target_ref,
                        call_path,
                        called_workflows,
                        called_workflows_by_path,
                        visited,
                        next_depth,
                        memo,
                        &mut local_reachable,
                        &mut local_cycle_targets,
                    );
                    out.insert(out_name.clone(), ty);
                }
            }
            visited.remove(&wf_name);
            reachable.extend(local_reachable.iter().cloned());
            let mut required_ancestors = BTreeSet::new();
            for target_cycle in &local_cycle_targets {
                if visited.contains(target_cycle) {
                    required_ancestors.insert(target_cycle.clone());
                    cycle_targets.insert(target_cycle.clone());
                }
            }
            let mut memo_guard = memo.borrow_mut();
            let entries = memo_guard.bucket_mut(cache_key);
            if !entries.iter().any(|e| {
                e.required_ancestors == required_ancestors && e.reachable == local_reachable
            }) {
                entries.push(CachedOutputInference {
                    outputs: out.clone(),
                    reachable: local_reachable,
                    required_ancestors,
                });
            }
            out
        }
        _ => node.declared_outputs(),
    }
}

#[allow(clippy::too_many_arguments)]
fn infer_workflow_output_type(
    wf: &Workflow,
    target_ref: &str,
    call_path_prefix: Option<&NodePath>,
    called_workflows: &BTreeMap<String, Workflow>,
    called_workflows_by_path: &BTreeMap<NodePath, Workflow>,
    visited: &mut BTreeSet<String>,
    remaining_depth: u32,
    memo: &std::cell::RefCell<OutputInferenceMemo>,
    reachable: &mut BTreeSet<String>,
    cycle_targets: &mut BTreeSet<String>,
) -> OutputType {
    let trimmed = target_ref.trim().trim_end_matches('?');
    let is_plain_ref = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if is_plain_ref {
        if let Some(rest) = trimmed.strip_prefix("nodes.") {
            if let Some((nid_s, out_s)) = rest.split_once('.') {
                if let (Ok(nid), Ok(on)) = (NodeId::parse(nid_s), OutputName::parse(out_s)) {
                    if let Some(child_node) = wf.nodes.get(&nid) {
                        let child_path = call_path_prefix
                            .map(|p| p.join(&nid))
                            .unwrap_or_else(|| NodePath::from_node(&nid));
                        let child_outs = resolve_node_outputs_for_path(
                            child_node,
                            Some(&child_path),
                            called_workflows,
                            called_workflows_by_path,
                            visited,
                            remaining_depth,
                            memo,
                            reachable,
                            cycle_targets,
                        );
                        if let Some(ty) = child_outs.get(&on).copied() {
                            return ty;
                        }
                    }
                }
            }
        } else if let Some(in_s) = trimmed.strip_prefix("inputs.") {
            if let Ok(in_id) = crate::id::InputName::parse(in_s) {
                if let Some(inp) = wf.inputs.get(&in_id) {
                    return match inp.kind {
                        InputType::Text | InputType::Enum => OutputType::Text,
                        InputType::Bool => OutputType::Bool,
                        InputType::Int => OutputType::Int,
                        InputType::Document(dk) => OutputType::Document(dk),
                    };
                }
            }
        } else if trimmed.starts_with("gates.") {
            return OutputType::Text;
        }
    }
    if let Ok(expr) = crate::expr::parse_expr(trimmed) {
        let type_env = WorkflowTypeEnv::<true>::new(
            wf,
            called_workflows,
            called_workflows_by_path,
            call_path_prefix,
            visited.clone(),
            remaining_depth,
            memo,
        );
        let typed = type_check_expr(&expr, &type_env);
        reachable.extend(type_env.reachable.borrow().iter().cloned());
        cycle_targets.extend(type_env.cycle_targets.borrow().iter().cloned());
        if let Ok(expr_ty) = typed {
            return match expr_ty.unwrap_optional() {
                ExprType::Bool => OutputType::Bool,
                ExprType::Int => OutputType::Int,
                ExprType::Paths => OutputType::Paths,
                ExprType::Document(dk) => OutputType::Document(*dk),
                ExprType::Text | ExprType::Enum(_) | ExprType::ListText | ExprType::Optional(_) => {
                    OutputType::Text
                }
            };
        }
    }
    OutputType::Text
}

struct WorkflowTypeEnv<'a, const WITH_CALLEES: bool> {
    workflow: &'a Workflow,
    called_workflows: &'a BTreeMap<String, Workflow>,
    called_workflows_by_path: &'a BTreeMap<NodePath, Workflow>,
    call_path_prefix: Option<&'a NodePath>,
    visited: std::cell::RefCell<BTreeSet<String>>,
    remaining_depth: u32,
    memo: &'a std::cell::RefCell<OutputInferenceMemo>,
    reachable: std::cell::RefCell<BTreeSet<String>>,
    cycle_targets: std::cell::RefCell<BTreeSet<String>>,
    in_tasks_node: bool,
}

impl<'a, const WITH_CALLEES: bool> WorkflowTypeEnv<'a, WITH_CALLEES> {
    fn new(
        workflow: &'a Workflow,
        called_workflows: &'a BTreeMap<String, Workflow>,
        called_workflows_by_path: &'a BTreeMap<NodePath, Workflow>,
        call_path_prefix: Option<&'a NodePath>,
        visited: BTreeSet<String>,
        remaining_depth: u32,
        memo: &'a std::cell::RefCell<OutputInferenceMemo>,
    ) -> Self {
        Self {
            workflow,
            called_workflows,
            called_workflows_by_path,
            call_path_prefix,
            visited: std::cell::RefCell::new(visited),
            remaining_depth,
            memo,
            reachable: std::cell::RefCell::new(BTreeSet::new()),
            cycle_targets: std::cell::RefCell::new(BTreeSet::new()),
            in_tasks_node: false,
        }
    }

    fn with_tasks(&self) -> Self {
        Self {
            workflow: self.workflow,
            called_workflows: self.called_workflows,
            called_workflows_by_path: self.called_workflows_by_path,
            call_path_prefix: self.call_path_prefix,
            visited: std::cell::RefCell::new(self.visited.borrow().clone()),
            remaining_depth: self.remaining_depth,
            memo: self.memo,
            reachable: std::cell::RefCell::new(BTreeSet::new()),
            cycle_targets: std::cell::RefCell::new(BTreeSet::new()),
            in_tasks_node: true,
        }
    }
}

impl<const WITH_CALLEES: bool> TypeEnv for WorkflowTypeEnv<'_, WITH_CALLEES> {
    fn resolve_ref(&self, path: &RefPath) -> Option<ExprType> {
        match (path.root.as_str(), path.segments.as_slice()) {
            ("inputs", [name]) => {
                let id = crate::id::InputName::parse(name).ok()?;
                let inp = self.workflow.inputs.get(&id)?;
                Some(match inp.kind {
                    InputType::Text => ExprType::Text,
                    InputType::Bool => ExprType::Bool,
                    InputType::Int => ExprType::Int,
                    InputType::Enum => ExprType::Enum(inp.values.iter().cloned().collect()),
                    InputType::Document(dk) => ExprType::Document(dk),
                })
            }
            ("gates", [gid]) => {
                let id = NodeId::parse(gid).ok()?;
                let node = self.workflow.nodes.get(&id)?;
                let NodeKind::Gate(g) = &node.kind else {
                    return None;
                };
                let opts: Vec<OptionId> = g.options.iter().map(|o| o.id.clone()).collect();
                Some(gate_enum_type(&opts))
            }
            ("nodes", [nid, out]) => {
                let id = NodeId::parse(nid).ok()?;
                let out_name = OutputName::parse(out).ok()?;
                let node = self.workflow.nodes.get(&id)?;
                let outputs = if WITH_CALLEES {
                    let child_path = match self.call_path_prefix {
                        Some(prefix) => prefix.join(&id),
                        None => NodePath::from_node(&id),
                    };
                    let mut local_visited = self.visited.borrow().clone();
                    let mut local_reachable = BTreeSet::new();
                    let mut local_cycle_targets = BTreeSet::new();
                    let out_map = resolve_node_outputs_for_path(
                        node,
                        Some(&child_path),
                        self.called_workflows,
                        self.called_workflows_by_path,
                        &mut local_visited,
                        self.remaining_depth,
                        self.memo,
                        &mut local_reachable,
                        &mut local_cycle_targets,
                    );
                    self.reachable.borrow_mut().extend(local_reachable);
                    self.cycle_targets.borrow_mut().extend(local_cycle_targets);
                    out_map
                } else {
                    node.declared_outputs()
                };
                let ty = outputs.get(&out_name)?;
                Some(match ty {
                    OutputType::Text => ExprType::Text,
                    OutputType::Bool => ExprType::Bool,
                    OutputType::Int => ExprType::Int,
                    OutputType::Paths => ExprType::Paths,
                    OutputType::Document(dk) => ExprType::Document(*dk),
                })
            }
            ("task", [field]) if self.in_tasks_node => match field.as_str() {
                "files" => Some(ExprType::Paths),
                "id" => Some(ExprType::Text),
                _ => None,
            },
            ("run", [field]) => match field.as_str() {
                "changed" => Some(ExprType::Paths),
                "base" | "short_id" => Some(ExprType::Text),
                _ => None,
            },
            ("project", [field]) if field == "slug" => Some(ExprType::Text),
            ("workflow", [field]) if field == "name" => Some(ExprType::Text),
            ("work_item", [field]) => match field.as_str() {
                "source" | "external_id" | "title" => {
                    Some(ExprType::Optional(Box::new(ExprType::Text)))
                }
                "labels" => Some(ExprType::Optional(Box::new(ExprType::ListText))),
                _ => None,
            },
            // Which facts there are is up to each bridge, so any name one can have may be absent.
            ("work_item", [field, name]) if field == "facts" && FactName::parse(name).is_ok() => {
                Some(ExprType::Optional(Box::new(ExprType::Text)))
            }
            ("attributes", [_]) => Some(ExprType::Optional(Box::new(ExprType::Text))),
            ("vars", [_]) => Some(ExprType::Text),
            _ => None,
        }
    }
}

fn check_node_expressions<const WITH_CALLEES: bool>(
    id: &NodeId,
    node: &Node,
    base_env: &WorkflowTypeEnv<'_, WITH_CALLEES>,
    _checked: &WorkflowAnalysis,
    frame: &CallFrame<'_>,
    diags: &mut Vec<CheckDiagnostic>,
) {
    if let Some((span, expr, _)) = &node.common.when {
        check_bool_expr(expr, base_env, *span, id, "when", diags);
    }

    let outside_session = match &node.kind {
        NodeKind::Command(command) => command.context.as_slice(),
        NodeKind::Gate(gate) => gate.shows.as_slice(),
        _ => &[],
    };
    for read in outside_session
        .iter()
        .filter(|read| read.kind == ReadKind::PullRequest)
    {
        diags.push(CheckDiagnostic {
            rule: CheckRule::ReadsResolve,
            span: read.span,
            node: Some(id.clone()),
            message: format!("step `{id}` cannot read pull request evidence here"),
            fix: "use `context: [pull_request]` on an `agent` or `tasks` step".to_string(),
        });
    }

    let env = if matches!(node.kind, NodeKind::Tasks(_)) {
        base_env.with_tasks()
    } else {
        WorkflowTypeEnv::<WITH_CALLEES>::new(
            base_env.workflow,
            base_env.called_workflows,
            base_env.called_workflows_by_path,
            base_env.call_path_prefix,
            base_env.visited.borrow().clone(),
            base_env.remaining_depth,
            base_env.memo,
        )
    };

    match &node.kind {
        NodeKind::Agent(a) => {
            match &a.prompt {
                Some((pspan, PromptSource::Inline(txt))) => {
                    check_prompt_templates(txt, &env, *pspan, id, diags);
                }
                Some((pspan, PromptSource::File(rel))) => {
                    if let Some(txt) = frame.prompt_file_contents.get(rel) {
                        check_prompt_templates(txt, &env, *pspan, id, diags);
                    }
                }
                None => {}
            }
            for sk in &a.skills {
                if let Some(expr) = &sk.when {
                    check_bool_expr(expr, &env, sk.span, id, "skill.when", diags);
                }
            }
            for rd in &a.context {
                if let Some(expr) = &rd.when {
                    check_bool_expr(expr, &env, rd.span, id, "context.when", diags);
                }
                if rd.kind == ReadKind::Failure && !node.common.standby {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::ReadsResolve,
                        span: rd.span,
                        node: Some(id.clone()),
                        message: format!(
                            "`failure` read is only allowed on `standby: true` nodes (not `{id}`)"
                        ),
                        fix:
                            "set `standby: true` on repair nodes or remove `failure` from `context`"
                                .to_string(),
                    });
                }
            }
            for crit in &a.criteria {
                if let NodeCriterion::Expect { span, expr, .. } = crit {
                    check_bool_expr(expr, &env, *span, id, "criteria.expect", diags);
                }
            }
        }
        NodeKind::Tasks(t) => {
            match &t.prompt {
                Some((pspan, PromptSource::Inline(txt))) => {
                    check_prompt_templates(txt, &env, *pspan, id, diags);
                }
                Some((pspan, PromptSource::File(rel))) => {
                    if let Some(txt) = frame.prompt_file_contents.get(rel) {
                        check_prompt_templates(txt, &env, *pspan, id, diags);
                    }
                }
                None => {}
            }
            for sk in &t.skills {
                if let Some(expr) = &sk.when {
                    check_bool_expr(expr, &env, sk.span, id, "skill.when", diags);
                }
            }
            for rd in &t.context {
                if let Some(expr) = &rd.when {
                    check_bool_expr(expr, &env, rd.span, id, "context.when", diags);
                }
            }
        }
        NodeKind::Gate(g) => {
            for opt in &g.options {
                if let Some((span, expr, _)) = &opt.requires {
                    check_bool_expr(expr, &env, *span, id, "option.requires", diags);
                }
                if let Some((span, expr, _)) = &opt.fits {
                    check_bool_expr(expr, &env, *span, id, "option.fits", diags);
                }
            }
        }
        NodeKind::Command(c) => {
            for rd in &c.context {
                if let Some(expr) = &rd.when {
                    check_bool_expr(expr, &env, rd.span, id, "context.when", diags);
                }
                if rd.kind == ReadKind::Failure && !node.common.standby {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::ReadsResolve,
                        span: rd.span,
                        node: Some(id.clone()),
                        message: format!(
                            "`failure` read is only allowed on `standby: true` nodes (not `{id}`)"
                        ),
                        fix: "set `standby: true` or remove `failure` from `context`".to_string(),
                    });
                }
            }
        }
        NodeKind::PullRequest(pr) => {
            if pr.enables_auto_merge() && node.auto_merge_approval(base_env.workflow).is_none() {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::ExternalOptions,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!("`auto_merge: true` on `{id}` needs one direct human approval"),
                    fix: "name a gate with `ask: always` and option `enable_auto_merge` in `after` or `when`".to_string(),
                });
            }
            if let Some(title) = &pr.title {
                check_prompt_templates(title, &env, node.common.span, id, diags);
            }
        }
        NodeKind::Call(c) => {
            for val in c.inputs.values() {
                check_prompt_templates(val, &env, node.common.span, id, diags);
            }
            for val in c.gates.values() {
                check_prompt_templates(val, &env, node.common.span, id, diags);
            }
        }
    }
}

fn check_bool_expr(
    expr: &Expr,
    env: &dyn TypeEnv,
    span: SourceSpan,
    id: &NodeId,
    field: &str,
    diags: &mut Vec<CheckDiagnostic>,
) {
    match type_check_expr(expr, env) {
        Ok(ExprType::Bool) => {}
        Ok(_) => diags.push(CheckDiagnostic {
            rule: CheckRule::ExprType,
            span,
            node: Some(id.clone()),
            message: format!("`{field}` expression must evaluate to `bool`"),
            fix: format!("change `{field}` to a boolean comparison or function call"),
        }),
        Err(err) => diags.push(CheckDiagnostic {
            rule: CheckRule::ExprType,
            span,
            node: Some(id.clone()),
            message: format!("invalid `{field}` expression: {err}"),
            fix: "fix the referenced identifier, function signature, or operand types".to_string(),
        }),
    }
}

fn check_prompt_templates(
    text: &str,
    env: &dyn TypeEnv,
    span: SourceSpan,
    id: &NodeId,
    diags: &mut Vec<CheckDiagnostic>,
) {
    match extract_templates(text) {
        Ok(exprs) => {
            for expr in exprs {
                if let Err(err) = type_check_expr(&expr, env) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span,
                        node: Some(id.clone()),
                        message: format!("invalid prompt template expression: {err}"),
                        fix: "reference a declared input, gate, or earlier node output".to_string(),
                    });
                }
            }
        }
        Err(err) => diags.push(CheckDiagnostic {
            rule: CheckRule::KnownNames,
            span,
            node: Some(id.clone()),
            message: format!("invalid prompt template syntax: {err}"),
            fix: "close every `${...}` template expression cleanly".to_string(),
        }),
    }
}

fn check_writers_have_scope(id: &NodeId, node: &Node, diags: &mut Vec<CheckDiagnostic>) {
    let missing_scope = match &node.kind {
        NodeKind::Agent(a) => a.permissions == PermissionsMode::Edit && a.scope.is_none(),
        NodeKind::Command(c) => c.permissions == PermissionsMode::Edit && c.scope.is_none(),
        _ => false,
    };
    if missing_scope {
        diags.push(CheckDiagnostic {
            rule: CheckRule::WritersHaveScope,
            span: node.common.span,
            node: Some(id.clone()),
            message: format!("node `{id}` has `permissions: edit` without declaring `scope`"),
            fix: "declare explicit globs, `scope: run`, `scope: test_paths`, or whole-tree `scope: tree`".to_string(),
        });
    }
    let unexpected_scope = match &node.kind {
        NodeKind::Agent(a) => a.permissions == PermissionsMode::Read && a.scope.is_some(),
        NodeKind::Command(c) => c.permissions == PermissionsMode::Read && c.scope.is_some(),
        _ => false,
    };
    if unexpected_scope {
        diags.push(CheckDiagnostic {
            rule: CheckRule::WritersHaveScope,
            span: node.common.span,
            node: Some(id.clone()),
            message: format!("read-only node `{id}` cannot declare `scope`"),
            fix: "remove `scope` or set `permissions: edit`".to_string(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn check_known_names<const WITH_CALLEES: bool>(
    id: &NodeId,
    node: &Node,
    workflow: &Workflow,
    checked: &mut WorkflowAnalysis,
    config: &RunConfig,
    host: Option<&HostConfig>,
    ctx: &CheckContext,
    frame: &CallFrame<'_>,
    output_memo: &std::cell::RefCell<OutputInferenceMemo>,
    checked_memo: &std::cell::RefCell<CheckedCallMemo>,
    subtree_reachable: &mut BTreeSet<String>,
    cycle_targets: &mut BTreeSet<String>,
    diags: &mut Vec<CheckDiagnostic>,
) {
    let path = frame
        .call_path_prefix
        .map_or_else(|| NodePath::from_node(id), |prefix| prefix.join(id));
    let mut call_default_agent_profile_override = None;
    let mut call_node_agent_profile_override = None;
    for (key, name) in &ctx.agent_profile_overrides {
        match key.trim() {
            "*" | "default" => call_default_agent_profile_override = Some(name),
            target if target == path.as_str() => call_node_agent_profile_override = Some(name),
            _ => {}
        }
    }
    let effective_default_agent_profile =
        call_default_agent_profile_override.or(workflow.defaults.role.as_ref());
    let literal = node.agent_profile_overridden(&workflow.defaults)
        || call_node_agent_profile_override.is_some()
        || node.inherits_role() && call_default_agent_profile_override.is_some();
    let check_agent_profile = |name: &AgentName, span: SourceSpan, d: &mut Vec<CheckDiagnostic>| {
        let selected = if literal {
            Ok(Some(name.clone()))
        } else if !WITH_CALLEES {
            crate::roles::RoleChoice::of(name, &workflow.defaults, config, host).selected()
        } else {
            checked_memo
                .borrow_mut()
                .roles
                .observe(name, &workflow.defaults, &path, config, host)
        };
        let agent_profile = match selected {
            Ok(Some(agent_profile)) => agent_profile,
            Ok(None) => return,
            Err(message) => {
                d.push(CheckDiagnostic {
                    rule: CheckRule::KnownNames,
                    span,
                    node: Some(id.clone()),
                    message,
                    fix: format!(
                        "assign `{name}` to an available agent profile under `assignments:`"
                    ),
                });
                return;
            }
        };
        let r = &agent_profile;
        if !config.configured_agent_profile(r) {
            d.push(CheckDiagnostic {
                rule: CheckRule::KnownNames,
                span,
                node: Some(id.clone()),
                message: format!("unknown agent profile `{r}`"),
                fix: format!("define agent profile `{r}` under `agent_profiles:` in config"),
            });
            return;
        }
        let Some(host) = host else {
            return;
        };
        for (name, agent_profile) in config.agent_profiles_from([r]) {
            for (message, fix) in agent_profile.level_mistakes(&host.providers) {
                d.push(CheckDiagnostic {
                    rule: CheckRule::KnownNames,
                    span,
                    node: Some(id.clone()),
                    message: format!("agent profile `{name}`: {message}"),
                    fix,
                });
            }
        }
    };

    match &node.kind {
        NodeKind::Agent(a) => {
            if a.independence != Independence::Session && a.roles.len() < 2
                || a.roles.len() > 1 && call_node_agent_profile_override.is_some()
            {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::KnownNames,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!("agent node {id} needs at least two independent reviewers"),
                    fix: "declare multiple agent profiles to check their independence".into(),
                });
            }
            if let Some(r) = call_node_agent_profile_override {
                check_agent_profile(r, node.common.span, diags);
            } else if !a.roles.is_empty() {
                for r in &a.roles {
                    check_agent_profile(r, node.common.span, diags);
                }
            } else if let Some(r) = a.role.as_ref().or(effective_default_agent_profile) {
                check_agent_profile(r, node.common.span, diags);
            } else {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::KnownNames,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!(
                        "agent node `{id}` has no `role`, `roles`, or `defaults.role`"
                    ),
                    fix: "set `role: <name>` on the node or under `defaults`".to_string(),
                });
            }
            for s in &a.secrets {
                if host.is_some_and(|h| !h.secrets.contains_key(s)) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown secret `{s}`"),
                        fix: format!("declare `{s}` under `secrets:` in config"),
                    });
                }
            }
            for m in &a.mcp {
                if !config.mcp.contains_key(m) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown MCP server `{m}`"),
                        fix: format!("declare `{m}` under `mcp:` in config"),
                    });
                }
            }
            for sk in &a.skills {
                if !config.available_skills.is_empty()
                    && !config.available_skills.contains(&sk.name)
                {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: sk.span,
                        node: Some(id.clone()),
                        message: format!("unknown skill `{}`", sk.name),
                        fix: "install or add the skill to `.yunta/skills/` or `skills.paths`"
                            .to_string(),
                    });
                }
            }
            for crit in &a.criteria {
                if let NodeCriterion::Run { span, run, .. } = crit {
                    if !config.commands.contains_key(run) {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: *span,
                            node: Some(id.clone()),
                            message: format!("criterion references unknown command `{run}`"),
                            fix: format!("define `{run}` under `commands:` in config"),
                        });
                    }
                }
            }
            if let Some((pspan, PromptSource::File(pfile))) = &a.prompt {
                if let Some(known) = frame.known_prompt_files {
                    if !known.contains(pfile) {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: *pspan,
                            node: Some(id.clone()),
                            message: format!("prompt file `{pfile}` does not exist"),
                            fix: format!("create `{pfile}` next to the workflow"),
                        });
                    }
                }
            }
            if let Some(env_name) = &a.environment {
                if !config.workspace.environments.contains_key(env_name) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown environment `{env_name}`"),
                        fix: format!("declare `{env_name}` under `workspace.environments`"),
                    });
                }
            }
            if let Some((sspan, ScopeSpec::TestPaths)) = &a.scope {
                if config.workspace.test_paths.is_empty() {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: *sspan,
                        node: Some(id.clone()),
                        message:
                            "node uses `scope: test_paths` but `workspace.test_paths` is empty"
                                .to_string(),
                        fix: "declare `workspace.test_paths` globs in config".to_string(),
                    });
                }
            }
            for src in &a.knowledge_rag {
                if !config.knowledge_rag_sources.contains(src) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown RAG knowledge source `{src}`"),
                        fix: format!("declare `{src}` with `kind: rag` in `knowledge.sources`"),
                    });
                }
            }
            for rd in &a.context {
                if let ReadKind::Command(cmd) = &rd.kind {
                    if !config.commands.contains_key(cmd) {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: rd.span,
                            node: Some(id.clone()),
                            message: format!("context read references unknown command `{cmd}`"),
                            fix: format!("define `{cmd}` under `commands:` in config"),
                        });
                    }
                }
            }
        }
        NodeKind::Command(c) => {
            if let Some((span, run)) = &c.run {
                if !config.commands.contains_key(run)
                    && (c.invariant || c.if_missing == IfMissing::Fail)
                {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: *span,
                        node: Some(id.clone()),
                        message: format!("unknown command `{run}`"),
                        fix: format!("define `{run}` under `commands:` in config"),
                    });
                }
            }
            for s in &c.secrets {
                if host.is_some_and(|h| !h.secrets.contains_key(s)) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown secret `{s}`"),
                        fix: format!("declare `{s}` under `secrets:` in config"),
                    });
                }
            }
            for (out_name, out_ty) in &c.outputs {
                let restricted_kind = match out_ty {
                    OutputType::Document(DocumentKind::Tasks) => Some("tasks"),
                    OutputType::Document(DocumentKind::Spec) => Some("spec"),
                    OutputType::Document(DocumentKind::Recommendation) => Some("recommendation"),
                    _ => None,
                };
                if let Some(kind_label) = restricted_kind {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!(
                            "command node `{id}` cannot declare `{out_name}` of document kind `{kind_label}`"
                        ),
                        fix: "use a `kind: agent` node for `tasks`, `spec`, or `recommendation` outputs so engine plan, proof, and judge-approval checks apply".to_string(),
                    });
                }
            }
            if let Some(env_name) = &c.environment {
                if !config.workspace.environments.contains_key(env_name) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown environment `{env_name}`"),
                        fix: format!("declare `{env_name}` under `workspace.environments`"),
                    });
                }
            } else if let Some((_, run_cmd)) = &c.run {
                if let Some(env_name) = config
                    .commands
                    .get(run_cmd)
                    .and_then(|spec| spec.environment.as_ref())
                {
                    if !config.workspace.environments.contains_key(env_name) {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: node.common.span,
                            node: Some(id.clone()),
                            message: format!(
                                "command `{run_cmd}` references unknown environment `{env_name}`"
                            ),
                            fix: format!("declare `{env_name}` under `workspace.environments`"),
                        });
                    }
                }
            }
            if let Some((sspan, ScopeSpec::TestPaths)) = &c.scope {
                if config.workspace.test_paths.is_empty() {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: *sspan,
                        node: Some(id.clone()),
                        message:
                            "node uses `scope: test_paths` but `workspace.test_paths` is empty"
                                .to_string(),
                        fix: "declare `workspace.test_paths` globs in config".to_string(),
                    });
                }
            }
            for rd in &c.context {
                if let ReadKind::Command(cmd) = &rd.kind {
                    if !config.commands.contains_key(cmd) {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: rd.span,
                            node: Some(id.clone()),
                            message: format!("context read references unknown command `{cmd}`"),
                            fix: format!("define `{cmd}` under `commands:` in config"),
                        });
                    }
                }
            }
        }
        NodeKind::Tasks(t) => {
            if let Some(r) = call_node_agent_profile_override
                .or(t.role.as_ref())
                .or(effective_default_agent_profile)
            {
                check_agent_profile(r, node.common.span, diags);
            } else {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::KnownNames,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!("tasks node `{id}` has no `role` or `defaults.role`"),
                    fix: "set `role: <name>` on the node or under `defaults`".to_string(),
                });
            }
            for s in &t.secrets {
                if host.is_some_and(|h| !h.secrets.contains_key(s)) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown secret `{s}`"),
                        fix: format!("declare `{s}` under `secrets:` in config"),
                    });
                }
            }
            for m in &t.mcp {
                if !config.mcp.contains_key(m) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown MCP server `{m}`"),
                        fix: format!("declare `{m}` under `mcp:` in config"),
                    });
                }
            }
            for sk in &t.skills {
                if !config.available_skills.is_empty()
                    && !config.available_skills.contains(&sk.name)
                {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: sk.span,
                        node: Some(id.clone()),
                        message: format!("unknown skill `{}`", sk.name),
                        fix: "install or add the skill to `.yunta/skills/` or `skills.paths`"
                            .to_string(),
                    });
                }
            }
            if let Some(env_name) = &t.environment {
                if !config.workspace.environments.contains_key(env_name) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown environment `{env_name}`"),
                        fix: format!("declare `{env_name}` under `workspace.environments`"),
                    });
                }
            }
            for src in &t.knowledge_rag {
                if !config.knowledge_rag_sources.contains(src) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::KnownNames,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!("unknown RAG knowledge source `{src}`"),
                        fix: format!("declare `{src}` with `kind: rag` in `knowledge.sources`"),
                    });
                }
            }
            for rd in &t.context {
                if let ReadKind::Command(cmd) = &rd.kind {
                    if !config.commands.contains_key(cmd) {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: rd.span,
                            node: Some(id.clone()),
                            message: format!("context read references unknown command `{cmd}`"),
                            fix: format!("define `{cmd}` under `commands:` in config"),
                        });
                    }
                }
            }
            if let Some((sspan, spec_ref)) = &t.spec {
                match spec_ref {
                    ReadKind::NodeOutput {
                        node: snode,
                        output,
                        ..
                    } => {
                        let valid = checked
                            .declared_outputs_for(workflow, snode)
                            .get(output)
                            .copied()
                            == Some(OutputType::Document(DocumentKind::Spec));
                        if !valid {
                            diags.push(CheckDiagnostic {
                                rule: CheckRule::ReadsResolve,
                                span: *sspan,
                                node: Some(id.clone()),
                                message: format!(
                                    "`spec` reference `nodes.{snode}.{output}` does not resolve to an output of type `spec`"
                                ),
                                fix: "point `spec` to a `spec` output or a `spec` input"
                                    .to_string(),
                            });
                        }
                    }
                    ReadKind::Input { name, .. } => {
                        let valid = workflow
                            .inputs
                            .get(name)
                            .is_some_and(|i| i.kind == InputType::Document(DocumentKind::Spec));
                        if !valid {
                            diags.push(CheckDiagnostic {
                                rule: CheckRule::ReadsResolve,
                                span: *sspan,
                                node: Some(id.clone()),
                                message: format!(
                                    "`spec` reference `inputs.{name}` does not resolve to an input of type `spec`"
                                ),
                                fix: "declare the input with `type: spec`".to_string(),
                            });
                        }
                    }
                    _ => diags.push(CheckDiagnostic {
                        rule: CheckRule::ReadsResolve,
                        span: *sspan,
                        node: Some(id.clone()),
                        message: format!("invalid `spec` reference on tasks node `{id}`"),
                        fix: "use `nodes.<id>.<output>` or `inputs.<name>` of type `spec`"
                            .to_string(),
                    }),
                }
            }
            if let Some((pspan, PromptSource::File(pfile))) = &t.prompt {
                if let Some(known) = frame.known_prompt_files {
                    if !known.contains(pfile) {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: *pspan,
                            node: Some(id.clone()),
                            message: format!("prompt file `{pfile}` does not exist"),
                            fix: format!("create `{pfile}` next to the workflow"),
                        });
                    }
                }
            }
            if let TaskPlanSource::Ref(plan_ref) = &t.plan {
                match crate::workflow::parse_read_string(plan_ref, t.plan_span) {
                    Ok(ReadKind::NodeOutput {
                        node: pnode,
                        output,
                        ..
                    }) => {
                        let valid = checked
                            .declared_outputs_for(workflow, &pnode)
                            .get(&output)
                            .copied()
                            == Some(OutputType::Document(DocumentKind::Tasks));
                        if !valid {
                            diags.push(CheckDiagnostic {
                                rule: CheckRule::ReadsResolve,
                                span: t.plan_span,
                                node: Some(id.clone()),
                                message: format!("`plan: {plan_ref}` does not resolve to an output of type `tasks`"),
                                fix: "point `plan` to a `tasks` output, a `tasks` input, or `self`".to_string(),
                            });
                        }
                    }
                    Ok(ReadKind::Input { name, .. }) => {
                        let valid = workflow
                            .inputs
                            .get(&name)
                            .is_some_and(|i| i.kind == InputType::Document(DocumentKind::Tasks));
                        if !valid {
                            diags.push(CheckDiagnostic {
                                rule: CheckRule::ReadsResolve,
                                span: t.plan_span,
                                node: Some(id.clone()),
                                message: format!("`plan: {plan_ref}` does not resolve to an input of type `tasks`"),
                                fix: "declare the input with `type: tasks`".to_string(),
                            });
                        }
                    }
                    _ => diags.push(CheckDiagnostic {
                        rule: CheckRule::ReadsResolve,
                        span: t.plan_span,
                        node: Some(id.clone()),
                        message: format!("invalid `plan` reference `{plan_ref}`"),
                        fix: "use `nodes.<id>.<output>`, `inputs.<name>`, or `self`".to_string(),
                    }),
                }
            }
        }
        NodeKind::Call(c) => {
            let target = c.workflow.as_str();
            subtree_reachable.insert(target.to_string());
            let mut active_stack = frame.call_stack.to_vec();
            if let Some(cur) = frame.current_workflow {
                if !active_stack.iter().any(|w| w == cur) {
                    active_stack.push(cur.to_string());
                }
            }
            if active_stack.iter().any(|w| w == target) {
                cycle_targets.insert(target.to_string());
                let mut chain = active_stack.clone();
                chain.push(target.to_string());
                diags.push(CheckDiagnostic {
                    rule: CheckRule::ForwardAcyclic,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!("workflow `call` cycle detected: {}", chain.join(" -> ")),
                    fix: "remove the recursive `call` edge so sub-workflows form an acyclic graph"
                        .to_string(),
                });
                return;
            }
            if (ctx.known_workflows_authoritative || !ctx.known_workflows.is_empty())
                && !ctx.known_workflows.contains(target)
            {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::KnownNames,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!("unknown called workflow `{target}`"),
                    fix: "declare the workflow or install the pack that provides it".to_string(),
                });
                return;
            }
            let next_depth = frame.call_depth.saturating_add(1);
            if next_depth > config.limits.call_depth {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::CapsDeclared,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!(
                        "workflow `call` depth {next_depth} exceeds `limits.call_depth` ({})",
                        config.limits.call_depth
                    ),
                    fix: "flatten nested `call` workflows or raise `limits.call_depth`".to_string(),
                });
                return;
            }
            if !WITH_CALLEES {
                return;
            }
            if let Some(parse_err) = ctx.called_workflow_errors.get(target) {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::KnownNames,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!("called workflow `{target}` failed to parse: {parse_err}"),
                    fix: format!("fix YAML syntax or schema errors in workflow `{target}`"),
                });
                return;
            }
            let child_path = match frame.call_path_prefix {
                Some(prefix) => prefix.join(id),
                None => NodePath::from_node(id),
            };
            let callee_opt = ctx
                .called_workflows_by_path
                .get(&child_path)
                .or_else(|| ctx.called_workflows.get(target));
            if let Some(callee) = callee_opt {
                for (in_name, raw_val) in &c.inputs {
                    let Some(in_def) = callee.inputs.get(in_name) else {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: node.common.span,
                            node: Some(id.clone()),
                            message: format!(
                                "called workflow `{target}` does not declare input `{in_name}`"
                            ),
                            fix: format!(
                                "declare `{in_name}` under `inputs:` in `{target}` or remove it from `call.inputs`"
                            ),
                        });
                        continue;
                    };
                    if !raw_val.contains("${") {
                        if let Err(expected) = crate::scheduler::input_value(in_def, raw_val) {
                            diags.push(CheckDiagnostic {
                                rule: CheckRule::ExprType,
                                span: node.common.span,
                                node: Some(id.clone()),
                                message: format!(
                                    "call input `{in_name}` for workflow `{target}` expects {expected}, got `{raw_val}`"
                                ),
                                fix: format!("supply a valid value for input `{in_name}`"),
                            });
                        }
                    }
                }
                for (req_name, req_def) in &callee.inputs {
                    if req_def.required
                        && req_def.default.is_none()
                        && !c.inputs.contains_key(req_name)
                    {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::ReadsResolve,
                            span: node.common.span,
                            node: Some(id.clone()),
                            message: format!(
                                "call node `{id}` is missing required input `{req_name}` for workflow `{target}`"
                            ),
                            fix: format!("provide `{req_name}` under `inputs:` on `{id}`"),
                        });
                    }
                }
                for (gate_id, raw_opt) in &c.gates {
                    let Some(gate_node) = callee.nodes.get(gate_id) else {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: node.common.span,
                            node: Some(id.clone()),
                            message: format!(
                                "called workflow `{target}` does not declare gate `{gate_id}`"
                            ),
                            fix: format!("remove `{gate_id}` from `gates:` on `{id}`"),
                        });
                        continue;
                    };
                    let NodeKind::Gate(g) = &gate_node.kind else {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: node.common.span,
                            node: Some(id.clone()),
                            message: format!(
                                "node `{gate_id}` in called workflow `{target}` is not a gate"
                            ),
                            fix: format!("bind only `kind: gate` nodes under `gates:` on `{id}`"),
                        });
                        continue;
                    };
                    if g.observes_pull_request() {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::ExternalOptions,
                            span: node.common.span,
                            node: Some(id.clone()),
                            message: format!("call `{id}` cannot supply an answer to pull request gate `{gate_id}`"),
                            fix: format!("remove `{gate_id}` from `gates` so the forge supplies the evidence"),
                        });
                    } else if !raw_opt.contains("${")
                        && !g.options.iter().any(|o| o.id.as_str() == raw_opt)
                    {
                        diags.push(CheckDiagnostic {
                            rule: CheckRule::KnownNames,
                            span: node.common.span,
                            node: Some(id.clone()),
                            message: format!(
                                "gate `{gate_id}` in called workflow `{target}` has no option `{raw_opt}`"
                            ),
                            fix: format!("choose one of the declared options for gate `{gate_id}`"),
                        });
                    }
                }

                let cache_path_key = if has_path_specific_call_context(&child_path, ctx) {
                    Some(&child_path)
                } else {
                    None
                };
                let cache_key = call_memo_key(cache_path_key, target, next_depth);
                let cached_hit = checked_memo
                    .borrow()
                    .calls
                    .get(&cache_key)
                    .and_then(|entries| {
                        entries
                            .iter()
                            .find(|cached| {
                                cached
                                    .required_ancestors
                                    .iter()
                                    .all(|req| active_stack.iter().any(|w| w == req))
                                    && active_stack.iter().all(|w| {
                                        cached.required_ancestors.contains(w)
                                            || !cached.reachable.contains(w)
                                    })
                            })
                            .cloned()
                    });
                if let Some(cached) = cached_hit {
                    checked.record_publication(id, cached.pull_request);
                    // Any diagnostics for `cache_key` under this equivalent ancestor context were
                    // already emitted on its first (uncached) visit and propagated up to the
                    // top-level check result; skip re-wrapping on duplicate diamond arms to avoid
                    // O(W^D) diagnostic multiplication.
                    if cached.can_edit {
                        checked.writing_calls.insert(id.clone());
                    }
                    if cached.can_ask {
                        checked.asking_calls.insert(id.clone());
                    }
                    if cached.can_build {
                        checked.building_calls.insert(id.clone());
                    }
                    if cached.can_review {
                        checked.reviewing_calls.insert(id.clone());
                    }
                    if !cached.non_scalar_outputs.is_empty() {
                        checked
                            .call_non_scalar_outputs
                            .insert(id.clone(), cached.non_scalar_outputs);
                    }
                    subtree_reachable.extend(cached.reachable);
                    cycle_targets.extend(cached.required_ancestors);
                    return;
                }

                let empty_prompts: BTreeMap<String, String> = BTreeMap::new();
                let (child_known_prompts, child_prompt_contents) = ctx
                    .called_workflow_prompts_by_path
                    .get(&child_path)
                    .or_else(|| ctx.called_workflow_prompts.get(target))
                    .map_or((None, &empty_prompts), |(k, c)| (k.as_ref(), c));
                let mut child_stack = active_stack.clone();
                child_stack.push(target.to_string());
                let child_frame = CallFrame {
                    call_depth: next_depth,
                    current_workflow: Some(target),
                    call_stack: &child_stack,
                    call_path_prefix: Some(&child_path),
                    known_prompt_files: child_known_prompts,
                    prompt_file_contents: child_prompt_contents,
                };
                let (child_res, mut child_reachable, child_cycle_targets) =
                    check_workflow_inner::<WITH_CALLEES>(
                        callee,
                        config,
                        host,
                        ctx,
                        &child_frame,
                        output_memo,
                        checked_memo,
                    );
                child_reachable.insert(target.to_string());
                subtree_reachable.extend(child_reachable.iter().cloned());
                let pull_request = child_res
                    .as_ref()
                    .map(|child| child.pull_request)
                    .unwrap_or_default();
                checked.record_publication(id, pull_request);
                let can_edit = child_res.as_ref().is_ok_and(|child| {
                    callee.nodes.iter().any(|(name, step)| {
                        !step.common.standby
                            && !step.is_invariant()
                            && !matches!(
                                step.common.when.as_ref().map(|(_, e, _)| e),
                                Some(Expr::Lit(crate::expr::Literal::Bool(false)))
                            )
                            && (step.writes_tree() || child.writing_calls.contains(name))
                    })
                });
                if can_edit {
                    checked.writing_calls.insert(id.clone());
                }
                let can_ask = child_res.as_ref().is_ok_and(|child| {
                    callee.nodes.iter().any(|(name, step)| {
                        !step.common.standby
                            && (matches!(&step.kind, NodeKind::Gate(gate) if gate.external.is_none())
                                || child.asking_calls.contains(name))
                    })
                });
                if can_ask {
                    checked.asking_calls.insert(id.clone());
                }
                let can_build = child_res.as_ref().is_ok_and(|child| {
                    callee.nodes.iter().any(|(name, step)| {
                        matches!(step.kind, NodeKind::Tasks(_))
                            || child.building_calls.contains(name)
                    })
                });
                if can_build {
                    checked.building_calls.insert(id.clone());
                }
                let can_review = child_res.as_ref().is_ok_and(|child| {
                    let mut steps = callee.nodes.iter();
                    steps.any(|(name, step)| {
                        step.is_a_review() || child.reviewing_calls.contains(name)
                    })
                });
                if can_review {
                    checked.reviewing_calls.insert(id.clone());
                }
                let non_scalar_outputs: BTreeSet<OutputName> = child_res
                    .as_ref()
                    .map(|child| {
                        callee
                            .outputs
                            .keys()
                            .filter(|name| !child.scalar_outputs.contains(*name))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if !non_scalar_outputs.is_empty() {
                    checked
                        .call_non_scalar_outputs
                        .insert(id.clone(), non_scalar_outputs.clone());
                }
                let child_diags = match child_res {
                    Ok(_) => Vec::new(),
                    Err(ds) => ds,
                };
                let mut required_ancestors = BTreeSet::new();
                for cyc in &child_cycle_targets {
                    if active_stack.iter().any(|w| w == cyc) {
                        required_ancestors.insert(cyc.clone());
                        cycle_targets.insert(cyc.clone());
                    }
                }
                {
                    let mut memo_guard = checked_memo.borrow_mut();
                    let entries = memo_guard.calls.bucket_mut(cache_key);
                    if !entries.iter().any(|e| {
                        e.required_ancestors == required_ancestors && e.reachable == child_reachable
                    }) {
                        entries.push(CachedCallCheck {
                            pull_request,
                            can_edit,
                            can_ask,
                            can_build,
                            can_review,
                            non_scalar_outputs,
                            reachable: child_reachable,
                            required_ancestors,
                        });
                    }
                }
                for cd in child_diags {
                    diags.push(CheckDiagnostic {
                        rule: cd.rule,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!(
                            "in called workflow `{target}` (via `{id}`): {}",
                            cd.message
                        ),
                        fix: cd.fix,
                    });
                }
            }
        }
        NodeKind::Gate(_) | NodeKind::PullRequest(_) => {}
    }
}

fn check_external_options(
    id: &NodeId,
    span: SourceSpan,
    gate: &GateNode,
    option_ids: &BTreeSet<&OptionId>,
    diags: &mut Vec<CheckDiagnostic>,
) {
    let mut refuse = |span, message: String, fix: &str| {
        diags.push(CheckDiagnostic {
            rule: CheckRule::ExternalOptions,
            span,
            node: Some(id.clone()),
            message,
            fix: fix.to_string(),
        });
    };
    if gate.external.is_none() {
        if let Some(option) = gate.options.iter().find(|option| !option.on.is_empty()) {
            refuse(
                option.span,
                format!(
                    "option `{}` on gate `{id}` reads pull request signals",
                    option.id
                ),
                "declare `external: pull_request` on the gate or remove `on`",
            );
        }
        return;
    }

    let observes = gate.observes_pull_request();
    let timeout = gate
        .on_expiry
        .as_ref()
        .is_some_and(|(_, option)| option.as_str() == "timeout");
    if observes {
        if let Some((span, _)) = gate.recommended_by.as_ref() {
            refuse(
                *span,
                format!("pull request gate `{id}` cannot take a recommendation"),
                "remove `recommended_by` so the forge supplies the evidence",
            );
        }
        if gate.expires.is_some() != timeout || (gate.on_expiry.is_some() && !timeout) {
            refuse(
                gate.on_expiry.as_ref().map_or(span, |(at, _)| *at),
                format!("only a timeout may answer pull request gate `{id}` on expiry"),
                "declare `expires`, `on_expiry: timeout` and an option `{id: timeout}` together",
            );
        }
    }
    if observes && option_ids.len() != gate.options.len() {
        refuse(
            span,
            format!("pull request gate `{id}` repeats an option id"),
            "give each route a distinct option id",
        );
    }
    for option in &gate.options {
        let name = option.id.as_str();
        let terminal = matches!(name, "merged" | "closed");
        let reserved = terminal || name == "timeout" && observes && timeout;
        if reserved && (!option.on.is_empty() || observes && option.to.is_some()) {
            refuse(
                option.span,
                format!("option `{name}` on gate `{id}` must always be available"),
                "remove `on` and `to` from the option",
            );
        } else if !reserved
            && (name == "timeout"
                || option.on.is_empty() && !matches!(name, "approved" | "changes_requested"))
        {
            refuse(option.span, format!("external gate `{id}` declares invalid option `{name}`"),
                "use `on` to name the signals for a custom route and reserve `timeout` for `on_expiry: timeout`");
        }
        if observes && (option.requires.is_some() || option.fits.is_some()) {
            refuse(option.span, format!("pull request gate `{id}` cannot filter option `{name}` with a workflow expression"),
                "remove `requires` and `fits` and express the condition in `on`");
        }
    }
    let offers = |name: &str| gate.options.iter().any(|option| option.id.as_str() == name);
    if !offers("merged") || !offers("closed") {
        refuse(
            span,
            format!("external gate `{id}` must declare both `merged` and `closed` options"),
            "add both `{ id: merged }` and `{ id: closed }`",
        );
    }
    if gate.ask == Some(AskPolicy::Always) || !gate.approvers.is_empty() {
        refuse(
            span,
            format!("external gate `{id}` cannot declare `ask: always` or `approvers`"),
            "remove `ask: always` and `approvers` so the forge enforces PR approval rules",
        );
    }
}

fn check_gate_rules(
    id: &NodeId,
    node: &Node,
    workflow: &Workflow,
    checked: &WorkflowAnalysis,
    diags: &mut Vec<CheckDiagnostic>,
) {
    let NodeKind::Gate(g) = &node.kind else {
        return;
    };

    let opt_ids: BTreeSet<&OptionId> = g.options.iter().map(|o| &o.id).collect();

    // `expiry-option-exists`
    if let Some((span, expiry_opt)) = &g.on_expiry {
        if !opt_ids.contains(expiry_opt) {
            diags.push(CheckDiagnostic {
                rule: CheckRule::ExpiryOptionExists,
                span: *span,
                node: Some(id.clone()),
                message: format!("`on_expiry` names unknown option `{expiry_opt}` on gate `{id}`"),
                fix: "set `on_expiry` to one of the gate's declared option ids".to_string(),
            });
        }
    }

    check_external_options(id, node.common.span, g, &opt_ids, diags);

    // `recommender-matches`
    if let Some((span, rec_id)) = &g.recommended_by {
        if let Some(rec_node) = workflow.nodes.get(rec_id) {
            if matches!(rec_node.kind, NodeKind::Call(_)) {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::RecommenderMatches,
                    span: *span,
                    node: Some(id.clone()),
                    message: format!(
                        "`recommended_by: {rec_id}` cannot target `call` node `{rec_id}` because called workflows do not receive parent gate menus"
                    ),
                    fix: format!(
                        "name an earlier `agent` node in this workflow with a `recommendation` output for gate `{id}`"
                    ),
                });
            } else {
                let has_rec_output = checked
                    .declared_outputs_for(workflow, rec_id)
                    .values()
                    .any(|ty| *ty == OutputType::Document(DocumentKind::Recommendation));
                let is_earlier = checked.ancestors(id).contains(rec_id);
                if !has_rec_output || !is_earlier {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::RecommenderMatches,
                        span: *span,
                        node: Some(id.clone()),
                        message: format!("`recommended_by: {rec_id}` must name an earlier node with a `recommendation` output"),
                        fix: format!("declare `outputs: {{ recommendation: recommendation }}` on `{rec_id}` before `{id}`"),
                    });
                }
            }
        }
    }

    // `fits-has-ceiling` and `bounded-routes` on gate options.
    let any_fits = g.options.iter().any(|o| o.fits.is_some());
    if any_fits {
        if let Some(last) = g.options.last() {
            if last.fits.is_some() || last.requires.is_some() || last.to.is_some() {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::FitsHasCeiling,
                    span: last.span,
                    node: Some(id.clone()),
                    message: format!(
                        "last option `{}` of gate `{id}` with `fits` must be an unconditional ceiling (no `fits`, `requires`, or `to`)",
                        last.id
                    ),
                    fix: "make the last option unconditional so reopening always has a landing option".to_string(),
                });
            }
        }
    }

    let non_human_can_answer = g.recommended_by.is_some() || g.external.is_some();
    for opt in &g.options {
        if opt.to.is_some() && opt.fits.is_some() {
            diags.push(CheckDiagnostic {
                rule: CheckRule::BoundedRoutes,
                span: opt.span,
                node: Some(id.clone()),
                message: format!(
                    "option `{}` on gate `{id}` cannot carry both `to` and `fits`",
                    opt.id
                ),
                fix: "remove `fits` from route-back options".to_string(),
            });
        }
        let expiry_targets_opt = g.on_expiry.as_ref().is_some_and(|(_, eo)| eo == &opt.id);
        if opt.to.is_some() && (non_human_can_answer || expiry_targets_opt) && opt.max.is_none() {
            diags.push(CheckDiagnostic {
                rule: CheckRule::BoundedRoutes,
                span: opt.span,
                node: Some(id.clone()),
                message: format!(
                    "option `{}` on gate `{id}` has `to` and can be taken automatically without `max`",
                    opt.id
                ),
                fix: "add `max: <n>` to bound automatic rounds".to_string(),
            });
        }
    }
}

fn check_failure_routed<const WITH_CALLEES: bool>(
    id: &NodeId,
    node: &Node,
    workflow: &Workflow,
    ctx: &CheckContext,
    frame: &CallFrame<'_>,
    diags: &mut Vec<CheckDiagnostic>,
) {
    let possible = possible_workflow_failures::<WITH_CALLEES>(id, node, ctx, frame);
    for kind in possible {
        if !kind.requires_workflow_route() {
            continue;
        }
        let has_route = node.common.on_failure.contains_key(kind.as_str())
            || node.common.on_failure.contains_key("*")
            || workflow.defaults.on_failure.contains_key(kind.as_str())
            || workflow.defaults.on_failure.contains_key("*");
        if !has_route {
            diags.push(CheckDiagnostic {
                rule: CheckRule::FailureRouted,
                span: node.common.span,
                node: Some(id.clone()),
                message: format!(
                    "node `{id}` can produce `{}` failure with no route in `on_failure` or `defaults.on_failure`",
                    kind.as_str()
                ),
                fix: format!("add `{}: ask` (or a `retry`/`to` route) or `\"*\": ask` under `on_failure`", kind.as_str()),
            });
        }
    }
}

fn possible_workflow_failures<const WITH_CALLEES: bool>(
    id: &NodeId,
    node: &Node,
    ctx: &CheckContext,
    frame: &CallFrame<'_>,
) -> Vec<FailureKind> {
    match &node.kind {
        NodeKind::Agent(a) => {
            let mut out = vec![FailureKind::Session];
            if !a.outputs.is_empty() {
                out.push(FailureKind::Document);
            }
            if !a.criteria.is_empty() {
                out.push(FailureKind::Criteria);
                if a.criteria.iter().any(
                    |c| matches!(c, NodeCriterion::Expect { expr, .. } if expr_calls_open(expr)),
                ) {
                    out.push(FailureKind::Findings);
                }
            }
            if a.permissions == PermissionsMode::Edit {
                out.extend([
                    FailureKind::Guards,
                    FailureKind::Scope,
                    FailureKind::Protected,
                    FailureKind::Silenced,
                ]);
            }
            if a.environment.is_some() {
                out.push(FailureKind::Infra);
            }
            out
        }
        NodeKind::Command(c) => {
            let mut out = vec![FailureKind::Command];
            if c.permissions == PermissionsMode::Edit {
                out.extend([
                    FailureKind::Guards,
                    FailureKind::Scope,
                    FailureKind::Protected,
                    FailureKind::Silenced,
                ]);
            }
            if c.environment.is_some() {
                out.push(FailureKind::Infra);
            }
            out
        }
        NodeKind::Tasks(t) => {
            let mut out = vec![
                FailureKind::Session,
                FailureKind::Criteria,
                FailureKind::Guards,
                FailureKind::Scope,
                FailureKind::Protected,
                FailureKind::Silenced,
                FailureKind::Merge,
            ];
            if t.environment.is_some() {
                out.push(FailureKind::Infra);
            }
            out
        }
        NodeKind::PullRequest(_) => vec![FailureKind::Forge],
        NodeKind::Call(c) => {
            if !WITH_CALLEES {
                return Vec::new();
            }
            let full_path = match frame.call_path_prefix {
                Some(prefix) => prefix.join(id),
                None => NodePath::from_node(id),
            };
            let has_required_export = ctx
                .called_workflows_by_path
                .get(&full_path)
                .or_else(|| ctx.called_workflows.get(c.workflow.as_str()))
                .is_some_and(|sub_wf| {
                    sub_wf
                        .outputs
                        .values()
                        .any(|(_, raw)| !raw.trim().ends_with('?'))
                });
            if has_required_export {
                vec![FailureKind::Document]
            } else {
                Vec::new()
            }
        }
        NodeKind::Gate(_) => Vec::new(),
    }
}

type GateAssignment = BTreeMap<NodeId, OptionId>;

fn enumerate_gate_combinations(
    workflow: &Workflow,
    diags: &mut Vec<CheckDiagnostic>,
) -> Vec<GateAssignment> {
    let mut gates: Vec<(&NodeId, Vec<OptionId>)> = Vec::new();
    for (id, node) in &workflow.nodes {
        if let NodeKind::Gate(g) = &node.kind {
            // Only forward options (without `to`) determine which forward walk is taken.
            let forward_opts: Vec<OptionId> = g
                .options
                .iter()
                .filter(|o| o.to.is_none())
                .map(|o| o.id.clone())
                .collect();
            if !forward_opts.is_empty() {
                gates.push((id, forward_opts));
            }
        }
    }

    let mut total: usize = 1;
    for (_, opts) in &gates {
        total = total.saturating_mul(opts.len());
        if total > MAX_GATE_COMBINATIONS {
            let names: Vec<&str> = gates.iter().map(|(id, _)| id.as_str()).collect();
            diags.push(CheckDiagnostic {
                rule: CheckRule::GateCombinations,
                span: SourceSpan::default(),
                node: None,
                message: format!(
                    "gate combinations exceed {MAX_GATE_COMBINATIONS} (multiplying gates: {})",
                    names.join(", ")
                ),
                fix: "reduce the number of gates or options, or fix child gates in `call.gates`"
                    .to_string(),
            });
            return vec![BTreeMap::new()];
        }
    }

    let mut combos = vec![BTreeMap::new()];
    for (gid, opts) in gates {
        let mut next = Vec::with_capacity(combos.len() * opts.len());
        for base in &combos {
            for opt in &opts {
                let mut cloned = base.clone();
                cloned.insert(gid.clone(), opt.clone());
                next.push(cloned);
            }
        }
        combos = next;
    }
    combos
}

fn compute_walk_for_assignment(
    workflow: &Workflow,
    topo_order: &[NodeId],
    required_reads: &IndexMap<NodeId, BTreeSet<NodeId>>,
    assignment: &GateAssignment,
) -> BTreeSet<NodeId> {
    let mut env = MapValueEnv::default();
    for (gid, opt) in assignment {
        env.values.insert(
            format!("gates.{}", gid.as_str()),
            ExprValue::Text(opt.as_str().to_string()),
        );
    }

    let mut in_walk = BTreeSet::new();
    for id in topo_order {
        let Some(node) = workflow.nodes.get(id) else {
            continue;
        };
        if node.common.standby || node.is_invariant() {
            continue;
        }
        if let Some((_, when_expr, _)) = &node.common.when {
            if let Ok(Some(ExprValue::Bool(false))) = eval_expr(when_expr, &env) {
                continue;
            }
        }
        // Inherit exclusion through required reads.
        if let Some(reqs) = required_reads.get(id) {
            if reqs.iter().any(|dep| !in_walk.contains(dep)) {
                continue;
            }
        }
        in_walk.insert(id.clone());
    }
    in_walk
}

/// Runtime inputs can enable an option. Only rule it out on a static proof.
fn can_offer(option: &GateOption) -> bool {
    (option.to.is_none() || option.max != Some(0))
        && option.requires.as_ref().is_none_or(|(_, expr, _)| {
            known_gate_condition(expr, &MapValueEnv::default()) != Some(false)
        })
}

enum RouteSource<'a> {
    Failure { reachable: bool },
    Option(&'a GateOption),
}

/// Effective outgoing routes, including gate options and inherited failures.
type StandbyRoutes = BTreeMap<NodeId, BTreeSet<NodeId>>;

fn check_routes<const WITH_CALLEES: bool>(
    workflow: &Workflow,
    checked: &WorkflowAnalysis,
    ctx: &CheckContext,
    frame: &CallFrame<'_>,
    gate_combos: &[GateAssignment],
    diags: &mut Vec<CheckDiagnostic>,
) -> StandbyRoutes {
    let mut standby_senders = BTreeMap::new();

    for (id, node) in &workflow.nodes {
        let ancestors = checked.ancestors(id);

        // Node-specific rules, including a wildcard, take priority over defaults.
        let local = &node.common.on_failure;
        let mut possible = possible_workflow_failures::<WITH_CALLEES>(id, node, ctx, frame);
        if !possible.is_empty() {
            possible.extend([
                FailureKind::Cap,
                FailureKind::Interrupted,
                FailureKind::Checkout,
            ]);
            if matches!(&node.kind, NodeKind::Command(cmd) if !cmd.outputs.is_empty())
                || matches!(node.kind, NodeKind::Tasks(_))
            {
                possible.push(FailureKind::Document);
            }
            if matches!(node.kind, NodeKind::Agent(_) | NodeKind::Tasks(_)) {
                possible.extend([FailureKind::Notes, FailureKind::Contested]);
            }
            if node.is_a_review() {
                possible.push(FailureKind::TestsOwed);
            }
            if matches!(&node.kind, NodeKind::Agent(a) if a.independence != Independence::Session) {
                possible.push(FailureKind::Independence);
            }
            if matches!(
                node.kind,
                NodeKind::Agent(_) | NodeKind::Command(_) | NodeKind::Tasks(_)
            ) {
                possible.push(FailureKind::LaunchRefused);
            }
            // Checks may fail to run without an environment. The failure decision
            // is the fallback when the workflow supplies no infrastructure route.
            if matches!(node.kind, NodeKind::Tasks(_))
                || matches!(&node.kind, NodeKind::Agent(a) if a.permissions == PermissionsMode::Edit ||
                    a.criteria.iter().any(|c| matches!(c, NodeCriterion::Cmd { .. } | NodeCriterion::Run { .. })))
            {
                possible.push(FailureKind::Infra);
            }
        }
        let defaults = &workflow.defaults.on_failure;
        let inherited = defaults.iter().filter(|(key, _)| {
            !local.contains_key("*")
                && possible.iter().any(|kind| {
                    let kind = kind.as_str();
                    !local.contains_key(kind)
                        && (key.as_str() == kind
                            || (key.as_str() == "*" && !defaults.contains_key(kind)))
                })
        });
        for (key, (span, route)) in local.iter().chain(inherited) {
            if let FailureRoute::To { target, .. } = route {
                let reachable = possible.iter().any(|kind| {
                    key == kind.as_str() || (key == "*" && !local.contains_key(kind.as_str()))
                });
                validate_route_target(
                    id,
                    target,
                    *span,
                    RouteSource::Failure { reachable },
                    workflow,
                    checked,
                    &ancestors,
                    gate_combos,
                    &mut standby_senders,
                    diags,
                );
            }
        }

        // Gate option routes.
        if let NodeKind::Gate(g) = &node.kind {
            for opt in &g.options {
                if let Some((span, target)) = &opt.to {
                    validate_route_target(
                        id,
                        target,
                        *span,
                        RouteSource::Option(opt),
                        workflow,
                        checked,
                        &ancestors,
                        gate_combos,
                        &mut standby_senders,
                        diags,
                    );
                }
            }
        }
    }

    // `standby-ready`: a standby node must not wait on any sender, and its required reads
    // must be ancestors of EVERY sender that routes to it.
    let mut routes = StandbyRoutes::new();
    for (standby_id, senders) in standby_senders {
        let Some(standby_node) = workflow.nodes.get(&standby_id) else {
            continue;
        };
        let standby_ancestors = checked.ancestors(&standby_id);
        let mut standby_reqs = checked
            .required_reads
            .get(&standby_id)
            .cloned()
            .unwrap_or_default();
        standby_reqs.extend(predicate_producers(standby_node));
        for (sender_id, reachable) in &senders {
            if *reachable {
                routes
                    .entry(sender_id.clone())
                    .or_default()
                    .insert(standby_id.clone());
            }
            if standby_ancestors.contains(sender_id) {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::StandbyReady,
                    span: standby_node.common.span,
                    node: Some(standby_id.clone()),
                    message: format!(
                        "standby node `{standby_id}` depends on `{sender_id}`, which routes to it"
                    ),
                    fix: format!(
                        "remove `{sender_id}` from `after` and `context` of `{standby_id}`; use `context: [failure]` instead"
                    ),
                });
            }
            let sender_ancestors = checked.ancestors(sender_id);
            for req in &standby_reqs {
                if !sender_ancestors.contains(req) {
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::StandbyReady,
                        span: standby_node.common.span,
                        node: Some(standby_id.clone()),
                        message: format!(
                            "standby node `{standby_id}` requires `{req}`, which sender `{sender_id}` does not depend on"
                        ),
                        fix: format!(
                            "make `{req}` optional (`?`) or ensure `{sender_id}` waits for `{req}`"
                        ),
                    });
                }
            }
        }
    }
    routes
}

#[allow(clippy::too_many_arguments)]
fn validate_route_target(
    sender: &NodeId,
    target: &NodeId,
    span: SourceSpan,
    source: RouteSource<'_>,
    workflow: &Workflow,
    checked: &WorkflowAnalysis,
    sender_ancestors: &BTreeSet<NodeId>,
    gate_combos: &[GateAssignment],
    standby_senders: &mut BTreeMap<NodeId, Vec<(NodeId, bool)>>,
    diags: &mut Vec<CheckDiagnostic>,
) {
    let Some(target_node) = workflow.nodes.get(target) else {
        diags.push(CheckDiagnostic {
            rule: CheckRule::RouteTargetValid,
            span,
            node: Some(sender.clone()),
            message: format!("route target `{target}` does not exist"),
            fix: format!("declare node `{target}` or fix the `to:` target"),
        });
        return;
    };

    if target_node.is_invariant() {
        diags.push(CheckDiagnostic {
            rule: CheckRule::RouteTargetValid,
            span,
            node: Some(sender.clone()),
            message: format!("cannot route to invariant `{target}`"),
            fix: "route to an earlier node or a `standby: true` repair node".to_string(),
        });
        return;
    }

    if target_node.common.standby {
        // Validate even disabled options structurally. Only a statically
        // impossible choice can be omitted from the authorization walk.
        let reachable = match source {
            RouteSource::Failure { reachable } => reachable,
            RouteSource::Option(opt) => can_offer(opt),
        };
        standby_senders
            .entry(target.clone())
            .or_default()
            .push((sender.clone(), reachable));
        return;
    }

    if !sender_ancestors.contains(target) {
        diags.push(CheckDiagnostic {
            rule: CheckRule::RouteTargetValid,
            span,
            node: Some(sender.clone()),
            message: format!(
                "route target `{target}` is neither an ancestor of `{sender}` nor a `standby` node"
            ),
            fix: format!("route to an earlier node that `{sender}` depends on, or mark `{target}` as `standby: true`"),
        });
        return;
    }

    // `route-target-builds`: no route may target a `tasks` node that the sender waits for
    // and that reads its plan from another node.
    if let NodeKind::Tasks(t) = &target_node.kind {
        if let TaskPlanSource::Ref(plan_ref) = &t.plan {
            let planner_hint = plan_ref
                .strip_prefix("nodes.")
                .and_then(|r| r.split('.').next())
                .map(|p| format!("route to `{p}` (which writes the plan) or use `plan: self`"))
                .unwrap_or_else(|| {
                    "route to the node that writes the plan or use `plan: self`".to_string()
                });
            diags.push(CheckDiagnostic {
                rule: CheckRule::RouteTargetBuilds,
                span,
                node: Some(sender.clone()),
                message: format!(
                    "cannot route to `tasks` node `{target}` because it reads its plan from `{plan_ref}` and all tasks of that plan are already closed"
                ),
                fix: planner_hint,
            });
        }
    }

    // Check target availability across walks.
    let mut sender_walks = 0usize;
    let mut target_present_walks = 0usize;
    for combo in gate_combos {
        let walk = compute_walk_for_assignment(
            workflow,
            &checked.topo_order,
            &checked.required_reads,
            combo,
        );
        if walk.contains(sender) {
            sender_walks += 1;
            if walk.contains(target) {
                target_present_walks += 1;
            }
        }
    }
    if sender_walks > 0 {
        if matches!(source, RouteSource::Failure { .. }) && target_present_walks < sender_walks {
            diags.push(CheckDiagnostic {
                rule: CheckRule::RouteTargetValid,
                span,
                node: Some(sender.clone()),
                message: format!(
                    "failure route target `{target}` is outside the walk in some walk where `{sender}` runs"
                ),
                fix: "route to a node present on every walk of the sender, or to a `standby: true` repair node".to_string(),
            });
        } else if matches!(source, RouteSource::Option(_)) && target_present_walks == 0 {
            diags.push(CheckDiagnostic {
                rule: CheckRule::RouteTargetValid,
                span,
                node: Some(sender.clone()),
                message: format!(
                    "gate option target `{target}` is outside the walk in every walk of gate `{sender}`"
                ),
                fix: "remove the unreachable option or point `to:` to a node present in at least one walk".to_string(),
            });
        }
    }
}

fn known_gate_condition(expr: &Expr, known: &MapValueEnv) -> Option<bool> {
    let mut refs = Vec::new();
    collect_refs(expr, &mut refs);
    if expr_calls_open(expr)
        || refs.iter().any(|r| {
            r.root != "gates"
                || !known
                    .values
                    .contains_key(r.to_string().trim_end_matches('?'))
        })
    {
        return None;
    }
    match eval_expr(expr, known) {
        Ok(Some(ExprValue::Bool(value))) => Some(value),
        _ => None,
    }
}

fn check_walks(
    workflow: &Workflow,
    checked: &WorkflowAnalysis,
    config: &RunConfig,
    ctx: &CheckContext,
    gate_combos: &[GateAssignment],
    standby_routes: &StandbyRoutes,
    diags: &mut Vec<CheckDiagnostic>,
) -> (bool, BTreeSet<NodeId>) {
    let mut publishers = BTreeSet::new();
    let mut consumers = Vec::new();
    for (id, node) in &workflow.nodes {
        match &node.kind {
            NodeKind::PullRequest(pr) if pr.publishes() => {
                publishers.insert(id.clone());
            }
            NodeKind::PullRequest(_) => consumers.push(id),
            NodeKind::Gate(gate) if gate.observes_pull_request() => consumers.push(id),
            NodeKind::Call(_) => {
                // A single-file check cannot rule out publication inside an unloaded call.
                if !checked.calls_without_publication.contains(id) {
                    publishers.insert(id.clone());
                }
                if checked.calls_needing_publication.contains(id) {
                    consumers.push(id);
                }
            }
            _ => {}
        }
    }
    let dependencies: Vec<_> = consumers
        .into_iter()
        .map(|id| {
            let earlier: Vec<_> = checked
                .ancestors(id)
                .into_iter()
                .filter(|id| publishers.contains(id))
                .collect();
            (id, earlier)
        })
        .collect();
    let mut publishes = false;
    let mut needs_existing = BTreeSet::new();
    let mut reported_unsettled: BTreeSet<NodeId> = BTreeSet::new();
    let mut reported_fits: BTreeSet<(NodeId, OptionId)> = BTreeSet::new();
    // Keep the structural walks intact. For authorization, discard impossible
    // answers only when another walk still covers independent work at this gate.
    let mut disabled_answers = BTreeSet::new();
    let mut route_answers = BTreeSet::new();
    if ctx.profile == CheckProfile::UntrustedSafe {
        for (id, node) in &workflow.nodes {
            if let NodeKind::Gate(gate) = &node.kind {
                // Replay treats any matching route as a non-standing answer,
                // even if a forward option shares its ID and the route is withheld.
                route_answers.extend(
                    gate.options
                        .iter()
                        .filter(|opt| opt.to.is_some())
                        .map(|opt| (id, &opt.id)),
                );
                // Assignments identify answers by ID. One disabled option does
                // not rule out another option with the same ID.
                let forward = gate.options.iter().filter(|opt| opt.to.is_none());
                let offered: BTreeSet<_> = forward
                    .clone()
                    .filter(|opt| can_offer(opt))
                    .map(|opt| &opt.id)
                    .collect();
                if !offered.is_empty() {
                    for opt in forward.filter(|opt| !offered.contains(&opt.id)) {
                        disabled_answers.insert((id, &opt.id));
                    }
                }
            }
        }
    }
    let mut before_approval = BTreeSet::new();
    let mut max_walk_visits: u32 = 0;

    for combo in gate_combos {
        let walk = compute_walk_for_assignment(
            workflow,
            &checked.topo_order,
            &checked.required_reads,
            combo,
        );
        publishes |= publishers.iter().any(|node| walk.contains(node));
        for (id, earlier) in &dependencies {
            if walk.contains(*id) && !earlier.iter().any(|node| walk.contains(node)) {
                needs_existing.insert((*id).clone());
            }
        }

        // 1. `findings-are-settled`: every read-only agent node with no outputs (or reviewer)
        //    that can post findings must be followed by either an `open(...)` criterion with a
        //    `findings` route or a gate that shows `findings`.
        let mut nodes_with_findings_settle: BTreeSet<NodeId> = BTreeSet::new();
        for id in &walk {
            let Some(node) = workflow.nodes.get(id) else {
                continue;
            };
            let settles = match &node.kind {
                NodeKind::Gate(g) => g.shows.iter().any(|r| r.kind == ReadKind::Findings),
                NodeKind::Agent(a) => {
                    let has_open_crit = a.criteria.iter().any(
                        |c| matches!(c, NodeCriterion::Expect { expr, .. } if expr_calls_open(expr)),
                    );
                    let has_findings_route = node.common.on_failure.contains_key("findings")
                        || node.common.on_failure.contains_key("*")
                        || workflow.defaults.on_failure.contains_key("findings")
                        || workflow.defaults.on_failure.contains_key("*");
                    has_open_crit && has_findings_route
                }
                _ => false,
            };
            if settles {
                nodes_with_findings_settle.insert(id.clone());
            }
        }
        for id in &walk {
            let Some(node) = workflow.nodes.get(id) else {
                continue;
            };
            let can_post_findings = matches!(
                &node.kind,
                NodeKind::Agent(a) if a.permissions == PermissionsMode::Read
                    && (a.outputs.is_empty()
                        || a.outputs
                            .values()
                            .any(|ty| *ty == OutputType::Document(DocumentKind::Findings)))
                    && !a.criteria.iter().any(|c| matches!(c, NodeCriterion::Expect { expr, .. } if expr_calls_open(expr)))
            );
            if can_post_findings && !reported_unsettled.contains(id) {
                let settled_after = nodes_with_findings_settle
                    .iter()
                    .any(|s| s == id || checked.ancestors(s).contains(id));
                if !settled_after {
                    reported_unsettled.insert(id.clone());
                    diags.push(CheckDiagnostic {
                        rule: CheckRule::FindingsAreSettled,
                        span: node.common.span,
                        node: Some(id.clone()),
                        message: format!(
                            "read-only agent `{id}` can post findings, but no later criterion (`open(...)`) or gate (`shows: [findings]`) settles them on this walk"
                        ),
                        fix: "add an `expect: open(\"major\") == 0` criterion or a later gate with `shows: [findings]`".to_string(),
                    });
                }
            }
        }

        // 2. `fits-reads-on-route`: if an option is standing in this assignment, any non-optional
        //    `nodes.<x>.<y>` reference inside its `fits` must be in the walk when that option stands.
        for (gid, standing_opt) in combo {
            let Some(Node {
                kind: NodeKind::Gate(g),
                ..
            }) = workflow.nodes.get(gid)
            else {
                continue;
            };
            if let Some(opt) = g.options.iter().find(|o| &o.id == standing_opt) {
                if let Some((fspan, fexpr, _)) = &opt.fits {
                    let mut unguarded = Vec::new();
                    collect_unguarded_node_refs(fexpr, &BTreeSet::new(), &mut unguarded);
                    for r in unguarded {
                        if let Some(target_s) = r.segments.first() {
                            if let Ok(target) = NodeId::parse(target_s) {
                                if !walk.contains(&target)
                                    && reported_fits.insert((gid.clone(), opt.id.clone()))
                                {
                                    diags.push(CheckDiagnostic {
                                        rule: CheckRule::FitsReadsOnRoute,
                                        span: *fspan,
                                        node: Some(gid.clone()),
                                        message: format!(
                                            "`fits` on option `{}` of gate `{gid}` reads `{target}`, which is not in the walk when `{}` is standing",
                                            opt.id, opt.id
                                        ),
                                        fix: format!(
                                            "guard with `present(nodes.{target}.<out>?) && ...` or `!present(nodes.{target}.<out>?) || ...`, or read a node that runs when `{}` stands",
                                            opt.id
                                        ),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        // 3. `caps-declared`: longest non-human-extended walk must fit in `limits.visits`.
        let mut visits = u32::try_from(walk.len()).unwrap_or(u32::MAX);
        for id in &walk {
            let Some(node) = workflow.nodes.get(id) else {
                continue;
            };
            for (_, (_, route)) in &node.common.on_failure {
                match route {
                    FailureRoute::Retry { max } => visits = visits.saturating_add(*max),
                    FailureRoute::To { target, max } => {
                        let span_nodes =
                            if workflow.nodes.get(target).is_some_and(|t| t.common.standby) {
                                2u32
                            } else {
                                let between = walk
                                    .iter()
                                    .filter(|n| {
                                        *n == target
                                            || *n == id
                                            || (checked.ancestors(id).contains(*n)
                                                && checked.ancestors(n).contains(target))
                                    })
                                    .count();
                                u32::try_from(between.max(1)).unwrap_or(1)
                            };
                        visits = visits.saturating_add(max.saturating_mul(span_nodes));
                    }
                    FailureRoute::Ask => {}
                }
            }
        }
        max_walk_visits = max_walk_visits.max(visits);

        // 4. `untrusted-safe` profile check before the first `ask: always` human gate.
        // A node is strictly guarded iff every active forward path to it passes through
        // at least one non-external `ask: always` gate (preventing parallel-branch bypasses).
        if ctx.profile == CheckProfile::UntrustedSafe
            && !combo
                .iter()
                .any(|answer| disabled_answers.contains(&answer))
        {
            let mut guarded: BTreeSet<NodeId> = BTreeSet::new();
            let mut guaranteed = BTreeSet::new();
            let mut possible = BTreeSet::new();
            let mut known = MapValueEnv::default();
            for id in &checked.topo_order {
                let Some(node) = workflow.nodes.get(id) else {
                    continue;
                };
                if node.common.standby || node.is_invariant() {
                    continue;
                }
                // Missing runtime inputs and findings prove neither absence of
                // privileged work nor presence of a human approval.
                let condition = match &node.common.when {
                    None => Some(true),
                    Some((_, expr, _)) => known_gate_condition(expr, &known),
                };
                let empty_reqs = BTreeSet::new();
                let required = checked.required_reads.get(id).unwrap_or(&empty_reqs);
                if condition == Some(false) || !required.is_subset(&possible) {
                    continue;
                }
                possible.insert(id.clone());
                let mut deps = checked
                    .forward_deps
                    .get(id)
                    .into_iter()
                    .flatten()
                    .filter(|d| possible.contains(*d))
                    .peekable();
                let deps_guarded = deps.peek().is_some() && deps.all(|d| guarded.contains(d));
                let always_present = condition == Some(true) && required.is_subset(&guaranteed);
                if always_present {
                    guaranteed.insert(id.clone());
                    if let Some(answer) = combo
                        .get(id)
                        .filter(|answer| !route_answers.contains(&(id, *answer)))
                    {
                        known
                            .values
                            .insert(format!("gates.{id}"), ExprValue::Text(answer.to_string()));
                    }
                }
                let approval = requires_human_approval(node, workflow, config);
                if deps_guarded || (always_present && approval) {
                    guarded.insert(id.clone());
                } else if !approval {
                    before_approval.insert(id.clone());
                }
            }
        }
    }

    // Routing owes the target a visit independently of its forward dependencies.
    // Follow unapproved senders across all walks, including cyclic repair chains.
    let mut pending: VecDeque<_> = before_approval.iter().cloned().collect();
    while let Some(id) = pending.pop_front() {
        let Some(node) = workflow.nodes.get(&id) else {
            continue;
        };
        if requires_human_approval(node, workflow, config) {
            continue;
        }
        if !matches!(node.kind, NodeKind::Gate(_)) {
            if let Some(reason) = untrusted_violation(node, config) {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::UntrustedSafe,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!(
                        "node `{id}` runs before the first `ask: always` human gate under `--profile untrusted-safe`: {reason}"
                    ),
                    fix: "require a non-external `ask: always` gate before every path to this node or remove the privileged capability".to_string(),
                });
            }
        }
        for target in standby_routes.get(&id).into_iter().flatten() {
            if before_approval.insert(target.clone()) {
                pending.push_back(target.clone());
            }
        }
    }

    if max_walk_visits > config.limits.visits {
        diags.push(CheckDiagnostic {
            rule: CheckRule::CapsDeclared,
            span: SourceSpan::default(),
            node: None,
            message: format!(
                "longest automatic walk needs {}, exceeding `limits.visits` ({})",
                counted(max_walk_visits as usize, "visit", "visits"),
                config.limits.visits
            ),
            fix: "lower failure route `max` bounds or raise `limits.visits`".to_string(),
        });
    }

    // 5. `menu-can-hold`: every gate must keep at least one option that can be offered.
    for (id, node) in &workflow.nodes {
        let NodeKind::Gate(g) = &node.kind else {
            continue;
        };
        if g.options.is_empty() {
            diags.push(CheckDiagnostic {
                rule: CheckRule::MenuCanHold,
                span: node.common.span,
                node: Some(id.clone()),
                message: format!("gate `{id}` declares no options"),
                fix: "declare at least one forward option on the gate".to_string(),
            });
        } else {
            let all_permanently_false = g.options.iter().all(|o| {
                matches!(
                    o.requires.as_ref().map(|(_, e, _)| e),
                    Some(Expr::Lit(crate::expr::Literal::Bool(false)))
                )
            });
            if all_permanently_false {
                diags.push(CheckDiagnostic {
                    rule: CheckRule::MenuCanHold,
                    span: node.common.span,
                    node: Some(id.clone()),
                    message: format!("every option of gate `{id}` has `requires: false`"),
                    fix: "keep at least one option offerable".to_string(),
                });
            }
        }
    }
    (publishes, needs_existing)
}

fn requires_human_approval(node: &Node, workflow: &Workflow, config: &RunConfig) -> bool {
    let NodeKind::Gate(gate) = &node.kind else {
        return false;
    };
    let automatic_expiry = gate.on_expiry.as_ref().is_some_and(|(_, choice)| {
        gate.options
            .iter()
            .any(|opt| &opt.id == choice && can_offer(opt))
    });
    gate.external.is_none()
        && !automatic_expiry
        && gate
            .ask
            .or(workflow.defaults.ask)
            .unwrap_or(config.default_ask)
            == AskPolicy::Always
}

fn untrusted_violation(node: &Node, config: &RunConfig) -> Option<&'static str> {
    if !config.hooks.before.is_empty() || !config.hooks.after.is_empty() {
        return Some("hooks cannot run before the first `ask: always` gate");
    }
    match &node.kind {
        NodeKind::Command(_) => Some("`command` nodes cannot run before a human gate"),
        NodeKind::Tasks(_) => Some("`tasks` nodes cannot run before a human gate"),
        NodeKind::PullRequest(_) => Some("`pull_request` nodes cannot run before a human gate"),
        NodeKind::Agent(a) => {
            if a.permissions == PermissionsMode::Edit {
                return Some("`permissions: edit` is forbidden before a human gate");
            }
            if !a.network.as_ref().is_some_and(NetworkSpec::is_none) {
                return Some("`network` must be `none` before a human gate");
            }
            if !a.secrets.is_empty() {
                return Some("`secrets` are forbidden before a human gate");
            }
            if !a.mcp.is_empty() {
                return Some("`mcp` servers are forbidden before a human gate");
            }
            if !a.knowledge_rag.is_empty() {
                return Some("`knowledge_rag` is forbidden before a human gate");
            }
            if a.environment.is_some() {
                return Some("`environment` is forbidden before a human gate");
            }
            if a.context
                .iter()
                .any(|r| matches!(r.kind, ReadKind::Command(_)))
            {
                return Some("`context: [{ command: ... }]` is forbidden before a human gate");
            }
            None
        }
        NodeKind::Call(_) => Some("`call` nodes cannot run before a human gate"),
        NodeKind::Gate(_) => None,
    }
}

/// Returns node names guaranteed present whenever `expr` evaluates to `true`.
fn guaranteed_present_when_true(expr: &Expr) -> BTreeSet<String> {
    match expr {
        Expr::Call { name, args } if name == "present" => args
            .first()
            .and_then(|a| match a {
                Expr::Ref(RefPath { root, segments, .. }) if root == "nodes" => {
                    segments.first().cloned()
                }
                _ => None,
            })
            .into_iter()
            .collect(),
        Expr::And(a, b) => {
            let mut out = guaranteed_present_when_true(a);
            out.extend(guaranteed_present_when_true(b));
            out
        }
        Expr::Not(inner) => guaranteed_present_when_false(inner),
        _ => BTreeSet::new(),
    }
}

/// Returns node names guaranteed present whenever `expr` evaluates to `false`.
fn guaranteed_present_when_false(expr: &Expr) -> BTreeSet<String> {
    match expr {
        Expr::Not(inner) => guaranteed_present_when_true(inner),
        Expr::Or(a, b) => {
            let mut out = guaranteed_present_when_false(a);
            out.extend(guaranteed_present_when_false(b));
            out
        }
        _ => BTreeSet::new(),
    }
}

/// Collects every non-optional `nodes.<id>.<out>` read inside `expr` that is NOT
/// soundly short-circuit-guarded by `present(nodes.<id>.<out>?)` on its control path.
fn collect_unguarded_node_refs(expr: &Expr, guarded: &BTreeSet<String>, out: &mut Vec<RefPath>) {
    match expr {
        Expr::Lit(_) => {}
        Expr::Ref(r) => {
            if r.root == "nodes" && !r.optional {
                let is_guarded = r.segments.first().is_some_and(|n| guarded.contains(n));
                if !is_guarded {
                    out.push(r.clone());
                }
            }
        }
        Expr::Call { name, args } => {
            if name == "present" {
                // `present(nodes.x.y?)` uses optional `?`; only flag non-optional refs.
                for arg in args {
                    collect_unguarded_node_refs(arg, guarded, out);
                }
            } else {
                for arg in args {
                    collect_unguarded_node_refs(arg, guarded, out);
                }
            }
        }
        Expr::Not(inner) => collect_unguarded_node_refs(inner, guarded, out),
        Expr::And(a, b) => {
            collect_unguarded_node_refs(a, guarded, out);
            let mut guarded_b = guarded.clone();
            guarded_b.extend(guaranteed_present_when_true(a));
            collect_unguarded_node_refs(b, &guarded_b, out);
        }
        Expr::Or(a, b) => {
            collect_unguarded_node_refs(a, guarded, out);
            let mut guarded_b = guarded.clone();
            guarded_b.extend(guaranteed_present_when_false(a));
            collect_unguarded_node_refs(b, &guarded_b, out);
        }
        Expr::Cmp { left, right, .. } => {
            collect_unguarded_node_refs(left, guarded, out);
            collect_unguarded_node_refs(right, guarded, out);
        }
        Expr::InList { left, .. } => collect_unguarded_node_refs(left, guarded, out),
    }
}

fn collect_template_node_reads(
    text: &str,
    span: SourceSpan,
    acc: &mut Vec<(SourceSpan, NodeId, bool)>,
) {
    if let Ok(exprs) = extract_templates(text) {
        for e in exprs {
            let mut refs = Vec::new();
            collect_refs(&e, &mut refs);
            for r in refs {
                if r.root == "nodes" || r.root == "gates" {
                    if let Some(ns) = r.segments.first() {
                        if let Ok(nid) = NodeId::parse(ns) {
                            acc.push((span, nid, r.optional));
                        }
                    }
                }
            }
        }
    }
}

/// Predicates for membership and menu availability need their inputs up front.
/// A `fits` predicate can depend on later work and reopen the gate.
fn predicate_producers(node: &Node) -> impl Iterator<Item = NodeId> {
    let mut refs = Vec::new();
    if let Some((_, expr, _)) = &node.common.when {
        collect_refs(expr, &mut refs);
    }
    if let NodeKind::Gate(gate) = &node.kind {
        for option in &gate.options {
            if let Some((_, expr, _)) = &option.requires {
                collect_refs(expr, &mut refs);
            }
        }
    }
    refs.into_iter()
        .filter(|r| matches!(r.root.as_str(), "gates" | "nodes"))
        .filter_map(|r| NodeId::parse(r.segments.first()?).ok())
}

fn collect_prompt_source_reads(
    prompt: &Option<(SourceSpan, PromptSource)>,
    prompt_files: &BTreeMap<String, String>,
    acc: &mut Vec<(SourceSpan, NodeId, bool)>,
) {
    match prompt {
        Some((pspan, PromptSource::Inline(txt))) => {
            collect_template_node_reads(txt, *pspan, acc);
        }
        Some((pspan, PromptSource::File(pfile))) => {
            if let Some(txt) = prompt_files.get(pfile) {
                collect_template_node_reads(txt, *pspan, acc);
            }
        }
        None => {}
    }
}

fn referenced_node_reads(
    node: &Node,
    prompt_files: &BTreeMap<String, String>,
) -> Vec<(SourceSpan, NodeId, bool)> {
    let mut out = Vec::new();
    let collect_list = |reads: &[crate::workflow::ReadSpec],
                        acc: &mut Vec<(SourceSpan, NodeId, bool)>| {
        for r in reads {
            if let ReadKind::NodeOutput { node, optional, .. } = &r.kind {
                acc.push((r.span, node.clone(), *optional || r.when.is_some()));
            }
        }
    };
    match &node.kind {
        NodeKind::Agent(a) => {
            collect_list(&a.context, &mut out);
            collect_prompt_source_reads(&a.prompt, prompt_files, &mut out);
        }
        NodeKind::Command(c) => collect_list(&c.context, &mut out),
        NodeKind::Tasks(t) => {
            collect_list(&t.context, &mut out);
            collect_prompt_source_reads(&t.prompt, prompt_files, &mut out);
            if let TaskPlanSource::Ref(plan_ref) = &t.plan {
                if let Ok(ReadKind::NodeOutput { node, optional, .. }) =
                    crate::workflow::parse_read_string(plan_ref, t.plan_span)
                {
                    out.push((t.plan_span, node, optional));
                }
            }
            if let Some((span, ReadKind::NodeOutput { node, optional, .. })) = &t.spec {
                out.push((*span, node.clone(), *optional));
            }
        }
        NodeKind::Gate(g) => collect_list(&g.shows, &mut out),
        NodeKind::PullRequest(pr) => {
            if let Some(title) = &pr.title {
                collect_template_node_reads(title, node.common.span, &mut out);
            }
        }
        NodeKind::Call(c) => {
            for val in c.inputs.values() {
                collect_template_node_reads(val, node.common.span, &mut out);
            }
            for val in c.gates.values() {
                collect_template_node_reads(val, node.common.span, &mut out);
            }
        }
    }
    out
}

/// Validates `pack-contents-listed` over a pack manifest, its actual relative file paths,
/// and the prompt files referenced by its workflows.
pub fn check_pack_contents(
    manifest: &PackManifest,
    actual_files: &BTreeSet<String>,
    workflow_prompt_files: &[String],
) -> Result<(), Vec<CheckDiagnostic>> {
    let mut diags = Vec::new();
    let mut listed_entries: Vec<&str> = Vec::new();
    listed_entries.extend(manifest.contents.workflows.iter().map(String::as_str));
    listed_entries.extend(manifest.contents.prompts.iter().map(String::as_str));
    listed_entries.extend(manifest.contents.skills.iter().map(String::as_str));
    listed_entries.extend(manifest.contents.docs.iter().map(String::as_str));

    let covers = |entry: &str, file: &str| -> bool {
        let trimmed = entry.trim_end_matches('/');
        file == trimmed || file.starts_with(&format!("{trimmed}/"))
    };

    for entry in &listed_entries {
        if !actual_files.iter().any(|f| covers(entry, f)) {
            diags.push(CheckDiagnostic {
                rule: CheckRule::PackContentsListed,
                span: SourceSpan::default(),
                node: None,
                message: format!(
                    "pack manifest lists `{entry}`, which matches no file in the pack"
                ),
                fix: format!("create `{entry}` or remove it from `pack.yaml`"),
            });
        }
    }

    for file in actual_files {
        if file == "pack.yaml" {
            continue;
        }
        if !listed_entries.iter().any(|entry| covers(entry, file)) {
            diags.push(CheckDiagnostic {
                rule: CheckRule::PackContentsListed,
                span: SourceSpan::default(),
                node: None,
                message: format!("pack file `{file}` is not listed in `pack.yaml` `contents`"),
                fix: format!("add `{file}` (or its parent directory) to `pack.yaml` `contents`"),
            });
        }
    }

    for prompt in workflow_prompt_files {
        if !manifest.contents.prompts.iter().any(|p| covers(p, prompt)) {
            diags.push(CheckDiagnostic {
                rule: CheckRule::PackContentsListed,
                span: SourceSpan::default(),
                node: None,
                message: format!("workflow prompt `{prompt}` is not covered by `contents.prompts`"),
                fix: format!("move `{prompt}` under a path listed in `contents.prompts`"),
            });
        }
    }

    if diags.is_empty() {
        Ok(())
    } else {
        Err(diags)
    }
}

/// Simulation inputs for [`simulate_walk`] (supporting gate answers, simulated outputs, and major findings).
#[derive(Debug, Clone, Default)]
pub struct WalkOptions {
    /// Project approval policy used for determining whether advice can be skipped.
    pub default_ask: AskPolicy,
    /// Raw workflow inputs, decoded with the same types and defaults as a run.
    pub inputs: BTreeMap<String, String>,
    pub gates: BTreeMap<NodeId, OptionId>,
    /// Simulated node output values keyed as `nodes.<node>.<output>`.
    pub outputs: BTreeMap<String, ExprValue>,
    /// If true, simulate a major finding on the first review node to show repair routing.
    pub simulate_major_finding: bool,
}

/// Step in a simulated workflow walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkEntry {
    pub node: NodeId,
    pub note: String,
    pub offered_options: Vec<OptionId>,
    pub delivery_invariants: Vec<NodeId>,
}

/// Output of [`simulate_walk`].
#[derive(Debug, Clone)]
pub struct WalkTrace {
    /// First node that needs more facts, an eligible answer or another visit.
    /// A route asks for a new result, which one set of simulated outputs cannot supply.
    pub blocked: Option<NodeId>,
    pub entries: Vec<WalkEntry>,
    pub final_gates: BTreeMap<NodeId, OptionId>,
    pub invariants: Vec<NodeId>,
}

/// Simulates a workflow walk from start to `end`, applying gate answers, forward `fits`
/// reopenings, optional major-finding repair rounds, delivery-point invariants, and offered menus.
pub fn simulate_walk(checked: &CheckedWorkflow, opts: &WalkOptions) -> WalkTrace {
    let wf = &checked.workflow;
    let mut facts = crate::scheduler::input_env(&opts.inputs, checked);
    let mut gates = BTreeMap::new();
    let mut blocked = None;
    let mut entries = Vec::new();
    let mut visited: BTreeSet<NodeId> = BTreeSet::new();
    let mut triggered_finding = false;
    let mut changed_tree = false;

    // Iteratively run the next ready node in topological order, recomputing walk on reopen.
    /// Safety cap on simulation loop iterations.
    const MAX_SIM_STEPS: usize = 256;
    'walk: for _ in 0..MAX_SIM_STEPS {
        let crate::scheduler::Walk {
            env,
            active: active_walk,
            unresolved,
        } = crate::scheduler::resolve_conditions(
            checked,
            facts.clone(),
            |_, node, env| crate::scheduler::when_matches(node, env),
            |id, node| {
                crate::scheduler::can_skip_advice(id, node, checked, opts.default_ask, |gate| {
                    opts.gates.contains_key(gate)
                })
            },
        );

        // Evaluate `fits` on all currently standing gates before starting the next node.
        let gate_ids: Vec<NodeId> = gates.keys().cloned().collect();
        for gid in gate_ids {
            if !active_walk.contains(&gid) {
                continue;
            }
            let Some(standing) = gates.get(&gid).cloned() else {
                continue;
            };
            let Some(Node {
                kind: NodeKind::Gate(g),
                ..
            }) = wf.nodes.get(&gid)
            else {
                continue;
            };
            if let Some(pos) = g.options.iter().position(|o| o.id == standing) {
                if let Some(opt) = g.options.get(pos) {
                    if let Some((_, fexpr, _)) = &opt.fits {
                        if let Ok(FitsOutcome::False) = eval_fits(fexpr, &env) {
                            // Reopen forward to the first later non-`to` option whose `fits` is not False.
                            for later in g.options.iter().skip(pos + 1) {
                                if later.to.is_some()
                                    || !crate::scheduler::option_requires_ok(later, &env)
                                {
                                    continue;
                                }
                                let ok = match &later.fits {
                                    None => true,
                                    Some((_, le, _)) => {
                                        !matches!(eval_fits(le, &env), Ok(FitsOutcome::False))
                                    }
                                };
                                if ok {
                                    gates.insert(gid.clone(), later.id.clone());
                                    facts.values.insert(
                                        format!("gates.{}", gid.as_str()),
                                        ExprValue::Text(later.id.as_str().to_string()),
                                    );
                                    entries.push(WalkEntry {
                                        node: gid.clone(),
                                        note: format!(
                                            "reopened {standing} -> {} (by fit)",
                                            later.id
                                        ),
                                        offered_options: Vec::new(),
                                        delivery_invariants: Vec::new(),
                                    });
                                    continue 'walk;
                                }
                            }
                        }
                    }
                }
            }
        }

        // A producer always precedes its consumers. An unknown condition at this
        // point cannot be resolved by visiting a downstream node.
        let next_node = checked.topo_order.iter().find(|id| {
            unresolved.contains(*id) || (active_walk.contains(*id) && !visited.contains(*id))
        });
        let Some(nid) = next_node.cloned() else {
            break;
        };
        if unresolved.contains(&nid) {
            blocked = Some(nid);
            break;
        }
        let Some(node) = wf.nodes.get(&nid) else {
            break;
        };

        // Outputs become visible only after their producer runs.
        let prefix = format!("nodes.{}.", nid.as_str());
        for (k, v) in &opts.outputs {
            if k.starts_with(&prefix) {
                facts.values.insert(k.clone(), v.clone());
            }
        }

        let mut offered = Vec::new();
        let mut delivery_invs = Vec::new();
        let mut note = String::new();

        match &node.kind {
            NodeKind::Gate(g) => {
                for opt in &g.options {
                    let target_ok = match &opt.to {
                        None => true,
                        Some((_, target)) => {
                            active_walk.contains(target)
                                || wf.nodes.get(target).is_some_and(|t| t.common.standby)
                        }
                    };
                    if target_ok
                        && crate::scheduler::option_requires_ok(opt, &env)
                        && (opt.to.is_none() || opt.max != Some(0))
                    {
                        offered.push(opt.id.clone());
                    }
                }
                if g.shows.iter().any(|r| r.kind == ReadKind::Changes) && changed_tree {
                    delivery_invs.clone_from(&checked.invariants);
                }
                let choice = opts.gates.get(&nid).or_else(|| {
                    g.options
                        .iter()
                        .find(|o| o.to.is_none() && offered.contains(&o.id))
                        .map(|o| &o.id)
                });
                let Some(chosen) = choice.filter(|id| {
                    offered.contains(id)
                        && !g.options.iter().any(|o| &o.id == *id && o.to.is_some())
                }) else {
                    blocked = Some(nid);
                    break;
                };
                gates.insert(nid.clone(), chosen.clone());
                facts.values.insert(
                    format!("gates.{nid}"),
                    ExprValue::Text(chosen.as_str().to_string()),
                );
                note = format!("gate={chosen}");
            }
            NodeKind::Tasks(t) => {
                changed_tree = true;
                note = match &t.plan {
                    TaskPlanSource::SelfPlan => "tasks (plan: self)".to_string(),
                    TaskPlanSource::Ref(r) => format!("tasks (plan: {r})"),
                };
            }
            NodeKind::Agent(a) => {
                if a.permissions == PermissionsMode::Edit {
                    changed_tree = true;
                }
                if !a.roles.is_empty() {
                    note = format!(
                        "agent [{}]",
                        a.roles
                            .iter()
                            .map(crate::id::AgentName::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
            NodeKind::PullRequest(pr) if pr.publishes() => {
                if changed_tree {
                    delivery_invs.clone_from(&checked.invariants);
                }
                note = "pull_request".to_string();
            }
            NodeKind::PullRequest(_) => note = "pull_request (set)".to_string(),
            NodeKind::Command(_) | NodeKind::Call(_) => {}
        }

        visited.insert(nid.clone());
        entries.push(WalkEntry {
            node: nid.clone(),
            note,
            offered_options: offered,
            delivery_invariants: delivery_invs,
        });

        // Simulate major finding repair round on review node if requested.
        if opts.simulate_major_finding && !triggered_finding {
            if let Some((_, FailureRoute::To { target, .. })) =
                node.common.on_failure.get("findings")
            {
                triggered_finding = true;
                entries.push(WalkEntry {
                    node: target.clone(),
                    note: format!("repair triggered by findings on {nid}"),
                    offered_options: Vec::new(),
                    delivery_invariants: Vec::new(),
                });
                entries.push(WalkEntry {
                    node: nid.clone(),
                    note: "re-run after repair".to_string(),
                    offered_options: Vec::new(),
                    delivery_invariants: Vec::new(),
                });
            }
        }
    }

    WalkTrace {
        blocked,
        entries,
        final_gates: gates,
        invariants: checked.invariants.clone(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn pr_workflow(nodes: &str) -> Workflow {
        crate::workflow::parse_workflow(&format!(
            "version: 1\ndefaults: {{on_failure: {{\"*\": ask}}}}\nnodes:\n{nodes}\n"
        ))
        .unwrap()
    }

    fn pr_config() -> Config {
        let mut config = Config::default();
        config.run.agent_profiles.insert(
            AgentName::parse("builder").unwrap(),
            crate::config::AgentProfile::new(crate::id::ProviderId::parse("claude").unwrap()),
        );
        config
    }

    /// A run may wait for one signal, several together or the whole readiness policy.
    /// Reached by: `crates/domain/src/workflow.rs`, `crates/domain/src/pull_request.rs`, `crates/domain/src/scheduler.rs`
    #[test]
    fn pull_request_signals_and_settings_follow_publication() {
        let workflow = pr_workflow(
            r#"  write: {kind: agent, permissions: edit, scope: tree, role: builder, prompt: Build}
  verify: {kind: command, script: "true", invariant: true}
  open: {kind: pull_request, after: [write], draft: true}
  submit: {kind: pull_request, after: [open], set: {draft: false, wip: false}}
  watch:
    kind: gate
    after: [submit]
    external: pull_request
    expires: 2h
    on_expiry: timeout
    options:
      - {id: ship, on: ready}
      - {id: review, on: [ci_passed, approved]}
      - {id: tested, on: ci_passed}
      - {id: changes_requested}
      - {id: timeout}
      - {id: merged}
      - {id: closed}
  stop: {kind: pull_request, after: [watch], set: {auto_merge: false, queued: false}}"#,
        );
        let plan = check_workflow(workflow, &pr_config(), &CheckContext::default()).unwrap();
        let trace = simulate_walk(&plan, &WalkOptions::default());
        let deliveries: Vec<_> = trace
            .entries
            .iter()
            .filter(|step| !step.delivery_invariants.is_empty())
            .map(|step| step.node.as_str())
            .collect();
        assert_eq!(deliveries, ["open"]);
    }

    /// Reached by: `crates/domain/src/workflow.rs`
    #[test]
    fn pull_request_evidence_cannot_come_from_a_person_timer_or_recommendation() {
        let watch = r#"  open: {kind: pull_request}
  watch:
    kind: gate
    after: [open]
    external: pull_request
    expires: 1h
    on_expiry: timeout
    options: [{id: success, on: ready}, {id: merged}, {id: closed}, {id: timeout}]"#;
        for (from, to) in [
            ("external: pull_request", ""),
            (
                "external: pull_request",
                "external: pull_request\n    recommended_by: open",
            ),
            ("on_expiry: timeout", "on_expiry: success"),
            ("on_expiry: timeout", "on_expiry: merged"),
            ("on_expiry: timeout", ""),
            ("expires: 1h", ""),
            ("id: timeout", "id: timeout, on: ci_passed"),
            ("id: merged", "id: merged, on: ready"),
            ("id: closed", "id: closed, requires: 'false'"),
            ("id: success", "id: success, fits: 'true'"),
            ("id: success", "id: success, requires: 'true'"),
            ("id: success", "id: success, on: ci_passed}, {id: success"),
            ("id: success", "id: surprise}, {id: success"),
        ] {
            let source = watch.replace(from, to);
            let errors = check_workflow(
                pr_workflow(&source),
                &Config::default(),
                &CheckContext::default(),
            )
            .unwrap_err();
            assert!(
                errors.iter().any(|d| d.rule == CheckRule::ExternalOptions),
                "{source}\n{errors:?}"
            );
        }
    }

    /// Reached by: `crates/domain/src/workflow.rs`
    #[test]
    fn pull_request_consumers_need_a_predecessor_and_calls_can_supply_it() {
        let watch = r#"  watch: {kind: gate, external: pull_request, options: [{id: good, on: ready}, {id: merged}, {id: closed}]}"#;
        let set = "  mark: {kind: pull_request, set: {wip: true}}";
        let config = Config::default();
        for consumer in [watch, set] {
            let source = format!("  unrelated: {{kind: pull_request}}\n{consumer}");
            let errors = check_workflow(pr_workflow(&source), &config, &CheckContext::default())
                .unwrap_err();
            assert!(
                errors.iter().any(|d| d.rule == CheckRule::ReadsResolve),
                "{errors:?}"
            );
            let ctx = CheckContext {
                called_workflows: [("child".into(), pr_workflow(consumer))].into(),
                ..CheckContext::default()
            };
            let caller =
                "  open: {kind: pull_request}\n  use: {kind: call, after: [open], workflow: child}";
            check_workflow(pr_workflow(caller), &config, &ctx).unwrap();
            let second = format!("{caller}\n  other: {{kind: call, workflow: child}}");
            let errors = check_workflow(pr_workflow(&second), &config, &ctx).unwrap_err();
            assert!(
                errors.iter().any(|d| d.rule == CheckRule::ReadsResolve
                    && d.node.as_ref().is_some_and(|id| id.as_str() == "other")),
                "{errors:?}"
            );
            if consumer == watch {
                let fake =
                    caller.replace("workflow: child", "workflow: child, gates: {watch: good}");
                let errors = check_workflow(pr_workflow(&fake), &config, &ctx).unwrap_err();
                assert!(
                    errors.iter().any(|d| d.rule == CheckRule::ExternalOptions),
                    "{errors:?}"
                );
            }
        }
    }

    /// Reached by: `crates/domain/src/workflow.rs`
    #[test]
    fn pull_request_publication_in_a_call_must_be_on_the_consumers_path() {
        let source = r#"  decide: {kind: gate, options: [{id: publish}, {id: keep}]}
  open: {kind: call, workflow: child, when: 'gates.decide == "publish"'}
  update: {kind: pull_request, after: [open], set: {wip: false}}"#;
        let ctx = CheckContext {
            called_workflows: [(
                "child".into(),
                pr_workflow("  publish: {kind: pull_request}"),
            )]
            .into(),
            ..CheckContext::default()
        };
        let check = |source: &str| check_workflow(pr_workflow(source), &Config::default(), &ctx);
        let errors = check(source).unwrap_err();
        assert!(
            errors.iter().any(|d| d.rule == CheckRule::ReadsResolve),
            "{errors:?}"
        );
        check(&source.replace(
            "after: [open]",
            "after: [open], when: 'gates.decide == \"publish\"'",
        ))
        .unwrap();
    }

    /// An explicit dependency identifies the approval that has to come from a person at run time.
    /// Reached by: `crates/domain/src/workflow.rs`
    #[test]
    fn pull_request_auto_merge_requires_a_direct_human_approval() {
        let source = r#"  open: {kind: pull_request}
  consent:
    kind: gate
    after: [open]
    ask: always
    options: [{id: enable_auto_merge}, {id: decline}]
  enable: {kind: pull_request, when: 'gates.consent == "enable_auto_merge"', set: {auto_merge: true}}"#;
        let check = |yaml: &str| {
            check_workflow(
                pr_workflow(yaml),
                &Config::default(),
                &CheckContext::default(),
            )
        };
        check(source).unwrap();
        let after = source.replace(
            "when: 'gates.consent == \"enable_auto_merge\"'",
            "after: [consent]",
        );
        check(&after).unwrap();
        for invalid in [
            after.replace("after: [consent]", "after: [open]"),
            after.replace("ask: always", ""),
            after.replace("enable_auto_merge", "accept"),
            after.replace(
                "ask: always",
                "ask: always\n    expires: 1h\n    on_expiry: enable_auto_merge",
            ),
            after.replace("ask: always", "ask: always\n    recommended_by: open"),
        ] {
            let errors = check(&invalid).unwrap_err();
            assert!(
                errors.iter().any(|d| d.message.contains("auto_merge")),
                "{invalid}\n{errors:?}"
            );
        }
    }

    /// Reached by: `crates/domain/src/workflow.rs`
    #[test]
    fn pull_request_context_belongs_to_sessions() {
        let config = pr_config();
        let check = |step: &str| {
            let source =
                format!("  open: {{kind: pull_request}}\n  follow: {{after: [open], {step}}}");
            check_workflow(pr_workflow(&source), &config, &CheckContext::default())
        };
        check("kind: agent, role: builder, prompt: Inspect, outputs: {note: text}, context: [pull_request]").unwrap();
        check("kind: tasks, role: builder, plan: self, prompt: Inspect, context: [pull_request]")
            .unwrap();
        for step in [
            "kind: command, script: test, context: [pull_request]",
            "kind: gate, shows: [pull_request], options: [{id: continue}]",
        ] {
            let errors = check(step).unwrap_err();
            assert!(
                errors.iter().any(|d| d.rule == CheckRule::ReadsResolve),
                "{errors:?}"
            );
        }
    }

    /// Reached by: `crates/domain/src/scheduler.rs`
    #[test]
    fn untrusted_standby_routes_require_approval_on_every_path() {
        let source = r#"version: 1
defaults: {role: inspect, on_failure: {"*": ask}}
nodes:
  inspect:
    kind: agent
    prompt: Inspect
    permissions: read
    network: none
    outputs: {note: text}
    on_failure: {session: {to: repair, max: 1}}
  repair:
    kind: command
    standby: true
    script: "true"
"#;
        let mut config = Config::default();
        config.run.agent_profiles.insert(
            crate::id::AgentName::parse("inspect").unwrap(),
            crate::config::AgentProfile::new(crate::id::ProviderId::parse("claude").unwrap()),
        );
        let check = |yaml: &str, profile| {
            check_workflow(
                crate::workflow::parse_workflow(yaml).unwrap(),
                &config,
                &CheckContext {
                    profile,
                    ..CheckContext::default()
                },
            )
        };
        let reject = |yaml: &str| {
            check(yaml, CheckProfile::default()).unwrap();
            let errors = check(yaml, CheckProfile::UntrustedSafe).unwrap_err();
            assert!(
                errors.iter().any(|d| d.rule == CheckRule::UntrustedSafe
                    && d.node.as_ref().is_some_and(|id| id.as_str() == "repair")),
                "{errors:?}"
            );
        };
        let accept = |yaml: &str| {
            check(yaml, CheckProfile::UntrustedSafe).unwrap();
        };
        accept(&source.replace("session: {to:", "command: {to:"));
        let reviewed = source.replace("session: {to:", "independence: {to:");
        accept(&reviewed);
        reject(&reviewed.replace(
            "    prompt: Inspect\n",
            "    prompt: Inspect\n    roles: [inspect, inspect]\n    independence: model\n",
        ));
        let disabled_branch = source.replace(
            "  inspect:\n",
            r#"  choose:
    kind: gate
    options: [{id: skip, label: Skip}, {id: fix, label: Fix, requires: 'false'}]
  inspect:
    when: 'gates.choose == "fix"'
"#,
        );
        accept(&disabled_branch);
        reject(&disabled_branch.replace("requires: 'false'", "requires: 'true'"));
        reject(source);
        let inherited = source
            .replace("    on_failure: {session: {to: repair, max: 1}}", "")
            .replace(r#""*": ask"#, r#"session: {to: repair, max: 1}, "*": ask"#);
        reject(&inherited);
        accept(&inherited.replace(
            "    prompt: Inspect",
            "    prompt: Inspect\n    on_failure: {session: ask}",
        ));
        let approval = "  approve:\n    kind: gate\n    ask: always\n    options: [{id: ok, label: Approve}]\n";
        let guarded = source.replace(
            "  inspect:\n",
            &format!("{approval}  inspect:\n    after: [approve]\n"),
        );
        accept(&guarded);
        accept(
            &guarded
                .replace(
                    "    ask: always",
                    "    ask: always\n    expires: 1h\n    on_expiry: never",
                )
                .replace(
                    "label: Approve}]",
                    "label: Approve}, {id: never, label: Never, requires: 'false'}]",
                ),
        );
        reject(&guarded.replace(
            "    ask: always",
            "    ask: always\n    expires: 1h\n    on_expiry: ok",
        ));
        reject(&guarded.replace("    after: [approve]\n", "").replace(
            "    standby: true",
            "    standby: true\n    after: [approve]",
        ));
        let chained = source
            .replace(
                "  repair:\n",
                r#"  review:
    kind: agent
    standby: true
    prompt: Inspect
    permissions: read
    network: none
    outputs: {note: text}
    on_failure: {session: {to: repair, max: 1}}
  repair:
"#,
            )
            .replacen("to: repair", "to: review", 1);
        reject(&chained);
        let cycle = chained.replace(
            "    script: \"true\"",
            "    script: \"true\"\n    on_failure: {command: {to: review, max: 1}}",
        );
        reject(&cycle);
        let routed_gate = source
            .replace(
                "  repair:\n",
                r#"  confirm:
    kind: gate
    standby: true
    ask: always
    options: [{id: fix, label: Fix, to: repair, max: 1}, {id: stop, label: Stop}]
  repair:
"#,
            )
            .replacen("to: repair", "to: confirm", 1);
        accept(&routed_gate);
        let automatic_gate = routed_gate.replace("    ask: always\n", "");
        reject(&automatic_gate);
        accept(&automatic_gate.replace("label: Fix,", "label: Fix, requires: 'false',"));
        reject(&automatic_gate.replace(
            "label: Fix,",
            "label: Fix, requires: 'open(\"major\") == 0',",
        ));
    }

    #[test]
    fn disabled_duplicate_answers_cannot_erase_an_unguarded_walk() {
        let workflow = crate::workflow::parse_workflow(
            r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  run: {kind: command, script: "true"}
  later:
    kind: gate
    after: [run]
    options: [{id: ok, label: OK}, {id: ok, label: Disabled, requires: 'false'}]
"#,
        )
        .unwrap();
        let ctx = CheckContext {
            profile: CheckProfile::UntrustedSafe,
            ..Default::default()
        };
        let diagnostics = check_workflow(workflow, &Config::default(), &ctx).unwrap_err();
        assert!(diagnostics
            .iter()
            .any(|d| d.rule == CheckRule::UntrustedSafe
                && d.node.as_ref().is_some_and(|id| id.as_str() == "run")));
    }

    /// Reached by: `crates/domain/src/fold.rs`, `crates/domain/src/scheduler.rs`
    #[test]
    fn a_withheld_route_cannot_lend_its_id_to_a_guaranteed_approval() {
        let source = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  choose:
    kind: gate
    options:
      - {id: ok, label: OK}
      - {id: ok, label: Repair, to: repair, max: 1, requires: 'false'}
      - {id: skip, label: Skip, requires: 'false'}
  repair: {kind: command, standby: true, script: "true"}
  approve:
    kind: gate
    ask: always
    when: 'present(gates.choose?) && gates.choose == "ok"'
    options: [{id: yes, label: Approve}]
  run: {kind: command, after: [approve], script: "true"}
"#;
        let ctx = CheckContext {
            profile: CheckProfile::UntrustedSafe,
            ..Default::default()
        };
        let check = |yaml: &str| {
            check_workflow(
                crate::workflow::parse_workflow(yaml).unwrap(),
                &Config::default(),
                &ctx,
            )
        };
        check(&source.replace("id: ok, label: Repair", "id: fix, label: Repair")).unwrap();
        let errors = check(source).unwrap_err();
        assert!(errors.iter().any(|d| d.rule == CheckRule::UntrustedSafe
            && d.node.as_ref().is_some_and(|id| id.as_str() == "run")));
    }

    #[test]
    fn untrusted_work_requires_a_guaranteed_human_gate() {
        let source = r#"
version: 1
inputs: {confirm: {type: bool}}
defaults: {on_failure: {"*": ask}}
nodes:
  approval:
    kind: gate
    ask: always
    when: inputs.confirm
    options: [{id: ok, label: OK}]
  build:
    kind: command
    script: "true"
    after: [approval]
"#;
        let ctx = CheckContext {
            profile: CheckProfile::UntrustedSafe,
            ..Default::default()
        };
        let check = |yaml: &str| {
            check_workflow(
                crate::workflow::parse_workflow(yaml).unwrap(),
                &Config::default(),
                &ctx,
            )
        };
        assert!(check(source)
            .unwrap_err()
            .iter()
            .any(|d| d.rule == CheckRule::UntrustedSafe));
        let dynamic = source
            .replace("type: bool", "type: bool, default: false")
            .replace(
                "after: [approval]",
                "after: [approval]\n    when: 'present(inputs.confirm?)'",
            );
        assert!(check(&dynamic)
            .unwrap_err()
            .iter()
            .any(|d| d.rule == CheckRule::UntrustedSafe));
        check(&source.replace("    when: inputs.confirm\n", "")).unwrap();
    }

    #[test]
    fn inherited_standby_route_requires_approval_unless_overridden() {
        let source = r#"
version: 1
defaults: {on_failure: {command: {to: repair, max: 1}, "*": ask}}
nodes:
  build:
    kind: command
    script: "false"
  approve:
    kind: gate
    options: [{id: accept, label: Accept}]
  repair:
    kind: gate
    standby: true
    options: [{id: fix, label: Fix, requires: 'gates.approve == "accept"'}]
"#;
        let check = |yaml: &str| {
            check_workflow(
                crate::workflow::parse_workflow(yaml).unwrap(),
                &Config::default(),
                &CheckContext::default(),
            )
        };
        assert!(check(source)
            .unwrap_err()
            .iter()
            .any(|d| d.rule == CheckRule::StandbyReady));
        let unavailable_check = source.replace("command: {to:", "infra: {to:").replace(
            "kind: command\n    script: \"false\"",
            "kind: agent\n    prompt: Check\n    permissions: edit\n    scope: [src/**]",
        );
        assert!(check(&unavailable_check)
            .unwrap_err()
            .iter()
            .any(|d| d.rule == CheckRule::StandbyReady));
        let missing_output = source.replace("command: {to:", "document: {to:").replace(
            "script: \"false\"",
            "script: \"true\"\n    outputs: {note: text}",
        );
        assert!(check(&missing_output)
            .unwrap_err()
            .iter()
            .any(|d| d.rule == CheckRule::StandbyReady));
        check(&source.replace("kind: command", "kind: command\n    after: [approve]")).unwrap();
        check(&source.replace("kind: command", "kind: command\n    on_failure: {'*': ask}"))
            .unwrap();
    }

    #[test]
    fn command_node_rejects_tasks_spec_and_recommendation_outputs_but_allows_findings_and_questions(
    ) {
        let cfg = Config::default();
        for kind in ["tasks", "spec", "recommendation"] {
            let yaml = format!(
                r#"version: 1
description: Reject restricted command output
defaults:
  on_failure: {{ "*": ask }}
nodes:
  cmd:
    kind: command
    script: "true"
    outputs: {{ out: {kind} }}
"#
            );
            let wf = crate::workflow::parse_workflow(&yaml).unwrap();
            let err = check_workflow(wf, &cfg, &CheckContext::default())
                .expect_err(&format!("command node declaring `{kind}` must fail check"));
            assert!(
                err.iter().any(|d| d.message.contains("cannot declare")),
                "expected cannot-declare diagnostic for `{kind}`, got: {err:?}"
            );
        }

        let allowed_yaml = r#"version: 1
description: Allow findings and questions command outputs
defaults:
  on_failure: { "*": ask }
nodes:
  cmd:
    kind: command
    script: "true"
    outputs: { f: findings, q: questions, note: text }
  gate-settle:
    kind: gate
    after: [cmd]
    shows: [nodes.cmd.f]
    ask: always
    options:
      - { id: ok, label: Ok }
"#;
        let wf = crate::workflow::parse_workflow(allowed_yaml).unwrap();
        check_workflow(wf, &cfg, &CheckContext::default())
            .expect("command node must permit findings, questions, and text outputs");
    }

    #[test]
    fn output_inference_memoizes_wide_call_chains_and_enforces_call_depth() {
        use std::fmt::Write as _;

        // Build a 4-level nested call chain where every level forwards 40 outputs from the next
        // level (40^4 = 2.56M resolutions without memoization; linear with memoization).
        let width = 40usize;
        let mut leaf_outs = String::new();
        for i in 0..width {
            let _ = writeln!(leaf_outs, "      o-{i}: text");
        }
        let mut leaf_wf_outs = String::new();
        for i in 0..width {
            let _ = writeln!(leaf_wf_outs, "  o-{i}: nodes.w.o-{i}");
        }
        let leaf_yaml = format!(
            "version: 1\ndescription: Leaf\ndefaults:\n  role: r\n  on_failure: {{ \"*\": ask }}\noutputs:\n{leaf_wf_outs}nodes:\n  w:\n    kind: agent\n    prompt: p\n    outputs:\n{leaf_outs}"
        );
        let mk_fwd = |next_wf: &str| {
            let mut outs = String::new();
            for i in 0..width {
                let _ = writeln!(outs, "  o-{i}: nodes.c.o-{i}");
            }
            format!(
                "version: 1\ndescription: Fwd\ndefaults:\n  on_failure: {{ \"*\": ask }}\noutputs:\n{outs}nodes:\n  c:\n    kind: call\n    workflow: {next_wf}\n"
            )
        };
        let mut ctx = CheckContext::default();
        ctx.called_workflows.insert(
            "l4".into(),
            crate::workflow::parse_workflow(&leaf_yaml).unwrap(),
        );
        ctx.called_workflows.insert(
            "l3".into(),
            crate::workflow::parse_workflow(&mk_fwd("l4")).unwrap(),
        );
        ctx.called_workflows.insert(
            "l2".into(),
            crate::workflow::parse_workflow(&mk_fwd("l3")).unwrap(),
        );
        ctx.called_workflows.insert(
            "l1".into(),
            crate::workflow::parse_workflow(&mk_fwd("l2")).unwrap(),
        );

        let root_wf = crate::workflow::parse_workflow(&mk_fwd("l1")).unwrap();
        let mut cfg = Config::default();
        cfg.run.agent_profiles.insert(
            crate::id::AgentName::parse("r").unwrap(),
            crate::config::AgentProfile {
                model: Some("claude-sonnet-4-6".into()),
                ..crate::config::AgentProfile::new(crate::id::ProviderId::parse("claude").unwrap())
            },
        );
        cfg.run.limits.call_depth = 5;
        let checked = check_workflow(root_wf.clone(), &cfg, &ctx)
            .expect("memoized 4-level wide call chain must check quickly within call_depth=5");
        let root_call_outs = checked
            .call_outputs
            .get(&NodeId::parse("c").unwrap())
            .expect("root call outputs inferred");
        assert_eq!(root_call_outs.len(), width);

        // Lowering `limits.call_depth` to 2 must bound inference and reject the 4-level chain.
        cfg.run.limits.call_depth = 2;
        let err = check_workflow(root_wf, &cfg, &ctx)
            .expect_err("4-level chain must fail when limits.call_depth=2");
        assert!(
            err.iter().any(|d| d.message.contains("call_depth")),
            "expected call_depth diagnostic, got: {err:?}"
        );
    }

    #[test]
    fn check_workflow_memoizes_wide_diamond_dags_and_preserves_cycle_detection() {
        use std::fmt::Write as _;

        // 4-level diamond DAG with 40 calls per level (40^4 = 2.56M distinct call paths if unmemoized).
        let width = 40usize;
        let leaf_yaml = "version: 1\ndescription: Leaf\ndefaults:\n  role: r\n  on_failure: { \"*\": ask }\noutputs:\n  note: nodes.w.note\nnodes:\n  w:\n    kind: agent\n    prompt: p\n    outputs:\n      note: text\n";
        let mk_diamond = |next_wf: &str| {
            let mut nodes = String::new();
            for i in 0..width {
                let _ = writeln!(nodes, "  c-{i}:\n    kind: call\n    workflow: {next_wf}");
            }
            format!(
                "version: 1\ndescription: Diamond\ndefaults:\n  on_failure: {{ \"*\": ask }}\noutputs:\n  note: nodes.c-0.note\nnodes:\n{nodes}"
            )
        };
        let mut ctx = CheckContext::default();
        ctx.called_workflows.insert(
            "d4".into(),
            crate::workflow::parse_workflow(leaf_yaml).unwrap(),
        );
        ctx.called_workflows.insert(
            "d3".into(),
            crate::workflow::parse_workflow(&mk_diamond("d4")).unwrap(),
        );
        ctx.called_workflows.insert(
            "d2".into(),
            crate::workflow::parse_workflow(&mk_diamond("d3")).unwrap(),
        );
        ctx.called_workflows.insert(
            "d1".into(),
            crate::workflow::parse_workflow(&mk_diamond("d2")).unwrap(),
        );
        let root_wf = crate::workflow::parse_workflow(&mk_diamond("d1")).unwrap();
        let mut cfg = Config::default();
        cfg.run.agent_profiles.insert(
            crate::id::AgentName::parse("r").unwrap(),
            crate::config::AgentProfile {
                model: Some("claude-sonnet-4-6".into()),
                ..crate::config::AgentProfile::new(crate::id::ProviderId::parse("claude").unwrap())
            },
        );
        cfg.run.limits.call_depth = 4;
        let checked = check_workflow(root_wf.clone(), &cfg, &ctx)
            .expect("4-level 40-wide diamond DAG must validate quickly via memoization");
        assert_eq!(
            checked
                .call_outputs
                .get(&NodeId::parse("c-0").unwrap())
                .and_then(|m| m.get(&OutputName::parse("note").unwrap())),
            Some(&OutputType::Text)
        );

        // Failing 40-wide 4-level diamond (unknown agent profile in leaf `d4`) MUST NOT multiply
        // diagnostics exponentially (must stay O(1)/O(W*D), never 40^4 = 2.56M).
        let mut failing_ctx = ctx.clone();
        failing_ctx.called_workflows.insert(
            "d4".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: Bad Leaf\ndefaults:\n  role: missing-agent-profile\n  on_failure: { \"*\": ask }\noutputs:\n  note: nodes.w.note\nnodes:\n  w:\n    kind: agent\n    prompt: p\n    outputs:\n      note: text\n",
            )
            .unwrap(),
        );
        let fail_diags = check_workflow(root_wf.clone(), &cfg, &failing_ctx)
            .expect_err("failing leaf in 40-wide 4-level diamond must fail");
        assert!(
            fail_diags.len() <= 4,
            "failing wide diamond must not multiply diagnostics across arms, got {}",
            fail_diags.len()
        );
        assert!(
            fail_diags.iter().any(|d| d
                .message
                .contains("unknown agent profile `missing-agent-profile`")),
            "expected unknown agent profile diagnostic, got: {fail_diags:?}"
        );

        // Depth-capped 40-wide 4-level diamond (`limits.call_depth = 3`) must stay bounded too.
        cfg.run.limits.call_depth = 3;
        let cap_diags = check_workflow(root_wf.clone(), &cfg, &ctx)
            .expect_err("4-level diamond must fail when limits.call_depth=3");
        assert!(
            cap_diags.len() <= width + 4,
            "depth-capped wide diamond must stay bounded, got {}",
            cap_diags.len()
        );
        assert!(
            cap_diags.iter().any(|d| d.message.contains("call_depth")),
            "expected call_depth diagnostic, got: {cap_diags:?}"
        );

        // Strictly internal mutual cycle at the bottom of a 40-wide 4-level diamond (`d4 -> e -> d4`)
        // MUST still memoize cleanly across all 40^4 arms without exponential fallback.
        cfg.run.limits.call_depth = 6;
        let mut internal_cycle_ctx = ctx.clone();
        internal_cycle_ctx.called_workflows.insert(
            "d4".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: Cycle Leaf\ndefaults:\n  on_failure: { \"*\": ask }\noutputs:\n  note: nodes.loop.note\nnodes:\n  loop:\n    kind: call\n    workflow: e\n",
            )
            .unwrap(),
        );
        internal_cycle_ctx.called_workflows.insert(
            "e".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: Cycle Partner\ndefaults:\n  on_failure: { \"*\": ask }\noutputs:\n  note: nodes.back.note\nnodes:\n  back:\n    kind: call\n    workflow: d4\n",
            )
            .unwrap(),
        );
        let internal_diags = check_workflow(root_wf.clone(), &cfg, &internal_cycle_ctx)
            .expect_err("internal cycle at bottom of wide diamond must fail fast");
        assert!(
            internal_diags.len() <= 4,
            "internal cycle at bottom of wide diamond must not multiply diagnostics, got {}",
            internal_diags.len()
        );
        assert!(
            internal_diags
                .iter()
                .any(|d| d.rule == CheckRule::ForwardAcyclic && d.message.contains("cycle")),
            "expected cycle diagnostic, got: {internal_diags:?}"
        );

        // Wide 40-wide ancestor cycle (`root -> d1 -> d2 -> d3 -> root`) at default `call_depth=4`
        // MUST also cache equivalent ancestor contexts in both `CheckedCallMemo` and
        // `OutputInferenceMemo` instead of expanding 40^4 = 2.56M diagnostics.
        cfg.run.limits.call_depth = 4;
        let mut ancestor_cycle_ctx = CheckContext {
            current_workflow: Some("root".into()),
            ..Default::default()
        };
        ancestor_cycle_ctx.called_workflows.insert(
            "d3".into(),
            crate::workflow::parse_workflow(&mk_diamond("root")).unwrap(),
        );
        ancestor_cycle_ctx.called_workflows.insert(
            "d2".into(),
            crate::workflow::parse_workflow(&mk_diamond("d3")).unwrap(),
        );
        ancestor_cycle_ctx.called_workflows.insert(
            "d1".into(),
            crate::workflow::parse_workflow(&mk_diamond("d2")).unwrap(),
        );
        let ancestor_diags = check_workflow(root_wf.clone(), &cfg, &ancestor_cycle_ctx)
            .expect_err("40-wide ancestor cycle root -> d1 -> d2 -> d3 -> root must fail fast");
        assert!(
            ancestor_diags.len() <= width + 4,
            "40-wide ancestor cycle must stay bounded, got {}",
            ancestor_diags.len()
        );
        assert!(
            ancestor_diags
                .iter()
                .any(|d| d.rule == CheckRule::ForwardAcyclic && d.message.contains("root")),
            "expected ancestor cycle diagnostic mentioning `root`, got: {ancestor_diags:?}"
        );

        // Same 40-wide ancestor cycle when authoritative `known_workflows` omits `root`
        // (e.g., during replay after the root file disappeared from disk): cycle detection MUST
        // run before unknown-name rejection so `required_ancestors` records `root` and every
        // equivalent arm still hits the cache instead of expanding 40^4 diagnostics.
        let mut auth_ancestor_ctx = ancestor_cycle_ctx;
        auth_ancestor_ctx.known_workflows_authoritative = true;
        auth_ancestor_ctx.known_workflows =
            BTreeSet::from(["d1".to_string(), "d2".to_string(), "d3".to_string()]);
        let auth_ancestor_diags = check_workflow(root_wf, &cfg, &auth_ancestor_ctx)
            .expect_err("40-wide ancestor cycle with authoritative {d1, d2, d3} must fail fast");
        assert!(
            auth_ancestor_diags.len() <= width + 4,
            "authoritative 40-wide ancestor cycle must stay bounded, got {}",
            auth_ancestor_diags.len()
        );
        assert!(
            auth_ancestor_diags
                .iter()
                .any(|d| d.rule == CheckRule::ForwardAcyclic && d.message.contains("root")),
            "expected ForwardAcyclic cycle diagnostic mentioning `root`, got: {auth_ancestor_diags:?}"
        );

        // Soundness: caching a visit on `first` MUST NOT mask a cycle on `second`.
        let mut cycle_ctx = CheckContext {
            current_workflow: Some("root".into()),
            ..Default::default()
        };
        cycle_ctx.called_workflows.insert(
            "a".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: A\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  s:\n    kind: call\n    workflow: shared\n",
            )
            .unwrap(),
        );
        cycle_ctx.called_workflows.insert(
            "shared".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: Shared\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  to-b:\n    kind: call\n    workflow: b\n",
            )
            .unwrap(),
        );
        cycle_ctx.called_workflows.insert(
            "b".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: B\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  back:\n    kind: call\n    workflow: shared\n",
            )
            .unwrap(),
        );
        let cycle_root = crate::workflow::parse_workflow(
            "version: 1\ndescription: Root\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  first:\n    kind: call\n    workflow: a\n  second:\n    kind: call\n    workflow: b\n",
        )
        .unwrap();
        let diags = check_workflow(cycle_root, &cfg, &cycle_ctx)
            .expect_err("memoization must still detect cycle through shared callee on second arm");
        assert!(
            diags.iter().any(|d| {
                d.node.as_ref().map(NodeId::as_str) == Some("second")
                    && d.rule == CheckRule::ForwardAcyclic
                    && d.message.contains("cycle")
            }),
            "expected ForwardAcyclic cycle diagnostic on `second`, got: {diags:?}"
        );

        // Even when the first arm caches `shared` cleanly without hitting a cycle (because `shared -> b`
        // hits the depth cap at depth 3 when `limits.call_depth == 3`), the second arm (`root -> b -> mid -> shared -> b`)
        // MUST miss the cache because `b` is in `shared`'s reachable set and report a cycle!
        let mut depth_cycle_ctx = CheckContext {
            current_workflow: Some("root".into()),
            ..Default::default()
        };
        depth_cycle_ctx.called_workflows.insert(
            "a".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: A\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  m:\n    kind: call\n    workflow: mid\n",
            )
            .unwrap(),
        );
        depth_cycle_ctx.called_workflows.insert(
            "b".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: B\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  m:\n    kind: call\n    workflow: mid\n",
            )
            .unwrap(),
        );
        depth_cycle_ctx.called_workflows.insert(
            "mid".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: Mid\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  s:\n    kind: call\n    workflow: shared\n",
            )
            .unwrap(),
        );
        depth_cycle_ctx.called_workflows.insert(
            "shared".into(),
            crate::workflow::parse_workflow(
                "version: 1\ndescription: Shared\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  to-b:\n    kind: call\n    workflow: b\n",
            )
            .unwrap(),
        );
        let depth_cycle_root = crate::workflow::parse_workflow(
            "version: 1\ndescription: Root\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  first:\n    kind: call\n    workflow: a\n  second:\n    kind: call\n    workflow: b\n",
        )
        .unwrap();
        cfg.run.limits.call_depth = 3;
        let depth_diags = check_workflow(depth_cycle_root, &cfg, &depth_cycle_ctx).expect_err(
            "depth-capped cached `shared` must still detect cycle on second arm reaching `b`",
        );
        assert!(
            depth_diags.iter().any(|d| {
                d.node.as_ref().map(NodeId::as_str) == Some("second")
                    && d.rule == CheckRule::ForwardAcyclic
                    && d.message.contains("cycle")
            }),
            "expected ForwardAcyclic cycle diagnostic on `second`, got: {depth_diags:?}"
        );
    }

    #[test]
    fn check_local_workflow_matches_empty_context_and_typed_doc_literals_are_rejected() {
        let yaml = r#"version: 1
description: Local call check parity
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: child
"#;
        let wf_a = crate::workflow::parse_workflow(yaml).unwrap();
        let wf_b = crate::workflow::parse_workflow(yaml).unwrap();
        let mut cfg = Config::default();
        let empty_ctx = CheckContext {
            profile: CheckProfile::Standard,
            ..CheckContext::default()
        };
        let local_checked = check_local_workflow(wf_a, &cfg, CheckProfile::Standard).unwrap();
        let full_checked = check_workflow(wf_b, &cfg, &empty_ctx).unwrap();
        assert_eq!(local_checked.forward_deps, full_checked.forward_deps);
        assert_eq!(local_checked.topo_order, full_checked.topo_order);
        assert_eq!(local_checked.invariants, full_checked.invariants);
        assert_eq!(local_checked.required_reads, full_checked.required_reads);
        assert_eq!(
            local_checked.ignore_given_gates,
            full_checked.ignore_given_gates
        );
        assert_eq!(local_checked.call_outputs, full_checked.call_outputs);
        assert!(local_checked
            .call_outputs
            .contains_key(&NodeId::parse("sub").unwrap()));

        cfg.run.limits.call_depth = 0;
        let wf_a = crate::workflow::parse_workflow(yaml).unwrap();
        let wf_b = crate::workflow::parse_workflow(yaml).unwrap();
        assert_eq!(
            check_local_workflow(wf_a, &cfg, CheckProfile::Standard).unwrap_err(),
            check_workflow(wf_b, &cfg, &empty_ctx).unwrap_err()
        );

        let mut cfg = Config::default();
        cfg.run.limits.call_depth = 2;
        let child = crate::workflow::parse_workflow(
            r#"version: 1
description: Child requiring typed documents
defaults:
  on_failure: { "*": ask }
inputs:
  plan: { type: tasks, required: true }
  findings: { type: findings, required: true }
nodes:
  g:
    kind: gate
    ask: always
    options:
      - { id: ok, label: Ok }
"#,
        )
        .unwrap();
        let parent = crate::workflow::parse_workflow(
            r#"version: 1
description: Parent passing malformed JSON documents
defaults:
  on_failure: { "*": ask }
nodes:
  invoke:
    kind: call
    workflow: child
    inputs:
      plan: '{"claim":"x","why":{"reason":"y","from":[]},"steps":[{}],"limits":{"same":[]},"sources":{"read":[]}}'
      findings: '{"findings":[{}]}'
"#,
        )
        .unwrap();
        let mut ctx = CheckContext::default();
        ctx.called_workflows.insert("child".into(), child);
        let diags = check_workflow(parent, &cfg, &ctx)
            .expect_err("malformed typed document call input literals must fail static check");
        assert!(
            diags
                .iter()
                .any(|d| d.rule == CheckRule::ExprType && d.message.contains("plan")),
            "expected ExprType diagnostic for malformed tasks literal, got: {diags:?}"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.rule == CheckRule::ExprType && d.message.contains("findings")),
            "expected ExprType diagnostic for malformed findings literal, got: {diags:?}"
        );
    }

    /// A planner in a called workflow writes for whoever builds the plan, so every workflow of the
    /// run counts, however deep the call.
    #[test]
    fn a_workflow_builds_a_plan_when_one_it_calls_does() {
        let calls = |name: &str| {
            crate::workflow::parse_workflow(&format!(
                "version: 1\ndescription: Calls\ndefaults:\n  on_failure: {{ \"*\": ask }}\nnodes:\n  go:\n    kind: call\n    workflow: {name}\n"
            ))
            .unwrap()
        };
        let runs = |nodes: &str| {
            crate::workflow::parse_workflow(&format!(
                "version: 1\ndescription: Runs\ndefaults:\n  role: r\n  on_failure: {{ \"*\": ask }}\nnodes:\n{nodes}"
            ))
            .unwrap()
        };
        let plans =
            "  plan:\n    kind: agent\n    prompt: Plan it\n    outputs:\n      tasks: tasks\n";
        let builds = format!(
            "{plans}  work:\n    kind: tasks\n    plan: nodes.plan.tasks\n    prompt: Build it\n"
        );
        let mut config = Config::default();
        config.run.agent_profiles.insert(
            crate::id::AgentName::parse("r").unwrap(),
            crate::config::AgentProfile {
                model: Some("claude-sonnet-4-6".into()),
                ..crate::config::AgentProfile::new(crate::id::ProviderId::parse("claude").unwrap())
            },
        );
        for (leaf, expected) in [(builds.as_str(), true), (plans, false)] {
            let mut ctx = CheckContext::default();
            ctx.called_workflows.insert("leaf".into(), runs(leaf));
            ctx.called_workflows.insert("middle".into(), calls("leaf"));
            for workflow in [runs(leaf), calls("leaf"), calls("middle")] {
                let checked = check_workflow(workflow, &config, &ctx).unwrap();
                assert_eq!(checked.builds_a_plan(), expected, "{:?}", checked.workflow);
            }
        }
    }

    #[test]
    fn checked_workflow_classifies_scalar_and_non_scalar_outputs_across_expressions_and_calls() {
        let mut cfg = Config::default();
        cfg.run.agent_profiles.insert(
            AgentName::parse("r").unwrap(),
            crate::config::AgentProfile::new(crate::id::ProviderId::parse("claude").unwrap()),
        );
        cfg.run.limits.call_depth = 3;

        let child_yaml = r#"version: 1
description: Child exporting scalar and non-scalar outputs
defaults:
  role: r
  on_failure: { "*": ask }
inputs:
  request: { type: text, required: true }
  flag: { type: bool, default: false }
  retries: { type: int, default: 1 }
  mode: { type: enum, values: [fast, safe], default: fast }
  brief: { type: spec, required: false }
outputs:
  in-text: inputs.request
  in-bool: inputs.flag
  in-int: inputs.retries
  in-enum: inputs.mode
  in-doc: inputs.brief
  gate-choice: gates.approve
  node-text: nodes.work.summary?
  node-bool: nodes.work.ok
  node-int: nodes.work.count
  node-paths: nodes.work.files
  node-doc: nodes.work.spec-doc
  run-id: run.short_id
  proj-slug: project.slug
  wf-name: workflow.name
  var-env: vars.env
  opt-title: work_item.title
  opt-title-q: work_item.title?
  opt-fact: work_item.facts.found-in
  opt-attr: attributes.tier
  expr-present: present(work_item.labels)
  expr-coalesce: coalesce(work_item.title, "none")
  expr-count: count(run.changed)
  expr-cmp: inputs.retries > 0
  non-scalar-labels: work_item.labels
  non-scalar-labels-q: work_item.labels?
  non-scalar-paths: run.changed
nodes:
  work:
    kind: agent
    prompt: p
    outputs:
      summary: text
      ok: bool
      count: int
      files: paths
      spec-doc: spec
  approve:
    kind: gate
    ask: always
    options:
      - { id: approve, label: Approve }
"#;
        let child_wf = crate::workflow::parse_workflow(child_yaml).unwrap();
        let checked_child = check_local_workflow(child_wf.clone(), &cfg, CheckProfile::Standard)
            .expect("child workflow with mixed scalar and non-scalar outputs must check cleanly");

        for scalar in [
            "in-text",
            "in-bool",
            "in-int",
            "in-enum",
            "gate-choice",
            "node-text",
            "node-bool",
            "node-int",
            "run-id",
            "proj-slug",
            "wf-name",
            "var-env",
            "opt-title",
            "opt-title-q",
            "opt-fact",
            "opt-attr",
            "expr-present",
            "expr-coalesce",
            "expr-count",
            "expr-cmp",
        ] {
            let name = OutputName::parse(scalar).unwrap();
            assert!(
                checked_child.is_scalar_output(&name),
                "expected `{scalar}` to be classified as a publishable scalar output"
            );
        }

        for non_scalar in [
            "in-doc",
            "node-paths",
            "node-doc",
            "non-scalar-labels",
            "non-scalar-labels-q",
            "non-scalar-paths",
            "undeclared",
        ] {
            let name = OutputName::parse(non_scalar).unwrap();
            assert!(
                !checked_child.is_scalar_output(&name),
                "expected `{non_scalar}` to be rejected as non-scalar or undeclared"
            );
        }

        let parent_yaml = r#"version: 1
description: Parent re-exporting called workflow outputs across two arms
defaults:
  on_failure: { "*": ask }
inputs:
  request: { type: text, required: true }
outputs:
  fwd-scalar: nodes.first.opt-title
  fwd-labels: nodes.first.non-scalar-labels
  fwd-labels-paren: (nodes.second.non-scalar-labels)
  fwd-paths: nodes.second.non-scalar-paths
  fwd-doc: nodes.second.node-doc
nodes:
  first:
    kind: call
    workflow: child
    inputs:
      request: inputs.request
  second:
    kind: call
    workflow: child
    inputs:
      request: inputs.request
"#;
        let parent_wf = crate::workflow::parse_workflow(parent_yaml).unwrap();
        let mut ctx = CheckContext::default();
        ctx.called_workflows.insert("child".into(), child_wf);
        let checked_parent = check_workflow(parent_wf, &cfg, &ctx)
            .expect("parent calling child workflow must check cleanly");

        assert!(checked_parent.is_scalar_output(&OutputName::parse("fwd-scalar").unwrap()));
        for non_scalar in ["fwd-labels", "fwd-labels-paren", "fwd-paths", "fwd-doc"] {
            let name = OutputName::parse(non_scalar).unwrap();
            assert!(
                !checked_parent.is_scalar_output(&name),
                "called workflow non-scalar output `{non_scalar}` must not fall back to scalar"
            );
        }
    }
}
