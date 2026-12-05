//! Whether a live view moves, and what frame it shows when it does, delegated
//! to [`surco_core::motion`] with Yunta's `YUNTA_MOTION` override variable.

pub use surco_core::motion::{frame, Motion};

/// The environment variable that keeps a view still when set to `off`.
pub const OVERRIDE_VAR: &str = "YUNTA_MOTION";
