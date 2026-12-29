//! The top of the window: which run it is, how it goes, whether it needs the reader, and the way
//! to everything that opens beside its thread.

use gpui::{
    canvas, div, fill, linear_color_stop, linear_gradient, point, prelude::*, px, size, AnyElement,
    App, Background, Bounds, Context, Div, FontWeight, Hsla, Pixels, Role, ScrollHandle,
    SharedString, Stateful, Window,
};
use yunta_domain::mark::Marked;
use yunta_domain::outline::current_stop;
use yunta_protocol::views::RunView;
use yunta_render::run_window::{
    Action, ChatAct, Header, MenuAct, MenuItem, TonedLine, RESUME_FROM_CHECKPOINT,
};

use super::choose::Value;
use super::paint::ink_of;
use super::piece::Does;
use super::text::{Spot, Words};
use super::{RunWindowView, Side, ONE_LINE_HEADER};
use crate::run_window::{Evidence, RecordSection};
use crate::theme::DesktopTheme;
use crate::views::components::{icon_button, run_identity, Icon};
use crate::views::factory_views::run_destination;
use crate::views::picker::focus_ring;
use crate::views::route_rail::pressable_rail;
use crate::views::signs::ink_of as sign_ink;
use crate::views::writing_box::COLUMN_WIDTH;

/// The air around the rail that the ring of a stop with the focus paints on.
const RING: f32 = 2.;

/// How much of an end of the rail fades while there are stops past it.
const FADE: f32 = 28.;

/// Nearer than this to an end of the rail, nothing is left to scroll to.
const AT_AN_END: Pixels = px(2.);

/// Which stops of the rail show. It is one row: a header that grew with the route would push the
/// thread under who reads it.
#[derive(Default)]
pub(super) struct Rail {
    scroll: ScrollHandle,
    /// The stop it was last scrolled to, and how wide the thread was.
    shows: Option<(usize, f32)>,
}

impl Rail {
    /// Keeps the stop `at` on show in a rail this `wide`, and leaves it where the person scrolled
    /// it until either is another one.
    fn keep(&mut self, at: Option<usize>, wide: f32) {
        let Some(at) = at.filter(|at| self.shows != Some((*at, wide))) else {
            return;
        };
        self.shows = Some((at, wide));
        // One that comes in at the end has its line after it, which fades. At the start it is the
        // one before it that has to.
        let before = at.checked_sub(1).filter(|_| self.is_before_the_start(at));
        let before = before.filter(|before| self.fit(*before, at));
        self.scroll.scroll_to_item(before.unwrap_or(at));
    }

    fn is_before_the_start(&self, at: usize) -> bool {
        let start = self.scroll.bounds().left() - self.scroll.offset().x;
        let stop = self.scroll.bounds_for_item(at);
        stop.is_some_and(|stop| stop.left() < start)
    }

    fn fit(&self, first: usize, last: usize) -> bool {
        let first = self.scroll.bounds_for_item(first);
        let last = self.scroll.bounds_for_item(last);
        let wide = first
            .zip(last)
            .map(|(first, last)| last.right() - first.left());
        wide.is_some_and(|wide| wide <= self.scroll.bounds().size.width)
    }

    fn fades(&self, t: &DesktopTheme) -> impl IntoElement {
        let scroll = self.scroll.clone();
        let (wide, over) = (t.scaled(FADE), t.surface_base());
        let nothing = |_, _: &mut Window, _: &mut App| ();
        canvas(nothing, move |_, (), window, _| {
            // What it is laid over is narrower: it has no air for the ring.
            let rail = scroll.bounds();
            let end = size(wide, rail.size.height);
            let gone = -scroll.offset().x;
            if gone > AT_AN_END {
                window.paint_quad(fill(Bounds::new(rail.origin, end), fade(270., over)));
            }
            if scroll.max_offset().x - gone > AT_AN_END {
                let start = rail.top_right() - point(end.width, px(0.));
                window.paint_quad(fill(Bounds::new(start, end), fade(90., over)));
            }
        })
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

fn fade(angle: f32, over: Hsla) -> Background {
    let from = linear_color_stop(over.opacity(0.), 0.);
    linear_gradient(angle, from, linear_color_stop(over, 1.))
}

/// What a screen reader says of `parts`, without a pause for the empty ones.
pub(super) fn sentences(parts: &[&str]) -> SharedString {
    let said = parts.iter().filter(|part| !part.is_empty());
    said.copied().collect::<Vec<_>>().join(". ").into()
}

pub(super) fn status(header: &Header, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(sign_ink(header.standing.mark(), t))
        .child(SharedString::from(header.says.clone()))
}

fn crumbs(run: &RunView, t: &DesktopTheme) -> Div {
    let (key, _) = run_identity(run);
    let parts = [run_destination(run), Some(key), Some(run.workflow.clone())];
    let mut line = div()
        .flex()
        .items_center()
        .min_w_0()
        .gap(t.scaled(6.))
        .mb(t.scaled(2.))
        .text_size(t.scaled(12.))
        .line_height(t.scaled(18.))
        .text_color(t.ink_muted());
    for (at, part) in parts.into_iter().flatten().enumerate() {
        if at > 0 {
            line = line.child(Icon::Next.draw(t, 12., t.ink_muted()));
        }
        line = line.child(div().min_w_0().truncate().child(SharedString::from(part)));
    }
    line
}

impl RunWindowView {
    /// `gone` says how much of its way the rail went, see [`super::KeptFrom`].
    pub(super) fn header(
        &mut self,
        header: Option<&Header>,
        gone: Option<f32>,
        t: &DesktopTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(header) = header else {
            return div();
        };
        let held = self.screen(cx).map(|screen| &screen.window);
        let run = held.and_then(|held| held.run()).cloned();
        let moment = held
            .and_then(|held| held.thread())
            .map(|thread| thread.moment.clone())
            .unwrap_or_default();
        let gutter = self.gutter(Side::Thread);
        let title = SharedString::from(header.title.clone());
        let rail = run
            .as_ref()
            .and_then(|run| self.rail(run, gone, t, window, cx));
        let standing = div()
            .id("run-status")
            .role(Role::Status)
            .aria_label(SharedString::from(header.says.clone()))
            .aria_description(sentences(&[&header.calm, &moment]))
            .debug_selector(|| "run-status".to_string())
            .flex()
            .child(status(header, t));
        let calm = div()
            .min_w_0()
            .text_color(t.ink_muted())
            .child(SharedString::from(header.calm.clone()));
        let ways = self.ways_out_of_the_thread(&header.menu, t, cx);
        let used = (header.meter.as_ref()).map(|meter| self.header_meter(meter, t, cx));
        let mut meta = div()
            .w_full()
            .flex()
            .items_center()
            .gap(t.scaled(8.))
            .mt(t.scaled(3.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .child(standing);
        let under = if self.shares.talk < ONE_LINE_HEADER {
            meta = meta.child(div().flex_1());
            let says = !header.calm.is_empty() || used.is_some();
            says.then(|| {
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_x(t.scaled(8.))
                    .text_size(t.scaled(13.))
                    .line_height(t.scaled(20.))
                    .child(calm)
                    .children(used.map(|used| div().min_w_0().mr(t.scaled(-10.)).child(used)))
            })
        } else {
            // The room around the words of the meter is part of the gap to what stands beside it,
            // so what the run waits for keeps to one line.
            let used = used.map(|used| {
                div()
                    .min_w_0()
                    .ml(t.scaled(-4.))
                    .mr(t.scaled(-6.))
                    .child(used)
            });
            meta = meta.child(calm.flex_1()).children(used);
            None
        };
        let meta = meta.children(ways);
        let shows = gone.unwrap_or(1.);
        let lines = self.header_lines(header, t, cx);
        // A short window needs the height for the thread, and its record says the same.
        let told = run.as_ref().filter(|_| !self.short);
        let crumbs = told.map(|run| crumbs(run, t));
        let column = div()
            .w_full()
            .min_w_0()
            .max_w(t.scaled(COLUMN_WIDTH))
            .child(
                div()
                    .opacity(shows)
                    .children(crumbs)
                    .child(
                        div()
                            .id("run-title")
                            .role(Role::Heading)
                            .aria_level(1)
                            .aria_label(title.clone())
                            .debug_selector(|| "run-title".to_string())
                            .text_size(t.scaled(18.))
                            .line_height(t.scaled(25.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.ink_primary())
                            .line_clamp(if self.short { 1 } else { 2 })
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(meta)
                    .children(under),
            )
            .children(rail)
            .children(lines);
        div()
            .flex_shrink_0()
            .w_full()
            .flex()
            .justify_center()
            .px(t.scaled(gutter))
            .pt(t.scaled(14.))
            .pb(t.scaled(11.))
            .border_b_1()
            .border_color(t.border_subtle())
            .child(column)
    }

    fn rail(
        &mut self,
        run: &RunView,
        gone: Option<f32>,
        t: &DesktopTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let stops = &run.route.stops;
        if stops.is_empty() {
            return None;
        }
        let mut entries = Vec::new();
        let mut focused = None;
        for (at, stop) in stops.iter().enumerate() {
            let held = self.screen(cx);
            let entry = (stop.node.as_ref()).and_then(|node| held?.window.row_of(node));
            let entry = entry.map(|entry| SharedString::from(entry.to_string()));
            let id = SharedString::from(format!("run-stop-{at}"));
            let handle = entry.is_some().then(|| self.handle(&id, cx));
            if handle
                .as_ref()
                .is_some_and(|handle| handle.is_focused(window))
            {
                focused = Some(at);
            }
            entries.push(entry.zip(handle));
        }
        let at = focused.or_else(|| current_stop(stops));
        self.rail.keep(at, self.shares.talk);
        let mut entries = entries.into_iter();
        let rail = pressable_rail(
            "run",
            run,
            |item, _| {
                let Some((entry, handle)) = entries.next().flatten() else {
                    return (item, None);
                };
                let item = item
                    .role(Role::Link)
                    .track_focus(&handle)
                    .cursor_pointer()
                    .rounded(t.scaled(4.))
                    .hover(|item| item.text_decoration_1().underline())
                    .focus_visible(|item| item.shadow(focus_ring(t)))
                    .on_click(cx.listener(move |view, _, _, cx| view.go_to(entry.clone(), cx)));
                (item, Some(handle))
            },
            t,
        )
        .p(t.scaled(RING))
        .m(t.scaled(-RING))
        .overflow_x_scroll()
        .track_scroll(&self.rail.scroll);
        // Its stops travel, and not the air for their ring: in a column that air stays inside.
        let rail = div().flex().flex_col().relative().child(rail);
        let stops = rail.child(self.rail.fades(t));
        let rail = self.kept_parts(cx).rail.bring(stops, gone);
        Some(div().mt(t.scaled(8.)).child(rail))
    }

    fn ways_out_of_the_thread(
        &mut self,
        menu: &[MenuItem],
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let record = Does::Show(Evidence::Record(RecordSection::Events), None);
        let id = "run-record".into();
        let record = self
            .link(&id, &"Record".into(), &record, 13., t, cx)
            .aria_keyshortcuts("[")
            .flex_shrink_0();
        let mut ways = vec![record.into_any_element()];
        let window = self.screen(cx).map(|screen| &screen.window);
        if window.is_some_and(|window| !window.side_chat_is_open()) {
            let opens = Does::Act(Action::Chat(ChatAct::Open));
            let button = self
                .small_button(&"run-side-chat".into(), &"Side chat".into(), &opens, t, cx)
                .aria_keyshortcuts("a")
                .flex_row_reverse()
                .gap(t.scaled(6.))
                .ml(t.scaled(4.))
                .child(Icon::Note.draw(t, 15., t.ink_muted()));
            ways.push(button.into_any_element());
        }
        let values = menu.iter().filter_map(|item| {
            let does = self.picks(item.does, cx)?;
            Some(Value {
                label: item.label.into(),
                picked: false,
                does,
            })
        });
        let values: Vec<Value> = values.collect();
        let label = "More actions";
        let handle = self.handle(&"run-menu".into(), cx);
        let button = icon_button("run-menu", label, Icon::More, false, t)
            .aria_expanded(self.is_list_open("run-menu"))
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|button| button.shadow(focus_ring(t)));
        let menu = self.opens(
            button,
            &handle,
            "run-menu",
            label.into(),
            Role::Menu,
            values,
            cx,
        );
        ways.push(menu);
        ways
    }

    /// `None` for a link while nobody can open one.
    fn picks(&self, item: MenuAct, cx: &Context<Self>) -> Option<Does> {
        Some(match item {
            MenuAct::OpenWorkflow => Does::OpenWorkflow,
            MenuAct::CompareInHealth => Does::CompareInHealth,
            MenuAct::CopyRunId => Does::Copy(self.run.to_string()),
            MenuAct::CopyLink => {
                // A daemon of this machine has an address only while somebody uses its web.
                let daemon = &self.store.read(cx).active_daemon.id;
                let address = daemon.strip_prefix("remote:")?.trim_end_matches('/');
                Does::Copy(format!("{address}/runs/{}", self.run))
            }
            MenuAct::RefreshPullRequest
            | MenuAct::RaiseLimit
            | MenuAct::Stop
            | MenuAct::Close
            | MenuAct::Delete => Does::Act(Action::Pick(item)),
        })
    }

    /// What is wrong between the reader and the run.
    fn header_lines(&mut self, header: &Header, t: &DesktopTheme, cx: &Context<Self>) -> Vec<Div> {
        let untold = self.screen(cx).and_then(|screen| screen.window.untold());
        let last = header.lines.len().saturating_sub(1);
        let mut lines = Vec::with_capacity(header.lines.len());
        for (at, line) in header.lines.iter().enumerate() {
            if untold.as_ref() == Some(line) {
                // It stands where the thread goes.
                continue;
            }
            let mut row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(t.scaled(8.))
                .mt(t.scaled(6.))
                .child(self.toned(at, line, t, cx));
            if header.offers_checkpoint && at == last {
                let resumes = Does::Act(Action::ResumeFromCheckpoint);
                let id = "run-resume-from-checkpoint".into();
                let label = RESUME_FROM_CHECKPOINT.into();
                row = row.child(self.link(&id, &label, &resumes, 13., t, cx));
            }
            lines.push(row);
        }
        lines
    }

    /// Why nobody can tell what the run did, where the thread goes.
    pub(super) fn untold(
        &mut self,
        header: &Header,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let untold = self.screen(cx)?.window.untold()?;
        let at = header.lines.iter().position(|line| *line == untold)?;
        let says = self.toned(at, &untold, t, cx).w_full();
        let retry = self.small_button(
            &"run-thread-retry".into(),
            &"Retry".into(),
            &Does::RetryThread,
            t,
            cx,
        );
        Some(
            div()
                .size_full()
                .flex()
                .justify_center()
                .items_start()
                .px(t.scaled(self.gutter(Side::Thread)))
                .py(t.scaled(18.))
                .child(
                    div()
                        .w_full()
                        .max_w(t.scaled(COLUMN_WIDTH))
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(t.scaled(10.))
                        .child(says)
                        .child(retry),
                ),
        )
    }

    fn toned(
        &self,
        at: usize,
        line: &TonedLine,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let id = format!("run-line-{at}");
        let selector = id.clone();
        let words = Words::coded(&line.text);
        div()
            .id(SharedString::from(id.clone()))
            .debug_selector(move || selector)
            .role(Role::Status)
            .aria_label(words.plain.clone())
            .min_w_0()
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(ink_of(line.tone, t))
            .child(self.text(&Spot::whole(id), &words, t, cx))
    }
}
