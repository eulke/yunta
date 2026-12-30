//! One edit covers both parts of an agent profile's identity. The Settings text buffer holds the
//! personality until Enter, even while the keys move through the icons.

use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::config::{AgentProfileIcon, AgentProfilePersonality};
use yunta_render::agent_profile_settings::{AgentProfileRef, AgentProfilesAction};

use super::{Edit, Edited, TuiApp};
use crate::state::new_run::{picker_cells, PICKER_SIDE};

#[derive(Clone, Debug)]
pub(crate) struct Identity {
    pub(crate) agent_profile: AgentProfileRef,
    pub(crate) icon: Option<AgentProfileIcon>,
    pub(crate) on: Field,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Field {
    Icon,
    Personality,
}

/// The default comes first and removes the override.
pub(crate) fn icons() -> impl Iterator<Item = Option<AgentProfileIcon>> {
    std::iter::once(None).chain(AgentProfileIcon::ALL.iter().copied().map(Some))
}

impl TuiApp {
    pub(super) fn edit_identity(&mut self, agent_profile: AgentProfileRef) -> Edited {
        let fields = &self.config_state(self.settings_scope).fields;
        let row = fields
            .agent_profiles
            .row(&agent_profile)
            .ok_or("Select an agent profile first.")?;
        let identity = Identity {
            agent_profile,
            icon: row.icon,
            on: Field::Icon,
        };
        self.open_setting(
            Edit::Identity(identity),
            row.personality.unwrap_or_default(),
        );
        Ok(Vec::new())
    }

    pub(super) fn identity_key(&mut self, key: KeyEvent, mut edit: Identity) -> Edited {
        match key.code {
            KeyCode::Esc => {
                self.close_setting();
                return Ok(Vec::new());
            }
            KeyCode::Enter => {
                let text = self.settings_edit_line.as_str();
                if !text.trim().is_empty() {
                    text.parse::<AgentProfilePersonality>()?;
                }
                let effects = self.act_on_agent_profiles(AgentProfilesAction::SetIdentity {
                    agent_profile: edit.agent_profile,
                    icon: edit.icon,
                    personality: text.to_owned(),
                });
                // A new agent profile and an unchanged one have no YAML edit to close the field.
                if self
                    .config_state(self.settings_scope)
                    .fields
                    .error
                    .is_none()
                {
                    self.close_setting();
                }
                return Ok(effects);
            }
            KeyCode::Tab | KeyCode::BackTab => {
                edit.on = match edit.on {
                    Field::Icon => Field::Personality,
                    Field::Personality => Field::Icon,
                };
            }
            KeyCode::Home if edit.on == Field::Icon => edit.icon = None,
            KeyCode::End if edit.on == Field::Icon => {
                edit.icon = AgentProfileIcon::ALL.last().copied()
            }
            KeyCode::Left | KeyCode::Right if edit.on == Field::Icon => {
                let at = icons().position(|icon| icon == edit.icon).unwrap_or(0);
                let count = AgentProfileIcon::ALL.len() + 1;
                let step = if key.code == KeyCode::Left {
                    count - 1
                } else {
                    1
                };
                edit.icon = icons().nth((at + step) % count).flatten();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                edit.on = Field::Personality;
                self.settings_edit_line.clear();
            }
            _ if edit.on == Field::Personality || matches!(key.code, KeyCode::Char(_)) => {
                let width = picker_cells(usize::from(self.viewport.0)) - 2 * PICKER_SIDE;
                if self.settings_edit_line.press(key, Some(width)) {
                    edit.on = Field::Personality;
                }
            }
            _ => {}
        }
        self.editing_field = Some(Edit::Identity(edit));
        Ok(Vec::new())
    }
}
