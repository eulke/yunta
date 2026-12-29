//! What the plan chose for the person, with the other ways: any of them can go in their note.

use gpui::{
    div, prelude::*, px, relative, AnyElement, App, Context, Div, FontWeight, HighlightStyle,
};
use yunta_domain::plan::card::{ChoiceView, OptionView};
use yunta_render::run_window::NoteOn;

use super::marks::{letters, strong, widest};
use super::{on_the_card, Flow, Heard, RunWindowView, Sheet};
use crate::theme::DesktopTheme;
use crate::views::components::Icon;

/// How round the ground of the picked option is.
const CORNER: f32 = 8.;

/// The air at the sides of a cell of the table.
const ACROSS: f32 = 10.;

/// The air between two columns where the names of what is compared go over the values.
const CLOSE: f32 = 6.;

/// The sign of a link that is in the note, and the air around both.
const BESIDE_A_LINK: f32 = 26.;

/// The least a column of words takes: a value of a few words reads in three lines of it.
const AN_OPTION: f32 = 92.;

/// The most of the card that the names of what is compared take beside their values.
const MOST_FOR_THE_NAMES: f32 = 0.4;

/// The name of an option in the look `name`, with what its sign says for who does not see it.
fn name_of(option: &OptionView, name: HighlightStyle) -> Flow {
    let flow = Flow::default().styled(&option.name, name);
    if option.picked {
        flow.unseen("the plan takes it")
    } else {
        flow
    }
}

/// Whether any option goes in the note of who reads.
fn has_links(sheet: &Sheet<'_>, choice: &ChoiceView) -> bool {
    let options = 0..choice.options.len();
    let mut links = options.map(|at| sheet.row.press(&format!("option:{at}")));
    links.any(|press| press.is_some())
}

/// The room the words of an option need, none of them broken.
fn room_of_an_option(choice: &ChoiceView, cx: &App) -> f32 {
    let says = choice.options.iter().flat_map(|option| {
        let texts = option.values.iter().chain([&option.name, &option.says]);
        texts.flat_map(|text| text.split_whitespace())
    });
    let links = choice
        .options
        .iter()
        .filter_map(|option| option.link.as_ref());
    // It has to fit once it is in the note as well, or a press would move the columns.
    let links = links.flat_map(|link| [&*link.label, NoteOn::Held.says(&link.label)]);
    let links = widest(links, 12.5, cx) + BESIDE_A_LINK;
    widest(says, 13.5, cx).max(links).max(AN_OPTION)
}

/// The ring of one of several, which has a sign when the plan takes it.
fn radio(picked: bool, t: &DesktopTheme) -> Div {
    let ring = div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(t.scaled(18.))
        .rounded(t.scaled(9.));
    if picked {
        ring.bg(t.data(1.))
            .child(Icon::Check.draw(t, 13., t.surface_base()))
    } else {
        ring.border(px(1.5)).border_color(t.border_default())
    }
}

impl RunWindowView {
    pub(super) fn choice(
        &mut self,
        sheet: &Sheet<'_>,
        choice: &ChoiceView,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let question = Flow::default().text(&choice.question);
        let question = self.with_steps(question, sheet, "", &choice.steps, cx);
        let question = question.changed(choice.changed, sheet, "question");
        let question = letters(14., 20., t.ink_primary(), t)
            .font_weight(FontWeight::SEMIBOLD)
            .pb(t.scaled(6.))
            .child(self.says(sheet, "question", Heard::Heading(4), question, cx));
        let narrow = sheet.fold.is_narrow();
        let (names, air) = if narrow {
            (0, 2. * CLOSE)
        } else {
            (1, 2. * ACROSS)
        };
        let room = sheet.width / (choice.options.len() + names).max(1) as f32 - air;
        let options = if choice.compared_on.is_empty() || room < room_of_an_option(choice, cx) {
            self.options(sheet, choice, cx)
        } else if narrow {
            self.compared_in_lines(sheet, choice, cx)
        } else {
            self.compared(sheet, choice, cx)
        };
        let all = div().child(question).child(options);
        self.about(sheet, "row", &choice.steps, all, cx)
    }

    /// The options one under another, each with what it is compared on. A press anywhere in one
    /// that has a link does what it says.
    fn options(&mut self, sheet: &Sheet<'_>, choice: &ChoiceView, cx: &Context<Self>) -> Div {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let mut all = div();
        for (at, option) in choice.options.iter().enumerate() {
            let says_ink = if option.picked {
                t.ink_body()
            } else {
                t.ink_muted()
            };
            let name = if option.picked {
                strong(t)
            } else {
                HighlightStyle {
                    color: Some(t.ink_body()),
                    font_weight: Some(FontWeight::MEDIUM),
                    ..HighlightStyle::default()
                }
            };
            let words = name_of(option, name).text(&option.says);
            let words = self.says(sheet, &format!("option:{at}"), Heard::Text, words, cx);
            let words = div()
                .flex_1()
                .min_w_0()
                .child(words)
                .children(self.values_of(sheet, choice, (at, option), cx));
            let link = format!("option:{at}");
            let does = sheet.row.press(&link).map(|press| press.does.clone());
            // The link takes its own press: the line would take it again.
            let link = self.link_word(sheet, &link, cx).map(|link| {
                div()
                    .id(sheet.id(&format!("link:{at}")))
                    .flex_none()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(link)
            });
            let line = letters(14., 21., says_ink, t)
                .id(sheet.id(&format!("line:{at}")))
                .w_full()
                .flex()
                .items_start()
                .gap(t.scaled(10.))
                .py(t.scaled(6.))
                .border_t_1()
                .border_color(t.border_subtle())
                .when_some(does, |line, does| {
                    line.cursor_pointer()
                        .hover(|line| line.text_color(t.ink_body()))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            // The end of a selection is no press.
                            if !view.has_selected_words() {
                                view.does(&does, window, cx);
                            }
                        }))
                })
                .child(div().pt(t.scaled(1.5)).child(radio(option.picked, t)));
            all = all.child(if narrow {
                line.child(
                    words.children(link.map(|link| div().flex().ml(t.scaled(-6.)).child(link))),
                )
            } else {
                line.child(words).children(link)
            });
        }
        all
    }

    /// What an option is compared on, each with its value.
    fn values_of(
        &self,
        sheet: &Sheet<'_>,
        choice: &ChoiceView,
        (at, option): (usize, &OptionView),
        cx: &Context<Self>,
    ) -> Option<Div> {
        let t = sheet.t;
        let names = widest(choice.compared_on.iter().map(String::as_str), 13., cx);
        let names = names.min(sheet.width * MOST_FOR_THE_NAMES);
        let values = choice.compared_on.iter().zip(&option.values).enumerate();
        let lines = values.map(|(nth, (criterion, value))| {
            let [criterion, value] = [criterion, value].map(|text| Flow::default().text(text));
            let name = format!("on:{nth}/{at}");
            let about = self.says(sheet, &format!("{name}/name"), Heard::Text, criterion, cx);
            div()
                .flex()
                .items_start()
                .gap(t.scaled(12.))
                .child(
                    div()
                        .flex_none()
                        .w(t.scaled(names))
                        .text_color(t.ink_muted())
                        .child(about),
                )
                .child(div().flex_1().min_w_0().child(self.says(
                    sheet,
                    &name,
                    Heard::Text,
                    value,
                    cx,
                )))
        });
        (!choice.compared_on.is_empty()).then(|| {
            letters(13., 19., t.ink_body(), t)
                .pt(t.scaled(3.))
                .children(lines)
        })
    }

    /// The options compared on the same things, side by side.
    fn compared(&mut self, sheet: &Sheet<'_>, choice: &ChoiceView, cx: &Context<Self>) -> Div {
        let t = sheet.t;
        let ground = on_the_card(t.tokens.tones.accent.bg, 0.7, t);
        let line = t.border_subtle();
        let cell = |picked: bool, first: bool| {
            div()
                .flex_1()
                .min_w_0()
                .px(t.scaled(ACROSS))
                .when(first, |cell| cell.pl_0())
                .when(picked, |cell| cell.bg(ground))
        };
        let has_links = has_links(sheet, choice);
        let last = choice.compared_on.len().saturating_sub(1);
        let mut heads = div().flex().child(cell(false, true));
        for (at, option) in choice.options.iter().enumerate() {
            heads = heads.child(
                cell(option.picked, false)
                    .py(t.scaled(6.))
                    .rounded_t(t.scaled(CORNER))
                    .flex()
                    .flex_col()
                    .justify_end()
                    .child(self.head_of(sheet, at, option, cx)),
            );
        }
        let mut all = letters(13.5, 20., t.ink_body(), t).child(heads);
        for (nth, criterion) in choice.compared_on.iter().enumerate() {
            let name = Flow::default().text(criterion);
            let name = self.says(sheet, &format!("on:{nth}"), Heard::Text, name, cx);
            let mut row = div().flex().child(
                cell(false, true)
                    .py(t.scaled(6.))
                    .border_t_1()
                    .border_color(line)
                    .text_color(t.ink_muted())
                    .child(name),
            );
            for (at, option) in choice.options.iter().enumerate() {
                let value = option.values.get(nth).map_or("", String::as_str);
                let value = Flow::default().text(value);
                let name = format!("on:{nth}/{at}");
                row = row.child(
                    cell(option.picked, false)
                        .py(t.scaled(6.))
                        .border_t_1()
                        .border_color(line)
                        .when(option.picked, |value| {
                            value
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.ink_primary())
                        })
                        .when(nth == last && !has_links, |value| {
                            value.rounded_b(t.scaled(CORNER))
                        })
                        .child(self.says(sheet, &name, Heard::Text, value, cx)),
                );
            }
            all = all.child(row);
        }
        if has_links {
            let mut links = div().flex().child(cell(false, true));
            for (at, option) in choice.options.iter().enumerate() {
                let link = self.link_word(sheet, &format!("option:{at}"), cx);
                links = links.child(
                    cell(option.picked, false)
                        .pt(t.scaled(2.))
                        .pb(t.scaled(7.))
                        .rounded_b(t.scaled(CORNER))
                        .child(div().flex().ml(t.scaled(-6.)).children(link)),
                );
            }
            all = all.child(links);
        }
        all
    }

    /// The name of an option over what it is compared on.
    fn head_of(
        &self,
        sheet: &Sheet<'_>,
        at: usize,
        option: &OptionView,
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let look = if option.picked {
            strong(t)
        } else {
            HighlightStyle::default()
        };
        let name = name_of(option, look);
        let name = self.says(sheet, &format!("option:{at}"), Heard::Text, name, cx);
        let says = (!option.says.is_empty()).then(|| {
            let says = Flow::default().text(&option.says);
            letters(12.5, 18., t.ink_muted(), t)
                .font_weight(FontWeight::NORMAL)
                .child(self.says(sheet, &format!("option:{at}/says"), Heard::Text, says, cx))
        });
        let sign = option.picked.then(|| {
            div()
                .flex_none()
                .pt(t.scaled(3.))
                .child(Icon::Check.draw(t, 14., t.tone_accent_fg()))
        });
        let name = div()
            .flex()
            .items_start()
            .gap(t.scaled(5.))
            .children(sign)
            .child(div().flex_1().min_w_0().child(name));
        div()
            .font_weight(FontWeight::MEDIUM)
            .text_color(t.ink_body())
            .child(name)
            .children(says)
    }

    /// The same without room for a column of names: what is compared goes over its values.
    fn compared_in_lines(
        &mut self,
        sheet: &Sheet<'_>,
        choice: &ChoiceView,
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let share = relative(1. / choice.options.len().max(1) as f32);
        let cell = |at: usize| {
            div()
                .w(share)
                .flex_none()
                .min_w_0()
                .pr(t.scaled(CLOSE))
                .when(at > 0, |cell| cell.pl(t.scaled(CLOSE)))
        };
        let mut heads = div().flex().items_end().pb(t.scaled(6.));
        for (at, option) in choice.options.iter().enumerate() {
            heads = heads.child(cell(at).child(self.head_of(sheet, at, option, cx)));
        }
        let mut all = letters(13., 19., t.ink_body(), t).child(heads);
        for (nth, criterion) in choice.compared_on.iter().enumerate() {
            let name = Flow::default().text(criterion);
            let name = letters(12.5, 19., t.ink_muted(), t)
                .pt(t.scaled(7.))
                .border_t_1()
                .border_color(t.border_subtle())
                .child(self.says(sheet, &format!("on:{nth}"), Heard::Text, name, cx));
            let mut values = div().flex().pt(t.scaled(2.)).pb(t.scaled(7.));
            for (at, option) in choice.options.iter().enumerate() {
                let value = option.values.get(nth).map_or("", String::as_str);
                let value = Flow::default().text(value);
                let name = format!("on:{nth}/{at}");
                values = values.child(
                    cell(at)
                        .when(option.picked, |value| {
                            value
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.ink_primary())
                        })
                        .child(self.says(sheet, &name, Heard::Text, value, cx)),
                );
            }
            all = all.child(name).child(values);
        }
        if !has_links(sheet, choice) {
            return all;
        }
        let mut links = div().flex();
        for at in 0..choice.options.len() {
            let link = self.link_word(sheet, &format!("option:{at}"), cx);
            links = links.child(cell(at).child(div().flex().ml(t.scaled(-6.)).children(link)));
        }
        all.child(links)
    }
}
