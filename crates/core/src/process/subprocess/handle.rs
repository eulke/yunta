//! Process-tree ownership for a spawned CLI: process group, stdout/stderr
//! drain tasks, `SessionMark` sweep, and held launch resources.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::process::Child;
use tokio::task::JoinHandle;

use super::{end_of, groups_of, Held};
use crate::events::SessionExit;
use crate::process::mark::{MarkError, SessionMark};
use crate::process::signal::{signal_group, Signal};
use crate::process::tree::TreeError;
use crate::{AdapterError, Pid, ProviderId, Result};

/// Ownership of a spawned subprocess tree: process group, stdout/stderr
/// background tasks, `SessionMark` sweep, and held launch resources.
/// Dropping it kills the whole process group and any marked descendants.
pub struct SubprocessHandle {
    pub(super) adapter: ProviderId,
    pub(super) child: Child,
    /// Spawned with `process_group(0)`: the child's pid is its group's.
    pub(super) pgid: Pid,
    /// The child's exit was collected, so its pid — and with it the
    /// group's id — may already belong to someone else.
    pub(super) reaped: Arc<AtomicBool>,
    pub(super) reader: Option<JoinHandle<()>>,
    pub(super) stderr_drain: Option<JoinHandle<()>>,
    /// The last [`TAIL_LINES`](crate::events::TAIL_LINES) lines the child wrote, redacted.
    pub(super) stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// What the launch set up, taken back by [`SubprocessHandle::release`] or,
    /// failing that, when the handle is dropped.
    pub(super) held: Option<Box<dyn Held>>,
    /// What every process of the session carries, swept at its end.
    pub(super) mark: SessionMark,
    /// When the CLI was started: no process older can carry its mark.
    pub(super) started: std::time::SystemTime,
    /// The sweep closed everything carrying the mark, so the drop need not
    /// sweep again.
    pub(super) swept: bool,
    /// What the interrupt's walk could not close. It may still run once the
    /// CLI has left and no parent link leads to it, so the end answers for it.
    pub(super) unclosed: Option<TreeError>,
}

impl SubprocessHandle {
    fn is_reaped(&self) -> bool {
        self.reaped.load(Ordering::Acquire)
    }

    fn kill_group_now(&self) -> Result<()> {
        if self.is_reaped() {
            return Ok(());
        }
        signal_group(self.pgid, Signal::SIGKILL).map_err(|e| e.into_adapter_error(&self.adapter))
    }

    async fn force_kill_group(&self) -> Result<()> {
        if self.is_reaped() {
            return Ok(());
        }
        crate::process::group::force_kill_group(self.pgid)
            .await
            .map_err(|error| AdapterError::AdapterIo {
                adapter: self.adapter.clone(),
                action: "close the session's process group".to_string(),
                source: std::io::Error::other(error),
            })
    }

    /// Closes the group for `kill`. A group whose members were not seen
    /// empty is not closed, so the cleanup's error is the answer: the fallback
    /// signal is sent once more, and its own failure only adds a warning.
    async fn close_group(&self) -> Result<()> {
        let Err(cleanup) = self.force_kill_group().await else {
            return Ok(());
        };
        if let Err(error) = self.kill_group_now() {
            tracing::warn!(adapter = %self.adapter, pgid = %self.pgid, error = %error, "fallback signal after group cleanup failed");
        }
        Err(cleanup)
    }

    /// Closes every group under the CLI's, while the CLI still lives: the
    /// groups it made for its tool commands. A reaped CLI's group id may
    /// belong to someone else, so nothing is walked under it. What an earlier
    /// walk could not close is answered for when this one closes everything.
    async fn close_under(&mut self) -> std::result::Result<(), TreeError> {
        let earlier = self.unclosed.take().map_or(Ok(()), Err);
        if self.is_reaped() {
            return earlier;
        }
        crate::process::tree::close_groups_under(self.pgid)
            .await
            .and(earlier)
    }

    /// Closes every process carrying the session's mark, wherever its
    /// parent is.
    async fn close_marked(&mut self) -> std::result::Result<(), MarkError> {
        let swept = crate::process::mark::close_marked(&self.mark.marks(self.started)).await;
        self.swept = swept.is_ok();
        swept
    }

    /// The end of a session's three closings, as one answer. The CLI's own
    /// group alone failing answers as it always has; anything under it or
    /// carrying its mark that would not close answers
    /// [`AdapterError::NotClosed`], naming every group that may still run.
    fn closed(
        &self,
        under: std::result::Result<(), TreeError>,
        own: Result<()>,
        marked: std::result::Result<(), MarkError>,
    ) -> Result<()> {
        let mut groups = Vec::new();
        let mut details = Vec::new();
        if let Err(error) = &under {
            groups.extend(error.groups());
            details.push(error.to_string());
        }
        if let Err(error) = &marked {
            groups.extend(groups_of(&error.pids()));
            details.push(error.to_string());
        }
        if details.is_empty() {
            return own;
        }
        if let Err(error) = own {
            groups.insert(0, self.pgid);
            details.insert(0, error.to_string());
        }
        Err(AdapterError::NotClosed {
            adapter: self.adapter.clone(),
            groups,
            detail: details.join("; "),
        })
    }

    /// The readers hold the pipes; dropping them before the wait means
    /// no process can sit on a full pipe nobody reads from.
    ///
    /// Called once the group is closed: what is still buffered on stderr
    /// reads at once, and a pipe still open after a moment is held by a
    /// process that left the group — a detached daemon — which the
    /// session does not wait for.
    async fn finish_readers(&mut self, abort_stderr: bool) -> Result<()> {
        let stdout = if let Some(mut reader) = self.reader.take() {
            reader.abort();
            (&mut reader).await
        } else {
            Ok(())
        };
        let stderr = if let Some(mut drain) = self.stderr_drain.take() {
            if abort_stderr {
                drain.abort();
            }
            match tokio::time::timeout(Duration::from_secs(2), &mut drain).await {
                Ok(drained) => drained,
                Err(_) => {
                    tracing::debug!(adapter = %self.adapter, pgid = %self.pgid, "a process outside the session's group still holds its stderr; reading stops here");
                    drain.abort();
                    drain.await
                }
            }
        } else {
            Ok(())
        };
        for (action, result) in [
            ("read the session's stdout", stdout),
            ("read the session's stderr", stderr),
        ] {
            if let Err(error) = result {
                if !error.is_cancelled() {
                    return Err(AdapterError::AdapterIo {
                        adapter: self.adapter.clone(),
                        action: action.to_string(),
                        source: std::io::Error::other(error),
                    });
                }
            }
        }
        Ok(())
    }

    /// The OS process-group id of the child tree while still un-reaped.
    pub fn pgid(&self) -> Option<Pid> {
        (!self.is_reaped()).then_some(self.pgid)
    }

    /// A snapshot of the redacted stderr tail collected so far.
    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Ordered termination (`SIGINT`) of descendant groups and the CLI's own group.
    pub async fn interrupt(&mut self) -> Result<()> {
        if self.is_reaped() {
            return Ok(());
        }
        // A CLI that leaves at the interrupt leaves no parent link to a
        // command in a group of its own, so that is closed first.
        self.unclosed = self.close_under().await.err();
        crate::process::group::interrupt_group(self.pgid)
            .map_err(|e| e.into_adapter_error(&self.adapter))
    }

    /// Waits up to `grace` for the process group to exit on its own.
    pub async fn allow_exit(&mut self, grace: Duration) {
        if self.is_reaped() {
            return;
        }
        let mut exit = crate::process::exit::ExitWatch::new(self.pgid);
        if let Ok(Err(error)) = tokio::time::timeout(grace, exit.exited()).await {
            tracing::debug!(adapter = %self.adapter, pgid = %self.pgid, %error, "could not watch the session leave");
        }
    }

    /// Forceful termination of descendant groups, the CLI's own group, and marked processes.
    pub async fn kill(&mut self) -> Result<()> {
        let under = self.close_under().await;
        let own = self.close_group().await;
        let marked = self.close_marked().await;
        let group = self.closed(under, own, marked);
        if let Err(error) = self.child.start_kill() {
            tracing::warn!(adapter = %self.adapter, pgid = %self.pgid, error = %error, "fallback signal to the session leader failed");
        }
        if let Err(error) = self.finish_readers(true).await {
            tracing::warn!(adapter = %self.adapter, pgid = %self.pgid, error = %error, "a reader of the killed session's output failed");
        }
        match self.child.wait().await {
            Ok(status) => {
                self.reaped.store(true, Ordering::Release);
                tracing::debug!(adapter = %self.adapter, pgid = %self.pgid, %status, "session killed");
                group
            }
            Err(e) => {
                tracing::warn!(adapter = %self.adapter, pgid = %self.pgid, error = %e, "failed to collect the killed session's exit");
                group?;
                Err(AdapterError::AdapterIo {
                    adapter: self.adapter.clone(),
                    action: "collect the killed session's exit".to_string(),
                    source: e,
                })
            }
        }
    }

    /// Closes the process tree and collects the child's exit status and redacted stderr tail.
    pub async fn exit(&mut self) -> Result<Option<SessionExit>> {
        // The group dies first, as in `kill`, so nothing can still be
        // writing and no reader can be left holding a pipe open. The
        // stdout reader is then dropped — its stream is exhausted, which
        // is why anyone is asking — while the stderr reader runs to the
        // end of its pipe rather than being cut off.
        let under = self.close_under().await;
        let cleanup = self.force_kill_group().await;
        if cleanup.is_err() {
            self.signal_fallback_after_cleanup();
        }
        let pipes = self.finish_readers(cleanup.is_err()).await;
        let marked = self.close_marked().await;
        self.closed(under, cleanup, marked)?;
        pipes?;
        let status = self.wait_reaped().await?;
        Ok(Some(SessionExit {
            end: end_of(status),
            stderr_tail: self.stderr_tail(),
        }))
    }

    fn signal_fallback_after_cleanup(&mut self) {
        if let Err(error) = self.kill_group_now() {
            tracing::warn!(adapter = %self.adapter, pgid = %self.pgid, error = %error, "fallback signal after group cleanup failed");
        }
        if let Err(error) = self.child.start_kill() {
            tracing::warn!(adapter = %self.adapter, pgid = %self.pgid, error = %error, "fallback signal to the session leader failed");
        }
    }

    async fn wait_reaped(&mut self) -> Result<std::process::ExitStatus> {
        match self.child.wait().await {
            Ok(status) => {
                self.reaped.store(true, Ordering::Release);
                Ok(status)
            }
            Err(e) => {
                tracing::warn!(adapter = %self.adapter, pgid = %self.pgid, error = %e, "failed to collect a dead session's exit");
                Err(AdapterError::AdapterIo {
                    adapter: self.adapter.clone(),
                    action: "collect a dead session's exit".to_string(),
                    source: e,
                })
            }
        }
    }

    /// Takes back what the launch set up for this subprocess.
    pub async fn release(&mut self) -> Result<()> {
        match self.held.take() {
            Some(held) => held.release(),
            None => Ok(()),
        }
    }
}

/// The tokio child's own `kill_on_drop` reaches the leader alone; the
/// group is what must die, whether the session ended or was abandoned.
impl Drop for SubprocessHandle {
    fn drop(&mut self) {
        if !self.is_reaped() {
            crate::process::tree::signal_groups_under_now(self.pgid);
        }
        if let Err(e) = self.kill_group_now() {
            tracing::warn!(adapter = %self.adapter, pgid = %self.pgid, error = %e, "failed to kill a dropped session's process group");
        }
        if !self.swept {
            crate::process::mark::signal_marked_now(&self.mark.marks(self.started));
        }
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
        if let Some(drain) = self.stderr_drain.take() {
            drain.abort();
        }
    }
}
