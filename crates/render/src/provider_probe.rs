//! Where the probe of one provider stands, for the screens that ask for one and wait.

use yunta_domain::mark::Mark;
use yunta_protocol::methods::ProviderProbeResult;

/// Not the provider's status: the status lists what stops a launch; the probe also proves each step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderProbe {
    Running,
    Answered(Box<ProviderProbeResult>),
    /// No answer came, and why.
    Failed(String),
}

impl ProviderProbe {
    /// An answer is `done` only when it says that the provider is ready.
    #[must_use]
    pub fn mark(&self) -> Mark {
        match self {
            Self::Running => Mark::Running,
            Self::Answered(result) if result.ready() => Mark::Done,
            Self::Answered(_) | Self::Failed(_) => Mark::Failed,
        }
    }
}
