//! Forge port abstraction for pull requests, external gate polling, and test doubles.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use yunta_domain::id::{BridgeName, Timestamp};
use yunta_domain::pull_request::{PullRequestFacts, PullRequestSettings, ReviewState};

/// Error returned by a [`ForgePort`] implementation.
#[derive(Debug, Error)]
pub enum ForgeError {
    #[error("forge pull request #{number} not found")]
    NotFound { number: u64 },
    #[error("forge authentication refused: {0}")]
    AuthRefused(String),
    #[error("forge conflict: {0}")]
    Conflict(String),
    #[error("forge transport error: {0}")]
    Transport(String),
}

/// Review and lifecycle state of a pull request queried by `external` gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Approved,
    ChangesRequested,
    Merged,
    Closed,
}

impl PullRequestState {
    /// The state as the log and the view of a run name it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    /// The option of an `external: pull_request` gate this state answers. An open pull request
    /// answers none.
    pub fn gate_option_name(self) -> Option<&'static str> {
        (self != Self::Open).then(|| self.name())
    }
}

/// Request to create or update a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestSpec {
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// Stored metadata for an open or completed pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
    /// Commit SHA explicitly approved by the latest qualifying human review, when known.
    #[serde(default)]
    pub approved_head_sha: Option<String>,
    /// Login of the human reviewer who approved `approved_head_sha`, when known.
    #[serde(default)]
    pub approved_by: Option<String>,
    /// True when the PR head branch lives in a fork repository distinct from the base repository.
    #[serde(default)]
    pub is_fork: bool,
    /// Authoritative merge commit SHA reported by the forge once merged (distinct from `head_sha`
    /// under squash, rebase, or merge-commit strategies).
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
}

/// Signed commit verification status published by a Yunta team server (for example `yunta/verified`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommitCheckSpec {
    pub sha: String,
    pub context: String,
    pub state: String,
    pub description: String,
    pub workflow_digest: String,
    pub receipt_digest: String,
}

/// The ambient Git credentials and allowed hosts of a trusted connector.
/// Credentials never cross the connector program protocol.
pub struct GitCredentials {
    pub token: Option<String>,
    pub hosts: Vec<String>,
}

/// The identity recorded at publication. A matching number alone cannot guard a write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestTarget {
    pub number: u64,
    pub url: String,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: String,
}

impl From<&yunta_domain::fold::PublishedPullRequest> for PullRequestTarget {
    fn from(pr: &yunta_domain::fold::PublishedPullRequest) -> Self {
        Self {
            number: pr.number,
            url: pr.url.clone(),
            head_branch: pr.head_branch.clone(),
            base_branch: pr.base_branch.clone(),
            head_sha: pr.head_sha.clone(),
        }
    }
}

impl PullRequestTarget {
    /// Reject a fork, another repository, a retargeted branch or a newer commit.
    pub fn check(&self, record: &PullRequestRecord) -> Result<(), ForgeError> {
        if record.is_fork
            || self.number != record.number
            || self.url != record.url
            || self.head_branch != record.head_branch
            || self.base_branch != record.base_branch
            || self.head_sha.is_empty()
            || self.head_sha != record.head_sha
        {
            return Err(ForgeError::Conflict(
                "the pull request no longer matches the published revision".into(),
            ));
        }
        Ok(())
    }

    /// A connector rechecks the target before applying a change.
    pub fn check_open(&self, record: &PullRequestRecord) -> Result<(), ForgeError> {
        self.check(record)?;
        if matches!(
            record.state,
            PullRequestState::Merged | PullRequestState::Closed
        ) {
            return Err(ForgeError::Conflict(
                "the pull request is no longer open".into(),
            ));
        }
        Ok(())
    }
}

/// Details that a gate needs in addition to the pull request's identity and lifecycle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestNeeds {
    pub ci: bool,
    pub reviews: bool,
    pub threads: bool,
    pub mergeability: bool,
    pub auto_merge: bool,
    pub queue: bool,
    pub comments_since: Option<Timestamp>,
}

/// A single read at a known revision. Only the facts enter the run's event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestObservation {
    pub record: PullRequestRecord,
    pub facts: PullRequestFacts,
}

/// Synchronous object-safe forge port implemented by real forge adapters and test doubles.
pub trait ForgePort: Send + Sync {
    /// The installed program and repository selected by the host. Only this binding
    /// can receive notifications from a managed repository listener.
    fn connector(&self) -> Option<(&BridgeName, &str)> {
        None
    }

    /// Trusted configuration selects which connector may provide ambient Git credentials.
    fn git_credentials(&self, _trusted_kind: &str) -> Option<GitCredentials> {
        None
    }

    /// Reads the requested evidence without interpreting workflow conditions.
    fn observe_pull_request(
        &self,
        _number: u64,
        _needs: PullRequestNeeds,
    ) -> Result<PullRequestObservation, ForgeError> {
        Err(ForgeError::Conflict(
            "this connector cannot observe pull request signals".into(),
        ))
    }

    /// Converges on the desired settings and confirms them against the same revision.
    fn reconcile_pull_request(
        &self,
        _target: &PullRequestTarget,
        _settings: PullRequestSettings,
    ) -> Result<PullRequestObservation, ForgeError> {
        Err(ForgeError::Conflict(
            "this connector cannot change pull request settings".into(),
        ))
    }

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

    /// Resolves the repository's default base branch (for example `main` or `master`).
    fn default_branch(&self) -> Result<String, ForgeError> {
        Ok("main".to_string())
    }

    /// Gracefully stops any background forge worker thread.
    ///
    /// Callers on async runtimes should invoke this inside `spawn_blocking` during shutdown.
    fn shutdown_blocking(&self) {}

    /// Updates the PR branch against `target_branch` via the forge API and returns the new synced head SHA.
    fn sync_pr_branch(&self, number: u64, _target_branch: &str) -> Result<String, ForgeError> {
        let pr = self.get_pull_request(number)?;
        Ok(pr.head_sha)
    }

    /// Merges pull request `#number` via the forge PR API strictly checking `expected_head_sha`
    /// (never executing a direct push to the target branch). Returns the resulting merge commit SHA.
    fn merge_pull_request_strict(
        &self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        let pr = self.get_pull_request(number)?;
        if pr.head_sha != expected_head_sha {
            return Err(ForgeError::Conflict(format!(
                "PR #{number} head `{}` does not match expected `{expected_head_sha}`",
                pr.head_sha
            )));
        }
        Ok(format!("merge-{number}-{expected_head_sha}"))
    }

    /// True only for in-memory test doubles whose `sync_pr_branch` synthesizes non-Git SHAs.
    fn uses_synthetic_sync_shas(&self) -> bool {
        false
    }
}

/// Factory constructing a project-scoped [`ForgePort`] for a given repository root.
pub trait ForgeFactory: Send + Sync {
    /// The registered project owns its grants. Several projects can share a folder.
    fn build_for_project(&self, project: &str, project_root: &Path) -> Arc<dyn ForgePort>;
}

/// [`ForgeFactory`] always returning the same pre-built [`ForgePort`] instance
/// (used by tests and single-forge embeddings).
#[derive(Clone)]
pub struct StaticForgeFactory {
    forge: Arc<dyn ForgePort>,
}

impl StaticForgeFactory {
    /// Wraps `forge` so every project root resolves to `forge`.
    #[must_use]
    pub fn new(forge: Arc<dyn ForgePort>) -> Self {
        Self { forge }
    }
}

impl ForgeFactory for StaticForgeFactory {
    fn build_for_project(&self, _project: &str, _project_root: &Path) -> Arc<dyn ForgePort> {
        Arc::clone(&self.forge)
    }
}

/// Production fallback [`ForgePort`] used when no forge credentials or repository are configured.
///
/// Refuses forge operations with an explicit remediation message instead of faking pull requests
/// in memory.
#[derive(Debug, Default, Clone)]
pub struct UnconfiguredForge {
    reason: String,
    credentials: Option<fn(&str) -> Option<GitCredentials>>,
}

impl UnconfiguredForge {
    /// Creates an [`UnconfiguredForge`] with an actionable remediation message.
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            credentials: None,
        }
    }

    /// Git authentication can work before a project has a pull request repository.
    #[must_use]
    pub fn with_git_credentials(mut self, credentials: fn(&str) -> Option<GitCredentials>) -> Self {
        self.credentials = Some(credentials);
        self
    }

    fn err(&self) -> ForgeError {
        ForgeError::Transport(self.reason.clone())
    }
}

impl ForgePort for UnconfiguredForge {
    fn git_credentials(&self, kind: &str) -> Option<GitCredentials> {
        self.credentials?(kind)
    }

    fn open_pull_request(
        &self,
        _spec: &PullRequestSpec,
        _head_sha: &str,
    ) -> Result<PullRequestRecord, ForgeError> {
        Err(self.err())
    }

    fn update_pull_request(
        &self,
        _number: u64,
        _title: Option<&str>,
        _body: Option<&str>,
        _head_sha: Option<&str>,
    ) -> Result<PullRequestRecord, ForgeError> {
        Err(self.err())
    }

    fn get_pull_request(&self, _number: u64) -> Result<PullRequestRecord, ForgeError> {
        Err(self.err())
    }

    fn post_comment(&self, _number: u64, _body: &str) -> Result<(), ForgeError> {
        Err(self.err())
    }

    fn publish_commit_check(
        &self,
        _number: u64,
        _spec: &CommitCheckSpec,
    ) -> Result<(), ForgeError> {
        Err(self.err())
    }

    fn default_branch(&self) -> Result<String, ForgeError> {
        Err(self.err())
    }

    fn sync_pr_branch(&self, _number: u64, _target_branch: &str) -> Result<String, ForgeError> {
        Err(self.err())
    }

    fn merge_pull_request_strict(
        &self,
        _number: u64,
        _expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        Err(self.err())
    }
}

/// In-memory [`ForgePort`] double for deterministic engine, external-gate, and parity tests.
#[derive(Debug, Default, Clone)]
pub struct InMemoryForge {
    inner: Arc<Mutex<InMemoryForgeState>>,
}

#[derive(Debug, Default)]
struct InMemoryForgeState {
    next_number: u64,
    sync_seq: u64,
    direct_push_count: u64,
    default_branch: Option<String>,
    repository_url: Option<String>,
    branch_heads: BTreeMap<String, String>,
    pr_synced_base: BTreeMap<u64, String>,
    prs: BTreeMap<u64, PullRequestRecord>,
    observations: BTreeMap<u64, PullRequestFacts>,
    get_calls: BTreeMap<u64, u64>,
    comments: BTreeMap<u64, Vec<String>>,
    checks: BTreeMap<u64, Vec<CommitCheckSpec>>,
    next_get_transport_err: BTreeMap<u64, String>,
    next_merge_after_commit_transport_err: BTreeMap<u64, String>,
}

impl InMemoryForge {
    /// Creates an empty [`InMemoryForge`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures the repository default branch reported by [`ForgePort::default_branch`].
    pub fn set_default_branch(&self, branch: impl Into<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.default_branch = Some(branch.into());
        }
    }

    /// Sets the web address of the repository this double opens its pull requests on, such as
    /// `https://forge.example/acme/app`.
    pub fn set_repository_url(&self, url: impl Into<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.repository_url = Some(url.into());
        }
    }

    /// Supplies observations for one revision. Later pushes never inherit its evidence.
    pub fn set_facts(&self, number: u64, facts: PullRequestFacts) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.observations.insert(number, facts);
        }
    }

    /// Seeds a pull request record directly under `record.number` for deterministic bridge/sync tests.
    pub fn seed_pull_request(&self, record: PullRequestRecord) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.next_number = guard.next_number.max(record.number);
            guard.prs.insert(record.number, record);
        }
    }

    /// Number of times `get_pull_request(number)` has been invoked on this double.
    pub fn get_pull_request_calls(&self, number: u64) -> u64 {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.get_calls.get(&number).copied())
            .unwrap_or(0)
    }

    /// Transitions pull request `#number` to `state` (used by tests to simulate reviews/merges).
    /// When transitioning to `Approved`, records `approved_head_sha = Some(pr.head_sha)`.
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
        if state == PullRequestState::Approved {
            pr.approved_head_sha = Some(pr.head_sha.clone());
            if pr.approved_by.is_none() {
                pr.approved_by = Some("in-memory-reviewer".to_string());
            }
        } else if state == PullRequestState::ChangesRequested {
            pr.approved_head_sha = None;
            pr.approved_by = None;
        } else if state == PullRequestState::Merged && pr.merge_commit_sha.is_none() {
            pr.merge_commit_sha = Some(format!("merge-pr{number}-{}", pr.head_sha));
        }
        Ok(())
    }

    /// Transitions pull request `#number` to `Approved` with an explicit reviewer login (or `None`
    /// to test unidentified/bot approvals failing closed).
    pub fn approve_with_reviewer(
        &self,
        number: u64,
        approved_by: Option<String>,
    ) -> Result<(), ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let pr = guard
            .prs
            .get_mut(&number)
            .ok_or(ForgeError::NotFound { number })?;
        pr.state = PullRequestState::Approved;
        pr.approved_head_sha = Some(pr.head_sha.clone());
        pr.approved_by = approved_by;
        Ok(())
    }

    /// Marks whether pull request `#number` originates from a cross-repository fork.
    pub fn set_is_fork(&self, number: u64, is_fork: bool) -> Result<(), ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let pr = guard
            .prs
            .get_mut(&number)
            .ok_or(ForgeError::NotFound { number })?;
        pr.is_fork = is_fork;
        Ok(())
    }

    /// Retargets pull request `#number` to a different base branch (used by tests to simulate
    /// post-enqueue PR base retargeting).
    pub fn set_base_branch(
        &self,
        number: u64,
        base_branch: impl Into<String>,
    ) -> Result<(), ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let pr = guard
            .prs
            .get_mut(&number)
            .ok_or(ForgeError::NotFound { number })?;
        pr.base_branch = base_branch.into();
        Ok(())
    }

    /// Overrides the recorded `merge_commit_sha` on pull request `#number`.
    pub fn set_merge_commit_sha(
        &self,
        number: u64,
        merge_commit_sha: Option<String>,
    ) -> Result<(), ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let pr = guard
            .prs
            .get_mut(&number)
            .ok_or(ForgeError::NotFound { number })?;
        pr.merge_commit_sha = merge_commit_sha;
        Ok(())
    }

    /// Causes the next `get_pull_request(number)` call to return `ForgeError::Transport`.
    pub fn fail_next_get_pr_with_transport(&self, number: u64, msg: impl Into<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.next_get_transport_err.insert(number, msg.into());
        }
    }

    /// Causes the next `merge_pull_request_strict(number, ..)` call to commit the merge on the
    /// forge and then return `ForgeError::Transport`, simulating an ambiguous merge timeout.
    pub fn fail_next_merge_after_commit_with_transport(&self, number: u64, msg: impl Into<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard
                .next_merge_after_commit_transport_err
                .insert(number, msg.into());
        }
    }

    /// Sets `approved_head_sha` directly (used by tests to simulate stale approval on an older SHA).
    pub fn set_approved_head_sha(
        &self,
        number: u64,
        approved_head_sha: Option<String>,
    ) -> Result<(), ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let pr = guard
            .prs
            .get_mut(&number)
            .ok_or(ForgeError::NotFound { number })?;
        pr.approved_head_sha = approved_head_sha;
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

    /// Returns the recorded head SHA of a protected target branch (e.g. `main`).
    pub fn branch_head(&self, branch: &str) -> String {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.branch_heads.get(branch).cloned())
            .unwrap_or_else(|| format!("base-{branch}-0"))
    }

    /// Number of direct pushes attempted against protected branches (always `0` in PR-only mode).
    pub fn direct_push_count(&self) -> u64 {
        self.inner.lock().map(|g| g.direct_push_count).unwrap_or(0)
    }
}

impl InMemoryForgeState {
    fn observation(&self, record: PullRequestRecord) -> PullRequestObservation {
        let mut facts = self
            .observations
            .get(&record.number)
            .filter(|f| f.head_sha == record.head_sha)
            .cloned()
            .unwrap_or_else(|| PullRequestFacts {
                head_sha: record.head_sha.clone(),
                ..Default::default()
            });
        facts.draft = Some(record.draft);
        match record.state {
            PullRequestState::Approved => {
                facts.review = record
                    .approved_head_sha
                    .as_ref()
                    .zip(record.approved_by.as_ref())
                    .map(|(sha, by)| ReviewState::Approved {
                        head_sha: sha.clone(),
                        by: by.clone(),
                    });
            }
            PullRequestState::ChangesRequested => {
                facts.review = Some(ReviewState::ChangesRequested)
            }
            _ => {}
        }
        PullRequestObservation { record, facts }
    }
}

impl ForgePort for InMemoryForge {
    fn observe_pull_request(
        &self,
        number: u64,
        needs: PullRequestNeeds,
    ) -> Result<PullRequestObservation, ForgeError> {
        let record = self.get_pull_request(number)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".into()))?;
        let mut seen = guard.observation(record);
        seen.facts.comments.retain(|comment| {
            needs
                .comments_since
                .is_some_and(|at| comment.created_at >= at)
        });
        Ok(seen)
    }

    fn reconcile_pull_request(
        &self,
        target: &PullRequestTarget,
        settings: PullRequestSettings,
    ) -> Result<PullRequestObservation, ForgeError> {
        settings.validate().map_err(ForgeError::Conflict)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".into()))?;
        let number = target.number;
        let record = guard
            .prs
            .get(&number)
            .ok_or(ForgeError::NotFound { number })?;
        target.check_open(record)?;
        let mut observed = guard.observation(record.clone());
        let facts = &mut observed.facts;
        if let Some(draft) = settings.draft {
            observed.record.draft = draft;
            facts.draft = Some(draft);
        }
        facts.wip = settings.wip.or(facts.wip);
        facts.auto_merge = settings.auto_merge.or(facts.auto_merge);
        facts.queued = settings.queued.or(facts.queued);
        if settings.auto_merge == Some(true) && (observed.record.draft || facts.wip == Some(true)) {
            return Err(ForgeError::Conflict(
                "the pull request is not ready for automatic merge".into(),
            ));
        }
        guard.prs.insert(number, observed.record.clone());
        guard.observations.insert(number, facts.clone());
        Ok(observed)
    }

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
        let repository = guard
            .repository_url
            .as_deref()
            .unwrap_or("https://example.invalid/org/repo");
        let rec = PullRequestRecord {
            number,
            url: format!("{repository}/pull/{number}"),
            head_branch: spec.head_branch.clone(),
            base_branch: spec.base_branch.clone(),
            head_sha: head_sha.to_string(),
            title: spec.title.clone(),
            body: spec.body.clone(),
            state: PullRequestState::Open,
            draft: spec.draft,
            approved_head_sha: None,
            approved_by: None,
            is_fork: false,
            merge_commit_sha: None,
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
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        *guard.get_calls.entry(number).or_insert(0) += 1;
        if let Some(err_msg) = guard.next_get_transport_err.remove(&number) {
            return Err(ForgeError::Transport(err_msg));
        }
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
        let entries = guard.checks.entry(number).or_default();
        if let Some(existing) = entries
            .iter_mut()
            .find(|c| c.sha == spec.sha && c.context == spec.context)
        {
            *existing = spec.clone();
        } else {
            entries.push(spec.clone());
        }
        Ok(())
    }

    fn default_branch(&self) -> Result<String, ForgeError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        Ok(guard
            .default_branch
            .clone()
            .unwrap_or_else(|| "main".to_string()))
    }

    fn sync_pr_branch(&self, number: u64, target_branch: &str) -> Result<String, ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let target_head = guard
            .branch_heads
            .entry(target_branch.to_string())
            .or_insert_with(|| format!("base-{target_branch}-0"))
            .clone();
        if guard.pr_synced_base.get(&number) == Some(&target_head) {
            let pr = guard
                .prs
                .get(&number)
                .ok_or(ForgeError::NotFound { number })?;
            return Ok(pr.head_sha.clone());
        }
        guard.sync_seq = guard.sync_seq.saturating_add(1);
        let seq = guard.sync_seq;
        let pr = guard
            .prs
            .get_mut(&number)
            .ok_or(ForgeError::NotFound { number })?;
        let synced_sha = format!("sync-pr{number}-s{seq}-{target_head}");
        pr.head_sha = synced_sha.clone();
        guard.pr_synced_base.insert(number, target_head);
        Ok(synced_sha)
    }

    fn merge_pull_request_strict(
        &self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ForgeError::Transport("poisoned lock".to_string()))?;
        let pr = guard
            .prs
            .get(&number)
            .cloned()
            .ok_or(ForgeError::NotFound { number })?;
        if pr.head_sha != expected_head_sha {
            return Err(ForgeError::Conflict(format!(
                "PR #{number} head `{}` changed from expected `{expected_head_sha}`",
                pr.head_sha
            )));
        }
        let target_head = guard
            .branch_heads
            .entry(pr.base_branch.clone())
            .or_insert_with(|| format!("base-{}-0", pr.base_branch))
            .clone();
        if let Some(synced_base) = guard.pr_synced_base.get(&number) {
            if synced_base != &target_head {
                return Err(ForgeError::Conflict(format!(
                    "target branch `{}` moved from `{synced_base}` to `{target_head}` (strict up-to-date check)",
                    pr.base_branch
                )));
            }
        }
        let merge_sha = format!("merge-pr{number}-{expected_head_sha}");
        if let Some(slot) = guard.prs.get_mut(&number) {
            slot.state = PullRequestState::Merged;
            slot.merge_commit_sha = Some(merge_sha.clone());
        }
        guard
            .branch_heads
            .insert(pr.base_branch.clone(), merge_sha.clone());
        if let Some(err_msg) = guard.next_merge_after_commit_transport_err.remove(&number) {
            return Err(ForgeError::Transport(err_msg));
        }
        Ok(merge_sha)
    }

    fn uses_synthetic_sync_shas(&self) -> bool {
        true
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
