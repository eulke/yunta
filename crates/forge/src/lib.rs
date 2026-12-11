//! Forge port abstraction for pull requests, external gate queries, real GitHub REST
//! integration, and in-memory test doubles.
//!
//! Its map:
//!
//! - `port`: [`port::ForgePort`] trait, [`port::PullRequestState`], [`port::PullRequestRecord`],
//!   [`port::UnconfiguredForge`], and [`port::InMemoryForge`].
//! - `github`: [`github::GitHubForge`] real HTTPS REST adapter with ETag conditional polling,
//!   rate-limit backoff, commit status/check-run publishing, and strict SHA-checked merges.

pub mod github;
pub mod port;
