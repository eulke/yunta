//! Local Yunta daemon: Unix domain socket JSON-RPC 2.0 server, method dispatcher,
//! bounded in-memory voice ring, and subscription broadcast.
//!
//! Its map:
//!
//! - `voice`: Bounded in-memory [`voice::VoiceRing`] for ephemeral `run:<id>/voice` streams.
//! - `dispatch`: [`dispatch::Dispatcher`] mapping every protocol method to `yunta-engine`.
//! - `socket`: `0600` Unix-domain-socket [`socket::LocalDaemon`] listener.

pub mod dispatch;
pub mod socket;
pub mod voice;
