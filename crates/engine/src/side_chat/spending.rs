//! What asking costs a person: what a question reserves, and when there is room for one.

use yunta_domain::id::Timestamp;
use yunta_store::side_chat::SideChatDay;

/// 60,000 weighted tokens: a brief of a long run and a few files read take about a third of it.
/// It is charged when a question is asked, so two of them never share the room of one, and a
/// turn that passes it is interrupted.
const RESERVATION: u64 = 60_000;

/// 20,000 weighted tokens: that brief and those files, read once.
const LEAST_RESERVATION: u64 = 20_000;

/// 24 hours, the day a person's ceiling is counted over. It slides, so nobody waits for a
/// midnight of another place.
pub(super) const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// 10 raw tokens for each weighted one: a token read from a cache weighs a tenth. Yunta's gateway
/// counts raw ones, so a turn inside its reservation never meets the gateway's limit.
const RAW_TOKENS_PER_WEIGHTED: u64 = 10;

/// Zero is how the configuration writes that there is no ceiling.
pub(super) fn day_of(configured: u64) -> SideChatDay {
    SideChatDay {
        ceiling: (configured > 0).then_some(configured),
        question: RESERVATION,
        least: LEAST_RESERVATION,
    }
}

pub(super) fn gateway_limit(reserved: u64) -> u64 {
    reserved.saturating_mul(RAW_TOKENS_PER_WEIGHTED)
}

/// When a question fits in the day again, given what was charged in it, oldest first. `None`
/// when it fits already.
pub(super) fn room_at(charges: &[(Timestamp, u64)], day: SideChatDay) -> Option<Timestamp> {
    let fits = |spent: u64| day.reserves(spent).is_some();
    let mut spent = charges
        .iter()
        .fold(0_u64, |sum, (_, tokens)| sum.saturating_add(*tokens));
    if fits(spent) {
        return None;
    }
    charges.iter().find_map(|(at, tokens)| {
        spent = spent.saturating_sub(*tokens);
        // The day includes its first instant, so the charge leaves it one after.
        fits(spent).then(|| at.saturating_add_millis(DAY_MS + 1))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: i64) -> Timestamp {
        Timestamp::example().saturating_add_millis(ms)
    }

    /// A question takes its whole reservation, or what is left of the day while that is enough
    /// for an answer. A day of less than that still has one question in it.
    #[test]
    fn a_question_goes_on_with_what_is_left_of_the_day() {
        for (configured, spent, reserved) in [
            (0, u64::MAX, Some(60_000)),
            (1_000_000, 0, Some(60_000)),
            (1_000_000, 960_000, Some(40_000)),
            (1_000_000, 980_000, Some(20_000)),
            (1_000_000, 980_001, None),
            (50_000, 1_000, Some(49_000)),
            (5_000, 0, Some(5_000)),
            (5_000, 1, None),
        ] {
            assert_eq!(
                day_of(configured).reserves(spent),
                reserved,
                "{spent} of {configured}"
            );
        }
    }

    #[test]
    fn there_is_room_again_when_enough_of_the_day_has_passed() {
        let charges = [(at(0), 50_000), (at(10), 40_000), (at(20), 100_000)];
        let room = |configured| room_at(&charges, day_of(configured));
        assert_eq!(room(0), None);
        assert_eq!(room(210_000), None);
        assert_eq!(room(200_000), Some(at(DAY_MS + 1)));
        assert_eq!(room(155_000), Some(at(10 + DAY_MS + 1)));
        assert_eq!(room(100_000), Some(at(20 + DAY_MS + 1)));
        assert_eq!(room_at(&[], day_of(5_000)), None);
    }
}
