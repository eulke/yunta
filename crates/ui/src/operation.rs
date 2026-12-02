//! See [`crate`]. What a stage asks of Yunta, as data, which the performer carries out
//! through `yunta-api`.
//!
//! One variant per thing a stage asks, named by its verb; each stage that asks
//! something new adds its variant here, and the performer carries it out. The work of
//! a family that grows on its own, a workflow's and a pack's, nests under an enum of
//! its own, which its stage and its part of the performer hold whole: a stage that
//! never asks for it names the family alone. What kind of work an operation is,
//! whatever it names, is its [`OperationKind`].

use std::mem::{discriminant, Discriminant};

use yunta_api::{ProjectSetup, RunRequest};
use yunta_core::{
    Answer, NodeId, OptionId, PackRef, PackScope, RunId, WorkflowName, WorkflowShape,
};

use crate::Ticket;

/// Work a stage asks Yunta to do, named by its verb. Not a command line a person
/// types ([`yunta_core::step::NextStep`]): this is what the application asks the
/// performer, and an answer comes back as an [`Outcome`](crate::Outcome).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    /// The repository the application works in, as far as Yunta goes: none, one never
    /// set up, or one set up.
    ReadRepository,
    /// What setting the repository up finds: what it runs, the adapters this machine
    /// answers for, the runners its workflows propose and who git commits as. The
    /// performer holds the project detected under this work's ticket, for its setup to
    /// write.
    DetectProject,
    /// The pack a setup installs ([`SetupPack::released_with`]) fetched, unless the repository
    /// vendors it already or its user's packs hold it: work of its own, asked beside the
    /// detection as the setup opens, so a person waits for the slower of the two. It needs
    /// nothing the detection finds; the performer holds its copy with the project the
    /// detection keeps, whichever lands second.
    ///
    /// [`SetupPack::released_with`]: yunta_api::SetupPack::released_with
    FetchSetupPack,
    /// The pack a setup installs fetched for a copy of the repository's own where its user's
    /// packs hold it already, which [`Operation::FetchSetupPack`] reads and fetches nothing
    /// for: asked once a person chose to install it into this project and writes the setup,
    /// its copy held with the project as that one's is.
    FetchSetupPackForTheProject,
    /// `setup` written into the repository whose project the performer holds under
    /// `held`, the ticket that detected it, after the pack held with it is installed where
    /// `pack` says so.
    WriteSetup {
        held: Ticket,
        setup: ProjectSetup,
        pack: InstallsThePack,
    },
    /// The workflows the repository can run.
    ReadCatalog,
    /// What is done to a workflow the catalog offers, or to the repository's cases.
    Workflow(WorkflowOperation),
    /// What is done to the packs of a store, or a new pack.
    Pack(PackOperation),
    /// What a run leaves: its receipt, its verification, its page for a browser.
    Evidence(EvidenceOperation),
    /// The pull request of the gate `run` waits at, polled once on the run's forge,
    /// which reads it and changes nothing.
    ReadPullRequest { run: RunId },
    /// The past runs of the workflow called `workflow`, as `yunta stats --workflow`
    /// reads them.
    ReadHistory { workflow: WorkflowName },
    /// The workflow the catalog offers as `workflow`, drawn as written, as `yunta
    /// graph` draws it.
    ReadGraph { workflow: String },
    /// `option` recorded on the decision `run` waits on, with the `words` it was chosen
    /// with, and the run handed on to a detached resume.
    Decide {
        run: RunId,
        option: OptionId,
        words: Option<String>,
    },
    /// `answers` to the round `node` asked recorded on `run`, and the run handed on to
    /// a detached resume.
    Answer {
        run: RunId,
        node: NodeId,
        answers: Vec<Answer>,
    },
    /// Hands `run` back to a detached resume.
    Resume { run: RunId },
    /// Cancels `run` and everything under it.
    Cancel { run: RunId },
    /// Closes each of `runs` for good.
    Close { runs: Vec<RunId> },
    /// The run `request` asks for, admitted, created and started detached.
    Start { request: RunRequest },
    /// Every check `yunta doctor` makes of this machine and this project; under
    /// `sessions`, one real session per binding, which spends a prompt each.
    Doctor { sessions: bool },
    /// What runs left collected, as `yunta gc` collects it; under `dry_run`, what
    /// collecting would reclaim, with nothing removed.
    Collect { dry_run: bool },
}

/// Whether a setup's write installs the pack fetched with the project, and into which store,
/// as `yunta pack add --yes` installs it, with `--global` for the user's, its audit read by
/// the person who said so: where none was fetched, the setup is written alone either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallsThePack {
    /// Installed into the store the scope names: this project's, or the user's, which every
    /// project reads.
    Into(PackScope),
    No,
}

impl InstallsThePack {
    /// The store the pack goes into where it is installed; none where it is not.
    pub(crate) fn goes(self) -> Option<PackScope> {
        match self {
            InstallsThePack::Into(scope) => Some(scope),
            InstallsThePack::No => None,
        }
    }
}

impl Operation {
    /// Whether the operation only reads, so one asked again supersedes one of its kind
    /// still under way, whose answer would be stale by the time it came.
    pub fn reads(&self) -> bool {
        match self {
            Operation::ReadRepository
            | Operation::DetectProject
            | Operation::FetchSetupPack
            | Operation::FetchSetupPackForTheProject
            | Operation::ReadCatalog
            | Operation::ReadPullRequest { .. }
            | Operation::ReadHistory { .. }
            | Operation::ReadGraph { .. } => true,
            Operation::Doctor { sessions } => !sessions,
            Operation::Collect { dry_run } => *dry_run,
            Operation::Workflow(work) => work.reads(),
            Operation::Pack(work) => work.reads(),
            Operation::Evidence(_) => true,
            Operation::Resume { .. }
            | Operation::Cancel { .. }
            | Operation::Close { .. }
            | Operation::Decide { .. }
            | Operation::Answer { .. }
            | Operation::Start { .. }
            | Operation::WriteSetup { .. } => false,
        }
    }

    /// Whether it stops, closes, removes or spends: cancelling a run, closing runs,
    /// removing a pack, installing one whose executors were confirmed, opening a session
    /// per binding, collecting. Such work is asked only once a person confirms it.
    pub fn needs_confirming(&self) -> bool {
        match self {
            Operation::Cancel { .. }
            | Operation::Close { .. }
            | Operation::Pack(PackOperation::Remove { .. })
            | Operation::Pack(PackOperation::Install {
                confirmed: true, ..
            })
            | Operation::Doctor { sessions: true }
            | Operation::Collect { dry_run: false } => true,
            Operation::ReadRepository
            | Operation::DetectProject
            | Operation::FetchSetupPack
            | Operation::FetchSetupPackForTheProject
            | Operation::WriteSetup { .. }
            | Operation::ReadCatalog
            | Operation::Workflow(_)
            | Operation::Pack(_)
            | Operation::Evidence(_)
            | Operation::ReadPullRequest { .. }
            | Operation::ReadHistory { .. }
            | Operation::ReadGraph { .. }
            | Operation::Decide { .. }
            | Operation::Answer { .. }
            | Operation::Resume { .. }
            | Operation::Start { .. }
            | Operation::Doctor { sessions: false }
            | Operation::Collect { dry_run: true } => false,
        }
    }

    /// What kind of work it is, whatever it names.
    pub fn kind(&self) -> OperationKind {
        match self {
            Operation::Workflow(work) => OperationKind::Workflow(discriminant(work)),
            Operation::Pack(work) => OperationKind::Pack(discriminant(work)),
            Operation::Evidence(work) => OperationKind::Evidence(discriminant(work)),
            other => OperationKind::Of(discriminant(other)),
        }
    }
}

/// What is done to a workflow the catalog offers, or to the repository's cases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowOperation {
    /// The workflow the catalog offers as `workflow` checked, as `yunta check`
    /// checks it.
    Check { workflow: String },
    /// The repository's cases run, each handed back as it ends: what `yunta test`
    /// runs.
    RunCases,
    /// A new workflow called `name` written from the skeleton of `shape` and
    /// checked, as `yunta new` writes it.
    New { name: String, shape: WorkflowShape },
}

impl WorkflowOperation {
    /// Whether it only reads: a check and the cases, which write nothing of the
    /// project's.
    fn reads(&self) -> bool {
        match self {
            WorkflowOperation::Check { .. } | WorkflowOperation::RunCases => true,
            WorkflowOperation::New { .. } => false,
        }
    }
}

/// What is done to the packs of a store: this project's, or the user's, which every
/// project reads, as `scope` names it where the work is on installed packs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackOperation {
    /// The packs installed in the store, as `yunta pack list` reads them.
    List { scope: PackScope },
    /// The installed `pack` audited, its own cases run on it, as `yunta pack
    /// audit` does.
    Audit { pack: PackRef, scope: PackScope },
    /// The installed `pack` removed, as `yunta pack remove` removes it.
    Remove { pack: PackRef, scope: PackScope },
    /// A new pack `pack` (a publisher and a name, as typed) written and checked,
    /// as `yunta pack new` does, beside the working directory, in no store.
    Scaffold { pack: String },
    /// The pack `source` names (`<source>[@<ref>]`) fetched to install it in the
    /// store, as `yunta pack add` fetches it: the performer holds the copy its audit
    /// reads under this work's ticket, for its install to vendor.
    Fetch { source: String, scope: PackScope },
    /// `reference` or `from` source of the installed `pack` fetched to update it to,
    /// as `yunta pack update` fetches it, its copy held as a fetch's is.
    FetchUpdate {
        pack: PackRef,
        reference: Option<String>,
        from: Option<String>,
        scope: PackScope,
    },
    /// The pack held under `held`, the ticket that fetched it, installed from the
    /// copy its audit read, never fetched again, into the store it was fetched for;
    /// with what it executes `confirmed` by the person who read that audit.
    Install { held: Ticket, confirmed: bool },
}

impl PackOperation {
    /// Whether it only reads: the listing, an audit and a fetch, which writes
    /// nothing of the project's.
    fn reads(&self) -> bool {
        match self {
            PackOperation::List { .. }
            | PackOperation::Audit { .. }
            | PackOperation::Fetch { .. }
            | PackOperation::FetchUpdate { .. } => true,
            PackOperation::Remove { .. }
            | PackOperation::Scaffold { .. }
            | PackOperation::Install { .. } => false,
        }
    }
}

/// What kind of work an operation is, whatever it names: a reading asked again lets
/// go the one of its kind under way, and a test answers every operation of a kind
/// alike. Not the operation, which names what the work is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationKind {
    /// Work of no family: the repository's, a run's, the catalog read.
    Of(Discriminant<Operation>),
    Workflow(Discriminant<WorkflowOperation>),
    Pack(Discriminant<PackOperation>),
    Evidence(Discriminant<EvidenceOperation>),
}

/// What a run leaves, derived from its log and written beside it: none of it changes
/// the run or the project, so each is a reading, let go with the stage that asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceOperation {
    /// `run`'s receipt, written beside it as `yunta receipt` writes it.
    WriteReceipt { run: RunId },
    /// `run`'s log and the objects it names verified, as `yunta verify` does.
    Verify { run: RunId },
    /// `run`'s page written where a browser reads it, as `yunta open` writes it.
    WritePageForBrowser { run: RunId },
}
