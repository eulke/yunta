//! The texts a person writes in the window: the message, an amount, an answer, a question of the
//! side chat.
//!
//! The model holds what each one says. A field takes it from there, except the one a person is
//! writing in while the two differ by the spaces at its ends.

use gpui::{prelude::*, App, Context, Entity, FocusHandle, Focusable, Subscription, Window};
use yunta_domain::id::DecisionId;
use yunta_render::run_window::{
    Action, AmountField, Audience, ChatAct, QuestionControl, WritingBox,
};

use super::amounts::{ANOTHER, AN_AMOUNT};
use super::piece::Piece;
use super::{RunWindowView, SHORT};
use crate::theme::DesktopTheme;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::views::writing_box::{LETTER, LINE, MOST_HEIGHT};

/// Two rows, and the third shows that there are more to write.
const LEAST_HEIGHT: f32 = 50.;

/// The most of the window the text takes. Past it the text scrolls inside the box.
const MOST_SHARE: f32 = 0.3;

/// The same in a short window: three rows, so what is asked and its buttons stay in sight.
const MOST_SHARE_IN_A_SHORT_ONE: f32 = 0.15;

/// The letters and the rows of a question of the side chat.
const CHAT_LETTER: (f32, f32) = (14., 22.);

/// Five rows of a question: past them it scrolls inside.
const CHAT_MOST_HEIGHT: f32 = 120.;

/// One row of an answer, until it needs more.
const ANSWER_LEAST_HEIGHT: f32 = 21.;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Field {
    /// What goes to the run.
    Text,
    /// How much a limit is raised.
    Amount,
    ChatText,
    Question {
        decision: DecisionId,
        question: String,
    },
}

pub(super) struct TextField {
    field: Field,
    input: Entity<TextInput>,
    _events: Subscription,
}

struct Shown {
    field: Field,
    label: String,
    placeholder: String,
    text: String,
    /// The run is on its way, so nobody knows what a text would be for.
    still: bool,
    /// The agent's answer, which stands until the person gives theirs.
    assumed: bool,
}

impl Field {
    fn input(&self, shown: &Shown, t: DesktopTheme, cx: &mut Context<TextInput>) -> TextInput {
        let lines = *self != Self::Amount;
        let input = TextInput::new(shown.placeholder.clone(), lines, t, cx)
            .into_form_field(&shown.label)
            .with_submit_on_enter(*self == Self::ChatText);
        match self {
            Self::Text => input.plain(LETTER, LINE),
            Self::ChatText => input.plain(CHAT_LETTER.0, CHAT_LETTER.1),
            Self::Amount | Self::Question { .. } => input,
        }
    }

    /// The least and the most height it takes, for one that grows with its text.
    fn heights(&self, window: f32) -> Option<(f32, f32)> {
        match self {
            Self::Text => {
                let share = if window < SHORT {
                    MOST_SHARE_IN_A_SHORT_ONE
                } else {
                    MOST_SHARE
                };
                let most = MOST_HEIGHT.min(window * share);
                Some((LEAST_HEIGHT, most.max(LEAST_HEIGHT)))
            }
            Self::ChatText => Some((CHAT_LETTER.1, CHAT_MOST_HEIGHT)),
            Self::Question { .. } => Some((ANSWER_LEAST_HEIGHT, CHAT_MOST_HEIGHT)),
            Self::Amount => None,
        }
    }

    fn says(&self, text: String) -> Action {
        match self {
            Self::Text => Action::Write(text),
            Self::Amount => Action::SetAmount(text),
            Self::ChatText => Action::Chat(ChatAct::Write(text)),
            Self::Question { decision, question } => Action::AnswerQuestion {
                decision: decision.clone(),
                question: question.clone(),
                answer: Some(text).filter(|text| !text.is_empty()),
            },
        }
    }
}

/// The label of the text of `amount`, what it says while it is empty, and what is in it. `example`
/// is how an amount is written, where there is none to tap.
fn amount_shown<'a>(
    amount: &'a AmountField,
    example: &'a str,
    writes: bool,
) -> (&'a str, &'a str, &'a str) {
    if amount.choices.is_empty() {
        return (amount.label, example, &amount.text);
    }
    let tapped = !writes && amount.choices.iter().any(|choice| choice.chosen);
    let says = if tapped { "" } else { &amount.text };
    (ANOTHER, ANOTHER, says)
}

impl RunWindowView {
    pub(super) fn input(&self, field: &Field) -> Option<Entity<TextInput>> {
        let held = self.texts.iter().find(|text| text.field == *field);
        held.map(|text| text.input.clone())
    }

    /// The focus of `field`, or of the window while it is not on show.
    pub(super) fn text_focus(&self, field: &Field, cx: &App) -> FocusHandle {
        match self.input(field) {
            Some(input) => input.focus_handle(cx),
            None => self.focus.clone(),
        }
    }

    pub(super) fn is_typing(&self, window: &Window, cx: &App) -> bool {
        let mut texts = self.texts.iter();
        texts.any(|text| text.input.focus_handle(cx).is_focused(window))
    }

    pub(super) fn hold_texts(
        &mut self,
        writing: &WritingBox,
        t: &DesktopTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let height = f32::from(window.viewport_size().height) / t.zoom;
        let writes_an_amount = self.writes_an_amount(window, cx);
        let shown = self.shown_texts(writing, writes_an_amount, cx);
        // The message keeps its field, and what a person can undo in it, while they confirm.
        let mut held = std::mem::take(&mut self.texts);
        for text in shown {
            let at = held.iter().position(|held| held.field == text.field);
            let field = match at {
                Some(at) => held.swap_remove(at),
                None => Self::text_field(&text, *t, cx),
            };
            field.input.update(cx, |input, cx| {
                input.set_theme(*t);
                input.set_form_label(&text.label, cx);
                if let Some((least, most)) = text.field.heights(height) {
                    input.set_growing(least, most);
                }
                let writes = input.focus_handle(cx).is_focused(window);
                // Emptied to write something else, it would come back under the person's hand.
                if writes && text.assumed && input.text().is_empty() {
                    input.set_disabled(text.still, Some(text.text));
                    return;
                }
                input.set_disabled(text.still, Some(text.placeholder));
                if !(writes && input.text().trim() == text.text.trim()) {
                    input.set_text(text.text, cx);
                }
            });
            self.texts.push(field);
        }
        let message = held.into_iter().find(|held| held.field == Field::Text);
        self.texts.extend(message);
        self.hold_the_answers(cx);
    }

    /// Tab goes from the rows of the thread to the answers written in them, by the same ids.
    fn hold_the_answers(&mut self, cx: &App) {
        let rows = self.questions.iter().filter_map(|at| self.thread.row(*at));
        let answers: Vec<_> = rows
            .filter_map(|row| {
                let Piece::Question {
                    decision,
                    row: asked,
                } = &*row.piece
                else {
                    return None;
                };
                let field = Field::Question {
                    decision: decision.clone(),
                    question: asked.id.clone(),
                };
                let input = self.input(&field)?;
                Some((row.controls.first()?.clone(), input.focus_handle(cx)))
            })
            .collect();
        self.handles.extend(answers);
    }

    fn shown_texts(&self, writing: &WritingBox, writes_an_amount: bool, cx: &App) -> Vec<Shown> {
        let mut shown = Vec::new();
        let mut show = |field, label: &str, placeholder: &str, text: &str, still| {
            shown.push(Shown {
                field,
                label: label.to_string(),
                placeholder: placeholder.to_string(),
                text: text.to_string(),
                still,
                assumed: false,
            });
        };
        match writing {
            WritingBox::Reading => show(Field::Text, "Message", "", "", true),
            WritingBox::Writing(writing) => {
                let (label, asks) = match writing.audience() {
                    Some(Audience::SideChat) => ("Ask in side chat, only you", "Ask in side chat…"),
                    _ if writing.placeholder.is_empty() => ("Message", ""),
                    _ => (writing.placeholder.as_str(), writing.placeholder.as_str()),
                };
                show(Field::Text, label, asks, &writing.text, false);
                if let Some(amount) = &writing.amount {
                    let example = Some(amount.proposed.as_str()).filter(|it| !it.is_empty());
                    let example = example.unwrap_or(AN_AMOUNT);
                    let (label, asks, says) = amount_shown(amount, example, writes_an_amount);
                    show(Field::Amount, label, asks, says, false);
                }
            }
            WritingBox::Confirming(confirming) => {
                if let Some(limit) = &confirming.limit {
                    let (label, asks, says) =
                        amount_shown(&limit.amount, limit.placeholder, writes_an_amount);
                    show(Field::Amount, label, asks, says, false);
                }
            }
            WritingBox::ReadOnly(_) => {}
        }
        for row in self.questions.iter().filter_map(|at| self.thread.row(*at)) {
            let Piece::Question { decision, row } = &*row.piece else {
                continue;
            };
            if row.control == QuestionControl::Text {
                let field = Field::Question {
                    decision: decision.clone(),
                    question: row.id.clone(),
                };
                shown.push(Shown {
                    field,
                    label: row.text.clone(),
                    placeholder: row.says.to_string(),
                    text: row.answer.clone(),
                    still: false,
                    assumed: row.is_assumed(),
                });
            }
        }
        let window = self.screen(cx).map(|screen| &screen.window);
        if let Some(window) = window.filter(|window| window.side_chat_is_open()) {
            let chat = window.chat_box();
            shown.push(Shown {
                field: Field::ChatText,
                label: "Question about this run".to_string(),
                placeholder: chat.placeholder.to_string(),
                text: chat.text,
                still: false,
                assumed: false,
            });
        }
        shown
    }

    fn text_field(shown: &Shown, t: DesktopTheme, cx: &mut Context<Self>) -> TextField {
        let field = shown.field.clone();
        let input = cx.new(|cx| field.input(shown, t, cx));
        let events = cx.subscribe(&input, move |view, _, event, cx| match event {
            TextInputEvent::Changed(text) => view.act(field.says(text.clone()), cx),
            TextInputEvent::Submitted(_) if field == Field::ChatText => {
                view.act(Action::Chat(ChatAct::Ask), cx);
            }
            // What stands without the person's words comes back.
            TextInputEvent::Left(_) => cx.notify(),
            TextInputEvent::Submitted(_) | TextInputEvent::Cancelled => {}
        });
        TextField {
            field: shown.field.clone(),
            input,
            _events: events,
        }
    }
}
