//! What a New run screen holds, sends and says: the state machine the terminal and the desktop
//! paint, with no I/O, no clock, no painting and no key names.
//!
//! One [`NewRun`] is one project's screen. What a person does goes in through [`NewRun::act`],
//! what the daemon answers through one method per answer, and a [`Reaction`] comes out: the calls
//! to send and where the focus goes. Everything a screen paints is read from the other methods,
//! already in words.
//!
//! The daemon is the only judge of a request. The model asks `run.preflight` about what it holds
//! so a person sees early what the run does and what stops it, and never waits for that answer:
//! [`Action::Start`] sends `run.start` at once, and a refusal repaints the screen. A start kept
//! back until a check agrees loses the tap that also leaves the text field.
//!
//! A correction is the exception. The daemon starts one from any commit, the one that failed
//! included, so its start asks first and goes out on the answer. The press is kept meanwhile.
//!
//! A run that follows another one starts where the daemon says: from the change the earlier one
//! leaves, or from the project's branch once that has it. The screen names that change only when
//! a report did, and the start after a finished run names no commit, so one that merged since the
//! last report counts.
//!
//! The models of a run are picked by role, one row for all the steps that share it, in a picker
//! that lives here from [`ModelsAction::Open`] to [`ModelsAction::Close`] ([`crate::model_picker`] has
//! its rules). Moving in it changes what is held and painted at once and asks nothing: the check
//! goes out when it closes. A row is a role and not a step because that is how a workflow says
//! which steps think alike; the person splits one when they want otherwise.
//!
//! A pick is held only where it differs from what the workflow or the project says, so no request
//! carries a default and applying the default stays the daemon's. What is painted is derived from
//! what is held and from the last report. An issue of that report is painted while the part of
//! the request it judged stands as it was, so taking a way out clears its words before the next
//! report arrives.
//!
//! What a run may use is one more thing a person can set (`limit`): the daemon reads the amounts
//! and says which limit holds, and a plan that is nearly used is told and holds nothing back.
//!
//! The web holds the same rules in its own code. `yunta_testkit::new_run` is the script every
//! screen runs, this model included: a rule all of them share is a case there.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::BuildHasher;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use yunta_domain::breakdown::counted;
use yunta_domain::config::{AgentProfileIcon, KnownCli};
use yunta_domain::event::{RunOutcome, RunStatus};
use yunta_domain::id::{
    AgentName, GateId, NodePath, OptionId, ProjectId, ProviderId, RunId, Timestamp,
};
use yunta_domain::model::{Model, ModelPick, ModelRule};
use yunta_domain::spend::Measure;
use yunta_protocol::error::{rule as error_rule, ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    PreflightMode, ProviderModelsParams, Refresh, RunPreflightParams, RunRequest, RunStartParams,
    WorkflowUsageParams,
};
use yunta_protocol::views::{
    Distinct, EarlyAnswer, EarlyDecision, ExecutionAgentProfile, ExecutionFallback, ExecutionPlan,
    ExecutionProvider, ExecutionSeat, ExecutionStep, PreflightIssue, PreflightIssueKind,
    PreflightReport, ProjectView, ProviderModelsView, RemediationAction, RunOutline, RunView,
    WorkflowInputKind, WorkflowInputView, WorkflowPlace, WorkflowSummaryView,
};

use crate::model_picker::{
    words_of_stop, Footer, ModelChoice, ModelLists, ModelRef, ModelsView, Offer, OpenPicker,
    OtherReviewer, PickerAction, Provider, Starts, Taken, CHOOSE_A_MODEL, FALLBACK_CANNOT_LAUNCH,
    NOT_ALLOWED, NOT_IN_EVERY_STEP,
};
use crate::views::{present_error, PresentedError};
use crate::words::{capital, listed, sentence, time_ago};

pub use limit::{
    LimitField, LimitPicker, LowPlan, LowPlans, PastLimit, PastRun, PastRuns, IT_RESETS,
};
use limit::{OwnLimit, WorkflowUsage};

mod limit;

/// The label that opens what the summary leaves out, and the one that closes it.
pub const DETAILS: &str = "Details";
pub const HIDE_DETAILS: &str = "Hide details";
/// The heading over [`NewRun::recent_runs`].
pub const RECENT_RUNS: &str = "Start from a recent run";
/// What the workflow picker says when the search leaves no row.
pub const NO_WORKFLOW_MATCHES: &str = "No workflow matches.";
/// How far the models picked here reach: the first half of the picker's [`Footer`].
const MODELS_SCOPE: &str = "Applies to this run only.";
/// The row over the others of [`ModelPicker::Steps`], for all of them at once.
const ALL_STEPS: &str = "All steps";
/// What [`ALL_STEPS`] reads while its steps differ.
const CHOOSE_ONE_FOR_ALL: &str = "Choose one for all";
/// The action that splits a row into its steps: [`ModelsAction::ChooseByStep`].
pub const CHOOSE_BY_STEP: &str = "Choose by step";
/// The action that drops every model picked: [`ModelsAction::BackToDefaults`].
pub const BACK_TO_DEFAULTS: &str = "Back to the defaults";
/// The heading over the gates a person can answer before the start.
pub const DECIDE_EARLY: &str = "Decide now, if you already know";
pub const INCLUDE_UNCOMMITTED: &str = "Include uncommitted changes";

const ASK_ME: &str = "Ask me";

/// What the screen says of a run with more steps than a report lists.
const STEPS_LEFT_OUT: &str = "This run has more steps than the model picker lists. A step it leaves out runs with the model of its agent profile.";

/// The tag of the model a row has while nobody picks another.
const WORKFLOW_DEFAULT: &str = "Workflow default";

/// What the daemon calls the directory it was started in.
const DAEMON_PROJECT: &str = "default";

/// An answer names itself on the pill only under this many characters: a longer one makes the
/// pill wrap on a phone.
const NAMED_ANSWER_CHARS: usize = 24;

/// Three runs read at a glance under the box and keep the screen on one page.
const RECENT_RUNS_SHOWN: usize = 3;

/// The project and the workspace every request of a screen names, when it names one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Target {
    pub project: Option<String>,
    pub workspace: Option<String>,
}

/// What a New run screen writes into: the text, one declared input, or an amount of the limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    /// The one text of the run, whatever the workflow uses it for: every input bound to the
    /// request reads it.
    Text,
    Input(String),
    /// One of [`LimitPicker::fields`]. Empty for no limit.
    Limit(Measure),
}

/// What a person does on the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Comes to the screen, the first time or again.
    Open,
    /// Goes elsewhere. The screen keeps what it holds.
    Leave,
    /// Makes a field's text `text` and stays in the field.
    Type {
        field: Field,
        text: String,
    },
    /// Leaves the field typed into.
    LeaveField,
    /// Takes the offer to write a text the workflow does not ask for.
    OpenText,
    /// Picks `value` for an input offered as a choice or a checkbox.
    Choose {
        input: String,
        value: String,
    },
    PickWorkflow(String),
    PickRecent(RecentRun),
    /// Something in the model picker.
    Models(ModelsAction),
    /// Opens [`NewRun::limit_picker`], which reads what the last runs of the workflow used.
    OpenLimit,
    /// Answers `gate` before the run reaches it, or takes the answer back.
    Decide {
        gate: String,
        answer: Option<String>,
    },
    AskAtEveryGate(bool),
    StartFrom(String),
    IncludeUncommitted(bool),
    Start,
    Take(Remedy),
}

impl Action {
    /// Whether it starts the run, which a screen withholds from who may not start one.
    #[must_use]
    pub const fn starts(&self) -> bool {
        matches!(
            self,
            Self::Start | Self::Take(Remedy::TryAgain | Remedy::RepeatCommit)
        )
    }
}

/// What a person does in the model picker. Any other [`Action`] closes it, but typing in a field
/// or leaving one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelsAction {
    /// Opens it: on the rows, or on the models at once when the run has one row.
    Open,
    /// Goes into the models of a row of [`ModelPicker::Steps`].
    Enter(Sessions),
    /// Goes back from the models to the rows.
    Back,
    /// Splits the row on screen into one for each of its steps, and goes back to the rows.
    ChooseByStep,
    /// Gives every step back the model of its agent profile.
    BackToDefaults,
    /// Something in the models of the row on screen. Enter in the search is
    /// [`PickerAction::TakeFirstMatch`], then [`Self::Close`].
    Picker(PickerAction),
    /// Closes it, which checks what was picked.
    Close,
}

/// Which sessions of a run a row of the model picker is for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Sessions {
    /// Those of every step, but the steps whose reviewers must differ.
    All,
    /// Those the workflow gives to a role and no other row has.
    OfRole(AgentName),
    /// Those of one step on a role, once the person chose by step, or when the step's reviewers
    /// must differ and its role works in others too.
    OfStep { step: NodePath, role: AgentName },
    /// The one of a reviewer after the first a step takes from the same role.
    OfReviewer { step: NodePath, role: AgentName },
}

/// What a step asks of the screen that made it.
#[derive(Debug, Clone, Default, PartialEq)]
#[must_use = "the screen sends the calls and moves the focus"]
pub struct Reaction {
    /// In this order.
    pub send: Vec<Call>,
    pub focus: Option<Focus>,
}

/// A call for the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    /// Its answer goes back with its question, to [`NewRun::checked`] or
    /// [`NewRun::check_failed`].
    Preflight {
        question: Question,
        params: Box<RunPreflightParams>,
    },
    /// Its answer goes to [`NewRun::started`] or [`NewRun::start_failed`].
    Start(Box<RunStartParams>),
    /// `provider.models`. Its answer goes back with its `refresh` to [`NewRun::models_listed`], or
    /// its error to [`NewRun::models_unlisted`].
    ListModels(ProviderModelsParams),
    /// `workflow.usage`. Its answer goes back with its `workflow` to [`NewRun::usage_read`], or its
    /// error to [`NewRun::usage_unread`].
    ReadUsage(WorkflowUsageParams),
}

/// Which `run.preflight` of a [`NewRun`] an answer is for. Not the request that call carries: a
/// person can ask the same one twice, and only the last answer counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Question(u64);

/// Where the focus goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Focus {
    /// A field of the box, or one of [`NewRun::options`] or of [`NewRun::limit_picker`], whose
    /// picker the screen opens.
    Field(Field),
    /// One of [`Notice::ways_out`].
    WayOut(WayOut),
}

/// What a person can do about what stops the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WayOut {
    /// Settled on this screen, by [`Action::Take`].
    Here(Remedy),
    /// Settled in another place, where the screen takes the person.
    Elsewhere(RemediationAction),
}

/// A way out this model takes itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remedy {
    /// Sends the start the daemon answered with an error once more.
    TryAgain,
    /// Gives a model to every step whose own cannot launch.
    UseModel(ModelChoice),
    /// Asks the same question once more, for what changed outside the screen.
    CheckAgain,
    /// Starts a correction from the commit the stopped run started from.
    RepeatCommit,
    /// Drops every model, answer and asking rule picked for the workflow.
    ClearModelsAndDecisions,
}

impl WayOut {
    /// Names the layer when a choice opens either of two agent settings pages.
    #[must_use]
    pub fn label_in(&self, offered: &[Self]) -> String {
        if let Self::Elsewhere(RemediationAction::EditExecution { scope }) = self {
            if offered.iter().any(|other| matches!(other,
                Self::Elsewhere(RemediationAction::EditExecution { scope: other }) if other != scope
            )) {
                return match scope.as_str() {
                    "person" => "Open personal agent settings".to_string(),
                    _ => "Open project agent settings".to_string(),
                };
            }
        }
        self.to_string()
    }
}

impl fmt::Display for WayOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Here(Remedy::TryAgain) => f.write_str("Try again"),
            Self::Here(Remedy::UseModel(model)) => write!(f, "Use {}", model.name),
            Self::Here(Remedy::CheckAgain) => f.write_str("Check again"),
            Self::Here(Remedy::RepeatCommit) => f.write_str("Repeat on the same commit"),
            Self::Here(Remedy::ClearModelsAndDecisions) => {
                f.write_str("Clear models and decisions")
            }
            Self::Elsewhere(action) => match action {
                RemediationAction::InitProject => f.write_str("Initialize project config"),
                RemediationAction::EditConfig { scope } => {
                    write!(f, "Open {} Settings", capital(scope))
                }
                RemediationAction::EditExecution { .. } => f.write_str("Open agent settings"),
                RemediationAction::CheckProviders => f.write_str("Open Providers"),
                RemediationAction::RunMigrate => f.write_str("Open Migration panel"),
                RemediationAction::InspectWorkflow { .. } => f.write_str("Open Workflow Studio"),
            },
        }
    }
}

/// A run's request and workflow, to start another like it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentRun {
    pub request: String,
    pub workflow: String,
}

/// The state of one New run screen. A screen keeps one per project and workspace, and a separate
/// one for each run it follows, so neither writes into the other.
#[derive(Debug, Clone)]
pub struct NewRun {
    target: Target,
    subject: Subject,
    project: Option<ProjectView>,
    workflows: Option<Vec<WorkflowSummaryView>>,
    recent: Vec<RecentRun>,

    /// Trimmed, and one across workflows.
    text: String,
    /// The branch or the commit the run starts from. `None` is the project's own branch.
    starts_from: Option<String>,
    uncommitted: bool,
    /// By workflow, so picking another and coming back finds it as it was.
    setups: BTreeMap<String, Setup>,
    /// The text of the field the person is in, as they typed it.
    typing: Option<(Field, String)>,
    /// Whether the person took the offer to write a text nothing asks for.
    text_open: bool,
    lists: ModelLists,
    /// While the model picker is open.
    picking: Option<Picking>,
    /// What the last runs of a workflow used, the last one asked about.
    used: Option<WorkflowUsage>,
    /// The workflow the [`Call::ReadUsage`] on its way is about.
    reading_usage: Option<String>,

    open: bool,
    questions: u64,
    /// How many questions were sent before the last lists of models arrived. A report that answers
    /// one of them can be from before the daemon had those lists.
    before_the_lists: u64,
    asked: Option<Asked>,
    answer: Option<Answer>,
    start: Start,
}

/// Distinguishes starts in this process even when the draft contents match.
static NEXT_DRAFT_START: AtomicU64 = AtomicU64::new(1);

/// A start can create a run even when its reply is lost.
pub(crate) fn present_start_error(error: &ProtocolError) -> PresentedError {
    let mut presented = present_error(error);
    if error.code == ErrorCode::Unavailable
        && matches!(
            error.rule.as_deref(),
            Some(
                error_rule::DAEMON_DISCONNECTED
                    | error_rule::REQUEST_TIMEOUT
                    | error_rule::HTTP_BODY
            )
        )
    {
        presented.problem =
            "Yunta lost the connection before confirming whether the run started.".into();
        presented.fix = Some("Check runs.".into());
    }
    presented
}

/// What the screen starts.
#[derive(Debug, Clone)]
enum Subject {
    /// A run of the workflow picked, or of the first offered.
    Draft {
        picked: Option<String>,
        /// A draft keeps the last start until an edit or a successful reply.
        sent: Option<DraftStart>,
    },
    Next(Followed),
}

#[derive(Debug, Clone)]
struct DraftStart {
    request: RunRequest,
    key: String,
}

impl Subject {
    fn key_for(&mut self, request: &RunRequest) -> String {
        match self {
            Self::Next(earlier) => earlier.key_for(request),
            Self::Draft { sent, .. } => {
                sent.take_if(|start| start.request != *request);
                let start = sent.get_or_insert_with(|| {
                    let seq = NEXT_DRAFT_START.fetch_add(1, Ordering::Relaxed);
                    let entropy = RandomState::new().hash_one(seq);
                    DraftStart {
                        request: request.clone(),
                        key: format!("draft-{entropy:016x}-{seq}"),
                    }
                });
                start.key.clone()
            }
        }
    }
}

/// The earlier run this one follows. Its workflow is the one the screen starts.
#[derive(Debug, Clone)]
struct Followed {
    run: RunId,
    workflow: String,
    /// The commit it started from, when it stopped: this one corrects it, from another commit.
    /// `None` for a run that finished.
    stopped_at: Option<String>,
    /// The branch it delivered to, when it names one.
    branch: Option<String>,
    /// The run whose change one that names no branch starts from, unless the project's branch has
    /// it: the followed one, or the one it started from when it made none.
    includes: Option<RunId>,
    /// Whether the last report says `includes`. Until one does, and when the change is gone, it is
    /// what the earlier run's own record says.
    told: bool,
    /// The repository it worked in, when its record says so.
    repository: Option<ProjectId>,
    /// Names the screen to the daemon, before the number of each request in `sent`.
    sends_as: String,
    /// The requests that went to the daemon, each once.
    sent: Vec<RunRequest>,
}

impl Followed {
    /// The daemon answers a key it knows with the run it has, whatever the request says now, so
    /// each request has its own, and keeps it when it goes again.
    fn key_for(&mut self, request: &RunRequest) -> String {
        let at = self.sent.iter().position(|sent| sent == request);
        let at = at.unwrap_or_else(|| {
            self.sent.push(request.clone());
            self.sent.len() - 1
        });
        format!("{}-{at}", self.sends_as)
    }
}

/// What a person set for one workflow, never a default.
#[derive(Debug, Clone, Default)]
struct Setup {
    /// Only what [`WorkflowInputView::held`] returns.
    inputs: BTreeMap<String, String>,
    /// The models picked, by the row they were picked in. A row at its default is not here.
    picked: BTreeMap<Sessions, ModelChoice>,
    /// The roles whose steps have a row each.
    by_step: BTreeSet<AgentName>,
    /// `picked` as a request says it. Kept because only a report says which rows there are, and a
    /// request goes out before the report of its workflow comes back.
    models: Vec<ModelPick>,
    answers: BTreeMap<GateId, OptionId>,
    /// Asking at every gate hides the answers and sends none, and keeps them for when it is off.
    asks_at_every_gate: bool,
    limit: OwnLimit,
}

impl Setup {
    /// Whether a request carries something [`Remedy::ClearModelsAndDecisions`] drops.
    fn chooses(&self) -> bool {
        !self.models.is_empty() || !self.answers.is_empty() || self.asks_at_every_gate
    }
}

/// The model picker while it is open.
#[derive(Debug, Clone, Default)]
struct Picking {
    /// The row whose models are on screen, or `None` for the rows.
    at: Option<Sessions>,
    picker: OpenPicker,
    /// The effort each row had when the models came on screen. A model keeps it, and never the one
    /// that came with a model the person passed over.
    efforts: BTreeMap<Sessions, String>,
    /// The model last taken here.
    taken: Option<ModelRef>,
}

/// The last question sent.
#[derive(Debug, Clone)]
struct Asked {
    question: Question,
    run: RunRequest,
    /// Sent by [`Remedy::CheckAgain`].
    again: bool,
}

/// What the daemon last said, and the request it said it of.
#[derive(Debug, Clone)]
struct Answer {
    run: RunRequest,
    report: PreflightReport,
    /// The issues the report before it also had, when the person asked to check again.
    confirmed: Vec<PreflightIssue>,
}

/// Where the last start stands.
#[derive(Debug, Clone)]
enum Start {
    /// None is in flight, and nothing the screen paints is about the last one.
    Ready,
    /// A correction asked which commit it starts from, and goes out on the answer.
    Asking(RunRequest),
    /// The request as the screen holds it. The one sent can name a commit where this has a branch.
    InFlight(RunRequest),
    /// It was not sent: this field needs a value.
    Unfilled(Field),
    /// The daemon answered it with an error that carries no report.
    Failed {
        run: RunRequest,
        error: ProtocolError,
        /// True when the error answered `run.start`, false when it answered preflight.
        from_start: bool,
    },
}

impl NewRun {
    /// The screen of `target` with nothing picked.
    #[must_use]
    pub fn new(target: Target) -> Self {
        Self::of(
            target,
            Subject::Draft {
                picked: None,
                sent: None,
            },
            String::new(),
        )
    }

    /// The screen that follows `earlier`: a correction of a run that stopped, which starts from
    /// its request, or the next request after one that finished. `sends_as` names it to the
    /// daemon, so a start sent again cannot start two runs.
    #[must_use]
    pub fn following(target: Target, earlier: &RunView, sends_as: String) -> Self {
        let finished = earlier.status == RunStatus::Finished;
        let delivered = finished && earlier.outcome != Some(RunOutcome::NoChanges);
        let followed = Followed {
            run: earlier.id.clone(),
            workflow: earlier.workflow.clone(),
            stopped_at: (!finished).then(|| earlier.base_sha.clone()),
            branch: earlier.branch.clone(),
            includes: if delivered {
                Some(earlier.id.clone())
            } else {
                (earlier.follows.as_ref()).and_then(|follows| follows.includes.clone())
            },
            told: false,
            repository: (earlier.target.as_ref()).map(|target| target.repository_id.clone()),
            sends_as,
            sent: Vec::new(),
        };
        let request = earlier.request.as_deref().filter(|_| !finished);
        let text = request.unwrap_or_default().trim().to_string();
        Self::of(target, Subject::Next(followed), text)
    }

    fn of(target: Target, subject: Subject, text: String) -> Self {
        Self {
            target,
            subject,
            project: None,
            workflows: None,
            recent: Vec::new(),
            text,
            starts_from: None,
            uncommitted: false,
            setups: BTreeMap::new(),
            typing: None,
            text_open: false,
            lists: ModelLists::default(),
            picking: None,
            used: None,
            reading_usage: None,
            open: false,
            questions: 0,
            before_the_lists: 0,
            asked: None,
            answer: None,
            start: Start::Ready,
        }
    }

    // What a person does.

    /// Takes one step of a person. While a start is in flight a step changes nothing held, so
    /// the answer that lands is about what the screen shows.
    pub fn act(&mut self, action: Action) -> Reaction {
        match action {
            Action::Open => self.open = true,
            Action::Leave => self.open = false,
            _ => {}
        }
        if self.is_starting() {
            return Reaction::default();
        }
        if !matches!(action, Action::Type { .. }) {
            self.hold_typed();
        }
        let in_picker = matches!(
            action,
            Action::Models(_) | Action::Type { .. } | Action::LeaveField
        );
        if !in_picker {
            self.picking = None;
        }
        let reads = match action {
            Action::Open => self.lists.opened().map(list_models),
            Action::OpenLimit => self.read_usage(),
            _ => None,
        };
        let focus = match action {
            Action::Type { field, text } => {
                self.type_text(field, text);
                return Reaction::default();
            }
            Action::Start => return self.send_start(),
            Action::Take(remedy) => {
                let reaction = self.take(remedy);
                self.invalidate_stale_draft_key();
                return reaction;
            }
            Action::Models(ModelsAction::Close) => {
                self.picking = None;
                None
            }
            Action::Models(action) => {
                let send = self.pick(action).map(list_models).into_iter().collect();
                self.invalidate_stale_draft_key();
                return Reaction { send, focus: None };
            }
            Action::Open => self.first_to_write(),
            // Nobody waits for the last answer, and coming back asks again: what stopped the
            // start may be repaired in the place the person went to.
            Action::Leave => {
                self.asked = None;
                None
            }
            Action::LeaveField | Action::OpenLimit => None,
            Action::OpenText => {
                self.text_open = true;
                self.first_to_write()
            }
            Action::Choose { input, value } => {
                self.hold(&Field::Input(input), &value);
                None
            }
            Action::PickWorkflow(name) => self.pick_workflow(name),
            Action::PickRecent(run) => {
                self.text = run.request;
                self.pick_workflow(run.workflow)
            }
            Action::Decide { gate, answer } => {
                self.decide(&gate, answer.as_deref());
                None
            }
            Action::AskAtEveryGate(on) => {
                if let Some(setup) = self.setup_mut() {
                    setup.asks_at_every_gate = on;
                }
                None
            }
            Action::StartFrom(branch) => {
                let own = self.starts_unasked_from().as_deref() == Some(branch.as_str());
                self.starts_from = (!own).then_some(branch);
                None
            }
            Action::IncludeUncommitted(on) => {
                self.uncommitted = on;
                None
            }
        };
        self.invalidate_stale_draft_key();
        Reaction {
            send: self.ask().chain(reads).collect(),
            focus,
        }
    }

    /// Editing the request and then undoing the edit still asks for a new run.
    fn invalidate_stale_draft_key(&mut self) {
        let Subject::Draft {
            sent: Some(start), ..
        } = &self.subject
        else {
            return;
        };
        if self.request().as_ref() != Some(&start.request) {
            if let Subject::Draft { sent, .. } = &mut self.subject {
                *sent = None;
            }
        }
    }

    fn type_text(&mut self, field: Field, text: String) {
        if self.typing.as_ref().is_some_and(|(at, _)| *at != field) {
            self.hold_typed();
        }
        self.typing = Some((field, text));
    }

    fn hold_typed(&mut self) {
        if let Some((field, text)) = self.typing.take() {
            self.hold(&field, &text);
        }
    }

    fn hold(&mut self, field: &Field, text: &str) {
        let name = match field {
            Field::Text => {
                self.text = text.trim().to_string();
                return;
            }
            Field::Input(name) => name,
            Field::Limit(measure) => {
                // Going through a field is no choice of what it shows.
                let text = text.trim();
                if text != self.limit_text(*measure) {
                    if let Some(setup) = self.setup_mut() {
                        setup.limit.write(*measure, text);
                    }
                }
                return;
            }
        };
        let Some(held) = self
            .input(name)
            .map(|input| input.held(text).map(str::to_string))
        else {
            return;
        };
        let Some(setup) = self.setup_mut() else {
            return;
        };
        match held {
            Some(text) => setup.inputs.insert(name.clone(), text),
            None => setup.inputs.remove(name),
        };
    }

    fn pick_workflow(&mut self, name: String) -> Option<Focus> {
        let offered = self.offers(&name);
        match &mut self.subject {
            Subject::Draft { picked, .. } if offered => *picked = Some(name),
            Subject::Draft { .. } | Subject::Next(_) => return None,
        }
        self.start = Start::Ready;
        self.text_open = false;
        self.first_to_write()
    }

    /// Takes a step inside the model picker. Returns the question about the lists to send.
    fn pick(&mut self, action: ModelsAction) -> Option<Refresh> {
        match action {
            ModelsAction::Open => {
                if !self.rows().is_empty() {
                    self.go_to(None);
                }
            }
            ModelsAction::Enter(sessions) => {
                if self.picking.is_some() {
                    self.go_to(Some(sessions));
                }
            }
            ModelsAction::Back => {
                if self.picking.is_some() {
                    self.go_to(None);
                }
            }
            ModelsAction::ChooseByStep => self.choose_by_step(),
            ModelsAction::BackToDefaults => {
                if self.picking.is_some() {
                    if let Some(setup) = self.setup_mut() {
                        setup.picked.clear();
                        setup.by_step.clear();
                        setup.models.clear();
                    }
                    self.go_to(None);
                }
            }
            ModelsAction::Close => self.picking = None,
            ModelsAction::Picker(action) => return self.pick_in_list(action),
        }
        None
    }

    /// Shows the models of `sessions`, or the rows when it is `None`. A run with one row has no
    /// list of them.
    fn go_to(&mut self, sessions: Option<Sessions>) {
        self.picking = Some(Picking {
            at: sessions,
            picker: OpenPicker::default(),
            efforts: self.efforts(),
            taken: None,
        });
        let effort = self.at().and_then(|at| {
            let rows = self.covered(&at);
            let asked = rows
                .first()
                .and_then(|row| self.asked_effort(row.agent_profile));
            let asked = asked.filter(|_| at != Sessions::All).map(str::to_string);
            self.shared(&rows).and_then(|model| model.effort).or(asked)
        });
        if let Some(picking) = &mut self.picking {
            picking.picker.wanted = effort;
        }
    }

    /// The row whose models are on screen: the one the person went into, while a report has it, or
    /// the only one there is.
    fn at(&self) -> Option<Sessions> {
        let picking = self.picking.as_ref()?;
        let rows = self.rows();
        if let [only] = rows.as_slice() {
            return Some(only.sessions.clone());
        }
        let is_there =
            |at: &&Sessions| **at == Sessions::All || rows.iter().any(|row| row.sessions == **at);
        picking.at.as_ref().filter(is_there).cloned()
    }

    fn efforts(&self) -> BTreeMap<Sessions, String> {
        let rows = self.rows();
        let efforts = rows.iter().filter_map(|row| {
            let effort = self.model_of(row)?.effort?;
            Some((row.sessions.clone(), effort))
        });
        efforts.collect()
    }

    fn choose_by_step(&mut self) {
        let Some(Sessions::OfRole(role)) = self.at() else {
            return;
        };
        let steps = self.step_rows(&role);
        if steps.len() < 2 {
            return;
        }
        self.split(&role, steps);
        self.go_to(None);
    }

    /// Gives each of `steps` a row of its own, with the model their row had.
    fn split(&mut self, role: &AgentName, steps: Vec<Sessions>) {
        if let Some(setup) = self.setup_mut() {
            setup.by_step.insert(role.clone());
            let shared = setup.picked.remove(&Sessions::OfRole(role.clone()));
            for step in steps {
                if let Some(model) = shared.clone() {
                    setup.picked.insert(step, model);
                }
            }
        }
        self.write_models();
    }

    /// The rows the one of `role` splits into. Empty when it has no row of its own.
    fn step_rows(&self, role: &AgentName) -> Vec<Sessions> {
        let own = Sessions::OfRole(role.clone());
        let rows = self.rows();
        let row = rows.iter().find(|row| row.sessions == own);
        row.into_iter()
            .flat_map(|row| &row.seats)
            .map(|seated| Sessions::OfStep {
                step: seated.step.path.clone(),
                role: role.clone(),
            })
            .collect()
    }

    fn pick_in_list(&mut self, action: PickerAction) -> Option<Refresh> {
        let at = self.at()?;
        match action {
            PickerAction::Search(text) => self.picking.as_mut()?.picker.search(text),
            PickerAction::FoldOlder(provider) => {
                self.picking.as_mut()?.picker.fold_older(&provider);
            }
            PickerAction::LookForNew => return self.lists.look_for_new(),
            action => {
                // Where a step lands does not depend on how long ago a list came.
                let offer = self.offer(&at, Timestamp(0));
                match self.picking.as_ref()?.picker.taken(action, &offer)? {
                    Taken::Model(model) => self.take_model(&at, &model),
                    Taken::Effort(effort) => self.take_effort(&at, &effort),
                }
            }
        }
        None
    }

    /// Gives `model` to the rows `at` covers where it can launch, each at the effort the person
    /// wants, or at its own when they asked for none. Picking the default of a row again brings
    /// back its effort too.
    fn take_model(&mut self, at: &Sessions, model: &ModelRef) {
        let Some(picking) = &self.picking else {
            return;
        };
        let mut wanted = picking.picker.wanted.clone();
        let mut note = None;
        let mut held = Vec::new();
        for row in self.covered(at) {
            let own = self.own_model(row.agent_profile);
            let own = own.filter(|own| own.model == *model && *at != Sessions::All);
            if let Some(own) = own {
                if self.model_of(&row).is_none_or(|now| now.model != *model) {
                    wanted = (own.effort.clone())
                        .or_else(|| self.asked_effort(row.agent_profile).map(str::to_string));
                    held.push((row.sessions.clone(), own));
                }
                continue;
            }
            if *at == Sessions::All && !self.launches_all(&row, model) {
                continue;
            }
            let effort = wanted
                .as_deref()
                .or_else(|| picking.efforts.get(&row.sessions).map(String::as_str))
                .or_else(|| self.asked_effort(row.agent_profile));
            if let Some(fit) = self.lists.fit(model, effort) {
                note = note.or(fit.note);
                held.push((row.sessions.clone(), fit.choice));
            }
        }
        self.hold_models(held);
        if let Some(picking) = &mut self.picking {
            picking.picker.wanted = wanted;
            picking.picker.note = note;
            picking.taken = Some(model.clone());
        }
    }

    /// Gives `effort` to the rows `at` covers that have the picked model.
    fn take_effort(&mut self, at: &Sessions, effort: &str) {
        let rows = self.covered(at);
        let picked = self.picked_in(at).map(|choice| choice.model);
        let mut held = Vec::new();
        for row in rows {
            let model = self.model_of(&row);
            let Some(model) = model.filter(|model| Some(&model.model) == picked.as_ref()) else {
                continue;
            };
            let levels = self.lists.levels(&model.model);
            if levels.is_some_and(|levels| levels.all.iter().any(|level| level == effort)) {
                let effort = Some(effort.to_string());
                held.push((row.sessions.clone(), ModelChoice { effort, ..model }));
            }
        }
        self.hold_models(held);
        if let Some(picking) = &mut self.picking {
            picking.picker.wanted = Some(effort.to_string());
            picking.picker.note = None;
        }
    }

    /// Holds the model of each row, and forgets the ones that are its default.
    fn hold_models(&mut self, models: Vec<(Sessions, ModelChoice)>) {
        let rows = self.rows();
        let own: Vec<bool> = models
            .iter()
            .map(|(sessions, model)| {
                let row = rows.iter().find(|row| row.sessions == *sessions);
                row.and_then(|row| self.own_model(row.agent_profile))
                    .as_ref()
                    == Some(model)
            })
            .collect();
        if let Some(setup) = self.setup_mut() {
            for ((sessions, model), own) in models.into_iter().zip(own) {
                if own {
                    setup.picked.remove(&sessions);
                } else {
                    setup.picked.insert(sessions, model);
                }
            }
        }
        self.write_models();
    }

    fn write_models(&mut self) {
        let models = self.request_models();
        if let Some(setup) = self.setup_mut() {
            setup.models = models;
        }
    }

    /// The models held as a request says them: one pick for each row whose model is not its
    /// default, or one for every step when they all have the same.
    fn request_models(&self) -> Vec<ModelPick> {
        let rows = self.rows();
        let (apart, together): (Vec<&Row<'_>>, Vec<&Row<'_>>) =
            rows.iter().partition(|row| row.keeps_apart());
        let mut picks: Vec<ModelPick> = Vec::new();
        match self.one_for_all(&together) {
            Some(pick) => picks.push(pick),
            None => picks.extend(together.iter().flat_map(|row| self.picks_of(row, &rows))),
        }
        picks.extend(apart.iter().flat_map(|row| self.picks_of(row, &rows)));
        picks
    }

    /// The pick that names neither step nor role, when it says what `together` have: every row
    /// but those of steps whose reviewers must differ, which that pick leaves alone.
    fn one_for_all(&self, together: &[&Row<'_>]) -> Option<ModelPick> {
        let models: Option<Vec<ModelChoice>> =
            together.iter().map(|row| self.model_of(row)).collect();
        let models = models.filter(|models| models.len() > 1)?;
        let (first, rest) = models.split_first()?;
        let same = rest.iter().all(|model| model.model == first.model);
        let changed = together.iter().any(|row| self.picked(row).is_some());
        if !same || !changed {
            return None;
        }
        let mut efforts = together
            .iter()
            .zip(&models)
            .map(|(row, model)| self.effort_to_ask(row.agent_profile, model));
        let effort = if efforts.all(|effort| effort.is_none()) {
            None
        } else if rest.iter().all(|model| model.effort == first.effort) {
            first.effort.clone()
        } else {
            return None;
        };
        Self::pick_for(None, None, first, effort)
    }

    /// The picks that say the model of `row`, or none when it is the default. A pick for a role
    /// reaches every session the workflow gives it, so while another row of the role keeps its
    /// default the pick names each session of this one.
    fn picks_of(&self, row: &Row<'_>, rows: &[Row<'_>]) -> Vec<ModelPick> {
        let Some(model) = self.picked(row) else {
            return Vec::new();
        };
        let effort = self.effort_to_ask(row.agent_profile, model);
        let pick = |step: Option<&NodePath>, role: &AgentName| {
            Self::pick_for(step.cloned(), Some(role.clone()), model, effort.clone())
        };
        let steps: BTreeSet<&NodePath> = row.seats.iter().map(|at| &at.step.path).collect();
        let reaches_another = rows.iter().any(|other| {
            other.sessions != row.sessions
                && other.requested == row.requested
                && self.picked(other).is_none()
                && (matches!(row.sessions, Sessions::OfRole(_))
                    || other.seats.iter().any(|at| steps.contains(&at.step.path)))
        });
        let picks: Vec<Option<ModelPick>> = match &row.sessions {
            Sessions::OfRole(role) if !reaches_another => vec![pick(None, role)],
            Sessions::OfStep { step, role } if !reaches_another => {
                vec![pick(Some(step), role)]
            }
            _ => row
                .seats
                .iter()
                .map(|at| pick(Some(&at.step.path), &at.seat.role))
                .collect(),
        };
        picks.into_iter().flatten().collect()
    }

    fn pick_for(
        step: Option<NodePath>,
        role: Option<AgentName>,
        choice: &ModelChoice,
        effort: Option<String>,
    ) -> Option<ModelPick> {
        Some(ModelPick {
            step,
            role,
            provider: Some(choice.model.provider.clone()),
            model: choice.model.id.clone()?,
            effort,
        })
    }

    /// The effort of `choice` when a pick has to say it: when the daemon would choose another by
    /// itself, which is the level `agent_profile` asks for if the model has it, else the model's own.
    fn effort_to_ask(&self, agent_profile: &AgentName, choice: &ModelChoice) -> Option<String> {
        let listed = self.lists.model(&choice.model);
        let by_itself = listed.map(|model| model.effort_for(self.asked_effort(agent_profile)));
        let same = by_itself.is_some_and(|effort| effort == choice.effort.as_deref());
        choice.effort.clone().filter(|_| !same)
    }

    fn decide(&mut self, gate: &str, answer: Option<&str>) {
        let offered = self.decisions().iter().any(|decision| {
            decision.gate == gate
                && answer.is_none_or(|id| decision.answers.iter().any(|a| a.id == id))
        });
        let (true, Ok(gate)) = (offered, GateId::parse(gate)) else {
            return;
        };
        let answer = answer.and_then(|id| OptionId::parse(id).ok());
        let Some(setup) = self.setup_mut().filter(|setup| !setup.asks_at_every_gate) else {
            return;
        };
        match answer {
            Some(answer) => setup.answers.insert(gate, answer),
            None => setup.answers.remove(&gate),
        };
    }

    fn take(&mut self, remedy: Remedy) -> Reaction {
        match remedy {
            Remedy::TryAgain => return self.send_start(),
            Remedy::CheckAgain => {
                // What changed outside may be what failed the last start too.
                if matches!(self.start, Start::Failed { .. }) {
                    self.start = Start::Ready;
                }
                let run = self.request();
                return Reaction {
                    send: run
                        .map(|run| self.question(run, true))
                        .into_iter()
                        .collect(),
                    focus: None,
                };
            }
            Remedy::UseModel(model) => self.use_model(&model),
            Remedy::RepeatCommit => {
                if let Some(base_sha) = self.base_of_the_stopped_run() {
                    self.starts_from = Some(base_sha.to_string());
                }
                return self.send_start();
            }
            Remedy::ClearModelsAndDecisions => {
                if let Some(setup) = self.setup_mut() {
                    *setup = Setup {
                        inputs: std::mem::take(&mut setup.inputs),
                        limit: std::mem::take(&mut setup.limit),
                        ..Setup::default()
                    };
                }
            }
        }
        Reaction {
            send: self.ask().collect(),
            focus: self.first_to_write(),
        }
    }

    /// Gives `model` to every step whose own cannot launch, and to no other: a row stopped in some
    /// of its steps alone is split first.
    fn use_model(&mut self, model: &ModelChoice) {
        let split: Vec<(AgentName, Vec<Sessions>)> = self
            .rows()
            .iter()
            .filter(|row| {
                let stopped = row
                    .seats
                    .iter()
                    .filter(|at| self.stop_at(row, at).is_some());
                (1..row.seats.len()).contains(&stopped.count())
            })
            .map(|row| (row.requested.clone(), self.step_rows(row.requested)))
            .collect();
        for (role, steps) in split {
            self.split(&role, steps);
        }
        let held = self
            .rows()
            .iter()
            .filter(|row| self.stop_of(row).is_some())
            .map(|row| {
                let asked = self.asked_effort(row.agent_profile);
                let fit = self
                    .lists
                    .model(&model.model)
                    .and(self.lists.fit(&model.model, asked));
                let fit = fit.map_or_else(|| model.clone(), |fit| fit.choice);
                (row.sessions.clone(), fit)
            })
            .collect();
        self.hold_models(held);
    }

    /// Sends the start, or says why there is nothing to send yet. A correction asks first: only
    /// an answer says whether its commit holds the fix, and an earlier one may be old.
    fn send_start(&mut self) -> Reaction {
        let Some(run) = self.request() else {
            return Reaction {
                send: Vec::new(),
                focus: self.first_way_out(),
            };
        };
        if self.first_unfilled().is_none() && self.stopped_commit().is_some() {
            self.start = Start::Asking(run.clone());
            return Reaction {
                send: vec![self.question(run, false)],
                focus: None,
            };
        }
        self.start_or_stop(run)
    }

    /// Sends the start of `run`, unless what the screen knows stops it. A start that stops here
    /// leaves the field the person was in, so it asks about a text it took from it.
    fn start_or_stop(&mut self, run: RunRequest) -> Reaction {
        self.start = Start::Ready;
        let stop = match self.first_unfilled() {
            Some(field) => {
                self.start = Start::Unfilled(field.clone());
                Some(Focus::Field(field))
            }
            None if self.follows_elsewhere() => {
                Some(Focus::WayOut(WayOut::Here(Remedy::CheckAgain)))
            }
            None => self
                .starts_from_the_stopped_commit()
                .then_some(Focus::WayOut(WayOut::Here(Remedy::RepeatCommit))),
        };
        if stop.is_some() || self.starts_from_no_commit() {
            return Reaction {
                send: self.ask().collect(),
                focus: stop,
            };
        }
        let idempotency_key = Some(self.subject.key_for(&run));
        // The branch can move before the daemon has the start, so a correction names the commit it
        // checked.
        let base = match (self.stopped_commit(), self.last_answer()) {
            (Some(_), Some(answer)) => answer.report.base_sha.clone(),
            _ => run.base.clone(),
        };
        self.start = Start::InFlight(run.clone());
        Reaction {
            send: vec![Call::Start(Box::new(RunStartParams {
                follows: self.followed().map(|earlier| earlier.run.clone()),
                run: RunRequest {
                    base,
                    idempotency_key,
                    ..run
                },
                return_after_commit: true,
            }))],
            focus: None,
        }
    }

    // What the daemon answers.

    /// The project the screen starts runs in, from `project.get`.
    pub fn project_read(&mut self, project: ProjectView) {
        self.project = Some(project);
    }

    /// The workflows on offer, from `workflow.list`. A list that still offers the workflow on
    /// screen keeps it there, whatever its order.
    pub fn workflows_listed(&mut self, workflows: Vec<WorkflowSummaryView>) -> Reaction {
        let on_screen = self.workflow().map(str::to_string);
        let stays = on_screen
            .as_ref()
            .is_some_and(|name| workflows.iter().any(|workflow| workflow.name == *name));
        if !stays && !self.is_starting() {
            self.hold_typed();
        }
        self.workflows = Some(workflows);
        if let (true, Subject::Draft { picked, .. }) = (stays, &mut self.subject) {
            picked.clone_from(&on_screen);
        }
        self.invalidate_stale_draft_key();
        if self.is_starting() {
            return Reaction::default();
        }
        let moved = self.open && self.workflow() != on_screen.as_deref();
        Reaction {
            send: self.ask().collect(),
            focus: moved.then(|| self.first_to_write()).flatten(),
        }
    }

    /// The lists of models that answer the [`Call::ListModels`] sent with `refresh`. The daemon
    /// may now know the version of an agent profile of this run that the last report did not, so it is
    /// asked again. A report still on its way is compared with them when it lands.
    pub fn models_listed(&mut self, refresh: Refresh, lists: Vec<ProviderModelsView>) -> Reaction {
        let next = self.lists.listed(refresh, lists).map(list_models);
        self.before_the_lists = self.questions;
        Reaction {
            send: self.ask_if_behind().into_iter().chain(next).collect(),
            focus: None,
        }
    }

    /// The [`Call::ListModels`] sent with `refresh` got an error. The picker keeps what it has.
    pub fn models_unlisted(&mut self, refresh: Refresh) {
        self.lists.unanswered(refresh);
    }

    /// The question once more, when the last report is behind the lists.
    fn ask_if_behind(&mut self) -> Option<Call> {
        let ask = self.open && !self.is_starting() && self.report_is_behind();
        let run = self.request().filter(|_| ask)?;
        Some(self.question(run, false))
    }

    /// Whether the lists say another version than the last report for an agent profile this run uses.
    fn report_is_behind(&self) -> bool {
        let rows = self.rows();
        let mut used = rows
            .iter()
            .filter_map(|row| self.declared(row.agent_profile));
        used.any(|agent_profile| {
            let today = (self.lists.of(&agent_profile.provider))
                .and_then(|list| stands_for_today(&agent_profile.rule, list));
            let reported = agent_profile.model.as_ref().map(|model| model.id.as_str());
            today.is_some_and(|today| reported != Some(today.id.as_str()))
        })
    }

    /// The project's runs, from `run.list`, in any order.
    pub fn runs_listed(&mut self, runs: &[RunView]) {
        let mut newest: Vec<&RunView> = runs.iter().collect();
        newest.sort_by(|a, b| b.id.cmp(&a.id));
        self.recent.clear();
        for run in newest {
            let recent = RecentRun {
                request: run.request.as_deref().unwrap_or_default().trim().into(),
                workflow: run.workflow.clone(),
            };
            if !recent.request.is_empty() && !self.recent.contains(&recent) {
                self.recent.push(recent);
            }
        }
    }

    /// The report that answers `question`. One that answers an older question changes nothing.
    /// One asked for before the last lists of models arrived, and behind them, is asked for once
    /// more. The next is taken as it comes, so a version the daemon does not give is no reason to
    /// ask for ever.
    pub fn checked(&mut self, question: Question, report: PreflightReport) -> Reaction {
        let Some(asked) = self.asked.as_ref().filter(|a| a.question == question) else {
            return Reaction::default();
        };
        let before = self.answer.take().filter(|_| asked.again);
        let confirmed = before
            .into_iter()
            .flat_map(|answer| answer.report.issues)
            .filter(|issue| report.issues.contains(issue))
            .collect();
        let run = asked.run.clone();
        self.learn_where_it_starts(&run, &report);
        self.answer = Some(Answer {
            run,
            report,
            confirmed,
        });
        if let Start::Asking(run) = &self.start {
            return self.start_or_stop(run.clone());
        }
        let was_before = question.0 <= self.before_the_lists;
        let again = was_before.then(|| self.ask_if_behind()).flatten();
        Reaction {
            send: again.into_iter().collect(),
            focus: None,
        }
    }

    /// `question` was not sent, so the next step asks again.
    pub fn check_withheld(&mut self, question: Question) {
        self.asked.take_if(|asked| asked.question == question);
    }

    /// `question` got an error and no report. The screen says it only of a start that waited for
    /// the answer. Any other start needs no report and says its own errors, and the next step asks
    /// again.
    pub fn check_failed(&mut self, question: Question, error: ProtocolError) -> Reaction {
        let last = self.asked.take_if(|asked| asked.question == question);
        let (Some(_), Start::Asking(run)) = (last, &self.start) else {
            return Reaction::default();
        };
        self.start = Start::Failed {
            run: run.clone(),
            error,
            from_start: false,
        };
        Reaction {
            send: Vec::new(),
            focus: self.first_way_out(),
        }
    }

    /// What of `warnings`, which the answer to a start carries, the screen has not said. The page
    /// of the run says those.
    #[must_use]
    pub fn not_shown(&self, mut warnings: Vec<String>) -> Vec<String> {
        let shown = self.report().map_or(&[][..], |report| &report.warnings);
        warnings.retain(|warning| !shown.contains(warning));
        warnings
    }

    /// The run exists: the screen gives way to it and forgets what the run took. The other
    /// workflows keep their setup.
    pub fn started(&mut self) {
        let Start::InFlight(run) = &self.start else {
            return;
        };
        self.setups.remove(&run.workflow);
        if let Subject::Draft { sent, .. } = &mut self.subject {
            *sent = None;
        }
        self.start = Start::Ready;
        self.text.clear();
        self.text_open = false;
        self.starts_from = None;
        self.uncommitted = false;
        self.asked = None;
        self.open = false;
        if let Some(answer) = &mut self.answer {
            answer.report.issues.clear();
        }
    }

    /// The daemon did not start the run. A refusal carries the report that judged it, which
    /// becomes the last answer; any other error is painted in its own words.
    pub fn start_failed(&mut self, error: ProtocolError) -> Reaction {
        let Start::InFlight(run) = std::mem::replace(&mut self.start, Start::Ready) else {
            return Reaction::default();
        };
        let Some(report) = PreflightReport::of_refusal(&error) else {
            self.start = Start::Failed {
                run,
                error,
                from_start: true,
            };
            return Reaction {
                send: Vec::new(),
                focus: self.first_way_out(),
            };
        };
        // A check still in flight judged less than this refusal: its answer is not waited for.
        // A screen nobody is on takes it as unasked, so coming back asks again.
        let question = self.next_question();
        self.asked = self.open.then(|| Asked {
            question,
            run: run.clone(),
            again: false,
        });
        self.learn_where_it_starts(&run, &report);
        self.answer = Some(Answer {
            run,
            report,
            confirmed: Vec::new(),
        });
        let named = self.issues().into_iter().find_map(|i| self.field_named(i));
        Reaction {
            send: Vec::new(),
            focus: named.map(Focus::Field).or_else(|| self.first_way_out()),
        }
    }

    // What it holds and asks.

    /// Whether the person is on the screen.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Whether a start is on its way, which holds the screen still.
    #[must_use]
    pub const fn is_starting(&self) -> bool {
        matches!(self.start, Start::Asking(_) | Start::InFlight(_))
    }

    /// The name of the workflow the screen starts, or `None` while none is offered.
    #[must_use]
    pub fn workflow(&self) -> Option<&str> {
        match &self.subject {
            Subject::Next(earlier) => Some(&earlier.workflow),
            Subject::Draft { picked, .. } => {
                let offered = self.workflows.as_ref()?;
                let picked = picked.as_deref().filter(|name| self.offers(name));
                picked.or_else(|| offered.first().map(|workflow| workflow.name.as_str()))
            }
        }
    }

    /// Whether nobody said yet which workflows there are, so there is none to start. A run that
    /// follows another knows its own.
    #[must_use]
    pub const fn awaits_workflows(&self) -> bool {
        matches!(self.subject, Subject::Draft { .. }) && self.workflows.is_none()
    }

    /// The last report about the workflow on screen, for what its details list.
    #[must_use]
    pub fn report(&self) -> Option<&PreflightReport> {
        self.last_answer().map(|answer| &answer.report)
    }

    fn last_answer(&self) -> Option<&Answer> {
        let workflow = self.workflow()?;
        self.answer
            .as_ref()
            .filter(|answer| answer.run.workflow == workflow)
    }

    /// Everything held, as a request. The text still being typed is not in it.
    fn request(&self) -> Option<RunRequest> {
        let setup = self.setup().cloned().unwrap_or_default();
        Some(RunRequest {
            workspace: self.target.workspace.clone(),
            project: self.target.project.clone(),
            workflow: self.workflow()?.to_string(),
            request: (!self.text.is_empty()).then(|| self.text.clone()),
            inputs: setup.inputs,
            gates: if setup.asks_at_every_gate {
                BTreeMap::new()
            } else {
                setup.answers
            },
            ask_always: setup.asks_at_every_gate,
            base: self.starts_from.clone(),
            with_changes: self.uncommitted,
            agent_profiles: BTreeMap::new(),
            models: setup.models,
            limit: setup.limit.written(),
            work_item: None,
            idempotency_key: None,
        })
    }

    /// The question about what is held, unless nobody is on the screen or it is the last asked.
    fn ask(&mut self) -> std::option::IntoIter<Call> {
        let run = self.request().filter(|_| self.open);
        let run = run.filter(|run| self.asked.as_ref().is_none_or(|asked| asked.run != *run));
        run.map(|run| self.question(run, false)).into_iter()
    }

    fn question(&mut self, run: RunRequest, again: bool) -> Call {
        let question = self.next_question();
        self.asked = Some(Asked {
            question,
            run: run.clone(),
            again,
        });
        Call::Preflight {
            question,
            params: Box::new(RunPreflightParams {
                follows: self.followed().map(|earlier| earlier.run.clone()),
                run,
                mode: PreflightMode::Readiness,
            }),
        }
    }

    fn next_question(&mut self) -> Question {
        self.questions += 1;
        Question(self.questions)
    }

    fn setup(&self) -> Option<&Setup> {
        self.setups.get(self.workflow()?)
    }

    fn setup_mut(&mut self) -> Option<&mut Setup> {
        let workflow = self.workflow()?.to_string();
        Some(self.setups.entry(workflow).or_default())
    }

    fn offers(&self, workflow: &str) -> bool {
        self.workflows
            .iter()
            .flatten()
            .any(|offered| offered.name == workflow)
    }

    /// The inputs the workflow declares, or `None` while nothing says them. A report reads the
    /// workflow as it is, so its inputs win over a list that may be older.
    fn inputs(&self) -> Option<&[WorkflowInputView]> {
        let reported = self
            .report()
            .map(|report| report.inputs.as_slice())
            .filter(|inputs| !inputs.is_empty());
        reported.or_else(|| self.listed().map(|workflow| workflow.inputs.as_slice()))
    }

    /// The workflow as the list gives it.
    fn listed(&self) -> Option<&WorkflowSummaryView> {
        let workflow = self.workflow()?;
        let mut offered = self.workflows.iter().flatten();
        offered.find(|summary| summary.name == workflow)
    }

    fn input(&self, name: &str) -> Option<&WorkflowInputView> {
        self.inputs()?.iter().find(|input| input.name == name)
    }

    /// The inputs that are not the text, in declaration order: the ones the box asks for when
    /// `needed`, else the options.
    fn own_inputs(&self, needed: bool) -> impl Iterator<Item = &WorkflowInputView> {
        self.inputs()
            .unwrap_or_default()
            .iter()
            .filter(move |input| !input.is_request && input.needs_value() == needed)
    }

    fn takes_request(&self) -> bool {
        self.inputs()
            .is_none_or(|inputs| inputs.iter().any(|input| input.is_request))
    }

    /// What `field` holds, the text still being typed included.
    fn held(&self, field: &Field) -> Option<&str> {
        let typed = self.typed(field);
        match field {
            Field::Text => Some(typed.unwrap_or(&self.text).trim()).filter(|text| !text.is_empty()),
            Field::Input(name) => match typed {
                Some(text) => self.input(name)?.held(text),
                None => self.setup()?.inputs.get(name).map(String::as_str),
            },
            Field::Limit(measure) => {
                let held = typed.map(str::trim);
                let held = held.or_else(|| self.setup()?.limit.text(*measure));
                held.filter(|text| !text.is_empty())
            }
        }
    }

    fn typed(&self, field: &Field) -> Option<&str> {
        self.typing
            .as_ref()
            .filter(|(at, _)| at == field)
            .map(|(_, text)| text.as_str())
    }

    /// The first field, in declaration order, that needs a value and holds none.
    fn first_unfilled(&self) -> Option<Field> {
        self.inputs()?
            .iter()
            .filter(|input| input.needs_value())
            .map(field_of)
            .find(|field| self.held(field).is_none())
    }

    /// Where a person starts writing, when the workflow asks for something or they wrote a text.
    fn first_to_write(&self) -> Option<Focus> {
        let field = match self.text_box() {
            BoxText::Shown(_) => Field::Text,
            BoxText::Offered(_) => field_of(self.own_inputs(true).next()?),
        };
        Some(Focus::Field(field))
    }

    fn first_way_out(&self) -> Option<Focus> {
        let way_out = self.notice()?.ways_out.into_iter().next()?;
        Some(Focus::WayOut(way_out))
    }

    /// The issues of the last report that still speak of what is held: when the part of the
    /// request an issue is about changed since, nothing judged the change yet.
    fn issues(&self) -> Vec<&PreflightIssue> {
        let (Some(answer), Some(run)) = (self.last_answer(), self.request()) else {
            return Vec::new();
        };
        let judged = &answer.run;
        let stands = |issue: &&PreflightIssue| match &issue.kind {
            PreflightIssueKind::InputMissing { input }
            | PreflightIssueKind::InputInvalid { input, .. } => match self.field_named(issue) {
                Some(Field::Text) => judged.request.as_deref() == self.held(&Field::Text),
                Some(field) => judged.inputs.get(input).map(String::as_str) == self.held(&field),
                None => true,
            },
            PreflightIssueKind::Provider { .. }
            | PreflightIssueKind::MissingAgentProfiles { .. }
            | PreflightIssueKind::PolicyDenied { .. }
            | PreflightIssueKind::GatewayUnavailable { .. } => judged.models == run.models,
            PreflightIssueKind::OverrideInvalid { .. } => {
                judged.models == run.models && judged.gates == run.gates
            }
            PreflightIssueKind::LimitInvalid { measure } => self.judged_limit(answer, *measure),
            PreflightIssueKind::BaseRefInvalid => judged.base == run.base,
            PreflightIssueKind::ProjectNotInitialized
            | PreflightIssueKind::ConfigInvalid { .. }
            | PreflightIssueKind::MissingCommands { .. }
            | PreflightIssueKind::WorkflowNotFound { .. }
            | PreflightIssueKind::WorkflowInvalid { .. }
            | PreflightIssueKind::ParallelRunsCap { .. } => true,
        };
        answer.report.issues.iter().filter(stands).collect()
    }

    /// The field an issue names; `None` for one about anything else, and for an input the screen
    /// has no field for.
    fn field_named(&self, issue: &PreflightIssue) -> Option<Field> {
        match &issue.kind {
            PreflightIssueKind::InputMissing { input }
            | PreflightIssueKind::InputInvalid { input, .. } => self.input(input).map(field_of),
            PreflightIssueKind::LimitInvalid { measure } => Some(Field::Limit(*measure)),
            PreflightIssueKind::ProjectNotInitialized
            | PreflightIssueKind::ConfigInvalid { .. }
            | PreflightIssueKind::MissingAgentProfiles { .. }
            | PreflightIssueKind::MissingCommands { .. }
            | PreflightIssueKind::Provider { .. }
            | PreflightIssueKind::WorkflowNotFound { .. }
            | PreflightIssueKind::WorkflowInvalid { .. }
            | PreflightIssueKind::OverrideInvalid { .. }
            | PreflightIssueKind::PolicyDenied { .. }
            | PreflightIssueKind::ParallelRunsCap { .. }
            | PreflightIssueKind::BaseRefInvalid
            | PreflightIssueKind::GatewayUnavailable { .. } => None,
        }
    }

    const fn followed(&self) -> Option<&Followed> {
        match &self.subject {
            Subject::Next(earlier) => Some(earlier),
            Subject::Draft { .. } => None,
        }
    }

    /// Keeps what `report` says of where a run that follows another one starts, when `run`, the
    /// request it judged, left that to the daemon.
    fn learn_where_it_starts(&mut self, run: &RunRequest, report: &PreflightReport) {
        if let (None, Subject::Next(earlier)) = (&run.base, &mut self.subject) {
            earlier.told = report.follows.is_some();
            if let Some(follows) = &report.follows {
                earlier.includes.clone_from(&follows.includes);
            }
        }
    }

    /// Where people find the change to start from, unless the project's branch has it: the branch
    /// of the followed run, or the run that made it. One that is gone counts, so a person can
    /// leave it for a branch.
    fn change_to_start_from(&self) -> Option<String> {
        let earlier = self.followed()?;
        let by = earlier.includes.as_ref()?;
        let own_branch = earlier.branch.clone().filter(|_| *by == earlier.run);
        Some(own_branch.unwrap_or_else(|| format!("run {}", by.short_id())))
    }

    /// Where a request that names no branch starts, or `None` while no report says it.
    fn starts_unasked_from(&self) -> Option<String> {
        match self.change_to_start_from() {
            Some(change) => self.last_answer().map(|_| change),
            None => self.project.as_ref().map(|project| project.base.clone()),
        }
    }

    /// The commit the stopped run this one corrects started from.
    fn base_of_the_stopped_run(&self) -> Option<&str> {
        self.followed()?.stopped_at.as_deref()
    }

    /// Whether the person chose to start from the commit the stopped run started from.
    fn repeats_the_commit(&self) -> bool {
        let stopped = self.base_of_the_stopped_run();
        stopped.is_some() && self.starts_from.as_deref() == stopped
    }

    /// The commit a correction may not start from: the stopped run's own, unless the person chose
    /// to repeat it or brings what no commit has.
    fn stopped_commit(&self) -> Option<&str> {
        self.base_of_the_stopped_run()
            .filter(|_| !self.repeats_the_commit() && !self.uncommitted)
    }

    fn starts_from_the_stopped_commit(&self) -> bool {
        let (Some(stopped), Some(answer)) = (self.stopped_commit(), self.last_answer()) else {
            return false;
        };
        answer.run.base == self.starts_from && answer.report.base_sha.as_deref() == Some(stopped)
    }

    /// Whether a correction has no commit to compare with the stopped run's: its branch is gone.
    /// The branch can come back at that very commit, so the start does not leave it to the daemon.
    fn starts_from_no_commit(&self) -> bool {
        let answer = self.stopped_commit().and(self.last_answer());
        answer.is_some_and(|answer| answer.report.base_sha.is_none())
    }

    /// Whether the project holds another repository than the one the earlier run worked in: its
    /// name can be registered for a different one meanwhile. The daemon refuses that start.
    fn follows_elsewhere(&self) -> bool {
        let earlier = self.followed().and_then(|run| run.repository.as_ref());
        let target = self.report().and_then(|report| report.target.as_ref());
        match (earlier, target) {
            (Some(earlier), Some(target)) => target.repository_id != *earlier,
            _ => false,
        }
    }

    // The steps and their models.

    fn plan(&self) -> Option<&ExecutionPlan> {
        self.report().map(|report| &report.execution)
    }

    /// The agent profile `name` of the project, or `None` when its configuration declares none.
    fn declared(&self, name: &AgentName) -> Option<&ExecutionAgentProfile> {
        self.plan()?
            .agent_profiles
            .iter()
            .find(|agent_profile| agent_profile.name == *name)
    }

    fn provider(&self, id: &ProviderId) -> Option<&ExecutionProvider> {
        self.plan()?
            .providers
            .iter()
            .find(|provider| provider.id == *id)
    }

    fn cli_of(&self, provider: &ProviderId) -> Option<KnownCli> {
        let listed = self.lists.of(provider).map(|list| list.cli);
        listed.or_else(|| self.provider(provider).map(|known| known.cli))?
    }

    /// The model `agent_profile` has while nobody picks another, or `None` when nobody declares it.
    fn own_model(&self, agent_profile: &AgentName) -> Option<ModelChoice> {
        let agent_profile = self.declared(agent_profile)?;
        Some(match &agent_profile.model {
            Some(exact) => ModelChoice::from(exact),
            None => ModelChoice {
                model: ModelRef {
                    provider: agent_profile.provider.clone(),
                    id: None,
                },
                cli: self.cli_of(&agent_profile.provider),
                name: agent_profile.rule.clone(),
                effort: agent_profile.effort.clone(),
            },
        })
    }

    /// The provider and the name of the model that goes on when an agent profile whose list has `next`
    /// cannot. `None` for an agent profile nobody declares.
    fn goes_on<'s>(&'s self, next: &'s ExecutionFallback) -> Option<(&'s ProviderId, &'s str)> {
        let (provider, model, rule) = match next {
            ExecutionFallback::AgentProfile { name } => {
                let agent_profile = self.declared(name)?;
                (
                    &agent_profile.provider,
                    &agent_profile.model,
                    &agent_profile.rule,
                )
            }
            ExecutionFallback::Model {
                provider,
                model,
                rule,
                ..
            } => (provider, model, rule),
        };
        Some((provider, model.as_ref().map_or(rule, |model| &model.name)))
    }

    fn asked_effort(&self, agent_profile: &AgentName) -> Option<&str> {
        self.declared(agent_profile)?.effort.as_deref()
    }

    /// The model a person picked for `row`.
    fn picked(&self, row: &Row<'_>) -> Option<&ModelChoice> {
        self.setup()?.picked.get(&row.sessions)
    }

    /// The model `row` runs with. `None` when its agent profile is not declared and nobody picked one.
    fn model_of(&self, row: &Row<'_>) -> Option<ModelChoice> {
        let picked = self.picked(row).cloned();
        picked.or_else(|| self.own_model(row.agent_profile))
    }

    /// The sessions of the run as a person picks models for them: a row for each role, in the
    /// order the steps first use them, for all the steps that ask for it. The steps of a role the
    /// person split have a row each, in its place, and so has a step whose reviewers must differ
    /// when its role works in others too, since a model for all steps reaches only those. A step
    /// that takes several reviewers from one role gives each one after the first a row of its
    /// own, after the role's.
    fn rows(&self) -> Vec<Row<'_>> {
        let mut roles: Vec<(&AgentName, Vec<Seated<'_>>)> = Vec::new();
        let steps = self.plan().into_iter().flat_map(|plan| &plan.steps);
        for step in steps {
            for (at, seat) in step.seats.iter().enumerate() {
                let seated = Seated { step, seat, at };
                let same = |(role, _): &&mut (&AgentName, _)| *role == seat.requested();
                match roles.iter_mut().find(same) {
                    Some((_, seats)) => seats.push(seated),
                    None => roles.push((seat.requested(), vec![seated])),
                }
            }
        }
        let rows = roles.into_iter();
        rows.flat_map(|(role, seats)| self.rows_of(role, seats))
            .collect()
    }

    fn rows_of<'a>(&self, requested: &'a AgentName, seats: Vec<Seated<'a>>) -> Vec<Row<'a>> {
        let split = |setup: &Setup| setup.by_step.contains(requested);
        let by_step = self.setup().is_some_and(split);
        let (own, others): (Vec<_>, Vec<_>) =
            seats.into_iter().partition(Seated::is_first_of_its_role);
        let works = own.iter().any(|at| !at.must_differ());
        let mut rows: Vec<Row<'a>> = Vec::new();
        for at in own {
            let sessions = if by_step || works && at.must_differ() {
                Sessions::OfStep {
                    step: at.step.path.clone(),
                    role: requested.clone(),
                }
            } else {
                Sessions::OfRole(requested.clone())
            };
            match rows.iter_mut().find(|row| row.sessions == sessions) {
                Some(shared) => shared.seats.push(at),
                None => rows.push(Row::of(sessions, requested, at)),
            }
        }
        rows.extend(others.into_iter().map(|at| {
            let step = at.step.path.clone();
            let role = at.seat.role.clone();
            Row::of(Sessions::OfReviewer { step, role }, requested, at)
        }));
        rows
    }

    /// The rows a pick in `sessions` changes.
    fn covered(&self, sessions: &Sessions) -> Vec<Row<'_>> {
        let mut rows = self.rows();
        rows.retain(|row| match sessions {
            Sessions::All => !row.keeps_apart(),
            one => row.sessions == *one,
        });
        rows
    }

    /// The model all of `rows` have, at the effort they share.
    fn shared(&self, rows: &[Row<'_>]) -> Option<ModelChoice> {
        let models: Option<Vec<ModelChoice>> = rows.iter().map(|row| self.model_of(row)).collect();
        let models = models?;
        let (first, rest) = models.split_first()?;
        if rest.iter().any(|model| model.model != first.model) {
            return None;
        }
        let same = rest.iter().all(|model| model.effort == first.effort);
        Some(ModelChoice {
            effort: first.effort.clone().filter(|_| same),
            ..first.clone()
        })
    }

    /// The model picked in `at`: the one all its rows have, or the one last taken here while every
    /// row it launches in has it, since the others keep their own.
    fn picked_in(&self, at: &Sessions) -> Option<ModelChoice> {
        let mut rows = self.covered(at);
        self.shared(&rows).or_else(|| {
            let taken = self.picking.as_ref()?.taken.as_ref()?;
            rows.retain(|row| self.launches_all(row, taken));
            self.shared(&rows).filter(|shared| shared.model == *taken)
        })
    }

    /// Why the session `at` of `row` cannot start, in a few words. A picked model takes the place
    /// of the agent profile's and not of its fallbacks, which still have to launch.
    fn stop_at(&self, row: &Row<'_>, at: &Seated<'_>) -> Option<String> {
        let own = self
            .declared(row.agent_profile)
            .and_then(|agent_profile| agent_profile.cannot_launch_in(at.step));
        let Some(picked) = self.picked(row) else {
            return match self.declared(row.agent_profile) {
                Some(_) => own.map(words_of_stop),
                None => Some("Not declared".to_string()),
            };
        };
        let of_fallback = own.filter(|issue| issue.code == FALLBACK_CANNOT_LAUNCH);
        let provider = self.provider(&picked.model.provider);
        let of_provider = provider.and_then(|provider| provider.blocked.get(&at.step.loads));
        let stop = of_provider.or(of_fallback).map(words_of_stop);
        stop.or_else(|| (self.lists.refuses(&picked.model)).then(|| NOT_ALLOWED.to_string()))
    }

    /// Why a session of `row` cannot start.
    fn stop_of(&self, row: &Row<'_>) -> Option<String> {
        row.seats.iter().find_map(|at| self.stop_at(row, at))
    }

    /// Whether every session of `row` starts on `model`.
    fn launches_all(&self, row: &Row<'_>, model: &ModelRef) -> bool {
        let provider = self.provider(&model.provider);
        let stops = |at: &Seated<'_>| {
            provider.is_some_and(|provider| provider.blocked.contains_key(&at.step.loads))
        };
        !row.seats.iter().any(stops) && !self.lists.refuses(model)
    }

    /// The other reviewers of the steps of `row` whose models limit the ones it can take.
    fn others(&self, row: &Row<'_>) -> Vec<OtherReviewer> {
        let rows = self.rows();
        let mut others = Vec::new();
        for at in &row.seats {
            let Some(must_differ_in) = at.step.distinct else {
                continue;
            };
            let beside = rows.iter().filter(|other| other.sessions != row.sessions);
            for other in beside {
                let role = other
                    .seats
                    .iter()
                    .find(|seated| seated.step.path == at.step.path);
                if let (Some(seated), Some(model)) = (role, self.model_of(other)) {
                    others.push(OtherReviewer {
                        role: Some(seated.seat.role.clone()),
                        model,
                        must_differ_in,
                    });
                }
            }
        }
        others
    }

    /// Every provider of the run, and whether the sessions of `rows` start on it.
    fn providers_for(&self, rows: &[Row<'_>]) -> Vec<Provider> {
        let known = self.plan().into_iter().flat_map(|plan| &plan.providers);
        known
            .map(|provider| {
                let stop = |at: &Seated<'_>| provider.blocked.get(&at.step.loads);
                let first = rows.iter().flat_map(|row| &row.seats).find_map(stop);
                let starts_in = |row: &&Row<'_>| !row.seats.iter().any(|at| stop(at).is_some());
                let some = match rows {
                    [one] => one.seats.iter().any(|at| stop(at).is_none()),
                    several => several.iter().any(|row| starts_in(&row)),
                };
                Provider {
                    id: provider.id.clone(),
                    name: provider.name.clone(),
                    cli: provider.cli,
                    starts: match first {
                        None => Starts::Yes,
                        Some(_) if some && rows.len() > 1 => Starts::InSomeSteps,
                        Some(_) if some => Starts::No(NOT_IN_EVERY_STEP.to_string()),
                        Some(issue) => Starts::No(words_of_stop(issue)),
                    },
                    out_of_quota_at: provider.out_of_quota_at,
                }
            })
            .collect()
    }

    /// What the models of `at` are picked among.
    fn offer(&self, at: &Sessions, now: Timestamp) -> Offer<'_> {
        let rows = self.covered(at);
        let row = rows.first().filter(|_| *at != Sessions::All);
        let own = row.and_then(|row| self.own_model(row.agent_profile));
        let binding = row.and_then(|row| row.seats.first()?.seat.binding.as_ref());
        let tag = match binding.map(|binding| binding.source) {
            Some(yunta_domain::roles::RoleSource::Assignment(_)) => "Assigned model",
            _ => WORKFLOW_DEFAULT,
        };
        Offer {
            lists: &self.lists,
            providers: self.providers_for(&rows),
            others: row.map(|row| self.others(row)).unwrap_or_default(),
            picked: self.picked_in(at),
            tagged: own.map(|own| (own, tag)),
            without: Vec::new(),
            now,
        }
    }

    /// A model that can take the place of the ones that cannot launch in every step they stop: the
    /// one of the first agent profile of the project that can, else the first a provider offers. `None`
    /// when no pick is sure to start the run: what stops it is a fallback, which a pick leaves as
    /// it is, or the report leaves out steps that may be stopped too.
    fn way_around(&self) -> Option<Remedy> {
        let plan = self.plan().filter(|plan| !plan.truncated)?;
        let rows = self.rows();
        let mut stopped: Vec<(&Row<'_>, &Seated<'_>)> = Vec::new();
        for row in &rows {
            let seats = row
                .seats
                .iter()
                .filter(|at| self.stop_at(row, at).is_some());
            stopped.extend(seats.map(|at| (row, at)));
        }
        let by_fallback = |(row, at): &(&Row<'_>, &Seated<'_>)| {
            let own = self
                .declared(row.agent_profile)
                .and_then(|agent_profile| agent_profile.cannot_launch_in(at.step));
            own.is_some_and(|issue| issue.code == FALLBACK_CANNOT_LAUNCH)
        };
        if stopped.is_empty() || stopped.iter().any(by_fallback) {
            return None;
        }
        let others: Vec<OtherReviewer> = stopped
            .iter()
            .flat_map(|(row, _)| self.others(row))
            .collect();
        let offer = Offer {
            others,
            ..self.offer(&Sessions::All, Timestamp(0))
        };
        let launches = |model: &ModelChoice| {
            let provider = self.provider(&model.model.provider);
            let blocked = |loads| provider.is_none_or(|known| known.blocked.contains_key(loads));
            !stopped.iter().any(|(_, at)| blocked(&at.step.loads))
                && offer.forbids(&model.model, model.cli).is_none()
        };
        let of_agent_profiles = plan.agent_profiles.iter().filter(|agent_profile| {
            let mut steps = stopped.iter().map(|(_, at)| at.step);
            steps.all(|step| agent_profile.cannot_launch_in(step).is_none())
        });
        let of_agent_profiles =
            of_agent_profiles.filter_map(|agent_profile| agent_profile.model.as_ref());
        let of_agent_profiles = of_agent_profiles.map(ModelChoice::from).find(&launches);
        let of_providers = || {
            let providers = plan.providers.iter();
            let models = providers.flat_map(|known| self.lists.models_to_try(&known.id));
            let fitted = models.filter_map(|model| Some(self.lists.fit(&model, None)?.choice));
            fitted.into_iter().find(&launches)
        };
        of_agent_profiles
            .or_else(of_providers)
            .map(Remedy::UseModel)
    }

    fn decisions(&self) -> &[EarlyDecision] {
        self.outline()
            .map_or(&[], |outline| outline.decisions.as_slice())
    }

    /// Whether the run calls a workflow with agents, or may: a plan too long to list leaves out
    /// steps that could. No report lists the gates of that one, and an agent of its own may settle
    /// them unless the run asks at every gate. The stops of the route do not say it: they fold a
    /// call with the other steps that wait on the same one.
    fn calls_agents(&self) -> bool {
        let called = |step: &ExecutionStep| step.path.as_str().contains('/');
        self.plan()
            .is_some_and(|plan| plan.truncated || plan.steps.iter().any(called))
    }

    // What it says.

    #[must_use]
    pub fn title(&self) -> Title {
        let project = self.project.as_ref();
        Title {
            lead: match self.followed().map(|earlier| &earlier.stopped_at) {
                None => "New run",
                Some(Some(_)) => "Run a correction",
                Some(None) => "Follow-up run",
            },
            project: project
                .map(|project| project_label(&project.name, project.path.as_deref()).to_string())
                .or_else(|| self.target.project.clone()),
            from: project.and_then(|_| {
                let from = match self.starts_from.clone() {
                    Some(_) if self.repeats_the_commit() => "the same commit".to_string(),
                    Some(from) => from,
                    None => self.starts_unasked_from()?,
                };
                let with = if self.uncommitted {
                    " + uncommitted"
                } else {
                    ""
                };
                Some(format!("{from}{with}"))
            }),
            from_changed: self.starts_from.is_some() || self.uncommitted,
            note: self.followed().map(|earlier| self.note_after(earlier)),
        }
    }

    /// The line under the title of a run that follows `earlier`: whose change it takes in, when
    /// the person left that to the daemon, and else what happens to the earlier run.
    fn note_after(&self, earlier: &Followed) -> &'static str {
        let said = earlier.told && self.starts_from.is_none();
        match (&earlier.stopped_at, &earlier.includes) {
            (Some(_), Some(_)) if said => {
                "Starts from the change of that run, like the stopped one, and delivers it as well."
            }
            (Some(_), _) => {
                "Commit the correction before starting. The stopped run stays as it is."
            }
            (None, _) if !said => "The finished run stays as it is.",
            (None, Some(by)) if *by == earlier.run => {
                "Starts from the change of the finished run and delivers it as well."
            }
            (None, Some(_)) => "Starts from the change of that run and delivers it as well.",
            (None, None) => "Your project's branch has everything the finished run delivered.",
        }
    }

    /// The text, in the role the workflow gives it.
    #[must_use]
    pub fn text_box(&self) -> BoxText {
        // Most workflows have agents, so one nothing speaks of yet reads as one of those.
        let has_agents = match (self.plan(), self.listed()) {
            (Some(plan), _) => !plan.steps.is_empty(),
            (None, Some(workflow)) => workflow.has_agents,
            (None, None) => true,
        };
        let (label, placeholder, offer) = if self.takes_request() {
            let described = self.inputs().unwrap_or_default().iter().find_map(|input| {
                let text = input.description.as_deref().unwrap_or_default().trim();
                (input.is_request && !text.is_empty()).then_some(text)
            });
            let placeholder = described.unwrap_or("Describe the change or issue for this run…");
            ("Request", placeholder, None)
        } else if has_agents {
            (
                "Note for the agents",
                "Anything they should know",
                Some("Add a note for the agents"),
            )
        } else {
            (
                "Run name",
                "How it appears in your runs",
                Some("Name this run"),
            )
        };
        let typed = self.typed(&Field::Text);
        let written = self.text_open || typed.is_some() || !self.text.is_empty();
        match offer {
            Some(offer) if !written => BoxText::Offered(offer),
            _ => BoxText::Shown(TextBox {
                label,
                placeholder: placeholder.to_string(),
                text: typed.unwrap_or(&self.text).to_string(),
                words: self.words_at(&Field::Text),
            }),
        }
    }

    /// The fields of the box, in declaration order: every input a person must give.
    #[must_use]
    pub fn fields(&self) -> Vec<FieldView> {
        self.own_inputs(true)
            .map(|input| {
                let control = match input.kind {
                    WorkflowInputKind::Bool => choice(
                        input,
                        [Choice::of("true", "Yes"), Choice::of("false", "No")],
                    ),
                    _ => control(input),
                };
                self.field_view(input, control)
            })
            .collect()
    }

    /// Every input the workflow can do without, in declaration order.
    #[must_use]
    pub fn options(&self) -> Vec<FieldView> {
        self.own_inputs(false)
            .map(|input| match input.kind {
                WorkflowInputKind::Bool => {
                    let field = self.field_view(input, Control::Checkbox);
                    FieldView {
                        label: field.description.unwrap_or(field.label),
                        description: None,
                        ..field
                    }
                }
                _ => self.field_view(input, control(input)),
            })
            .collect()
    }

    fn field_view(&self, input: &WorkflowInputView, control: Control) -> FieldView {
        let field = field_of(input);
        let shown = self
            .typed(&field)
            .or_else(|| self.held(&field))
            .or(input.default.as_deref());
        FieldView {
            input: input.name.clone(),
            label: input.name.clone(),
            description: input.description.clone(),
            control,
            text: shown.unwrap_or_default().to_string(),
            words: self.words_at(&field),
        }
    }

    /// The words at a field: what it needs, once a start missed it, else what the engine says of
    /// the value it holds.
    fn words_at(&self, field: &Field) -> Option<String> {
        let missed = matches!(&self.start, Start::Unfilled(at) if at == field);
        if missed && self.held(field).is_none() {
            return Some(self.words_for_missing(field));
        }
        let mut issues = self.issues().into_iter();
        let issue = issues.find(|issue| self.field_named(issue).as_ref() == Some(field))?;
        Some(match issue.kind {
            PreflightIssueKind::InputMissing { .. } => self.words_for_missing(field),
            // A person who wrote no amount wants to know how one is written.
            PreflightIssueKind::LimitInvalid { .. } => {
                format!("{} {}", sentence(&issue.message), sentence(&issue.fix))
            }
            _ => issue.message.clone(),
        })
    }

    fn words_for_missing(&self, field: &Field) -> String {
        let Field::Input(name) = field else {
            return "Write a request to start.".to_string();
        };
        let verb = match self.input(name).map(|input| input.kind) {
            Some(WorkflowInputKind::Bool | WorkflowInputKind::Enum) => "Choose",
            _ => "Fill in",
        };
        format!("{verb} {name} to start.")
    }

    /// What the box says of a workflow that asks for nothing.
    #[must_use]
    pub fn needs_nothing(&self) -> Option<String> {
        let asks = |input: &WorkflowInputView| input.is_request || input.needs_value();
        let workflow = self.workflow()?;
        (!self.inputs()?.iter().any(asks)).then(|| format!("{workflow} needs nothing from you."))
    }

    /// The controls below the request, in keyboard order.
    #[must_use]
    pub fn pills(&self) -> Vec<Pill> {
        let workflow = self.workflow().map(|name| Pill {
            opens: matches!(self.subject, Subject::Draft { .. }),
            ..Pill::of(PillKind::Workflow, name.to_string(), false, false)
        });
        [
            workflow,
            self.model_pill(),
            self.decisions_pill(),
            self.options_pill(),
            self.limit_pill(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn model_pill(&self) -> Option<Pill> {
        let rows = self.rows();
        if rows.is_empty() {
            return None;
        }
        // The model a person thinks of as the run's: the one of the row with most steps that have
        // one session. A step with several is a review, which changes nothing.
        let works = |row: &&Row<'_>| {
            let alone = |at: &&Seated<'_>| at.step.seats.len() == 1;
            row.seats.iter().filter(alone).count()
        };
        let most = rows.iter().map(|row| works(&row)).max();
        let main = rows.iter().find(|row| Some(works(row)) == most);
        let main = main.and_then(|row| self.model_of(row));
        let used: Vec<ModelChoice> = rows.iter().filter_map(|row| self.model_of(row)).collect();
        let main = main.or_else(|| used.first().cloned());
        let changed = rows.iter().any(|row| self.picked(row).is_some());
        let stopped = rows.iter().any(|row| self.stop_of(row).is_some());
        let Some(main) = main else {
            return Some(Pill::of(
                PillKind::Model,
                CHOOSE_A_MODEL.to_string(),
                changed,
                stopped,
            ));
        };
        let models: BTreeSet<(&ModelRef, &str)> = used
            .iter()
            .map(|used| (&used.model, used.name.as_str()))
            .collect();
        let several = models.len() > 1;
        let one_effort = used.iter().all(|used| used.effort == main.effort);
        let shown = ModelChoice {
            effort: main.effort.clone().filter(|_| one_effort),
            ..main.clone()
        };
        let label = if several {
            format!("{} and {} more", main.name, models.len() - 1)
        } else {
            shown.to_string()
        };
        let provider = self.provider_name(&main);
        let mut marks: Vec<KnownCli> = Vec::new();
        for cli in std::iter::once(&main)
            .chain(&used)
            .filter_map(|used| used.cli)
        {
            if !marks.contains(&cli) {
                marks.push(cli);
            }
        }
        let pill = Pill::of(PillKind::Model, label, changed, stopped);
        Some(Pill {
            marks,
            spoken: if several {
                pill.spoken
            } else {
                format!("{}: {}", PillKind::Model.name(), shown.spoken(&provider))
            },
            provider: (!several).then_some(provider),
            ..pill
        })
    }

    fn provider_name(&self, model: &ModelChoice) -> String {
        self.offer(&Sessions::All, Timestamp(0))
            .provider_name(model)
    }

    fn decisions_pill(&self) -> Option<Pill> {
        let every_gate = self.setup().is_some_and(|setup| setup.asks_at_every_gate);
        let decisions = self.decisions();
        if decisions.is_empty() && !every_gate && !self.calls_agents() {
            return None;
        }
        let given: Vec<(&EarlyDecision, &OptionId)> = self
            .setup()
            .into_iter()
            .flat_map(|setup| &setup.answers)
            .filter_map(|(gate, answer)| {
                let decision = decisions.iter().find(|d| d.gate == gate.as_str())?;
                Some((decision, answer))
            })
            .collect();
        let named = |decision: &EarlyDecision, answer: &OptionId| {
            let answer = decision.answers.iter().find(|a| a.id == answer.as_str())?;
            let named = format!("{}: {}", capital(&decision.gate), answer.label);
            (named.chars().count() < NAMED_ANSWER_CHARS).then_some(named)
        };
        let label = match given.as_slice() {
            _ if every_gate => "Asks at every gate".to_string(),
            [] => "Asks when needed".to_string(),
            [(decision, answer)] => {
                named(decision, answer).unwrap_or_else(|| "1 decided".to_string())
            }
            several => format!("{} decided", several.len()),
        };
        let changed = every_gate || !given.is_empty();
        Some(Pill::of(PillKind::Decisions, label, changed, false))
    }

    fn options_pill(&self) -> Option<Pill> {
        let options: Vec<&WorkflowInputView> = self.own_inputs(false).collect();
        if options.is_empty() {
            return None;
        }
        let held = |input: &WorkflowInputView| self.setup()?.inputs.get(&input.name);
        let set: Vec<(&WorkflowInputView, &String)> = options
            .iter()
            .filter_map(|input| Some((*input, held(input)?)))
            .collect();
        let all_off = set
            .iter()
            .all(|(input, text)| input.kind == WorkflowInputKind::Bool && *text == "false");
        let label = match set.len() {
            0 => "Options".to_string(),
            off if all_off => counted(off, "option off", "options off"),
            changed => counted(changed, "option changed", "options changed"),
        };
        let mut named = self
            .issues()
            .into_iter()
            .filter_map(|i| self.field_named(i));
        let wrong = named.any(|field| options.iter().any(|input| field_of(input) == field));
        Some(Pill::of(PillKind::Options, label, !set.is_empty(), wrong))
    }

    /// What stops the start, for the box to paint: every issue no field paints, and a correction
    /// that starts in another repository, or from the commit the stopped run started from.
    #[must_use]
    pub fn notice(&self) -> Option<Notice> {
        let mut notice = Notice {
            says: Vec::new(),
            ways_out: Vec::new(),
        };
        if self.workflows.as_ref().is_some_and(Vec::is_empty) && self.workflow().is_none() {
            // A check names a workflow, so here only the project can say nobody set it up.
            if self.project.as_ref().is_some_and(|read| !read.has_config) {
                notice.say(
                    "Repository is not initialized",
                    "(missing `.yunta/config.yaml` and no starter workflows installed).",
                );
                notice.offer(WayOut::Elsewhere(RemediationAction::InitProject));
            } else {
                notice.say("No workflows are available in this repository yet.", "");
                notice.offer(WayOut::Elsewhere(RemediationAction::InspectWorkflow {
                    workflow: String::new(),
                }));
            }
        }
        if let Some(failure) = self.failed_error() {
            notice.say(
                sentence(&failure.problem),
                failure.fix.as_deref().map(sentence).unwrap_or_default(),
            );
            if failure.technical.rule.as_deref() == Some("agent_profile_binding") {
                notice.offer(WayOut::Elsewhere(RemediationAction::EditExecution {
                    scope: "project".into(),
                }));
            }
            notice.offer(WayOut::Here(Remedy::TryAgain));
        }
        let mut issues = self.issues();
        issues.retain(|issue| self.field_named(issue).is_none());
        let has = |kind: fn(&PreflightIssueKind) -> bool| issues.iter().any(|i| kind(&i.kind));
        let stopped_provider = has(|kind| {
            matches!(
                kind,
                PreflightIssueKind::Provider { .. } | PreflightIssueKind::GatewayUnavailable { .. }
            )
        });
        let way_around = self.way_around();
        for issue in &issues {
            match &issue.kind {
                PreflightIssueKind::Provider {
                    provider, binary, ..
                } => notice.say(
                    format!("{} is not available here.", self.provider_called(provider)),
                    match binary {
                        Some(binary) => self.words_for_binary(issue, binary, way_around.is_some()),
                        None => format!("{} {}", sentence(&issue.message), sentence(&issue.fix))
                            .trim_end()
                            .to_string(),
                    },
                ),
                _ => notice.say(sentence(&issue.message), sentence(&issue.fix)),
            }
        }
        if let Some(remedy) = way_around {
            notice.offer(WayOut::Here(remedy));
        }
        if stopped_provider {
            notice.offer(WayOut::Here(Remedy::CheckAgain));
        }
        if self.follows_elsewhere() {
            let ended = match self.base_of_the_stopped_run() {
                Some(_) => "stopped",
                None => "finished",
            };
            notice.say(
                format!("This project is not the repository of the {ended} run."),
                "Register that repository again, then check again.",
            );
            notice.offer(WayOut::Here(Remedy::CheckAgain));
        } else if self.starts_from_the_stopped_commit() {
            notice.say(
                "The commit has not changed.",
                "Commit your fix first or explicitly repeat this commit.",
            );
            notice.offer(WayOut::Here(Remedy::RepeatCommit));
            notice.offer(WayOut::Here(Remedy::CheckAgain));
        }
        for action in issues.iter().filter_map(|issue| elsewhere(issue)) {
            notice.offer(WayOut::Elsewhere(action.clone()));
        }
        let wrong = has(|kind| matches!(kind, PreflightIssueKind::OverrideInvalid { .. }));
        if wrong && self.setup().is_some_and(Setup::chooses) {
            notice.offer(WayOut::Here(Remedy::ClearModelsAndDecisions));
        }
        (!notice.says.is_empty()).then_some(notice)
    }

    /// Structured error presentation for the last failed start when the current request matches
    /// what failed.
    #[must_use]
    pub fn failed_error(&self) -> Option<PresentedError> {
        match &self.start {
            Start::Failed {
                run,
                error,
                from_start,
            } if self.request().as_ref() == Some(run) => Some(if *from_start {
                present_start_error(error)
            } else {
                present_error(error)
            }),
            _ => None,
        }
    }

    /// The name people know `provider` by, when this run can use it.
    fn provider_called<'a>(&'a self, provider: &'a str) -> &'a str {
        let mut known = self.plan().into_iter().flat_map(|plan| &plan.providers);
        known
            .find(|known| known.id.as_str() == provider)
            .map_or(provider, |known| known.name.as_str())
    }

    fn words_for_binary(&self, issue: &PreflightIssue, binary: &str, another: bool) -> String {
        let confirmed = self
            .last_answer()
            .is_some_and(|answer| answer.confirmed.contains(issue));
        let again = if confirmed { ", checked just now" } else { "" };
        let other = if another { " or use another model" } else { "" };
        format!("`{binary}` is not on PATH{again}. Install it{other}.")
    }

    /// What the run does, under the box: its sentence and the stops of its route.
    #[must_use]
    pub fn outline(&self) -> Option<&RunOutline> {
        let outline = &self.report()?.outline;
        (!outline.is_empty()).then_some(outline)
    }

    /// What a person should know before the start and does not stop it, under what the run does:
    /// that the provider of a model in use ran out of quota lately and what takes over if it still
    /// has none, that the picker leaves out some of the steps, and what the report warns of.
    #[must_use]
    pub fn warnings(&self, now: Timestamp) -> Vec<String> {
        let (Some(plan), Some(report)) = (self.plan(), self.report()) else {
            return Vec::new();
        };
        let ran_out = plan.providers.iter().filter_map(|provider| {
            let at = provider.out_of_quota_at?;
            let next = self.after_quota(&provider.id)?;
            let ago = time_ago(at, now);
            Some(format!(
                "{} ran out of quota {ago}. If it still has none, {next}.",
                provider.name
            ))
        });
        let mut warnings: Vec<String> = Vec::new();
        for warning in ran_out
            .chain(plan.truncated.then(|| STEPS_LEFT_OUT.to_string()))
            .chain(report.warnings.iter().cloned())
        {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        warnings
    }

    /// What the steps on `provider` do when it has no quota: `sort goes on with GPT 6.2 Sol`.
    /// `None` when no step can start on it.
    fn after_quota(&self, provider: &ProviderId) -> Option<String> {
        let rows = self.rows();
        let on_it = |row: &&Row<'_>| {
            let model = self.model_of(row);
            model.is_some_and(|model| model.model.provider == *provider)
                && self.stop_of(row).is_none()
        };
        let mut next: Vec<(Option<String>, Vec<String>)> = Vec::new();
        for row in rows.iter().filter(on_it) {
            let takes_over = self.takes_over(row);
            let steps = row.steps();
            match next.iter_mut().find(|(model, _)| *model == takes_over) {
                Some((_, all)) => all.extend(steps),
                None => next.push((takes_over, steps)),
            }
        }
        let several = next.len() > 1;
        let words: Vec<String> = next
            .iter()
            .map(|(model, steps)| {
                let one = steps.len() == 1;
                let steps = listed(steps);
                match model {
                    Some(model) if one => format!("{steps} goes on with {model}"),
                    Some(model) => format!("{steps} go on with {model}"),
                    None if several => format!("the run stops at {steps} and asks you"),
                    None => "the run stops and asks you".to_string(),
                }
            })
            .collect();
        (!words.is_empty()).then(|| words.join("; "))
    }

    /// The name of the model that takes over from the one of `row` when its account has no quota:
    /// the first one in the list of its agent profile whose own account has. Reviewers that must differ
    /// have none.
    fn takes_over(&self, row: &Row<'_>) -> Option<String> {
        if row.keeps_apart() {
            return None;
        }
        let used = self.model_of(row)?.model.provider;
        let has_quota = |(id, _): &(&ProviderId, _)| {
            let provider = self.provider(id);
            **id != used && provider.is_none_or(|provider| provider.out_of_quota_at.is_none())
        };
        let fallback = self.declared(row.agent_profile)?.fallback.iter();
        let (_, name) = fallback
            .filter_map(|next| self.goes_on(next))
            .find(has_quota)?;
        Some(name.to_owned())
    }

    /// The runs to start again from, newest first, while the person has written nothing.
    #[must_use]
    pub fn recent_runs(&self) -> Vec<&RecentRun> {
        let mut written = std::iter::once(Field::Text).chain(self.own_inputs(true).map(field_of));
        let follows = self.followed().is_some();
        if follows || self.is_starting() || written.any(|field| self.held(&field).is_some()) {
            return Vec::new();
        }
        self.recent
            .iter()
            .filter(|run| self.offers(&run.workflow))
            .take(RECENT_RUNS_SHOWN)
            .collect()
    }

    /// What the start control reads.
    #[must_use]
    pub const fn start_label(&self) -> &'static str {
        if self.is_starting() {
            "Starting…"
        } else {
            "Start run"
        }
    }

    // The pickers.

    /// The workflows whose name or description holds `search`, whatever its case, by where they
    /// come from. The closest is the first row, the one Enter takes, and a group with no match is
    /// left out.
    #[must_use]
    pub fn workflow_picker(&self, search: &str) -> Vec<WorkflowGroup> {
        let search = search.trim().to_lowercase();
        let from = |workflow: &WorkflowSummaryView| match workflow.place {
            _ if workflow.name.contains('/') => (0, "Installed"),
            WorkflowPlace::Project | WorkflowPlace::OtherProject { .. } => (1, "This project"),
            WorkflowPlace::Person => (2, "Yours"),
        };
        let mut found: Vec<_> = (self.workflows.iter().flatten())
            .filter_map(|workflow| Some((distance(workflow, &search)?, from(workflow), workflow)))
            .collect();
        found.sort_by_key(|(distance, from, _)| (*distance, *from));
        let mut groups: Vec<WorkflowGroup> = Vec::new();
        for (_, (_, heading), workflow) in found {
            let row = WorkflowRow {
                name: workflow.name.clone(),
                shape: workflow_shape(workflow),
                description: workflow.description.clone(),
                picked: self.workflow() == Some(&workflow.name),
            };
            match groups.iter_mut().find(|group| group.heading == heading) {
                Some(group) => group.rows.push(row),
                None => groups.push(WorkflowGroup {
                    heading,
                    rows: vec![row],
                }),
            }
        }
        groups
    }

    /// The model picker, or `None` while it is closed.
    #[must_use]
    pub fn model_picker(&self, now: Timestamp) -> Option<ModelPicker> {
        let picking = self.picking.as_ref()?;
        let rows = self.rows();
        if rows.is_empty() {
            return None;
        }
        let Some(at) = self.at() else {
            return Some(ModelPicker::Steps(Box::new(self.steps_view(&rows, now))));
        };
        let offer = self.offer(&at, now);
        let picker = &picking.picker;
        let sections = picker.sections(&offer);
        let row = rows.iter().find(|row| row.sessions == at);
        let undeclared = row.filter(|row| self.declared(row.agent_profile).is_none());
        let nothing_picked = match undeclared {
            Some(row) => format!(
                "The configuration declares no agent profile {}. Pick a model for this run.",
                row.requested
            ),
            None => "Pick a model to use it in every step.".to_string(),
        };
        let several = rows.len() > 1;
        Some(ModelPicker::Models(Box::new(RowModels {
            role: row.map(|row| row.requested.clone()),
            icon: row.and_then(|row| self.declared(row.agent_profile)?.icon),
            title: match row {
                None => ALL_STEPS.to_string(),
                Some(row) if several => row.label(),
                Some(_) => PillKind::Model.name().to_string(),
            },
            goes_back: several,
            by_step: matches!(at, Sessions::OfRole(_))
                && row.is_some_and(|row| row.seats.len() > 1),
            models: ModelsView {
                search: picker.searched().to_string(),
                no_match: picker.no_match(&sections),
                sections,
                dock: picker.dock(&offer, &nothing_picked),
                footer: self.lists.footer(MODELS_SCOPE, now),
            },
        })))
    }

    fn steps_view(&self, rows: &[Row<'_>], now: Timestamp) -> StepModels {
        let changed = rows.iter().any(|row| self.picked(row).is_some());
        let together = self.covered(&Sessions::All);
        let all = (together.len() > 1).then(|| {
            let model = self.shared(&together);
            StepRow {
                sessions: Sessions::All,
                role: None,
                icon: None,
                label: ALL_STEPS.to_string(),
                reads: (model.as_ref())
                    .map_or_else(|| CHOOSE_ONE_FOR_ALL.to_string(), ToString::to_string),
                changed: changed && model.is_some(),
                model,
                stop: None,
            }
        });
        StepModels {
            keep: all.is_some().then(|| keep_their_own(rows)).flatten(),
            all,
            rows: rows
                .iter()
                .map(|row| {
                    let model = self.model_of(row);
                    StepRow {
                        sessions: row.sessions.clone(),
                        role: Some(row.requested.clone()),
                        icon: self
                            .declared(row.agent_profile)
                            .and_then(|agent_profile| agent_profile.icon),
                        label: row.label(),
                        reads: (model.as_ref())
                            .map_or_else(|| CHOOSE_A_MODEL.to_string(), ToString::to_string),
                        changed: self.picked(row).is_some(),
                        model,
                        stop: self.stop_of(row),
                    }
                })
                .collect(),
            back_to_defaults: changed
                || self.setup().is_some_and(|setup| !setup.by_step.is_empty()),
            footer: self.lists.footer(MODELS_SCOPE, now),
        }
    }

    #[must_use]
    pub fn decision_picker(&self) -> DecisionPicker {
        let every_gate = self.setup().is_some_and(|setup| setup.asks_at_every_gate);
        let decisions = self.decisions();
        let settled = decisions.iter().any(|decision| decision.recommended);
        let when_needed = if settled || decisions.is_empty() {
            "The agent settles what it can. You decide the rest."
        } else {
            "Asks what you have not decided below."
        };
        DecisionPicker {
            when_to_ask: [
                WhenToAsk {
                    at_every_gate: false,
                    label: "Ask when needed",
                    detail: when_needed,
                    picked: !every_gate,
                },
                WhenToAsk {
                    at_every_gate: true,
                    label: "Ask at every gate",
                    detail: "Nothing gets past a gate without you.",
                    picked: every_gate,
                },
            ],
            early: decisions
                .iter()
                .map(|decision| self.early_row(decision, every_gate))
                .collect(),
        }
    }

    fn early_row(&self, decision: &EarlyDecision, every_gate: bool) -> EarlyRow {
        let given = self.setup().filter(|_| !every_gate).and_then(|setup| {
            let mut answers = setup.answers.iter();
            answers.find(|(gate, _)| gate.as_str() == decision.gate)
        });
        EarlyRow {
            gate: decision.gate.clone(),
            question: decision.question.clone(),
            unanswered: if decision.recommended && !every_gate {
                "Agent decides"
            } else {
                ASK_ME
            },
            answers: decision.answers.clone(),
            answer: given.map(|(_, answer)| answer.to_string()),
            off: every_gate,
        }
    }

    /// The branches a run can start from, or `None` until the project is read.
    #[must_use]
    pub fn start_from_picker(&self) -> Option<StartFromPicker> {
        let project = self.project.as_ref()?;
        let from = self
            .starts_from
            .clone()
            .or_else(|| self.starts_unasked_from());
        let change = self.change_to_start_from();
        let checked_out = project.checked_out.as_deref();
        let named = [
            (change.as_deref(), "Finished run"),
            (Some(project.base.as_str()), "Project default"),
            (checked_out, "Checked out"),
        ];
        let rest = project
            .branches
            .iter()
            .map(|branch| (branch.as_str(), None));
        let mut branches: Vec<BranchRow> = Vec::new();
        for (branch, note) in (named.into_iter())
            .filter_map(|(branch, note)| Some((branch?, Some(note))))
            .chain(rest)
        {
            if branches.iter().all(|row| row.branch != branch) {
                branches.push(BranchRow {
                    branch: branch.to_string(),
                    note,
                    picked: from.as_deref() == Some(branch),
                });
            }
        }
        let files = project.uncommitted_files as usize;
        Some(StartFromPicker {
            branches,
            uncommitted: (files > 0 || self.uncommitted).then(|| Uncommitted {
                included: self.uncommitted,
                detail: format!(
                    "{} in your checkout. Left out unless you say so.",
                    counted(files, "file", "files")
                ),
            }),
        })
    }
}

/// The screen's title: `New run in payments-api from main`. A part nothing says yet is left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Title {
    pub lead: &'static str,
    pub project: Option<String>,
    /// The branch or the commit the run starts from, and the uncommitted changes when they are
    /// included.
    pub from: Option<String>,
    /// Whether [`Self::from`] differs from what the project starts from.
    pub from_changed: bool,
    /// The line under the title.
    pub note: Option<&'static str>,
}

impl fmt::Display for Title {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.lead)?;
        if let Some(project) = &self.project {
            write!(f, " in {project}")?;
        }
        match &self.from {
            Some(from) => write!(f, " from {from}"),
            None => Ok(()),
        }
    }
}

/// The text of the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoxText {
    Shown(TextBox),
    /// The workflow asks for no text and the person wrote none: the words that offer it, taken
    /// with [`Action::OpenText`].
    Offered(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextBox {
    pub label: &'static str,
    pub placeholder: String,
    pub text: String,
    /// What is wrong with it.
    pub words: Option<String>,
}

/// One declared input as a screen paints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldView {
    /// The input's name, as [`Field::Input`] and [`Action::Choose`] take it.
    pub input: String,
    pub label: String,
    /// The placeholder of a field of the box, the line beside an option.
    pub description: Option<String>,
    pub control: Control,
    /// The person's text or value, else the default, else nothing.
    pub text: String,
    /// What is wrong with it.
    pub words: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// Text of one line.
    ShortText,
    /// Text of many lines, for a document.
    LongText,
    Choice(Vec<Choice>),
    /// `true` when it is on, `false` when it is off.
    Checkbox,
}

/// One value of [`Control::Choice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

impl Choice {
    fn of(value: &str, label: &str) -> Self {
        Self {
            value: value.to_string(),
            label: label.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pill {
    pub kind: PillKind,
    pub label: String,
    /// The provider of the one model of the run, to read after the label where a screen draws no
    /// mark.
    pub provider: Option<String>,
    /// The CLIs of the providers in use, for their marks before the label: the one of the main
    /// model first. Empty on every pill but the model's.
    pub marks: Vec<KnownCli>,
    /// What a reader who sees no mark is told: `Model: Opus 5.6, High effort, Claude Code`.
    pub spoken: String,
    pub state: PillState,
    /// Whether it opens a picker. The workflow of a correction does not change.
    pub opens: bool,
}

impl Pill {
    fn of(kind: PillKind, label: String, changed: bool, problem: bool) -> Self {
        let state = match (problem, changed) {
            (true, _) => PillState::Problem,
            (false, true) => PillState::Changed,
            (false, false) => PillState::Default,
        };
        Self {
            kind,
            provider: None,
            marks: Vec::new(),
            spoken: format!("{}: {label}", kind.name()),
            label,
            state,
            opens: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillKind {
    Workflow,
    Model,
    Decisions,
    Limit,
    Options,
}

impl PillKind {
    /// What a reader who does not see the pill's icon is told it is.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Workflow => "Workflow",
            Self::Model => "Model",
            Self::Decisions => "Decisions",
            Self::Limit => "Limit",
            Self::Options => "Options",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillState {
    Default,
    /// The person picked something else than the default.
    Changed,
    /// What stops the start is behind this pill.
    Problem,
}

/// What stops the start and what a person can do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub says: Vec<Said>,
    /// Each once, the first the one to try first.
    pub ways_out: Vec<WayOut>,
}

/// One thing a [`Notice`] says. Backticks mark code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    /// The sentence to read first.
    pub lead: String,
    /// The rest, empty when the lead says it all.
    pub text: String,
}

impl Notice {
    fn say(&mut self, lead: impl Into<String>, text: impl Into<String>) {
        self.says.push(Said {
            lead: lead.into(),
            text: text.into(),
        });
    }

    fn offer(&mut self, way_out: WayOut) {
        if !self.ways_out.contains(&way_out) {
            self.ways_out.push(way_out);
        }
    }

    /// All it says, in one line for a place that has no room for its ways out.
    #[must_use]
    pub fn words(&self) -> String {
        let said = self.says.iter().flat_map(|said| [&said.lead, &said.text]);
        let said: Vec<&str> = said.map(String::as_str).filter(|s| !s.is_empty()).collect();
        said.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowGroup {
    pub heading: &'static str,
    pub rows: Vec<WorkflowRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowRow {
    pub name: String,
    /// How long it is and what it asks for: `4 steps · 2 fields`.
    pub shape: String,
    pub description: String,
    pub picked: bool,
}

/// The model picker while it is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelPicker {
    /// Every row of the run with its model, for a run with more than one.
    Steps(Box<StepModels>),
    /// The models of the row the person went into.
    Models(Box<RowModels>),
}

/// The rows of a run and the model of each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepModels {
    /// `All steps`, over the others. Absent when it would be for one row.
    pub all: Option<StepRow>,
    pub rows: Vec<StepRow>,
    /// Which steps [`Self::all`] leaves as they are, and why.
    pub keep: Option<String>,
    /// Whether [`BACK_TO_DEFAULTS`] has something to undo. It takes the place of
    /// [`Footer::checked`].
    pub back_to_defaults: bool,
    pub footer: Footer,
}

/// Some sessions of a run and their model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRow {
    /// What [`ModelsAction::Enter`] takes.
    pub sessions: Sessions,
    /// Whose model this picks. All steps can span roles even when they share a model.
    pub role: Option<AgentName>,
    pub icon: Option<AgentProfileIcon>,
    /// Their steps: `plan, implement`, `review, second reviewer`.
    pub label: String,
    /// `None` when the steps differ, or nobody chose one.
    pub model: Option<ModelChoice>,
    /// The model as it reads: `Opus 5.6 · High`, `Choose one for all` or [`CHOOSE_A_MODEL`].
    pub reads: String,
    pub changed: bool,
    /// Why it cannot start, in a few words: `Not installed`.
    pub stop: Option<String>,
}

/// The models one row can take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowModels {
    pub role: Option<AgentName>,
    pub icon: Option<AgentProfileIcon>,
    /// `Model` for a run with one row, else the row's label.
    pub title: String,
    /// Whether there are rows to go back to.
    pub goes_back: bool,
    /// Whether [`CHOOSE_BY_STEP`] is offered.
    pub by_step: bool,
    pub models: ModelsView,
}

/// One session of a step.
#[derive(Debug, Clone, Copy)]
struct Seated<'a> {
    step: &'a ExecutionStep,
    seat: &'a ExecutionSeat,
    /// Its place among the sessions of the step.
    at: usize,
}

impl Seated<'_> {
    /// Whether it reviews beside others that must not share its model or its provider.
    const fn must_differ(&self) -> bool {
        self.step.distinct.is_some()
    }

    fn is_first_of_its_role(&self) -> bool {
        let mut before = self.step.seats.iter().take(self.at);
        !before.any(|seat| seat.requested() == self.seat.requested())
    }
}

/// The sessions one model is picked for, all on one agent profile.
#[derive(Debug, Clone)]
struct Row<'a> {
    sessions: Sessions,
    /// What a pick names. Several roles can use one configured agent profile.
    requested: &'a AgentName,
    /// The entry in the execution plan with the model, effort, icon and fallbacks.
    agent_profile: &'a AgentName,
    seats: Vec<Seated<'a>>,
}

impl<'a> Row<'a> {
    fn of(sessions: Sessions, requested: &'a AgentName, first: Seated<'a>) -> Self {
        Self {
            sessions,
            requested,
            agent_profile: &first.seat.agent_profile,
            seats: vec![first],
        }
    }

    /// Whether a model for all steps leaves it as it is: the reviewers of its steps must differ.
    fn keeps_apart(&self) -> bool {
        self.seats.iter().any(Seated::must_differ)
    }

    fn steps(&self) -> Vec<String> {
        let paths = self.seats.iter().map(|at| at.step.path.to_string());
        paths.collect()
    }

    /// Its steps, and which reviewer it is when it is not the first of them all.
    fn label(&self) -> String {
        let steps = self.step_label();
        match self
            .seats
            .first()
            .and_then(|first| crate::views::bound_as(first.seat))
        {
            Some(binding) => format!("{steps} · {binding}"),
            None => steps,
        }
    }

    fn step_label(&self) -> String {
        let steps = self.steps();
        let place = |at: &Seated<'_>| (at.at > 0).then(|| reviewer_called(at.at));
        let first = self.seats.first().and_then(place);
        if self.seats.iter().all(|at| place(at) == first) {
            let words = steps.into_iter().chain(first);
            return words.collect::<Vec<_>>().join(", ");
        }
        let words = self
            .seats
            .iter()
            .zip(steps)
            .map(|(at, step)| match place(at) {
                Some(place) => format!("{step} ({place})"),
                None => step,
            });
        words.collect::<Vec<_>>().join(", ")
    }
}

/// `second reviewer` for the one at 1.
fn reviewer_called(at: usize) -> String {
    match at {
        1 => "second reviewer".to_string(),
        2 => "third reviewer".to_string(),
        at => format!("reviewer {}", at + 1),
    }
}

/// What a model for all steps leaves as it is, and why: `review keeps its own models: its
/// reviewers must not share one.`
fn keep_their_own(rows: &[Row<'_>]) -> Option<String> {
    let mut steps: Vec<&ExecutionStep> = Vec::new();
    let seats = rows.iter().flat_map(|row| &row.seats);
    for at in seats.filter(|at| at.must_differ()) {
        if !steps.iter().any(|step| step.path == at.step.path) {
            steps.push(at.step);
        }
    }
    let by_provider = steps
        .iter()
        .any(|step| step.distinct == Some(Distinct::Provider));
    let shared = if by_provider { "a provider" } else { "one" };
    let paths: Vec<String> = steps.iter().map(|step| step.path.to_string()).collect();
    match paths.len() {
        0 => None,
        1 => Some(format!(
            "{} keeps its own models: its reviewers must not share {shared}.",
            listed(&paths)
        )),
        _ => Some(format!(
            "{} keep their own models: their reviewers must not share {shared}.",
            listed(&paths)
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionPicker {
    pub when_to_ask: [WhenToAsk; 2],
    /// Under [`DECIDE_EARLY`].
    pub early: Vec<EarlyRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhenToAsk {
    /// What [`Action::AskAtEveryGate`] takes.
    pub at_every_gate: bool,
    pub label: &'static str,
    pub detail: &'static str,
    pub picked: bool,
}

/// A gate a person can answer before the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyRow {
    pub gate: String,
    pub question: String,
    /// What the row reads, and offers first, while the person has not answered.
    pub unanswered: &'static str,
    pub answers: Vec<EarlyAnswer>,
    /// The id of the answer given.
    pub answer: Option<String>,
    /// Every gate asks, so no answer is taken.
    pub off: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFromPicker {
    pub branches: Vec<BranchRow>,
    /// [`INCLUDE_UNCOMMITTED`], while there is something to include.
    pub uncommitted: Option<Uncommitted>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRow {
    pub branch: String,
    pub note: Option<&'static str>,
    pub picked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uncommitted {
    pub included: bool,
    pub detail: String,
}

/// A project `project.list` gives: its name and, for a reader who may see it, where it lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedProject {
    pub name: String,
    pub path: Option<String>,
}

impl ListedProject {
    /// Reads `name=path`, as the daemon writes it, with nothing after the sign for a path kept
    /// from the reader.
    #[must_use]
    pub fn parse(entry: &str) -> Self {
        let (name, path) = entry.split_once('=').unwrap_or((entry, ""));
        Self {
            name: name.to_string(),
            path: (!path.is_empty()).then(|| path.to_string()),
        }
    }

    #[must_use]
    pub fn label(&self) -> &str {
        project_label(&self.name, self.path.as_deref())
    }

    /// A directory name can also be the name of a different registration. In that picker
    /// the daemon's own registration keeps its literal name.
    #[must_use]
    pub fn picker_label(&self, projects: &[Self]) -> &str {
        let label = self.label();
        if self.name == DAEMON_PROJECT && projects.iter().any(|other| other.name == label) {
            DAEMON_PROJECT
        } else {
            label
        }
    }
}

/// What a person calls the project `name`, which lives at `path`. The daemon's own name for the
/// directory it was started in says nothing, so that one goes by its directory.
fn project_label<'a>(name: &'a str, path: Option<&'a str>) -> &'a str {
    if name != DAEMON_PROJECT {
        return name;
    }
    path.and_then(|path| Path::new(path).file_name()?.to_str())
        .unwrap_or("default project")
}

/// Keep each registered name once, in directory order. Two projects can share a checkout
/// while inheriting different settings, regardless of which one is currently open.
#[must_use]
pub fn projects_to_pick(mut listed: Vec<ListedProject>, _in_use: &str) -> Vec<ListedProject> {
    let mut names = BTreeSet::new();
    listed.retain(|project| names.insert(project.name.clone()));
    listed
}

/// The model `rule`, an agent profile's rule in words, stands for in `list` when it follows what the
/// provider says. `None` for a fixed version, which no list changes.
fn stands_for_today<'a>(rule: &str, list: &'a ProviderModelsView) -> Option<&'a Model> {
    if rule == ModelRule::ProviderDefault.label(&list.provider_name) {
        let id = list.default_model.as_ref()?;
        return list.models.iter().find(|model| model.id == *id);
    }
    list.models.iter().find(|model| {
        let family = model.family.clone();
        model.latest && ModelRule::Latest { family }.label(&list.provider_name) == rule
    })
}

fn list_models(refresh: Refresh) -> Call {
    Call::ListModels(ProviderModelsParams { refresh })
}

fn field_of(input: &WorkflowInputView) -> Field {
    if input.is_request {
        Field::Text
    } else {
        Field::Input(input.name.clone())
    }
}

fn control(input: &WorkflowInputView) -> Control {
    match input.kind {
        WorkflowInputKind::Text | WorkflowInputKind::Int => Control::ShortText,
        WorkflowInputKind::Document { .. } => Control::LongText,
        WorkflowInputKind::Bool => Control::Checkbox,
        WorkflowInputKind::Enum => choice(input, input.values.iter().map(|v| Choice::of(v, v))),
    }
}

/// A choice among `values`, the first to choose none where the workflow gives no default.
fn choice(input: &WorkflowInputView, values: impl IntoIterator<Item = Choice>) -> Control {
    let none = input.default.is_none().then(|| Choice::of("", "Select…"));
    Control::Choice(none.into_iter().chain(values).collect())
}

/// How far `workflow` is from `search`, in lower case: its name, then its name without where it
/// comes from, what opens either, what the name holds and what the description holds. `None` when
/// nothing of it does.
fn distance(workflow: &WorkflowSummaryView, search: &str) -> Option<usize> {
    let name = workflow.name.to_lowercase();
    let own = name.rsplit('/').next().unwrap_or_default();
    let holds = [
        name == search,
        own == search,
        name.starts_with(search) || own.starts_with(search),
        name.contains(search),
        workflow.description.to_lowercase().contains(search),
    ];
    holds.into_iter().position(|holds| holds)
}

fn workflow_shape(workflow: &WorkflowSummaryView) -> String {
    let steps = counted(workflow.node_count, "step", "steps");
    let asks = |input: &&WorkflowInputView| !input.is_request && input.needs_value();
    let fields = workflow.inputs.iter().filter(asks).count();
    if fields > 0 {
        format!("{steps} · {}", counted(fields, "field", "fields"))
    } else if workflow.inputs.iter().any(|input| input.is_request) {
        steps
    } else {
        format!("{steps} · no request")
    }
}

/// The place that settles `issue`, for one this screen has no remedy of its own for.
fn elsewhere(issue: &PreflightIssue) -> Option<&RemediationAction> {
    let own = matches!(
        issue.kind,
        PreflightIssueKind::Provider { .. } | PreflightIssueKind::OverrideInvalid { .. }
    );
    issue.remediation.as_ref().filter(|action| match action {
        RemediationAction::EditExecution { scope } => {
            matches!(scope.as_str(), "project" | "person")
        }
        _ if own => false,
        // The other layers belong to the machine and the organization: no screen edits them.
        RemediationAction::EditConfig { scope } => matches!(scope.as_str(), "project" | "person"),
        _ => true,
    })
}

// The script's crate builds on Unix alone.
#[cfg(unix)]
#[cfg(test)]
mod tests;
