//! What stands in rows: what moved, the facts, what to look at first, what is different after, what
//! could go wrong, what is left out, and amounts with their bars.
//!
//! With room, a table has its columns and the names of them once. Without it each cell goes under
//! the one before it, with the name of its column over it: the row of names stays to be heard.

use gpui::{div, prelude::*, px, relative, AnyElement, Context, Div, FontWeight, Hsla};
use yunta_domain::plan::card::{
    AmountBar, DiffersRow, FirstRow, LimitRow, MoneyView, OutcomeRow, OutcomeStands, PlanFact,
    PlanTarget, RiskRow, SinceRow, UndoSays,
};

use super::super::super::plan::Columns;
use super::lanes::SOFT;
use super::marks::{letters, quiet, strong, struck, undo_ink, undo_sign};
use super::{Flow, Heard, RunWindowView, Sheet};
use crate::theme::DesktopTheme;
use crate::views::components::Icon;

/// The longest line of a row that is read as a sentence: a little more than prose, since the row
/// starts with what it is about.
const LONGEST_ROW: f32 = 636.;

/// The air between two columns of a table.
const BETWEEN: f32 = 16.;

/// Shorter than this a bar is hard to see.
const SHORTEST: f32 = 3.;

/// The shares of a table for its three columns.
fn columns_of(columns: Columns) -> [f32; 3] {
    match columns {
        // What it is today takes fewer words than what it is after.
        Columns::Outcomes => [1.255, 1., 1.255],
        Columns::Risks => [1.; 3],
    }
}

/// One cell of a row, `share` of the row wide.
pub(super) fn cell(share: f32) -> Div {
    div().flex_basis(relative(0.)).flex_grow(share).min_w_0()
}

/// `says` under the name of its column, which is for the eye: who hears the card heard the row of
/// names.
fn under_its_head(heads: &[String], at: usize, says: Div, t: &DesktopTheme) -> Div {
    let head = heads.get(at).map(|name| {
        letters(12., 17., t.ink_muted(), t)
            .font_weight(FontWeight::NORMAL)
            .child(name.clone())
    });
    div().children(head).child(says)
}

/// A bar that takes `share` of its room, no shorter than a person can see. Nothing for nothing.
pub(super) fn bar(share: f32, tall: f32, ink: Hsla, t: &DesktopTheme) -> Option<Div> {
    (share > 0.).then(|| {
        div()
            .w(relative(share))
            .min_w(t.scaled(SHORTEST))
            .h(t.scaled(tall))
            .rounded_r(t.scaled(4.))
            .bg(ink)
    })
}

impl RunWindowView {
    /// What the round before moved, in a line. A press goes to where it is in the card.
    pub(super) fn since(
        &mut self,
        sheet: &Sheet<'_>,
        row: &SinceRow,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let press = self.press(sheet, "to", cx);
        let heard = if press.is_some() {
            Heard::ByItsControl
        } else {
            Heard::Text
        };
        let group = sheet.id("to");
        let what = self.says(sheet, "what", heard, Flow::default().text(&row.what), cx);
        let says = self.says(sheet, "says", heard, Flow::default().text(&row.says), cx);
        let line = letters(13.5, 21., t.ink_body(), t)
            .w_full()
            .py(t.scaled(if narrow { 5. } else { 3. }))
            .when(!narrow, |line| line.flex().gap(t.scaled(10.)))
            .child(
                div()
                    .flex_none()
                    .min_w(t.scaled(112.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.tone_accent_fg())
                    .child(what),
            )
            .child(
                div()
                    .id(sheet.id("says"))
                    .flex_1()
                    .min_w_0()
                    .group_hover(group.clone(), Styled::underline)
                    .child(says),
            );
        match press {
            Some(press) => press
                .group(group)
                .w_full()
                .rounded(t.scaled(4.))
                .child(line)
                .into_any_element(),
            None => line.into_any_element(),
        }
    }

    /// What came out other than the plan said, with where to see it.
    pub(super) fn differs(
        &mut self,
        sheet: &Sheet<'_>,
        row: &DiffersRow,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let what = Flow::default().styled(&row.what, strong(t));
        let what = self.says(sheet, "what", Heard::Text, what, cx);
        let why = Flow::default().text(&row.why);
        let why = match self.link_word(sheet, "link", cx) {
            Some(link) => why.thing(px(0.), link),
            None => why,
        };
        let line = letters(13.5, 21., t.ink_body(), t)
            .max_w(t.scaled(LONGEST_ROW))
            .py(t.scaled(3.))
            .child(what)
            .child(self.says(sheet, "why", Heard::Text, why, cx));
        self.about(sheet, "row", &row.step, line, cx)
    }

    /// What it takes, what it costs, what it touches and how far it goes back.
    pub(super) fn facts(
        &mut self,
        sheet: &Sheet<'_>,
        facts: &[PlanFact],
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let line = t.border_subtle();
        let all = div().w_full().border_t_1().border_color(line);
        let mut all = if narrow {
            all.pt(t.scaled(4.))
        } else {
            all.pt(t.scaled(13.)).flex().gap(t.scaled(18.))
        };
        for (at, fact) in facts.iter().enumerate() {
            let name = Flow::default().text(&fact.name);
            let name = name.changed(fact.changed, sheet, &at.to_string());
            let name = self.says(sheet, &format!("fact:{at}"), Heard::Text, name, cx);
            let sign = fact.undo.map(|undo| undo_sign(undo, 13., t));
            let name = letters(12.5, 21., t.ink_muted(), t)
                .flex()
                .items_center()
                .gap(t.scaled(5.))
                .children(sign)
                .child(name);
            let opens = self.press(sheet, &format!("fact:{at}"), cx);
            let heard = if opens.is_some() {
                Heard::ByItsControl
            } else {
                Heard::Text
            };
            let value = Flow::default().text(&fact.value);
            let value = self.says(sheet, &format!("value:{at}"), heard, value, cx);
            let value = match opens {
                Some(opens) => div().flex().child(
                    opens
                        .min_w_0()
                        .rounded(t.scaled(4.))
                        .underline()
                        .text_decoration_color(t.border_default())
                        .hover(|opens| opens.text_decoration_color(t.ink_primary()))
                        .child(value),
                ),
                None => div().child(value),
            };
            let value = value
                .text_size(t.scaled(14.5))
                .line_height(t.scaled(21.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.ink_primary());
            let small = fact.small.as_ref().map(|small| {
                let small = Flow::default().text(small);
                letters(12.5, if narrow { 18. } else { 17. }, t.ink_muted(), t)
                    .max_w_full()
                    .child(self.says(sheet, &format!("small:{at}"), Heard::Text, small, cx))
            });
            all = all.child(if narrow {
                div()
                    .flex()
                    .gap(t.scaled(10.))
                    .py(t.scaled(6.))
                    .when(at > 0, |row| row.border_t_1().border_color(line))
                    .child(name.flex_none().self_start().min_w(t.scaled(78.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_baseline()
                            .gap_x(t.scaled(8.))
                            .child(value)
                            .children(small),
                    )
            } else {
                cell(1.).child(name).child(value).children(small)
            });
        }
        all.into_any_element()
    }

    /// What a person looks at before they answer.
    pub(super) fn look_first(
        &mut self,
        sheet: &Sheet<'_>,
        row: &FirstRow,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let what = Flow::default().styled(&row.what, strong(t));
        let what = what.changed(row.changed, sheet, "what");
        let links = 0..row.links.len();
        let why = links.fold(Flow::default().text(&row.why), |why, nth| {
            match self.link_word(sheet, &format!("link:{nth}"), cx) {
                Some(link) => why.thing(px(0.), link),
                None => why,
            }
        });
        letters(14., 21., t.ink_body(), t)
            .max_w(t.scaled(LONGEST_ROW))
            .pl(t.scaled(22.))
            .child(self.says(sheet, "what", Heard::Text, what, cx))
            .child(self.says(sheet, "why", Heard::Text, why, cx))
            .into_any_element()
    }

    /// The names of the columns, once for the table.
    pub(super) fn columns(
        &self,
        sheet: &Sheet<'_>,
        heads: &[String],
        columns: Columns,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let names = heads.iter().zip(columns_of(columns)).enumerate();
        let names = names.map(|(at, (name, share))| {
            let name = Flow::default().text(name);
            cell(share)
                .pr(t.scaled(if at < 2 { BETWEEN } else { 0. }))
                .child(self.says(sheet, &format!("head:{at}"), Heard::Text, name, cx))
        });
        let row = letters(12.5, 19., t.ink_muted(), t).flex().children(names);
        if sheet.fold.is_narrow() {
            // Each cell has its name over it. The row is there to be heard.
            return row
                .h(px(1.))
                .overflow_hidden()
                .opacity(0.)
                .into_any_element();
        }
        row.pb(t.scaled(5.)).into_any_element()
    }

    /// A thing the plan makes different, as it is today and as it is after, with how it is checked.
    pub(super) fn outcome(
        &mut self,
        sheet: &Sheet<'_>,
        row: &OutcomeRow,
        heads: &[String],
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let what = Flow::default().text(&row.what);
        let what = self.says(sheet, "what", Heard::Text, what, cx);
        let today = Flow::default().styled(&row.today, quiet(t));
        let today = self.says(sheet, "today", Heard::Text, today, cx);
        // What did not come is the value of after: what it is about and how it is today still hold.
        let after = if row.stands == OutcomeStands::Dropped {
            Flow::default().styled(&row.after.text, struck(t))
        } else {
            Flow::default().worded(&row.after, sheet, "after")
        };
        let after = if row.worse { after.worse(sheet) } else { after };
        let after = div()
            .text_color(t.ink_primary())
            .font_weight(FontWeight::SEMIBOLD)
            .child(self.says(sheet, "after", Heard::Text, after, cx));
        let checked = self.checked(sheet, row, cx);
        let line = letters(14., 21., t.ink_body(), t).w_full();
        if narrow {
            let pair = div()
                .flex()
                .gap(t.scaled(14.))
                .child(cell(1.).child(under_its_head(heads, 1, today, t)))
                .child(cell(1.).child(under_its_head(heads, 2, after, t)));
            return line
                .flex()
                .flex_col()
                .gap(t.scaled(3.))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.ink_primary())
                        .child(what),
                )
                .child(pair)
                .child(checked)
                .into_any_element();
        }
        let [first, second, third] = columns_of(Columns::Outcomes);
        line.flex()
            .child(cell(first).pr(t.scaled(BETWEEN)).child(what).child(checked))
            .child(cell(second).pr(t.scaled(BETWEEN)).child(today))
            .child(cell(third).child(after))
            .into_any_element()
    }

    /// How it is checked, or what came of it. The words say it: the sign only finds it sooner.
    fn checked(&mut self, sheet: &Sheet<'_>, row: &OutcomeRow, cx: &Context<Self>) -> AnyElement {
        let t = sheet.t;
        let (sign, ink) = match row.stands {
            OutcomeStands::Holds => (
                Some(Icon::Check.draw(t, 13., t.tone_success_fg())),
                t.ink_muted(),
            ),
            OutcomeStands::Fails => (
                Some(Icon::Close.draw(t, 13., t.tone_danger_fg())),
                t.tone_danger_fg(),
            ),
            OutcomeStands::Open | OutcomeStands::Dropped => (None, t.ink_muted()),
        };
        let opens = self.press(sheet, "checked", cx);
        let heard = if opens.is_some() {
            Heard::ByItsControl
        } else {
            Heard::Text
        };
        let words = Flow::default().text(&row.checked);
        let words = self.says(sheet, "checked", heard, words, cx);
        let line = letters(12.5, 18., ink, t)
            .min_h(t.scaled(20.))
            .pt(t.scaled(1.))
            .flex()
            .items_start()
            .gap(t.scaled(5.))
            .children(sign.map(|sign| div().flex_none().pt(t.scaled(2.5)).child(sign)))
            .child(div().min_w_0().child(words));
        match opens {
            Some(opens) => div()
                .flex()
                .child(
                    opens
                        .min_w_0()
                        .rounded(t.scaled(4.))
                        .hover(Styled::underline)
                        .child(line),
                )
                .into_any_element(),
            None => line.into_any_element(),
        }
    }

    /// What could go wrong, how it would show and what is done then.
    pub(super) fn risk(
        &mut self,
        sheet: &Sheet<'_>,
        row: &RiskRow,
        heads: &[String],
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let what = Flow::default().styled(&row.what, strong(t));
        let what = self.with_steps(what, sheet, "", &row.steps, cx);
        let what = what.changed(row.changed, sheet, "what");
        let what = self.says(sheet, "what", Heard::Text, what, cx);
        let shows = Flow::default().text(&row.shows);
        let shows = self.says(sheet, "shows", Heard::Text, shows, cx);
        let then = Flow::default().text(&row.then);
        let then = self.says(sheet, "then", Heard::Text, then, cx);
        let line = letters(13.5, 20., t.ink_body(), t).w_full();
        let line = if narrow {
            line.flex()
                .flex_col()
                .gap(t.scaled(5.))
                .child(what)
                .child(under_its_head(heads, 1, shows, t))
                .child(under_its_head(heads, 2, then, t))
        } else {
            let [first, second, third] = columns_of(Columns::Risks);
            line.flex()
                .child(cell(first).pr(t.scaled(BETWEEN)).child(what))
                .child(cell(second).pr(t.scaled(BETWEEN)).child(shows))
                .child(cell(third).child(then))
        };
        self.about(sheet, "row", &row.steps, line, cx)
    }

    /// Something the plan leaves as it is, leaves out, or nobody checked.
    pub(super) fn limit_of(
        &mut self,
        sheet: &Sheet<'_>,
        name: Option<&str>,
        row: &LimitRow,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let what = row.what.iter();
        let words = what.fold(Flow::default(), |words, what| words.styled(what, strong(t)));
        let words = if row.unprotected {
            words.leaves_a_risk(sheet)
        } else {
            words
        };
        let words = words.text(&row.says);
        let words = self.with_steps(words, sheet, "", row.step.as_slice(), cx);
        let words = words.changed(row.changed, sheet, "what");
        let words = self.says(sheet, "says", Heard::Text, words, cx);
        let is_a_note =
            (row.link.as_ref()).is_some_and(|link| matches!(link.to, PlanTarget::Note { .. }));
        let link = if is_a_note {
            self.note_link(sheet, "link", true, cx)
        } else {
            self.link_word(sheet, "link", cx)
        };
        let says = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_start()
            .gap(t.scaled(10.))
            .child(div().flex_1().min_w_0().child(words))
            .children(link);
        let name = name.map(|name| {
            let name = Flow::default().text(name);
            letters(13.5, 21., t.ink_primary(), t)
                .font_weight(FontWeight::SEMIBOLD)
                .child(self.says(sheet, "name", Heard::Text, name, cx))
        });
        let line = letters(14., 21., t.ink_body(), t);
        let line = if narrow {
            line.flex()
                .flex_col()
                .gap(t.scaled(4.))
                .children(name)
                .child(says.w_full())
        } else {
            line.flex()
                .gap(t.scaled(14.))
                .child(div().flex_none().w(t.scaled(118.)).children(name))
                .child(says)
        };
        self.about(sheet, "row", &row.step, line, cx)
    }

    /// Where the money of a plan goes, and what is left of its limit.
    pub(super) fn money(
        &mut self,
        sheet: &Sheet<'_>,
        money: &MoneyView,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let title = Flow::default().text(&money.title);
        let title = letters(13.5, 20., t.ink_body(), t)
            .font_weight(FontWeight::MEDIUM)
            .pb(t.scaled(10.))
            .child(self.says(sheet, "title", Heard::Heading(4), title, cx));
        let cap = money.cap.as_ref().map(|cap| {
            let used = div()
                .w(relative(cap.used.fraction()))
                .min_w(t.scaled(SHORTEST))
                .h_full()
                .border_r_2()
                .border_color(t.surface_base())
                .bg(t.data(1.));
            let says = Flow::default().text(&cap.says);
            div()
                .pb(t.scaled(12.))
                .child(
                    div()
                        .w_full()
                        .h(t.scaled(10.))
                        .rounded(t.scaled(4.))
                        .overflow_hidden()
                        .bg(t.data(SOFT))
                        .child(used.rounded_l(t.scaled(4.))),
                )
                .child(
                    letters(12.5, 19., t.ink_muted(), t)
                        .pt(t.scaled(4.))
                        .flex()
                        .justify_end()
                        .child(self.says(sheet, "cap", Heard::Text, says, cx)),
                )
        });
        let mut rows = div();
        for (at, row) in money.rows.iter().enumerate() {
            let amount = self.amount(sheet, &format!("row:{at}/"), row, cx);
            rows = rows.child(
                div()
                    .when(at > 0, |row| {
                        row.border_t_1().border_color(t.border_subtle())
                    })
                    .child(amount),
            );
        }
        let note = money.note.as_ref().map(|note| {
            let note = Flow::default().text(note);
            letters(13., 20., t.ink_muted(), t)
                .pt(t.scaled(9.))
                .child(self.says(sheet, "note", Heard::Text, note, cx))
        });
        div()
            .child(title)
            .children(cap)
            .child(rows)
            .children(note)
            .into_any_element()
    }

    /// An amount with its bar. `scope` names the part of the row it is.
    pub(super) fn amount(
        &mut self,
        sheet: &Sheet<'_>,
        scope: &str,
        row: &AmountBar,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let what = Flow::default().text(&row.what);
        let what = self.with_steps(what, sheet, scope, &row.steps, cx);
        let what = self.says(sheet, &format!("{scope}what"), Heard::Text, what, cx);
        let amount = Flow::default().text(&row.amount);
        let amount = self.says(sheet, &format!("{scope}amount"), Heard::Text, amount, cx);
        let (first, second, least, gap) = if narrow {
            (1.9, 0.8, 56., 10.)
        } else {
            (1.1, 1., 64., 14.)
        };
        let line = letters(13.5, 20., t.ink_body(), t)
            .w_full()
            .min_h(t.scaled(30.))
            .when(narrow, |line| line.py(t.scaled(4.)))
            .flex()
            .items_center()
            .gap(t.scaled(gap))
            .child(cell(first).child(what))
            .child(cell(second).children(bar(row.bar.fraction(), 10., t.data(1.), t)))
            .child(
                div()
                    .flex_none()
                    .min_w(t.scaled(least))
                    .flex()
                    .justify_end()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(amount),
            );
        self.about(sheet, scope, &row.steps, line, cx)
    }

    /// What is known of a step in a few words each, and how far it goes back.
    pub(super) fn tags(
        &self,
        sheet: &Sheet<'_>,
        says: &[String],
        undo: &UndoSays,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let words = says.iter().enumerate().map(|(at, says)| {
            let says = Flow::default().text(says);
            self.says(sheet, &format!("tag:{at}"), Heard::Text, says, cx)
        });
        let undo_words = Flow::default().text(&undo.says);
        let undo_words = self.says(sheet, "undo", Heard::Text, undo_words, cx);
        letters(13., 20., t.ink_muted(), t)
            .flex()
            .flex_wrap()
            .gap_x(t.scaled(14.))
            .gap_y(t.scaled(4.))
            .children(words)
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(t.scaled(5.))
                    .text_color(undo_ink(undo.undo, t))
                    .child(undo_sign(undo.undo, 13., t))
                    .child(undo_words),
            )
            .into_any_element()
    }
}
