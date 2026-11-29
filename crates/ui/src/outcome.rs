//! See [`crate`]. What a piece of work came to, as the performer hands it back.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use surco::components::{Check, Note};
use surco::doc::Doc;
use surco::look::Look;
use yunta_api::{
    AuditedPack, Committer, HistoryReading, InitializedProject, ProjectDraft, ProposedRunners,
    PullRequestPolled, Repository, WorkflowCheck,
};
use yunta_core::receipt::{EventChainStatus, Receipt};
use yunta_core::step::NextStep;
use yunta_core::{
    CommitSha, PackAudit, PackManifest, PackRef, PackScope, PricingEntry, RunId, WorkflowShape,
};
use yunta_render::page::doctor::Finding;
use yunta_render::page::pack::{Cases, Installed, Listed, Needs, NewPackCheck};
use yunta_render::page::Collected;
use yunta_render::page::Page;
use yunta_render::page::{Catalog, Diagnosis, Graph, Tested};
use yunta_render::refusal::Refused;

use crate::Ticket;

/// What an [`Operation`](crate::Operation) came to: one variant per operation's data,
/// and three for one that did not do what it was asked.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// The repository the application works in, as far as Yunta goes, with where the
    /// project keeps its runs and its prices.
    Repository(Box<RepositoryReading>),
    /// What setting the repository up found, who git commits a run's work as there, and
    /// the ticket the performer holds the project detected under, which its setup is
    /// written with.
    Detected {
        draft: Box<ProjectDraft>,
        held: Ticket,
        committer: Committer,
    },
    /// What fetching the pack a setup installs came to, and the ticket it went under, which
    /// holds its copy until the project it is held with is detected.
    SetupPack {
        fetched: Arc<SetupPackFetch>,
        held: Ticket,
    },
    /// What setting the repository up wrote, what it left as it was, and the pack it
    /// installed where it installed one, as `yunta pack add` says it, with the store it went
    /// into.
    Initialized {
        initialized: Box<InitializedProject>,
        installed: Option<(Arc<PackInstalled>, PackScope)>,
    },
    /// The workflows the repository can run.
    Catalog(Box<Catalog>),
    /// What work on a workflow came to.
    Workflow(WorkflowOutcome),
    /// What work on the packs came to.
    Pack(PackOutcome),
    /// What a run leaves.
    Evidence(EvidenceOutcome),
    /// The pull request of the gate a run waits at, as its forge answered a poll; none
    /// where the run waits at no gate a forge holds, as one that went on reads.
    PullRequest(Option<Box<PullRequestPolled>>),
    /// A workflow's past runs, and what their logs say of its checks.
    History(Box<HistoryReading>),
    /// A workflow's graph, as written.
    Graph(Box<Graph>),
    /// What every check doctor made found, in the order it made them.
    Doctor(Vec<Finding>),
    /// What a collection reclaimed, or a dry run would.
    Collected(Box<Collected>),
    /// The decision recorded, and the run handed on to a detached resume.
    Decided { run: RunId },
    /// The answers recorded, and the run handed on to a detached resume.
    Answered { run: RunId },
    /// The run started detached.
    Started { run: RunId },
    /// The run handed back to a detached resume.
    Resumed { run: RunId },
    /// The run cancelled: how it stands then is the run's own log to say, which the state
    /// follows.
    Cancelled { run: RunId },
    /// The runs closed, why each of the others was not, and what failed below Yunta
    /// and stopped the closing short, where something did: the runs closed before it
    /// stand closed whatever came after.
    Closed {
        closed: Vec<RunId>,
        refused: Vec<Refused>,
        failed: Option<String>,
    },
    /// What Yunta refused, which render says.
    Refused(Refused),
    /// What failed below Yunta, in its own words.
    Failed(String),
    /// The work was stopped before it ended.
    Stopped,
}

impl Outcome {
    /// The run the work handed to a detached engine, which writes the run's registry once it
    /// holds it: one started, one resumed, and one whose decision or answers were recorded,
    /// which a resume then takes up. None for any other outcome.
    pub(crate) fn handed_on(&self) -> Option<&RunId> {
        match self {
            Outcome::Started { run }
            | Outcome::Resumed { run }
            | Outcome::Decided { run }
            | Outcome::Answered { run } => Some(run),
            Outcome::Repository(_)
            | Outcome::Detected { .. }
            | Outcome::SetupPack { .. }
            | Outcome::Initialized { .. }
            | Outcome::Catalog(_)
            | Outcome::Workflow(_)
            | Outcome::Pack(_)
            | Outcome::Evidence(_)
            | Outcome::PullRequest(_)
            | Outcome::History(_)
            | Outcome::Graph(_)
            | Outcome::Doctor(_)
            | Outcome::Collected(_)
            | Outcome::Cancelled { .. }
            | Outcome::Closed { .. }
            | Outcome::Refused(_)
            | Outcome::Failed(_)
            | Outcome::Stopped => None,
        }
    }
}

/// The repository the application works in, read as it opens: where Yunta stands in it,
/// where the project keeps its runs, what it prices tokens at, and the person's home. None
/// of the last three is followed, so the state keeps them from here for every stage to read.
/// Not `yunta_api::Repository`, which says only how far Yunta went there.
#[derive(Debug, Clone)]
pub struct RepositoryReading {
    pub repository: Repository,
    /// The store the project's runs log their events in.
    pub storage: PathBuf,
    /// What the project prices each model's tokens at, where its configuration says.
    pub prices: Option<BTreeMap<String, PricingEntry>>,
    /// The person's home, where the environment names one: a path under it is shown from it.
    pub home: Option<PathBuf>,
}

/// What work on a workflow came to: a [`WorkflowOperation`](crate::WorkflowOperation)'s
/// data.
#[derive(Debug, Clone)]
pub enum WorkflowOutcome {
    /// What checking it came to, as `yunta check` says it.
    Checked(Box<WorkflowCheck>),
    /// A new workflow written, as `yunta new` says it.
    Written(Box<NewWorkflowWritten>),
    /// How many cases ran, and how many did not hold.
    Tested(Tested),
}

/// What work on the packs came to: a [`PackOperation`](crate::PackOperation)'s data.
/// What is read whole and never changed, a listing, an audit, a new pack's page, is
/// shared.
#[derive(Debug, Clone)]
pub enum PackOutcome {
    /// The packs installed.
    Listed(Arc<Listed>),
    /// An installed pack's audit, and what its own cases did.
    Audited {
        pack: PackRef,
        audited: Arc<AuditedPack>,
    },
    /// The pack removed.
    Removed { pack: PackRef },
    /// A new pack written, as `yunta pack new` says it.
    Scaffolded(Arc<PackScaffolded>),
    /// A pack fetched, its copy held.
    Fetched(Arc<PackFetched>),
    /// A pack installed, as `yunta pack add` says it.
    Installed(Arc<PackInstalled>),
    /// A pack updated, as `yunta pack update` says it: to the ref `to`, at
    /// `commit`.
    Updated {
        pack: PackRef,
        to: String,
        commit: CommitSha,
    },
}

/// What a run leaves: an [`EvidenceOperation`](crate::EvidenceOperation)'s data.
#[derive(Debug, Clone)]
pub enum EvidenceOutcome {
    /// The receipt, as it was written beside the run.
    Receipt(Box<Receipt>),
    /// Each check of `run`'s evidence, in the order it ran, and what its event chain's
    /// check found, which a run's receipt says.
    Verified {
        run: RunId,
        chain: EventChainStatus,
        checks: Vec<Check>,
    },
    /// Where the run's page for a browser was written.
    PageWritten { page: PathBuf },
}

/// A new workflow as `yunta new` says it: its name and the shape its skeleton
/// took, where it was written and as a reader in the repository names it, and the
/// verdict `check` reaches on it, or what stopped that: the file is written
/// whatever did.
#[derive(Debug, Clone)]
pub struct NewWorkflowWritten {
    pub name: String,
    pub shape: WorkflowShape,
    pub path: PathBuf,
    pub at: String,
    pub diagnosis: Result<Diagnosis, String>,
}

/// A new pack as `yunta pack new` says it: the pack, where it was written as a
/// reader in the repository names it, and what its check found, or what stopped
/// that: the files are written whatever did.
#[derive(Debug)]
pub struct PackScaffolded {
    pub pack: PackRef,
    pub at: String,
    pub checked: Result<NewPackCheck, String>,
}

/// A pack fetched, as a person confirms its install against it: the ticket the
/// performer holds its copy under, the copy's audit, whether what it executes waits
/// on a person's confirmation, the ref an update moves it to (none for a pack new
/// to its store), and where the copy stands until it is installed or let go.
#[derive(Debug)]
pub struct PackFetched {
    pub held: Ticket,
    /// The command that fetches and installs it as this did: `yunta pack add` with the
    /// source it was fetched from, or `yunta pack update` with the ref it moves to.
    pub installs_as: NextStep,
    pub pack: PackRef,
    pub audit: PackAudit,
    pub waits_on_yes: bool,
    pub updating_to: Option<String>,
    pub checkout: PathBuf,
}

/// The pack a setup installs, as fetching it went: in reach, installed in the repository
/// already, among the user's packs, or out of reach. What the setup's `workflow` row says,
/// the roles it proposes and what its write installs follow from it.
#[derive(Debug)]
pub enum SetupPackFetch {
    /// Fetched, its copy held with the project: the command that fetches and installs it
    /// as this did, `yunta pack add` with the source it was fetched from; its audit, what a
    /// person confirms its install against, on the heap since it is far the largest of what
    /// a fetch comes to; and the roles the project proposes once it is installed.
    Fetched {
        pack: PackRef,
        installs_as: NextStep,
        audit: Box<PackAudit>,
        proposed: ProposedRunners,
    },
    /// Vendored in the repository already, which the fetch refuses: the project proposes
    /// its roles as detected, and the setup installs nothing.
    Installed { pack: PackRef },
    /// Among the user's packs, which every project reads, at `version`, as its manifest
    /// names it, and not in the repository's own store: nothing is fetched, the project
    /// proposes its roles as detected, which reads the user's copy, and the setup installs
    /// nothing.
    AmongTheUsers { pack: PackRef, version: String },
    /// Out of reach: why, in the words of what refused it or failed below, git's own where
    /// git did not answer.
    OutOfReach { pack: PackRef, why: String },
}

impl SetupPackFetch {
    /// The pack, whatever fetching it came to.
    pub fn pack(&self) -> &PackRef {
        match self {
            SetupPackFetch::Fetched { pack, .. }
            | SetupPackFetch::Installed { pack }
            | SetupPackFetch::AmongTheUsers { pack, .. }
            | SetupPackFetch::OutOfReach { pack, .. } => pack,
        }
    }
}

/// A pack installed, as `yunta pack add` says it: what it declares, the commit it
/// was vendored from, where, as a reader in the repository names it, its own cases
/// counted, and what its workflows need from the project, or what stopped reading
/// that: the pack is installed whatever did.
#[derive(Debug)]
pub struct PackInstalled {
    pub manifest: PackManifest,
    pub commit: CommitSha,
    pub at: String,
    pub cases: Cases,
    pub needs: Result<Needs, String>,
}

impl PackInstalled {
    /// The page `yunta pack add` ends with at `look`'s width: the pack installed, and what
    /// its workflows still need from the project, or what stopped reading that.
    pub(crate) fn page(&self, look: &Look) -> Doc {
        let unread = Needs::default();
        let needs = self.needs.as_ref().unwrap_or(&unread);
        let page = Installed {
            manifest: &self.manifest,
            commit: &self.commit,
            at: &self.at,
            cases: &self.cases,
            needs,
        };
        let doc = page.document(look);
        match &self.needs {
            Ok(_) => doc,
            Err(unread) => doc.with(Note(unread.clone())),
        }
    }
}
