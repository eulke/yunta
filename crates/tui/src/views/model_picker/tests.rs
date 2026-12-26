//! Runs the script of the pickers outside New run, [`ModelPickerScript`], on the terminal: each
//! case on a fresh [`TuiApp`], each person step as the keys a person presses, each answer of the
//! daemon as the [`News`] the runtime delivers, and each observation read from the painted grid.
//!
//! How the steps map:
//!
//! - `goes_on_with` reads the line of the run's window, which says the model alone: the provider is
//!   in the picker. While the picker is open it covers the window, so the line is read from a copy
//!   of the terminal that closes it.
//! - `pick_sent` presses `u` and confirms, on a copy too, and reads the `run.resume` it sends.
//! - The arrows pick each model they pass, and in Settings each pick goes to the draft. So
//!   `edits_made` compares the draft those edits leave with the one the stated edits leave.
//! - In a wide window a runner's fallbacks have a column; in a narrow one they are under its model.
//!   Its provider and what names it are not in its line: they are read where the terminal says
//!   them, in the help of the line and in the question before it is removed. Names without room
//!   there end in an ellipsis, and the open list has them all.
//! - `lead_says` reads what stands under the table while the keys are in it.
//! - `can_save` presses `w` on a copy: a draft that can be saved is checked first.
//! - `create_runner` is `+`, the key that adds one, on the runner being added.
//! - `another_model` presses `Enter` on that row of an open list. The arrows of a list pick
//!   nothing, so while its models are open `pick_model` goes to the model and presses `Enter`.
//! - The terminal scrolls the table, the models and the fallbacks, so what a case looks at is read
//!   from a taller grid of the same width, and every key is pressed on the terminal's own.

use std::collections::{BTreeMap, VecDeque};

use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::config::ConfigScope;
use yunta_domain::event::RunStatus;
use yunta_domain::id::RunnerName;
use yunta_domain::model::ModelPick;
use yunta_domain::settings::{form, ConfigEdit};
use yunta_protocol::methods::{ModelRefresh, Role};
use yunta_protocol::views::ProjectView;
use yunta_render::model_picker::CHOOSE_A_MODEL;
use yunta_render::runner_settings::{ANOTHER_MODEL, IF_IT_CANNOT_RUN};
use yunta_testkit::model_picker::{
    ListChange, ModelPickerScript, Place, ScriptCase, SettingsPlace, ShownFallback, ShownFallbacks,
    ShownList, ShownRule, ShownRunner, Step,
};

use crate::intent::{Effect, News, SettingsScope};
use crate::state::settings::runners::runner_line;
use crate::state::{seeded_app, ScreenId};
use crate::theme::TuiTheme;
use crate::views::buffer_to_plain_lines;
use crate::views::tests::painted::{
    dock_in_text, in_text, same, Grid, Ink, Outcome, PaintedPicker, PaintedPopup, PressesPicker,
    Watched, MOST_KEYS,
};

mod keys;

/// A terminal with room for a column of fallbacks.
const WIDE: (u16, u16) = (99, 60);

/// The smallest terminal there is a screen for.
const SMALL: (u16, u16) = (60, 24);

/// The rows of a grid where nothing of the script scrolls.
const TALL: u16 = 120;

/// Every case holds on the terminal; a failure names each case that fails, not only the first.
///
/// Reached by: `crates/render/src/model_picker.rs`, `crates/render/src/next_model.rs`, `crates/render/src/runner_settings.rs`, `crates/testkit/data/model_picker_script.json`, `crates/testkit/src/model_picker.rs`
#[test]
fn the_pickers_run_the_whole_script() {
    run_script(WIDE, &TuiTheme::plain_unicode());
}

/// Reached by: `crates/render/src/model_picker.rs`, `crates/render/src/next_model.rs`, `crates/render/src/runner_settings.rs`, `crates/testkit/data/model_picker_script.json`, `crates/testkit/src/model_picker.rs`
#[test]
fn the_pickers_of_the_smallest_terminal_run_the_whole_script() {
    run_script(SMALL, &TuiTheme::plain_unicode());
}

/// Reached by: `crates/render/src/model_picker.rs`, `crates/render/src/next_model.rs`, `crates/render/src/runner_settings.rs`, `crates/testkit/data/model_picker_script.json`, `crates/testkit/src/model_picker.rs`
#[test]
fn the_pickers_run_the_whole_script_without_the_glyphs_of_a_rich_terminal() {
    run_script(SMALL, &TuiTheme::plain_ascii());
}

fn run_script(size: (u16, u16), theme: &TuiTheme) {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    let failed: Vec<String> = script
        .cases
        .iter()
        .filter_map(|case| {
            let why = run(&script, case, size, theme).err()?;
            Some(format!("{}: {why}", case.name))
        })
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} cases fail at {size:?}:\n{}",
        failed.len(),
        script.cases.len(),
        failed.join("\n")
    );
}

fn run(
    script: &ModelPickerScript,
    case: &ScriptCase,
    size: (u16, u16),
    theme: &TuiTheme,
) -> Outcome {
    // What a person sees is the same before and after the daemon answers with the form of their
    // draft.
    let answers: &[bool] = match case.place {
        Place::StoppedRun { .. } => &[true],
        Place::Settings(_) => &[false, true],
    };
    for answers in answers {
        let mut driver = Driver::new(script, case, *answers, size, theme);
        for (at, step) in case.steps.iter().enumerate() {
            driver.take(step).map_err(|why| {
                let grid = driver.paint().rows.join("\n");
                format!("step {}, {step:?}: {why}\n{grid}", at + 1)
            })?;
        }
        driver
            .finish()
            .map_err(|why| format!("at the end, not taken: {why}"))?;
    }
    Ok(())
}

struct Driver<'a> {
    script: &'a ModelPickerScript,
    case: &'a ScriptCase,
    size: (u16, u16),
    theme: &'a TuiTheme,
    app: Watched<Painted>,
    /// The `provider.models` no `models_asked` step took yet, oldest first.
    models_asked: VecDeque<ModelRefresh>,
    /// The newest one, until it is answered.
    listing: Option<ModelRefresh>,
    /// Whether the daemon answers each edit with the form of the draft.
    answers: bool,
    /// The draft as the last `edits_made` step left it.
    taken: String,
}

impl<'a> Driver<'a> {
    fn new(
        script: &'a ModelPickerScript,
        case: &'a ScriptCase,
        answers: bool,
        size: (u16, u16),
        theme: &'a TuiTheme,
    ) -> Self {
        let mut app = seeded_app();
        app.on_resize(size.0, size.1);
        app.now = script.now;
        app.connected_role = Some(Role::Admin);
        app.screen = ScreenId::Runs;
        let mut driver = Self {
            script,
            case,
            size,
            theme,
            app: Watched::new(app),
            models_asked: VecDeque::new(),
            listing: None,
            answers: true,
            taken: String::new(),
        };
        match &case.place {
            Place::StoppedRun { stopped_on, stops } => {
                driver.tell(News::ProvidersLoaded(script.statuses(stops)));
                let mut run = driver.app.runs[0].clone();
                run.status = RunStatus::Stopped;
                run.stopped_on = Some(stopped_on.clone());
                driver.app.runs = vec![run];
                driver.press(KeyCode::Enter);
            }
            Place::Settings(place) => driver.open_settings(place),
        }
        driver.answers = answers;
        driver
    }

    fn open_settings(&mut self, place: &SettingsPlace) {
        self.tell(News::ProvidersLoaded(self.script.statuses(&place.stops)));
        let scope = match &place.project {
            Some(name) => {
                self.tell(News::ProjectLoaded {
                    project: None,
                    view: ProjectView {
                        name: name.clone(),
                        path: None,
                        has_config: true,
                        base: "main".into(),
                        checked_out: Some("main".into()),
                        branches: vec!["main".into()],
                        uncommitted_files: 0,
                    },
                });
                SettingsScope::Project
            }
            None => SettingsScope::Person,
        };
        let runners = place.runners.iter().map(|(name, entry)| ConfigEdit::Set {
            path: vec!["runners".into(), name.clone()],
            value: entry.clone(),
        });
        let runners: Vec<ConfigEdit> = runners.collect();
        let written = form("", ConfigScope::Project, &runners, None);
        self.taken = written.expect("the script's runners are a form").source;
        self.app.settings_scope = scope;
        self.press(KeyCode::Char('S'));
        self.tell(News::ConfigLoaded {
            scope: Some(scope),
            source: self.taken.clone(),
            revision: Some("rev".into()),
            req_id: u64::MAX,
        });
    }

    fn place(&self) -> Result<&'a SettingsPlace, String> {
        match &self.case.place {
            Place::Settings(place) => Ok(place),
            Place::StoppedRun { .. } => Err("the case is not in Settings".into()),
        }
    }

    fn send(&mut self, effects: Vec<Effect>) {
        let mut queue = VecDeque::from(effects);
        while let Some(effect) = queue.pop_front() {
            let news = match effect {
                Effect::GetProviderModels { refresh } if self.case.lists.by_step => {
                    self.listing = Some(refresh);
                    self.models_asked.push_back(refresh);
                    continue;
                }
                Effect::GetProviderModels { refresh } => News::ProviderModelsLoaded {
                    refresh,
                    lists: self.script.listed(&self.case.lists, &BTreeMap::new()),
                },
                Effect::PreviewSettings {
                    scope,
                    source,
                    generation,
                } if self.answers => {
                    let place = self.place().expect("only Settings edits a draft");
                    let draft = form(&source, ConfigScope::Project, &[], None);
                    let draft = draft.expect("the draft stays a configuration");
                    let written = draft.values.get("runners").and_then(|at| at.as_object());
                    let written = written.cloned().unwrap_or_default();
                    let mut preview = self.script.form(place, &written);
                    preview.source = source;
                    News::SettingsPreviewed {
                        scope,
                        generation,
                        result: Ok(preview),
                    }
                }
                _ => continue,
            };
            queue.extend(self.app.apply_news(news));
        }
    }

    fn tell(&mut self, news: News) {
        let effects = self.app.apply_news(news);
        self.send(effects);
    }

    fn list_models(&mut self, changes: &BTreeMap<String, ListChange>) -> Outcome {
        let refresh = self.listing.take().ok_or("no provider.models to answer")?;
        let lists = self.script.listed(&self.case.lists, changes);
        self.tell(News::ProviderModelsLoaded { refresh, lists });
        Ok(())
    }

    fn key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let outcome = self.app.handle_key(key, false);
        self.send(outcome.effects.clone());
        outcome.effects
    }

    fn shifted(&mut self, code: KeyCode) {
        self.key(KeyEvent {
            modifiers: KeyModifiers::SHIFT,
            ..KeyEvent::plain(code)
        });
    }

    /// Does `keys` on a copy of the terminal, which leaves this one as it is.
    fn on_a_copy<T>(&mut self, keys: impl FnOnce(&mut Self) -> T) -> T {
        let app = self.app.clone();
        let (asked, listing) = (self.models_asked.clone(), self.listing);
        let done = keys(self);
        self.app = app;
        (self.models_asked, self.listing) = (asked, listing);
        done
    }

    /// Closes the open rule or fallbacks, when there is one.
    fn close_popup(&mut self) {
        for _ in 0..MOST_KEYS {
            if self.paint().popup.is_none() {
                return;
            }
            self.press(KeyCode::Esc);
        }
    }

    /// Leaves the name of the runner being added, which goes on to its model.
    fn leave_name(&mut self) -> Outcome {
        if self.app.editing_settings {
            self.press(KeyCode::Enter);
        }
        if self.app.editing_settings {
            return Err("the name does not stand".into());
        }
        self.close_popup();
        Ok(())
    }

    /// The name on the line of the table the keys are on, if they are on one.
    fn on_line(&self) -> Option<&str> {
        let fields = &self.app.config_state(self.app.settings_scope).fields;
        let line = fields.selected()?;
        runner_line(line).map(|_| line.label.as_str())
    }

    /// Presses the keys that go to the first line of the table `is_it` takes.
    fn go_to_line(&mut self, is_it: impl Fn(&str) -> bool) -> Outcome {
        self.press(KeyCode::Home);
        for _ in 0..MOST_KEYS {
            if self.on_line().is_some_and(&is_it) {
                return Ok(());
            }
            self.press(KeyCode::Down);
        }
        Err("the table has no such line to go to".into())
    }

    /// Goes to the line of the runner `name`.
    fn reach_runner(&mut self, name: &str) -> Outcome {
        self.close_popup();
        self.go_to_line(|line| line == name)?;
        // The terminal's own grid scrolls to the line with the keys.
        let shown = self.paint().rows.iter().any(|row| row.contains(name));
        same(
            &(self.look().table.on.as_deref(), shown),
            &(Some(name), true),
        )
    }

    /// The name on the line of the runner being added.
    fn new_name(&mut self) -> Result<String, String> {
        let row = self.look().table.rows.pop();
        let row = row.filter(|row| row.fallbacks.is_none());
        Ok(row.ok_or("no runner is being added")?.name)
    }

    fn open_part(&mut self, runner: &str, part: KeyCode) -> Outcome {
        self.reach_runner(runner)?;
        self.press(part);
        self.press(KeyCode::Enter);
        same(&self.paint().popup.is_some(), &true)
    }

    fn reach_fallback(&mut self, name: &str) -> Outcome {
        self.reach_in_list(|on| matches!(on, OnRow::Listed(_, on) if on == name))
    }

    /// What the keys are on in the open list, which the terminal's own grid shows wherever the
    /// list scrolls to.
    fn on_in_list(&mut self) -> Result<OnRow, String> {
        let on_grid = self.paint().fallbacks;
        let on_grid = on_grid.ok_or("no list of fallbacks is open")?;
        same(&on_grid.shows_keys, &true)?;
        let whole = self.look().fallbacks.and_then(|list| list.on);
        whole.ok_or_else(|| "the keys are on no row of the list".into())
    }

    /// Presses the keys that go to the row of the open list `is_it` takes, up first.
    fn reach_in_list(&mut self, is_it: impl Fn(&OnRow) -> bool) -> Outcome {
        for key in [KeyCode::Up, KeyCode::Down] {
            let mut before = None;
            for _ in 0..MOST_KEYS {
                let on = self.on_in_list()?;
                if is_it(&on) {
                    return Ok(());
                }
                // The end of the list, this way.
                if before.as_ref() == Some(&on) {
                    break;
                }
                before = Some(on);
                self.press(key);
            }
        }
        Err("the list has no such row".into())
    }

    fn lists_fallbacks(&mut self) -> bool {
        self.paint().fallbacks.is_some()
    }

    /// The steps of a picker, about the models of the open list. Its arrows pick nothing, so a
    /// model is taken with `Enter`.
    fn take_in_list(&mut self, step: &Step) -> Outcome {
        match step {
            Step::PickModel { provider, model } => {
                let wanted = OnRow::Model(provider.clone(), self.theme.words(model));
                self.reach_in_list(|on| *on == wanted)?;
            }
            Step::FoldOlder { provider } => {
                let wanted = OnRow::Older(provider.clone());
                self.reach_in_list(|on| *on == wanted)?;
            }
            Step::SearchModels { text } => {
                self.search_in_list()?;
                self.write(text);
                return Ok(());
            }
            Step::EnterInSearch {} => self.search_in_list()?,
            other => return Err(format!("the driver does not run {other:?} in a list")),
        }
        self.press(KeyCode::Enter);
        Ok(())
    }

    fn search_in_list(&mut self) -> Outcome {
        if !self.is_writing() {
            self.press(KeyCode::Char('/'));
        }
        same(&self.is_writing(), &true)
    }

    fn take(&mut self, step: &Step) -> Outcome {
        let is_of_models = matches!(
            step,
            Step::PickModel { .. }
                | Step::FoldOlder { .. }
                | Step::SearchModels { .. }
                | Step::EnterInSearch {}
        );
        if is_of_models && self.lists_fallbacks() {
            return self.take_in_list(step);
        }
        match step {
            Step::OpenModels { runner } => match (&self.case.place, runner) {
                (Place::StoppedRun { .. }, _) => self.press(KeyCode::Char('o')),
                (Place::Settings(_), Some(runner)) => self.open_part(runner, KeyCode::Left)?,
                (Place::Settings(_), None) if self.app.editing_settings => {
                    self.press(KeyCode::Enter);
                }
                (Place::Settings(_), None) => {
                    let name = self.new_name()?;
                    self.reach_runner(&name)?;
                    self.press(KeyCode::Right);
                    self.press(KeyCode::Enter);
                }
            },
            Step::CloseModels {} | Step::CloseFallbacks {} => {
                same(&self.paint().popup.is_some(), &true)?;
                self.close_popup();
            }
            Step::PickModel { provider, model } => {
                let model = self.theme.words(model);
                self.pick(provider, &model)?;
            }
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
            Step::TakeOwnEffort {} if self.place().is_ok() => {
                self.models()?.dock.action.ok_or("nothing offers it")?;
                self.leave_search()?;
                self.press(KeyCode::Char('m'));
            }
            Step::TakeOwnEffort {} => self.take_own_effort(KeyCode::Tab)?,
            Step::LookForModels {} => {
                self.leave_search()?;
                self.press(KeyCode::Char('r'));
            }
            Step::ShowTab { tab } => {
                if self.models()?.tab().as_deref() != Some(tab) {
                    self.press(KeyCode::Tab);
                }
                same(&self.models()?.tab().as_ref(), &Some(tab))?;
            }
            Step::FollowLatest {} => {
                self.models()?.follow_latest.ok_or("nothing offers it")?;
                self.press(KeyCode::Char('f'));
            }
            Step::OpenFallbacks { runner } => self.open_part(runner, KeyCode::Right)?,
            Step::AnotherModel {} => {
                self.reach_in_list(|on| *on == OnRow::AnotherModel)?;
                self.press(KeyCode::Enter);
            }
            Step::AddFallback { runner } => {
                self.reach_fallback(runner)?;
                self.press(KeyCode::Enter);
            }
            Step::MoveFallbackUp { entry } => {
                self.reach_fallback(entry)?;
                self.shifted(KeyCode::Up);
            }
            Step::MoveFallbackDown { entry } => {
                self.reach_fallback(entry)?;
                self.shifted(KeyCode::Down);
            }
            Step::RemoveFallback { entry } => {
                self.reach_fallback(entry)?;
                self.press(KeyCode::Char('x'));
            }
            Step::RemoveRunner { runner } => {
                self.reach_runner(runner)?;
                self.press(KeyCode::Char('x'));
                self.press(KeyCode::Enter);
            }
            Step::AddRunner {} => self.press(KeyCode::Char('+')),
            Step::NameRunner { name } => {
                if !self.app.editing_settings {
                    let old = self.new_name()?;
                    self.reach_runner(&old)?;
                    self.press(KeyCode::Left);
                    self.press(KeyCode::Enter);
                }
                self.write(name);
            }
            Step::CreateRunner {} => {
                self.leave_name()?;
                self.press(KeyCode::Char('+'));
            }
            Step::CancelRunner {} => {
                self.leave_name()?;
                let name = self.new_name()?;
                self.reach_runner(&name)?;
                self.press(KeyCode::Char('x'));
            }
            Step::ModelsListed { changes } => self.list_models(changes)?,
            observed => return self.observe(observed),
        }
        Ok(())
    }

    fn observe(&mut self, step: &Step) -> Outcome {
        match step {
            Step::ModelsAsked { refresh } => same(&self.models_asked.pop_front(), &Some(*refresh)),
            Step::ModelsOpen { open } => same(&self.paint().models.is_some(), open),
            Step::ModelsShow(stated) => {
                let seen = if self.lists_fallbacks() {
                    self.look().models.ok_or("the models are not open")?
                } else {
                    self.models()?
                };
                let shown = ShownList {
                    sections: seen.sections,
                    no_match: seen.no_match,
                };
                let sections = stated.sections.iter();
                let stated = ShownList {
                    sections: sections.map(|each| in_text(each, self.theme)).collect(),
                    no_match: stated
                        .no_match
                        .as_ref()
                        .map(|words| self.theme.words(words)),
                };
                same(&shown, &stated)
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
                let seen = self.models()?;
                let stated = (scope.clone(), self.theme.words(checked));
                same(&(seen.scope, seen.checked), &stated)
            }
            Step::CheckedSays { words } => same(&self.models()?.checked, &self.theme.words(words)),
            Step::GoesOnWith { model, .. } => {
                let says = self.on_a_copy(|driver| {
                    driver.close_popup();
                    driver.paint().goes_on
                });
                let model = model.as_ref().map(|model| self.theme.words(model));
                same(&says, &model)
            }
            Step::PickSent { pick } => same(&self.on_a_copy(Self::resume), &Some(pick.clone())),
            Step::LeadSays { words } => {
                self.close_popup();
                self.go_to_line(|_| true)?;
                while self.on_line().is_some() {
                    let screen = self.look().rows.join(" ").replace(['│', '|'], " ");
                    let screen: Vec<&str> = screen.split_whitespace().collect();
                    if screen.join(" ").contains(words) {
                        return Ok(());
                    }
                    self.press(KeyCode::Down);
                }
                Err("no line of the table says it".into())
            }
            Step::RunnersShow { runners } => {
                let shown = self.table()?;
                let stated = runners.iter().enumerate();
                let stated = stated.map(|(at, row)| self.runner_in_text(row, shown.get(at)));
                same(&shown, &stated.collect())
            }
            Step::RunnerShows(stated) => {
                let mut rows = self.table()?.into_iter();
                let row = rows.find(|row| row.name == stated.name);
                let row = row.ok_or("no such runner")?;
                same(&row, &self.runner_in_text(stated, Some(&row)))
            }
            Step::RuleShows(stated) => {
                let seen = self.models()?;
                let shown = ShownRule {
                    title: seen.title.clone(),
                    tab: seen.tab().unwrap_or_default(),
                    yaml: seen.yaml,
                    follow_latest: seen.follow_latest,
                };
                same(&shown, stated)
            }
            Step::FallbacksShow(stated) => {
                let seen = self
                    .look()
                    .fallbacks
                    .ok_or("no list of fallbacks is open")?;
                let moves = self.on_a_copy(|driver| {
                    for _ in 0..MOST_KEYS {
                        driver.press(KeyCode::Up);
                    }
                    let keys = driver.look().rows.pop().unwrap_or_default();
                    keys.contains(" move")
                });
                let shown = ShownFallbacks {
                    moves,
                    ..seen.shown
                };
                let in_text = |rows: &[ShownFallback]| {
                    let row = |row: &ShownFallback| ShownFallback {
                        model: row.model.as_ref().map(|model| self.theme.words(model)),
                        ..row.clone()
                    };
                    rows.iter().map(row).collect()
                };
                let stated = ShownFallbacks {
                    entries: in_text(&stated.entries),
                    others: in_text(&stated.others),
                    ..stated.clone()
                };
                same(&shown, &stated)
            }
            Step::CanSave { can } => {
                let saves = self.on_a_copy(|driver| {
                    let left = driver.leave_name().is_ok();
                    let effects = driver.key(KeyEvent::plain(KeyCode::Char('w')));
                    let checks = |effect: &Effect| matches!(effect, Effect::CheckConfig { .. });
                    left && effects.iter().any(checks)
                });
                same(&saves, can)
            }
            Step::EditsMade { edits } => {
                let stated = form(&self.taken, ConfigScope::Project, edits, None)?;
                let source = self
                    .app
                    .config_state(self.app.settings_scope)
                    .source
                    .clone();
                let made = form(&source, ConfigScope::Project, &[], None)?;
                self.taken = source;
                same(&made.values, &stated.values)
            }
            other => Err(format!("the driver does not run {other:?}")),
        }
    }

    /// Whether every step a case has to state was stated.
    fn finish(&mut self) -> Outcome {
        same(
            &(self.models_asked.clone(), self.listing),
            &(VecDeque::new(), None),
        )?;
        match self.place() {
            Ok(_) => self.observe(&Step::EditsMade { edits: Vec::new() }),
            Err(_) => Ok(()),
        }
    }

    /// What `run.resume` carries when a person goes on.
    fn resume(&mut self) -> Option<Option<ModelPick>> {
        self.close_popup();
        self.press(KeyCode::Char('u'));
        let sent = self.key(KeyEvent::plain(KeyCode::Enter)).into_iter();
        let mut picks = sent.filter_map(|effect| match effect {
            Effect::ResumeRun { model, .. } => Some(model),
            _ => None,
        });
        picks.next()
    }

    /// The table with what the terminal says of each runner outside its line.
    fn table(&mut self) -> Result<Vec<ShownRunner>, String> {
        self.on_a_copy(|driver| {
            driver.close_popup();
            let mut rows = driver.look().table.rows;
            if driver.app.editing_settings {
                driver.press(KeyCode::Esc);
            }
            driver.read_beside(&mut rows)?;
            Ok(rows)
        })
    }

    /// Goes to the line of each of `rows` for what the terminal says of it elsewhere.
    fn read_beside(&mut self, rows: &mut [ShownRunner]) -> Outcome {
        let lists = self.script.listed(&self.case.lists, &BTreeMap::new());
        for row in rows.iter_mut().filter(|row| row.model.is_some()) {
            self.go_to_line(|line| line == row.name)?;
            let help = self.look();
            same(&help.table.on.as_ref(), &Some(&row.name))?;
            let help = help.rows.join("\n");
            let asks = self.on_a_copy(|driver| {
                driver.press(KeyCode::Char('x'));
                driver.look().rows.join("\n")
            });
            let mut names = lists.iter().map(|list| &list.provider_name);
            let said = names.find(|name| {
                let words = self.theme.words(&format!(" · {name} · "));
                help.contains(&words)
            });
            row.provider = said.cloned();
            let named = asks.lines().find_map(|line| {
                let (words, _) = line.split_once(" back to it.")?;
                let words = words.trim_start_matches(['│', '|', ' ']);
                Some(format!("{words} back to it."))
            });
            row.named_by = named;
        }
        Ok(())
    }

    /// `row` as this terminal paints it. A list of names without room ends as it does in `painted`,
    /// when what is there is its start.
    fn runner_in_text(&self, row: &ShownRunner, painted: Option<&ShownRunner>) -> ShownRunner {
        let all = row.fallbacks.as_ref();
        let is_cut = |shown: &&String| {
            let start = shown.strip_suffix(self.theme.ellipsis());
            start.is_some_and(|start| {
                !start.is_empty() && all.is_some_and(|all| all.starts_with(start))
            })
        };
        let cut = painted.and_then(|painted| painted.fallbacks.as_ref());
        ShownRunner {
            model: row.model.as_ref().map(|model| self.theme.words(model)),
            fallbacks: cut.filter(is_cut).or(all).cloned(),
            ..row.clone()
        }
    }

    /// The terminal's own grid.
    fn paint(&mut self) -> Painted {
        self.paint_on(self.size)
    }

    /// A grid where nothing scrolls.
    fn look(&mut self) -> Painted {
        self.paint_on((self.size.0, TALL))
    }

    fn paint_on(&mut self, size: (u16, u16)) -> Painted {
        let read = |grid: &Grid<'_>, cursor: Option<_>| Painted::read(grid, cursor.is_some());
        self.app.paint(size, self.theme, read)
    }
}

impl PressesPicker for Driver<'_> {
    fn give(&mut self, key: KeyEvent) {
        self.key(key);
    }

    fn is_writing(&mut self) -> bool {
        self.paint().writes
    }

    fn seen_picker(&mut self) -> Option<PaintedPicker> {
        self.paint().models
    }

    fn whole_picker(&mut self) -> Option<PaintedPicker> {
        self.look().models
    }
}

/// The table of runners, with what its lines say.
#[derive(Debug, Clone, Default)]
struct PaintedTable {
    rows: Vec<ShownRunner>,
    /// The runner the keys are on.
    on: Option<String>,
}

/// The row of the open list the keys are on.
#[derive(Debug, Clone, PartialEq)]
enum OnRow {
    /// An entry, or a runner to add, by its place among them: two entries can read the same.
    Listed(usize, String),
    AnotherModel,
    Search,
    /// By the provider that heads it.
    Model(String, String),
    /// The older versions of a provider.
    Older(String),
}

#[derive(Debug, Clone, PartialEq)]
struct PaintedFallbacks {
    shown: ShownFallbacks,
    on: Option<OnRow>,
    /// Whether the row the keys are on is one of those on screen, whatever it is.
    shows_keys: bool,
    /// The models that can be added, while they are open.
    models: Option<PaintedPicker>,
}

/// The screen as a person reads it.
#[derive(Debug, Clone, Default)]
struct Painted {
    rows: Vec<String>,
    writes: bool,
    popup: Option<PaintedPopup>,
    models: Option<PaintedPicker>,
    fallbacks: Option<PaintedFallbacks>,
    table: PaintedTable,
    /// The model the stopped run goes on with.
    goes_on: Option<String>,
}

impl Painted {
    fn read(grid: &Grid<'_>, writes: bool) -> Self {
        let rows = buffer_to_plain_lines(grid.buffer);
        let goes_on = rows.iter().find_map(|row| {
            let (_, model) = row.split_once("Goes on with ")?;
            let edge = grid.theme.border_set().vertical_right;
            Some(model.trim_end_matches(edge).trim_end().to_string())
        });
        let popup = PaintedPopup::read(grid, 1);
        let models = popup
            .as_ref()
            .and_then(|popup| PaintedPicker::read(grid, popup));
        let fallbacks = popup
            .as_ref()
            .filter(|_| models.is_none())
            .and_then(|popup| PaintedFallbacks::read(grid, popup, writes));
        let of_list = fallbacks.as_ref().and_then(|list| list.models.clone());
        let models = models.or(of_list);
        let table = PaintedTable::read(grid, &rows);
        Self {
            rows,
            writes,
            popup,
            models,
            fallbacks,
            table,
            goes_on,
        }
    }
}

impl PaintedFallbacks {
    fn read(grid: &Grid<'_>, popup: &PaintedPopup, writes: bool) -> Option<Self> {
        let mut list = popup.parts.first()?.clone();
        let foot = popup.parts.last()?.clone();
        let foot = foot.map(|y| grid.text(y, popup.columns.clone()).trim().to_string());
        let mut shown = ShownFallbacks {
            title: popup.heading.clone(),
            foot: foot.collect::<Vec<_>>().join(" "),
            ..ShownFallbacks::default()
        };
        let marked = |y: usize| {
            let row = grid.text(y, popup.columns.clone());
            row.trim_start().starts_with(grid.theme.cursor_glyph())
        };
        let shows_keys = writes || list.clone().any(marked);
        let mut on = None;
        let mut models = None;
        while let Some(y) = list.next() {
            let row = grid.text(y, popup.columns.clone()).trim_end().to_string();
            let is_on = row.starts_with(grid.theme.cursor_glyph());
            if row.contains(ANOTHER_MODEL) {
                on = on.or(is_on.then_some(OnRow::AnotherModel));
                let columns = popup.columns.start + 2..popup.columns.end;
                models = PaintedPicker::read_in_list(grid, list, &columns);
                break;
            }
            let mut words = grid
                .words(y, popup.columns.start + 2..popup.columns.end)
                .into_iter();
            let Some((x, first)) = words.next() else {
                continue;
            };
            let place = shown.entries.len() + shown.others.len();
            let entries = if shown.add.is_empty() {
                &mut shown.entries
            } else {
                &mut shown.others
            };
            let sign = first.split_once(' ');
            let sign = sign.filter(|(sign, _)| *sign == "+" || sign.parse::<usize>().is_ok());
            if !row.starts_with(grid.theme.cursor_glyph()) && !row.starts_with("  ") {
                if grid.ink(popup.columns.start, y) == Ink::Muted {
                    shown.add = row;
                } else {
                    let said = shown.empty.take().map(|said| format!("{said} "));
                    shown.empty = Some(said.unwrap_or_default() + &row);
                }
            } else if let Some((_, says)) = sign.filter(|_| x == popup.columns.start + 2) {
                if is_on {
                    let sep = format!(" {} ", grid.theme.sep());
                    let name = says.split(&sep).next().unwrap_or_default();
                    on = Some(OnRow::Listed(place, name.to_string()));
                }
                // A model is no name of a runner, and has its provider at the right.
                let beside = words.next().map(|(_, beside)| beside);
                let is_runner = RunnerName::parse(says).is_ok();
                let says = Some(says.to_string());
                let (name, model) = if is_runner {
                    (says, beside)
                } else {
                    (None, says)
                };
                entries.push(ShownFallback {
                    name,
                    model,
                    problem: None,
                });
            } else if let Some(entry) = entries.last_mut() {
                if grid.ink(x, y) == Ink::Warning {
                    let said = entry.problem.take().map(|said| format!("{said} "));
                    entry.problem = Some(said.unwrap_or_default() + row.trim());
                } else if entry.name.is_some() {
                    // Its model did not fit at the right of it.
                    entry.model = Some(row.trim().to_owned());
                }
            }
        }
        let of_models = models.as_ref().filter(|_| on.is_none());
        let of_models = of_models.and_then(|models| match (&models.on_fold, &models.on_row) {
            _ if writes => Some(OnRow::Search),
            (Some(provider), _) => Some(OnRow::Older(provider.clone())),
            (_, Some((provider, model))) => Some(OnRow::Model(provider.clone(), model.clone())),
            _ => None,
        });
        Some(Self {
            shown,
            on: on.or(of_models),
            shows_keys,
            models,
        })
    }
}

impl PaintedTable {
    fn read(grid: &Grid<'_>, screen: &[String]) -> Self {
        let edge = 1;
        let width = usize::from(grid.buffer.area.width);
        let inside = |y: usize| grid.text(y, edge..width - edge);
        let heading = (0..screen.len()).find(|y| inside(*y).starts_with("Runners"));
        let Some(heading) = heading else {
            return Self::default();
        };
        let fallbacks = inside(heading).find(IF_IT_CANNOT_RUN);
        let fallbacks = fallbacks.map(|at| edge + at);
        let sign = format!("{} ", grid.theme.cursor_glyph());
        let bare = |words: &str| words.trim_start_matches(&sign).to_string();
        let mut seen = Self::default();
        for y in heading + 1..screen.len() {
            let name = edge + 2;
            let words = grid.words(y, edge..width - edge);
            let Some((x, first)) = words.first() else {
                break;
            };
            if bare(first).trim_start_matches("+ ") == "Add runner" {
                break;
            }
            let starts = grid.text(y, name..name + 1).trim() != "";
            if starts && grid.ink(name, y) == Ink::Warning {
                let row = seen.rows.last_mut();
                if let Some(row) = row {
                    let said = row.problem.take().map(|said| format!("{said} "));
                    row.problem = Some(said.unwrap_or_default() + first);
                }
                continue;
            }
            if starts {
                let row = ShownRunner {
                    name: match bare(first).as_str() {
                        "name" => String::new(),
                        name => name.to_string(),
                    },
                    ..ShownRunner::default()
                };
                let is_on = (edge..width - edge).any(|x| grid.ink(x, y) == Ink::Selected);
                if is_on || *x == edge {
                    seen.on = Some(row.name.clone());
                }
                seen.rows.push(row);
            }
            let Some(row) = seen.rows.last_mut() else {
                continue;
            };
            for (x, words) in words.iter().skip(usize::from(starts)) {
                let words = bare(words);
                if words.starts_with(IF_IT_CANNOT_RUN) {
                    let runs = words.split_once(": ").map(|(_, runs)| runs.to_string());
                    row.fallbacks = runs;
                } else if fallbacks.is_some_and(|from| *x + 2 >= from) {
                    row.fallbacks = Some(words);
                } else if starts && row.model.is_none() && row.today.is_none() {
                    row.model = Some(words).filter(|words| words != CHOOSE_A_MODEL);
                } else {
                    let sep = format!(" {} ", grid.theme.sep());
                    let state = words.strip_suffix("inherited");
                    row.inherited |= state.is_some();
                    let state = state.map_or(words.as_str(), |state| {
                        state.strip_suffix(&sep).unwrap_or(state)
                    });
                    let state = Some(state.to_string()).filter(|state| !state.is_empty());
                    if words.contains(" is out") {
                        row.newer = state;
                    } else {
                        row.today = state;
                    }
                }
            }
            if !starts {
                // The keys may be on the fallbacks, one line under the name.
                let is_on = words.iter().any(|(_, words)| words.starts_with(&sign));
                if is_on {
                    seen.on = Some(row.name.clone());
                }
            }
        }
        seen
    }
}
