//! What the engine answers a session's write hook.
//!
//! A CLI's hook asks before a write; the answer comes from the session's
//! own fence, judged here, and every refusal is on the log before the
//! hook hears it — so a refused write is recorded the same way whichever
//! CLI made it, and whatever that CLI does or does not print about it.
//!
//! A call is answered under the session that owns the listener it reached,
//! never under a session its body names. A failure of the rail is logged
//! with `tracing::warn!` under that session.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tokio::sync::watch;
use yunta_core::events::{
    EventPayload, SessionEvent, StoredEvent, ToolTarget, WriteRefusedPayload,
};
use yunta_core::fence::{Fence, Refusal, Verdict};
use yunta_core::rail::answer::{HookAnswer, WriteAnswer, WriteRefusal};
use yunta_core::rail::hook::{RailFailureCause, RailReport};
use yunta_core::rail::{RailAct, RailCall, RailEvent, ROUTE};
use yunta_core::{Confinement, SessionId, Unredactable};
use yunta_storage::StorageError;

use super::session::{RunToolError, SessionTools};

/// What one session's hooks are judged against, the session they are
/// answered under, and the refusal the log could not keep, if one was.
///
/// The fence and the confinement are set before the session is dispatched
/// and may be widened in place when the engine grants additional scope
/// between turns of a live session.
#[derive(Default)]
pub struct SessionRails {
    fence: Arc<RwLock<Option<Fence>>>,
    /// What the session may write and reach, which its fence is judged beside.
    confinement: Arc<RwLock<Option<Confinement>>>,
    /// The most recent refusal whose log append failed. The engine answered
    /// it all the same; the attempt that dispatched the session reads it
    /// and fails with the storage cause.
    unrecorded: Mutex<Option<RunToolError>>,
    /// The session the stream opened last on this listener: a resumed
    /// session replaces the one it continues.
    owner: watch::Sender<Option<SessionId>>,
}

impl SessionRails {
    /// Holds the session to `fence`, judged beside `confinement`. A second
    /// call leaves the existing values untouched; use [`Self::set_fence`] to
    /// widen the fence in place on a live session.
    pub fn fence(&self, fence: Fence, confinement: Confinement) {
        let mut guard = self.fence.write().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(fence);
        }
        drop(guard);
        let mut conf = self.confinement.write().unwrap_or_else(|e| e.into_inner());
        if conf.is_none() {
            *conf = Some(confinement);
        }
    }

    /// Replaces the active fence in place after an engine scope grant on a
    /// live session so subsequent write hooks immediately see the widened
    /// scope.
    pub(crate) fn set_fence(&self, fence: Fence) {
        *self.fence.write().unwrap_or_else(|e| e.into_inner()) = Some(fence);
    }

    /// Names the session this listener serves. The stream calls it at each opening.
    pub fn own(&self, session: SessionId) {
        self.owner.send_replace(Some(session));
    }

    /// The fence and the confinement the session holds now, once set.
    pub(super) fn fence_of(&self) -> Option<(Fence, Confinement)> {
        let fence = self
            .fence
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let confinement = self
            .confinement
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        Some((fence, confinement))
    }

    /// The session this listener serves, waiting until the stream opens one.
    /// `None` only when the rail itself is gone.
    pub(super) async fn owner(&self) -> Option<SessionId> {
        let mut owner = self.owner.subscribe();
        let opened = owner.wait_for(Option::is_some).await.ok()?;
        (*opened).clone()
    }

    /// The session this listener serves, when the stream has opened one.
    pub(super) fn current_owner(&self) -> Option<SessionId> {
        self.owner.borrow().clone()
    }

    /// The refusal whose log append failed, taken: read once the session
    /// has ended.
    pub(crate) fn take_unrecorded(&self) -> Option<RunToolError> {
        self.unrecorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Keeps `error` as the refusal whose log append failed.
    pub(crate) fn left_unrecorded(&self, error: RunToolError) {
        *self.unrecorded.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
    }
}

impl SessionTools {
    /// Whether the session may write every one of `paths`. Each refused path
    /// is recorded before the session hears of it, and the reason it reads
    /// joins the fence's own text for each refusal.
    pub(super) async fn before_write(&self, session: &SessionId, paths: &[PathBuf]) -> WriteAnswer {
        let Some((fence, confinement)) = self.rails.fence_of() else {
            self.failed(
                Some(session),
                Some(RailEvent::BeforeWrite),
                RailFailureCause::NoFence,
            )
            .await;
            return WriteAnswer::unasked("this session has no fence yet");
        };
        let mut refusals: Vec<Refusal> = Vec::new();
        for path in paths {
            let Verdict::Refused(refusal) = fence.judge(&self.cwd, path, &confinement) else {
                continue;
            };
            let target = shown(&refusal.target, &self.cwd);
            let payload = EventPayload::Session(SessionEvent::WriteRefused(
                WriteRefusedPayload::new(session.clone(), target),
            ));
            if let Err(error) = self.append(payload).await {
                self.rails.left_unrecorded(error);
            }
            refusals.push(refusal);
        }
        match WriteRefusal::of(&refusals, self.naming) {
            Some(reason) => WriteAnswer::Refuse { reason },
            None => WriteAnswer::Proceed,
        }
    }

    /// Logs a failure of the rail under `session`, when one is known, at
    /// the moment it happened.
    pub(super) async fn failed(
        &self,
        session: Option<&SessionId>,
        event: Option<RailEvent>,
        cause: RailFailureCause,
    ) {
        tracing::warn!(
            node = %self.node,
            session_id = ?session,
            event = ?event,
            cause = cause.as_str(),
            "rail call failed"
        );
    }
}

/// The rail's routes on a session's listener: one per moment, and the
/// failure report. The routes share one record of a call that does not
/// read, so each cause is recorded once per listener.
pub(super) fn rail_routes(tools: SessionTools) -> axum::Router {
    let undecodable = Arc::new(AtomicBool::new(false));
    let mut router = axum::Router::new();
    for event in RailEvent::ALL {
        let (tools, undecodable) = (tools.clone(), Arc::clone(&undecodable));
        let moment = axum::routing::post(move |body: axum::body::Bytes| {
            let (tools, undecodable) = (tools.clone(), Arc::clone(&undecodable));
            async move { answer_moment(&tools, &undecodable, event, &body).await }
        });
        router = router.route(&format!("{}/{}", ROUTE, event.as_str()), moment);
    }
    let reporting = axum::routing::post(move |body: axum::body::Bytes| {
        let (tools, undecodable) = (tools.clone(), Arc::clone(&undecodable));
        async move { report_failure(&tools, &undecodable, &body).await }
    });
    router.route(&format!("{}/report", ROUTE), reporting)
}

/// The answer to a call that reached `moment`'s route, given under the
/// session the listener serves. A call that does not read as `moment` is
/// answered `400`.
async fn answer_moment(
    tools: &SessionTools,
    undecodable: &AtomicBool,
    moment: RailEvent,
    body: &[u8],
) -> Response {
    let read = serde_json::from_slice::<RailCall>(body)
        .ok()
        .filter(|call| call.act.moment() == moment);
    let Some(call) = read else {
        return unreadable(tools, undecodable, Some(moment)).await;
    };
    let Some(session) = tools.rails.owner().await else {
        return unasked_response(&call.act);
    };
    match call.act {
        RailAct::BeforeWrite { paths } => {
            json_response(&tools.before_write(&session, &paths).await)
        }
    }
}

/// `400` for a call that does not read as its route's moment. The first
/// such call is recorded under the session the listener serves; the rest
/// only get the `400`.
async fn unreadable(
    tools: &SessionTools,
    undecodable: &AtomicBool,
    event: Option<RailEvent>,
) -> Response {
    if !undecodable.swap(true, Ordering::Relaxed) {
        let session = tools.rails.current_owner();
        tools
            .failed(session.as_ref(), event, RailFailureCause::Decode)
            .await;
    }
    StatusCode::BAD_REQUEST.into_response()
}

/// Records the failure a hook reports, under the session the listener
/// serves. The body names no session, and none of it is trusted for one.
async fn report_failure(tools: &SessionTools, undecodable: &AtomicBool, body: &[u8]) -> Response {
    let Ok(report) = serde_json::from_slice::<RailReport>(body) else {
        return unreadable(tools, undecodable, None).await;
    };
    let session = tools.rails.owner().await;
    tools
        .failed(session.as_ref(), Some(report.event), report.cause)
        .await;
    StatusCode::OK.into_response()
}

/// The answer to a call when the listener serves no session: the answer its
/// moment gives when nothing can be asked.
fn unasked_response(act: &RailAct) -> Response {
    const WHY: &str = "this listener serves no session";
    match act {
        RailAct::BeforeWrite { .. } => json_response(&WriteAnswer::unasked(WHY)),
    }
}

/// `answer` as the JSON body a hook reads.
fn json_response<A: serde::Serialize>(answer: &A) -> Response {
    match serde_json::to_string(answer) {
        Ok(body) => (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Every write these sessions were refused, in the order the log holds
/// them. Refusals are read from the log only, so this is the one place
/// they are derived.
pub fn refused_writes(events: &[StoredEvent], sessions: &[SessionId]) -> Vec<ToolTarget> {
    events
        .iter()
        .filter_map(|stored| match stored.payload() {
            Some(EventPayload::Session(SessionEvent::WriteRefused(refused)))
                if sessions.contains(&refused.session_id) =>
            {
                Some(refused.target.clone())
            }
            _ => None,
        })
        .collect()
}

/// Takes the refusal `rails` could not keep, and names its storage cause:
/// a refusal the engine answered and could not write fails the attempt or
/// the node that asked, with the cause the log gave. A log append fails with
/// one of the two causes here; any other error is not one the rail stores,
/// so it gives no cause to fail with.
pub(crate) fn unrecorded_storage_cause(rails: &SessionRails) -> Option<StorageError> {
    match rails.take_unrecorded()? {
        RunToolError::Storage { source } => Some(source),
        RunToolError::Unredactable { kind } => {
            Some(StorageError::Unredactable(Unredactable { kind }))
        }
        _ => None,
    }
}

/// A refused path as the log keeps it: relative to the work when it is
/// under it, because the log records what changed in the worktree, not
/// where the worktree sits on this host.
fn shown(target: &Path, cwd: &Path) -> ToolTarget {
    ToolTarget::of_path(target.strip_prefix(cwd).unwrap_or(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_core::RunId;

    #[test]
    fn a_refusal_the_log_could_not_keep_is_taken_once_with_its_cause() {
        let rails = SessionRails::default();
        rails.left_unrecorded(RunToolError::Storage {
            source: StorageError::Append {
                run_id: RunId::from("run-test"),
                source: "audit storage is down".into(),
            },
        });
        assert!(unrecorded_storage_cause(&rails).is_some());
        assert!(unrecorded_storage_cause(&rails).is_none());
    }
}
