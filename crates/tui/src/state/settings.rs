//! Every scope owns a YAML draft, a field cursor and a read-only preview.
//! Local edits are checked before changing the draft. A late server preview
//! can update effective labels for the matching generation, never the source.

mod controls;
#[cfg(test)]
mod tests;
mod values;

pub(crate) use crate::settings::local_value;
use crate::settings::{field_choices, Choices};
use controls::ordered;
pub(crate) use controls::Selection;
use values::{cycle_unit, json_value, typed_value};
use yunta_domain::id::{CommandName, RunnerName};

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
    Field(Box<ConfigField>),
    Search(usize),
    Pick {
        field: Box<ConfigField>,
        at: usize,
    },
    Order {
        field: Box<ConfigField>,
        items: Vec<String>,
        at: usize,
        adding: Option<usize>,
    },
    Switch {
        name: String,
        provider: String,
    },
    Name(&'static str),
    New {
        group: &'static str,
        name: String,
    },
    Remove {
        path: Vec<String>,
    },
}

impl Edit {
    pub fn prompt(&self) -> String {
        match self {
            Self::Name("runners") => "Runner name".into(),
            Self::Name("commands") => "Command name".into(),
            Self::Name(_) => "Dotted field path".into(),
            Self::Search(_) => "Find a setting".into(),
            Self::Pick { field, .. } => field.label.clone(),
            Self::Order { field, adding, .. } => {
                if adding.is_some() {
                    format!("Add · {}", field.label)
                } else {
                    field.label.clone()
                }
            }
            Self::Switch { name, provider } => format!("Use {provider} for {name}?"),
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
            form.catalog = preview.catalog;
            for field in preview.fields {
                if let Some(local) = form.fields.iter_mut().find(|f| f.path == field.path) {
                    local.effective = field.effective;
                    local.rules = field.rules;
                    if local.kind != "toggle" {
                        local.options = field.options;
                    }
                    if !field.description.trim().is_empty() {
                        local.description = field.description;
                    }
                }
            }
        }
    }
}

pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        _ => value.to_string(),
    }
}

fn field(path: Vec<String>, section: &str, label: &str, kind: &str) -> ConfigField {
    ConfigField {
        path,
        label: label.into(),
        section: section.into(),
        kind: kind.into(),
        description: String::new(),
        options: Vec::new(),
        effective: None,
        rules: None,
    }
}

fn add_named_fields(form: &mut ConfigForm) {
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
                        ("effort", "Reasoning effort", "text"),
                        ("fallback", "Fallback runners", "list"),
                    ],
                )
            } else {
                (
                    format!("Command · {name}"),
                    &[
                        ("cmd", "Command", "command"),
                        ("network", "Network", "list"),
                        ("secrets", "Secret names", "list"),
                        ("repeatable", "Repeatable", "toggle"),
                        ("flake_sensitive", "Flake sensitive", "toggle"),
                        ("report", "Report", "select"),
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
    if let Some(providers) = form.values.get("providers").and_then(Value::as_object) {
        for (name, provider) in providers {
            if provider.get("gateway").is_some_and(Value::is_object) {
                extra.push(field(
                    vec![
                        "providers".into(),
                        name.clone(),
                        "gateway".into(),
                        "access".into(),
                    ],
                    &format!("Provider · {name}"),
                    "Gateway access",
                    "select",
                ));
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

impl TuiApp {
    pub(super) fn paste_setting(&mut self, raw: &str) {
        if let Some(edit) = &mut self.editing_field {
            if edit.command() {
                if !self.settings_edit_line.insert_command(raw) {
                    self.config_state_mut(self.settings_scope).fields.error =
                        Some("Paste contains unsafe terminal controls. Nothing inserted.".into());
                }
                return;
            }
            if matches!(
                edit,
                Edit::Order { adding: None, .. } | Edit::Switch { .. } | Edit::Remove { .. }
            ) {
                return;
            }
            edit.select(0);
        }
        self.settings_edit_line.insert_paste(raw);
    }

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
                if let Some(form) = &cfg.fields.form {
                    let option = value_text(&value);
                    if let Some(reason) = form
                        .fields
                        .iter()
                        .find(|f| f.path == path)
                        .and_then(|f| Choices::blocked(f, &option))
                    {
                        return Err(reason.into());
                    }
                    if matches!(path.as_slice(), [g, _, k] if g == "runners" && k == "effort")
                        && field_choices(form, &path, &[]).is_some_and(|c| {
                            c.closed
                                && !c
                                    .values
                                    .iter()
                                    .any(|v| v.eq_ignore_ascii_case(option.trim()))
                        })
                    {
                        return Err("Choose an available effort or reset the override.".into());
                    }
                }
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
        self.keep_draft(draft, focus)
    }

    fn keep_draft(
        &mut self,
        draft: ConfigForm,
        focus: Option<Vec<String>>,
    ) -> Result<Option<Effect>, String> {
        let scope = self.settings_scope;
        let cfg = self.config_state_mut(scope);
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

    fn switch_provider(
        &mut self,
        name: String,
        provider: String,
        reset: bool,
    ) -> Result<Option<Effect>, String> {
        let scope = self.settings_scope;
        let cfg = self.config_state(scope);
        let path = |key: &str| vec!["runners".to_string(), name.clone(), key.to_string()];
        let mut edits = Vec::new();
        if reset {
            for key in ["model", "effort"] {
                edits.push(ConfigEdit::Unset { path: path(key) });
            }
        } else if let Some(form) = &cfg.fields.form {
            let binding = form
                .catalog
                .as_ref()
                .and_then(|c| c.providers.iter().find(|p| p.id == provider));
            if let (Some(p), Some(effort)) = (
                binding,
                local_value(form, &path("effort")).and_then(Value::as_str),
            ) {
                if p.cli.is_some()
                    && !p
                        .efforts
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case(effort.trim()))
                {
                    return Err(
                        "Unsupported effort. Reset both with x, or Esc to edit them first.".into(),
                    );
                }
            }
        }
        edits.push(ConfigEdit::Set {
            path: path("provider"),
            value: json!(provider),
        });
        let draft = form(
            &cfg.source,
            layer(scope).ok_or("Read-only settings.")?,
            &edits,
            None,
        )?;
        self.keep_draft(draft, Some(path("model")))
    }

    fn commit_setting(&mut self, edit: Edit) -> Result<Option<Effect>, String> {
        let text = self.settings_edit_line.as_str().to_owned();
        let action = match edit {
            Edit::Search(_) | Edit::Pick { .. } | Edit::Order { .. } => return self.choose(edit),
            Edit::Switch { name, provider } => return self.switch_provider(name, provider, false),
            Edit::Field(f) => {
                let current = self
                    .config_state(self.settings_scope)
                    .fields
                    .selected()
                    .filter(|s| s.path == f.path)
                    .unwrap_or(&f);
                let value = typed_value(current, &text)?;
                ConfigEdit::Set {
                    path: f.path,
                    value,
                }
            }
            Edit::Name(group) => {
                let name = text.trim().to_owned();
                match group {
                    "runners" => {
                        RunnerName::parse(&name)
                            .map_err(|_| "Use a runner name such as code-review.")?;
                    }
                    "commands" => {
                        CommandName::parse(&name)
                            .map_err(|_| "Use a command name such as cargo-test.")?;
                    }
                    _ => {}
                }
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
                if group == "runners" {
                    let field = field(
                        vec![group.into(), name.clone(), "provider".into()],
                        "Runners",
                        &format!("Provider for {name}"),
                        "text",
                    );
                    self.open_setting(
                        Edit::Pick {
                            field: Box::new(field),
                            at: 0,
                        },
                        String::new(),
                    );
                } else {
                    self.open_setting(Edit::New { group, name }, String::new());
                }
                return Ok(None);
            }
            Edit::New { group, name } => {
                if text.trim().is_empty() {
                    return Err("Enter a value.".into());
                }
                match group {
                    "commands" => ConfigEdit::Set {
                        path: vec![group.into(), name],
                        value: json!({"cmd":text}),
                    },
                    _ => ConfigEdit::Set {
                        path: name.split('.').map(str::to_owned).collect(),
                        value: json_value(&text)?,
                    },
                }
            }
            Edit::Remove { path } => ConfigEdit::Unset { path },
        };
        self.apply_setting(action)
    }

    fn start_field(&self, form: &ConfigForm, field: ConfigField) -> Result<(Edit, String), String> {
        let value = local_value(form, &field.path);
        if ordered(&field.path) {
            let items = value
                .map(|v| serde_json::from_value::<Vec<String>>(v.clone()))
                .transpose()
                .map_err(|_| "Review the list in Advanced YAML.")?
                .unwrap_or_default();
            let order = Edit::Order {
                field: Box::new(field),
                items,
                at: 0,
                adding: None,
            };
            return Ok((order, String::new()));
        }
        let text = value.map(value_text).unwrap_or_default();
        let reference = matches!(field.path.as_slice(), [g, _, k]
            if (g == "runners" && k == "provider") || (g == "commands" && k == "environment"));
        let choices = field_choices(form, &field.path, &self.provider_models);
        if let Some(choices) = choices.filter(|c| c.closed || !c.values.is_empty() || reference) {
            let current = value.map(|_| text.as_str()).or(field.effective.as_deref());
            let custom = !choices.closed && !text.is_empty();
            let at = choices
                .values
                .iter()
                .position(|v| Some(v.as_str()) == current)
                .unwrap_or(if custom { choices.values.len() } else { 0 });
            return Ok((
                Edit::Pick {
                    field: Box::new(field),
                    at,
                },
                String::new(),
            ));
        }
        Ok((Edit::Field(Box::new(field)), text))
    }

    fn field_action(&mut self, key: KeyEvent) -> Result<Option<Effect>, String> {
        if let Some(mut edit) = self.editing_field.clone() {
            self.config_state_mut(self.settings_scope).fields.error = None;
            if matches!(edit, Edit::Order { adding: None, .. }) {
                return self.order_key(key, edit);
            }
            let menu = edit.menu_cursor();
            match key.code {
                KeyCode::Esc => {
                    if let Edit::Order { adding, .. } = &mut edit {
                        *adding = None;
                        self.open_setting(edit, String::new());
                    } else {
                        self.close_setting();
                    }
                }
                KeyCode::Enter => return self.commit_setting(edit),
                KeyCode::Char('x') if matches!(edit, Edit::Switch { .. }) => {
                    if let Edit::Switch { name, provider } = edit {
                        return self.switch_provider(name, provider, true);
                    }
                }
                _ if matches!(edit, Edit::Remove { .. } | Edit::Switch { .. }) => {}
                KeyCode::Up
                | KeyCode::Down
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Tab
                | KeyCode::BackTab
                    if menu.is_some() =>
                {
                    let count = self.settings_menu(&edit).map_or(0, |m| m.rows.len());
                    if count != 0 {
                        let at = menu.unwrap_or_default();
                        let backwards =
                            matches!(key.code, KeyCode::Up | KeyCode::Left | KeyCode::BackTab);
                        edit.select((at + if backwards { count - 1 } else { 1 }) % count);
                        self.editing_field = Some(edit);
                    }
                }
                KeyCode::Tab => {
                    if let Edit::Field(f) = edit {
                        self.settings_edit_line
                            .set(cycle_unit(&f, self.settings_edit_line.as_str())?);
                    }
                }
                KeyCode::Char('n')
                    if key.modifiers.contains(KeyModifiers::CONTROL) && edit.command() =>
                {
                    self.settings_edit_line.insert_command("\n");
                }
                KeyCode::Left => self.settings_edit_line.move_left(),
                KeyCode::Right => self.settings_edit_line.move_right(),
                _ => {
                    match key.code {
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            self.settings_edit_line.clear()
                        }
                        KeyCode::Backspace => self.settings_edit_line.backspace(),
                        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                            self.settings_edit_line.insert_char(c)
                        }
                        _ => return Ok(None),
                    }
                    edit.select(0);
                    self.editing_field = Some(edit);
                }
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
                if selected.kind == "toggle"
                    && value.is_some_and(Value::is_boolean)
                    && selected.rules.as_ref().is_none_or(|r| {
                        r.blocked.is_empty()
                            && (r.inherited.is_none() || key.code == KeyCode::Char(' '))
                    })
                {
                    return self.apply_setting(ConfigEdit::Set {
                        path: selected.path,
                        value: json!(value.and_then(Value::as_bool) != Some(true)),
                    });
                }
                let (edit, text) = self.start_field(form, selected)?;
                self.open_setting(edit, text);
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
            if key.code == KeyCode::Char('/') {
                self.open_setting(Edit::Search(0), String::new());
                return idle();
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
        if !matches!(self.editing_field, Some(Edit::Search(_)))
            && (!self.is_admin()
                || self.config_state(scope).saving
                || !self.config_state(scope).loaded)
        {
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
