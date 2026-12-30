//! The days of a trip over their map, tied by the numbers of the places they go to.
//!
//! The daemon lays the map out, so that nothing on it covers another thing. What this does is draw
//! it: all of it scaled at once, by the width its column gives it.

use gpui::{
    canvas, div, fill, point, prelude::*, px, size, AnyElement, App, Bounds, Context, Div,
    FontWeight, Hsla, PathBuilder, Pixels, Role, SharedString, Window,
};
use yunta_domain::plan::card::{
    Anchor, DayShade, MapScale, PlaceLabel, PlaceView, RouteLine, RouteMap, RoutePin, Spot, WayView,
};

use super::marks::{letters, named, quiet, widest};
use super::{Flow, Heard, RunWindowView, Sheet};
use crate::theme::{tinted, DesktopTheme};

/// The column the map has beside its days, which leaves them the rest.
const BESIDE_THE_DAYS: f32 = 252.;

/// The widest the map is where it has a column of its own: more would only spread it.
const WIDEST: f32 = 340.;

/// The tallest a map is, by the width it has: one that says it is taller is shown whole in less of
/// it, for the days under it to stay in reach.
const TALLEST: f32 = 2.;

/// From the middle of a number to the outside of its rim, half of which is over its circle.
const PIN: f32 = 10.;

/// The same of the dot of a place that no row names.
const DOT: f32 = 4.;

/// The height of the line of a name, whose letters stand three over its bottom.
const LINE: (f32, f32) = (13., 3.);

/// The least the hours of the days take, for all of them to start their words at one place.
const HOUR: f32 = 42.;

/// The most of the days that the hours take: a longer one goes on in a second line.
const MOST_FOR_THE_HOURS: f32 = 0.4;

/// The ground of what belongs to a day, and the ink of a number on it.
fn inks_of(shade: DayShade, t: &DesktopTheme) -> (Hsla, Hsla) {
    match shade {
        DayShade::Light => (t.data(0.58), t.ink_primary()),
        DayShade::Whole => (t.data(1.), t.surface_base()),
        DayShade::Dark => {
            let data = t.tokens.dataviz.at(0);
            (tinted(data, 0.38, t.tokens.ink.primary), t.surface_base())
        }
    }
}

/// Paints the ways and the line of the scale, `scale` pixels a point of the map.
fn paint_the_ground(
    ways: &[(WayView, Hsla)],
    line: Option<(&MapScale, Hsla)>,
    (bounds, scale): (Bounds<Pixels>, f32),
    window: &mut Window,
) {
    let at = |x: f32, y: f32| bounds.origin + point(px(x * scale), px(y * scale));
    let spot = |Spot { x, y }: Spot| at(f32::from(x), f32::from(y));
    for (way, ink) in ways {
        let mut path = PathBuilder::stroke(px(2. * scale));
        path.move_to(spot(way.from));
        path.curve_to(spot(way.to), spot(way.by));
        if let Ok(path) = path.build() {
            window.paint_path(path, *ink);
        }
    }
    if let Some((line, ink)) = line {
        let (left, y) = (f32::from(line.at.x), f32::from(line.at.y));
        let wide = f32::from(line.wide);
        for (x, top, across, down) in [
            (left, y, wide, 1.),
            (left, y - 3., 1., 6.),
            (left + wide, y - 3., 1., 6.),
        ] {
            let bar = size(px(across * scale), px(down * scale));
            window.paint_quad(fill(Bounds::new(at(x, top), bar), ink));
        }
    }
}

/// Which of the two ways a number is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pin {
    /// On its place, this many pixels of the design a point of the map.
    OnTheMap(f32),
    /// Beside what a person does there.
    InADay,
}

impl RunWindowView {
    pub(super) fn route(
        &mut self,
        sheet: &Sheet<'_>,
        route: &RouteMap,
        cx: &Context<Self>,
    ) -> AnyElement {
        const BETWEEN: f32 = 22.;
        let t = sheet.t;
        let both = div().w_full().flex();
        if sheet.fold.is_narrow() {
            let map = self.map(sheet, route, sheet.width.min(WIDEST), cx);
            let days = self.days(sheet, route, sheet.width, cx);
            both.flex_col().gap(t.scaled(10.)).child(map).child(days)
        } else {
            let map = self.map(sheet, route, BESIDE_THE_DAYS, cx);
            let days = sheet.width - BESIDE_THE_DAYS - BETWEEN;
            let days = self.days(sheet, route, days, cx);
            both.items_start()
                .gap(t.scaled(BETWEEN))
                .child(map)
                .child(days.flex_1().min_w_0())
        }
        .into_any_element()
    }

    fn map(
        &self,
        sheet: &Sheet<'_>,
        route: &RouteMap,
        width: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let (wide, high) = (route.wide.max(1), route.high.max(1));
        let scale = (width / f32::from(wide)).min(width * TALLEST / f32::from(high));
        let scaled = |points: f32| t.scaled(points * scale);
        // What it shows, for who does not see it: which number is at each place.
        let says = route.places.iter().map(|place| match place.pin {
            Some(pin) => format!("{} {}", place.name, pin.number),
            None => place.name.clone(),
        });
        let says = says.chain(route.scale.iter().map(|scale| scale.says.clone()));
        let says: Vec<_> = says.filter(|says| !says.is_empty()).collect();
        let ways: Vec<_> = (route.ways.iter())
            .map(|way| (*way, inks_of(way.shade, t).0))
            .collect();
        let (line, ink, zoom) = (route.scale.clone(), t.border_strong(), t.zoom);
        let paints = move |bounds: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
            let line = line.as_ref().map(|line| (line, ink));
            paint_the_ground(&ways, line, (bounds, scale * zoom), window);
        };
        let mut ground = named(sheet.id("map"), Role::Image, says.join(", ").into())
            .relative()
            .flex_none()
            .w(scaled(f32::from(route.wide)))
            .h(scaled(f32::from(route.high)))
            .rounded(t.scaled(8.))
            .bg(t.surface_subtle())
            .child(canvas(|_, _, _| (), paints).absolute().size_full());
        for place in &route.places {
            let (x, y) = (f32::from(place.at.x), f32::from(place.at.y));
            let on_it = |thing: Div, half: f32| {
                thing
                    .absolute()
                    .left(scaled(x - half))
                    .top(scaled(y - half))
            };
            if let Some(pin) = place.pin {
                let id = sheet.id(&format!("map:{}", pin.number));
                let pin = self.pin(sheet, id, pin, Pin::OnTheMap(scale), cx);
                ground = ground.child(on_it(div(), PIN).child(pin));
            } else if place.label.is_some() {
                let dot = on_it(div(), DOT).size(scaled(2. * DOT));
                ground = ground.child(dot.rounded_full().bg(t.data_faint()));
            }
            if let Some(label) = place.label {
                ground = ground.child(name_on_the_map(label, &place.name, scale, t));
            }
        }
        let says = route.scale.as_ref().map(|line| {
            let over = PlaceLabel {
                at: Spot {
                    x: line.at.x.saturating_add(line.wide / 2),
                    y: line.at.y.saturating_sub(6),
                },
                anchor: Anchor::Middle,
            };
            name_on_the_map(over, &line.says, scale, t)
                .font_weight(FontWeight::NORMAL)
                .text_color(t.ink_muted())
        });
        ground.children(says).into_any_element()
    }

    /// The number of a place. Pointing at one marks all of the same place, on the map and in the
    /// days.
    fn pin(
        &self,
        sheet: &Sheet<'_>,
        id: SharedString,
        pin: RoutePin,
        shows: Pin,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let t = sheet.t;
        let (ground, ink) = inks_of(pin.shade, t);
        let row = sheet.key.clone();
        let pointed = self.pointing.is_at_pin(sheet.key, pin.number);
        let circle = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(ground)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(ink)
            .child(pin.number.to_string());
        let circle = match shows {
            Pin::OnTheMap(scale) => circle
                .size(t.scaled(2. * PIN * scale))
                .text_size(t.scaled(11. * scale))
                .line_height(t.scaled(14. * scale))
                .border_2()
                .border_color(if pointed {
                    t.border_focus()
                } else {
                    t.surface_base()
                }),
            Pin::InADay => circle
                .min_w(t.scaled(16.))
                .h(t.scaled(16.))
                .px(t.scaled(3.))
                .text_size(t.scaled(11.))
                .line_height(t.scaled(16.))
                .when(pointed, |pin| {
                    pin.shadow(vec![gpui::BoxShadow::new(px(0.), px(0.), t.border_focus())
                        .spread_radius(px(2.))])
                }),
        };
        let selector = id.clone();
        circle
            .id(id)
            .debug_selector(move || selector.to_string())
            .on_hover(cx.listener(move |view, over: &bool, _, cx| {
                view.points_at_pin(&row, over.then_some(pin.number), cx);
            }))
    }

    /// The days, in a column this wide.
    fn days(&self, sheet: &Sheet<'_>, route: &RouteMap, width: f32, cx: &Context<Self>) -> Div {
        let t = sheet.t;
        let rows = route.days.iter().flat_map(|day| &day.rows);
        let hours = widest(rows.map(|row| row.at.as_str()), 12.5, cx);
        let hours = hours.min(width * MOST_FOR_THE_HOURS).max(HOUR);
        let mut all = div().flex().flex_col().gap(t.scaled(9.));
        for (nth, day) in route.days.iter().enumerate() {
            let name = Flow::default().text(&day.name);
            let name = self.says(sheet, &format!("day:{nth}"), Heard::Heading(4), name, cx);
            let mut shown = div().child(
                letters(13., 20., t.ink_primary(), t)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name),
            );
            if let Some(goes) = &day.goes {
                let goes = Flow::default().text(goes);
                let goes = self.says(sheet, &format!("day:{nth}/goes"), Heard::Text, goes, cx);
                shown = shown.child(letters(12.5, 19., t.ink_muted(), t).child(goes));
            }
            for (line, row) in day.rows.iter().enumerate() {
                let scope = format!("day:{nth}/{line}");
                let at = Flow::default().text(&row.at);
                let at = self.says(sheet, &format!("{scope}/at"), Heard::Text, at, cx);
                let there = row.place.and_then(|place| route.places.get(place as usize));
                let what = self.what_and_where(sheet, &scope, row, there, cx);
                let what = self.says(sheet, &scope, Heard::Text, what, cx);
                shown = shown.child(
                    letters(12.5, 19., t.ink_body(), t)
                        .flex()
                        .gap(t.scaled(8.))
                        .child(
                            div()
                                .flex_none()
                                .w(t.scaled(hours))
                                .text_color(t.ink_muted())
                                .child(at),
                        )
                        .child(div().flex_1().min_w_0().child(what)),
                );
            }
            all = all.child(shown);
        }
        all
    }

    /// What a person does at one moment, with the number of the place, and with its name where the
    /// map has no room for it.
    fn what_and_where(
        &self,
        sheet: &Sheet<'_>,
        scope: &str,
        row: &RouteLine,
        there: Option<&PlaceView>,
        cx: &Context<Self>,
    ) -> Flow {
        let t = sheet.t;
        let what = Flow::default().text(&row.what);
        let unnamed = there.filter(|place| place.label.is_none());
        let what = match unnamed {
            Some(place) => what.styled(&format!("· {}", place.name), quiet(t)),
            None => what,
        };
        match there.and_then(|place| place.pin) {
            Some(pin) => {
                let words = SharedString::from(pin.number.to_string());
                let id = sheet.id(&format!("{scope}/pin"));
                let pin = self.pin(sheet, id, pin, Pin::InADay, cx);
                what.thing(t.scaled(2.), pin.role(Role::Label).aria_label(words))
            }
            None => what,
        }
    }
}

/// A name with its line where the map has room for it. Its ground is the one of the map, so a way
/// that goes by does not touch its letters.
fn name_on_the_map(label: PlaceLabel, words: &str, scale: f32, t: &DesktopTheme) -> Div {
    let (line, under) = LINE;
    let place = div()
        .absolute()
        .left(t.scaled(f32::from(label.at.x) * scale))
        .top(t.scaled((f32::from(label.at.y) - line + under) * scale))
        .w(px(0.))
        .flex()
        .text_size(t.scaled(11. * scale))
        .line_height(t.scaled(line * scale))
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.ink_body());
    let place = match label.anchor {
        Anchor::Start => place.justify_start(),
        Anchor::Middle => place.justify_center(),
        Anchor::End => place.justify_end(),
    };
    place.child(
        div()
            .flex_none()
            .whitespace_nowrap()
            .rounded(t.scaled(3.))
            .bg(t.surface_subtle().opacity(0.8))
            .child(words.to_string()),
    )
}
