//! What a session-level event says happened, read as a person reads it.

use super::NoteDigest;
use crate::best_effort::BestEffortStep;
use crate::events::{
    AgentMessagePayload, AgentMessageType, LoggedWords, RunToolFailedPayload,
    RunToolRefusedPayload, SessionEvent, ToolAction, ToolTarget,
};
use crate::fence::Coverage;
use crate::port::PolicyApplied;
use crate::{AgentName, Capability, ModelName, ProviderId, SessionId};

/// One thing that happened inside a node's session.
#[derive(Debug, Clone, PartialEq)]
pub enum Happening {
    Opened {
        agent: Option<AgentName>,
        model: Option<ModelName>,
        /// How much of the session the adapter's fence covered — what
        /// says whether a write that reached the diff should have been
        /// possible at all. `None` when the adapter built none.
        fence: Option<Coverage>,
    },
    /// A tool the agent called, named apart from every other message
    /// because a call is what a reader scans for.
    Called {
        tool: Option<String>,
        action: ToolAction,
        target: Option<ToolTarget>,
        /// The session the call was made in; `None` on a log older than
        /// calls that name it.
        session: Option<SessionId>,
    },
    /// Anything else the session said: what kind of message it was,
    /// what the log kept of it — for a note, its size and digest, never
    /// its words — and what it reported spending.
    Message {
        kind: AgentMessageType,
        note: Option<NoteDigest>,
        /// The words an older log stored as a note's text.
        text: Option<LoggedWords>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
    Degraded {
        capability: Capability,
        adapter: ProviderId,
        /// What the engine did instead. A degradation naming only what
        /// was missing leaves a reader guessing whether anything holds.
        policy: PolicyApplied,
    },
    /// A write the fence turned down, and what it would have touched.
    Refused(ToolTarget),
    /// A best-effort step the run went on past, with the cause its source
    /// gave for the failure.
    BestEffortFailed { step: BestEffortStep, cause: String },
    /// One failed call is a moment in the chronicle.
    RunToolFailed {
        tool: crate::RunTool,
        cause: crate::events::RunToolFailureCause,
    },
    /// A call the engine refused, with why.
    RunToolRefused {
        tool: crate::RunTool,
        reason: crate::events::RunToolRefusal,
    },
    /// The session lost its service, saying this.
    CutOff { message: String },
    /// Its service answers again, after this long.
    Reconnected { waited: std::time::Duration },
}

impl From<&SessionEvent> for Happening {
    fn from(event: &SessionEvent) -> Self {
        match event {
            SessionEvent::Opened(p) => Happening::Opened {
                agent: p.agent.clone(),
                model: p.model.clone(),
                fence: p.fence.clone(),
            },
            SessionEvent::Message(p) => p.into(),
            SessionEvent::CapabilityDegraded(p) => Happening::Degraded {
                capability: p.capability,
                adapter: p.adapter.clone(),
                policy: p.policy.clone(),
            },
            SessionEvent::WriteRefused(p) => Happening::Refused(p.target.clone()),
            SessionEvent::RunToolFailed(p) => p.into(),
            SessionEvent::RunToolRefused(p) => p.into(),
            SessionEvent::ServiceUnreachable(p) => Happening::CutOff {
                message: p.message.clone(),
            },
            SessionEvent::ServiceReachable(p) => Happening::Reconnected {
                waited: std::time::Duration::from_millis(p.waited_ms),
            },
            SessionEvent::BestEffortFailed(p) => Happening::BestEffortFailed {
                step: p.step,
                cause: p.cause.clone(),
            },
        }
    }
}

/// A message that names a tool is a call, with the session it was made in;
/// any other is what the session said.
impl From<&AgentMessagePayload> for Happening {
    fn from(payload: &AgentMessagePayload) -> Self {
        match &payload.tool_name {
            Some(_) => Happening::Called {
                tool: payload.tool_name.clone(),
                action: payload.tool_action(),
                target: payload.target.clone(),
                session: payload.session.clone(),
            },
            None => Happening::Message {
                kind: payload.message_type,
                note: payload.note.clone(),
                text: payload.text.clone(),
                input_tokens: payload.input_tokens,
                output_tokens: payload.output_tokens,
            },
        }
    }
}

/// A failed call to a run tool, with the tool and its cause.
impl From<&RunToolFailedPayload> for Happening {
    fn from(payload: &RunToolFailedPayload) -> Self {
        Happening::RunToolFailed {
            tool: payload.tool,
            cause: payload.cause,
        }
    }
}

/// A call to a run tool the engine refused, with the tool and why.
impl From<&RunToolRefusedPayload> for Happening {
    fn from(payload: &RunToolRefusedPayload) -> Self {
        Happening::RunToolRefused {
            tool: payload.tool,
            reason: payload.reason,
        }
    }
}
