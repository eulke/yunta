//! User-facing error classification and presentation helpers for the desktop workstation.
//!
//! Converts protocol, decode, and background-task failures into plain-English headlines,
//! optional recovery guidance, and allowlisted technical metadata via
//! [`yunta_render::views::present_error`]. Never exposes raw `ProtocolError::Display`
//! strings (`{code} ({rule}):`), `ProtocolError::data`, `JoinError` internals, or
//! `serde_json` parse diagnostics in primary UI copy.

use yunta_protocol::error::{rule, ErrorCode, ProtocolError};
use yunta_render::views::{present_error, TechnicalDetails};

/// Plain-English problem statement, optional recovery fix, and allowlisted technical metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProblemInfo {
    pub problem: String,
    pub fix: Option<String>,
    pub technical: Option<TechnicalDetails>,
}

impl ProblemInfo {
    /// Extracts a clean presentation from `err` without exposing `err.data`.
    #[must_use]
    pub fn from_protocol_error(err: &ProtocolError) -> Self {
        let presented = present_error(err);
        Self {
            problem: presented.problem,
            fix: presented.fix,
            technical: Some(presented.technical),
        }
    }

    /// Constructs a plain-English local problem without protocol metadata.
    #[must_use]
    pub fn plain(problem: impl Into<String>, fix: Option<String>) -> Self {
        Self {
            problem: problem.into(),
            fix: fix.filter(|s| !s.trim().is_empty()),
            technical: None,
        }
    }

    /// Formats `problem` and optional `fix` on a single line.
    #[must_use]
    pub fn inline_text(&self) -> String {
        match &self.fix {
            Some(fix) => format!("{} {fix}", self.problem),
            None => self.problem.clone(),
        }
    }

    /// Returns allowlisted `code` / `rule` / `fault_id` / `retry_after_ms` lines for clipboard copy.
    #[must_use]
    pub fn technical_copy_text(&self) -> Option<String> {
        self.technical.as_ref().map(TechnicalDetails::copy_text)
    }
}

/// Typed classification of daemon connection and operational errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonProblem {
    Offline(ProblemInfo),
    Unauthenticated(ProblemInfo),
    Forbidden(ProblemInfo),
    Incompatible(ProblemInfo),
    Maintenance(ProblemInfo),
    RequestFailed(ProblemInfo),
}

impl DaemonProblem {
    /// Maps a [`ProtocolError`] into its typed workstation error category.
    #[must_use]
    pub fn from_protocol_error(err: &ProtocolError) -> Self {
        let info = ProblemInfo::from_protocol_error(err);
        if err.rule.as_deref() == Some(rule::MIGRATION_REQUIRED) {
            return Self::Maintenance(info);
        }
        match err.code {
            ErrorCode::Unavailable => Self::Offline(info),
            ErrorCode::Unauthenticated => Self::Unauthenticated(info),
            ErrorCode::Forbidden => Self::Forbidden(info),
            ErrorCode::Incompatible => Self::Incompatible(info),
            ErrorCode::Invalid
            | ErrorCode::NotFound
            | ErrorCode::Conflict
            | ErrorCode::Refused
            | ErrorCode::Internal => Self::RequestFailed(info),
        }
    }

    /// Constructs an offline problem from plain-English prose.
    #[must_use]
    pub fn offline(problem: impl Into<String>) -> Self {
        Self::Offline(ProblemInfo::plain(problem, None))
    }

    /// Constructs a request-failed problem from plain-English prose and optional fix.
    #[must_use]
    pub fn request_failed(problem: impl Into<String>, fix: Option<String>) -> Self {
        Self::RequestFailed(ProblemInfo::plain(problem, fix))
    }

    /// Constructs a maintenance problem from a plain-English reason.
    #[must_use]
    pub fn maintenance(reason: impl Into<String>) -> Self {
        Self::Maintenance(ProblemInfo::plain(
            reason,
            Some("Open Migrations and apply blocking migrations before continuing.".to_string()),
        ))
    }

    /// Returns the underlying problem text and allowlisted technical metadata.
    #[must_use]
    pub const fn info(&self) -> &ProblemInfo {
        match self {
            Self::Offline(info)
            | Self::Unauthenticated(info)
            | Self::Forbidden(info)
            | Self::Incompatible(info)
            | Self::Maintenance(info)
            | Self::RequestFailed(info) => info,
        }
    }

    /// Returns the plain-English symptom headline.
    #[must_use]
    pub fn headline(&self) -> &str {
        &self.info().problem
    }

    /// Returns optional recovery guidance.
    #[must_use]
    pub fn fix(&self) -> Option<&str> {
        self.info().fix.as_deref()
    }

    /// Formats the problem and optional fix on one line.
    #[must_use]
    pub fn inline_text(&self) -> String {
        self.info().inline_text()
    }

    /// Concise status pill label shown in the status bar.
    #[must_use]
    pub const fn badge_label(&self) -> &'static str {
        match self {
            Self::Offline(_) => "Offline",
            Self::Unauthenticated(_) => "Sign in required",
            Self::Forbidden(_) => "Access denied",
            Self::Incompatible(_) => "Incompatible",
            Self::Maintenance(_) => "Maintenance",
            Self::RequestFailed(_) => "Request failed",
        }
    }

    /// Short status chip suffix shown beside the active daemon label.
    #[must_use]
    pub fn connection_status_label(&self, daemon: &str) -> String {
        let suffix = match self {
            Self::Offline(_) => "Disconnected",
            Self::Unauthenticated(_) => "Sign in required",
            Self::Forbidden(_) => "Access denied",
            Self::Incompatible(_) => "Incompatible",
            Self::Maintenance(_) => "Maintenance",
            Self::RequestFailed(_) => "Error",
        };
        format!("{daemon} · {suffix}")
    }
}

/// Formats a [`ProtocolError`] as plain-English `problem` + optional `fix`.
#[must_use]
pub fn present_protocol_inline(err: &ProtocolError) -> String {
    present_error(err).inline_text()
}

/// Logs a JSON decode failure internally and returns a clean [`ProtocolError`] for callers.
#[must_use]
pub fn decode_protocol_error(err: &serde_json::Error) -> ProtocolError {
    eprintln!("yunta-desktop: failed to decode daemon JSON response: {err}");
    ProtocolError::new(
        ErrorCode::Internal,
        Some("decode"),
        "The daemon returned an unexpected response.",
    )
    .with_fix("Check that the desktop app and daemon are compatible, then try again.")
}

/// Logs a Tokio task [`tokio::task::JoinError`] internally and returns a clean [`ProtocolError`].
#[must_use]
pub fn task_failed_protocol_error(action: &str, err: &tokio::task::JoinError) -> ProtocolError {
    eprintln!("yunta-desktop: background task failed while {action}: {err}");
    let problem = if err.is_cancelled() {
        format!("Cancelled while {action}.")
    } else {
        format!("An internal desktop task failed while {action}.")
    };
    ProtocolError::new(ErrorCode::Internal, Some("task_failed"), problem)
        .with_fix("Try the operation again.")
}

/// Formats a Tokio task [`tokio::task::JoinError`] as plain-English text for UI notices.
#[must_use]
pub fn task_failed_message(action: &str, err: &tokio::task::JoinError) -> String {
    present_protocol_inline(&task_failed_protocol_error(action, err))
}
