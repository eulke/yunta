//! In-process scripted `ProviderRuntime`, `AgentSession`, `Turn`, and
//! `SessionObserver` helpers for `multi_turn_session` tests.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use tokio::sync::Notify;
use yunta_core::port::{
    AgentEvent, AgentSession, ProbeReport, ProviderRuntime, SessionOpenRequest, Turn, TurnRequest,
};
use yunta_core::process::SearchPath;
use yunta_core::protected::Protected;
use yunta_core::{
    AdapterError, AdapterId, Capabilities, FenceLevel, ModelName, Result, RunId,
    ScopeExpansionMode, SessionId, Task,
};
use yunta_engine::scope_expansion::GrantWindow;
use yunta_engine::{run_task, AttemptEnv, Memo, TaskCycleError, TaskCycleReport};
use yunta_testkit::Owner;

use super::tools::{
    init_test_dirs, make_unit, scope_expansion, task_governance, task_setup, ObserverLog,
};

pub(super) type TurnFuture = Pin<Box<dyn Future<Output = Vec<AgentEvent>> + Send>>;

pub(super) struct TurnStep {
    pub(super) hang_until_cancel: bool,
    pub(super) ignore_rpc_cancel: bool,
    pub(super) emit_cancelled_end_on_rpc_cancel: bool,
    pub(super) on_stream_start: Option<Arc<Notify>>,
    pub(super) action: Box<dyn FnOnce(SessionOpenRequest, TurnRequest) -> TurnFuture + Send>,
}

impl TurnStep {
    pub(super) fn of(
        f: impl FnOnce(SessionOpenRequest, TurnRequest) -> TurnFuture + Send + 'static,
    ) -> Self {
        Self {
            hang_until_cancel: false,
            ignore_rpc_cancel: false,
            emit_cancelled_end_on_rpc_cancel: false,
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
    id: &'static AdapterId,
    caps: Capabilities,
    plans: Mutex<VecDeque<SessionPlan>>,
    pub(super) counters: Arc<ScriptedCounters>,
    next_session: AtomicUsize,
}

impl ScriptedRuntime {
    pub(super) fn new(plans: Vec<SessionPlan>) -> Arc<Self> {
        static ID: AdapterId = AdapterId::from_static("mock");
        Arc::new(Self {
            id: &ID,
            caps: Capabilities {
                run_tools: true,
                resume_session: true,
                fence: FenceLevel::ToolCalls,
                ..Capabilities::default()
            },
            plans: Mutex::new(plans.into()),
            counters: Arc::new(ScriptedCounters::default()),
            next_session: AtomicUsize::new(1),
        })
    }
}

#[async_trait]
impl ProviderRuntime for ScriptedRuntime {
    fn id(&self) -> &'static AdapterId {
        self.id
    }

    fn capabilities(&self) -> Capabilities {
        self.caps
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

    async fn open_session(&self, req: SessionOpenRequest) -> Result<Box<dyn AgentSession>> {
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

    async fn send_turn(&mut self, turn: TurnRequest) -> Result<Box<dyn Turn>> {
        self.turns_started += 1;
        if (self.plan.fail_first_send_turn && self.turns_started == 1)
            || (self.plan.fail_second_send_turn && self.turns_started == 2)
        {
            return Err(AdapterError::Adapter {
                adapter: AdapterId::from_static("mock"),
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
            turn_req: Some(turn),
            action: Some(step.action),
            hang_until_cancel: step.hang_until_cancel,
            ignore_rpc_cancel: step.ignore_rpc_cancel,
            emit_cancelled_end_on_rpc_cancel: step.emit_cancelled_end_on_rpc_cancel,
            on_stream_start: step.on_stream_start,
            rpc_cancelled: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
            kill_notify: Arc::clone(&self.kill_notify),
            counters: Arc::clone(&self.counters),
        }))
    }

    async fn interrupt(&mut self) -> Result<()> {
        self.counters.interrupts.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("interrupt");
        if !self.plan.ignore_interrupt {
            self.interrupt_notify.notify_waiters();
        }
        Ok(())
    }

    async fn allow_exit(&mut self, _grace: Duration) {
        self.counters.allow_exits.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("allow_exit");
    }

    async fn kill(&mut self) -> Result<()> {
        self.counters.kills.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("kill");
        self.kill_notify.notify_waiters();
        if self.plan.fail_kill_not_closed {
            return Err(AdapterError::NotClosed {
                adapter: AdapterId::from_static("mock"),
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
                adapter: AdapterId::from_static("mock"),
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
    turn_req: Option<TurnRequest>,
    action: Option<Box<dyn FnOnce(SessionOpenRequest, TurnRequest) -> TurnFuture + Send>>,
    hang_until_cancel: bool,
    ignore_rpc_cancel: bool,
    emit_cancelled_end_on_rpc_cancel: bool,
    on_stream_start: Option<Arc<Notify>>,
    rpc_cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    kill_notify: Arc<Notify>,
    counters: Arc<ScriptedCounters>,
}

#[async_trait]
impl Turn for ScriptedTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        if self.emit_cancelled_end_on_rpc_cancel && self.action.is_none() {
            let counters = Arc::clone(&self.counters);
            let rpc_cancelled = Arc::clone(&self.rpc_cancelled);
            let cancel_notify = Arc::clone(&self.cancel_notify);
            let ignore_rpc_cancel = self.ignore_rpc_cancel;
            return Box::pin(stream::once(async move {
                if ignore_rpc_cancel {
                    futures::future::pending::<()>().await;
                } else {
                    if !rpc_cancelled.load(Ordering::SeqCst) {
                        cancel_notify.notified().await;
                    }
                    // Yield once to simulate an async RPC cancel acknowledgement from the child.
                    tokio::task::yield_now().await;
                    counters.call_order.lock().unwrap().push("turn_drained");
                }
                yunta_core::port::AgentEvent::Completed {
                    result: yunta_core::port::AgentOutcome {
                        summary: "cancelled".to_string(),
                    },
                }
            }));
        }
        let emit_open = self.emit_open;
        self.emit_open = false;
        let session_id = self.session_id.clone();
        let req = self.req.clone();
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
                events.extend(action(req, turn_req).await);
            }
            stream::iter(events)
        })
        .flatten();
        Box::pin(stream::iter(open_events).chain(action_stream))
    }

    async fn cancel(&mut self) -> Result<()> {
        self.counters.turn_cancels.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("turn_cancel");
        self.rpc_cancelled.store(true, Ordering::SeqCst);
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
    drive_task_with_budget(
        task,
        runtime,
        scope_mode,
        with_run_tools,
        yunta_core::port::Budget::default(),
        cancel,
    )
    .await
}

pub(super) async fn drive_task_with_budget(
    task: &Task,
    runtime: &dyn ProviderRuntime,
    scope_mode: ScopeExpansionMode,
    with_run_tools: bool,
    budget: yunta_core::port::Budget,
    cancel: &tokio_util::sync::CancellationToken,
) -> (
    std::result::Result<TaskCycleReport, TaskCycleError>,
    Vec<yunta_core::events::StoredEvent>,
) {
    let (owner, root) = (Owner::new(), tempfile::tempdir().unwrap());
    let run_id = RunId::from("run-mt-1");
    let (worktree, run_dir, storage) = init_test_dirs(root.path(), &run_id);
    let unit = make_unit(&owner, &run_id, &task.id, &worktree).await;
    let setup = task_setup(
        root.path(),
        &worktree,
        &run_dir,
        &run_id,
        &storage,
        with_run_tools,
    );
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
        budget,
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
