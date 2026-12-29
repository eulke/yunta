//! What stands beside the card of a plan: one of its steps, how each is proven, what the plan
//! touches, what its cost pays for, and where it comes from.
//!
//! What a pane says in words comes made with the plan. The code of a step, its proofs and its
//! limits are the plan's own. What names other steps opens them: by its row where it names one,
//! and by a row for each where it names more.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use surco_tokens::Tone;
use yunta_domain::document::Part;
use yunta_domain::id::{Digest, TaskId};
use yunta_domain::plan::card::{
    CostPane, PlanCard, SourcesPane, StepPane, StepRef, TouchRow, TouchesPane, UnplannedView,
};
use yunta_domain::plan::{PlanShape, PlanStep, PlannedPiece, Touch};
use yunta_protocol::thread::RunPlan;
use yunta_protocol::views::FindingView;
use yunta_render::plan::drawing;
use yunta_render::run_window::evidence::{
    finding_is_about, heading, name_of_the_cost, proof_files_of, proves_of, NO_STEP,
};

use super::super::pen::{after, flow, indented};
use super::super::plan::undo_sign;
use super::super::plan::words::{self, Lines, Words};
use super::super::thread;
use super::{Tells, INSIDE};
use crate::state::run::evidence::{About, Evidence, Item, ItemAct, Mark};
use crate::state::run::laid::{Memo, Row};
use crate::state::run::plan::Work;
use crate::state::run::RunScreen;

/// What rests folded in a step until somebody asks for it: all that proves it.
const PROOF: &str = "proof";

/// What the pane of a plan is named, in the words the plan has for it.
pub(super) fn title(screen: &RunScreen, about: &About) -> String {
    let read = about
        .plan()
        .and_then(|document| screen.reads.plan(document));
    match about {
        About::Step { document, step } => {
            let pane = read.and_then(|read| pane_of(read, step));
            let pane = pane.map(|pane| pane.title.clone());
            // Its card has the same words while the plan is on its way.
            let card = screen.card_of(document).into_iter();
            let line = card
                .flat_map(PlanCard::steps)
                .find(|line| line.step.id == *step);
            let line = line.map(|line| format!("{}. {}", line.step.number, line.title.text));
            pane.or(line).unwrap_or_else(|| step.to_string())
        }
        About::Touches { .. } => heading::TOUCHES.to_string(),
        About::Cost { document } => {
            let title = read.map(|read| read.panes.cost.title.clone());
            let card = screen.card_of(document);
            title
                .or_else(|| card.and_then(name_of_the_cost))
                .unwrap_or_default()
        }
        About::Sources { .. } => heading::SOURCES.to_string(),
        _ => heading::PROOFS.to_string(),
    }
}

fn pane_of<'a>(read: &'a RunPlan, step: &TaskId) -> Option<&'a StepPane> {
    let mut steps = read.panes.steps.iter();
    steps.find(|pane| pane.step.id == *step)
}

fn planned<'a>(read: &'a RunPlan, step: &TaskId) -> Option<&'a PlanStep> {
    read.plan.steps.iter().find(|held| held.id == *step)
}

fn lines_of(lines: Lines) -> impl Iterator<Item = Line<'static>> {
    words::rows(lines).into_iter().map(|row| row.line)
}

impl<'a> Tells<'a> {
    pub(super) fn plan(&mut self, memo: &mut Memo, about: &'a About) {
        let Some(document) = about.plan() else {
            return;
        };
        let held = self.screen.reads.plans.get(document);
        let Some(read) = self.read(held, "the plan") else {
            return;
        };
        match about {
            About::Step { step, .. } => match pane_of(read, step) {
                Some(pane) => self.step(memo, document, read, pane),
                None => self.quiet(NO_STEP),
            },
            About::Proofs { .. } => self.proofs(document, read),
            About::Touches { .. } => self.touches(document, read, &read.panes.touches),
            About::Cost { .. } => self.cost(document, read, &read.panes.cost),
            About::Sources { .. } => self.sources(&read.panes.sources),
            About::File { .. } | About::Findings | About::Record(_) => {}
        }
    }

    fn words(&self) -> Words<'a> {
        Words::new(self.pen.theme)
    }

    /// One thing in `lines`, and what Enter does on it.
    fn thing(&mut self, lines: Lines, does: Option<ItemAct>) {
        self.item(Item {
            rows: lines_of(lines).collect(),
            does,
            ..Item::default()
        });
    }

    /// The names of the code in a list, each on its own.
    fn names(&mut self, title: &str, names: &[String]) {
        if names.is_empty() {
            return;
        }
        self.heading(title);
        for name in names {
            self.name_of_code(name);
        }
    }

    fn name_of_code(&mut self, name: &str) {
        self.lines(self.pen.verbatim(name, self.pen.theme.primary()), None);
    }

    fn says(&mut self, title: &str, says: &[String]) {
        for (at, says) in says.iter().enumerate() {
            if at == 0 {
                self.heading(title);
            }
            self.say(says);
        }
    }

    // One step.

    fn step(&mut self, memo: &mut Memo, document: &Digest, read: &'a RunPlan, pane: &'a StepPane) {
        let id = &pane.step.id;
        let part = Part::Step { step: id.clone() };
        let mark = Mark {
            part: part.clone(),
            document: Some(document.clone()),
            line: None,
            removed: false,
            words: planned(read, id)
                .map_or(&pane.title, |step| &step.title)
                .clone(),
        };
        self.lines(self.pen.body(&pane.does), Some(&mark));
        let theme = self.pen.theme;
        let (sign, tone) = undo_sign(theme, pane.undo.undo);
        let says = pane.says.iter();
        let says = says.fold(self.words(), |line, says| line.dot().quiet(says));
        let undo = format!("{sign}\u{a0}{}", pane.undo.says);
        let says = says.dot().tone(tone, &undo).wrapped(self.pen.cells);
        self.lines(lines_of(says).collect(), Some(&mark));
        if let Some(why) = &pane.left_out {
            self.lines(self.pen.body(why), Some(&mark));
        }
        self.notes(&part, None);
        if let Some(wording) = &pane.wording {
            self.heading(&self.pen.clean(&wording.title));
            // Word for word, so what stands between backticks keeps them.
            let pen = self.pen.narrower(INSIDE);
            for paragraph in wording.text.split('\n') {
                let words = Span::styled(pen.clean(paragraph), theme.body());
                let rows = indented(INSIDE, flow(vec![words], pen.cells, 0));
                self.lines(rows.into_iter().map(|row| row.line).collect(), None);
            }
        }
        self.changes(document, pane);
        for also in &pane.also {
            self.unplanned(also);
        }
        self.says(heading::LEAVES, pane.leaves.as_slice());
        self.says(heading::RISKS, &pane.risks);
        self.says(heading::CHOICES, &pane.choices);
        if let Some(step) = planned(read, id) {
            self.what_the_plan_says(document, read, step);
        }
        self.what_was_said(memo, document, id);
    }

    fn changes(&mut self, document: &Digest, pane: &'a StepPane) {
        for (at, file) in pane.changes.iter().enumerate() {
            if at == 0 {
                self.heading(heading::CHANGES);
            } else {
                self.space();
            }
            let part = Part::Change {
                step: pane.step.id.clone(),
                path: file.path.clone(),
            };
            self.name_of_code(&file.path);
            for piece in &file.pieces {
                match piece {
                    PlannedPiece::Code { from, code, what } => {
                        if let Some(what) = what {
                            self.say(what);
                        }
                        self.planned_code(*from as usize, code, &part, document);
                    }
                    PlannedPiece::Words { .. } => self.words_of_a_change(document, piece, &part),
                }
            }
            self.notes(&part, None);
        }
    }

    /// A change with no code, which is quoted by its own words.
    fn words_of_a_change(&mut self, document: &Digest, piece: &PlannedPiece, part: &Part) {
        for (line, words) in piece.lines() {
            let mark = Mark {
                part: part.clone(),
                document: Some(document.clone()),
                line: Some(line),
                removed: false,
                words: words.to_string(),
            };
            self.lines(self.pen.body(words), Some(&mark));
            self.notes(part, Some(line));
        }
    }

    /// A file the step changed that its plan does not name, or one it went on without.
    fn unplanned(&mut self, one: &UnplannedView) {
        self.heading(&self.pen.clean(&one.heading));
        let path = one.path.clone();
        if one.changed {
            let about = About::File { path };
            let link = self
                .pen
                .verbatim(&one.path, self.pen.theme.tone(Tone::Accent));
            self.press(link, ItemAct::Open(Box::new(Evidence::new(about))));
        } else {
            self.name_of_code(&path);
        }
        for says in [&one.why, &one.review].into_iter().flatten() {
            self.say(says);
        }
    }

    /// What only the plan itself says of a step: its proof, its limits and what it is built on.
    fn what_the_plan_says(&mut self, document: &Digest, read: &'a RunPlan, step: &'a PlanStep) {
        if let Some(first) = proves_of(step, read).first() {
            self.space();
            let theme = self.pen.theme;
            let is_open = self.shows_the_proof(step);
            let sign = if is_open {
                theme.closes_glyph()
            } else {
                theme.opens_glyph()
            };
            let title = self.words().strong(heading::PROOF).plain(" ");
            let title = title.plain(&first.proves).plain("\u{a0}").quiet(sign);
            let title = title.wrapped(self.pen.cells);
            let turn = ItemAct::Fold {
                name: PROOF.to_string(),
                open: !is_open,
            };
            self.thing(title, Some(turn));
            if is_open {
                self.proves(document, read, step);
            }
        }
        if let Some(why) = &step.unproven {
            match step.criteria.is_empty() {
                true => self.heading(heading::PROOF),
                false => self.space(),
            }
            self.say(why);
        }
        let about: Vec<&FindingView> = (self.found().into_iter())
            .filter(|finding| !finding.settled && finding_is_about(finding, step))
            .collect();
        for (at, finding) in about.into_iter().enumerate() {
            if at == 0 {
                self.heading(heading::FINDINGS);
            }
            self.rows(thread::finding_rows(self.pen, "", finding));
        }
        self.list(heading::INVARIANTS, &step.invariants);
        self.names(heading::SCOPE, &step.scope);
        for (at, name) in step.uses.iter().enumerate() {
            if at == 0 {
                self.heading(heading::USES);
            }
            match read.plan.shapes.iter().find(|shape| shape.name == *name) {
                Some(shape) => self.shape(document, shape),
                None => self.name_of_code(name),
            }
        }
        let shapes = read.plan.shapes.iter();
        let shapes = shapes.filter(|shape| shape.owner == step.id);
        for (at, shape) in shapes.enumerate() {
            if at == 0 {
                self.heading(heading::SHAPES);
            }
            self.shape(document, shape);
        }
        self.says(heading::NOTES, step.notes.as_slice());
    }

    /// Whether the proof of `step` is open. It opens by itself for who comes to a line of it, and
    /// for the notes on it.
    fn shows_the_proof(&self, step: &PlanStep) -> bool {
        let is_of_it = |part: &Part| match part {
            Part::Proof { step: of } | Part::ProofFile { step: of, .. } => *of == step.id,
            _ => false,
        };
        let aims = self
            .open
            .aim
            .as_ref()
            .is_some_and(|aim| is_of_it(&aim.part));
        let notes = self.screen.window.notes(self.open.about.plan());
        let is_noted = notes.iter().any(|note| is_of_it(&note.part));
        self.open.is_unfolded(PROOF, aims || is_noted)
    }

    /// A type or a signature the plan fixes, for its steps to agree on.
    fn shape(&mut self, document: &Digest, shape: &PlanShape) {
        let named = self.words().strong(&shape.name).plain(" in ");
        let named = named.strong(&shape.file).wrapped(self.pen.cells);
        self.thing(named, None);
        if let Some(code) = &shape.code {
            let part = Part::Shape {
                name: shape.name.clone(),
            };
            self.planned_code(1, code, &part, document);
            self.notes(&part, None);
        }
    }

    fn what_was_said(&mut self, memo: &mut Memo, document: &Digest, step: &TaskId) {
        let Work {
            sessions,
            is_working,
        } = self.screen.work_on(document, step);
        let Some(last) = sessions.last() else {
            return;
        };
        self.heading(heading::TALK);
        for session in &sessions {
            let works = is_working && session == last;
            let pieces = thread::talk(self.screen, memo, self.pen, &sessions, session, works);
            for piece in pieces {
                self.rows(piece.rows.iter().cloned());
            }
        }
    }

    // How each step is proven.

    fn proofs(&mut self, document: &Digest, read: &'a RunPlan) {
        for pane in &read.panes.steps {
            let step = planned(read, &pane.step.id);
            let step = step.filter(|it| !it.criteria.is_empty() || it.unproven.is_some());
            let Some(step) = step else {
                continue;
            };
            self.space();
            let number = pane.step.number.to_string();
            let title = self.words().tone(Tone::Accent, &number).apart();
            let title = title.strong(&step.title).wrapped(self.pen.cells);
            let opens = Self::opens(document, &pane.step);
            self.thing(title, Some(opens));
            if let Some(why) = &step.unproven {
                self.say(why);
            }
            self.proves(document, read, step);
        }
    }

    /// What each check of a step proves, how it was before the work, and the files that show it.
    fn proves(&mut self, document: &Digest, read: &'a RunPlan, step: &'a PlanStep) {
        let part = Part::Proof {
            step: step.id.clone(),
        };
        for (line, criterion) in (1..).zip(proves_of(step, read)) {
            let theme = self.pen.theme;
            let pen = self.pen.narrower(INSIDE);
            let sign = Span::styled(format!("{} ", theme.sep()), theme.muted());
            let mut rows = after(sign, pen.body(&criterion.proves));
            let code = Style {
                fg: theme.primary().fg,
                ..theme.muted()
            };
            rows.extend(indented(INSIDE, pen.verbatim(&criterion.how, code)));
            if let Some(before) = &criterion.before {
                rows.extend(indented(INSIDE, pen.muted(before)));
            }
            self.item(Item {
                rows: rows.into_iter().map(|row| row.line).collect(),
                mark: Some(Mark {
                    part: part.clone(),
                    document: Some(document.clone()),
                    line: Some(line),
                    removed: false,
                    words: criterion.proves,
                }),
                does: None,
                still: false,
            });
            self.notes(&part, Some(line));
        }
        self.notes(&part, None);
        for (path, source) in proof_files_of(step, read) {
            self.space();
            self.name_of_code(path);
            let part = Part::ProofFile {
                step: step.id.clone(),
                path: path.to_string(),
            };
            self.proof_file(path, source, &part, document);
        }
    }

    // What it touches, what it costs and where it comes from.

    fn opens(document: &Digest, step: &StepRef) -> ItemAct {
        ItemAct::Open(Box::new(Evidence::new(About::Step {
            document: document.clone(),
            step: step.id.clone(),
        })))
    }

    /// `lines`, which open the step they name, or a row for each step where there are more.
    fn about_steps(&mut self, document: &Digest, read: &RunPlan, lines: Lines, steps: &[StepRef]) {
        if let [step] = steps {
            return self.thing(lines, Some(Self::opens(document, step)));
        }
        self.thing(lines, None);
        for step in steps {
            let title = pane_of(read, &step.id).map(|pane| pane.title.as_str());
            let title = title.unwrap_or(step.id.as_str());
            let link = self.pen.theme.tone(Tone::Accent);
            let title = indented(INSIDE, self.pen.narrower(INSIDE).prose(title, link));
            let title = title.into_iter().map(|row: Row| row.line).collect();
            self.press(title, Self::opens(document, step));
        }
    }

    fn touches(&mut self, document: &Digest, read: &RunPlan, touches: &TouchesPane) {
        for row in &touches.rows {
            self.space();
            self.touch(document, read, row, true);
        }
        if !touches.outside.is_empty() || touches.nothing_outside.is_some() {
            self.heading(heading::OUTSIDE);
        }
        for (at, row) in touches.outside.iter().enumerate() {
            if at > 0 {
                self.space();
            }
            self.touch(document, read, row, false);
        }
        if let Some(nothing) = &touches.nothing_outside {
            self.say(nothing);
        }
    }

    /// One thing the plan touches. `is_file` says that its name is a path.
    fn touch(&mut self, document: &Digest, read: &RunPlan, row: &TouchRow, is_file: bool) {
        let tone = match row.touch {
            Touch::New => Tone::Success,
            Touch::Changes => Tone::Info,
            Touch::Reads => Tone::Muted,
        };
        let what = if is_file {
            // Its name is one word, whatever it has in it.
            self.words().strong(&row.what.replace('`', ""))
        } else {
            self.words().plain(&row.what)
        };
        let what = match row.steps.as_slice() {
            [_] => what.apart().drawn(&drawing::naming(&row.steps), |_| None),
            _ => what,
        };
        let mut lines = self.words().tone(tone, &row.says).wrapped(self.pen.cells);
        let cells = self.pen.cells.saturating_sub(INSIDE);
        let mut says = what.wrapped(cells);
        if let Some(note) = &row.note {
            says.extend(self.words().quiet(note).wrapped(cells));
        }
        lines.extend(words::indented(INSIDE, says));
        self.about_steps(document, read, lines, &row.steps);
    }

    fn cost(&mut self, document: &Digest, read: &RunPlan, cost: &CostPane) {
        let mut named = cost.rows.clone();
        for row in named.iter_mut().filter(|row| row.steps.len() > 1) {
            // Each has a row of its own under the bar.
            row.steps.clear();
        }
        let bars = drawing::each_amount(&named, self.pen.cells);
        for (row, bar) in cost.rows.iter().zip(bars) {
            let lines = bar.iter();
            let lines = lines.map(|runs| self.words().drawn(runs, |_| None).line());
            let lines = lines.collect();
            self.about_steps(document, read, lines, &row.steps);
        }
        if !cost.rows.is_empty() {
            self.space();
        }
        for note in &cost.notes {
            self.quiet(note);
        }
    }

    fn sources(&mut self, sources: &SourcesPane) {
        self.list(heading::READ, &sources.read);
        self.list(heading::MISSED, &sources.missed);
        self.says(heading::PLANNED_BY, sources.planned_by.as_slice());
    }
}
