//! Yunta local and remote daemon: Unix domain socket and HTTP JSON-RPC 2.0
//! servers, role-based access control, signed organization policy enforcement,
//! key-through-gateway proxy, separate audit trail, persistent schedules,
//! public event outbox with signed webhooks, and bounded voice ring.
//!
//! Its map:
//!
//! - `audit`: Separate protocol command [`audit::AuditLog`] with JSON Lines export.
//! - `auth`: SHA-256 hashed [`auth::TokenStore`], [`auth::WebSessionStore`], and [`auth::AuthContext`] RBAC enforcement.
//! - `dispatch`: [`dispatch::Dispatcher`] mapping every protocol method to `yunta-engine`.
//! - `gateway`: Included key-through-gateway proxy, signed run tokens, and JWKS ([`gateway::GatewayState`]).
//! - `http`: Local loopback web and remote HTTP/HTTPS (TLS 1.3 + optional mTLS) [`http::RemoteServer`] serving `/`, static assets, `/ws`, `/rpc`, `/healthz`, `/metrics`, `/.well-known/jwks.json`, and `/gateway/messages`.
//! - `outbox`: Outward public event stream and HMAC-SHA256 webhook delivery ([`outbox::OutboxHub`]).
//! - `policy`: In-memory verified [`policy::PolicyManager`], spend ceilings, and rate limits.
//! - `schedules`: Restart-idempotent cron schedule registry ([`schedules::ScheduleStore`]).
//! - `socket`: `0600` Unix-domain-socket [`socket::LocalDaemon`] listener.
//! - `voice`: Bounded in-memory [`voice::VoiceRing`] for ephemeral `run:<id>/voice` streams.
//! - `web_assets`: Embedded and development-fallback WebAssembly workspace bundle loader and strict CSP helper.
//! - `ws`: RFC 6455 WebSocket upgrade and live JSON-RPC 2.0 subscription loop for browser clients.

pub mod audit;
pub mod auth;
pub mod dispatch;
pub mod gateway;
pub mod http;
pub mod outbox;
pub mod policy;
pub mod schedules;
pub mod socket;
pub mod voice;
pub mod web_assets;
pub mod ws;
