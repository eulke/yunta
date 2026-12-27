//! Forge port abstraction for pull requests, external gate queries, real GitHub REST
//! integration, and in-memory test doubles.
//!
//! Its map:
//!
//! - `port`: [`port::ForgePort`] trait, [`port::PullRequestState`], [`port::PullRequestRecord`],
//!   [`port::UnconfiguredForge`], and [`port::InMemoryForge`].
//! - `github`: [`github::GitHubForge`] real HTTPS REST adapter with ETag conditional polling,
//!   rate-limit backoff, commit status/check-run publishing, and strict SHA-checked merges.
//! - `kind`: [`kind::ForgeKind`], what `forge.kind` stands for on this machine: its token, the hosts
//!   that get it and the address of its API.

pub mod github;
pub mod kind;
pub mod port;
