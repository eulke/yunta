//! Every scope owns a YAML draft, a field cursor and a read-only preview.
//! Local edits are checked before changing the draft. A late server preview
//! can update effective labels for the matching generation, never the source.

use serde_json::{json, Value};
use yunta_domain::config::ConfigScope;
use yunta_domain::settings::{form, ConfigEdit, ConfigField, ConfigForm};

use super::{
    Effect, KeyCode, KeyEvent, KeyModifiers, ScopeConfigState, SettingsScope, TuiApp, UpdateOutcome,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct Fields {
    pub form: Option<ConfigForm>,
    pub cursor: usize,
    pub advanced: bool,
    pub generation: u64,
    pub error: Option<String>,
    pub preview_error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum Edit {
    Field(ConfigField),
    Name(&'static str),
    New { group: &'static str, name: String },
    Remove { path: Vec<String> },
}

impl Edit {
    pub fn prompt(&self) -> String {
        match self {
            Self::Name("runners") => "Runner name".into(),
            Self::Name("commands") => "Command name".into(),
            Self::Name(_) => "Dotted field path".into(),
            Self::New {
                group: "runners",
                name,
            } => format!("Provider for {name}"),
            Self::New {
                group: "commands",
                name,
            } => format!("Command for {name}"),
            Self::New { name, .. } => format!("JSON value for {name}"),
            Self::Remove { path } => format!("Remove {}? Enter confirms", path.join(".")),
            Self::Field(field) => field.label.clone(),
        }
    }
}

fn layer(scope: SettingsScope) -> Option<ConfigScope> {
    match scope {
        SettingsScope::Project => Some(ConfigScope::Project),
        SettingsScope::Person => Some(ConfigScope::Person),
        SettingsScope::Organization => None,
    }
}

impl ScopeConfigState {
    pub(super) fn rebuild_fields(&mut self, scope: SettingsScope) -> Option<Effect> {
        let draft = form(&self.source, layer(scope)?, &[], None);
        match draft {
            Ok(draft) => Some(self.set_form(scope, draft)),
            Err(error) => {
                self.fields.form = None;
                self.fields.error = Some(error);
                None
            }
        }
    }

    fn set_form(&mut self, scope: SettingsScope, mut draft: ConfigForm) -> Effect {
        let selected = self.fields.selected().map(|f| f.path.clone());
        add_named_fields(&mut draft);
        if let Some(index) = draft
            .fields
            .iter()
            .position(|f| Some(&f.path) == selected.as_ref())
        {
            self.fields.cursor = index;
        }
        self.fields.cursor = self.fields.cursor.min(draft.fields.len().saturating_sub(1));
        self.fields.form = Some(draft);
        self.fields.error = None;
        self.fields.preview_error = None;
        self.fields.generation = self.fields.generation.wrapping_add(1);
        Effect::PreviewSettings {
            scope,
            source: self.source.clone(),
            generation: self.fields.generation,
        }
    }
}

impl Fields {
    pub fn selected(&self) -> Option<&ConfigField> {
        self.form.as_ref()?.fields.get(self.cursor)
    }

    pub(super) fn resolve(&mut self, preview: ConfigForm) {
        if let Some(form) = self.form.as_mut() {
            for field in preview.fields {
                if let Some(local) = form.fields.iter_mut().find(|f| f.path == field.path) {
                    local.effective = field.effective;
                    if !field.description.trim().is_empty() {
                        local.description = field.description;
                    }
                }
            }
        }
    }
}

pub(crate) fn local_value<'a>(form: &'a ConfigForm, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(&form.values, |v, k| v.get(k))
}

pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        _ => value.to_string(),
    }
}

fn field(path: Vec<String>, section: &str, label: &str, kind: &str) -> ConfigField {
    let (kind, options) = match kind {
        "report" => ("select", vec!["none".to_owned(), "junit_xml".to_owned()]),
        "toggle" => ("toggle", vec!["false".to_owned(), "true".to_owned()]),
        _ => (kind, Vec::new()),
    };
    ConfigField {
        path,
        label: label.into(),
        section: section.into(),
        kind: kind.into(),
        description: String::new(),
        options,
        effective: None,
        rules: None,
    }
}

fn add_named_fields(form: &mut ConfigForm) {
    for item in &mut form.fields {
        if item.kind == "toggle" {
            item.options = vec!["false".to_owned(), "true".to_owned()];
        }
    }
    let mut extra = Vec::new();
    for group in ["runners", "commands"] {
        let Some(names) = form.values.get(group).and_then(Value::as_object) else {
            continue;
        };
        for (name, value) in names {
            let (title, items): (_, &[_]) = if group == "runners" {
                (
                    format!("Runner · {name}"),
                    &[
                        ("provider", "Provider", "text"),
                        ("model", "Model", "text"),
                        ("effort", "Effort", "text"),
                        ("fallback", "Fallback runners", "list"),
                    ],
                )
            } else {
                (
                    format!("Command · {name}"),
                    &[
                        ("cmd", "Command", "text"),
                        ("network", "Network", "list"),
                        ("secrets", "Secret names", "list"),
                        ("repeatable", "Repeatable", "toggle"),
                        ("flake_sensitive", "Flake sensitive", "toggle"),
                        ("report", "Report", "report"),
                        ("environment", "Environment", "text"),
                    ],
                )
            };
            for &(key, label, kind) in items {
                let mut path = vec![group.to_owned(), name.clone()];
                if key != "cmd" || !value.is_string() {
                    path.push(key.into());
                }
                extra.push(field(path, &title, label, kind));
            }
        }
    }
    let at = form
        .fields
        .iter()
        .take_while(|f| f.section == "General")
        .count();
    form.fields.splice(at..at, extra);
    fn visit(value: &Value, path: &mut Vec<String>, fields: &mut Vec<ConfigField>) {
        if path == &["version"] || fields.iter().any(|f| &f.path == path) {
            return;
        }
        if let Some(map) = value.as_object() {
            for (k, child) in map {
                path.push(k.clone());
                visit(child, path, fields);
                path.pop();
            }
        } else {
            let kind = match value {
                Value::Bool(_) => "toggle",
                Value::String(_) => "text",
                _ => "json",
            };
            fields.push(field(path.clone(), "Other settings", &path.join("."), kind));
        }
    }
    visit(&form.values, &mut Vec::new(), &mut form.fields);
}

fn typed_value(kind: &str, text: &str) -> Result<Value, String> {
    match kind {
        "number" => text
            .trim()
            .parse::<u64>()
            .map(Value::from)
            .map_err(|_| "Enter a whole number.".into()),
        "toggle" => text
            .parse::<bool>()
            .map(Value::from)
            .map_err(|_| "Choose true or false.".into()),
        "list" if text.trim_start().starts_with('[') => serde_json::from_str::<Vec<String>>(text)
            .map(Value::from)
            .map_err(|_| "Use a JSON array of strings, or a comma-separated list.".into()),
        "list" => Ok(Value::from(
            text.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>(),
        )),
        "json" => serde_json::from_str(text)
            .map_err(|_| "Enter a JSON value. Put text in double quotes.".into()),
        _ => Ok(Value::String(text.to_owned())),
    }
}

impl TuiApp {
    fn open_setting(&mut self, edit: Edit, text: String) {
        self.settings_edit_line.set(text);
        self.editing_settings = true;
        self.editing_field = Some(edit);
        self.config_state_mut(self.settings_scope).fields.error = None;
    }

    fn close_setting(&mut self) {
        self.editing_settings = false;
        self.editing_field = None;
        self.settings_edit_line.clear();
        self.config_state_mut(self.settings_scope).fields.error = None;
    }

    fn apply_setting(&mut self, edit: ConfigEdit) -> Result<Option<Effect>, String> {
        let scope = self.settings_scope;
        let layer = layer(scope).ok_or("Read-only settings.")?;
        let cfg = self.config_state_mut(scope);
        let mut focus = None;
        let edit = match edit {
            ConfigEdit::Set { path, value } => {
                focus = Some(path.clone());
                let shorthand_to_expand = match path.as_slice() {
                    [group, name, option] if group == "commands" => {
                        let parent = vec![group.clone(), name.clone()];
                        cfg.fields
                            .form
                            .as_ref()
                            .and_then(|form| local_value(form, &parent))
                            .and_then(Value::as_str)
                            .map(|cmd| (parent, cmd, option))
                    }
                    _ => None,
                };
                if let Some((parent, cmd, option)) = shorthand_to_expand {
                    ConfigEdit::Set {
                        path: parent,
                        value: json!({"cmd":cmd,(option):value}),
                    }
                } else {
                    ConfigEdit::Set { path, value }
                }
            }
            item => item,
        };
        let draft = form(&cfg.source, layer, &[edit], None)?;
        if draft.source == cfg.source {
            self.close_setting();
            self.notice = Some("No change.".into());
            return Ok(None);
        }
        cfg.source.clone_from(&draft.source);
        cfg.dirty = true;
        let effect = cfg.set_form(scope, draft);
        if let Some(index) = focus.and_then(|path| {
            cfg.fields
                .form
                .as_ref()?
                .fields
                .iter()
                .position(|f| f.path.starts_with(&path))
        }) {
            cfg.fields.cursor = index;
        }
        self.close_setting();
        self.notice = Some("Draft updated · w saves this layer.".into());
        Ok(Some(effect))
    }

    fn commit_setting(&mut self, edit: Edit) -> Result<Option<Effect>, String> {
        let text = self.settings_edit_line.as_str().to_owned();
        let action = match edit {
            Edit::Field(f) => {
                if !f.options.is_empty() && !f.options.contains(&text) {
                    return Err("Use ← → to select an option.".into());
                }
                ConfigEdit::Set {
                    path: f.path,
                    value: typed_value(&f.kind, &text)?,
                }
            }
            Edit::Name(group) => {
                let name = text.trim().to_owned();
                let path = if group.is_empty() {
                    name.split('.').map(str::to_owned).collect()
                } else {
                    vec![group.to_owned(), name.clone()]
                };
                if path.iter().any(|k| k.trim().is_empty())
                    || path.first().is_some_and(|k| k == "version")
                {
                    return Err("Choose a non-empty field name.".into());
                }
                if self
                    .config_state(self.settings_scope)
                    .fields
                    .form
                    .as_ref()
                    .and_then(|f| local_value(f, &path))
                    .is_some()
                {
                    return Err("Already in this layer. Edit the existing field.".into());
                }
                self.open_setting(Edit::New { group, name }, String::new());
                return Ok(None);
            }
            Edit::New { group, name } => {
                if text.trim().is_empty() {
                    return Err("Enter a value.".into());
                }
                match group {
                    "runners" => ConfigEdit::Set {
                        path: vec![group.into(), name],
                        value: json!({"provider":text.trim()}),
                    },
                    "commands" => ConfigEdit::Set {
                        path: vec![group.into(), name],
                        value: json!({"cmd":text}),
                    },
                    _ => ConfigEdit::Set {
                        path: name.split('.').map(str::to_owned).collect(),
                        value: typed_value("json", &text)?,
                    },
                }
            }
            Edit::Remove { path } => ConfigEdit::Unset { path },
        };
        self.apply_setting(action)
    }

    fn field_action(&mut self, key: KeyEvent) -> Result<Option<Effect>, String> {
        if let Some(edit) = self.editing_field.clone() {
            match key.code {
                KeyCode::Esc => self.close_setting(),
                KeyCode::Enter => return self.commit_setting(edit),
                _ if matches!(edit, Edit::Remove { .. }) => {}
                _ if matches!(&edit,Edit::Field(f) if !f.options.is_empty()) => {
                    let Edit::Field(f) = edit else {
                        return Ok(None);
                    };
                    let count = f.options.len();
                    let at = f
                        .options
                        .iter()
                        .position(|v| v == self.settings_edit_line.as_str());
                    let next = match key.code {
                        KeyCode::Right | KeyCode::Down | KeyCode::Tab | KeyCode::Char(' ') => {
                            at.map_or(0, |i| (i + 1) % count)
                        }
                        KeyCode::Left | KeyCode::Up | KeyCode::BackTab => {
                            at.map_or(count - 1, |i| (i + count - 1) % count)
                        }
                        _ => return Ok(None),
                    };
                    if let Some(value) = f.options.get(next) {
                        self.settings_edit_line.set(value.clone());
                    }
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.settings_edit_line.clear()
                }
                KeyCode::Backspace => self.settings_edit_line.backspace(),
                KeyCode::Left => self.settings_edit_line.move_left(),
                KeyCode::Right => self.settings_edit_line.move_right(),
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.settings_edit_line.insert_char(c)
                }
                _ => {}
            }
            return Ok(None);
        }
        let fields = &self.config_state(self.settings_scope).fields;
        let form = fields
            .form
            .as_ref()
            .ok_or("Open Advanced YAML to repair this layer.")?;
        let selected = fields.selected().ok_or("No field selected.")?.clone();
        let value = local_value(form, &selected.path);
        match key.code {
            KeyCode::Char('+') => self.open_setting(Edit::Name("runners"), String::new()),
            KeyCode::Char('c') => self.open_setting(Edit::Name("commands"), String::new()),
            KeyCode::Char('a') => self.open_setting(Edit::Name(""), String::new()),
            KeyCode::Char('x') => {
                if value.is_none() {
                    return Err("There is no local override.".into());
                }
                let path = selected.path;
                let group = match path.as_slice() {
                    [g, n] if g == "commands" => Some(vec![g.clone(), n.clone()]),
                    [g, n, k]
                        if (g == "commands" && k == "cmd")
                            || (g == "runners" && k == "provider") =>
                    {
                        Some(vec![g.clone(), n.clone()])
                    }
                    _ => None,
                };
                if let Some(path) = group {
                    self.open_setting(Edit::Remove { path }, String::new());
                } else {
                    return self.apply_setting(ConfigEdit::Unset { path });
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let text = value
                    .map(value_text)
                    .or_else(|| {
                        selected
                            .effective
                            .as_ref()
                            .filter(|v| selected.options.contains(v))
                            .cloned()
                    })
                    .unwrap_or_default();
                if selected.kind == "toggle" && (text == "true" || text == "false") {
                    return self.apply_setting(ConfigEdit::Set {
                        path: selected.path,
                        value: json!(text != "true"),
                    });
                }
                let text = if !selected.options.is_empty() && !selected.options.contains(&text) {
                    selected.options.first().cloned().unwrap_or_default()
                } else {
                    text
                };
                self.open_setting(Edit::Field(selected), text);
            }
            _ => {}
        }
        Ok(None)
    }

    pub(super) fn settings_field_key(&mut self, key: KeyEvent) -> Option<UpdateOutcome> {
        let scope = self.settings_scope;
        let fields = &self.config_state(scope).fields;
        let editing = self.editing_field.is_some();
        let idle = || Some(UpdateOutcome::handled(Vec::new()));
        if scope == SettingsScope::Organization
            || fields.form.is_none()
            || (self.editing_settings && !editing)
        {
            return None;
        }
        if !editing {
            if key.code == KeyCode::Char('y') {
                self.config_state_mut(scope).fields.advanced = !fields.advanced;
                self.settings_scroll = 0;
                return idle();
            }
            if fields.advanced {
                return None;
            }
            let cursor = fields.cursor;
            let total = fields.form.as_ref()?.fields.len();
            let half = usize::from((self.viewport.1 / 2).max(4));
            let next = match key.code {
                KeyCode::Down | KeyCode::Char('j') => Some(cursor + 1),
                KeyCode::Up | KeyCode::Char('k') => Some(cursor.saturating_sub(1)),
                KeyCode::PageDown => Some(cursor + half),
                KeyCode::PageUp => Some(cursor.saturating_sub(half)),
                KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    Some(cursor + half)
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    Some(cursor.saturating_sub(half))
                }
                KeyCode::Home | KeyCode::Char('g') => Some(0),
                KeyCode::End | KeyCode::Char('G') => Some(total.saturating_sub(1)),
                KeyCode::Enter | KeyCode::Char(' ' | 'x' | '+' | 'c' | 'a') => None,
                _ => return None,
            };
            if let Some(next) = next {
                let fields = &mut self.config_state_mut(scope).fields;
                fields.cursor = next.min(total.saturating_sub(1));
                fields.error = None;
                return idle();
            }
        }
        if !self.is_admin() || self.config_state(scope).saving || !self.config_state(scope).loaded {
            self.close_setting();
            self.notice = Some(
                if self.is_admin() {
                    "Wait for the save to finish."
                } else {
                    "Admin access is required to edit settings."
                }
                .into(),
            );
            return idle();
        }
        match self.field_action(key) {
            Ok(effect) => Some(UpdateOutcome::handled(effect.into_iter().collect())),
            Err(error) => {
                self.config_state_mut(scope).fields.error = Some(error);
                idle()
            }
        }
    }
}
