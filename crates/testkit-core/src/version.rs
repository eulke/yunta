//! The binary version a test works at in process, fixed, so no release moves what a test
//! fetches or draws.

use yunta_core::BinaryVersion;

/// The version every workspace a test makes in process says its binary has: the version
/// the design is drawn at, so the screen targets hold it whatever version the workspace is
/// at. Not the built binary's, which reads its own.
pub const FIXED_VERSION: BinaryVersion = BinaryVersion::from_static("0.0.5");
