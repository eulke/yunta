//! The run manifest.
//!
//! `Manifest` freezes everything needed to interpret a run: the parsed
//! workflow, the merged config, the inputs, the content of every
//! file-referenced prompt (editing the file mid-run must not alter the
//! run), the base branch and commit, and each agent, skill, executor and
//! knowledge layer the run's nodes interpret, by hash. Editing any source on
//! disk after the freeze changes nothing — the manifest is a value, and
//! `manifest_hash` is a pure function of it.
//!
//! What the run decides at birth beside it — its mode, its resolved
//! `yunta_schema`, the nodes it leaves out — is frozen on `run_created`,
//! which records that hash. A run never changes mode: a promotion creates a
//! successor run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hash::{sha256_hex, CommitSha, ContentHash};
use crate::ids::{AgentName, ExecutorName, InputName, SkillName};
use crate::protected::LoadedLink;
use crate::{ConfigLayer, Isolation, NodeId, PackName, ProviderId, Publisher, Workflow};

/// The state roots a run is frozen to at creation — post `YUNTA_HOME`,
/// post config layers. Absolute by construction ([`FrozenPaths::new`] is
/// the only way to author one): everything after the manifest is found
/// reads these back from whatever directory the reader runs in
/// (`resume`, `status`, `gc`, a detached child), so a relative root would
/// resolve against the wrong place. Frozen so a later
/// `paths.runs`/`paths.worktrees` change can never lose a run that
/// already exists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FrozenPaths {
    runs_root: PathBuf,
    worktrees_root: PathBuf,
}

/// A state root that cannot be frozen because it is not absolute. Named
/// so the person who set the offending `paths.*` / `YUNTA_HOME` sees which
/// one to fix — the same shape [`HomeExpansionError`](crate::HomeExpansionError)
/// takes for a config path that cannot be resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the {field} `{path}` is not absolute: a run freezes its state roots at creation and \
     reads them back from any directory, so a relative one would resolve against the wrong \
     place later; give an absolute path"
)]
pub struct RelativeRootError {
    pub field: &'static str,
    pub path: PathBuf,
}

impl FrozenPaths {
    /// Freezes the two state roots, refusing either that is not absolute
    /// with an error naming it. The single constructor, so no authored
    /// manifest can carry a relative root a later reader would resolve
    /// against its own directory.
    pub fn new(runs_root: PathBuf, worktrees_root: PathBuf) -> Result<Self, RelativeRootError> {
        if !runs_root.is_absolute() {
            return Err(RelativeRootError {
                field: "runs root",
                path: runs_root,
            });
        }
        if !worktrees_root.is_absolute() {
            return Err(RelativeRootError {
                field: "worktrees root",
                path: worktrees_root,
            });
        }
        Ok(Self {
            runs_root,
            worktrees_root,
        })
    }

    /// The absolute root every isolated worktree of this run's tree sits
    /// under.
    pub fn worktrees_root(&self) -> &Path {
        &self.worktrees_root
    }
}

/// Which pack (and exactly which version of it) a run's top-level
/// workflow came from — frozen the same moment
/// `workflow` itself is: `update`-ing the pack afterward can't touch a
/// run already born, since resume only ever re-reads this manifest,
/// never the vendored pack on disk again. `commit` is `None` when the
/// pack was vendored without an accompanying `yunta.lock` entry (hand-
/// placed rather than through `pack add`) — `version` alone still
/// identifies it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PackProvenance {
    pub publisher: Publisher,
    pub name: PackName,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<CommitSha>,
}

/// The repository a run was created in: the git directory that its main
/// checkout and every linked worktree share, absolute and canonical. Every
/// run on a machine lives under one state root, so this is what says
/// which of them are one project's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProjectIdentity {
    pub git_common_dir: std::path::PathBuf,
}

/// Frozen with the run: `Named` pins every runner to its candidate on that
/// provider; `Mock` carries the fixture text read at creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum RunAdapter {
    Named(ProviderId),
    Mock { fixture: String },
}

impl RunAdapter {
    /// What runner resolution is pinned to; `None` for mock.
    pub fn pinned(&self) -> Option<&ProviderId> {
        match self {
            Self::Named(id) => Some(id),
            Self::Mock { .. } => None,
        }
    }
}

/// Every input a run's nodes interpret, by content hash in the run's store.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Frozen {
    /// Each agent a node or a runner names, by the hash of its definition.
    pub agents: BTreeMap<AgentName, ContentHash>,
    /// Each skill's files, by their paths within the skill.
    pub skills: BTreeMap<SkillName, BTreeMap<PathBuf, ContentHash>>,
    /// Each executor a node runs, by the hash of its files.
    pub executors: BTreeMap<ExecutorName, ContentHash>,
    /// Every child reached through `use:`, transitively; packs included.
    pub workflows: BTreeMap<String, FrozenWorkflow>,
    /// Keyed `<layer>:<relative path>`.
    pub knowledge: BTreeMap<String, ContentHash>,
}

/// A child workflow as its parent's run was born with it: its text, the
/// prompts it reads, and the pack it came from as the parent's birth read
/// it, so the child is born with the provenance its parent froze.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FrozenWorkflow {
    pub text: String,
    pub prompts: BTreeMap<NodeId, String>,
    /// `None` for a child from the repo, and for a pack whose own manifest
    /// could not be read when the parent was born (its gap says why).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<PackProvenance>,
    /// The pack files whose provenance could not be read when the parent
    /// was born; empty when every file was read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance_gaps: Vec<ProvenanceGap>,
}

/// A pack file whose provenance could not be read when the run was born,
/// with the reason it could not be read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProvenanceGap {
    pub file: String,
    pub detail: String,
}

/// Everything a run needs frozen at creation time. The
/// engine never re-reads workflow, config or prompt files during a run —
/// resume interprets the run with exactly what it was born with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Manifest {
    /// Version of this manifest's own schema — everything persisted
    /// is versioned from the first commit.
    pub schema_version: u32,
    pub workflow: Workflow,
    pub config: ConfigLayer,
    /// Every declared input resolved to its final string value — CLI-
    /// provided or the spec's own `default`, already validated.
    /// Frozen here so a node never resolves a default itself:
    /// that would be per-node non-deterministic state.
    pub inputs: BTreeMap<InputName, String>,
    /// Content of every `prompt: {file: ...}` at freeze time, keyed by
    /// node id. Inline prompts are already frozen inside `workflow`.
    pub prompts: BTreeMap<NodeId, String>,
    /// Branch the run starts from (`git rev-parse --abbrev-ref HEAD` at
    /// creation; `"HEAD"` when detached).
    pub base_branch: String,
    /// Commit the run starts from (`git rev-parse HEAD` at creation).
    pub base_commit: CommitSha,
    /// Resolved `defaults.isolation` — a run's own mode
    /// never changes after creation, even if config does.
    pub isolation: Isolation,
    /// Resolved `defaults.max_parallel_nodes` — how many
    /// independently-ready DAG nodes the scheduler may run at once for
    /// this run, frozen the same way as `isolation`.
    pub max_parallel_nodes: u32,
    pub workflow_hash: ContentHash,
    pub config_hash: ContentHash,
    /// `None` on manifests written before this field existed (tolerant
    /// reader): those fall back to the current config's paths — exactly the
    /// pre-freeze behavior, so old runs stay resumable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<FrozenPaths>,
    /// `None` for a repo-origin workflow, or for a manifest written
    /// before pack support existed (tolerant reader).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<PackProvenance>,
    /// `None` for a manifest written before runs recorded the repository
    /// they were created in (tolerant reader), and for one created where
    /// git could not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectIdentity>,
    /// The adapter the run was born on (`yunta run --adapter`). `Named`
    /// pins each runner to its candidate on that adapter and passes over
    /// the rest; `Mock` carries the fixture the sessions are scripted from,
    /// read when the run was created. Frozen with the run, so whatever
    /// invocation drives it — a detached child, a resume after a pause, a
    /// successor, a child workflow — resolves the same way. `None`: each
    /// runner takes its first available candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<RunAdapter>,
    /// What the run's nodes interpret, frozen when the run was born. `None`
    /// on a manifest written before runs froze their inputs: its nodes read
    /// the checkout, as they always did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<Frozen>,
    /// Pack files whose provenance could not be read when the run was born:
    /// empty when every file was read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance_gaps: Vec<ProvenanceGap>,
    /// The links the base commit holds where an agent CLI loads its
    /// configuration or its instructions, each resolved inside the
    /// checkout: the run protects what they resolve to. Empty on a
    /// manifest written before runs read them, whose set follows no link.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_links: Vec<LoadedLink>,
}

impl crate::persisted::Persisted for Manifest {
    /// 7 since `yunta_version` left it, so a binary that still requires
    /// that key refuses a manifest written without it by its version
    /// instead of by a parse error; 6 since `loaded_links` joined it, 5
    /// since `frozen` did, 4 since `adapter` did, 3 since `project` did, 2
    /// since `paths` and `pack` did. A manifest stamped lower is read as it
    /// is: every field a later version added is optional, and a run born
    /// without one still resumes.
    const SCHEMA_VERSION: u32 = 7;
    const NAME: &'static str = "run manifest";
    /// `yunta_version`, the version of the binary that created the run: no
    /// reader asks for it, and it ties a run's manifest hash to the binary
    /// that froze the run.
    const RETIRED_KEYS: &'static [&'static str] = &["yunta_version"];

    /// A manifest frozen while `inherit` was still a word reads as what
    /// that word meant: this unit does not isolate. The run's own
    /// `isolation` and every `kind: workflow` node's alike, wherever
    /// that key sits in the document, because a frozen manifest is not
    /// rewritten to be readable.
    fn reconcile(value: &mut crate::yaml::Value) {
        let (retired, replacement) = crate::Isolation::RETIRED;
        rename_isolation(value, retired, replacement);
        reconcile_legacy_config(value);
    }
}

/// Rewrites `config.runners.*[].adapter` -> `provider` and
/// `config.adapters` -> `config.providers` (`binary` -> `command`,
/// `adapter_settings` -> `settings`) inside frozen historical manifests.
fn reconcile_legacy_config(value: &mut crate::yaml::Value) {
    let crate::yaml::Value::Mapping(root) = value else {
        return;
    };
    let Some(crate::yaml::Value::Mapping(config)) = root.get_mut("config") else {
        return;
    };
    if let Some(crate::yaml::Value::Mapping(runners)) = config.get_mut("runners") {
        for candidates in runners.values_mut() {
            let crate::yaml::Value::Sequence(items) = candidates else {
                continue;
            };
            for item in items {
                if let crate::yaml::Value::Mapping(fields) = item {
                    if let Some(adapter) = fields.remove("adapter") {
                        if !fields.contains_key("provider") {
                            fields.insert(crate::yaml::Value::from("provider"), adapter);
                        }
                    }
                }
            }
        }
    }
    if let Some(crate::yaml::Value::Mapping(mut adapters)) = config.remove("adapters") {
        for entry in adapters.values_mut() {
            if let crate::yaml::Value::Mapping(fields) = entry {
                if let Some(binary) = fields.remove("binary") {
                    if !fields.contains_key("command") {
                        fields.insert(crate::yaml::Value::from("command"), binary);
                    }
                }
                if let Some(settings) = fields.remove("adapter_settings") {
                    if !fields.contains_key("settings") {
                        fields.insert(crate::yaml::Value::from("settings"), settings);
                    }
                }
            }
        }
        if !config.contains_key("providers") {
            config.insert(
                crate::yaml::Value::from("providers"),
                crate::yaml::Value::Mapping(adapters),
            );
        }
    }
}

/// Rewrites every `isolation: <retired>` in `value`, at any depth.
fn rename_isolation(value: &mut crate::yaml::Value, retired: &str, replacement: &str) {
    match value {
        crate::yaml::Value::Mapping(fields) => {
            if let Some(found) = fields.get_mut("isolation") {
                if found.as_str() == Some(retired) {
                    *found = crate::yaml::Value::from(replacement);
                }
            }
            for nested in fields.values_mut() {
                rename_isolation(nested, retired, replacement);
            }
        }
        crate::yaml::Value::Sequence(items) => {
            for item in items {
                rename_isolation(item, retired, replacement);
            }
        }
        _ => {}
    }
}

impl Manifest {
    /// A run's manifest as its file holds it, with what this binary does not
    /// read kept aside.
    ///
    /// Every crate that opens a run reads its manifest through here: the
    /// generic reader is built in each crate that names it, and a manifest
    /// carries its whole workflow, so one concrete reader keeps one copy of
    /// what reads it in the binary.
    pub fn read_frozen(
        bytes: &[u8],
    ) -> Result<crate::persisted::PersistedDoc<Manifest>, crate::persisted::PersistedError> {
        crate::persisted::PersistedDoc::read(bytes)
    }

    /// What the person asked the run for, as they wrote it: the value of
    /// the input the workflow reads as its request
    /// ([`Workflow::request`](crate::Workflow::request)).
    pub fn request(&self) -> Option<&str> {
        let (name, _) = self.workflow.request()?;
        self.inputs.get(name).map(String::as_str)
    }

    /// Hash of the whole frozen manifest — the value `run_created`
    /// records, and what the storage derives the event hash chain's
    /// genesis from (`H0 = SHA-256(manifest_hash)`): one chain per run,
    /// anchored in the run's own frozen inputs rather than a constant.
    pub fn manifest_hash(&self) -> ContentHash {
        content_hash(self)
    }
}

/// SHA-256 over a canonical JSON rendering of any serializable value:
/// object keys sorted, no insignificant whitespace. Canonicalization is
/// done here explicitly instead of trusting the serializer's map order,
/// so the hash can never silently depend on a feature flag or on
/// `HashMap` iteration order.
pub fn content_hash<T: Serialize>(value: &T) -> ContentHash {
    // Serializing our own plain-data types into a JSON value cannot fail
    // (no non-string map keys, no non-serializable leaves); a change that
    // breaks this breaks every manifest test immediately.
    let value = serde_json::to_value(value).unwrap_or(serde_json::Value::Null);
    let mut canonical = String::new();
    write_canonical(&value, &mut canonical);

    sha256_hex(canonical.as_bytes())
}

fn write_canonical(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::String((*key).clone()).to_string());
                out.push(':');
                write_canonical(&map[*key], out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        leaf => out.push_str(&leaf.to_string()),
    }
}
