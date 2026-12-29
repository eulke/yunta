//! What an agent reads before it writes a plan, after the shape of the document.
//!
//! The shape says which parts a plan has, and `rules` which plans come back. This is prose, in
//! `planning.md`: what each part does for the person who answers, and which drawing tells what
//! they would ask. Its examples are ones the engine takes.

/// How to write a plan.
pub const PLANNING: &str = include_str!("planning.md");
