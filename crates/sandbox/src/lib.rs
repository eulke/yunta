//! Operating-system confinement for Yunta sessions and commands.
//!
//! Its map:
//!
//! - `ca_bundle`: The one trust store ([`ca_bundle::CaBundle`]): `network.ca_bundle` loaded once, staged into launched processes, and handed to HTTP clients.
//! - `confinement`: Declarative [`confinement::Confinement`] model, path canonicalization, and backend dispatch.
//! - `cache`: Process-scoped private cache directories seeded from operator templates.
//! - `endpoint_trust`: A TLS verdict about one endpoint ([`endpoint_trust::endpoint_trust`]) from a handshake the daemon makes through a session's exit, against the session's roots.
//! - `compose`: Egress-blocked Compose ephemeral environment lifecycle, concurrency caps, and forwarder bindings.
//! - `env`: From-scratch session environment builder and [`env::SecretRedactor`].
//! - `hardlink`: Pre-session hardlink alias check over protected paths.
//! - `host_paths`: The daemon account's home and `PATH` ([`host_paths::HostPaths`]), read once at the entry point, and the rules that place a path under the home.
//! - `seatbelt`: macOS `/usr/bin/sandbox-exec` Seatbelt profile generator.
//! - `bwrap`: Linux `bubblewrap` (`bwrap`) invocation builder.
//! - `proxy`: Per-session authenticated HTTP/CONNECT egress proxy with private-IP blocking.
//! - `process`: The [`process::ProcessMark`] every process of a launch carries in `YUNTA_SESSION`, process-group spawning, graceful/forced teardown, mark sweeping, and watchdog sampling.
//! - `helper`: Linux `--unshare-net` loopback-to-Unix-socket proxy bridge (`yunta sandbox-helper`).
//! - `loopback_bridge`: Host-side Unix-socket-to-loopback TCP bridge for pinned Linux gateways.
//! - `refusal`: What a rule of a box holds back ([`refusal::Limit`]), the word each refusal carries.
//! - `probe`: Cached host confinement verification and actionable remediation reporting.

pub mod bwrap;
pub mod ca_bundle;
#[cfg(unix)]
mod cache;
pub mod compose;
pub mod confinement;
pub mod endpoint_trust;
pub mod env;
pub mod hardlink;
pub mod helper;
pub mod host_paths;
#[cfg(unix)]
pub mod loopback_bridge;
pub mod probe;
pub mod process;
pub mod proxy;
pub mod refusal;
pub mod seatbelt;
