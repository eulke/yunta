//! What an agent a test scripts by itself says it used, for a test that reads the count and not
//! how a CLI writes it.

use yunta_domain::spend::{TokenTotals, Usd};
use yunta_providers::port::{ModelUsage, RequestUsage, TurnUsage};

/// This many tokens, sent and not in the cache.
fn sent(tokens: u64) -> TokenTotals {
    TokenTotals {
        uncached_input: tokens,
        ..TokenTotals::default()
    }
}

/// A whole turn, by a model its CLI does not name.
#[must_use]
pub fn turn_of(tokens: u64) -> TurnUsage {
    turn_at(tokens, None)
}

/// The same, with what its CLI says it cost.
#[must_use]
pub fn turn_at(tokens: u64, reported: impl Into<Option<Usd>>) -> TurnUsage {
    TurnUsage {
        models: vec![ModelUsage {
            model: None,
            tokens: sent(tokens),
            reported: reported.into(),
        }],
        ..TurnUsage::default()
    }
}

/// A request of a turn under way, by a model its CLI does not name.
#[must_use]
pub fn request_of(tokens: u64) -> RequestUsage {
    RequestUsage {
        tokens: sent(tokens),
        context: tokens,
        ..RequestUsage::default()
    }
}
