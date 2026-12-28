//! The tokens a compiled double counts, which each writes as its CLI does.

/// What some requests used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spent {
    /// Sent and not read from the cache.
    pub input: u64,
    pub cached: u64,
    pub output: u64,
}

impl Spent {
    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            cached: self.cached.saturating_add(other.cached),
            output: self.output.saturating_add(other.output),
        }
    }

    #[must_use]
    pub fn total(self) -> u64 {
        self.input
            .saturating_add(self.cached)
            .saturating_add(self.output)
    }

    /// What a CLI that knows prices says it cost: ten dollars for a million tokens of any kind.
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // The counts of a script are small.
    pub fn dollars(self) -> f64 {
        self.total() as f64 / 100_000.0
    }
}
