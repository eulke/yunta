//! Forge port abstraction for pull requests, external gate queries, and test doubles.
//!
//! Its map:
//!
//! - `port`: [`port::ForgePort`] trait, [`port::PullRequestState`], [`port::PullRequestRecord`], and [`port::InMemoryForge`].

pub mod port;
