//! The steps in their order, with who is needed between them and where the way back changes.

use gpui::{
    div, prelude::*, px, relative, AnyElement, Context, Div, FontWeight, HighlightStyle, Hsla,
    UnderlineStyle,
};
use yunta_domain::plan::card::{PlanStepState, StepLine, UndoLook};
use yunta_render::plan::card::sign;
use yunta_render::run_window::due;

use super::super::super::plan::{Along, InSteps, Person, StepsLine};
use super::lanes::{beside_a_lane, lane};
use super::marks::{heard_alone, letters, number, strong, struck, undo_ink, undo_sign};
use super::{Flow, Heard, RunWindowView, Sheet};
use crate::theme::DesktopTheme;
use crate::views::components::Icon;
use crate::views::run_window::text::Words;

/// Where the words of a step start, after its number.
pub(super) const UNDER_THE_TITLE: f32 = 30.;

/// Where the line that goes down through the signs is, which is their middle.
const DOWN: f32 = 9.5;

/// The middle of the first sign, where that line starts and ends.
const FIRST_SIGN: f32 = 18.;

/// What stands under the title of a step, apart from the lines of its own.
struct Beside {
    says: String,
    /// It stands out, in the ink of how the step goes.
    out: bool,
}

/// Its files, or who does it, then when it happens. The lanes already draw that last one, so it is
/// read there where they are not.
fn beside(step: &StepLine, lanes: bool) -> Vec<Beside> {
    let stands_out = matches!(
        step.state,
        PlanStepState::Working | PlanStepState::NeedsYou | PlanStepState::Failed
    );
    let last = step.says.len().checked_sub(1).filter(|_| stands_out);
    let mut says: Vec<_> = (step.says.iter().enumerate())
        .map(|(at, says)| Beside {
            says: says.clone(),
            out: last == Some(at),
        })
        .collect();
    let when = step.when.clone().map(|says| Beside { says, out: false });
    if step.files.is_empty() {
        let after_the_first = says.len().min(1);
        says.splice(after_the_first..after_the_first, when);
        return says;
    }
    let files: Vec<_> = step.files.iter().map(|file| format!("`{file}`")).collect();
    says.insert(
        0,
        Beside {
            says: files.join(", "),
            out: false,
        },
    );
    says.extend(when.filter(|_| !lanes));
    says
}

/// What a step says to somebody who does not see its sign nor its lane.
fn heard(step: &StepLine) -> String {
    let done = (step.state == PlanStepState::Done).then(|| "done".to_string());
    let before = (step.title.was.as_ref()).map(|was| format!("{}, {was}", sign::CHANGED));
    let changed = (step.title.changed && before.is_none()).then(|| sign::CHANGED.to_string());
    let beside = beside(step, false).into_iter().map(|it| it.says);
    let said = done.into_iter().chain(before).chain(changed);
    let said = said.chain(beside).chain(step.also.iter().cloned());
    let said: Vec<_> = said.map(|words| Words::coded(&words).plain).collect();
    said.join(", ")
}

/// How the line that goes down from sign to sign passes by this row.
fn goes_down(along: Along, t: &DesktopTheme) -> Option<Div> {
    let line = div()
        .absolute()
        .left(t.scaled(DOWN))
        .w(px(1.))
        .bg(t.border_default());
    match (along.first, along.last) {
        (true, true) => None,
        (true, false) => Some(line.top(t.scaled(FIRST_SIGN)).bottom_0()),
        (false, true) => Some(line.top_0().h(t.scaled(FIRST_SIGN))),
        (false, false) => Some(line.top_0().bottom_0()),
    }
}

/// The room of a sign, on the ground of the card, which cuts the line under it.
fn sign_room(sign: impl IntoElement, t: &DesktopTheme) -> Div {
    div()
        .flex_none()
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .w(t.scaled(20.))
        .h(t.scaled(22.))
        .bg(t.surface_base())
        .child(sign)
}

/// The number of a step, or the sign of how it ended in its place.
fn step_sign(step: &StepLine, lit: bool, t: &DesktopTheme) -> Div {
    let on_a_mark = t.surface_base();
    let chip = |ground: Hsla, ink: Hsla| {
        number(step.step.number, false, t)
            .min_w(t.scaled(20.))
            .h(t.scaled(20.))
            .px_0()
            .rounded(t.scaled(10.))
            .bg(ground)
            .text_color(ink)
    };
    let sign = |sign: Icon, ground: Hsla, ink: Hsla| {
        div()
            .flex()
            .items_center()
            .justify_center()
            .size(t.scaled(20.))
            .rounded(t.scaled(10.))
            .bg(ground)
            .child(sign.draw(t, 12., ink))
    };
    match step.state {
        PlanStepState::Done => sign(Icon::Check, t.tone_success_fg(), on_a_mark),
        PlanStepState::Failed => sign(Icon::Close, t.tone_danger_fg(), on_a_mark),
        PlanStepState::NeedsYou => chip(t.tone_warning_fg(), on_a_mark),
        PlanStepState::Stopped if lit => sign(Icon::Minus, t.data(1.), on_a_mark),
        PlanStepState::Stopped => sign(Icon::Minus, t.control_active(), t.ink_muted()),
        PlanStepState::Working => chip(t.data(1.), on_a_mark),
        _ if lit => chip(t.data(1.), on_a_mark),
        PlanStepState::LeftOut => chip(on_a_mark, t.ink_muted())
            .border_1()
            .border_color(t.border_default()),
        PlanStepState::Proposed | PlanStepState::Waiting => {
            chip(t.control_active(), t.ink_primary())
        }
    }
}

impl RunWindowView {
    pub(super) fn in_steps(
        &mut self,
        sheet: &Sheet<'_>,
        line: &InSteps,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let (says, past, steps) = match &line.is {
            StepsLine::Step(step) => (
                self.step_line(sheet, step, line, cx),
                false,
                Some(&step.step),
            ),
            StepsLine::Person(person) => {
                (self.person_line(sheet, person, line, cx), person.past, None)
            }
            StepsLine::After(says) => {
                let sign = Icon::Agent.draw(t, 15., t.ink_muted());
                let words = Flow::default().text(says);
                let words = self.says(sheet, "after", Heard::Text, words, cx);
                let words = div().text_color(t.ink_muted()).child(words);
                (between(sign, words, line, sheet), false, None)
            }
        };
        let lane = (line.lanes.as_ref()).map(|lanes| lane(&line.bars, lanes, past, t));
        let row = div()
            .relative()
            .children(goes_down(line.along, t))
            .child(beside_a_lane(sheet, line.calendar, says, lane));
        self.about(sheet, "row", steps, row, cx)
    }

    /// A step and how it goes. It opens beside the card, with everything it says under it.
    fn step_line(
        &mut self,
        sheet: &Sheet<'_>,
        step: &StepLine,
        line: &InSteps,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let lit = self.pointing.is_lit(&sheet.row.on.entry, &step.step.id);
        let Some(open) = self.press(sheet, "open", cx) else {
            return div().into_any_element();
        };
        let ink = if step.state == PlanStepState::LeftOut {
            t.ink_muted()
        } else {
            t.ink_primary()
        };
        let title = step_title(step, lit, ink, sheet);
        let title = self.says(sheet, "title", Heard::ByItsControl, title, cx);
        let draws_when = line.lanes.is_some() && (line.calendar || !sheet.fold.is_narrow());
        let out = HighlightStyle {
            color: Some(match step.state {
                PlanStepState::NeedsYou => t.tone_warning_fg(),
                PlanStepState::Failed => t.tone_danger_fg(),
                _ => t.tone_accent_fg(),
            }),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..HighlightStyle::default()
        };
        let parts = beside(step, draws_when).into_iter().enumerate();
        let under = parts.fold(Flow::default(), |flow, (at, part)| {
            let flow = if at > 0 { flow.text("·") } else { flow };
            if part.out {
                flow.styled(&part.says, out)
            } else {
                flow.text(&part.says)
            }
        });
        let under = (!under.words().is_empty())
            .then(|| self.says(sheet, "beside", Heard::ByItsControl, under, cx));
        let also: Vec<_> = (step.also.iter().enumerate())
            .map(|(at, also)| {
                let also = Flow::default().text(also);
                self.says(sheet, &format!("also:{at}"), Heard::ByItsControl, also, cx)
            })
            .collect();
        let is_open = (sheet.row.press("open")).is_some_and(|open| self.is_on_show(&open.does, cx));
        let title_heard = Words::coded(&step.title.text).plain;
        let label = format!("{} {title_heard}", step.step.number);
        let close_to_the_lane = line.calendar && sheet.fold.is_narrow();
        let group = sheet.id("open");
        open.group(group.clone())
            .aria_label(label)
            .aria_description(heard(step))
            .aria_selected(is_open)
            .relative()
            .w_full()
            .rounded(t.scaled(6.))
            .flex()
            .items_start()
            .gap(t.scaled(10.))
            .pt(t.scaled(8.))
            .pb(t.scaled(if close_to_the_lane { 3. } else { 8. }))
            .child(sign_room(step_sign(step, lit, t), t))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        letters(14., 21., ink, t)
                            .font_weight(FontWeight::MEDIUM)
                            .id(sheet.id("title"))
                            .group_hover(group, |title| {
                                title.underline().text_decoration_color(t.border_strong())
                            })
                            .child(title),
                    )
                    .children(
                        under
                            .into_iter()
                            .chain(also)
                            .map(|says| small(t).child(says)),
                    ),
            )
            .into_any_element()
    }

    /// What a person decides or does between two steps, and how long is left when a moment is set.
    fn person_line(
        &self,
        sheet: &Sheet<'_>,
        person: &Person,
        line: &InSteps,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let (sign, who_ink) = if person.past {
            (
                Icon::Check.draw(t, 15., t.tone_success_fg()),
                t.ink_primary(),
            )
        } else {
            (
                Icon::Waiting.draw(t, 15., t.tone_warning_fg()),
                t.tone_warning_fg(),
            )
        };
        let who = HighlightStyle {
            color: Some(who_ink),
            ..strong(t)
        };
        let words = Flow::default().styled(&person.who, who).text(&person.what);
        let words = self.says(sheet, "person", Heard::Text, words, cx);
        let now = self.store.read(cx).clock.now();
        let waits = person.until.filter(|_| !person.past);
        let left = waits.map(|until| due(until, now));
        let when: Vec<_> = person.when.iter().cloned().chain(left).collect();
        let when = (!when.is_empty()).then(|| {
            let when = Flow::default().text(&when.join(" · "));
            small(t).child(self.says(sheet, "when", Heard::Text, when, cx))
        });
        let done = person
            .past
            .then(|| heard_alone(sheet.id("done"), "done".into()));
        let says = div().children(done).child(words).children(when);
        between(sign, says, line, sheet)
    }

    /// Where the way back changes, from side to side of the steps.
    pub(super) fn way_back_ends(
        &self,
        sheet: &Sheet<'_>,
        says: &str,
        undo: UndoLook,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let ink = undo_ink(undo, t);
        let words = Flow::default().text(says);
        letters(13., 20., ink, t)
            .font_weight(FontWeight::SEMIBOLD)
            .flex()
            .items_center()
            .gap(t.scaled(8.))
            .py(t.scaled(5.))
            .pl(t.scaled(3.))
            .child(
                div()
                    .flex_none()
                    .bg(t.surface_base())
                    .child(undo_sign(undo, 14., t)),
            )
            .child(div().min_w_0().max_w(relative(0.8)).child(self.says(
                sheet,
                "line",
                Heard::Text,
                words,
                cx,
            )))
            .child(div().flex_1().h(px(1.5)).bg(ink).opacity(0.55))
            .into_any_element()
    }
}

fn step_title(step: &StepLine, lit: bool, ink: Hsla, sheet: &Sheet<'_>) -> Flow {
    let t = sheet.t;
    let look = HighlightStyle {
        color: Some(ink),
        underline: lit.then(|| UnderlineStyle {
            thickness: px(1.),
            color: Some(t.data(1.)),
            wavy: false,
        }),
        ..HighlightStyle::default()
    };
    let flow = match &step.title.was {
        Some(was) => Flow::default().styled(was, struck(t)),
        None => Flow::default(),
    };
    let flow = flow.styled(&step.title.text, look);
    if step.title.changed && step.title.was.is_none() {
        flow.changed_by_its_control(sheet, "title")
    } else {
        flow
    }
}

fn small(t: &DesktopTheme) -> Div {
    letters(12.5, 18., t.ink_muted(), t)
}

/// What is no step, with its sign on the line that goes down.
fn between(
    sign: impl IntoElement,
    says: impl IntoElement,
    line: &InSteps,
    sheet: &Sheet<'_>,
) -> AnyElement {
    let t = sheet.t;
    let close_to_the_lane = line.calendar && sheet.fold.is_narrow();
    letters(13.5, 20., t.ink_body(), t)
        .relative()
        .w_full()
        .pt(t.scaled(9.))
        .pb(t.scaled(if close_to_the_lane { 3. } else { 9. }))
        .pl(t.scaled(UNDER_THE_TITLE))
        .child(
            div()
                .absolute()
                .top(t.scaled(8.))
                .left_0()
                .child(sign_room(sign, t)),
        )
        .child(says)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::Part;
    use yunta_domain::id::TaskId;
    use yunta_domain::plan::card::{StepRef, Worded};
    use yunta_domain::plan::PlanPlace;

    fn step(files: &[&str], says: &[&str]) -> StepLine {
        let words = |from: &[&str]| from.iter().map(ToString::to_string).collect();
        StepLine {
            step: StepRef {
                id: TaskId::parse("cap").expect("an id"),
                number: 1,
            },
            place: PlanPlace {
                part: Part::Claim,
                passage: None,
            },
            title: Worded {
                text: "Wait before a retry".to_string(),
                was: None,
                changed: false,
            },
            state: PlanStepState::Working,
            files: words(files),
            says: words(says),
            when: Some("in 5 min".to_string()),
            also: Vec::new(),
            bars: Vec::new(),
        }
    }

    fn reads(step: &StepLine, lanes: bool) -> Vec<(String, bool)> {
        let parts = beside(step, lanes).into_iter();
        parts.map(|part| (part.says, part.out)).collect()
    }

    #[test]
    fn when_a_step_happens_is_said_where_no_lane_draws_it() {
        let changes = step(&["a.rs", "b.rs"], &["on the third try"]);
        let files = ("`a.rs`, `b.rs`".to_string(), false);
        let last = ("on the third try".to_string(), true);
        let when = ("in 5 min".to_string(), false);
        assert_eq!(reads(&changes, true), [files.clone(), last.clone()]);
        assert_eq!(reads(&changes, false), [files, last.clone(), when.clone()]);

        // Somebody does it, at a moment that is as much what it is as who.
        let calls = step(&[], &["Ana", "on the third try"]);
        let who = ("Ana".to_string(), false);
        assert_eq!(reads(&calls, true), [who, when, last]);
    }
}
