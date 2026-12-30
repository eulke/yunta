//! Yunta local and remote daemon: Unix domain socket and HTTP JSON-RPC 2.0
//! servers, role-based access control, signed organization policy enforcement,
//! key-through-gateway proxy, separate audit trail, persistent schedules,
//! public event outbox with signed webhooks, and bounded voice ring.
//!
//! Its map:
//!
//! - `audit`: Durable protocol command [`audit::AuditLog`] with JSON Lines export.
//! - `auth`: Durable SHA-256 hashed [`auth::TokenStore`], [`auth::WebSessionStore`], and [`auth::AuthContext`] RBAC enforcement.
//! - `cluster_runtime`: PostgreSQL Active-Passive leader election, `LISTEN` / `NOTIFY` cross-pod fan-out, stale-worker lease reaper, `pg_dump` executor, and HMAC-signed local blob transfer URLs.
//! - `connectors`: Host-owned installations, their permitted sources and supervised processes.
//! - `cron`: Pure-Rust five-field UTC cron expression parser and schedule slot matcher ([`cron::CronSchedule`]).
//! - `dispatch`: [`dispatch::Dispatcher`] mapping every protocol method to `yunta-engine`.
//! - `gateway`: Included key-through-gateway proxy, signed run tokens, and JWKS ([`gateway::GatewayState`]).
//! - `http`: Local loopback web and remote HTTP/HTTPS (TLS 1.3 + optional mTLS) [`http::RemoteServer`] serving `/`, static assets, `/ws`, `/rpc`, `/healthz`, `/metrics`, `/.well-known/jwks.json`, `/.well-known/yunta-oidc`, and `/gateway/messages`.
//! - `logging`: Structured JSON rolling daemon log setup via `tracing`, `tracing-subscriber`, and `tracing-appender`.
//! - `maintenance`: Outer [`maintenance::DaemonService`] router, cross-transition [`maintenance::SharedDaemonState`], and local-only Maintenance Mode.
//! - `oidc`: External OIDC discovery and JWKS JWT verifier (`RS256`, `ES256`, `EdDSA`) ([`oidc::OidcVerifier`]).
//! - `outbox`: Control-store-backed outward public event stream and async HMAC-SHA256 HTTP webhook delivery worker ([`outbox::OutboxHub`]).
//! - `policy`: Verified [`policy::PolicyManager`], durably persisted signed policy bundles, UTC spend ceilings, and rate limits.
//! - `project_names`: Which names are one project, for whatever counts by project.
//! - `requests`: The requests of one connection, each in a task of its own.
//! - `schedules`: Control-store-backed restart-idempotent cron schedule registry and overlap queue ([`schedules::ScheduleStore`]).
//! - `socket`: `0600` Unix-domain-socket [`socket::LocalDaemon`] listener.
//! - `topic`: What a subscriber follows, parsed once.
//! - `voice`: Bounded in-memory [`voice::VoiceRing`] with the last frames of `run:<id>/voice`.
//! - `web_assets`: Embedded and development-fallback WebAssembly workspace bundle loader and strict CSP helper.
//! - `ws`: RFC 6455 WebSocket upgrade and live JSON-RPC 2.0 subscription loop for browser clients.

pub mod audit;
pub mod auth;
pub mod cluster_runtime;
pub mod connectors;
pub mod cron;
pub mod dispatch;
pub mod gateway;
pub mod http;
pub mod logging;
pub mod maintenance;
pub mod oidc;
pub mod outbox;
pub mod policy;
mod project_names;
mod requests;
pub mod schedules;
pub mod socket;
mod topic;
pub mod voice;
pub mod web_assets;
pub mod ws;
