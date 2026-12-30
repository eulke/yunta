//! Pickers read the current preview on every keystroke. A reference list owns
//! its rows until Enter applies the whole sequence as one edit.
//! Before the first search word, the results jump to sections in the same field list.

use super::agent_profiles::AgentProfileLine;
use super::*;
use crate::settings::{field_choices, readable, Choices};
use yunta_domain::id::{CommandName, SecretName};
use yunta_render::settings_navigation::{section, sections};

pub(crate) struct Menu {
    pub rows: Vec<Row>,
    pub hint: String,
    /// The value in force stays marked as the cursor moves.
    pub picked: Option<usize>,
}

pub(crate) struct Row {
    pub label: String,
    pub action: Selection,
}

pub(crate) enum Selection {
    Focus(usize),
    Choose(String),
    Blocked { value: String, reason: String },
}

impl Menu {
    pub fn cursor(&self, edit: &Edit) -> usize {
        match edit {
            Edit::Search(at) => Some(*at),
            Edit::Pick { at, .. } => at.or(self.picked),
            Edit::Order { adding, .. } => *adding,
            _ => None,
        }
        .unwrap_or_default()
    }
}

impl Edit {
    pub(super) fn select(&mut self, index: usize) {
        match self {
            Self::Search(at) => *at = index,
            Self::Pick { at, .. } => *at = Some(index),
            Self::Order {
                adding: Some(at), ..
            } => *at = index,
            _ => {}
        }
    }

    pub fn command(&self) -> bool {
        matches!(
            self,
            Self::New {
                group: "commands",
                ..
            }
        ) || matches!(self, Self::Field(f) if f.kind=="command")
    }
}

fn section_results(form: &ConfigForm, selected: usize) -> Menu {
    let headings = form.fields.iter().map(|field| field.section.as_str());
    let choices = sections(headings);
    let hint = format!(
        "Choose a section ({}/{}) or type to find a field.",
        selected + 1,
        choices.len()
    );
    let rows = choices
        .into_iter()
        .map(|(name, at)| Row {
            label: name.to_owned(),
            action: Selection::Focus(at),
        })
        .collect();
    Menu {
        rows,
        hint,
        picked: None,
    }
}

fn field_results(fields: &Fields, form: &ConfigForm, query: &str) -> Menu {
    let terms = query.split_whitespace().collect::<Vec<_>>();
    let mut rows = Vec::new();
    let agent_profiles = fields.agent_profiles.settings.agent_profiles();
    for (at, field) in form.fields.iter().enumerate() {
        let path = field.path.join(".");
        let mut label = full_label(field);
        // Search only visible values. Keep agent profile instructions, command bodies and credentials out.
        let value = match (agent_profile_line(field), &field.leeway) {
            (Some(AgentProfileLine::AgentProfile(agent_profile)), _) => {
                let Some(row) = agent_profiles
                    .iter()
                    .find(|row| row.agent_profile == agent_profile)
                else {
                    continue;
                };
                label = crate::theme::with_agent_profile_icon(&label, row.icon);
                let model = row
                    .model
                    .as_ref()
                    .map(|model| format!("{} {}", model.provider, model.label));
                [model, row.fallbacks.clone()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            (_, Some(leeway)) => {
                let names = leeway.options.iter().map(|way| way.name.as_str());
                names.collect::<Vec<_>>().join(" ")
            }
            _ => String::new(),
        };
        let task = section(&field.section);
        let text = format!("{task} {} {label} {path} {value}", field.section).to_lowercase();
        if terms.iter().all(|word| text.contains(word)) {
            rows.push(Row {
                label: format!("{label} · {path}"),
                action: Selection::Focus(at),
            });
        }
    }
    Menu {
        rows,
        hint: "Search labels, paths and profile values.".into(),
        picked: None,
    }
}

pub(super) fn ordered(path: &[String]) -> bool {
    matches!(path,[g,_,k] if g=="commands" && k=="secrets") || path == ["guards"]
}

impl TuiApp {
    pub(crate) fn settings_menu(&self, edit: &Edit) -> Option<Menu> {
        let fields = &self.config_state(self.settings_scope).fields;
        let form = fields.form.as_ref()?;
        let text = self.settings_edit_line.as_str().trim();
        let query = text.to_lowercase();
        let (field, existing) = match edit {
            Edit::Search(at) if query.is_empty() => return Some(section_results(form, *at)),
            Edit::Search(_) => return Some(field_results(fields, form, &query)),
            Edit::Pick { field, .. } => (field, &[][..]),
            Edit::Order {
                field,
                items,
                adding: Some(_),
                ..
            } => (field, items.as_slice()),
            _ => return None,
        };
        let current = form
            .fields
            .iter()
            .find(|f| f.path == field.path)
            .unwrap_or(field);
        let choices = field_choices(form, &field.path, &[])?;
        let mut rows = Vec::new();
        if existing.iter().any(|item| item == text) {
            return Some(Menu {
                rows,
                hint: "Choose a different name. Duplicates are excluded.".into(),
                picked: None,
            });
        }
        for value in &choices.values {
            if existing.contains(value) {
                continue;
            }
            let mut label = readable(current, value);
            if let Some(detail) = choices.details.get(value) {
                label.push_str(&format!(" · {detail}"));
            }
            if !label.to_lowercase().contains(&query) && !value.to_lowercase().contains(&query) {
                continue;
            }
            let action = if let Some(reason) = Choices::blocked(current, value) {
                label = format!("Blocked · {label}");
                Selection::Blocked {
                    value: value.clone(),
                    reason: reason.into(),
                }
            } else {
                Selection::Choose(value.clone())
            };
            if value == text {
                rows.insert(0, Row { label, action });
            } else {
                rows.push(Row { label, action });
            }
        }
        if !choices.closed && query.is_empty() && matches!(edit, Edit::Pick { .. }) {
            if let Some(value) = local_value(form, &field.path)
                .and_then(Value::as_str)
                .filter(|s| !choices.values.iter().any(|v| v == s))
            {
                rows.push(Row {
                    label: format!("{value} · Current entry"),
                    action: Selection::Choose(value.into()),
                });
            }
        }
        if !choices.closed && !text.is_empty() && !choices.values.iter().any(|v| v == text) {
            let note = match field.path.as_slice() {
                [g, _, k] if g == "commands" && k == "secrets" => "Manual name",
                _ if form.catalog.is_some() => "Unresolved",
                _ => "Manual entry",
            };
            rows.push(Row {
                label: format!("{text} · {note}"),
                action: Selection::Choose(text.into()),
            });
        }
        let picked = if matches!(edit, Edit::Pick { .. }) {
            let selected = local_value(form, &current.path).map(value_text);
            let selected = selected.as_deref().or_else(|| resolved(current));
            rows.iter().position(|row| match &row.action {
                Selection::Choose(value) | Selection::Blocked { value, .. } => {
                    Some(value.as_str()) == selected
                }
                Selection::Focus(_) => false,
            })
        } else {
            None
        };
        Some(Menu {
            rows,
            hint: choices.hint,
            picked,
        })
    }

    pub(super) fn order_key(&mut self, key: KeyEvent, mut edit: Edit) -> Edited {
        let Edit::Order {
            field,
            items,
            at,
            adding,
        } = &mut edit
        else {
            return Ok(Vec::new());
        };
        match key.code {
            KeyCode::Esc => {
                self.close_setting();
                return Ok(Vec::new());
            }
            KeyCode::Enter => {
                if items.is_empty()
                    && self
                        .config_state(self.settings_scope)
                        .fields
                        .form
                        .as_ref()
                        .and_then(|f| local_value(f, &field.path))
                        .is_none()
                {
                    self.close_setting();
                    return Ok(Vec::new());
                }
                if items
                    .iter()
                    .enumerate()
                    .any(|(i, v)| items.iter().take(i).any(|s| s == v))
                {
                    return Err("Remove duplicates before applying.".into());
                }
                return self.apply_setting(ConfigEdit::Set {
                    path: field.path.clone(),
                    value: json!(items),
                });
            }
            KeyCode::Char('+') => {
                *adding = Some(0);
                self.settings_edit_line.clear();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *at = (*at + 1).min(items.len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => *at = at.saturating_sub(1),
            KeyCode::Left if *at > 0 => {
                items.swap(*at, *at - 1);
                *at -= 1;
            }
            KeyCode::Right if *at + 1 < items.len() => {
                items.swap(*at, *at + 1);
                *at += 1;
            }
            KeyCode::Char('x') | KeyCode::Delete if *at < items.len() => {
                items.remove(*at);
                *at = (*at).min(items.len().saturating_sub(1));
            }
            _ => {}
        }
        self.editing_field = Some(edit);
        Ok(Vec::new())
    }

    pub(super) fn choose(&mut self, mut edit: Edit) -> Edited {
        let missing = "No matches. Change the search or choose another entry.";
        let menu = self.settings_menu(&edit).ok_or(missing)?;
        let at = menu.cursor(&edit);
        let row = menu.rows.into_iter().nth(at).ok_or(missing)?;
        match row.action {
            Selection::Focus(index) => {
                self.close_setting();
                self.config_state_mut(self.settings_scope).fields.cursor = index;
                Ok(Vec::new())
            }
            Selection::Blocked { reason, .. } => Err(reason),
            Selection::Choose(_) if Some(at) == menu.picked => {
                self.close_setting();
                Ok(Vec::new())
            }
            Selection::Choose(value) => match &mut edit {
                Edit::Order {
                    field,
                    items,
                    at,
                    adding,
                } => {
                    match field.path.as_slice() {
                        [g, _, k] if g == "commands" && k == "secrets" => {
                            SecretName::parse(&value)
                                .map_err(|_| "Use a secret name such as CI_TOKEN.")?;
                        }
                        _ => {
                            CommandName::parse(&value)
                                .map_err(|_| "Use a command name such as check.")?;
                        }
                    }
                    *at = items.len();
                    items.push(value);
                    *adding = None;
                    self.open_setting(edit, String::new());
                    Ok(Vec::new())
                }
                Edit::Pick { field, .. } => {
                    let value = typed_value(field, &value)?;
                    self.apply_setting(ConfigEdit::Set {
                        path: field.path.clone(),
                        value,
                    })
                }
                _ => Ok(Vec::new()),
            },
        }
    }
}
