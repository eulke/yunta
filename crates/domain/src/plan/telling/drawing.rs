//! The drawing of a plan with every place in it worked out, so no screen measures anything.

use super::super::card::{
    AmountChange, BranchView, LaneGapView, LaneView, MapScale, Painted, PieceLook, PieceView,
    PlaceView, RouteDayView, RouteLine, RouteMap, ScreenCaseView, ScreenItemView, ScreenView,
    Share, StageEnd, StageFlow, StagePlace, StagePlaceIs, StageView, StageWay, Tick, TreeAction,
    TreeResultView, UndoLook,
};
use super::super::figures::money;
use super::super::picture::{
    Amounts, Drawing, Fork, Lanes, Piece, PieceState, Route, Screen, Stage, StageBack, Stages, Tree,
};
use super::super::Amount;
use super::{texts, Teller};

/// The length of a degree of latitude on the ground, in kilometres.
const KM_PER_DEGREE: f64 = 111.32;

impl Teller<'_> {
    pub(super) fn paint(&self, drawing: &Drawing) -> Painted {
        match drawing {
            Drawing::Words(words) => Painted::Words {
                was: words.was.clone(),
                now: words.now.clone(),
            },
            Drawing::Screens(screens) => Painted::Screens {
                heads: self.sides(),
                today: screens.today.as_ref().map(|screen| self.screen(screen)),
                after: (screens.after.iter())
                    .map(|case| ScreenCaseView {
                        when: case.when.clone(),
                        screen: self.screen(&case.screen),
                    })
                    .collect(),
                choose: (screens.after.len() > 1).then(|| "See it when".to_owned()),
            },
            Drawing::Parts(parts) => Painted::Parts {
                parts: self.pieces(&parts.parts),
            },
            Drawing::Stages(stages) => self.stages(stages),
            Drawing::Lanes(lanes) => self.lanes(lanes),
            Drawing::Calendar => Painted::Calendar(self.steps()),
            Drawing::Route(route) => Painted::Route(draw_route(route)),
            Drawing::Amounts(amounts) => self.amounts(amounts),
            Drawing::Tree(tree) => self.tree(tree),
            Drawing::Fork(fork) => self.fork(fork),
            Drawing::Image(image) => Painted::Image {
                svg: image.svg.clone(),
                says: image.says.clone(),
            },
        }
    }

    /// The names of the two sides of a drawing that compares.
    fn sides(&self) -> Vec<String> {
        let [_, today, after] = self.outcome_heads();
        texts([today, after])
    }

    pub(super) fn pieces(&self, pieces: &[Piece]) -> Vec<PieceView> {
        let pieces = pieces.iter().map(|piece| {
            let (is, says) = match piece.is {
                PieceState::New => (PieceLook::New, "new"),
                PieceState::Changes => (PieceLook::Changes, "changes"),
                PieceState::AsToday => (PieceLook::AsToday, "as today"),
            };
            PieceView {
                name: piece.name.clone(),
                is,
                says: says.to_owned(),
                does: piece.does.clone(),
                steps: self.refs(&piece.steps),
            }
        });
        pieces.collect()
    }

    fn screen(&self, screen: &Screen) -> ScreenView {
        let items = screen.items.iter().map(|item| ScreenItemView {
            is: item.is,
            says: item.says.clone(),
            step: item.step.as_ref().and_then(|step| self.step_ref(step)),
        });
        ScreenView {
            name: screen.name.clone(),
            items: items.collect(),
        }
    }

    fn stages(&self, drawing: &Stages) -> Painted {
        let mut flows: Vec<String> = Vec::new();
        for flow in drawing.stages.iter().flat_map(|stage| &stage.flows) {
            if !flows.contains(&flow.does) {
                flows.push(flow.does.clone());
            }
        }
        let end = |name: &str| {
            let at = drawing.places.iter().position(|place| place == name);
            at.and_then(|at| u32::try_from(at).ok())
                .map_or(StageEnd::User, |at| StageEnd::Place { at })
        };
        let flow = |does: &str| {
            let at = flows.iter().position(|flow| flow == does);
            at.and_then(|at| u32::try_from(at).ok()).unwrap_or_default()
        };
        let uses = |stage: &Stage, place: &str| {
            let mut flows = stage.flows.iter();
            flows.any(|flow| flow.from == place || flow.to == place)
        };
        let stages = drawing.stages.iter().enumerate().map(|(at, stage)| {
            let places = drawing.places.iter().map(|place| {
                let before = drawing.stages.get(..at).unwrap_or_default();
                StagePlace {
                    name: place.clone(),
                    is: match () {
                        () if uses(stage, place) => StagePlaceIs::Used,
                        () if before.iter().any(|before| uses(before, place)) => StagePlaceIs::Idle,
                        () => StagePlaceIs::Absent,
                    },
                }
            });
            StageView {
                name: stage.name.clone(),
                says: stage.says.clone(),
                steps: self.refs(&stage.steps),
                places: places.collect(),
                flows: (stage.flows.iter())
                    .map(|it| StageFlow {
                        from: end(&it.from),
                        to: end(&it.to),
                        flow: flow(&it.does),
                    })
                    .collect(),
                way_back: way_back(&drawing.stages, at),
            }
        });
        Painted::Stages {
            user: drawing.user.clone(),
            stages: stages.collect(),
            flows,
        }
    }

    fn lanes(&self, drawing: &Lanes) -> Painted {
        let at = |moment: u64| Share::of(moment, drawing.end);
        let lanes = drawing.lanes.iter().map(|lane| LaneView {
            name: lane.name.clone(),
            says: lane.says.clone(),
            after: lane.after,
            steps: self.refs(&lane.steps),
            end: at(lane.at.iter().copied().max().unwrap_or(0)),
            at: lane.at.iter().copied().map(at).collect(),
            gap: lane.gap.as_ref().map(|gap| LaneGapView {
                from: at(gap.from),
                to: at(gap.to),
                says: gap.says.clone(),
            }),
        });
        Painted::Lanes {
            ticks: (drawing.ticks.iter())
                .map(|tick| Tick {
                    at: at(tick.at),
                    label: tick.label.clone(),
                })
                .collect(),
            lanes: lanes.collect(),
        }
    }

    fn amounts(&self, drawing: &Amounts) -> Painted {
        let rows = &drawing.rows;
        let both = rows.iter().flat_map(|row| [row.today, row.after]);
        let largest = both.map(size).max().unwrap_or(0);
        let bar = |amount: Amount| Share::of(size(amount), largest);
        let say = |amount: Amount| money(&drawing.sign, amount);
        let sum = |amounts: Vec<Amount>| Amount::sum(amounts).map_or_else(String::new, say);
        Painted::Amounts {
            heads: self.sides(),
            rows: (rows.iter())
                .map(|row| AmountChange {
                    what: row.what.clone(),
                    steps: self.refs(&row.steps),
                    today: say(row.today),
                    after: say(row.after),
                    today_bar: bar(row.today),
                    after_bar: bar(row.after),
                })
                .collect(),
            total: AmountChange {
                what: drawing.total.clone(),
                steps: Vec::new(),
                today: sum(rows.iter().map(|row| row.today).collect()),
                after: sum(rows.iter().map(|row| row.after).collect()),
                today_bar: Share::default(),
                after_bar: Share::default(),
            },
        }
    }

    fn tree(&self, drawing: &Tree) -> Painted {
        let builder = self.builder();
        let results = drawing.results.iter().map(|result| {
            let actions = self.refs(&result.steps).into_iter().map(|step| {
                let known = self.of.plan.step(&step.id);
                TreeAction {
                    what: known.map_or_else(String::new, |step| step.title.clone()),
                    who: (known.and_then(|step| step.who.clone()))
                        .unwrap_or_else(|| builder.to_owned()),
                    step,
                }
            });
            TreeResultView {
                what: result.what.clone(),
                measure: result.measure.clone(),
                actions: actions.collect(),
            }
        });
        Painted::Tree {
            goal: drawing.goal.clone(),
            today: drawing.today.clone(),
            results: results.collect(),
        }
    }

    fn fork(&self, drawing: &Fork) -> Painted {
        let branches = drawing.branches.iter().map(|branch| BranchView {
            answer: branch.answer.clone(),
            then: branch.then.clone(),
            odd: branch.odd,
        });
        Painted::Fork {
            question: drawing.question.clone(),
            step: drawing.step.as_ref().and_then(|step| self.step_ref(step)),
            branches: branches.collect(),
        }
    }

    /// Who builds the steps nobody else does.
    pub(super) fn builder(&self) -> &str {
        let builder = self.of.ahead.and_then(|ahead| ahead.builder.as_deref());
        builder.unwrap_or("an agent")
    }
}

/// The way back under the moment `at`: said by the first of those in a row that share it.
fn way_back(stages: &[Stage], at: usize) -> Option<StageWay> {
    let here = stages.get(at)?.way_back.as_ref()?;
    let same = |stage: &&Stage| stage.way_back.as_ref() == Some(here);
    let said = at.checked_sub(1).and_then(|before| stages.get(before));
    let covers = match said.filter(same) {
        Some(_) => 0,
        None => stages.iter().skip(at).take_while(same).count(),
    };
    let (says, undo) = match here {
        StageBack::Open(says) => (says, UndoLook::Free),
        StageBack::Closed(says) => (says, UndoLook::Never),
    };
    Some(StageWay {
        says: says.clone(),
        undo,
        covers: u32::try_from(covers).unwrap_or_default(),
    })
}

fn size(amount: Amount) -> u64 {
    amount.hundredths().unsigned_abs()
}

/// A stretch of ground: how far each side of it is, in kilometres from the equator and from the
/// first meridian, with north up.
struct Ground {
    left: f64,
    top: f64,
    wide: f64,
    high: f64,
}

impl Ground {
    /// Around every place, with room for their names, and never so thin that the names of two
    /// places run into each other.
    fn around(places: &[(f64, f64)]) -> Self {
        /// The room on each side, as a part of the longest one.
        const MARGIN: f64 = 0.18;
        /// A single place, or two that are the same, still need some ground around them.
        const LEAST_KM: f64 = 1.0;
        /// The thinnest map: a side is at least this part of the other.
        const THINNEST: f64 = 0.55;
        let ends = |of: fn(&(f64, f64)) -> f64| {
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

/// A part of one as a share. Anything outside goes to the nearest end.
fn share(part: f64) -> Share {
    let whole = f64::from(Share::WHOLE.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Between 0 and 10,000.
    let share = (part * whole).round().clamp(0.0, whole) as u16;
    Share(share)
}

fn draw_route(route: &Route) -> RouteMap {
    let latitudes = route.places.iter().map(|place| place.lat.degrees());
    let count = f64::from(u32::try_from(route.places.len()).unwrap_or(1).max(1));
    // A degree of longitude is shorter the further it is from the equator.
    let narrower = (latitudes.sum::<f64>() / count).to_radians().cos();
    let longitudes: Vec<f64> = (route.places.iter())
        .map(|place| place.lon.degrees())
        .collect();
    let places = route.places.iter().zip(side_by_side(&longitudes));
    let on_ground = places.map(|(place, longitude)| {
        let east = longitude * narrower * KM_PER_DEGREE;
        (east, -place.lat.degrees() * KM_PER_DEGREE)
    });
    let on_ground: Vec<(f64, f64)> = on_ground.collect();
    let ground = Ground::around(&on_ground);
    let place_of = |name: &str| route.places.iter().position(|place| place.name == name);

    let mut pins: Vec<Vec<u32>> = vec![Vec::new(); route.places.len()];
    let mut last = 0;
    let days = route.days.iter().map(|day| {
        let rows = day.rows.iter().map(|row| {
            let at = row.place.as_deref().and_then(place_of);
            let pin = at.and_then(|at| pins.get_mut(at)).map(|pins| {
                last += 1;
                pins.push(last);
                last
            });
            RouteLine {
                at: row.at.clone(),
                what: row.what.clone(),
                pin,
            }
        });
        let rows = rows.collect();
        let path = day.path.iter().filter_map(|name| place_of(name));
        RouteDayView {
            name: day.name.clone(),
            path: path.filter_map(|at| u32::try_from(at).ok()).collect(),
            rows,
        }
    });
    let days = days.collect();
    let places = route.places.iter().zip(&on_ground).zip(pins);
    let places = places.map(|((place, (x, y)), pins)| PlaceView {
        name: place.name.clone(),
        x: share((x - ground.left) / ground.wide),
        y: share((y - ground.top) / ground.high),
        pins,
    });
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Under 2 × 10,000.
    let shape = (ground.wide / ground.high * f64::from(Share::WHOLE.0)).round() as u32;
    RouteMap {
        shape,
        places: places.collect(),
        days,
        scale: scale(ground.wide),
    }
}

/// The longest round distance that fits in a quarter of a map this many kilometres wide.
fn scale(wide: f64) -> MapScale {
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
    let fits = ROUND.into_iter().find(|(km, _)| *km <= wide / 4.0);
    let (km, says) = fits.unwrap_or((0.05, "50 m"));
    MapScale {
        width: share(km / wide),
        says: says.to_owned(),
    }
}
