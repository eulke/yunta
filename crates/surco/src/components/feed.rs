//! Window over an append-only event stream, delegated to
//! [`surco_core::components::Feed`].

pub use surco_core::components::{Feed, FeedRow};

#[cfg(test)]
pub(crate) mod tests;
