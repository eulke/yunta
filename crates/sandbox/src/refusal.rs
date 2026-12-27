//! Why a box refuses something.
//!
//! A program that meets a limit of its box prints `Operation not permitted`, `No such file or
//! directory` or nothing at all, and none of them says that a rule decided it. So every rule that
//! refuses carries the [`Limit`] it holds. macOS writes it to the log of the system with each
//! refusal, beside the name of the box: the [`crate::process::ProcessMark`] of its launch.

/// What a rule of a box holds back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Limit {
    /// A write outside the folders of the box.
    Write,
    /// A write to a file inside those folders that the run protects.
    Protected,
    /// A path the box does not see. It answers that it does not exist.
    Hidden,
    /// A symbolic link in the place of a writable folder, which the next box would follow.
    Link,
    /// The network, this machine's own ports and sockets included.
    Network,
    /// A process that is not of the box.
    Process,
    /// A service or an operation of the system.
    System,
}

impl Limit {
    pub const ALL: [Self; 7] = [
        Self::Write,
        Self::Protected,
        Self::Hidden,
        Self::Link,
        Self::Network,
        Self::Process,
        Self::System,
    ];

    /// The word for it in the rules of a box and in the log of the system.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Protected => "protected",
            Self::Hidden => "hidden",
            Self::Link => "link",
            Self::Network => "network",
            Self::Process => "process",
            Self::System => "system",
        }
    }
}
