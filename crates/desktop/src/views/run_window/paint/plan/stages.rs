//! Something that moves by moments: who uses which place in each, and how far there is a way back.
//!
//! The boxes and the arrows of a moment share one plane, in units of about a pixel, which shrinks
//! with its column. Its letters do not, so the boxes of the places grow down as their names need.

use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    canvas, div, point, prelude::*, px, AnyElement, App, Bounds, Context, Div, FontWeight, Hsla,
    PathBuilder, Pixels, Role, Stateful, Window,
};
use yunta_domain::plan::card::{StageEnd, StagePlaceIs, StageView, StageWay};

use super::lanes::{in_the_key, key_line};
use super::marks::{heard_alone, letters, undo_ink, undo_sign};
use super::parts::numbers_key;
use super::{Flow, Fold, Heard, RunWindowView, Sheet};
use crate::theme::DesktopTheme;
use crate::views::run_window::text::Words;

/// Where the arrows leave the box of the user.
const UNDER_THE_USER: f32 = 29.;

/// Where they reach the places.
const OVER_THE_PLACES: f32 = 84.;

/// The top of the places, a hair under the arrows that reach them.
const PLACES: f32 = 87.;

/// The least the box of a place is high: a name in two lines.
const PLACE_HIGH: f32 = 38.;

/// Half way down it, where the arrows between two places go.
const ACROSS: f32 = 106.;

/// From one of those arrows to the next one of the same places.
const NEXT_LINE: f32 = 9.;

/// The room down a place for all of them, inside its border.
const LINES: f32 = 36.;

/// The length of the head of an arrow.
const HEAD: f32 = 6.;

/// The rows of the grid each stage takes: its name, the drawing, what it says and its way back.
const ROWS: usize = 4;

/// How a flow is drawn, by its order among the ones of its kind. The line and the head of each
/// differ too, not only the color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    /// The user is in it.
    User(usize),
    /// It only goes from a place to another, and stands back in one quiet color.
    Between(usize),
}

impl Look {
    /// The most of a kind that differ.
    const KINDS: usize = 4;

    fn ink(self, t: &DesktopTheme) -> Hsla {
        match self {
            // The fourth color of the theme is red, which would say that something is wrong.
            Self::User(3) => t.series(4),
            Self::User(nth) => t.series(nth),
            Self::Between(_) => t.border_strong(),
        }
    }

    const fn is_dashed(self) -> bool {
        matches!(self, Self::User(2 | 3) | Self::Between(0 | 2))
    }

    /// An open head is two strokes and a full one is closed.
    const fn is_open(self) -> bool {
        matches!(self, Self::User(1 | 3) | Self::Between(1 | 2))
    }
}

fn looks_of(flows: usize, stages: &[StageView]) -> Vec<Look> {
    let drawn = stages.iter().flat_map(|stage| &stage.flows);
    let with_the_user: BTreeSet<_> = drawn
        .filter(|flow| flow.from == StageEnd::User || flow.to == StageEnd::User)
        .map(|flow| flow.flow as usize)
        .collect();
    let look = |at| {
        let before = with_the_user.range(..at).count();
        if with_the_user.contains(&at) {
            Look::User(before % Look::KINDS)
        } else {
            Look::Between((at - before) % Look::KINDS)
        }
    };
    (0..flows).map(look).collect()
}

/// The plane of one moment, with room for the same places in all of them.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Plane {
    /// The box of a place, for its name in two short lines.
    place: f32,
    /// Between two places: the length of an arrow a person can tell from its head.
    gap: f32,
    width: f32,
}

impl Plane {
    fn of(places: usize) -> Self {
        // Four places take less, to fit in a phone.
        let (place, gap) = if places > 3 { (58., 22.) } else { (66., 26.) };
        let places = places.max(1) as f32;
        Self {
            place,
            gap,
            width: places * place + (places - 1.) * gap + 2.,
        }
    }

    fn left(self, at: u32) -> f32 {
        1. + at as f32 * (self.place + self.gap)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Arrow {
    flow: usize,
    from: (f32, f32),
    to: (f32, f32),
}

/// How far down each arrow from a place to another goes, by its order. The ones that share a
/// stretch take a line each: two that go opposite ways would read as one with two heads.
fn heights_of(stage: &StageView) -> BTreeMap<usize, f32> {
    let mut lines: Vec<Vec<(u32, u32)>> = Vec::new();
    let mut line_of = BTreeMap::new();
    for (order, flow) in stage.flows.iter().enumerate() {
        let (StageEnd::Place { at: from }, StageEnd::Place { at: to }) = (flow.from, flow.to)
        else {
            continue;
        };
        let (from, to) = (from.min(to), from.max(to));
        let is_free = |line: &Vec<(u32, u32)>| line.iter().all(|way| to <= way.0 || way.1 <= from);
        let line = lines.iter().position(is_free).unwrap_or(lines.len());
        match lines.get_mut(line) {
            Some(held) => held.push((from, to)),
            None => lines.push(vec![(from, to)]),
        }
        line_of.insert(order, line);
    }
    let apart = NEXT_LINE.min(LINES / lines.len().max(1) as f32);
    let middle = lines.len().saturating_sub(1) as f32 / 2.;
    let down = |line: usize| ACROSS + (line as f32 - middle) * apart;
    let lines = line_of.into_iter();
    lines.map(|(order, line)| (order, down(line))).collect()
}

/// The arrows of a moment, the ones that go along the same way side by side.
fn arrows_of(stage: &StageView, plane: Plane) -> Vec<Arrow> {
    let middle = plane.width / 2.;
    let mut taken: BTreeMap<u32, f32> = BTreeMap::new();
    let mut arrows = Vec::with_capacity(stage.flows.len());
    let heights = heights_of(stage);
    for (order, drawn) in stage.flows.iter().enumerate() {
        let flow = drawn.flow as usize;
        let place = match (drawn.from, drawn.to) {
            (StageEnd::Place { at: from }, StageEnd::Place { at: to }) => {
                let (start, end) = (plane.left(from), plane.left(to));
                let (from, to) = if end > start {
                    (start + plane.place + 3., end - 3.)
                } else {
                    (start - 3., end + plane.place + 3.)
                };
                let y = heights.get(&order).copied().unwrap_or(ACROSS);
                arrows.push(Arrow {
                    flow,
                    from: (from, y),
                    to: (to, y),
                });
                continue;
            }
            (StageEnd::Place { at }, _) | (_, StageEnd::Place { at }) => at,
            (StageEnd::User, StageEnd::User) => continue,
        };
        let held = taken.entry(place).or_default();
        let beside = std::mem::replace(held, *held + 1.);
        // The first one goes on the far side of the user, and the next ones come closer to it.
        let centre = plane.left(place) + plane.place / 2.;
        let side = if centre < middle { -1. } else { 1. };
        let user = (middle + side * (23. - beside * 17.), UNDER_THE_USER);
        let place = (centre + side * (10. - beside * 23.), OVER_THE_PLACES);
        let (from, to) = if drawn.from == StageEnd::User {
            (user, place)
        } else {
            (place, user)
        };
        arrows.push(Arrow { flow, from, to });
    }
    arrows
}

/// Paints one arrow, `at` where the plane is on the screen, `scale` pixels a unit.
fn paint_arrow(
    arrow: &Arrow,
    (look, ink): (Look, Hsla),
    at: gpui::Point<Pixels>,
    scale: f32,
    window: &mut Window,
) {
    let place = |(x, y): (f32, f32)| at + point(px(x * scale), px(y * scale));
    let angle = (arrow.to.1 - arrow.from.1).atan2(arrow.to.0 - arrow.from.0);
    let wing = |turn: f32| {
        let turned = angle + turn;
        place((
            arrow.to.0 - HEAD * turned.cos(),
            arrow.to.1 - HEAD * turned.sin(),
        ))
    };
    let mut paint = |mut path: PathBuilder, points: &[gpui::Point<Pixels>], closed: bool| {
        path.add_polygon(points, closed);
        if let Ok(path) = path.build() {
            window.paint_path(path, ink);
        }
    };
    let thick = px(1.8 * scale);
    let (from, to) = (place(arrow.from), place(arrow.to));
    let line = PathBuilder::stroke(thick);
    let line = if look.is_dashed() {
        let dash = px(3. * scale);
        line.dash_array(&[dash, dash])
    } else {
        line
    };
    // A full head covers the end of the line, which would stand out past its point.
    let neck = place((
        arrow.to.0 - HEAD * 0.7 * angle.cos(),
        arrow.to.1 - HEAD * 0.7 * angle.sin(),
    ));
    let end = if look.is_open() { to } else { neck };
    paint(line, &[from, end], false);
    let head = [wing(0.5), to, wing(-0.5)];
    if look.is_open() {
        paint(PathBuilder::stroke(thick), &head, false);
    } else {
        paint(PathBuilder::fill(), &head, true);
        paint(PathBuilder::stroke(thick * 0.6), &head, true);
    }
}

/// One of a kind of arrow, for the line that says what each means.
fn sample(look: Look, t: &DesktopTheme) -> impl IntoElement {
    let (ink, zoom) = (look.ink(t), t.zoom);
    let arrow = Arrow {
        flow: 0,
        from: (1., 5.),
        to: (23., 5.),
    };
    let paints = move |bounds: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
        paint_arrow(&arrow, (look, ink), bounds.origin, zoom, window);
    };
    canvas(|_, _, _| (), paints)
        .flex_none()
        .w(t.scaled(24.))
        .h(t.scaled(10.))
}

/// How the stages are laid: how many go in a row, and whether that is all of them.
fn in_rows(stages: usize, places: usize, fold: Fold) -> (usize, bool) {
    let fit = match places {
        ..=2 => 4,
        3 => 2,
        _ => 1,
    };
    let in_a_row = fold.is_wide() && stages <= fit;
    let fit = if fold.is_wide() { fit } else { fit.min(2) };
    (fit.min(stages).max(1), in_a_row)
}

impl RunWindowView {
    pub(super) fn stages(
        &mut self,
        sheet: &Sheet<'_>,
        (user, flows, stages): (&str, &[String], &[StageView]),
        numbers: Option<&str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let places = stages.iter().map(|stage| stage.places.len()).max();
        let places = places.unwrap_or_default();
        let plane = Plane::of(places);
        let looks = looks_of(flows.len(), stages);
        let (across, in_a_row) = in_rows(stages.len(), places, sheet.fold);
        let gap = if sheet.fold == Fold::Middle { 24. } else { 14. };
        let column = (sheet.width - (across - 1) as f32 * gap) / across as f32;
        // All of the plane shrinks where its column is thinner.
        let scale = (column / plane.width).min(1.);
        let mut grid = letters(12.5, 17., t.ink_body(), t)
            .w_full()
            .grid()
            .grid_cols(u16::try_from(across).unwrap_or(1))
            .gap_x(t.scaled(gap));
        for (nth, stage) in stages.iter().enumerate() {
            let (row, column) = (nth / across * ROWS, nth % across);
            // Under another one it starts apart from it.
            let below = row > 0;
            let line = |at: usize| i16::try_from(at + 1).unwrap_or(1);
            let cell = |at: usize| {
                div()
                    .min_w_0()
                    .col_start(line(column))
                    .row_start(line(row + at))
            };
            let scope = format!("stage:{nth}/");
            let name = self.stage_name(sheet, &scope, stage, cx);
            let name = cell(0)
                .when(below, |name| name.pt(t.scaled(20.)))
                .pb(t.scaled(9.))
                .child(name);
            let name = self.about(sheet, &format!("{scope}name"), &stage.steps, name, cx);
            let moment = self.moment(
                sheet,
                &scope,
                (user, flows, stage),
                (plane, scale, &looks),
                cx,
            );
            let moment = cell(1).pb(t.scaled(7.)).child(moment);
            let moment = self.about(sheet, &format!("{scope}drawn"), &stage.steps, moment, cx);
            let says = Flow::default().text(&stage.says);
            let says = self.says(sheet, &format!("{scope}says"), Heard::Text, says, cx);
            grid = grid.child(name).child(moment).child(cell(2).child(says));
            if let Some(way) = &stage.way_back {
                let span = if in_a_row {
                    way.covers.max(1) as usize
                } else {
                    1
                };
                let way = self.way_back(sheet, &scope, way, in_a_row, cx);
                // `col_span` would take the place of where it starts.
                grid = grid.child(cell(3).col_end(line(column + span)).child(way));
            }
        }
        let keys = flows
            .iter()
            .zip(&looks)
            .enumerate()
            .map(|(nth, (flow, look))| {
                let id = sheet.id(&format!("key:{nth}"));
                in_the_key(id, sample(*look, t), flow.clone().into(), t)
            });
        let numbers = numbers.map(|says| numbers_key(sheet, says));
        let key = key_line(t)
            .pt(t.scaled(10.))
            .children(keys)
            .children(numbers);
        div().child(grid).child(key).into_any_element()
    }

    fn stage_name(
        &mut self,
        sheet: &Sheet<'_>,
        scope: &str,
        stage: &StageView,
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let name = Flow::default().text(&stage.name);
        let name = self.says(sheet, &format!("{scope}name"), Heard::Text, name, cx);
        let chips = self.chips(sheet, scope, &stage.steps, cx);
        letters(13., 18., t.ink_primary(), t)
            .font_weight(FontWeight::SEMIBOLD)
            .child(name)
            .children(chips.map(|chips| chips.pt(t.scaled(3.))))
    }

    /// Who uses which place while it lasts.
    fn moment(
        &self,
        sheet: &Sheet<'_>,
        scope: &str,
        (user, flows, stage): (&str, &[String], &StageView),
        (plane, scale, looks): (Plane, f32, &[Look]),
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let scaled = |units: f32| t.scaled(units * scale);
        let arrows: Vec<_> = (arrows_of(stage, plane).into_iter())
            .filter_map(|arrow| {
                let look = *looks.get(arrow.flow)?;
                Some((arrow, look, look.ink(t)))
            })
            .collect();
        let pixels = scale * t.zoom;
        let paints = move |bounds: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
            for (arrow, look, ink) in &arrows {
                paint_arrow(arrow, (*look, *ink), bounds.origin, pixels, window);
            }
        };
        let block = |name: &str, words: &str| {
            let words = Flow::default().text(words);
            let words = self.says(sheet, &format!("{scope}{name}"), Heard::Text, words, cx);
            letters(12., 13., t.ink_body(), t)
                .flex()
                .items_center()
                .justify_center()
                .py(t.scaled(2.))
                .border(px(1.2))
                .border_color(t.border_default())
                .rounded(t.scaled(7.))
                .bg(t.surface_raised())
                .font_weight(FontWeight::MEDIUM)
                .text_center()
                .child(div().max_w_full().child(words))
        };
        let user_box = block("user", user)
            .mt(scaled(1.))
            .px(t.scaled(6.))
            .min_w(t.scaled(70.))
            .min_h(scaled(25.))
            .max_w_full();
        let drawn = stage.places.iter().zip(0_u32..);
        // Over the arrows, which pass behind the places they skip, and all of them as high as the
        // longest name needs.
        let boxes = drawn.map(|(place, at)| {
            let left = if at == 0 { 1. } else { plane.gap };
            let room = div()
                .flex_none()
                .ml(scaled(left))
                .w(scaled(plane.place))
                .min_h(scaled(PLACE_HIGH));
            if place.is == StagePlaceIs::Absent {
                return room;
            }
            let held = block(&format!("place:{at}"), &place.name).size_full();
            let held = if place.is == StagePlaceIs::Idle {
                held.border_dashed()
                    .bg(t.surface_base())
                    .text_color(t.ink_muted())
            } else {
                held
            };
            room.flex().child(held)
        });
        let name_of = |end: StageEnd| match end {
            StageEnd::User => user,
            StageEnd::Place { at } => (stage.places.get(at as usize)).map_or("", |it| &it.name),
        };
        let told = stage.flows.iter().enumerate().map(|(nth, flow)| {
            let what = flows.get(flow.flow as usize).map_or("", String::as_str);
            let words = format!("{what}: {} → {}", name_of(flow.from), name_of(flow.to));
            heard_alone(sheet.id(&format!("{scope}flow:{nth}")), words.into())
        });
        let over = div()
            .h(scaled(PLACES))
            .flex()
            .items_start()
            .justify_center()
            .child(user_box);
        div()
            .relative()
            .w(scaled(plane.width))
            .child(canvas(|_, _, _| (), paints).absolute().size_full())
            .child(over.relative())
            .child(div().relative().flex().items_stretch().children(boxes))
            .children(told)
    }

    /// How far there is a way back, once under the moments that share it while they are all in one
    /// row.
    fn way_back(
        &self,
        sheet: &Sheet<'_>,
        scope: &str,
        way: &StageWay,
        in_a_row: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let t = sheet.t;
        if in_a_row && way.covers == 0 {
            let id = sheet.id(&format!("{scope}way"));
            return heard_alone(id, Words::coded(&way.says).plain);
        }
        let words = Flow::default().text(&way.says);
        let words = self.says(sheet, &format!("{scope}way"), Heard::Text, words, cx);
        let line = div()
            .mt(t.scaled(7.))
            .pt(t.scaled(5.))
            .border_t_2()
            .border_color(undo_ink(way.undo, t))
            .flex()
            .items_start()
            .gap(t.scaled(5.))
            .font_weight(FontWeight::MEDIUM)
            .child(
                div()
                    .flex_none()
                    .pt(t.scaled(2.))
                    .child(undo_sign(way.undo, 13., t)),
            )
            .child(div().min_w_0().child(words));
        let id = sheet.id(&format!("{scope}back"));
        div()
            .id(id.clone())
            .debug_selector(move || id.to_string())
            .role(Role::Group)
            .child(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::plan::card::{StageFlow, StagePlace};

    fn stage(flows: &[(StageEnd, StageEnd, u32)]) -> StageView {
        StageView {
            name: "Both".to_string(),
            says: String::new(),
            steps: Vec::new(),
            places: Vec::<StagePlace>::new(),
            flows: (flows.iter())
                .map(|(from, to, flow)| StageFlow {
                    from: *from,
                    to: *to,
                    flow: *flow,
                })
                .collect(),
            way_back: None,
        }
    }

    const USER: StageEnd = StageEnd::User;

    const fn place(at: u32) -> StageEnd {
        StageEnd::Place { at }
    }

    #[test]
    fn each_flow_is_told_from_the_others_of_its_kind() {
        let stages = [
            stage(&[(USER, place(0), 0), (place(0), place(1), 1)]),
            stage(&[(place(1), USER, 2)]),
        ];
        let looks = looks_of(4, &stages);
        assert_eq!(
            looks,
            [
                Look::User(0),
                Look::Between(0),
                Look::User(1),
                Look::Between(1)
            ]
        );
        let drawn = |look: fn(usize) -> Look| {
            let looks = (0..Look::KINDS).map(look);
            let ways = looks.map(|look| (look.is_dashed(), look.is_open()));
            ways.collect::<BTreeSet<_>>().len()
        };
        assert_eq!((drawn(Look::User), drawn(Look::Between)), (4, 4));
    }

    #[test]
    fn two_arrows_of_a_place_do_not_cover_each_other() {
        let stage = stage(&[
            (USER, place(0), 0),
            (place(0), USER, 1),
            (place(0), place(1), 2),
        ]);
        let arrows = arrows_of(&stage, Plane::of(2));
        let ends: Vec<_> = arrows.iter().map(|it| (it.from, it.to)).collect();
        // The plane is 160 wide, its middle is at 80 and the middle of the first place at 34.
        let expected = [
            ((57., UNDER_THE_USER), (24., OVER_THE_PLACES)),
            ((47., OVER_THE_PLACES), (74., UNDER_THE_USER)),
            ((70., ACROSS), (90., ACROSS)),
        ];
        assert_eq!(ends, expected);
    }

    #[test]
    fn two_arrows_between_the_same_places_go_one_over_the_other() {
        let there_and_back = [(place(0), place(1), 0), (place(1), place(0), 1)];
        let heights = |flows: &[(StageEnd, StageEnd, u32)]| -> Vec<f32> {
            let arrows = arrows_of(&stage(flows), Plane::of(4)).into_iter();
            arrows.map(|arrow| arrow.from.1).collect()
        };
        assert_eq!(heights(&there_and_back), [101.5, 110.5]);
        let one_after_the_other = [(place(0), place(1), 0), (place(1), place(2), 1)];
        assert_eq!(heights(&one_after_the_other), [ACROSS, ACROSS]);
        let many: Vec<_> = (0..9).map(|flow| (place(0), place(3), flow)).collect();
        let many = heights(&many);
        let (first, last) = (many[0], many[8]);
        assert!(first > PLACES && last < PLACES + PLACE_HIGH, "{many:?}");
        assert!(many.windows(2).all(|two| two[1] - two[0] >= 4.), "{many:?}");
    }

    #[test]
    fn stages_with_more_places_go_fewer_in_a_row() {
        assert_eq!(in_rows(3, 2, Fold::Wide), (3, true));
        assert_eq!(in_rows(5, 2, Fold::Wide), (4, false));
        assert_eq!(in_rows(3, 3, Fold::Wide), (2, false));
        assert_eq!(in_rows(3, 4, Fold::Wide), (1, false));
        assert_eq!(in_rows(3, 2, Fold::Middle), (2, false));
        assert_eq!(in_rows(1, 2, Fold::Narrow), (1, false));
    }
}
