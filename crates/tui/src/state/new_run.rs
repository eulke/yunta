//! The New run screen in the terminal: where the focus is, which picker is open, and what each key
//! does there.
//!
//! [`yunta_render::new_run::NewRun`] holds what a person wrote and picked and every rule about it.
//! This module turns keys into its actions, sends the calls it answers with, and takes each answer
//! of the daemon to the screen that asked. A rule about a request belongs in that model, where the
//! desktop reads it too; here belongs only what a terminal has: a focus that walks, a text cursor,
//! and lists to go down.
//!
//! [`NewRuns`] keeps one screen per project and one per correction, so leaving a draft for another
//! project, or for a correction, loses nothing. A picker is a [`Menu`] and its [`Row`]s are read
//! from the model each time, so a row never shows what the model no longer holds: to add a picker,
//! add its menu and say its rows in [`NewRunScreen::rows_of`].
//!
//! [`Menu::Limit`] is the one with no rows: its two amounts are texts, and its cursor says which of
//! them is being written.
//!
//! The model picker lives in the model from the pill to its close. The rows of a run with several
//! are a menu like any other, [`Menu::Models`]; the models of one of them are
//! [`super::model_picker`]'s, so [`NewRunScreen::open_models`] says which of the two is on
//! display.

use std::collections::BTreeMap;

use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::id::RunId;
use yunta_domain::id::Timestamp;
use yunta_domain::spend::Measure;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{Method, Refresh};
use yunta_protocol::usage::WorkflowUsageView;
use yunta_protocol::views::{
    PreflightReport, ProjectView, ProviderModelsView, RemediationAction, RunView,
    WorkflowSummaryView,
};
use yunta_render::model_picker::PickerAction;
pub(crate) use yunta_render::new_run::Field;
use yunta_render::new_run::{
    projects_to_pick, Action, BoxText, Call, Control, FieldView, Focus, ListedProject, ModelPicker,
    ModelsAction, NewRun, Notice, PillKind, PillState, Question, Reaction, Remedy, RowModels, Said,
    StepModels, Target, WayOut, DECIDE_EARLY, INCLUDE_UNCOMMITTED,
};
use yunta_render::plan::goes_on_lines;

use super::model_lists::ask;
use super::model_picker::{as_open, ModelKeys, Step};
use super::{InitPreview, ScreenId, StartsAt, TuiApp, UpdateOutcome};
use crate::intent::{Effect, NewRunId, SettingsScope, TextEditBuffer};

/// The widest the screen gets: past this a person loses the line they are reading.
const SCREEN_CELLS: usize = 100;

/// The most rows a box shows of its text: enough to read a request whole and still leave the pills
/// and the summary on the smallest terminal.
pub(crate) const TEXT_ROWS: usize = 8;

/// The cells a box spends on each side of its text: a margin, the border and two of padding.
pub(crate) const BOX_SIDE: usize = 4;

/// The cells between the labels of the fields and their values.
pub(crate) const LABEL_GAP: usize = 2;

/// The widest a field's label gets, so its value keeps more than half of the smallest terminal.
const LABEL_CELLS: usize = 22;

/// The cells an amount of the limit is written in: `$1000000` and `1000000000` with room to see
/// that it goes on.
pub(crate) const AMOUNT_CELLS: usize = 12;

/// The widest a picker gets: a workflow's description reads in two rows and the eye still finds
/// the value at the right end.
pub(crate) const PICKER_CELLS: usize = 72;

/// The cells a picker spends on each side: the border and one of padding.
pub(crate) const PICKER_SIDE: usize = 2;

/// Every New run screen the terminal holds, and the one on display.
#[derive(Debug, Clone)]
pub struct NewRuns {
    /// The screen of the project the terminal was opened in.
    opened: NewRunScreen,
    others: BTreeMap<NewRunId, NewRunScreen>,
    current: NewRunId,
    /// The project a person chose last, which the next New run opens on.
    chosen: Option<String>,
    /// The projects the daemon offers.
    projects: Vec<ListedProject>,
    /// The project the terminal was opened in, once the daemon says which it is.
    opened_project: Option<ListedProject>,
}

impl Default for NewRuns {
    fn default() -> Self {
        Self {
            opened: NewRunScreen::of(NewRun::new(Target::default()), None),
            others: BTreeMap::new(),
            current: NewRunId::Project(None),
            chosen: None,
            projects: Vec::new(),
            opened_project: None,
        }
    }
}

impl NewRuns {
    pub(crate) fn current(&self) -> &NewRunScreen {
        self.get(&self.current).unwrap_or(&self.opened)
    }

    fn current_mut(&mut self) -> &mut NewRunScreen {
        self.others
            .get_mut(&self.current)
            .unwrap_or(&mut self.opened)
    }

    fn get(&self, id: &NewRunId) -> Option<&NewRunScreen> {
        match id {
            NewRunId::Project(None) => Some(&self.opened),
            _ => self.others.get(id),
        }
    }

    fn get_mut(&mut self, id: &NewRunId) -> Option<&mut NewRunScreen> {
        match id {
            NewRunId::Project(None) => Some(&mut self.opened),
            _ => self.others.get_mut(id),
        }
    }

    /// Whether there is another project to go to, so the title offers the list.
    pub(crate) fn offers_projects(&self) -> bool {
        let mut rows = self.project_rows().into_iter();
        rows.any(|row| row.sign != RowSign::Choice(true))
    }

    fn ids(&self) -> Vec<NewRunId> {
        let others = self.others.keys().cloned();
        std::iter::once(NewRunId::Project(None))
            .chain(others)
            .collect()
    }

    /// The screens whose lists come from `project`.
    fn of_project(&self, project: Option<&str>) -> Vec<NewRunId> {
        std::iter::once((&NewRunId::Project(None), &self.opened))
            .chain(&self.others)
            .filter(|(_, screen)| screen.project.as_deref() == project)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The projects to pick from: the ones the daemon offers and the one the terminal was opened
    /// in, whose requests name none.
    fn project_rows(&self) -> Vec<Row> {
        let opened = self.opened_name().unwrap_or_default();
        let unlisted = self.opened_project.iter();
        let unlisted = unlisted.filter(|_| !self.projects.iter().any(|p| p.name == opened));
        let listed = unlisted.chain(&self.projects).cloned().collect();
        let in_use = self.chosen.as_deref().unwrap_or(opened);
        let projects = projects_to_pick(listed, in_use);
        projects
            .iter()
            .map(|listed| {
                let project = (listed.name != opened).then(|| listed.name.clone());
                Row {
                    sign: RowSign::Choice(self.chosen == project),
                    takes: Some(Take::Project(project)),
                    ..Row::of(listed.picker_label(&projects))
                }
            })
            .collect()
    }

    /// The name of the project the terminal was opened in.
    pub(crate) fn opened_name(&self) -> Option<&str> {
        let opened = self.opened_project.as_ref();
        opened.map(|project| project.name.as_str())
    }
}

/// Where the focus is on a New run screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    /// The project in the title.
    Project,
    /// The branch in the title.
    StartFrom,
    /// The text or a field of the box.
    Field(Field),
    /// The offer to write a text the workflow does not ask for.
    Offer,
    WayOut(WayOut),
    Pill(PillKind),
    Details,
    /// One of the recent runs, from the top.
    Recent(usize),
}

/// What the terminal puts on a screen beside what the model says.
#[derive(Debug, Clone, Default)]
struct Beside {
    /// The ways out of what stops the start, the model's among them.
    ways_out: Vec<WayOut>,
    picks_project: bool,
}

/// One New run screen: the shared model and what only a terminal needs beside it.
#[derive(Debug, Clone)]
pub(crate) struct NewRunScreen {
    pub(crate) run: NewRun,
    /// The project its lists and requests name; `None` is the one the terminal was opened in.
    project: Option<String>,
    pub(crate) place: Place,
    /// The text of the field being written, as the person left it: the model trims what it holds,
    /// and the space before the next word is not the model's to take.
    pub(crate) editor: TextEditBuffer,
    pub(crate) picker: Option<Picker>,
    pub(crate) details: bool,
    /// The words the person brought from the window of the run it follows. Coming back with the
    /// same ones leaves what they wrote here since.
    brought: String,
}

/// The list open over the screen.
#[derive(Debug, Clone)]
pub(crate) struct Picker {
    pub(crate) menu: Menu,
    /// The list this one was opened from, and the row to go back to.
    back: Option<(Menu, usize)>,
    pub(crate) cursor: usize,
    /// What the workflows are filtered by.
    pub(crate) search: TextEditBuffer,
    /// Where the keys are in the models of a row.
    pub(crate) models: ModelKeys,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Menu {
    Projects,
    StartFrom,
    Workflows,
    /// The rows of the run with their model, or the models of the row the person went into.
    Models,
    Decisions,
    /// What the run may use: the cost, then the tokens.
    Limit,
    /// The answers of one gate.
    Answers(String),
    Options,
    /// The values of one input offered as a choice.
    Values(String),
    /// The text of one option.
    Text(String),
}

/// One row of a picker.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Row {
    pub(crate) above: Above,
    pub(crate) sign: RowSign,
    pub(crate) label: String,
    /// At the right end of the row.
    pub(crate) value: String,
    pub(crate) state: PillState,
    /// Under the label.
    pub(crate) detail: String,
    /// What is wrong with it, under the rest.
    pub(crate) words: Option<String>,
    /// What Enter does on it. A row with nothing to take is read and passed over.
    pub(crate) takes: Option<Take>,
}

/// What stands between a row and the one above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Above {
    Nothing,
    Gap,
    /// A line across the list.
    Line,
    Heading(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowSign {
    None,
    /// One of several, and whether it is the one in force.
    Choice(bool),
    /// On or off by itself.
    Check(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Take {
    Act(Action, After),
    /// Opens the choices the row holds, in the same place.
    Open(Menu),
    Project(Option<String>),
}

/// Where a person is after taking a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum After {
    Stay,
    /// In the list this one was opened from, or at what opened it.
    Back,
    /// In the models of the row, which take the place of the list.
    Models,
    /// Writing.
    Text,
}

impl Row {
    fn of(label: &str) -> Self {
        Self {
            above: Above::Nothing,
            sign: RowSign::None,
            label: label.to_string(),
            value: String::new(),
            state: PillState::Default,
            detail: String::new(),
            words: None,
            takes: None,
        }
    }

    pub(crate) const fn opens(&self) -> bool {
        matches!(self.takes, Some(Take::Open(_)))
    }
}

impl Picker {
    fn new(menu: Menu, back: Option<(Menu, usize)>, cursor: usize) -> Self {
        Self {
            menu,
            back,
            cursor,
            search: TextEditBuffer::new(),
            models: ModelKeys::default(),
        }
    }

    /// Whether closing it goes back to the list it was opened from.
    pub(crate) const fn opened_from_a_list(&self) -> bool {
        self.back.is_some()
    }
}

impl NewRunScreen {
    fn of(run: NewRun, project: Option<String>) -> Self {
        let mut screen = Self {
            run,
            project,
            place: Place::Offer,
            editor: TextEditBuffer::new(),
            picker: None,
            details: false,
            brought: String::new(),
        };
        screen.stand(screen.home());
        screen
    }

    /// Whether it follows an earlier run, so its project and its workflow are that run's.
    pub(crate) fn follows(&self) -> bool {
        let mut pills = self.run.pills().into_iter();
        pills.any(|pill| pill.kind == PillKind::Workflow && !pill.opens)
    }

    // The places of the screen.

    /// Every place, one list per row, in reading order.
    fn places(&self, beside: &Beside) -> Vec<Vec<Place>> {
        let title = self.run.title();
        let mut picks = Vec::new();
        if beside.picks_project {
            picks.push(Place::Project);
        }
        if title.from.is_some() {
            picks.push(Place::StartFrom);
        }
        let mut rows = vec![picks];
        let fields = self.run.fields().into_iter();
        rows.extend(fields.map(|field| vec![Place::Field(Field::Input(field.input))]));
        rows.push(vec![match self.run.text_box() {
            BoxText::Shown(_) => Place::Field(Field::Text),
            BoxText::Offered(_) => Place::Offer,
        }]);
        let ways_out = beside.ways_out.iter().cloned();
        rows.push(ways_out.map(Place::WayOut).collect());
        let pills = self.run.pills().into_iter().filter(|pill| pill.opens);
        rows.push(pills.map(|pill| Place::Pill(pill.kind)).collect());
        if self.run.outline().is_some() {
            rows.push(vec![Place::Details]);
        }
        let recent = 0..self.run.recent_runs().len();
        rows.extend(recent.map(|at| vec![Place::Recent(at)]));
        rows.retain(|row| !row.is_empty());
        rows
    }

    /// Where a person starts: in the text or the first field, or on the pills of a workflow that
    /// asks for nothing.
    fn home(&self) -> Place {
        if matches!(self.run.text_box(), BoxText::Shown(_)) {
            return Place::Field(Field::Text);
        }
        if let Some(field) = self.run.fields().into_iter().next() {
            return Place::Field(Field::Input(field.input));
        }
        let mut pills = self.run.pills().into_iter().filter(|pill| pill.opens);
        pills
            .next()
            .map_or(Place::Offer, |pill| Place::Pill(pill.kind))
    }

    /// Moves the focus to `place`, with the cursor at the end of the text it holds.
    fn stand(&mut self, place: Place) {
        self.place = place;
        self.load_editor();
    }

    fn load_editor(&mut self) {
        let field = self.written();
        let text = field.as_ref().map(|field| self.text_of(field));
        self.editor = TextEditBuffer::from_lines(&text.unwrap_or_default());
        // A person who opens an amount writes another one, and does not add digits to it.
        if matches!(field, Some(Field::Limit(_))) {
            self.editor.select_all();
        }
    }

    fn focus_on(&mut self, focus: Focus) {
        self.picker = None;
        let field = match focus {
            Focus::WayOut(way_out) => return self.stand(Place::WayOut(way_out)),
            Focus::Field(field) => field,
        };
        let option = match &field {
            Field::Text => None,
            Field::Limit(measure) => {
                let at = Measure::ALL.iter().position(|it| it == measure);
                self.place = Place::Pill(PillKind::Limit);
                self.picker = Some(Picker::new(Menu::Limit, None, at.unwrap_or(0)));
                return self.load_editor();
            }
            Field::Input(name) => {
                let options = self.run.options();
                options.iter().position(|option| option.input == *name)
            }
        };
        let Some(at) = option else {
            return self.stand(Place::Field(field));
        };
        self.place = Place::Pill(PillKind::Options);
        self.picker = Some(Picker::new(Menu::Options, None, at));
        if let Some(Take::Open(menu)) = self.row().and_then(|row| row.takes) {
            self.open(menu);
        }
    }

    /// Puts the focus and the open picker on something that is still there, and brings to the
    /// editor what the model says of its field, once a step or an answer changed what the screen
    /// holds.
    fn settle(&mut self, beside: &Beside) {
        let there = |place: &Place| self.places(beside).iter().flatten().any(|p| p == place);
        if !there(&self.place) {
            self.picker = None;
            self.stand(self.home());
        }
        let listed = self.picker.as_ref().and_then(|picker| {
            let rows = self.rows_of(&picker.menu, picker.search.as_str())?;
            Some(match picker.menu {
                Menu::Projects | Menu::Limit => picker.cursor,
                // The rows wait for the person to come back to the one they went into.
                Menu::Models if self.open_models().is_some() => picker.cursor,
                _ => stop_from(&rows, picker.cursor).unwrap_or(0),
            })
        });
        match (&mut self.picker, listed) {
            (Some(picker), Some(cursor)) => picker.cursor = cursor,
            (Some(_), None) => {
                self.picker = None;
                self.load_editor();
            }
            (None, _) => {}
        }
        if let Some(field) = self.written() {
            if self.text_of(&field).trim() != self.editor.as_str().trim() {
                self.load_editor();
            }
        }
    }

    // What is written.

    /// The field a printable key writes into.
    pub(crate) fn written(&self) -> Option<Field> {
        let field = match (&self.picker, &self.place) {
            (Some(picker), _) => match &picker.menu {
                Menu::Text(input) => return Some(Field::Input(input.clone())),
                Menu::Limit => return Measure::ALL.get(picker.cursor).copied().map(Field::Limit),
                _ => return None,
            },
            (None, Place::Field(field)) => field,
            (None, _) => return None,
        };
        let text = match field {
            Field::Text => true,
            // Only its picker writes it.
            Field::Limit(_) => false,
            Field::Input(name) => self.input(name).is_some_and(|input| {
                matches!(input.control, Control::ShortText | Control::LongText)
            }),
        };
        text.then(|| field.clone())
    }

    /// Whether a printable key belongs to the screen: a person is writing, or a list is open.
    fn takes_keys(&self) -> bool {
        !self.run.is_starting() && (self.picker.is_some() || self.written().is_some())
    }

    fn input(&self, name: &str) -> Option<FieldView> {
        let views = self.run.fields().into_iter().chain(self.run.options());
        let mut named = views.filter(|view| view.input == name);
        named.next()
    }

    fn text_of(&self, field: &Field) -> String {
        match field {
            Field::Text => match self.run.text_box() {
                BoxText::Shown(text) => text.text,
                BoxText::Offered(_) => String::new(),
            },
            Field::Input(name) => self.input(name).map(|input| input.text).unwrap_or_default(),
            Field::Limit(measure) => {
                let fields = self.run.limit_picker().into_iter();
                let mut fields = fields.flat_map(|picker| picker.fields);
                let field = fields.find(|field| field.measure == *measure);
                field.map(|field| field.text).unwrap_or_default()
            }
        }
    }

    /// Whether `field` holds more than one line.
    fn takes_lines(&self, field: &Field) -> bool {
        match field {
            Field::Text => true,
            Field::Limit(_) => false,
            Field::Input(name) => self
                .input(name)
                .is_some_and(|input| input.control == Control::LongText),
        }
    }

    /// The width the labels of the box's fields take.
    pub(crate) fn label_cells(&self) -> usize {
        let labels = self.run.fields().into_iter();
        labels
            .map(|field| crate::geometry::display_width(&field.label))
            .max()
            .map_or(0, |widest| widest.min(LABEL_CELLS))
    }

    /// The width `field` wraps at, in a terminal of `cols`.
    pub(crate) fn text_cells(&self, field: &Field, cols: usize) -> usize {
        let inside = screen_cells(cols).saturating_sub(2 * BOX_SIDE);
        let cells = match field {
            Field::Limit(_) => AMOUNT_CELLS,
            _ if self.picker.is_some() => picker_cells(cols) - 2 * PICKER_SIDE,
            Field::Text => inside,
            Field::Input(_) => inside.saturating_sub(self.label_cells() + LABEL_GAP),
        };
        cells.max(1)
    }

    /// Lets `edit` change the text being written, and says the action it makes.
    fn write(
        &mut self,
        cols: usize,
        edit: impl FnOnce(&mut TextEditBuffer, Option<usize>) -> bool,
    ) -> Option<Option<Action>> {
        let field = self.written()?;
        let cells = self.text_cells(&field, cols);
        let before = self.editor.as_str().to_string();
        let wrap = self.takes_lines(&field).then_some(cells);
        if !edit(&mut self.editor, wrap) {
            return None;
        }
        self.editor.keep_in_view(cells, TEXT_ROWS);
        let text = self.editor.as_str().to_string();
        Some((text != before).then_some(Action::Type { field, text }))
    }

    // The pickers.

    /// The words on the border of `menu`.
    pub(crate) fn heading(&self, menu: &Menu) -> String {
        match menu {
            Menu::Projects => "Project".to_string(),
            Menu::StartFrom => "Start from".to_string(),
            Menu::Workflows => "Choose a workflow".to_string(),
            Menu::Models => "Models".to_string(),
            Menu::Decisions => "Decisions".to_string(),
            Menu::Limit => {
                let picker = self.run.limit_picker();
                picker.map_or("Limit", |picker| picker.title).to_string()
            }
            Menu::Answers(gate) => {
                let mut early = self.run.decision_picker().early.into_iter();
                early
                    .find(|row| row.gate == *gate)
                    .map_or_else(|| gate.clone(), |row| row.question)
            }
            Menu::Options => "Options".to_string(),
            Menu::Values(name) | Menu::Text(name) => self
                .input(name)
                .map_or_else(|| name.clone(), |input| input.label),
        }
    }

    /// The rows of `menu`, read from the model. `None` once the screen has no such picker.
    /// [`Menu::Projects`] has none here: the projects are the terminal's, not one screen's.
    pub(crate) fn rows_of(&self, menu: &Menu, search: &str) -> Option<Vec<Row>> {
        match menu {
            Menu::Projects | Menu::Text(_) => Some(Vec::new()),
            Menu::Limit => self.run.limit_picker().map(|_| Vec::new()),
            Menu::StartFrom => self.branch_rows(),
            Menu::Workflows => Some(self.workflow_rows(search)),
            Menu::Models => match self.run.model_picker(Timestamp(0))? {
                ModelPicker::Steps(steps) => Some(step_rows(*steps)),
                ModelPicker::Models(_) => Some(Vec::new()),
            },
            Menu::Decisions => Some(self.decision_rows()),
            Menu::Answers(gate) => self.answer_rows(gate),
            Menu::Options => Some(self.option_rows()),
            Menu::Values(name) => self.value_rows(name),
        }
        .filter(|rows| {
            let may_be_empty = matches!(
                menu,
                Menu::Projects | Menu::Text(_) | Menu::Workflows | Menu::Models | Menu::Limit
            );
            may_be_empty || !rows.is_empty()
        })
    }

    /// The models of the row the person went into, while they are on display. They say when their
    /// lists came, against `now`.
    pub(crate) fn models_at(&self, now: Timestamp) -> Option<Box<RowModels>> {
        match self.model_picker(now)? {
            ModelPicker::Models(models) => Some(models),
            ModelPicker::Steps(_) => None,
        }
    }

    /// The same, for what does not read the time: the keys, and what is on display.
    fn open_models(&self) -> Option<Box<RowModels>> {
        self.models_at(Timestamp(0))
    }

    /// The rows of the run with their model, while they are on display.
    pub(crate) fn steps_at(&self, now: Timestamp) -> Option<Box<StepModels>> {
        match self.model_picker(now)? {
            ModelPicker::Steps(steps) => Some(steps),
            ModelPicker::Models(_) => None,
        }
    }

    fn model_picker(&self, now: Timestamp) -> Option<ModelPicker> {
        let picker = self.picker.as_ref()?;
        if picker.menu != Menu::Models {
            return None;
        }
        self.run.model_picker(now)
    }

    fn branch_rows(&self) -> Option<Vec<Row>> {
        let picker = self.run.start_from_picker()?;
        let mut rows: Vec<Row> = picker
            .branches
            .into_iter()
            .map(|branch| Row {
                sign: RowSign::Choice(branch.picked),
                value: branch.note.unwrap_or_default().to_string(),
                takes: Some(Take::Act(
                    Action::StartFrom(branch.branch.clone()),
                    After::Back,
                )),
                ..Row::of(&branch.branch)
            })
            .collect();
        rows.extend(picker.uncommitted.map(|uncommitted| Row {
            above: Above::Gap,
            sign: RowSign::Check(uncommitted.included),
            detail: uncommitted.detail,
            takes: Some(Take::Act(
                Action::IncludeUncommitted(!uncommitted.included),
                After::Stay,
            )),
            ..Row::of(INCLUDE_UNCOMMITTED)
        }));
        Some(rows)
    }

    fn workflow_rows(&self, search: &str) -> Vec<Row> {
        let mut rows = Vec::new();
        for group in self.run.workflow_picker(search) {
            for (at, workflow) in group.rows.into_iter().enumerate() {
                rows.push(Row {
                    above: if at == 0 {
                        Above::Heading(group.heading)
                    } else {
                        Above::Nothing
                    },
                    sign: RowSign::Choice(workflow.picked),
                    value: workflow.shape,
                    detail: workflow.description,
                    takes: Some(Take::Act(
                        Action::PickWorkflow(workflow.name.clone()),
                        After::Text,
                    )),
                    ..Row::of(&workflow.name)
                });
            }
        }
        rows
    }

    fn decision_rows(&self) -> Vec<Row> {
        let picker = self.run.decision_picker();
        let mut rows: Vec<Row> = picker
            .when_to_ask
            .into_iter()
            .map(|when| Row {
                sign: RowSign::Choice(when.picked),
                detail: when.detail.to_string(),
                takes: Some(Take::Act(
                    Action::AskAtEveryGate(when.at_every_gate),
                    After::Stay,
                )),
                ..Row::of(when.label)
            })
            .collect();
        for (at, early) in picker.early.into_iter().enumerate() {
            let answer = early.answer.as_ref().and_then(|id| {
                let mut answers = early.answers.iter();
                answers.find(|answer| answer.id == *id)
            });
            rows.push(Row {
                above: if at == 0 {
                    Above::Heading(DECIDE_EARLY)
                } else {
                    Above::Nothing
                },
                value: answer
                    .map_or(early.unanswered, |answer| &answer.label)
                    .into(),
                state: if answer.is_some() {
                    PillState::Changed
                } else {
                    PillState::Default
                },
                takes: (!early.off).then(|| Take::Open(Menu::Answers(early.gate.clone()))),
                ..Row::of(&early.question)
            });
        }
        rows
    }

    fn answer_rows(&self, gate: &str) -> Option<Vec<Row>> {
        let mut early = self.run.decision_picker().early.into_iter();
        let early = early.find(|row| row.gate == gate && !row.off)?;
        let row = |label: &str, answer: Option<String>| Row {
            sign: RowSign::Choice(early.answer == answer),
            takes: Some(Take::Act(
                Action::Decide {
                    gate: gate.to_string(),
                    answer,
                },
                After::Back,
            )),
            ..Row::of(label)
        };
        let mut rows = vec![row(early.unanswered, None)];
        let answers = early.answers.iter();
        rows.extend(answers.map(|answer| row(&answer.label, Some(answer.id.clone()))));
        Some(rows)
    }

    fn option_rows(&self) -> Vec<Row> {
        let options = self.run.options().into_iter();
        options
            .map(|option| {
                let base = Row {
                    state: if option.words.is_some() {
                        PillState::Problem
                    } else {
                        PillState::Default
                    },
                    words: option.words,
                    ..Row::of(&option.label)
                };
                match option.control {
                    Control::Checkbox => {
                        let on = option.text == "true";
                        Row {
                            sign: RowSign::Check(on),
                            takes: Some(Take::Act(
                                Action::Choose {
                                    input: option.input,
                                    value: (!on).to_string(),
                                },
                                After::Stay,
                            )),
                            ..base
                        }
                    }
                    Control::Choice(choices) => Row {
                        value: choices
                            .into_iter()
                            .find(|choice| choice.value == option.text)
                            .map_or(option.text, |choice| choice.label),
                        detail: option.description.unwrap_or_default(),
                        takes: Some(Take::Open(Menu::Values(option.input))),
                        ..base
                    },
                    Control::ShortText | Control::LongText => Row {
                        value: option.text.lines().next().unwrap_or_default().to_string(),
                        detail: option.description.unwrap_or_default(),
                        takes: Some(Take::Open(Menu::Text(option.input))),
                        ..base
                    },
                }
            })
            .collect()
    }

    fn value_rows(&self, name: &str) -> Option<Vec<Row>> {
        let input = self.input(name)?;
        let Control::Choice(choices) = input.control else {
            return None;
        };
        let rows = choices.into_iter().map(|choice| Row {
            sign: RowSign::Choice(choice.value == input.text),
            takes: Some(Take::Act(
                Action::Choose {
                    input: name.to_string(),
                    value: choice.value,
                },
                After::Back,
            )),
            ..Row::of(&choice.label)
        });
        Some(rows.collect())
    }

    /// The row the cursor is on.
    fn row(&self) -> Option<Row> {
        let picker = self.picker.as_ref()?;
        let rows = self.rows_of(&picker.menu, picker.search.as_str())?;
        rows.into_iter().nth(picker.cursor)
    }

    /// Opens `menu` in the place of the list it is opened from, with the cursor on the row in
    /// force.
    fn open(&mut self, menu: Menu) {
        let back = self.picker.take().map(|from| (from.menu, from.cursor));
        let rows = self.rows_of(&menu, "").unwrap_or_default();
        self.picker = Some(Picker::new(menu, back, first_stop(&rows)));
        self.load_editor();
    }

    /// Goes back to the list this one was opened from, or closes it.
    fn close_picker(&mut self) {
        let back = self.picker.take().and_then(|picker| picker.back);
        self.picker = back.map(|(menu, cursor)| Picker::new(menu, None, cursor));
        self.load_editor();
    }
}

/// The width the screen takes of a terminal of `cols`.
pub(crate) fn screen_cells(cols: usize) -> usize {
    cols.min(SCREEN_CELLS)
}

/// The width of a picker that takes all it may, in a terminal of `cols`.
pub(crate) fn picker_cells(cols: usize) -> usize {
    cols.saturating_sub(2 * PICKER_SIDE).clamp(
        // A border and a cell on each side leave at least one cell to write in.
        2 * PICKER_SIDE + 1,
        PICKER_CELLS,
    )
}

/// The rows of a run with their model, and over them the one for all of them.
fn step_rows(steps: StepModels) -> Vec<Row> {
    let own = usize::from(steps.all.is_some());
    let mut keep = steps.keep;
    let rows = steps.all.into_iter().chain(steps.rows).enumerate();
    rows.map(|(at, step)| Row {
        above: if own > 0 && at == own {
            Above::Line
        } else {
            Above::Nothing
        },
        value: step.reads,
        state: match (&step.stop, step.changed) {
            (Some(_), _) => PillState::Problem,
            (None, true) => PillState::Changed,
            (None, false) => PillState::Default,
        },
        detail: if at < own {
            keep.take().unwrap_or_default()
        } else {
            String::new()
        },
        words: step.stop,
        takes: Some(Take::Act(
            Action::Models(ModelsAction::Enter(step.sessions)),
            After::Models,
        )),
        ..Row::of(&step.label)
    })
    .collect()
}

/// The row a list opens on: the one in force, else the first a person can take.
fn first_stop(rows: &[Row]) -> usize {
    let mut takes = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.takes.is_some());
    let first = takes.clone().next();
    takes
        .find(|(_, row)| row.sign == RowSign::Choice(true))
        .or(first)
        .map_or(0, |(at, _)| at)
}

/// The first row a person can take from `at` on, or the last one before it.
fn stop_from(rows: &[Row], at: usize) -> Option<usize> {
    let takes = |(at, row): (usize, &Row)| row.takes.is_some().then_some(at);
    let mut on = rows.iter().enumerate().skip(at).filter_map(takes);
    on.next().or_else(|| {
        rows.iter()
            .enumerate()
            .take(at)
            .filter_map(takes)
            .next_back()
    })
}

/// How far a key moves the cursor of a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Move {
    Next,
    Previous,
    First,
    Last,
}

impl TuiApp {
    // Opening and leaving.

    /// Opens New run on the project a person chose last.
    pub(super) fn open_new_run(&mut self) -> UpdateOutcome {
        self.detail_origin = if self.screen == ScreenId::Inbox {
            ScreenId::Inbox
        } else {
            ScreenId::Runs
        };
        self.show_new_run(NewRunId::Project(self.new_runs.chosen.clone()))
    }

    /// Opens the run that follows `run`, as it was left when one is under way, asking for
    /// `request` when those are words the person did not bring before.
    pub(super) fn follow_in_new_run(&mut self, run: &RunView, request: &str) -> UpdateOutcome {
        let id = NewRunId::Correction(run.id.clone());
        if self.new_runs.get(&id).is_none() {
            let target = Target {
                project: run.project.clone(),
                workspace: run.target.as_ref().and_then(|t| t.workspace.clone()),
            };
            let model = NewRun::following(target, run, correction_key(&run.id));
            let screen = NewRunScreen::of(model, run.project.clone());
            self.new_runs.others.insert(id.clone(), screen);
        }
        let mut effects = Vec::new();
        let screen = self.new_runs.get_mut(&id);
        if let Some(screen) = screen.filter(|screen| screen.brought != request) {
            screen.brought = request.to_string();
            let reaction = screen.run.act(Action::Type {
                field: Field::Text,
                text: request.to_string(),
            });
            screen.load_editor();
            effects = self.react(&id, reaction);
        }
        let mut shown = self.show_new_run(id);
        effects.append(&mut shown.effects);
        UpdateOutcome { effects, ..shown }
    }

    /// Goes back to New run as it was left, from the place that settles what stopped a start.
    pub(super) fn return_to_new_run(&mut self) -> UpdateOutcome {
        self.show_new_run(self.new_runs.current.clone())
    }

    fn show_new_run(&mut self, id: NewRunId) -> UpdateOutcome {
        self.screen = ScreenId::NewRun;
        self.notice = None;
        self.clear_last_error_if(|source, _| {
            matches!(source, Some(crate::state::ErrorSource::NewRunStart))
        });
        self.new_runs.current = id;
        let mut effects = Vec::new();
        if self.is_in_maintenance() {
            effects.push(Effect::GetDaemonStatus);
            effects.push(Effect::LoadMigrationPlan);
        }
        effects.extend(self.new_run_lists());
        self.list_opened_runs();
        let screen = self.new_runs.current_mut();
        screen.picker = None;
        screen.details = false;
        if !screen.run.is_starting() {
            screen.stand(screen.home());
        }
        effects.extend(self.act_on_new_run(Action::Open));
        UpdateOutcome::handled(effects)
    }

    /// Reads what the screen on display offers: its project, and what runs there.
    fn new_run_lists(&self) -> Vec<Effect> {
        let project = &self.new_runs.current().project;
        let mut effects = vec![
            Effect::GetProject {
                project: project.clone(),
            },
            Effect::ListWorkflows {
                project: project.clone(),
            },
            Effect::ListProjects,
        ];
        if let Some(project) = project.clone() {
            effects.push(Effect::ListProjectRuns { project });
        }
        effects
    }

    /// Reads the lists again and asks again, for what changed while nobody was told.
    pub(super) fn refresh_new_run(&mut self) -> Vec<Effect> {
        let mut effects = self.new_run_lists();
        effects.extend(self.ask_new_run_again());
        effects
    }

    /// Asks about the same request once more, when something outside the screen changed. A person
    /// who leaves and comes back asks the same way.
    pub(super) fn ask_new_run_again(&mut self) -> Vec<Effect> {
        if self.screen != ScreenId::NewRun {
            return Vec::new();
        }
        let id = self.new_runs.current.clone();
        let screen = self.new_runs.current_mut();
        let left = screen.run.act(Action::Leave);
        // The answer to coming back says where to write; the person is somewhere already.
        let back = Reaction {
            focus: None,
            ..screen.run.act(Action::Open)
        };
        let mut effects = self.react(&id, left);
        effects.extend(self.react(&id, back));
        effects
    }

    /// Tells the model the person is elsewhere, once another screen took the place of this one.
    pub(super) fn new_run_left_behind(&mut self) {
        let id = self.new_runs.current.clone();
        let screen = self.new_runs.current_mut();
        screen.picker = None;
        let left = screen.run.act(Action::Leave);
        // Leaving sends nothing: nobody waits for an answer.
        self.react(&id, left);
    }

    fn leave_new_run(&mut self) -> UpdateOutcome {
        self.pending_workflow_edit = None;
        self.pending_config_edit = None;
        if let NewRunId::Correction(run) = self.new_runs.current.clone() {
            return self.open_run(&run, StartsAt::Reading);
        }
        self.screen = self.detail_origin;
        UpdateOutcome::handled(Vec::new())
    }

    /// Ctrl+C on the screen: closes the open list, else leaves.
    pub(super) fn step_out_of_new_run(&mut self) -> UpdateOutcome {
        let Some(picker) = self.new_runs.current_mut().picker.take() else {
            return self.leave_new_run();
        };
        let close = match picker.menu {
            Menu::Models => Action::Models(ModelsAction::Close),
            _ => Action::LeaveField,
        };
        UpdateOutcome::handled(self.act_on_new_run(close))
    }

    /// Whether the New run on display takes the printable keys.
    pub(super) fn new_run_takes_keys(&self) -> bool {
        self.screen == ScreenId::NewRun && self.new_runs.current().takes_keys()
    }

    // What the screen says beside the model.

    /// What stops the start, and the ways out: why this person cannot start a run, and what the
    /// model says.
    pub(crate) fn new_run_notice(&self) -> Option<Notice> {
        self.notice_of(self.new_runs.current())
    }

    fn notice_of(&self, screen: &NewRunScreen) -> Option<Notice> {
        let mut notice = self.start_withheld().unwrap_or(Notice {
            says: Vec::new(),
            ways_out: Vec::new(),
        });
        if !self.connection.connected {
            notice.says.push(Said {
                lead: "Offline · showing last update".to_string(),
                text: self.connection.detail.clone().unwrap_or_default(),
            });
        }
        if let Some(own) = screen.run.notice() {
            notice.says.extend(own.says);
            for way_out in own.ways_out {
                if !notice.ways_out.contains(&way_out) {
                    notice.ways_out.push(way_out);
                }
            }
        }
        (!notice.says.is_empty()).then_some(notice)
    }

    fn beside(&self, screen: &NewRunScreen) -> Beside {
        let notice = self.notice_of(screen);
        Beside {
            ways_out: notice.map(|notice| notice.ways_out).unwrap_or_default(),
            picks_project: !screen.follows() && self.new_runs.offers_projects(),
        }
    }

    /// Why a start from here is off, which is about who is asking and never about the request:
    /// the daemon judges that one.
    fn start_withheld(&self) -> Option<Notice> {
        let withheld = |lead: &str, text: &str, ways_out| {
            Some(Notice {
                says: vec![Said {
                    lead: lead.to_string(),
                    text: text.to_string(),
                }],
                ways_out,
            })
        };
        if let Some(reason) = self.maintenance_reason() {
            let migrate = WayOut::Elsewhere(RemediationAction::RunMigrate);
            return withheld("Daemon is in Maintenance Mode.", reason, vec![migrate]);
        }
        if self.can(Method::RunStart) {
            return None;
        }
        let why = if self.connected_role.is_some() {
            "Read-only session; runner role required to start a run."
        } else {
            "Check your access and connection before changing the run."
        };
        withheld(why, "", Vec::new())
    }

    /// The words of a way out in the terminal, which has no Workflow Studio: a workflow is its
    /// YAML in the editor, and the first one comes from a pack.
    pub(crate) fn way_out_label(way_out: &WayOut, offered: &[WayOut]) -> String {
        match way_out {
            WayOut::Elsewhere(RemediationAction::InspectWorkflow { workflow }) => {
                if workflow.is_empty() {
                    "Open Packs".to_string()
                } else {
                    format!("Edit {workflow}.yaml")
                }
            }
            _ => way_out.label_in(offered),
        }
    }

    // Sending what the model answers with.

    fn act_on_new_run(&mut self, action: Action) -> Vec<Effect> {
        let id = self.new_runs.current.clone();
        let reaction = self.new_runs.current_mut().run.act(action);
        self.react(&id, reaction)
    }

    /// Sends the call of `reaction`, which the screen `id` made, and puts the focus where it says.
    fn react(&mut self, id: &NewRunId, reaction: Reaction) -> Vec<Effect> {
        let mut effects: Vec<Effect> = reaction
            .send
            .into_iter()
            .map(|call| match call {
                Call::Preflight { question, params } => Effect::RunPreflight {
                    screen: id.clone(),
                    question,
                    params,
                },
                Call::Start(params) => Effect::StartRun {
                    screen: id.clone(),
                    params,
                },
                Call::ListModels(params) => ask(params.refresh),
                Call::ReadUsage(params) => Effect::ReadWorkflowUsage {
                    screen: id.clone(),
                    params,
                },
            })
            .collect();
        let beside = self.new_runs.get(id).map(|screen| self.beside(screen));
        let beside = beside.unwrap_or_default();
        if let Some(screen) = self.new_runs.get_mut(id) {
            if let Some(focus) = reaction.focus {
                screen.focus_on(focus);
            }
            screen.settle(&beside);
        }
        let init = WayOut::Elsewhere(RemediationAction::InitProject);
        if self.shows_new_run(id) && beside.ways_out.contains(&init) {
            let project = self
                .new_runs
                .get(id)
                .and_then(|screen| screen.project.clone());
            effects.extend(self.preview_project_init(project));
        }
        effects
    }

    /// Puts the focus on something that is still there, after what the terminal says beside the
    /// model changed: who is asking, or whether the daemon takes a start.
    pub(super) fn settle_new_run(&mut self) -> Vec<Effect> {
        let id = self.new_runs.current.clone();
        self.react(&id, Reaction::default())
    }

    // Keys.

    pub(super) fn handle_new_run_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        // It answers what a person did last, and they moved on.
        self.notice = None;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let screen = self.new_runs.current();
        if screen.run.is_starting() {
            return match key.code {
                KeyCode::Esc => self.leave_new_run(),
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }
        if control && key.code == KeyCode::Char('s') {
            return self.start_new_run(Action::Start);
        }
        if screen.picker.is_some() {
            return self.handle_picker_key(key);
        }
        let written = screen.written();
        let writes = written.is_some();
        let empty = screen.editor.as_str().trim().is_empty();
        // Where a slash is a letter of what a person writes, it stays one.
        let free = !writes || (written == Some(Field::Text) && empty);
        let effects = match key.code {
            KeyCode::Esc => return self.leave_new_run(),
            KeyCode::Tab => self.walk_new_run(true),
            KeyCode::BackTab => self.walk_new_run(false),
            KeyCode::Enter if writes => return self.start_new_run(Action::Start),
            KeyCode::Enter => return self.take_place(),
            KeyCode::Char(' ') if !writes => return self.take_place(),
            KeyCode::Char('/') if free && !screen.follows() && !control => {
                let effects = self.stand_in_new_run(Place::Pill(PillKind::Workflow));
                self.open_menu(Menu::Workflows);
                effects
            }
            _ => match self.write_in_new_run(|editor, wrap| editor.press(key, wrap)) {
                Some(effects) => effects,
                None => self.step_in_new_run(key.code),
            },
        };
        UpdateOutcome::handled(effects)
    }

    /// Writes `raw` where the cursor is, and says whether there was a place to write in.
    pub(super) fn paste_in_new_run(&mut self, raw: &str) -> UpdateOutcome {
        let screen = self.new_runs.current_mut();
        if screen.run.is_starting() {
            return UpdateOutcome::handled(Vec::new());
        }
        if let Some(picker) = &mut screen.picker {
            if picker.menu == Menu::Workflows {
                picker.search.insert_paste(raw);
                self.search_changed();
                return UpdateOutcome::handled(Vec::new());
            }
        }
        if let Some(models) = screen.open_models() {
            let picker = screen.picker.as_mut();
            let step = picker.map(|picker| picker.models.paste(raw, &as_open(&models.models)));
            return match step {
                Some(Step::Act(action)) => {
                    let search = Action::Models(ModelsAction::Picker(action));
                    UpdateOutcome::handled(self.act_on_new_run(search))
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }
        let paste = |editor: &mut TextEditBuffer, wrap: Option<usize>| {
            if wrap.is_some() {
                editor.insert_lines(raw);
            } else {
                editor.insert_paste(raw);
            }
            true
        };
        match self.write_in_new_run(paste) {
            Some(effects) => UpdateOutcome::handled(effects),
            None => UpdateOutcome::ignored(),
        }
    }

    fn write_in_new_run(
        &mut self,
        edit: impl FnOnce(&mut TextEditBuffer, Option<usize>) -> bool,
    ) -> Option<Vec<Effect>> {
        let cols = usize::from(self.viewport.0);
        let action = self.new_runs.current_mut().write(cols, edit)?;
        Some(
            action
                .map(|action| self.act_on_new_run(action))
                .unwrap_or_default(),
        )
    }

    /// Starts the run by `action`, unless this person may not start one. The daemon judges the
    /// request, so nothing the terminal knows of it keeps the start back.
    fn start_new_run(&mut self, action: Action) -> UpdateOutcome {
        self.clear_last_error_if(|source, _| {
            matches!(source, Some(crate::state::ErrorSource::NewRunStart))
        });
        if let Some(withheld) = self.start_withheld() {
            let screen = self.new_runs.current_mut();
            if let Some(way_out) = withheld.ways_out.into_iter().next() {
                screen.focus_on(Focus::WayOut(way_out));
            }
            return UpdateOutcome::handled(Vec::new());
        }
        self.new_runs.current_mut().picker = None;
        UpdateOutcome::handled(self.act_on_new_run(action))
    }

    fn new_run_places(&self) -> Vec<Vec<Place>> {
        let screen = self.new_runs.current();
        screen.places(&self.beside(screen))
    }

    /// Goes to the next place of the screen, or to the one before, and around at the ends.
    fn walk_new_run(&mut self, forward: bool) -> Vec<Effect> {
        let places = self.new_run_places().concat();
        let here = &self.new_runs.current().place;
        let at = places.iter().position(|place| place == here).unwrap_or(0);
        let last = places.len().saturating_sub(1);
        let next = match (forward, at) {
            (true, at) if at == last => 0,
            (true, at) => at + 1,
            (false, 0) => last,
            (false, at) => at - 1,
        };
        match places.get(next).cloned() {
            Some(place) => self.stand_in_new_run(place),
            None => Vec::new(),
        }
    }

    /// Moves among neighbours: along the row, or to the row above or below.
    fn step_in_new_run(&mut self, code: KeyCode) -> Vec<Effect> {
        let rows = self.new_run_places();
        let here = &self.new_runs.current().place;
        let find = |row: &Vec<Place>| row.iter().position(|place| place == here);
        let Some((line, column)) = rows
            .iter()
            .enumerate()
            .find_map(|(line, row)| Some((line, find(row)?)))
        else {
            return Vec::new();
        };
        let (line, column) = match code {
            KeyCode::Left => (Some(line), column.checked_sub(1)),
            KeyCode::Right => (Some(line), Some(column + 1)),
            KeyCode::Up => (line.checked_sub(1), Some(0)),
            KeyCode::Down => (Some(line + 1), Some(0)),
            _ => return Vec::new(),
        };
        let row = line.and_then(|line| rows.get(line));
        match row.zip(column).and_then(|(row, column)| row.get(column)) {
            Some(place) => self.stand_in_new_run(place.clone()),
            None => Vec::new(),
        }
    }

    /// Moves the focus to `place`. Leaving a field keeps its text, which asks about it.
    fn stand_in_new_run(&mut self, place: Place) -> Vec<Effect> {
        let left_a_field = self.new_runs.current().written().is_some();
        self.new_runs.current_mut().stand(place);
        if left_a_field {
            self.act_on_new_run(Action::LeaveField)
        } else {
            Vec::new()
        }
    }

    /// Opens or takes what has the focus.
    fn take_place(&mut self) -> UpdateOutcome {
        let screen = self.new_runs.current_mut();
        let menu = match screen.place.clone() {
            Place::Project => Menu::Projects,
            Place::StartFrom => Menu::StartFrom,
            Place::Field(Field::Input(name)) => Menu::Values(name),
            Place::Field(Field::Text | Field::Limit(_)) => {
                return UpdateOutcome::handled(Vec::new());
            }
            Place::Offer => {
                return UpdateOutcome::handled(self.act_on_new_run(Action::OpenText));
            }
            Place::WayOut(way_out) => return self.take_way_out(way_out),
            Place::Pill(PillKind::Workflow) => Menu::Workflows,
            Place::Pill(PillKind::Model) => {
                // The model says what the picker opens on.
                screen.picker = Some(Picker::new(Menu::Models, None, 0));
                let open = Action::Models(ModelsAction::Open);
                return UpdateOutcome::handled(self.act_on_new_run(open));
            }
            Place::Pill(PillKind::Decisions) => Menu::Decisions,
            Place::Pill(PillKind::Limit) => {
                let effects = self.act_on_new_run(Action::OpenLimit);
                self.open_menu(Menu::Limit);
                return UpdateOutcome::handled(effects);
            }
            Place::Pill(PillKind::Options) => Menu::Options,
            Place::Details => {
                screen.details = !screen.details;
                return UpdateOutcome::handled(Vec::new());
            }
            Place::Recent(at) => {
                let recent = screen.run.recent_runs().get(at).map(|run| (*run).clone());
                let effects = recent.map(|run| self.act_on_new_run(Action::PickRecent(run)));
                return UpdateOutcome::handled(effects.unwrap_or_default());
            }
        };
        self.open_menu(menu);
        UpdateOutcome::handled(Vec::new())
    }

    fn open_menu(&mut self, menu: Menu) {
        let projects = menu == Menu::Projects;
        let screen = self.new_runs.current_mut();
        screen.open(menu);
        if projects {
            let at = first_stop(&self.new_runs.project_rows());
            if let Some(picker) = &mut self.new_runs.current_mut().picker {
                picker.cursor = at;
            }
        }
    }

    fn take_way_out(&mut self, way_out: WayOut) -> UpdateOutcome {
        let action = match way_out {
            WayOut::Here(remedy) => {
                let checks = remedy == Remedy::CheckAgain;
                let action = Action::Take(remedy);
                if action.starts() {
                    return self.start_new_run(action);
                }
                let mut effects = self.act_on_new_run(action);
                if checks && !self.connection.connected {
                    effects.push(Effect::GetDaemonStatus);
                }
                return UpdateOutcome::handled(effects);
            }
            WayOut::Elsewhere(action) => action,
        };
        let project = self.new_runs.current().project.clone();
        let agents = matches!(action, RemediationAction::EditExecution { .. });
        match action {
            RemediationAction::InitProject => self.arm_project_init_confirm(project),
            RemediationAction::CheckProviders => self.jump_cockpit_screen('7'),
            RemediationAction::RunMigrate => self.jump_cockpit_screen('M'),
            RemediationAction::EditConfig { scope }
            | RemediationAction::EditExecution { scope } => {
                let scope = Self::editable_settings_scope(&scope);
                match (scope, project) {
                    (Some(SettingsScope::Project), Some(project)) => {
                        self.only_from(&project, "settings")
                    }
                    (Some(scope), _) => {
                        if agents {
                            self.config_state_mut(scope).fields.show_agent_profiles();
                        }
                        self.open_settings_scope(scope)
                    }
                    (None, _) => UpdateOutcome::handled(Vec::new()),
                }
            }
            RemediationAction::InspectWorkflow { workflow } if workflow.is_empty() => {
                self.jump_cockpit_screen('3')
            }
            RemediationAction::InspectWorkflow { workflow } => {
                self.edit_workflow_of_new_run(&workflow)
            }
        }
    }

    /// The editor, and the project's own Settings, read the files of the project the terminal was
    /// opened in.
    fn only_from(&mut self, project: &str, what: &str) -> UpdateOutcome {
        self.notice = Some(format!("Open Yunta in {project} to edit its {what}."));
        UpdateOutcome::handled(Vec::new())
    }

    /// Opens the file of `workflow`, one of the project the New run screen starts in.
    pub(super) fn edit_workflow_of_new_run(&mut self, workflow: &str) -> UpdateOutcome {
        match self.new_runs.current().project.clone() {
            None => self.request_edit_workflow_by_name(workflow),
            Some(project) => self.only_from(&project, "workflows"),
        }
    }

    // Keys in a picker.

    /// The rows of the open list.
    pub(crate) fn picker_rows(&self) -> Vec<Row> {
        let screen = self.new_runs.current();
        match &screen.picker {
            Some(picker) if picker.menu == Menu::Projects => self.new_runs.project_rows(),
            Some(picker) => screen
                .rows_of(&picker.menu, picker.search.as_str())
                .unwrap_or_default(),
            None => Vec::new(),
        }
    }

    fn handle_picker_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let screen = self.new_runs.current_mut();
        let Some(picker) = &mut screen.picker else {
            return UpdateOutcome::handled(Vec::new());
        };
        if matches!(picker.menu, Menu::Text(_)) {
            return match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Tab | KeyCode::BackTab => {
                    screen.close_picker();
                    UpdateOutcome::handled(self.act_on_new_run(Action::LeaveField))
                }
                _ => {
                    let write = |editor: &mut TextEditBuffer, wrap| editor.press(key, wrap);
                    UpdateOutcome::handled(self.write_in_new_run(write).unwrap_or_default())
                }
            };
        }
        if picker.menu == Menu::Limit {
            return UpdateOutcome::handled(self.handle_limit_key(key));
        }
        if picker.menu == Menu::Models {
            if let Some(outcome) = self.handle_models_key(key) {
                return outcome;
            }
        }
        let screen = self.new_runs.current_mut();
        let Some(picker) = &mut screen.picker else {
            return UpdateOutcome::handled(Vec::new());
        };
        let searches = picker.menu == Menu::Workflows;
        match key.code {
            KeyCode::Esc => screen.close_picker(),
            KeyCode::Enter => return self.take_row(),
            KeyCode::Char(' ') if !searches => return self.take_row(),
            KeyCode::Up | KeyCode::BackTab => self.move_in_picker(Move::Previous),
            KeyCode::Down | KeyCode::Tab => self.move_in_picker(Move::Next),
            KeyCode::PageUp => self.move_in_picker(Move::First),
            KeyCode::PageDown => self.move_in_picker(Move::Last),
            KeyCode::Home if !searches => self.move_in_picker(Move::First),
            KeyCode::End if !searches => self.move_in_picker(Move::Last),
            KeyCode::Char('o') if searches && control => {
                let workflow = self.new_runs.current().row().map(|row| row.label);
                return match workflow {
                    Some(workflow) => self.edit_workflow_of_new_run(&workflow),
                    None => UpdateOutcome::handled(Vec::new()),
                };
            }
            _ if searches => {
                let before = picker.search.as_str().to_string();
                if picker.search.press(key, None) && picker.search.as_str() != before {
                    self.search_changed();
                }
            }
            _ => {}
        }
        UpdateOutcome::handled(Vec::new())
    }

    /// The keys of the two amounts of the limit. Leaving one of them asks about it, as leaving any
    /// field does.
    fn handle_limit_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let screen = self.new_runs.current_mut();
        match key.code {
            KeyCode::Esc | KeyCode::Enter => screen.close_picker(),
            KeyCode::Tab | KeyCode::Down | KeyCode::BackTab | KeyCode::Up => {
                let back = matches!(key.code, KeyCode::BackTab | KeyCode::Up);
                let step = if back { Measure::ALL.len() - 1 } else { 1 };
                if let Some(picker) = &mut screen.picker {
                    picker.cursor = (picker.cursor + step) % Measure::ALL.len();
                }
                screen.load_editor();
            }
            _ => {
                let write = |editor: &mut TextEditBuffer, wrap| editor.press(key, wrap);
                return self.write_in_new_run(write).unwrap_or_default();
            }
        }
        self.act_on_new_run(Action::LeaveField)
    }

    /// The keys of the model picker. `None` for one the rows of a run take as any list does.
    fn handle_models_key(&mut self, key: KeyEvent) -> Option<UpdateOutcome> {
        let screen = self.new_runs.current_mut();
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let action = if let Some(models) = screen.open_models() {
            let open = as_open(&models.models);
            let picker = screen.picker.as_mut()?;
            let writes = picker.models.writes(&open);
            let by_step = key.code == KeyCode::Char('c') && models.by_step;
            if by_step && !writes && !control {
                ModelsAction::ChooseByStep
            } else {
                match picker.models.press(key, &open) {
                    Step::Act(action) => ModelsAction::Picker(action),
                    Step::TakeFirstMatch => {
                        let first = ModelsAction::Picker(PickerAction::TakeFirstMatch);
                        let mut effects = self.act_on_new_run(Action::Models(first));
                        effects.extend(self.act_on_new_run(Action::Models(ModelsAction::Close)));
                        return Some(UpdateOutcome::handled(effects));
                    }
                    Step::Back if models.goes_back => ModelsAction::Back,
                    Step::Back | Step::Done => ModelsAction::Close,
                    Step::Nothing | Step::FollowLatest => {
                        return Some(UpdateOutcome::handled(Vec::new()));
                    }
                }
            }
        } else {
            let steps = screen.steps_at(Timestamp(0))?;
            match key.code {
                _ if control => return None,
                KeyCode::Esc => ModelsAction::Close,
                KeyCode::Char('d') if steps.back_to_defaults => ModelsAction::BackToDefaults,
                _ => return None,
            }
        };
        if matches!(action, ModelsAction::Back | ModelsAction::ChooseByStep) {
            if let Some(picker) = &mut self.new_runs.current_mut().picker {
                picker.models = ModelKeys::default();
            }
        }
        Some(UpdateOutcome::handled(
            self.act_on_new_run(Action::Models(action)),
        ))
    }

    /// Another search leaves other rows, so the cursor goes to the first of them.
    fn search_changed(&mut self) {
        let at = stop_from(&self.picker_rows(), 0).unwrap_or(0);
        if let Some(picker) = &mut self.new_runs.current_mut().picker {
            picker.cursor = at;
        }
    }

    fn move_in_picker(&mut self, to: Move) {
        let rows = self.picker_rows();
        let stops: Vec<usize> = (0..rows.len())
            .filter(|at| rows.get(*at).is_some_and(|row| row.takes.is_some()))
            .collect();
        let Some(picker) = &mut self.new_runs.current_mut().picker else {
            return;
        };
        let (first, last) = (stops.first(), stops.last());
        let next = match to {
            Move::First => first,
            Move::Last => last,
            Move::Next => stops.iter().find(|at| **at > picker.cursor).or(first),
            Move::Previous => stops.iter().rfind(|at| **at < picker.cursor).or(last),
        };
        if let Some(at) = next {
            picker.cursor = *at;
        }
    }

    fn take_row(&mut self) -> UpdateOutcome {
        let cursor = self
            .new_runs
            .current()
            .picker
            .as_ref()
            .map_or(0, |picker| picker.cursor);
        let takes = self.picker_rows().into_iter().nth(cursor);
        let Some(takes) = takes.and_then(|row| row.takes) else {
            return UpdateOutcome::handled(Vec::new());
        };
        match takes {
            Take::Open(menu) => {
                self.new_runs.current_mut().open(menu);
                UpdateOutcome::handled(Vec::new())
            }
            Take::Project(project) => self.choose_project(project),
            Take::Act(action, after) => {
                let screen = self.new_runs.current_mut();
                match after {
                    After::Stay => {}
                    After::Back => screen.close_picker(),
                    After::Text => screen.picker = None,
                    After::Models => {
                        if let Some(picker) = &mut screen.picker {
                            picker.models = ModelKeys::default();
                        }
                    }
                }
                let id = self.new_runs.current.clone();
                let reaction = self.new_runs.current_mut().run.act(action);
                let screen = self.new_runs.current_mut();
                if after == After::Text && reaction.focus.is_none() {
                    screen.stand(screen.home());
                }
                UpdateOutcome::handled(self.react(&id, reaction))
            }
        }
    }

    /// Moves the screen to the draft of `project`, and keeps the one it leaves.
    fn choose_project(&mut self, project: Option<String>) -> UpdateOutcome {
        let id = NewRunId::Project(project.clone());
        if id == self.new_runs.current {
            self.new_runs.current_mut().close_picker();
            return UpdateOutcome::handled(Vec::new());
        }
        self.new_run_left_behind();
        if self.new_runs.get(&id).is_none() {
            let target = Target {
                project: project.clone(),
                workspace: None,
            };
            let screen = NewRunScreen::of(NewRun::new(target), project.clone());
            self.new_runs.others.insert(id.clone(), screen);
        }
        self.new_runs.chosen = project;
        self.show_new_run(id)
    }

    // What the daemon answers.

    pub(super) fn take_projects(&mut self, projects: Vec<ListedProject>) {
        self.new_runs.projects = projects;
    }

    pub(super) fn take_project(
        &mut self,
        project: Option<&str>,
        view: &ProjectView,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        for id in self.new_runs.of_project(project) {
            if let Some(screen) = self.new_runs.get_mut(&id) {
                screen.run.project_read(view.clone());
                effects.extend(self.react(&id, Reaction::default()));
            }
        }
        if project.is_none() {
            let is_another = self.new_runs.opened_name() != Some(view.name.as_str());
            self.new_runs.opened_project = Some(ListedProject {
                name: view.name.clone(),
                path: view.path.clone(),
            });
            self.list_opened_runs();
            if is_another {
                effects.extend(self.preview_beside_the_project());
            }
        }
        effects
    }

    pub(super) fn take_workflows(
        &mut self,
        project: Option<&str>,
        workflows: &[WorkflowSummaryView],
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        for id in self.new_runs.of_project(project) {
            if let Some(screen) = self.new_runs.get_mut(&id) {
                let reaction = screen.run.workflows_listed(workflows.to_vec());
                effects.extend(self.react(&id, reaction));
            }
        }
        effects
    }

    /// Gives the screen of the project the terminal was opened in its recent runs, out of the
    /// runs of every project the terminal follows.
    pub(super) fn list_opened_runs(&mut self) {
        let own = self.new_runs.opened_name();
        let here = |run: &&RunView| {
            let project = run.project.as_deref();
            project.is_none() || own.is_none() || project == own
        };
        let runs: Vec<RunView> = self.runs.iter().filter(here).cloned().collect();
        self.new_runs.opened.run.runs_listed(&runs);
    }

    /// Gives the lists that answer `refresh` to every screen, each of which knows whether it
    /// waited for them.
    pub(super) fn models_in_new_runs(
        &mut self,
        refresh: Refresh,
        lists: Option<&[ProviderModelsView]>,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        for id in self.new_runs.ids() {
            let Some(screen) = self.new_runs.get_mut(&id) else {
                continue;
            };
            let reaction = match lists {
                Some(lists) => screen.run.models_listed(refresh, lists.to_vec()),
                None => {
                    screen.run.models_unlisted(refresh);
                    Reaction::default()
                }
            };
            effects.extend(self.react(&id, reaction));
        }
        effects
    }

    pub(super) fn take_project_runs(&mut self, project: &str, runs: &[RunView]) {
        for id in self.new_runs.of_project(Some(project)) {
            if let Some(screen) = self.new_runs.get_mut(&id) {
                screen.run.runs_listed(runs);
            }
        }
    }

    /// What the last runs of `workflow` used, for the screen that asked.
    pub(super) fn take_workflow_usage(
        &mut self,
        id: &NewRunId,
        workflow: &str,
        answer: Result<WorkflowUsageView, ProtocolError>,
    ) {
        let Some(screen) = self.new_runs.get_mut(id) else {
            return;
        };
        match answer {
            Ok(usage) => screen.run.usage_read(workflow, usage),
            // The form says what the limit is without it.
            Err(_) => screen.run.usage_unread(workflow),
        }
    }

    pub(super) fn take_check(
        &mut self,
        id: &NewRunId,
        question: Question,
        answer: Result<PreflightReport, ProtocolError>,
    ) -> Vec<Effect> {
        let Some(screen) = self.new_runs.get_mut(id) else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        let starts = screen.run.is_starting();
        let reaction = match &answer {
            Ok(report) => screen.run.checked(question, report.clone()),
            Err(error) => screen.run.check_failed(question, error.clone()),
        };
        // A correction whose start the answer stops. A person who left reads it where they are.
        let stopped = starts && !screen.run.is_starting();
        let notice = stopped.then(|| screen.run.notice()).flatten();
        if let (false, NewRunId::Correction(run), Some(notice)) =
            (self.shows_new_run(id), id, notice)
        {
            self.tell_about_run(run, notice.words());
        }
        if let Err(error) = &answer {
            effects.extend(self.learn_of_maintenance(error));
        }
        effects.extend(self.react(id, reaction));
        effects
    }

    pub(super) fn take_refused_start(
        &mut self,
        id: &NewRunId,
        error: ProtocolError,
    ) -> Vec<Effect> {
        let mut effects = self.learn_of_maintenance(&error);
        if !self.shows_new_run(id) {
            match id {
                // Leaving a correction goes back to the run it corrects.
                NewRunId::Correction(run) => {
                    self.tell_about_run(
                        run,
                        format!(
                            "Nothing started. {}",
                            yunta_render::views::present_error(&error).inline_text()
                        ),
                    );
                }
                NewRunId::Project(_) => {
                    self.set_last_error_for(crate::state::ErrorSource::NewRunStart, error.clone())
                }
            }
        }
        if let Some(screen) = self.new_runs.get_mut(id) {
            let reaction = screen.run.start_failed(error);
            effects.extend(self.react(id, reaction));
        }
        effects
    }

    /// The daemon says it needs migrations before the terminal heard of its Maintenance Mode.
    pub(super) fn learn_of_maintenance(&self, error: &ProtocolError) -> Vec<Effect> {
        if error.rule.as_deref() == Some("migration_required") && !self.is_in_maintenance() {
            vec![Effect::GetDaemonStatus, Effect::LoadMigrationPlan]
        } else {
            Vec::new()
        }
    }

    fn shows_new_run(&self, id: &NewRunId) -> bool {
        self.screen == ScreenId::NewRun && self.new_runs.current == *id
    }

    /// The run the screen `id` started exists. A person who stayed goes on in it; one who went
    /// elsewhere stays there. Either way they read the `warnings` of the start that the screen had
    /// not shown.
    pub(super) fn take_started_run(
        &mut self,
        id: &NewRunId,
        run: &RunView,
        mut warnings: Vec<String>,
    ) -> Vec<Effect> {
        let stayed = self.shows_new_run(id);
        if let Some(screen) = self.new_runs.get_mut(id) {
            // A screen forgets what it showed once its run started.
            warnings = screen.run.not_shown(warnings);
            screen.run.started();
            screen.details = false;
        }
        if matches!(id, NewRunId::Correction(_)) {
            self.new_runs.others.remove(id);
        }
        self.upsert_run(run.clone());
        self.list_opened_runs();
        if !stayed {
            if !warnings.is_empty() {
                self.notice = Some(goes_on_lines(None, &warnings).join("\n"));
            }
            return Vec::new();
        }
        self.selected_run_id = Some(run.id.clone());
        self.open_started_run(&run.id, &warnings, StartsAt::Writing)
            .effects
    }

    // The project config a person can start from the screen.

    /// Asks what initializing `project` writes, once, when this person may do it.
    pub(super) fn preview_project_init(&mut self, project: Option<String>) -> Option<Effect> {
        if !self.is_admin() || self.init_previews.contains_key(&project) {
            return None;
        }
        self.init_previews
            .insert(project.clone(), InitPreview::Loading);
        Some(Effect::PreviewProjectInit { project })
    }
}

/// The key every start of one correction carries, so a start sent twice makes one run. It differs
/// for each correction a person opens: the same stopped run may be corrected again.
fn correction_key(run: &RunId) -> String {
    let mut bytes = [0u8; 16];
    // best-effort: without entropy the key still names the run, so a retry starts nothing twice.
    let _ = getrandom::fill(&mut bytes);
    format!("correct-{run}-{:032x}", u128::from_be_bytes(bytes))
}
