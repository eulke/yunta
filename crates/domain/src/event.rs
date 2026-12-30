//! Closed append-only event log types, coarse public events, structured failures,
//! and the public JSON Schema registry.
//!
//! Every [`Failure`] variant carries typed data and explicitly declares who routes
//! it (`Workflow` vs `Engine`), which `check` reads directly so mechanical failure
//! coverage never drifts from the event model.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{KnownCli, RunConfig, RunnerConfig};
use crate::document::{
    DocumentKind, FindingLocation, FindingSeverity, PackManifest, PacksLock, Part, Passage,
    Receipt, RejudgmentReceipt, SpecDocument,
};
use crate::id::{
    DecisionId, Digest, EnvName, FindingId, GateId, LeaseEpoch, LeaseId, NodePath, OptionId,
    OutputName, ProjectId, ProviderId, RunId, RunnerName, Seq, SessionId, SourceId, StepId, TaskId,
    Timestamp, WorkerId, WorkflowName,
};
use crate::model::{ModelPick, PickedModel, RunModels, RunnerVersions};
use crate::outside_plan::{AnsweredBy, OutsideAnswer, OutsideFile, PickedForPlan};
use crate::project_limit::ProjectLimit;
use crate::session_model::{ModelSaid, RelayCause, StandInView};
use crate::spend::{Billing, Measure, Spend, SpendLimit};

/// Lifecycle state of a run derived by folding the event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    /// A person is asked, also while other steps work.
    Waiting,
    /// Nobody is asked and nothing works: a day has to come, and the run goes on by itself.
    Held,
    Stopped,
    Finished,
    Closed,
}

impl RunStatus {
    /// Whether this state is terminal (no further events may be appended).
    pub fn is_final(self) -> bool {
        matches!(self, Self::Finished | Self::Closed)
    }

    /// Whether the run is neither stopped nor over: it works, asks a person or waits for a day.
    /// Not whether something of it works now, which [`Self::Running`] says.
    #[must_use]
    pub const fn is_live(self) -> bool {
        match self {
            Self::Running | Self::Waiting | Self::Held => true,
            Self::Stopped | Self::Finished | Self::Closed => false,
        }
    }

    /// Whether the run goes on with nobody to answer: it works, or a day has to come.
    #[must_use]
    pub const fn goes_on_by_itself(self) -> bool {
        matches!(self, Self::Running | Self::Held)
    }

    /// Canonical lowercase snake_case wire label of this status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Held => "held",
            Self::Stopped => "stopped",
            Self::Finished => "finished",
            Self::Closed => "closed",
        }
    }
}

/// Typed reason a run entered [`RunStatus::Stopped`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    Person,
    /// Somebody answered that the run stops at a limit of its own, or of one of its steps.
    Cap {
        cap: CapKind,
    },
    /// The organization's limit for the project. No grant to the run raises it.
    ProjectLimit(ProjectLimit),
    ProviderLimit {
        come_back_at: Timestamp,
    },
    EngineFault {
        fault_id: String,
    },
}

impl StopReason {
    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        match self {
            Self::ProjectLimit(limit) => Self::ProjectLimit(limit.without_prices()),
            Self::Person
            | Self::Cap { .. }
            | Self::ProviderLimit { .. }
            | Self::EngineFault { .. } => self,
        }
    }
}

/// Terminal outcome of a finished run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    Delivered,
    NoChanges,
}

/// The earlier run a run follows, and whose change that leaves in its start, as its event says.
/// Not a call, whose workflow is part of the run that calls it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunFollows {
    /// The run the person followed.
    pub run: RunId,
    /// The run whose change the first commit holds while no base of the project a run could start
    /// from has it, so what this one delivers holds both: `run`, or the one `run` started from
    /// when it left no change of its own. Absent when such a base has the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub includes: Option<RunId>,
}

/// What the gate and the pull request say of a run that started from the change of another: the
/// gate's diff leaves that change out, and what a person approves there delivers both.
#[must_use]
pub fn included_change(events: &[Event]) -> Option<String> {
    events.iter().find_map(|event| match &event.body {
        EventBody::RunFollows {
            includes: Some(run),
            ..
        } => Some(format!("Includes the change of {}", run.short_id())),
        _ => None,
    })
}

/// Who initiated an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Person,
    Agent,
    Bridge,
    Schedule,
    Engine,
    System,
}

/// Which client interface originated an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Cli,
    Tui,
    Mcp,
    Web,
    Desktop,
    Bridge,
    Engine,
}

/// Actor metadata attached to every event envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Actor {
    pub kind: ActorKind,
    pub id: String,
    pub via: Surface,
    #[serde(default)]
    pub relayed_by: Option<String>,
}

impl Actor {
    /// Engine actor helper for internal transitions.
    pub fn engine() -> Self {
        Self {
            kind: ActorKind::Engine,
            id: "engine".to_string(),
            via: Surface::Engine,
            relayed_by: None,
        }
    }

    /// Schedule actor helper for cron-triggered workflow firings.
    pub fn schedule(name: impl Into<String>) -> Self {
        Self {
            kind: ActorKind::Schedule,
            id: format!("schedule:{}", name.into()),
            via: Surface::Engine,
            relayed_by: None,
        }
    }

    /// Person actor helper for tests and examples.
    pub fn person(id: impl Into<String>, via: Surface) -> Self {
        Self {
            kind: ActorKind::Person,
            id: id.into(),
            via,
            relayed_by: None,
        }
    }
}

/// Append-only event envelope stored per run in `(run, seq)` order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Event {
    pub run: RunId,
    pub seq: Seq,
    pub at: Timestamp,
    pub actor: Actor,
    pub body: EventBody,
}

/// Who routes a given [`FailureKind`]. `check` reads this directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureRouteOwner {
    /// Workflow `on_failure` (node or `defaults`) must declare a route.
    Workflow,
    /// Engine owns the transition: `check` asks for no route, a route the workflow declares
    /// still applies, and with none the failure decision opens.
    Engine,
    /// Engine applies built-in recovery/fallback first, then falls back to workflow route.
    EngineThenWorkflow,
}

/// Closed set of failure discriminants matching `on_failure` keys.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Criteria,
    Guards,
    Scope,
    Protected,
    Silenced,
    Document,
    Findings,
    Notes,
    TestsOwed,
    Command,
    Merge,
    Forge,
    Session,
    Independence,
    Contested,
    Cap,
    Checkout,
    Interrupted,
    Infra,
    LaunchRefused,
}

impl FailureKind {
    /// Canonical `on_failure` key name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Criteria => "criteria",
            Self::Guards => "guards",
            Self::Scope => "scope",
            Self::Protected => "protected",
            Self::Silenced => "silenced",
            Self::Document => "document",
            Self::Findings => "findings",
            Self::Notes => "notes",
            Self::TestsOwed => "tests_owed",
            Self::Command => "command",
            Self::Merge => "merge",
            Self::Forge => "forge",
            Self::Session => "session",
            Self::Independence => "independence",
            Self::Contested => "contested",
            Self::Cap => "cap",
            Self::Checkout => "checkout",
            Self::Interrupted => "interrupted",
            Self::Infra => "infra",
            Self::LaunchRefused => "launch_refused",
        }
    }

    /// Parses an `on_failure` key into a [`FailureKind`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "criteria" => Some(Self::Criteria),
            "guards" => Some(Self::Guards),
            "scope" => Some(Self::Scope),
            "protected" => Some(Self::Protected),
            "silenced" => Some(Self::Silenced),
            "document" => Some(Self::Document),
            "findings" => Some(Self::Findings),
            "notes" => Some(Self::Notes),
            "tests_owed" => Some(Self::TestsOwed),
            "command" => Some(Self::Command),
            "merge" => Some(Self::Merge),
            "forge" => Some(Self::Forge),
            "session" => Some(Self::Session),
            "independence" => Some(Self::Independence),
            "contested" => Some(Self::Contested),
            "cap" => Some(Self::Cap),
            "checkout" => Some(Self::Checkout),
            "interrupted" => Some(Self::Interrupted),
            "infra" => Some(Self::Infra),
            "launch_refused" => Some(Self::LaunchRefused),
            _ => None,
        }
    }

    /// Declares who owns routing for this failure kind. Any step can have its launch refused, so
    /// `check` asks no workflow to route `launch_refused`; with no route the failure decision
    /// opens. It asks for none of `independence` either: which models the reviewers of a step have
    /// is up to the configuration and to the person, who picks another one there.
    pub fn routed_by(self) -> FailureRouteOwner {
        match self {
            Self::Criteria
            | Self::Guards
            | Self::Scope
            | Self::Protected
            | Self::Silenced
            | Self::Document
            | Self::Findings
            | Self::Command
            | Self::Merge
            | Self::Forge => FailureRouteOwner::Workflow,
            Self::Session | Self::Infra => FailureRouteOwner::EngineThenWorkflow,
            Self::Notes
            | Self::TestsOwed
            | Self::Independence
            | Self::Contested
            | Self::Cap
            | Self::Checkout
            | Self::Interrupted
            | Self::LaunchRefused => FailureRouteOwner::Engine,
        }
    }

    /// Whether `check` requires a route in `on_failure` (or `defaults.on_failure`) when a node can produce it.
    pub fn requires_workflow_route(self) -> bool {
        matches!(
            self.routed_by(),
            FailureRouteOwner::Workflow | FailureRouteOwner::EngineThenWorkflow
        )
    }
}

/// Specific cause of a `session` failure, from the source that knows it: the CLI's protocol, the
/// egress proxy, a TLS handshake the daemon makes itself, or the login file. Each cause renders
/// its message and fix once; the step's failure decision shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum SessionFailureCause {
    Died,
    Silent,
    RefusedAuthentication,
    RefusedModel,
    /// The model does not take a request that was flagged as unsafe, and the work goes to
    /// whoever comes after it.
    FlaggedRequest,
    /// The CLI moved to `stand_in`, a model that the organization does not allow. `detail` says it
    /// in whole sentences, with the rule.
    DisallowedModel {
        stand_in: StandInView,
        detail: String,
    },
    /// Opening or handshaking with the provider CLI timed out before the session became ready.
    StartupTimeout,
    /// Spawning the provider CLI child process failed (missing or non-executable binary).
    ProcessSpawnFailed,
    /// The execution sandbox refused to start the session.
    SandboxRefused {
        detail: String,
    },
    /// Organization policy refused the configured provider or model for this session.
    PolicyRefused {
        rule: String,
        detail: String,
    },
    /// The provider turn stopped at `max_tokens` before finishing the step.
    TurnTruncated,
    /// Rendering the step prompt failed before starting or continuing the session.
    PromptRenderFailed {
        detail: String,
    },
    /// The provider process exited unexpectedly with an optional numeric status code.
    ProcessExited {
        exit_code: Option<i32>,
    },
    /// The CLI's own words for why it stopped, as it said them, followed by what the egress
    /// proxy recorded for the provider's hosts. Nothing in the words decides a cause.
    RefusedFinal {
        detail: String,
    },
    Unreachable,
    QuotaExhausted,
    ContextExhausted,
    Limit {
        come_back_at: Timestamp,
    },
    /// After the session failed with no cause from the proxy or the CLI's protocol, a TLS
    /// handshake the daemon made to `host` through the session's exit, with the roots the session
    /// was given, found its certificate's issuer unknown. `gateway` says how the host was named:
    /// absent for one of the CLI's public hosts.
    UntrustedCertificate {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway: Option<crate::launch::GatewaySource>,
    },
    /// The account the person's login file names changed while the session ran: the session
    /// may replace the file on a token refresh, and a refresh keeps the account. Holds no
    /// account.
    LoginAccountChanged {
        provider: ProviderId,
    },
}

impl SessionFailureCause {
    /// Whether the work of a session it ended goes to the next one of its line: the same model
    /// would meet it again, and another one may not.
    #[must_use]
    pub const fn hands_over(&self) -> bool {
        match self {
            Self::QuotaExhausted
            | Self::RefusedAuthentication
            | Self::RefusedModel
            | Self::FlaggedRequest
            | Self::DisallowedModel { .. } => true,
            Self::Died
            | Self::Silent
            | Self::StartupTimeout
            | Self::ProcessSpawnFailed
            | Self::SandboxRefused { .. }
            | Self::PolicyRefused { .. }
            | Self::TurnTruncated
            | Self::PromptRenderFailed { .. }
            | Self::ProcessExited { .. }
            | Self::RefusedFinal { .. }
            | Self::Unreachable
            | Self::ContextExhausted
            | Self::Limit { .. }
            | Self::UntrustedCertificate { .. }
            | Self::LoginAccountChanged { .. } => false,
        }
    }

    /// What happened, as every screen shows it. `remote` redacts host paths, private endpoints,
    /// and internal rule identifiers.
    #[must_use]
    pub fn message(&self, remote: bool) -> String {
        match self {
            Self::Died => "the provider process exited".to_string(),
            Self::Silent => "the provider stopped responding".to_string(),
            Self::RefusedAuthentication => "the provider refused the credential".to_string(),
            Self::RefusedModel => "the provider refused the model".to_string(),
            Self::FlaggedRequest => format!("the model {}", RelayCause::Flagged.words()),
            Self::DisallowedModel { detail, .. } => detail.clone(),
            Self::StartupTimeout => "the provider session timed out while starting".to_string(),
            Self::ProcessSpawnFailed => "the provider process could not start".to_string(),
            Self::SandboxRefused { detail } => {
                if remote {
                    "the execution sandbox refused to start the session".to_string()
                } else {
                    format!("the execution sandbox refused to start the session: {detail}")
                }
            }
            Self::PolicyRefused { detail, .. } => {
                if remote {
                    "organization policy does not allow this session".to_string()
                } else {
                    detail.clone()
                }
            }
            Self::TurnTruncated => {
                "the provider stopped because the response reached the token limit before finishing"
                    .to_string()
            }
            Self::PromptRenderFailed { detail } => {
                if remote {
                    "the step prompt could not be rendered".to_string()
                } else {
                    format!("the step prompt could not be rendered: {detail}")
                }
            }
            Self::ProcessExited { exit_code } => match exit_code {
                Some(code) => format!("the provider process exited unexpectedly (code {code})"),
                None => "the provider process exited unexpectedly".to_string(),
            },
            Self::RefusedFinal { .. } if remote => "the provider session failed".to_string(),
            Self::RefusedFinal { detail } => detail
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("the provider session failed")
                .to_string(),
            Self::Unreachable => "the provider could not be reached".to_string(),
            Self::QuotaExhausted => "the provider account's quota is exhausted".to_string(),
            Self::ContextExhausted => "the session's context window is exhausted".to_string(),
            Self::Limit { .. } => "the provider's rate limit was reached".to_string(),
            Self::UntrustedCertificate { host, gateway } => {
                let shown = if remote && *gateway == Some(crate::launch::GatewaySource::Dynamic) {
                    crate::launch::REDACTED_ORIGIN
                } else {
                    host.as_str()
                };
                format!(
                    "`{shown}` presents a certificate whose issuer the roots the session was given do not hold"
                )
            }
            Self::LoginAccountChanged { provider } => {
                format!("the account of the `{provider}` login changed while the session ran")
            }
        }
    }

    /// Scrubs the stored fields too, since event readers can inspect more than the headline.
    fn redact_for_remote(&mut self) {
        match self {
            Self::UntrustedCertificate {
                host,
                gateway: Some(crate::launch::GatewaySource::Dynamic),
            } => *host = crate::launch::REDACTED_ORIGIN.to_string(),
            Self::SandboxRefused { detail } => {
                *detail = "sandbox policy refused session launch".to_string();
            }
            Self::PromptRenderFailed { detail } => {
                *detail = "step prompt rendering failed".to_string();
            }
            Self::PolicyRefused { .. } => {
                *self = Self::PolicyRefused {
                    rule: "policy_denied".into(),
                    detail: self.message(true),
                };
            }
            Self::RefusedFinal { .. } => {
                *self = Self::RefusedFinal {
                    detail: self.message(true),
                };
            }
            _ => {}
        }
    }

    /// What the person does about it, when the source knows; `None` when only the CLI's words
    /// say what happened. `remote` omits machine-local guidance.
    #[must_use]
    pub fn fix(&self, remote: bool) -> Option<String> {
        match self {
            Self::StartupTimeout => Some(
                "check provider connectivity and authentication, then retry".to_string(),
            ),
            Self::ProcessSpawnFailed => Some(if remote {
                "ask the daemon operator to verify the provider binary installation, then retry"
                    .to_string()
            } else {
                "verify the provider binary is installed and executable (`yunta doctor`), then retry"
                    .to_string()
            }),
            Self::SandboxRefused { .. } => Some(if remote {
                "ask the daemon operator to check sandbox configuration, then retry".to_string()
            } else {
                "check sandbox configuration and permissions (`yunta doctor`), then retry"
                    .to_string()
            }),
            Self::PolicyRefused { .. } => Some(
                "choose an allowed provider or model, or ask an administrator to update organization policy"
                    .to_string(),
            ),
            Self::TurnTruncated => Some(
                "retry to continue from the current worktree, or split the step into smaller tasks"
                    .to_string(),
            ),
            Self::PromptRenderFailed { .. } => {
                Some("fix the workflow prompt template or missing input, then retry".to_string())
            }
            Self::ProcessExited { .. } => Some(if remote {
                "retry the step, or ask the daemon operator to inspect daemon logs".to_string()
            } else {
                "retry the step, or inspect daemon logs for process output".to_string()
            }),
            Self::UntrustedCertificate { .. } => Some(if remote {
                "ask the daemon operator to configure `network.ca_bundle` for that issuer, then retry"
                    .to_string()
            } else {
                "point `network.ca_bundle` in machine, organization, or person config at a PEM file holding that issuer, then retry"
                    .to_string()
            }),
            Self::LoginAccountChanged { provider } => Some(format!(
                "log the `{provider}` CLI in as the account the run should use, then retry; `providers.{provider}.secrets` keeps a session off the login"
            )),
            Self::Died
            | Self::Silent
            | Self::RefusedAuthentication
            | Self::RefusedModel
            | Self::FlaggedRequest
            | Self::DisallowedModel { .. }
            | Self::RefusedFinal { .. }
            | Self::Unreachable
            | Self::QuotaExhausted
            | Self::ContextExhausted
            | Self::Limit { .. } => None,
        }
    }
}

/// A limit that stops a node when the node reaches it. Each variant's amount, in a failure and
/// in a grant, is in the unit named here; a person writes and reads it in the cap's
/// `grant::Notation` instead.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CapKind {
    /// Millionths of a dollar the run may cost.
    Cost,
    /// Tokens the run may use.
    Tokens,
    /// Millionths of a dollar one session may cost, by the run's limit or by its step's own.
    SessionCost,
    /// Tokens one session may use, by the run's limit or by its step's own.
    SessionTokens,
    /// Milliseconds a node's turns or its session's process may run.
    WallTime,
    /// The visits the run makes to all its nodes.
    Visits,
    /// Bytes of memory a session's process may hold.
    Memory,
    /// Processes a session's process tree may hold.
    Processes,
    /// Bytes the working tree may hold when a session closes.
    Disk,
}

impl CapKind {
    /// Whether the cap is the run's alone, so a grant of it never names a node. Every node takes from
    /// what the run may use, and what one session may use is a cap of its own. Every visit counts
    /// toward the same number, so one granted to a node alone would leave the next node at the
    /// limit.
    #[must_use]
    pub const fn belongs_to_run(self) -> bool {
        matches!(self, Self::Cost | Self::Tokens | Self::Visits)
    }

    /// The cap of what a whole run may use, in `measure`.
    #[must_use]
    pub const fn of_run(measure: Measure) -> Self {
        match measure {
            Measure::Cost => Self::Cost,
            Measure::Tokens => Self::Tokens,
        }
    }

    /// The cap of what one session may use, in `measure`.
    #[must_use]
    pub const fn of_session(measure: Measure) -> Self {
        match measure {
            Measure::Cost => Self::SessionCost,
            Measure::Tokens => Self::SessionTokens,
        }
    }

    /// The cap of the whole run that `amount`, as a person writes it, raises when nobody names one:
    /// what the run may cost when it is in dollars, as `$7`, and its tokens otherwise.
    #[must_use]
    pub fn of_amount(amount: &str) -> Self {
        Self::of_run(match amount.trim_start().starts_with('$') {
            true => Measure::Cost,
            false => Measure::Tokens,
        })
    }

    /// What it counts, when it is a cap of what agents use.
    #[must_use]
    pub const fn measure(self) -> Option<Measure> {
        match self {
            Self::Cost | Self::SessionCost => Some(Measure::Cost),
            Self::Tokens | Self::SessionTokens => Some(Measure::Tokens),
            Self::WallTime | Self::Visits | Self::Memory | Self::Processes | Self::Disk => None,
        }
    }

    /// Every cap, in declaration order.
    pub const ALL: [Self; 9] = [
        Self::Cost,
        Self::Tokens,
        Self::SessionCost,
        Self::SessionTokens,
        Self::WallTime,
        Self::Visits,
        Self::Memory,
        Self::Processes,
        Self::Disk,
    ];

    /// The cap's name as events, parameters and the command line spell it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cost => "cost",
            Self::Tokens => "tokens",
            Self::SessionCost => "session_cost",
            Self::SessionTokens => "session_tokens",
            Self::WallTime => "wall_time",
            Self::Visits => "visits",
            Self::Memory => "memory",
            Self::Processes => "processes",
            Self::Disk => "disk",
        }
    }
}

impl std::fmt::Display for CapKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CapKind {
    type Err = String;

    /// Reads a cap by its name, taking `-` for `_` (`wall-time` is `wall_time`).
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let name = raw.trim().to_ascii_lowercase().replace('-', "_");
        Self::ALL
            .into_iter()
            .find(|cap| cap.as_str() == name)
            .ok_or_else(|| {
                let names: Vec<&str> = Self::ALL.iter().map(|cap| cap.as_str()).collect();
                format!("unknown cap `{raw}`; expected one of {}", names.join(", "))
            })
    }
}

/// Structured note identity referenced by `notes` failures and `note_answered`.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct NoteKey {
    pub decision: DecisionId,
    pub part: Part,
    #[serde(default)]
    pub passage: Option<Passage>,
    pub author: String,
}

/// Closed set of forge or branch push operations recorded in [`Failure::Forge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForgeAction {
    OpenPullRequest,
    UpdatePullRequest,
    RenderPullRequestTitle,
    PushBranch,
}

impl ForgeAction {
    /// Plain-English action phrase for user-facing failure sentences.
    #[must_use]
    pub fn describe(self, target: Option<&str>) -> String {
        match self {
            Self::OpenPullRequest => "open a pull request".to_string(),
            Self::UpdatePullRequest => match target {
                Some(target) if !target.trim().is_empty() => {
                    format!("update pull request {target}")
                }
                _ => "update the pull request".to_string(),
            },
            Self::RenderPullRequestTitle => "render the pull request title".to_string(),
            Self::PushBranch => match target {
                Some(target) if !target.trim().is_empty() => format!("push `{target}`"),
                _ => "push the branch".to_string(),
            },
        }
    }
}

fn deserialize_forge_action<'de, D>(deserializer: D) -> Result<ForgeAction, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    if raw == "push" || raw.starts_with("push ") {
        return Ok(ForgeAction::PushBranch);
    }
    ForgeAction::deserialize(serde::de::IntoDeserializer::into_deserializer(raw))
}

/// Typed infrastructure failure cause recorded on [`Failure::Infra`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum InfraCause {
    CheckUnavailable {
        detail: String,
    },
    CheckoutMismatch {
        detail: String,
    },
    UsageUnconfirmed {
        detail: String,
    },
    WorkspacePrepFailed {
        detail: String,
    },
    BudgetUnavailable {
        detail: String,
    },
    RunnerMissing,
    /// Fallback for historical event-log records lacking a typed `cause`.
    Other {
        detail: String,
    },
}

impl InfraCause {
    /// Plain-English headline rendered in run threads.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::CheckUnavailable { detail } => format!("Its checks could not run: {detail}"),
            Self::CheckoutMismatch { .. } => {
                "Review checkout does not match the run candidate".to_string()
            }
            Self::UsageUnconfirmed { .. } => {
                "Provider usage was not confirmed before interruption".to_string()
            }
            Self::WorkspacePrepFailed { detail } => {
                if detail.trim().is_empty() {
                    "Could not prepare workspace sources or knowledge".to_string()
                } else {
                    format!("Could not prepare workspace sources or knowledge: {detail}")
                }
            }
            Self::BudgetUnavailable { detail } => detail.clone(),
            Self::RunnerMissing => "The step has no runner to launch.".to_string(),
            Self::Other { detail } => detail.clone(),
        }
    }

    /// Optional plain-English recovery instruction.
    #[must_use]
    pub fn fix(&self) -> Option<String> {
        match self {
            Self::CheckoutMismatch { .. } => {
                Some("Restore the checkout to the candidate commit before retrying.".to_string())
            }
            Self::UsageUnconfirmed { .. } => Some(
                "The reservation and undelivered instructions are saved; retry to continue."
                    .to_string(),
            ),
            Self::WorkspacePrepFailed { .. } => Some(
                "Verify workspace sources and knowledge configuration, then retry.".to_string(),
            ),
            Self::BudgetUnavailable { .. } => {
                Some("Check active run limits and turn status, then retry.".to_string())
            }
            Self::RunnerMissing => {
                Some("Configure a runner for this step, then retry.".to_string())
            }
            Self::CheckUnavailable { .. } | Self::Other { .. } => None,
        }
    }

    /// Decision question shown for a failure decision on `node`.
    #[must_use]
    pub fn decision_question(&self, node: &NodePath) -> String {
        match self {
            Self::CheckUnavailable { detail } => format!("Check unavailable on {node}. {detail}"),
            Self::CheckoutMismatch { .. } => format!(
                "Review checkout does not match the run candidate on {node}. Restore the checkout to the candidate commit before retrying."
            ),
            Self::UsageUnconfirmed { .. } => format!(
                "Provider usage was not confirmed before interruption on {node}. The reservation and undelivered instructions are saved; retry to continue."
            ),
            Self::WorkspacePrepFailed { detail } => {
                format!("Could not prepare workspace sources or knowledge on {node}: {detail}")
            }
            Self::BudgetUnavailable { detail } => {
                format!("Could not confirm turn budget on {node}: {detail}")
            }
            Self::RunnerMissing => format!("{node} has no runner to launch."),
            Self::Other { detail } => format!("Infrastructure failure on {node}. {detail}"),
        }
    }
}

/// Closed typed failure enum carried by `node_failed`. Never text-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Failure {
    Criteria {
        red: Vec<String>,
    },
    Guards {
        red: Vec<String>,
    },
    Scope {
        paths: Vec<String>,
    },
    Protected {
        paths: Vec<(String, String)>,
    },
    Silenced {
        lines: Vec<String>,
    },
    Document {
        output: OutputName,
        problems: Vec<String>,
    },
    Findings {
        severity: FindingSeverity,
        open_count: u32,
    },
    Notes {
        unanswered: Vec<NoteKey>,
    },
    /// A review said nothing of tests from before the run that changed or are gone. Not
    /// `Criteria`: no test failed.
    TestsOwed {
        paths: Vec<String>,
    },
    Command {
        exit_code: Option<i32>,
        output: Option<Digest>,
    },
    Merge {
        conflicts: Vec<String>,
        broken_criteria: Vec<String>,
    },
    Forge {
        #[serde(deserialize_with = "deserialize_forge_action")]
        action: ForgeAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        response: String,
        no_changes: bool,
    },
    Session {
        cause: SessionFailureCause,
    },
    /// The reviews of a step are not by the different models or providers its `independence` asks
    /// for, or nobody can tell. Not `Guards`: no check of the project broke.
    Independence {
        /// In words that follow `review failed: `, such as `both logic and compatibility ran on
        /// Haiku 5.5, and this step asks for different models.`
        reason: String,
    },
    Contested {
        criterion: String,
        reason: String,
    },
    Cap(LimitStop),
    Checkout {
        expected: String,
        found: String,
    },
    Interrupted {
        step: StepId,
        network: Vec<String>,
        secrets: Vec<String>,
    },
    #[serde(deserialize_with = "deserialize_infra_failure")]
    Infra {
        cause: InfraCause,
        retries: u32,
    },
    /// A launch of the step was refused before any process started: a configuration layer,
    /// the trust store, a secret or the provider stopped it. The same for every launch kind (a
    /// session, a command, a check, a proof, an environment seed), and not something the step
    /// did, so a route for `session` or `command` never takes it. A person repairs each issue
    /// and retries; the fallback runners are not tried, because the cause is this machine's.
    LaunchRefused {
        issues: Vec<crate::launch::LaunchIssue>,
    },
}

/// An infrastructure failure in the log can carry a plain `detail` in place of a typed `cause`.
fn deserialize_infra_failure<'de, D>(deserializer: D) -> Result<(InfraCause, u32), D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct InfraFailure {
        cause: Option<InfraCause>,
        detail: Option<String>,
        retries: u32,
    }

    let failure = InfraFailure::deserialize(deserializer)?;
    let cause = match (failure.cause, failure.detail) {
        (Some(cause), _) => cause,
        (None, Some(detail)) => InfraCause::Other { detail },
        (None, None) => return Err(serde::de::Error::missing_field("cause")),
    };
    Ok((cause, failure.retries))
}

impl Failure {
    /// The limit that stopped the step, when one did.
    #[must_use]
    pub const fn limit_stop(&self) -> Option<LimitStop> {
        if let Self::Cap(stop) = self {
            Some(*stop)
        } else {
            None
        }
    }

    /// Returns the [`FailureKind`] discriminant for routing and checking.
    pub fn kind(&self) -> FailureKind {
        match self {
            Self::Criteria { .. } => FailureKind::Criteria,
            Self::Guards { .. } => FailureKind::Guards,
            Self::Scope { .. } => FailureKind::Scope,
            Self::Protected { .. } => FailureKind::Protected,
            Self::Silenced { .. } => FailureKind::Silenced,
            Self::Document { .. } => FailureKind::Document,
            Self::Findings { .. } => FailureKind::Findings,
            Self::Notes { .. } => FailureKind::Notes,
            Self::TestsOwed { .. } => FailureKind::TestsOwed,
            Self::Command { .. } => FailureKind::Command,
            Self::Merge { .. } => FailureKind::Merge,
            Self::Forge { .. } => FailureKind::Forge,
            Self::Session { .. } => FailureKind::Session,
            Self::Independence { .. } => FailureKind::Independence,
            Self::Contested { .. } => FailureKind::Contested,
            Self::Cap { .. } => FailureKind::Cap,
            Self::Checkout { .. } => FailureKind::Checkout,
            Self::Interrupted { .. } => FailureKind::Interrupted,
            Self::Infra { .. } => FailureKind::Infra,
            Self::LaunchRefused { .. } => FailureKind::LaunchRefused,
        }
    }

    /// The keys of a workflow's `on_failure` that may take this failure, the nearest first: its own
    /// kind, then `*`. A session lost to a cause that [`SessionFailureCause::hands_over`], once
    /// nobody was left in its line, never takes a route or an automatic retry: the cause is the
    /// account's, the organization's or the model's, not the step's, and a retry meets it again. Its
    /// failure decision opens, where a person can pick another model or apply another runner.
    ///
    /// Reviews that share a model take only a route written for that. No work is at fault, so `*`
    /// would send good work back, or make the same review again on the same model.
    ///
    /// A refused launch does take a route, because a workflow may send it to another node. An
    /// automatic retry of one is bounded by the route's count. When the refusal came before the
    /// step's own process, a session or a command, started, the retry starts none and meets the
    /// same refusal; when a check that closes a session was refused, the retry runs that
    /// session again before it meets the refusal.
    #[must_use]
    pub fn route_keys(&self) -> Vec<&'static str> {
        let own = self.kind().as_str();
        match self {
            Self::Session { cause } if cause.hands_over() => Vec::new(),
            Self::Independence { .. } => vec![own],
            _ => vec![own, "*"],
        }
    }
}

/// Phase in which a criterion was judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CriterionPhase {
    Base,
    Proof,
    Head,
    Delivered,
}

/// Result of judging one criterion or guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CriterionVerdict {
    Green,
    Red { exit_code: i32 },
    NoResult { cause: String },
    Skipped { reason: String },
}

impl CriterionVerdict {
    /// A check that did not apply is no failure.
    #[must_use]
    pub const fn passed(&self) -> bool {
        matches!(self, Self::Green | Self::Skipped { .. })
    }
}

/// Per-criterion judgment entry recorded in `criteria_judged` and `delivery_judged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CriterionJudgment {
    pub name: String,
    pub verdict: CriterionVerdict,
    #[serde(default)]
    pub output: Option<Digest>,
    pub duration_ms: u64,
    pub reused: bool,
    pub phase: CriterionPhase,
    #[serde(default)]
    pub red_on_base: bool,
}

/// Closed set of decision kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    Gate,
    /// The forge supplies evidence for this gate. No reader can answer it.
    PullRequest,
    Questions,
    /// Whether a step takes a file its plan does not name.
    OutsidePlan,
    Contest,
    JudgeChange,
    Failure,
    Cap,
    Reopen,
    /// Whether a step of a plan starts, asked where the plan says a person says so.
    StartStep,
    /// Whether a step somebody else does is done.
    StepDone,
}

/// One step of the plan a node builds. Not a `StepId`, which names a move of the scheduler.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct TaskRef {
    pub node: NodePath,
    pub task: TaskId,
    /// Sequence of the `DocumentAccepted` the plan comes from, which is what tells this step from
    /// one of the same name in the plan that replaces it.
    pub plan: Seq,
}

/// What a step that waits for a time waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HoldCause {
    /// The time the plan leaves after the steps before it.
    AfterSteps,
    /// A day the plan names.
    Day,
}

/// Who closed a step of a plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum TaskCloser {
    /// The engine, which judged its criteria.
    #[default]
    Engine,
    /// A person who said that a step somebody else does is done. It has no commit.
    Person { decision: DecisionId },
}

impl TaskCloser {
    fn is_engine(&self) -> bool {
        *self == Self::Engine
    }
}

/// One option offered (or withheld with reason) on an opened decision menu.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionOption {
    pub id: OptionId,
    pub label: String,
    pub offered: bool,
    #[serde(default)]
    pub withheld_reason: Option<String>,
    #[serde(default)]
    pub to: Option<NodePath>,
}

impl DecisionOption {
    /// Whether to pick it is to say yes: the run goes on from here and sends nothing back.
    #[must_use]
    pub const fn says_yes(&self) -> bool {
        self.offered && self.to.is_none()
    }
}

/// How a decision was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecisionResolutionHow {
    Person,
    Recommendation,
    Fit,
    Start,
    Forge,
    Rule,
    Expiry,
}

/// What the engine answers to a question about a step of a plan, once the node works on another
/// plan. No menu offers it.
pub const PLAN_REPLACED: &str = "replaced";

impl DecisionResolutionHow {
    /// Canonical lowercase label for how a decision was resolved.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Recommendation => "recommendation",
            Self::Fit => "fit",
            Self::Start => "start",
            Self::Forge => "forge",
            Self::Rule => "rule",
            Self::Expiry => "expiry",
        }
    }
}

/// What took the run from one step to another. The log has it as text: `command` for a step that
/// failed that way and whose `on_failure` names the other, `gate:adjust` for the option of a
/// decision that leads to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub enum RouteRule {
    Failure(FailureKind),
    Option {
        of: RoutingDecision,
        option: OptionId,
    },
}

/// A decision with options that lead to a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingDecision {
    Gate,
    /// A gate that nobody answered in time, which took its default.
    GateExpiry,
    Failure,
    Reopen,
}

impl RoutingDecision {
    const ALL: [Self; 4] = [Self::Gate, Self::GateExpiry, Self::Failure, Self::Reopen];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Gate => "gate",
            Self::GateExpiry => "gate_expiry",
            Self::Failure => "failure",
            Self::Reopen => "reopen",
        }
    }
}

impl std::fmt::Display for RouteRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failure(kind) => f.write_str(kind.as_str()),
            Self::Option { of, option } => write!(f, "{}:{option}", of.as_str()),
        }
    }
}

impl From<RouteRule> for String {
    fn from(rule: RouteRule) -> Self {
        rule.to_string()
    }
}

impl TryFrom<String> for RouteRule {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let rule = match text.split_once(':') {
            None => FailureKind::parse(&text).map(Self::Failure),
            Some((decision, option)) => {
                let mut each = RoutingDecision::ALL.into_iter();
                let of = each.find(|each| each.as_str() == decision);
                let option = OptionId::parse(option).ok();
                of.zip(option)
                    .map(|(of, option)| Self::Option { of, option })
            }
        };
        rule.ok_or_else(|| format!("`{text}` names no failure and no option of a decision"))
    }
}

/// Kind of scheduled deadline that fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeadlineKind {
    DecisionExpiry,
    ComeBack,
    /// The time a held step waits for, which its `task_held` event says.
    TaskHold,
}

/// Hook lifecycle moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HookMoment {
    Before,
    After,
    Failed,
    Finished,
    Attention,
}

/// Outcome of a hook step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HookResult {
    Passed,
    Failed { exit_code: i32 },
    TimedOut,
    Interrupted,
}

/// Classification of a flaky test diagnosis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FlakeClass {
    InfraFlake,
    PreexistingBaseFlake,
    NewCriterionFlake,
}

/// Kind of federated knowledge consultation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeOp {
    DocGet,
    IndexSearch,
    RagSearch,
}

/// Status of a federated knowledge consultation (only `Ok` replays as cached hit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeStatus {
    Ok,
    Timeout,
    Error,
}

/// Reason a remote worker lease ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkerReleaseReason {
    Completed,
    Parked,
    Preempted,
}

/// Read binding recorded when a node visit starts (`visit_number`, `digest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadBinding {
    pub read: String,
    pub visit: u32,
    pub digest: Digest,
}

/// Durable inputs to an interrupted three-way task merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskRepair {
    pub previous_base: String,
    pub task_commit: String,
}

/// Measured turn activity. Reasoning is a subset of output when reported.
/// Tool counts and prompt byte lengths never include tool arguments or content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnMetrics {
    /// Sequence of the start that owns these counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<u64>,
    /// A partial snapshot after loss of contact keeps the allocation open.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsettled: bool,
    /// Provider counters do not reconcile or the turn ends without a usage report.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncertain: bool,
    /// Who pays for it. Absent when nothing its CLI said tells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
    /// Bytes of supplied context by source. Includes no document content.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prompt_parts: BTreeMap<String, u64>,
    pub prompt_bytes: u64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub repair: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_effort: Option<String>,
}

/// Ownership and remaining exposure of a paid turn. The log sequence identifies
/// one attempt even if a new session derives the same workflow step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnAllocation {
    pub node: NodePath,
    pub visit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RunnerName>,
    /// Includes a writer planning its own work before individual tasks exist.
    pub implementation: bool,
    /// What the turn sets aside of the run's limit until it says what it used. Nothing in a
    /// session with no limit of its own.
    #[serde(default, skip_serializing_if = "SpendLimit::is_none")]
    pub reserved: SpendLimit,
}

/// Reference to a previously accepted document passed into a `kind: call` sub-workflow input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CallInputDocument {
    pub doc_kind: DocumentKind,
    pub digest: Digest,
    /// Originating session that submitted this accepted document, preserved across forwarding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session: Option<SessionId>,
    /// Sequence number of the original `DocumentAccepted` event, preserved across forwarding and re-exports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_seq: Option<u64>,
}

/// The destination selected before launch, with observed paths supplied by replay.
/// Not a delivery guarantee: `changed_paths` and `rejected_paths` record tree-audit
/// observations, while delivery is determined by `RunView.outcome` and `Receipt.delivered_commit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunTarget {
    /// Registration key used for routing and authorization.
    pub project_id: String,
    /// Stable digest of the repository origin, independent of the registration key.
    pub repository_id: ProjectId,
    /// Display name only. Local repositories have no public remote name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item: Option<String>,
    /// Host read confinement policy active for this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_mode: Option<crate::config::ReadMode>,
    /// Repository file or glob paths declared as workflow read context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_paths: Vec<String>,
    /// Knowledge and RAG source identifiers authorized for reachable workflows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub knowledge_sources: Vec<String>,
    /// Declared write patterns across reachable workflows, before protected-path checks.
    pub writable_paths: Vec<String>,
    /// Tasks or run-relative scopes select additional paths during execution.
    pub dynamic_scope: bool,
    /// Repository-relative patterns protected from writes by engine, organization, or project policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_paths: Vec<String>,
    /// Declared delivery gates, guards, invariants, and publication targets across reachable workflows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery_conditions: Vec<String>,
    /// Paths observed by tree audits, including edits that do not reach delivery.
    pub changed_paths: Vec<String>,
    /// Observed paths rejected as out of scope or protected during execution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_paths: Vec<String>,
}

/// Closed set of run event bodies stored in the append-only log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventBody {
    RunCreated {
        project: ProjectId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Box<RunTarget>>,
        workflow: WorkflowName,
        workflow_digest: Digest,
        config: Box<RunConfig>,
        base_sha: String,
        #[serde(default)]
        inputs: BTreeMap<String, String>,
        #[serde(default)]
        given_gates: BTreeMap<GateId, OptionId>,
        #[serde(default)]
        work_item_fingerprint: Option<String>,
        #[serde(default)]
        effective_level: Option<u8>,
        /// Spend-accounting project key active when this run started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spend_project: Option<String>,
        /// Whether the run was started with `--ask-always` (`RunRequest.ask_always`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ask_always: bool,
        /// Per-node (`node_id -> runner`) or default (`*`) runner overrides applied at start.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        runner_overrides: BTreeMap<String, RunnerName>,
        /// The version each runner's model stood for when the run started, and the models the
        /// person picked. `config` keeps the rules as they were written.
        #[serde(default, skip_serializing_if = "RunModels::is_empty")]
        models: RunModels,
        /// Engine-assigned merge-queue item identifier when spawned as an internal repair child run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge_repair_item_id: Option<String>,
        /// Originating pack scope and slug (`"project:<name>"`, `"person:<name>"`, or `"repo:<name>"`)
        /// recorded at run creation when the workflow resolved from a pack directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow_pack: Option<String>,
        /// Content digest of the originating pack directory captured at run creation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow_pack_digest: Option<Digest>,
        /// Content digest of the project `.yunta/config.yaml` bytes the run started with (empty
        /// when absent or skipped on an unsafe implicit root). Each launch resolves its host
        /// config from this file and the live trusted layers, never from the live project file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_config_blob: Option<Digest>,
        /// Whether a remote caller started the run. Such a run never reads the person
        /// configuration layer, neither at start nor at any later launch.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        remote_caller: bool,
    },
    /// The run follows an earlier one of its project and workflow: a correction of one that
    /// stopped, or the next request after one that finished.
    RunFollows {
        run: RunId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        includes: Option<RunId>,
    },
    /// One more reference for the run, for what there is only once the run is: the place where
    /// people talk about it, or the one its item moved to. Not [`RunFollows`](Self::RunFollows),
    /// which is about another run.
    RunLinked {
        external_ref: String,
    },
    RunStopped {
        reason: StopReason,
    },
    /// The run goes on: a person started it again, or the engine did after a restart of its
    /// daemon, which goes on with what that person left.
    RunResumed {
        /// The runner a person named to go on with.
        #[serde(default)]
        runner_override: Option<RunnerName>,
        /// The step whose seat that runner takes, which is the one the run goes back to. Absent
        /// without a runner, and for a run that goes back to no session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<NodePath>,
        /// The versions the run lacked of that runner and of everyone in its line.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        versions: BTreeMap<RunnerName, RunnerVersions>,
    },
    RunFinished {
        outcome: RunOutcome,
        receipt: Digest,
    },
    RunClosed,
    GrantRecorded {
        cap: CapKind,
        amount: u64,
        /// The node whose cap rises. Absent for a grant to the whole run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<NodePath>,
    },
    /// A person applied, from a failure decision, the definition their configuration now gives
    /// a runner. Later sessions of that runner launch with `config`. Not a refresh of the run's
    /// configuration: nothing else of the run changes.
    RunnerRebound {
        runner: RunnerName,
        config: RunnerConfig,
        /// What `config` and the models in its list stood for, and the versions the run lacked of
        /// everyone else in its line.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        versions: BTreeMap<RunnerName, RunnerVersions>,
        /// What the person was told of `config` when they applied it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    /// A person picked a model for the sessions a started run has yet to open. Not a rebind: the
    /// runner keeps its definition and its fallbacks.
    ModelPicked {
        pick: PickedModel,
        /// What the person asked for, as the request wrote it: `opus`, where `pick` has the
        /// version it stood for. An answer sent again is the same one when it asks for the same.
        asked: ModelPick,
        /// What the person was told when they asked, the same in every event of one request.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    NodeStarted {
        node: NodePath,
        visit: u32,
        base_commit: String,
        #[serde(default)]
        reads: Vec<ReadBinding>,
        #[serde(default)]
        run_changed_digest: Option<Digest>,
    },
    NodeFinished {
        node: NodePath,
        visit: u32,
        #[serde(default)]
        outputs: BTreeMap<OutputName, serde_json::Value>,
    },
    NodeFailed {
        node: NodePath,
        visit: u32,
        failure: Failure,
    },
    NodeRouted {
        from: NodePath,
        to: NodePath,
        round: u32,
        rule: RouteRule,
    },
    /// Records entry into a `kind: call` sub-workflow invocation with its immutable source digest,
    /// pack provenance, resolved typed inputs, bound gates, and nesting depth for deterministic replay.
    CallEntered {
        node: NodePath,
        visit: u32,
        workflow: WorkflowName,
        workflow_digest: Digest,
        #[serde(default)]
        inputs: BTreeMap<String, String>,
        #[serde(default)]
        given_gates: BTreeMap<GateId, OptionId>,
        #[serde(default)]
        call_depth: u32,
        /// Originating pack scope and slug recorded when the called workflow resolved from a pack.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow_pack: Option<String>,
        /// Content digest of the originating pack directory captured at call entry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow_pack_digest: Option<Digest>,
        /// Verified accepted documents forwarded into the sub-workflow's document-typed inputs.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        input_documents: BTreeMap<String, CallInputDocument>,
        /// Content digests of `prompt_file` templates referenced by the called workflow at entry,
        /// enabling immutable prompt rendering and dependency rehydration across restarts.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        prompt_files: BTreeMap<String, Digest>,
    },
    SessionOpened {
        session: SessionId,
        /// Task identity is explicit because concurrent sessions share the same node and visit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<TaskId>,
        node: NodePath,
        visit: u32,
        provider: ProviderId,
        /// The model the CLI was asked to run, or `auto` when it chose. What it runs is what it
        /// says, in [`Self::SessionModelResolved`].
        model: String,
        #[serde(default)]
        resume_handle: Option<String>,
        /// What people call the model. Absent when the CLI chose.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_name: Option<String>,
        /// The CLI it launched. Absent for an agent Yunta knows nothing about.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cli: Option<KnownCli>,
        /// The effort the CLI was asked for (`None` when it chose).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// A review seat owns instructions even before the first turn starts.
        /// Its fallback runner can differ from this role.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_role: Option<crate::id::RunnerName>,
        /// Runner name that opened this session when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runner_name: Option<crate::id::RunnerName>,
        /// The session whose work this one goes on with, without a person starting it again: the
        /// one it took over from, or the one that a question, a restart of the daemon or a failed
        /// native resume cut. Absent for one that begins the work.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goes_on_from: Option<SessionId>,
        /// How the CLI was launched: the host config in force, which a run never freezes.
        launch: crate::launch::SessionLaunch,
    },
    /// The CLI of a session said which model answers from here on.
    SessionModelResolved {
        session: SessionId,
        #[serde(flatten)]
        said: ModelSaid,
    },
    TurnStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allocation: Option<TurnAllocation>,
        session: SessionId,
        step: StepId,
        #[serde(default)]
        carried_messages: Vec<Digest>,
    },
    MessageAccepted {
        session: SessionId,
        text: Digest,
        interrupt: bool,
        /// What its sender calls it, so that sending it again records nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    TurnFinished {
        session: SessionId,
        /// What it used, by model and price. An older log has the counts of the whole turn, under
        /// another name.
        #[serde(alias = "usage")]
        spent: Spend,
        stop_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metrics: Option<TurnMetrics>,
    },
    /// The read-only role satisfies its criteria for this candidate and set of inputs.
    ReviewCompleted {
        node: NodePath,
        visit: u32,
        role: RunnerName,
        session: SessionId,
        candidate: String,
        contract: Digest,
        outputs: BTreeMap<OutputName, serde_json::Value>,
    },
    SessionClosed {
        session: SessionId,
        reason: String,
        #[serde(default)]
        hosts_used: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_handle: Option<String>,
    },
    SessionLost {
        session: SessionId,
        cause: String,
        /// Why the provider's account refused the session, when that is what handed its work to
        /// the next runner.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refusal: Option<SessionFailureCause>,
    },
    CapabilityDegraded {
        session: SessionId,
        capability: String,
        why: String,
    },
    ToolRefused {
        session: SessionId,
        tool: String,
        rule: String,
    },
    DocumentAccepted {
        node: NodePath,
        visit: u32,
        output: OutputName,
        doc_kind: DocumentKind,
        digest: Digest,
        #[serde(default)]
        session: Option<SessionId>,
        /// Sequence number of the original `DocumentAccepted` event when this event re-exports
        /// a child or forwarded document; `None` means this event itself is the origin.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_seq: Option<u64>,
    },
    TaskStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repair: Option<TaskRepair>,
        /// Set only for a task that edits its own worktree instead of the run branch.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        isolated: bool,
        /// Sequence number binding this task's isolated worktree label to its `(plan, spec)` pair.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding_seq: Option<u64>,
        node: NodePath,
        task: TaskId,
        /// The visit its step is in.
        // An older log has it under another name.
        #[serde(alias = "attempt")]
        visit: u32,
        base_commit: String,
    },
    JudgmentStarted {
        step: StepId,
        node: NodePath,
        #[serde(default)]
        task: Option<TaskId>,
        phase: CriterionPhase,
    },
    CriteriaJudged {
        step: StepId,
        node: NodePath,
        #[serde(default)]
        task: Option<TaskId>,
        results: Vec<CriterionJudgment>,
    },
    DeliveryJudged {
        step: StepId,
        commit: String,
        delivery_point: String,
        results: Vec<CriterionJudgment>,
        /// True when all enclosing workflows' invariants were also verified (required before
        /// external publication such as `pull_request` inside a sub-workflow).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        includes_enclosing_invariants: bool,
    },
    TaskClosed {
        node: NodePath,
        task: TaskId,
        passed: bool,
        #[serde(default)]
        commit: Option<String>,
        /// Content digest of the accepted plan bound to this task closure.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_digest: Option<Digest>,
        /// Originating `DocumentAccepted` sequence of `plan_digest`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_origin: Option<u64>,
        /// Content digest of the accepted `SpecDocument` bound to this task closure, when any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spec_digest: Option<Digest>,
        /// Originating `DocumentAccepted` sequence of `spec_digest`, when any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spec_origin: Option<u64>,
        #[serde(default, skip_serializing_if = "TaskCloser::is_engine")]
        closed_by: TaskCloser,
    },
    /// A step waits for `until`, a time computed once. `deadline_reached` with this sequence says
    /// it came.
    TaskHeld {
        task: TaskRef,
        until: Timestamp,
        because: HoldCause,
    },
    /// A person chose that the step is not done. What depends on it is not done either, and that
    /// follows from the plan, so no event says it.
    TaskLeftOut {
        task: TaskRef,
        decision: DecisionId,
    },
    /// Every step left of the plan waits for a person or for a day. The visit goes on, and nobody
    /// works at it until `tasks_taken_up`.
    TasksRested {
        node: NodePath,
        visit: u32,
    },
    /// Work goes on in a visit that rested.
    TasksTakenUp {
        node: NodePath,
        visit: u32,
    },
    CriterionContested {
        /// Binds the request to its reply even when concurrent tasks interleave events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<DecisionId>,
        node: NodePath,
        task: Option<TaskId>,
        criterion: String,
        reason: String,
        /// Content digest of the bound plan when contesting a task/spec criterion.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_digest: Option<Digest>,
        /// Originating `DocumentAccepted` sequence of `plan_digest`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_origin: Option<u64>,
        /// Originating session that produced `plan_digest` (for unambiguous deliverer attribution).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_session: Option<SessionId>,
        /// Content digest of the bound `SpecDocument` when contesting a spec criterion.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spec_digest: Option<Digest>,
        /// Originating `DocumentAccepted` sequence of `spec_digest`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spec_origin: Option<u64>,
        /// Originating session that produced `spec_digest` (for unambiguous deliverer attribution).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spec_session: Option<SessionId>,
    },
    ContestResolved {
        decision: DecisionId,
        accepted_criterion: Option<String>,
    },
    /// A step needs files its plan does not name, or changed them already.
    OutsideAsked {
        /// The question a person reads, absent where a rule answers in the same append.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<DecisionId>,
        session: SessionId,
        node: NodePath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<TaskId>,
        /// The plan it works on, as in [`TaskRef::plan`]. Absent in a run without one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<Seq>,
        files: Vec<OutsideFile>,
        why: String,
        /// A person is asked only because one of the files is a setting of their tools: the
        /// choices in force go on with the others.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        for_a_setting: bool,
    },
    /// What a step may do with the files of its last request, or of the question `by` names.
    OutsideDecided {
        session: SessionId,
        answer: OutsideAnswer,
        by: AnsweredBy,
    },
    TreeAudited {
        node: NodePath,
        /// The step of a plan whose work it looked at.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<TaskId>,
        changed_paths: Vec<String>,
        out_of_scope: Vec<String>,
        silencers: Vec<String>,
    },
    FindingPosted {
        id: FindingId,
        node: NodePath,
        severity: FindingSeverity,
        title: String,
        location: FindingLocation,
    },
    FindingUpdated {
        id: FindingId,
        detail: String,
    },
    FindingAnswered {
        id: FindingId,
        session: SessionId,
        answer: Digest,
    },
    FindingWithdrawn {
        id: FindingId,
        reason: String,
    },
    FindingSettled {
        id: FindingId,
        how: String,
    },
    DecisionOpened {
        decision: DecisionId,
        decision_kind: DecisionKind,
        node: NodePath,
        menu: Vec<DecisionOption>,
        #[serde(default)]
        commit: Option<String>,
        #[serde(default)]
        expires_at: Option<Timestamp>,
        #[serde(default)]
        parked_session: Option<SessionId>,
        #[serde(default)]
        discarded_auto: Option<String>,
        /// Persisted gate approver authorization list (`Some(vec![])` means unrestricted;
        /// `None` means an earlier event that must recover approver rules from the workflow).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_approvers: Option<Vec<String>>,
        /// The step of a plan the question is about. The rest of the run goes on while it is
        /// open. `None` asks about the run, which waits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        about: Option<TaskRef>,
    },
    DecisionNoted {
        decision: DecisionId,
        part: Part,
        #[serde(default)]
        passage: Option<Passage>,
        /// `None` indicates the author retracted the note.
        #[serde(default)]
        text: Option<Digest>,
    },
    NoteAnswered {
        note: NoteKey,
        session: SessionId,
        #[serde(default)]
        task: Option<TaskId>,
        followed: bool,
        text: Digest,
    },
    /// What a review thinks of a test that was there before the run and changed.
    TestAnswered {
        node: NodePath,
        visit: u32,
        session: SessionId,
        path: String,
        /// The content it looked at, by the name git gives it. Absent for a test that is gone.
        /// The answer counts while the test holds this.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        /// Whether the approved plan asks for the change.
        agrees: bool,
        says: String,
        /// What it posted, or had posted, when it does not agree.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finding: Option<FindingId>,
    },
    DecisionResolved {
        decision: DecisionId,
        option: OptionId,
        #[serde(default)]
        text: Option<Digest>,
        how: DecisionResolutionHow,
        /// Revision verified before the complete transaction, including any worker release.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checked_revision: Option<u64>,
        /// How far the steps of the plan go by themselves, when the answer said yes to a plan
        /// and chose it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outside_plan: Option<PickedForPlan>,
    },
    TreeLeased {
        lease_id: LeaseId,
        tree: String,
        commit: String,
        writable: bool,
        warm: bool,
    },
    TreeReleased {
        lease_id: LeaseId,
        tree: String,
    },
    BranchBound {
        branch_name: String,
        remote: String,
    },
    BranchRebound {
        old_branch: String,
        new_branch: String,
    },
    CommitRecorded {
        sha: String,
        node: NodePath,
        #[serde(default)]
        task: Option<TaskId>,
        step: StepId,
    },
    /// What the run changed up to `commit`, kept while git can still say it. `change` is a
    /// [`RunChange`](crate::run_change::RunChange).
    ChangeRecorded {
        commit: String,
        change: Digest,
    },
    WorkerLeased {
        worker_id: WorkerId,
        lease_epoch: LeaseEpoch,
    },
    WorkerReleased {
        worker_id: WorkerId,
        lease_epoch: LeaseEpoch,
        reason: WorkerReleaseReason,
    },
    WorkerLost {
        worker_id: WorkerId,
        lease_epoch: LeaseEpoch,
        cause: String,
    },
    /// Explicitly binds a Control-Plane worker interruption failure decision to the
    /// interrupted `lease_epoch` and optional `checkpoint_digest`.
    WorkerInterruptionRecorded {
        decision: DecisionId,
        lease_epoch: LeaseEpoch,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint_digest: Option<Digest>,
        /// Identifies the interrupted command without logging its contents.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_spec_digest: Option<Digest>,
    },
    /// Atomically consumes a human-authorized worker retry decision before re-executing
    /// an interrupted non-repeatable step on `lease_epoch`.
    WorkerRetryConsumed {
        worker_id: WorkerId,
        lease_epoch: LeaseEpoch,
        decision: DecisionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint_digest: Option<Digest>,
    },
    CheckpointSaved {
        digest: Digest,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refs: Vec<Digest>,
    },
    EnvironmentProvisioned {
        env_name: EnvName,
        endpoints: BTreeMap<String, String>,
    },
    EnvironmentReleased {
        env_name: EnvName,
        reason: String,
    },
    FlakeDiagnosed {
        command: String,
        classification: FlakeClass,
    },
    KnowledgeConsulted {
        node: NodePath,
        visit: u32,
        step: StepId,
        source_id: SourceId,
        op: KnowledgeOp,
        query_digest: Digest,
        result_digest: Digest,
        item_count: u32,
        status: KnowledgeStatus,
    },
    PullRequestOpened {
        number: u64,
        url: String,
        receipt: Digest,
        head_branch: String,
        base_branch: String,
    },
    /// Facts behind a waiting or answered gate, or read back after a settings change.
    PullRequestObserved {
        number: u64,
        decision: Option<DecisionId>,
        facts: Box<crate::pull_request::PullRequestFacts>,
    },
    PullRequestChanged {
        number: u64,
        state: String,
        #[serde(default)]
        receipt: Option<Digest>,
        #[serde(default)]
        reviewer: Option<String>,
    },
    HookStarted {
        moment: HookMoment,
        step: StepId,
    },
    HookRan {
        moment: HookMoment,
        step: StepId,
        result: HookResult,
        continued: bool,
    },
    HostSuspended {
        from: Timestamp,
        until: Timestamp,
    },
    DeadlineReached {
        source_seq: Seq,
        deadline_kind: DeadlineKind,
    },
    EngineFault {
        fault_id: String,
        detail: String,
    },
    /// Forward-compatibility placeholder for event kinds written by newer builds.
    /// Runs containing `Unknown` can be inspected but never driven.
    Unknown {
        original_kind: String,
        payload: serde_json::Value,
    },
}

impl EventBody {
    /// Returns the stable `snake_case` discriminant name stored in the SQLite `events.kind` column.
    pub fn kind_name(&self) -> &str {
        match self {
            Self::RunCreated { .. } => "run_created",
            Self::RunFollows { .. } => "run_follows",
            Self::RunStopped { .. } => "run_stopped",
            Self::RunLinked { .. } => "run_linked",
            Self::RunResumed { .. } => "run_resumed",
            Self::RunFinished { .. } => "run_finished",
            Self::RunClosed => "run_closed",
            Self::GrantRecorded { .. } => "grant_recorded",
            Self::RunnerRebound { .. } => "runner_rebound",
            Self::ModelPicked { .. } => "model_picked",
            Self::NodeStarted { .. } => "node_started",
            Self::NodeFinished { .. } => "node_finished",
            Self::NodeFailed { .. } => "node_failed",
            Self::NodeRouted { .. } => "node_routed",
            Self::CallEntered { .. } => "call_entered",
            Self::SessionOpened { .. } => "session_opened",
            Self::SessionModelResolved { .. } => "session_model_resolved",
            Self::TurnStarted { .. } => "turn_started",
            Self::MessageAccepted { .. } => "message_accepted",
            Self::TurnFinished { .. } => "turn_finished",
            Self::ReviewCompleted { .. } => "review_completed",
            Self::SessionClosed { .. } => "session_closed",
            Self::SessionLost { .. } => "session_lost",
            Self::CapabilityDegraded { .. } => "capability_degraded",
            Self::ToolRefused { .. } => "tool_refused",
            Self::DocumentAccepted { .. } => "document_accepted",
            Self::TaskStarted { .. } => "task_started",
            Self::JudgmentStarted { .. } => "judgment_started",
            Self::CriteriaJudged { .. } => "criteria_judged",
            Self::DeliveryJudged { .. } => "delivery_judged",
            Self::TaskClosed { .. } => "task_closed",
            Self::TaskHeld { .. } => "task_held",
            Self::TaskLeftOut { .. } => "task_left_out",
            Self::TasksRested { .. } => "tasks_rested",
            Self::TasksTakenUp { .. } => "tasks_taken_up",
            Self::CriterionContested { .. } => "criterion_contested",
            Self::ContestResolved { .. } => "contest_resolved",
            Self::OutsideAsked { .. } => "outside_asked",
            Self::OutsideDecided { .. } => "outside_decided",
            Self::TreeAudited { .. } => "tree_audited",
            Self::FindingPosted { .. } => "finding_posted",
            Self::FindingUpdated { .. } => "finding_updated",
            Self::FindingAnswered { .. } => "finding_answered",
            Self::FindingWithdrawn { .. } => "finding_withdrawn",
            Self::FindingSettled { .. } => "finding_settled",
            Self::DecisionOpened { .. } => "decision_opened",
            Self::DecisionNoted { .. } => "decision_noted",
            Self::NoteAnswered { .. } => "note_answered",
            Self::TestAnswered { .. } => "test_answered",
            Self::DecisionResolved { .. } => "decision_resolved",
            Self::TreeLeased { .. } => "tree_leased",
            Self::TreeReleased { .. } => "tree_released",
            Self::BranchBound { .. } => "branch_bound",
            Self::BranchRebound { .. } => "branch_rebound",
            Self::CommitRecorded { .. } => "commit_recorded",
            Self::ChangeRecorded { .. } => "change_recorded",
            Self::WorkerLeased { .. } => "worker_leased",
            Self::WorkerReleased { .. } => "worker_released",
            Self::WorkerLost { .. } => "worker_lost",
            Self::WorkerInterruptionRecorded { .. } => "worker_interruption_recorded",
            Self::WorkerRetryConsumed { .. } => "worker_retry_consumed",
            Self::CheckpointSaved { .. } => "checkpoint_saved",
            Self::EnvironmentProvisioned { .. } => "environment_provisioned",
            Self::EnvironmentReleased { .. } => "environment_released",
            Self::FlakeDiagnosed { .. } => "flake_diagnosed",
            Self::KnowledgeConsulted { .. } => "knowledge_consulted",
            Self::PullRequestOpened { .. } => "pull_request_opened",
            Self::PullRequestChanged { .. } => "pull_request_changed",
            Self::PullRequestObserved { .. } => "pull_request_observed",
            Self::HookStarted { .. } => "hook_started",
            Self::HookRan { .. } => "hook_ran",
            Self::HostSuspended { .. } => "host_suspended",
            Self::DeadlineReached { .. } => "deadline_reached",
            Self::EngineFault { .. } => "engine_fault",
            Self::Unknown { original_kind, .. } => original_kind.as_str(),
        }
    }

    /// How somebody outside Yunta names the run from this event on: by the fingerprint of the work
    /// item that started it, by a reference a bridge added later, or by the web address of the pull
    /// request it opened. The store keeps each with its run and compares it as it is written.
    ///
    /// Not a [`RunRef`](crate::id::RunRef), which is how people name a run in Yunta.
    #[must_use]
    pub fn external_ref(&self) -> Option<&str> {
        let external_ref = match self {
            Self::RunCreated {
                work_item_fingerprint,
                ..
            } => work_item_fingerprint.as_deref()?,
            Self::RunLinked { external_ref } => external_ref,
            Self::PullRequestOpened { url, .. } => url,
            _ => return None,
        };
        Some(external_ref).filter(|named| !named.trim().is_empty())
    }

    /// Maps an internal event to one of the 12 coarse [`PublicEvent`] transitions if externalizable.
    pub fn to_public_event(&self) -> Option<PublicEvent> {
        match self {
            Self::RunCreated { workflow, .. } => Some(PublicEvent::RunStarted {
                workflow: workflow.clone(),
            }),
            Self::RunStopped { reason } => Some(PublicEvent::RunStopped {
                reason: reason.clone(),
                says: None,
            }),
            Self::RunResumed { .. } => Some(PublicEvent::RunResumed),
            Self::RunFinished { outcome, receipt } => Some(PublicEvent::RunFinished {
                outcome: *outcome,
                receipt: receipt.clone(),
            }),
            Self::RunClosed => Some(PublicEvent::RunClosed),
            Self::NodeStarted { node, visit, .. } => Some(PublicEvent::NodeStarted {
                node: node.clone(),
                visit: *visit,
            }),
            Self::NodeFinished { node, visit, .. } => Some(PublicEvent::NodeFinished {
                node: node.clone(),
                visit: *visit,
            }),
            Self::NodeFailed {
                node,
                visit,
                failure,
                ..
            } => Some(PublicEvent::NodeFailed {
                node: node.clone(),
                visit: *visit,
                failure_kind: failure.kind(),
                limit: failure.limit_stop(),
                says: None,
            }),
            Self::DecisionOpened {
                decision,
                decision_kind,
                node,
                ..
            } => Some(PublicEvent::DecisionOpened {
                decision: decision.clone(),
                decision_kind: *decision_kind,
                node: node.clone(),
            }),
            Self::DecisionResolved {
                decision,
                option,
                how,
                ..
            } => Some(PublicEvent::DecisionResolved {
                decision: decision.clone(),
                option: option.clone(),
                how: *how,
            }),
            Self::PullRequestOpened { number, url, .. } => Some(PublicEvent::PullRequestOpened {
                number: *number,
                url: url.clone(),
            }),
            Self::FindingPosted {
                id,
                severity,
                title,
                ..
            } => Some(PublicEvent::FindingPosted {
                id: id.clone(),
                severity: *severity,
                title: title.clone(),
            }),
            _ => None,
        }
    }

    /// Takes the dollars out of this event, for who may not see prices: what a turn used and set
    /// aside, the limits the run froze, the amounts of a stop and of a grant, which read as
    /// nothing, and the one an option offers to grant. How close a run is to its limit is in its
    /// view and not in its events.
    pub fn redact_prices(&mut self) {
        match self {
            Self::RunCreated { config, .. } => config.limits.redact_prices(),
            Self::TurnStarted {
                allocation: Some(turn),
                ..
            } => turn.reserved = turn.reserved.without_prices(),
            Self::TurnFinished { spent, .. } => *spent = spent.without_prices(),
            Self::NodeFailed {
                failure: Failure::Cap(stop),
                ..
            } if stop.cap.measure() == Some(Measure::Cost) => {
                *stop = LimitStop::at(stop.cap, 0, 0);
            }
            Self::GrantRecorded {
                cap: CapKind::Cost | CapKind::SessionCost,
                amount,
                ..
            } => *amount = 0,
            Self::RunStopped {
                reason: StopReason::ProjectLimit(limit),
            } => *limit = limit.without_prices(),
            // The engine writes these labels, and only an amount of dollars has the sign.
            Self::DecisionOpened {
                decision_kind: DecisionKind::Cap,
                menu,
                ..
            } => {
                for option in menu.iter_mut().filter(|it| it.label.contains('$')) {
                    option.label = "Grant more".to_string();
                }
            }
            _ => {}
        }
    }

    /// Takes out of this event what a remote reader may not see: an origin a host command
    /// printed, the paths, command output and source detail of an issue that stopped a launch,
    /// session diagnostics that name a private gateway, a provider path or a local policy, and
    /// unredacted repository URLs or unsafe remote names in historical `run_created` config.
    /// A runner keeps its icon but leaves its instructions in the local record.
    /// An issue keeps the code, message and fix written for a remote reader.
    pub fn redact_launch_for_remote(&mut self) {
        match self {
            Self::RunCreated { config, .. } => {
                **config = config.redacted_for_remote_wire();
            }
            Self::RunnerRebound { config, .. } => config.personality = None,
            Self::SessionOpened { launch, .. } => *launch = launch.redacted_for_remote(),
            Self::NodeFailed {
                failure: Failure::LaunchRefused { issues },
                ..
            } => {
                for issue in issues {
                    *issue = issue.redacted_for_remote();
                }
            }
            Self::NodeFailed {
                failure: Failure::Session { cause },
                ..
            } => cause.redact_for_remote(),
            Self::SessionLost {
                refusal: Some(refusal),
                cause,
                ..
            } => {
                *cause = refusal.message(true);
                refusal.redact_for_remote();
            }
            _ => {}
        }
    }
}

/// The limit a step stopped at, its own or the run's, in the unit of `cap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LimitStop {
    pub cap: CapKind,
    pub used: u64,
    /// The whole limit, also for a step that could not use all of it.
    pub allowed: u64,
    /// What of `allowed` the run keeps for the steps after its tasks, when it was a task that
    /// stopped: it had that much less.
    #[serde(default, skip_serializing_if = "crate::spend::is_zero")]
    pub kept: u64,
    /// What the turn that could not start would have set aside. Absent when the cap stopped
    /// something under way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted: Option<u64>,
}

impl LimitStop {
    /// Something under way that went to `used` of all it was `allowed`.
    #[must_use]
    pub const fn at(cap: CapKind, used: u64, allowed: u64) -> Self {
        Self {
            cap,
            used,
            allowed,
            kept: 0,
            wanted: None,
        }
    }

    /// Whether what it stopped can go on: people raised the limit past what is taken of it.
    #[must_use]
    pub fn has_room(&self) -> bool {
        let taken = self.used.saturating_add(self.kept);
        let next = taken.saturating_add(self.wanted.unwrap_or(0));
        taken < self.allowed && next <= self.allowed
    }
}

/// The 12 coarse externalizable public events served on the global `public_events` cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublicEvent {
    RunStarted {
        workflow: WorkflowName,
    },
    RunStopped {
        reason: StopReason,
        /// Who reached the limit that stopped it. The daemon writes it as it sends the event, for
        /// whoever reads it: `The project reached its daily limit: $50.20, over the project's
        /// limit of $50 a day. It starts again 2026-12-28 00:00 UTC.`
        #[serde(default, skip_serializing_if = "Option::is_none")]
        says: Option<String>,
    },
    RunResumed,
    RunFinished {
        outcome: RunOutcome,
        receipt: Digest,
    },
    RunClosed,
    NodeStarted {
        node: NodePath,
        visit: u32,
    },
    NodeFinished {
        node: NodePath,
        visit: u32,
    },
    NodeFailed {
        node: NodePath,
        visit: u32,
        failure_kind: FailureKind,
        /// The limit it stopped at. Absent for any other failure, and for a limit of dollars when
        /// whoever reads may not see prices.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<LimitStop>,
        /// Who reached that limit and how far they got, written as [`PublicEvent::RunStopped`] has
        /// it: `The run reached its limit: $26.45, over the run's limit of $25`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        says: Option<String>,
    },
    DecisionOpened {
        decision: DecisionId,
        decision_kind: DecisionKind,
        node: NodePath,
    },
    DecisionResolved {
        decision: DecisionId,
        option: OptionId,
        how: DecisionResolutionHow,
    },
    PullRequestOpened {
        number: u64,
        url: String,
    },
    FindingPosted {
        id: FindingId,
        severity: FindingSeverity,
        title: String,
    },
    MergeQueueMerged {
        item_id: String,
        pr_number: u64,
        merge_sha: String,
    },
    MergeQueueEvicted {
        item_id: String,
        pr_number: u64,
        reason: String,
    },
    PrPostMergeReverted {
        project_id: String,
        pr_number: u64,
        merge_sha: String,
    },
}

impl PublicEvent {
    /// Returns the stable `snake_case` kind name.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::RunStarted { .. } => "run_started",
            Self::RunStopped { .. } => "run_stopped",
            Self::RunResumed => "run_resumed",
            Self::RunFinished { .. } => "run_finished",
            Self::RunClosed => "run_closed",
            Self::NodeStarted { .. } => "node_started",
            Self::NodeFinished { .. } => "node_finished",
            Self::NodeFailed { .. } => "node_failed",
            Self::DecisionOpened { .. } => "decision_opened",
            Self::DecisionResolved { .. } => "decision_resolved",
            Self::PullRequestOpened { .. } => "pull_request_opened",
            Self::FindingPosted { .. } => "finding_posted",
            Self::MergeQueueMerged { .. } => "merge_queue_merged",
            Self::MergeQueueEvicted { .. } => "merge_queue_evicted",
            Self::PrPostMergeReverted { .. } => "pr_post_merge_reverted",
        }
    }
}

/// Returns all public domain JSON Schemas as `(filename, schema_json)` pairs for `cargo xtask schema`.
pub fn public_schemas() -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "event.schema.json",
            serde_json::to_value(schemars::schema_for!(Event)).unwrap_or_default(),
        ),
        (
            "public-event.schema.json",
            serde_json::to_value(schemars::schema_for!(PublicEvent)).unwrap_or_default(),
        ),
        (
            "failure.schema.json",
            serde_json::to_value(schemars::schema_for!(Failure)).unwrap_or_default(),
        ),
        (
            "tasks-document.schema.json",
            serde_json::to_value(schemars::schema_for!(crate::plan::PlanDocument))
                .unwrap_or_default(),
        ),
        (
            "spec-document.schema.json",
            serde_json::to_value(schemars::schema_for!(SpecDocument)).unwrap_or_default(),
        ),
        (
            "pack-manifest.schema.json",
            serde_json::to_value(schemars::schema_for!(PackManifest)).unwrap_or_default(),
        ),
        (
            "packs-lock.schema.json",
            serde_json::to_value(schemars::schema_for!(PacksLock)).unwrap_or_default(),
        ),
        (
            "receipt.schema.json",
            serde_json::to_value(schemars::schema_for!(Receipt)).unwrap_or_default(),
        ),
        (
            "rejudgment-receipt.schema.json",
            serde_json::to_value(schemars::schema_for!(RejudgmentReceipt)).unwrap_or_default(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run that was building the tasks of a plan when its daemon was replaced goes on, so its log
    /// has to read whole: a run with an event that nobody can read is never driven.
    #[test]
    fn a_task_of_an_older_log_says_the_visit_of_its_step() {
        let started = EventBody::TaskStarted {
            repair: None,
            isolated: false,
            binding_seq: None,
            node: NodePath::parse("build").unwrap(),
            task: TaskId::parse("retry").unwrap(),
            visit: 2,
            base_commit: "a".repeat(40),
        };
        let mut older = serde_json::to_value(&started).unwrap();
        let fields = older.as_object_mut().unwrap();
        let visit = fields.remove("visit").unwrap();
        fields.insert("attempt".into(), visit);
        assert_eq!(serde_json::from_value::<EventBody>(older).unwrap(), started);
    }

    /// The log keeps one word for a failure, and the decision with its option for a decision.
    #[test]
    fn what_routed_a_run_is_text_in_the_log() {
        let chosen = |of, option| RouteRule::Option {
            of,
            option: OptionId::parse(option).unwrap(),
        };
        for (text, rule) in [
            ("command", RouteRule::Failure(FailureKind::Command)),
            ("gate:adjust", chosen(RoutingDecision::Gate, "adjust")),
            (
                "gate_expiry:approve",
                chosen(RoutingDecision::GateExpiry, "approve"),
            ),
            (
                "failure:route-fix",
                chosen(RoutingDecision::Failure, "route-fix"),
            ),
            ("reopen:adjust", chosen(RoutingDecision::Reopen, "adjust")),
        ] {
            assert_eq!(serde_json::to_value(&rule).unwrap(), text);
            assert_eq!(
                serde_json::from_value::<RouteRule>(text.into()).unwrap(),
                rule
            );
        }
        for text in ["", "adjust", "gate:", "cap:grant"] {
            assert!(
                serde_json::from_value::<RouteRule>(text.into()).is_err(),
                "{text}"
            );
        }
    }

    /// Both events can carry the same failure. A remote page must also scrub the separate
    /// message that records why the session ended.
    /// Reached by: `crates/engine/src/exec_loop/integration.rs`, `crates/server/src/dispatch.rs`
    #[test]
    fn remote_session_failures_hide_local_details_in_events_and_headlines() {
        for cause in [
            SessionFailureCause::PolicyRefused {
                rule: "private-rule".into(),
                detail: "Provider blocked by /private/policy.yaml".into(),
            },
            SessionFailureCause::RefusedFinal {
                detail: "Cannot open /private/provider.json".into(),
            },
            SessionFailureCause::UntrustedCertificate {
                host: "private-gateway".into(),
                gateway: Some(crate::launch::GatewaySource::Dynamic),
            },
        ] {
            let local = cause.message(false);
            assert!(local.contains("private"));
            assert!(!cause.message(true).contains("private"));
            for mut body in [
                EventBody::NodeFailed {
                    node: NodePath::parse("work").unwrap(),
                    visit: 1,
                    failure: Failure::Session {
                        cause: cause.clone(),
                    },
                },
                EventBody::SessionLost {
                    session: SessionId::parse("00000000000000000000000001").unwrap(),
                    cause: local.clone(),
                    refusal: Some(cause.clone()),
                },
            ] {
                assert!(serde_json::to_string(&body).unwrap().contains("private"));
                body.redact_launch_for_remote();
                let remote = serde_json::to_string(&body).unwrap();
                assert!(!remote.contains("private"), "{remote}");
                body.redact_launch_for_remote();
                assert_eq!(serde_json::to_string(&body).unwrap(), remote);
            }
        }
    }

    /// A session's certificate cause names the host to this machine's readers; a remote reader
    /// sees the host only when the configuration shows it (a literal or built-in gateway, or a
    /// CLI's public host), never one a host command printed.
    #[test]
    fn a_remote_reader_sees_no_certificate_host_a_host_command_printed() {
        use crate::launch::GatewaySource;

        for (gateway, visible) in [
            (None, true),
            (Some(GatewaySource::Literal), true),
            (Some(GatewaySource::Builtin), true),
            (Some(GatewaySource::Dynamic), false),
        ] {
            let mut body = EventBody::NodeFailed {
                node: NodePath::parse("work").unwrap(),
                visit: 1,
                failure: Failure::Session {
                    cause: SessionFailureCause::UntrustedCertificate {
                        host: "gw.corp.internal".to_string(),
                        gateway,
                    },
                },
            };
            body.redact_launch_for_remote();
            let EventBody::NodeFailed {
                failure: Failure::Session { cause },
                ..
            } = body
            else {
                panic!("the event keeps its kind");
            };
            assert_eq!(
                cause.message(false).contains("gw.corp.internal"),
                visible,
                "{gateway:?}"
            );
            assert!(cause.fix(false).unwrap().contains("network.ca_bundle"));
        }
    }

    /// Rebinding a runner cannot disclose instructions from a local layer to remote readers.
    /// Reached by: `crates/domain/src/config.rs`
    #[test]
    fn a_remote_reader_sees_the_runner_icon_but_not_the_personality_on_rebind() {
        let config = RunnerConfig {
            personality: Some("Keep it short.".parse().unwrap()),
            icon: Some(crate::config::RunnerIcon::Owl),
            ..RunnerConfig::new(crate::id::ProviderId::parse("codex").unwrap())
        };
        let mut body = EventBody::RunnerRebound {
            runner: RunnerName::parse("check").unwrap(),
            config,
            versions: BTreeMap::new(),
            warnings: Vec::new(),
        };
        body.redact_launch_for_remote();
        let EventBody::RunnerRebound { config, .. } = body else {
            panic!("the event keeps its kind");
        };
        assert_eq!(config.icon, Some(crate::config::RunnerIcon::Owl));
        assert!(config.personality.is_none());
    }

    /// A remote reader sees redacted repository metadata for historical `run_created` events:
    /// query markers and unsafe remote paths disappear while valid repository and remote names
    /// stay intact.
    #[test]
    fn a_remote_reader_redacts_historical_run_created_repository_metadata() {
        let mut unsafe_cfg = RunConfig::default();
        unsafe_cfg.forge.repo =
            Some("https://example.invalid/team/review.git?hint=PRIVATE_FIXTURE".to_string());
        unsafe_cfg.forge.remote = "/private/local/remote".to_string();

        let mut body = EventBody::RunCreated {
            project: ProjectId::from_origin("example.invalid/team/review"),
            target: None,
            workflow: WorkflowName::parse("ci").unwrap(),
            workflow_digest: Digest::example(),
            config: Box::new(unsafe_cfg),
            base_sha: "0000000000000000000000000000000000000000".to_string(),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            runner_overrides: BTreeMap::new(),
            models: Default::default(),
            merge_repair_item_id: None,
            workflow_pack: None,
            workflow_pack_digest: None,
            project_config_blob: None,
            remote_caller: false,
        };
        body.redact_launch_for_remote();
        let EventBody::RunCreated { config, .. } = body else {
            panic!("the event keeps its kind");
        };
        let encoded = serde_json::to_string(&config).unwrap();
        assert!(!encoded.contains("PRIVATE_FIXTURE"), "{encoded}");
        assert!(!encoded.contains("/private/local/remote"), "{encoded}");
        assert_eq!(config.forge.repo.as_deref(), Some("team/review"));
        assert_eq!(config.forge.remote, "<redacted>");

        let mut safe_cfg = RunConfig::default();
        safe_cfg.forge.repo =
            Some("https://example.invalid/team/review.git?hint=PRIVATE_FIXTURE".to_string());
        safe_cfg.forge.remote = "origin".to_string();
        let mut safe_body = EventBody::RunCreated {
            project: ProjectId::from_origin("example.invalid/team/review"),
            target: None,
            workflow: WorkflowName::parse("ci").unwrap(),
            workflow_digest: Digest::example(),
            config: Box::new(safe_cfg),
            base_sha: "0000000000000000000000000000000000000000".to_string(),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            runner_overrides: BTreeMap::new(),
            models: Default::default(),
            merge_repair_item_id: None,
            workflow_pack: None,
            workflow_pack_digest: None,
            project_config_blob: None,
            remote_caller: false,
        };
        safe_body.redact_launch_for_remote();
        let EventBody::RunCreated { config, .. } = safe_body else {
            panic!("the event keeps its kind");
        };
        assert_eq!(config.forge.repo.as_deref(), Some("team/review"));
        assert_eq!(config.forge.remote, "origin");
    }

    /// What a run spent, what it could spend, and what people granted it are dollars in its log.
    /// Who may not see prices reads those events with their tokens and none of the amounts.
    #[test]
    fn an_event_without_prices_keeps_its_tokens_and_no_dollars() {
        let cost = |micros| SpendLimit {
            tokens: Some(40),
            ..SpendLimit::only(Measure::Cost, micros)
        };
        let of_tokens = SpendLimit::only(Measure::Tokens, 40);
        let node = || NodePath::parse("sort").unwrap();
        let stop = |cap| EventBody::NodeFailed {
            node: node(),
            visit: 1,
            failure: Failure::Cap(LimitStop {
                kept: 77,
                wanted: Some(77),
                ..LimitStop::at(cap, 777, 700)
            }),
        };
        let grant = |cap| EventBody::GrantRecorded {
            cap,
            amount: 777,
            node: None,
        };
        let mut started = EventBody::TurnStarted {
            allocation: Some(TurnAllocation {
                node: node(),
                visit: 1,
                task: None,
                role: None,
                implementation: false,
                reserved: cost(777),
            }),
            session: SessionId::example(),
            step: StepId::example(),
            carried_messages: Vec::new(),
        };
        let mut finished = EventBody::TurnFinished {
            session: SessionId::example(),
            spent: [crate::spend::ModelSpend {
                model: Some("claude-opus-5-6".to_string()),
                tokens: crate::spend::TokenTotals {
                    output: 40,
                    ..crate::spend::TokenTotals::default()
                },
                cost: crate::spend::Cost::Reported {
                    amount: crate::spend::Usd::from_micros(777),
                    rate: None,
                },
            }]
            .into_iter()
            .collect(),
            stop_reason: "end_turn".to_string(),
            metrics: None,
        };
        let asks = |cap| EventBody::DecisionOpened {
            decision: DecisionId::example(),
            decision_kind: DecisionKind::Cap,
            node: node(),
            menu: vec![DecisionOption {
                id: OptionId::parse("grant").unwrap(),
                label: crate::grant::GrantProposal {
                    amount: 777_000_000,
                    ..crate::grant::GrantProposal::for_cap(&LimitStop::at(cap, 1, 1), &node())
                }
                .label(crate::spend::Prices::Shown),
                offered: true,
                withheld_reason: None,
                to: None,
            }],
            commit: None,
            expires_at: None,
            parked_session: None,
            discarded_auto: None,
            allowed_approvers: None,
            about: None,
        };
        let (mut stopped, mut granted) = (stop(CapKind::Cost), grant(CapKind::SessionCost));
        let mut asked = asks(CapKind::Cost);
        for body in [
            &mut started,
            &mut finished,
            &mut stopped,
            &mut granted,
            &mut asked,
        ] {
            assert!(serde_json::to_string(body).unwrap().contains("777"));
            body.redact_prices();
            let wire = serde_json::to_string(body).unwrap();
            assert!(!wire.contains("777"), "{wire}");
        }
        let EventBody::TurnStarted {
            allocation: Some(turn),
            ..
        } = started
        else {
            panic!("the event keeps its kind");
        };
        assert_eq!(turn.reserved, of_tokens);
        let EventBody::TurnFinished { spent, .. } = finished else {
            panic!("the event keeps its kind");
        };
        assert_eq!(spent.used().tokens, 40);

        for mut tokens in [
            stop(CapKind::Tokens),
            grant(CapKind::SessionTokens),
            asks(CapKind::Tokens),
        ] {
            let as_recorded = tokens.clone();
            tokens.redact_prices();
            assert_eq!(tokens, as_recorded);
        }
    }

    #[test]
    fn failure_kind_routing_ownership_covers_all_variants() {
        assert_eq!(FailureKind::Forge.routed_by(), FailureRouteOwner::Workflow);
        assert_eq!(FailureKind::Checkout.routed_by(), FailureRouteOwner::Engine);
        assert_eq!(
            FailureKind::Independence.routed_by(),
            FailureRouteOwner::Engine
        );
        assert_eq!(
            FailureKind::Session.routed_by(),
            FailureRouteOwner::EngineThenWorkflow
        );
        assert!(FailureKind::Criteria.requires_workflow_route());
        assert!(!FailureKind::Notes.requires_workflow_route());
    }

    #[test]
    fn public_schemas_generate_valid_json() {
        let schemas = public_schemas();
        assert_eq!(schemas.len(), 9);
        for (name, val) in schemas {
            assert!(val.is_object(), "schema {name} should be a JSON object");
        }
    }

    #[test]
    fn a_failed_node_keeps_the_tests_owed_and_the_cause_of_an_infrastructure_failure() {
        for failure in [
            Failure::TestsOwed {
                paths: vec!["tests/checkout.rs".into()],
            },
            Failure::Infra {
                cause: InfraCause::RunnerMissing,
                retries: 2,
            },
        ] {
            let event = EventBody::NodeFailed {
                node: NodePath::parse("review").unwrap(),
                visit: 1,
                failure,
            };
            let bytes = serde_json::to_vec(&event).unwrap();
            assert_eq!(serde_json::from_slice::<EventBody>(&bytes).unwrap(), event);
        }
        assert!(serde_json::from_str::<Failure>(r#"{"kind":"infra","retries":2}"#).is_err());
    }

    #[test]
    fn historical_infra_and_forge_failures_deserialize_and_render_distinctly() {
        let historical_infra = serde_json::json!({
            "kind": "infra",
            "detail": "check timeout",
            "retries": 2
        });
        let decoded_infra: Failure = serde_json::from_value(historical_infra).unwrap();
        assert_eq!(
            decoded_infra,
            Failure::Infra {
                cause: InfraCause::Other {
                    detail: "check timeout".to_string()
                },
                retries: 2,
            }
        );

        let mismatch = InfraCause::CheckoutMismatch {
            detail: "dirty tree".to_string(),
        };
        assert_eq!(
            mismatch.message(),
            "Review checkout does not match the run candidate"
        );
        assert!(mismatch.fix().unwrap().contains("Restore the checkout"));
        assert!(!mismatch.message().contains("Its checks could not run"));

        let historical_push = serde_json::json!({
            "kind": "forge",
            "action": "push `yunta/1` to `origin`",
            "response": "rejected",
            "no_changes": false
        });
        let decoded_forge: Failure = serde_json::from_value(historical_push).unwrap();
        assert_eq!(
            decoded_forge,
            Failure::Forge {
                action: ForgeAction::PushBranch,
                target: None,
                response: "rejected".to_string(),
                no_changes: false,
            }
        );

        let roundtrip_forge = Failure::Forge {
            action: ForgeAction::OpenPullRequest,
            target: Some("main".to_string()),
            response: "rate limit".to_string(),
            no_changes: false,
        };
        let encoded_forge = serde_json::to_value(&roundtrip_forge).unwrap();
        assert_eq!(
            serde_json::from_value::<Failure>(encoded_forge).unwrap(),
            roundtrip_forge
        );
    }

    #[test]
    fn promoted_session_failure_causes_preserve_handover_and_redact_remote() {
        for cause in [
            SessionFailureCause::StartupTimeout,
            SessionFailureCause::ProcessSpawnFailed,
            SessionFailureCause::SandboxRefused {
                detail: "/Users/alice/secret/path denied".to_string(),
            },
            SessionFailureCause::PolicyRefused {
                rule: "policy_provider_denied".to_string(),
                detail: "provider `codex` is not allowed".to_string(),
            },
            SessionFailureCause::TurnTruncated,
            SessionFailureCause::PromptRenderFailed {
                detail: "/Users/alice/prompt.md missing".to_string(),
            },
            SessionFailureCause::ProcessExited { exit_code: Some(2) },
        ] {
            assert!(!cause.hands_over(), "{cause:?}");
            assert!(!cause.message(false).is_empty(), "{cause:?}");
            assert!(cause.fix(false).is_some(), "{cause:?}");
            let remote_msg = cause.message(true);
            assert!(!remote_msg.contains("/Users/alice"), "{remote_msg}");
            assert!(
                !remote_msg.contains("policy_provider_denied"),
                "{remote_msg}"
            );
            assert!(cause.fix(true).is_some(), "{cause:?}");
        }
        assert!(SessionFailureCause::QuotaExhausted.hands_over());
        assert!(SessionFailureCause::RefusedAuthentication.hands_over());
        assert!(SessionFailureCause::RefusedModel.hands_over());
        assert!(SessionFailureCause::FlaggedRequest.hands_over());

        let multiline = SessionFailureCause::RefusedFinal {
            detail: "first line\nsecond stderr line".to_string(),
        };
        let local_msg = multiline.message(false);
        assert_eq!(local_msg, "first line");
        assert!(!local_msg.contains('\n'));
        assert!(!local_msg.contains("second stderr line"));
        assert_eq!(multiline.message(true), "the provider session failed");
    }
}
