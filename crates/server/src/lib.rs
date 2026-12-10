//! Yunta local and remote daemon: Unix domain socket and HTTP JSON-RPC 2.0
//! servers, role-based access control, method dispatcher, persistent schedules,
//! public event outbox with signed webhooks, and bounded voice ring.
//!
//! Its map:
//!
//! - `auth`: SHA-256 hashed [`auth::TokenStore`] and [`auth::AuthContext`] RBAC enforcement.
//! - `dispatch`: [`dispatch::Dispatcher`] mapping every protocol method to `yunta-engine`.
//! - `http`: Remote HTTP/1.1 [`http::RemoteServer`] serving `/rpc`, `/healthz`, and `/metrics`.
//! - `outbox`: Outward public event stream and HMAC-SHA256 webhook delivery ([`outbox::OutboxHub`]).
//! - `schedules`: Restart-idempotent cron schedule registry ([`schedules::ScheduleStore`]).
//! - `socket`: `0600` Unix-domain-socket [`socket::LocalDaemon`] listener.
//! - `voice`: Bounded in-memory [`voice::VoiceRing`] for ephemeral `run:<id>/voice` streams.

pub mod auth;
pub mod dispatch;
pub mod http;
pub mod outbox;
pub mod schedules;
pub mod socket;
pub mod voice;
