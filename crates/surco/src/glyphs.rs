//! Decorative glyph sets, marks, and Yunta's product wordmark, delegating
//! shared primitives to [`surco_core::glyphs`] while keeping `YUNTA_GLYPHS` and
//! `YUNTA_WORDMARK`.

pub use surco_core::glyphs::{parse_choice, GlyphEnv, Glyphs, InAscii, Mark, Plow, ESCAPE, HOME};

/// The environment variable that decides the set outright: `unicode` or
/// `ascii`, case and surrounding space ignored.
pub const OVERRIDE_VAR: &str = "YUNTA_GLYPHS";

/// Yunta's two-row half-block wordmark for Unicode terminals.
pub const YUNTA_WORDMARK: [&str; 2] = ["█ █ █ █ █▄ █ ▀█▀ ▄▀█", " █  █▄█ █ ▀█  █  █▀█"];

/// Returns the two-row Yunta wordmark in `glyphs`.
pub fn wordmark(glyphs: Glyphs) -> [&'static str; 2] {
    match glyphs {
        Glyphs::Unicode => YUNTA_WORDMARK,
        Glyphs::Ascii => ["yunta", ""],
    }
}

#[cfg(test)]
const ALL_MARKS: [Mark; 9] = [
    Mark::Done,
    Mark::Failed,
    Mark::Running,
    Mark::NeedsYou,
    Mark::Caution,
    Mark::Reroute,
    Mark::Stopped,
    Mark::Skipped,
    Mark::Absent,
];

#[cfg(test)]
mod tests;
