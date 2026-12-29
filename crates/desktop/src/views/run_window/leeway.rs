//! How far the run goes by itself once a person says yes to its plan: the line that says it, whose
//! words open the ways it can go for this plan alone, and those ways.
//!
//! The shared window holds which way is picked and whether they are open, and words all of it. Here
//! is what a screen adds: a pick with the mouse closes them with the person on the words that say
//! it, one with the keys leaves them open, and the box scrolls to the way a person is on, since
//! open they can be taller than the part of it that scrolls.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    canvas, div, percentage, prelude::*, px, AnyElement, App, Bounds, ClickEvent, Context, Div,
    Edges, FontWeight, HighlightStyle, MouseButton, MouseDownEvent, Pixels, Point, Role,
    ScrollHandle, SharedString, Transformation, Window,
};
use yunta_domain::outside_plan::Choice;
use yunta_domain::plan::approval::HowFar;
use yunta_render::run_window::{
    Action, LeewayAct, LeewayField, LeewayOptions, LeewayRow, WritingBox,
};

use super::text::{Flow, Heard, Stretch};
use super::RunWindowView;
use crate::theme::DesktopTheme;
use crate::views::components::Icon;
use crate::views::picker::focus_ring;
use crate::views::ways::{bring_into_sight, ways, Way};

/// The words that open the ways, and the ways.
const OPENS: &str = "run-leeway-opens";
const WAYS: &str = "run-ways";

/// The air the ring of the focus and the pointer have beside the words.
const BESIDE: f32 = 3.;

/// What the box scrolls to while the ways are open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Words,
    /// All of them, as they open.
    Ways,
    Way(usize),
}

/// Where a person is among the ways of the box, and what it takes to keep them in sight.
#[derive(Default)]
pub(super) struct Leeway {
    /// The part of the box that scrolls.
    pub(super) above: ScrollHandle,
    /// Where it was scrolled to last. `None` while the ways are closed.
    at: Option<Place>,
    /// The first line of the words, where it was painted.
    words: Rc<Cell<Option<Bounds<Pixels>>>>,
    options: ScrollHandle,
}

/// The ways that `writing` has open.
pub(super) fn open_ways(writing: &WritingBox) -> Option<&LeewayOptions> {
    match writing {
        WritingBox::Writing(writing) => writing.leeway.as_ref()?.options.as_ref(),
        WritingBox::Reading | WritingBox::ReadOnly(_) | WritingBox::Confirming(_) => None,
    }
}

impl Leeway {
    /// They open where they are read from the start, the next time.
    pub(super) const fn are_closed(&mut self) {
        self.at = None;
    }
}

fn id_of(choice: Choice) -> SharedString {
    format!("run-way-{}", choice.key()).into()
}

/// Whether a press was made with something that points, and not with a key.
const fn points(press: &ClickEvent) -> bool {
    !matches!(press, ClickEvent::Keyboard(_))
}

impl RunWindowView {
    /// The line under what the box asks. Its words are a control in the middle of a sentence that
    /// can break over two lines, so it is laid over what they take of each.
    pub(super) fn leeway_line(
        &mut self,
        leeway: &LeewayField,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let HowFar {
            before,
            opens,
            after,
            only_here,
        } = &leeway.line;
        let open = leeway.options.is_some();
        let sign = Icon::Down
            .draw(t, 13., t.ink_primary())
            .with_transformation(Transformation::rotate(percentage(if open {
                0.5
            } else {
                0.
            })))
            // The air it is drawn with would part it from the comma after it.
            .mr(t.scaled(-3.));
        let sign = div().flex().child(sign);
        let look = HighlightStyle {
            color: Some(t.ink_primary()),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..HighlightStyle::default()
        };
        let flow = Flow::default().on(before);
        let whole = SharedString::from(leeway.line.to_string());
        let control = self.opens_the_ways(opens.clone().into(), whole.clone(), open, t, cx);
        let flow = flow.pressed(opens, look, sign, control);
        let flow = flow.on(after).on(only_here.as_deref().unwrap_or_default());
        div()
            .relative()
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(t.ink_body())
            // Beside the control and not around it, or who hears the line would miss it.
            .child(
                div()
                    .id("run-leeway")
                    .role(Role::Label)
                    .aria_label(whole)
                    .absolute()
                    .inset_0(),
            )
            .child(self.flow("run-leeway-line", Heard::ByItsControl, flow, t, cx))
    }

    fn opens_the_ways(
        &mut self,
        words: SharedString,
        whole: SharedString,
        open: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> impl FnOnce(&[Stretch], &mut Window, &mut App) -> AnyElement + 'static {
        let handle = self.handle(&OPENS.into(), cx);
        let (t, view, painted) = (*t, cx.entity(), Rc::clone(&self.leeway.words));
        move |stretches, window, _| {
            painted.set(stretches.first().map(|line| line.whole));
            let beside = t.scaled(BESIDE);
            let sides = Edges {
                left: beside,
                right: beside,
                ..Edges::default()
            };
            let lines: Rc<[Bounds<Pixels>]> = (stretches.iter())
                .map(|line| line.whole.extend(sides))
                .collect();
            // What it covers has other words of the line in it too.
            let is_on = {
                let lines = Rc::clone(&lines);
                move |at: &Point<Pixels>| lines.iter().any(|line| line.contains(at))
            };
            let (is_down_on, is_up_on) = (is_on.clone(), is_on.clone());
            let ringed = handle.is_focused(window) && window.last_input_was_keyboard();
            let under = if is_on(&window.mouse_position()) {
                t.ink_primary()
            } else {
                t.border_strong()
            };
            let corner = stretches.iter().map(|line| line.whole.origin);
            let corner = corner.reduce(|a, b| a.min(&b)).unwrap_or_default();
            let lines = stretches.iter().enumerate().map(|(at, line)| {
                let from = line.whole.origin - corner;
                div()
                    .id(at)
                    .when(at == 0, |line| line.debug_selector(|| OPENS.to_string()))
                    .absolute()
                    .left(from.x - beside)
                    .top(from.y)
                    .w(line.whole.size.width + beside * 2.)
                    .h(line.whole.size.height)
                    .rounded(t.scaled(4.))
                    .cursor_pointer()
                    // Paints it again when the pointer comes and goes.
                    .hover(|line| line)
                    .when(ringed, |line| line.shadow(focus_ring(&t)))
                    .child(
                        div()
                            .absolute()
                            .left(beside)
                            .bottom(t.scaled(2.))
                            .w(line.words.size.width)
                            .h(px(1.))
                            .bg(under),
                    )
            });
            div()
                .id(OPENS)
                .role(Role::Button)
                .aria_label(words)
                .aria_description(whole)
                .aria_expanded(open)
                .track_focus(&handle)
                .relative()
                .size_full()
                .on_mouse_down(
                    MouseButton::Left,
                    move |event: &MouseDownEvent, window, _| {
                        if !is_down_on(&event.position) {
                            window.prevent_default();
                        }
                    },
                )
                .on_click(move |event, _, cx| {
                    if event.mouse_position().is_none_or(|at| is_up_on(&at)) {
                        view.update(cx, |view, cx| view.show_the_ways(!open, cx));
                    }
                })
                .children(lines)
                .into_any_element()
        }
    }

    fn show_the_ways(&self, open: bool, cx: &mut Context<Self>) {
        self.act(Action::Leeway(LeewayAct::Show(open)), cx);
    }

    /// The ways the run can go for this plan alone.
    pub(super) fn ways(
        &mut self,
        options: &LeewayOptions,
        t: &DesktopTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let title = SharedString::from(options.title.clone());
        let rows = options.rows.iter();
        let rows = rows.map(|row| self.way(row, cx)).collect();
        div()
            .relative()
            .flex()
            .flex_col()
            .gap(t.scaled(6.))
            .px(t.scaled(14.))
            .py(t.scaled(12.))
            .border_b_1()
            .border_color(t.border_subtle())
            .child(
                div()
                    .text_size(t.scaled(13.))
                    .line_height(t.scaled(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(title.clone()),
            )
            .child(ways(WAYS, title, rows, t, window).track_scroll(&self.leeway.options))
            .children(self.keeps_the_ways_in_sight(options, t, window, cx))
    }

    fn way(&mut self, row: &LeewayRow, cx: &Context<Self>) -> Way {
        let id = id_of(row.choice);
        let choice = row.choice;
        let picks = cx.listener(move |view, press: &ClickEvent, window, cx| {
            view.act(Action::Leeway(LeewayAct::Pick(choice)), cx);
            if points(press) {
                view.close_the_ways(window, cx);
            }
        });
        Way {
            focus: self.handle(&id, cx),
            id,
            name: row.name.clone().into(),
            says: row.says.clone().into(),
            tag: None,
            picked: row.picked,
            blocked: row.blocked.clone().map(Into::into),
            picks: Some(Box::new(picks)),
            more: None,
        }
    }

    fn close_the_ways(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_the_ways(false, cx);
        self.handle(&OPENS.into(), cx).focus(window, cx);
    }

    /// Closes the ways, if they are open. Who was on one of them goes to the words that open them,
    /// and anybody else stays where they are.
    pub(super) fn leaves_the_ways(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let now = self.store.read(cx).clock.now();
        let writing = self.screen(cx).map(|screen| screen.window.writing_box(now));
        let is_open = writing.is_some_and(|writing| open_ways(&writing).is_some());
        if is_open && self.way_in_hand(window).is_some() {
            self.close_the_ways(window, cx);
        } else if is_open {
            self.show_the_ways(false, cx);
        }
        is_open
    }

    fn way_in_hand(&self, window: &Window) -> Option<Choice> {
        let focused = self.focused_control(window)?;
        let mut all = Choice::ALL.into_iter();
        all.find(|choice| id_of(*choice) == focused)
    }

    /// Scrolls the box to them as they open, and then to where a person goes.
    fn keeps_the_ways_in_sight(
        &mut self,
        options: &LeewayOptions,
        t: &DesktopTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let way = self.way_in_hand(window).and_then(|on| {
            let mut rows = options.rows.iter();
            rows.position(|row| row.choice == on).map(Place::Way)
        });
        let words = self.handles.get(OPENS);
        let words = words.filter(|words| words.is_focused(window));
        let on = way.or(words.map(|_| Place::Words));
        let was = self.leeway.at;
        let goes_to = match was {
            None => Some(Place::Ways),
            Some(was) => on.filter(|on| *on != was),
        };
        self.leeway.at = on.or(was).or(goes_to);
        let goes_to = goes_to?;
        let (ways, words) = (self.leeway.options.clone(), Rc::clone(&self.leeway.words));
        let (above, view) = (self.leeway.above.clone(), cx.entity());
        let scrolls = move |whole: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
            let place = match goes_to {
                Place::Ways => Some(whole),
                Place::Way(at) => ways.bounds_for_item(at),
                Place::Words => words.get(),
            };
            if let Some(place) = place {
                bring_into_sight(place, &above, view.clone(), window, cx);
            }
        };
        let whole = canvas(scrolls, |_, (), _, _| {}).absolute().inset_0();
        // Half of the air under them is enough, and leaves more of what the box asks in sight.
        Some(whole.bottom(t.scaled(6.)))
    }
}
