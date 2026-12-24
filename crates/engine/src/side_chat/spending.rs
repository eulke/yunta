//! What asking costs a person: what a question reserves, and when there is room for one.

use yunta_domain::id::Timestamp;

/// 60,000 weighted tokens: a brief of a long run and a few files read take about a third of it.
/// It is charged when a question is asked, so two of them never share the room of one, and a
/// turn that passes it is interrupted.
pub(super) const RESERVATION: u64 = 60_000;

/// 24 hours, the day a person's ceiling is counted over. It slides, so nobody waits for a
/// midnight of another place.
pub(super) const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// 10 raw tokens for each weighted one: a token read from a cache weighs a tenth. Yunta's gateway
/// counts raw ones, so a turn inside its reservation never meets the gateway's limit.
const RAW_TOKENS_PER_WEIGHTED: u64 = 10;

/// What a person may spend in a day, `None` for as much as they ask. Zero is how the
/// configuration writes that there is no ceiling.
pub(super) fn day_ceiling(configured: u64) -> Option<u64> {
    (configured > 0).then_some(configured)
}

/// What a question takes of the day until its cost is known. A person whose whole day is less
/// than one reservation still asks once.
pub(super) fn reservation(ceiling: Option<u64>) -> u64 {
    ceiling.map_or(RESERVATION, |ceiling| ceiling.min(RESERVATION))
}

/// The raw tokens Yunta's gateway lets one question move.
pub(super) fn gateway_limit(reserved: u64) -> u64 {
    reserved.saturating_mul(RAW_TOKENS_PER_WEIGHTED)
}

/// When a question fits in the day again, given what was charged in it, oldest first. `None`
/// when it fits already.
pub(super) fn room_at(charges: &[(Timestamp, u64)], ceiling: Option<u64>) -> Option<Timestamp> {
    let ceiling = ceiling?;
    let needed = reservation(Some(ceiling));
    let fits = |spent: u64| spent.saturating_add(needed) <= ceiling;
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

    #[test]
    fn zero_is_no_ceiling_and_a_small_one_still_lets_a_person_ask() {
        assert_eq!(day_ceiling(0), None);
        assert_eq!(reservation(None), RESERVATION);
        assert_eq!(reservation(day_ceiling(1_000_000)), RESERVATION);
        assert_eq!(reservation(day_ceiling(20_000)), 20_000);
        assert_eq!(room_at(&[(at(0), u64::MAX)], None), None);
        assert_eq!(room_at(&[], Some(20_000)), None);
    }

    #[test]
    fn there_is_room_again_when_enough_of_the_day_has_passed() {
        let charges = [(at(0), 50_000), (at(10), 40_000), (at(20), 100_000)];
        assert_eq!(room_at(&charges, Some(250_000)), None);
        assert_eq!(room_at(&charges, Some(200_000)), Some(at(DAY_MS + 1)));
        assert_eq!(room_at(&charges, Some(160_000)), Some(at(10 + DAY_MS + 1)));
        assert_eq!(room_at(&charges, Some(100_000)), Some(at(20 + DAY_MS + 1)));
    }
}
