//! The workflow schema: what `.yunta/workflows/<name>.yaml` declares,
//! parsed once at the frontier. The workflow keys are the fields of
//! [`Workflow`] and its parts, and the node kinds are [`NodeKind`]'s
//! variants.
//!
//! A person writes these files, so every type here refuses a key it
//! does not know and names the keys it does. The values the schema
//! discriminates by a field name instead of a tag — a `context:` entry,
//! an `on_finish:` step, an artifact, a prompt, a mode's `include` —
//! read that name explicitly and say which names exist when it is
//! missing or wrong, instead of reporting that nothing matched.
//!
//! A key nests under another only when the two mean something only
//! together and share their rules — `hooks: { before, after }` — never
//! because they share a subject: `scope`, `artifacts` and `on_failure`
//! each stand at a node's own level, where a reader looks for what holds
//! the work.
//!
//! Adding a key: its field, with a `///`, on the type that owns it — for a
//! node-level key on [`Node`], on the struct its deserializer reads and in
//! the list of node keys (`node.rs`), and for a kind's own key in
//! [`NodeKind::keys`], each list held by a test to what the types
//! serialize; a value in a workflow the user reference shows, which shows
//! `crates/core/tests/fixtures/build-feature.yaml` and `release-cycle.yaml`
//! byte for byte, while the CLI's `doc_claims` test fails as long as a key
//! of the schema appears in none of its blocks; then `cargo xtask schema`.

mod artifacts;
mod audit;
mod command;
mod context;
mod expand;
mod fault;
mod hooks;
mod keys;
mod node;
mod node_kind;
mod node_policy;
mod optional;
mod parse;
mod place;
mod ranks;
mod references;
mod scope;
mod skeleton;

use std::collections::{BTreeMap, HashSet};

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ids::{InputName, ModeName, NodeId, WorkflowName};
use crate::inputs::InputSpec;
use crate::yaml::Value;
use parse::{describe, keyed_entry, nested};

pub mod read;
pub mod reads;

pub use artifacts::{
    ArtifactKind, ArtifactName, ArtifactRefId, ArtifactSpec, Artifacts, ReservedIdentity,
};
pub use command::{node_commands, Resolved, RunCommand};
pub use context::{
    ArtifactContextRef, ContextFile, ContextSpec, KnowledgeLayer, KnowledgeParams, McpQueryParams,
    NodeOutputParams, RunEventsFilter, RunEventsParams, ScopeExpansion, TasksParams,
};
pub use fault::WorkflowFault;
pub use hooks::{HookFailurePolicy, HookStep, Hooks, OnFailure};
pub use keys::{NODE_KEYS, WORKFLOW_KEYS};
pub use node::{Node, NodeDefaults};
pub use node_kind::{
    CheckBuiltin, Coordination, ExternalGate, ForgeKind, JoinPolicy, MountArtifact, MountSpec,
    NodeKind, PromptSource,
};
pub use node_policy::{Ask, CliConfig, Effort, LoopUntil, NodePermissions, OnInterrupt};
pub use optional::{followers, left_out, opens_a_pull_request, reroute_sources, Because, LeftOut};
pub(crate) use place::declared_node;
pub use place::Place;
pub use scope::NodeScope;
pub use skeleton::WorkflowShape;

/// A workflow definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub name: WorkflowName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `modes:` — an ordered map, free in name and count: each workflow
    /// names its own, and no name is reserved as a schema word.
    /// **Declaration order is the promotion ladder** — promotion only
    /// ever targets a mode
    /// later in this map's own iteration order, never an earlier one.
    /// Absent entirely means the workflow has no modes at all: every
    /// node always runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<IndexMap<ModeName, ModeSpec>>,
    /// `inputs:` — name is the map key, so the schema's
    /// own format guarantees uniqueness rather than a validation pass
    /// over a `[{name, ...}]` list. A `BTreeMap` rather than the
    /// declaration order: nothing about inputs gives that order any
    /// meaning (unlike `modes:`, whose declaration order *is* the
    /// promotion ladder) — sorted iteration only makes catalog
    /// output (`list_workflows`, `--help`) and `check` diagnostics
    /// reproducible.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<InputName, InputSpec>,
    /// Workflow-level fallbacks a node inherits when it declares none of
    /// its own — visible in the same file the team reads,
    /// never injected from a config layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_defaults: Option<NodeDefaults>,
    pub nodes: Vec<Node>,
    /// `yunta_schema: ">=1 <2"` — a version range the
    /// binary's own schema major (`YUNTA_SCHEMA`) is checked against at
    /// `yunta check`, and frozen resolved into `run_created`. Absent
    /// means whatever this binary speaks — inferred, never an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yunta_schema: Option<crate::SchemaRange>,
    /// `on_finish:`: close-of-run steps. The engine
    /// imposes the phase order (distill before any cleanup) —
    /// declaration order in the YAML carries no meaning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_finish: Vec<OnFinishStep>,
}

impl Workflow {
    /// A workflow's text parsed as it is written, no reference judged: what a
    /// skeleton is held to before it is written. Every crate that parses one
    /// does it through here, as `read` does: the generic reader is built in
    /// each crate that names it, and a workflow carries every kind of node,
    /// so one concrete reader keeps one copy of what reads it in the binary.
    pub fn parse(text: &str) -> Result<Workflow, crate::yaml::YamlError> {
        crate::yaml::parse(text)
    }

    /// Every node in declaration (pre-)order, `parallel` children
    /// included — THE one owner of node traversal: replay,
    /// progress, stats and check all derive per-node views from a flat
    /// `NodeId` map, so they all need exactly this walk and must never
    /// disagree about it. Sites that care about *structure* (a group
    /// and its children as a unit) still recurse on their own.
    pub fn iter_nodes(&self) -> NodeIter<'_> {
        NodeIter {
            stack: self.nodes.iter().rev().collect(),
        }
    }

    /// Every node in the same order as [`iter_nodes`](Self::iter_nodes),
    /// each paired with its enclosing `parallel` group node — `Some(group)`
    /// for a group's child, `None` for a top-level node. The one walk for a
    /// check that must attribute a child's finding to its group, or reason
    /// about a node together with the siblings it shares a worktree with.
    pub fn iter_nodes_with_group(&self) -> NodeGroupIter<'_> {
        NodeGroupIter {
            stack: self.nodes.iter().rev().map(|node| (node, None)).collect(),
        }
    }

    /// [`iter_nodes`](Self::iter_nodes) over the top-level nodes `tops`
    /// names, each with every node nested in it; every node when `tops` is
    /// `None`. A mode names top-level nodes, so this is the walk of what a
    /// run in a mode reaches.
    pub fn iter_nodes_under(&self, tops: Option<&HashSet<NodeId>>) -> NodeIter<'_> {
        NodeIter {
            stack: self
                .nodes
                .iter()
                .rev()
                .filter(|node| tops.is_none_or(|ids| ids.contains(&node.id)))
                .collect(),
        }
    }

    /// The nodes that wait on `id`: every top-level node whose `depends_on`
    /// names it, in the order the file declares them. A parallel group's
    /// children start when their group does, so a child's `depends_on` makes
    /// it wait on nothing.
    pub fn dependents<'a>(&'a self, id: &'a NodeId) -> impl Iterator<Item = &'a NodeId> + 'a {
        self.nodes
            .iter()
            .filter(move |node| node.depends_on.contains(id))
            .map(|node| &node.id)
    }

    /// The mode a run starts at when nothing names one: the first declared,
    /// because promotion only ever moves forward. A workflow without
    /// `modes:` runs every node, under the default name.
    pub fn first_mode(&self) -> ModeName {
        self.modes
            .as_ref()
            .and_then(|modes| modes.keys().next().cloned())
            .unwrap_or_default()
    }

    /// The input that is what the person asks a run for, in their words: the one that says
    /// `request: true`; where none says it, the only string input the workflow requires (it has
    /// no `default`) that does not say `request: false`. None where no input is, or where two
    /// or more could be and none says so. A workflow that needs one thing typed in words is
    /// asked for it once, in the request's box, whatever its author marked; where it requires
    /// two such strings, which one is the request is the author's to say. Not
    /// [`InputSpec::says_request`], what one input says of itself: every reader of which input
    /// is the request reads it here.
    pub fn request(&self) -> Option<(&InputName, &InputSpec)> {
        let said = self.inputs.iter().find(|(_, spec)| spec.says_request());
        said.or_else(|| {
            let mut open = self
                .inputs
                .iter()
                .filter(|(_, spec)| spec.is_required() && spec.leaves_request_open());
            let only = open.next()?;
            open.next().is_none().then_some(only)
        })
    }

    /// Which rounds of `node`'s questions stop a run in `mode`: what the
    /// node says, else what its mode says, else every round.
    pub fn ask(&self, node: &Node, mode: &ModeName) -> Ask {
        node.ask
            .or_else(|| self.modes.as_ref()?.get(mode)?.ask)
            .unwrap_or_default()
    }
}

/// See [`Workflow::iter_nodes`].
pub struct NodeIter<'a> {
    stack: Vec<&'a Node>,
}

impl<'a> Iterator for NodeIter<'a> {
    type Item = &'a Node;

    fn next(&mut self) -> Option<&'a Node> {
        let node = self.stack.pop()?;
        if let NodeKind::Parallel { nodes, .. } = &node.kind {
            self.stack.extend(nodes.iter().rev());
        }
        Some(node)
    }
}

/// See [`Workflow::iter_nodes_with_group`].
pub struct NodeGroupIter<'a> {
    stack: Vec<(&'a Node, Option<&'a Node>)>,
}

impl<'a> Iterator for NodeGroupIter<'a> {
    type Item = (&'a Node, Option<&'a Node>);

    fn next(&mut self) -> Option<Self::Item> {
        let (node, group) = self.stack.pop()?;
        if let NodeKind::Parallel { nodes, .. } = &node.kind {
            self.stack
                .extend(nodes.iter().rev().map(|child| (child, Some(node))));
        }
        Some((node, group))
    }
}

/// One `on_finish:` entry — discriminated by its own field name, the
/// same convention `context:` uses.
#[derive(Debug, Clone, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum OnFinishStep {
    Cleanup {
        cleanup: CleanupTarget,
    },
    /// Run artifacts the workflow declares durable: distilled
    /// deterministically into `.yunta/knowledge/` at close.
    Distill {
        distill: Vec<DistillArtifact>,
    },
}

/// One `distill:` entry — `{ node: <id>, kind: <kind> }` or
/// `{ node: <id>, name: <file> }`.
///
/// The node is part of the reference because a kind identifies an
/// artifact within one producer: two reviewing nodes each hold a
/// findings artifact, and a distillation says which one it means.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct DistillArtifact {
    pub node: NodeId,
    #[serde(flatten)]
    pub id: ArtifactRefId,
}

impl<'de> Deserialize<'de> for DistillArtifact {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        let mut mapping = crate::yaml::Mapping::deserialize(deserializer)?;
        let node = parse::take::<D, _>(&mut mapping, "node")?.ok_or_else(|| {
            D::Error::custom("an `on_finish.distill` entry names the `node:` that produces it")
        })?;
        let id = ArtifactRefId::from_rest::<D>(mapping, "an `on_finish.distill` entry", &["node"])?;
        Ok(DistillArtifact { node, id })
    }
}

/// How a distillation names its artifact to a reader: the node, then
/// what that node produces.
impl std::fmt::Display for DistillArtifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}` of node `{}`", self.id, self.node)
    }
}

impl OnFinishStep {
    pub(super) const KEYS: &'static [&'static str] = &["cleanup", "distill"];
}

impl<'de> Deserialize<'de> for OnFinishStep {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (key, value) = keyed_entry(deserializer, "an `on_finish` step", Self::KEYS, &[])?;
        match key.as_str() {
            "cleanup" => Ok(OnFinishStep::Cleanup {
                cleanup: nested::<D, _>(&key, value)?,
            }),
            _ => Ok(OnFinishStep::Distill {
                distill: nested::<D, _>(&key, value)?,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupTarget {
    Worktree,
}

/// One `modes:` entry's own scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModeSpec {
    pub include: ModeInclude,
    /// `ask:` — which rounds of questions stop a run in this mode, for a
    /// node that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
}

/// `include: all` or `include: [id, id, ...]` — the bare string literal
/// and a node-id sequence are the only two shapes the schema
/// allows, so this discriminates on the YAML value's shape rather than
/// adding a `kind:` key neither form has.
///
/// Both directions are hand-written, deliberately paired: `derive`'s
/// default untagged-enum behavior would serialize the unit variant
/// `All` as `null`, not the string `"all"` the custom `Deserialize`
/// below expects back — a manifest round-trip (write, then a later
/// `status`/`resume` reading it back) would otherwise silently break on
/// its own output.
#[derive(Debug, Clone, PartialEq)]
pub enum ModeInclude {
    All,
    Nodes(Vec<NodeId>),
}

impl Serialize for ModeInclude {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ModeInclude::All => serializer.serialize_str("all"),
            ModeInclude::Nodes(nodes) => nodes.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ModeInclude {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match Value::deserialize(deserializer)? {
            Value::String(word) if word == "all" => Ok(ModeInclude::All),
            sequence @ Value::Sequence(_) => {
                Ok(ModeInclude::Nodes(nested::<D, _>("include", sequence)?))
            }
            other => Err(D::Error::custom(format!(
                "`include` is `all` or a list of node ids, not {}",
                describe(&other)
            ))),
        }
    }
}

impl schemars::JsonSchema for ModeInclude {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ModeInclude".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "`all`, or the ids of the nodes the mode includes",
            "oneOf": [
                { "const": "all" },
                { "type": "array", "items": generator.subschema_for::<NodeId>() }
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml;

    #[test]
    fn iter_nodes_with_group_pairs_each_parallel_child_with_its_group() {
        let workflow: Workflow = yaml::parse(
            r#"
name: groups
nodes:
  - { id: solo, kind: bash, run: x }
  - id: fan
    kind: parallel
    nodes:
      - { id: left, kind: bash, run: x }
      - { id: right, kind: bash, run: x }
"#,
        )
        .unwrap();
        let pairs: Vec<(&str, Option<&str>)> = workflow
            .iter_nodes_with_group()
            .map(|(node, group)| (node.id.as_str(), group.map(|g| g.id.as_str())))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("solo", None),
                ("fan", None),
                ("left", Some("fan")),
                ("right", Some("fan")),
            ],
        );
    }

    /// A node's dependents are the top-level nodes that wait on it: a parallel
    /// group's child starts with its group, whatever its `depends_on` names.
    #[test]
    fn a_group_child_is_never_among_a_nodes_dependents() {
        let workflow: Workflow = yaml::parse(
            r#"
name: dependents
nodes:
  - { id: approve, kind: bash, run: x }
  - { id: after, kind: bash, run: x, depends_on: [approve] }
  - id: fan
    kind: parallel
    nodes:
      - { id: left, kind: bash, run: x, depends_on: [approve] }
      - { id: right, kind: bash, run: x }
"#,
        )
        .unwrap();
        let approve = NodeId::from_static("approve");
        let dependents: Vec<&str> = workflow.dependents(&approve).map(NodeId::as_str).collect();
        assert_eq!(dependents, ["after"]);
    }
}
