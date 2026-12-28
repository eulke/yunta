//! The signs of the app: how a thing stands, how many times the run came back to a step, and how
//! much of a total is done. Each one is painted from what the domain says of it, so nothing here
//! picks a sign, a tone or a word.
//!
//! A count hangs a [`Card`] with its parts. GPUI's tooltip cannot be that card: it opens for a
//! pointer alone and Escape does not close it. [`WithCard`] opens also for the keyboard and for a
//! press. Whoever does not see the card hears its words once, in the name of what it hangs from, so
//! the card itself is not in the accessibility tree.

use std::time::Duration;

use gpui::{
    div, percentage, prelude::*, svg, Animation, AnimationExt, AnyElement, App, Context, Div,
    ElementId, Entity, FocusHandle, FontWeight, Hsla, KeystrokeEvent, MouseButton, Role,
    SharedString, Stateful, Subscription, Svg, Task, Transformation, Window,
};
use yunta_domain::breakdown::{counted, Breakdown, BreakdownPart};
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::visits::VisitsSign;
use yunta_render::mark::tone_of;

use super::picker::{beside, focus_ring};
use crate::inbox::{cases_say, parts_say};
use crate::theme::DesktopTheme;

/// The side of a sign beside words of 13: as tall as a capital letter and its air.
pub(crate) const SIGN: f32 = 14.;

/// One turn of a sign that runs: fast enough to read as work, slow enough to follow.
const TURN: Duration = Duration::from_millis(800);

/// How many times a turn is painted: the fewest that read as one movement.
const STEPS_OF_A_TURN: usize = 10;

/// How long a pointer rests before the card opens, so crossing a list opens none.
const RESTS: Duration = Duration::from_millis(250);

/// How long the card waits for a pointer that left, which is enough to cross the gap to it.
const LEAVES: Duration = Duration::from_millis(200);

/// Over every panel of a page, which never has a count that opens under it.
const LAYER: usize = 4;

/// The widest a card goes, about forty letters: the longest part of one takes a line.
const CARD_WIDTH: f32 = 300.;

/// What a total that fills up counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Things {
    pub(crate) one: &'static str,
    pub(crate) many: &'static str,
    /// What one is once it is through.
    pub(crate) done: &'static str,
}

/// The tasks of a plan.
pub(crate) const TASKS: Things = Things {
    one: "task",
    many: "tasks",
    done: "done",
};

/// What the reviewers of a step owe.
pub(crate) const REVIEW_REPORTS: Things = Things {
    one: "review report",
    many: "review reports",
    done: "done",
};

const CROSS: &str = "M8.6 8.6l6.8 6.8M15.4 8.6l-6.8 6.8";
const QUESTION: &str = "M9.2 9.4a2.85 2.85 0 0 1 5.55.9c0 1.9-2.75 2.3-2.75 3.7M12 17.3v.01";
const ROUND_AND_ON: &str = r#"<path d="m16 14 4 4-4 4"/><path d="m20 10a8 8 0 1 0-8 8h8"/>"#;

/// The strokes of `mark` in a square of 24. What waits for an answer is a disc with its drawing cut
/// out, and the rest is a ring.
fn strokes(mark: Mark) -> String {
    let ring = |inside: &str| format!(r#"<circle cx="12" cy="12" r="10"/>{inside}"#);
    let line = |path: &str| ring(&format!(r#"<path d="{path}"/>"#));
    let disc = |cut: &str| {
        format!(
            r##"<mask id="cut"><rect width="24" height="24" fill="white" stroke="none"/><path d="{cut}" stroke="black" stroke-width="2.7"/></mask><circle cx="12" cy="12" r="11" fill="black" stroke="none" mask="url(#cut)"/>"##
        )
    };
    // by hand: the one drawing of each mark
    match mark {
        Mark::FailedNeedsYou => disc(CROSS),
        Mark::Failed => line(CROSS),
        Mark::NeedsYou => disc(QUESTION),
        Mark::Asked => line(QUESTION),
        Mark::Running => concat!(
            r#"<circle cx="12" cy="12" r="10" opacity="0.3"/>"#,
            r#"<path d="m12 2a10 10 0 0 1 8.66 15" stroke-width="2.4"/>"#
        )
        .to_string(),
        Mark::Stopped => ring(
            r#"<rect x="7.5" y="7.5" width="9" height="9" rx="1" fill="black" stroke="none"/>"#,
        ),
        Mark::NotStarted => {
            r#"<circle cx="12" cy="12" r="10" stroke-dasharray="3.8 4.05" stroke-dashoffset="1.9"/>"#
                .to_string()
        }
        Mark::NotNeeded => line("M7.5 12h9"),
        Mark::Done => line("M7.8 12.4l2.9 2.9 5.6-6"),
        Mark::SentBack => line("m16.5 12h-9M11 8.5 7.5 12l3.5 3.5"),
    }
}

/// `strokes` as a document. Only its alpha is painted, in the ink of whoever draws it.
fn document(strokes: &str) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="black" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{strokes}</svg>"#
    )
}

/// The drawing of `mark`, as whoever looks at it outside the app needs it.
#[must_use]
pub fn drawing(mark: Mark) -> String {
    document(&strokes(mark))
}

fn draw(strokes: &str, size: f32, ink: Hsla, t: &DesktopTheme) -> Svg {
    svg()
        .data(document(strokes).as_bytes())
        .size(t.scaled(size))
        .flex_shrink_0()
        .text_color(ink)
}

/// The color of `mark`, for its sign and for the word beside it.
pub(crate) fn ink_of(mark: Mark, t: &DesktopTheme) -> Hsla {
    t.tone_fg(tone_of(mark))
}

/// How something stands, in the color of its state.
pub(crate) fn sign(mark: Mark, size: f32, t: &DesktopTheme) -> AnyElement {
    sign_in(mark, size, ink_of(mark, t), t)
}

/// The same in `ink`, for what is over and for a row that has a color of its own. One that runs
/// turns, unless the person asked their system for less motion.
pub(crate) fn sign_in(mark: Mark, size: f32, ink: Hsla, t: &DesktopTheme) -> AnyElement {
    let drawn = draw(&strokes(mark), size, ink, t);
    if mark != Mark::Running {
        return drawn.into_any_element();
    }
    let turn = Animation::new(TURN)
        .repeat_synced()
        .with_steps(STEPS_OF_A_TURN);
    drawn
        .with_animation("turning", turn, |sign, turned| {
            sign.with_transformation(Transformation::rotate(percentage(turned)))
        })
        .into_any_element()
}

/// The sign of `state` and its word, both in its color.
pub(crate) fn state(state: &impl Marked, t: &DesktopTheme) -> Div {
    said(state.mark(), state.word(), t)
}

/// The same with the word of whoever knows who must answer.
pub(crate) fn said(mark: Mark, word: impl Into<SharedString>, t: &DesktopTheme) -> Div {
    part(mark, word, ink_of(mark, t), t)
}

fn part(mark: Mark, says: impl Into<SharedString>, ink: Hsla, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(t.scaled(5.))
        .text_color(ink)
        .child(sign_in(mark, SIGN, ink, t))
        .child(says.into())
}

/// What a total that stays open writes beside it: `[✕] 3 failed`. In `ink` where what it counts is
/// over, and otherwise each part in its own color.
pub(crate) fn exceptions(of: &Breakdown, ink: Option<Hsla>, t: &DesktopTheme) -> Vec<Div> {
    let parts = of.exceptions().map(|it| {
        let ink = ink.unwrap_or_else(|| ink_of(it.mark, t));
        part(it.mark, it.said(), ink, t)
    });
    parts.collect()
}

/// The same beside a title that says `need you`, which already counts the questions.
pub(crate) fn beside_needs_you(of: &Breakdown, t: &DesktopTheme) -> Vec<Div> {
    let parts = of.exceptions().filter(|it| it.mark != Mark::NeedsYou);
    let parts = parts.map(|it| part(it.mark, it.said(), ink_of(it.mark, t), t));
    parts.collect()
}

/// What hangs from a count: the total, and each part of it with its sign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Card {
    title: SharedString,
    parts: Vec<(Mark, SharedString)>,
}

impl Card {
    pub(crate) fn of_visits(sign: &VisitsSign) -> Self {
        let parts = sign.parts.iter();
        Self {
            title: sign.title.clone().into(),
            parts: parts
                .map(|part| (part.mark, part.said.clone().into()))
                .collect(),
        }
    }

    /// `7 cases need you`, then `3 failed` and `4 wait for your answer`.
    pub(crate) fn of_cases(needs_you: &Breakdown) -> Self {
        let parts = parts_say(needs_you).into_iter();
        Self {
            title: cases_say(needs_you).into(),
            parts: parts.map(|(mark, says)| (mark, says.into())).collect(),
        }
    }

    /// `3 tasks`, then `1 failed` and `2 done`.
    pub(crate) fn of_total(of: &Breakdown, things: Things) -> Self {
        let total = usize::try_from(of.total()).unwrap_or(usize::MAX);
        let parts = of.parts().iter();
        Self {
            title: counted(total, things.one, things.many).into(),
            parts: parts.map(|part| (part.mark, part.said().into())).collect(),
        }
    }

    fn paint(&self, id: &SharedString, t: &DesktopTheme) -> Stateful<Div> {
        let selector = id.to_string();
        let ink = t.surface_base();
        let parts = self.parts.iter().map(|(mark, says)| {
            div()
                .flex()
                .items_center()
                .gap(t.scaled(8.))
                .child(sign_in(*mark, SIGN, ink, t))
                .child(div().min_w_0().child(says.clone()))
        });
        div()
            .id(id.clone())
            .debug_selector(move || selector)
            .occlude()
            // Laid out by itself, a block takes all the width of the window.
            .flex()
            .flex_col()
            .max_w(t.scaled(CARD_WIDTH))
            .px(t.scaled(12.))
            .pt(t.scaled(8.))
            .pb(t.scaled(9.))
            .rounded(t.scaled(8.))
            .bg(t.ink_primary())
            .shadow(t.shadow(t.tokens.shadows.md))
            .text_color(ink)
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .font_weight(FontWeight::NORMAL)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.title.clone()),
            )
            .children(parts)
    }
}

/// Whether a card is open, and what is about to open it or to close it.
struct Hanging {
    open: bool,
    turns: Option<Task<()>>,
    /// Escape closes it wherever the focus is.
    escape: Option<Subscription>,
    follows: Option<(FocusHandle, [Subscription; 2])>,
}

impl Hanging {
    const fn new() -> Self {
        Self {
            open: false,
            turns: None,
            escape: None,
            follows: None,
        }
    }

    fn set(&mut self, open: bool, cx: &mut Context<Self>) {
        self.turns = None;
        if self.open == open {
            return;
        }
        self.open = open;
        let card = cx.weak_entity();
        self.escape = open.then(|| {
            cx.intercept_keystrokes(move |pressed: &KeystrokeEvent, _, cx| {
                if pressed.keystroke.key == "escape" {
                    cx.stop_propagation();
                    // best-effort: a card that left the screen is closed.
                    let _ = card.update(cx, |card, cx| card.set(false, cx));
                }
            })
        });
        cx.notify();
    }

    /// A pointer came or left, over what holds the card or over the card.
    fn pointer(&mut self, over: bool, cx: &Context<Self>) {
        let waits = if over { RESTS } else { LEAVES };
        self.turns = (self.open != over).then(|| {
            cx.spawn(async move |card, cx| {
                cx.background_executor().timer(waits).await;
                // best-effort: a card that left the screen is closed.
                let _ = card.update(cx, |card, cx| card.set(over, cx));
            })
        });
    }

    /// Opens it while the keyboard is on `focus`. A press takes the focus too, and says nothing.
    fn follow(&mut self, focus: &FocusHandle, window: &mut Window, cx: &mut Context<Self>) {
        if (self.follows.as_ref()).is_some_and(|(followed, _)| followed == focus) {
            return;
        }
        // The focus is told while the window paints, and what changes then waits for another paint.
        let comes = cx.on_focus(focus, window, |_, window, cx| {
            if window.last_input_was_keyboard() {
                cx.defer_in(window, |card, _, cx| card.set(true, cx));
            }
        });
        let goes = cx.on_blur(focus, window, |_, window, cx| {
            cx.defer_in(window, |card, _, cx| card.set(false, cx));
        });
        self.follows = Some((focus.clone(), [comes, goes]));
    }
}

/// `holder` with the card that hangs from it.
#[derive(IntoElement)]
pub(crate) struct WithCard {
    id: SharedString,
    holder: Stateful<Div>,
    of: Card,
    /// Of the control it is part of, or its own when it is one. `None` keeps one for it.
    focus: Option<FocusHandle>,
    is_alone: bool,
    theme: DesktopTheme,
}

impl WithCard {
    /// A press on `holder` does what the control with `focus` does, and closes the card. The
    /// control says the parts in its name.
    pub(crate) fn in_control(
        id: impl Into<SharedString>,
        holder: Stateful<Div>,
        of: Card,
        focus: Option<FocusHandle>,
        t: &DesktopTheme,
    ) -> Self {
        Self {
            id: id.into(),
            holder,
            of,
            focus,
            is_alone: false,
            theme: *t,
        }
    }

    /// `holder` is a control by itself, so the keyboard and a finger reach the card. `name` says
    /// what the card does. A page that walks its own controls brings the `focus` of this one.
    fn alone(
        id: impl Into<SharedString>,
        holder: Div,
        name: impl Into<SharedString>,
        of: Card,
        focus: Option<FocusHandle>,
        t: &DesktopTheme,
    ) -> Self {
        let id = id.into();
        let selector = id.to_string();
        let holder = holder
            .id(id.clone())
            .debug_selector(move || selector)
            .role(Role::Button)
            .aria_label(name)
            .flex_shrink_0()
            .cursor_default()
            .rounded_full()
            .focus_visible(|holder| holder.shadow(focus_ring(t)));
        Self {
            id,
            holder,
            of,
            focus,
            is_alone: true,
            theme: *t,
        }
    }
}

impl RenderOnce for WithCard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            holder,
            of,
            focus,
            is_alone,
            theme: t,
        } = self;
        let card_id = SharedString::from(format!("{id}/card"));
        let key = ElementId::from(card_id.clone());
        let card: Entity<Hanging> = window.use_keyed_state(key, cx, |_, _| Hanging::new());
        let pointer = |card: &Entity<Hanging>| {
            let card = card.clone();
            move |over: &bool, _: &mut Window, cx: &mut App| {
                card.update(cx, |card, cx| card.pointer(*over, cx));
            }
        };
        let press = card.clone();
        let focus = focus.unwrap_or_else(|| {
            let key = ElementId::from(SharedString::from(format!("{id}/focus")));
            let focus = window.use_keyed_state(key, cx, |_, cx| cx.focus_handle().tab_stop(true));
            focus.read(cx).clone()
        });
        card.update(cx, |card, cx| card.follow(&focus, window, cx));
        let holder = holder.on_hover(pointer(&card)).map(|holder| {
            if is_alone {
                holder
                    .track_focus(&focus)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        press.update(cx, |card, cx| card.set(true, cx));
                    })
            } else {
                holder.on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    press.update(cx, |card, cx| card.set(false, cx));
                })
            }
        });
        if !card.read(cx).open {
            return beside(holder);
        }
        let over = pointer(&card);
        beside(holder).panel(LAYER, move |_, _, _| {
            let outside = card;
            of.paint(&card_id, &t)
                .on_hover(over)
                .on_mouse_down_out(move |_, _, cx| {
                    outside.update(cx, |card, cx| card.set(false, cx));
                })
                .into_any_element()
        })
    }
}

/// `↻ 4`: how many times the run entered a step. It is no state, so it has neither ring nor color.
fn pill(sign: &VisitsSign, t: &DesktopTheme) -> Div {
    let ink = t.ink_body();
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(t.scaled(3.))
        .h(t.scaled(18.))
        .pl(t.scaled(5.))
        .pr(t.scaled(7.))
        .rounded_full()
        .bg(t.ink_primary().opacity(0.08))
        .text_color(ink)
        .text_size(t.scaled(11.))
        .line_height(t.scaled(18.))
        .font_weight(FontWeight::BOLD)
        // Under the pointer a link underlines its name, and this number is no part of it.
        .text_decoration_0()
        .child(draw(ROUND_AND_ON, 13., ink, t))
        .child(SharedString::from(sign.total.to_string()))
}

/// The visits inside the control with `focus`, whose name says them.
pub(crate) fn visits_in(
    id: impl Into<SharedString>,
    sign: &VisitsSign,
    focus: FocusHandle,
    t: &DesktopTheme,
) -> WithCard {
    let id = id.into();
    let selector = id.to_string();
    let holder = pill(sign, t)
        .id(id.clone())
        .debug_selector(move || selector);
    WithCard::in_control(id, holder, Card::of_visits(sign), Some(focus), t)
}

/// The same pill inside something bigger that has the card.
pub(crate) fn visits_drawn(id: &SharedString, sign: &VisitsSign, t: &DesktopTheme) -> Div {
    let selector = id.to_string();
    pill(sign, t).debug_selector(move || selector)
}

/// The visits beside a name that is no control: a button by itself.
pub(crate) fn visits(
    id: impl Into<SharedString>,
    sign: &VisitsSign,
    focus: Option<FocusHandle>,
    t: &DesktopTheme,
) -> WithCard {
    let card = Card::of_visits(sign);
    WithCard::alone(id, pill(sign, t), sign.sentence(), card, focus, t)
}

/// `check, done. Visited 4 times: failed 3 times, then done`: what holds the count says it once.
pub(crate) fn name_with_visits(name: &str, sign: Option<&VisitsSign>) -> SharedString {
    match sign {
        Some(sign) => format!("{name}. {}", sign.sentence()).into(),
        None => name.to_string().into(),
    }
}

/// A total that fills up: `✓ 2/3  [✕] 1`. The tick is quiet until nothing is missing. Its name
/// begins with what is painted: `2/3 tasks done, 1 failed`.
pub(crate) fn filled(
    id: impl Into<SharedString>,
    of: &Breakdown,
    things: Things,
    focus: Option<FocusHandle>,
    t: &DesktopTheme,
) -> WithCard {
    let (done, total) = (of.done(), of.total());
    let tick = if done == total {
        ink_of(Mark::Done, t)
    } else {
        t.ink_muted()
    };
    let fraction = div()
        .flex()
        .items_center()
        .gap(t.scaled(5.))
        .text_color(t.ink_body())
        .child(sign_in(Mark::Done, SIGN, tick, t))
        .child(SharedString::from(format!("{done}/{total}")));
    let beside =
        (of.exceptions()).map(|it| part(it.mark, it.count.to_string(), ink_of(it.mark, t), t));
    let holder = div()
        .flex()
        .items_center()
        .gap(t.scaled(10.))
        .child(fraction)
        .children(beside);
    let all = counted(
        usize::try_from(total).unwrap_or(usize::MAX),
        things.one,
        things.many,
    );
    let name = std::iter::once(format!("{done}/{all} {}", things.done))
        .chain(of.exceptions().map(BreakdownPart::said))
        .collect::<Vec<_>>()
        .join(", ");
    WithCard::alone(id, holder, name, Card::of_total(of, things), focus, t)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::sync::Arc;

    use gpui::SvgRenderer;

    use super::*;

    /// Big enough that no drawing is lost between two pixels.
    const TIMES: f32 = 4.;

    /// How much of the square each pixel of `mark` covers, as the app paints it.
    fn painted(mark: Mark) -> Vec<u8> {
        let renderer = SvgRenderer::new(Arc::new(()));
        let image = renderer.render_single_frame(drawing(mark).as_bytes(), TIMES);
        let image = image.unwrap();
        let (pixels, _) = image.as_bytes(0).unwrap().as_chunks::<4>();
        pixels.iter().map(|pixel| pixel[3]).collect()
    }

    /// Whoever does not see colors tells one state from another by its drawing alone.
    #[test]
    fn no_two_states_have_the_same_drawing() {
        let all: Vec<_> = Mark::ALL.map(|mark| (mark, painted(mark))).into();
        for (at, (mark, drawn)) in all.iter().enumerate() {
            assert!(drawn.iter().any(|alpha| *alpha > 0), "{mark:?} is empty");
            for (other, of_other) in &all[at + 1..] {
                assert_ne!(drawn, of_other, "{mark:?} and {other:?}");
            }
        }
    }

    /// A failure that waits for an answer and one that nobody has to answer are told apart from
    /// afar, as is every other thing that waits.
    #[test]
    fn what_waits_for_an_answer_is_solid_and_the_rest_is_an_outline() {
        for mark in Mark::ALL {
            let drawn = painted(mark);
            let inked = drawn.iter().filter(|alpha| **alpha > 127).count();
            let is_solid = inked * 2 > drawn.len();
            let waits = matches!(mark, Mark::FailedNeedsYou | Mark::NeedsYou);
            assert_eq!(is_solid, waits, "{mark:?}: {inked} of {}", drawn.len());
        }
    }
}
