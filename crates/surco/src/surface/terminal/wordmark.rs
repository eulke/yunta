//! Yunta's two-row wordmark on a terminal, delegated to [`surco_cli::Terminal::wordmark`].

use super::Terminal;
use crate::adapt::wordmark_to_surco;
use crate::line::Line;

impl Terminal {
    /// The name in block letters across this look's width.
    pub fn wordmark(&self) -> Vec<Line> {
        self.cli().wordmark(&wordmark_to_surco())
    }
}

#[cfg(test)]
mod tests;
