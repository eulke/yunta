//! What Yunta refuses, as data: to a run, a decision it will not record, a
//! reply to its questions it will not take, a close it will not make; to a
//! project, a pack it will not install, update, remove or audit, and a file
//! setting it up will not write. The engine and the API return it; render
//! says it, with the commands that go on from it.
//!
//! Not a failure: a refusal is what is true of the run or of the request, so
//! a person reads it and does something else. A failure is something below
//! that broke (the store, a document), said in its own words with its causes.

use std::path::PathBuf;

use crate::diagnostic::Report;
use crate::events::{Asks, Withheld};
use crate::{NodeId, OptionId, PackRef, PackScope, ProviderId, Publisher, RunnerName, SchemaRange};

/// Why a decision put to a run is not recorded. Each variant's display is
/// its code; the words a person reads are render's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GateRefusal {
    /// The run is not stopped at a pause: a live process may drive it,
    /// or it already finished.
    #[error("not_paused")]
    NotPaused,
    /// The run is paused for a reason with no menu of options to answer.
    #[error("nothing_to_resolve")]
    NothingToResolve,
    /// The chosen option is not on the menu; `declared` lists the options it
    /// holds, in the order it offers them.
    #[error("unknown_option")]
    UnknownOption {
        chosen: OptionId,
        declared: Vec<OptionId>,
    },
    /// The option sends the run back to a session, and the words it asks for
    /// are the one thing that session would get.
    #[error("unsaid")]
    Unsaid { chosen: OptionId, asks: Asks },
    /// The gate does not offer the option, and `withheld` says why.
    #[error("withheld")]
    Withheld {
        chosen: OptionId,
        withheld: Withheld,
    },
}

/// Why a run is not closed. Each variant's display is its code; the words a
/// person reads are render's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CloseRefusal {
    /// Its log already says it closed.
    #[error("already_closed")]
    AlreadyClosed,
    /// An engine that lives drives it.
    #[error("driven")]
    Driven,
    /// Its log says it is moving and nothing says the engine that drove
    /// it is gone: it may be between two processes.
    #[error("moving")]
    Moving,
}

/// Why a reply to a node's questions is not recorded. Each variant's display
/// is its code; the words a person reads are render's.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AnswersRefusal {
    /// The node has no open round. Either it never asked, or its questions
    /// are already answered, and a second reply to a closed round is not one.
    #[error("nothing_asked")]
    NothingAsked { node: NodeId },
    /// The reply does not answer the questions it claims to, every way it
    /// fails named. Nothing was written: a surface corrects and replies again.
    #[error("rejected")]
    Rejected(Report),
}

/// What this binary cannot serve for a run, said before the run exists or a
/// resume takes anything: each names the node, runner or adapter a reader
/// changes. Each variant's display is its code; the words a person reads are
/// render's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unservable {
    /// The run is pinned to an adapter that a runner the node uses does not
    /// reach: none of that runner's candidates is on it.
    #[error("no_candidate_on_pin")]
    NoCandidateOnPin {
        node: NodeId,
        runner: RunnerName,
        pin: ProviderId,
        candidates: Vec<ProviderId>,
    },
    /// The pinned adapter is not one `runners:` names that this binary
    /// builds; `runnable` lists those it does, sorted.
    #[error("unbuilt_pin")]
    UnbuiltPin {
        pin: ProviderId,
        runnable: Vec<ProviderId>,
    },
    /// A mock run written before runs froze their adapter: its log shows it
    /// was scripted, and nothing kept the fixture it was scripted from.
    #[error("mock_before_frozen_adapter")]
    MockBeforeFrozenAdapter,
    /// Nodes that open sessions, and no adapter `runners:` names that this
    /// binary builds; `built` names the ones it builds.
    #[error("no_adapter")]
    NoAdapter { built: Vec<ProviderId> },
    /// Adapters the run reaches that answered their health check unhealthy,
    /// each by its name and what it said.
    #[error("unhealthy")]
    Unhealthy { adapters: Vec<(String, String)> },
}

/// Why a pack command refuses: what the pack is, where it stands, or the
/// policy the config sets on packs. A refusal about where a pack stands names
/// the store it was asked of, `scope`, so the commands it suggests act on that
/// store. One about a pack that store lacks names the other store in
/// `found_in` when that one holds the pack, so the command it suggests
/// reaches the pack where it is. Each variant's display is its code; the
/// words a person reads are render's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackRefusal {
    /// An `add` of a pack the store already has vendored at `at`.
    #[error("already_installed")]
    AlreadyInstalled {
        pack: PackRef,
        at: PathBuf,
        scope: PackScope,
    },
    /// An `update` of a pack the store's lock does not name.
    #[error("not_installed")]
    NotInstalled {
        pack: PackRef,
        scope: PackScope,
        found_in: Option<PackScope>,
    },
    /// A `remove` of a pack the store's lock does not name.
    #[error("nothing_to_remove")]
    NothingToRemove {
        pack: PackRef,
        scope: PackScope,
        found_in: Option<PackScope>,
    },
    /// An `audit` of a pack not vendored under `root`, the store's packs.
    #[error("not_vendored")]
    NotVendored {
        pack: PackRef,
        root: PathBuf,
        scope: PackScope,
        found_in: Option<PackScope>,
    },
    /// A pack whose `yunta_schema` range leaves out the schema this binary
    /// speaks.
    #[error("schema_outside")]
    SchemaOutside {
        pack: PackRef,
        range: SchemaRange,
        speaks: u32,
    },
    /// A pack from a publisher outside the allow-list the config layers
    /// `declared_by` set.
    #[error("publisher_not_allowed")]
    PublisherNotAllowed {
        publisher: Publisher,
        allowed: Vec<Publisher>,
        declared_by: Vec<&'static str>,
    },
    /// A pack declaring `executors` under an executor policy of `deny`, which
    /// the config layers `declared_by` set: no confirmation lifts it.
    #[error("executors_denied")]
    ExecutorsDenied {
        executors: usize,
        declared_by: Vec<&'static str>,
        verb: PackVerb,
    },
    /// A pack declaring `executors` under an executor policy that asks a
    /// person, who has not confirmed.
    #[error("executors_unconfirmed")]
    ExecutorsUnconfirmed { executors: usize, verb: PackVerb },
    /// An `update` of `pack` to `reference`, cloned from where its lock
    /// records it, whose manifest names another pack, `is`.
    #[error("another_pack")]
    AnotherPack {
        pack: PackRef,
        reference: String,
        cloned_from: String,
        is: PackRef,
    },
    /// A `new` pack where a directory already stands.
    #[error("directory_exists")]
    DirectoryExists { dir: PathBuf },
    /// A pack source, `named` as it was given, whose `directory` inside its
    /// repository is no place to fetch a pack from, for the reason `why`.
    #[error("source_directory")]
    SourceDirectory {
        named: String,
        directory: String,
        why: SourceDirectoryFault,
    },
    /// A pack source, `named` as it was given, whose pack holds `link`, a
    /// symbolic link at that path inside the pack's own directory: refused as
    /// the pack is fetched, before any file of it is read, since a link could
    /// lead out of it.
    #[error("link_in_pack")]
    LinkInPack { named: String, link: String },
    /// A pack source, `named` as it was given, whose pack holds `path`, a
    /// hardlink (`nlink > 1`) inside the pack's tree: refused before reading
    /// or vendoring, since a hardlink shares an inode outside the tree.
    #[error("hardlink_in_pack")]
    HardlinkInPack { named: String, path: String },
    /// A pack source, `named` as it was given, whose tree contains a
    /// non-regular special file (FIFO, socket, device) at `path`.
    #[error("special_file_in_pack")]
    SpecialFileInPack { named: String, path: String },
    /// A pack archive, `named` as it was given, rejected before extraction
    /// finishes because an entry or stream violates archive safety rules.
    #[error("archive_unsafe")]
    ArchiveUnsafe { named: String, why: ArchiveFault },
    /// A pack source or archive, `named` as it was given, exceeding a size
    /// or file count ceiling.
    #[error("pack_too_large")]
    PackTooLarge { named: String, limit: PackSizeLimit },
    /// A remote archive source using plain unencrypted HTTP on a non-loopback host.
    #[error("insecure_archive_url")]
    InsecureArchiveUrl { named: String },
    /// An explicit `@ref` pin supplied for a non-git source (archive or directory).
    #[error("ref_on_non_git_source")]
    RefOnNonGitSource { named: String, reference: String },
    /// Updating an archive or directory pack without providing a new source.
    #[error("update_needs_source")]
    UpdateNeedsSource { pack: PackRef, origin: NonGitOrigin },
    /// Updating a git-origin pack without naming a target ref or a replacement source.
    #[error("update_requires_ref")]
    UpdateRequiresRef { pack: PackRef },
    /// Updating a pack with both a positional ref and an inline `@ref` on `--from`
    /// that disagree.
    #[error("conflicting_update_ref")]
    ConflictingUpdateRef {
        pack: PackRef,
        reference: String,
        from_reference: String,
    },
    /// A pack source, `named` as it was given or as a lock records it, whose
    /// `part` begins with `-`, which git would read as an option.
    #[error("reads_as_an_option")]
    ReadsAsAnOption { named: String, part: SourcePart },
}

/// Why an archive was rejected as unsafe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveFault {
    PathEscapes { path: String },
    Symlink { path: String },
    Hardlink { path: String },
    SpecialFile { path: String },
    Corrupt { detail: String },
}

/// Which size or file-count ceiling a pack exceeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackSizeLimit {
    ArchiveBytes { max: u64, found: u64 },
    FileCount { max: usize, found: usize },
    FileBytes { path: String, max: u64, found: u64 },
    TotalBytes { max: u64, found: u64 },
}

/// Non-git pack origin kind that requires an explicit replacement source on update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonGitOrigin {
    Archive,
    Directory,
}

/// Why the directory a pack source names inside its repository is no place to
/// fetch a pack from: written `Absolute`, from a filesystem's root; one that
/// `Climbs` with a `..`; one reached through `Linked`'s `link`, a symbolic
/// link on the way to it inside the repository, which could lead out of the
/// clone; or `Missing` from the repository at the commit fetched.
///
/// Not a symbolic link inside the pack's own tree, which
/// [`PackRefusal::LinkInPack`] refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceDirectoryFault {
    Absolute,
    Climbs,
    Linked { link: String },
    Missing,
}

/// The part of a pack source a refusal names, as written: its `Repository`,
/// what git clones, or the `Ref` asked of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourcePart {
    Repository(String),
    Ref(String),
}

/// Why setting a repository up refuses: a file it would write that is there
/// already, or a workflow it is asked to start that cannot be named so. Each
/// variant's display is its code; the words a person reads are render's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SetupRefusal {
    /// A file `init` or `new` would write that is at `path` already, and
    /// nothing said to write it again.
    #[error("exists")]
    Exists { path: PathBuf },
    /// A new workflow's name that is empty.
    #[error("empty_name")]
    EmptyName,
    /// A new workflow's name with a character its file's stem may not hold,
    /// so `<name>.yaml` could leave `.yunta/workflows/`.
    #[error("unsafe_name")]
    UnsafeName { name: String },
    /// A shape no skeleton has, beside the ones `shapes` names, the plainest
    /// first.
    #[error("unknown_shape")]
    UnknownShape { name: String, shapes: Vec<String> },
}

/// Why a project's cases do not run: none where they were looked for. Each
/// variant's display is its code; the words a person reads are render's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CasesRefusal {
    /// The directory the cases are looked for in, `dir`, does not read.
    #[error("unreadable")]
    Unreadable { dir: PathBuf },
    /// The directory the cases are looked for in, `dir`, holds none.
    #[error("none_found")]
    NoneFound { dir: PathBuf },
}

/// What a pack command was asked to do to a pack, as a refusal names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackVerb {
    Install,
    Update,
}
