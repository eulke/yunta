//! Every scope owns a YAML draft, a field cursor and a read-only preview.
//! Local edits are checked before changing the draft. A late server preview
//! can update effective labels for the matching generation, never the source.
//!
//! The agent profiles of a layer have lines among its fields and rules of their own: [`agent_profiles`]. So does
//! what a step does outside its plan, in [`leeway`].

pub(crate) mod agent_profiles;
mod controls;
pub(crate) mod delivery;
pub(crate) mod fallbacks;
pub(crate) mod identity;
pub(crate) mod leeway;
pub(crate) mod owners;
#[cfg(test)]
mod tests;
mod values;

pub(crate) use crate::settings::local_value;
use crate::settings::{field_choices, full_label, Choices};
use agent_profiles::{agent_profile_line, AGENT_PROFILES};
use controls::ordered;
pub(crate) use controls::Selection;
use values::{cycle_unit, json_value, typed_price, typed_value};
use yunta_domain::id::{AgentName, CommandName};
use yunta_render::role_assignments;

use std::ops::Range;

use serde_json::{json, Value};
use yunta_domain::config::{CommandReportFormat, ConfigScope, GatewayAccess};
use yunta_domain::settings::{form, ConfigEdit, ConfigField, ConfigForm};
use yunta_render::agent_profile_settings::AgentProfilesAction;

use super::{
    Effect, KeyCode, KeyEvent, KeyModifiers, ScopeConfigState, SettingsScope, TuiApp, UpdateOutcome,
};

/// What to send after a key, or why the key did nothing.
type Edited = Result<Vec<Effect>, String>;

#[derive(Clone, Debug, Default)]
pub(crate) struct Fields {
    pub agent_profiles: agent_profiles::AgentProfiles,
    leeway: leeway::LeewayDraft,
    pub form: Option<ConfigForm>,
    pub cursor: usize,
    pub advanced: bool,
    focus_agent_profiles: bool,
    pub generation: u64,
    pub error: Option<String>,
    pub preview_error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum Edit {
    Field(Box<ConfigField>),
    Identity(identity::Identity),
    /// What a step does outside its plan.
    Leeway(leeway::LeewayKeys),
    Search(usize),
    Pick {
        field: Box<ConfigField>,
        /// Until a key moves it, the cursor follows the preview.
        at: Option<usize>,
    },
    Order {
        field: Box<ConfigField>,
        items: Vec<String>,
        at: usize,
        adding: Option<usize>,
    },
    Name(&'static str),
    New {
        group: &'static str,
        name: String,
    },
    Remove {
        path: Vec<String>,
        /// What else asks for it.
        says: Option<String>,
    },
}

impl Edit {
    pub fn prompt(&self) -> String {
        match self {
            Self::Name(AGENT_PROFILES) => "Profile name".into(),
            Self::Name(role_assignments::KEY) => "Workflow role".into(),
            Self::Name("commands") => "Command name".into(),
            Self::Name(PRICES) => "Model to price, by its ID".into(),
            Self::Name(_) => "Dotted field path".into(),
            Self::Search(_) => "Find a setting".into(),
            // Its control says its own title.
            Self::Leeway(_) | Self::Identity(_) => String::new(),
            Self::Pick { field, .. } => field.label.clone(),
            Self::Order { field, adding, .. } => {
                if adding.is_some() {
                    format!("Add · {}", field.label)
                } else {
                    field.label.clone()
                }
            }
            Self::New {
                group: "commands",
                name,
            } => format!("Command for {name}"),
            Self::New {
                group: PRICES,
                name,
            } => format!("Input and output of {name}, in dollars for a million tokens"),
            Self::New { name, .. } => format!("JSON value for {name}"),
            Self::Remove { path, .. } => format!("Remove {}? Enter confirms", path.join(".")),
            Self::Field(field) => full_label(field),
        }
    }
}

/// The setting with the prices a person sets.
const PRICES: &str = "prices";

fn price_of(model: &str) -> Vec<String> {
    [PRICES, "models", model].map(str::to_owned).to_vec()
}

fn layer(scope: SettingsScope) -> Option<ConfigScope> {
    match scope {
        SettingsScope::Project | SettingsScope::Registration => Some(ConfigScope::Project),
        SettingsScope::Shared => Some(ConfigScope::Shared),
        SettingsScope::Person => Some(ConfigScope::Person),
        SettingsScope::Organization => None,
    }
}

impl ScopeConfigState {
    /// Reads the fields from the source of the layer. `opened` is the project the terminal was
    /// opened in.
    pub(super) fn rebuild_fields(
        &mut self,
        scope: SettingsScope,
        opened: Option<&str>,
    ) -> Option<Effect> {
        let draft = form(&self.source, layer(scope)?, &[], None);
        self.fields.leeway = leeway::LeewayDraft::default();
        match draft {
            Ok(draft) => Some(self.set_form(scope, draft, opened)),
            Err(error) => {
                self.fields.form = None;
                self.fields.error = Some(error);
                None
            }
        }
    }

    fn set_form(
        &mut self,
        scope: SettingsScope,
        mut draft: ConfigForm,
        opened: Option<&str>,
    ) -> Effect {
        let selected = self.fields.selected().map(|f| f.path.clone());
        add_named_fields(&mut draft);
        // A clean reload may be the first notice that a parent changed.
        if let Some(before) = self.fields.form.as_ref().filter(|_| self.dirty) {
            draft.keep_the_other_layers(before);
        }
        self.fields.agent_profiles.settings.form_read(&draft);
        self.fields.form = Some(draft);
        self.fields.list_agent_profiles(selected.as_deref());
        self.fields.error = None;
        self.fields.preview_error = None;
        self.fields.generation = self.fields.generation.wrapping_add(1);
        self.preview(scope, opened)
    }

    /// Asks what the draft comes to with the other layers.
    fn preview(&self, scope: SettingsScope, opened: Option<&str>) -> Effect {
        if let Some(target) = &self.target {
            return Effect::Settings(crate::settings_calls::SettingsCall::Preview {
                target: target.clone(),
                source: self.source.clone(),
                generation: self.fields.generation,
            });
        }
        Effect::PreviewSettings {
            scope,
            // The daemon reads the layer of a project where the terminal was opened. A person's own
            // belongs to none, so it takes a name to say that a project is stricter.
            project: opened
                .filter(|_| scope == SettingsScope::Person)
                .map(str::to_owned),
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
                    if field.leeway.is_some() {
                        local.leeway = field.leeway;
                    }
                    if !field.description.trim().is_empty() {
                        local.description = field.description;
                    }
                }
            }
            self.agent_profiles.settings.form_read(form);
        }
        self.place_agent_profiles();
    }
}

/// The fields on the line of the one at `index`: the ones around it that share its row.
pub(crate) fn line_at(fields: &[ConfigField], index: usize) -> Range<usize> {
    let alone = index..index + 1;
    let Some(at) = fields.get(index).filter(|field| field.row.is_some()) else {
        return alone;
    };
    let (before, after) = fields.split_at(index);
    let beside = |field: &&ConfigField| field.row == at.row && field.section == at.section;
    let first = before.iter().rev().take_while(beside).count();
    let rest = after.iter().take_while(beside).count();
    index - first..index + rest
}

/// The field on the line under or over the one at `index`, in the same place along it.
fn on_the_next_line(fields: &[ConfigField], index: usize, down: bool) -> usize {
    let here = line_at(fields, index);
    let next = if down {
        Some(here.end).filter(|at| *at < fields.len())
    } else {
        here.start.checked_sub(1)
    };
    let Some(next) = next else {
        return index;
    };
    let line = line_at(fields, next);
    (line.start + (index - here.start)).min(line.end - 1)
}

pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        _ => value.to_string(),
    }
}

pub(crate) fn resolved(field: &ConfigField) -> Option<&str> {
    field
        .effective
        .as_deref()
        .or_else(|| field.rules.as_ref()?.inherited.as_deref())
}

/// A switch has a separate checkbox only when a parent supplies a boolean.
pub(crate) struct Switch {
    pub value: bool,
    pub use_default: Option<bool>,
}

impl Switch {
    pub fn of(form: &ConfigForm, field: &ConfigField) -> Option<Self> {
        if field.kind != "toggle" {
            return None;
        }
        let local = local_value(form, &field.path);
        let value = match local {
            Some(value) => value.as_bool()?,
            None => resolved(field)?.parse().ok()?,
        };
        let inherited = field
            .rules
            .as_ref()
            .and_then(|rules| rules.inherited.as_deref());
        let use_default = inherited
            .and_then(|s| s.parse::<bool>().ok())
            .map(|_| local.is_none());
        Some(Self { value, use_default })
    }

    /// Following permits a pin of the value on screen. A free switch flips it.
    pub fn blocked<'a>(&self, field: &'a ConfigField) -> Option<&'a str> {
        let next = if self.use_default == Some(true) {
            self.value
        } else {
            !self.value
        };
        Choices::blocked(field, if next { "true" } else { "false" })
    }
}

pub(crate) fn can_reset(form: &ConfigForm, field: &ConfigField) -> Result<(), &'static str> {
    if matches!(field.path.as_slice(), [g, _, k] if g == "providers" && k == "cli") {
        return Err("This provider requires a CLI.");
    }
    local_value(form, &field.path)
        .map(|_| ())
        .ok_or("There is no local override.")
}

fn field(path: Vec<String>, section: &str, label: &str, kind: &str) -> ConfigField {
    ConfigField {
        path,
        label: label.into(),
        row: None,
        section: section.into(),
        kind: kind.into(),
        description: String::new(),
        options: Vec::new(),
        effective: None,
        rules: None,
        leeway: None,
    }
}

fn add_named_fields(form: &mut ConfigForm) {
    let mut extra = Vec::new();
    let commands = form.values.get("commands").and_then(Value::as_object);
    for (name, value) in commands.into_iter().flatten() {
        let title = format!("Command · {name}");
        for (key, label, kind) in [
            ("cmd", "Command", "command"),
            ("network", "Network", "list"),
            ("secrets", "Secret names", "list"),
            ("repeatable", "Repeatable", "toggle"),
            ("flake_sensitive", "Flake sensitive", "toggle"),
            ("report", "Report", "select"),
            ("environment", "Environment", "text"),
        ] {
            let mut path = vec!["commands".to_owned(), name.clone()];
            if key != "cmd" || !value.is_string() {
                path.push(key.into());
            }
            let mut entry = field(path, &title, label, kind);
            if value.get(key).is_none() {
                entry.effective = match key {
                    "repeatable" | "flake_sensitive" => Some(false.to_string()),
                    "report" => Some(value_text(&json!(CommandReportFormat::default()))),
                    _ => None,
                };
            }
            extra.push(entry);
        }
    }
    if let Some(providers) = form.values.get("providers").and_then(Value::as_object) {
        for (name, provider) in providers {
            if provider.get("gateway").is_some_and(Value::is_object) {
                let mut access = field(
                    vec![
                        "providers".into(),
                        name.clone(),
                        "gateway".into(),
                        "access".into(),
                    ],
                    &format!("Provider · {name}"),
                    "Gateway access",
                    "select",
                );
                if provider.pointer("/gateway/access").is_none() {
                    access.effective = Some(value_text(&json!(GatewayAccess::default())));
                }
                extra.push(access);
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
        if path == &["version"]
            || path == &[role_assignments::KEY]
            || path == &[AGENT_PROFILES]
            || fields.iter().any(|f| &f.path == path)
        {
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
    /// Asks again what a person's own settings come to, once the project they look at is known.
    pub(super) fn preview_beside_the_project(&self) -> Option<Effect> {
        let own = &self.person_config;
        let scope = SettingsScope::Person;
        let shows = own.loaded && own.fields.form.is_some();
        shows.then(|| own.preview(scope, self.new_runs.opened_name()))
    }

    pub(super) fn paste_setting(&mut self, raw: &str) {
        if let Some(edit) = &mut self.editing_field {
            if let Edit::Leeway(keys) = edit {
                keys.paste(raw);
                return;
            }
            if let Edit::Identity(identity) = edit {
                identity.on = identity::Field::Personality;
            }
            if edit.command() || matches!(edit, Edit::Identity(_)) {
                let inserted = self.settings_edit_line.insert_literal(raw);
                self.config_state_mut(self.settings_scope).fields.error = (!inserted)
                    .then(|| "Paste contains unsafe terminal controls. Nothing inserted.".into());
                return;
            }
            if matches!(edit, Edit::Order { adding: None, .. } | Edit::Remove { .. }) {
                return;
            }
            edit.select(0);
        }
        self.settings_edit_line.insert_paste(raw);
        if matches!(self.editing_field, Some(Edit::Name(AGENT_PROFILES))) {
            self.agent_profile_name_changed();
        }
    }

    fn open_setting(&mut self, edit: Edit, text: String) {
        self.settings_edit_line.set(text);
        self.editing_settings = true;
        self.editing_field = Some(edit);
        self.config_state_mut(self.settings_scope).fields.error = None;
    }

    pub(super) fn close_setting(&mut self) {
        self.editing_settings = false;
        self.editing_field = None;
        self.settings_edit_line.clear();
        self.config_state_mut(self.settings_scope).fields.error = None;
    }

    fn apply_setting(&mut self, edit: ConfigEdit) -> Edited {
        let scope = self.settings_scope;
        let layer = layer(scope).ok_or("Read-only settings.")?;
        let cfg = self.config_state_mut(scope);
        let mut focus = None;
        let edit = match edit {
            ConfigEdit::Set { path, value } => {
                if let Some(form) = &cfg.fields.form {
                    if matches!(path.as_slice(), [group, _] if group == role_assignments::KEY) {
                        role_assignments::check_target(form, value.as_str().unwrap_or_default())?;
                    }
                    if let Some(reason) = form
                        .fields
                        .iter()
                        .find(|f| f.path == path)
                        .and_then(|f| Choices::blocked(f, &f.option_of(&value)))
                    {
                        return Err(reason.into());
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

    fn keep_draft(&mut self, draft: ConfigForm, focus: Option<Vec<String>>) -> Edited {
        let scope = self.settings_scope;
        let opened = self.new_runs.opened_name().map(str::to_owned);
        let cfg = self.config_state_mut(scope);
        if draft.source == cfg.source {
            self.close_setting();
            self.notice = Some("No change.".into());
            return Ok(Vec::new());
        }
        cfg.source.clone_from(&draft.source);
        cfg.dirty = true;
        let effect = cfg.set_form(scope, draft, opened.as_deref());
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
        Ok(vec![effect])
    }

    fn commit_setting(&mut self, edit: Edit) -> Edited {
        let text = self.settings_edit_line.as_str().to_owned();
        let action = match edit {
            Edit::Search(_) | Edit::Pick { .. } | Edit::Order { .. } => return self.choose(edit),
            Edit::Leeway(_) | Edit::Identity(_) => return Ok(Vec::new()),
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
            Edit::Name(AGENT_PROFILES) => return self.keep_agent_profile_name(),
            Edit::Name(group) => {
                let name = text.trim().to_owned();
                if group == "commands" {
                    CommandName::parse(&name)
                        .map_err(|_| "Use a command name such as cargo-test.")?;
                }
                let path = match group {
                    "" => name.split('.').map(str::to_owned).collect(),
                    PRICES => price_of(&name),
                    _ => vec![group.to_owned(), name.clone()],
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
                if group == role_assignments::KEY {
                    AgentName::parse(&name)
                        .map_err(|_| "Enter a workflow role such as reviewer.")?;
                    let form = self
                        .config_state(self.settings_scope)
                        .fields
                        .form
                        .as_ref()
                        .ok_or("Open Settings again.")?;
                    let role = field(path, role_assignments::SECTION, &name, "text");
                    let (edit, text) = self.start_field(form, role)?;
                    self.open_setting(edit, text);
                    return Ok(Vec::new());
                }
                self.open_setting(Edit::New { group, name }, String::new());
                return Ok(Vec::new());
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
                    PRICES => ConfigEdit::Set {
                        path: price_of(&name),
                        value: typed_price(&text)?,
                    },
                    _ => ConfigEdit::Set {
                        path: name.split('.').map(str::to_owned).collect(),
                        value: json_value(&text)?,
                    },
                }
            }
            Edit::Remove { path, .. } => {
                if let Some(name) = path
                    .get(1)
                    .filter(|_| path.first().is_some_and(|at| at == AGENT_PROFILES))
                {
                    let remove = AgentProfilesAction::RemoveAgentProfile(name.clone());
                    self.close_setting();
                    return Ok(self.act_on_agent_profiles(remove));
                }
                ConfigEdit::Unset { path }
            }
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
            if g == "commands" && k == "environment");
        let choices = field_choices(form, &field.path, &[]);
        if choices.is_some_and(|c| c.closed || !c.values.is_empty() || reference) {
            return Ok((
                Edit::Pick {
                    field: Box::new(field),
                    at: None,
                },
                String::new(),
            ));
        }
        Ok((Edit::Field(Box::new(field)), text))
    }

    fn field_action(&mut self, key: KeyEvent) -> Edited {
        if let Some(mut edit) = self.editing_field.clone() {
            self.config_state_mut(self.settings_scope).fields.error = None;
            if matches!(edit, Edit::Order { adding: None, .. }) {
                return self.order_key(key, edit);
            }
            if let Edit::Leeway(keys) = edit {
                return self.leeway_key(key, keys);
            }
            if let Edit::Identity(identity) = edit {
                return self.identity_key(key, identity);
            }
            match key.code {
                KeyCode::Esc => {
                    if let Edit::Order { adding, .. } = &mut edit {
                        *adding = None;
                        self.open_setting(edit, String::new());
                    } else if matches!(edit, Edit::Name(AGENT_PROFILES)) {
                        self.leave_agent_profile_name();
                    } else {
                        self.close_setting();
                    }
                }
                KeyCode::Enter => return self.commit_setting(edit),
                _ if matches!(edit, Edit::Remove { .. }) => {}
                KeyCode::Up
                | KeyCode::Down
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Tab
                | KeyCode::BackTab
                    if matches!(
                        edit,
                        Edit::Pick { .. } | Edit::Search(_) | Edit::Order { .. }
                    ) =>
                {
                    if let Some(menu) = self.settings_menu(&edit).filter(|m| !m.rows.is_empty()) {
                        let count = menu.rows.len();
                        let at = menu.cursor(&edit);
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
                    self.settings_edit_line.insert_break();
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
                        _ => return Ok(Vec::new()),
                    }
                    edit.select(0);
                    let names_an_agent_profile = matches!(edit, Edit::Name(AGENT_PROFILES));
                    self.editing_field = Some(edit);
                    if names_an_agent_profile {
                        self.agent_profile_name_changed();
                    }
                }
            }
            return Ok(Vec::new());
        }
        let fields = &self.config_state(self.settings_scope).fields;
        let form = fields
            .form
            .as_ref()
            .ok_or("Open Advanced YAML to repair this layer.")?;
        let selected = fields.selected().ok_or("No field selected.")?.clone();
        if let Some(line) = agent_profile_line(&selected) {
            match (key.code, line) {
                (KeyCode::Enter | KeyCode::Char(' '), line) => {
                    return self.open_agent_profile_line(line)
                }
                (
                    KeyCode::Char('f'),
                    agent_profiles::AgentProfileLine::AgentProfile(agent_profile),
                ) => return self.edit_identity(agent_profile),
                (KeyCode::Char('x'), line) => return self.remove_agent_profile_line(line),
                _ => {}
            }
        }
        if selected.kind == "add_assignment"
            && matches!(key.code, KeyCode::Enter | KeyCode::Char(' '))
        {
            self.open_setting(Edit::Name(role_assignments::KEY), String::new());
            return Ok(Vec::new());
        }
        let leeway = selected.leeway.as_ref().and_then(|_| fields.leeway());
        let own_leeway = leeway.filter(leeway::LeewayView::is_set_here);
        if let Some(view) = own_leeway.filter(|_| key.code == KeyCode::Char('x')) {
            return self.reset_leeway(&view);
        }
        match key.code {
            KeyCode::Char('+') => return self.add_agent_profile(),
            KeyCode::Char('c' | 'p') if self.settings_scope == SettingsScope::Shared => {
                return Err("Use Projects for commands or H for private prices.".into());
            }
            KeyCode::Char('c') => self.open_setting(Edit::Name("commands"), String::new()),
            KeyCode::Char('p') if self.settings_scope == SettingsScope::Person => {
                self.open_setting(Edit::Name(PRICES), String::new());
            }
            KeyCode::Char('p') => {
                return Err("A project sets no price. Tab goes to your own settings.".into())
            }
            KeyCode::Char('a') => self.open_setting(Edit::Name(""), String::new()),
            KeyCode::Char('d') if selected.kind == "toggle" => {
                let Some(switch) = Switch::of(form, &selected) else {
                    return Err("No valid default is available.".into());
                };
                return match switch.use_default {
                    Some(true) => self.apply_setting(ConfigEdit::Set {
                        path: selected.path,
                        value: Value::Bool(switch.value),
                    }),
                    Some(false) => self.apply_setting(ConfigEdit::Unset {
                        path: selected.path,
                    }),
                    None => Ok(Vec::new()),
                };
            }
            KeyCode::Char('x') => {
                can_reset(form, &selected)?;
                let path = selected.path;
                let group = match path.as_slice() {
                    [g, n] if g == "commands" => Some(vec![g.clone(), n.clone()]),
                    [g, n, k] if g == "commands" && k == "cmd" => Some(vec![g.clone(), n.clone()]),
                    // A price says at least what the input and the output cost.
                    [g, _, n, k] if g == PRICES && matches!(k.as_str(), "input" | "output") => {
                        Some(price_of(n))
                    }
                    _ => None,
                };
                if let Some(path) = group {
                    self.open_setting(Edit::Remove { path, says: None }, String::new());
                } else {
                    return self.apply_setting(ConfigEdit::Unset { path });
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') if selected.leeway.is_some() => self.open_leeway(),
            KeyCode::Enter | KeyCode::Char(' ') if selected.kind == "toggle" => {
                let switch =
                    Switch::of(form, &selected).ok_or("No valid switch value is available.")?;
                if switch.use_default == Some(true) {
                    return Err("Press d to clear Use default before switching.".into());
                }
                return self.apply_setting(ConfigEdit::Set {
                    path: selected.path,
                    value: Value::Bool(!switch.value),
                });
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let (edit, text) = self.start_field(form, selected)?;
                self.open_setting(edit, text);
            }
            _ => {}
        }
        Ok(Vec::new())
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
            if matches!(key.code, KeyCode::Left | KeyCode::Right)
                && self.step_in_agent_profile(key.code == KeyCode::Right)
            {
                return idle();
            }
            let fields = &self.config_state(scope).fields;
            let cursor = fields.cursor;
            let all = &fields.form.as_ref()?.fields;
            let total = all.len();
            let line = line_at(all, cursor);
            let half = usize::from((self.viewport.1 / 2).max(4));
            let next = match key.code {
                KeyCode::Down | KeyCode::Char('j') => Some(on_the_next_line(all, cursor, true)),
                KeyCode::Up | KeyCode::Char('k') => Some(on_the_next_line(all, cursor, false)),
                KeyCode::Right if line.len() > 1 => Some((cursor + 1).min(line.end - 1)),
                KeyCode::Left if line.len() > 1 => Some(cursor.saturating_sub(1).max(line.start)),
                KeyCode::PageDown => Some(cursor + half),
                KeyCode::PageUp => Some(cursor.saturating_sub(half)),
                KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    Some(cursor + half)
                }
                KeyCode::Char('d') if fields.selected().is_some_and(|f| f.kind == "toggle") => None,
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    Some(cursor.saturating_sub(half))
                }
                KeyCode::Home | KeyCode::Char('g') => Some(0),
                KeyCode::End | KeyCode::Char('G') => Some(total.saturating_sub(1)),
                KeyCode::Char('f') if fields.selected().and_then(agent_profile_line).is_some() => {
                    None
                }
                KeyCode::Enter | KeyCode::Char(' ' | 'x' | '+' | 'c' | 'a' | 'p') => None,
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
            && (!self.can_edit_settings()
                || self.config_state(scope).saving
                || !self.config_state(scope).loaded)
        {
            self.close_setting();
            self.notice = Some(
                if self.can_edit_settings() {
                    "Wait for the save to finish."
                } else {
                    "Admin access is required to edit settings."
                }
                .into(),
            );
            return idle();
        }
        match self.field_action(key) {
            Ok(effects) => Some(UpdateOutcome::handled(effects)),
            Err(error) => {
                self.config_state_mut(scope).fields.error = Some(error);
                idle()
            }
        }
    }
}
