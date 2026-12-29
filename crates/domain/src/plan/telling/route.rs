//! The map of a route: where each place stands, and where its number and its name go.
//!
//! Nothing on it covers another thing, whatever the plan says, so a screen draws what is here and
//! measures nothing. Two marks too near each other move apart, and a name with no free side stays
//! out: the rows of the days say it, or the day says its path. A place has one number, however many
//! times the days come back to it. The alternative, a number for each time, buries the place where
//! everybody sleeps.

use std::collections::BTreeMap;

use super::super::card::{
    Anchor, DayShade, MapScale, PlaceLabel, PlaceView, RouteDayView, RouteLine, RouteMap, RoutePin,
    Spot, WayView,
};
use super::super::picture::{Place, Route};

/// Points of the width of a map: a pixel each, in the column a map has beside its days.
const WIDE: f64 = 252.0;
/// Points from the middle of a number to the end of its rim: its circle holds two digits.
const NUMBER: f64 = 10.0;
/// The same for the dot of a place nothing happens at.
const DOT: f64 = 4.0;
/// Points between two marks, which are enough to see two of them.
const APART: f64 = 2.0;
/// Rounds of moving marks apart: a dozen of them in one spot need a few tens.
const ROUNDS: usize = 500;
/// Points two marks may lack to be apart: far less than a screen shows.
const NOTHING: f64 = 0.1;
/// Points from the edge of the map to a mark or to a name: what touches it reads as cut.
const EDGE: f64 = 2.0;
/// Points a way that was already taken bends to the side, so that both are seen.
const BEND: f64 = 22.0;
/// Points of the width of a letter of a name.
const LETTER: f64 = 6.0;
/// Points of the height of a line of names.
const LINE: f64 = 13.0;
/// Points a letter goes under the line it stands on.
const UNDER: f64 = 3.0;
/// Pieces a way is looked at in: none is longer than a name is high.
const PIECES: u32 = 24;

type Point = (f64, f64);

pub(super) fn draw(route: &Route) -> RouteMap {
    let ground = Ground::around(&route.places);
    let high = (WIDE * ground.high / ground.wide).round();
    let place_of = |name: &str| route.places.iter().position(|place| place.name == name);
    let pins = pins(route);
    let radius = |place: usize| {
        if pins.contains_key(&place) {
            NUMBER
        } else {
            DOT
        }
    };
    let marks = ground
        .places
        .iter()
        .enumerate()
        .map(|(at, (east, south))| Mark {
            at: (
                (east - ground.left) / ground.wide * WIDE,
                (south - ground.top) / ground.high * high,
            ),
            radius: radius(at),
        });
    let marks = apart(marks.collect(), high);

    let index = |place: usize| u32::try_from(place).unwrap_or_default();
    let days = route.days.iter().map(|day| RouteDayView {
        name: day.name.clone(),
        path: day
            .path
            .iter()
            .filter_map(|name| place_of(name))
            .map(index)
            .collect(),
        goes: None,
        rows: (day.rows.iter())
            .map(|row| RouteLine {
                at: row.at.clone(),
                what: row.what.clone(),
                place: row.place.as_deref().and_then(place_of).map(index),
            })
            .collect(),
    });
    let mut days: Vec<_> = days.collect();
    let ways = ways(&days, &marks, high);

    let mut map = Map {
        ways: &ways,
        high,
        taken: marks.iter().map(Mark::area).collect(),
    };
    // The places the rows name go first, by their number: theirs are the names a person looks for.
    let mut order: Vec<usize> = (0..marks.len()).collect();
    order.sort_by_key(|place| pins.get(place).map_or(u32::MAX, |pin| pin.number));
    let mut labels = BTreeMap::new();
    for place in order {
        if let (Some(mark), Some(it)) = (marks.get(place), route.places.get(place)) {
            labels.extend(map.name(&it.name, mark).map(|label| (place, label)));
        }
    }
    let places = route.places.iter().zip(&marks).enumerate();
    let places = places.map(|(at, (place, mark))| PlaceView {
        name: place.name.clone(),
        at: spot(mark.at),
        pin: pins.get(&at).copied(),
        label: labels.remove(&at),
    });
    let places: Vec<_> = places.collect();
    for day in &mut days {
        let path = day.path.iter();
        let path = path.filter_map(|place| places.get(*place as usize));
        let path: Vec<&PlaceView> = path.collect();
        if path.iter().any(|it| it.pin.is_none() && it.label.is_none()) {
            let names: Vec<&str> = path.iter().map(|it| it.name.as_str()).collect();
            day.goes = Some(names.join(" → "));
        }
    }
    RouteMap {
        wide: whole(WIDE),
        high: whole(high),
        places,
        ways: ways.iter().map(Way::view).collect(),
        scale: map.scale(ground.wide),
        days,
    }
}

/// The number of each place that a row names, in the order the rows do.
fn pins(route: &Route) -> BTreeMap<usize, RoutePin> {
    let mut pins = BTreeMap::new();
    let mut number = 0;
    for (nth, day) in route.days.iter().enumerate() {
        let shade = DayShade::of(nth, route.days.len());
        for name in day.rows.iter().filter_map(|row| row.place.as_ref()) {
            let place = route.places.iter().position(|place| place.name == *name);
            place.map(|place| {
                pins.entry(place).or_insert_with(|| {
                    number += 1;
                    RoutePin { number, shade }
                })
            });
        }
    }
    pins
}

/// A place on the map, as wide as what marks it.
#[derive(Debug, Clone, Copy)]
struct Mark {
    at: Point,
    radius: f64,
}

impl Mark {
    fn area(&self) -> Area {
        let ((x, y), radius) = (self.at, self.radius);
        Area {
            left: x - radius,
            top: y - radius,
            right: x + radius,
            bottom: y + radius,
        }
    }

    /// Moves it by so much, and no further than the edge of a map this high.
    fn move_by(&mut self, (across, down): Point, high: f64) {
        let room = self.radius + EDGE;
        self.at = (
            (self.at.0 + across).clamp(room, WIDE - room),
            (self.at.1 + down).clamp(room, high - room),
        );
    }
}

/// The marks with the ones that fall over each other apart, each as near its place as it can be.
fn apart(mut marks: Vec<Mark>, high: f64) -> Vec<Mark> {
    for mark in &mut marks {
        mark.move_by((0.0, 0.0), high);
    }
    for _ in 0..ROUNDS {
        let mut settled = true;
        for nth in 1..marks.len() {
            let (before, rest) = marks.split_at_mut(nth);
            let Some(mark) = rest.first_mut() else { break };
            for other in before {
                let (across, down) = (mark.at.0 - other.at.0, mark.at.1 - other.at.1);
                let far = across.hypot(down);
                let lacks = mark.radius + other.radius + APART - far;
                if lacks <= NOTHING {
                    continue;
                }
                settled = false;
                // Two in one spot part in a direction that no other two of them take.
                let (across, down) = if far > NOTHING {
                    (across / far, down / far)
                } else {
                    f64::from(u32::try_from(nth).unwrap_or_default()).sin_cos()
                };
                let half = lacks / 2.0;
                mark.move_by((across * half, down * half), high);
                other.move_by((-across * half, -down * half), high);
            }
        }
        if settled {
            break;
        }
    }
    marks
}

/// The way of a day from a place to the next one, drawn towards the point it goes `by`.
struct Way {
    shade: DayShade,
    from: Point,
    by: Point,
    to: Point,
}

impl Way {
    /// The point of it at a part of its length.
    fn at(&self, part: f64) -> Point {
        let rest = 1.0 - part;
        let along = |from: f64, by: f64, to: f64| {
            rest * rest * from + 2.0 * rest * part * by + part * part * to
        };
        (
            along(self.from.0, self.by.0, self.to.0),
            along(self.from.1, self.by.1, self.to.1),
        )
    }

    fn view(&self) -> WayView {
        WayView {
            shade: self.shade,
            from: spot(self.from),
            by: spot(self.by),
            to: spot(self.to),
        }
    }
}

/// The way of each day from place to place. One that was already taken bends to the side.
fn ways(days: &[RouteDayView], marks: &[Mark], high: f64) -> Vec<Way> {
    let mut taken: BTreeMap<(u32, u32), u16> = BTreeMap::new();
    let mut ways = Vec::new();
    for (nth, day) in days.iter().enumerate() {
        for (from, to) in day.path.iter().zip(day.path.iter().skip(1)) {
            let pair = (*from.min(to), *from.max(to));
            let ends = (marks.get(pair.0 as usize), marks.get(pair.1 as usize));
            let (Some(from), Some(to)) = ends else {
                continue;
            };
            if pair.0 == pair.1 {
                continue;
            }
            let times = taken.entry(pair).or_default();
            let before = std::mem::replace(times, *times + 1);
            let side = if before % 2 == 1 { 1.0 } else { -1.0 };
            let bend = BEND * f64::from(before.div_ceil(2)) * side;
            let (from, to) = (from.at, to.at);
            let (across, down) = (to.0 - from.0, to.1 - from.1);
            let length = across.hypot(down).max(1.0);
            let by = (
                f64::midpoint(from.0, to.0) - down / length * bend,
                f64::midpoint(from.1, to.1) + across / length * bend,
            );
            ways.push(Way {
                shade: DayShade::of(nth, days.len()),
                from,
                by: (by.0.clamp(0.0, WIDE), by.1.clamp(0.0, high)),
                to,
            });
        }
    }
    ways
}

#[derive(Debug, Clone, Copy)]
struct Area {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Area {
    fn covers(&self, other: &Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }

    /// How much of the ways is under it, in pieces of them.
    fn hides(&self, ways: &[Way]) -> usize {
        let within =
            |(x, y): &Point| *x > self.left && *x < self.right && *y > self.top && *y < self.bottom;
        let pieces = |way: &Way| {
            let parts = (0..=PIECES).map(|piece| f64::from(piece) / f64::from(PIECES));
            parts.map(|part| way.at(part)).filter(within).count()
        };
        ways.iter().map(pieces).sum()
    }
}

/// What a map has taken so far, for what comes next to find its room.
struct Map<'a> {
    ways: &'a [Way],
    high: f64,
    taken: Vec<Area>,
}

impl Map<'_> {
    fn is_free(&self, area: &Area) -> bool {
        area.left >= EDGE
            && area.top >= EDGE
            && area.right <= WIDE - EDGE
            && area.bottom <= self.high - EDGE
            && !self.taken.iter().any(|taken| taken.covers(area))
    }

    /// Takes the first of the free ones that hides least of the ways.
    fn take<T>(&mut self, from: impl IntoIterator<Item = (T, Area)>) -> Option<T> {
        let free = from.into_iter().filter(|(_, area)| self.is_free(area));
        let (one, area) = free.min_by_key(|(_, area)| area.hides(self.ways))?;
        self.taken.push(area);
        Some(one)
    }

    /// Where the name of the place at `mark` goes, when a side of it is free.
    fn name(&mut self, name: &str, mark: &Mark) -> Option<PlaceLabel> {
        /// Points from a mark to the letters of its name.
        const BESIDE: f64 = 4.0;
        let (area, (x, y)) = (mark.area(), mark.at);
        let wide = width_of(name);
        let (over, under) = (area.top - BESIDE, area.bottom + LINE - 1.0);
        // Beside its mark it goes no further up or down than the map.
        let beside = (y + BESIDE).clamp(EDGE + LINE - UNDER, self.high - EDGE - UNDER);
        let sides = [
            (Anchor::Middle, x, over),
            (Anchor::Middle, x, under),
            (Anchor::End, area.left - BESIDE, beside),
            (Anchor::Start, area.right + BESIDE, beside),
            (Anchor::End, area.right, over),
            (Anchor::Start, area.left, over),
            (Anchor::End, area.right, under),
            (Anchor::Start, area.left, under),
        ];
        let sides = sides.into_iter().map(|(anchor, x, y)| {
            let left = match anchor {
                Anchor::Start => x,
                Anchor::Middle => x - wide / 2.0,
                Anchor::End => x - wide,
            };
            let area = Area {
                left,
                top: y - LINE + UNDER,
                right: left + wide,
                bottom: y + UNDER,
            };
            let at = spot((x, y));
            (PlaceLabel { at, anchor }, area)
        });
        self.take(sides)
    }

    /// The longest round distance that fits in a quarter of a map of so many kilometres, in the
    /// first free corner.
    fn scale(&mut self, kilometres: f64) -> Option<MapScale> {
        /// Points from the line of the scale to the sides of the map.
        const ASIDE: f64 = 14.0;
        /// Points from that line to the bottom of the map.
        const LOW: f64 = 12.0;
        /// Points from the top of the map to it, with its words over it.
        const TALL: f64 = 22.0;
        /// The round distances a person reads at a glance, in kilometres.
        const ROUND: [(f64, &str); 16] = [
            (5_000.0, "5,000 km"),
            (2_000.0, "2,000 km"),
            (1_000.0, "1,000 km"),
            (500.0, "500 km"),
            (200.0, "200 km"),
            (100.0, "100 km"),
            (50.0, "50 km"),
            (20.0, "20 km"),
            (10.0, "10 km"),
            (5.0, "5 km"),
            (2.0, "2 km"),
            (1.0, "1 km"),
            (0.5, "500 m"),
            (0.2, "200 m"),
            (0.1, "100 m"),
            (0.05, "50 m"),
        ];
        let fits = ROUND.into_iter().find(|(km, _)| *km <= kilometres / 4.0);
        let (km, says) = fits.unwrap_or((0.05, "50 m"));
        let long = km / kilometres * WIDE;
        let wide = long.max(width_of(says));
        let (right, bottom) = (WIDE - ASIDE - long, self.high - LOW);
        let corners = [
            (right, bottom),
            (ASIDE, bottom),
            (right, TALL),
            (ASIDE, TALL),
        ];
        let corners = corners.into_iter().map(|(left, y)| {
            let middle = left + long / 2.0;
            let area = Area {
                left: middle - wide / 2.0,
                top: y - TALL + UNDER,
                right: middle + wide / 2.0,
                bottom: y + UNDER,
            };
            ((left, y), area)
        });
        let at = self.take(corners)?;
        Some(MapScale {
            at: spot(at),
            wide: whole(long),
            says: says.to_owned(),
        })
    }
}

/// The ground of a map: how far each side of it and each place are, in kilometres from the equator
/// and from the first meridian, with north up.
struct Ground {
    left: f64,
    top: f64,
    wide: f64,
    high: f64,
    places: Vec<Point>,
}

impl Ground {
    /// Around every place, with room for their names, and never so thin that the names of two
    /// places run into each other.
    fn around(places: &[Place]) -> Self {
        /// The length of a degree of latitude on the ground, in kilometres.
        const KM_PER_DEGREE: f64 = 111.32;
        /// The room on each side, as a part of the longest one.
        const MARGIN: f64 = 0.18;
        /// A single place, or two that are the same, still need some ground around them.
        const LEAST_KM: f64 = 1.0;
        /// The thinnest map: a side is at least this part of the other.
        const THINNEST: f64 = 0.55;
        let latitudes = places.iter().map(|place| place.lat.degrees());
        let count = f64::from(u32::try_from(places.len()).unwrap_or(1).max(1));
        // A degree of longitude is shorter the further it is from the equator.
        let narrower = (latitudes.sum::<f64>() / count).to_radians().cos();
        let longitudes: Vec<f64> = places.iter().map(|place| place.lon.degrees()).collect();
        let places = places.iter().zip(side_by_side(&longitudes));
        let places = places.map(|(place, longitude)| {
            let east = longitude * narrower * KM_PER_DEGREE;
            (east, -place.lat.degrees() * KM_PER_DEGREE)
        });
        let places: Vec<Point> = places.collect();
        let ends = |of: fn(&Point) -> f64| {
            let all = places.iter().map(of);
            let low = all.clone().fold(f64::INFINITY, f64::min);
            (low, all.fold(f64::NEG_INFINITY, f64::max))
        };
        let ((left, right), (top, bottom)) = (ends(|it| it.0), ends(|it| it.1));
        let longest = (right - left).max(bottom - top).max(LEAST_KM);
        let room = longest * MARGIN;
        let wide = (right - left + 2.0 * room).max(longest * THINNEST);
        let high = (bottom - top + 2.0 * room).max(longest * THINNEST);
        Self {
            left: f64::midpoint(left, right) - wide / 2.0,
            top: f64::midpoint(top, bottom) - high / 2.0,
            wide,
            high,
            places,
        }
    }
}

/// Longitudes that go on from one another. Two places at the sides of the line where the day
/// changes are near, though one is at 179° and the other at -179°. The map begins after the widest
/// stretch with no place in it.
fn side_by_side(longitudes: &[f64]) -> Vec<f64> {
    /// All the way around.
    const AROUND: f64 = 360.0;
    let mut sorted = longitudes.to_vec();
    sorted.sort_by(f64::total_cmp);
    let (Some(first), Some(last)) = (sorted.first(), sorted.last()) else {
        return sorted;
    };
    let (mut begins, mut widest) = (*first, first + AROUND - last);
    for pair in sorted.windows(2) {
        if let [west, east] = pair {
            if east - west > widest {
                (begins, widest) = (*east, east - west);
            }
        }
    }
    let after = |longitude: &f64| match *longitude < begins {
        true => longitude + AROUND,
        false => *longitude,
    };
    longitudes.iter().map(after).collect()
}

/// How many points of a line a text takes. From the Hangul on, letters are as wide as they are high.
fn width_of(text: &str) -> f64 {
    let letters = text.chars().map(|letter| match letter {
        ..='\u{10ff}' => LETTER,
        _ => LETTER * 2.0,
    });
    letters.sum()
}

fn spot((x, y): Point) -> Spot {
    Spot {
        x: whole(x),
        y: whole(y),
    }
}

fn whole(points: f64) -> u16 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Inside of a map.
    let whole = points.round().clamp(0.0, f64::from(u16::MAX)) as u16;
    whole
}
