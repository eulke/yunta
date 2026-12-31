//! Runs every case of [`NewRunScript`] on the bare [`NewRun`], through what a screen reads and
//! calls and nothing else, so a rule that fails here is the model's and not a screen's.
//!
//! A person step first finds what it takes in what the model offers, the way a person finds it on
//! a screen, and a case no person could take fails. Every failing case is reported at once.

// The script's crate builds on Unix alone.
#![cfg(unix)]

use std::collections::{BTreeMap, VecDeque};

use yunta_domain::spend::Measure;
use yunta_protocol::methods::{PreflightMode, Refresh, RunRequest};
use yunta_render::model_picker::PickerAction;
use yunta_render::new_run::{
    Action, BoxText, Call, Control, Field, FieldView, Focus, LimitField, LimitPicker, ModelPicker,
    ModelsAction, NewRun, PastRuns, Pill, PillKind, PillState, Question, Reaction, RowModels,
    StepModels, StepRow, Target, TextBox, WayOut,
};
use yunta_testkit::model_picker::{CaseLists, ListChange};
use yunta_testkit::new_run::{
    NewRunScript, ScriptCase, Sent, ShownLowPlan, ShownModelPill, ShownModels, ShownOnLine,
    ShownPastRuns, ShownPill, ShownPillState, ShownRun, ShownStepModels, ShownStepRow, Step,
    Verdict, COST_LIMIT_FIELD, REQUEST_FIELD, TOKEN_LIMIT_FIELD,
};

use shown::{
    level_called, picked_rows, row_called, same, section_called, shown_dock, shown_section, Outcome,
};

mod shown;

#[test]
fn the_model_runs_the_whole_script() {
    let script = NewRunScript::load().expect("the New run script parses");
    let failed: Vec<String> = script
        .cases
        .iter()
        .filter_map(|case| Some(format!("{}: {}", case.name, run(&script, case).err()?)))
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} cases fail:\n{}",
        failed.len(),
        script.cases.len(),
        failed.join("\n")
    );
}

fn run(script: &NewRunScript, case: &ScriptCase) -> Outcome {
    let mut screen = Screen::new(script, &case.lists);
    for (at, step) in case.steps.iter().enumerate() {
        screen
            .take(step)
            .map_err(|why| format!("step {}, {step:?}: {why}", at + 1))?;
    }
    screen
        .nothing_sent()
        .map_err(|why| format!("at the end: {why}"))
}

/// The model with the calls it asked for and the focus it gave, as a screen keeps them.
struct Screen<'a> {
    script: &'a NewRunScript,
    lists: &'a CaseLists,
    model: NewRun,
    /// Not yet taken by a `*_sent` step, oldest first.
    sent: VecDeque<Call>,
    /// Every `run.preflight`, oldest first.
    asked: Vec<(Question, RunRequest)>,
    /// The `provider.models` no `models_asked` step took yet, oldest first.
    models_asked: VecDeque<Refresh>,
    /// The newest `provider.models`, until it is answered.
    listing: Option<Refresh>,
    starting: Option<RunRequest>,
    focus: Option<Focus>,
}

impl<'a> Screen<'a> {
    fn new(script: &'a NewRunScript, lists: &'a CaseLists) -> Self {
        let target = Target {
            project: Some(script.project.name.clone()),
            workspace: None,
        };
        let mut screen = Self {
            script,
            lists,
            model: NewRun::new(target),
            sent: VecDeque::new(),
            asked: Vec::new(),
            models_asked: VecDeque::new(),
            listing: None,
            starting: None,
            focus: None,
        };
        screen.model.project_read(script.project.clone());
        screen.model.runs_listed(&script.recent_runs);
        let listed = screen.model.workflows_listed(script.summaries());
        screen.react(listed);
        screen
    }

    fn act(&mut self, action: Action) {
        let reaction = self.model.act(action);
        self.react(reaction);
    }

    fn react(&mut self, reaction: Reaction) {
        self.focus = reaction.focus.or(self.focus.take());
        for call in reaction.send {
            match &call {
                Call::Preflight { question, params } => {
                    self.asked.push((*question, params.run.clone()));
                }
                Call::Start(params) => self.starting = Some(params.run.clone()),
                Call::ListModels(params) => {
                    self.listing = Some(params.refresh);
                    if self.lists.by_step {
                        self.models_asked.push_back(params.refresh);
                    } else {
                        self.list_models(&BTreeMap::new());
                    }
                    continue;
                }
                Call::ReadUsage(params) => {
                    let workflow = self.script.workflow(&params.workflow);
                    match workflow.and_then(|workflow| workflow.usage.clone()) {
                        Some(usage) => self.model.usage_read(&params.workflow, usage),
                        None => self.model.usage_unread(&params.workflow),
                    }
                    continue;
                }
            }
            self.sent.push_back(call);
        }
    }

    /// Answers the newest `provider.models`.
    fn list_models(&mut self, changes: &BTreeMap<String, ListChange>) {
        if let Some(refresh) = self.listing.take() {
            let lists = self.script.listed(self.lists, changes);
            let reaction = self.model.models_listed(refresh, lists);
            self.react(reaction);
        }
    }

    fn act_on_models(&mut self, action: ModelsAction) {
        self.act(Action::Models(action));
    }

    fn take(&mut self, step: &Step) -> Outcome {
        match step {
            Step::Open {} | Step::ComeBack {} => self.act(Action::Open),
            Step::Leave {} => self.act(Action::Leave),
            Step::Type { field, text } => self.write(field, text)?,
            Step::LeaveField { field } => {
                same(&self.focus, &Some(Focus::Field(field_called(field))))?;
                self.act(Action::LeaveField);
            }
            Step::Choose { field, value } => self.choose(field, value)?,
            Step::PickWorkflow { workflow } => {
                let groups = self.model.workflow_picker("");
                let mut rows = groups.iter().flat_map(|group| &group.rows);
                rows.find(|row| row.name == *workflow)
                    .ok_or("the picker does not offer it")?;
                self.act(Action::PickWorkflow(workflow.clone()));
            }
            Step::OpenModels {} => self.act_on_models(ModelsAction::Open),
            Step::CloseModels {} => self.act_on_models(ModelsAction::Close),
            Step::EnterModels { row } => {
                let steps = self.steps()?;
                let mut rows = steps.all.iter().chain(&steps.rows);
                let row = rows.find(|each| each.label == *row);
                let sessions = row.ok_or("no such row")?.sessions.clone();
                self.act_on_models(ModelsAction::Enter(sessions));
            }
            Step::BackToSteps {} => {
                same(&self.row()?.goes_back, &true)?;
                self.act_on_models(ModelsAction::Back);
            }
            Step::ChooseByStep {} => {
                same(&self.row()?.by_step, &true)?;
                self.act_on_models(ModelsAction::ChooseByStep);
            }
            Step::BackToDefaults {} => {
                same(&self.steps()?.back_to_defaults, &true)?;
                self.act_on_models(ModelsAction::BackToDefaults);
            }
            Step::PickModel { .. }
            | Step::NextModel {}
            | Step::PreviousModel {}
            | Step::SearchModels { .. }
            | Step::EnterInSearch {}
            | Step::FoldOlder { .. }
            | Step::TakeEffort { .. }
            | Step::RaiseEffort {}
            | Step::LowerEffort {}
            | Step::TakeOwnEffort {}
            | Step::LookForModels {} => {
                let action = self.in_picker(step)?;
                self.act_on_models(ModelsAction::Picker(action));
                if matches!(step, Step::EnterInSearch {}) {
                    self.act_on_models(ModelsAction::Close);
                }
            }
            Step::Decide { gate, answer } => {
                let picker = self.model.decision_picker();
                let mut rows = picker.early.iter().filter(|row| !row.off);
                let row = rows
                    .find(|row| row.gate == *gate)
                    .ok_or("the picker does not offer the gate")?;
                let offers = |id: &String| row.answers.iter().any(|a| a.id == *id);
                same(&answer.as_ref().is_none_or(offers), &true)?;
                self.act(Action::Decide {
                    gate: gate.clone(),
                    answer: answer.clone(),
                });
            }
            Step::AskAtEveryGate { on } => self.act(Action::AskAtEveryGate(*on)),
            Step::OpenLimit {} => {
                self.limit()?;
                self.act(Action::OpenLimit);
            }
            Step::StartFrom { branch } => {
                let picker = self.model.start_from_picker();
                let mut rows = picker.iter().flat_map(|picker| &picker.branches);
                rows.find(|row| row.branch == *branch)
                    .ok_or("the picker does not offer it")?;
                self.act(Action::StartFrom(branch.clone()));
            }
            Step::IncludeUncommitted { on } => {
                let picker = self.model.start_from_picker();
                picker
                    .and_then(|picker| picker.uncommitted)
                    .ok_or("the picker does not offer it")?;
                self.act(Action::IncludeUncommitted(*on));
            }
            Step::PickRecent { request } => {
                let recent = self.model.recent_runs();
                let run = recent.into_iter().find(|run| run.request == *request);
                let run = run.ok_or("no recent run asked for it")?.clone();
                self.act(Action::PickRecent(run));
            }
            Step::Start {} => self.act(Action::Start),
            Step::TakeWayOut { label } => {
                let ways_out = self.ways_out();
                let way_out = ways_out
                    .iter()
                    .find(|way| way.label_in(&ways_out) == *label);
                let Some(WayOut::Here(remedy)) = way_out else {
                    return Err(format!("the model offers {ways_out:?}"));
                };
                self.act(Action::Take(remedy.clone()));
            }
            Step::Report(verdict) => self.answer(self.asked.len().checked_sub(1), verdict)?,
            Step::LateReport(verdict) => self.answer(self.asked.len().checked_sub(2), verdict)?,
            Step::RefuseStart(verdict) => {
                let run = self.starting.take().ok_or("no start is in flight")?;
                let refusal = self.script.refusal(&run, verdict.clone());
                let refused = self
                    .model
                    .start_failed(refusal.ok_or("nothing refuses it")?);
                self.react(refused);
            }
            Step::RunStarted { warnings, says } => {
                self.starting.take().ok_or("no start is in flight")?;
                same(&self.model.not_shown(warnings.clone()), says)?;
                self.model.started();
            }
            Step::ModelsListed { changes } => {
                self.listing.ok_or("no provider.models to answer")?;
                self.list_models(changes);
            }
            observed => return self.observe(observed),
        }
        Ok(())
    }

    fn observe(&mut self, step: &Step) -> Outcome {
        match step {
            Step::PreflightSent(sent) => match self.sent.pop_front() {
                Some(Call::Preflight { params, .. }) => {
                    same(&params.mode, &PreflightMode::Readiness)?;
                    self.same_request(&params.run, sent)
                }
                other => Err(format!("the model sent {other:?}")),
            },
            Step::StartSent(sent) => match self.sent.pop_front() {
                Some(Call::Start(params)) => {
                    same(
                        &(params.return_after_commit, &params.follows),
                        &(true, &None),
                    )?;
                    same(&params.run.idempotency_key.is_some(), &true)?;
                    self.same_request(
                        &RunRequest {
                            idempotency_key: None,
                            ..params.run
                        },
                        sent,
                    )
                }
                other => Err(format!("the model sent {other:?}")),
            },
            Step::ModelsAsked { refresh } => same(&self.models_asked.pop_front(), &Some(*refresh)),
            Step::NothingSent {} => self.nothing_sent(),
            Step::FieldShows { field, text } => same(&self.at(field)?.0, text),
            Step::FieldSays { field, words } => same(&self.at(field)?.1, words),
            Step::FieldFocused { field } => {
                same(&self.focus, &Some(Focus::Field(field_called(field))))
            }
            Step::WayOutFocused { label } => match &self.focus {
                Some(Focus::WayOut(way_out)) => same(&way_out.label_in(&self.ways_out()), label),
                other => Err(format!("the focus is on {other:?}")),
            },
            Step::TextReadsAs { label } => {
                let text = self.text_box().map(|text| text.label.to_string());
                same(&text, label)
            }
            Step::BoxSays { words } => {
                let offered = match self.model.text_box() {
                    BoxText::Offered(words) => Some(words.to_string()),
                    BoxText::Shown(_) => None,
                };
                let says = [self.model.needs_nothing(), offered];
                match says.iter().flatten().any(|said| said == words) {
                    true => Ok(()),
                    false => Err(format!("the box says {says:?}")),
                }
            }
            Step::TitleSays { words } => same(&self.model.title().to_string(), words),
            Step::PillsShow { pills } => {
                let shown: Vec<ShownPill> = (self.model.pills().into_iter())
                    .map(|pill| ShownPill {
                        name: pill.kind.name().to_string(),
                        state: shown_state(&pill),
                        label: pill.label,
                    })
                    .collect();
                same(&shown, pills)
            }
            Step::ModelPillShows(stated) => {
                let mut pills = self.model.pills().into_iter();
                let pill = pills.find(|pill| pill.kind == PillKind::Model);
                let pill = pill.ok_or("no model pill")?;
                let shown = ShownModelPill {
                    state: shown_state(&pill),
                    label: pill.label,
                    provider: pill.provider,
                    marks: pill.marks,
                    spoken: pill.spoken,
                };
                same(&shown, stated)
            }
            Step::LimitReads { spoken } => {
                let mut pills = self.model.pills().into_iter();
                let pill = pills.find(|pill| pill.kind == PillKind::Limit);
                same(&pill.ok_or("no pill of the limit")?.spoken, spoken)
            }
            Step::LimitSetBy { cost, tokens } => {
                let [of_cost, of_tokens] = self.limit()?.fields;
                let set_by = (of_cost.set_by, of_tokens.set_by);
                same(&set_by, &(cost.clone(), tokens.clone()))
            }
            Step::PastRunsShow { past } => same(&self.limit()?.past.map(shown_past), past),
            Step::LowPlansShow { plans, text } => {
                let low = self.model.low_plans(self.script.now);
                let shown = low.iter().flat_map(|low| &low.plans);
                let shown = shown.map(|plan| ShownLowPlan {
                    says: plan.says.clone(),
                    resets_at: plan.resets_at,
                });
                same(&shown.collect(), plans)?;
                same(&low.map(|low| low.text), text)
            }
            Step::ModelsOpen { open } => {
                let picker = self.model.model_picker(self.script.now);
                same(&picker.is_some(), open)
            }
            Step::StepModelsShow(stated) => {
                let steps = self.steps()?;
                let shown = ShownStepModels {
                    all: steps.all.map(|all| all.reads),
                    rows: steps.rows.into_iter().map(shown_step).collect(),
                    keep: steps.keep,
                    back_to_defaults: steps.back_to_defaults,
                };
                same(&shown, stated)
            }
            Step::ModelsShow(stated) => {
                let row = self.row()?;
                let shown = ShownModels {
                    title: row.title,
                    goes_back: row.goes_back,
                    by_step: row.by_step,
                    sections: row.models.sections.iter().map(shown_section).collect(),
                    no_match: row.models.no_match,
                };
                same(&shown, stated)
            }
            Step::PickedModelIs { provider, model } => {
                let picked = picked_rows(&self.row()?.models.sections);
                same(&picked, &vec![(provider.clone(), model.clone())])
            }
            Step::DockShows(stated) => same(&shown_dock(&self.row()?.models.dock), stated),
            Step::ModelsFooterSays { scope, checked } => {
                let footer = match self.picker()? {
                    ModelPicker::Steps(steps) => steps.footer,
                    ModelPicker::Models(row) => row.models.footer,
                };
                let says = (footer.scope.to_string(), footer.checked);
                same(&says, &(scope.clone(), checked.clone()))
            }
            Step::SummarySays { words } => {
                let outline = self.model.outline().ok_or("no outline shows")?;
                same(&outline.summary, words)
            }
            Step::StopsShow { stops } => {
                let outline = self.model.outline().ok_or("no outline shows")?;
                let labels = outline.stops.iter().map(|stop| stop.label.clone());
                same(&labels.collect(), stops)
            }
            Step::WarningsShow { words } => same(&self.model.warnings(self.script.now), words),
            Step::NoticeSays { words } => {
                let said = self.model.notice().map(|notice| {
                    let parts = notice
                        .says
                        .into_iter()
                        .flat_map(|said| [said.lead, said.text]);
                    let parts: Vec<String> = parts.filter(|part| !part.is_empty()).collect();
                    parts.join(" ")
                });
                same(&said, words)
            }
            Step::WaysOut { labels } => {
                let ways = self.ways_out();
                let shown = ways.iter().map(|way| way.label_in(&ways)).collect();
                same(&shown, labels)
            }
            Step::RecentsShow { runs } => {
                let shown = (self.model.recent_runs().into_iter()).map(|run| ShownRun {
                    request: run.request.clone(),
                    workflow: run.workflow.clone(),
                });
                same(&shown.collect(), runs)
            }
            Step::StartSays { words } => same(&self.model.start_label(), &words.as_str()),
            Step::ScreenOpen { open } => same(&self.model.is_open(), open),
            other => Err(format!("the driver does not run {other:?}")),
        }
    }

    fn write(&mut self, field: &str, text: &str) -> Outcome {
        if field == REQUEST_FIELD && matches!(self.model.text_box(), BoxText::Offered(_)) {
            self.act(Action::OpenText);
        }
        self.at(field)?;
        let field = field_called(field);
        self.focus = Some(Focus::Field(field.clone()));
        self.act(Action::Type {
            field,
            text: text.to_string(),
        });
        Ok(())
    }

    fn choose(&mut self, field: &str, value: &str) -> Outcome {
        let offered = match self.input(field)?.control {
            Control::Choice(choices) => choices.iter().any(|choice| choice.value == value),
            Control::Checkbox => ["true", "false"].contains(&value),
            Control::ShortText | Control::LongText => false,
        };
        same(&offered, &true)?;
        self.act(Action::Choose {
            input: field.to_string(),
            value: value.to_string(),
        });
        Ok(())
    }

    /// What `step`, one a person takes in the list of models, is for the model.
    fn in_picker(&self, step: &Step) -> Result<PickerAction, String> {
        let models = self.row()?.models;
        Ok(match step {
            Step::PickModel { provider, model } => {
                PickerAction::Pick(row_called(&models.sections, provider, model)?)
            }
            Step::FoldOlder { provider } => {
                let section = section_called(&models.sections, provider)?;
                section.older.as_ref().ok_or("it has no older versions")?;
                PickerAction::FoldOlder(section.provider.clone())
            }
            Step::TakeEffort { level } => {
                PickerAction::TakeEffort(level_called(&models.dock, level)?)
            }
            Step::TakeOwnEffort {} => {
                shown_dock(&models.dock).action.ok_or("nothing offers it")?;
                PickerAction::TakeOwnEffort
            }
            Step::SearchModels { text } => PickerAction::Search(text.clone()),
            Step::NextModel {} => PickerAction::PickNext,
            Step::PreviousModel {} => PickerAction::PickPrevious,
            Step::EnterInSearch {} => PickerAction::TakeFirstMatch,
            Step::RaiseEffort {} => PickerAction::RaiseEffort,
            Step::LowerEffort {} => PickerAction::LowerEffort,
            Step::LookForModels {} => PickerAction::LookForNew,
            other => return Err(format!("no person takes {other:?} in the picker")),
        })
    }

    fn picker(&self) -> Result<ModelPicker, String> {
        let picker = self.model.model_picker(self.script.now);
        picker.ok_or_else(|| "the model picker is closed".to_string())
    }

    fn steps(&self) -> Result<StepModels, String> {
        match self.picker()? {
            ModelPicker::Steps(steps) => Ok(*steps),
            ModelPicker::Models(row) => Err(format!("the picker is on `{}`", row.title)),
        }
    }

    fn row(&self) -> Result<RowModels, String> {
        match self.picker()? {
            ModelPicker::Steps(_) => Err("the picker is on the steps".into()),
            ModelPicker::Models(row) => Ok(*row),
        }
    }

    fn answer(&mut self, asked: Option<usize>, verdict: &Verdict) -> Outcome {
        let asked = asked.and_then(|at| self.asked.get(at));
        let (question, run) = asked.ok_or("no run.preflight to answer")?;
        let report = (self.script).report(run, PreflightMode::Readiness, verdict.clone());
        let reaction = self.model.checked(*question, report);
        self.react(reaction);
        Ok(())
    }

    fn same_request(&self, seen: &RunRequest, sent: &Sent) -> Outcome {
        same(seen, &self.script.request(sent))
    }

    fn nothing_sent(&self) -> Outcome {
        same(&self.sent, &VecDeque::new())?;
        same(&self.models_asked, &VecDeque::new())
    }

    fn ways_out(&self) -> Vec<WayOut> {
        self.model
            .notice()
            .map(|notice| notice.ways_out)
            .unwrap_or_default()
    }

    fn text_box(&self) -> Option<TextBox> {
        match self.model.text_box() {
            BoxText::Shown(text) => Some(text),
            BoxText::Offered(_) => None,
        }
    }

    fn input(&self, name: &str) -> Result<FieldView, String> {
        let painted = [self.model.fields(), self.model.options()];
        let field = painted.into_iter().flatten().find(|at| at.input == name);
        field.ok_or_else(|| format!("the model paints no `{name}`"))
    }

    fn limit(&self) -> Result<LimitPicker, String> {
        let limit = self.model.limit_picker();
        limit.ok_or_else(|| "the model offers no limit".to_string())
    }

    fn limit_field(&self, measure: Measure) -> Result<LimitField, String> {
        let mut fields = self.limit()?.fields.into_iter();
        let field = fields.find(|field| field.measure == measure);
        field.ok_or_else(|| format!("the limit has no field for {measure:?}"))
    }

    /// The text of a field and the words at it.
    fn at(&self, field: &str) -> Result<(String, Option<String>), String> {
        if let Field::Limit(measure) = field_called(field) {
            let field = self.limit_field(measure)?;
            return Ok((field.text, field.words));
        }
        if field == REQUEST_FIELD {
            let text = self.text_box().ok_or("the model paints no text")?;
            return Ok((text.text, text.words));
        }
        let field = self.input(field)?;
        Ok((field.text, field.words))
    }
}

fn shown_state(pill: &Pill) -> ShownPillState {
    match pill.state {
        PillState::Default => ShownPillState::Default,
        PillState::Changed => ShownPillState::Changed,
        PillState::Problem => ShownPillState::Problem,
    }
}

fn shown_past(past: PastRuns) -> ShownPastRuns {
    let on_line = |at: u64, says: String| ShownOnLine { at, says };
    ShownPastRuns {
        says: past.says,
        runs: (past.runs.into_iter())
            .map(|run| on_line(run.amount, run.says))
            .collect(),
        limit: past.limit.map(|limit| on_line(limit.amount, limit.says)),
        of: past.of,
        reader: past.reader,
    }
}

fn shown_step(row: StepRow) -> ShownStepRow {
    ShownStepRow {
        steps: row.label,
        model: row.reads,
        changed: row.changed,
        stop: row.stop,
    }
}

fn field_called(name: &str) -> Field {
    match name {
        REQUEST_FIELD => Field::Text,
        COST_LIMIT_FIELD => Field::Limit(Measure::Cost),
        TOKEN_LIMIT_FIELD => Field::Limit(Measure::Tokens),
        name => Field::Input(name.to_string()),
    }
}
