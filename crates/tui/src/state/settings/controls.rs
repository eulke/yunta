//! Pickers read the current preview on every keystroke. A reference list owns
//! its rows until Enter applies the whole sequence as one edit.

use super::*;
use crate::settings::{field_choices, readable, Choices};
use yunta_domain::id::{CommandName, RunnerName, SecretName};

pub(crate) struct Menu {
    pub rows: Vec<Row>,
    pub hint: String,
}

pub(crate) struct Row {
    pub label: String,
    pub action: Selection,
}

pub(crate) enum Selection {
    Focus(usize),
    Choose(String),
    Blocked(String),
    Reset,
}

impl Edit {
    pub fn menu_cursor(&self) -> Option<usize> {
        match self {
            Self::Search(at) | Self::Pick { at, .. } => Some(*at),
            Self::Order { adding, .. } => *adding,
            _ => None,
        }
    }

    pub(super) fn select(&mut self, index: usize) {
        match self {
            Self::Search(at) | Self::Pick { at, .. } => *at = index,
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

fn field_results(form: &ConfigForm, query: &str) -> Menu {
    let terms = query.split_whitespace().collect::<Vec<_>>();
    let mut rows = Vec::new();
    for (at, field) in form.fields.iter().enumerate() {
        let path = field.path.join(".");
        // Search only public runner attributes, never command bodies or credentials.
        let value = match field.path.as_slice() {
            [group, _, _] if group == "runners" => local_value(form, &field.path)
                .map(value_text)
                .unwrap_or_default(),
            _ => String::new(),
        };
        let text = format!("{} {} {path} {value}", field.section, field.label).to_lowercase();
        if terms.iter().all(|word| text.contains(word)) {
            rows.push(Row {
                label: format!("{} · {path}", field.label),
                action: Selection::Focus(at),
            });
        }
    }
    Menu {
        rows,
        hint: "Search labels, paths and runner values.".into(),
    }
}

fn is_self(path: &[String], target: &str) -> bool {
    matches!(path,[g,name,k] if g=="runners" && k=="fallback" && name==target)
}

pub(super) fn ordered(path: &[String]) -> bool {
    matches!(path,[g,_,k] if (g=="runners" && k=="fallback") || (g=="commands" && k=="secrets"))
        || path == ["guards"]
}

impl TuiApp {
    pub(crate) fn settings_menu(&self, edit: &Edit) -> Option<Menu> {
        let form = self
            .config_state(self.settings_scope)
            .fields
            .form
            .as_ref()?;
        let text = self.settings_edit_line.as_str().trim();
        let query = text.to_lowercase();
        let (field, existing) = match edit {
            Edit::Search(_) => return Some(field_results(form, &query)),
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
        let choices = field_choices(form, &field.path, &self.provider_models)?;
        let mut rows = Vec::new();
        if is_self(&field.path, text) || existing.iter().any(|item| item == text) {
            return Some(Menu {
                rows,
                hint: "Choose a different name. Self and duplicates are excluded.".into(),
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
                Selection::Blocked(reason.into())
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
                [g, _, k] if g == "runners" && k == "model" => "Custom ID",
                [g, _, k] if g == "commands" && k == "secrets" => "Manual name",
                _ if form.catalog.is_some() => "Unresolved",
                _ => "Manual entry",
            };
            rows.push(Row {
                label: format!("{text} · {note}"),
                action: Selection::Choose(text.into()),
            });
        }
        if query.is_empty()
            && matches!(edit, Edit::Pick { .. })
            && !matches!(field.path.as_slice(), [g, _, k] if (g == "runners" && matches!(k.as_str(),"provider"|"model")) || (g == "providers" && k=="cli"))
        {
            let inherited = current.rules.as_ref().and_then(|r| r.inherited.as_deref());
            let label = inherited.map_or_else(
                || "Use default".into(),
                |v| format!("Inherit · {}", readable(current, v)),
            );
            rows.push(Row {
                label,
                action: Selection::Reset,
            });
        }
        Some(Menu {
            rows,
            hint: choices.hint,
        })
    }

    pub(super) fn order_key(
        &mut self,
        key: KeyEvent,
        mut edit: Edit,
    ) -> Result<Option<Effect>, String> {
        let Edit::Order {
            field,
            items,
            at,
            adding,
        } = &mut edit
        else {
            return Ok(None);
        };
        match key.code {
            KeyCode::Esc => {
                self.close_setting();
                return Ok(None);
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
                    return Ok(None);
                }
                if items
                    .iter()
                    .enumerate()
                    .any(|(i, v)| is_self(&field.path, v) || items.iter().take(i).any(|s| s == v))
                {
                    return Err("Remove self references and duplicates before applying.".into());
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
        Ok(None)
    }

    pub(super) fn choose(&mut self, mut edit: Edit) -> Result<Option<Effect>, String> {
        let at = edit.menu_cursor().unwrap_or_default();
        let row = self
            .settings_menu(&edit)
            .and_then(|m| m.rows.into_iter().nth(at))
            .ok_or("No matches. Change the search or choose another entry.")?;
        match row.action {
            Selection::Focus(index) => {
                self.close_setting();
                self.config_state_mut(self.settings_scope).fields.cursor = index;
                Ok(None)
            }
            Selection::Blocked(reason) => Err(reason),
            Selection::Reset => {
                let Edit::Pick { field, .. } = edit else {
                    return Ok(None);
                };
                self.apply_setting(ConfigEdit::Unset { path: field.path })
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
                        [g, _, _] if g == "runners" => {
                            RunnerName::parse(&value)
                                .map_err(|_| "Use a runner name or provider ID such as review.")?;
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
                    Ok(None)
                }
                Edit::Pick { field, .. } => {
                    if let Some(name) = self.provider_change(&field.path, &value) {
                        self.open_setting(
                            Edit::Switch {
                                name,
                                provider: value,
                            },
                            String::new(),
                        );
                        return Ok(None);
                    }
                    let value = typed_value(field, &value)?;
                    self.apply_setting(ConfigEdit::Set {
                        path: field.path.clone(),
                        value,
                    })
                }
                _ => Ok(None),
            },
        }
    }

    fn provider_change(&self, path: &[String], value: &str) -> Option<String> {
        let [group, name, key] = path else {
            return None;
        };
        if group != "runners" || key != "provider" {
            return None;
        }
        let form = self
            .config_state(self.settings_scope)
            .fields
            .form
            .as_ref()?;
        let runner = form.values.get(group)?.get(name)?;
        (runner.get(key).and_then(Value::as_str) != Some(value)
            && (runner.get("model").is_some() || runner.get("effort").is_some()))
        .then(|| name.clone())
    }
}
