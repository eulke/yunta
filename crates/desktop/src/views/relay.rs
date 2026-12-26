//! A conversation as a person reads it on the page of a run and in the agent dock: who wrote each
//! answer, the relay where another model comes in, and the dashed line along what that one writes.
//!
//! [`yunta_render::relay`] says all of it. This draws it the same in both places, for a [`Talk`]
//! that says how they differ. Everything of a conversation has the same indent, with a line beside
//! it or not, so nothing moves when another model comes in.
//!
//! The rows of a conversation touch: each one has half of the air between them, and its own piece
//! of the line. That is what lets the dock paint only the rows in sight.

use std::f32::consts::FRAC_PI_2;
use std::time::Duration;

use gpui::{
    canvas, div, linear_color_stop, linear_gradient, prelude::*, px, quad, radians,
    transparent_black, AnyElement, App, BorderStyle, Div, Edges, Element, ElementId, Entity,
    FontWeight, GlobalElementId, Hsla, InspectorElementId, LayoutId, Pixels, Role, SharedString,
    Style, Text, Transformation, Window,
};
use surco_tokens::CubicBezier;
use yunta_domain::id::RunId;
use yunta_protocol::views::SessionView;
use yunta_render::relay::{Along, Author, Relay};

use super::arrival::time_gone;
use super::components::{figure_parts, Chevron, Icon};
use super::picker::focus_ring;
use crate::connection::DaemonConnection;
use crate::relays::{key_of, says};
use crate::theme::{eased, DesktopTheme};
use crate::windows::bring_main_window_forward;
use crate::workspace::DesktopStore;

/// The link from a relay to the list of who takes over from its role.
const CHOOSE: &str = "Choose who takes over";

/// The mark of who wrote an answer, and the node of a relay, one over the other.
const MARK: f32 = 24.;

/// The mark and the air after it: where the words of a conversation begin.
pub(crate) const INDENT: f32 = 32.;

/// Half of the air between two things of a conversation.
pub(crate) const HALF_GAP: f32 = 8.;

/// The dashes of the line, of the node and of the mark of another model.
const DASH: f32 = 1.5;

/// The middle of the node, less half of the line.
const LINE_LEFT: f32 = 11.25;

/// How much of the line fades where more is to come.
const FADE: f32 = 26.;

/// About 66 letters, past which a line is long to read.
const ANSWER_WIDTH: f32 = 570.;

/// About 62 letters of the smaller size of what a relay says.
const SENTENCE_WIDTH: f32 = 490.;

/// The space between two words of that size.
const WORD_GAP: f32 = 3.2;

/// How long a relay takes to come in, from its node to the end of its line.
const COMES_IN: Duration = Duration::from_millis(560);

/// Where a conversation is drawn.
#[derive(Clone, Copy)]
pub(crate) struct Talk {
    /// What the ids of its parts begin with.
    pub(crate) id: &'static str,
    /// The size of the letters of an answer.
    pub(crate) letter: f32,
    /// The air at its sides.
    pub(crate) side: Pixels,
    /// What it is painted on, which the node of a relay covers the line with.
    pub(crate) surface: Hsla,
    /// Behind the mark of the agent.
    pub(crate) mark: Hsla,
    pub(crate) theme: DesktopTheme,
}

impl Talk {
    /// `content` of the entry `at`, with the line beside it when it is of a stretch. `air` is over
    /// and under it.
    pub(crate) fn row(
        &self,
        at: usize,
        along: Option<Along>,
        air: Pixels,
        content: impl IntoElement,
    ) -> Div {
        let t = &self.theme;
        let line = along.map(|along| {
            let id = format!("{}-line-{at}", self.id);
            let line = self.line(id, along, 1.).top_0();
            match along {
                // It ends at the mark, which covers it.
                Along::Ends => line.h(air + t.scaled(MARK)),
                Along::Through | Along::GoesOn => line.bottom_0(),
            }
        });
        div()
            .relative()
            .w_full()
            .px(self.side)
            .py(air)
            .children(line)
            .child(content)
    }

    /// An answer under who wrote it.
    pub(crate) fn answer(&self, at: usize, signed: Option<&Signed>, words: Text) -> Div {
        let t = &self.theme;
        let id = self.id;
        div()
            .flex()
            .flex_col()
            .children(signed.map(|signed| self.signature(at, signed)))
            .child(
                div()
                    .pl(t.scaled(INDENT))
                    .text_size(t.scaled(self.letter))
                    .line_height(t.scaled(self.letter * 1.6))
                    .text_color(t.ink_body())
                    .child(
                        div()
                            .debug_selector(move || format!("{id}-words-{at}"))
                            .max_w(t.scaled(ANSWER_WIDTH))
                            .child(words),
                    ),
            )
    }

    fn signature(&self, at: usize, signed: &Signed) -> impl IntoElement {
        let t = &self.theme;
        let id = SharedString::from(format!("{}-author-{at}", self.id));
        let ink = if signed.is_pick {
            t.tone_accent_fg()
        } else {
            t.ink_primary()
        };
        let mark = div()
            .flex_shrink_0()
            .size(t.scaled(MARK))
            .rounded(t.scaled(7.))
            .flex()
            .items_center()
            .justify_center()
            .map(|mark| {
                if signed.is_pick {
                    mark.bg(self.mark)
                } else {
                    let dashed = mark.bg(self.surface).border(thin(DASH, t)).border_dashed();
                    dashed.border_color(t.border_strong())
                }
            })
            .child(Icon::Agent.draw(t, 15., ink));
        div()
            .id(id)
            .role(Role::Label)
            .aria_label(format!("{} {}", signed.role, signed.by))
            .flex()
            .gap(t.scaled(8.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .child(mark)
            .child(
                div()
                    .py(t.scaled(2.))
                    .flex_shrink_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(signed.role.clone()),
            )
            .child(
                div()
                    .py(t.scaled(2.))
                    .min_w_0()
                    .text_color(t.ink_muted())
                    .child(signed.by.clone()),
            )
    }

    /// A piece of the dashed line, `drawn` of it from its top.
    fn line(&self, id: String, along: Along, drawn: f32) -> Div {
        let t = self.theme;
        let width = thin(DASH, &t);
        let ink = t.border_strong();
        let dashes = canvas(
            |_, _, _| {},
            move |mut bounds, (), window, _| {
                bounds.size.height *= drawn;
                let left = Edges {
                    left: width,
                    ..Edges::default()
                };
                let none = transparent_black();
                window.paint_quad(quad(bounds, px(0.), none, left, ink, BorderStyle::Dashed));
            },
        );
        let surface = self.surface;
        let fades = (along == Along::GoesOn).then(|| {
            let from = linear_color_stop(surface.opacity(0.), 0.);
            let to = linear_color_stop(surface, 1.);
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .w_full()
                .h(t.scaled(FADE))
                .bg(linear_gradient(180., from, to))
        });
        div()
            .debug_selector(move || id)
            .absolute()
            .left(self.side + thin(LINE_LEFT, &t))
            .w(width)
            .child(dashes.size_full())
            .children(fades)
    }
}

/// `size` to a part of a pixel, which [`DesktopTheme::scaled`] rounds.
fn thin(size: f32, t: &DesktopTheme) -> Pixels {
    px(size * t.zoom)
}

/// Who wrote an answer, as the line over it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Signed {
    /// `builder`.
    role: SharedString,
    /// `implement · Opus 4.8`.
    by: SharedString,
    /// Whether it is the model a person picked.
    is_pick: bool,
}

impl Signed {
    /// `role` answers in `session`, whose step it says. It says the visit from the second on.
    pub(crate) fn new(role: &str, session: &SessionView, author: &Author) -> Self {
        let step = match session.visit {
            0 | 1 => session.node.to_string(),
            visit => format!("{} · visit {visit}", session.node),
        };
        Self {
            role: role.to_owned().into(),
            by: format!("{step} · {}", author.name).into(),
            is_pick: author.is_pick,
        }
    }
}

/// Another model comes in here. The line is a button that opens on what happened.
#[derive(IntoElement)]
pub(crate) struct RelayRow {
    pub(crate) talk: Talk,
    pub(crate) run: RunId,
    pub(crate) relay: Relay,
    pub(crate) along: Along,
    pub(crate) store: Entity<DesktopStore>,
    pub(crate) connection: Entity<DaemonConnection>,
}

/// How far each part of a relay is on its way in.
struct Entry {
    node: f32,
    words: f32,
    line: f32,
}

impl Entry {
    const DONE: Self = Self {
        node: 1.,
        words: 1.,
        line: 1.,
    };

    /// `gone` of [`COMES_IN`] behind.
    fn at(gone: f32) -> Self {
        let passed = COMES_IN.mul_f32(gone).as_secs_f32() * 1000.;
        let part = |starts: f32, takes: f32, curve: CubicBezier| {
            eased(curve, ((passed - starts) / takes).clamp(0., 1.))
        };
        Self {
            // It goes a little past its size and comes back.
            node: part(0., 340., CubicBezier(200, 900, 250, 1150)),
            words: part(60., 300., CubicBezier(200, 800, 200, 1000)),
            line: part(140., 420., CubicBezier(300, 700, 300, 1000)),
        }
    }
}

impl RenderOnce for RelayRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            talk,
            run,
            relay,
            along,
            store,
            connection,
        } = self;
        let t = talk.theme;
        let key = key_of(&relay);
        let id = format!("{}-relay-{}-{}", talk.id, relay.session, relay.nth);
        let held = store.read(cx);
        let is_open = held.relays.is_open(&key);
        let list = is_open.then(|| held.list_behind(&run, &relay)).flatten();
        let gone = time_gone(held.relays.happened_at(&key), COMES_IN, cx);
        if gone.is_some() {
            window.request_animation_frame();
        }
        let entry = gone.map_or(Entry::DONE, Entry::at);
        let line = (along != Along::Ends).then(|| {
            let line = talk.line(format!("{id}-line"), along, entry.line);
            line.top(t.scaled(HALF_GAP + MARK)).bottom_0()
        });
        let group = SharedString::from(id.clone());
        let label = div()
            .flex()
            .items_center()
            .gap(t.scaled(5.))
            .group_hover(group.clone(), |label| label.text_color(t.ink_body()))
            .children(relay.figure.label())
            .child(Chevron {
                id: SharedString::from(format!("{id}-chevron")).into(),
                open: is_open,
                size: 12.,
                theme: t,
            });
        let (selector, figure) = (id.clone(), format!("{id}-figure"));
        let button = div()
            .id(group.clone())
            .group(group)
            .role(Role::Button)
            .aria_label(says(&relay))
            .aria_expanded(is_open)
            .debug_selector(move || selector.clone())
            .tab_index(0)
            .flex()
            .gap(t.scaled(8.))
            .max_w_full()
            .rounded(t.scaled(12.))
            .cursor_pointer()
            .focus_visible(|button| button.shadow(focus_ring(&t)))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(t.ink_muted())
            .child(node(&id, &entry, &talk))
            .child(
                div()
                    .debug_selector(move || figure.clone())
                    .relative()
                    .left(thin(-6. * (1. - entry.words), &t))
                    .opacity(entry.words)
                    .min_w_0()
                    .py(t.scaled(2.))
                    .flex()
                    .flex_wrap()
                    .gap_x(t.scaled(10.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .gap_x(t.scaled(6.))
                            .children(figure_parts(&relay.figure, 20., &t)),
                    )
                    .child(label),
            )
            .on_click({
                let store = store.clone();
                move |_, _, cx| {
                    store.update(cx, |s, cx| {
                        s.relays.toggle(key.clone());
                        cx.notify();
                    });
                }
            });
        let why = is_open.then(|| {
            // The link follows the last word wherever the sentence wraps, so each word is a piece
            // of the line. A screen reader has the sentence whole.
            let words = relay.sentence.split(' ');
            let words =
                words.map(|word| div().min_w_0().child(SharedString::from(word.to_owned())));
            div().pl(t.scaled(INDENT)).pt(t.scaled(4.)).child(
                div()
                    .id(SharedString::from(format!("{id}-why")))
                    .role(Role::Group)
                    .aria_label(relay.sentence.clone())
                    .max_w(t.scaled(SENTENCE_WIDTH))
                    .flex()
                    .flex_wrap()
                    .gap_x(thin(WORD_GAP, &t))
                    .text_size(t.scaled(13.))
                    .line_height(t.scaled(20.))
                    .text_color(t.ink_muted())
                    .children(words)
                    .children(list.map(|runner| choose(&id, run, runner, connection, &t))),
            )
        });
        // With nothing after it, the line has the room of one row to fade in.
        let under = if along == Along::GoesOn {
            2. * HALF_GAP
        } else {
            HALF_GAP
        };
        div()
            .relative()
            .w_full()
            .px(talk.side)
            .pt(t.scaled(HALF_GAP))
            .pb(t.scaled(under))
            .children(line)
            .child(div().flex().child(button))
            .children(why)
    }
}

/// Where the dashed line leaves the conversation.
fn node(id: &str, entry: &Entry, talk: &Talk) -> Div {
    let t = &talk.theme;
    let size = 0.5 + 0.5 * entry.node;
    let selector = format!("{id}-node");
    div()
        .flex_shrink_0()
        .size(t.scaled(MARK))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .debug_selector(move || selector.clone())
                .flex_shrink_0()
                .size(thin(MARK * size, t))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(talk.surface)
                .border(thin(DASH, t))
                .border_dashed()
                .border_color(t.border_strong())
                .opacity(entry.node.min(1.))
                .child(
                    Icon::Swap
                        .draw(t, 13., t.ink_primary())
                        // A quarter of a turn, from the left.
                        .with_transformation(Transformation::rotate(radians(
                            FRAC_PI_2 * (entry.node - 1.),
                        ))),
                ),
        )
}

/// The way to the list of who takes over from `runner`, in the main window.
fn choose(
    id: &str,
    run: RunId,
    runner: String,
    connection: Entity<DaemonConnection>,
    t: &DesktopTheme,
) -> impl IntoElement {
    let id = SharedString::from(format!("{id}-choose"));
    let selector = id.to_string();
    div()
        .id(id)
        .role(Role::Link)
        .aria_label(CHOOSE)
        .debug_selector(move || selector.clone())
        .tab_index(0)
        .flex_shrink_0()
        .rounded(t.scaled(4.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.tone_accent_fg())
        .cursor_pointer()
        .hover(|link| link.text_decoration_1())
        .focus_visible(|link| link.shadow(focus_ring(t)))
        .child(CHOOSE)
        .on_click(move |_, _, cx| {
            connection.update(cx, |connection, cx| {
                connection.open_fallbacks(&run, runner.clone(), cx);
            });
            bring_main_window_forward(cx);
        })
}

/// Words that a screen reader says at once and nobody sees. It says them when they come, so the
/// same words for something new need a new id.
pub(crate) struct Told {
    pub(crate) id: ElementId,
    pub(crate) words: String,
}

impl Element for Told {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<gpui::accesskit::Role> {
        Some(gpui::accesskit::Role::Status)
    }

    fn write_a11y_info(&self, node: &mut gpui::accesskit::Node) {
        node.set_value(self.words.as_str());
        node.set_live(gpui::accesskit::Live::Polite);
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let nowhere = Style {
            position: gpui::Position::Absolute,
            ..Style::default()
        };
        (window.request_layout(nowhere, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        (): &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
}

/// What `tells` says, as an element for the root of a window.
pub(crate) fn told(tells: Option<(usize, &str)>) -> Option<AnyElement> {
    let (at, words) = tells?;
    let told = Told {
        id: ElementId::NamedInteger("relay-heard".into(), at as u64),
        words: words.to_owned(),
    };
    Some(told.into_any_element())
}
