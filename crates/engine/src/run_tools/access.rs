//! Per-session access handles handed to a [`RunToolsHost`] listener:
//! what the listener speaks for, the task contract and live scope it reads,
//! and the node scope slice it updates in place on grants.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use tokio_util::sync::CancellationToken;
use yunta_core::events::CriterionUnpassablePayload;
use yunta_core::protected::Protected;
use yunta_core::{ArtifactSpec, NodeId, NodeKind, ScopeExpansionMode, ScopeGlob, SkillName, Task};

use super::host::RunToolsHost;
use crate::worktree::Unit;

/// What a session needs to reach the run's own tools: the host, the node
/// the listener speaks for, and the artifacts that node's close will
/// verify.
///
/// The names are already rendered, so a check inside the session and the
/// verdict at close look at the same files. A node that declares none just
/// carries an empty list — the check tool then has nothing to offer and
/// says so.
#[derive(Clone)]
pub struct RunToolsAccess {
    pub host: Arc<RunToolsHost>,
    pub node: NodeId,
    /// What the node is, because who answers for an artifact it
    /// declared is the node's kind's to say — the same question its
    /// close asks, answered by the same function.
    pub node_kind: NodeKind,
    pub declared: Vec<ArtifactSpec>,
    /// How the session's CLI names these tools to its model, which is
    /// what every text it is shown names one by.
    pub naming: yunta_core::ToolNaming,
    /// Resolved skills to serve through MCP resources and instructions.
    pub skills: Vec<(SkillName, PathBuf)>,
}

/// What a task session's tools reach: its task as the cycle judges it,
/// the unit it works in, and what that judgement leaves out — so the
/// session reads its contract, and checks its work, against the very
/// values its attempt's close will use rather than a copy of them.
#[derive(Clone)]
pub struct TaskAccess {
    /// The task as the cycle judges it: the criteria the loop registered,
    /// plus the suite the run holds every task to.
    pub task: Task,
    /// The scope in force for this task's work: what the task declared
    /// plus every path granted to it, updated in place when an engine grant
    /// lands between turns of a live session.
    pub scope: Arc<RwLock<Vec<ScopeGlob>>>,
    /// What no session of the run may write, as this task's grants leave
    /// it: the run's protected paths, with the instruction files a person
    /// granted this task lifted. The check reports these whatever the
    /// scope allows.
    pub protected: Arc<Protected>,
    /// The checkout the session works in and the tree it started from.
    pub unit: Unit,
    /// The token the task's own subprocesses answer to. A check's
    /// commands stop with it, and with the session that asked.
    pub cancel: CancellationToken,
    /// What the adapter stages in the checkout for its own mechanics,
    /// which no audit counts. Known once the session's request is built,
    /// which is before any call can arrive.
    pub staged: Arc<std::sync::OnceLock<Vec<PathBuf>>>,
    /// The one check of this task that judges at a time.
    pub checks: Arc<CheckTurn>,
    /// The plan the task belongs to, when a loop is working one.
    pub plan: Option<Arc<yunta_core::TasksFile>>,
    /// The commands the run holds every task to, which no task departs
    /// from.
    pub held: Vec<String>,
    /// The criterion this session declared unpassable, if it declared one.
    /// Held across the check and the append, so a second declaration is
    /// never recorded.
    pub declared: Arc<tokio::sync::Mutex<Option<CriterionUnpassablePayload>>>,
    /// The limits this task's requests are decided under.
    pub expansion: TaskExpansion,
}

/// The limits a task's scope requests are decided under: the mode and the
/// caps its loop declares, the bound on the files a grant may touch, the
/// paths another task of its batch may write, and the attempt the session
/// belongs to.
#[derive(Debug, Clone)]
pub struct TaskExpansion {
    /// What a request may get: a grant, a wait for a person, or nothing.
    pub mode: ScopeExpansionMode,
    /// The most files a bounded grant may touch.
    pub max_files: usize,
    /// How many grants the run may make before a request waits for a
    /// person. Absent is no cap.
    pub max_per_run: Option<u32>,
    /// Paths another task of the batch may write: a grant there is a
    /// person's to make.
    pub beside: Vec<ScopeGlob>,
    /// The attempt this session belongs to, which numbers the finding a
    /// refused request leaves.
    pub attempt: u32,
}

impl TaskAccess {
    /// Current scope globs held by this task session.
    pub fn scope(&self) -> Vec<ScopeGlob> {
        self.scope.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Widens the live task scope in place with `granted` globs.
    pub fn widen_scope(&self, granted: &[ScopeGlob]) {
        let mut guard = self.scope.write().unwrap_or_else(|e| e.into_inner());
        for glob in granted {
            if !guard.contains(glob) {
                guard.push(glob.clone());
            }
        }
    }

    /// The limits this task's requests are decided under, built from the
    /// expansion the access carries and the protection the task works
    /// under.
    pub(crate) fn scope_bounds(&self) -> yunta_core::expansion::Bounds<'_> {
        yunta_core::expansion::Bounds {
            mode: self.expansion.mode,
            max_files: self.expansion.max_files,
            max_per_run: self.expansion.max_per_run,
            protected: &self.protected,
            beside: &self.expansion.beside,
        }
    }
}

/// The one check of a task that judges at a time, and the tree it is
/// judging.
///
/// Checks of one task take turns so a check asked about a tree the task
/// has moved on from stops the one still judging the tree it left — nobody
/// is going to close that work any more — while one asked about the same
/// tree waits its turn and takes the answers the first one kept.
#[derive(Default)]
pub struct CheckTurn {
    turn: tokio::sync::Mutex<()>,
    judging: std::sync::Mutex<Option<(yunta_core::TreeId, CancellationToken)>>,
}

impl CheckTurn {
    /// Waits for the turn to judge `tree`, stopping the check in
    /// progress when that one judges another tree. What it returns holds
    /// the turn, and the token this check's commands answer to — a child
    /// of `stop`.
    pub(crate) async fn take(
        &self,
        tree: yunta_core::TreeId,
        stop: &CancellationToken,
    ) -> (tokio::sync::MutexGuard<'_, ()>, CancellationToken) {
        if let Some((judged, stops)) = self.judging().as_ref() {
            if *judged != tree {
                stops.cancel();
            }
        }
        let turn = self.turn.lock().await;
        let stops = stop.child_token();
        *self.judging() = Some((tree, stops.clone()));
        (turn, stops)
    }

    /// Says the check holding the turn is done judging.
    pub(crate) fn judged(&self) {
        *self.judging() = None;
    }

    fn judging(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<(yunta_core::TreeId, CancellationToken)>> {
        self.judging.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a node's own session's scope tools reach: the scope its close
/// will hold the diff to, and what the audit leaves out — the values the
/// close uses, never a copy of them.
#[derive(Clone)]
pub struct NodeScopeAccess {
    /// The scope the node declared plus every path granted to it,
    /// updated in place when a grant widens the live session.
    pub scope: Arc<RwLock<Vec<ScopeGlob>>>,
    /// Whether the session may ask for more: whether a person may grant
    /// this node anything on this run.
    pub may_ask: bool,
    /// What no session of the run may write, as this node's grants leave
    /// it. The check reports these whatever the scope allows.
    pub protected: Arc<Protected>,
    /// What the adapter stages in the checkout for its own mechanics,
    /// which no audit counts. Known once the session's request is built,
    /// which is before any call can arrive.
    pub staged: Arc<std::sync::OnceLock<Vec<PathBuf>>>,
}

impl NodeScopeAccess {
    /// Current scope globs held by this node session.
    pub fn scope(&self) -> Vec<ScopeGlob> {
        self.scope.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Widens the live node scope in place with `granted` globs.
    pub fn widen_scope(&self, granted: &[ScopeGlob]) {
        let mut guard = self.scope.write().unwrap_or_else(|e| e.into_inner());
        for glob in granted {
            if !guard.contains(glob) {
                guard.push(glob.clone());
            }
        }
    }
}
