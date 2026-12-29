//! A private file per confirmed delivery holds the destinations that still need work.
//! Replace it atomically after each receipt. A crash between the server's write and ours
//! reuses the same destination key. Workspace submission returns the existing item, and
//! plain ingestion can find its run by the unique external reference.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::AsyncWriteExt as _;
use yunta_bridge::domain::breakdown::counted;
use yunta_bridge::domain::id::Digest;
use yunta_bridge::protocol::bridges::rule;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::refusal::is_for_later;

use super::{
    tell_in_thread, views, Destination, Picker, Request, SlackInteractionPayload, SlackServerState,
    Told,
};

#[derive(Serialize, Deserialize)]
pub(super) struct Batch {
    pub(super) request: Request,
    pub(super) remaining: VecDeque<Destination>,
    receipts: Vec<String>,
    refused: usize,
}

impl Batch {
    pub(super) fn new(request: Request, targets: Vec<Destination>) -> Self {
        Self {
            request,
            remaining: targets.into(),
            receipts: Vec::new(),
            refused: 0,
        }
    }

    fn report(&self, id: &Digest) -> Told {
        let done = self.receipts.len();
        let total = counted(
            done + self.remaining.len() + self.refused,
            "request",
            "requests",
        );
        if !self.remaining.is_empty() {
            let text =
                format!("Yunta confirms {done} of {total}. You can retry the unfinished requests.");
            return views::button(id, text, "Retry unfinished", views::RETRY);
        }
        if self.refused > 0 {
            return vec![format!(
                "Yunta accepts {done} of {total}. Check your access and workflow in Yunta."
            )]
            .into();
        }
        vec![format!(
            "Yunta accepts {total}. Open Yunta to follow the work."
        )]
        .into()
    }
}

fn storage(error: impl std::fmt::Display) -> ProtocolError {
    tracing::warn!(%error, "cannot read or save a confirmed Slack request");
    ProtocolError::internal("Yunta cannot record this request. Try again.")
}

fn retryable(error: &ProtocolError) -> bool {
    is_for_later(error)
        || error.code == ErrorCode::Internal
        || (error.code == ErrorCode::Conflict && error.rule.as_deref() == Some("policy_changed"))
}

impl Picker {
    fn path(&self, id: &Digest) -> std::path::PathBuf {
        self.directory.join(format!("{}.json", id.hex()))
    }

    async fn read(&self, id: &Digest) -> Result<Batch, ProtocolError> {
        let bytes = fs::read(self.path(id)).await.map_err(storage)?;
        serde_json::from_slice(&bytes).map_err(storage)
    }

    pub(super) async fn save(&self, id: &Digest, batch: &Batch) -> Result<(), ProtocolError> {
        let path = self.path(id);
        let temporary = path.with_extension("tmp");
        let bytes = serde_json::to_vec(batch).map_err(storage)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).await.map_err(storage)?;
        file.write_all(&bytes).await.map_err(storage)?;
        file.sync_all().await.map_err(storage)?;
        drop(file);
        fs::rename(&temporary, path).await.map_err(storage)?;
        #[cfg(unix)]
        fs::File::open(&self.directory)
            .await
            .map_err(storage)?
            .sync_all()
            .await
            .map_err(storage)?;
        Ok(())
    }

    pub(super) async fn retry(
        &self,
        state: &Arc<SlackServerState>,
        id: Digest,
        payload: &SlackInteractionPayload,
    ) {
        if let Ok(batch) = self.read(&id).await {
            if batch.request.matches(payload) {
                self.launch(state, id, true);
            }
        }
    }

    pub(crate) async fn recover(&self, state: &Arc<SlackServerState>) -> Result<(), ProtocolError> {
        let mut dir = fs::DirBuilder::new();
        #[cfg(unix)]
        dir.mode(0o700);
        dir.recursive(true)
            .create(&self.directory)
            .await
            .map_err(storage)?;
        let mut files = fs::read_dir(&self.directory).await.map_err(storage)?;
        while let Some(entry) = files.next_entry().await.map_err(storage)? {
            let name = entry.file_name();
            let Some(hex) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
                continue;
            };
            if let Ok(id) = Digest::parse(format!("sha256:{hex}")) {
                self.launch(state, id, true);
            }
        }
        Ok(())
    }

    /// Slack waits three seconds for a view submission. Let each confirmed delivery run on its
    /// own, with a single writer even if a retry arrives while the first attempt is in flight.
    pub(super) fn launch(&self, state: &Arc<SlackServerState>, id: Digest, recovering: bool) {
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let Some(picker) = &state.picker else { return };
            let key = format!("confirmed/{}", id.hex());
            let attempt = picker.deliver(&state, &id, recovering);
            let result = state.deliveries.handle(&key, attempt).await;
            if let Err(error) = result {
                if error.rule.as_deref() != Some(rule::DELIVERY_SEEN) {
                    return;
                }
            }
            if let Err(error) = fs::remove_file(picker.path(&id)).await {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(%error, "cannot remove a completed Slack request");
                }
            }
        });
    }

    async fn deliver(
        &self,
        state: &SlackServerState,
        id: &Digest,
        recovering: bool,
    ) -> Result<(), ProtocolError> {
        let mut batch = self.read(id).await?;
        let mut later = None;
        let live = if recovering {
            match batch.request.choices(&state.bridge).await {
                Ok(targets) => Some(targets),
                Err(error) if retryable(&error) => {
                    let told = batch.report(id);
                    tell_in_thread(state, batch.request.place, batch.request.user, told);
                    return Err(error);
                }
                Err(_) => Some(BTreeSet::new()),
            }
        } else {
            None
        };
        for _ in 0..batch.remaining.len() {
            let Some(target) = batch.remaining.pop_front() else {
                break;
            };
            if live
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(&target))
            {
                batch.refused += 1;
            } else {
                let result = batch
                    .request
                    .send(&state.bridge, id, &target, recovering)
                    .await;
                match result {
                    Ok(receipt) => batch.receipts.push(receipt),
                    Err(error) if retryable(&error) => {
                        batch.remaining.push_back(target);
                        later = Some(error);
                    }
                    Err(_) => batch.refused += 1,
                }
            }
            self.save(id, &batch).await?;
        }
        let told = batch.report(id);
        tell_in_thread(state, batch.request.place, batch.request.user, told);
        later.map_or(Ok(()), Err)
    }
}
