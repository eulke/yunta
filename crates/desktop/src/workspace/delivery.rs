//! Pull request reviews live outside the YAML draft. Switching projects
//! invalidates the review even when a person returns to the same project.

use super::*;
use yunta_render::delivery_settings::Delivery;
use yunta_render::settings_calls::{SettingsCall, Target};

#[derive(Default)]
pub(crate) struct Panel {
    pub generation: u64,
    pub step: Step,
}

#[derive(Default)]
pub(crate) enum Step {
    #[default]
    Closed,
    Loading,
    Review {
        details: Delivery,
        selected: Option<usize>,
    },
    Saving,
    Saved,
    Failed(String),
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Open,
    Close,
    Select(usize),
    Cancel,
    Confirm,
}

impl Panel {
    pub fn close(&mut self) {
        self.generation += 1;
        self.step = Step::Closed;
    }

    pub fn act(&mut self, target: &Target, action: Action) -> Option<SettingsCall> {
        match (&mut self.step, action) {
            (Step::Closed | Step::Saved | Step::Failed(_), Action::Open) => {
                self.generation += 1;
                self.step = Step::Loading;
                return Some(SettingsCall::Delivery {
                    target: target.clone(),
                    id: self.generation,
                });
            }
            (Step::Saving, _) => {}
            (_, Action::Close) => self.close(),
            (Step::Review { details, selected }, Action::Select(index))
                if selected.is_none() && index < details.options.len() =>
            {
                self.generation += 1;
                *selected = Some(index);
            }
            (Step::Review { selected, .. }, Action::Cancel) => {
                self.generation += 1;
                *selected = None;
            }
            (
                Step::Review {
                    details,
                    selected: Some(index),
                },
                Action::Confirm,
            ) => {
                let call = details.choose(*index)?;
                if !matches!(&call, SettingsCall::Choose { target: at, .. } if at == target) {
                    self.close();
                    return None;
                }
                self.generation += 1;
                self.step = Step::Saving;
                return Some(call);
            }
            _ => {}
        }
        None
    }
}

impl DesktopStore {
    pub(crate) fn delivery_target(&self) -> Option<Target> {
        if self.active_daemon.is_preview || self.maintenance_reason.is_some() || self.owners.loading
        {
            return None;
        }
        match self.active_settings_scope {
            ConfigScope::Shared => Some(Target::Owner(self.owners.managed()?.clone())),
            ConfigScope::Project if self.config_project_available() => Some(Target::Project {
                owner: self.owners.current()?.owner.clone(),
                name: self.config_project_name()?.to_owned(),
            }),
            _ => None,
        }
    }
}
