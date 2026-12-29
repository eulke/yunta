//! A private chat about the run, which reads it and never changes it.

use gpui::{
    div, prelude::*, AnyElement, Context, Div, KeyDownEvent, Role, SharedString, Stateful, Window,
};
use yunta_domain::mark::Mark;
use yunta_protocol::side_chat::ReferenceTarget;
use yunta_render::run_window::{
    Action, ChatAct, ChatBox, ChatCost, ChatRow, ExchangeView, Header, SIDE_CHAT_INTRO,
};

use super::fields::Field;
use super::header::{sentences, status};
use super::piece::{Does, Piece, Telling, Voice};
use super::roll::Row;
use super::text::{Spot, Words};
use super::writing::{chip, keeps_the_focus};
use super::{Lies, RunWindowView, Side};
use crate::run_window::plan::choice_part_in;
use crate::run_window::{Evidence, RunScreen};
use crate::theme::DesktopTheme;
use crate::views::components::Icon;
use crate::views::picker::focus_ring;
use crate::views::usage_meter::{level_words, LimitBar, MeterSize};

/// Over the first row, and over the last question while it is held in sight.
const OVER_A_QUESTION: f32 = 14.;

/// The line that says what the chat cost.
const COST: &str = "run-chat-cost";

/// What the bar of a day takes of the line that says what the chat cost.
const BAR: f32 = 52.;

/// Between two exchanges.
const APART: f32 = 18.;

/// Between a question, its answer and what stands under it.
const NEXT: f32 = 10.;

/// The way an exchange is told from another: they only grow, and one on its way has no id.
fn name(at: usize) -> String {
    format!("chat-{at}")
}

/// The rows of the chat. `copied` is what a person just copied, whose button says so.
pub(super) fn rows(screen: &RunScreen, copied: Option<&str>) -> Vec<Row<Piece>> {
    let mut tell = Telling::new(screen, None);
    tell.part("chat-intro");
    tell.say("", OVER_A_QUESTION, Voice::Soft, SIDE_CHAT_INTRO);
    for (at, row) in screen.window.side_chat().into_iter().enumerate() {
        tell.part(name(at));
        match row {
            ChatRow::Moment(words) => tell.put("", APART, Piece::Moment(words.into())),
            ChatRow::Exchange(it) => {
                exchange(&mut tell, &it, copied);
                tell.begins();
            }
        }
    }
    tell.end(APART)
}

pub(super) fn questions(rows: &[Row<Piece>]) -> usize {
    rows.iter().filter(|row| row.begins).count()
}

fn exchange(tell: &mut Telling, it: &ExchangeView, copied: Option<&str>) {
    let question = Piece::Bubble {
        spot: Spot::whole(tell.key("question")),
        place: it.about.clone().map(Into::into),
        words: Words::plain(it.question.clone()),
        cut: false,
        quiet: true,
    };
    tell.put("question", APART, question);
    if !it.answer.is_empty() {
        let voice = if it.stops { Voice::Writes } else { Voice::Talk };
        tell.say("answer", NEXT, voice, it.answer.clone());
    }
    if let Some(reading) = &it.reading {
        tell.put("reading", NEXT, Piece::Reading(reading.clone().into()));
    }
    if let Some(by) = &it.by {
        tell.put("by", NEXT, Piece::By(by.clone().into()));
    }
    if !it.cites.is_empty() {
        let cites: Vec<(SharedString, Option<Does>)> = (it.cites.iter())
            .map(|cite| (cite.label.clone().into(), goes_to(tell.screen, &cite.to)))
            .collect();
        let mut row = tell.row("cites", NEXT, Piece::Cites(cites.clone()));
        for (at, _) in cites
            .iter()
            .enumerate()
            .filter(|(_, (_, does))| does.is_some())
        {
            row = row.control(tell.key(&format!("cites/{at}")));
        }
        tell.add(row);
    }
    if let Some(problem) = &it.problem {
        tell.say("problem", NEXT, Voice::Caution, problem.clone());
    }
    if let Some(used) = it.used {
        let fact = Piece::Fact {
            mark: Some(Mark::Done),
            name: SharedString::default(),
            text: used.into(),
        };
        tell.put("used", NEXT, fact);
    }
    let chat = |act| Does::Act(Action::Chat(act));
    let mut buttons: Vec<(SharedString, Does)> = Vec::new();
    if let (Some(id), Some(draft), None) = (it.id, &it.draft, it.used) {
        buttons.push((draft.clone().into(), chat(ChatAct::UseDraft(id))));
    }
    if it.copies {
        let label = if copied == Some(it.answer.as_str()) {
            "Copied"
        } else {
            "Copy"
        };
        buttons.push((label.into(), Does::Copy(it.answer.clone())));
    }
    if it.stops {
        buttons.push(("Stop".into(), chat(ChatAct::Stop)));
    }
    if let Some(id) = it.id.filter(|_| it.asks_again) {
        buttons.push(("Ask again".into(), chat(ChatAct::AskAgain(id))));
    }
    if !buttons.is_empty() {
        tell.buttons("does", NEXT, buttons);
    }
}

fn goes_to(screen: &RunScreen, to: &ReferenceTarget) -> Option<Does> {
    match to {
        ReferenceTarget::Entry { id } => Some(Does::GoTo(id.to_string().into())),
        // It stands whole in the card of its plan.
        ReferenceTarget::Choice { document, choice } => {
            choice_part_in(screen.entries(), document, choice).map(Does::GoToPart)
        }
        _ => {
            let (evidence, at) = Evidence::of_reference(to)?;
            Some(Does::Show(evidence, at))
        }
    }
}

impl RunWindowView {
    /// `header` is there while the chat covers the run, to say how the run goes meanwhile.
    pub(super) fn side_chat(
        &mut self,
        header: Option<&Header>,
        t: &DesktopTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(asks) = self.screen(cx).map(|screen| screen.window.chat_box()) else {
            return div().into_any_element();
        };
        let covers = self.shares.chat == Lies::Over;
        let closes = if covers { "Go to run" } else { "Close" };
        let top = self.side_header("Side chat", "run-close-chat", closes, t, cx);
        let strip = header.filter(|_| covers).map(|header| {
            let calm = SharedString::from(header.calm.clone());
            div()
                .id("run-chat-strip")
                .role(Role::Status)
                .aria_label(sentences(&[&header.says, &header.calm]))
                .flex_shrink_0()
                .flex()
                .gap(t.scaled(8.))
                .px(t.scaled(16.))
                .py(t.scaled(8.))
                .border_b_1()
                .border_color(t.border_subtle())
                .text_size(t.scaled(13.))
                .text_color(t.ink_muted())
                .child(status(header, t))
                .child(div().min_w_0().child(calm))
        });
        let label = "Questions and answers";
        let log = self.column(
            Side::Chat,
            "run-chat",
            Role::Log,
            label,
            &self.chat_focus,
            cx,
        );
        let suggestions = self.suggestions(&asks, t, cx);
        let asking = self.ask_box(&asks, t, window, cx);
        let line = div()
            .id(COST)
            .debug_selector(|| COST.to_string())
            .flex_shrink_0()
            .px(t.scaled(16.))
            .pt(t.scaled(7.))
            .pb(t.scaled(12.))
            .text_size(t.scaled(12.))
            .line_height(t.scaled(17.));
        let line = match (&asks.off, &asks.cost) {
            (Some(off), _) => {
                let off = SharedString::from(off.clone());
                line.role(Role::Alert)
                    .aria_label(off.clone())
                    .text_color(t.tone_warning_fg())
                    .child(off)
            }
            (None, Some(cost)) => line
                .role(Role::Status)
                .aria_label(cost.reader.clone())
                .text_color(t.ink_muted())
                .child(costs(cost, t)),
            (None, None) => line,
        };
        div()
            .id("run-side-chat-pane")
            .key_context("SideChat")
            .role(Role::Complementary)
            .aria_label("Side chat")
            .debug_selector(|| "run-side-chat-pane".to_string())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(t.surface_subtle())
            .child(top)
            .children(strip)
            .child(div().flex_1().min_h_0().child(log))
            .children(suggestions)
            .child(asking)
            .child(line)
            .into_any_element()
    }

    fn suggestions(
        &mut self,
        asks: &ChatBox,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        if asks.off.is_some() || asks.suggestions.is_empty() {
            return None;
        }
        let count = asks.suggestions.len();
        let mut list = div()
            .id("run-suggestions")
            .role(Role::Group)
            .aria_label("Suggested questions")
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(t.scaled(6.))
            .px(t.scaled(12.))
            .pb(t.scaled(10.))
            // The arrows go from one to the next, and from the last one to the text.
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                view.walk_suggestions(count, event, window, cx);
            }));
        for (at, question) in asks.suggestions.iter().enumerate() {
            let words = SharedString::from(question.clone());
            let does = Does::Act(Action::Chat(ChatAct::Suggest(question.clone())));
            let button = self
                .control(&suggestion(at), Role::Button, words.clone(), &does, t, cx)
                .flex()
                .items_center()
                .min_h(t.scaled(34.))
                .px(t.scaled(11.))
                .py(t.scaled(6.))
                .rounded(t.scaled(8.))
                .border_1()
                .border_color(t.border_subtle())
                .text_size(t.scaled(13.))
                .line_height(t.scaled(20.))
                .text_color(t.ink_body())
                .hover(|button| button.bg(t.control_highlight()).text_color(t.ink_primary()))
                .child(div().min_w_0().child(words));
            list = list.child(button);
        }
        Some(list)
    }

    fn walk_suggestions(
        &self,
        count: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let handle = |at: usize| self.handles.get(&suggestion(at));
        let here = (0..count).find(|at| handle(*at).is_some_and(|it| it.is_focused(window)));
        let Some(here) = here.filter(|_| !event.keystroke.modifiers.modified()) else {
            return;
        };
        let goes_to = match event.keystroke.key.as_str() {
            "down" if here + 1 == count => Some(self.text_focus(&Field::ChatText, cx)),
            "down" => handle(here + 1).cloned(),
            "up" => here.checked_sub(1).and_then(handle).cloned(),
            _ => return,
        };
        if let Some(goes_to) = goes_to {
            goes_to.focus(window, cx);
        }
        cx.stop_propagation();
    }

    fn ask_box(
        &mut self,
        asks: &ChatBox,
        t: &DesktopTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let writes = self.text_focus(&Field::ChatText, cx).is_focused(window);
        let about = asks.about.as_ref().map(|about| {
            let words = SharedString::from(about.clone());
            let drops = Does::Act(Action::Chat(ChatAct::DropAbout));
            let id = "run-chat-drop-about".into();
            let label = "Ask about the whole run";
            let drops = self.control(&id, Role::Button, label, &drops, t, cx);
            div().flex().pt(t.scaled(8.)).px(t.scaled(8.)).child(chip(
                "run-chat-about",
                &words,
                keeps_the_focus(drops),
                t,
            ))
        });
        let ask = Does::Act(Action::Chat(ChatAct::Ask));
        let send = self
            .control(&"run-chat-ask".into(), Role::Button, "Ask", &ask, t, cx)
            .aria_keyshortcuts("Enter")
            .when(!asks.can_ask, |button| {
                button.aria_description("Unavailable").opacity(0.45)
            })
            .flex_shrink_0()
            .size(t.scaled(32.))
            .m(t.scaled(5.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(t.scaled(7.))
            .bg(t.control_active())
            .when(asks.can_ask, |button| {
                button.hover(|button| button.bg(t.border_default()))
            })
            .child(Icon::Up.draw(t, 16., t.ink_primary()));
        let last = if asks.off.is_none() {
            asks.suggestions.len().checked_sub(1)
        } else {
            None
        };
        let empty = asks.text.is_empty();
        let text = self.input(&Field::ChatText).map(|input| {
            div()
                .debug_selector(|| "run-chat-text".to_string())
                .flex_1()
                .min_w_0()
                .pl(t.scaled(12.))
                .pr(t.scaled(4.))
                .py(t.scaled(10.))
                .capture_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                    let stroke = &event.keystroke;
                    let up = stroke.key == "up" && !stroke.modifiers.modified();
                    let Some(last) = last.filter(|_| up && empty) else {
                        return;
                    };
                    view.handle(&suggestion(last), cx).focus(window, cx);
                    cx.stop_propagation();
                }))
                .child(input)
        });
        div()
            .flex_shrink_0()
            .mx(t.scaled(12.))
            .border_1()
            .border_color(if writes {
                t.border_focus()
            } else {
                t.border_default()
            })
            .rounded(t.scaled(10.))
            .bg(t.surface_raised())
            .children(about)
            .child(
                div()
                    .flex()
                    .items_end()
                    .children(text)
                    .child(keeps_the_focus(send).focus_visible(|send| send.shadow(focus_ring(t)))),
            )
    }
}

/// What answers, and what it cost of what a day may cost.
fn costs(cost: &ChatCost, t: &DesktopTheme) -> Div {
    let bar = cost.bar.map(|bar| {
        LimitBar::from_parts(bar, cost.level)
            .draw_of(COST, MeterSize::Line, t.surface_subtle(), t)
            .w(t.scaled(BAR))
            .flex_shrink_0()
    });
    let amount = cost.amount.clone();
    let amount = amount.map(|says| level_words(says, cost.level, t.ink_muted(), t));
    div()
        .flex()
        .items_center()
        .gap(t.scaled(9.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(SharedString::from(cost.answered_by.clone())),
        )
        .children(bar)
        .children(amount.map(Styled::flex_shrink_0))
}

fn suggestion(at: usize) -> SharedString {
    format!("run-suggestion-{at}").into()
}
