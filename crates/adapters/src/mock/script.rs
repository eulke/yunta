//! Playing one claimed script: the machine that turns a fixture's steps
//! into the event stream of a session.
//!
//! The machine is deliberately separate from claiming a script and
//! assembling the session around it. Once it starts it holds nothing of
//! the adapter — only the script it plays, the channel it plays into and
//! the two stops it answers to — so a played session cannot reach the
//! fixture other sessions are still claiming from, and a stop ends it
//! wherever it is.
//!
//! What the session says goes directly through the stream guard, so the
//! stream the engine sees obeys every lifecycle invariant a real driver's
//! stream obeys.
//!
//! Every send is checked: a receiver that is gone means the engine
//! stopped reading this session, and a script that keeps playing into a
//! closed channel is work nobody asked for.
//!
//! A session reaches the engine by two ways: its stream, which the engine
//! reads and appends to the run's log one event after another, and the calls
//! it places — a run tool or an in-memory [`yunta_core::port::PolicyBroker`]
//! authorization — whose effects are sequenced after what came before. A
//! real session's turn lies between what it emits and the call it places
//! next, and the engine reads the stream in that time; a script plays both
//! at once. So the player places a call only once the engine has read every
//! event the session said before it ([`super::line`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use yunta_core::events::{FailureCause, RefusalCause, ToolAction, ToolTarget};
use yunta_core::fence::Coverage;
use yunta_core::port::{AgentError, AgentEvent, AgentOutcome, RunToolsEndpoint};
use yunta_core::process::stream::{StreamDecision, StreamGuard};
use yunta_core::{ModelName, ProviderId, RunTool, SessionId, ToolNaming};

use super::effects::Asked;
use super::line::Said;
use super::run_tool::{call_run_tool, list_run_tools, RunToolCallError};
use super::stops::Stops;
use super::word::heard;
use super::{FileAct, MockOutcome, MockStep, ToolExpectation};
use crate::action::{self, Checkout};

/// One turn of a session's script, cut loose from the fixture it was claimed from.
pub(super) struct TurnPlay {
    pub(super) provider: ProviderId,
    pub(super) session_id: SessionId,
    pub(super) model: ModelName,
    pub(super) fence: Option<Coverage>,
    /// `true` on Turn 1 (emits `SessionOpened` and lists tools), `false` on follow-up turns.
    pub(super) emit_open: bool,
    pub(super) checkout: Checkout,
    /// How this mock names the run tools it calls.
    pub(super) naming: ToolNaming,
    /// How long one run tool call may take: the driver's own call timeout.
    pub(super) within: Duration,
    /// The effects this turn writes by asking the policy broker first —
    /// `None` when they were judged before the turn opened.
    pub(super) asked: Option<Asked>,
    pub(super) steps: Vec<MockStep>,
    pub(super) outcome: MockOutcome,
    pub(super) run_tools_endpoint: Option<RunToolsEndpoint>,
    /// Whether the session lists its run tools before Turn 1.
    pub(super) lists_tools: bool,
}

/// What a played session says on its stream, and the calls it makes on the
/// engine's run tools endpoint. Every event passes the stream guard before
/// it is sent.
struct Stream {
    provider: ProviderId,
    naming: ToolNaming,
    fence: Option<Coverage>,
    endpoint: Option<RunToolsEndpoint>,
    /// How long one run tool call may take before the driver gives up on it.
    within: Duration,
    checkout: Checkout,
    guard: StreamGuard,
    said: Said,
    /// Cleared when the player ends, before `said` is dropped: see `Drop`.
    playing: Arc<AtomicBool>,
}

impl Drop for Stream {
    /// Clears the playing flag before the stream's sender is dropped with the
    /// fields, so a reader that finds the stream ended finds the session no
    /// longer playing.
    fn drop(&mut self) {
        self.playing.store(false, Ordering::SeqCst);
    }
}

impl Stream {
    /// Sends one event the guard admits. `true` while the session may go
    /// on: the event went out (or was a skipped duplicate open), it was not
    /// a terminal one, and the engine still reads.
    fn send(&mut self, event: AgentEvent) -> bool {
        let event = match self.guard.step(event, self.provider.as_str()) {
            StreamDecision::Admit(event) => event,
            StreamDecision::Skip => return true,
            StreamDecision::Closed => return false,
        };
        let terminal = matches!(
            event,
            AgentEvent::Completed { .. } | AgentEvent::Failed { .. }
        );
        self.said.send(event) && !terminal
    }

    /// Waits until the engine has read every event this session said.
    /// `false` once the engine no longer reads, or a stop arrives first.
    async fn read_out(&mut self, stops: &Stops) -> bool {
        tokio::select! {
            read = self.said.read_out() => read,
            () = stops.awaited() => false,
        }
    }

    /// Sends `events` in order, stopping at the first that does not go on.
    fn emit(&mut self, events: impl IntoIterator<Item = AgentEvent>) -> bool {
        events.into_iter().all(|event| self.send(event))
    }

    /// Emits one step directly as [`AgentEvent`]s.
    fn say(&mut self, step: MockStep) -> bool {
        match step {
            MockStep::Note { text, .. } | MockStep::BeforeOpen { text, .. } => {
                self.send(AgentEvent::Note { text })
            }
            MockStep::Reasoning { .. }
            | MockStep::RetryNotice { .. }
            | MockStep::UnknownLine { .. } => true,
            MockStep::ToolUse { name, target, .. } => {
                let (emit_name, action, event_target) =
                    if let Some(tool) = RunTool::from_called(&name, self.naming) {
                        (tool.name().to_string(), tool.action(), tool.target())
                    } else if let Some((server, tool)) = name
                        .strip_prefix("mcp__")
                        .and_then(|rest| rest.split_once("__"))
                    {
                        let (action, target) = action::of_other_server(server, tool);
                        (name, action, target)
                    } else {
                        let (action, target) = action::of_command(&target, &self.checkout);
                        (name, action, target)
                    };
                self.send(AgentEvent::ToolUse {
                    name: emit_name,
                    action,
                    target: event_target,
                })
            }
            MockStep::FileCall { action, path, .. } => {
                let (tool_name, act) = match action {
                    FileAct::Read => ("Read", ToolAction::Read),
                    FileAct::Edit => ("Edit", ToolAction::Edit),
                    FileAct::Write => ("Write", ToolAction::Write),
                };
                let (action, target) = action::of_path(act, &path, &self.checkout);
                self.send(AgentEvent::ToolUse {
                    name: tool_name.to_string(),
                    action,
                    target,
                })
            }
            MockStep::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                ..
            } => self.send(AgentEvent::Usage {
                input_tokens: Some(input_tokens),
                output_tokens: Some(output_tokens),
                cached_input_tokens,
            }),
            MockStep::RunTool { .. }
            | MockStep::RunToolRejected { .. }
            | MockStep::AwaitsWord { .. } => true,
        }
    }

    /// Ends the session failed with `message`.
    fn fail(&mut self, message: String) -> bool {
        self.send(AgentEvent::Failed {
            error: AgentError::message(message),
            cause: FailureCause::Refused(RefusalCause::Final),
        });
        false
    }

    /// Plays one step. A run tool step calls the engine once it has read what
    /// the session said, and a rejected one is reported without a call; a step
    /// that awaits a word says nothing and holds the session until the word
    /// stands; any other step is printed as its CLI prints it.
    async fn step(&mut self, step: MockStep, stops: &Stops) -> bool {
        match step {
            MockStep::RunTool {
                tool,
                arguments,
                expect,
                ..
            } => self.read_out(stops).await && self.run_tool(tool, arguments, expect).await,
            MockStep::RunToolRejected { tool, .. } => {
                self.send(AgentEvent::RunToolRejected { tool })
            }
            MockStep::AwaitsWord { word, .. } => heard(&word, stops).await,
            step => self.say(step),
        }
    }

    /// One run tool step: a real MCP call, judged against what the step
    /// expects. A refusal the step expects is audited and the session goes
    /// on. The other mismatches fail it, because a fixture that got the
    /// other answer is asserting something the engine does not do.
    async fn run_tool(
        &mut self,
        tool: String,
        arguments: serde_json::Map<String, serde_json::Value>,
        expect: ToolExpectation,
    ) -> bool {
        let called = call_run_tool(self.endpoint.as_ref(), &tool, arguments, self.within).await;
        match (called, expect) {
            (Ok(answer), ToolExpectation::Accepted) => {
                // The call is the CLI's own tool use, named the way its CLI
                // names the tool.
                let name = RunTool::parse(&tool)
                    .map_or_else(|| tool.clone(), |known| known.called(self.naming));
                self.say(MockStep::ToolUse {
                    name,
                    target: answer,
                    after_ms: 0,
                })
            }
            // The engine answered the call, with a refusal or a protocol error:
            // the CLI reports the rejection, and the session takes it and goes on.
            (
                Err(RunToolCallError::Refused { .. } | RunToolCallError::Call { .. }),
                ToolExpectation::Refused,
            ) => {
                let mut events = call_rejection(&tool);
                let (action, target) = RunTool::parse(&tool).map_or_else(
                    || (ToolAction::Call, ToolTarget::opaque(tool.as_bytes())),
                    |known| (known.action(), known.target()),
                );
                events.push(AgentEvent::ToolUse {
                    name: tool,
                    action,
                    target,
                });
                self.emit(events)
            }
            (Err(_), _) => self.emit_run_tool_failure(&tool),
            (Ok(_), ToolExpectation::Refused) => self
                .fail("fixture expected a refused run tool call and it was accepted".to_string()),
        }
    }

    fn emit_run_tool_failure(&mut self, tool: &str) -> bool {
        let mut events = call_rejection(tool);
        let message = RunTool::parse(tool).map_or_else(
            || "run tool call failed".to_string(),
            |known| format!("run tool `{}` failed", known.name()),
        );
        events.push(AgentEvent::Failed {
            error: AgentError::message(message),
            cause: FailureCause::Refused(RefusalCause::Final),
        });
        self.emit(events);
        false
    }
}

/// What a failed call leaves in the stream for the run tool it named: the
/// rejection its CLI reports. Whether the call reached the engine is for the
/// engine to read from its own listener.
fn call_rejection(tool: &str) -> Vec<AgentEvent> {
    RunTool::parse(tool)
        .map(|known| AgentEvent::RunToolRejected { tool: known })
        .into_iter()
        .collect()
}

/// The session's opening: the lines its CLI prints before it opens, then the
/// opening line itself and the run tool listing. `false` once the session
/// has ended.
async fn opening(
    stream: &mut Stream,
    stops: &Stops,
    before_open: Vec<MockStep>,
    session: &SessionId,
    model: &ModelName,
    lists_tools: bool,
) -> bool {
    // A line the session emits before it opens goes out first, and the
    // stream guard refuses it there: nothing after it is read.
    if !stepped(before_open, stream, stops).await {
        return false;
    }
    if !stream.send(AgentEvent::SessionOpened {
        session_id: session.clone(),
        model: Some(model.clone()),
        fence: stream.fence.clone(),
    }) {
        return false;
    }
    if let (true, Some(endpoint)) = (lists_tools, &stream.endpoint) {
        list_run_tools(endpoint, stream.within).await;
    }
    true
}

/// The steps that run before the session opens, and the rest, in script order.
fn before_opening(steps: Vec<MockStep>) -> (Vec<MockStep>, Vec<MockStep>) {
    steps
        .into_iter()
        .partition(|step| matches!(step, MockStep::BeforeOpen { .. }))
}

/// Plays `turn` down the line `said` until it runs out, a stop arrives, or
/// the engine stops listening. `playing` is cleared as it ends.
pub(super) async fn play(turn: TurnPlay, said: Said, stops: Stops, playing: Arc<AtomicBool>) {
    let guard = if turn.emit_open {
        StreamGuard::default()
    } else {
        StreamGuard::continuing()
    };
    let mut stream = Stream {
        provider: turn.provider,
        naming: turn.naming,
        fence: turn.fence,
        endpoint: turn.run_tools_endpoint,
        within: turn.within,
        checkout: turn.checkout,
        guard,
        said,
        playing,
    };
    let (before_open, steps) = before_opening(turn.steps);
    let opened = if turn.emit_open {
        opening(
            &mut stream,
            &stops,
            before_open,
            &turn.session_id,
            &turn.model,
            turn.lists_tools,
        )
        .await
    } else {
        stepped(before_open, &mut stream, &stops).await
    };
    if !opened
        || !wrote(turn.asked, &turn.session_id, &mut stream, &stops).await
        || !stepped(steps, &mut stream, &stops).await
    {
        return;
    }
    end(turn.outcome, &mut stream, &stops).await;
}

/// The session's writes that it asks the engine about, once the engine has
/// read its opening. `false` once the session has ended, failed or unheard.
async fn wrote(
    asked: Option<Asked>,
    session: &SessionId,
    stream: &mut Stream,
    stops: &Stops,
) -> bool {
    let Some(asked) = asked else {
        return true;
    };
    if asked.asks() && !stream.read_out(stops).await {
        return false;
    }
    match asked.written(session).await {
        Ok(()) => true,
        Err(message) => stream.fail(message),
    }
}

/// Plays `steps`, each after its delay. `false` once a stop arrives first,
/// a word awaited can no longer be given, or the session has failed or gone
/// unheard.
async fn stepped(steps: Vec<MockStep>, stream: &mut Stream, stops: &Stops) -> bool {
    for step in steps {
        if !stops.waited(step.after_ms()).await {
            return false;
        }
        if !stream.step(step, stops).await {
            return false;
        }
    }
    true
}

/// How a session that played its whole script ends.
async fn end(outcome: MockOutcome, stream: &mut Stream, stops: &Stops) {
    match outcome {
        MockOutcome::Completed { summary } => {
            stream.send(AgentEvent::Completed {
                result: AgentOutcome { summary },
            });
        }
        MockOutcome::Failed { message, .. } => {
            let cause = crate::failure::classify(&message);
            stream.send(AgentEvent::Failed {
                error: AgentError::message(message),
                cause,
            });
        }
        MockOutcome::Limited { resets_at } => {
            let resets_at = resets_at.and_then(|s| jiff::Timestamp::from_second(s).ok());
            stream.send(AgentEvent::Failed {
                error: AgentError::message("usage limit reached".to_string()),
                cause: FailureCause::Limit { resets_at },
            });
        }
        // Crash ends with no terminal event at all — a real crash: the engine
        // synthesizes the failure, not the driver. Hang additionally waits
        // for a stop before ending, simulating a stuck session a timeout
        // would have to act on.
        MockOutcome::Crash => {}
        MockOutcome::Hang { .. } => stops.awaited().await,
    }
}
