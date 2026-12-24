//! Runs every case of [`NewRunScript`] on the bare [`NewRun`], through what a screen reads and
//! calls and nothing else, so a rule that fails here is the model's and not a screen's.
//!
//! A person step first finds what it takes in what the model offers, the way a person finds it on
//! a screen, and a case no person could take fails. Every failing case is reported at once.

// The script's crate builds on Unix alone.
#![cfg(unix)]

use std::collections::VecDeque;
use std::fmt::Debug;

use yunta_protocol::methods::{PreflightMode, RunRequest};
use yunta_render::new_run::{
    Action, BoxText, Call, Control, Field, FieldView, Focus, ModelNote, ModelPicker, ModelRow,
    Models, NewRun, PillState, Question, Reaction, Target, TextBox, WayOut,
};
use yunta_testkit::new_run::{
    NewRunScript, ScriptCase, Sent, ShownPill, ShownPillState, ShownRun, Step, Verdict,
    REQUEST_FIELD,
};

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

/// What keeps a step from holding.
type Outcome = Result<(), String>;

fn run(script: &NewRunScript, case: &ScriptCase) -> Outcome {
    let mut screen = Screen::new(script);
    for (at, step) in case.steps.iter().enumerate() {
        screen
            .take(step)
            .map_err(|why| format!("step {}, {step:?}: {why}", at + 1))?;
    }
    screen
        .nothing_sent()
        .map_err(|why| format!("at the end: {why}"))
}

fn same<T: PartialEq + Debug>(seen: &T, stated: &T) -> Outcome {
    if seen == stated {
        Ok(())
    } else {
        Err(format!("the model has {seen:?}"))
    }
}

/// The model with the calls it asked for and the focus it gave, as a screen keeps them.
struct Screen<'a> {
    script: &'a NewRunScript,
    model: NewRun,
    /// Not yet taken by a `*_sent` step, oldest first.
    sent: VecDeque<Call>,
    /// Every `run.preflight`, oldest first.
    asked: Vec<(Question, RunRequest)>,
    starting: Option<RunRequest>,
    focus: Option<Focus>,
}

impl<'a> Screen<'a> {
    fn new(script: &'a NewRunScript) -> Self {
        let target = Target {
            project: Some(script.project.name.clone()),
            workspace: None,
        };
        let mut screen = Self {
            script,
            model: NewRun::new(target),
            sent: VecDeque::new(),
            asked: Vec::new(),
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
        match &reaction.send {
            Some(Call::Preflight { question, params }) => {
                self.asked.push((*question, params.run.clone()));
            }
            Some(Call::Start(params)) => self.starting = Some(params.run.clone()),
            None => {}
        }
        self.sent.extend(reaction.send);
        self.focus = reaction.focus.or(self.focus.take());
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
            Step::PickModel { path, runner } => self.pick_model(path.as_deref(), runner)?,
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
                let way_out = ways_out.iter().find(|way| way.to_string() == *label);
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
            Step::RunStarted {} => {
                self.starting.take().ok_or("no start is in flight")?;
                self.model.started();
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
                        &(params.return_after_commit, &params.corrects),
                        &(true, &None),
                    )?;
                    self.same_request(&params.run, sent)
                }
                other => Err(format!("the model sent {other:?}")),
            },
            Step::NothingSent {} => self.nothing_sent(),
            Step::FieldShows { field, text } => same(&self.at(field)?.0, text),
            Step::FieldSays { field, words } => same(&self.at(field)?.1, words),
            Step::FieldFocused { field } => {
                same(&self.focus, &Some(Focus::Field(field_called(field))))
            }
            Step::WayOutFocused { label } => match &self.focus {
                Some(Focus::WayOut(way_out)) => same(&way_out.to_string(), label),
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
                        label: pill.label,
                        state: match pill.state {
                            PillState::Default => ShownPillState::Default,
                            PillState::Changed => ShownPillState::Changed,
                            PillState::Problem => ShownPillState::Problem,
                        },
                    })
                    .collect();
                same(&shown, pills)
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
            Step::WarningsShow { words } => {
                let shown = self.model.warnings().into_iter().map(str::to_string);
                same(&shown.collect(), words)
            }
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
                let shown = self.ways_out().iter().map(ToString::to_string).collect();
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

    fn pick_model(&mut self, path: Option<&str>, runner: &Option<String>) -> Outcome {
        let offers = |rows: &[ModelRow]| {
            let cannot = |row: &ModelRow| matches!(row.note, Some(ModelNote::CannotLaunch { .. }));
            rows.iter().any(|row| row.runner == *runner && !cannot(row))
        };
        let offered = match self
            .model
            .model_picker()
            .ok_or("no report says the models")?
        {
            ModelPicker::Step { step, rows } => {
                path.is_none_or(|path| path == step) && offers(&rows)
            }
            ModelPicker::Steps { all, steps, .. } => match path {
                None => offers(&all),
                Some(path) => steps.iter().any(|step| match &step.models {
                    Models::Open { rows, .. } => step.step == path && offers(rows),
                    Models::Locked { .. } => false,
                }),
            },
        };
        same(&offered, &true)?;
        self.act(Action::PickModel {
            step: path.map(str::to_string),
            runner: runner.clone(),
        });
        Ok(())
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
        same(&self.sent, &VecDeque::new())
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

    /// The text of a field and the words at it.
    fn at(&self, field: &str) -> Result<(String, Option<String>), String> {
        if field == REQUEST_FIELD {
            let text = self.text_box().ok_or("the model paints no text")?;
            return Ok((text.text, text.words));
        }
        let field = self.input(field)?;
        Ok((field.text, field.words))
    }
}

fn field_called(name: &str) -> Field {
    match name {
        REQUEST_FIELD => Field::Text,
        name => Field::Input(name.to_string()),
    }
}
