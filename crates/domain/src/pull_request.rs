//! A pull request gate evaluates one observation. Missing evidence satisfies neither
//! side of a condition. The connector reports facts and the workflow chooses a route.

use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::id::Timestamp;

macro_rules! signals {
    ($($signal:ident => ($name:literal, $label:literal)),+ $(,)?) => {
        /// One condition on the revision the run published.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
        pub enum PullRequestSignal {
            $(#[serde(rename = $name)] $signal),+
        }

        impl PullRequestSignal {
            /// Editors present the same choices as the workflow parser.
            pub const ALL: &'static [Self] = &[$(Self::$signal),+];

            /// The spelling a workflow uses.
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$signal => $name),+ }
            }

            /// What a run waits for, as a clause following “until”.
            pub const fn label(&self) -> &'static str {
                match self { $(Self::$signal => $label),+ }
            }
        }

        impl FromStr for PullRequestSignal {
            type Err = String;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::ALL.iter().copied().find(|signal| signal.as_str() == value)
                    .ok_or_else(|| format!("unknown pull request signal `{value}`"))
            }
        }
    }
}

signals! {
    Ready => ("ready", "the pull request is ready to hand off"),
    CiPassed => ("ci_passed", "CI passes"),
    CiFailed => ("ci_failed", "CI fails"),
    CiPending => ("ci_pending", "CI is pending"),
    Approved => ("approved", "a reviewer approves this commit"),
    ChangesRequested => ("changes_requested", "a reviewer requests changes"),
    ThreadsResolved => ("threads_resolved", "all review threads are resolved"),
    ThreadsOpen => ("threads_open", "a review thread is open"),
    Mergeable => ("mergeable", "the branches can merge without conflicts"),
    Conflicts => ("conflicts", "the branches conflict"),
    UpToDate => ("up_to_date", "the branch includes the current base"),
    Behind => ("behind", "the branch is behind the base"),
    Draft => ("draft", "the pull request is a draft"),
    NotDraft => ("not_draft", "the pull request is out of draft"),
    Wip => ("wip", "the work is marked in progress"),
    NotWip => ("not_wip", "the work is no longer marked in progress"),
    AutoMerge => ("auto_merge", "automatic merge is on"),
    AutoMergeOff => ("auto_merge_off", "automatic merge is off"),
    Queued => ("queued", "the pull request is in the merge queue"),
    NotQueued => ("not_queued", "the pull request is outside the merge queue"),
    NewComment => ("new_comment", "a new comment arrives"),
}

impl PullRequestSignal {
    /// Handoff requires a current approval and leaves the merge to the recipient.
    pub const READY: &'static [Self] = &[
        Self::CiPassed,
        Self::Approved,
        Self::ThreadsResolved,
        Self::Mergeable,
        Self::UpToDate,
        Self::NotDraft,
        Self::NotWip,
        Self::AutoMergeOff,
        Self::NotQueued,
    ];

    /// Each condition is evaluated on the same observation as its siblings.
    #[must_use]
    pub fn conditions(&self) -> &[Self] {
        match self {
            Self::Ready => Self::READY,
            signal => std::slice::from_ref(signal),
        }
    }

    /// Conditions on an option must hold together on a single revision.
    pub fn validate_all(signals: &[Self]) -> Result<(), String> {
        use PullRequestSignal::*;
        if signals.is_empty() {
            return Err("on needs at least one pull request signal".into());
        }
        for (i, signal) in signals.iter().enumerate() {
            if signals.iter().take(i).any(|s| s == signal) {
                return Err(format!(
                    "duplicate pull request signal `{}`",
                    signal.as_str()
                ));
            }
        }
        for group in [
            &[CiPassed, CiFailed, CiPending][..],
            &[Approved, ChangesRequested],
            &[ThreadsOpen, ThreadsResolved],
            &[Mergeable, Conflicts],
            &[UpToDate, Behind],
            &[Draft, NotDraft],
            &[Wip, NotWip],
            &[AutoMerge, AutoMergeOff],
            &[Queued, NotQueued],
        ] {
            let mut matches = group.iter().filter(|s| {
                signals.contains(s) || (signals.contains(&Ready) && Self::READY.contains(s))
            });
            if let (Some(a), Some(b)) = (matches.next(), matches.next()) {
                return Err(format!(
                    "pull request signals `{}` and `{}` cannot hold together",
                    a.as_str(),
                    b.as_str()
                ));
            }
        }
        Ok(())
    }
}

/// Desired changes to an existing pull request. Absent fields leave settings alone.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullRequestSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_merge: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<bool>,
}

impl PullRequestSettings {
    /// Joining a queue goes through the merge queue's own approval and verification.
    pub fn validate(&self) -> Result<(), String> {
        if *self == Self::default() {
            return Err("set needs at least one pull request setting".into());
        }
        if self.queued == Some(true) {
            return Err("set can only remove a pull request from the merge queue".into());
        }
        if self.auto_merge == Some(true) && (self.wip == Some(true) || self.draft == Some(true)) {
            return Err(
                "automatic merge requires a pull request out of draft and work in progress".into(),
            );
        }
        Ok(())
    }
}

/// A required check without a result is pending. Only complete evidence establishes success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    Pending,
    Failed,
    Passed,
}

/// A reported check or commit status. Its name and link are untrusted input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestCheck {
    pub name: String,
    pub state: CiState,
    pub url: Option<String>,
}

/// The forge can test a temporary merge commit instead of the source commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestCi {
    pub head_sha: String,
    pub evaluated_sha: String,
    pub state: CiState,
    pub checks: Vec<PullRequestCheck>,
}

/// A review decision and, for approval, the commit the reviewer saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReviewState {
    Pending,
    ChangesRequested,
    Approved { head_sha: String, by: String },
}

/// A comment or reply, identified across deliveries and edits by its immutable id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestComment {
    pub id: String,
    pub created_at: Timestamp,
    pub author: String,
    pub body: String,
    pub url: Option<String>,
}

/// Evidence at one head and base. An absent field means unknown, even for a negative condition.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PullRequestFacts {
    pub head_sha: String,
    pub base_sha: Option<String>,
    pub ci: Option<PullRequestCi>,
    pub review: Option<ReviewState>,
    pub unresolved_threads: Option<u64>,
    pub mergeable: Option<bool>,
    pub up_to_date: Option<bool>,
    pub draft: Option<bool>,
    pub wip: Option<bool>,
    pub auto_merge: Option<bool>,
    pub queued: Option<bool>,
    pub comments: Vec<PullRequestComment>,
}

impl PullRequestFacts {
    /// The caller filters comments by decision opening time and prior consumption.
    pub fn matches(&self, signal: PullRequestSignal) -> bool {
        use PullRequestSignal::*;
        let ci = self
            .ci
            .as_ref()
            .filter(|ci| {
                !self.head_sha.is_empty()
                    && ci.head_sha == self.head_sha
                    && !ci.evaluated_sha.is_empty()
            })
            .filter(|ci| {
                ci.state != CiState::Passed
                    || (!ci.checks.is_empty()
                        && ci.checks.iter().all(|check| check.state == CiState::Passed))
            })
            .map(|ci| ci.state);
        match signal {
            Ready => PullRequestSignal::READY.iter().all(|&s| self.matches(s)),
            CiPassed => ci == Some(CiState::Passed),
            CiFailed => ci == Some(CiState::Failed),
            CiPending => ci == Some(CiState::Pending),
            Approved => matches!(&self.review, Some(ReviewState::Approved { head_sha, by })
                if !by.trim().is_empty() && !self.head_sha.is_empty() && *head_sha == self.head_sha),
            ChangesRequested => self.review == Some(ReviewState::ChangesRequested),
            ThreadsResolved => self.unresolved_threads == Some(0),
            ThreadsOpen => self.unresolved_threads.is_some_and(|n| n > 0),
            Mergeable => self.mergeable == Some(true),
            Conflicts => self.mergeable == Some(false),
            UpToDate => {
                self.up_to_date == Some(true)
                    && self.base_sha.as_ref().is_some_and(|sha| !sha.is_empty())
            }
            Behind => self.up_to_date == Some(false),
            Draft => self.draft == Some(true),
            NotDraft => self.draft == Some(false),
            Wip => self.wip == Some(true),
            NotWip => self.wip == Some(false),
            AutoMerge => self.auto_merge == Some(true),
            AutoMergeOff => self.auto_merge == Some(false),
            Queued => self.queued == Some(true),
            NotQueued => self.queued == Some(false),
            NewComment => !self.comments.is_empty(),
        }
    }

    /// Confirms that the connector can observe every requested setting at its desired value.
    pub fn confirms(&self, settings: &PullRequestSettings) -> bool {
        [
            (settings.draft, self.draft),
            (settings.wip, self.wip),
            (settings.auto_merge, self.auto_merge),
            (settings.queued, self.queued),
        ]
        .iter()
        .all(|(want, seen)| want.is_none() || want == seen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> PullRequestFacts {
        PullRequestFacts {
            head_sha: "h".into(),
            base_sha: Some("b".into()),
            ci: Some(PullRequestCi {
                head_sha: "h".into(),
                evaluated_sha: "m".into(),
                state: CiState::Passed,
                checks: vec![PullRequestCheck {
                    name: "Test".into(),
                    state: CiState::Passed,
                    url: None,
                }],
            }),
            review: Some(ReviewState::Approved {
                head_sha: "h".into(),
                by: "lee".into(),
            }),
            unresolved_threads: Some(0),
            mergeable: Some(true),
            up_to_date: Some(true),
            draft: Some(false),
            wip: Some(false),
            auto_merge: Some(false),
            queued: Some(false),
            ..Default::default()
        }
    }

    #[test]
    fn readiness_is_the_conjunction_of_independent_observed_facts() {
        use PullRequestSignal::*;
        let mut facts = ready();
        assert!(facts.matches(Ready));
        for &signal in PullRequestSignal::READY {
            assert!(facts.matches(signal));
            assert!(!PullRequestFacts::default().matches(signal));
        }
        facts.ci.as_mut().unwrap().checks.clear();
        assert!(!facts.matches(CiPassed));
        facts = ready();
        facts.ci.as_mut().unwrap().checks[0].state = CiState::Pending;
        assert!(!facts.matches(CiPassed));
        facts = ready();
        facts.ci.as_mut().unwrap().head_sha = "old".into();
        assert!(!facts.matches(CiPassed));
        assert!(!facts.matches(Ready));
        assert!(facts.matches(Approved));
        facts = ready();
        facts.review = Some(ReviewState::Approved {
            head_sha: "old".into(),
            by: "lee".into(),
        });
        assert!(!facts.matches(Approved));
        assert!(!facts.matches(Ready));
        assert!(facts.matches(CiPassed));
        facts = ready();
        facts.queued = None;
        assert!(!facts.matches(Queued));
        assert!(!facts.matches(NotQueued));
        assert!(!facts.matches(Ready));
        facts = ready();
        facts.unresolved_threads = Some(1);
        assert!(facts.matches(ThreadsOpen));
        assert!(!facts.matches(Ready));
    }

    #[test]
    fn contradictory_or_repeated_gate_conditions_do_not_silently_wait_forever() {
        use PullRequestSignal::*;
        for list in [
            &[][..],
            &[Ready, Draft],
            &[CiPassed, CiPending],
            &[Ready, CiFailed],
            &[Queued, NotQueued],
            &[Approved, ChangesRequested],
            &[NewComment, NewComment],
        ] {
            assert!(PullRequestSignal::validate_all(list).is_err(), "{list:?}");
        }
        PullRequestSignal::validate_all(&[Ready, NewComment]).unwrap();
        PullRequestSignal::validate_all(&[CiFailed, Approved]).unwrap();
    }
}
