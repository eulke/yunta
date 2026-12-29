//! What is wrong with a plan, found before a person reads it.
//!
//! These are the rules a plan can break by itself. The ones that need the repository (a proof
//! that already passes, a path nobody may write) are with the engine.
//!
//! It finds everything at once, so an author mends a plan in one go: refused for one thing at a
//! time, a long plan takes as many turns as it has mistakes. Each [`Fault`] says where it is and
//! what would be right, for a reader that has only that line.
//!
//! To add a rule: a function here that [`faults`] calls, and its [`PlanRule`] when none of the
//! ones there says why it exists.

use std::collections::BTreeSet;
use std::fmt::Display;

use jiff::civil::Date;
use serde_json::Value;

use super::figures::day_after;
use super::picture::{Drawing, Image, Lanes, Picture, Route, ScreenItemKind, Screens, Stages};
use super::schedule::{moment, Schedule};
use super::svg::drawn_by_itself;
use super::{Amount, Checked, PlanDocument, PlanPlace, PlanStep, Undo};
use crate::document::Part;
use crate::id::{TaskId, SECS_PER_DAY};

/// Letters the claim fits in, and the sentence that goes with the question: two lines of the
/// narrowest screen, which is as much as one thing somebody can check needs.
const SENTENCE_LETTERS: usize = 140;
/// Things to look at first: with a fourth one, none of them is first.
const FIRST_LOOKS: usize = 3;
/// Boxes in a row or a column of a drawing: what somebody takes in without counting.
const BOXES: usize = 7;
/// Places of a move, side by side: more do not fit in a phone.
const PLACES_SIDE_BY_SIDE: usize = 4;
/// Lines one screen of a drawing shows: it stands for a screen and is not a copy of it.
const SCREEN_LINES: usize = 12;
/// Moments one lane marks: past it the marks join into one block.
const LANE_MOMENTS: usize = 400;
/// The latitude of the pole, in degrees: nothing is further north, nor further south below zero.
const FURTHEST_NORTH: f64 = 90.0;
/// Bytes of an image: a drawing made of lines and texts is far below it.
const IMAGE_BYTES: usize = 65_536;

/// Something wrong with a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub rule: PlanRule,
    /// The field that is wrong, as a JSON pointer: `/steps/2/takes`.
    pub at: String,
    /// What is wrong and what would be right.
    pub says: String,
}

/// Why a plan goes back to its author.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlanRule {
    /// It leaves out something a person needs to say yes, or hides it.
    Says,
    /// It names a step, a place or a part it does not have.
    Names,
    /// Its amounts do not add up.
    Sums,
    /// Its dates do not fit its steps.
    Order,
    /// Something in it cannot be undone and nobody is asked before.
    WayBack,
    /// Its drawing cannot be drawn.
    Picture,
}

/// Everything wrong with `plan`, in the order of the document.
#[must_use]
pub fn faults(plan: &PlanDocument) -> Vec<Fault> {
    let mut found = Found {
        plan,
        faults: Vec::new(),
    };
    found.claim_and_reason();
    found.first_looks();
    found.outcomes();
    found.how();
    found.steps();
    found.dates();
    found.money();
    found.outside();
    found.choices();
    found.risks();
    found.limits();
    if let Some(picture) = &plan.picture {
        found.picture(picture);
    }
    found.hidden_letters();
    found.faults
}

struct Found<'a> {
    plan: &'a PlanDocument,
    faults: Vec<Fault>,
}

impl Found<'_> {
    fn add(&mut self, rule: PlanRule, at: impl Into<String>, says: impl Into<String>) {
        self.faults.push(Fault {
            rule,
            at: at.into(),
            says: says.into(),
        });
    }

    fn written(&mut self, text: &str, at: impl Display, needs: &str) {
        if text.trim().is_empty() {
            self.add(PlanRule::Says, at.to_string(), needs);
        }
    }

    fn one_sentence(&mut self, text: &str, at: &str) {
        let text = text.trim();
        if text.contains('\n') {
            self.add(PlanRule::Says, at, "it is one sentence, on one line");
        }
        let letters = text.chars().count();
        if letters > SENTENCE_LETTERS {
            let says =
                format!("it has {letters} letters, and {SENTENCE_LETTERS} fit: say one thing");
            self.add(PlanRule::Says, at, says);
        }
    }

    fn there(&mut self, steps: &[TaskId], at: impl Display) {
        for (place, step) in steps.iter().enumerate() {
            self.is_there(Some(step), format!("{at}/{place}"));
        }
    }

    fn is_there(&mut self, step: Option<&TaskId>, at: impl Into<String>) {
        if let Some(step) = step.filter(|step| self.plan.step(step).is_none()) {
            self.add(
                PlanRule::Names,
                at,
                format!("the plan has no step `{step}`"),
            );
        }
    }

    fn claim_and_reason(&mut self) {
        let plan = self.plan;
        self.written(
            &plan.claim,
            "/claim",
            "say in one sentence what will be true when it is done",
        );
        self.one_sentence(&plan.claim, "/claim");
        if let Some(meanwhile) = &plan.meanwhile {
            self.written(
                meanwhile,
                "/meanwhile",
                "say what stays true until the next question, or leave `meanwhile` out",
            );
            self.one_sentence(meanwhile, "/meanwhile");
        }
        self.written(
            &plan.why.reason,
            "/why/reason",
            "say why it is worth doing now, with what happens today",
        );
        if plan.why.from.iter().all(|from| from.trim().is_empty()) {
            self.add(
                PlanRule::Says,
                "/why/from",
                "name where the reason comes from: a file with its line, a work item, the person's message",
            );
        }
    }

    fn first_looks(&mut self) {
        let plan = self.plan;
        let many = plan.look_first.len();
        if many > FIRST_LOOKS {
            self.add(
                PlanRule::Says,
                "/look_first",
                format!("{many} things to look at first: keep the {FIRST_LOOKS} the person has to weigh, and leave the others where they belong"),
            );
        }
        for (at, look) in plan.look_first.iter().enumerate() {
            let at = format!("/look_first/{at}");
            self.written(&look.what, format!("{at}/what"), "say what to look at");
            self.written(
                &look.why,
                format!("{at}/why"),
                "say what the person has to weigh, or what the plan did about it",
            );
            if let Some(place) = look.about.as_ref().filter(|place| !has(plan, place)) {
                self.add(
                    PlanRule::Names,
                    format!("{at}/about"),
                    format!("the plan has no `{place}`"),
                );
            }
        }
    }

    fn outcomes(&mut self) {
        for (at, outcome) in self.plan.outcomes.iter().enumerate() {
            let at = format!("/outcomes/{at}");
            self.written(&outcome.what, format!("{at}/what"), "say what changes");
            self.written(
                &outcome.after,
                format!("{at}/after"),
                "say how it will be, with its number when it has one",
            );
            match &outcome.checked {
                Checked::By { step, how } => {
                    self.is_there(Some(step), format!("{at}/checked/step"));
                    if let Some(how) = how {
                        self.written(
                            how,
                            format!("{at}/checked/how"),
                            "say how it is known once the step is over, or leave it out when the criteria of the step prove it",
                        );
                    }
                }
                Checked::Said(says) => self.written(
                    says,
                    format!("{at}/checked"),
                    "say how somebody can tell: the step that proves it, or `Worked out, not tested`",
                ),
            }
        }
    }

    fn how(&mut self) {
        let Some(how) = &self.plan.how else { return };
        if how.text.is_none() && how.parts.is_none() && how.follow.is_none() {
            self.add(
                PlanRule::Says,
                "/how",
                "say how it works in a `text`, with its `parts` or with a case to `follow`, or leave `how` out",
            );
        }
        if let Some(text) = &how.text {
            self.written(text, "/how/text", "say how it works, or leave `text` out");
        }
        if let Some(parts) = &how.parts {
            if parts.parts.is_empty() {
                self.add(
                    PlanRule::Says,
                    "/how/parts/parts",
                    "name what it is made of, or leave `parts` out",
                );
            }
            for (at, part) in parts.parts.iter().enumerate() {
                self.there(&part.steps, format!("/how/parts/parts/{at}/steps"));
            }
        }
        if let Some(follow) = &how.follow {
            if follow.rows.is_empty() {
                self.add(
                    PlanRule::Says,
                    "/how/follow/rows",
                    "say what happens to it at each moment, or leave `follow` out",
                );
            }
            for (at, row) in follow.rows.iter().enumerate() {
                self.there(&row.steps, format!("/how/follow/rows/{at}/steps"));
            }
        }
    }

    fn steps(&mut self) {
        let plan = self.plan;
        if plan.steps.is_empty() {
            self.add(PlanRule::Says, "/steps", "a plan has at least one step");
        }
        let mut ids = BTreeSet::new();
        for (at, step) in plan.steps.iter().enumerate() {
            let at = format!("/steps/{at}");
            if !ids.insert(&step.id) {
                self.add(
                    PlanRule::Names,
                    format!("{at}/id"),
                    format!("two steps are called `{}`", step.id),
                );
            }
            self.written(&step.title, format!("{at}/title"), "give the step a title");
            self.written(
                &step.does,
                format!("{at}/does"),
                "say what the step does, for somebody who does not know the subject",
            );
            self.there(&step.depends_on, format!("{at}/depends_on"));
            if let Some(wording) = &step.wording {
                self.written(
                    &wording.title,
                    format!("{at}/wording/title"),
                    "say what the text is: `The email`, `What you sign`",
                );
                self.written(
                    &wording.text,
                    format!("{at}/wording/text"),
                    "give the text word for word, or leave `wording` out",
                );
            }
            self.done(step, &at);
            self.way_back(step, &at);
        }
    }

    /// Somebody can tell when it is done: an agent's step proves it, and the others leave
    /// something in somebody's hands.
    fn done(&mut self, step: &PlanStep, at: &str) {
        let leaves = step.leaves.as_deref().unwrap_or_default();
        let leaves = !leaves.trim().is_empty();
        let Some(who) = &step.who else {
            if step.criteria.is_empty() && !leaves {
                self.add(
                    PlanRule::Says,
                    format!("{at}/criteria"),
                    format!("nothing tells when step `{}` is done: give it a criterion that fails today, or what it `leaves` when nobody builds it from this plan", step.id),
                );
            }
            return;
        };
        self.written(
            who,
            format!("{at}/who"),
            "name who does it, or leave it out",
        );
        if !leaves {
            self.add(
                PlanRule::Says,
                format!("{at}/leaves"),
                format!("{who} does step `{}`: say what it leaves in somebody's hands, which is how anybody knows it is done", step.id),
            );
        }
        if !(step.criteria.is_empty() && step.scope.is_empty() && step.changes.is_empty()) {
            self.add(
                PlanRule::Says,
                at.to_owned(),
                format!("{who} does step `{}`, so it has no `scope`, `criteria` or `changes`; a step with those is built from this plan and has no `who`", step.id),
            );
        }
    }

    fn way_back(&mut self, step: &PlanStep, at: &str) {
        match &step.undo {
            Undo::Free => {}
            Undo::Costs(says) => self.written(
                says,
                format!("{at}/undo/costs"),
                "say what going back costs",
            ),
            Undo::Never(why) => {
                self.written(
                    why,
                    format!("{at}/undo/never"),
                    "say why nothing takes it back",
                );
                if !asked_before(self.plan, step) {
                    self.add(
                        PlanRule::WayBack,
                        format!("{at}/ask_first"),
                        format!("nothing takes step `{}` back, so a person decides right before it: add `ask_first`", step.id),
                    );
                }
            }
        }
        if let Some(ask) = &step.ask_first {
            self.written(
                &ask.what,
                format!("{at}/ask_first/what"),
                "say what the person decides, as an order: `Let go of the old table`",
            );
        }
    }

    fn dates(&mut self) {
        let plan = self.plan;
        if plan.starts.is_none() {
            let steps = plan.steps.iter().enumerate();
            let dated = steps.filter_map(|(at, step)| {
                let asked = step.ask_first.as_ref().is_some_and(|ask| ask.on.is_some());
                (step.not_before.is_some() || asked).then(|| format!("/steps/{at}"))
            });
            let on = plan.date.as_ref().map(|_| "/date".to_owned());
            for at in on.into_iter().chain(dated).collect::<Vec<_>>() {
                self.add(
                    PlanRule::Order,
                    at,
                    "a plan with dates says the day its first step can start, in `starts`",
                );
            }
            return;
        }
        let before_the_start = |day: Date| plan.starts.is_some_and(|starts| day < starts);
        for (at, step) in plan.steps.iter().enumerate() {
            if step.not_before.is_some_and(before_the_start) {
                self.add(
                    PlanRule::Order,
                    format!("/steps/{at}/not_before"),
                    "it is before the plan starts",
                );
            }
        }
        if let Some(date) = &plan.date {
            if date.until.is_some_and(|until| until < date.on) {
                self.add(PlanRule::Order, "/date/until", "it ends before it begins");
            }
            if before_the_start(date.on) {
                self.add(PlanRule::Order, "/date/on", "it is before the plan starts");
            }
        }
        let (Some(starts), Some(schedule)) = (plan.starts, Schedule::of(plan)) else {
            return;
        };
        let days_there_are = moment(plan, Date::MAX) / SECS_PER_DAY;
        let day_of = |at: u64| at / SECS_PER_DAY;
        let endless = schedule
            .steps
            .iter()
            .find(|slot| day_of(slot.to) > days_there_are);
        if let Some(slot) = endless {
            let at = plan.steps.iter().position(|step| step.id == slot.step);
            self.add(
                PlanRule::Order,
                format!("/steps/{}/takes", at.unwrap_or_default()),
                format!(
                    "step `{}` would end after {}, the last day a date can say",
                    slot.step,
                    Date::MAX
                ),
            );
            return;
        }
        for (at, step) in plan.steps.iter().enumerate() {
            let day = step.ask_first.as_ref().and_then(|ask| ask.on);
            let asked = schedule.slot(&step.id).and_then(|slot| slot.asked);
            let (Some(day), Some(asked)) = (day, asked) else {
                continue;
            };
            if before_the_start(day) {
                self.add(
                    PlanRule::Order,
                    format!("/steps/{at}/ask_first/on"),
                    "it is before the plan starts",
                );
                continue;
            }
            let day_ends = moment(plan, day).saturating_add(SECS_PER_DAY);
            if asked.since >= day_ends {
                let done = day_after(starts, day_of(asked.since));
                self.add(
                    PlanRule::Order,
                    format!("/steps/{at}/ask_first/on"),
                    format!(
                        "step `{}` is asked on {day}, and what it waits for is done on {done}",
                        step.id
                    ),
                );
            }
        }
    }

    fn money(&mut self) {
        let no_less_than_nothing = "an amount to pay is zero or more";
        if self.plan.work_cost.is_some_and(is_less_than_nothing) {
            self.add(PlanRule::Sums, "/work_cost", no_less_than_nothing);
        }
        let Some(money) = &self.plan.money else {
            return;
        };
        if is_less_than_nothing(money.total) {
            self.add(PlanRule::Sums, "/money/total", no_less_than_nothing);
        }
        for (at, row) in money.rows.iter().enumerate() {
            self.written(
                &row.what,
                format!("/money/rows/{at}/what"),
                "say what it pays for",
            );
            self.there(&row.steps, format!("/money/rows/{at}/steps"));
        }
        let sum = Amount::sum(money.rows.iter().map(|row| row.amount));
        if sum != Some(money.total) {
            let sum = sum.unwrap_or_default();
            self.add(
                PlanRule::Sums,
                "/money/total",
                format!(
                    "the rows add up to {sum} and the total says {}",
                    money.total
                ),
            );
        }
        if money.people == Some(0) {
            self.add(
                PlanRule::Sums,
                "/money/people",
                "say how many share it, or leave `people` out",
            );
        }
        let people = i64::from(money.people.unwrap_or(1));
        let everybody = money.total.hundredths().saturating_mul(people);
        if let Some(most) = money.at_most {
            if everybody > most.hundredths() {
                self.add(
                    PlanRule::Sums,
                    "/money/at_most",
                    format!(
                        "it costs {} and may cost {most} at most",
                        Amount::from_hundredths(everybody)
                    ),
                );
            }
        }
    }

    fn outside(&mut self) {
        for (at, outside) in self.plan.outside.iter().enumerate() {
            let at = format!("/outside/{at}");
            self.written(&outside.what, format!("{at}/what"), "name what it touches");
            self.there(&outside.steps, format!("{at}/steps"));
        }
    }

    fn choices(&mut self) {
        let mut ids = BTreeSet::new();
        for (at, choice) in self.plan.choices.iter().enumerate() {
            let at = format!("/choices/{at}");
            if !ids.insert(&choice.id) {
                self.add(
                    PlanRule::Names,
                    format!("{at}/id"),
                    format!("two choices are called `{}`", choice.id),
                );
            }
            self.written(
                &choice.question,
                format!("{at}/question"),
                "ask it as a question",
            );
            self.there(&choice.steps, format!("{at}/steps"));
            if choice.others.is_empty() {
                self.add(
                    PlanRule::Says,
                    format!("{at}/others"),
                    "a choice has at least one other way; without one there was nothing to choose, so leave it out",
                );
            }
            let options = std::iter::once((format!("{at}/picked"), &choice.picked));
            let others = choice.others.iter().enumerate();
            let others = others.map(|(place, option)| (format!("{at}/others/{place}"), option));
            for (at, option) in options.chain(others) {
                self.written(&option.name, format!("{at}/name"), "name the option");
                if option.values.len() != choice.compared_on.len() {
                    self.add(
                        PlanRule::Says,
                        format!("{at}/values"),
                        format!(
                            "one value for each thing in `compared_on`: {} are compared and it has {}",
                            choice.compared_on.len(),
                            option.values.len()
                        ),
                    );
                }
                if choice.compared_on.is_empty() {
                    self.written(
                        &option.says,
                        format!("{at}/says"),
                        "say why it was taken, or what taking it would cost",
                    );
                }
            }
        }
    }

    fn risks(&mut self) {
        for (at, risk) in self.plan.risks.iter().enumerate() {
            let at = format!("/risks/{at}");
            self.written(&risk.what, format!("{at}/what"), "say what can go wrong");
            self.written(
                &risk.shows,
                format!("{at}/shows"),
                "say how somebody would notice",
            );
            self.written(&risk.then, format!("{at}/then"), "say what is done then");
            self.there(&risk.steps, format!("{at}/steps"));
        }
    }

    fn limits(&mut self) {
        let limits = &self.plan.limits;
        if limits.same.iter().all(|same| same.trim().is_empty()) {
            self.add(
                PlanRule::Says,
                "/limits/same",
                "say what stays as it is near what changes",
            );
        }
        for (at, left) in limits.left_out.iter().enumerate() {
            let at = format!("/limits/left_out/{at}");
            self.written(&left.what, format!("{at}/what"), "say what is left out");
            self.written(&left.why, format!("{at}/why"), "say why it is left out");
        }
        for (at, unchecked) in limits.unchecked.iter().enumerate() {
            let at = format!("/limits/unchecked/{at}");
            self.written(
                &unchecked.what,
                format!("{at}/what"),
                "say what the plan takes for true: `That …`",
            );
            self.written(
                &unchecked.why,
                format!("{at}/why"),
                "say why nobody could check it",
            );
            self.is_there(unchecked.step.as_ref(), format!("{at}/step"));
        }
    }

    fn picture(&mut self, picture: &Picture) {
        self.written(
            &picture.title,
            "/picture/title",
            "say what the drawing shows: its conclusion, not its subject",
        );
        match &picture.draw {
            Drawing::Words(words) => {
                self.written(&words.was, "/picture/draw/was", "say what it reads today");
                self.written(&words.now, "/picture/draw/now", "say what it will read");
            }
            Drawing::Screens(screens) => self.screens(screens),
            Drawing::Parts(parts) => {
                self.count(parts.parts.len(), 2, BOXES, "/picture/draw/parts", "parts");
                for (at, part) in parts.parts.iter().enumerate() {
                    self.there(&part.steps, format!("/picture/draw/parts/{at}/steps"));
                }
            }
            Drawing::Stages(stages) => self.stages(stages),
            Drawing::Lanes(lanes) => self.lanes(lanes),
            Drawing::Calendar(_) => {
                if self.plan.starts.is_none() {
                    self.add(
                        PlanRule::Picture,
                        "/picture/draw",
                        "a calendar needs the day the plan starts, in `starts`",
                    );
                }
            }
            Drawing::Route(route) => self.route(route),
            Drawing::Amounts(amounts) => {
                self.count(
                    amounts.rows.len(),
                    2,
                    BOXES,
                    "/picture/draw/rows",
                    "amounts",
                );
                for (at, row) in amounts.rows.iter().enumerate() {
                    self.there(&row.steps, format!("/picture/draw/rows/{at}/steps"));
                }
            }
            Drawing::Tree(tree) => {
                self.count(
                    tree.results.len(),
                    1,
                    BOXES,
                    "/picture/draw/results",
                    "results",
                );
                for (at, result) in tree.results.iter().enumerate() {
                    self.there(&result.steps, format!("/picture/draw/results/{at}/steps"));
                }
            }
            Drawing::Fork(fork) => {
                self.count(
                    fork.branches.len(),
                    2,
                    BOXES,
                    "/picture/draw/branches",
                    "answers",
                );
                self.is_there(fork.step.as_ref(), "/picture/draw/step");
            }
            Drawing::Image(image) => self.image(image),
        }
    }

    fn count(&mut self, has: usize, least: usize, most: usize, at: &str, what: &str) {
        if !(least..=most).contains(&has) {
            self.add(
                PlanRule::Picture,
                at,
                format!("the drawing has {has} {what}; it can have from {least} to {most}"),
            );
        }
    }

    fn screens(&mut self, screens: &Screens) {
        self.count(
            screens.after.len(),
            1,
            PLACES_SIDE_BY_SIDE,
            "/picture/draw/after",
            "cases",
        );
        let today = screens.today.iter();
        let today = today.map(|screen| ("/picture/draw/today".to_owned(), screen));
        let after = screens.after.iter().enumerate();
        let after = after.map(|(at, case)| {
            let at = format!("/picture/draw/after/{at}/screen");
            (at, &case.screen)
        });
        for (at, screen) in today.chain(after) {
            self.count(
                screen.items.len(),
                1,
                SCREEN_LINES,
                &format!("{at}/items"),
                "lines",
            );
            for (place, item) in screen.items.iter().enumerate() {
                let at = format!("{at}/items/{place}");
                self.is_there(item.step.as_ref(), format!("{at}/step"));
                let row = item.is == ScreenItemKind::Row;
                if item.says.is_empty() || (!row && item.says.len() > 1) {
                    self.add(
                        PlanRule::Picture,
                        format!("{at}/says"),
                        "one text, or one for each cell of a `row`",
                    );
                }
            }
        }
    }

    /// What a drawing says of a place it says by its name, so each name is of one.
    fn one_place_each<'n>(&mut self, names: impl Iterator<Item = (String, &'n str)>) {
        let mut seen = BTreeSet::new();
        for (at, name) in names {
            if !seen.insert(name) {
                let says = format!("two places of the drawing are called `{name}`");
                self.add(PlanRule::Names, at, says);
            }
        }
    }

    fn stages(&mut self, stages: &Stages) {
        self.count(
            stages.places.len(),
            1,
            PLACES_SIDE_BY_SIDE,
            "/picture/draw/places",
            "places",
        );
        self.count(
            stages.stages.len(),
            2,
            BOXES,
            "/picture/draw/stages",
            "moments",
        );
        let user = ("/picture/draw/user".to_owned(), stages.user.as_str());
        let places = stages.places.iter().enumerate();
        let places = places.map(|(at, name)| (format!("/picture/draw/places/{at}"), name.as_str()));
        self.one_place_each(std::iter::once(user).chain(places));
        for (at, stage) in stages.stages.iter().enumerate() {
            let at = format!("/picture/draw/stages/{at}");
            self.there(&stage.steps, format!("{at}/steps"));
            for (place, flow) in stage.flows.iter().enumerate() {
                for (end, name) in [("from", &flow.from), ("to", &flow.to)] {
                    if *name != stages.user && !stages.places.contains(name) {
                        self.add(
                            PlanRule::Names,
                            format!("{at}/flows/{place}/{end}"),
                            format!("`{name}` is not the user nor one of the places"),
                        );
                    }
                }
            }
        }
    }

    fn lanes(&mut self, lanes: &Lanes) {
        self.count(
            lanes.lanes.len(),
            1,
            PLACES_SIDE_BY_SIDE,
            "/picture/draw/lanes",
            "lanes",
        );
        self.count(
            lanes.ticks.len(),
            0,
            BOXES,
            "/picture/draw/ticks",
            "marks under its lanes",
        );
        let past = |at: u64| at > lanes.end;
        if lanes.end == 0 || lanes.ticks.iter().any(|tick| past(tick.at)) {
            self.add(
                PlanRule::Picture,
                "/picture/draw/end",
                "the line ends after everything in it, its ticks included",
            );
        }
        for (at, lane) in lanes.lanes.iter().enumerate() {
            let at = format!("/picture/draw/lanes/{at}");
            self.there(&lane.steps, format!("{at}/steps"));
            self.count(
                lane.at.len(),
                1,
                LANE_MOMENTS,
                &format!("{at}/at"),
                "moments",
            );
            if lane.at.iter().any(|moment| past(*moment)) || !lane.at.is_sorted() {
                self.add(
                    PlanRule::Picture,
                    format!("{at}/at"),
                    "the moments go from first to last and none is past the end",
                );
            }
            if let Some(gap) = &lane.gap {
                if past(gap.to) || gap.from >= gap.to {
                    self.add(
                        PlanRule::Picture,
                        format!("{at}/gap"),
                        "the empty stretch begins before it ends, inside the line",
                    );
                }
            }
        }
    }

    fn route(&mut self, route: &Route) {
        self.count(
            route.places.len(),
            1,
            SCREEN_LINES,
            "/picture/draw/places",
            "places",
        );
        for (at, place) in route.places.iter().enumerate() {
            if place.lat.degrees().abs() > FURTHEST_NORTH {
                self.add(
                    PlanRule::Picture,
                    format!("/picture/draw/places/{at}/lat"),
                    "a latitude is between -90 and 90 degrees",
                );
            }
        }
        let places = route.places.iter().enumerate();
        self.one_place_each(places.map(|(at, place)| {
            let at = format!("/picture/draw/places/{at}/name");
            (at, place.name.as_str())
        }));
        // A screen without a map says the days, and nothing would say a place no day goes to.
        let goes_to = |name: &String| {
            let mut days = route.days.iter();
            days.any(|day| {
                let mut rows = day.rows.iter().filter_map(|row| row.place.as_ref());
                day.path.contains(name) || rows.any(|place| place == name)
            })
        };
        for (at, place) in route.places.iter().enumerate() {
            if !goes_to(&place.name) {
                self.add(
                    PlanRule::Picture,
                    format!("/picture/draw/places/{at}"),
                    format!(
                        "no day goes to `{}`: put it in the path of one, or take it out",
                        place.name
                    ),
                );
            }
        }
        self.count(route.days.len(), 1, BOXES, "/picture/draw/days", "days");
        let known = |name: &String| route.places.iter().any(|place| place.name == *name);
        for (at, day) in route.days.iter().enumerate() {
            let at = format!("/picture/draw/days/{at}");
            let path = day.path.iter().enumerate();
            let path = path.map(|(place, name)| (format!("{at}/path/{place}"), name));
            let rows = day.rows.iter().enumerate();
            let rows = rows.filter_map(|(place, row)| {
                let name = row.place.as_ref()?;
                Some((format!("{at}/rows/{place}/place"), name))
            });
            for (at, name) in path.chain(rows).filter(|(_, name)| !known(name)) {
                self.add(
                    PlanRule::Names,
                    at,
                    format!("`{name}` is not one of the places of the map"),
                );
            }
        }
    }

    fn image(&mut self, image: &Image) {
        self.written(
            &image.says,
            "/picture/draw/says",
            "say what the image shows, for who cannot see it",
        );
        let bytes = image.svg.len();
        if bytes > IMAGE_BYTES {
            self.add(
                PlanRule::Picture,
                "/picture/draw/svg",
                format!("the image has {bytes} bytes and may have {IMAGE_BYTES}"),
            );
        } else if let Err(why) = drawn_by_itself(&image.svg) {
            self.add(PlanRule::Picture, "/picture/draw/svg", why);
        }
    }

    fn hidden_letters(&mut self) {
        let written = serde_json::to_value(self.plan).unwrap_or_default();
        let mut found = Vec::new();
        texts(&written, "", &mut found);
        for (at, text) in found {
            if let Some(letter) = hidden_letter(text) {
                let code = u32::from(letter);
                let says = format!("it has U+{code:04X}, which nobody sees: write it without that");
                self.add(PlanRule::Says, at, says);
            }
        }
    }
}

const fn is_less_than_nothing(amount: Amount) -> bool {
    amount.hundredths() < 0
}

/// Whether a person decides before `step`, or before a step it waits for that has no way back
/// either: past that yes, the ones after it are the same decision.
fn asked_before(plan: &PlanDocument, step: &PlanStep) -> bool {
    let mut seen = BTreeSet::new();
    let mut left = vec![step];
    while let Some(step) = left.pop() {
        if step.ask_first.is_some() {
            return true;
        }
        if !seen.insert(&step.id) {
            continue;
        }
        let before = plan.waits_for(step).into_iter();
        let before = before.filter_map(|id| plan.step(id));
        left.extend(before.filter(|step| matches!(step.undo, Undo::Never(_))));
    }
    false
}

/// Whether `place` is something of this plan. A part of something else, as a finding, is not.
fn has(plan: &PlanDocument, place: &PlanPlace) -> bool {
    let items = match &place.part {
        Part::Plan | Part::Claim | Part::Why => return true,
        Part::Choices => return !plan.choices.is_empty(),
        Part::Picture => return plan.picture.is_some(),
        Part::How => return plan.how.is_some(),
        Part::Money => return plan.money.is_some(),
        Part::Step { step } | Part::Proof { step } => return plan.step(step).is_some(),
        Part::Change { step, path } => {
            let changes = plan.step(step).map(|step| &step.changes);
            return changes.is_some_and(|all| all.iter().any(|change| change.at == *path));
        }
        Part::Shape { name } => return plan.shapes.iter().any(|shape| shape.name == *name),
        Part::Choice { id } => return plan.choices.iter().any(|choice| choice.id == *id),
        Part::LookFirst => plan.look_first.len(),
        Part::Outcomes => plan.outcomes.len(),
        Part::Risks => plan.risks.len(),
        Part::Same => plan.limits.same.len(),
        Part::LeftOut => plan.limits.left_out.len(),
        Part::Unchecked => plan.limits.unchecked.len(),
        _ => return false,
    };
    let last = place.passage.map_or(1, |passage| passage.end);
    usize::try_from(last).is_ok_and(|last| last <= items)
}

/// What each text of `written` says, at its pointer.
fn texts<'t>(written: &'t Value, at: &str, found: &mut Vec<(String, &'t str)>) {
    match written {
        Value::String(text) => found.push((at.to_owned(), text)),
        Value::Array(items) => {
            for (place, item) in items.iter().enumerate() {
                texts(item, &format!("{at}/{place}"), found);
            }
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                texts(field, &format!("{at}/{name}"), found);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The first letter of `text` that nobody sees and that changes what they read: one that turns
/// around what follows it, or one that moves the cursor of a terminal. What a language written from
/// right to left needs between its words is none of them, nor what joins an emoji.
fn hidden_letter(text: &str) -> Option<char> {
    let hides = |letter: &char| match letter {
        '\n' | '\t' => false,
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => true,
        letter => letter.is_control(),
    };
    // Lines may end as Windows ends them.
    text.replace("\r\n", "\n").chars().find(hides)
}
