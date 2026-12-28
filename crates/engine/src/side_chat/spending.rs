//! What asking costs a person: the day their limit counts over, and when there is room in it again.
//!
//! A question sets nothing aside. It starts while the day has room, is charged what it used each
//! time its CLI says so, and its turn ends where the day does. So the day of two questions asked
//! at once passes its limit by no more than what each used since its CLI last said it, and a
//! daemon that dies in the middle leaves the charge. The alternative, an amount each question
//! reserves, refuses one that would have fit.

use yunta_domain::id::Timestamp;
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::spend::{SpendLimit, Used};
use yunta_protocol::error::ProtocolError;

use crate::engine::{store_error_to_protocol, Engine};

/// 24 hours, the day a person's limit is counted over. It slides, so nobody waits for a midnight
/// of another place.
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// When a question fits in the `day` again, given what was charged in it, oldest first. `None`
/// when it fits already.
fn room_at(charges: &[(Timestamp, Used)], day: SpendLimit) -> Option<Timestamp> {
    let mut used = charges
        .iter()
        .fold(Used::default(), |sum, (_, used)| sum.plus(*used));
    day.reached(&used)?;
    charges.iter().find_map(|(at, charge)| {
        used = used.beyond(*charge);
        // The day includes its first instant, so the charge leaves it one after.
        (day.reached(&used).is_none()).then(|| at.saturating_add_millis(DAY_MS + 1))
    })
}

/// When there is room again, and what sets how much a day allows.
pub(super) fn room_words(at: Timestamp) -> String {
    let minute = jiff::Timestamp::from_millisecond(at.as_millis()).map_or_else(
        |_| "a later day".to_string(),
        // Whoever reads it can be anywhere.
        |at| at.strftime("%Y-%m-%d at %H:%M UTC").to_string(),
    );
    format!(
        "There is room again on {minute}. `side_chat.cost_per_day` and `side_chat.tokens_per_day` set how much a day allows."
    )
}

impl Engine {
    /// When a question of `person` fits in what `day` allows them again. `None` when it fits
    /// already.
    pub(super) fn side_chat_room(
        &self,
        person: &str,
        day: SpendLimit,
    ) -> Result<Option<Timestamp>, ProtocolError> {
        if day.is_none() {
            return Ok(None);
        }
        let charges = self
            .store_arc()
            .side_chat_charges(person, self.side_chat_day_start())
            .map_err(store_error_to_protocol)?;
        Ok(room_at(&charges, day))
    }

    /// What `person` used of what `day` allows them. `None` when it allows anything.
    pub(super) fn side_chat_meter(
        &self,
        person: &str,
        day: SpendLimit,
    ) -> Result<Option<Meter>, ProtocolError> {
        if day.is_none() {
            return Ok(None);
        }
        let spent = self
            .store_arc()
            .side_chat_day(person, self.side_chat_day_start())
            .map_err(store_error_to_protocol)?;
        Ok(Meter::read(Metered {
            spent,
            limit: day,
            ..Metered::default()
        }))
    }

    pub(super) fn side_chat_day_start(&self) -> Timestamp {
        self.now().saturating_add_millis(-DAY_MS)
    }
}

#[cfg(test)]
mod tests {
    use yunta_domain::spend::{Measure, Usd};

    use super::*;

    fn at(ms: i64) -> Timestamp {
        Timestamp::example().saturating_add_millis(ms)
    }

    fn used(cents: u64, tokens: u64) -> Used {
        Used {
            cost: Usd::from_micros(cents * Usd::CENT.micros()),
            tokens,
            unpriced_tokens: 0,
        }
    }

    #[test]
    fn there_is_room_again_when_enough_of_the_day_has_passed() {
        let charges = [
            (at(0), used(50, 5_000)),
            (at(10), used(40, 4_000)),
            (at(20), used(100, 10_000)),
        ];
        let cents = |cents: u64| SpendLimit::only(Measure::Cost, cents * Usd::CENT.micros());
        let tokens = |tokens| SpendLimit::only(Measure::Tokens, tokens);
        for (day, room) in [
            (SpendLimit::NONE, None),
            (cents(191), None),
            (cents(190), Some(at(DAY_MS + 1))),
            (cents(140), Some(at(10 + DAY_MS + 1))),
            (cents(100), Some(at(20 + DAY_MS + 1))),
            (tokens(19_001), None),
            (tokens(12_000), Some(at(10 + DAY_MS + 1))),
        ] {
            assert_eq!(room_at(&charges, day), room, "{day:?}");
        }
        assert_eq!(room_at(&[], cents(1)), None);
    }
}
