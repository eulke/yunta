//! Where in the workflow file each refusal is about.
//!
//! A refusal says what is wrong in the workflow's own words; a surface
//! that quotes the file needs the place as well. The place is the node a
//! refusal names and, inside it, the key that says what it refuses — or
//! nothing, for a refusal about what the file does not hold: a config
//! key, a pack, another workflow.

use super::{CheckError, Composition, Unanswerable};
use crate::workflow::declared_node;
use crate::yaml::Pointer;
use crate::{ConfigKey, NodeId};

impl CheckError {
    /// Where in the workflow file this is about, from its root, or
    /// `None` when what it refuses is written somewhere else.
    pub fn pointer(&self) -> Option<Pointer> {
        self.node_pointer().or_else(|| self.document_pointer())
    }

    /// The place of a refusal about one node: the node, or the key of it
    /// that the refusal is about. `None` for a refusal that names no node.
    fn node_pointer(&self) -> Option<Pointer> {
        Some(match self {
            CheckError::DependsOnCycle { cycle } => declared_node(cycle.first()?).key("depends_on"),
            CheckError::CapabilityUnsupported {
                node: id, field, ..
            } => declared_node(id).key(field.as_str()),
            CheckError::UnknownRunner { node: id, .. }
            | CheckError::UnknownProvider { node: id, .. }
            | CheckError::RunnerHasNoCandidates { node: id, .. } => declared_node(id).key("runner"),
            CheckError::Unset { node: id, key, .. } => unset(id, key),
            CheckError::ContextFileUnreachable { node: id, .. }
            | CheckError::ContextOnUnsupportedNode { node: id } => declared_node(id).key("context"),
            CheckError::BothRunnerAndRunners { node: id } => declared_node(id).key("runners"),
            CheckError::FanOutTarget { node: id, .. }
            | CheckError::UndeclaredInput { node: id, .. }
            | CheckError::GateInsideParallel { node: id, .. }
            | CheckError::ParallelInsideParallel { node: id, .. }
            | CheckError::QuestionsInsideParallel { node: id, .. }
            | CheckError::GateRouteNeverTaken { node: id, .. }
            | CheckError::InheritChildWithoutScope { node: id, .. }
            | CheckError::ScopeExpansionModeOverCeiling { node: id, .. } => declared_node(id),
            CheckError::OverlappingFanOutScope { a, .. } => declared_node(a).key("scope"),
            CheckError::CommandDenied { node: id, .. } => declared_node(id).key("run"),
            CheckError::ChildDeclaresWhatNothingReads {
                node: id, field, ..
            } => declared_node(id).key(*field),
            CheckError::WorkflowNodeRunnerBinding { node: id, field } => {
                declared_node(id).key(*field)
            }
            CheckError::Composition(composition) => composition.pointer()?,
            _ => return self.setting_pointer(),
        })
    }

    /// The place of a refusal about one of a node's settings: what it hands
    /// an external gate, what it shows, mounts, asks or reaches on the
    /// network, how it resumes, how its scope grows, what a pack lets it do.
    /// `None` for a refusal about none of them.
    fn setting_pointer(&self) -> Option<Pointer> {
        Some(match self {
            CheckError::ExternalGateWithoutForge { node: id } => declared_node(id).key("external"),
            CheckError::ExternalGatesShareBranch { second: id, .. }
            | CheckError::GateFilesCollide { node: id, .. } => declared_node(id).key("external"),
            CheckError::ShowsOnExternalGate { node: id } => declared_node(id).key("shows"),
            CheckError::MountOnSelf { node: id }
            | CheckError::MountOnFanOut { node: id, .. }
            | CheckError::MountInsideParallel { node: id, .. } => declared_node(id).key("mounts"),
            CheckError::ResumeSessionOnSessionlessNode { node: id } => {
                declared_node(id).key("on_interrupt")
            }
            CheckError::AskOnANodeThatAsksNothing { node: id } => declared_node(id).key("ask"),
            CheckError::NetworkOpenUnderReadOnly { node: id }
            | CheckError::ClosedNetworkUnconfined { node: id }
            | CheckError::PackNetworkCeilingExceeded { node: id, .. } => {
                declared_node(id).key("network")
            }
            CheckError::ScopeExpansionWithinRetired { node: id } => {
                declared_node(id).key("scope_expansion").key("within")
            }
            CheckError::PackPermissionsCeilingExceeded { node: id, .. } => {
                declared_node(id).key("permissions")
            }
            _ => return None,
        })
    }

    /// The place of a refusal about what a node produces or reads, a key of
    /// the document, or an input. `None` for a refusal that names none of
    /// these.
    fn document_pointer(&self) -> Option<Pointer> {
        let inputs = |name: &crate::InputName| Pointer::root().key("inputs").key(name.as_str());
        let produces = |id: &NodeId| declared_node(id).key("artifacts").key("produces");
        Some(match self {
            CheckError::DistillUnknownArtifact { .. } => Pointer::root().key("on_finish"),
            CheckError::DuplicateArtifactKind { node: id, .. }
            | CheckError::ArtifactNameRefused { node: id, .. }
            | CheckError::QuestionsAlongsideOtherArtifacts { node: id, .. }
            | CheckError::AnswersDeclaredAsProduced { node: id }
            | CheckError::QuestionsOnKind { node: id, .. } => produces(id),
            CheckError::InputDocumentAlsoProduced { input, .. } => inputs(input),
            CheckError::ReservedArtifactName { place, .. }
            | CheckError::AnswersFromNodeThatNeverAsks { place, .. } => place.pointer(),
            CheckError::YuntaSchemaOutside { .. } => Pointer::root().key("yunta_schema"),
            CheckError::InputEmptyEnumValues { name } => inputs(name).key("values"),
            CheckError::InputMinExceedsMax { name, .. } => inputs(name).key("min"),
            CheckError::InputInvalidPattern { name, .. } => inputs(name).key("pattern"),
            CheckError::MoreThanOneRequest { .. } => Pointer::root().key("inputs"),
            CheckError::Unanswerable(unanswerable) => unanswerable.pointer(),
            _ => return None,
        })
    }
}

/// Where a config key left unset is named in its node: the node's own key
/// that sets it, or the node itself for a key the project configures.
fn unset(id: &NodeId, key: &ConfigKey) -> Pointer {
    match key {
        ConfigKey::Command { .. } => declared_node(id).key("run").key("command"),
        ConfigKey::Executor { .. } => declared_node(id).key("executor"),
        ConfigKey::Runner => declared_node(id).key("runner"),
        ConfigKey::BaselineSuite
        | ConfigKey::Coverage
        | ConfigKey::Forge
        | ConfigKey::RunBranch => declared_node(id),
    }
}

impl Composition {
    /// The `use:` a composition refusal names in the node that composes;
    /// the refusals about a cycle, a depth or a file that does not parse
    /// name none.
    fn pointer(&self) -> Option<Pointer> {
        match self {
            Composition::Missing { node: id, .. }
            | Composition::Ambiguous { node: id, .. }
            | Composition::CrossPack { node: id, .. }
            | Composition::Fails { node: id, .. } => Some(declared_node(id).key("use")),
            Composition::Unparseable { .. }
            | Composition::Cycle { .. }
            | Composition::TooDeep { .. } => None,
        }
    }
}

impl Unanswerable {
    /// Where in the workflow file the read nothing answers is written.
    pub fn pointer(&self) -> Pointer {
        match self {
            Unanswerable::LoopWithoutTasks { node: id, .. } => declared_node(id),
            Unanswerable::ArtifactNotDeclared { place, .. }
            | Unanswerable::ArtifactFromNowhere { place, .. }
            | Unanswerable::SourceLeftOut { place, .. } => place.pointer(),
            Unanswerable::NodeOutputOfNonBash { node: id, .. } => declared_node(id).key("context"),
        }
    }
}
