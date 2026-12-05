//! Golden snapshot matrix and diffing harness, delegated to
//! [`surco_test::golden`] with Yunta's `YUNTA_BLESS=1` environment variable.

// A golden exists to fail a test, so a panic or an unwrap here is the
// failure itself, not a fallible path in production.
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

pub use surco_test::golden::{visible, Environment, ENVIRONMENTS, RICH};

/// Fails unless `actual` is what the golden at `path` holds — or, with
/// `YUNTA_BLESS=1`, writes `actual` there.
pub fn assert_golden(path: &Path, actual: &str) {
    surco_test::golden::assert_golden_with_env("YUNTA_BLESS", path, actual);
}
