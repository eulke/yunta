//! In-process scripted `ProviderRuntime`, `AgentSession`, `Turn`, and
//! `SessionObserver` helpers for `multi_turn_session` tests.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use tokio::sync::Notify;
use yunta_core::port::{
    AgentEvent, AgentSession, PolicyBroker, ProbeReport, ProviderRuntime, SessionOpenRequest, Turn,
    TurnRequest,
};
use yunta_core::process::SearchPath;
use yunta_core::protected::Protected;
use yunta_core::{
    AdapterError, Capabilities, FenceLevel, ModelName, ProviderId, Result, RunId,
    ScopeExpansionMode, SessionId, Task, TieredCapabilities,
};
use yunta_engine::scope_expansion::GrantWindow;
use yunta_engine::{run_task, AttemptEnv, Memo, TaskCycleError, TaskCycleReport};
use yunta_testkit::Owner;

use super::tools::{
    init_test_dirs, make_unit, scope_expansion, task_governance, task_setup, ObserverLog,
};

pub(super) type TurnFuture = Pin<Box<dyn Future<Output = Vec<AgentEvent>> + Send>>;
pub(super) type TurnAction =
    Box<dyn FnOnce(SessionOpenRequest, TurnRequest, Arc<dyn PolicyBroker>) -> TurnFuture + Send>;

pub(super) struct TurnStep {
    pub(super) hang_until_cancel: bool,
    pub(super) on_stream_start: Option<Arc<Notify>>,
    pub(super) action: TurnAction,
}

impl TurnStep {
    pub(super) fn of(
        f: impl FnOnce(SessionOpenRequest, TurnRequest) -> TurnFuture + Send + 'static,
    ) -> Self {
        Self {
            hang_until_cancel: false,
            on_stream_start: None,
            action: Box::new(move |req, turn, _| f(req, turn)),
        }
    }

    pub(super) fn with_broker(
        f: impl FnOnce(SessionOpenRequest, TurnRequest, Arc<dyn PolicyBroker>) -> TurnFuture
            + Send
            + 'static,
    ) -> Self {
        Self {
            hang_until_cancel: false,
            on_stream_start: None,
            action: Box::new(f),
        }
    }
}

pub(super) struct SessionPlan {
    pub(super) turns: Mutex<VecDeque<TurnStep>>,
    pub(super) fail_first_send_turn: bool,
    pub(super) fail_second_send_turn: bool,
    pub(super) ignore_interrupt: bool,
    pub(super) fail_kill_not_closed: bool,
    pub(super) fail_release: bool,
}

impl SessionPlan {
    pub(super) fn from_turns(turns: Vec<TurnStep>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            fail_first_send_turn: false,
            fail_second_send_turn: false,
            ignore_interrupt: false,
            fail_kill_not_closed: false,
            fail_release: false,
        }
    }
}

#[derive(Default)]
pub(super) struct ScriptedCounters {
    pub(super) opens: AtomicUsize,
    pub(super) resumes: AtomicUsize,
    pub(super) turns_sent: AtomicUsize,
    pub(super) turn_cancels: AtomicUsize,
    pub(super) interrupts: AtomicUsize,
    pub(super) allow_exits: AtomicUsize,
    pub(super) kills: AtomicUsize,
    pub(super) exits: AtomicUsize,
    pub(super) releases: AtomicUsize,
    pub(super) prompts_seen: Mutex<Vec<String>>,
    pub(super) call_order: Mutex<Vec<&'static str>>,
}

pub(super) struct ScriptedRuntime {
    id: ProviderId,
    caps: Capabilities,
    negotiated_caps: Option<Capabilities>,
    plans: Mutex<VecDeque<SessionPlan>>,
    pub(super) counters: Arc<ScriptedCounters>,
    next_session: AtomicUsize,
}

impl ScriptedRuntime {
    pub(super) fn new(plans: Vec<SessionPlan>) -> Arc<Self> {
        Arc::new(Self {
            id: ProviderId::from_static("mock"),
            caps: Capabilities {
                run_tools: true,
                resume_session: true,
                fence: FenceLevel::ToolCalls,
                ..Capabilities::default()
            },
            negotiated_caps: None,
            plans: Mutex::new(plans.into()),
            counters: Arc::new(ScriptedCounters::default()),
            next_session: AtomicUsize::new(1),
        })
    }

    pub(super) fn with_tiered(
        plans: Vec<SessionPlan>,
        minimum: Capabilities,
        negotiated: Option<Capabilities>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id: ProviderId::from_static("mock"),
            caps: minimum,
            negotiated_caps: negotiated,
            plans: Mutex::new(plans.into()),
            counters: Arc::new(ScriptedCounters::default()),
            next_session: AtomicUsize::new(1),
        })
    }
}

#[async_trait]
impl ProviderRuntime for ScriptedRuntime {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn capabilities(&self) -> Capabilities {
        self.caps
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        TieredCapabilities {
            minimum: self.caps,
            negotiated: self.negotiated_caps,
        }
    }

    async fn probe(&self, _search_path: &SearchPath) -> Result<ProbeReport> {
        Ok(ProbeReport::Healthy {
            version: Some("scripted-1".to_string()),
        })
    }

    async fn reachable(
        &self,
        _req: &SessionOpenRequest,
        _shell: &std::collections::BTreeMap<String, String>,
    ) -> Option<bool> {
        Some(true)
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.counters.opens.fetch_add(1, Ordering::SeqCst);
        let idx = self.next_session.fetch_add(1, Ordering::SeqCst);
        let plan = self
            .plans
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted runtime ran out of session plans");
        Ok(Box::new(ScriptedSession {
            session_id: SessionId::from(format!("scripted-session-{idx}").as_str()),
            req,
            broker,
            negotiated_caps: self.negotiated_caps,
            plan,
            counters: Arc::clone(&self.counters),
            opened_emitted: false,
            turns_started: 0,
            interrupt_notify: Arc::new(Notify::new()),
            kill_notify: Arc::new(Notify::new()),
        }))
    }

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.counters.resumes.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("resume");
        let plan = self
            .plans
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted runtime ran out of session plans on resume");
        Ok(Box::new(ScriptedSession {
            session_id: session.clone(),
            req,
            broker,
            negotiated_caps: self.negotiated_caps,
            plan,
            counters: Arc::clone(&self.counters),
            opened_emitted: false,
            turns_started: 0,
            interrupt_notify: Arc::new(Notify::new()),
            kill_notify: Arc::new(Notify::new()),
        }))
    }
}

struct ScriptedSession {
    session_id: SessionId,
    req: SessionOpenRequest,
    broker: Arc<dyn PolicyBroker>,
    negotiated_caps: Option<Capabilities>,
    plan: SessionPlan,
    counters: Arc<ScriptedCounters>,
    opened_emitted: bool,
    turns_started: usize,
    interrupt_notify: Arc<Notify>,
    kill_notify: Arc<Notify>,
}

#[async_trait]
impl AgentSession for ScriptedSession {
    fn session_id(&self) -> Option<&SessionId> {
        Some(&self.session_id)
    }

    fn capabilities(&self) -> Option<Capabilities> {
        self.negotiated_caps
    }

    async fn send_turn(&mut self, turn: TurnRequest) -> Result<Box<dyn Turn>> {
        self.turns_started += 1;
        if (self.plan.fail_first_send_turn && self.turns_started == 1)
            || (self.plan.fail_second_send_turn && self.turns_started == 2)
        {
            return Err(AdapterError::Adapter {
                adapter: ProviderId::from_static("mock"),
                message: "simulated dead session on send_turn".to_string(),
            });
        }
        self.counters.turns_sent.fetch_add(1, Ordering::SeqCst);
        self.counters
            .prompts_seen
            .lock()
            .unwrap()
            .push(turn.prompt.clone());
        let step = self
            .plan
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted session ran out of turns");
        let emit_open = !self.opened_emitted;
        self.opened_emitted = true;
        Ok(Box::new(ScriptedTurn {
            emit_open,
            session_id: self.session_id.clone(),
            req: self.req.clone(),
            broker: Arc::clone(&self.broker),
            turn_req: Some(turn),
            action: Some(step.action),
            hang_until_cancel: step.hang_until_cancel,
            on_stream_start: step.on_stream_start,
            cancel_notify: Arc::new(Notify::new()),
            kill_notify: Arc::clone(&self.kill_notify),
            counters: Arc::clone(&self.counters),
        }))
    }

    async fn interrupt(&mut self) -> Result<()> {
        self.counters.interrupts.fetch_add(1, Ordering::SeqCst);
        if !self.plan.ignore_interrupt {
            self.interrupt_notify.notify_waiters();
        }
        Ok(())
    }

    async fn allow_exit(&mut self, _grace: Duration) {
        self.counters.allow_exits.fetch_add(1, Ordering::SeqCst);
    }

    async fn kill(&mut self) -> Result<()> {
        self.counters.kills.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("kill");
        self.kill_notify.notify_waiters();
        if self.plan.fail_kill_not_closed {
            return Err(AdapterError::NotClosed {
                adapter: ProviderId::from_static("mock"),
                groups: Vec::new(),
                detail: "simulated unclosed process".to_string(),
            });
        }
        Ok(())
    }

    async fn exit(&mut self) -> Result<Option<yunta_core::events::SessionExit>> {
        self.counters.exits.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("exit");
        Ok(None)
    }

    async fn release(&mut self) -> Result<()> {
        self.counters.releases.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("release");
        if self.plan.fail_release {
            return Err(AdapterError::Adapter {
                adapter: ProviderId::from_static("mock"),
                message: "simulated release failure".to_string(),
            });
        }
        Ok(())
    }
}

struct ScriptedTurn {
    emit_open: bool,
    session_id: SessionId,
    req: SessionOpenRequest,
    broker: Arc<dyn PolicyBroker>,
    turn_req: Option<TurnRequest>,
    action: Option<TurnAction>,
    hang_until_cancel: bool,
    on_stream_start: Option<Arc<Notify>>,
    cancel_notify: Arc<Notify>,
    kill_notify: Arc<Notify>,
    counters: Arc<ScriptedCounters>,
}

#[async_trait]
impl Turn for ScriptedTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        let emit_open = self.emit_open;
        self.emit_open = false;
        let session_id = self.session_id.clone();
        let req = self.req.clone();
        let broker = Arc::clone(&self.broker);
        let turn_req = self.turn_req.take();
        let action = self.action.take();
        let hang = self.hang_until_cancel;
        let on_start = self.on_stream_start.take();
        let cancel_notify = Arc::clone(&self.cancel_notify);
        let kill_notify = Arc::clone(&self.kill_notify);

        let open_events = if emit_open {
            vec![AgentEvent::SessionOpened {
                session_id,
                model: Some(ModelName::from_static("mock-model")),
                fence: None,
            }]
        } else {
            Vec::new()
        };
        let action_stream = stream::once(async move {
            if let Some(notify) = on_start {
                notify.notify_one();
            }
            if hang {
                tokio::select! {
                    _ = cancel_notify.notified() => {}
                    _ = kill_notify.notified() => {}
                }
                return stream::iter(Vec::new());
            }
            let mut events = Vec::new();
            if let (Some(turn_req), Some(action)) = (turn_req, action) {
                events.extend(action(req, turn_req, broker).await);
            }
            stream::iter(events)
        })
        .flatten();
        Box::pin(stream::iter(open_events).chain(action_stream))
    }

    async fn cancel(&mut self) -> Result<()> {
        self.counters.turn_cancels.fetch_add(1, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
        Ok(())
    }
}

pub(super) async fn drive_task(
    task: &Task,
    runtime: &dyn ProviderRuntime,
    scope_mode: ScopeExpansionMode,
    with_run_tools: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> (TaskCycleReport, Vec<yunta_core::events::StoredEvent>) {
    let (result, events) =
        drive_task_result(task, runtime, scope_mode, with_run_tools, cancel).await;
    (result.unwrap(), events)
}

pub(super) async fn drive_task_result(
    task: &Task,
    runtime: &dyn ProviderRuntime,
    scope_mode: ScopeExpansionMode,
    with_run_tools: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> (
    std::result::Result<TaskCycleReport, TaskCycleError>,
    Vec<yunta_core::events::StoredEvent>,
) {
    drive_with(task, runtime, scope_mode, with_run_tools, &[], cancel).await
}

pub(super) async fn drive_with(
    task: &Task,
    runtime: &dyn ProviderRuntime,
    scope_mode: ScopeExpansionMode,
    with_run_tools: bool,
    skills: &[std::path::PathBuf],
    cancel: &tokio_util::sync::CancellationToken,
) -> (
    std::result::Result<TaskCycleReport, TaskCycleError>,
    Vec<yunta_core::events::StoredEvent>,
) {
    let (owner, root) = (Owner::new(), tempfile::tempdir().unwrap());
    let run_id = RunId::from("run-mt-1");
    let (worktree, run_dir, storage) = init_test_dirs(root.path(), &run_id);
    let unit = make_unit(&owner, &run_id, &task.id, &worktree).await;
    let mut setup = task_setup(
        root.path(),
        &worktree,
        &run_dir,
        &run_id,
        &storage,
        with_run_tools,
    );
    setup.skills = skills.to_vec();
    let node: yunta_core::Node =
        yunta_core::yaml::parse("{ id: work, kind: bash, run: \"true\" }").unwrap();
    let (memo, ledger, grants) = (
        Memo::new(yunta_core::sha256_hex(b"mt")),
        yunta_core::events::TaskLedger::default(),
        GrantWindow::seeded(0),
    );
    let observer = ObserverLog::new(&storage, run_id.clone());
    let env = AttemptEnv {
        node: &node,
        adapter: runtime,
        unit: &unit,
        budget: yunta_core::port::Budget::default(),
        memo: &memo,
        history: &ledger,
        supervision: owner.supervision(),
        carry: None,
        resume: None,
    };
    let expansion = scope_expansion(scope_mode);
    let gov = task_governance(Some(&expansion), &grants, Arc::new(Protected::default()));
    let result = run_task(
        task,
        "Work on task.",
        env,
        gov,
        Some((&observer, &node.id)),
        cancel,
        &setup,
    )
    .await;
    (result, storage.events_for_run(&run_id).unwrap())
}
