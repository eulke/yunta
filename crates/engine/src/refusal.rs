//! How an issue that stops a launch refuses a request: the issue's code as the rule, and its
//! message and fix as its reader may read them. A caller that answers a request (model discovery,
//! the probe, `box.run`, the preflight, the daemon's own clients) refuses with this. A launch that
//! belongs to a run's step does not, whatever it starts (a session, a command, a check, a guard, a
//! proof, the delivery judgment, an environment seed): it fails that step with
//! `Failure::LaunchRefused`, and the step's failure decision shows each issue. `LaunchFailure`
//! carries the issue there as a value.
//!
//! The words come from the issue itself ([`LaunchIssue::message`], [`LaunchIssue::fix`]), so a
//! refusal and a decision say the same thing. Only the error class is decided here.

use yunta_domain::launch::{LaunchIssue, ProviderIssue, TrustStoreIssue};
use yunta_protocol::error::{ErrorCode, ProtocolError};

/// Why a launch did not start: an issue a person repairs, which fails the visit, or the engine's
/// own error, which stops the run.
#[derive(Debug)]
pub(crate) enum LaunchFailure {
    Refused(LaunchIssue),
    Engine(ProtocolError),
}

impl LaunchFailure {
    /// The failure as one line, for a reader that shows no failure decision (an agent's tool
    /// call, the merge queue): the issue's message and fix for a `remote` or local reader, or the
    /// engine's own error.
    pub(crate) fn into_text(self, remote: bool) -> String {
        match self {
            Self::Refused(issue) => format!("{}; {}", issue.message(remote), issue.fix(remote)),
            Self::Engine(err) => match err.fix.as_deref() {
                Some(fix) => format!("{}; {fix}", err.problem),
                None => err.into_inner().problem,
            },
        }
    }
}

impl From<ProtocolError> for LaunchFailure {
    fn from(err: ProtocolError) -> Self {
        Self::Engine(err)
    }
}

impl From<crate::engine::HostConfigError> for LaunchFailure {
    fn from(err: crate::engine::HostConfigError) -> Self {
        match err {
            crate::engine::HostConfigError::Layer { layer, .. } => Self::Refused(layer.into()),
            crate::engine::HostConfigError::Engine(err) => Self::Engine(err),
        }
    }
}

/// The refusal of a request that `issue` stops, for a `remote` or local reader.
#[must_use]
pub fn launch_refusal(issue: impl Into<LaunchIssue>, remote: bool) -> ProtocolError {
    let issue = issue.into();
    ProtocolError::new(
        error_code(&issue),
        Some(issue.code()),
        issue.message(remote),
    )
    .with_fix(issue.fix(remote))
}

/// The refusal of a request that `issues` stop: the first, as `resolve_provider` orders them.
#[must_use]
pub(crate) fn provider_refusal(issues: Vec<ProviderIssue>, remote: bool) -> ProtocolError {
    match issues.into_iter().next() {
        Some(issue) => launch_refusal(issue, remote),
        None => ProtocolError::new(
            ErrorCode::Internal,
            Some("launch"),
            "the provider did not resolve and named no issue",
        ),
    }
}

fn error_code(issue: &LaunchIssue) -> ErrorCode {
    match issue {
        LaunchIssue::TrustStore {
            issue: TrustStoreIssue::Invalid { .. } | TrustStoreIssue::Unreadable { .. },
        } => ErrorCode::Invalid,
        LaunchIssue::TrustStore {
            issue: TrustStoreIssue::Staging { .. },
        } => ErrorCode::Internal,
        LaunchIssue::Provider {
            issue:
                ProviderIssue::UnknownProvider { .. }
                | ProviderIssue::AmbiguousCliGateway { .. }
                | ProviderIssue::ProjectBypassesGateway { .. }
                | ProviderIssue::GatewayInvalid { .. }
                | ProviderIssue::GatewayUrlInvalid { .. }
                | ProviderIssue::SecretUndeclared { .. }
                | ProviderIssue::ReadAllowUnsafe { .. },
        } => ErrorCode::Invalid,
        LaunchIssue::Provider {
            issue:
                ProviderIssue::GatewayUrlUnavailable { .. }
                | ProviderIssue::CredentialUnavailable { .. },
        } => ErrorCode::Unavailable,
        LaunchIssue::ConfigLayer { .. }
        | LaunchIssue::TrustStore {
            issue: TrustStoreIssue::Forbidden { .. },
        }
        | LaunchIssue::Secret { .. }
        | LaunchIssue::Provider { .. }
        | LaunchIssue::NetworkCeiling { .. }
        | LaunchIssue::Redacted { .. } => ErrorCode::Refused,
    }
}
