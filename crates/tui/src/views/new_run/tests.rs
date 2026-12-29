//! Runs the New run screen's script, [`NewRunScript`], on the terminal: each case on a fresh
//! [`TuiApp`], each person step as the keys a person presses, each daemon step as the [`News`]
//! the runtime delivers, and each observation read from the painted grid.
//!
//! How the steps map:
//!
//! - Every request of the script names its project, and the terminal is opened in another one, so
//!   the driver picks the script's project in the title once, before the case. From there `s`
//!   opens New run on it.
//! - A person step presses `Tab` until the grid paints the focus on what it needs, and then the
//!   keys that take it: a pill's list opens with `Enter`, `Down` goes to the row, `Enter` takes
//!   it. A list stays open when the screen leaves it open, and `Esc` closes it before the next
//!   step that needs what is under it.
//! - `leave_field` presses `Tab`, or `Esc` in the text of an option, which goes back to the list,
//!   and in the limit, which closes. `Tab` goes from one amount of the limit to the other.
//! - A plan that is nearly used is a warning like the others on a terminal, after them, so each of
//!   `warnings_show` and `low_plans_show` reads its own part.
//! - The arrows pick each model they pass, so `pick_model` goes the short way from the one picked,
//!   and `fold_older` comes back to it from the fold.
//! - A list covers every other place, so a step that leaves the models closes them first. That
//!   asks again, with what the step asks next still to come, and the case states the last one.
//! - No mark of a CLI and no screen reader: of `model_pill_shows` the grid has the words and the
//!   state.
//! - While a `run.start` is in flight a person step presses the same keys and asserts nothing of
//!   their effect: the screen takes none, so the presses that look for a place end.
//! - `text_reads_as` reads the label over the text. The text a workflow asks for has none: it is
//!   the box, and the driver names it `Request`.
//! - `pills_show` reads the words and the state of each pill from the grid. A pill does not paint
//!   what kind it is, so its name is the model's, in the same order.
//! - `start_says` reads the key bar: `Start run` is a key that starts, `Starting…` its mode.
//! - On the smallest terminal a part of the screen scrolls, so what a case looks at is read from a
//!   grid as wide and tall enough for all of it, and every key is pressed on the small one.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;

use ratatui::layout::Position;
use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::event::RunStatus;
use yunta_domain::id::{NodePath, RunId};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    PreflightMode, Refresh, RunIdParams, RunPreflightParams, RunRequest, RunStartParams,
    RunStartResult,
};
use yunta_protocol::thread::{Addressee, AddresseeKind, Outlook, RunThread};
use yunta_protocol::views::{ProjectView, RunView};
use yunta_render::new_run::{ListedProject, PillKind, Question};
use yunta_render::run_window::Call;
use yunta_testkit::model_picker::{CaseLists, ListChange, ShownList};
use yunta_testkit::new_run::{
    NewRunScript, ScriptCase, ShownLowPlan, ShownOnLine, ShownPastRuns, ShownPill, ShownPillState,
    ShownRun, ShownStepModels, ShownStepRow, Step, Verdict, COST_LIMIT_FIELD, REQUEST_FIELD,
    TOKEN_LIMIT_FIELD,
};

use super::*;
use crate::intent::{Effect, NewRunId, News};
use crate::state::{seeded_app, ScreenId};
use crate::views::buffer_to_plain_lines;
use crate::views::tests::painted::{
    dock_in_text, lists, read_footer, same, Grid, Ink, Outcome, PaintedPicker, PaintedPopup,
    PressesPicker, Watched, MOST_KEYS,
};

mod screen;
mod usage_pictures;

/// The grid every case runs on: what each of them looks at fits at once.
const WIDE: (u16, u16) = (99, 60);

/// The smallest terminal the screen paints on.
const SMALL: (u16, u16) = (60, 24);

/// The rows of a grid where nothing of the script scrolls.
const TALL: u16 = 120;

/// What the empty box of a started run says.
const PROMPT: &str = "Message builder…";

/// The project the terminal is opened in, which the script knows nothing of.
const OPENED_PROJECT: &str = "storefront";

/// Every case of the script holds on the terminal; a failure names each case that fails, not only
/// the first.
///
/// Reached by: `crates/render/src/new_run.rs`, `crates/protocol/src/views.rs`, `crates/testkit/data/new_run_script.json`, `crates/testkit/src/new_run.rs`
#[test]
fn the_screen_runs_the_whole_script() {
    let script = NewRunScript::load().expect("the New run script parses");
    let theme = TuiTheme::plain_unicode();
    run_cases(&script, &script.cases, WIDE, WIDE, &theme);
}

/// Reached by: `crates/render/src/new_run.rs`, `crates/protocol/src/views.rs`, `crates/testkit/data/new_run_script.json`, `crates/testkit/src/new_run.rs`
#[test]
fn the_smallest_terminal_runs_the_whole_script() {
    let script = NewRunScript::load().expect("the New run script parses");
    let theme = TuiTheme::plain_unicode();
    run_cases(&script, &script.cases, SMALL, (SMALL.0, TALL), &theme);
}

/// The first case looks at every part of the screen, the second at a notice with its ways out and
/// the last at the warnings, on the smallest terminal, without color and without the glyphs of a
/// rich one.
///
/// Reached by: `crates/render/src/new_run.rs`, `crates/testkit/data/new_run_script.json`
#[test]
fn a_small_plain_terminal_shows_as_much() {
    let script = NewRunScript::load().expect("the New run script parses");
    let cases: Vec<ScriptCase> = [
        "opening_shows_the_screen_and_asks_once",
        "a_model_that_cannot_launch_offers_another",
        "a_warning_is_said_and_stops_nothing",
    ]
    .iter()
    .map(|name| {
        let mut cases = script.cases.iter();
        let case = cases.find(|case| case.name == *name);
        case.expect("the script has the case").clone()
    })
    .collect();
    for theme in [TuiTheme::plain_unicode(), TuiTheme::plain_ascii()] {
        run_cases(&script, &cases, SMALL, SMALL, &theme);
    }
}

fn run_cases(
    script: &NewRunScript,
    cases: &[ScriptCase],
    size: (u16, u16),
    whole: (u16, u16),
    theme: &TuiTheme,
) {
    // A screen of its own for each case, so they run at once.
    let failed: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = cases
            .iter()
            .map(|case| scope.spawn(move || (&case.name, run(script, case, size, whole, theme))))
            .collect();
        let ended = running.into_iter().filter_map(|one| {
            let (name, ended) = one.join().expect("a case ends");
            Some(format!("{name}: {}", ended.err()?))
        });
        ended.collect()
    });
    assert!(
        failed.is_empty(),
        "{} of {} cases fail at {size:?}:\n{}",
        failed.len(),
        cases.len(),
        failed.join("\n")
    );
}

fn run(
    script: &NewRunScript,
    case: &ScriptCase,
    size: (u16, u16),
    whole: (u16, u16),
    theme: &TuiTheme,
) -> Outcome {
    let mut driver = Driver::on_lists(script, &case.lists, size, theme)?;
    driver.whole = whole;
    for (at, step) in case.steps.iter().enumerate() {
        driver.take(step).map_err(|why| {
            let grid = driver.paint().rows.join("\n");
            format!("step {}, {step:?}: {why}\n{grid}", at + 1)
        })?;
    }
    driver
        .nothing_sent()
        .map_err(|why| format!("at the end: {why}"))
}

/// A request the screen sent, as the daemon receives it.
#[derive(Debug, PartialEq)]
enum Request {
    Preflight(RunPreflightParams),
    Start(RunStartParams),
}

struct Driver<'a> {
    script: &'a NewRunScript,
    lists: CaseLists,
    size: (u16, u16),
    /// The grid that shows all of the screen at once.
    whole: (u16, u16),
    theme: &'a TuiTheme,
    app: Watched<Painted>,
    /// Not yet taken by a `*_sent` step, oldest first.
    sent: VecDeque<Request>,
    /// Every `run.preflight`, oldest first.
    asked: Vec<(NewRunId, Question, RunRequest)>,
    /// The `provider.models` no `models_asked` step took yet, oldest first.
    models_asked: VecDeque<Refresh>,
    /// The newest `provider.models`, until it is answered.
    listing: Option<Refresh>,
    starting: Option<(NewRunId, RunRequest)>,
    /// Whether the case wrote in a text and stated no question since.
    wrote: bool,
}

impl<'a> Driver<'a> {
    fn new(
        script: &'a NewRunScript,
        size: (u16, u16),
        theme: &'a TuiTheme,
    ) -> Result<Self, String> {
        Self::on_lists(script, &CaseLists::default(), size, theme)
    }

    fn on_lists(
        script: &'a NewRunScript,
        lists: &CaseLists,
        size: (u16, u16),
        theme: &'a TuiTheme,
    ) -> Result<Self, String> {
        let mut app = seeded_app();
        app.on_resize(size.0, size.1);
        app.now = script.now;
        app.screen = ScreenId::Runs;
        app.runs.clear();
        let mut driver = Self {
            script,
            lists: lists.clone(),
            size,
            whole: size,
            theme,
            app: Watched::new(app),
            sent: VecDeque::new(),
            asked: Vec::new(),
            models_asked: VecDeque::new(),
            listing: None,
            starting: None,
            wrote: false,
        };
        driver.press(KeyCode::Char('s'));
        driver.reach(|seen| {
            let title = seen.on.as_deref();
            title.is_some_and(|on| on.starts_with(OPENED_PROJECT))
        })?;
        driver.press(KeyCode::Enter);
        driver.take_row(&script.project.name)?;
        driver.press(KeyCode::Esc);
        driver.sent.clear();
        driver.asked.clear();
        // What the screen asked on the way here gets no answer, so the case opens it without lists.
        for refresh in std::mem::take(&mut driver.models_asked) {
            driver.tell(News::ProviderModelsFailed {
                refresh,
                error: ProtocolError::invalid("unanswered", "the case is yet to start"),
            });
        }
        driver.listing = None;
        Ok(driver)
    }

    // The daemon.

    /// Answers what the screen asks from the script, and keeps the two requests a case states.
    fn send(&mut self, effects: Vec<Effect>) {
        let mut queue = VecDeque::from(effects);
        while let Some(effect) = queue.pop_front() {
            let params = effect.to_rpc_params();
            let here = |project: &Option<String>| project.is_some();
            let news = match effect {
                Effect::RunPreflight {
                    screen, question, ..
                } => {
                    let params: RunPreflightParams =
                        serde_json::from_value(params).expect("run.preflight parameters parse");
                    self.asked.push((screen, question, params.run.clone()));
                    self.sent.push_back(Request::Preflight(params));
                    continue;
                }
                Effect::StartRun { screen, .. } => {
                    let params: RunStartParams =
                        serde_json::from_value(params).expect("run.start parameters parse");
                    self.starting = Some((screen, params.run.clone()));
                    self.sent.push_back(Request::Start(params));
                    continue;
                }
                Effect::GetProviderModels { refresh } if self.lists.by_step => {
                    self.listing = Some(refresh);
                    self.models_asked.push_back(refresh);
                    continue;
                }
                Effect::GetProviderModels { refresh } => News::ProviderModelsLoaded {
                    refresh,
                    lists: self.script.listed(&self.lists, &BTreeMap::new()),
                },
                Effect::ReadWorkflowUsage { screen, params } => {
                    let workflow = self.script.workflow(&params.workflow);
                    let usage = workflow.and_then(|workflow| workflow.usage.clone());
                    News::WorkflowUsageRead {
                        screen,
                        answer: usage
                            .ok_or_else(|| ProtocolError::invalid("unread", "it has no usage")),
                        workflow: params.workflow,
                    }
                }
                Effect::ListProjects => {
                    News::ProjectsLoaded(vec![ListedProject::parse(&self.script.project.name)])
                }
                Effect::GetProject { project } => News::ProjectLoaded {
                    view: if here(&project) {
                        self.script.project.clone()
                    } else {
                        ProjectView {
                            name: OPENED_PROJECT.into(),
                            ..self.script.project.clone()
                        }
                    },
                    project,
                },
                Effect::ListWorkflows { project } => News::WorkflowsLoaded {
                    workflows: if here(&project) {
                        self.script.summaries()
                    } else {
                        Vec::new()
                    },
                    project,
                },
                Effect::ListProjectRuns { project } => News::ProjectRunsLoaded {
                    project,
                    runs: self.script.recent_runs.clone(),
                },
                _ => continue,
            };
            queue.extend(self.app.apply_news(news));
        }
    }

    fn tell(&mut self, news: News) {
        let effects = self.app.apply_news(news);
        self.send(effects);
    }

    fn answer(&mut self, asked: Option<usize>, verdict: &Verdict) -> Outcome {
        let asked = asked.and_then(|at| self.asked.get(at)).cloned();
        let (screen, question, run) = asked.ok_or("no run.preflight to answer")?;
        let mode = PreflightMode::Readiness;
        let report = self.script.report(&run, mode, verdict.clone());
        self.tell(News::PreflightLoaded {
            screen,
            question,
            report,
        });
        Ok(())
    }

    /// The run a start of `request` makes, as the daemon answers it as soon as it exists.
    fn started(&self, request: &RunRequest) -> RunView {
        let runs = self.script.recent_runs.iter();
        let some = runs.max_by_key(|run| run.revision).cloned();
        let steps = self.script.workflow(&request.workflow);
        RunView {
            id: RunId::from_parts(1_800_000_000_000, 7),
            revision: 1,
            workflow: request.workflow.clone(),
            request: request.request.clone(),
            status: RunStatus::Running,
            project: request.project.clone(),
            route: yunta_protocol::views::RouteView {
                nodes: Vec::new(),
                stops: steps
                    .map(|workflow| workflow.outline.stops.clone())
                    .unwrap_or_default(),
            },
            ..some.expect("the script has a run")
        }
    }

    // The keys.

    fn key(&mut self, key: KeyEvent) {
        let outcome = self.app.handle_key(key, false);
        self.send(outcome.effects);
    }

    /// Answers the newest `provider.models`.
    fn list_models(&mut self, changes: &BTreeMap<String, ListChange>) -> Outcome {
        let refresh = self.listing.take().ok_or("no provider.models to answer")?;
        let lists = self.script.listed(&self.lists, changes);
        self.tell(News::ProviderModelsLoaded { refresh, lists });
        Ok(())
    }

    /// Closes the open lists, which cover what is under them.
    fn close_lists(&mut self) {
        for _ in 0..MOST_KEYS {
            if self.paint().list.is_none() {
                return;
            }
            self.press(KeyCode::Esc);
        }
    }

    /// Presses `key` until `there` holds of the grid. A screen that holds still for a start in
    /// flight never gets there, and that is no failure.
    fn press_until(&mut self, key: KeyCode, there: impl Fn(&Painted) -> bool) -> Outcome {
        for _ in 0..MOST_KEYS {
            let seen = self.paint();
            if there(&seen) || self.starting.is_some() {
                return Ok(());
            }
            self.press(key);
        }
        let grid = self.paint().rows.join("\n");
        Err(format!("{key:?} does not reach it:\n{grid}"))
    }

    /// Walks the screen to the place where `there` holds.
    fn reach(&mut self, there: impl Fn(&Painted) -> bool) -> Outcome {
        let stated = self.sent.len();
        let picks_models = self.paint().picks_models();
        self.close_lists();
        if picks_models {
            self.sent.truncate(stated);
        }
        self.press_until(KeyCode::Tab, there)
    }

    /// Opens the list of the pill `kind`.
    fn open_pill(&mut self, kind: PillKind) -> Outcome {
        let headings: &[&str] = match kind {
            PillKind::Workflow => &["Choose a workflow"],
            PillKind::Model => &["Models", "Model"],
            PillKind::Decisions => &["Decisions"],
            PillKind::Limit => &["Limit for this run"],
            PillKind::Options => &["Options"],
        };
        let is_open = |seen: &Painted| {
            let list = seen.list.as_ref();
            list.is_some_and(|list| headings.contains(&list.heading.as_str()))
        };
        if is_open(&self.paint()) {
            return Ok(());
        }
        let pills = self.app.new_runs.current().run.pills();
        let at = pills.iter().position(|pill| pill.kind == kind);
        let at = at.ok_or("the screen has no such pill")?;
        self.reach(|seen| seen.pills.get(at).is_some_and(|pill| pill.on))?;
        self.press(KeyCode::Enter);
        if self.starting.is_none() && !is_open(&self.paint()) {
            return Err("the pill does not open its list".into());
        }
        Ok(())
    }

    /// Goes to the row that reads `label` in the open list.
    fn reach_row(&mut self, label: &str) -> Outcome {
        self.press_until(KeyCode::Down, |seen| {
            let on = seen.list.as_ref().and_then(PaintedList::label_on);
            on.is_some_and(|on| on == label)
        })
    }

    fn take_row(&mut self, label: &str) -> Outcome {
        self.reach_row(label)?;
        self.press(KeyCode::Enter);
        Ok(())
    }

    /// Reaches `field` so the next key writes in it or takes it.
    fn reach_field(&mut self, field: &str) -> Outcome {
        if field == REQUEST_FIELD {
            if self.paint().text_is_offered() {
                self.reach(|seen| seen.on.as_deref().is_some_and(|on| on.starts_with('+')))?;
                self.press(KeyCode::Enter);
            }
            return self.reach(|seen| seen.focus == Some(Focused::Text));
        }
        if let Some(at) = limit_field(field) {
            self.open_pill(PillKind::Limit)?;
            return self.press_until(KeyCode::Tab, |seen| {
                let limit = seen.limit.as_ref();
                limit.is_some_and(|limit| limit.fields.get(at).is_some_and(|field| field.on))
            });
        }
        if let Some(option) = self.option(field) {
            let there = |seen: &Painted| {
                let list = seen.list.as_ref();
                list.is_some_and(|list| list.heading == option.label)
            };
            if there(&self.paint()) {
                return Ok(());
            }
            self.open_pill(PillKind::Options)?;
            return self.reach_row(&option.label);
        }
        self.reach(|seen| seen.focus == Some(Focused::Field(field.to_string())))
    }

    /// The input `name` when it is one of the options, which the box does not paint.
    fn option(&self, name: &str) -> Option<FieldView> {
        let mut options = self.app.new_runs.current().run.options().into_iter();
        options.find(|option| option.input == name)
    }

    fn go_to_runs(&mut self) -> Outcome {
        for _ in 0..MOST_KEYS {
            self.paint();
            if self.app.screen == ScreenId::Runs {
                return Ok(());
            }
            self.press(KeyCode::Esc);
        }
        Err("Esc does not go back to the runs".into())
    }

    // The steps.

    fn take(&mut self, step: &Step) -> Outcome {
        match step {
            Step::Open {} => self.press(KeyCode::Char('s')),
            Step::ComeBack {} => {
                self.go_to_runs()?;
                self.press(KeyCode::Char('s'));
            }
            Step::Leave {} => {
                self.close_lists();
                self.press(KeyCode::Esc);
            }
            Step::Type { field, text } => {
                self.wrote = true;
                // A limit that opens on an amount has it selected, so the first key takes its place.
                let writes_over =
                    limit_field(field).is_some() && self.look().limit.is_none() && !text.is_empty();
                self.reach_field(field)?;
                let option = self.option(field);
                let seen = self.paint();
                let writes = seen.limit.is_some()
                    || seen.list.is_none_or(|list| {
                        let label = option.as_ref().map(|option| &option.label);
                        label == Some(&list.heading)
                    });
                if !writes {
                    self.press(KeyCode::Enter);
                }
                if writes_over {
                    for letter in text.chars() {
                        self.press(KeyCode::Char(letter));
                    }
                } else {
                    self.write(text);
                }
            }
            Step::LeaveField { field } => {
                let key = match self.option(field) {
                    Some(_) => KeyCode::Esc,
                    None if limit_field(field).is_some() => KeyCode::Esc,
                    None => KeyCode::Tab,
                };
                self.press(key);
            }
            Step::Choose { field, value } => self.choose(field, value)?,
            Step::PickWorkflow { workflow } => {
                self.open_pill(PillKind::Workflow)?;
                for letter in workflow.chars() {
                    self.press(KeyCode::Char(letter));
                }
                self.take_row(workflow)?;
            }
            Step::OpenModels {} => {
                let stated = self.sent.len();
                self.open_pill(PillKind::Model)?;
                // The keys leave the text on the way to the pill, which asks about what it says.
                if self.wrote {
                    self.sent.truncate(stated);
                }
            }
            Step::CloseModels {} => self.close_lists(),
            Step::OpenLimit {} => self.open_pill(PillKind::Limit)?,
            Step::EnterModels { row } => {
                self.press_until(KeyCode::Down, |seen| {
                    let on = seen.steps.as_ref().and_then(|steps| steps.on.as_ref());
                    on == Some(row)
                })?;
                self.press(KeyCode::Enter);
            }
            Step::BackToSteps {} => {
                same(&self.models()?.goes_back, &true)?;
                self.press_until(KeyCode::Esc, |seen| seen.steps.is_some())?;
            }
            Step::ChooseByStep {} => {
                self.leave_search()?;
                self.press(KeyCode::Char('c'));
            }
            Step::BackToDefaults {} => {
                same(&self.steps()?.shown.back_to_defaults, &true)?;
                self.press(KeyCode::Char('d'));
            }
            Step::PickModel { provider, model } => self.pick(provider, model)?,
            Step::NextModel {} => self.step_model(KeyCode::Down, KeyCode::Up)?,
            Step::PreviousModel {} => self.step_model(KeyCode::Up, KeyCode::Down)?,
            Step::SearchModels { text } => {
                self.go_to_search()?;
                self.write(text);
            }
            Step::EnterInSearch {} => {
                self.go_to_search()?;
                self.press(KeyCode::Enter);
            }
            Step::FoldOlder { provider } => self.fold(provider)?,
            Step::TakeEffort { level } => self.take_effort(level)?,
            Step::RaiseEffort {} => self.press(KeyCode::Right),
            Step::LowerEffort {} => self.press(KeyCode::Left),
            Step::TakeOwnEffort {} => self.take_own_effort(KeyCode::Tab)?,
            Step::LookForModels {} => {
                self.leave_search()?;
                self.press(KeyCode::Char('r'));
            }
            Step::ModelsListed { changes } => self.list_models(changes)?,
            Step::Decide { gate, answer } => {
                let workflow = self.app.new_runs.current().run.report();
                let workflow = workflow.map(|report| report.workflow.clone());
                let outline = workflow.and_then(|name| self.script.workflow(&name));
                let decisions = outline.map(|found| found.outline.decisions.as_slice());
                let mut decisions = decisions.unwrap_or_default().iter();
                let decision = decisions.find(|decision| decision.gate == *gate);
                let decision = decision.ok_or("the workflow has no such gate")?.clone();
                self.open_pill(PillKind::Decisions)?;
                self.take_row(&decision.question)?;
                let mut answers = decision.answers.iter();
                let label = match answers.find(|at| Some(&at.id) == answer.as_ref()) {
                    Some(answer) => &answer.label,
                    None if decision.recommended => "Agent decides",
                    None => "Ask me",
                };
                self.take_row(label)?;
            }
            Step::AskAtEveryGate { on } => {
                self.open_pill(PillKind::Decisions)?;
                self.take_row(if *on {
                    "Ask at every gate"
                } else {
                    "Ask when needed"
                })?;
            }
            Step::StartFrom { branch } => {
                self.open_branches()?;
                self.take_row(branch)?;
            }
            Step::IncludeUncommitted { on } => {
                self.open_branches()?;
                self.reach_row("Include uncommitted changes")?;
                let list = self.paint().list;
                let row = list.as_ref().and_then(|list| list.row_on());
                same(&row.map(|row| row.checked), &Some(Some(!on)))?;
                self.press(KeyCode::Enter);
            }
            Step::PickRecent { request } => {
                self.reach(|seen| seen.focus == Some(Focused::Recent(request.clone())))?;
                self.press(KeyCode::Enter);
            }
            Step::Start {} => {
                // Enter starts from a text, and Ctrl+S from anywhere.
                let seen = self.paint();
                if seen.cursor.is_some() && seen.list.is_none() {
                    self.press(KeyCode::Enter);
                } else {
                    self.key(KeyEvent {
                        modifiers: KeyModifiers::CONTROL,
                        ..KeyEvent::plain(KeyCode::Char('s'))
                    });
                }
            }
            Step::TakeWayOut { label } => {
                let label = self.theme.words(label);
                self.reach(|seen| seen.focus == Some(Focused::WayOut(label.clone())))?;
                self.press(KeyCode::Enter);
            }
            Step::Report(verdict) => self.answer(self.asked.len().checked_sub(1), verdict)?,
            Step::LateReport(verdict) => self.answer(self.asked.len().checked_sub(2), verdict)?,
            Step::RefuseStart(verdict) => {
                let (screen, run) = self.starting.take().ok_or("no start is in flight")?;
                let error = self.script.refusal(&run, verdict.clone());
                let error = error.ok_or("nothing refuses it")?;
                self.tell(News::StartRunFailed { screen, error });
            }
            Step::RunStarted { warnings, says } => {
                let (screen, request) = self.starting.take().ok_or("no start is in flight")?;
                let answer = serde_json::to_value(RunStartResult {
                    run: self.started(&request),
                    warnings: warnings.clone(),
                });
                let start = Effect::StartRun {
                    screen,
                    params: Box::default(),
                };
                self.tell(start.decode_response(answer.map_err(|error| error.to_string())?));
                let run = self.started(&request);
                let builder = Addressee {
                    to: AddresseeKind::NextAgent {
                        node: NodePath::parse("build").expect("the step has a path"),
                    },
                    label: "builder".into(),
                    prompt: PROMPT.into(),
                    note: None,
                    external: false,
                };
                self.reads_the_run(&run, vec![builder]);
                return self.window_warns_of(says);
            }
            observed => return self.observe(observed),
        }
        Ok(())
    }

    /// Whether the window of the run warns of `says` and of nothing else, over the text of its box.
    fn window_warns_of(&mut self, says: &[String]) -> Outcome {
        let border = self.theme.border_set();
        let within = |row: String| {
            let row = row.trim().trim_start_matches(border.vertical_left);
            row.trim_end_matches(border.vertical_right)
                .trim()
                .to_owned()
        };
        let rows = self.paint_on((WIDE.0, TALL)).rows.into_iter();
        let the_box = rows.skip_while(|row| !row.trim_start().starts_with(border.top_left));
        let words = the_box.skip(1).map(within).filter(|row| !row.is_empty());
        let prompt = self.plain(PROMPT);
        let over: Vec<String> = words.take_while(|row| *row != prompt).collect();
        let says: Vec<String> = says.iter().map(|words| self.plain(words)).collect();
        same(&over.join(" "), &says.join(" "))
    }

    /// The daemon answers what the window of `run` reads.
    fn reads_the_run(&mut self, run: &RunView, takes: Vec<Addressee>) {
        let this_run = RunIdParams {
            run_id: run.id.clone(),
        };
        let thread = RunThread {
            run: run.id.clone(),
            revision: run.revision,
            outlook: Outlook {
                text: String::new(),
                at: None,
            },
            moment: String::new(),
            entries: Vec::new(),
            visits: Vec::new(),
            addressees: takes,
        };
        for (call, answer) in [
            (Call::ReadRun(this_run.clone()), serde_json::json!(run)),
            (Call::ReadThread(this_run), serde_json::json!(thread)),
        ] {
            self.tell_window(run, call, Ok(answer));
        }
    }

    fn tell_window(
        &mut self,
        run: &RunView,
        call: Call,
        answer: Result<serde_json::Value, ProtocolError>,
    ) {
        self.tell(News::RunAnswered {
            run_id: run.id.clone(),
            call: call.into(),
            answer,
        });
        self.paint();
    }

    fn choose(&mut self, field: &str, value: &str) -> Outcome {
        self.reach_field(field)?;
        self.press(KeyCode::Enter);
        let checkbox = self.option(field).map(|option| option.control);
        if checkbox == Some(Control::Checkbox) {
            return same(&self.at(field)?.0, &value.to_string());
        }
        self.take_row(match value {
            "" => "Select…",
            "true" => "Yes",
            "false" => "No",
            value => value,
        })
    }

    fn open_branches(&mut self) -> Outcome {
        let is_open = |seen: &Painted| {
            let list = seen.list.as_ref();
            list.is_some_and(|list| list.heading == "Start from")
        };
        if is_open(&self.paint()) {
            return Ok(());
        }
        self.reach(|seen| seen.focus == Some(Focused::StartFrom))?;
        self.press(KeyCode::Enter);
        Ok(())
    }

    fn steps(&mut self) -> Result<PaintedSteps, String> {
        let steps = self.look().steps;
        steps.ok_or_else(|| "the steps are not open".into())
    }

    fn observe(&mut self, step: &Step) -> Outcome {
        match step {
            Step::PreflightSent(sent) => match self.sent.pop_front() {
                Some(Request::Preflight(params)) => {
                    self.wrote = false;
                    same(&params.mode, &PreflightMode::Readiness)?;
                    same(&params.run, &self.script.request(sent))
                }
                other => Err(format!("the screen sent {other:?}")),
            },
            Step::StartSent(sent) => match self.sent.pop_front() {
                Some(Request::Start(params)) => {
                    same(
                        &(params.return_after_commit, &params.follows),
                        &(true, &None),
                    )?;
                    same(&params.run.idempotency_key.is_some(), &true)?;
                    same(
                        &RunRequest {
                            idempotency_key: None,
                            ..params.run
                        },
                        &self.script.request(sent),
                    )
                }
                other => Err(format!("the screen sent {other:?}")),
            },
            Step::ModelsAsked { refresh } => same(&self.models_asked.pop_front(), &Some(*refresh)),
            Step::NothingSent {} => self.nothing_sent(),
            Step::FieldShows { field, text } => same(&self.at(field)?.0, text),
            Step::FieldSays { field, words } => {
                let words = words.as_ref().map(|words| self.plain(words));
                same(&self.at(field)?.1, &words)
            }
            Step::FieldFocused { field } => {
                let seen = self.paint();
                if let Some(at) = limit_field(field) {
                    let limit = seen.limit.ok_or("the limit is not open")?;
                    let on = limit.fields.get(at).is_some_and(|field| field.on);
                    return same(&(on, seen.cursor.is_some()), &(true, true));
                }
                if let Some(option) = self.option(field) {
                    let list = seen.list.map(|list| (list.heading, seen.cursor.is_some()));
                    return same(&list, &Some((option.label, true)));
                }
                let stated = match field.as_str() {
                    REQUEST_FIELD => Focused::Text,
                    name => Focused::Field(name.to_string()),
                };
                same(&seen.focus, &Some(stated))
            }
            Step::WayOutFocused { label } => {
                same(&self.paint().focus, &Some(Focused::WayOut(label.clone())))
            }
            Step::TitleSays { words } => {
                self.close_lists();
                let title = self.look().title;
                let cut = title.strip_suffix(self.theme.ellipsis());
                match cut.filter(|_| self.size.0 < WIDE.0) {
                    Some(start) => same(&words.starts_with(start), &true),
                    None => same(&title, words),
                }
            }
            Step::TextReadsAs { label } => {
                self.close_lists();
                same(&self.look().text.map(|text| text.label), label)
            }
            Step::BoxSays { words } => {
                self.close_lists();
                let says = self.look().says;
                if says.contains(words) {
                    Ok(())
                } else {
                    Err(format!("the box says {says:?}"))
                }
            }
            Step::PillsShow { pills } => {
                self.close_lists();
                let named = self.app.new_runs.current().run.pills();
                let shown = self.look().pills.into_iter().zip(&named);
                let shown: Vec<ShownPill> = shown
                    .map(|(pill, named)| ShownPill {
                        name: named.kind.name().to_string(),
                        label: self.without_provider(&pill.label),
                        state: pill.state,
                    })
                    .collect();
                let stated = pills.iter().map(|pill| ShownPill {
                    label: self.theme.words(&pill.label),
                    ..pill.clone()
                });
                same(&shown, &stated.collect())
            }
            Step::ModelPillShows(stated) => {
                let named = self.app.new_runs.current().run.pills();
                let at = named.iter().position(|pill| pill.kind == PillKind::Model);
                // An open list goes under it.
                let pills = self.paint_on((self.size.0, TALL)).pills;
                let pill = at.and_then(|at| pills.get(at)).ok_or("no model pill")?;
                let provider = stated.provider.iter().map(|name| format!(" · {name}"));
                let words = stated.label.clone() + &provider.collect::<String>();
                same(
                    &(pill.label.clone(), pill.state),
                    &(self.theme.words(&words), stated.state),
                )
            }
            // A terminal has no other words for the pill than the ones it paints.
            Step::LimitReads { spoken } => {
                let mut pills = self.app.new_runs.current().run.pills().into_iter();
                let pill = pills.find(|pill| pill.kind == PillKind::Limit);
                same(&pill.map(|pill| pill.spoken).as_ref(), &Some(spoken))
            }
            Step::LimitSetBy { cost, tokens } => {
                let fields = self.limit()?.fields.into_iter();
                let set_by: Vec<_> = fields.map(|field| field.set_by).collect();
                same(&set_by, &vec![cost.clone(), tokens.clone()])
            }
            Step::PastRunsShow { past } => self.past_runs_show(past.as_ref()),
            // Going back from the models asks the daemon again, so this looks at the screen as it is.
            Step::LowPlansShow { plans, text } => {
                let shown = self.app.new_runs.current().run.low_plans(self.script.now);
                let held = shown.iter().flat_map(|low| &low.plans);
                let held = held.map(|plan| ShownLowPlan {
                    says: plan.says.clone(),
                    resets_at: plan.resets_at,
                });
                same(&held.collect::<Vec<_>>(), plans)?;
                same(&shown.map(|low| low.text), text)?;
                let warnings = self.look().warnings.join(" ");
                let says = plans.iter().map(|plan| &plan.says).chain(text);
                let missing: Vec<_> = says
                    .filter(|words| !warnings.contains(&self.plain(words)))
                    .collect();
                same(&missing, &Vec::new())
            }
            Step::ModelsOpen { open } => same(&self.paint().picks_models(), open),
            Step::StepModelsShow(stated) => {
                let rows = stated.rows.iter().map(|row| ShownStepRow {
                    steps: row.steps.clone(),
                    model: self.theme.words(&row.model),
                    changed: row.changed,
                    stop: row.stop.as_ref().map(|words| self.plain(words)),
                });
                let words = |words: &Option<String>| Some(self.theme.words(words.as_ref()?));
                let stated = ShownStepModels {
                    all: words(&stated.all),
                    rows: rows.collect(),
                    keep: words(&stated.keep),
                    back_to_defaults: stated.back_to_defaults,
                };
                same(&self.steps()?.shown, &stated)
            }
            Step::ModelsShow(stated) => {
                let seen = self.models()?;
                let by_step = self.paint_on((WIDE.0, TALL)).keys.contains("c by step");
                // While a person writes, the key is a letter.
                let by_step = by_step || (stated.by_step && self.paint().cursor.is_some());
                same(
                    &(seen.title.as_str(), seen.goes_back, by_step),
                    &(stated.title.as_str(), stated.goes_back, stated.by_step),
                )?;
                let listed = ShownList {
                    sections: stated.sections.clone(),
                    no_match: stated.no_match.clone(),
                };
                lists(seen, &listed, self.theme)
            }
            Step::PickedModelIs { provider, model } => {
                self.models()?;
                let picked = self.paint().models.and_then(|models| models.picked());
                same(&picked, &Some((provider.clone(), model.clone())))
            }
            Step::DockShows(stated) => {
                same(&self.models()?.dock, &dock_in_text(stated, self.theme))
            }
            Step::ModelsFooterSays { scope, checked } => {
                let seen = self.paint();
                let steps = seen.steps.map(|steps| (steps.scope, steps.checked));
                let models = seen.models.map(|models| (models.scope, models.checked));
                let says = steps.or(models).ok_or("the models are not open")?;
                same(&says, &(scope.clone(), self.theme.words(checked)))
            }
            Step::SummarySays { words } => {
                self.close_lists();
                same(&self.look().summary, words)
            }
            Step::StopsShow { stops } => {
                self.close_lists();
                same(&self.look().stops, stops)
            }
            Step::WarningsShow { words } => {
                self.close_lists();
                let words: Vec<_> = words.iter().map(|words| self.plain(words)).collect();
                // A plan that is nearly used stands among them, and has a step of its own.
                let low = self.app.new_runs.current().run.low_plans(self.script.now);
                let low = low.map_or(0, |low| low.plans.len());
                let mut warnings = self.look().warnings;
                warnings.truncate(warnings.len() - low.min(warnings.len()));
                same(&warnings, &words)
            }
            Step::NoticeSays { words } => {
                self.close_lists();
                let words = words.as_ref().map(|words| self.plain(words));
                same(&self.look().notice, &words)
            }
            Step::WaysOut { labels } => {
                self.close_lists();
                let labels = labels.iter().map(|label| self.theme.words(label));
                same(&self.look().ways_out, &labels.collect())
            }
            Step::RecentsShow { runs } => {
                self.close_lists();
                same(&self.look().recent, runs)
            }
            Step::StartSays { words } => {
                let keys = self.paint().keys;
                let says = match keys.trim_start() {
                    keys if keys.starts_with("STARTING") => "Starting…",
                    keys if keys.contains(" start ") => "Start run",
                    _ => "",
                };
                same(&says, &words.as_str())
            }
            Step::ScreenOpen { open } => same(&self.paint().is_new_run(), open),
            other => Err(format!("the driver does not run {other:?}")),
        }
    }

    fn nothing_sent(&self) -> Outcome {
        same(&self.sent, &VecDeque::new())?;
        same(&self.models_asked, &VecDeque::new())
    }

    /// The words of a pill without the provider at the end of the model's.
    fn without_provider(&self, label: &str) -> String {
        let mut lists = self.script.lists.iter();
        let bare = lists.find_map(|list| {
            let provider = self.theme.words(&format!(" · {}", list.provider_name));
            label.strip_suffix(&provider)
        });
        bare.unwrap_or(label).to_string()
    }

    /// `words` as a terminal paints them: it has no typeface for code.
    fn plain(&self, words: &str) -> String {
        self.theme.words(&words.replace('`', ""))
    }

    /// The limit as it is painted, opened if it was not.
    fn limit(&mut self) -> Result<PaintedLimit, String> {
        self.open_pill(PillKind::Limit)?;
        let limit = self.look().limit;
        limit.ok_or_else(|| "the limit is not open".to_string())
    }

    fn past_runs_show(&mut self, stated: Option<&ShownPastRuns>) -> Outcome {
        let picker = self.app.new_runs.current().run.limit_picker();
        let on_line = |at: u64, says: String| ShownOnLine { at, says };
        let held = picker.and_then(|picker| picker.past);
        let held = held.map(|past| ShownPastRuns {
            says: past.says,
            runs: (past.runs.into_iter())
                .map(|run| on_line(run.amount, run.says))
                .collect(),
            limit: past.limit.map(|limit| on_line(limit.amount, limit.says)),
            of: past.of,
            reader: past.reader,
        });
        same(&held.as_ref(), &stated)?;
        // Enter keeps an amount and closes the limit, so what it says beside it is a tap away.
        let limit = match (self.look().limit, stated) {
            (None, None) => return Ok(()),
            (None, Some(_)) => self.limit()?,
            (Some(limit), _) => limit,
        };
        let seen = limit.past.join(" ");
        let mut rest = seen.as_str();
        let words = stated.iter().flat_map(|past| {
            let runs = past.runs.iter().map(|run| run.says.clone());
            let limit = past.limit.iter().map(|it| format!("Limit {}", it.says));
            [past.says.clone()].into_iter().chain(runs).chain(limit)
        });
        for words in words {
            let at = rest.find(&words);
            let at = at.ok_or_else(|| format!("it does not say {words:?} there: {seen:?}"))?;
            rest = rest.get(at + words.len()..).unwrap_or_default();
        }
        same(&seen.is_empty(), &stated.is_none())
    }

    /// The text of `field` and the words at it, as the grid shows them.
    fn at(&mut self, field: &str) -> Result<(String, Option<String>), String> {
        if let Some(at) = limit_field(field) {
            let mut fields = self.limit()?.fields.into_iter();
            let field = fields.nth(at).ok_or("the limit has no such field")?;
            return Ok((field.text, field.words));
        }
        let Some(option) = self.option(field) else {
            self.close_lists();
            let seen = self.look();
            if field == REQUEST_FIELD {
                let text = seen.text.ok_or("the screen paints no text")?;
                return Ok((text.text, text.words));
            }
            let mut fields = seen.fields.into_iter();
            let field = fields.find(|at| at.label == field);
            let field = field.ok_or("the screen paints no such field")?;
            return Ok((field.text, field.words));
        };
        let writing = self.look().list.filter(|list| list.heading == option.label);
        if let Some(list) = writing {
            let said = list.rows.iter().filter(|row| row.warns);
            let said: Vec<&str> = said.map(|row| row.label.as_str()).collect();
            let text = list.rows.iter().filter(|row| !row.warns);
            let text = text.map(|row| row.label.clone()).collect::<String>();
            return Ok((text, (!said.is_empty()).then(|| said.join(" "))));
        }
        self.open_pill(PillKind::Options)?;
        let list = self.look().list.ok_or("the list is not open")?;
        let mut rows = list
            .rows
            .into_iter()
            .skip_while(|row| row.label != option.label);
        let row = rows.next().ok_or("the list has no such row")?;
        let said: Vec<String> = rows
            .take_while(|row| !row.takes)
            .filter(|row| row.warns)
            .map(|row| row.label)
            .collect();
        let text = match row.checked {
            Some(on) => on.to_string(),
            None => row.value,
        };
        Ok((text, (!said.is_empty()).then(|| said.join(" "))))
    }

    // The grid.

    /// The terminal's own grid.
    fn paint(&mut self) -> Painted {
        self.paint_on(self.size)
    }

    /// The grid that shows all of the screen at once.
    fn look(&mut self) -> Painted {
        self.paint_on(self.whole)
    }

    fn paint_on(&mut self, size: (u16, u16)) -> Painted {
        self.app.paint(size, self.theme, Painted::read)
    }
}

impl PressesPicker for Driver<'_> {
    fn give(&mut self, key: KeyEvent) {
        self.key(key);
    }

    fn is_writing(&mut self) -> bool {
        self.paint().cursor.is_some()
    }

    fn seen_picker(&mut self) -> Option<PaintedPicker> {
        self.paint().models
    }

    fn whole_picker(&mut self) -> Option<PaintedPicker> {
        self.paint_on((self.size.0, TALL)).models
    }
}

/// What has the focus on the painted grid.
#[derive(Debug, Clone, PartialEq)]
enum Focused {
    /// The text cursor is in the text of the run.
    Text,
    /// The field with this label.
    Field(String),
    WayOut(String),
    StartFrom,
    /// The recent run with this request.
    Recent(String),
    /// Something else, which `Painted::on` reads.
    Other,
}

#[derive(Debug, Clone, PartialEq)]
struct PaintedPill {
    label: String,
    state: ShownPillState,
    on: bool,
}

/// A field of the box, or its text.
#[derive(Debug, Clone, PartialEq)]
struct PaintedField {
    label: String,
    text: String,
    words: Option<String>,
}

/// A row of the open list. A second line of a row is one of its own, with nothing to take.
#[derive(Debug, Clone, PartialEq)]
struct PaintedRow {
    label: String,
    value: String,
    checked: Option<bool>,
    /// Whether the value has the mark of one a person changed.
    changed: bool,
    on: bool,
    selected: bool,
    muted: bool,
    takes: bool,
    warns: bool,
}

/// An amount of the limit.
#[derive(Debug, Clone, Default, PartialEq)]
struct PaintedAmount {
    text: String,
    set_by: Option<String>,
    words: Option<String>,
    on: bool,
}

/// The two amounts of the limit, the cost first, and what stands under them.
#[derive(Debug, Clone, Default, PartialEq)]
struct PaintedLimit {
    fields: Vec<PaintedAmount>,
    past: Vec<String>,
}

/// Which amount of the limit the script calls `field`.
fn limit_field(field: &str) -> Option<usize> {
    [COST_LIMIT_FIELD, TOKEN_LIMIT_FIELD]
        .iter()
        .position(|name| *name == field)
}

/// The rows of the run with the model of each.
#[derive(Debug, Clone, Default, PartialEq)]
struct PaintedSteps {
    shown: ShownStepModels,
    /// The label of the row the keys are on.
    on: Option<String>,
    scope: String,
    checked: String,
}

#[derive(Debug, Clone, PartialEq)]
struct PaintedList {
    heading: String,
    rows: Vec<PaintedRow>,
}

impl PaintedList {
    fn row_on(&self) -> Option<&PaintedRow> {
        self.rows.iter().find(|row| row.on)
    }

    /// The label of the row the keys are on, with the lines it goes on in.
    fn label_on(&self) -> Option<String> {
        let mut rows = self.rows.iter().skip_while(|row| !row.on);
        let first = rows.next()?;
        let more = rows.take_while(|row| row.selected && row.value.is_empty());
        let words = std::iter::once(first).chain(more);
        Some(
            words
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

/// The screen as a person reads it.
#[derive(Debug, Clone, Default)]
struct Painted {
    rows: Vec<String>,
    /// The bottom row.
    keys: String,
    cursor: Option<Position>,
    title: String,
    focus: Option<Focused>,
    /// The words of what has the focus.
    on: Option<String>,
    fields: Vec<PaintedField>,
    text: Option<PaintedField>,
    /// The words of the box that belong to no field and to no notice.
    says: Vec<String>,
    notice: Option<String>,
    ways_out: Vec<String>,
    pills: Vec<PaintedPill>,
    summary: String,
    stops: Vec<String>,
    warnings: Vec<String>,
    recent: Vec<ShownRun>,
    list: Option<PaintedList>,
    steps: Option<PaintedSteps>,
    models: Option<PaintedPicker>,
    limit: Option<PaintedLimit>,
}

impl Painted {
    fn is_new_run(&self) -> bool {
        let keys = self.keys.trim_start();
        let modes = ["NEW RUN", "MODEL", "STARTING"];
        modes.iter().any(|mode| keys.starts_with(mode))
    }

    /// Whether the models of the run are open, on its rows or on those of one.
    const fn picks_models(&self) -> bool {
        self.steps.is_some() || self.models.is_some()
    }

    fn text_is_offered(&self) -> bool {
        self.text.is_none() && !self.says.is_empty()
    }

    fn read(grid: &Grid<'_>, cursor: Option<Position>) -> Self {
        let rows = buffer_to_plain_lines(grid.buffer);
        let keys = rows.last().cloned().unwrap_or_default();
        let mut seen = Self {
            rows,
            keys,
            cursor,
            ..Self::default()
        };
        if seen.is_new_run() {
            seen.read_screen(grid);
        }
        seen
    }

    fn read_screen(&mut self, grid: &Grid<'_>) {
        let corner = grid.theme.border_set().top_left;
        let foot = grid.theme.border_set().bottom_left;
        let width = usize::from(grid.buffer.area.width);
        let height = self.rows.len();
        if let Some(popup) = PaintedPopup::read(grid, 2) {
            self.steps = PaintedSteps::read(grid, &popup);
            self.models = PaintedPicker::read(grid, &popup);
            self.limit = PaintedLimit::read(grid, &popup);
            self.list = Some(PaintedList::read(grid, &popup));
        }

        let Some(top) = (0..height).find(|y| grid.text(*y, 1..2) == corner) else {
            return;
        };
        let bottom = (top + 1..height).find(|y| grid.text(*y, 1..2) == foot);
        let Some(bottom) = bottom else {
            return;
        };
        self.read_title(grid, top, width);
        let inside = BOX_SIDE..width - BOX_SIDE;
        let blank = |y: &usize| grid.text(*y, inside.clone()).trim().is_empty();
        let pills_from = (top + 1..bottom).rfind(blank).map_or(top + 1, |y| y + 1);
        for y in pills_from..bottom {
            for (x, words) in grid.words(y, inside.clone()) {
                self.read_pill(grid, x, y, &words);
            }
        }
        self.read_body(grid, top + 1..pills_from, inside);
        self.read_under(grid, bottom + 1..height - 1, UNDER_SIDE..width - UNDER_SIDE);
        if self.cursor.is_some() && self.list.is_none() && self.focus.is_none() {
            self.focus = Some(Focused::Text);
        }
    }

    fn focus_on(&mut self, focus: Focused, words: &str) {
        self.focus = Some(focus);
        self.on = Some(words.to_string());
    }

    fn read_title(&mut self, grid: &Grid<'_>, y: usize, width: usize) {
        let line = grid.theme.border_set().horizontal_top;
        let row = grid.text(y, 2..width);
        let border = format!(" {}", line.repeat(2));
        let row = row.split(border.as_str()).next().unwrap_or_default();
        let end = 2 + row.chars().count();
        let parts = grid.words(y, 2..end);
        let words = parts.iter().map(|(_, part)| grid.closed(part));
        self.title = words.collect::<Vec<_>>().join(" ");
        let on: Vec<usize> = (2..end)
            .filter(|x| grid.ink(*x, y) == Ink::Selected)
            .collect();
        if let (Some(from), Some(to)) = (on.first(), on.last()) {
            let words = grid.closed(&grid.text(y, *from..to + 1));
            let from = parts.last().is_some_and(|(x, _)| from >= x) && parts.len() > 1;
            let place = if from {
                Focused::StartFrom
            } else {
                Focused::Other
            };
            self.focus_on(place, &words);
        }
    }

    fn read_pill(&mut self, grid: &Grid<'_>, x: usize, y: usize, words: &str) {
        let ink = grid.ink(x, y);
        let on = ink == Ink::Selected;
        let label = grid.closed(words);
        let (label, state) = match label.strip_prefix("! ") {
            Some(label) => (label.to_string(), ShownPillState::Problem),
            None if grid.is_marked(x, y) => (label, ShownPillState::Changed),
            None => (label, ShownPillState::Default),
        };
        if on {
            self.focus_on(Focused::Other, &label);
        }
        self.pills.push(PaintedPill { label, state, on });
    }

    fn read_body(&mut self, grid: &Grid<'_>, rows: Range<usize>, inside: Range<usize>) {
        let blocks: Vec<Range<usize>> = {
            let blank = |y: usize| grid.text(y, inside.clone()).trim().is_empty();
            let mut blocks: Vec<Range<usize>> = Vec::new();
            for y in rows {
                if blank(y) {
                    continue;
                }
                match blocks.last_mut().filter(|block| block.end == y) {
                    Some(block) => block.end = y + 1,
                    None => blocks.push(y..y + 1),
                }
            }
            blocks
        };
        for (at, block) in blocks.into_iter().enumerate() {
            let first = grid
                .text(block.start, inside.clone())
                .trim_end()
                .to_string();
            let warns = grid.ink(inside.start, block.start) == Ink::Warning;
            let column = grid
                .words(block.start, inside.clone())
                .get(1)
                .map(|(x, _)| *x);
            if first.starts_with("[ ") || (warns && at > 0) {
                self.read_notice(grid, block, inside.clone());
            } else if first.starts_with("+ ") {
                self.says.push(first.trim_start_matches("+ ").to_string());
                if grid.ink(inside.start, block.start) == Ink::Selected {
                    self.focus_on(Focused::Other, &first);
                }
            } else if first.ends_with("needs nothing from you.") {
                self.says.push(first);
            } else if let Some(column) = column.filter(|_| at == 0) {
                self.read_fields(grid, block, inside.start, column, inside.end);
            } else {
                let labelled = ["Note for the agents", "Run name"].contains(&first.as_str());
                let label = if labelled { first } else { "Request".into() };
                let from = block.start + usize::from(labelled);
                self.text = Some(read_field(grid, label, from..block.end, inside.clone()));
            }
        }
    }

    fn read_fields(
        &mut self,
        grid: &Grid<'_>,
        block: Range<usize>,
        start: usize,
        column: usize,
        end: usize,
    ) {
        let label = |y: usize| grid.text(y, start..column).trim().to_string();
        let mut from = block.start;
        while from < block.end {
            let next = (from + 1..block.end).find(|y| !label(*y).is_empty());
            let next = next.unwrap_or(block.end);
            let name = label(from);
            let field = read_field(grid, name.clone(), from..next, column..end);
            let gutter = grid.text(from, start - 2..start);
            if gutter.trim() == grid.theme.cursor_glyph() {
                self.focus_on(Focused::Field(name), &field.text.clone());
            }
            self.fields.push(field);
            from = next;
        }
    }

    fn read_notice(&mut self, grid: &Grid<'_>, block: Range<usize>, inside: Range<usize>) {
        let mut said = Vec::new();
        for y in block {
            let row = grid.text(y, inside.clone()).trim_end().to_string();
            if !row.starts_with("[ ") {
                said.push(row);
                continue;
            }
            for (x, _) in row.match_indices("[ ") {
                let label = row.get(x + 2..).and_then(|rest| rest.split(" ]").next());
                let label = label.unwrap_or_default().to_string();
                let x = inside.start + row.get(..x).map_or(0, |start| start.chars().count());
                if grid.ink(x, y) == Ink::Selected {
                    self.focus_on(Focused::WayOut(label.clone()), &label);
                }
                self.ways_out.push(label);
            }
        }
        self.notice = (!said.is_empty()).then(|| said.join(" "));
    }

    fn read_under(&mut self, grid: &Grid<'_>, rows: Range<usize>, columns: Range<usize>) {
        let row = |y: usize| grid.text(y, columns.clone()).trim_end().to_string();
        let heading = rows.clone().find(|y| row(*y) == RECENT_RUNS);
        let mut summary: Vec<String> = Vec::new();
        let mut opened = false;
        for y in rows.start..heading.unwrap_or(rows.end) {
            let words = row(y);
            let link = [HIDE_DETAILS, DETAILS]
                .into_iter()
                .find(|link| words.ends_with(link));
            if let Some(warning) = words.strip_prefix("! ") {
                self.warnings.push(warning.to_string());
                continue;
            }
            // The rows of a warning go on under its words, and the route starts at the edge.
            let goes_on = words.strip_prefix(&" ".repeat(WARNING_SIGN_CELLS));
            if let (Some(more), Some(warning)) = (goes_on, self.warnings.last_mut()) {
                warning.push(' ');
                warning.push_str(more);
                continue;
            }
            match link.filter(|_| !opened) {
                _ if words.is_empty() => {}
                Some(link) => {
                    opened = true;
                    let start = words.trim_end_matches(link).trim_end();
                    if !start.is_empty() {
                        summary.push(start.to_string());
                    }
                    let x = columns.start + words.chars().count() - link.len();
                    if grid.ink(x, y) == Ink::Selected {
                        self.focus_on(Focused::Other, link);
                    }
                }
                None if opened => self.read_stops(grid, &words),
                None => summary.push(words),
            }
        }
        self.summary = summary.join(" ");
        for y in heading.map_or(rows.end, |y| y + 1)..rows.end {
            let words = grid.words(y, columns.start + 2..columns.end);
            let [(_, request), .., (_, workflow)] = words.as_slice() else {
                continue;
            };
            if grid.text(y, columns.start..columns.start + 1) == grid.theme.cursor_glyph() {
                self.focus_on(Focused::Recent(request.clone()), request);
            }
            self.recent.push(ShownRun {
                request: request.clone(),
                workflow: workflow.clone(),
            });
        }
    }

    /// The stops of one row of the route, without the icon of a gate.
    fn read_stops(&mut self, grid: &Grid<'_>, row: &str) {
        let link = grid.theme.route_link();
        for stop in row
            .split(link)
            .map(str::trim)
            .filter(|stop| !stop.is_empty())
        {
            let inner = stop.strip_prefix("( ").and_then(|at| at.strip_suffix(" )"));
            let gate = format!("{} ", grid.theme.gate_glyph());
            let label = inner.or_else(|| stop.strip_prefix(gate.as_str()));
            self.stops.push(label.unwrap_or(stop).to_string());
        }
    }
}

/// The text of the rows of a field and the words under it.
fn read_field(
    grid: &Grid<'_>,
    label: String,
    rows: Range<usize>,
    columns: Range<usize>,
) -> PaintedField {
    let mut text = Vec::new();
    let mut words = Vec::new();
    for y in rows {
        let row = grid.text(y, columns.clone()).trim_end().to_string();
        match grid.ink(columns.start, y) {
            Ink::Warning => words.push(row),
            // The words of an empty field, which are not its text.
            Ink::Muted => {}
            Ink::Body | Ink::Selected => text.push(grid.closed(&row)),
        }
    }
    let text = match text.join("\n") {
        yes if yes == "Yes" => "true".to_string(),
        no if no == "No" => "false".to_string(),
        text => text,
    };
    // The words of a choice with nothing chosen, which with the focus read like any other.
    let text = if text == grid.theme.words("Select…") {
        String::new()
    } else {
        text
    };
    PaintedField {
        label,
        text,
        words: (!words.is_empty()).then(|| words.join(" ")),
    }
}

impl PaintedList {
    fn read(grid: &Grid<'_>, popup: &PaintedPopup) -> Self {
        let rows = popup.rows();
        let rows = rows.filter_map(|y| PaintedRow::read(grid, y, popup.columns.clone()));
        Self {
            heading: popup.heading.clone(),
            rows: rows.collect(),
        }
    }
}

impl PaintedLimit {
    fn read(grid: &Grid<'_>, popup: &PaintedPopup) -> Option<Self> {
        if popup.heading != "Limit for this run" {
            return None;
        }
        let (start, end) = (popup.columns.start, popup.columns.end);
        // The sign of the cursor and a space go before a label.
        let label = start + 2..start + 2 + LIMIT_LABEL_CELLS;
        let amount = label.end + LABEL_GAP..label.end + LABEL_GAP + AMOUNT_CELLS;
        let mut seen = Self::default();
        let mut rows = popup.rows();
        for y in rows.by_ref() {
            let row = grid.text(y, start..end);
            if row.trim().is_empty() {
                break;
            }
            let said = |cells: Range<usize>| {
                let words = grid.text(y, cells).trim().to_string();
                (!words.is_empty()).then_some(words)
            };
            if said(label.clone()).is_some() {
                let written = grid.ink(amount.start, y) != Ink::Muted;
                let text = said(amount.clone()).filter(|_| written);
                seen.fields.push(PaintedAmount {
                    text: text.unwrap_or_default(),
                    set_by: said(amount.end + LABEL_GAP..end),
                    words: None,
                    on: row.starts_with(grid.theme.cursor_glyph()),
                });
            } else if let Some(field) = seen.fields.last_mut() {
                let warns = grid.ink(amount.start, y) == Ink::Warning;
                let under = if warns {
                    &mut field.words
                } else {
                    &mut field.set_by
                };
                let more = said(amount.start..end).unwrap_or_default();
                *under = Some(match under.take() {
                    Some(words) => format!("{words} {more}"),
                    None => more,
                });
            }
        }
        let past = rows.map(|y| grid.text(y, start..end).trim().to_string());
        seen.past = past.filter(|row| !row.is_empty()).collect();
        Some(seen)
    }
}

impl PaintedSteps {
    fn read(grid: &Grid<'_>, popup: &PaintedPopup) -> Option<Self> {
        let (footer, parts) = popup.parts.split_last()?;
        if popup.heading != "Models" {
            return None;
        }
        let mut rows: Vec<ShownStepRow> = Vec::new();
        let mut seen = Self::default();
        let lines = parts.iter().cloned().flatten();
        for row in lines.filter_map(|y| PaintedRow::read(grid, y, popup.columns.clone())) {
            let last = rows.last_mut();
            match last.filter(|_| row.value.is_empty()) {
                None => rows.push(ShownStepRow {
                    steps: row.label,
                    model: row.value,
                    changed: row.changed,
                    stop: None,
                }),
                Some(last) if row.warns => {
                    let said = last.stop.take().map(|said| format!("{said} "));
                    last.stop = Some(said.unwrap_or_default() + &row.label);
                }
                Some(_) if row.muted => {
                    let said = seen.shown.keep.take().map(|said| format!("{said} "));
                    seen.shown.keep = Some(said.unwrap_or_default() + &row.label);
                }
                Some(last) => last.steps = format!("{} {}", last.steps, row.label),
            }
            if row.on {
                seen.on = Some(String::new());
            }
            // The label of the row with the keys may go on in the next one.
            if seen.on.is_some() && row.selected {
                seen.on = rows.last().map(|row| row.steps.clone());
            }
        }
        if rows.first().is_some_and(|row| row.steps == "All steps") {
            seen.shown.all = Some(rows.remove(0).model);
        }
        seen.shown.rows = rows;
        (seen.scope, seen.checked) = read_footer(grid, footer.clone(), &popup.columns);
        seen.shown.back_to_defaults = seen.checked == BACK_TO_DEFAULTS;
        Some(seen)
    }
}

impl PaintedRow {
    fn read(grid: &Grid<'_>, y: usize, columns: Range<usize>) -> Option<Self> {
        let row = grid.text(y, columns.clone());
        let on = row.starts_with(grid.theme.cursor_glyph());
        let rest: String = row.chars().skip(usize::from(on)).collect();
        let sign = rest.trim_start();
        let checked = match sign.get(..4) {
            Some("[x] ") => Some(true),
            Some("[ ] ") => Some(false),
            _ => None,
        };
        let start = columns.end - sign.chars().count();
        let in_force = format!("{} ", grid.theme.in_force_glyph());
        let start = if checked.is_some() {
            start + 4
        } else if sign.starts_with(&in_force) {
            start + 2
        } else {
            start
        };
        let mut words = grid.words(y, start..columns.end).into_iter().peekable();
        let (x, label) = words.next()?;
        let changed = words.peek().is_some_and(|(x, _)| grid.is_marked(*x, y));
        let value = words
            .map(|(_, word)| grid.closed(&word))
            .collect::<String>();
        let ink = grid.ink(x, y);
        Some(Self {
            // A row alone in the list opens nothing, and its label may hold the sign.
            label: grid.closed(&label),
            value: if value == grid.theme.opens_glyph() {
                String::new()
            } else {
                value
            },
            checked,
            changed,
            on,
            selected: ink == Ink::Selected,
            muted: ink == Ink::Muted,
            takes: ink == Ink::Body || on,
            warns: ink == Ink::Warning,
        })
    }
}
