//! What a run's window asks the daemon for: the calls of the model every screen shares, and the
//! reads of what only this screen opens beside it.
//!
//! One [`RunCall`] goes out as one [`Effect::Run`](crate::intent::Effect::Run) and comes back
//! with its answer as one [`News::RunAnswered`](crate::intent::News::RunAnswered). The answer
//! travels undecoded: the window that asked is the one place that knows what each call answers,
//! so there is no second list of types to keep in step with the model's.
//!
//! A call goes back to the window of its own run, never to the one on display by then.

use serde_json::{json, Value};
use yunta_protocol::methods::{
    DecisionGetParams, DecisionSubmission, Method, ProviderModelsParams, RunChangesParams,
    RunEventsParams, RunIdParams, RunPlanParams,
};
use yunta_render::run_window::Call;

/// One request of a run's window.
#[derive(Debug, Clone, PartialEq)]
pub enum RunCall {
    /// What the shared model asks for.
    Window(Box<Call>),
    /// The plan with this digest, with its proofs.
    Plan(RunPlanParams),
    /// What the run changed: every file with its counts, or one with its lines.
    Changes(RunChangesParams),
    /// A decision as it stood, for the round before the one on display.
    Round(DecisionGetParams),
    Receipt(RunIdParams),
    /// Whether the receipt says what the history of the run says.
    Verify(RunIdParams),
    /// A page of the run's own events.
    Events(RunEventsParams),
}

impl RunCall {
    /// The method that answers it.
    #[must_use]
    pub const fn method(&self) -> Method {
        match self {
            Self::Window(call) => match &**call {
                Call::ReadRun(_) => Method::RunGet,
                Call::ReadThread(_) => Method::RunThread,
                Call::ReadDecision(..) => Method::DecisionGet,
                Call::ReadVoice(_) => Method::RunVoice,
                Call::KeepNote(..) => Method::DecisionNote,
                Call::MarkOpened(_) => Method::DecisionMarkOpened,
                Call::Steer(..) => Method::SessionSteer,
                Call::Resolve(_) => Method::DecisionResolve,
                Call::Interrupt(_) => Method::SessionInterrupt,
                Call::Stop(_) => Method::RunStop,
                Call::Close(_) => Method::RunClose,
                Call::Resume(_) => Method::RunResume,
                Call::Grant(_) => Method::RunGrant,
                Call::Delete(_) => Method::RunDelete,
                Call::Start(_) => Method::RunStart,
                Call::Sync(_) => Method::RunSync,
                Call::ReadChat(_) => Method::SideChatGet,
                Call::Ask(_) => Method::SideChatAsk,
                Call::StopChat(_) => Method::SideChatStop,
                Call::ReadModels(_) => Method::ProviderModels,
                Call::ReadProviders => Method::ProviderStatus,
            },
            Self::Plan(_) => Method::RunPlan,
            Self::Changes(_) => Method::RunChanges,
            Self::Round(_) => Method::DecisionGet,
            Self::Receipt(_) => Method::RunReceipt,
            Self::Verify(_) => Method::RunVerify,
            Self::Events(_) => Method::RunEvents,
        }
    }

    /// Whether a person who asks for this follows the run, so its live topics are the ones to
    /// listen to. The side chat follows nothing: it answers its person whatever run they watch.
    /// What a provider offers is of no run.
    #[must_use]
    pub const fn follows_the_run(&self) -> bool {
        !matches!(self, Self::Window(call)
            if matches!(&**call, Call::ReadChat(_) | Call::Ask(_) | Call::StopChat(_)
                | Call::Delete(_) | Call::Start(_) | Call::ReadModels(_) | Call::ReadProviders))
    }

    /// The answer comes when something changes and not at once.
    #[must_use]
    pub fn waits(&self) -> bool {
        matches!(self, Self::Window(call)
            if matches!(&**call, Call::ReadChat(params) if params.after.is_some()))
    }

    /// The parameters, as the method takes them.
    #[must_use]
    pub fn params(&self) -> Value {
        match self {
            Self::Window(call) => match &**call {
                Call::ReadRun(run)
                | Call::ReadThread(run)
                | Call::Sync(run)
                | Call::StopChat(run) => value(run),
                Call::ReadDecision(_, params) => value(params),
                Call::ReadVoice(params) => value(params),
                Call::KeepNote(_, params) => value(params),
                Call::MarkOpened(params) => value(params),
                Call::Steer(_, params) | Call::Interrupt(params) => value(params),
                Call::Resolve(params) => value(DecisionSubmission {
                    return_after_commit: true,
                    supports_criterion_scopes: true,
                    answer: params.clone(),
                }),
                Call::Stop(params) | Call::Close(params) => value(params),
                Call::Resume(params) => value(params),
                Call::Grant(params) => value(params),
                Call::Delete(params) => value(params),
                Call::Start(params) => value(params),
                Call::ReadChat(params) => value(params),
                Call::Ask(params) => value(params),
                Call::ReadModels(refresh) => value(ProviderModelsParams { refresh: *refresh }),
                Call::ReadProviders => json!({}),
            },
            Self::Plan(params) => value(params),
            Self::Changes(params) => value(params),
            Self::Round(params) => value(params),
            Self::Receipt(params) | Self::Verify(params) => value(params),
            Self::Events(params) => value(params),
        }
    }
}

impl From<Call> for RunCall {
    fn from(call: Call) -> Self {
        Self::Window(Box::new(call))
    }
}

fn value<T: serde::Serialize>(params: T) -> Value {
    serde_json::to_value(params).unwrap_or_else(|_| json!({}))
}
