//! Observer traits abstracting a task cycle's audit log, process registry,
//! and command output store from the full run context.

use tokio_util::sync::CancellationToken;
use yunta_core::events::EventPayload;
use yunta_storage::StorageError;

/// What a task cycle needs from its surrounding run,
/// abstracted so `run_task` stays callable without a full run context
/// (its own integration tests): append what the cycle observes — each
/// session's audit events, and each check the moment it runs — and
/// expose the process registry for pgid bookkeeping. `RunCtx` is the one
/// real implementor.
#[async_trait::async_trait]
pub trait SessionObserver: KeepsOutput {
    /// Appends one event to the run's log and returns the sequence
    /// number the log gave it. The storage cause travels back on failure
    /// so the cycle fails the node rather than dropping the event — a
    /// lost event thins the trail `status`, replay and a task session's
    /// own tools read.
    async fn record(
        &self,
        node_id: &yunta_core::NodeId,
        payload: EventPayload,
    ) -> Result<yunta_core::Seq, StorageError>;
    /// Every write these sessions were refused, in the order the log holds
    /// them: what an attempt reads its refusals from.
    async fn refused_writes(
        &self,
        sessions: &[yunta_core::SessionId],
    ) -> Result<Vec<yunta_core::events::ToolTarget>, StorageError>;
    fn process_registry(&self) -> Option<&crate::process_registry::ProcessRegistry>;
    /// Waits until the host the run works on has stayed awake a while
    /// since it last slept — `false` when `cancel` fired first. An
    /// observer that watches no host answers at once.
    async fn host_settled(&self, _cancel: &CancellationToken) -> Result<bool, StorageError> {
        Ok(true)
    }
    /// The run's reading of the time the host has been awake — what a
    /// wait that must not count the host's sleep measures itself by.
    fn awake(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
    /// What the shell had for the variables adapters reach their service
    /// by, which every session's CLI inherits. Default: nothing captured.
    fn shell_service(&self) -> Option<&std::collections::BTreeMap<String, String>> {
        None
    }
    /// Hands over what a session of `node_id` said, already redacted, once
    /// its note's digest is on the log. Never waits and never fails: words
    /// are not evidence. Default: an observer that keeps no run's voices
    /// ignores them.
    fn said(&self, _node_id: &yunta_core::NodeId, _spoken: crate::said::Spoken) {}
}

/// Where a run keeps what its commands printed: every object it holds,
/// with the run's secrets taken out. What a check's commands print is the
/// run's, never the terminal's.
#[async_trait::async_trait]
pub trait KeepsOutput: Sync {
    /// Keeps `output` and answers the hash it is named by.
    async fn keep_output(
        &self,
        output: &crate::process::CommandOutput,
    ) -> std::io::Result<yunta_core::ContentHash>;

    /// What was kept under `hash` — `None` when it cannot be read.
    async fn kept_output(&self, hash: &yunta_core::ContentHash) -> Option<Vec<u8>>;
}
