//! GitHub's implementation of the forge port for the GitHub bridge.
//!
//! The bridge supplies `github` with the repository, credential and HTTP trust settings.

pub mod github;

/// Yunta marks its own comments so polling and webhooks ignore the same replies.
pub const BRIDGE_COMMENT_MARK: &str = "<!-- yunta:bridge-github -->";
