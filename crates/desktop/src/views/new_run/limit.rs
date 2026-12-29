//! What a run may use: the two amounts a person writes, what the last runs of the workflow used on
//! one line with the limit, and the plans that are nearly used.

use gpui::{
    canvas, div, point, prelude::*, px, relative, AnyElement, BoxShadow, Context, Div, Focusable,
    FontWeight, Hsla, Pixels, Role, SharedString, TextAlign,
};
use yunta_domain::id::Timestamp;
use yunta_domain::spend::Measure;
use yunta_render::new_run::{Field, LimitField, LowPlan, LowPlans, NewRun, PastRuns, IT_RESETS};

use super::page::words;
use super::pickers::Rows;
use super::{control_of, NewRunView};
use crate::theme::DesktopTheme;
use crate::views::components::Icon;
use crate::views::picker::setting_row;
use crate::views::usage_meter::share;
use crate::views::when::when;

/// The width of an amount: a number of tokens written out fits.
const AMOUNT_WIDTH: f32 = 132.;

/// What stands past the last thing drawn, so a mark at the end has room for its name.
const ROOM: f64 = 1.1;

/// The part of the axis under which two dots are too close for a label each.
const APART: f32 = 0.25;

/// As many amounts as their labels fit under the axis. Of more, it names the two ends.
const NAMED: usize = 3;

/// The axis, with a row of words above it and one below.
const AXIS_HEIGHT: f32 = 58.;
/// The row of words is this tall, and its letters are the small ones of a panel.
const LABEL_LINE: f32 = 16.;
/// Where the line of the axis runs: under the name of the limit and its mark.
const AXIS_LINE: f32 = 28.;
/// Large enough to tell one dot of three apart.
const DOT: f32 = 11.;
/// A ring of the surface keeps two close dots apart.
const DOT_RING: f32 = 1.5;
/// The mark of the limit goes past the dots over and under the line.
const MARK_HEIGHT: f32 = 23.;
/// As wide as the mark of a limit on a meter.
const MARK_WIDTH: f32 = 2.;
const LABEL_TOP: f32 = 41.;

/// The unit of an amount of tokens, which the last one of a label says for all of them.
const UNIT: &str = " tokens";

/// Words at a place of the axis, from 0 to 1.
#[derive(Debug, Clone, PartialEq)]
struct Label {
    at: f32,
    says: String,
}

impl NewRunView {
    pub(super) fn limit(
        &mut self,
        run: &NewRun,
        rows: &mut Rows,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) {
        let Some(limit) = run.limit_picker() else {
            return;
        };
        for field in &limit.fields {
            self.limit_field(field, rows, t, cx);
        }
        if let Some(past) = &limit.past {
            rows.push(past_runs(past, t));
        }
    }

    fn limit_field(
        &mut self,
        view: &LimitField,
        rows: &mut Rows,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) {
        let field = Field::Limit(view.measure);
        let Some(input) = self.text_of(&field).cloned() else {
            return;
        };
        let id = control_of(&field);
        rows.stop(&id, &input.focus_handle(cx), false);
        let selector = id.to_string();
        let amount = div()
            .debug_selector(move || selector.clone())
            .w(t.scaled(AMOUNT_WIDTH))
            .flex_shrink_0()
            .child(input);
        let set_by = view.set_by.as_deref().filter(|_| view.words.is_none());
        rows.push(setting_row(
            view.label,
            amount,
            set_by.unwrap_or_default(),
            t,
        ));
        if let Some(said) = &view.words {
            rows.push(refused(view.measure, said, t));
        }
    }
}

/// What the daemon says of an amount it refuses.
fn refused(measure: Measure, said: &str, t: &DesktopTheme) -> AnyElement {
    let at = control_of(&Field::Limit(measure));
    words(format!("{at}-words"), "", said)
        .role(Role::Alert)
        .px(t.scaled(8.))
        .pb(t.scaled(4.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(19.))
        .text_color(t.tone_danger_fg())
        .into_any_element()
}

/// One dot for each run and a mark at the limit, all at one scale: whether a limit is reasonable
/// shows at a glance.
fn past_runs(past: &PastRuns, t: &DesktopTheme) -> Div {
    let end = (past.of as f64 * ROOM) as u64;
    let surface = t.surface_overlay();
    let at = |amount: u64| relative(share(amount, end));
    let dots = past.runs.iter().enumerate().map(|(nth, run)| {
        div()
            .debug_selector(move || format!("past-run-{nth}"))
            .absolute()
            .left(at(run.amount))
            .top(t.scaled(AXIS_LINE - DOT / 2.))
            .ml(t.scaled(-DOT / 2.))
            .size(t.scaled(DOT))
            .rounded_full()
            .bg(t.tone_accent_fg())
            .shadow(vec![
                BoxShadow::new(px(0.), px(0.), surface).spread_radius(px(DOT_RING))
            ])
    });
    let mark = past.limit.as_ref().map(|limit| {
        div()
            .debug_selector(|| "past-limit".to_string())
            .absolute()
            .left(at(limit.amount))
            .top(t.scaled(AXIS_LINE - MARK_HEIGHT / 2.))
            .ml(px(-MARK_WIDTH / 2.))
            .w(px(MARK_WIDTH))
            .h(t.scaled(MARK_HEIGHT))
            .bg(t.ink_primary())
    });
    let named = past.limit.as_ref().map(|limit| Label {
        at: share(limit.amount, end),
        says: "Limit".to_string(),
    });
    let axis = div()
        .id("past-runs")
        .role(Role::Image)
        .aria_label(past.reader.clone())
        .debug_selector(|| "past-runs".to_string())
        .relative()
        .h(t.scaled(AXIS_HEIGHT))
        .mx(t.scaled(6.))
        .child(
            div()
                .absolute()
                .top(t.scaled(AXIS_LINE))
                .left_0()
                .right_0()
                .h(px(1.))
                .bg(t.border_strong()),
        )
        .children(dots)
        .children(mark)
        .children(named.map(|named| line_of(vec![named], 0., t)))
        .child(line_of(labels(past, end), LABEL_TOP, t));
    div()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(t.scaled(4.))
        .mt(t.scaled(12.))
        .mx(t.scaled(8.))
        .mb(t.scaled(6.))
        .text_size(t.scaled(12.))
        .line_height(t.scaled(LABEL_LINE))
        .text_color(t.ink_muted())
        .child(axis)
        .child(SharedString::from(past.says.clone()))
}

/// A row of `labels`, each centered at its place and none out of the row.
fn line_of(labels: Vec<Label>, top: f32, t: &DesktopTheme) -> impl IntoElement {
    let height = t.scaled(LABEL_LINE);
    canvas(
        move |_, window, _| {
            let style = window.text_style();
            let letter = style.font_size.to_pixels(window.rem_size());
            let shaped = labels.into_iter().map(|label| {
                let run = style.to_run(label.says.len());
                let words = SharedString::from(label.says);
                let line = window.text_system().shape_line(words, letter, &[run], None);
                (label.at, line)
            });
            shaped.collect::<Vec<_>>()
        },
        move |row, lines, window, cx| {
            for (at, line) in lines {
                let left = within(row.size.width, at, line.width());
                // best-effort: a line that cannot be painted leaves its dot, which the row says.
                let _ = line.paint(
                    row.origin + point(left, px(0.)),
                    height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        },
    )
    .absolute()
    .top(t.scaled(top))
    .left_0()
    .w_full()
    .h(height)
}

/// Where words `wide` start, centered at `at` of a `row` and inside it.
fn within(row: Pixels, at: f32, wide: Pixels) -> Pixels {
    (row * at - wide / 2.).min(row - wide).max(px(0.))
}

/// What stands under the axis that ends at `end`: each amount when there are few, one label for
/// those too close to have their own, and of many the least and the most.
fn labels(past: &PastRuns, end: u64) -> Vec<Label> {
    let place = |amount: u64| share(amount, end);
    let runs: Vec<(f32, &str)> = (past.runs.iter())
        .map(|run| (place(run.amount), run.says.as_str()))
        .collect();
    if runs.len() > NAMED {
        let (Some(least), Some(most)) = (runs.first(), runs.last()) else {
            return Vec::new();
        };
        let label = |(at, says): &(f32, &str)| Label {
            at: *at,
            says: (*says).to_string(),
        };
        return if most.0 - least.0 > APART {
            vec![label(least), label(most)]
        } else if least.1 == most.1 {
            vec![label(most)]
        } else {
            let says = format!("{} to {}", least.1, most.1);
            vec![Label { at: most.0, says }]
        };
    }
    let groups = runs.chunk_by(|one, other| other.0 - one.0 <= APART);
    let named = groups.filter_map(|group| {
        let (first, last) = (group.first()?, group.last()?);
        Some(Label {
            at: f32::midpoint(first.0, last.0),
            says: in_one_unit(group),
        })
    });
    named.collect()
}

/// `$3.15 and $3.95`, `2.10M, 4M and 8.90M tokens`.
fn in_one_unit(group: &[(f32, &str)]) -> String {
    let Some(((_, last), before)) = group.split_last() else {
        return String::new();
    };
    let before = before.iter().map(|(_, says)| says.trim_end_matches(UNIT));
    let before: Vec<&str> = before.collect();
    if before.is_empty() {
        (*last).to_string()
    } else {
        format!("{} and {last}", before.join(", "))
    }
}

/// The plans that may not have room for the run. A person can start all the same.
pub(super) fn low_plans(low: &LowPlans, now: Timestamp, t: &DesktopTheme) -> Div {
    let plan = |(at, plan): (usize, &LowPlan)| {
        let resets = plan
            .resets_at
            .map(|at| format!(" {IT_RESETS} {}.", when(at, now)));
        let says = format!("{}{}", plan.says, resets.unwrap_or_default());
        noticed(
            format!("new-run-low-plan-{at}"),
            &says,
            t.tone_warning_fg(),
            t,
        )
        .font_weight(FontWeight::MEDIUM)
    };
    div()
        .mt(t.scaled(10.))
        .flex()
        .flex_col()
        .gap(t.scaled(4.))
        .children(low.plans.iter().enumerate().map(plan))
        .child(
            words("new-run-low-plans-mean", "", &low.text)
                .pl(t.scaled(24.))
                .text_color(t.ink_muted()),
        )
}

/// A warning under the box, after its sign.
pub(super) fn noticed(id: String, says: &str, ink: Hsla, t: &DesktopTheme) -> Div {
    let sign = Icon::Warning.draw(t, 16., t.tone_warning_fg());
    div()
        .flex()
        .gap(t.scaled(8.))
        .text_color(ink)
        .child(div().flex_shrink_0().mt(t.scaled(2.)).child(sign))
        .child(words(id, "", says).flex_1().min_w_0())
}

#[cfg(test)]
mod tests {
    use yunta_domain::id::RunId;
    use yunta_render::new_run::{PastLimit, PastRun};

    use super::*;

    fn past(amounts: &[(u64, &str)]) -> PastRuns {
        let runs = amounts.iter().map(|(amount, says)| PastRun {
            run: RunId::example(),
            amount: *amount,
            says: (*says).to_string(),
        });
        PastRuns {
            says: String::new(),
            measure: Measure::Cost,
            runs: runs.collect(),
            limit: Some(PastLimit {
                amount: 100,
                says: String::new(),
            }),
            of: 100,
            reader: String::new(),
        }
    }

    fn named(amounts: &[(u64, &str)]) -> Vec<String> {
        let labels = labels(&past(amounts), 100).into_iter();
        labels.map(|label| label.says).collect()
    }

    #[test]
    fn up_to_three_are_named_and_the_close_ones_share_a_label() {
        assert_eq!(
            named(&[(5, "$5"), (45, "$45"), (90, "$90")]),
            ["$5", "$45", "$90"]
        );
        assert_eq!(
            named(&[(5, "$5"), (9, "$9"), (90, "$90")]),
            ["$5 and $9", "$90"]
        );
        assert_eq!(
            named(&[(5, "5M tokens"), (9, "9M tokens"), (20, "20M tokens")]),
            ["5M, 9M and 20M tokens"]
        );
    }

    #[test]
    fn of_more_only_the_two_ends_are_named() {
        let four = [(5, "$5"), (9, "$9"), (45, "$45"), (90, "$90")];
        assert_eq!(named(&four), ["$5", "$90"]);
        let close = [(5, "$5"), (9, "$9"), (12, "$12"), (15, "$15")];
        assert_eq!(named(&close), ["$5 to $15"]);
        let equal = [(5, "$5"), (5, "$5"), (5, "$5"), (5, "$5")];
        assert_eq!(named(&equal), ["$5"]);
    }

    #[test]
    fn a_label_never_leaves_the_axis() {
        assert_eq!(within(px(300.), 0.5, px(40.)), px(130.));
        assert_eq!(within(px(300.), 0.01, px(40.)), px(0.));
        assert_eq!(within(px(300.), 0.99, px(40.)), px(260.));
    }
}
