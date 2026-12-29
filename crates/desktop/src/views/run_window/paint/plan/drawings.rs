//! The drawing of a plan, by what it draws. The ones with a plane of their own are in
//! [`super::stages`], [`super::route`] and [`super::image`].

use gpui::{
    canvas, div, fill, point, prelude::*, px, relative, size, AnyElement, App, Bounds, Context,
    Div, FontWeight, Hsla, Pixels, Role, Window,
};
use yunta_domain::plan::card::{
    AmountChange, BranchView, LaneGapView, LaneView, ScreenCaseView, ScreenItemView, ScreenView,
    Share, StepRef, Tick, TreeResultView,
};
use yunta_domain::plan::picture::ScreenItemKind;

use super::super::super::plan::{Drawn, Screens};
use super::marks::{letters, strong, struck, widest, NUMBER};
use super::parts::{arrow, numbers_key};
use super::tables::{bar, cell};
use super::{lanes, Flow, Heard, RunWindowView, Sheet};
use crate::theme::DesktopTheme;

/// What a stretch of a strip has of its color: enough to tell it from the ground of the card.
const BAND: f32 = 0.2;

/// How tall a strip is: words of its own fit in it.
const BAND_TALL: f32 = 22.;

/// The results that stand side by side, each still as wide as the words of a step need.
const RESULTS_IN_A_ROW: usize = 4;

/// The least a column of amounts takes: the name over it, with its sample.
const AMOUNT: f32 = 52.;

/// Letters that stay beside a strip in a narrow card, in lines of a word or two.
const A_FEW_WORDS: usize = 24;

/// What the names beside the strips take at most of the card: the strips are what it draws.
const MOST_FOR_NAMES: f32 = 0.34;

/// The air after the last moment of a strip, where half of its name still fits.
const AFTER_A_STRIP: f32 = 6.;

/// The air between the screen as it is and as the plan leaves it.
const BETWEEN_SCREENS: f32 = 18.;

/// The air of a screen at each side, inside its frame.
const IN_A_SCREEN: f32 = 12.;

/// The air between two cells of a line of a table.
const BETWEEN_CELLS: f32 = 8.;

/// How tall the letters of a screen are.
const OF_A_SCREEN: f32 = 12.;

/// The air before an amount, which tells it from what is beside it.
const BESIDE_AN_AMOUNT: f32 = 12.;

/// The most that two columns of amounts take of a narrow card. The names of what they are of keep
/// the rest, which has to hold a long word.
const MOST_FOR_AMOUNTS: f32 = 220.;

/// Where the two amounts of a row go.
#[derive(Clone, Copy)]
enum AmountsGo<'h> {
    /// Each in its column, this wide.
    Beside(f32),
    /// Under what they are of, each with one of these names over it.
    Under(&'h [String]),
}

/// How thick the line of a drawing is that ties two things.
const TIE: f32 = 1.5;

/// A line of a drawing that ties two things: `across` or down.
fn tie(across: bool, t: &DesktopTheme) -> Div {
    let line = div().absolute().bg(t.border_default());
    if across {
        line.h(px(TIE))
    } else {
        line.w(px(TIE))
    }
}

/// How the lines of a screen are laid: what stands over the first of its rows reads as one panel,
/// and a button that starts it goes beside its name.
struct ScreenParts<'a> {
    first: Option<(usize, &'a ScreenItemView)>,
    panel: Vec<(usize, &'a ScreenItemView)>,
    rows: Vec<(usize, &'a ScreenItemView)>,
}

impl<'a> ScreenParts<'a> {
    fn of(items: &'a [ScreenItemView]) -> Self {
        let mut items: Vec<_> = items.iter().enumerate().collect();
        let starts = items.first();
        let button = starts.is_some_and(|(_, item)| item.is == ScreenItemKind::Button);
        let first = button.then(|| items.remove(0));
        let table = items.iter().position(|(_, item)| is_a_line(item));
        let rows = table.unwrap_or(items.len());
        let rows = items.split_off(rows);
        Self {
            first,
            panel: items,
            rows,
        }
    }
}

/// Whether it is a line of a table.
fn is_a_line(item: &&ScreenItemView) -> bool {
    item.is == ScreenItemKind::Row
}

/// The columns the lines of a table share, `room` wide in all: each as wide as its longest cell,
/// and where they do not fit the ones with the longest cells give in, down to their longest word.
/// An amount is one word, so it stays whole.
struct CellWidths {
    cells: Vec<f32>,
    /// Whether one of the lines has the step that brings it, which stands after its cells.
    steps: bool,
}

impl CellWidths {
    fn of(items: &[(usize, &ScreenItemView)], room: f32, cx: &App) -> Self {
        let rows = items.iter().map(|(_, item)| *item);
        let rows: Vec<_> = rows.filter(is_a_line).collect();
        let cells = rows.iter().map(|row| row.says.len()).max();
        let steps = rows.iter().any(|row| row.step.is_some());
        let needs = (0..cells.unwrap_or_default()).map(|at| {
            let texts = || rows.iter().filter_map(move |row| row.says.get(at));
            let words = texts().flat_map(|text| text.split_whitespace());
            let whole = texts().map(String::as_str);
            let [least, whole] = [
                widest(words, OF_A_SCREEN, cx),
                widest(whole, OF_A_SCREEN, cx),
            ];
            (least, whole)
        });
        let needs: Vec<_> = needs.collect();
        let step = if steps { NUMBER + BETWEEN_CELLS } else { 0. };
        let between = needs.len().saturating_sub(1) as f32 * BETWEEN_CELLS;
        Self {
            cells: shared_out(&needs, room - step - between),
            steps,
        }
    }
}

/// How `room` is shared out by the least and the whole each one needs: all of them grow alike from
/// their least until they are whole.
fn shared_out(needs: &[(f32, f32)], room: f32) -> Vec<f32> {
    let least: f32 = needs.iter().map(|(least, _)| least).sum();
    let mut left = (room - least).max(0.);
    let mut asks: Vec<f32> = needs.iter().map(|(least, whole)| whole - least).collect();
    asks.sort_by(f32::total_cmp);
    let mut more = f32::INFINITY;
    for (nth, ask) in asks.iter().enumerate() {
        let share = left / (asks.len() - nth) as f32;
        if *ask > share {
            more = share;
            break;
        }
        left -= ask;
    }
    let gets = |(least, whole): &(f32, f32)| whole.min(least + more);
    needs.iter().map(gets).collect()
}

impl RunWindowView {
    pub(super) fn drawing(
        &mut self,
        sheet: &Sheet<'_>,
        drawn: &Drawn,
        cx: &Context<Self>,
    ) -> AnyElement {
        match drawn {
            Drawn::Words { was, now } => self.words_of(sheet, was, now, cx),
            Drawn::Screens(screens) => self.screens(sheet, screens, cx),
            Drawn::Parts(parts) => self.parts_of(sheet, parts, cx).into_any_element(),
            Drawn::Stages {
                user,
                flows,
                stages,
                numbers,
            } => self.stages(sheet, (user, flows, stages), numbers.as_deref(), cx),
            Drawn::Lanes { ticks, lanes } => self.strips(sheet, ticks, lanes, cx),
            Drawn::Route(map) => self.route(sheet, map, cx),
            Drawn::Amounts { heads, rows, total } => self.amounts(sheet, heads, rows, total, cx),
            Drawn::Tree {
                goal,
                today,
                results,
            } => self.tree(sheet, goal, today.as_deref(), results, cx),
            Drawn::Fork {
                question,
                step,
                branches,
            } => self.fork(sheet, question, step.as_ref(), branches, cx),
            Drawn::Image { svg, says } => self.image(sheet, svg, says, cx),
        }
    }

    /// Words of a screen that change, as they are today and as they are after.
    fn words_of(&self, sheet: &Sheet<'_>, was: &str, now: &str, cx: &Context<Self>) -> AnyElement {
        let t = sheet.t;
        let word = || {
            div()
                .min_w_0()
                .flex()
                .items_center()
                .min_h(t.scaled(36.))
                .px(t.scaled(16.))
                .py(t.scaled(6.))
                .rounded(t.scaled(8.))
                .font_weight(FontWeight::SEMIBOLD)
        };
        let was = Flow::default().styled(
            was,
            gpui::HighlightStyle {
                font_weight: None,
                ..struck(t)
            },
        );
        let was = self.says(sheet, "was", Heard::Text, was, cx);
        let now = Flow::default().text(now);
        let now = self.says(sheet, "now", Heard::Text, now, cx);
        letters(14., 21., t.ink_muted(), t)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(t.scaled(14.))
            .child(
                word()
                    .border_1()
                    .border_color(t.border_default())
                    .child(was),
            )
            .child(arrow(false, 18., t.ink_muted(), t))
            .child(
                word()
                    .bg(t.control_primary_bg())
                    .text_color(t.control_primary_ink())
                    .child(now),
            )
            .into_any_element()
    }

    /// Moments along one line of time, a strip for each way: a long wait is an empty stretch. The
    /// names share a column. In a narrow card the ones of more than a few words go over their
    /// strips, which then take all the room.
    fn strips(
        &mut self,
        sheet: &Sheet<'_>,
        ticks: &[Tick],
        lanes: &[LaneView],
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let texts = || lanes.iter().flat_map(|lane| [&*lane.name, &*lane.says]);
        let over = narrow && texts().any(|text| text.chars().count() > A_FEW_WORDS);
        let (least, gap) = if narrow { (62., 10.) } else { (78., 14.) };
        let chips = lanes.iter().map(|lane| wide_as_chips(&lane.steps, cx));
        let names = chips.fold(widest(texts(), 13., cx), f32::max);
        let names = names.min(sheet.width * MOST_FOR_NAMES).max(least);
        let before = if over { 0. } else { names + gap };
        let room = sheet.width - before - AFTER_A_STRIP;
        let mut all = div().flex().flex_col().gap(t.scaled(6.));
        for (nth, lane) in lanes.iter().enumerate() {
            let scope = format!("lane:{nth}/");
            let name = Flow::default().text(&lane.name);
            let name = self.says(sheet, &format!("{scope}name"), Heard::Text, name, cx);
            let says = Flow::default().text(&lane.says);
            let says = self.with_steps(says, sheet, &scope, &lane.steps, cx);
            let says = self.says(sheet, &format!("{scope}says"), Heard::Text, says, cx);
            let told = letters(12.5, 17., t.ink_muted(), t)
                .child(
                    div()
                        .text_size(t.scaled(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.ink_primary())
                        .child(name),
                )
                .child(says);
            let strip = div().child(band(lane, t));
            let strip = match &lane.gap {
                None => strip,
                Some(gap) => {
                    let words = Flow::default().text(&gap.says);
                    let words = self.says(sheet, &format!("{scope}gap"), Heard::Text, words, cx);
                    over_or_under(strip, gap, words, room, t, cx)
                }
            };
            let row = if over {
                let row = div().flex().flex_col().gap(t.scaled(3.)).child(told);
                row.child(strip.pr(t.scaled(AFTER_A_STRIP)))
            } else {
                div()
                    .flex()
                    .items_center()
                    .gap(t.scaled(gap))
                    .min_h(t.scaled(38.))
                    .child(told.flex_none().w(t.scaled(names)))
                    .child(strip.flex_1().min_w_0().pr(t.scaled(AFTER_A_STRIP)))
            };
            all = all.child(self.about(sheet, &scope, &lane.steps, row, cx));
        }
        let (axis, under) = lanes::names_of_an_axis(sheet, ticks, room, cx);
        let axis = div()
            .pl(t.scaled(before))
            .pr(t.scaled(AFTER_A_STRIP))
            .child(
                letters(lanes::ON_THE_AXIS, lanes::LINE_OF_NAMES, t.ink_muted(), t)
                    .h(t.scaled(20. + under))
                    .mt(t.scaled(2.))
                    .pt(t.scaled(2.))
                    .border_t_1()
                    .border_color(t.border_subtle())
                    .child(div().relative().children(axis)),
            );
        all.child(axis).into_any_element()
    }

    /// A question nobody can answer yet, and what the plan does with each answer.
    fn fork(
        &mut self,
        sheet: &Sheet<'_>,
        question: &str,
        step: Option<&StepRef>,
        branches: &[BranchView],
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let steps = step.map(std::slice::from_ref).unwrap_or_default();
        let asks = Flow::default().text(question);
        let asks = self.with_steps(asks, sheet, "", steps, cx);
        let asks = self.says(sheet, "question", Heard::Text, asks, cx);
        let (inside, stub) = if narrow { (18., 12.) } else { (22., 16.) };
        let last = branches.len().saturating_sub(1);
        let mut rows = div().ml(t.scaled(6.)).pl(t.scaled(inside));
        for (nth, branch) in branches.iter().enumerate() {
            let answer = Flow::default().text(&branch.answer);
            let answer = self.says(sheet, &format!("answer:{nth}"), Heard::Text, answer, cx);
            let then = Flow::default().text(&branch.then);
            let then = self.says(sheet, &format!("then:{nth}"), Heard::Text, then, cx);
            let then = div()
                .flex_1()
                .min_w_0()
                .when(!branch.odd, |then| {
                    then.font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.ink_primary())
                })
                .child(then);
            let sign = arrow(false, 15., t.ink_muted(), t);
            let down = tie(false, t).top(px(-1.)).left(t.scaled(-inside));
            let row = div()
                .relative()
                .min_h(t.scaled(42.))
                .when(nth > 0, |row| {
                    row.border_t_1().border_color(t.border_subtle())
                })
                .when(branch.odd, |row| row.text_color(t.ink_muted()))
                .child(if nth == last {
                    down.h(relative(0.5))
                } else {
                    down.bottom_0()
                })
                .child(
                    tie(true, t)
                        .top(relative(0.5))
                        .left(t.scaled(-inside))
                        .w(t.scaled(stub)),
                );
            rows = rows.child(if narrow {
                row.flex()
                    .flex_col()
                    .justify_center()
                    .py(t.scaled(7.))
                    .child(answer)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(t.scaled(8.))
                            .child(sign)
                            .child(then),
                    )
            } else {
                row.flex()
                    .items_center()
                    .gap(t.scaled(12.))
                    .py(t.scaled(5.))
                    .child(div().flex_1().min_w_0().child(answer))
                    .child(sign)
                    .child(then)
            });
        }
        let all = letters(14., 21., t.ink_body(), t)
            .child(
                div()
                    .pb(t.scaled(4.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.ink_primary())
                    .child(asks),
            )
            .child(rows);
        self.about(sheet, "row", steps, all, cx)
    }

    /// Amounts as they are and as the plan leaves them, each pair with its two bars.
    fn amounts(
        &mut self,
        sheet: &Sheet<'_>,
        heads: &[String],
        rows: &[AmountChange],
        total: &AmountChange,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let amounts = rows.iter().chain([total]);
        let amounts = amounts.flat_map(|row| [&row.today, &row.after].map(String::as_str));
        let wide = widest(amounts, 13.5, cx).max(AMOUNT) + BESIDE_AN_AMOUNT;
        let go = if sheet.fold.is_narrow() && 2. * wide > MOST_FOR_AMOUNTS {
            AmountsGo::Under(heads)
        } else {
            AmountsGo::Beside(wide)
        };
        let names = heads.iter().zip(amount_inks(t)).enumerate();
        let names = names.map(|(at, (name, ink))| {
            let id = sheet.id(&format!("head:{at}"));
            let name = lanes::in_the_key(id, amount_sample(ink, t), name.clone().into(), t);
            let name = name.gap(t.scaled(5.)).whitespace_nowrap();
            match go {
                AmountsGo::Beside(wide) => value_cell(wide, t).child(name),
                // Each amount has its name over it. These are there to be heard.
                AmountsGo::Under(_) => {
                    div().child(name.w(px(1.)).h(px(1.)).overflow_hidden().opacity(0.))
                }
            }
        });
        let is_a_row = matches!(go, AmountsGo::Beside(_));
        let mut all = div().child(
            letters(12.5, 19., t.ink_muted(), t)
                .flex()
                .when(is_a_row, |row| row.pb(t.scaled(5.)).child(div().flex_1()))
                .children(names),
        );
        let last = rows.len();
        for (nth, row) in rows.iter().chain([total]).enumerate() {
            let is_total = nth == last;
            let shown = self.amount_change(sheet, nth, row, (go, is_total), cx);
            let shown = shown.when(is_total, |row| row.pb_0());
            all = all.child(self.about(sheet, &format!("row:{nth}/"), &row.steps, shown, cx));
        }
        all.into_any_element()
    }

    fn amount_change(
        &mut self,
        sheet: &Sheet<'_>,
        nth: usize,
        row: &AmountChange,
        (go, is_total): (AmountsGo<'_>, bool),
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let scope = format!("row:{nth}/");
        let what = Flow::default().text(&row.what);
        let what = self.with_steps(what, sheet, &scope, &row.steps, cx);
        let what = self.says(sheet, &format!("{scope}what"), Heard::Text, what, cx);
        let what = div()
            .when(is_total, |what| {
                what.font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
            })
            .child(what);
        let (was, is) = (row.today_bar.fraction(), row.after_bar.fraction());
        let [was_ink, is_ink] = amount_inks(t);
        let pair = (was > 0. || is > 0.).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(t.scaled(2.))
                .children(bar(was, 8., was_ink, t))
                .children(bar(is, 8., is_ink, t))
        });
        let name = if narrow {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(t.scaled(4.))
                .child(what)
                .children(pair)
        } else {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(t.scaled(14.))
                .child(cell(1.).child(what))
                .child(cell(1.5).children(pair))
        };
        let amount = |name: &str, says: &str| {
            let says = Flow::default().text(says);
            self.says(sheet, &format!("{scope}{name}"), Heard::Text, says, cx)
        };
        let today = div()
            .text_color(t.ink_muted())
            .child(amount("today", &row.today));
        let after = div()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.ink_primary())
            .child(amount("after", &row.after));
        let line = letters(13.5, 20., t.ink_body(), t)
            .flex()
            .py(t.scaled(9.))
            .border_t_1()
            .border_color(t.border_subtle());
        match go {
            AmountsGo::Beside(wide) => line
                .items_center()
                .child(name)
                .child(value_cell(wide, t).child(today))
                .child(value_cell(wide, t).child(after)),
            AmountsGo::Under(heads) => {
                let amounts = [today, after]
                    .into_iter()
                    .zip(heads.iter().zip([was_ink, is_ink]));
                let amounts = amounts.map(|(says, (head, ink))| {
                    let head = letters(12.5, 19., t.ink_muted(), t)
                        .flex()
                        .items_center()
                        .gap(t.scaled(5.))
                        .child(amount_sample(ink, t))
                        .child(head.clone());
                    cell(1.).child(head).child(says)
                });
                line.flex_col()
                    .gap(t.scaled(3.))
                    .child(div().flex().child(name))
                    .child(div().flex().gap(t.scaled(14.)).children(amounts))
            }
        }
    }

    /// A goal, what has to be true for it, and who does what to make it true.
    fn tree(
        &mut self,
        sheet: &Sheet<'_>,
        goal: &str,
        today: Option<&str>,
        results: &[TreeResultView],
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let in_a_row = !sheet.fold.is_narrow() && results.len() <= RESULTS_IN_A_ROW;
        let goal = Flow::default().styled(goal, strong(t));
        let goal = self.says(sheet, "goal", Heard::Text, goal, cx);
        let today = today.map(|today| {
            let today = Flow::default().text(today);
            letters(12.5, 19., t.ink_muted(), t).child(self.says(
                sheet,
                "today",
                Heard::Text,
                today,
                cx,
            ))
        });
        let goal = letters(14., 21., t.ink_body(), t)
            .flex()
            .flex_col()
            .when(in_a_row, Styled::items_center)
            .px(t.scaled(12.))
            .py(t.scaled(9.))
            .border_1()
            .border_color(t.data(1.))
            .rounded(t.scaled(8.))
            .child(goal)
            .children(today);
        let last = results.len().saturating_sub(1);
        let mut rows = div().flex();
        rows = if in_a_row {
            rows.gap(t.scaled(18.))
        } else {
            rows.flex_col()
                .gap(t.scaled(14.))
                .pt(t.scaled(14.))
                .pl(t.scaled(18.))
        };
        for (nth, result) in results.iter().enumerate() {
            let shown = self.tree_result(sheet, nth, result, in_a_row, cx);
            let place = div().relative().min_w_0();
            rows = rows.child(if !in_a_row {
                let down = tie(false, t).left(t.scaled(-18.)).top(t.scaled(-14.));
                place
                    .child(if nth == last {
                        down.h(t.scaled(36.))
                    } else {
                        down.bottom_0()
                    })
                    .child(
                        tie(true, t)
                            .top(t.scaled(22.))
                            .left(t.scaled(-18.))
                            .w(t.scaled(18.)),
                    )
                    .child(shown)
            } else {
                let across = tie(true, t).top(t.scaled(12.));
                let across = if nth == 0 {
                    across.left(relative(0.5))
                } else {
                    across.left(t.scaled(-9.))
                };
                place
                    .flex_1()
                    .pt(t.scaled(26.))
                    .child(tie(false, t).top_0().left(relative(0.5)).h(t.scaled(26.)))
                    .child(if nth == last {
                        across.right(relative(0.5))
                    } else {
                        across.right(t.scaled(-9.))
                    })
                    .child(shown)
            });
        }
        div().child(goal).child(rows).into_any_element()
    }

    fn tree_result(
        &mut self,
        sheet: &Sheet<'_>,
        nth: usize,
        result: &TreeResultView,
        in_a_row: bool,
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let scope = format!("result:{nth}/");
        let what = Flow::default().styled(&result.what, strong(t));
        let what = self.says(sheet, &format!("{scope}what"), Heard::Text, what, cx);
        let measure = Flow::default().text(&result.measure);
        let measure = self.says(sheet, &format!("{scope}measure"), Heard::Text, measure, cx);
        let mut actions = div().pt(t.scaled(4.));
        for (at, action) in result.actions.iter().enumerate() {
            let does = Flow::default().text(&action.what);
            let does = self.says(sheet, &format!("{scope}{at}"), Heard::Text, does, cx);
            let who = Flow::default().text(&action.who);
            let who = self.says(sheet, &format!("{scope}{at}/who"), Heard::Text, who, cx);
            let chip = self.chip(sheet, &format!("{scope}{at}/"), &action.step, cx);
            let row = letters(13.5, 20., t.ink_body(), t)
                .flex()
                .items_start()
                .gap(t.scaled(8.))
                .py(t.scaled(7.))
                .when(at > 0, |row| {
                    row.border_t_1().border_color(t.border_subtle())
                })
                .child(
                    div()
                        .flex_none()
                        .w(t.scaled(20.))
                        .pt(t.scaled(1.))
                        .flex()
                        .child(chip),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(does)
                        .child(letters(12.5, 19., t.ink_muted(), t).child(who)),
                );
            let name = format!("{scope}{at}");
            actions = actions.child(self.about(sheet, &name, [&action.step], row, cx));
        }
        div()
            .child(
                letters(13.5, 19., t.ink_body(), t)
                    .when(in_a_row, |what| what.min_h(t.scaled(62.)))
                    .px(t.scaled(10.))
                    .py(t.scaled(8.))
                    .rounded(t.scaled(8.))
                    .bg(t.control_active())
                    .child(what)
                    .child(letters(12.5, 19., t.ink_muted(), t).child(measure)),
            )
            .child(actions)
    }

    /// A screen of the product as it is today and as it is after, in the case the person chose to see.
    fn screens(&mut self, sheet: &Sheet<'_>, screens: &Screens, cx: &Context<Self>) -> AnyElement {
        let t = sheet.t;
        let head = |name: Div| {
            letters(12.5, 19., t.ink_muted(), t)
                .flex()
                .flex_wrap()
                .justify_between()
                .gap_x(t.scaled(12.))
                .pb(t.scaled(6.))
                .child(name)
        };
        let name_of = |at: usize| screens.heads.get(at).map_or("", String::as_str);
        let beside =
            !sheet.fold.is_narrow() && screens.today.is_some() && !screens.after.is_empty();
        let room = if beside {
            (sheet.width - BETWEEN_SCREENS) / 2.
        } else {
            sheet.width
        };
        let today = screens.today.as_ref().map(|screen| {
            let name = Flow::default().text(name_of(0));
            let name = self.says(sheet, "head:today", Heard::Text, name, cx);
            let screen = self.one_screen(sheet, "today", screen, room, cx);
            div().child(head(name)).child(screen)
        });
        let after = screens.after.get(screens.shows).map(|case| {
            let name = Flow::default().styled(name_of(1), strong(t));
            let name = self.says(sheet, "head:after", Heard::Text, name, cx);
            let screen = self.one_screen(sheet, "after", &case.screen, room, cx);
            let numbers = screens.numbers.as_ref();
            let numbers = numbers.map(|says| numbers_key(sheet, says));
            div().child(head(name).children(numbers)).child(screen)
        });
        let both = div().w_full().flex().gap(t.scaled(BETWEEN_SCREENS));
        let both = if beside { both } else { both.flex_col() };
        let side = |screen: Div| screen.flex_1().min_w_0().flex().flex_col();
        let both = both.children(today.map(side)).children(after.map(side));
        let choose = screens.choose.as_ref().map(|choose| {
            let choose = Flow::default().text(choose);
            let choose = self.says(sheet, "choose", Heard::Text, choose, cx);
            let mut cases = letters(12.5, 19., t.ink_muted(), t)
                .pt(t.scaled(10.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(t.scaled(6.))
                .gap_y(t.scaled(4.))
                .child(choose);
            for (nth, case) in screens.after.iter().enumerate() {
                cases = cases.children(self.case(sheet, nth, case, nth == screens.shows, cx));
            }
            cases
        });
        div().child(both).children(choose).into_any_element()
    }

    fn case(
        &mut self,
        sheet: &Sheet<'_>,
        nth: usize,
        case: &ScreenCaseView,
        shows: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let t = sheet.t;
        let (line, ink) = if shows {
            (t.data(1.), t.ink_primary())
        } else {
            (t.border_subtle(), t.ink_body())
        };
        let button = self.press(sheet, &format!("case:{nth}"), cx)?;
        Some(
            button
                .aria_toggled(shows.into())
                .max_w_full()
                .flex()
                .items_center()
                .min_h(t.scaled(26.))
                .px(t.scaled(9.))
                .py(t.scaled(2.))
                .border_1()
                .border_color(line)
                .rounded(t.scaled(7.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(ink)
                .hover(|button| button.bg(t.control_highlight()))
                .child(div().min_w_0().child(case.when.clone()))
                .into_any_element(),
        )
    }

    fn one_screen(
        &mut self,
        sheet: &Sheet<'_>,
        which: &str,
        screen: &ScreenView,
        room: f32,
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let ScreenParts { first, panel, rows } = ScreenParts::of(&screen.items);
        let columns = CellWidths::of(&rows, room - 2. * (IN_A_SCREEN + 1.), cx);
        let name = Flow::default().styled(&screen.name, strong(t));
        let name = self.says(sheet, &format!("{which}/name"), Heard::Text, name, cx);
        let is_new = panel.iter().any(|(_, item)| item.step.is_some());
        let mut shows = |held| self.screen_item(sheet, which, held, &columns, cx);
        let first = first.map(&mut shows);
        let panel: Vec<_> = panel.into_iter().map(&mut shows).collect();
        let rows: Vec<_> = rows.into_iter().map(&mut shows).collect();
        let panel = (!panel.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(t.scaled(7.))
                .my(t.scaled(8.))
                .when(is_new, |panel| {
                    panel
                        .p(t.scaled(10.))
                        .border_1()
                        .border_color(t.data(1.))
                        .rounded(t.scaled(7.))
                        .bg(t.surface_raised())
                })
                .children(panel)
        });
        letters(OF_A_SCREEN, 17., t.ink_body(), t)
            .flex_1()
            .px(t.scaled(IN_A_SCREEN))
            .py(t.scaled(11.))
            .border_1()
            .border_color(t.border_default())
            .rounded(t.scaled(8.))
            .bg(t.surface_subtle())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_x(t.scaled(8.))
                    .gap_y(t.scaled(4.))
                    .min_h(t.scaled(26.))
                    .text_size(t.scaled(13.))
                    .child(name)
                    .children(first),
            )
            .children(panel)
            .when(!rows.is_empty(), |screen| {
                screen.child(div().pt(t.scaled(8.)).children(rows))
            })
    }

    /// The cells of a line of a table, in the `columns` it shares with the others.
    fn cells(
        &self,
        sheet: &Sheet<'_>,
        scope: &str,
        item: &ScreenItemView,
        (columns, chip): (&CellWidths, Option<AnyElement>),
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let cells = columns.cells.iter().enumerate().map(|(at, wide)| {
            let says = item.says.get(at).map(|says| {
                let says = Flow::default().text(says);
                self.says(sheet, &format!("{scope}{at}"), Heard::Text, says, cx)
            });
            let cell = div().flex_basis(t.scaled(*wide)).flex_grow(1.).min_w_0();
            match at {
                0 => cell.children(says),
                1 => cell.text_color(t.ink_muted()).children(says),
                _ => cell.flex().justify_end().children(says),
            }
        });
        let step = (columns.steps).then(|| div().flex_none().w(t.scaled(NUMBER)).children(chip));
        div()
            .flex()
            .items_center()
            .gap(t.scaled(BETWEEN_CELLS))
            .py(t.scaled(5.))
            .border_t_1()
            .border_color(t.border_subtle())
            .children(cells)
            .children(step)
    }

    /// One thing of a screen. It does nothing here: it is what the screen would show.
    fn screen_item(
        &mut self,
        sheet: &Sheet<'_>,
        which: &str,
        (nth, item): (usize, &ScreenItemView),
        columns: &CellWidths,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let scope = format!("{which}:{nth}/");
        let chip = (item.step.as_ref()).map(|step| self.chip(sheet, &scope, step, cx));
        let says = || {
            let says = Flow::default().text(&item.says.join(" "));
            let says = self.says(sheet, &scope, Heard::Text, says, cx);
            div().min_w_0().child(says)
        };
        let line = div().flex().items_center().gap(t.scaled(6.));
        let shown = match item.is {
            ScreenItemKind::Row => {
                let row = self.cells(sheet, &scope, item, (columns, chip), cx);
                return self.about(sheet, &scope, &item.step, row, cx);
            }
            ScreenItemKind::Field => line.child(
                says()
                    .px(t.scaled(7.))
                    .py(t.scaled(1.))
                    .border_1()
                    .border_color(t.border_default())
                    .rounded(t.scaled(5.))
                    .bg(t.surface_raised()),
            ),
            ScreenItemKind::Button => line
                .min_h(t.scaled(26.))
                .px(t.scaled(9.))
                .py(t.scaled(2.))
                .border_1()
                .border_color(if chip.is_some() {
                    t.data(1.)
                } else {
                    t.border_default()
                })
                .rounded(t.scaled(6.))
                .bg(t.surface_raised())
                .text_size(t.scaled(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.ink_primary())
                .child(says()),
            ScreenItemKind::Link => line.child(
                says()
                    .font_weight(FontWeight::MEDIUM)
                    .underline()
                    .text_color(t.tone_accent_fg()),
            ),
            ScreenItemKind::Text => line.child(says()),
        };
        // A button is as wide as its words.
        let shown = div()
            .max_w_full()
            .flex()
            .child(shown.min_w_0().children(chip));
        self.about(sheet, &scope, &item.step, shown, cx)
    }
}

/// The inks of an amount as it is and as the plan leaves it.
fn amount_inks(t: &DesktopTheme) -> [Hsla; 2] {
    [t.data_faint(), t.data(1.)]
}

/// What tells by its ink which bar is of which amount.
fn amount_sample(ink: Hsla, t: &DesktopTheme) -> Div {
    div()
        .flex_none()
        .w(t.scaled(14.))
        .h(t.scaled(8.))
        .rounded(t.scaled(3.))
        .bg(ink)
}

/// An amount, at the end of its column, which is `wide`.
fn value_cell(wide: f32, t: &DesktopTheme) -> Div {
    div().flex_none().w(t.scaled(wide)).flex().justify_end()
}

/// `strip` with the words of its empty stretch: over it, or under it where it is thinner than they
/// are. The whole line is `room` wide.
fn over_or_under(
    strip: Div,
    gap: &LaneGapView,
    words: Div,
    room: f32,
    t: &DesktopTheme,
    cx: &App,
) -> Div {
    let (from, to) = (gap.from.fraction() * room, gap.to.fraction() * room);
    let wide = widest([&*gap.says], 12., cx);
    let words = letters(12., 17., t.ink_body(), t).child(words);
    if wide <= to - from {
        let words = words
            .absolute()
            .top_0()
            .h(t.scaled(BAND_TALL))
            .left(t.scaled(from))
            .w(t.scaled(to - from))
            .flex()
            .items_center()
            .justify_center();
        return strip.relative().child(words);
    }
    let from = lanes::starts_at((from + to) / 2., wide, room);
    strip.child(words.pl(t.scaled(from)))
}

/// What the numbers of `steps` take in a line of their own.
fn wide_as_chips(steps: &[StepRef], cx: &App) -> f32 {
    let numbers = steps.iter().map(|step| step.number.to_string());
    let numbers = numbers.map(|number| widest([&*number], 11.5, cx).max(10.) + 8. + 3.);
    if steps.is_empty() {
        0.
    } else {
        widest(["steps "], 12.5, cx) + 5. + numbers.sum::<f32>()
    }
}

/// A share of the whole line, as a share of the strip that ends at `end`.
fn within(at: Share, end: Share) -> f32 {
    if end == Share(0) {
        0.
    } else {
        at.fraction() / end.fraction()
    }
}

/// How long one way takes, with a line at each moment something happens in it.
fn band(lane: &LaneView, t: &DesktopTheme) -> Div {
    let moments: Vec<_> = (lane.at.iter()).map(|at| within(*at, lane.end)).collect();
    let (ground, ink): (Hsla, Hsla) = if lane.after {
        (t.data(BAND), t.data(1.))
    } else {
        (t.border_strong().opacity(BAND), t.data_faint())
    };
    let zoom = t.zoom;
    let paints = move |bounds: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
        let thick = px(2. * zoom);
        let across = bounds.size.width - thick;
        for at in &moments {
            // The first and the last one stay inside.
            let from = point(bounds.left() + across * *at, bounds.top());
            let line = Bounds::new(from, size(thick, bounds.size.height));
            window.paint_quad(fill(line, ink));
        }
    };
    div()
        .relative()
        .w(relative(lane.end.fraction()))
        .min_w(t.scaled(4.))
        .h(t.scaled(BAND_TALL))
        .rounded(t.scaled(3.))
        .bg(ground)
        .child(canvas(|_, _, _| (), paints).absolute().size_full())
}

/// A drawing that is told and not shown.
pub(super) fn told(sheet: &Sheet<'_>, says: &str) -> AnyElement {
    let t = sheet.t;
    letters(13.5, 20., t.ink_body(), t)
        .id(sheet.id("told"))
        .role(Role::Label)
        .aria_label(says.to_string())
        .child(says.to_string())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(is: ScreenItemKind) -> ScreenItemView {
        ScreenItemView {
            is,
            says: Vec::new(),
            step: None,
        }
    }

    fn places(items: &[(usize, &ScreenItemView)]) -> Vec<usize> {
        items.iter().map(|(nth, _)| *nth).collect()
    }

    #[test]
    fn the_longest_cell_of_a_table_is_the_one_that_gives_in() {
        // A number, a day, an amount in one word and a sentence.
        let needs = [(24., 48.), (18., 40.), (72., 72.), (50., 110.)];
        assert_eq!(shared_out(&needs, 400.), [48., 40., 72., 110.]);
        assert_eq!(shared_out(&needs, 240.), [48., 40., 72., 80.]);
        assert_eq!(shared_out(&needs, 194.), [34., 28., 72., 60.]);
        assert_eq!(shared_out(&needs, 100.), [24., 18., 72., 50.]);
        assert_eq!(shared_out(&[], 100.), [0.; 0]);
    }

    #[test]
    fn what_stands_over_the_rows_of_a_screen_is_one_panel() {
        use ScreenItemKind::{Button, Field, Row, Text};
        let items = [Button, Field, Text, Row, Text].map(item);
        let parts = ScreenParts::of(&items);
        assert_eq!(parts.first.map(|(nth, _)| nth), Some(0));
        assert_eq!(places(&parts.panel), [1, 2]);
        assert_eq!(places(&parts.rows), [3, 4]);

        let items = [Text, Button].map(item);
        let parts = ScreenParts::of(&items);
        assert!(
            parts.first.is_none(),
            "a button that does not start it stays in its place"
        );
        assert_eq!(places(&parts.panel), [0, 1]);
        assert!(parts.rows.is_empty());
    }
}
