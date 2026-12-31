//! How each row looks, and what it says to somebody who does not see it.
//!
//! A row is painted only while it is on show, so nothing here changes what the window holds: a
//! press becomes a [`Does`] that the view takes.

mod card;
mod code;
mod plan;
pub(super) mod relay;
pub(super) mod usage;

pub(super) use plan::{line_of_the_wording, Images, Names};

use gpui::{
    div, linear_color_stop, linear_gradient, percentage, prelude::*, px, relative, AnyElement,
    ClickEvent, Context, Div, FontWeight, HighlightStyle, Hsla, Role, SharedString, Stateful,
    StyledText, Transformation,
};
use yunta_domain::breakdown::{counted, Breakdown};
use yunta_domain::document::FindingSeverity;
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::visits::VisitsSign;
use yunta_render::run_window::{span, LineTone, ToolRow, TOOLS};

use super::piece::{
    Aside, Does, EarlierLine, EventLine, NamedValue, Piece, Stands, StepUsed, VisitOfStep, Voice,
    WorkLine,
};
use super::roll::{Frame, Row};
use super::text::{with_code, End, Spot, Words};
use super::{RunWindowView, Side, NARROW_TALK};
use crate::run_window::Evidence;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::components::Icon;
use crate::views::picker::focus_ring;
use crate::views::signs::{self, exceptions, name_with_visits, sign, sign_in, visits_in, SIGN};
use crate::views::usage_meter::meter_line;
use crate::views::writing_box::COLUMN_WIDTH;

/// The longest line of prose: about seventy letters, which the eye goes back from without losing
/// its place.
const LONGEST_LINE: f32 = 585.;

/// The rows of a long request that show before somebody opens it.
const REQUEST_ROWS: f32 = 8.;

/// How wide most of the times of the steps are, so what each one cost is one column down the run.
const TIME_WIDTH: f32 = 62.;

/// The names of a list of values line up, and the longest one, `Review reports`, fits.
const NAMES_WIDTH: f32 = 118.;

/// How round a card is: a little less than the box a person writes in, which stands out more.
const CARD_CORNER: f32 = 10.;

/// The sign that opens a row, taller than the ones beside words so the eye goes down them.
const OPENS_A_ROW: f32 = 16.;

/// Where `10th` and its air fit, so what each visit came to starts at one place.
pub(super) const ORDINAL: f32 = 40.;

/// What the total and the visits beside a name are called among the parts of its row.
pub(super) const FILLED: &str = "filled";
pub(super) const VISITED: &str = "visited";

/// How bad a finding is, in a word, and whether it stops what it is about.
pub(super) const fn severity(of: FindingSeverity) -> (&'static str, bool) {
    match of {
        FindingSeverity::Blocking => ("blocking", true),
        FindingSeverity::Major => ("major", true),
        FindingSeverity::Minor => ("minor", false),
        FindingSeverity::Note => ("note", false),
    }
}

pub(super) fn ink_of(tone: LineTone, t: &DesktopTheme) -> Hsla {
    match tone {
        LineTone::Plain => t.ink_muted(),
        LineTone::Good => t.tone_success_fg(),
        LineTone::Caution => t.tone_warning_fg(),
        LineTone::Bad => t.tone_danger_fg(),
    }
}

impl Does {
    const fn role(&self) -> Role {
        match self {
            Self::Show(..)
            | Self::GoTo(_)
            | Self::GoToPart(_)
            | Self::OpenRun(_)
            | Self::Browse(_)
            | Self::ChooseWhoTakesOver { .. } => Role::Link,
            _ => Role::Button,
        }
    }
}

impl RunWindowView {
    pub(super) fn row(&mut self, side: Side, at: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.roll(side).row(at).cloned() else {
            return div().into_any_element();
        };
        let t = self.theme(cx);
        let gutter = self.gutter(side);
        let full_width = matches!(
            &*row.piece,
            Piece::Code(_) | Piece::Split(_) | Piece::Folded(_) | Piece::Told(_)
        ) || row.frame == Frame::Chosen;
        let piece = self.piece(side, &row, &t, cx);
        let line = t.border_subtle();
        let framed = div().w_full().min_w_0();
        // The line of a card goes down one place, however far in its rows stand.
        let in_card = matches!(row.frame, Frame::Card { .. });
        let (outside, within) = if in_card {
            (0., row.inset)
        } else {
            (row.inset, 0.)
        };
        let framed = match row.frame {
            Frame::None => framed.child(piece),
            Frame::Chosen => framed
                .bg(t.tone_accent_bg())
                .pt(t.scaled(6.))
                .pb(t.scaled(8.))
                .pr(t.scaled(12.))
                .child(piece),
            Frame::Card { first, last } => framed
                .debug_selector({
                    let selector = row.key.clone();
                    move || format!("card:{selector}")
                })
                .border_l_1()
                .border_r_1()
                .border_color(line)
                .when(first, |card| {
                    card.border_t_1().rounded_t(t.scaled(CARD_CORNER))
                })
                .when(last, |card| {
                    card.border_b_1().rounded_b(t.scaled(CARD_CORNER))
                })
                .pb(t.scaled(row.below))
                .pl(t.scaled(within))
                .child(piece),
        };
        let marked = self.marked_now(side, &row, cx);
        let (seen, rise) = self.arrival_of(side, &row.of, cx);
        let beside = self.line_beside(&row, &t, cx);
        let selector = row.key.clone();
        div()
            .debug_selector(move || format!("row:{selector}"))
            .w_full()
            .flex()
            .justify_center()
            .when(!full_width, |outer| outer.px(t.scaled(gutter)))
            .pt(t.scaled(row.above))
            .when_some(row.handle.clone(), |outer, handle| {
                outer.track_focus(&handle)
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .when(side == Side::Thread, |inner| {
                        inner.max_w(t.scaled(COLUMN_WIDTH))
                    })
                    .pl(t.scaled(outside))
                    .relative()
                    .top(t.scaled(rise))
                    .opacity(seen)
                    .when_some(marked, |inner, strength| {
                        let selector = row.key.clone();
                        inner
                            .debug_selector(move || format!("marked:{selector}"))
                            .rounded(t.scaled(8.))
                            .bg(t.tone_accent_bg().opacity(strength))
                    })
                    .children(beside)
                    .child(framed),
            )
            .into_any_element()
    }

    fn piece(
        &mut self,
        side: Side,
        row: &Row<Piece>,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let in_card = matches!(row.frame, Frame::Card { .. });
        match &*row.piece {
            Piece::Bubble {
                spot,
                place,
                words,
                cut,
                quiet,
            } => {
                let said = Said {
                    spot,
                    place: place.as_ref(),
                    words,
                    cut: *cut,
                    quiet: *quiet,
                };
                self.bubble(&said, t, cx)
            }
            Piece::Under { tone, says } => {
                let line = self.asides(&row.key, *tone, says, t, cx);
                let mine = side == Side::Thread;
                padded(in_card, line.when(mine, Styled::justify_end), t)
            }
            Piece::Say {
                spot,
                words,
                voice,
                by,
            } => {
                let end = End {
                    goes_on: *voice == Voice::Writes,
                    by: by.as_ref(),
                };
                let written = self.written(spot, words, end, t, cx);
                let name = by.as_ref().map(|by| relay::who_wrote(&row.key, by, t));
                let said = in_the_voice(*voice, side, t).relative().child(written);
                padded(in_card, div().child(said.children(name)), t)
            }
            Piece::Printed {
                spot,
                words,
                first,
                last,
            } => self
                .printed(spot, words, (*first, *last), row.frame, t, cx)
                .into_any_element(),
            Piece::Heading { words, stands } => {
                let beside = stands
                    .as_ref()
                    .map(|stands| self.stands(&row.key, stands, t, cx));
                let line = div().flex().items_center().gap(t.scaled(8.));
                let line = line.child(heading(&row.key, words, t)).children(beside);
                padded(in_card, line, t)
            }
            Piece::Item { words, mono } => padded(in_card, item(&row.key, words, *mono, t), t),
            Piece::Link { label, does } => {
                let link = self.link(&row.key, label, does, 13., t, cx);
                padded(in_card, div().flex().child(link), t)
            }
            Piece::Who(who) => padded(in_card, relay::who(&row.key, who, t), t),
            Piece::Values(values) => padded(in_card, self.values(&row.key, values, t, cx), t),
            Piece::Buttons(buttons) => {
                let buttons: Vec<_> = (buttons.iter().enumerate())
                    .map(|(at, (label, does))| {
                        let id = format!("{}/{at}", row.key).into();
                        self.small_button(&id, label, does, t, cx)
                    })
                    .collect();
                let line = div().flex().flex_wrap().gap(t.scaled(6.));
                padded(in_card, line.children(buttons), t)
            }
            Piece::Fold { label, open } => {
                let fold = self.fold(&row.key, label, *open, t, cx);
                let fold = fold.child(chevron(*open, t)).child(label.clone());
                padded(in_card, div().flex().child(fold), t)
            }
            Piece::Tools { calls, open } => {
                let fold = self.tools(&row.key, calls, *open, t, cx);
                padded(in_card, div().flex().child(fold), t)
            }
            Piece::Visits { says, open } => {
                let fold = self.fold(&row.key, says, *open, t, cx);
                let fold = fold
                    .text_color(t.ink_body())
                    .child(div().min_w_0().child(says.clone()))
                    .child(chevron(*open, t));
                padded(in_card, div().flex().child(fold), t)
            }
            Piece::Earlier(line) => {
                let line = self.earlier(&row.key, line, t, cx);
                padded(in_card, line, t)
            }
            Piece::VisitOfStep(visit) => visit_of_step(&row.key, visit, t).into_any_element(),
            Piece::StepOfRecord {
                label,
                does,
                visits,
            } => self.step_of_record(row, label, does.as_ref(), visits.as_ref(), t, cx),
            Piece::Folded(says) => self.folded(&row.key, says, t, cx),
            Piece::Rule { heading, beside } => card::rule(&row.key, heading, beside, in_card, t),
            Piece::Noted { words, says, tone } => {
                padded(in_card, noted(&row.key, words, says, *tone, t), t)
            }
            Piece::End(air) => div().h(t.scaled(*air)).into_any_element(),
            Piece::Work(line) => self.work(&row.key, line, t, cx),
            Piece::Fact { mark, name, text } => {
                padded(in_card, fact(&row.key, *mark, name, text, t), t)
            }
            Piece::Live(session) => padded(
                in_card,
                div().children(self.live(&row.key, session, t, cx)),
                t,
            ),
            Piece::Call { call, open } => self.call(row, call, *open, t, cx),
            Piece::Relay { relay, open } => self.relay(row, relay, *open, t, cx),
            Piece::Title(title) => self.card_title(row, title, t, cx),
            Piece::Plan(plan) => self.plan_row(side, row, plan, t, cx),
            Piece::File(file) => self.file(row, file, t, cx),
            Piece::Finding(finding) => self.finding(row, finding, in_card, t, cx),
            Piece::Waits { waits, mark } => self.waits(row, waits, *mark, t, cx),
            Piece::Question {
                decision,
                row: question,
            } => self.question(row, decision, question, t, cx),
            Piece::Code(line) => self.code_line(&row.key, line, t, cx),
            Piece::Split(sides) => self.split_line(&row.key, sides, t, cx),
            Piece::Told(lines) => self.told(row, lines, t, cx),
            Piece::Counts {
                added,
                removed,
                beside,
            } => code::counts(*added, *removed, beside, t).into_any_element(),
            Piece::Event { line, open } => self.event(&row.key, line, *open, t, cx),
            Piece::Verdict { mark, words } => {
                let sign = mark.map(|mark| sign(mark, OPENS_A_ROW, t));
                div()
                    .id(row.key.clone())
                    .role(Role::Status)
                    .aria_label(words.clone())
                    .flex()
                    .items_center()
                    .gap(t.scaled(8.))
                    .text_size(t.scaled(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .children(sign)
                    .child(words.clone())
                    .into_any_element()
            }
            Piece::Severity {
                severity,
                bad,
                beside,
            } => div()
                .flex()
                .items_baseline()
                .gap(t.scaled(8.))
                .child(card::severity_word(severity, *bad, t))
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(t.scaled(12.))
                        .text_color(t.ink_muted())
                        .child(beside.clone()),
                )
                .into_any_element(),
            Piece::Meter(meter) => usage::meter(&row.key, meter, t).into_any_element(),
            Piece::KindsHeading(words) => {
                usage::kinds_heading(&row.key, words, t).into_any_element()
            }
            Piece::HeadingAnd { words, label, does } => self
                .heading_and(&row.key, words, (label, does), t, cx)
                .into_any_element(),
            Piece::ModelUsed { row: used, widest } => {
                usage::of_a_model(&row.key, used, widest, t).into_any_element()
            }
            Piece::StepUsed { row: used, widest } => {
                usage::of_a_step(&row.key, used, widest, t).into_any_element()
            }
            Piece::SessionUsed(line) => self.of_a_session(row, line, t, cx).into_any_element(),
            Piece::Figures { cells, titles } => {
                usage::figures(&row.key, cells, *titles, t).into_any_element()
            }
            Piece::Moment(words) => moment(&row.key, words, t),
            Piece::By(words) => relay::by(&row.key, words, t).into_any_element(),
            Piece::Reading(words) => div()
                .id(row.key.clone())
                .role(Role::Status)
                .aria_label(words.clone())
                .flex()
                .items_center()
                .gap(t.scaled(8.))
                .text_size(t.scaled(13.))
                .text_color(t.ink_muted())
                .child(sign(Mark::Running, SIGN, t))
                .child(words.clone())
                .into_any_element(),
            Piece::Cites(cites) => self.cites(row, cites, t, cx),
        }
    }

    // Controls.

    pub(super) fn control(
        &mut self,
        id: &SharedString,
        role: Role,
        label: impl Into<SharedString>,
        does: &Does,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let handle = self.handle(id, cx);
        let selector = id.to_string();
        let does = does.clone();
        div()
            .id(id.clone())
            .role(role)
            .aria_label(label)
            .debug_selector(move || selector.clone())
            .track_focus(&handle)
            .cursor_pointer()
            .focus_visible(|control| control.shadow(focus_ring(t)))
            .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                view.does(&does, window, cx);
            }))
    }

    pub(super) fn link(
        &mut self,
        id: &SharedString,
        label: &SharedString,
        does: &Does,
        letter: f32,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        self.control(id, does.role(), label.clone(), does, t, cx)
            .min_w_0()
            .rounded(t.scaled(4.))
            .px(t.scaled(3.))
            .mx(t.scaled(-3.))
            .text_size(t.scaled(letter))
            .font_weight(FontWeight::MEDIUM)
            .text_color(t.ink_body())
            .underline()
            .text_decoration_color(t.border_default())
            .hover(|link| {
                link.text_color(t.ink_primary())
                    .text_decoration_color(t.ink_primary())
            })
            .child(label.clone())
    }

    /// Words that warn of files, and open the change of the first one.
    pub(super) fn warning(
        &mut self,
        id: &SharedString,
        words: &str,
        path: &str,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let path = path.to_string();
        let does = Does::Show(Evidence::File { path }, None);
        self.link(id, &words.to_string().into(), &does, 13., t, cx)
            .line_height(t.scaled(20.))
            .text_color(t.tone_warning_fg())
    }

    pub(super) fn small_button(
        &mut self,
        id: &SharedString,
        label: &SharedString,
        does: &Does,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        self.control(id, does.role(), label.clone(), does, t, cx)
            .flex_shrink_0()
            .flex()
            .items_center()
            .h(t.scaled(30.))
            .px(t.scaled(10.))
            .rounded(t.scaled(8.))
            .border_1()
            .border_color(t.border_default())
            .bg(t.surface_raised())
            .text_size(t.scaled(13.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(t.ink_primary())
            .hover(|button| button.bg(t.control_highlight()))
            .child(label.clone())
    }

    fn fold(
        &mut self,
        id: &SharedString,
        label: &SharedString,
        open: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let turn = Does::Turn {
            row: id.clone(),
            open: !open,
        };
        self.control(id, Role::Button, label.clone(), &turn, t, cx)
            .aria_expanded(open)
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .min_h(t.scaled(26.))
            .rounded(t.scaled(6.))
            .px(t.scaled(4.))
            .mx(t.scaled(-4.))
            .text_size(t.scaled(13.))
            .text_color(t.ink_muted())
            .hover(|fold| fold.bg(t.control_highlight()))
    }

    /// `7 tools · ✕ 1 failed`, which is quiet: the agent went on after them.
    fn tools(
        &mut self,
        id: &SharedString,
        calls: &Breakdown,
        open: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (one, many) = TOOLS;
        let total = usize::try_from(calls.total()).unwrap_or(usize::MAX);
        let beside = exceptions(calls, Some(t.ink_muted()), t);
        let beside = (beside.into_iter()).flat_map(|part| [div().child("·"), part]);
        let label = calls.total_says(TOOLS).into();
        self.fold(id, &label, open, t, cx)
            .child(chevron(open, t))
            .child(SharedString::from(counted(total, one, many)))
            .children(beside)
    }

    /// How what a title names stands, beside it.
    pub(super) fn stands(
        &mut self,
        id: &SharedString,
        stands: &Stands,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        match stands {
            Stands::Filled { of, things } => {
                let id = SharedString::from(format!("{id}/{FILLED}"));
                let focus = self.handle(&id, cx);
                let filled = signs::filled(id, of, *things, Some(focus), t);
                div()
                    .flex_shrink_0()
                    .text_size(t.scaled(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(filled)
                    .into_any_element()
            }
            Stands::Alone { mark, word } => signs::said(*mark, word.clone(), t)
                .text_size(t.scaled(13.))
                .into_any_element(),
        }
    }

    fn elapsed(
        &self,
        began: yunta_domain::id::Timestamp,
        ended: Option<yunta_domain::id::Timestamp>,
        cx: &Context<Self>,
    ) -> SharedString {
        let until = ended.unwrap_or_else(|| self.store.read(cx).clock.now());
        let took = until.as_millis().saturating_sub(began.as_millis());
        span(u64::try_from(took).unwrap_or_default()).into()
    }

    // The words.

    fn bubble(&self, said: &Said<'_>, t: &DesktopTheme, cx: &Context<Self>) -> AnyElement {
        let fill = if said.quiet {
            t.control_active()
        } else {
            t.tone_accent_bg()
        };
        let ink = if said.quiet {
            t.ink_muted()
        } else {
            t.tone_accent_fg()
        };
        let words = self.text(said.spot, said.words, t, cx);
        let words = if said.cut {
            div()
                .relative()
                .max_h(t.scaled(21. * REQUEST_ROWS))
                .overflow_hidden()
                .child(words)
                .child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .h(t.scaled(42.))
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(fill.opacity(0.), 0.),
                            linear_color_stop(fill, 1.),
                        )),
                )
                .into_any_element()
        } else {
            words.into_any_element()
        };
        let (most, across, down) = if said.quiet {
            (0.9, 12., 7.)
        } else {
            (0.86, 14., 9.)
        };
        div()
            .w_full()
            .flex()
            .justify_end()
            .child(
                div()
                    .min_w_0()
                    .max_w(relative(most))
                    .px(t.scaled(across))
                    .py(t.scaled(down))
                    .rounded(t.scaled(12.))
                    .rounded_br(t.scaled(4.))
                    .bg(fill)
                    .text_color(t.ink_primary())
                    .children(said.place.map(|place| {
                        div()
                            .id(SharedString::from(format!("{}/place", said.spot.text)))
                            .role(Role::Label)
                            .aria_label(place.clone())
                            .font_family(mono_font_family())
                            .text_size(t.scaled(12.))
                            .line_height(t.scaled(18.))
                            .text_color(ink)
                            .child(place.clone())
                    }))
                    .child(words),
            )
            .into_any_element()
    }

    fn asides(
        &mut self,
        key: &SharedString,
        tone: LineTone,
        says: &[Aside],
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let ink = ink_of(tone, t);
        let mut line = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap_x(t.scaled(6.))
            .text_size(t.scaled(12.))
            .line_height(t.scaled(18.))
            .text_color(ink);
        for (at, aside) in says.iter().enumerate() {
            if at > 0 {
                line = line.child(div().text_color(t.ink_muted()).child("·"));
            }
            line = match aside {
                Aside::Words(words) => line.child(
                    div()
                        .id(SharedString::from(format!("{key}/words/{at}")))
                        .role(Role::Label)
                        .aria_label(words.clone())
                        .min_w_0()
                        .child(words.clone()),
                ),
                Aside::Press { label, does } => {
                    let id = format!("{key}/{at}").into();
                    line.child(self.link(&id, label, does, 12., t, cx))
                }
            };
        }
        line
    }

    fn printed(
        &self,
        spot: &Spot,
        words: &Words,
        (first, last): (bool, bool),
        frame: Frame,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .w_full()
            .px(t.scaled(14.))
            .when(first, |part| part.pt(t.scaled(10.)))
            .when(last, |part| part.pb(t.scaled(10.)))
            .bg(t.surface_subtle())
            .map(|part| {
                if matches!(frame, Frame::Card { .. }) {
                    let part = part.when(first, |part| {
                        part.border_t_1().border_color(t.border_subtle())
                    });
                    round_as_its_card(part, frame, t)
                } else {
                    part.when(first, |part| part.rounded_t(t.scaled(8.)))
                        .when(last, |part| part.rounded_b(t.scaled(8.)))
                }
            })
            .font_family(mono_font_family())
            .text_size(t.scaled(12.))
            .line_height(t.scaled(19.))
            .text_color(t.ink_body())
            .child(self.text(spot, words, t, cx))
    }

    fn values(
        &mut self,
        key: &SharedString,
        values: &[NamedValue],
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let mut list = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(t.scaled(4.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.));
        for (at, value) in values.iter().enumerate() {
            let shown = match (&value.opens, &value.filled) {
                (_, Some((of, things))) => {
                    let id = SharedString::from(format!("{key}/{at}"));
                    let focus = self.handle(&id, cx);
                    let filled = signs::filled(id, of, *things, Some(focus), t);
                    div().flex().child(filled)
                }
                (Some(does), None) => {
                    let id = format!("{key}/{at}").into();
                    let link = self.link(&id, &value.value, does, 13., t, cx);
                    div().flex().child(link)
                }
                (None, None) => {
                    let spot = Spot::whole(format!("{key}/{at}"));
                    let words = Words::plain(value.value.clone());
                    div()
                        .text_color(t.ink_primary())
                        .child(self.text(&spot, &words, t, cx))
                }
            };
            let shown = shown.flex_1().min_w_0().when(value.mono, |shown| {
                shown
                    .font_family(mono_font_family())
                    .text_size(t.scaled(12.))
            });
            list = list.child(
                div()
                    .id(SharedString::from(format!("{key}/value/{at}")))
                    .role(Role::Group)
                    .aria_label(format!("{}: {}", value.name, value.value))
                    .flex()
                    .items_baseline()
                    .gap(t.scaled(18.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(t.scaled(NAMES_WIDTH))
                            .text_color(t.ink_muted())
                            .child(value.name.clone()),
                    )
                    .child(shown),
            );
        }
        list
    }

    // The thread.

    fn work(
        &mut self,
        key: &SharedString,
        line: &WorkLine,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        // What stopped before its end took no known time.
        let runs = line.mark == Mark::Running;
        let took = if runs || line.ended.is_some() {
            self.elapsed(line.began, line.ended, cx)
        } else {
            SharedString::default()
        };
        let who = line.changed.as_deref().unwrap_or_default();
        let used_says = line.used.as_ref().map(StepUsed::heard).unwrap_or_default();
        let said = [&*line.says, who, used_says, &*took];
        let said: Vec<&str> = said.into_iter().filter(|part| !part.is_empty()).collect();
        let said = said.join(", ");
        let alone = [&*line.label, &*line.word];
        let alone: Vec<&str> = alone.into_iter().filter(|part| !part.is_empty()).collect();
        let alone = alone.join(", ");
        let name = name_with_visits(&alone, line.visits.as_ref());
        let (drawn, strong) = if line.over {
            (
                sign_in(line.mark, OPENS_A_ROW, t.ink_muted(), t),
                t.ink_muted(),
            )
        } else {
            (sign(line.mark, OPENS_A_ROW, t), t.ink_primary())
        };
        let went_wrong = matches!(line.mark, Mark::Failed | Mark::FailedNeedsYou);
        let says_why = went_wrong && !line.over && !line.says_who;
        let counts = SharedString::from(format!("{key}/{VISITED}"));
        let (row, visits) = match line.open {
            Some(open) => {
                let turn = Does::Turn {
                    row: key.clone(),
                    open: !open,
                };
                let row = self.control(key, Role::Button, name, &turn, t, cx);
                let row = row
                    .aria_expanded(open)
                    .hover(|row| row.bg(t.control_highlight()));
                let focus = self.handle(key, cx);
                let visits = |sign: &VisitsSign| visits_in(counts, sign, focus, t);
                (row, line.visits.as_ref().map(visits))
            }
            None => {
                let row = div().id(key.clone()).role(Role::Label).aria_label(alone);
                let pill = line.visits.as_ref().map(|sign| {
                    let focus = self.handle(&counts, cx);
                    signs::visits(counts, sign, Some(focus), t)
                });
                (row, pill)
            }
        };
        // Against a limit of its own the amount has a bar, which a narrow row has no room for.
        let has_a_bar = matches!(line.used, Some(StepUsed::OfItsLimit(_)));
        let goes_under = has_a_bar && self.shares.talk < NARROW_TALK;
        let used = line.used.as_ref().map(|used| {
            let of = format!("{key}/used");
            let drawn = used_of(&of, strong);
            match used {
                StepUsed::Cost(cost) => drawn.child(cost.clone()),
                StepUsed::OfItsLimit(meter) => {
                    drawn.child(meter_line(&of, meter, t.surface_base(), t))
                }
            }
        });
        let (beside, under) = if goes_under {
            (None, used)
        } else {
            (used, None)
        };
        row.aria_description(said)
            .px(t.scaled(6.))
            .mx(t.scaled(-6.))
            .rounded(t.scaled(6.))
            .text_size(t.scaled(13.))
            .text_color(t.ink_muted())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(t.scaled(8.))
                    .min_h(t.scaled(30.))
                    .child(drawn)
                    .child(
                        div()
                            .flex_shrink_0()
                            .max_w(relative(0.5))
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(strong)
                            .child(line.label.clone()),
                    )
                    .children(visits)
                    .children(
                        line.agent_profile
                            .as_ref()
                            .map(|agent_profile| agent_profile.draw(key, t, 18.)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(says_why, |says| says.text_color(t.tone_danger_fg()))
                            .child(line.says.clone()),
                    )
                    .children((line.changed.clone()).map(|who| relay::changed(key, who, t)))
                    .children(beside)
                    .child(time_taken(took, t))
                    .children(line.open.map(|open| chevron(open, t))),
            )
            .children(under.map(|used| used.pl(t.scaled(24.)).pb(t.scaled(5.))))
            .into_any_element()
    }

    /// `2nd  failed 1 of 4 waits are in the table  0 s`.
    fn earlier(
        &mut self,
        key: &SharedString,
        line: &EarlierLine,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let took = match line.ended {
            Some(_) => self.elapsed(line.began, line.ended, cx),
            None => SharedString::default(),
        };
        let said = |parts: &[&SharedString], between| {
            let parts: Vec<&str> = parts.iter().map(|part| &***part).collect();
            let parts = parts.into_iter().filter(|part| !part.is_empty());
            parts.collect::<Vec<_>>().join(between)
        };
        let row = match line.open {
            Some(open) => {
                let turn = Does::Turn {
                    row: key.clone(),
                    open: !open,
                };
                let name = said(&[&line.nth, &line.says], " ");
                let cost = line.cost.clone().unwrap_or_default();
                self.control(key, Role::Button, name, &turn, t, cx)
                    .aria_description(said(&[&line.came, &cost, &took], ", "))
                    .aria_expanded(open)
                    .hover(|row| row.bg(t.control_highlight()))
            }
            None => div()
                .id(key.clone())
                .role(Role::Label)
                .aria_label(said(&[&line.nth, &line.says, &line.came], " ")),
        };
        row.w_full()
            .flex()
            .items_center()
            .min_h(t.scaled(26.))
            .px(t.scaled(6.))
            .mx(t.scaled(-6.))
            .rounded(t.scaled(6.))
            .text_size(t.scaled(13.))
            .text_color(t.ink_muted())
            .child(ordinal(&line.nth, t))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .gap(t.scaled(5.))
                    .when(!line.says.is_empty(), |words| {
                        words.child(
                            div()
                                .flex_shrink_0()
                                .max_w(relative(0.6))
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.ink_body())
                                .child(line.says.clone()),
                        )
                    })
                    .children(
                        line.agent_profile
                            .as_ref()
                            .map(|agent_profile| agent_profile.draw(key, t, 18.)),
                    )
                    .child(div().min_w_0().truncate().child(line.came.clone())),
            )
            .children(line.cost.clone().map(|cost| {
                let cost = used_of(&format!("{key}/used"), t.ink_muted()).child(cost);
                cost.ml(t.scaled(8.))
            }))
            .child(time_taken(took, t).ml(t.scaled(8.)))
            .children(line.open.map(|open| {
                let chevron = chevron(open, t);
                div().flex_shrink_0().ml(t.scaled(8.)).child(chevron)
            }))
    }

    /// The name of a step in the record, with how many times the run came to it.
    fn step_of_record(
        &mut self,
        row: &Row<Piece>,
        label: &SharedString,
        does: Option<&Does>,
        visits: Option<&VisitsSign>,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let name = match does {
            Some(does) => self
                .link(&row.key, label, does, 13., t, cx)
                .into_any_element(),
            None => div()
                .id(row.key.clone())
                .role(Role::Label)
                .aria_label(label.clone())
                .min_w_0()
                .text_size(t.scaled(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.ink_primary())
                .child(label.clone())
                .into_any_element(),
        };
        let visits = visits.map(|sign| {
            let id = SharedString::from(format!("{}/{VISITED}", row.key));
            let focus = self.handle(&id, cx);
            signs::visits(id, sign, Some(focus), t)
        });
        div()
            .flex()
            .items_center()
            .gap(t.scaled(9.))
            .child(name)
            .children(visits)
            .into_any_element()
    }

    fn live(
        &self,
        key: &SharedString,
        session: &yunta_domain::id::SessionId,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let s = self.store.read(cx);
        let now = s.clock.now();
        let screen = s.run_screen(&self.run);
        let line = screen?.window.live_line(session, now)?;
        let runs = !line.does.is_empty();
        let does = SharedString::from(line.says().to_string());
        let line = div()
            .id(key.clone())
            .role(Role::Label)
            .aria_label(does.clone())
            .aria_description(line.beat.clone())
            .w_full()
            .flex()
            .items_center()
            .gap(t.scaled(7.))
            .text_size(t.scaled(13.))
            .text_color(t.ink_muted())
            .when(runs, |row| {
                row.child(Icon::Command.draw(t, 14., t.ink_muted()))
            })
            .child(div().flex_1().min_w_0().truncate().child(does))
            .child(div().flex_shrink_0().child(SharedString::from(line.beat)));
        Some(line)
    }

    fn call(
        &mut self,
        row: &Row<Piece>,
        call: &ToolRow,
        open: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let turn = Does::Turn {
            row: row.key.clone(),
            open: !open,
        };
        let beside = call.says();
        let name = SharedString::from(call.call.name.clone());
        let took = call.took.as_deref().unwrap_or_default();
        let said = [&*call.about, call.status.word(), took];
        let said: Vec<&str> = said.into_iter().filter(|part| !part.is_empty()).collect();
        let sign = sign(call.status.mark(), SIGN, t);
        self.control(&row.key, Role::Button, name.clone(), &turn, t, cx)
            .aria_description(said.join(", "))
            .aria_expanded(open)
            .flex()
            .items_center()
            .gap(t.scaled(8.))
            .min_h(t.scaled(26.))
            .px(t.scaled(6.))
            .mx(t.scaled(-6.))
            .rounded(t.scaled(6.))
            .text_size(t.scaled(12.))
            .text_color(t.ink_muted())
            .hover(|row| row.bg(t.control_highlight()))
            .child(sign)
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.ink_body())
                    .child(name),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono_font_family())
                    .child(SharedString::from(call.about.clone())),
            )
            .child(div().flex_shrink_0().child(SharedString::from(beside)))
            .child(chevron(open, t))
            .into_any_element()
    }

    // The record and the side chat.

    fn event(
        &mut self,
        key: &SharedString,
        line: &EventLine,
        open: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let turn = Does::Turn {
            row: key.clone(),
            open: !open,
        };
        let said: Vec<&str> = [line.step.as_deref(), Some(&*line.by)]
            .into_iter()
            .flatten()
            .collect();
        let label = format!("{} {}", line.seq, line.title);
        self.control(key, Role::Button, label, &turn, t, cx)
            .aria_description(said.join(", "))
            .aria_expanded(open)
            .flex()
            .items_start()
            .gap(t.scaled(10.))
            .py(t.scaled(4.))
            .px(t.scaled(6.))
            .mx(t.scaled(-6.))
            .rounded(t.scaled(6.))
            .text_size(t.scaled(12.))
            .line_height(t.scaled(18.))
            .text_color(t.ink_muted())
            .hover(|row| row.bg(t.control_highlight()))
            .child(
                div()
                    .flex_shrink_0()
                    .min_w(t.scaled(30.))
                    .text_right()
                    .child(SharedString::from(line.seq.to_string())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_x(t.scaled(10.))
                            .font_family(mono_font_family())
                            .child(div().text_color(t.ink_primary()).child(line.title.clone()))
                            .children(line.step.clone()),
                    )
                    .child(line.by.clone()),
            )
            .child(chevron(open, t))
            .into_any_element()
    }

    fn cites(
        &mut self,
        row: &Row<Piece>,
        cites: &[(SharedString, Option<Does>)],
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut chips = div().flex().flex_wrap().gap(t.scaled(6.));
        for (at, (label, does)) in cites.iter().enumerate() {
            let id: SharedString = format!("{}/{at}", row.key).into();
            let chip = match does {
                Some(does) => {
                    let here = self.is_on_show(does, cx);
                    self.control(&id, Role::Link, label.clone(), does, t, cx)
                        .map(|chip| {
                            if here {
                                chip.border_color(t.tone_accent_fg())
                                    .bg(t.tone_accent_bg())
                                    .text_color(t.tone_accent_fg())
                            } else {
                                chip.border_color(t.border_subtle())
                                    .bg(t.surface_raised())
                                    .text_color(t.ink_body())
                                    .hover(|chip| chip.border_color(t.border_focus()))
                            }
                        })
                }
                None => div()
                    .id(id)
                    .role(Role::Label)
                    .aria_label(label.clone())
                    .border_color(t.border_subtle())
                    .text_color(t.ink_muted()),
            };
            chips = chips.child(
                chip.max_w_full()
                    .min_h(t.scaled(26.))
                    .flex()
                    .items_center()
                    .px(t.scaled(8.))
                    .border_1()
                    .rounded(t.scaled(6.))
                    .font_family(mono_font_family())
                    .text_size(t.scaled(12.))
                    .line_height(t.scaled(16.))
                    .child(div().min_w_0().child(label.clone())),
            );
        }
        chips.into_any_element()
    }
}

/// The letters of `voice`, in lines of the longest a person reads with ease.
fn in_the_voice(voice: Voice, side: Side, t: &DesktopTheme) -> Div {
    let (letter, line) = if side == Side::Evidence {
        (13., 20.)
    } else {
        (14., 21.)
    };
    let words = div()
        .max_w(t.scaled(LONGEST_LINE))
        .text_size(t.scaled(letter))
        .line_height(t.scaled(line));
    let quiet = |words: Div, ink| {
        words
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(ink)
    };
    match voice {
        Voice::Talk | Voice::Writes | Voice::Body => words.text_color(t.ink_body()),
        Voice::Strong => words
            .font_weight(FontWeight::MEDIUM)
            .text_color(t.ink_primary()),
        Voice::Soft => quiet(words, t.ink_muted()),
        Voice::Caution => quiet(words, t.tone_warning_fg()),
        Voice::Bad => quiet(words, t.tone_danger_fg()),
    }
}

struct Said<'a> {
    spot: &'a Spot,
    place: Option<&'a SharedString>,
    words: &'a Words,
    cut: bool,
    quiet: bool,
}

/// `fill`, which paints a row from side to side, as round as the card where the row starts or ends
/// it. The framework clips to a rectangle, so square corners would show past the card's.
fn round_as_its_card<E: Styled + FluentBuilder>(fill: E, frame: Frame, t: &DesktopTheme) -> E {
    let Frame::Card { first, last } = frame else {
        return fill;
    };
    let inside_the_line = t.scaled(CARD_CORNER) - px(1.);
    fill.when(first, |fill| fill.rounded_t(inside_the_line))
        .when(last, |fill| fill.rounded_b(inside_the_line))
}

/// What has no air of its own starts, inside a card, where the card's rows do.
fn padded(in_card: bool, piece: impl IntoElement, t: &DesktopTheme) -> AnyElement {
    div()
        .w_full()
        .when(in_card, |outer| outer.px(t.scaled(14.)))
        .child(piece)
        .into_any_element()
}

/// What something used, beside its time.
fn used_of(of: &str, ink: Hsla) -> Div {
    let name = of.to_string();
    div()
        .debug_selector(move || name)
        .flex_shrink_0()
        .text_color(ink)
}

/// How long something took, as wide in every row, so that the amounts before it line up.
fn time_taken(took: SharedString, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .min_w(t.scaled(TIME_WIDTH))
        .text_right()
        .child(took)
}

pub(super) fn chevron(open: bool, t: &DesktopTheme) -> AnyElement {
    let turned = if open { 0.5 } else { 0. };
    Icon::Down
        .draw(t, 14., t.ink_muted())
        .with_transformation(Transformation::rotate(percentage(turned)))
        .into_any_element()
}

fn heading(key: &SharedString, words: &SharedString, t: &DesktopTheme) -> Div {
    let (plain, painted) = with_code(words, t);
    div().child(
        div()
            .id(key.clone())
            .role(Role::Heading)
            .aria_level(3)
            .aria_label(plain)
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.ink_primary())
            .child(painted),
    )
}

fn item(key: &SharedString, words: &SharedString, mono: bool, t: &DesktopTheme) -> Div {
    let (plain, painted) = if mono {
        (words.clone(), StyledText::new(words.clone()))
    } else {
        with_code(words, t)
    };
    div().child(
        div()
            .id(key.clone())
            .role(Role::ListItem)
            .aria_label(plain)
            .flex()
            .gap(t.scaled(8.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(t.ink_body())
            .child(div().flex_shrink_0().text_color(t.ink_muted()).child("•"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(mono, |words| {
                        words
                            .font_family(mono_font_family())
                            .text_size(t.scaled(12.))
                    })
                    .child(painted),
            ),
    )
}

fn noted(
    key: &SharedString,
    words: &SharedString,
    says: &SharedString,
    tone: LineTone,
    t: &DesktopTheme,
) -> Div {
    div().child(
        div()
            .id(key.clone())
            .role(Role::Note)
            .aria_label(words.clone())
            .aria_description(says.clone())
            .border_l_2()
            .border_color(t.tone_accent_fg())
            .pl(t.scaled(10.))
            .py(t.scaled(2.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(t.ink_primary())
            .child(words.clone())
            .when(!says.is_empty(), |note| {
                note.child(
                    div()
                        .text_size(t.scaled(12.))
                        .line_height(t.scaled(18.))
                        .text_color(ink_of(tone, t))
                        .child(says.clone()),
                )
            }),
    )
}

/// What happened. With no mark it has the sign of what nobody has to do, and no word for it.
fn fact(
    key: &SharedString,
    mark: Option<Mark>,
    name: &SharedString,
    text: &SharedString,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let strong = HighlightStyle {
        color: Some(t.ink_body()),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..HighlightStyle::default()
    };
    let named = (!name.is_empty() && text.starts_with(&**name)).then(|| (0..name.len(), strong));
    let words = StyledText::new(text.clone()).with_highlights(named);
    div()
        .id(key.clone())
        .role(Role::Label)
        .aria_label(text.clone())
        .when_some(mark, |line, mark| line.aria_description(mark.word()))
        .flex()
        .items_center()
        .gap(t.scaled(8.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .text_color(t.ink_muted())
        .child(sign(mark.unwrap_or(Mark::NotNeeded), SIGN, t))
        .child(div().min_w_0().child(words))
}

/// The column of which visit it was, which stays where there is nothing to say in it.
fn ordinal(nth: &SharedString, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .w(t.scaled(ORDINAL))
        .child(nth.clone())
}

fn visit_of_step(key: &SharedString, visit: &VisitOfStep, t: &DesktopTheme) -> Stateful<Div> {
    let VisitOfStep {
        nth,
        ended,
        rest,
        at,
    } = visit;
    div()
        .id(key.clone())
        .role(Role::ListItem)
        .aria_label(format!("{nth} {ended}{rest}"))
        .aria_description(at.clone())
        .w_full()
        .flex()
        .items_baseline()
        .text_size(t.scaled(12.5))
        .line_height(t.scaled(20.))
        .text_color(t.ink_muted())
        .child(ordinal(nth, t))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_wrap()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.ink_body())
                        .child(ended.clone()),
                )
                .child(rest.clone()),
        )
        .child(div().flex_shrink_0().ml(t.scaled(8.)).child(at.clone()))
}

fn moment(key: &SharedString, words: &SharedString, t: &DesktopTheme) -> AnyElement {
    let rule = || div().flex_1().h(px(1.)).bg(t.border_subtle());
    div()
        .id(key.clone())
        .role(Role::Label)
        .aria_label(words.clone())
        .w_full()
        .flex()
        .items_center()
        .gap(t.scaled(10.))
        .py(t.scaled(2.))
        .text_size(t.scaled(12.))
        .text_color(t.ink_muted())
        .child(rule())
        .child(div().max_w(relative(0.8)).child(words.clone()))
        .child(rule())
        .into_any_element()
}
