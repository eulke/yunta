//! `Runs` list and `StartForm` screen state, input handlers, and Surco views.

use std::collections::BTreeMap;

use surco_core::components::{Fields, Heading, Legend, Note as SurcoNote, Prose, Section};
use surco_core::{Doc, Leaving, Line, Region, Screen, Side, Step, Stroke, Tone, View};
use yunta_domain::id::{GateId, OptionId};
use yunta_protocol::methods::RunRequest;
use yunta_render::pieces::AtAGlance;

use super::{ScreenId, YuntaApp};
use crate::intent::Effect;

/// Focused interactive field on the Start Form screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StartFormFocus {
    #[default]
    Workflow,
    Request,
    Gate(usize),
    Input(usize),
}

/// Interactive state for the Start Form screen (`s`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartFormState {
    pub workflow_index: usize,
    pub request: String,
    pub selected_gates: BTreeMap<GateId, OptionId>,
    pub inputs: BTreeMap<String, String>,
    pub focus: StartFormFocus,
    pub typing_request: bool,
    pub typing_input: Option<String>,
}

impl YuntaApp {
    pub(super) fn handle_runs_key(&mut self, stroke: Stroke) -> Step<Effect> {
        let count = self.runs.len();
        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Down | Stroke::Char('j') => {
                if self.selected_run + 1 < count {
                    self.selected_run += 1;
                }
                Step::handled()
            }
            Stroke::Up | Stroke::Char('k') => {
                self.selected_run = self.selected_run.saturating_sub(1);
                Step::handled()
            }
            Stroke::Enter => {
                if let Some(run) = self.selected_list_run().cloned() {
                    let id = run.id.clone();
                    let same_run = self.active_run.as_ref().is_some_and(|cur| cur.id == id);
                    self.active_run = Some(run);
                    if !same_run {
                        self.voice.clear();
                        self.plan_review = None;
                        self.selected_node = 0;
                        self.resume_runner_index = None;
                    }
                    self.screen = ScreenId::RunMap;
                    self.pending_open_run = Some(id.clone());
                    return Step::handled().with_effect(Effect::GetRun { run_id: id });
                }
                Step::handled()
            }
            Stroke::Char('s') => {
                self.screen = ScreenId::StartForm;
                self.start_form.focus = StartFormFocus::Workflow;
                self.start_form.typing_request = false;
                self.start_form.typing_input = None;
                if let Some(wf) = self.workflows.get(self.start_form.workflow_index) {
                    return Step::handled().with_effect(Effect::GetWorkflow {
                        name: wf.name.clone(),
                    });
                }
                Step::handled().with_effect(Effect::ListWorkflows)
            }
            Stroke::Char('h') => {
                self.screen = ScreenId::DaemonStatus;
                Step::handled()
                    .with_effect(Effect::GetDaemonStatus)
                    .with_effect(Effect::GetProviderStatus)
            }
            Stroke::Char('e') => self.open_workflow_editor(),
            Stroke::Char('t') => {
                self.navigate_to_route("/today");
                Step::handled()
            }
            Stroke::Char('r') => Step::handled()
                .with_effect(Effect::ListRuns { all: true })
                .with_effect(Effect::ListWorkflows),
            _ => Step::ignored(),
        }
    }

    fn current_workflow_gates(&self) -> Vec<(String, Vec<String>)> {
        let Some(wf) = self.workflows.get(self.start_form.workflow_index) else {
            return Vec::new();
        };
        let Some(detail) = self.workflow_details.get(&wf.name) else {
            return Vec::new();
        };
        detail
            .gates
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn current_workflow_custom_inputs(&self) -> Vec<String> {
        let Some(wf) = self.workflows.get(self.start_form.workflow_index) else {
            return Vec::new();
        };
        let Some(detail) = self.workflow_details.get(&wf.name) else {
            return Vec::new();
        };
        detail
            .inputs
            .iter()
            .filter(|name| name.as_str() != "request")
            .cloned()
            .collect()
    }

    fn start_form_focus_ring(&self) -> Vec<StartFormFocus> {
        let mut ring = vec![StartFormFocus::Workflow, StartFormFocus::Request];
        for i in 0..self.current_workflow_gates().len() {
            ring.push(StartFormFocus::Gate(i));
        }
        for i in 0..self.current_workflow_custom_inputs().len() {
            ring.push(StartFormFocus::Input(i));
        }
        ring
    }

    fn cycle_gate_option(&mut self, gate_index: usize, forward: bool) {
        let gates = self.current_workflow_gates();
        let Some((gate_name, options)) = gates.get(gate_index) else {
            return;
        };
        if options.is_empty() {
            return;
        }
        let Ok(gid) = GateId::parse(gate_name) else {
            return;
        };
        let current_idx = self
            .start_form
            .selected_gates
            .get(&gid)
            .and_then(|opt| options.iter().position(|o| o == opt.as_str()));
        // Ring order: None ("ask") -> options[0] -> ... -> options[n-1] -> None.
        let total = options.len() + 1;
        let slot = current_idx.map_or(0, |i| i + 1);
        let next_slot = if forward {
            (slot + 1) % total
        } else if slot == 0 {
            total - 1
        } else {
            slot - 1
        };
        if next_slot == 0 {
            self.start_form.selected_gates.remove(&gid);
        } else if let Some(raw_opt) = options.get(next_slot - 1) {
            if let Ok(oid) = OptionId::parse(raw_opt) {
                self.start_form.selected_gates.insert(gid, oid);
            }
        }
    }

    pub(super) fn handle_start_form_key(&mut self, stroke: Stroke) -> Step<Effect> {
        if self.start_form.typing_request {
            return match stroke {
                Stroke::Decline => {
                    self.start_form.typing_request = false;
                    Step::handled()
                }
                Stroke::Backspace => {
                    crate::text_edit::pop_last_grapheme(&mut self.start_form.request);
                    Step::handled()
                }
                Stroke::Enter => {
                    self.start_form.typing_request = false;
                    Step::handled()
                }
                Stroke::Char(c) => {
                    self.start_form.request.push(c);
                    Step::handled()
                }
                _ => Step::ignored(),
            };
        }

        if let Some(key) = self.start_form.typing_input.clone() {
            return match stroke {
                Stroke::Decline | Stroke::Enter => {
                    self.start_form.typing_input = None;
                    Step::handled()
                }
                Stroke::Backspace => {
                    if let Some(val) = self.start_form.inputs.get_mut(&key) {
                        crate::text_edit::pop_last_grapheme(val);
                    }
                    Step::handled()
                }
                Stroke::Char(c) => {
                    self.start_form.inputs.entry(key).or_default().push(c);
                    Step::handled()
                }
                _ => Step::ignored(),
            };
        }

        match stroke {
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Tab => {
                let ring = self.start_form_focus_ring();
                if !ring.is_empty() {
                    let pos = ring
                        .iter()
                        .position(|f| *f == self.start_form.focus)
                        .unwrap_or(0);
                    if let Some(next) = ring.get((pos + 1) % ring.len()) {
                        self.start_form.focus = *next;
                    }
                }
                Step::handled()
            }
            Stroke::BackTab => {
                let ring = self.start_form_focus_ring();
                if !ring.is_empty() {
                    let pos = ring
                        .iter()
                        .position(|f| *f == self.start_form.focus)
                        .unwrap_or(0);
                    let prev = if pos == 0 { ring.len() - 1 } else { pos - 1 };
                    if let Some(next) = ring.get(prev) {
                        self.start_form.focus = *next;
                    }
                }
                Step::handled()
            }
            Stroke::Up | Stroke::Char('k') => match self.start_form.focus {
                StartFormFocus::Workflow => self.move_workflow_selection(false),
                StartFormFocus::Gate(idx) => {
                    self.cycle_gate_option(idx, false);
                    Step::handled()
                }
                StartFormFocus::Request | StartFormFocus::Input(_) => Step::handled(),
            },
            Stroke::Down | Stroke::Char('j') => match self.start_form.focus {
                StartFormFocus::Workflow => self.move_workflow_selection(true),
                StartFormFocus::Gate(idx) => {
                    self.cycle_gate_option(idx, true);
                    Step::handled()
                }
                StartFormFocus::Request | StartFormFocus::Input(_) => Step::handled(),
            },
            Stroke::Right | Stroke::Char(' ') => {
                if let StartFormFocus::Gate(idx) = self.start_form.focus {
                    self.cycle_gate_option(idx, true);
                }
                Step::handled()
            }
            Stroke::Left => {
                if let StartFormFocus::Gate(idx) = self.start_form.focus {
                    self.cycle_gate_option(idx, false);
                }
                Step::handled()
            }
            Stroke::Char('g') => {
                let idx = match self.start_form.focus {
                    StartFormFocus::Gate(i) => i,
                    _ => 0,
                };
                self.cycle_gate_option(idx, true);
                Step::handled()
            }
            Stroke::Char('i') => {
                if let StartFormFocus::Input(idx) = self.start_form.focus {
                    if let Some(name) = self.current_workflow_custom_inputs().get(idx).cloned() {
                        self.start_form.typing_input = Some(name);
                        return Step::handled();
                    }
                }
                self.start_form.typing_request = true;
                Step::handled()
            }
            Stroke::Enter => self.submit_start_form(),
            _ => Step::ignored(),
        }
    }

    fn move_workflow_selection(&mut self, down: bool) -> Step<Effect> {
        let prev = self.start_form.workflow_index;
        if down {
            if self.start_form.workflow_index + 1 < self.workflows.len() {
                self.start_form.workflow_index += 1;
            }
        } else {
            self.start_form.workflow_index = self.start_form.workflow_index.saturating_sub(1);
        }
        if self.start_form.workflow_index != prev {
            self.start_form.selected_gates.clear();
            self.start_form.inputs.clear();
            self.start_form.focus = StartFormFocus::Workflow;
        }
        if let Some(wf) = self.workflows.get(self.start_form.workflow_index) {
            return Step::handled().with_effect(Effect::GetWorkflow {
                name: wf.name.clone(),
            });
        }
        Step::handled()
    }

    fn submit_start_form(&self) -> Step<Effect> {
        let Some(wf) = self.workflows.get(self.start_form.workflow_index) else {
            return Step::handled();
        };
        let inputs: BTreeMap<String, String> = self
            .start_form
            .inputs
            .iter()
            .filter(|(_, v)| !v.trim().is_empty())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let req = RunRequest {
            workflow: wf.name.clone(),
            request: (!self.start_form.request.trim().is_empty())
                .then(|| self.start_form.request.clone()),
            inputs,
            gates: self.start_form.selected_gates.clone(),
            ..Default::default()
        };
        Step::handled().with_effect(Effect::StartRun(req))
    }

    pub(super) fn build_runs_screen(&self, on: &View) -> Screen {
        let selected_id = self.selected_list_run().map(|r| &r.id);
        let doc = yunta_render::views::render_run_list_selected(&self.runs, selected_id);
        let mut screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs"])
            .legend(
                Legend::new()
                    .arrows("select")
                    .key(Stroke::Enter, "open")
                    .key(Stroke::Char('s'), "start")
                    .key(Stroke::Char('t'), "today")
                    .key(Stroke::Char('e'), "editor")
                    .key(Stroke::Char('h'), "daemon")
                    .key(Stroke::Char('r'), "refresh")
                    .key(Stroke::Char('q'), "quit"),
            );
        if on.beside {
            if let Some(run) = self.selected_list_run() {
                let glance = AtAGlance {
                    facts: vec![
                        ("workflow", run.workflow.clone()),
                        ("base", run.base_sha.clone()),
                        ("tokens", format!("{} weighted", run.usage.weighted_tokens)),
                    ],
                    acts: None,
                };
                screen = screen.side(Side::right(Region::new(Doc::new().with(glance))));
            }
        }
        screen
    }

    pub(super) fn build_start_form_screen(&self) -> Screen {
        let mut doc = Doc::new().with(Heading::new("Start a run"));
        if self.workflows.is_empty() {
            doc = doc.with(Prose::new("No workflows loaded."));
        } else {
            let wf_heading = if self.start_form.focus == StartFormFocus::Workflow {
                "Workflows [active]"
            } else {
                "Workflows"
            };
            let mut sec = Section::new(Line::new().push(Tone::Strong, wf_heading));
            for (idx, wf) in self.workflows.iter().enumerate() {
                let prefix = if idx == self.start_form.workflow_index {
                    "> "
                } else {
                    "  "
                };
                sec = sec.with(SurcoNote::new(format!(
                    "{prefix}{} - {}",
                    wf.name, wf.description
                )));
            }
            doc = doc.with(sec);
        }

        let req_label = if self.start_form.focus == StartFormFocus::Request {
            "> request"
        } else {
            "request"
        };
        let req_display = if self.start_form.typing_request {
            format!("{}_", self.start_form.request)
        } else if self.start_form.request.is_empty() {
            "(press i to enter request)".to_string()
        } else {
            self.start_form.request.clone()
        };
        let mut form_fields = Fields::new().push_if(req_label, req_display);

        for (idx, (gate_name, options)) in self.current_workflow_gates().iter().enumerate() {
            let active = self.start_form.focus == StartFormFocus::Gate(idx);
            let label = if active {
                format!("> gate {gate_name}")
            } else {
                format!("gate {gate_name}")
            };
            let picked = GateId::parse(gate_name)
                .ok()
                .and_then(|gid| self.start_form.selected_gates.get(&gid))
                .map(|o| o.as_str().to_string())
                .unwrap_or_else(|| "ask".to_string());
            form_fields = form_fields.push_if(label, format!("{picked} [{}]", options.join(" | ")));
        }

        for (idx, input_name) in self.current_workflow_custom_inputs().iter().enumerate() {
            let active = self.start_form.focus == StartFormFocus::Input(idx);
            let label = if active {
                format!("> input {input_name}")
            } else {
                format!("input {input_name}")
            };
            let raw = self
                .start_form
                .inputs
                .get(input_name)
                .map(String::as_str)
                .unwrap_or("");
            let display = if self.start_form.typing_input.as_deref() == Some(input_name.as_str()) {
                format!("{raw}_")
            } else if raw.is_empty() {
                "(press i to set)".to_string()
            } else {
                raw.to_string()
            };
            form_fields = form_fields.push_if(label, display);
        }
        doc = doc.with(form_fields);

        let legend = if self.start_form.typing_request || self.start_form.typing_input.is_some() {
            Legend::new()
                .key(Stroke::Enter, "done")
                .key(Stroke::Decline, "cancel")
        } else {
            Legend::new()
                .arrows("select")
                .key(Stroke::Tab, "field")
                .key(Stroke::Char('g'), "gate")
                .key(Stroke::Char('i'), "edit")
                .key(Stroke::Enter, "start")
                .key(Stroke::Decline, "back")
                .key(Stroke::Char('q'), "quit")
        };

        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs", "Start"])
            .legend(legend)
    }
}
