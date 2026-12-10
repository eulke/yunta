//! Protocol method dispatcher wiring every [`yunta_protocol::methods::Method`]
//! to [`yunta_engine::engine::Engine`] and broadcasting subscription updates.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use yunta_domain::event::{Actor, RunStatus, Surface};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, BoxRunParams, ConfigSaveParams, DecisionGetParams, DecisionListParams,
    DecisionNoteParams, DecisionResolveParams, DocumentShapeParams, GcParams, InitializeParams,
    InitializeResult, PackParams, ProjectParams, Role, RunGrantParams, RunIdParams, RunListParams,
    RunRequest, RunResumeParams, RunStatsParams, SessionMessageParams, SubscribeParams,
    SubscribeResult, WorkflowCheckParams, WorkflowGetParams, WorkflowGraphParams,
    WorkflowSaveParams, WorkflowSaveResult, PROTOCOL_VERSION,
};
use yunta_protocol::rpc::{RpcNotification, RpcRequest, RpcResponse};
use yunta_protocol::views::{DaemonStatusView, Page, RunChange};

use crate::voice::VoiceRing;

/// Capacity of the broadcast channel pushing subscription notifications to connected clients.
const BROADCAST_CAPACITY: usize = 256;

/// Stateless-per-request dispatcher backed by a shared [`yunta_engine::engine::Engine`].
pub struct Dispatcher {
    engine: Arc<yunta_engine::engine::Engine>,
    voice: VoiceRing,
    started_at: Instant,
    socket_path: PathBuf,
    actor_id: String,
    events_tx: broadcast::Sender<RpcNotification>,
    shutdown_tx: broadcast::Sender<()>,
}

impl Dispatcher {
    /// Creates a new [`Dispatcher`] around `engine`.
    pub fn new(
        engine: Arc<yunta_engine::engine::Engine>,
        socket_path: PathBuf,
        actor_id: String,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (shutdown_tx, _) = broadcast::channel(8);
        Self {
            engine,
            voice: VoiceRing::new(),
            started_at: Instant::now(),
            socket_path,
            actor_id,
            events_tx,
            shutdown_tx,
        }
    }

    /// Returns the shared engine reference.
    pub fn engine(&self) -> &Arc<yunta_engine::engine::Engine> {
        &self.engine
    }

    /// Returns the ephemeral voice ring buffer.
    pub fn voice(&self) -> &VoiceRing {
        &self.voice
    }

    /// Subscribes to server-wide subscription notifications.
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<RpcNotification> {
        self.events_tx.subscribe()
    }

    /// Subscribes to graceful shutdown signals (triggered by `daemon.stop` / `daemon.restart`).
    pub fn subscribe_shutdown(&self) -> broadcast::Receiver<()> {
        self.shutdown_tx.subscribe()
    }

    /// Handles one [`RpcRequest`] for a caller connected over `surface` and returns its [`RpcResponse`].
    pub async fn handle(&self, req: RpcRequest, surface: Surface) -> RpcResponse {
        let id = req.id.clone();
        match self.dispatch(&req.method, req.params, surface).await {
            Ok(val) => RpcResponse::ok(id, val),
            Err(err) => RpcResponse::err(id, err),
        }
    }

    async fn dispatch(
        &self,
        method: &str,
        params: Value,
        surface: Surface,
    ) -> Result<Value, ProtocolError> {
        let actor = Actor::person(self.actor_id.clone(), surface);

        match method {
            "initialize" => {
                let p: InitializeParams = parse_params(params)?;
                if p.protocol_version != PROTOCOL_VERSION {
                    return Err(ProtocolError::new(
                        ErrorCode::Incompatible,
                        Some("protocol_version"),
                        format!(
                            "client protocol {} does not match server protocol {PROTOCOL_VERSION}",
                            p.protocol_version
                        ),
                    ));
                }
                to_val(InitializeResult {
                    protocol_version: PROTOCOL_VERSION,
                    server_version: env!("CARGO_PKG_VERSION").to_string(),
                    capabilities: Vec::new(),
                    actor_id: self.actor_id.clone(),
                    role: Role::Admin,
                })
            }
            "subscribe" => {
                let p: SubscribeParams = parse_params(params)?;
                to_val(SubscribeResult {
                    subscription_id: format!("sub-{}", p.topic),
                    topic: p.topic,
                })
            }
            "unsubscribe" => {
                let p: SubscribeParams = parse_params(params)?;
                to_val(SubscribeResult {
                    subscription_id: format!("unsub-{}", p.topic),
                    topic: p.topic,
                })
            }
            "project.init" => {
                let p: ProjectParams = parse_params(params)?;
                self.engine.workflows().init_project(p.force)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(self.engine.project_root().display().to_string()),
                })
            }
            "project.list" => to_val(Page {
                items: vec![self.engine.project_root().display().to_string()],
                next_cursor: None,
            }),
            "project.add" | "project.remove" | "project.get" => to_val(AckResult {
                ok: true,
                detail: Some(self.engine.project_root().display().to_string()),
            }),
            "workflow.list" => {
                let items = self.engine.workflows().list()?;
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "workflow.get" => {
                let p: WorkflowGetParams = parse_params(params)?;
                let (view, _) = self.engine.workflows().get(&p.name, p.place)?;
                to_val(view)
            }
            "workflow.check" => {
                let p: WorkflowCheckParams = parse_params(params)?;
                let cfg = self.engine.load_config();
                let source = if let Some(src) = p.source {
                    src
                } else if let Some(name) = p.name {
                    self.engine.workflows().get(&name, None)?.0.source
                } else {
                    return Err(ProtocolError::invalid(
                        "missing_workflow",
                        "pass either `name` or `source` to `workflow.check`",
                    ));
                };
                let report = self.engine.workflows().check_source(&source, &cfg);
                to_val(report)
            }
            "workflow.graph" => {
                let p: WorkflowGraphParams = parse_params(params)?;
                let (_, wf) = self.engine.workflows().get(&p.workflow, None)?;
                let mut graph =
                    yunta_engine::workflows::WorkflowStore::build_graph(&p.workflow, &wf);
                if let Some(run_id) = p.run_id {
                    if let Ok(run) = self.engine.get_run(&run_id) {
                        for n in &mut graph.nodes {
                            if let Some(rn) =
                                run.route.nodes.iter().find(|r| r.path.as_str() == n.id)
                            {
                                n.status = Some(rn.status.clone());
                            }
                        }
                    }
                }
                to_val(graph)
            }
            "workflow.save" => {
                let p: WorkflowSaveParams = parse_params(params)?;
                let rev =
                    self.engine
                        .workflows()
                        .save(&p.name, &p.place, &p.source, &p.expected)?;
                to_val(WorkflowSaveResult {
                    name: p.name,
                    place: p.place,
                    revision: rev,
                })
            }
            "document.shape" => {
                let p: DocumentShapeParams = parse_params(params)?;
                let schemas = yunta_domain::event::public_schemas();
                if let Some(kind) = p.kind {
                    let found = schemas
                        .into_iter()
                        .find(|(k, _)| *k == kind)
                        .map(|(_, v)| v)
                        .ok_or_else(|| ProtocolError::not_found("document", &kind))?;
                    Ok(found)
                } else {
                    let map: BTreeMap<String, Value> = schemas
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect();
                    to_val(map)
                }
            }
            "run.preflight" => {
                let p: RunRequest = parse_params(params)?;
                to_val(self.engine.preflight(&p)?)
            }
            "run.start" => {
                let p: RunRequest = parse_params(params)?;
                let run = self.engine.start_run(&p, actor).await?;
                self.publish_run_change(&run);
                to_val(run)
            }
            "run.get" => {
                let p: RunIdParams = parse_params(params)?;
                to_val(self.engine.get_run(&p.run_id)?)
            }
            "run.list" => {
                let p: RunListParams = parse_params(params)?;
                let mut runs = self.engine.list_runs()?;
                if !p.all {
                    runs.retain(|r| !r.status.is_final());
                }
                if let Some(lim) = p.limit {
                    runs.truncate(lim);
                }
                to_val(Page {
                    items: runs,
                    next_cursor: None,
                })
            }
            "run.stop" => {
                let p: RunIdParams = parse_params(params)?;
                let run = self.engine.stop_run(&p.run_id, actor)?;
                self.publish_run_change(&run);
                to_val(run)
            }
            "run.resume" => {
                let p: RunResumeParams = parse_params(params)?;
                let run = self.engine.resume_run(&p, actor).await?;
                self.publish_run_change(&run);
                to_val(run)
            }
            "run.close" => {
                let p: RunIdParams = parse_params(params)?;
                let run = self.engine.close_run(&p.run_id, actor)?;
                self.publish_run_change(&run);
                to_val(run)
            }
            "run.grant" => {
                let p: RunGrantParams = parse_params(params)?;
                let run = self.engine.grant_run(&p, actor)?;
                self.publish_run_change(&run);
                to_val(run)
            }
            "run.sync" => {
                let p: RunIdParams = parse_params(params)?;
                let run = self.engine.sync_run(&p.run_id, actor).await?;
                self.publish_run_change(&run);
                to_val(run)
            }
            "run.events" => {
                let p: RunIdParams = parse_params(params)?;
                let events = self.engine.events_for_run(&p.run_id)?;
                to_val(Page {
                    items: events,
                    next_cursor: None,
                })
            }
            "run.receipt" => {
                let p: RunIdParams = parse_params(params)?;
                to_val(self.engine.get_receipt(&p.run_id)?)
            }
            "run.stats" => {
                let p: RunStatsParams = parse_params(params)?;
                to_val(
                    self.engine
                        .stats(p.run_id.as_ref(), p.workflow.as_deref())?,
                )
            }
            "run.verify" => {
                let p: RunIdParams = parse_params(params)?;
                to_val(self.engine.verify_run(&p.run_id)?)
            }
            "decision.list" => {
                let p: DecisionListParams = parse_params(params)?;
                let runs = if let Some(id) = p.run_id {
                    vec![self.engine.get_run(&id)?]
                } else {
                    self.engine.list_runs()?
                };
                let mut items = Vec::new();
                for r in runs {
                    for d in r.decisions {
                        if !p.open_only || d.open {
                            items.push(d);
                        }
                    }
                }
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "decision.get" => {
                let p: DecisionGetParams = parse_params(params)?;
                to_val(self.engine.get_decision(&p.run_id, &p.decision_id)?)
            }
            "decision.note" => {
                let p: DecisionNoteParams = parse_params(params)?;
                let dec = self.engine.note_decision(&p, actor)?;
                if let Ok(run) = self.engine.get_run(&p.run_id) {
                    self.publish_run_change(&run);
                }
                to_val(dec)
            }
            "decision.resolve" => {
                let p: DecisionResolveParams = parse_params(params)?;
                let run = self.engine.resolve_decision(&p, actor).await?;
                self.publish_run_change(&run);
                to_val(run)
            }
            "session.steer" => {
                let p: SessionMessageParams = parse_params(params)?;
                self.engine.steer_session(&p, false, actor)?;
                to_val(AckResult {
                    ok: true,
                    detail: None,
                })
            }
            "session.interrupt" => {
                let p: SessionMessageParams = parse_params(params)?;
                self.engine.steer_session(&p, true, actor)?;
                to_val(AckResult {
                    ok: true,
                    detail: None,
                })
            }
            "pack.list" => {
                let p: PackParams = parse_params(params)?;
                let items = self.engine.packs().list(p.global)?;
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "pack.add" | "pack.update" => {
                let p: PackParams = parse_params(params)?;
                let src = p.source.ok_or_else(|| {
                    ProtocolError::invalid("missing_source", "pass `source` path for pack")
                })?;
                let summary = self
                    .engine
                    .packs()
                    .add_from_dir(std::path::Path::new(&src), p.global)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("{}@{}", summary.name, summary.version)),
                })
            }
            "pack.remove" => {
                let p: PackParams = parse_params(params)?;
                let name = p.name.ok_or_else(|| {
                    ProtocolError::invalid("missing_name", "pass `name` of pack to remove")
                })?;
                self.engine.packs().remove(&name, p.global)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(name),
                })
            }
            "pack.audit" => {
                let p: PackParams = parse_params(params)?;
                let findings = self.engine.packs().audit(p.global)?;
                to_val(AckResult {
                    ok: findings.is_empty(),
                    detail: if findings.is_empty() {
                        Some("clean".to_string())
                    } else {
                        Some(findings.join("; "))
                    },
                })
            }
            "pack.new" => {
                let p: PackParams = parse_params(params)?;
                let name = p.name.ok_or_else(|| {
                    ProtocolError::invalid("missing_name", "pass `name` for new pack")
                })?;
                let path = self.engine.packs().scaffold_new(&name, p.global)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(path.display().to_string()),
                })
            }
            "provider.list" | "provider.status" => to_val(self.engine.provider_statuses()),
            "provider.models" => {
                let mut models = BTreeMap::new();
                models.insert(
                    "claude".to_string(),
                    vec![
                        "claude-sonnet-4-6".to_string(),
                        "claude-opus-4-6".to_string(),
                    ],
                );
                models.insert(
                    "codex".to_string(),
                    vec!["gpt-5.3-codex".to_string(), "gpt-5.2-codex".to_string()],
                );
                models.insert(
                    "antigravity".to_string(),
                    vec!["gemini-2.5-pro".to_string()],
                );
                to_val(models)
            }
            "config.get" | "config.check" => {
                let cfg = self.engine.load_config();
                to_val(cfg)
            }
            "config.save" => {
                let p: ConfigSaveParams = parse_params(params)?;
                let _parsed = yunta_domain::config::parse_config(
                    &p.source,
                    yunta_domain::config::ConfigScope::Project,
                )
                .map_err(|e| ProtocolError::invalid("config_parse", e.to_string()))?;
                let path = self.engine.project_root().join(".yunta/config.yaml");
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                    })?;
                }
                tokio::fs::write(&path, p.source.as_bytes())
                    .await
                    .map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                    })?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(path.display().to_string()),
                })
            }
            "daemon.status" => {
                let runs = self.engine.list_runs().unwrap_or_default();
                let live_runs = runs
                    .iter()
                    .filter(|r| r.status == RunStatus::Running)
                    .count();
                let waiting_runs = runs
                    .iter()
                    .filter(|r| r.status == RunStatus::Waiting)
                    .count();
                let backend = yunta_sandbox::probe::probe_sandbox(false)
                    .map(|r| r.backend.as_str().to_string())
                    .unwrap_or_else(|_| "unavailable".to_string());
                to_val(DaemonStatusView {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    uptime_secs: self.started_at.elapsed().as_secs(),
                    sandbox_backend: backend,
                    live_runs,
                    waiting_runs,
                    socket_path: self.socket_path.display().to_string(),
                })
            }
            "daemon.gc" => {
                let p: GcParams = parse_params(params)?;
                let removed = self.engine.gc(p.dry_run)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("removed {removed} worktrees")),
                })
            }
            "daemon.rebuild" => {
                self.engine.rebuild_projections()?;
                to_val(AckResult {
                    ok: true,
                    detail: Some("projections rebuilt from event log".to_string()),
                })
            }
            "daemon.stop" | "daemon.restart" => {
                // best-effort: notify daemon accept loop to shut down cleanly.
                let _ = self.shutdown_tx.send(());
                to_val(AckResult {
                    ok: true,
                    detail: Some(method.to_string()),
                })
            }
            "box.run" => {
                let p: BoxRunParams = parse_params(params)?;
                to_val(self.engine.box_run(&p.command).await?)
            }
            other => Err(ProtocolError::invalid(
                "unknown_method",
                format!("method `{other}` is not supported"),
            )),
        }
    }

    fn publish_run_change(&self, run: &yunta_protocol::views::RunView) {
        let change = RunChange {
            run_id: run.id.clone(),
            revision: run.revision,
            snapshot: run.clone(),
        };
        let notif = RpcNotification::new(
            "subscription.event",
            json!({
                "topic": format!("run:{}", run.id),
                "change": change,
            }),
        );
        // best-effort: no subscribers may be attached.
        let _ = self.events_tx.send(notif);
    }
}

fn parse_params<T: DeserializeOwned>(val: Value) -> Result<T, ProtocolError> {
    let normalized = if val.is_null() { json!({}) } else { val };
    serde_json::from_value(normalized)
        .map_err(|e| ProtocolError::invalid("invalid_params", format!("invalid parameters: {e}")))
}

fn to_val<T: Serialize>(v: T) -> Result<Value, ProtocolError> {
    serde_json::to_value(v)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))
}
