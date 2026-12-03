//! See [`super`]. What a check knows of an adapter this binary builds.

use crate::Capabilities;

/// What `check` knows of an adapter this binary builds: the capabilities
/// it declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterFacts {
    pub capabilities: Capabilities,
}
