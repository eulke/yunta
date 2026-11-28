//! `pack.yaml`: the manifest of a distributable,
//! versioned bundle of workflows/skills/knowledge/docs (and, optionally,
//! executors). A pack never extends the engine — it only ships material
//! the engine already knows how to run, the same relationship a Helm
//! chart or a Terraform module has to its runtime.
//!
//! Normative split this type exists to enforce: a pack **requires**
//! runners by name and **declares** a permissions ceiling it promises
//! never to exceed — never a binding, a concrete model or a secret. The
//! installing team resolves those names against its own `runners:`;
//! `declares` is validated as a hard ceiling by `check`, not just
//! documented here. This module only parses the manifest — resolving
//! `requires` against local config and enforcing `declares` are the
//! engine's own, separate jobs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::hash::{CommitSha, ContentHash};
use crate::ids::{McpServerName, PackName, PackRef, Publisher, RunnerName};
use crate::schema_range::SchemaRange;
use crate::workflow::NodePermissions;

/// The pack's own identity: `publisher/name`, invoked as
/// `yunta run acme/review` and composed as `use: acme/qa-review`. Kept
/// as two plain fields rather than one combined id — `publisher` and
/// `name` are independently meaningful (namespacing,
/// `permissions.packs.publishers` matches on `publisher` alone) and
/// forcing every caller to split a combined string back apart would
/// just move the parsing problem around instead of solving it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackManifest {
    pub name: PackName,
    pub publisher: Publisher,
    /// Semver — no comparison logic lives here; a pack's own
    /// version is never auto-resolved (`update` always names an exact
    /// target ref), so nothing in v1 needs to *compare* versions,
    /// only record and display them. Kept a plain string rather than a
    /// `semver` dependency for the same reason [`SchemaRange`] is a
    /// hand-rolled comparator range instead of one — add the dependency
    /// the day something actually needs to compare two full versions,
    /// not ahead of that need.
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// `">=1 <2"` — the same range a workflow's own `yunta_schema:`
    /// states, read by the same parser and checked against the same
    /// binary schema major (`yunta_core::YUNTA_SCHEMA`). `pack add`
    /// refuses a pack whose range this binary does not satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yunta_schema: Option<SchemaRange>,
    #[serde(default)]
    pub requires: PackRequires,
    pub declares: PackDeclares,
    #[serde(default)]
    pub contents: PackContents,
}

/// What the installer's own config must provide — never satisfied
/// by the pack itself. `yunta check` and `yunta run` refuse a workflow of
/// the pack while the project or the machine lacks any of it, and
/// `yunta doctor` reports the gap; `pack add` installs the pack regardless,
/// so it can be configured for later. This type only parses what is asked
/// for.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackRequires {
    #[serde(default)]
    pub runners: Vec<RequiredRunner>,
    /// Names the installer must define under its own `mcp_servers:`.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerName>,
    /// Programs the pack's `bash` nodes and hooks start themselves and
    /// assume are on `PATH`. A capability the project provides — its
    /// lint, its tests — is a command the workflow names instead, and
    /// never listed here.
    #[serde(default)]
    pub programs: Vec<String>,
}

/// One entry in `requires.runners`: a runner name the installer's own
/// `runners:` must define with a candidate. A pack names the runners its
/// workflows ask for, never an adapter, a model or a secret: the word is
/// `runner` in a manifest as in a workflow and on the log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequiredRunner {
    pub name: RunnerName,
    /// Parsed only so `check` refuses the key by name; no profile enforces it.
    #[serde(default, rename = "permissions", skip_serializing)]
    #[schemars(skip)]
    pub retired_permissions: Option<serde_json::Value>,
}

/// The pack's own permissions **ceiling**: `check` rejects any `prompt` or `loop`
/// node of the pack whose effective permissions exceed this, as an error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackDeclares {
    pub permissions: NodePermissions,
    /// Whether the pack's nodes may reach the network. `false`, the
    /// default, is a ceiling the pack promises: `check` refuses a node of
    /// the pack that asks for the network with `network: true`, and
    /// `pack audit` prints the value.
    #[serde(default)]
    pub network: bool,
    /// Executable code shipped with the pack — empty means the pack is
    /// 100% declarative (YAML/prompts/skills only), auditable by
    /// reading. A non-empty list requires explicit confirmation on
    /// `add` and gets flagged separately by `pack audit`.
    #[serde(default)]
    pub executors: Vec<String>,
}

/// What the pack physically ships — paths relative to the pack's
/// own root, resolved by whoever vendors it, not by this type.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackContents {
    #[serde(default)]
    pub workflows: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    /// Agent definitions the pack ships, each a Markdown file a node or a
    /// runner names as `publisher/agent`.
    #[serde(default)]
    pub agents: Vec<String>,
    /// A pack can be knowledge-only (an org
    /// knowledge-pack layer) — an empty `workflows`/`skills` with a
    /// non-empty `knowledge` is a legitimate pack, not a degenerate one.
    #[serde(default)]
    pub knowledge: Vec<String>,
    #[serde(default)]
    pub docs: Vec<String>,
}

/// One `yunta.lock` entry: `{pack, ref, commit hash, content
/// hash}`. Nothing auto-updates — `update` always names an exact target
/// ref — so this is purely the record of exactly what got vendored, and
/// what an offline `add`/CI verifies the vendoring on disk against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PackLockEntry {
    pub publisher: Publisher,
    pub name: PackName,
    /// Where the pack was fetched from, without its ref:
    /// `<repository>[//<directory>]`, the repository as git cloned it (a
    /// bare `host/path` with `https://` put before it), then the directory
    /// the pack stands at inside it, where that is not its root. An update
    /// clones from it again, so only the ref changes. The file is committed
    /// and a pull request can edit it, so an update reads it as it reads a
    /// source a person names, refusing one that is no place to fetch from.
    pub source: String,
    /// The ref `add`/`update` was told to install (a tag, branch or
    /// commit-ish) — what a human reads to know what was asked for.
    pub r#ref: String,
    /// The exact commit the ref resolved to at install time — what was
    /// actually cloned, independent of whether `ref` later moves (a
    /// branch does; a tag by convention shouldn't, but nothing here
    /// trusts that).
    pub commit: CommitSha,
    /// Content hash of the vendored tree (sha256 over sorted
    /// relative-path + file-content pairs, `.git` excluded) — what an
    /// offline `add`/CI verifies the vendoring on disk against,
    /// independent of git metadata surviving the copy.
    pub content_hash: ContentHash,
}

/// `yunta.lock` — every vendored pack, keyed by its [`PackRef`]
/// (`publisher/name`). A `BTreeMap` (not a `Vec`) so the file
/// serializes in a stable, diffable order regardless of install order —
/// the same reasoning a `Cargo.lock`-style file always wants.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PackLock {
    #[serde(default)]
    pub packs: BTreeMap<PackRef, PackLockEntry>,
}

impl PackLock {
    /// A `yunta.lock`, read as the persisted document it is: refused when a
    /// newer binary wrote it, with what that binary wrote beside it kept.
    pub fn read(
        bytes: &[u8],
    ) -> Result<crate::persisted::PersistedDoc<PackLock>, crate::persisted::PersistedError> {
        crate::persisted::PersistedDoc::read(bytes)
    }
}

impl crate::persisted::Persisted for PackLock {
    /// 1 from the first version that stamps one. A lock written before
    /// this reads as 0, which is older than this binary and therefore
    /// readable — which is what tolerance means here.
    const SCHEMA_VERSION: u32 = 1;
    const NAME: &'static str = "pack lock";
}

/// A manifest field whose value would reach outside the pack once it
/// is vendored under a store's `packs/<publisher>/<name>/`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackManifestError {
    #[error("`{field}` names `{value}`; every path in `contents` stays inside the pack: relative, with no `..` component")]
    PathEscapes { field: &'static str, value: String },
}

/// Whether `path` stays inside the directory it is relative to: not
/// absolute, and no `..` component anywhere.
pub fn stays_inside(path: &str) -> bool {
    let path = std::path::Path::new(path);
    !path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
}

impl PackManifest {
    /// A pack's `pack.yaml`, read. Every crate that reads one reads it
    /// through here: the generic reader is built in each crate that names
    /// it, so one concrete reader keeps one copy of what reads it in the
    /// binary.
    pub fn read(text: &str) -> Result<PackManifest, crate::yaml::YamlError> {
        crate::yaml::parse(text)
    }

    /// The pack's identity, `publisher/name`.
    pub fn reference(&self) -> PackRef {
        PackRef::new(self.publisher.clone(), self.name.clone())
    }

    /// Every path the manifest declares, checked against the place the
    /// pack is vendored to — all violations at once. `publisher` and
    /// `name` are checked by their own types when the manifest parses.
    pub fn validate(&self) -> Vec<PackManifestError> {
        let mut errors = Vec::new();
        let contents = &self.contents;
        for (field, paths) in [
            ("contents.workflows", &contents.workflows),
            ("contents.skills", &contents.skills),
            ("contents.knowledge", &contents.knowledge),
            ("contents.agents", &contents.agents),
            ("contents.docs", &contents.docs),
        ] {
            for path in paths {
                if !stays_inside(path) {
                    errors.push(PackManifestError::PathEscapes {
                        field,
                        value: path.clone(),
                    });
                }
            }
        }
        errors
    }
}
