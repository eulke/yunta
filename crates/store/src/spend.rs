//! What was used, as a row holds it: whole numbers, with the dollars in millionths.
//!
//! A day, a month and a side question hold a [`Used`], which is added to or replaced. The row of
//! a run holds what the fold says of its log, written again whenever a turn ends and never added
//! to. The rejected alternative, adding each turn to the row, rounds the dollars of every turn: a
//! turn that costs less than half a millionth adds nothing, and a run of a thousand of them
//! would cost nothing. SQLite, which keeps no folded state between events, keeps [`RunTurns`]
//! beside those figures, so the end of a turn costs the same in a long run as in a short one.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use yunta_domain::event::{Event, TurnAllocation};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::SessionId;
use yunta_domain::metrics::EconomicsMetrics;
use yunta_domain::spend::{Spend, Usd, Used};

use crate::voice::{from_column, to_column};

/// `cost_micros`, `tokens` and `unpriced_tokens`.
pub(crate) fn used_to_columns(used: &Used) -> [i64; 3] {
    [used.cost.micros(), used.tokens, used.unpriced_tokens].map(to_column)
}

/// Reads what [`used_to_columns`] wrote.
fn used_from_columns(columns: [i64; 3]) -> Used {
    let [cost_micros, tokens, unpriced_tokens] = columns.map(from_column);
    Used {
        cost: Usd::from_micros(cost_micros),
        tokens,
        unpriced_tokens,
    }
}

/// Reads the first three columns of a row of SQLite.
pub(crate) fn used_in_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Used> {
    Ok(used_from_columns([row.get(0)?, row.get(1)?, row.get(2)?]))
}

/// Reads the first three columns of a row of PostgreSQL.
pub(crate) fn used_in_pg_row(row: &tokio_postgres::Row) -> Used {
    used_from_columns([row.get(0), row.get(1), row.get(2)])
}

/// What the turns of a run say up to an event of its log: what those that ended used, and the
/// ones that did not. The fold needs no more to say whose charge the next one is.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct RunTurns {
    spent: Spend,
    open: BTreeMap<SessionId, (u64, TurnAllocation)>,
}

impl RunTurns {
    pub(crate) fn of(state: &RunState) -> Self {
        Self {
            spent: state.spent(),
            open: state.allocations.clone(),
        }
    }

    /// The same once `event` is in the log.
    pub(crate) fn then(mut self, event: &Event) -> Self {
        let before = RunState {
            allocations: self.open,
            ..RunState::default()
        };
        let after = fold(before, event);
        self.spent.merge(&after.spent());
        Self {
            spent: self.spent,
            open: after.allocations,
        }
    }

    pub(crate) fn columns(&self) -> [i64; 5] {
        run_to_columns(&self.spent)
    }
}

/// The columns of a run: those of its [`Used`], then `input_tokens` and `cache_read_tokens`.
pub(crate) fn run_to_columns(spent: &Spend) -> [i64; 5] {
    let [cost_micros, tokens, unpriced_tokens] = used_to_columns(&spent.used());
    let kinds = spent.tokens();
    [
        cost_micros,
        tokens,
        unpriced_tokens,
        to_column(kinds.input()),
        to_column(kinds.cache_read),
    ]
}

/// The columns of [`run_to_columns`] added up over many runs, `priced_runs` of which used
/// something with a price. The average is of those alone: a run whose cost nobody knows is not a
/// run that cost nothing.
pub(crate) fn economics_of_runs(columns: [i64; 5], priced_runs: i64) -> EconomicsMetrics {
    let [cost_micros, tokens, unpriced_tokens, input_tokens, cache_read_tokens] =
        columns.map(from_column);
    EconomicsMetrics {
        cost: Usd::from_micros(cost_micros),
        tokens,
        unpriced_tokens,
        input_tokens,
        cache_read_tokens,
        avg_cost_per_run: Usd::from_micros(
            cost_micros
                .checked_div(from_column(priced_runs))
                .unwrap_or(0),
        ),
    }
}
