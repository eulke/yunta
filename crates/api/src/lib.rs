//! What can be asked of Yunta: each operation an interface asks for, done
//! with the engine, the store and the adapters, handed a [`Workspace`] and
//! returning data. It prints nothing, knows no transport, and reads nothing
//! of its own process: an interface reads its process once and hands the
//! workspace in.
//!
//! Every interface plugs into it and gets the same behavior: the CLI, the MCP
//! server an agent asks Yunta through, and later the terminal application and
//! the desktop. A decision two of them would make is made here, once.
//!
//! Its map:
//!
//! - What an interface hands in: `workspace`, the [`Workspace`] it works in
//!   with the boundaries every decision is injected through, and `stop`,
//!   the [`Stop`] it stops an operation with.
//! - What a workspace resolves: `project`, the [`Project`] rooted where it works, its
//!   config layers merged and the roots its runs live under; `catalog`, the workflows its
//!   repository and installed packs offer; `packs`, the [`Packs`] of this project's store
//!   or of the user's, fetched, installed, updated, removed, listed and audited, and a new
//!   pack scaffolded beside it; and `setup`, the repository set up for Yunta, a
//!   [`DetectedProject`] written by `init`, the [`SetupPack`] a setup offers to install,
//!   and a new workflow written from the shape it starts as.
//! - What a repository's cases do: `cases`, the [`CaseSuite`] under a
//!   directory's `.yunta/tests/`, each run in a sandbox of its own with its
//!   sessions scripted, and held to what it expects.
//! - What a project's runs are: `field`, the [`FieldReading`] of the runs of
//!   its repository or of this machine, as [`FieldReach`] asks; `run`, one
//!   of them found by the [`RunRef`] a person typed, opened as an
//!   [`OpenedRun`], read as a [`RunReading`] or a [`StatsReading`], its page
//!   and a node's read whole, its document for a program, its page written for
//!   a browser, receipted and verified, its gate's pull request polled
//!   ([`PullRequestPolled`]); `follow`, what is [`Followed`], followed as a
//!   [`Following`] that hands back [`FollowNews`], the field read whole as a
//!   [`FollowedField`], the run read whole and the [`RunNews`] a [`FollowedRun`]
//!   folds, beside the [`RunRegistry`] its engine keeps; `event_log`, the
//!   [`EventLog`] a moving run's log is read through; and `history`, a
//!   workflow's past runs as a [`WorkflowHistory`], read as a [`HistoryReading`].
//! - What a workflow gets here: `workflow`, the file a reference names, read
//!   as a [`WorkflowFile`] or audited whole as an [`AuditedWorkflow`];
//!   `verdict`, the [`Verdict`] on whether it can run, as deep as
//!   [`VerdictReach`] asks, and the [`WorkflowCheck`] `check` answers with; and
//!   `admission`, a run's
//!   [`Admission`] of a [`RunRequest`], made a [`CreatedRun`] (`creation`),
//!   held as a [`HeldRun`] (`hold`, a parked run taken back too), driven
//!   here with the [`Ports`] a surface lends to a [`Driven`] run (`drive`),
//!   or handed to a detached Yunta (`detach`); and `answers`, the [`Awaited`]
//!   a run waits on, a [`WaitingDecision`] decided or its questions answered;
//!   and `ending`, a run cancelled, its engine and process groups stopped,
//!   or closed for good; and `collect`, what a project's runs leave
//!   collected as far as [`Collect`] asks; every caution said through the
//!   [`Remarks`] the caller passes (`remark`), git's [`Committer`] among
//!   what it asks (`committer`).
//! - What this machine answers for: `machine`, the adapters this binary
//!   builds, what it refuses to serve a run with, and every check `doctor`
//!   makes of it; `forge`, the forge a run reaches through the workspace's
//!   [`ForgeSource`]; and `sandbox`, a checkout of its own a probe run is made
//!   in, apart from the project's.
//! - What it hands back when it does not do what it was asked: `error`, an
//!   [`Error`] that is a refusal render says, a [`Failure`] below it, or the
//!   caller's stop.

mod admission;
mod answers;
mod cases;
mod catalog;
mod collect;
mod committer;
mod creation;
mod detach;
mod drive;
mod ending;
mod error;
mod event_log;
mod field;
mod follow;
mod forge;
mod history;
mod hold;
pub mod machine;
mod packs;
mod project;
mod remark;
mod run;
mod sandbox;
mod setup;
mod stop;
mod verdict;
mod workflow;
mod workspace;

pub use admission::{Admission, RunRequest};
pub use answers::{waiting_round, Awaited, WaitingDecision, WaitingQuestions};
pub use cases::CaseSuite;
pub use collect::Collect;
pub use committer::Committer;
pub use creation::CreatedRun;
pub use drive::{ClosingReading, Driven, Ending, Ports};
pub use ending::ClosedRun;
pub use error::{Error, Failure};
pub use event_log::EventLog;
pub use field::{FieldReach, FieldReading, Repository};
pub use follow::{
    AnswerablePause, Document, FollowNews, Followed, FollowedField, FollowedRun, Following,
    RunNews, RunRegistry,
};
pub use forge::{DeclaredForge, ForgeSource};
pub use history::{HistoryReading, WorkflowHistory};
pub use hold::HeldRun;
pub use packs::{AuditedPack, FetchedPack, InstalledPack, Packs, ScaffoldedPack};
pub use project::{config_layers, Project};
pub use remark::{Remark, Remarks};
pub use run::{OpenedRun, PullRequestPolled, RunReading, RunRef, StatsReading};
pub use setup::{
    DeclaredRunner, DetectedProject, InitializedProject, ProjectDraft, ProjectSetup,
    ProposedRunners, RunnerAnswer, RunnerDeclaration, SetupPack, SetupPackFound, WorkflowStem,
    WrittenWorkflow,
};
pub use stop::Stop;
pub use verdict::{ContextFiles, Judged, Verdict, VerdictReach, WorkflowCheck};
pub use workflow::{AuditedWorkflow, WorkflowFile};
pub use workspace::Workspace;
