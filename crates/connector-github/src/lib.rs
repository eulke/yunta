//! GitHub connector for the Unix daemon and the GitHub bridge.
//!
//! `kind` resolves trusted credentials and the repository. `github` implements
//! the forge port over REST and GraphQL using the caller's trust store.

pub mod github;
mod kind;

pub use kind::git_credentials;

/// Yunta marks its own comments so polling and webhooks ignore the same replies.
pub const BRIDGE_COMMENT_MARK: &str = "<!-- yunta:bridge-github -->";
