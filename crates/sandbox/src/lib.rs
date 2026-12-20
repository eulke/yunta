//! Operating-system confinement for Yunta sessions and commands.
//!
//! Its map:
//!
//! - `ca_bundle`: The one trust store ([`ca_bundle::CaBundle`]): `network.ca_bundle` loaded once, staged into launched processes, and handed to HTTP clients.
//! - `confinement`: Declarative [`confinement::Confinement`] model, path canonicalization, and backend dispatch.
//! - `cache`: Process-scoped private cache directories seeded from operator templates.
//! - `compose`: Egress-blocked Compose ephemeral environment lifecycle, concurrency caps, and forwarder bindings.
//! - `env`: From-scratch session environment builder and [`env::SecretRedactor`].
//! - `hardlink`: Pre-session hardlink alias check over protected paths.
//! - `seatbelt`: macOS `/usr/bin/sandbox-exec` Seatbelt profile generator.
//! - `bwrap`: Linux `bubblewrap` (`bwrap`) invocation builder.
//! - `proxy`: Per-session authenticated HTTP/CONNECT egress proxy with private-IP blocking.
//! - `process`: Process-group spawning, graceful/forced teardown, `YUNTA_SESSION` mark sweeping, and watchdog sampling.
//! - `helper`: Linux `--unshare-net` loopback-to-Unix-socket proxy bridge (`yunta sandbox-helper`).
//! - `loopback_bridge`: Host-side Unix-socket-to-loopback TCP bridge for pinned Linux gateways.
//! - `probe`: Cached host confinement verification and actionable remediation reporting.

pub mod bwrap;
pub mod ca_bundle;
#[cfg(unix)]
mod cache;
pub mod compose;
pub mod confinement;
pub mod env;
pub mod hardlink;
pub mod helper;
#[cfg(unix)]
pub mod loopback_bridge;
pub mod probe;
pub mod process;
pub mod proxy;
pub mod seatbelt;
