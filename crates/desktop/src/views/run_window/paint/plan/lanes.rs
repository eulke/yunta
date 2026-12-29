//! The line of time beside the steps: a lane for each row, with the stretches it takes.
//!
//! The rows say when each thing happens in words, so what is drawn here is for the eye alone, and
//! only the names of the axis are text.

use gpui::{
    canvas, div, fill, linear_color_stop, linear_gradient, point, prelude::*, px, quad, relative,
    size, AnyElement, App, Background, BorderStyle, Bounds, Context, Div, Edges, FontWeight, Hsla,
    PathBuilder, Pixels, Point, Role, SharedString, Stateful, Window,
};
use yunta_domain::plan::card::{LaneBar, LaneKey, LaneMark, Share, Tick};

use super::super::super::plan::Lanes;
use super::marks::{letters, named, widest};
use super::{RunWindowView, Sheet};
use crate::theme::DesktopTheme;

/// Narrower than this a stretch is hard to see.
const THINNEST: f32 = 6.;

/// Two that touch are two: a try, and the next one.
const APART: f32 = 2.;

/// How tall a stretch is.
const TALL: f32 = 10.;

/// How tall the letters of an axis are: under the ones of the rows it measures.
pub(super) const ON_THE_AXIS: f32 = 11.5;

/// The least between two names of an axis, where they still read as two.
const BETWEEN_NAMES: f32 = 6.;

/// How tall a line of names is, and so how far under one the next one goes: they never touch.
pub(super) const LINE_OF_NAMES: f32 = 17.;

/// The air at each side of `now`, whose ground covers the line under it.
const AROUND_NOW: f32 = 4.;

/// The diamond of a person, as wide as the icon that names them.
const YOU: f32 = 13.;

/// The air between a row and its lane.
const BESIDE_A_LANE: f32 = 18.;

/// The line cut where its bars start and end.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stretch {
    share: u16,
    /// `None` where nothing happens.
    mark: Option<LaneMark>,
}

/// Each bar takes what is left by the ones before it, so that two that touch stay apart and the
/// last one ends inside the line.
fn stretches(bars: &[LaneBar]) -> Vec<Stretch> {
    let mut long: Vec<_> = (bars.iter())
        .filter(|bar| bar.mark != LaneMark::You)
        .collect();
    long.sort_by_key(|bar| bar.from);
    let mut cut = Vec::with_capacity(long.len() * 2 + 1);
    let mut at = Share(0);
    for bar in &long {
        if bar.from > at {
            cut.push(Stretch {
                share: bar.from.0 - at.0,
                mark: None,
            });
        }
        let start = bar.from.max(at);
        cut.push(Stretch {
            share: bar.to.0.saturating_sub(start.0),
            mark: Some(bar.mark),
        });
        at = at.max(bar.to);
    }
    if !long.is_empty() && at < Share::WHOLE {
        cut.push(Stretch {
            share: Share::WHOLE.0 - at.0,
            mark: None,
        });
    }
    cut
}

/// What each stretch takes of `across`. One that is thinner than a person can see takes `thinnest`
/// and the other ones give it up.
fn widths(cut: &[Stretch], across: f32, thinnest: f32) -> Vec<f32> {
    let mut held = vec![false; cut.len()];
    loop {
        let left = across - thinnest * held.iter().filter(|it| **it).count() as f32;
        let shares = cut.iter().zip(&held).filter(|(_, held)| !**held);
        let shares: f32 = shares.map(|(it, _)| f32::from(it.share)).sum();
        let each = if shares > 0. {
            left.max(0.) / shares
        } else {
            0.
        };
        let mut more = false;
        for (stretch, held) in cut.iter().zip(&mut held) {
            let thin = f32::from(stretch.share) * each < thinnest;
            if stretch.mark.is_some() && !*held && thin {
                *held = true;
                more = true;
            }
        }
        if !more {
            let widths = cut.iter().zip(&held);
            let widths = widths.map(|(stretch, held)| {
                if *held {
                    thinnest
                } else {
                    f32::from(stretch.share) * each
                }
            });
            return widths.collect();
        }
    }
}

/// How a mark of the lanes is painted.
#[derive(Debug, Clone, Copy)]
enum Look {
    Whole(Hsla),
    /// The same with a line around it.
    Ringed(Hsla, Hsla),
    /// It goes on: from one color to the other.
    Fades(Hsla, Hsla),
    /// It waits at its end, in the other color.
    Ends(Hsla, Hsla),
    Dots(Hsla),
    Line(Hsla),
}

/// `None` for a person, whose sign is a diamond and no stretch, see [`paint_you`].
fn look(mark: LaneMark, t: &DesktopTheme) -> Option<Look> {
    let soft = t.data(SOFT);
    Some(match mark {
        LaneMark::Sets | LaneMark::Done => Look::Whole(t.data(1.)),
        LaneMark::Loose => Look::Ringed(soft, t.data(RING)),
        LaneMark::Working => Look::Fades(t.data(1.), soft),
        LaneMark::Left => Look::Whole(soft),
        LaneMark::Failed => Look::Whole(t.tone_danger_fg()),
        LaneMark::Stopped | LaneMark::After => Look::Whole(t.data_faint()),
        LaneMark::Held => Look::Ends(t.data(1.), t.tone_warning_fg()),
        LaneMark::Spare => Look::Dots(t.data_faint()),
        LaneMark::Wait => Look::Line(t.data_faint()),
        LaneMark::You => return None,
    })
}

/// How much of the color of the data a stretch has that says less than another.
pub(super) const SOFT: f32 = 0.26;

/// And the line around one, which stands out from it.
const RING: f32 = 0.58;

/// Paints one stretch in the middle of `bounds`, with ends as round as `corner`.
fn paint_mark(look: Look, bounds: Bounds<Pixels>, corner: Pixels, zoom: f32, window: &mut Window) {
    let line = |color: Hsla, window: &mut Window| {
        let thick = px(1.5 * zoom);
        let top = bounds.center().y - thick / 2.;
        let line = Bounds::new(point(bounds.left(), top), size(bounds.size.width, thick));
        window.paint_quad(fill(line, color));
    };
    let whole = |ground: Background, window: &mut Window| {
        window.paint_quad(fill(bounds, ground).corner_radii(corner));
    };
    match look {
        Look::Whole(color) => whole(color.into(), window),
        Look::Ringed(color, ring) => window.paint_quad(quad(
            bounds,
            corner,
            color,
            Edges::all(px(1.)),
            ring,
            BorderStyle::Solid,
        )),
        Look::Fades(from, to) => {
            let (from, to) = (linear_color_stop(from, 0.), linear_color_stop(to, 1.));
            whole(linear_gradient(90., from, to), window);
        }
        Look::Ends(color, end) => {
            whole(color.into(), window);
            /// The part of it that goes by before a person is needed.
            const BEFORE: f32 = 0.6;
            let from = bounds.left() + bounds.size.width * BEFORE;
            let rest = Bounds::from_corners(point(from, bounds.top()), bounds.bottom_right());
            let corners = gpui::Corners {
                top_right: corner,
                bottom_right: corner,
                ..gpui::Corners::default()
            };
            window.paint_quad(fill(rest, end).corner_radii(corners));
        }
        Look::Line(color) => line(color, window),
        Look::Dots(color) => {
            let dot = px(1.5 * zoom);
            let top = bounds.center().y - dot / 2.;
            let mut x = bounds.left();
            while x + dot <= bounds.right() {
                let one = Bounds::new(point(x, top), size(dot, dot));
                window.paint_quad(fill(one, color).corner_radii(dot / 2.));
                x += dot * 2.;
            }
        }
    }
}

/// The diamond that stands for a person, `wide` around `at`.
fn paint_you(at: Point<Pixels>, wide: Pixels, ground: Hsla, ink: Hsla, window: &mut Window) {
    let half = wide * 0.42;
    let corners = [
        point(at.x, at.y - half),
        point(at.x + half, at.y),
        point(at.x, at.y + half),
        point(at.x - half, at.y),
    ];
    for (mut path, color) in [
        (PathBuilder::fill(), ground),
        (PathBuilder::stroke(px(1.2)), ink),
    ] {
        path.add_polygon(&corners, true);
        if let Ok(path) = path.build() {
            window.paint_path(path, color);
        }
    }
}

/// When one row happens, as tall as the row.
pub(super) fn lane(bars: &[LaneBar], lanes: &Lanes, past: bool, t: &DesktopTheme) -> Div {
    let cut = stretches(bars);
    let looks: Vec<_> = (cut.iter())
        .map(|it| it.mark.and_then(|mark| Some((mark, look(mark, t)?))))
        .collect();
    let ticks: Vec<_> = lanes.ticks.iter().map(|tick| tick.at.fraction()).collect();
    let now = lanes.now.map(Share::fraction);
    let mut you = bars.iter().filter(|bar| bar.mark == LaneMark::You);
    let you = you.next().map(|bar| bar.from.fraction());
    let (tick_ink, now_ink) = (t.border_subtle(), t.tone_accent_fg());
    let (you_ground, you_ink) = if past {
        (t.tone_success_fg(), t.tone_success_fg())
    } else {
        (t.surface_base(), t.tone_warning_fg())
    };
    let zoom = t.zoom;
    let paints = move |bounds: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
        let across = bounds.size.width;
        let mut goes_down = |at: f32, thick: f32, color: Hsla| {
            // What is at the very end stays inside.
            let from = (across * at).min(across - px(thick));
            let line = point(bounds.left() + from, bounds.top());
            let line = Bounds::new(line, size(px(thick), bounds.size.height));
            window.paint_quad(fill(line, color));
        };
        for at in &ticks {
            goes_down(*at, 1., tick_ink);
        }
        if let Some(now) = now {
            goes_down(now, 1.5, now_ink);
        }
        let middle = bounds.center().y;
        let tall = px(TALL * zoom);
        let mut from = bounds.left();
        let wide = widths(&cut, f32::from(across), THINNEST * zoom);
        let mut after_another = false;
        for (wide, look) in wide.into_iter().zip(&looks) {
            let next = from + px(wide);
            let follows = std::mem::replace(&mut after_another, look.is_some());
            if let Some((mark, look)) = look {
                let is_apart = !matches!(mark, LaneMark::Spare | LaneMark::Wait);
                let start = if follows && is_apart {
                    from + px(APART * zoom)
                } else {
                    from
                };
                let top = point(start, middle - tall / 2.);
                let bar = Bounds::from_corners(top, point(next, middle + tall / 2.));
                paint_mark(*look, bar, px(4. * zoom), zoom, window);
            }
            from = next;
        }
        if let Some(at) = you {
            let wide = px(YOU * zoom);
            let from = (across * at).min(across - wide / 2.).max(wide / 2.);
            let at = point(bounds.left() + from, middle);
            paint_you(at, wide, you_ground, you_ink, window);
        }
    };
    div()
        .relative()
        .child(canvas(|_, _, _| (), paints).absolute().size_full())
}

/// One of a kind, for the line that says what each means.
fn sample(mark: LaneMark, t: &DesktopTheme) -> impl IntoElement {
    let zoom = t.zoom;
    let (ground, ink) = (t.surface_base(), t.tone_warning_fg());
    let one = look(mark, t);
    let waits = (mark == LaneMark::Loose).then_some(LaneMark::Spare);
    let waits = waits.and_then(|mark| look(mark, t));
    let wide = match mark {
        LaneMark::You => 12.,
        LaneMark::Loose => 29.,
        _ => 16.,
    };
    let paints = move |bounds: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
        let Some(one) = one else {
            paint_you(bounds.center(), bounds.size.width, ground, ink, window);
            return;
        };
        let bar = Bounds::new(
            point(bounds.left(), bounds.center().y - px(4. * zoom)),
            size(px(16. * zoom), px(8. * zoom)),
        );
        paint_mark(one, bar, px(3. * zoom), zoom, window);
        if let Some(waits) = waits {
            // What it can wait goes on from it.
            let rest = Bounds::from_corners(
                point(bar.right() + px(zoom), bar.top()),
                bounds.bottom_right(),
            );
            paint_mark(waits, rest, px(0.), zoom, window);
        }
    };
    canvas(|_, _, _| (), paints)
        .flex_none()
        .w(t.scaled(wide))
        .h(t.scaled(12.))
}

impl RunWindowView {
    /// What the marks mean, and the names of the line of time over the lanes.
    pub(super) fn lanes_head(
        &self,
        sheet: &Sheet<'_>,
        key: &[LaneKey],
        lanes: Option<&Lanes>,
        calendar: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        // Without room for the lanes there is nothing for them to explain.
        if narrow && !calendar {
            return div().into_any_element();
        }
        let keys = (key.iter().enumerate()).map(|(nth, key)| {
            in_the_key(
                sheet.id(&format!("key:{nth}")),
                sample(key.mark, t),
                key.says.clone().into(),
                t,
            )
        });
        let keys = (!key.is_empty()).then(|| key_line(t).pb(t.scaled(6.)).children(keys));
        let axis = lanes.map(|lanes| {
            let room = if narrow {
                sheet.width - super::steps::UNDER_THE_TITLE
            } else {
                sheet.width * share_of_a_lane(sheet)
            };
            let (names, under) = names_of_an_axis(sheet, &lanes.ticks, room, cx);
            let now = lanes.now.map(|now| now_name(sheet, now, room, cx));
            let axis = letters(ON_THE_AXIS, LINE_OF_NAMES, t.ink_muted(), t)
                .relative()
                .h(t.scaled(20. + under))
                .children(names)
                .children(now);
            beside_a_lane(sheet, calendar, div(), Some(axis))
        });
        div().children(keys).children(axis).into_any_element()
    }
}

/// What a lane beside its row takes of it.
fn share_of_a_lane(sheet: &Sheet<'_>) -> f32 {
    if sheet.fold.is_wide() {
        0.34
    } else {
        0.27
    }
}

/// `says` with the lane of its row, beside it or under it.
pub(super) fn beside_a_lane(
    sheet: &Sheet<'_>,
    calendar: bool,
    says: impl IntoElement,
    lane: Option<Div>,
) -> Div {
    let t = sheet.t;
    let row = div().w_full().min_w_0();
    if sheet.fold.is_narrow() {
        let lane = lane.filter(|_| calendar);
        let row = row.child(says);
        // Air under the last thing of a row is in the row. As a margin it falls out of the frame of
        // the card, which is then cut there.
        return row.when_some(lane, |row, lane| {
            let lane = lane.min_h(t.scaled(18.));
            row.pb(t.scaled(6.))
                .child(lane.ml(t.scaled(super::steps::UNDER_THE_TITLE)))
        });
    }
    let share = share_of_a_lane(sheet);
    row.flex()
        .gap(t.scaled(BESIDE_A_LANE))
        .child(div().flex_1().min_w_0().child(says))
        .children(lane.map(|lane| lane.flex_none().w(relative(share))))
}

/// The line under a drawing, or over the lanes, that says what its marks mean.
pub(super) fn key_line(t: &DesktopTheme) -> Div {
    letters(12.5, 19., t.ink_muted(), t)
        .flex()
        .flex_wrap()
        .gap_x(t.scaled(16.))
        .gap_y(t.scaled(3.))
}

pub(super) fn in_the_key(
    id: SharedString,
    sample: impl IntoElement,
    says: SharedString,
    t: &DesktopTheme,
) -> Stateful<Div> {
    named(id, Role::Label, says.clone())
        .flex()
        .items_center()
        .gap(t.scaled(6.))
        .child(sample)
        .child(says)
}

/// Where a name `wide` starts on a line of `room` for its middle to be `at` it, with all of it
/// inside the line.
pub(super) fn starts_at(at: f32, wide: f32, room: f32) -> f32 {
    (at - wide / 2.).min(room - wide).max(0.)
}

/// Where each name of a line of time starts, by its moment and how wide it is, and on which line
/// of names: the first one where it touches none.
fn lines_of_names(names: &[(Share, f32)], room: f32) -> Vec<(f32, usize)> {
    let mut ends: Vec<f32> = Vec::new();
    let place = |(at, wide): &(Share, f32)| {
        let from = starts_at(at.fraction() * room, *wide, room);
        let mut lines = ends.iter_mut().enumerate();
        let line = match lines.find(|(_, end)| **end + BETWEEN_NAMES <= from) {
            Some((line, end)) => {
                *end = from + wide;
                line
            }
            None => {
                ends.push(from + wide);
                ends.len() - 1
            }
        };
        (from, line)
    };
    names.iter().map(place).collect()
}

/// The names of a line of time `room` wide, and what the lines of them under the first one take.
pub(super) fn names_of_an_axis(
    sheet: &Sheet<'_>,
    ticks: &[Tick],
    room: f32,
    cx: &App,
) -> (Vec<Stateful<Div>>, f32) {
    let t = sheet.t;
    let wide = |tick: &Tick| (tick.at, widest([&*tick.label], ON_THE_AXIS, cx));
    let places = lines_of_names(&ticks.iter().map(wide).collect::<Vec<_>>(), room);
    let last = places.iter().map(|(_, line)| *line).max().unwrap_or(0);
    let names = ticks.iter().zip(places).enumerate();
    let names = names.map(|(nth, (tick, (from, line)))| {
        let id = sheet.id(&format!("tick:{nth}"));
        on_the_axis(id, tick.label.clone().into(), from, t)
            .top(t.scaled(line as f32 * LINE_OF_NAMES))
    });
    (names.collect(), last as f32 * LINE_OF_NAMES)
}

fn on_the_axis(id: SharedString, says: SharedString, from: f32, t: &DesktopTheme) -> Stateful<Div> {
    named(id, Role::Label, says.clone())
        .absolute()
        .left(t.scaled(from))
        .whitespace_nowrap()
        .child(says)
}

fn now_name(sheet: &Sheet<'_>, now: Share, room: f32, cx: &App) -> Stateful<Div> {
    const NOW: &str = "now";
    let t = sheet.t;
    let wide = widest([NOW], ON_THE_AXIS, cx) + 2. * AROUND_NOW;
    let from = starts_at(now.fraction() * room, wide, room);
    on_the_axis(sheet.id(NOW), NOW.into(), from, t)
        .px(t.scaled(AROUND_NOW))
        .bg(t.surface_base())
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(t.tone_accent_fg())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(from: u16, to: u16, mark: LaneMark) -> LaneBar {
        LaneBar {
            from: Share(from),
            to: Share(to),
            mark,
        }
    }

    #[test]
    fn names_that_would_touch_go_on_lines_of_their_own() {
        let days = [0, 2_500, 5_000, 7_500, 10_000].map(Share);
        let places = |wide: f32| lines_of_names(&days.map(|at| (at, wide)), 200.);
        let few: Vec<_> = [0., 40., 90., 140., 180.].map(|from| (from, 0)).into();
        assert_eq!(places(20.), few, "the first and the last one stay inside");
        let lines = |wide: f32| -> Vec<usize> { places(wide).iter().map(|at| at.1).collect() };
        assert_eq!(lines(60.), [0, 1, 0, 1, 0]);
        for wide in [20., 60., 90., 150.] {
            let places = places(wide);
            for (nth, (from, line)) in places.iter().enumerate() {
                assert!(*from >= 0. && from + wide <= 200.);
                let beside = places[..nth].iter().filter(|(_, other)| other == line);
                assert!(beside.into_iter().all(|(other, _)| other + wide < *from));
            }
        }
    }

    #[test]
    fn the_line_is_cut_where_its_bars_start_and_end() {
        let bars = [
            bar(6_000, 8_000, LaneMark::Spare),
            bar(2_000, 6_000, LaneMark::Loose),
            bar(1_000, 1_000, LaneMark::You),
        ];
        let cut: Vec<_> = stretches(&bars)
            .into_iter()
            .map(|it| (it.share, it.mark))
            .collect();
        let expected = [
            (2_000, None),
            (4_000, Some(LaneMark::Loose)),
            (2_000, Some(LaneMark::Spare)),
            (2_000, None),
        ];
        assert_eq!(cut, expected);
        assert_eq!(stretches(&[]), []);
    }

    #[test]
    fn a_short_stretch_is_wide_enough_to_see_and_stays_inside_the_line() {
        let bars = [
            bar(0, 9_990, LaneMark::Done),
            bar(9_990, 10_000, LaneMark::Working),
        ];
        let wide = |bars: &[LaneBar]| {
            let wide = widths(&stretches(bars), 100., THINNEST);
            wide.into_iter().map(f32::round).collect::<Vec<_>>()
        };
        assert_eq!(wide(&bars), [94., 6.]);

        let at_the_end = [bar(10_000, 10_000, LaneMark::Failed)];
        assert_eq!(wide(&at_the_end), [94., 6.]);
    }

    #[test]
    fn two_bars_that_overlap_share_the_line_and_none_covers_the_other() {
        let bars = [
            bar(0, 5_000, LaneMark::Failed),
            bar(4_000, 8_000, LaneMark::Done),
        ];
        let wide = widths(&stretches(&bars), 100., THINNEST);
        let wide: Vec<_> = wide.into_iter().map(f32::round).collect();
        assert_eq!(wide, [50., 30., 20.]);
    }
}
