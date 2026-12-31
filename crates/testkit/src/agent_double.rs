//! In-process protocol-speaking [`ProviderRuntime`] test double that genuinely
//! connects to the engine's live `RunToolServer` Unix socket (`tools/list`, `submit`,
//! `answer_note`) so integration tests traverse the real engine execution loop,
//! tool validation, delivery judgment, and receipt verification without spawning
//! external cloud LLMs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::plans;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};
use yunta_domain::document::{
    GateRecommendation, QuestionItem, QuestionType, QuestionsDocument, RecommendationDocument,
    SpecDocument, TaskCriterion,
};
use yunta_domain::id::{GateId, OptionId, TaskId};
use yunta_domain::launch::SandboxBackend;
use yunta_domain::plan::{How, PlanDocument, PlanStep, PlannedChange};
use yunta_domain::prices::Speed;
use yunta_domain::protected::is_closed_to_all;
use yunta_domain::session_model::RelayCause;
use yunta_domain::spend::TokenTotals;
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    classify_provider_error, BoxFuture, ModelReport, ModelUsage, PermissionDecision, ProviderError,
    ProviderRuntime, RequestUsage, Session, SessionControl, SessionEnd, SessionEvent,
    SessionFailureCause, SessionSpec, StopReason, Turn, TurnUsage, WhenFlagged,
};

/// Capacity of the session event channel for test double sessions.
const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Capacity of the incoming turn channel for test double sessions.
const TURN_CHANNEL_CAPACITY: usize = 16;

/// Synthetic uncached input token count reported per completed turn.
const TEST_UNCACHED_INPUT_TOKENS: u64 = 120;

/// Synthetic cache read token count reported per completed turn.
const TEST_CACHE_READ_TOKENS: u64 = 40;

/// Synthetic output token count reported per completed turn.
const TEST_OUTPUT_TOKENS: u64 = 60;

/// Seconds a turn waits for the interrupt it works after. An engine that sends it does so at
/// once; without a limit, one that does not would hang its test instead of failing it.
const INTERRUPT_LIMIT_SECS: u64 = 5;

/// Behavioral mode for [`ProtocolTestProvider`].
#[derive(Debug, Clone)]
pub enum ProtocolTestMode {
    /// Fulfill declared outputs and carried notes via the real `RunToolServer` socket.
    AutoFulfill,
    /// Supply a guard whose verdict can change with the candidate checkout.
    AutoFulfillWithPlanGuard { command: String },
    /// Submit the supplied assignment through the same validation as a planner.
    AutoFulfillWithPlan { plan: Box<PlanDocument> },
    /// Submit the supplied text for each declared text output.
    AutoFulfillWithText { value: String },
    /// Publish a distinct proposal, then patch only its description on a return visit.
    RevisePlan,
    /// Fulfill declared outputs like [`Self::AutoFulfill`] and report `model` as the
    /// concrete resolved model when an auto-model session opens (`spec.model.is_none()`).
    AutoFulfillWithResolvedModel { model: String },
    /// Fail the first `fail_count` opened sessions with [`SessionFailureCause::QuotaExhausted`],
    /// then fulfill subsequent sessions cleanly (for testing cross-provider fallback handover).
    QuotaExhaustedFirst { fail_count: usize },
    /// Fail every session with [`SessionFailureCause::QuotaExhausted`], as an account whose quota
    /// is spent on every agent profile of the chain.
    AlwaysQuotaExhausted,
    /// Fail every session opened for `provider` with `cause`, as that provider's account
    /// refusing it, and fulfill every other provider's sessions like [`Self::AutoFulfill`].
    RefusedBy {
        provider: String,
        cause: SessionFailureCause,
    },
    /// Fail the first `fail_count` opened sessions with the cause a driver reads in `message`,
    /// then fulfill subsequent sessions cleanly.
    FailsFirst { message: String, fail_count: usize },
    /// Exit cleanly (`Ended(SessionEnd::Clean)`) immediately on turn 1 without emitting `TurnEnded`.
    PrematureCleanExit,
    /// Emit `TurnEnded { stop_reason: StopReason::MaxTokens }` on every turn (testing truncation handling).
    MaxTokensTruncated,
    /// Report token usage ONLY on `TurnEnded { usage: Some(...) }` without emitting
    /// mid-turn `SessionEvent::Usage` frames.
    TurnEndedUsageOnly { input: u64, output: u64 },
    /// Say what each turn used before its work, as a CLI that counts every request, and hand in the
    /// work of [`Self::AutoFulfill`] unless an interrupt answers the count.
    CountsFirst { input: u64, output: u64 },
    /// Block on turn 1 until [`SessionControl::send`] delivers a steer message or [`SessionControl::interrupt`] fires.
    WaitForSteerOrInterrupt,
    /// Block on turn 1 like [`Self::WaitForSteerOrInterrupt`], and stay at work on the turn after
    /// it, once it has spoken, until the test raises `read`: a step that ends folds what its agent
    /// said, so a test that reads the words needs the agent still working.
    WaitThenTalk { read: Arc<Notify> },
    /// On the first turn of the first session, write `contents` over the login file the
    /// session's built home links, as a CLI does when it logs in as another account or rewrites
    /// its tokens, then fulfill like [`Self::AutoFulfill`].
    ReplaceLoginFirst { contents: String },
    /// On the first turn of the first session, write `contents` over the login file like
    /// [`Self::ReplaceLoginFirst`], then block like [`Self::WaitForSteerOrInterrupt`] until an
    /// interrupt fires, as a CLI the daemon stops in the middle of a turn.
    ReplaceLoginThenWait { contents: String },
    /// Replace the login like [`Self::ReplaceLoginFirst`] and fulfill; closing the first session
    /// raises `hold.closing` and finishes only once the test raises `hold.release`, as a CLI slow
    /// to exit while the daemon begins to stop.
    ReplaceLoginThenHoldClose { contents: String, hold: CloseHold },
    /// On the first turn of the first session, invoke the `ask` tool with a three-question
    /// [`QuestionsDocument`] (`Bool`, `Choice`, `Text`) to park on a real `DecisionKind::Questions`
    /// decision, then fulfill normally on subsequent turns.
    AskQuestions,
    /// Fulfill like [`Self::AutoFulfill`], and let the CLI of every session of `provider` say
    /// more in the turns `turns` holds, from the first one on.
    Saying {
        provider: String,
        turns: Vec<SaidInTurn>,
    },
    /// Fulfill like [`Self::AutoFulfill`], and let the CLI of every session of `provider` say as it
    /// opens that `model` answers, whichever it was asked for.
    OpensOn { provider: String, model: String },
    /// The model of every session of `provider` takes none of its requests, because each is
    /// flagged as unsafe. As Claude Code does, the CLI goes on with `to`, unless the session was
    /// asked to end there or nobody said where to go: then the turn ends on the refusal and the
    /// process stays, to refuse the next one.
    Flagged {
        provider: String,
        to: Option<String>,
    },
}

/// What a CLI says in one turn of [`ProtocolTestMode::Saying`] beside its work.
#[derive(Debug, Clone, Default)]
pub struct SaidInTurn {
    /// What the CLI waits for before it does anything in the turn, when it is slower than another.
    pub once: Option<Arc<Notify>>,
    pub before_its_work: Vec<SessionEvent>,
    pub work: TurnWork,
    /// What waits in the queue when the engine reads that the turn ended.
    pub after_its_end: Vec<SessionEvent>,
    /// What the driver hears as the turn ends, and the engine finds once it has read all of that.
    pub between_turns: Vec<SessionEvent>,
}

/// What a turn of [`SaidInTurn`] says when the model of `report` answers from there on. The policy
/// of the session is asked as it is said, as a driver does.
#[must_use]
pub fn says_model(report: ModelReport) -> SessionEvent {
    SessionEvent::Model {
        report,
        decision: PermissionDecision::Allow,
    }
}

/// What a turn of [`ProtocolTestMode::Saying`] does between what it says first and its end.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TurnWork {
    /// The work of [`ProtocolTestMode::AutoFulfill`].
    #[default]
    Fulfill,
    /// The same work, once an interrupt was sent that comes too late to stop it. Before that, it
    /// asks to write a file and to run a command.
    FulfillOnceInterrupted,
    /// Nothing, until an interrupt ends the turn.
    WaitForInterrupt,
    /// Nothing: the turn ends with the work undone, so the session needs another one.
    Nothing,
    /// Nothing: its model does not take the request, because it was flagged as unsafe.
    Refused,
    /// Nothing: the provider does not have its model.
    NoSuchModel,
    /// The questions of [`ProtocolTestMode::AskQuestions`], and then a request that ends as
    /// [`Self::Refused`].
    AskThenRefused,
}

/// Shared observer recording every prompt and steer turn delivered to [`ProtocolTestProvider`].
#[derive(Debug, Default)]
pub struct TestProviderTrace {
    pub opened_providers: Mutex<Vec<String>>,
    /// The handle each session was asked to resume, in the order of `opened_providers`.
    pub resumed_with: Mutex<Vec<Option<String>>>,
    pub received_prompts: Mutex<Vec<String>>,
    /// What Yunta's own tools answered to each call that fulfills a visit, in order.
    pub tool_answers: Mutex<Vec<Value>>,
    /// What a session's policy answered to [`TurnWork::FulfillOnceInterrupted`]: to the file, and
    /// to the command.
    pub permissions: Mutex<Vec<PermissionDecision>>,
    pub interrupted: AtomicBool,
    pub open_count: AtomicUsize,
}

impl TestProviderTrace {
    /// Creates an empty shared trace.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

/// Two signals around the close of a session of [`ProtocolTestMode::ReplaceLoginThenHoldClose`]:
/// the double raises `closing` once the engine starts closing the session, and finishes closing
/// only after the test raises `release`. Each signal keeps its permit, so neither side must be
/// waiting first.
#[derive(Debug, Clone, Default)]
pub struct CloseHold {
    pub closing: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// Two signals around the opening of each session of the providers [`OpenHold::factory`] makes:
/// they raise `opening` once a drive opens a session, and open it only after the test raises
/// `release`, so a test holds a step without a clock. Each signal keeps its permit, so neither
/// side must be waiting first.
#[derive(Debug, Clone, Default)]
pub struct OpenHold {
    pub opening: Arc<Notify>,
    pub release: Arc<Notify>,
}

impl OpenHold {
    /// A factory for `Engine::set_provider_factory` whose providers fulfill every node like
    /// [`ProtocolTestMode::AutoFulfill`], each session once `release` lets it open.
    #[must_use]
    pub fn factory(&self) -> Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync> {
        self.factory_in(ProtocolTestMode::AutoFulfill)
    }

    /// [`Self::factory`] whose sessions do what `mode` says once they open.
    #[must_use]
    pub fn factory_in(
        &self,
        mode: ProtocolTestMode,
    ) -> Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync> {
        let hold = self.clone();
        let trace = TestProviderTrace::new();
        Arc::new(move |kind| {
            Box::new(HeldProvider {
                hold: hold.clone(),
                inner: ProtocolTestProvider::new(kind, mode.clone(), Arc::clone(&trace)),
            })
        })
    }
}

struct HeldProvider {
    hold: OpenHold,
    inner: ProtocolTestProvider,
}

impl ProviderRuntime for HeldProvider {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        Box::pin(async move {
            self.hold.opening.notify_one();
            self.hold.release.notified().await;
            self.inner.open(spec).await
        })
    }
}

/// Protocol-speaking test double implementing [`ProviderRuntime`] over the real `RunToolServer` socket.
pub struct ProtocolTestProvider {
    kind: ProviderKind,
    mode: ProtocolTestMode,
    trace: Arc<TestProviderTrace>,
}

impl ProtocolTestProvider {
    /// Creates a provider double with the given kind, mode, and trace recorder.
    pub fn new(kind: ProviderKind, mode: ProtocolTestMode, trace: Arc<TestProviderTrace>) -> Self {
        Self { kind, mode, trace }
    }

    /// Returns a factory closure suitable for `Engine::set_provider_factory` that fulfills
    /// all declared outputs and carried notes over the live `RunToolServer` Unix socket.
    pub fn auto_fulfill_factory(
    ) -> Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync> {
        let trace = TestProviderTrace::new();
        Self::factory(ProtocolTestMode::AutoFulfill, trace)
    }

    /// Returns a factory closure like [`Self::auto_fulfill_factory`] that also emits a
    /// concrete model (`SessionEvent::Model`) for auto-model sessions.
    pub fn auto_fulfill_with_resolved_model_factory(
        model: impl Into<String>,
    ) -> Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync> {
        let trace = TestProviderTrace::new();
        Self::factory(
            ProtocolTestMode::AutoFulfillWithResolvedModel {
                model: model.into(),
            },
            trace,
        )
    }

    /// Returns a factory closure sharing a single [`TestProviderTrace`] across all provider kinds.
    pub fn factory(
        mode: ProtocolTestMode,
        trace: Arc<TestProviderTrace>,
    ) -> Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync> {
        Arc::new(move |kind| Box::new(Self::new(kind, mode.clone(), Arc::clone(&trace))))
    }
}

struct DoubleControl {
    turns_tx: mpsc::Sender<Turn>,
    interrupted: Arc<AtomicBool>,
    interrupt_notify: Arc<Notify>,
    trace: Arc<TestProviderTrace>,
    handle: String,
    opened_with: Option<ModelReport>,
    /// Held by the first close only, so a second close of the same session never waits.
    close_hold: Mutex<Option<CloseHold>>,
}

impl SessionControl for DoubleControl {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        let tx = self.turns_tx.clone();
        Box::pin(async move {
            tx.send(turn)
                .await
                .map_err(|e| ProviderError::Protocol(format!("test provider closed: {e}")))
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.interrupted.store(true, Ordering::SeqCst);
        self.trace.interrupted.store(true, Ordering::SeqCst);
        self.interrupt_notify.notify_waiters();
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        let hold = self
            .close_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.closing.notify_one();
                hold.release.notified().await;
            }
            Ok(())
        })
    }

    fn resume_handle(&self) -> Option<String> {
        Some(self.handle.clone())
    }

    fn opened_with(&self) -> Option<ModelReport> {
        self.opened_with.clone()
    }
}

impl ProviderRuntime for ProtocolTestProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        let mode = self.mode.clone();
        let trace = Arc::clone(&self.trace);
        Box::pin(async move {
            let ordinal = trace.open_count.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut guard) = trace.opened_providers.lock() {
                guard.push(spec.provider.declaration.id.clone());
            }
            if let Ok(mut guard) = trace.resumed_with.lock() {
                guard.push(spec.resume_handle.clone());
            }

            let (events_tx, events_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
            let (turns_tx, mut turns_rx) = mpsc::channel::<Turn>(TURN_CHANNEL_CAPACITY);
            let interrupted = Arc::new(AtomicBool::new(false));
            let interrupt_notify = Arc::new(Notify::new());
            let ctrl = Arc::new(DoubleControl {
                turns_tx,
                interrupted: Arc::clone(&interrupted),
                interrupt_notify: Arc::clone(&interrupt_notify),
                trace: Arc::clone(&trace),
                // The open ordinal, not the process mark: the mark carries the
                // data directory's digest, which differs between surfaces whose
                // event logs must match byte for byte.
                handle: format!("test-handle-{ordinal}"),
                opened_with: match &mode {
                    ProtocolTestMode::OpensOn { provider, model }
                        if *provider == spec.provider.declaration.id =>
                    {
                        Some(ModelReport::of(model))
                    }
                    _ => None,
                },
                close_hold: Mutex::new(match &mode {
                    ProtocolTestMode::ReplaceLoginThenHoldClose { hold, .. } if ordinal == 0 => {
                        Some(hold.clone())
                    }
                    _ => None,
                }),
            });

            tokio::spawn(async move {
                // A CLI names in its counts the model that answers, which can differ from the one
                // it was asked for.
                let mut runs = match &mode {
                    ProtocolTestMode::OpensOn { provider, model }
                        if *provider == spec.provider.declaration.id =>
                    {
                        Some(model.clone())
                    }
                    _ => spec.model.clone(),
                };
                let mut turn_num = 0usize;
                let mut initial_prompt = String::new();
                while let Some(turn) = turns_rx.recv().await {
                    turn_num += 1;
                    if turn_num == 1 {
                        initial_prompt = turn.prompt.clone();
                    }
                    if let Ok(mut guard) = trace.received_prompts.lock() {
                        guard.push(turn.prompt.clone());
                    }

                    let said = said_in(&mode, turn_num, &spec);
                    if let Some(once) = said.once {
                        once.notified().await;
                    }
                    let mut words = String::new();
                    for event in said.before_its_work {
                        if let SessionEvent::Voice { delta } = &event {
                            words.push_str(delta);
                        }
                        goes_on_with(&mut runs, &event);
                        // best-effort: notify receiver if test session is still open.
                        let _ = events_tx.send(as_a_driver(&spec, event)).await;
                    }
                    let ends = match said.work {
                        TurnWork::Fulfill => None,
                        TurnWork::FulfillOnceInterrupted => {
                            if let Ok(mut answers) = trace.permissions.lock() {
                                let file = spec.tree.join("asked.txt");
                                answers.push(spec.policy.authorize_write(&file));
                                answers.push(spec.policy.authorize_command("true"));
                            }
                            let limit = Duration::from_secs(INTERRUPT_LIMIT_SECS);
                            let interrupt = until(&interrupted, &interrupt_notify);
                            // best-effort: a turn nobody interrupts works all the same.
                            let _ = tokio::time::timeout(limit, interrupt).await;
                            None
                        }
                        TurnWork::WaitForInterrupt => {
                            until(&interrupted, &interrupt_notify).await;
                            Some(StopReason::Interrupted)
                        }
                        TurnWork::Nothing => Some(StopReason::EndTurn),
                        TurnWork::NoSuchModel => {
                            let message = "no such model".to_owned();
                            let cause = SessionFailureCause::RefusedModel { message };
                            Some(StopReason::Failed(cause))
                        }
                        TurnWork::Refused | TurnWork::AskThenRefused => {
                            if said.work == TurnWork::AskThenRefused {
                                ask_the_person(&spec, &events_tx).await;
                            }
                            Some(StopReason::Failed(SessionFailureCause::FlaggedRequest {
                                message: "API Error: safeguards flagged this message".to_owned(),
                            }))
                        }
                    };
                    let used = used_by(runs.clone(), tokens(TEST_UNCACHED_INPUT_TOKENS, 0, 0));
                    let ends = ends.map(|stop| (stop, Some(used))).or_else(|| {
                        let cause = refused_in(&mode, ordinal, &spec)?;
                        Some((StopReason::Failed(cause), None))
                    });
                    if let Some((stop_reason, usage)) = ends {
                        let heard = heard_by_the_driver(&spec, said.between_turns);
                        // best-effort: notify receiver if test session is still open.
                        let _ = events_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason,
                                usage,
                                response_text: words,
                            })
                            .await;
                        for event in &heard {
                            goes_on_with(&mut runs, event);
                        }
                        say_once_read(heard, &events_tx).await;
                        continue;
                    }

                    match &mode {
                        ProtocolTestMode::AutoFulfillWithResolvedModel { model }
                            if turn_num == 1 && spec.model.is_none() =>
                        {
                            let said =
                                SessionEvent::model(spec.policy.as_ref(), ModelReport::of(model));
                            goes_on_with(&mut runs, &said);
                            // best-effort: report concrete handshake/init model for auto-model runs.
                            let _ = events_tx.send(said).await;
                        }
                        ProtocolTestMode::PrematureCleanExit => {
                            // best-effort: notify receiver of premature clean exit without `TurnEnded`.
                            let _ = events_tx.send(SessionEvent::Ended(SessionEnd::Clean)).await;
                            return;
                        }
                        ProtocolTestMode::MaxTokensTruncated => {
                            // best-effort: emit truncated `TurnEnded(MaxTokens)`.
                            let _ = events_tx
                                .send(SessionEvent::TurnEnded {
                                    turn_id: turn.id.clone(),
                                    stop_reason: StopReason::MaxTokens,
                                    usage: None,
                                    response_text: "truncated output".to_string(),
                                })
                                .await;
                            continue;
                        }
                        ProtocolTestMode::TurnEndedUsageOnly { input, output } => {
                            let used = used_by(runs.clone(), tokens(*input, 0, *output));
                            // best-effort: report usage exclusively on `TurnEnded`.
                            let _ = events_tx
                                .send(SessionEvent::TurnEnded {
                                    turn_id: turn.id.clone(),
                                    stop_reason: StopReason::EndTurn,
                                    usage: Some(used),
                                    response_text: "completed with turn-end usage".to_string(),
                                })
                                .await;
                            continue;
                        }
                        ProtocolTestMode::CountsFirst { input, output } => {
                            let used = tokens(*input, 0, *output);
                            let said = vec![
                                SessionEvent::Usage(one_request(runs.clone(), used)),
                                SessionEvent::Voice {
                                    delta: "at work\n".to_string(),
                                },
                            ];
                            say_once_read(said, &events_tx).await;
                            // The engine reads what follows the count once it answered the count.
                            once_read(&events_tx).await;
                            if interrupted.swap(false, Ordering::SeqCst) {
                                // best-effort: notify receiver if test session is still open.
                                let _ = events_tx
                                    .send(SessionEvent::TurnEnded {
                                        turn_id: turn.id,
                                        stop_reason: StopReason::Interrupted,
                                        usage: Some(used_by(runs.clone(), used)),
                                        response_text: "interrupted".to_string(),
                                    })
                                    .await;
                                continue;
                            }
                        }
                        ProtocolTestMode::WaitForSteerOrInterrupt
                        | ProtocolTestMode::WaitThenTalk { .. }
                            if turn_num == 1 =>
                        {
                            // best-effort: notify receiver if test session is still open.
                            let _ = events_tx
                                .send(SessionEvent::Voice {
                                    delta: "waiting for steer or interrupt\n".to_string(),
                                })
                                .await;
                            until(&interrupted, &interrupt_notify).await;
                            // Emit Interrupted cleanly and stay open so the engine delivers the
                            // queued steering message on turn 2 without overlapping turns.
                            // best-effort: notify receiver if test session is still open.
                            let _ = events_tx
                                .send(SessionEvent::TurnEnded {
                                    turn_id: turn.id.clone(),
                                    stop_reason: StopReason::Interrupted,
                                    usage: Some(used_by(runs.clone(), tokens(35, 0, 0))),
                                    response_text: "interrupted".to_string(),
                                })
                                .await;
                            continue;
                        }
                        ProtocolTestMode::ReplaceLoginFirst { contents }
                        | ProtocolTestMode::ReplaceLoginThenHoldClose { contents, .. }
                            if ordinal == 0 && turn_num == 1 =>
                        {
                            replace_login(&spec, contents).await;
                        }
                        ProtocolTestMode::ReplaceLoginThenWait { contents }
                            if ordinal == 0 && turn_num == 1 =>
                        {
                            replace_login(&spec, contents).await;
                            // best-effort: notify receiver if test session is still open.
                            let _ = events_tx
                                .send(SessionEvent::Voice {
                                    delta: "waiting for interrupt\n".to_string(),
                                })
                                .await;
                            until(&interrupted, &interrupt_notify).await;
                            // best-effort: notify receiver if test session is still open.
                            let _ = events_tx
                                .send(SessionEvent::TurnEnded {
                                    turn_id: turn.id.clone(),
                                    stop_reason: StopReason::Interrupted,
                                    usage: None,
                                    response_text: "interrupted".to_string(),
                                })
                                .await;
                            continue;
                        }
                        ProtocolTestMode::AskQuestions if ordinal == 0 && turn_num == 1 => {
                            // best-effort: notify receiver if test session is still open.
                            let _ = events_tx
                                .send(SessionEvent::Voice {
                                    delta: "asking clarifying questions\n".to_string(),
                                })
                                .await;
                            ask_the_person(&spec, &events_tx).await;
                            // best-effort: notify receiver if test session is still open.
                            let _ = events_tx
                                .send(SessionEvent::TurnEnded {
                                    turn_id: turn.id,
                                    stop_reason: StopReason::EndTurn,
                                    usage: None,
                                    response_text: "waiting for answers".to_string(),
                                })
                                .await;
                            continue;
                        }
                        _ => {}
                    }

                    // best-effort: notify receiver if test session is still open.
                    let _ = events_tx
                        .send(SessionEvent::Voice {
                            delta: format!("executing turn {}\n", turn.id),
                        })
                        .await;
                    if let ProtocolTestMode::WaitThenTalk { read } = &mode {
                        read.notified().await;
                    }

                    let contract_prompt = if turn.prompt.contains("### Declared Outputs")
                        || turn.prompt.contains("### Carried Person Notes")
                    {
                        &turn.prompt
                    } else {
                        &initial_prompt
                    };
                    let fulfilled = fulfill_via_socket(&spec, contract_prompt, &mode, &trace);
                    if let Err(err) = fulfilled.await {
                        // best-effort: notify receiver if test session is still open.
                        let _ = events_tx
                            .send(SessionEvent::Notice {
                                severity: "warn".to_string(),
                                message: err,
                            })
                            .await;
                    }

                    let used = tokens(
                        TEST_UNCACHED_INPUT_TOKENS,
                        TEST_CACHE_READ_TOKENS,
                        TEST_OUTPUT_TOKENS,
                    );
                    if !matches!(mode, ProtocolTestMode::CountsFirst { .. }) {
                        let request = one_request(runs.clone(), used);
                        // best-effort: notify receiver if test session is still open.
                        let _ = events_tx.send(SessionEvent::Usage(request)).await;
                    }
                    let heard = heard_by_the_driver(&spec, said.between_turns);
                    // best-effort: notify receiver if test session is still open.
                    let _ = events_tx
                        .send(SessionEvent::TurnEnded {
                            turn_id: turn.id,
                            stop_reason: StopReason::EndTurn,
                            usage: None,
                            response_text: words + "completed",
                        })
                        .await;
                    for event in said.after_its_end {
                        goes_on_with(&mut runs, &event);
                        // best-effort: notify receiver if test session is still open.
                        let _ = events_tx.send(as_a_driver(&spec, event)).await;
                    }
                    for event in &heard {
                        goes_on_with(&mut runs, event);
                    }
                    say_once_read(heard, &events_tx).await;
                }
                // best-effort: notify receiver if test session is still open.
                let _ = events_tx.send(SessionEvent::Ended(SessionEnd::Clean)).await;
            });

            Ok(Session {
                control: ctrl,
                events: events_rx,
                backend: SandboxBackend::External,
                capabilities: CapabilitySet::default(),
            })
        })
    }
}

fn tokens(uncached_input: u64, cache_read: u64, output: u64) -> TokenTotals {
    TokenTotals {
        uncached_input,
        cache_read,
        output,
        ..TokenTotals::default()
    }
}

fn one_request(model: Option<String>, tokens: TokenTotals) -> RequestUsage {
    RequestUsage {
        model,
        tokens,
        context: tokens.input(),
        speed: Speed::Standard,
    }
}

/// Takes the model `event` names, when it names one, as the one that answers from there on.
fn goes_on_with(runs: &mut Option<String>, event: &SessionEvent) {
    if let SessionEvent::Model { report, .. } = event {
        *runs = Some(report.model.clone());
    }
}

/// What a turn used, all of it by the model that answers.
fn used_by(model: Option<String>, tokens: TokenTotals) -> TurnUsage {
    TurnUsage {
        models: vec![ModelUsage {
            model,
            tokens,
            reported: None,
        }],
        reasoning: None,
        uncertain: false,
    }
}

/// `event` of the session of `spec`, as a driver sends it: the policy hears of a model first.
fn as_a_driver(spec: &SessionSpec, event: SessionEvent) -> SessionEvent {
    match event {
        SessionEvent::Model { report, .. } => SessionEvent::model(spec.policy.as_ref(), report),
        other => other,
    }
}

fn heard_by_the_driver(spec: &SessionSpec, events: Vec<SessionEvent>) -> Vec<SessionEvent> {
    let events = events.into_iter();
    events.map(|event| as_a_driver(spec, event)).collect()
}

/// Waits until the engine has read everything said so far.
async fn once_read(says: &mpsc::Sender<SessionEvent>) {
    while says.capacity() < says.max_capacity() && !says.is_closed() {
        tokio::task::yield_now().await;
    }
}

/// Says each of `events` once the engine has read everything before it.
async fn say_once_read(events: Vec<SessionEvent>, says: &mpsc::Sender<SessionEvent>) {
    for event in events {
        once_read(says).await;
        // best-effort: notify receiver if test session is still open.
        let _ = says.send(event).await;
    }
}

/// What the CLI of the session of `spec` says in its turn number `turn` in `mode`.
fn said_in(mode: &ProtocolTestMode, turn: usize, spec: &SessionSpec) -> SaidInTurn {
    let runs = &spec.provider.declaration.id;
    match mode {
        ProtocolTestMode::Saying { provider, turns } if provider == runs => {
            turns.get(turn - 1).cloned().unwrap_or_default()
        }
        ProtocolTestMode::Flagged { provider, to } if provider == runs => {
            let goes_on = spec.when_flagged == WhenFlagged::CliChooses;
            match to.as_ref().filter(|_| goes_on) {
                Some(to) => SaidInTurn {
                    before_its_work: vec![says_model(ModelReport {
                        instead_of: spec.model.clone(),
                        because: Some(RelayCause::Flagged),
                        ..ModelReport::of(to)
                    })],
                    ..SaidInTurn::default()
                },
                None => SaidInTurn {
                    work: TurnWork::Refused,
                    ..SaidInTurn::default()
                },
            }
        }
        _ => SaidInTurn::default(),
    }
}

/// The cause every turn of the session number `ordinal`, the one of `spec`, fails for in `mode`.
fn refused_in(
    mode: &ProtocolTestMode,
    ordinal: usize,
    spec: &SessionSpec,
) -> Option<SessionFailureCause> {
    let spent = |message: String| Some(SessionFailureCause::QuotaExhausted { message });
    match mode {
        ProtocolTestMode::RefusedBy { provider, cause } => {
            (*provider == spec.provider.declaration.id).then(|| cause.clone())
        }
        ProtocolTestMode::AlwaysQuotaExhausted => spent("account quota exhausted".to_owned()),
        ProtocolTestMode::QuotaExhaustedFirst { fail_count } if ordinal < *fail_count => {
            spent(format!("quota exhausted on attempt {}", ordinal + 1))
        }
        ProtocolTestMode::FailsFirst {
            message,
            fail_count,
        } if ordinal < *fail_count => Some(classify_provider_error(message)),
        _ => None,
    }
}

/// Waits until an interrupt raises `interrupted`, and takes it.
async fn until(interrupted: &AtomicBool, interrupts: &Notify) {
    loop {
        // Registered before the flag is read, so an interrupt between the two still wakes this
        // wait.
        let notified = interrupts.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if interrupted.swap(false, Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

/// Writes `contents` over the login file the session's built home links, as a CLI does when it
/// logs in as another account or rewrites its tokens.
async fn replace_login(spec: &SessionSpec, contents: &str) {
    if let Some(login) = spec
        .provider
        .built_home
        .as_ref()
        .and_then(|home| home.login.as_ref())
    {
        // best-effort: a test asserting the replacement sees it fail.
        let _ = tokio::fs::write(&login.file.target, contents).await;
    }
}

/// Asks the questions of [`ProtocolTestMode::AskQuestions`] in the session of `spec`.
async fn ask_the_person(spec: &SessionSpec, says: &mpsc::Sender<SessionEvent>) {
    if let Err(message) = ask_questions_via_socket(spec).await {
        let severity = "warn".to_owned();
        // best-effort: notify receiver if test session is still open.
        let _ = (says.send(SessionEvent::Notice { severity, message })).await;
    }
}

#[cfg(unix)]
async fn ask_questions_via_socket(spec: &SessionSpec) -> Result<(), String> {
    let Some(sock) = &spec.mcp_socket else {
        return Ok(());
    };
    let stream = tokio::net::UnixStream::connect(sock)
        .await
        .map_err(|e| format!("connect tool socket: {e}"))?;
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let _init = rpc_roundtrip(
        &mut reader,
        &mut wr,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "yunta-agent-double", "version": "0.1.0" }
        }),
    )
    .await?;
    wr.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .map_err(|e| format!("write initialized notification: {e}"))?;
    wr.flush()
        .await
        .map_err(|e| format!("flush initialized notification: {e}"))?;

    let payload = build_output_value(
        "questions",
        &spec.tree,
        &BTreeMap::new(),
        &ProtocolTestMode::AutoFulfill,
    );
    let _resp = rpc_roundtrip(
        &mut reader,
        &mut wr,
        2,
        "tools/call",
        json!({
            "name": "ask",
            "arguments": payload
        }),
    )
    .await?;
    Ok(())
}

#[cfg(not(unix))]
async fn ask_questions_via_socket(_spec: &SessionSpec) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
async fn fulfill_via_socket(
    spec: &SessionSpec,
    prompt: &str,
    mode: &ProtocolTestMode,
    trace: &TestProviderTrace,
) -> Result<(), String> {
    let Some(sock) = &spec.mcp_socket else {
        return Ok(());
    };
    let keep = |answer: Value| {
        if let Ok(mut answers) = trace.tool_answers.lock() {
            answers.push(answer);
        }
    };
    let stream = tokio::net::UnixStream::connect(sock)
        .await
        .map_err(|e| format!("connect tool socket: {e}"))?;
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let mut rpc_id = 1u64;

    let _init = rpc_roundtrip(
        &mut reader,
        &mut wr,
        rpc_id,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "yunta-agent-double", "version": "0.1.0" }
        }),
    )
    .await?;
    rpc_id += 1;
    wr.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .map_err(|e| format!("write initialized notification: {e}"))?;
    wr.flush()
        .await
        .map_err(|e| format!("flush initialized notification: {e}"))?;

    let list_resp = rpc_roundtrip(&mut reader, &mut wr, rpc_id, "tools/list", json!({})).await?;
    rpc_id += 1;
    let offered: BTreeSet<String> = list_resp
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
                .collect()
        })
        .unwrap_or_default();

    // 1. Answer any carried notes listed in the visit prompt.
    if offered.contains("answer_note") {
        for idx in parse_carried_note_indices(prompt) {
            let answer = rpc_roundtrip(
                &mut reader,
                &mut wr,
                rpc_id,
                "tools/call",
                json!({
                    "name": "answer_note",
                    "arguments": {
                        "note": idx,
                        "followed": true,
                        "answer": "Addressed reviewer note in updated output."
                    }
                }),
            )
            .await?;
            keep(answer);
            rpc_id += 1;
        }
    }

    // Agree with every change to a test from before the run.
    if offered.contains("answer_test") {
        for path in parse_owed_tests(prompt) {
            let answer = rpc_roundtrip(
                &mut reader,
                &mut wr,
                rpc_id,
                "tools/call",
                json!({
                    "name": "answer_test",
                    "arguments": {
                        "path": path,
                        "agrees": true,
                        "says": "The plan asks for it."
                    }
                }),
            )
            .await?;
            keep(answer);
            rpc_id += 1;
        }
    }

    // 2. Submit every declared output requested by the visit contract.
    if offered.contains("submit") {
        let outputs = parse_declared_outputs(prompt);
        let gate_menus = parse_gate_menus(prompt);
        for (name, ty) in outputs {
            let mut value = build_output_value(&ty, &spec.tree, &gate_menus, mode);
            let revision =
                matches!(mode, ProtocolTestMode::RevisePlan) && ty == "tasks" && name != "tasks";
            let digest = prompt
                .lines()
                .find_map(|line| line.strip_prefix("Draft base digest: "));
            let request = if let (true, Some(digest)) = (revision, digest) {
                json!({"name": "patch_submission", "arguments": {
                    "output": name, "base_digest": digest, "path": "/how/text", "value": "Feedback addressed"
                }})
            } else {
                if revision {
                    let summary = value.get_mut("claim").ok_or("Missing plan claim")?;
                    *summary = json!("Independent revision");
                }
                json!({"name": "submit", "arguments": {"output": name, "value": value}})
            };
            keep(rpc_roundtrip(&mut reader, &mut wr, rpc_id, "tools/call", request).await?);
            rpc_id += 1;
        }
    }

    Ok(())
}

#[cfg(not(unix))]
async fn fulfill_via_socket(
    _spec: &SessionSpec,
    _prompt: &str,
    _mode: &ProtocolTestMode,
    _trace: &TestProviderTrace,
) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
async fn rpc_roundtrip(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    wr: &mut tokio::net::unix::OwnedWriteHalf,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    });
    let line = format!("{req}\n");
    wr.write_all(line.as_bytes())
        .await
        .map_err(|e| format!("write tool rpc: {e}"))?;
    wr.flush()
        .await
        .map_err(|e| format!("flush tool rpc: {e}"))?;
    let mut resp_line = String::new();
    let n = reader
        .read_line(&mut resp_line)
        .await
        .map_err(|e| format!("read tool rpc: {e}"))?;
    if n == 0 {
        return Err("EOF from tool server".to_string());
    }
    serde_json::from_str(&resp_line).map_err(|e| format!("parse tool rpc response: {e}"))
}

fn parse_carried_note_indices(prompt: &str) -> Vec<usize> {
    let mut indices = Vec::new();
    for line in prompt.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("- Note #") {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<usize>() {
                if n > 0 && !indices.contains(&n) {
                    indices.push(n);
                }
            }
        }
    }
    indices
}

/// The paths a review is asked about, each at the start of its line: `` - `tests/a.rs`: ``.
fn parse_owed_tests(prompt: &str) -> Vec<String> {
    let lines = prompt.lines();
    let lines = lines.skip_while(|line| !line.starts_with("### Tests from before the run"));
    let lines = lines.skip(1).take_while(|line| !line.starts_with('#'));
    let tests = lines.filter_map(|line| line.strip_prefix("- `")?.split('`').next());
    tests.map(str::to_owned).collect()
}

fn parse_declared_outputs(prompt: &str) -> Vec<(String, String)> {
    let mut in_section = false;
    let mut out = Vec::new();
    for line in prompt.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("### Declared Outputs") {
            in_section = true;
            continue;
        }
        if in_section && trimmed.starts_with('#') {
            break;
        }
        if in_section {
            if let Some(rest) = trimmed.strip_prefix("- `") {
                if let Some((name, ty_raw)) = rest.split_once("`: ") {
                    out.push((name.trim().to_string(), ty_raw.trim().to_string()));
                }
            }
        }
    }
    out
}

fn parse_gate_menus(prompt: &str) -> BTreeMap<String, Vec<String>> {
    let mut in_section = false;
    let mut menus = BTreeMap::new();
    for line in prompt.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("### Gate Menus for Recommendation") {
            in_section = true;
            continue;
        }
        if in_section && trimmed.starts_with('#') {
            break;
        }
        if in_section {
            if let Some(rest) = trimmed.strip_prefix("- `") {
                if let Some((gate, opts_raw)) = rest.split_once("`: [") {
                    let inner = opts_raw.trim_end_matches(']');
                    let opts: Vec<String> = inner
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    menus.insert(gate.trim().to_string(), opts);
                }
            }
        }
    }
    menus
}

fn build_output_value(
    ty: &str,
    tree: &Path,
    gate_menus: &BTreeMap<String, Vec<String>>,
    mode: &ProtocolTestMode,
) -> Value {
    match ty {
        "tasks" => {
            let guard = match mode {
                ProtocolTestMode::AutoFulfillWithPlan { plan } => return json!(plan),
                ProtocolTestMode::AutoFulfillWithPlanGuard { command } => command.as_str(),
                _ => "true",
            };
            let doc = PlanDocument {
                how: Some(How {
                    text: Some("Keep edits minimal and verify all guards.".to_string()),
                    ..Default::default()
                }),
                risks: vec![plans::risk("Verify edge cases cleanly.")],
                limits: plans::leaving_out(&["Unrelated refactors."]),
                ..plans::plan(
                    "Implement requested change cleanly.",
                    vec![PlanStep {
                        scope: vec!["**".to_string()],
                        criteria: vec![TaskCriterion::Cmd {
                            cmd: guard.to_string(),
                            proves: "Baseline guard remains green".to_string(),
                            proof: Vec::new(),
                            guard: true,
                            environment: None,
                        }],
                        changes: vec![PlannedChange {
                            at: first_file_to_change(tree)
                                .unwrap_or_else(|| "README.md".to_string()),
                            what: "Update target file".to_string(),
                            code: Some("// updated".to_string()),
                        }],
                        unproven: Some("verified by protocol integration double".to_string()),
                        ..plans::step("implement-change", "Apply requested change")
                    }],
                )
            };
            serde_json::to_value(doc).unwrap_or_else(|_| json!({}))
        }
        "spec" => {
            let task = TaskId::parse("implement-change").unwrap_or_else(|_| TaskId::example());
            let doc = SpecDocument {
                tasks: BTreeMap::from([(
                    task,
                    yunta_domain::document::TaskSpec {
                        files: vec![yunta_domain::document::SpecFile {
                            path: "tests/check-feature.sh".into(),
                            content: "test -f feature.txt\n".into(),
                        }],
                        tests: vec![yunta_domain::document::SpecTest {
                            cmd: "sh tests/check-feature.sh".into(),
                            proves: "The feature file exists".into(),
                        }],
                    },
                )]),
            };
            serde_json::to_value(doc).unwrap_or_else(|_| json!({}))
        }
        "recommendation" => {
            let evidence = first_existing_file(tree);
            let mut gates = BTreeMap::new();
            for (gate_s, opts) in gate_menus {
                if let (Ok(gid), Some(opt_s)) = (GateId::parse(gate_s), opts.first()) {
                    if let Ok(oid) = OptionId::parse(opt_s) {
                        gates.insert(
                            gid,
                            GateRecommendation {
                                option: oid,
                                why: "Recommended by repository inspection.".to_string(),
                                evidence: vec![evidence.clone()],
                            },
                        );
                    }
                }
            }
            let doc = RecommendationDocument { gates };
            serde_json::to_value(doc).unwrap_or_else(|_| json!({}))
        }
        "questions" => {
            let doc = QuestionsDocument {
                questions: vec![
                    QuestionItem {
                        id: TaskId::parse("q-bool").unwrap_or_else(|_| TaskId::example()),
                        text: "Should empty input return an error?".to_string(),
                        kind: QuestionType::Bool,
                        values: Vec::new(),
                        required: true,
                        assumes: Some("true".to_string()),
                    },
                    QuestionItem {
                        id: TaskId::parse("q-choice").unwrap_or_else(|_| TaskId::example()),
                        text: "Select validation strictness".to_string(),
                        kind: QuestionType::Choice,
                        values: vec!["strict".to_string(), "lenient".to_string()],
                        required: true,
                        assumes: Some("strict".to_string()),
                    },
                    QuestionItem {
                        id: TaskId::parse("q-text").unwrap_or_else(|_| TaskId::example()),
                        text: "Target release note".to_string(),
                        kind: QuestionType::Text,
                        values: Vec::new(),
                        required: true,
                        assumes: None,
                    },
                ],
            };
            serde_json::to_value(doc).unwrap_or_else(|_| json!({}))
        }
        "int" => json!(1),
        "bool" => json!(true),
        "paths" => json!([first_existing_file(tree)]),
        "text" => match mode {
            ProtocolTestMode::AutoFulfillWithText { value } => json!(value),
            _ => json!("Completed workflow step."),
        },
        _ => json!("Completed workflow step."),
    }
}

/// The first file at the root of `tree` that a plan may change, in the order of their names.
fn first_file_to_change(tree: &Path) -> Option<String> {
    let entries = std::fs::read_dir(tree).ok()?.flatten();
    let files = entries.filter(|entry| entry.path().is_file());
    let names = files.filter_map(|entry| entry.file_name().into_string().ok());
    names
        .filter(|name| !name.starts_with('.') && !is_closed_to_all(name))
        .min()
}

fn first_existing_file(tree: &Path) -> String {
    if let Some(file) = first_file_to_change(tree) {
        return file;
    }
    if tree.join(".yunta/config.yaml").is_file() {
        return ".yunta/config.yaml".to_string();
    }
    "README.md".to_string()
}
