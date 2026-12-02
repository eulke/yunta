//! What a mock has claimed and how far it has numbered its sessions, as one
//! state, so that every write of the ledger carries both.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use yunta_core::durable::{self, Durability};
use yunta_core::{AdapterError, SessionId};

use super::error::FixtureError;
use super::{ID, MOCK_SESSION_PREFIX};

pub(super) struct Claims {
    /// One flag per fixture script — `true` once a session's Turn 1 claimed it.
    consumed: Vec<bool>,
    /// Sessions opened via `open_session`/`resume_session` whose Turn 1 has
    /// not yet claimed a specific script.
    unclaimed_reservations: usize,
    /// The number the next fresh session id takes. Every mock counts from one,
    /// so a fixture's ids never depend on what else ran in the process.
    next_session: u64,
    /// The file the ledger is written to, when the caller keeps one. Without
    /// it nothing is written.
    file: Option<PathBuf>,
}

/// The ledger file: the scripts claimed, and the number the next session takes.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    claimed: Vec<usize>,
    next_session: u64,
}

impl Claims {
    /// Nothing claimed and nothing kept: the state of a mock built without a
    /// ledger.
    pub(super) fn fresh(scripts: usize) -> Self {
        Self {
            consumed: vec![false; scripts],
            unclaimed_reservations: 0,
            next_session: 1,
            file: None,
        }
    }

    /// The state a ledger file records, or a fresh one when the file is
    /// missing. A file that cannot be read, is not a ledger, or claims a
    /// script the fixture does not hold is refused.
    pub(super) fn kept(path: PathBuf, scripts: usize) -> Result<Self, FixtureError> {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    file: Some(path),
                    ..Self::fresh(scripts)
                });
            }
            Err(source) => return Err(refused(&path, format!("it cannot be read: {source}"))),
        };
        let ledger: Ledger = serde_json::from_slice(&bytes)
            .map_err(|source| refused(&path, format!("it is not a claims ledger: {source}")))?;
        let mut consumed = vec![false; scripts];
        for index in ledger.claimed {
            let Some(claimed) = consumed.get_mut(index) else {
                return Err(refused(
                    &path,
                    format!("it claims script {index}, which the fixture does not hold"),
                ));
            };
            *claimed = true;
        }
        if ledger.next_session == 0 {
            return Err(refused(
                &path,
                "it numbers its next session from zero".to_string(),
            ));
        }
        Ok(Self {
            consumed,
            unclaimed_reservations: 0,
            next_session: ledger.next_session,
            file: Some(path),
        })
    }

    /// The flags of the scripts claimed so far, one per fixture script.
    pub(super) fn consumed(&self) -> &[bool] {
        &self.consumed
    }

    /// Reserves a session slot at `open_session`/`resume_session` and mints
    /// its `SessionId`.
    pub(super) fn reserve(
        &mut self,
        resume_as: Option<SessionId>,
    ) -> Result<SessionId, AdapterError> {
        let used = self.consumed.iter().filter(|&&c| c).count() + self.unclaimed_reservations;
        if used >= self.consumed.len() {
            return Err(AdapterError::Adapter {
                adapter: ID.clone(),
                message: format!(
                    "fixture exhausted: {}, none left unconsumed; add a session to the fixture \
                     for every session the run opens",
                    surco::text::counted(self.consumed.len(), "scripted session"),
                ),
            });
        }
        let session_id = match resume_as {
            Some(session_id) => session_id,
            None => {
                let id = fresh_id(self.next_session)?;
                self.next_session += 1;
                id
            }
        };
        self.unclaimed_reservations += 1;
        Ok(session_id)
    }

    pub(super) fn cancel_reservation(&mut self) {
        self.unclaimed_reservations = self.unclaimed_reservations.saturating_sub(1);
    }

    /// Claims script `index` for an already-reserved session on Turn 1 and
    /// persists the ledger.
    pub(super) fn claim(&mut self, index: usize) -> Result<(), AdapterError> {
        let mut consumed = self.consumed.clone();
        if let Some(claimed) = consumed.get_mut(index) {
            *claimed = true;
        }
        self.persist(&consumed, self.next_session)?;
        self.consumed = consumed;
        self.unclaimed_reservations = self.unclaimed_reservations.saturating_sub(1);
        Ok(())
    }

    /// Writes the whole ledger for `consumed` and `next_session`, when a file
    /// is kept. Nothing is written otherwise.
    fn persist(&self, consumed: &[bool], next_session: u64) -> Result<(), AdapterError> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let ledger = Ledger {
            claimed: claimed_indices(consumed),
            next_session,
        };
        // blocking: the ledger is one small file, and its write is what makes
        // the change it records; it runs under the claims lock, which keeps
        // two writes in the order their changes were made.
        let written = serde_json::to_vec_pretty(&ledger)
            .map_err(|source| io::Error::new(io::ErrorKind::InvalidData, source))
            .and_then(|bytes| durable::replace(file, &bytes, Durability::Atomic));
        written.map_err(|source| AdapterError::AdapterIo {
            adapter: ID.clone(),
            action: format!("write its claims file {}", file.display()),
            source,
        })
    }
}

/// The indices of the scripts `consumed` flags as claimed, in fixture order.
fn claimed_indices(consumed: &[bool]) -> Vec<usize> {
    consumed
        .iter()
        .enumerate()
        .filter_map(|(index, claimed)| claimed.then_some(index))
        .collect()
}

/// The id of a fresh session, numbered `number`.
fn fresh_id(number: u64) -> Result<SessionId, AdapterError> {
    SessionId::try_from(format!("{MOCK_SESSION_PREFIX}{number}")).map_err(|error| {
        AdapterError::Adapter {
            adapter: ID.clone(),
            message: error.to_string(),
        }
    })
}

/// A claims file refused for `reason`, named by its path.
fn refused(path: &Path, reason: String) -> FixtureError {
    FixtureError::Claims {
        path: path.to_path_buf(),
        reason,
    }
}
