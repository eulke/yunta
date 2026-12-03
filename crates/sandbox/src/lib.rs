//! OS-level process confinement for spawned agents and governed commands.
//!
//! Turns a `yunta_core::Confinement` into an OS wrapper command without using
//! `unsafe` code: Seatbelt (`sandbox-exec -p <sbpl>`) on macOS and `bwrap`
//! (`bubblewrap`) on Linux.
//!
//! # Layout
//!
//! - [`policy`]: [`SandboxPolicy`], [`SandboxOptions`], [`SandboxError`], and
//!   [`WrappedParts`] mapping [`Confinement`](yunta_core::Confinement) into
//!   canonicalized writable/read-only/denied path sets and network rules.
//! - `probe`: [`SandboxKind`], [`SandboxAvailability`], and [`probe()`] for
//!   runtime detection of Seatbelt or `bwrap` availability.
//! - [`seatbelt`]: macOS `sandbox-exec` SBPL rendering and command wrapping.
//! - [`bwrap`]: Linux `bubblewrap` discovery, CLI flags, and command wrapping.

pub mod bwrap;
pub mod policy;
pub mod probe;
pub mod seatbelt;

pub use policy::{SandboxError, SandboxOptions, SandboxPolicy, WrappedParts};
pub use probe::{probe, SandboxAvailability, SandboxKind};
