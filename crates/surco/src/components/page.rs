//! What hangs from a page's headline: the run's furrow (Yunta domain), and the
//! page's gist (delegated to [`surco_core::components::Gist`]).

pub use surco_core::components::Gist;

use crate::words::Standing;

/// Where each node of a run stands, in the order the workflow declares
/// them: the furrow a run plows, under its headline.
///
/// A surface draws it as it can: a stroke for each node, painted in the tone
/// of its word where there is color, and the same strokes where there is
/// none; with more nodes than room, a stroke stands for the nodes it covers
/// and takes the word that matters most among them. What it shows is said
/// in words beside it too — how many nodes are done — so a reader of the
/// plainest stream loses nothing.
pub struct Furrow(pub Vec<Standing>);
