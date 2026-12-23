//! The provider picker changes the current launch request only. Bulk selection
//! expands to editable step paths from a complete preflight. A workflow default
//! is the absence of an override, even when it resolves to a named runner.

use super::{KeyCode, KeyEvent, RunnerName, TuiApp, UpdateOutcome};
use yunta_protocol::views::ExecutionPlan;

#[derive(Debug, Default, Clone)]
pub(crate) struct RunnerPicker {
    /// Zero targets all editable steps. Other positions address one step.
    pub target: usize,
    /// Zero restores workflow defaults. Other positions index configured choices.
    pub choice: usize,
}

impl RunnerPicker {
    pub(crate) fn unavailable<'a>(&self, plan: &'a ExecutionPlan) -> Option<&'a str> {
        if self.target == 0 && self.choice != 0 {
            if plan.truncated {
                return Some("Partial plan. Choose one visible step at a time.");
            }
            if plan.steps.iter().all(|s| s.locked.is_some()) {
                return Some("All visible steps are fixed by the workflow.");
            }
        }
        if let Some(step) = self.target.checked_sub(1).and_then(|i| plan.steps.get(i)) {
            if step.locked.is_some() {
                return step.locked.as_deref();
            }
        }
        self.choice
            .checked_sub(1)
            .and_then(|i| plan.choices.get(i))?
            .blocked
            .as_ref()
            .map(|issue| issue.message.as_str())
    }
}

impl TuiApp {
    pub(super) fn handle_runner_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        let idle = || UpdateOutcome::handled(Vec::new());
        let Some(report) = self
            .start_form
            .preflight
            .as_ref()
            .filter(|_| !self.start_form.preflight_loading)
        else {
            self.notice = Some("Wait for the check or press r to try again.".into());
            return idle();
        };
        let plan = &report.execution;
        if plan.steps.is_empty() {
            self.notice = Some("No selectable provider steps in this check.".into());
            return idle();
        }
        let Some(mut picker) = self.start_form.runner_picker.take() else {
            self.start_form.runner_picker = Some(RunnerPicker::default());
            self.notice = None;
            return idle();
        };
        let targets = plan.steps.len() + 1;
        let choices = plan.choices.len() + 1;
        match key.code {
            KeyCode::Esc | KeyCode::Char('p' | 'q') => return idle(),
            KeyCode::Up | KeyCode::Char('k') => {
                picker.target = (picker.target + targets - 1) % targets
            }
            KeyCode::Down | KeyCode::Char('j') => picker.target = (picker.target + 1) % targets,
            KeyCode::Left | KeyCode::BackTab => {
                picker.choice = (picker.choice + choices - 1) % choices
            }
            KeyCode::Right | KeyCode::Tab => picker.choice = (picker.choice + 1) % choices,
            KeyCode::Home => picker.target = 0,
            KeyCode::End => picker.target = targets - 1,
            KeyCode::Char('x') => picker.choice = 0,
            KeyCode::Enter if picker.unavailable(plan).is_none() => {
                let selected = picker
                    .choice
                    .checked_sub(1)
                    .and_then(|i| plan.choices.get(i))
                    .map(|r| RunnerName::parse(&r.name))
                    .transpose();
                let Ok(selected) = selected else {
                    self.notice = Some("Invalid runner name. Recheck the workflow.".into());
                    return idle();
                };
                let paths: Vec<_> = plan
                    .steps
                    .iter()
                    .enumerate()
                    .filter(|(i, step)| {
                        step.locked.is_none() && (picker.target == 0 || picker.target == i + 1)
                    })
                    .map(|(_, step)| step.path.clone())
                    .collect();
                if picker.target == 0 {
                    self.start_form.runners.clear();
                }
                for path in paths {
                    if let Some(runner) = &selected {
                        self.start_form.runners.insert(path, runner.clone());
                    } else {
                        self.start_form.runners.remove(&path);
                    }
                }
                self.start_form.scroll = 0;
                self.start_form.follow_focus = false;
                self.notice = None;
                return UpdateOutcome::handled(self.ask_if_changed());
            }
            _ => {}
        }
        self.start_form.runner_picker = Some(picker);
        idle()
    }
}
