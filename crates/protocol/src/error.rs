//! Closed protocol error codes, centralized rule constants, and structured error payloads.
//!
//! The daemon sends plain-English `problem` and optional `fix` directly on the wire (never raw
//! internal codes, OS error numbers, or raw library exceptions), and `yunta-render` and the Web UI
//! format them consistently across surfaces.

use std::fmt;
use std::ops::{Deref, DerefMut};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::spend::Prices;

use crate::views::PreflightReport;

/// Closed set of daemon-to-client error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Invalid,
    NotFound,
    Conflict,
    Refused,
    Forbidden,
    Unauthenticated,
    Incompatible,
    Unavailable,
    Internal,
}

impl ErrorCode {
    /// Complete ordered list of all closed [`ErrorCode`] variants.
    pub const ALL: &'static [Self] = &[
        Self::Invalid,
        Self::NotFound,
        Self::Conflict,
        Self::Refused,
        Self::Forbidden,
        Self::Unauthenticated,
        Self::Incompatible,
        Self::Unavailable,
        Self::Internal,
    ];

    /// Lowercase protocol wire name for this [`ErrorCode`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::Refused => "refused",
            Self::Forbidden => "forbidden",
            Self::Unauthenticated => "unauthenticated",
            Self::Incompatible => "incompatible",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }

    /// Numeric JSON-RPC 2.0 application error code mapped from this [`ErrorCode`].
    pub fn json_rpc_code(self) -> i64 {
        match self {
            Self::Invalid => -32602,
            Self::NotFound => -32001,
            Self::Conflict => -32002,
            Self::Refused => -32003,
            Self::Forbidden => -32004,
            Self::Unauthenticated => -32005,
            Self::Incompatible => -32006,
            Self::Unavailable => -32007,
            Self::Internal => -32603,
        }
    }
}

/// Known protocol, bridge, and client-transport rule identifiers.
///
/// The optional rule stays an open string so clients can fall back to [`ErrorCode`]
/// when the daemon sends a rule they do not recognize.
pub mod rule {
    // Protocol / RPC
    pub const UNKNOWN_METHOD: &str = "unknown_method";
    pub const METHOD_NOT_FOUND: &str = "method_not_found";
    pub const INVALID_PARAMS: &str = "invalid_params";
    pub const INVALID_RUN_REF: &str = "invalid_run_ref";
    pub const DAEMON_PREDATES_MIGRATION: &str = "daemon_predates_migration";
    pub const DAEMON_SHUTTING_DOWN: &str = "daemon_shutting_down";
    pub const FEATURE_DISABLED: &str = "feature_disabled";
    pub const PREFLIGHT_BLOCKED: &str = "preflight_blocked";
    pub const REVISION_CONFLICT: &str = "revision_conflict";
    pub const STALE_REVIEW_REVISION: &str = "stale_review_revision";
    pub const DECISION_ALREADY_RESOLVED: &str = "decision_already_resolved";
    pub const DECISION_NOT_OPEN: &str = "decision_not_open";
    pub const RUN_CLOSED: &str = "run_closed";
    pub const MIGRATION_REQUIRED: &str = "migration_required";
    pub const STORE_LOCKED: &str = "store_locked";
    pub const RATE_LIMITED: &str = "rate_limited";
    pub const SIDE_CHAT_BUSY: &str = "side_chat_busy";
    pub const UNAVAILABLE: &str = "unavailable";
    pub const INTERNAL: &str = "internal";
    pub const NOT_FOUND: &str = "not_found";
    pub const CONFIG_INVALID: &str = "config_invalid";
    pub const POLICY_DENIED: &str = "policy_denied";

    // Bridges
    /// Nobody of this server is linked to the account. The error has the account and the name of
    /// the bridge as data, for whoever can link it.
    pub const ACCOUNT_NOT_LINKED: &str = "account_not_linked";
    /// The delivery was used up by a request that was applied before.
    pub const DELIVERY_SEEN: &str = "delivery_seen";
    /// The person may approve, but the policy of the organization does not take it from a bridge.
    pub const TRUSTED_IDENTITY_MAPPING: &str = "trusted_identity_mapping";
    /// Several workspaces fit the request. The error has their ids as data.
    pub const WORKSPACE_REQUIRED: &str = "workspace_required";
    /// Several projects of the workspace fit the request. The error has their ids as data.
    pub const PROJECT_REQUIRED: &str = "project_required";
    /// Neither the request nor a rule says which workflow to run.
    pub const WORKFLOW_REQUIRED: &str = "workflow_required";
    /// A bridge-addressed run could not be found.
    pub const RUN_NOT_FOUND: &str = "run_not_found";

    // Client transport
    pub const DAEMON_UNREACHABLE: &str = "daemon_unreachable";
    pub const DAEMON_START_TIMEOUT: &str = "daemon_start_timeout";
    pub const DAEMON_SPAWN_FAILED: &str = "daemon_spawn_failed";
    pub const DAEMON_CONNECT_ABORTED: &str = "daemon_connect_aborted";
    pub const DAEMON_CLOSED: &str = "daemon_closed";
    pub const DAEMON_DISCONNECTED: &str = "daemon_disconnected";
    pub const DAEMON_PERMISSION_DENIED: &str = "daemon_permission_denied";
    pub const DAEMON_STALE_SOCKET: &str = "daemon_stale_socket";
    pub const SERVER_UNREACHABLE: &str = "server_unreachable";
    pub const TLS_UNTRUSTED: &str = "tls_untrusted";
    pub const TLS_PEM_IO: &str = "tls_pem_io";
    pub const INVALID_CLIENT_IDENTITY: &str = "invalid_client_identity";
    pub const HTTP_BODY: &str = "http_body";
    pub const REQUEST_TIMEOUT: &str = "request_timeout";
    pub const NETWORK_UNREACHABLE: &str = "network_unreachable";
    pub const HTTP_STATUS: &str = "http_status";
    pub const WS_HTTP_STATUS: &str = "ws_http_status";
    pub const WS_CONNECT: &str = "ws_connect";
}

fn non_empty_trimmed(text: String) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == text.len() {
        Some(text)
    } else {
        Some(trimmed.to_owned())
    }
}

fn is_none_or_empty(value: &Option<String>) -> bool {
    value.as_deref().is_none_or(|s| s.trim().is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct WithoutPricesText {
    problem: Option<Box<str>>,
    fix: Option<Box<str>>,
}

/// Structured error returned by every daemon RPC method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProtocolErrorData {
    pub code: ErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<Box<str>>,
    /// Plain-English statement of what failed. Never internal codes, OS errors, or raw exceptions.
    pub problem: String,
    /// Optional plain-English recovery guidance. Omitted on wire when `None` or empty.
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub fix: Option<String>,
    /// Unique correlation identifier logged via `tracing::error!(fault_id, ...)` for unexpected `Internal` faults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_id: Option<Box<str>>,
    /// Explicit retry delay in milliseconds when the producer knows a real delay (`rate_limited`, `store_locked`, `429 Retry-After`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    /// Typed diagnostic payload (e.g., `PreflightReport`, `offeredPlaces`, `{ found }`, `{ entity, id }`).
    #[serde(default)]
    pub data: Box<serde_json::Value>,
    /// Price-hidden `problem` and `fix` kept in the daemon until [`ProtocolError::without_prices`]
    /// replaces the wire fields before leaving.
    #[serde(skip)]
    #[schemars(skip)]
    without_prices: Option<Box<WithoutPricesText>>,
}

/// Structured error returned by every daemon RPC method.
///
/// Boxing the payload keeps the error pointer-sized in nested futures. The wire
/// representation is the payload itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProtocolError(Box<ProtocolErrorData>);

impl JsonSchema for ProtocolError {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ProtocolError")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        ProtocolErrorData::json_schema(generator)
    }
}

impl Deref for ProtocolError {
    type Target = ProtocolErrorData;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ProtocolError {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.rule.as_deref().filter(|r| !r.is_empty()) {
            Some(rule) => write!(f, "{} ({rule}): {}", self.code.as_str(), self.problem)?,
            None => write!(f, "{}: {}", self.code.as_str(), self.problem)?,
        }
        if let Some(fault_id) = self.fault_id.as_deref().filter(|id| !id.is_empty()) {
            write!(f, " [fault_id: {fault_id}]")?;
        }
        if let Some(fix) = self.fix.as_deref().filter(|s| !s.trim().is_empty()) {
            write!(f, "; fix: {fix}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ProtocolError {}

impl ProtocolError {
    /// Unwraps the heap-allocated error payload by value without cloning its fields.
    #[must_use]
    pub fn into_inner(self) -> ProtocolErrorData {
        *self.0
    }

    /// Builds a structured error with optional rule id and plain-English problem statement.
    pub fn new(code: ErrorCode, rule: Option<&str>, problem: impl Into<String>) -> Self {
        Self(Box::new(ProtocolErrorData {
            code,
            rule: rule.map(Box::from),
            problem: problem.into(),
            fix: None,
            fault_id: None,
            retry_after_ms: None,
            data: Box::new(serde_json::Value::Null),
            without_prices: None,
        }))
    }

    pub(crate) fn version_mismatch(problem: impl Into<String>) -> Self {
        Self::new(ErrorCode::Incompatible, Some("protocol_version"), problem)
            .with_fix("Use matching versions of the client and daemon, then restart the daemon.")
    }

    /// Says `problem` to who may not see prices, in the place of one that holds an amount of
    /// dollars.
    #[must_use]
    pub fn with_problem_without_prices(mut self, problem: impl Into<Box<str>>) -> Self {
        self.without_prices
            .get_or_insert_with(Default::default)
            .problem = Some(problem.into());
        self
    }

    /// Says `fix` to who may not see prices, in the place of one that holds an amount of dollars.
    #[must_use]
    pub fn or_without_prices(mut self, fix: impl Into<Box<str>>) -> Self {
        self.without_prices.get_or_insert_with(Default::default).fix = Some(fix.into());
        self
    }

    /// Sets both price-hidden `problem` and optional price-hidden `fix` variants at once.
    #[must_use]
    pub fn without_prices_text(
        mut self,
        problem: impl Into<Box<str>>,
        fix: Option<Box<str>>,
    ) -> Self {
        self.without_prices = Some(Box::new(WithoutPricesText {
            problem: Some(problem.into()),
            fix,
        }));
        self
    }

    /// The same for who may not see prices. The report a start is refused with keeps no price
    /// either.
    #[must_use]
    pub fn without_prices(mut self) -> Self {
        if let Some(alt) = self.without_prices.take() {
            if let Some(problem) = alt.problem {
                self.problem = problem.into();
            }
            if let Some(fix) = alt.fix {
                self.fix = non_empty_trimmed(fix.into());
            }
        }
        match PreflightReport::of_refusal(&self) {
            Some(report) => {
                let report = serde_json::to_value(report.without_prices());
                self.with_data(report.unwrap_or_default())
            }
            None => self,
        }
    }

    /// The same as `prices` lets its reader see it.
    #[must_use]
    pub fn for_prices(self, prices: Prices) -> Self {
        match prices {
            Prices::Shown => self,
            Prices::Hidden => self.without_prices(),
        }
    }

    /// Attaches typed diagnostic data to this error.
    pub fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = Box::new(data);
        self
    }

    /// The same error under another code.
    #[must_use]
    pub fn with_code(mut self, code: ErrorCode) -> Self {
        self.code = code;
        self
    }

    /// The same error with `problem` for everybody, in the place of what failed before.
    #[must_use]
    pub fn with_problem(mut self, problem: impl Into<String>) -> Self {
        self.problem = problem.into();
        if let Some(alt) = &mut self.without_prices {
            alt.problem = None;
            if alt.fix.is_none() {
                self.without_prices = None;
            }
        }
        self
    }

    /// The same error with optional plain-English recovery guidance (`fix`).
    #[must_use]
    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = non_empty_trimmed(fix.into());
        if let Some(alt) = &mut self.without_prices {
            alt.fix = None;
            if alt.problem.is_none() {
                self.without_prices = None;
            }
        }
        self
    }

    /// Attaches a unique correlation identifier for unexpected `Internal` faults.
    #[must_use]
    pub fn with_fault_id(mut self, fault_id: impl Into<String>) -> Self {
        self.fault_id = non_empty_trimmed(fault_id.into()).map(String::into_boxed_str);
        self
    }

    /// Attaches an explicit retry delay in milliseconds.
    #[must_use]
    pub fn with_retry_after_ms(mut self, retry_after_ms: u64) -> Self {
        self.retry_after_ms = Some(retry_after_ms);
        self
    }

    /// Shorthand for an `invalid` input error.
    pub fn invalid(rule: &str, problem: impl Into<String>) -> Self {
        Self::new(ErrorCode::Invalid, Some(rule), problem)
    }

    /// Shorthand for a `not_found` error.
    pub fn not_found(entity: &str, id: &str) -> Self {
        Self::new(
            ErrorCode::NotFound,
            Some(rule::NOT_FOUND),
            format!("{entity} `{id}` was not found"),
        )
        .with_data(serde_json::json!({ "entity": entity, "id": id }))
    }

    /// Shorthand for a compare-and-swap `conflict` error carrying the found revision.
    pub fn conflict(rule: &str, found: serde_json::Value, problem: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, Some(rule), problem).with_data(found)
    }

    /// Shorthand for a `refused` policy/state error.
    pub fn refused(rule: &str, problem: impl Into<String>) -> Self {
        Self::new(ErrorCode::Refused, Some(rule), problem)
    }

    /// Shorthand for an `internal` runtime error.
    pub fn internal(problem: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, Some(rule::INTERNAL), problem)
            .with_fix("Inspect daemon logs or run `yunta doctor`.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_error_stays_pointer_sized_on_the_stack() {
        assert_eq!(
            std::mem::size_of::<ProtocolError>(),
            std::mem::size_of::<usize>()
        );
    }

    #[test]
    fn protocol_error_serializes_cleanly_and_omits_empty_optional_fields() {
        let err = ProtocolError::invalid(rule::INVALID_PARAMS, "the `run_id` parameter is invalid")
            .with_fix("  ")
            .with_fault_id("");
        let wire = serde_json::to_value(&err).unwrap();
        assert_eq!(wire["code"], "invalid");
        assert_eq!(wire["rule"], "invalid_params");
        assert_eq!(wire["problem"], "the `run_id` parameter is invalid");
        assert!(wire.get("fix").is_none());
        assert!(wire.get("fault_id").is_none());
        assert!(wire.get("retry_after_ms").is_none());

        let parsed: ProtocolError = serde_json::from_value(wire).unwrap();
        assert_eq!(parsed.fix, None);
        assert_eq!(parsed.problem, "the `run_id` parameter is invalid");
    }

    #[test]
    fn protocol_error_display_and_price_redaction_cover_all_fields() {
        let priced = ProtocolError::refused(rule::POLICY_DENIED, "run limit $25.00 exceeded")
            .with_fix("Increase limit above $25.00.")
            .with_problem_without_prices("run limit exceeded")
            .or_without_prices("Ask an administrator to raise the limit.")
            .with_retry_after_ms(5_000)
            .with_fault_id("flt_abc123");

        assert_eq!(
            priced.to_string(),
            "refused (policy_denied): run limit $25.00 exceeded [fault_id: flt_abc123]; fix: Increase limit above $25.00."
        );

        let hidden = priced.clone().for_prices(Prices::Hidden);
        assert_eq!(hidden.problem, "run limit exceeded");
        assert_eq!(
            hidden.fix.as_deref(),
            Some("Ask an administrator to raise the limit.")
        );
        assert_eq!(hidden.retry_after_ms, Some(5_000));
        assert_eq!(hidden.fault_id.as_deref(), Some("flt_abc123"));
        assert!(!hidden.to_string().contains("$25.00"));

        let nf = ProtocolError::not_found("run", "01JABC");
        assert_eq!(nf.rule.as_deref(), Some(rule::NOT_FOUND));
        assert_eq!(nf.problem, "run `01JABC` was not found");
        assert_eq!(nf.fix, None);
        assert_eq!(
            nf.to_string(),
            "not_found (not_found): run `01JABC` was not found"
        );
    }
}
