//! A repository listener can request a fresh read of a published PR without acquiring
//! read access to its run. The reply carries no run identity or matching count.
//! Coalesce by run while the worker is busy. The issuer has to own the active project
//! link both when queuing the request and when the daemon acts on it.

use super::*;
use crate::connectors::ForgeListener;
use yunta_protocol::connectors::ConnectorPullRequestChangedParams;

#[derive(Default)]
pub(super) struct Notices {
    pending: Mutex<BTreeMap<RunId, Notice>>,
    ready: tokio::sync::Notify,
}

struct Notice {
    listener: ForgeListener,
    url: String,
    number: u64,
}

impl Dispatcher {
    pub(super) fn queue_forge_reads(
        &self,
        auth: &AuthContext,
        params: ConnectorPullRequestChangedParams,
    ) -> Result<Answer, ProtocolError> {
        let listener = ForgeListener::from_auth(auth)?;
        let requested = params.pull_requests;
        if requested.is_empty()
            || requested
                .iter()
                .any(|(url, number)| url.trim().is_empty() || *number == 0)
        {
            return Err(ProtocolError::invalid(
                "pull_request",
                "Supply the web address and number of each pull request.",
            ));
        }
        let urls = requested.keys().cloned().collect::<Vec<_>>();
        for run in self.engine.runs_named(&urls)? {
            let Some(pr) = run.pull_request else { continue };
            if run.status != RunStatus::Waiting || requested.get(&pr.url) != Some(&pr.number) {
                continue;
            }
            if self.listening_engine(&run.id, &listener).is_none() {
                continue;
            }
            self.forge_notices
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    run.id,
                    Notice {
                        listener: listener.clone(),
                        url: pr.url,
                        number: pr.number,
                    },
                );
            self.forge_notices.ready.notify_one();
        }
        to_val(AckResult {
            ok: true,
            detail: None,
        })
    }

    fn listening_engine(
        &self,
        run: &RunId,
        listener: &ForgeListener,
    ) -> Option<Arc<yunta_engine::engine::Engine>> {
        let project = self.project_of_run(run).ok()??;
        let engine = self.engine_for_project(&project).ok()?;
        listener
            .authorized(self, &project, engine.project_root(), engine.forge_port())
            .then_some(engine)
    }

    pub(super) fn spawn_forge_listener(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let daemon = Arc::clone(self);
        let mut shutdown = self.subscribe_shutdown();
        tokio::spawn(async move {
            tokio::select! {
                _ = shutdown.recv() => {}
                () = daemon.follow_forge_notices() => {}
            }
        })
    }

    async fn follow_forge_notices(&self) {
        loop {
            self.forge_notices.ready.notified().await;
            let pending = std::mem::take(
                &mut *self
                    .forge_notices
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            for (id, notice) in pending {
                let Some(engine) = self.listening_engine(&id, &notice.listener) else {
                    continue;
                };
                let Ok(run) = engine.get_run(&id) else {
                    continue;
                };
                if run.status != RunStatus::Waiting
                    || !run
                        .pull_request
                        .is_some_and(|pr| pr.url == notice.url && pr.number == notice.number)
                {
                    continue;
                }
                if let Ok(moved) = engine.hear_from_the_forge(&id).await {
                    self.after_a_round(&engine, &id, moved).await;
                    self.outbox.notify_deliveries();
                }
            }
        }
    }
}
