//! Forge port abstraction for pull requests, external gate polling, and test doubles.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error returned by a [`ForgePort`] implementation.
#[derive(Debug, Error)]
pub enum ForgeError {
    #[error("forge pull request #{number} not found")]
    NotFound { number: u64 },
    #[error("forge authentication refused: {0}")]
    AuthRefused(String),
    #[error("forge transport error: {0}")]
    Transport(String),
}

/// Review and lifecycle state of a pull request queried by `external` gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Approved,
    ChangesRequested,
    Merged,
    Closed,
}

impl PullRequestState {
    /// Maps a forge PR state to the option name expected by an `external: pull_request` gate.
    pub fn gate_option_name(self) -> Option<&'static str> {
        match self {
            Self::Open => None,
            Self::Approved => Some("approved"),
            Self::ChangesRequested => Some("changes_requested"),
            Self::Merged => Some("merged"),
            Self::Closed => Some("closed"),
        }
    }
}

/// Request to create or update a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestSpec {
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// Stored metadata for an open or completed pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestRecord {
    pub number: u64,
    pub url: String,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: String,
    pub title: String,
    pub body: String,
    pub state: PullRequestState,
    pub draft: bool,
}

/// Signed commit verification status published by a Yunta team server (for example `yunta/verified`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitCheckSpec {
    pub sha: String,
    pub context: String,
    pub state: String,
    pub description: String,
    pub workflow_digest: String,
    pub receipt_digest: String,
}

/// Synchronous object-safe forge port implemented by real forge adapters and test doubles.
pub trait ForgePort: Send + Sync {
    fn open_pull_request(
        &self,
        spec: &PullRequestSpec,
        head_sha: &str,
    ) -> Result<PullRequestRecord, ForgeError>;

    fn update_pull_request(
        &self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<PullRequestRecord, ForgeError>;

    fn get_pull_request(&self, number: u64) -> Result<PullRequestRecord, ForgeError>;

    fn post_comment(&self, number: u64, body: &str) -> Result<(), ForgeError>;

    fn publish_commit_check(&self, number: u64, spec: &CommitCheckSpec) -> Result<(), ForgeError>;
}

/// In-memory [`ForgePort`] double for deterministic engine, external-gate, and parity tests.
#[derive(Debug, Default, Clone)]
pub struct InMemoryForge {
    inner: Arc<Mutex<InMemoryForgeState>>,
}

#[derive(Debug, Default)]
struct InMemoryForgeState {
    next_number: u64,
    prs: BTreeMap<u64, PullRequestRecord>,
    comments: BTreeMap<u64, Vec<String>>,
    checks: BTreeMap<u64, Vec<CommitCheckSpec>>,
}

impl InMemoryForge {
    /// Creates an empty [`InMemoryForge`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Transitions pull request `#number` to `state` (used by tests to simulate reviews/merges).
    pub fn set_state(&self, number: u64, state: PullRequestState) -> Result<(), ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let pr = guard
            .prs
            .get_mut(&number)
            .ok_or(ForgeError::NotFound { number })?;
        pr.state = state;
        Ok(())
    }

    /// Returns all comments posted on pull request `#number`.
    pub fn comments_for(&self, number: u64) -> Vec<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.comments.get(&number).cloned())
            .unwrap_or_default()
    }

    /// Returns all commit status checks published on pull request `#number`.
    pub fn checks_for(&self, number: u64) -> Vec<CommitCheckSpec> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.checks.get(&number).cloned())
            .unwrap_or_default()
    }
}

impl ForgePort for InMemoryForge {
    fn open_pull_request(
        &self,
        spec: &PullRequestSpec,
        head_sha: &str,
    ) -> Result<PullRequestRecord, ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        guard.next_number = guard.next_number.saturating_add(1);
        let number = guard.next_number;
        let rec = PullRequestRecord {
            number,
            url: format!("https://example.invalid/org/repo/pull/{number}"),
            head_branch: spec.head_branch.clone(),
            base_branch: spec.base_branch.clone(),
            head_sha: head_sha.to_string(),
            title: spec.title.clone(),
            body: spec.body.clone(),
            state: PullRequestState::Open,
            draft: spec.draft,
        };
        guard.prs.insert(number, rec.clone());
        Ok(rec)
    }

    fn update_pull_request(
        &self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<PullRequestRecord, ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let pr = guard
            .prs
            .get_mut(&number)
            .ok_or(ForgeError::NotFound { number })?;
        if let Some(t) = title {
            pr.title = t.to_string();
        }
        if let Some(b) = body {
            pr.body = b.to_string();
        }
        if let Some(s) = head_sha {
            pr.head_sha = s.to_string();
        }
        Ok(pr.clone())
    }

    fn get_pull_request(&self, number: u64) -> Result<PullRequestRecord, ForgeError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        guard
            .prs
            .get(&number)
            .cloned()
            .ok_or(ForgeError::NotFound { number })
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        if !guard.prs.contains_key(&number) {
            return Err(ForgeError::NotFound { number });
        }
        guard
            .comments
            .entry(number)
            .or_default()
            .push(body.to_string());
        Ok(())
    }

    fn publish_commit_check(&self, number: u64, spec: &CommitCheckSpec) -> Result<(), ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        if !guard.prs.contains_key(&number) {
            return Err(ForgeError::NotFound { number });
        }
        guard.checks.entry(number).or_default().push(spec.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_forge_tracks_pr_lifecycle_and_gate_options() {
        let forge = InMemoryForge::new();
        let pr = forge
            .open_pull_request(
                &PullRequestSpec {
                    head_branch: "yunta/fix".into(),
                    base_branch: "main".into(),
                    title: "Fix bug".into(),
                    body: "Receipt".into(),
                    draft: false,
                },
                "abc123",
            )
            .unwrap();
        assert_eq!(pr.number, 1);
        assert_eq!(pr.state.gate_option_name(), None);

        forge.set_state(1, PullRequestState::Approved).unwrap();
        assert_eq!(
            forge.get_pull_request(1).unwrap().state.gate_option_name(),
            Some("approved")
        );
        forge.post_comment(1, "looks good").unwrap();
        assert_eq!(forge.comments_for(1), vec!["looks good"]);
    }
}
