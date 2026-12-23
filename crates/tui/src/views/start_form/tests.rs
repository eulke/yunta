//! Runs the start form's script, [`StartFormScript`], on the terminal UI: each case on a fresh
//! [`TuiApp`], each person step as the keys a person presses, each daemon step as the [`News`]
//! the runtime delivers, and each observation read from the painted grid.
//!
//! How the steps map:
//!
//! - `open` presses `s` on the Runs screen, which opens the form on the workflow it last showed.
//!   When that is not the step's workflow, the case's first step shows it once (`s`, the
//!   workflow list, `j`, `Esc`) before the case begins, the way a person gets there.
//! - `close` presses `Esc`; `reopen` presses `Esc` until the Runs screen shows, then `s`.
//! - `type` presses `Tab` until the painted cursor reaches the field, `i`, `Ctrl+U` and the
//!   text; `commit` presses `Enter`, which leaves the field.
//! - `choose` reaches the field the same way and presses one key: `Left` for a value left of
//!   the chosen one, `Right` for one to its right, and with none chosen `Left` for the first
//!   value and `Right` for the last.
//! - `start` presses `Enter`; when it sends nothing, the form must say why in one line.
//! - `switch_workflow` reaches the workflow list and presses `j` until the painted list marks
//!   the workflow.
//! - While a `run.start` is in flight a person step presses the keys it presses on a free form,
//!   counted from what the screen paints, and asserts nothing of their effect.
//! - A report answers the newest `run.preflight` by its request id, a late report the one sent
//!   before it; a refusal and a started run answer the `run.start` in flight. `workflow.get` is
//!   answered from the script as it is sent.
//! - The `*_sent` steps read what the daemon would receive: the effect's protocol parameters. A
//!   `run.start` that does not ask for the answer as soon as the run exists fails as it is sent.
//! - Every other observation reads the grid at [`COLS`] by [`ROWS`]: the field the person is on
//!   is the field whose row the form paints as its cursor.

use std::collections::VecDeque;

use ratatui::style::Modifier;
use serde_json::json;
use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{RunPreflightParams, RunRequest, RunStartParams};
use yunta_protocol::views::{WorkflowInputKind, WorkflowSummaryView};
use yunta_testkit::start_form::{StartFormScript, Step, REQUEST_FIELD};

use crate::intent::{Effect, News};
use crate::state::{seeded_app, ScreenId, StartField, TuiApp};
use crate::theme::TuiTheme;
use crate::views::{buffer_to_plain_lines, render_app_to_buffer};

/// Columns the grid is painted at: under the width that adds the topology pane, so each row is
/// the form's alone.
const COLS: u16 = 99;

/// Rows the grid is painted at: enough that no field of the script's workflows scrolls away.
const ROWS: u16 = 60;

/// The most times `reopen` presses `Esc` to reach the Runs screen, more than any screen needs.
const MOST_KEYS: usize = 32;

/// The name the start form's status bar gives the screen.
const FORM_SCREEN: &str = "Start a run";

/// A request the form sent, as the daemon receives it.
#[derive(Debug)]
enum Sent {
    Preflight(RunPreflightParams),
    Start(RunRequest),
}

/// The screen as a person reads it.
struct Painted {
    /// The mode the status bar opens with: `INSERT` while a field takes text.
    mode: String,
    /// The name of the screen, after the mode in the status bar.
    screen: String,
    status_bar: String,
    /// The line under the title, where the form says why a key did nothing.
    subtitle: String,
    /// The rows inside the form's frame, each with whether the form paints its cursor there.
    form: Vec<(String, bool)>,
}

impl Painted {
    fn rows(&self) -> Vec<String> {
        self.form.iter().map(|(row, _)| row.clone()).collect()
    }
}

struct Driver<'a> {
    script: &'a StartFormScript,
    case: &'a str,
    app: TuiApp,
    sent: VecDeque<Sent>,
    /// Every `run.preflight` sent, oldest first: its request id and workflow.
    preflights: Vec<(u64, String)>,
    /// The workflow of the `run.start` in flight.
    starting: Option<String>,
    steps: usize,
}

impl<'a> Driver<'a> {
    fn new(script: &'a StartFormScript, case: &'a str) -> Self {
        let mut app = seeded_app();
        app.on_resize(COLS, ROWS);
        app.screen = ScreenId::Runs;
        let mut driver = Self {
            script,
            case,
            app,
            sent: VecDeque::new(),
            preflights: Vec::new(),
            starting: None,
            steps: 0,
        };
        driver.news(News::WorkflowsLoaded(script.summaries()));
        driver
    }

    fn take(&mut self, effects: Vec<Effect>) {
        let mut queue = VecDeque::from(effects);
        while let Some(effect) = queue.pop_front() {
            match &effect {
                Effect::RunPreflight { request_id, run } => {
                    self.preflights.push((*request_id, run.workflow.clone()));
                    let params = serde_json::from_value(effect.to_rpc_params())
                        .expect("run.preflight parameters parse");
                    self.sent.push_back(Sent::Preflight(params));
                }
                Effect::StartRun { run, .. } => {
                    self.starting = Some(run.workflow.clone());
                    let params: RunStartParams = serde_json::from_value(effect.to_rpc_params())
                        .expect("run.start parameters parse");
                    assert!(
                        params.return_after_commit,
                        "{}: a run.start asks for the answer as soon as the run exists",
                        self.case
                    );
                    self.sent.push_back(Sent::Start(params.run));
                }
                Effect::GetWorkflow { name } => {
                    if let Some(source) = self.script.source(name) {
                        queue.extend(self.app.apply_news(News::WorkflowLoaded(source)));
                    }
                }
                _ => {}
            }
        }
    }

    fn key(&mut self, key: KeyEvent) {
        let outcome = self.app.handle_key(key, false);
        self.take(outcome.effects);
    }

    fn press(&mut self, code: KeyCode) {
        self.key(KeyEvent::plain(code));
    }

    fn news(&mut self, news: News) {
        let effects = self.app.apply_news(news);
        self.take(effects);
    }

    /// The daemon answers `workflow.list` again with the script's workflows named `names`, in
    /// that order.
    fn list(&mut self, names: &[&str]) {
        let summaries: Vec<WorkflowSummaryView> = names
            .iter()
            .filter_map(|name| {
                self.script
                    .summaries()
                    .into_iter()
                    .find(|wf| wf.name == *name)
            })
            .collect();
        self.news(News::WorkflowsLoaded(summaries));
    }

    /// Whether a `run.start` is in flight, which holds the form still.
    const fn held(&self) -> bool {
        self.starting.is_some()
    }

    fn paint(&mut self) -> Painted {
        let buffer = render_app_to_buffer(&mut self.app, COLS, ROWS, &TuiTheme::plain_unicode());
        let lines = buffer_to_plain_lines(&buffer);
        let status_bar = lines.last().cloned().unwrap_or_default();
        let mut tags = status_bar.trim().split("  ");
        let mode = tags.next().unwrap_or_default().to_string();
        let screen = tags.next().unwrap_or_default().to_string();
        let subtitle = lines.get(1).map_or("", |row| row.trim()).to_string();
        let body = 2..lines.len().saturating_sub(1);
        let form = body
            .map(|y| {
                let mut inner: Vec<char> = lines[y].chars().skip(1).collect();
                inner.pop();
                let row = inner.into_iter().collect::<String>().trim_end().to_string();
                let at = u16::try_from(y).expect("the grid has fewer rows than u16 holds");
                let cursor = buffer
                    .cell((1, at))
                    .is_some_and(|cell| cell.modifier.contains(Modifier::REVERSED));
                (row, cursor)
            })
            .collect();
        Painted {
            mode,
            screen,
            status_bar,
            subtitle,
            form,
        }
    }

    fn form_open(&mut self) -> bool {
        self.paint().screen == FORM_SCREEN
    }

    fn typing(&mut self) -> bool {
        self.paint().mode == "INSERT"
    }

    /// The declared inputs of the painted workflow the form shows as fields.
    fn input_names(&mut self) -> Vec<String> {
        let workflow = self.painted_workflow();
        self.script
            .workflow(&workflow)
            .map(|wf| {
                wf.inputs
                    .iter()
                    .filter(|inp| !inp.is_request)
                    .map(|inp| inp.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The workflows the form lists, in order, and the one it marks as the form's.
    fn painted_workflows(&mut self) -> (Vec<String>, Option<String>) {
        let painted = self.paint();
        let mut listed = Vec::new();
        let mut marked = None;
        let rows = painted
            .form
            .iter()
            .map(|(row, _)| row.as_str())
            .skip_while(|row| *row != "Workflow")
            .skip(1)
            .take_while(|row| !row.trim().is_empty());
        for row in rows {
            let (mark, rest) = if let Some(rest) = row.strip_prefix("▸ ") {
                (true, rest)
            } else if let Some(rest) = row.strip_prefix("  ") {
                (false, rest)
            } else {
                continue;
            };
            let name = rest.split(" [").next().unwrap_or_default().to_string();
            if mark {
                marked = Some(name.clone());
            }
            listed.push(name);
        }
        (listed, marked)
    }

    fn painted_workflow(&mut self) -> String {
        self.painted_workflows().1.unwrap_or_default()
    }

    /// The fields of the form in the order it paints them, and the one it paints its cursor on.
    fn painted_fields(&mut self) -> (Vec<StartField>, Option<StartField>) {
        let names = self.input_names();
        let painted = self.paint();
        let input_named = |row: &str| names.iter().find(|name| paints_input(row, name)).cloned();
        let mut fields = Vec::new();
        let mut focused = None;
        let mut section: Option<StartField> = None;
        for (row, cursor) in &painted.form {
            let starts = match row.as_str() {
                "Workflow" => Some(StartField::Workflow),
                "Request" | "Request *" => Some(StartField::Request),
                _ => None,
            };
            if let Some(field) = starts {
                fields.push(field.clone());
                section = Some(field);
                continue;
            }
            if row.trim().is_empty() || row == "Gates" || row == "Inputs" {
                section = None;
                continue;
            }
            let gate = row.chars().skip(2).collect::<String>().starts_with("gate ");
            let field = if gate {
                let at = fields
                    .iter()
                    .filter(|f| matches!(f, StartField::Gate(_)))
                    .count();
                fields.push(StartField::Gate(at));
                Some(StartField::Gate(at))
            } else if let Some(name) = input_named(row) {
                fields.push(StartField::Input(name.clone()));
                Some(StartField::Input(name))
            } else {
                section.clone()
            };
            if *cursor {
                focused = field;
            }
        }
        (fields, focused)
    }

    fn painted_focus(&mut self) -> Option<StartField> {
        self.painted_fields().1
    }

    /// Presses `Tab` as many times as a person counts from the painted cursor to `field`.
    fn focus(&mut self, field: &StartField) {
        let case = self.case;
        let (fields, focused) = self.painted_fields();
        let to = fields
            .iter()
            .position(|f| f == field)
            .unwrap_or_else(|| panic!("{case}: the form paints no {field:?}"));
        let at = focused
            .and_then(|focused| fields.iter().position(|f| *f == focused))
            .unwrap_or_else(|| panic!("{case}: the form paints no cursor"));
        for _ in 0..(to + fields.len() - at) % fields.len() {
            self.press(KeyCode::Tab);
        }
        if !self.held() {
            assert_eq!(
                self.painted_focus().as_ref(),
                Some(field),
                "{case}: Tab does not reach {field:?}"
            );
        }
    }

    /// Reaches the workflow list and presses `j` as many times as a person counts from the
    /// marked workflow to `workflow`.
    fn switch_to(&mut self, workflow: &str) {
        let case = self.case;
        self.focus(&StartField::Workflow);
        let (listed, marked) = self.painted_workflows();
        let to = listed
            .iter()
            .position(|name| name == workflow)
            .unwrap_or_else(|| panic!("{case}: the form lists no `{workflow}`"));
        let at = marked
            .and_then(|marked| listed.iter().position(|name| *name == marked))
            .unwrap_or(to);
        for _ in 0..(to + listed.len() - at) % listed.len() {
            self.press(KeyCode::Char('j'));
        }
        if !self.held() {
            assert_eq!(
                self.painted_workflow(),
                workflow,
                "{case}: `j` does not select `{workflow}`"
            );
        }
    }

    /// The row a field starts at, and the rows under it that belong to it.
    fn field_block(&mut self, field: &str) -> (String, Vec<String>) {
        let names = self.input_names();
        let form = self.paint().rows();
        let at = form
            .iter()
            .position(|line| {
                if field == REQUEST_FIELD {
                    line == "Request" || line == "Request *"
                } else {
                    paints_input(line, field)
                }
            })
            .unwrap_or_else(|| {
                panic!(
                    "{}: no row paints `{field}`:\n{}",
                    self.case,
                    form.join("\n")
                )
            });
        let row = form.get(at).cloned().unwrap_or_default();
        let under = form
            .iter()
            .skip(at + 1)
            .take_while(|line| {
                !line.trim().is_empty() && !names.iter().any(|name| paints_input(line, name))
            })
            .cloned()
            .collect();
        (row, under)
    }

    fn field_shows(&mut self, field: &str) -> String {
        let (row, under) = self.field_block(field);
        if field == REQUEST_FIELD {
            let text = under.first().cloned().unwrap_or_default();
            return if text.ends_with("press i to type)") {
                String::new()
            } else {
                text
            };
        }
        let value = row.split_once(": ").map_or("", |(_, value)| value).trim();
        if let Some((_, chosen)) = value.split_once("[x] ") {
            return chosen
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
        }
        if value.starts_with("[ ] ") || value == "(required)" || value == "(empty)" {
            return String::new();
        }
        value.to_string()
    }

    fn field_says(&mut self, field: &str) -> Option<String> {
        let (_, under) = self.field_block(field);
        let skip = usize::from(field == REQUEST_FIELD);
        let words: Vec<String> = under
            .iter()
            .skip(skip)
            .filter(|line| line.starts_with("    "))
            .map(|line| line.trim().to_string())
            .collect();
        (!words.is_empty()).then(|| words.join(" "))
    }

    fn blockers(&mut self) -> String {
        self.paint()
            .rows()
            .iter()
            .take_while(|line| line.as_str() != "Workflow")
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn field_of(name: &str) -> StartField {
        if name == REQUEST_FIELD {
            StartField::Request
        } else {
            StartField::Input(name.to_string())
        }
    }

    fn answer_preflight(&mut self, back: usize, step: &Step) {
        let case = self.case;
        let (Step::Report { mode, issues } | Step::LateReport { mode, issues }) = step else {
            panic!("{case}: {step:?} answers no run.preflight");
        };
        let (request_id, workflow) = self
            .preflights
            .iter()
            .rev()
            .nth(back)
            .cloned()
            .unwrap_or_else(|| panic!("{case}: no run.preflight to answer for {step:?}"));
        let report = self.script.report(&workflow, *mode, issues.clone());
        self.news(News::PreflightLoaded { request_id, report });
    }

    fn run(&mut self, step: &Step) {
        let case = self.case;
        let held = self.held();
        match step {
            Step::Open { workflow } => {
                assert!(!self.form_open(), "{case}: already open");
                self.press(KeyCode::Char('s'));
                if self.painted_workflow() != *workflow {
                    assert_eq!(
                        self.steps, 0,
                        "{case}: the form opens on `{workflow}` only as the case's first step"
                    );
                    self.switch_to(workflow);
                    self.press(KeyCode::Esc);
                    self.sent.clear();
                    self.preflights.clear();
                    self.press(KeyCode::Char('s'));
                }
            }
            Step::Type { field, text } => {
                if !held {
                    assert!(!self.typing(), "{case}: still typing");
                }
                self.focus(&Self::field_of(field));
                self.press(KeyCode::Char('i'));
                if !held {
                    assert!(self.typing(), "{case}: `{field}` takes no text");
                }
                self.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
                for ch in text.chars() {
                    self.press(KeyCode::Char(ch));
                }
            }
            Step::Commit { field } => {
                if !held {
                    assert!(self.typing(), "{case}: not typing into `{field}`");
                    assert_eq!(
                        self.painted_focus(),
                        Some(Self::field_of(field)),
                        "{case}: the cursor is not on `{field}`"
                    );
                }
                self.press(KeyCode::Enter);
                if !held {
                    assert!(!self.typing(), "{case}: Enter stays in `{field}`");
                }
            }
            Step::Choose { field, value } => {
                if !held {
                    assert!(!self.typing(), "{case}: still typing");
                }
                self.focus(&Self::field_of(field));
                let workflow = self.painted_workflow();
                let values: Vec<String> = self
                    .script
                    .workflow(&workflow)
                    .and_then(|wf| wf.inputs.iter().find(|inp| &inp.name == field))
                    .map(|inp| match inp.kind {
                        WorkflowInputKind::Bool => vec!["true".to_string(), "false".to_string()],
                        _ => inp.values.clone(),
                    })
                    .unwrap_or_default();
                let target = values.iter().position(|v| v == value);
                let shown = self.field_shows(field);
                let at = values.iter().position(|v| *v == shown);
                let key = match (at, target) {
                    (Some(at), Some(target)) if target < at => KeyCode::Left,
                    (Some(_), Some(_)) => KeyCode::Right,
                    (None, Some(0)) => KeyCode::Left,
                    (None, Some(_)) => KeyCode::Right,
                    (_, None) => panic!("{case}: `{field}` offers no `{value}`"),
                };
                self.press(key);
                if !held {
                    assert_eq!(
                        self.field_shows(field),
                        *value,
                        "{case}: one key does not choose `{value}` of `{field}`"
                    );
                }
            }
            Step::Start {} => {
                assert!(!self.typing(), "{case}: still typing");
                let before = self.sent.len();
                self.app.notice = None;
                let quiet = self.paint().subtitle;
                self.press(KeyCode::Enter);
                if self.sent.len() == before {
                    let why = self.paint().subtitle;
                    assert!(
                        !why.is_empty() && why != quiet,
                        "{case}: Enter started nothing and said {why:?}"
                    );
                }
            }
            Step::Close {} => {
                assert!(self.form_open(), "{case}: not open");
                self.press(KeyCode::Esc);
            }
            Step::Reopen {} => {
                for _ in 0..MOST_KEYS {
                    if self.paint().screen == "Runs" {
                        break;
                    }
                    self.press(KeyCode::Esc);
                }
                self.press(KeyCode::Char('s'));
            }
            Step::SwitchWorkflow { workflow } => self.switch_to(workflow),
            Step::Report { .. } => self.answer_preflight(0, step),
            Step::LateReport { .. } => self.answer_preflight(1, step),
            Step::RefuseStart { issues } => {
                let workflow = self.starting.take().expect("a run.start to refuse");
                let refusal = self
                    .script
                    .refusal(&workflow, issues.clone())
                    .expect("a refusal has an issue");
                self.news(News::StartRunFailed(refusal));
            }
            Step::RunStarted {} => {
                let workflow = self.starting.take().expect("a run.start to answer");
                let mut run = seeded_app().runs.remove(0);
                run.workflow = workflow;
                self.news(News::RunStarted(run));
            }
            Step::PreflightSent {
                workflow,
                mode,
                request,
                inputs,
            } => match self.sent.pop_front() {
                Some(Sent::Preflight(params)) => {
                    assert_eq!(
                        (
                            &params.run.workflow,
                            &params.mode,
                            &params.run.request,
                            &params.run.inputs
                        ),
                        (workflow, mode, request, inputs),
                        "{case}: the run.preflight sent"
                    );
                }
                other => panic!("{case}: expected a run.preflight, the form sent {other:?}"),
            },
            Step::StartSent {
                workflow,
                request,
                inputs,
            } => match self.sent.pop_front() {
                Some(Sent::Start(run)) => {
                    assert_eq!(
                        (&run.workflow, &run.request, &run.inputs),
                        (workflow, request, inputs),
                        "{case}: the run.start sent"
                    );
                }
                other => panic!("{case}: expected a run.start, the form sent {other:?}"),
            },
            Step::NothingSent {} => {
                assert!(
                    self.sent.is_empty(),
                    "{case}: the form sent {:?}",
                    self.sent
                );
            }
            Step::FieldShows { field, text } => {
                assert_eq!(self.field_shows(field), *text, "{case}: `{field}` shows");
            }
            Step::FieldSays { field, words } => {
                assert_eq!(self.field_says(field), *words, "{case}: words at `{field}`");
            }
            Step::BlockerSays { words } => {
                let blockers = self.blockers();
                assert!(
                    blockers.contains(words.as_str()),
                    "{case}: blockers say {blockers:?}"
                );
            }
            Step::Status { words } => {
                let form = self.paint().rows();
                let line = format!("Status: {words}");
                assert!(
                    form.contains(&line),
                    "{case}: no `{line}`:\n{}",
                    form.join("\n")
                );
            }
            Step::StartOffered { offered } => {
                let bar = self.paint().status_bar;
                assert_eq!(bar.contains("Enter start"), *offered, "{case}: {bar:?}");
            }
            Step::OffersProviderCheck { offered } => {
                let painted = self.paint();
                let form = painted.rows().join("\n");
                let offers =
                    form.contains("Check Providers") || painted.status_bar.contains("P providers");
                assert_eq!(
                    offers, *offered,
                    "{case}: provider check offered:\n{form}\n{}",
                    painted.status_bar
                );
            }
            Step::Focused { field } => {
                assert_eq!(
                    self.painted_focus(),
                    Some(Self::field_of(field)),
                    "{case}: the cursor"
                );
            }
            Step::FormOpen { open } => {
                let screen = self.paint().screen;
                assert_eq!(screen == FORM_SCREEN, *open, "{case}: open on {screen:?}");
            }
        }
        self.steps += 1;
    }

    fn run_all(&mut self, steps: &[Step]) {
        for step in steps {
            self.run(step);
        }
    }
}

/// Whether the form's `row` is the row of input `name`: after the cursor's two cells, the name,
/// its required mark, and the value.
fn paints_input(row: &str, name: &str) -> bool {
    let rest: String = row.chars().skip(2).collect();
    rest.starts_with(&format!("{name}: ")) || rest.starts_with(&format!("{name} *: "))
}

/// Steps written the way the script writes them.
fn steps(steps: serde_json::Value) -> Vec<Step> {
    serde_json::from_value(steps).expect("the steps read")
}

/// Every case of the start form's script holds on the terminal UI; a failure names each case
/// that fails, not only the first.
///
/// Reached by: `crates/protocol/src/methods.rs`, `crates/protocol/src/views.rs`, `crates/testkit/data/start_form_script.json`, `crates/testkit/src/start_form.rs`
#[test]
fn the_start_form_runs_every_case_of_the_script() {
    let script = StartFormScript::load().expect("the start form script parses");
    let failed: Vec<&str> = script
        .cases
        .iter()
        .filter(|case| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut driver = Driver::new(&script, &case.name);
                driver.run_all(&case.steps);
                assert!(
                    driver.sent.is_empty(),
                    "{}: the case ends with requests it does not state: {:?}",
                    case.name,
                    driver.sent
                );
            }))
            .is_err()
        })
        .map(|case| case.name.as_str())
        .collect();
    assert!(failed.is_empty(), "cases that fail: {failed:?}");
}

/// A readiness answer that still names a field leaves the cursor on the field the person moved
/// to: only a refused start moves it.
///
/// Reached by: `crates/protocol/src/views.rs`, `crates/testkit/data/start_form_script.json`, `crates/testkit/src/start_form.rs`
#[test]
fn a_blocked_readiness_answer_leaves_the_cursor_where_the_person_is() {
    let script = StartFormScript::load().expect("the start form script parses");
    let mut driver = Driver::new(&script, "cursor");
    let invalid = json!([{
        "kind": { "code": "input_invalid", "input": "count", "expected": "an integer" },
        "message": "input `count` expects an integer",
        "fix": "provide a valid value for input `count`"
    }]);
    driver.run_all(&steps(json!([
        { "step": "open", "workflow": "ship" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": {} },
        { "step": "report", "mode": "readiness", "issues": [] },
        { "step": "type", "field": "count", "text": "many" },
        { "step": "commit", "field": "count" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": { "count": "many" } },
        { "step": "report", "mode": "readiness", "issues": invalid },
        { "step": "focused", "field": "count" },
        { "step": "type", "field": "ticket", "text": "T-1" },
        { "step": "commit", "field": "ticket" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": { "count": "many", "ticket": "T-1" } },
        { "step": "report", "mode": "readiness", "issues": invalid },
        { "step": "focused", "field": "ticket" },
        { "step": "field_says", "field": "count", "words": "input `count` expects an integer" },
        { "step": "status", "words": "blocked" },
        { "step": "nothing_sent" }
    ])));
}

/// The form on `ship` holding `ticket`, with a report that offers the start.
fn ship_with_a_ticket<'a>(script: &'a StartFormScript, case: &'a str) -> Driver<'a> {
    let mut driver = Driver::new(script, case);
    driver.run_all(&steps(json!([
        { "step": "open", "workflow": "ship" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": {} },
        { "step": "report", "mode": "readiness", "issues": [] },
        { "step": "type", "field": "ticket", "text": "T-5" },
        { "step": "commit", "field": "ticket" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": { "ticket": "T-5" } },
        { "step": "report", "mode": "readiness", "issues": [] },
        { "step": "start_offered", "offered": true }
    ])));
    driver
}

/// A workflow list read again with nothing changed asks nothing and keeps the start offered.
///
/// Reached by: `crates/protocol/src/views.rs`, `crates/testkit/data/start_form_script.json`, `crates/testkit/src/start_form.rs`
#[test]
fn a_fresh_list_with_the_same_workflows_sends_nothing_and_leaves_start_offered() {
    let script = StartFormScript::load().expect("the start form script parses");
    let mut driver = ship_with_a_ticket(&script, "same list");
    driver.list(&["ship", "tidy"]);
    driver.run_all(&steps(json!([
        { "step": "nothing_sent" },
        { "step": "start_offered", "offered": true },
        { "step": "field_shows", "field": "ticket", "text": "T-5" }
    ])));
}

/// A list in another order keeps the form on its workflow, by name, with its draft.
///
/// Reached by: `crates/protocol/src/views.rs`, `crates/testkit/data/start_form_script.json`, `crates/testkit/src/start_form.rs`
#[test]
fn a_list_in_another_order_keeps_the_selection_and_its_draft() {
    let script = StartFormScript::load().expect("the start form script parses");
    let mut driver = ship_with_a_ticket(&script, "reordered list");
    driver.list(&["tidy", "ship"]);
    assert_eq!(driver.painted_workflow(), "ship");
    driver.run_all(&steps(json!([
        { "step": "nothing_sent" },
        { "step": "start_offered", "offered": true },
        { "step": "field_shows", "field": "ticket", "text": "T-5" }
    ])));
}

/// A list without the form's workflow moves the form to the first listed and asks for it; the
/// draft of the workflow it left stays for when the person comes back.
///
/// Reached by: `crates/protocol/src/views.rs`, `crates/testkit/data/start_form_script.json`, `crates/testkit/src/start_form.rs`
#[test]
fn a_list_without_the_selected_workflow_moves_to_the_first_and_asks() {
    let script = StartFormScript::load().expect("the start form script parses");
    let mut driver = ship_with_a_ticket(&script, "list without ship");
    driver.list(&["tidy"]);
    assert_eq!(driver.painted_workflow(), "tidy");
    assert_eq!(driver.painted_focus(), Some(StartField::Workflow));
    driver.run_all(&steps(json!([
        { "step": "preflight_sent", "workflow": "tidy", "mode": "readiness", "request": null, "inputs": {} },
        { "step": "report", "mode": "readiness", "issues": [] },
        { "step": "start_offered", "offered": true }
    ])));
    driver.list(&["ship", "tidy"]);
    assert_eq!(driver.painted_workflow(), "tidy");
    driver.run_all(&steps(json!([
        { "step": "nothing_sent" },
        { "step": "switch_workflow", "workflow": "ship" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": { "ticket": "T-5" } },
        { "step": "report", "mode": "readiness", "issues": [] },
        { "step": "field_shows", "field": "ticket", "text": "T-5" }
    ])));
}

/// While a `run.start` is in flight, every way back to the form finds it as it was: leaving and
/// opening it again, and the daemon listing the workflows again in another order or without the
/// started one. A disconnect fails the call, as the socket transport fails every call still
/// waiting when its connection drops: the form shows the error's words and is free again, so the
/// reconnection asks again for what it holds.
///
/// Reached by: `crates/client/src/socket.rs`, `crates/protocol/src/views.rs`, `crates/testkit/data/start_form_script.json`, `crates/testkit/src/start_form.rs`
#[test]
fn a_start_in_flight_holds_the_form_on_every_way_back_until_a_disconnect_fails_it() {
    let script = StartFormScript::load().expect("the start form script parses");
    let mut driver = Driver::new(&script, "held until a disconnect");
    driver.run_all(&steps(json!([
        { "step": "open", "workflow": "ship" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": {} },
        { "step": "report", "mode": "readiness", "issues": [] },
        { "step": "choose", "field": "confirm", "value": "true" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": { "confirm": "true" } },
        { "step": "report", "mode": "readiness", "issues": [] },
        { "step": "start" },
        { "step": "start_sent", "workflow": "ship", "request": null, "inputs": { "confirm": "true" } },
        { "step": "close" },
        { "step": "form_open", "open": false },
        { "step": "reopen" },
        { "step": "form_open", "open": true },
        { "step": "nothing_sent" },
        { "step": "status", "words": "ready for inputs" },
        { "step": "field_shows", "field": "confirm", "text": "true" },
        { "step": "focused", "field": "confirm" }
    ])));
    driver.list(&["tidy", "ship"]);
    assert_eq!(driver.painted_workflow(), "ship");
    driver.list(&["tidy"]);
    assert_eq!(driver.app.start_workflow(), Some("ship"));
    driver.list(&["ship", "tidy"]);
    driver.run_all(&steps(json!([
        { "step": "nothing_sent" },
        { "step": "field_shows", "field": "confirm", "text": "true" }
    ])));
    driver.news(News::ConnectionChanged {
        connected: false,
        resyncing: false,
        detail: None,
    });
    driver.starting.take().expect("a run.start in flight");
    driver.news(News::StartRunFailed(ProtocolError::new(
        ErrorCode::Unavailable,
        Some("daemon_disconnected"),
        "daemon closed connection before replying",
    )));
    driver.run_all(&steps(json!([
        { "step": "blocker_says", "words": "Start failed: daemon closed connection before replying" },
        { "step": "field_shows", "field": "confirm", "text": "true" },
        { "step": "nothing_sent" }
    ])));
    driver.news(News::ConnectionChanged {
        connected: true,
        resyncing: false,
        detail: None,
    });
    driver.run_all(&steps(json!([
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": { "confirm": "true" } },
        { "step": "report", "mode": "readiness", "issues": [] },
        { "step": "start_offered", "offered": true },
        { "step": "choose", "field": "confirm", "value": "false" },
        { "step": "preflight_sent", "workflow": "ship", "mode": "readiness", "request": null, "inputs": { "confirm": "false" } },
        { "step": "nothing_sent" }
    ])));
}
