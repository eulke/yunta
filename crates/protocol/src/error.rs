//! Closed protocol error codes and structured data-only error payloads.
//!
//! The daemon never sends human prose in errors; `yunta-render` turns
//! [`ProtocolError`] (`code`, `rule`, `data`, `fix`) into sentences.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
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

/// Structured error returned by every daemon RPC method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Error)]
#[error("{} ({}): {fix}", code.as_str(), rule.as_deref().unwrap_or("none"))]
pub struct ProtocolError {
    pub code: ErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(default)]
    pub data: Box<serde_json::Value>,
    pub fix: String,
    /// `fix` for who may not see prices, when `fix` holds an amount of dollars. It stays in the
    /// daemon: [`Self::without_prices`] puts it in the place of `fix` before the error leaves.
    #[serde(skip)]
    #[schemars(skip)]
    fix_without_prices: Option<Box<str>>,
}

impl ProtocolError {
    /// Builds a structured error with optional rule id and typed data payload.
    pub fn new(code: ErrorCode, rule: Option<&str>, fix: impl Into<String>) -> Self {
        Self {
            code,
            rule: rule.map(String::from),
            data: Box::new(serde_json::Value::Null),
            fix: fix.into(),
            fix_without_prices: None,
        }
    }

    /// Says `fix` to who may not see prices, in the place of one that holds an amount of dollars.
    #[must_use]
    pub fn or_without_prices(mut self, fix: impl Into<Box<str>>) -> Self {
        self.fix_without_prices = Some(fix.into());
        self
    }

    /// The same for who may not see prices. The report a start is refused with keeps no price
    /// either.
    #[must_use]
    pub fn without_prices(mut self) -> Self {
        if let Some(fix) = self.fix_without_prices.take() {
            self.fix = fix.into();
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

    /// The same error with `fix` for everybody, in the place of all it said.
    #[must_use]
    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = fix.into();
        self.fix_without_prices = None;
        self
    }

    /// Shorthand for an `invalid` input error.
    pub fn invalid(rule: &str, fix: impl Into<String>) -> Self {
        Self::new(ErrorCode::Invalid, Some(rule), fix)
    }

    /// Shorthand for a `not_found` error.
    pub fn not_found(entity: &str, id: &str) -> Self {
        Self::new(
            ErrorCode::NotFound,
            Some("not_found"),
            format!("verify `{entity}` identifier `{id}` exists"),
        )
        .with_data(serde_json::json!({ "entity": entity, "id": id }))
    }

    /// Shorthand for a compare-and-swap `conflict` error carrying the found revision.
    pub fn conflict(rule: &str, found: serde_json::Value, fix: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, Some(rule), fix).with_data(found)
    }

    /// Shorthand for a `refused` policy/state error.
    pub fn refused(rule: &str, fix: impl Into<String>) -> Self {
        Self::new(ErrorCode::Refused, Some(rule), fix)
    }

    /// Shorthand for an `internal` runtime error.
    pub fn internal(fix: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, Some("internal"), fix)
    }
}
