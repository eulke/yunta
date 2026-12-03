//! Shared domain types for the Yunta workspace.
//!
//! Every other crate may depend on `yunta-core`, and it depends on `yunta-surco`
//! alone, whose grammar its refusals are written in. Its map:
//!
//! - Documents a person or an agent writes, and how they are read: `workflow`,
//!   `config`, `inputs`, `pack`, `tasks`, `spec`, `questions`, `findings`,
//!   `agent`, `template`, `policy`, `schema` and `schema_range`, entering
//!   through `yaml` and judged by `shape` and `diagnostic`.
//! - The log and what a run is frozen with: `events`, `manifest`, `hash`,
//!   `persisted`, and `receipt`, built from the log alone; `run_dir`, where a
//!   reader finds what a run holds under its directory.
//! - What a session may call and write: `port`, `capabilities`, `run_tool`,
//!   `confinement`, `protected`, `glob`, `fence`, `format` and
//!   `expansion`.
//! - What Yunta found by reading, for a page to say: `pack_audit`, what a
//!   pack's own workflows would do, and `detected`, what a repository and the
//!   machine it is on answer for.
//! - What a person is shown and may answer: `shown`, `reserved`, `step` and
//!   `caution`; `ahead`, what the nodes a decision's options lead to do, as a
//!   run froze them; `best_effort` names a step a run carries on past.
//! - What Yunta refuses, as data a surface says: `check`, what `yunta check`
//!   finds in a workflow, and `refusal`, a decision, a reply or a close a run
//!   will not take, and a pack, a file or a case a project will not.
//! - Boundaries a decision is handed rather than reaching for: `clock`,
//!   `id_source`, `process`, `disk`, `durable` and `secret`; `binary_version`,
//!   the version of the binary at work; and `pace`, how long a poll over
//!   state another process owns waits between looks.
//! - Values every crate shares: `ids`, `nonempty`, `graph`, `units`, `shell`,
//!   `commit_message` and `error`; and `pack_store`, where packs are
//!   installed and the order a project reads them in.

// A panic is a bug, never a fallible path: production returns a typed
// error instead of unwrapping, expecting, indexing, or panicking.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::indexing_slicing
)]
// Tests are the one place a failed assertion is meant to abort. The panic
// family is lifted there by `clippy.toml`; `indexing_slicing` has no such
// switch, so it is lifted in test builds here. Integration tests are
// separate crates neither reaches.
#![cfg_attr(test, allow(clippy::indexing_slicing))]

pub mod agent;
pub mod ahead;
pub mod best_effort;
mod binary_version;
mod capabilities;
pub mod caution;
pub mod check;
mod clock;
pub mod commit_message;
mod config;
pub mod confinement;
mod detected;
pub mod diagnostic;
pub mod disk;
pub mod durable;
mod error;
pub mod events;
pub mod expansion;
pub mod fence;
mod findings;
pub mod format;
mod glob;
pub mod graph;
mod hash;
mod id_source;
mod ids;
pub mod inputs;
mod manifest;
mod nonempty;
pub mod pace;
mod pack;
mod pack_audit;
mod pack_store;
pub mod persisted;
pub mod policy;
pub mod port;
pub mod process;
pub mod protected;
mod questions;
pub mod receipt;
pub mod refusal;
pub mod reserved;
pub mod run_dir;
mod run_tool;
pub mod schema;
mod schema_range;
mod secret;
pub mod shape;
pub mod shell;
pub mod shown;
mod spec;
pub mod step;
mod tasks;
pub mod template;
pub mod units;
pub mod workflow;
pub mod yaml;

pub use binary_version::BinaryVersion;
pub use capabilities::{Capabilities, Capability, FenceLevel, TieredCapabilities, ToolNaming};
pub use clock::{Clock, SystemClock, SETTLE_AFTER_SUSPENSION};
pub use config::{
    network_asked, permission_layer_conflicts, user_knowledge_dir, user_state_root, BaselineConfig,
    CommandPermissions, ConfigKey, ConfigLayer, CoverageConfig, DefaultOnFailure, DefaultsConfig,
    DiskShare, Env, ExecutorKind, ExecutorRegistration, ForgeConfig, GitHubForgeConfig,
    HomeExpansionError, Isolation, LimitsConfig, McpServerConfig, NetworkPermissions,
    PackExecutorPolicy, PackPermissions, PacksConfig, PathsConfig, PermissionsConfig, PoolConfig,
    PricingEntry, ProcessSecrets, ProjectConfig, ProviderConfig, ProviderProtocol,
    PublisherPermissions, Redactor, RunnerCandidate, SecretSource, ShortSecret, SkillsConfig,
    StorageConfig, TerminalConfig, MIN_SECRET_CHARS, REDACTED,
};
pub use confinement::{temp_dirs, Commands, Confinement, ConfinementInput, EditSandbox, Worktree};
pub use detected::{Detected, Ecosystem, MachineAdapters, ProbedAdapter};
pub use diagnostic::{
    ArtifactFailure, Diagnostic, DocumentKind, DocumentRef, Fault, FileProblem, Named, Problem,
    Report, Rule, RuleCode, RuleWords, RunFault, Subject, UnknownDocument,
};
pub use error::{describe, with_causes, AdapterError, Result, Unbuildable};
pub use events::Unredactable;
pub use findings::fault::FindingFault;
pub use findings::{
    FindingEntry, FindingsFile, FoundEntry, HeldEntry, HeldFindings, InvalidLocation, LineRange,
    Location, ProposedCriterionEntry, RelativePath, Withdrawal,
};
pub use format::FormatNote;
pub use glob::{
    listed_globs, might_overlap, reaches_any, scope_globset, InvalidScopeGlob, ScopeGlob,
};
pub use hash::{git_blob_id, sha256_hex, CommitSha, ContentHash, Sha256Hasher, TreeId};
pub use id_source::{IdSource, SystemIdSource};
pub use ids::{
    is_path_segment, AgentName, CommandName, ExecutorName, FindingId, GitHubRepo, InputName,
    InvalidId, McpServerName, ModeName, ModelName, NodeId, OptionId, PackName, PackRef, Pid,
    ProviderId, Publisher, QuestionId, Responder, RunId, RunnerName, Seq, SessionId, SharedDirVar,
    SkillName, TaskId, WorkflowName,
};
pub use inputs::{InputSpec, InputSpecError, InputsProblem};
pub use manifest::{
    content_hash, Frozen, FrozenPaths, FrozenWorkflow, Manifest, PackProvenance, ProjectIdentity,
    ProvenanceGap, RelativeRootError, RunAdapter,
};
pub use nonempty::{Empty, NonEmpty};
pub use pack::{
    stays_inside, PackContents, PackDeclares, PackLock, PackLockEntry, PackManifest,
    PackManifestError, PackOrigin, PackRequires, RequiredRunner,
};
pub use pack_audit::{NodeAudit, PackAudit, PromptText, UnreadFile, WorkflowAudit, WorkflowUnread};
pub use pack_store::{PackScope, PackStore, PackStores};
pub use policy::{ScopeCeiling, ScopeExpansionMode};
pub use questions::{Answer, AnswerType, AnswersFile, Question, QuestionFault, QuestionsFile};
pub use run_tool::RunTool;
pub use schema_range::{SchemaRange, SchemaRangeError};
pub use secret::Secret;
pub use spec::{in_repo, Spec, SpecFault, SpecFile, SpecTest, TestFile};
pub use tasks::{
    names_file, passes_by_a_name, Change, Criterion, Decision, Shape, Suite, Task, TaskFault,
    TasksFile,
};
pub use workflow::{
    followers, left_out, node_commands, opens_a_pull_request, reroute_sources, ArtifactContextRef,
    ArtifactKind, ArtifactName, ArtifactRefId, ArtifactSpec, Artifacts, Ask, Because, CheckBuiltin,
    CleanupTarget, CliConfig, ContextFile, ContextSpec, Coordination, DistillArtifact, Effort,
    ExternalGate, ForgeKind, HookFailurePolicy, HookStep, Hooks, JoinPolicy, KnowledgeLayer,
    KnowledgeParams, LeftOut, LoopUntil, McpQueryParams, ModeInclude, ModeSpec, MountArtifact,
    MountSpec, Node, NodeDefaults, NodeIter, NodeKind, NodeOutputParams, NodePermissions,
    NodeScope, OnFailure, OnFinishStep, OnInterrupt, PromptSource, ReservedIdentity, Resolved,
    RunCommand, RunEventsFilter, RunEventsParams, ScopeExpansion, TasksParams, Workflow,
    WorkflowFault, WorkflowShape,
};

/// The schema major this binary speaks — what a
/// workflow's `yunta_schema:` range is checked against.
pub const YUNTA_SCHEMA: u32 = 1;
