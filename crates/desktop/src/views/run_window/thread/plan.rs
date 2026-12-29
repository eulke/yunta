//! The card of a plan: each block the daemon sends, in its order, one row for each line of it.
//!
//! A round that another one replaced is a line until somebody opens it.

use std::collections::BTreeMap;

use gpui::SharedString;
use yunta_domain::plan::card::{
    ChoiceView, LimitGroup, Painted, PlanBlock, PlanBlockBody, PlanCard, PlanEvidence,
    PlanStanding, PlanTarget, ScreenCaseView, StepRow, StepsView,
};
use yunta_domain::plan::PlanPlace;
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody};
use yunta_render::views::built_so_far;

use super::ENTRY;
use crate::run_window::plan::read_where_it_stands;
use crate::views::run_window::piece::{Does, Telling};
use crate::views::run_window::plan::{
    Air, Along, AtPlace, Columns, Drawn, Ground, Head, HeadingLook, InSteps, Lanes, OnPlan, Person,
    PlanRow, PlanSays, Presses, Screens, StepsLine,
};
use crate::views::run_window::text::Words;

/// The case of each screen a person chose to see, by the entry and the block it is in.
pub(in crate::views::run_window) type Cases = BTreeMap<(SharedString, SharedString), SharedString>;

pub(super) fn plan(tell: &mut Telling, entry: &ThreadEntry, cases: &Cases) {
    let ThreadEntryBody::Plan { document, card, .. } = &entry.body else {
        return;
    };
    let on = OnPlan {
        entry: entry.id.clone().into(),
        document: document.clone(),
    };
    let folds = card.standing == PlanStanding::Replaced;
    let is_open = tell.screen.is_entry_open(entry);
    let head = head(card, &on, folds.then_some(is_open), tell);
    if !is_open {
        let row = tell.plan_row("", head);
        tell.add(row.above(ENTRY));
        return;
    }
    tell.card(ENTRY, |tell| {
        let row = tell.plan_row("", head);
        tell.add(row);
        let mut written = Written {
            tell,
            on,
            cases,
            block: "",
            reads: None,
            rows: Vec::new(),
        };
        written.blocks(&card.blocks);
    });
}

/// The header of the card: `open` for one a person opens and closes.
fn head(card: &PlanCard, on: &OnPlan, open: Option<bool>, tell: &Telling) -> PlanRow {
    let text = |words: &String| SharedString::from(words.clone());
    let names = card.blocks.iter().filter(|_| open != Some(false));
    let index: Vec<(SharedString, SharedString)> = names
        .filter_map(|block| Some((text(&block.id), text(block.index.as_ref()?))))
        .collect();
    let mut presses = Presses::of(&tell.screen.window, on);
    if let Some(open) = open {
        let turn = Does::Turn {
            row: on.entry.clone(),
            open: !open,
        };
        let says: Vec<&str> = [Some(&card.title), card.says.as_ref()]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        presses = presses.does("fold", &says.join(" · "), turn);
    }
    for (block, name) in &index {
        let there = PlanTarget::Block {
            block: block.to_string(),
            place: None,
        };
        presses = presses.leads(&format!("index:{block}"), name, &there);
    }
    PlanRow {
        on: on.clone(),
        block: None,
        reads: None,
        presses: presses.all(),
        says: PlanSays::Head(Box::new(Head {
            title: text(&card.title),
            built: built_so_far(tell.screen.window.run(), card),
            says: card.says.as_ref().map(text),
            index,
            folds: open,
        })),
        air: Air::default(),
        place: None,
    }
}

/// Writes the blocks of a card, one after another.
struct Written<'t, 's, 'a> {
    tell: &'t mut Telling<'s>,
    on: OnPlan,
    cases: &'a Cases,
    // Of the block that is being written.
    block: &'a str,
    reads: Option<&'static str>,
    rows: Vec<PlanRow>,
}

impl<'a> Written<'_, '_, 'a> {
    fn blocks(&mut self, blocks: &'a [PlanBlock]) {
        // The opening reads as one piece, up to the last of these.
        let opening = blocks.iter().rposition(|it| {
            matches!(
                it.body,
                PlanBlockBody::Facts { .. } | PlanBlockBody::First { .. }
            )
        });
        let mut before: Option<&PlanBlock> = None;
        for (at, block) in blocks.iter().enumerate() {
            self.block = &block.id;
            self.reads = read_where_it_stands(block);
            let opens = opening.is_some_and(|last| at <= last);
            let around = Around::of(&block.body, opens, before);
            self.heading(block, around);
            self.body(block);
            self.lay(around);
            before = Some(block);
        }
    }

    /// Gives the first and the last row of the block its air, and hands them all to the thread.
    fn lay(&mut self, around: Around) {
        let mut rows = std::mem::take(&mut self.rows);
        for row in &mut rows {
            row.air.ground = around.ground;
        }
        if let Some(first) = rows.first_mut() {
            first.air.before = around.before;
            first.air.rule = around.rule;
            first.air.top += around.top;
        }
        if let Some(last) = rows.last_mut() {
            last.air.bottom += around.bottom;
            last.air.closes = around.closes;
        }
        let mut names: BTreeMap<String, usize> = BTreeMap::new();
        for (at, row) in rows.into_iter().enumerate() {
            let name = name_of(&row, at);
            // Two rows of the same name are two.
            let times = names.entry(name.clone()).or_default();
            *times += 1;
            let name = match *times {
                1 => name,
                times => format!("{name}:{times}"),
            };
            let name = if at == 0 {
                format!("block:{}", self.block)
            } else {
                format!("block:{}/{name}", self.block)
            };
            let row = self.tell.plan_row(&name, row);
            self.tell.add(row);
        }
    }

    fn row(&self, says: PlanSays) -> PlanRow {
        self.pressed(says, |presses| presses)
    }

    /// A row with what a person presses in it.
    fn pressed(
        &self,
        says: PlanSays,
        presses: impl for<'p> FnOnce(Presses<'p>) -> Presses<'p>,
    ) -> PlanRow {
        PlanRow {
            on: self.on.clone(),
            block: Some(self.block.to_string().into()),
            reads: self.reads,
            says,
            air: Air::default(),
            place: None,
            presses: presses(Presses::of(&self.tell.screen.window, &self.on)).all(),
        }
    }

    fn at(&self, place: &PlanPlace, words: &str) -> AtPlace {
        self.tell.at_place(&self.on, place, words)
    }

    fn heading(&mut self, block: &PlanBlock, around: Around) {
        let Some(words) = &block.heading else {
            return;
        };
        let text = words.clone().into();
        let look = around.heading;
        let heading = self.row(PlanSays::Heading { text, look });
        let heading = heading.bottom(around.under_the_heading);
        // A drawing says one thing whatever it is made of, and its heading is what says it.
        let heading = match &block.body {
            PlanBlockBody::Picture { place, .. } => heading.at(self.at(place, words)),
            _ => heading,
        };
        self.rows.push(heading);
    }

    fn body(&mut self, block: &'a PlanBlock) {
        match &block.body {
            PlanBlockBody::Since { rows } => {
                for row in rows {
                    let label = format!("{} {}", row.what, row.says);
                    let says = PlanSays::Since(Box::new(row.clone()));
                    self.rows.push(self.pressed(says, |presses| match &row.to {
                        Some(to) => presses.leads("to", &label, to),
                        None => presses,
                    }));
                }
            }
            PlanBlockBody::Differs { rows } => {
                for (at, row) in rows.iter().enumerate() {
                    let says = PlanSays::Differs(Box::new(row.clone()));
                    let put =
                        self.pressed(says, |presses| presses.link("link", &row.link, &row.what));
                    self.rows.push(put.top(if at == 0 { 0. } else { 6. }));
                }
            }
            PlanBlockBody::Claim {
                text,
                before,
                place,
            } => {
                let says = PlanSays::Claim {
                    text: text.clone(),
                    before: before.clone(),
                };
                self.rows.push(self.row(says).at(self.at(place, text)));
            }
            PlanBlockBody::Why { text, from, place } => {
                let says = PlanSays::Why {
                    text: text.clone(),
                    from: from.clone(),
                };
                self.rows.push(self.row(says).at(self.at(place, text)));
            }
            PlanBlockBody::Steps(steps) => self.steps(steps, false),
            PlanBlockBody::Picture {
                note,
                numbers,
                painted,
                ..
            } => {
                let heading = block.heading.as_deref().unwrap_or_default();
                self.picture(painted, heading, numbers.as_ref(), note.as_ref());
            }
            PlanBlockBody::Facts { facts } => {
                let says = PlanSays::Facts(facts.clone());
                self.rows.push(self.pressed(says, |mut presses| {
                    for (at, fact) in facts.iter().enumerate() {
                        if let Some(evidence) = &fact.evidence {
                            let name = format!("fact:{at}");
                            let label = format!("{}: {}", fact.name, fact.value);
                            presses = presses.evidence(&name, &label, evidence);
                        }
                    }
                    presses
                }));
            }
            PlanBlockBody::First { rows } => {
                for (at, row) in rows.iter().enumerate() {
                    let says = PlanSays::First(Box::new(row.clone()));
                    let put = self.pressed(says, |mut presses| {
                        for (nth, link) in row.links.iter().enumerate() {
                            presses = presses.link(&format!("link:{nth}"), link, &row.what);
                        }
                        presses
                    });
                    let put = put.at(self.at(&row.place, &row.what));
                    self.rows.push(put.top(if at == 0 { 0. } else { 9. }));
                }
            }
            PlanBlockBody::Outcomes { heads, rows, note } => {
                let columns = PlanSays::Columns(heads.clone(), Columns::Outcomes);
                self.rows.push(self.row(columns));
                for row in rows {
                    let says = PlanSays::Outcome(Box::new(row.clone()), heads.clone());
                    let put = self.pressed(says, |presses| match &row.evidence {
                        Some(evidence) => presses.evidence("checked", &row.checked, evidence),
                        None => presses,
                    });
                    self.rows.push(put.at(self.at(&row.place, &row.what)));
                }
                self.in_a_table(rows.len(), note.is_some());
                if let Some(note) = note {
                    let mut note = self.row(PlanSays::Quiet(note.clone()));
                    note.air.line = true;
                    note.air.under = 9.;
                    self.rows.push(note);
                }
            }
            PlanBlockBody::How {
                text,
                parts,
                follow,
                changed,
                place,
            } => {
                let words = text.as_ref().or(block.heading.as_ref());
                let says = PlanSays::How {
                    text: text.clone(),
                    changed: *changed,
                    parts: parts.clone(),
                    follow: follow.clone(),
                };
                let put = self.pressed(says, |mut presses| {
                    for (nth, part) in parts.iter().flat_map(|it| &it.parts).enumerate() {
                        presses = presses.steps(&format!("part:{nth}/"), &part.steps);
                    }
                    for (nth, line) in follow.iter().flat_map(|it| &it.rows).enumerate() {
                        presses = presses.steps(&format!("then:{nth}/"), &line.steps);
                    }
                    presses
                });
                let at = self.at(place, words.map_or("", String::as_str));
                self.rows.push(put.at(at));
            }
            PlanBlockBody::Money(money) => {
                let says = PlanSays::Money(Box::new(money.clone()));
                let put = self.pressed(says, |mut presses| {
                    for (nth, row) in money.rows.iter().enumerate() {
                        presses = presses.steps(&format!("row:{nth}/"), &row.steps);
                    }
                    presses
                });
                self.rows.push(put.at(self.at(&money.place, &money.title)));
            }
            PlanBlockBody::Choices { rows } => {
                for (at, choice) in rows.iter().enumerate() {
                    let put = self.choice(choice);
                    self.rows.push(put.top(if at == 0 { 0. } else { 18. }));
                }
            }
            PlanBlockBody::Risks { heads, rows } => {
                let columns = PlanSays::Columns(heads.clone(), Columns::Risks);
                self.rows.push(self.row(columns));
                for row in rows {
                    let says = PlanSays::Risk(Box::new(row.clone()), heads.clone());
                    let put = self.pressed(says, |presses| presses.steps("", &row.steps));
                    self.rows.push(put.at(self.at(&row.place, &row.what)));
                }
                self.in_a_table(rows.len(), false);
            }
            PlanBlockBody::Limits { groups } => self.limits(groups),
            PlanBlockBody::Nothing { text } => {
                self.rows.push(self.row(PlanSays::Quiet(text.clone())));
            }
            PlanBlockBody::Source { says, missed, link } => {
                let read = [Some(says), missed.as_ref()].into_iter().flatten();
                let read: Vec<&str> = read.map(String::as_str).collect();
                let label = format!("{} {}", read.join(". "), link.label);
                let source = PlanSays::Source {
                    says: says.clone(),
                    missed: missed.clone(),
                    label: link.label.clone(),
                };
                let put = self.pressed(source, |presses| presses.leads("source", &label, &link.to));
                self.rows.push(put);
            }
        }
    }

    /// Lines over the last `rows` rows of the block, which are the ones of a table.
    fn in_a_table(&mut self, rows: usize, goes_on: bool) {
        let from = self.rows.len().saturating_sub(rows);
        let table = self.rows.get_mut(from..).unwrap_or_default();
        let last = table.len().saturating_sub(1);
        for (at, row) in table.iter_mut().enumerate() {
            row.air.line = true;
            row.air.under = 9.;
            row.air.bottom = if at == last && !goes_on { 0. } else { 9. };
        }
    }

    fn choice(&self, choice: &ChoiceView) -> PlanRow {
        let picked = choice.options.iter().find(|option| option.picked);
        // A note on a choice is about what the plan took.
        let words = picked.map_or(&choice.question, |option| &option.name);
        let put = self.pressed(PlanSays::Choice(Box::new(choice.clone())), |presses| {
            let mut presses = presses.steps("", &choice.steps);
            for (nth, option) in choice.options.iter().enumerate() {
                if let Some(link) = &option.link {
                    presses = presses.link(&format!("option:{nth}"), link, &option.name);
                }
            }
            presses
        });
        put.at(self.at(&choice.place, words))
    }

    fn limits(&mut self, groups: &[LimitGroup]) {
        let last = groups.len().saturating_sub(1);
        for (at, group) in groups.iter().enumerate() {
            let last_row = group.rows.len().saturating_sub(1);
            for (nth, row) in group.rows.iter().enumerate() {
                let says = PlanSays::Limit {
                    name: (nth == 0).then(|| group.name.clone()),
                    row: Box::new(row.clone()),
                };
                let words = row.what.as_ref().unwrap_or(&row.says);
                let put = self.pressed(says, |presses| {
                    let presses = presses.steps("", &row.step);
                    match &row.link {
                        Some(link) => presses.link("link", link, words),
                        None => presses,
                    }
                });
                let mut put = put.at(self.at(&row.place, words));
                let parts = at > 0 && nth == 0;
                put.air = Air {
                    line: parts,
                    under: if parts { 9. } else { 0. },
                    top: if nth > 0 { 7. } else { 0. },
                    bottom: if nth == last_row && at != last {
                        9.
                    } else {
                        0.
                    },
                    ..Air::default()
                };
                self.rows.push(put);
            }
        }
    }

    fn picture(
        &mut self,
        painted: &Painted,
        heading: &str,
        numbers: Option<&String>,
        note: Option<&String>,
    ) {
        let drawn = match painted.clone() {
            Painted::Calendar(steps) => {
                self.steps(&steps, true);
                None
            }
            Painted::Words { was, now } => Some(Drawn::Words { was, now }),
            Painted::Screens {
                heads,
                today,
                after,
                choose,
            } => Some(Drawn::Screens(Screens {
                shows: self.case_of(&after),
                heads,
                today,
                after,
                choose,
                numbers: numbers.cloned(),
            })),
            Painted::Parts { parts } => Some(Drawn::Parts(parts)),
            Painted::Stages {
                user,
                flows,
                stages,
            } => Some(Drawn::Stages {
                user,
                flows,
                stages,
                numbers: numbers.cloned(),
            }),
            Painted::Lanes { ticks, lanes } => Some(Drawn::Lanes { ticks, lanes }),
            Painted::Route(map) => Some(Drawn::Route(map)),
            Painted::Amounts { heads, rows, total } => Some(Drawn::Amounts { heads, rows, total }),
            Painted::Tree {
                goal,
                today,
                results,
            } => Some(Drawn::Tree {
                goal,
                today,
                results,
            }),
            Painted::Fork {
                question,
                step,
                branches,
            } => Some(Drawn::Fork {
                question,
                step,
                branches,
            }),
            Painted::Image { svg, says } => Some(Drawn::Image { svg, says }),
        };
        if let Some(drawn) = drawn {
            let drawing = self.drawing(drawn, heading);
            self.rows.push(drawing);
        }
        if let Some(note) = note {
            let note = self.row(PlanSays::Quiet(note.clone()));
            self.rows.push(note.top(9.));
        }
    }

    /// The case of a screen the person chose to see, or the first one.
    fn case_of(&self, cases: &[ScreenCaseView]) -> usize {
        let of = (self.on.entry.clone(), self.block.to_string().into());
        let chosen = self.cases.get(&of);
        let shows = chosen.and_then(|name| cases.iter().position(|case| *case.when == **name));
        shows.unwrap_or_default()
    }

    fn drawing(&self, drawn: Drawn, heading: &str) -> PlanRow {
        let says = PlanSays::Drawing {
            drawn: Box::new(drawn.clone()),
            heading: Words::coded(heading).plain,
        };
        self.pressed(says, |presses| {
            pressed_in(presses, &drawn, |case| Does::ShowCase {
                entry: self.on.entry.clone(),
                block: self.block.to_string().into(),
                case,
            })
        })
    }

    fn steps(&mut self, view: &StepsView, calendar: bool) {
        let lanes = (!view.ticks.is_empty()).then(|| Lanes {
            ticks: view.ticks.clone(),
            now: view.now,
        });
        if lanes.is_some() || !view.key.is_empty() {
            let head = PlanSays::LanesHead {
                key: view.key.clone(),
                lanes: lanes.clone(),
                calendar,
            };
            self.rows.push(self.row(head));
        }
        // The line that goes down through the signs starts at the first one and ends at the last.
        let is_a_sign =
            |row: &StepRow| !matches!(row, StepRow::Phase { .. } | StepRow::Line { .. });
        let first = view.rows.iter().position(is_a_sign);
        let last = view.rows.iter().rposition(is_a_sign);
        for (at, row) in view.rows.iter().enumerate() {
            let along = Along {
                first: first == Some(at),
                last: last == Some(at),
            };
            let line = |is, bars: &[_]| {
                PlanSays::InSteps(Box::new(InSteps {
                    is,
                    bars: bars.to_vec(),
                    lanes: lanes.clone(),
                    along,
                    calendar,
                }))
            };
            let put = match row {
                StepRow::Phase { name } => {
                    let phase = self.row(PlanSays::Phase(name.clone()));
                    phase.top(if at == 0 { 0. } else { 12. }).bottom(2.)
                }
                StepRow::Step(step) => {
                    let says = line(StepsLine::Step(Box::new(step.clone())), &step.bars);
                    let of = PlanEvidence::Step {
                        step: step.step.id.clone(),
                    };
                    self.pressed(says, |presses| {
                        presses.evidence("open", &step.title.text, &of)
                    })
                }
                StepRow::Person {
                    who,
                    what,
                    when,
                    until,
                    past,
                    bars,
                } => {
                    let person = Person {
                        who: who.clone(),
                        what: what.clone(),
                        when: when.clone(),
                        until: *until,
                        past: *past,
                    };
                    self.row(line(StepsLine::Person(Box::new(person)), bars))
                }
                StepRow::After { says, bars } => {
                    self.row(line(StepsLine::After(says.clone()), bars))
                }
                StepRow::Line { says, undo } => self.row(PlanSays::Line {
                    says: says.clone(),
                    undo: *undo,
                }),
            };
            self.rows.push(put);
        }
    }
}

/// What a person presses in a drawing, in the order it is read.
fn pressed_in<'p>(
    mut presses: Presses<'p>,
    drawn: &Drawn,
    case: impl Fn(SharedString) -> Does,
) -> Presses<'p> {
    match drawn {
        Drawn::Parts(parts) => {
            for (nth, part) in parts.iter().enumerate() {
                presses = presses.steps(&format!("part:{nth}/"), &part.steps);
            }
        }
        Drawn::Screens(screens) => {
            let after = screens.after.get(screens.shows).map(|case| &case.screen);
            for (name, screen) in [("today", screens.today.as_ref()), ("after", after)] {
                let items = screen.into_iter().flat_map(|screen| &screen.items);
                for (nth, item) in items.enumerate() {
                    presses = presses.steps(&format!("{name}:{nth}/"), &item.step);
                }
            }
            let cases = screens.after.iter().enumerate();
            for (nth, held) in cases.filter(|_| screens.choose.is_some()) {
                let does = case(held.when.clone().into());
                presses = presses.does(&format!("case:{nth}"), &held.when, does);
            }
        }
        Drawn::Stages { stages, .. } => {
            for (nth, stage) in stages.iter().enumerate() {
                presses = presses.steps(&format!("stage:{nth}/"), &stage.steps);
            }
        }
        Drawn::Lanes { lanes, .. } => {
            for (nth, lane) in lanes.iter().enumerate() {
                presses = presses.steps(&format!("lane:{nth}/"), &lane.steps);
            }
        }
        Drawn::Amounts { rows, total, .. } => {
            for (nth, row) in rows.iter().chain([total]).enumerate() {
                presses = presses.steps(&format!("row:{nth}/"), &row.steps);
            }
        }
        Drawn::Tree { results, .. } => {
            for (nth, result) in results.iter().enumerate() {
                // Two actions of a result can be of one step.
                for (at, action) in result.actions.iter().enumerate() {
                    let scope = format!("result:{nth}/{at}/");
                    presses = presses.steps(&scope, [&action.step]);
                }
            }
        }
        Drawn::Fork { step, .. } => presses = presses.steps("", step),
        Drawn::Words { .. } | Drawn::Route(_) | Drawn::Image { .. } => {}
    }
    presses
}

/// What names a row among the ones of its block, so that it stays the same one as the run moves.
fn name_of(row: &PlanRow, at: usize) -> String {
    if let Some(held) = &row.place {
        let passage = held.place.passage.map(|passage| passage.start);
        let line = passage.map(|start| format!("@{start}")).unwrap_or_default();
        return format!("place:{}{line}", held.place.part);
    }
    match &row.says {
        PlanSays::InSteps(line) => match &line.is {
            StepsLine::Step(step) => format!("step:{}", step.step.id),
            StepsLine::Person(person) => format!("person:{}", person.what),
            StepsLine::After(says) => format!("after:{says}"),
        },
        PlanSays::Phase(name) => format!("phase:{name}"),
        PlanSays::Line { says, .. } => format!("line:{says}"),
        PlanSays::LanesHead { .. } => "lanes".to_string(),
        PlanSays::Columns(..) => "columns".to_string(),
        PlanSays::Drawing { .. } => "drawing".to_string(),
        PlanSays::Quiet(_) => "note".to_string(),
        _ => at.to_string(),
    }
}

/// What stands around a block, by what it is and what is over it.
#[derive(Debug, Clone, Copy)]
struct Around {
    before: f32,
    rule: bool,
    ground: Ground,
    top: f32,
    bottom: f32,
    closes: bool,
    heading: HeadingLook,
    under_the_heading: f32,
}

impl Around {
    fn of(body: &PlanBlockBody, opens: bool, before: Option<&PlanBlock>) -> Self {
        let part = Self {
            before: 0.,
            rule: before.is_some(),
            ground: Ground::Card,
            top: 20.,
            bottom: 18.,
            closes: false,
            heading: HeadingLook::Part,
            under_the_heading: 10.,
        };
        let opening = Self {
            rule: false,
            bottom: 0.,
            heading: HeadingLook::Opening,
            ..part
        };
        // The parts after the opening stand apart from it, unless its last one has a ground.
        let after_facts =
            before.is_some_and(|held| matches!(held.body, PlanBlockBody::Facts { .. }));
        let part = Self {
            before: if after_facts { 18. } else { 0. },
            ..part
        };
        match body {
            PlanBlockBody::Since { .. } | PlanBlockBody::Differs { .. } => Self {
                ground: Ground::Moved,
                top: 12.,
                bottom: 10.,
                closes: true,
                under_the_heading: 4.,
                ..opening
            },
            PlanBlockBody::First { .. } => Self {
                before: 18.,
                rule: true,
                ground: Ground::First,
                top: 12.,
                bottom: 13.,
                heading: HeadingLook::First,
                under_the_heading: 5.,
                ..opening
            },
            PlanBlockBody::Claim { .. } => Self {
                top: 16.,
                ..if opens { opening } else { part }
            },
            PlanBlockBody::Why { .. } => Self {
                top: 7.,
                ..if opens { opening } else { part }
            },
            PlanBlockBody::Nothing { .. } => Self {
                top: 12.,
                bottom: 12.,
                ..part
            },
            PlanBlockBody::Source { .. } => Self {
                top: 0.,
                bottom: 0.,
                ..part
            },
            _ if opens => opening,
            _ => part,
        }
    }
}
