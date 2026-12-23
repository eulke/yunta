//! Native controls for one configuration layer. A field editor holds incomplete
//! input until Apply. Only a validated patch enters the shared YAML draft.
//! The daemon supplies effective values for display and owns the checked save.

use super::*;
use crate::workspace::ConfigScopeEditorState;
use serde_json::Value;
use yunta_domain::config::KnownCli;
use yunta_domain::settings::{ConfigEdit, ConfigField, ConfigForm};

type Layer = (ConfigScope, Option<String>);

fn layer(s: &DesktopStore) -> Layer {
    let scope = s.active_settings_scope;
    (scope, s.config_target(scope))
}

pub(super) struct Panel {
    search: Entity<TextInput>,
    section: String,
    pub(super) advanced: bool,
    pending: BTreeMap<Layer, Editor>,
    error: Option<String>,
}

impl Panel {
    pub(super) fn new(theme: DesktopTheme, cx: &mut Context<FactoryWorkspaceView>) -> Self {
        let search = cx.new(|cx| TextInput::new("Find a setting or runner", false, theme, cx));
        cx.subscribe(&search, |_, field, event, cx| {
            if matches!(event, TextInputEvent::Cancelled) {
                field.update(cx, |i, cx| i.clear(cx));
            }
            cx.notify();
        })
        .detach();
        Self {
            search,
            section: "General".into(),
            advanced: false,
            pending: BTreeMap::new(),
            error: None,
        }
    }

    pub(super) fn editing(&self, s: &DesktopStore) -> bool {
        self.pending.contains_key(&layer(s))
    }

    pub(super) fn sync(
        &mut self,
        key: Layer,
        t: DesktopTheme,
        disabled: bool,
        cx: &mut Context<FactoryWorkspaceView>,
    ) {
        self.search.update(cx, |i, _| i.set_theme(t));
        if let Some(editor) = self.pending.get(&key) {
            for field in &editor.fields {
                field.input.update(cx, |i, _| {
                    i.set_theme(t);
                    i.set_disabled(disabled, None);
                });
            }
        }
    }

    pub(super) fn switch_scope(&mut self, cx: &mut Context<FactoryWorkspaceView>) {
        self.advanced = false;
        self.search.update(cx, |i, cx| i.clear(cx));
        self.error = None;
    }

    pub(super) fn open_runners(&mut self, cx: &mut Context<FactoryWorkspaceView>) {
        self.switch_scope(cx);
        self.section = "Runners".into();
    }
}

fn value_at<'a>(values: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(values, |node, k| node.get(k))
}

fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) if items.iter().all(Value::is_string) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => value.to_string(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Number,
    List,
    Toggle,
    Choice,
    Json,
}

impl Kind {
    fn of(field: &ConfigField) -> Self {
        match field.kind.as_str() {
            "number" => Self::Number,
            "toggle" => Self::Toggle,
            "list" => Self::List,
            "select" => Self::Choice,
            "json" => Self::Json,
            _ => Self::Text,
        }
    }

    fn parse(self, raw: &str) -> Result<Value, String> {
        match self {
            Self::Number => raw
                .trim()
                .parse::<u64>()
                .map(Value::from)
                .map_err(|_| "Enter a nonnegative whole number.".into()),
            Self::Toggle => raw
                .parse::<bool>()
                .map(Value::from)
                .map_err(|_| "Choose On or Off.".into()),
            Self::List => Ok(Value::Array(
                raw.lines().map(|v| Value::String(v.to_string())).collect(),
            )),
            Self::Json => serde_json::from_str(raw).map_err(|err| err.to_string()),
            _ => Ok(Value::String(raw.into())),
        }
    }
}

#[derive(Clone, Copy)]
enum Record {
    Runner,
    Command,
    Provider,
    Mcp,
}

impl Record {
    fn id(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Runner => ("Runners", "runners", "runner"),
            Self::Command => ("Commands", "commands", "command"),
            Self::Provider => ("Providers", "providers", "provider"),
            Self::Mcp => ("MCP", "mcp", "MCP server"),
        }
    }

    fn fields(self) -> &'static [(&'static str, &'static str, Kind)] {
        match self {
            Self::Runner => &[
                ("provider", "Provider", Kind::Text),
                ("model", "Model (leave blank for automatic)", Kind::Text),
                ("effort", "Reasoning effort", Kind::Text),
                ("fallback", "Fallback runners, in order", Kind::List),
            ],
            Self::Command => &[
                ("cmd", "Command", Kind::Text),
                ("network", "Network hosts", Kind::List),
                ("secrets", "Secret names", Kind::List),
                ("repeatable", "Repeatable", Kind::Toggle),
                ("flake_sensitive", "Sensitive to flaky tests", Kind::Toggle),
            ],
            Self::Provider => &[
                ("cli", "CLI (leave blank for ACP)", Kind::Text),
                ("acp", "ACP command and arguments", Kind::List),
                ("command", "Custom command and arguments", Kind::List),
                ("hosts", "Network hosts", Kind::List),
            ],
            Self::Mcp => &[
                (
                    "url",
                    "Server URL (leave blank for a local command)",
                    Kind::Text,
                ),
                ("command", "Local command and arguments", Kind::List),
                ("hosts", "Network hosts", Kind::List),
                ("secrets", "Secret names", Kind::List),
            ],
        }
    }
}

const RECORDS: [Record; 4] = [
    Record::Runner,
    Record::Provider,
    Record::Command,
    Record::Mcp,
];

#[derive(Clone)]
enum Editing {
    Single(ConfigField),
    Record(Record, Option<String>),
}

struct Field {
    key: String,
    label: String,
    input: Entity<TextInput>,
    kind: Kind,
    original: String,
}

struct Editor {
    title: String,
    source: String,
    editing: Editing,
    fields: Vec<Field>,
}

impl Editor {
    fn changes(&self, form: &ConfigForm, cx: &App) -> Result<Vec<ConfigEdit>, String> {
        if form.source != self.source {
            return Err(
                "This draft has newer changes. Copy your input before reopening the field.".into(),
            );
        }
        let mut edits = Vec::new();
        let first = self.fields.first().ok_or("Choose a field to edit.")?;
        if let Editing::Single(field) = &self.editing {
            let text = first.input.read(cx).text();
            let value = first.kind.parse(text)?;
            if Some(&value) != value_at(&form.values, &field.path) {
                edits.push(ConfigEdit::Set {
                    path: field.path.clone(),
                    value,
                });
            }
            return Ok(edits);
        }
        let Editing::Record(record, existing) = &self.editing else {
            unreachable!()
        };
        let (_, group, label) = record.id();
        let name = existing
            .as_deref()
            .unwrap_or_else(|| first.input.read(cx).text().trim());
        if name.is_empty() {
            return Err(format!("Enter a name for this {label}."));
        }
        let mut path = vec![group.to_string(), name.to_string()];
        let old = value_at(&form.values, &path);
        if existing.is_none() && old.is_some() {
            return Err(format!("A {label} named {name} already exists."));
        }
        let mut new = serde_json::Map::new();
        for field in self.fields.iter().filter(|field| field.key != "name") {
            let raw = field.input.read(cx).text();
            let changed = field.original != raw;
            let direct = old.is_none_or(Value::is_string);
            if !changed && !direct {
                continue;
            }
            if direct {
                if !raw.is_empty() {
                    new.insert(field.key.clone(), field.kind.parse(raw)?);
                }
            } else {
                path.push(field.key.clone());
                if raw.is_empty() {
                    edits.push(ConfigEdit::Unset { path: path.clone() });
                } else {
                    edits.push(ConfigEdit::Set {
                        path: path.clone(),
                        value: field.kind.parse(raw)?,
                    });
                }
                path.pop();
            }
        }
        if old.is_none_or(Value::is_string) {
            let value = if old.is_some() && new.len() == 1 && new.contains_key("cmd") {
                new.remove("cmd").unwrap_or_default()
            } else {
                Value::Object(new)
            };
            if old != Some(&value) {
                edits.push(ConfigEdit::Set { path, value });
            }
        }
        Ok(edits)
    }
}

fn row(t: &DesktopTheme) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .flex_wrap()
        .flex_none()
        .gap(t.space(Space::Xs))
}

fn col(t: &DesktopTheme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w_0()
        .gap(t.space(Space::Sm))
        .text_size(t.scaled(13.))
        .text_color(t.ink_primary())
}

fn hint(text: impl Into<SharedString>, t: &DesktopTheme) -> gpui::Div {
    div()
        .text_size(t.type_px(TypeRole::Caption))
        .text_color(t.ink_muted())
        .child(text.into())
}

fn selected(
    btn: gpui::Stateful<gpui::Div>,
    selected: bool,
    t: &DesktopTheme,
) -> gpui::Stateful<gpui::Div> {
    btn.when(selected, |b| {
        b.bg(t.control_selected())
            .border_color(t.control_selected_border())
            .text_color(t.ink_primary())
    })
}

impl FactoryWorkspaceView {
    pub(super) fn settings_mode_button(
        &self,
        scope: ConfigScope,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let label = if self.settings.advanced {
            "Fields"
        } else if scope == ConfigScope::Organization {
            "Policy source"
        } else {
            "Advanced YAML"
        };
        small_btn(
            "settings-mode",
            label,
            true,
            t,
            cx.listener(move |this, _, _, cx| {
                this.disarm_destructive();
                this.settings.advanced = !this.settings.advanced;
                if !this.settings.advanced {
                    this.connection
                        .update(cx, |c, cx| c.preview_settings(scope, cx));
                }
                this.settings.error = None;
                cx.notify();
            }),
        )
        .debug_selector(|| "settings-mode".into())
    }

    fn begin_edit(&mut self, editing: Editing, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let key = layer(store);
        if !store.can_edit_config(key.0) || self.settings.editing(store) {
            return;
        }
        let Some(ed) = store.config_editors.get(&key.0).filter(|ed| !ed.read_only) else {
            return;
        };
        let Ok(form) = &ed.fields else {
            return;
        };
        let source = ed.draft_source.clone();
        let theme = store.theme;
        let mut specs = Vec::new();
        let title = match &editing {
            Editing::Single(field) => {
                let initial = value_at(&form.values, &field.path)
                    .map(as_text)
                    .unwrap_or_default();
                specs.push((
                    "value".into(),
                    field.label.clone(),
                    Kind::of(field),
                    initial,
                ));
                field.label.clone()
            }
            Editing::Record(record, name) => {
                let (_, group, noun) = record.id();
                let old = name
                    .as_ref()
                    .and_then(|name| form.values.get(group)?.get(name));
                if name.is_none() {
                    specs.push(("name".into(), "Name".into(), Kind::Text, String::new()));
                }
                for (field, label, kind) in record.fields() {
                    let initial = old
                        .and_then(|v| {
                            if *field == "cmd" && v.is_string() {
                                Some(v)
                            } else {
                                v.get(*field)
                            }
                        })
                        .map(as_text)
                        .unwrap_or_default();
                    specs.push(((*field).to_string(), (*label).to_string(), *kind, initial));
                }
                match name {
                    Some(n) => format!("Edit {noun} · {n}"),
                    None => format!("Add {noun}"),
                }
            }
        };
        let mut fields = Vec::new();
        for (id, label, kind, original) in specs {
            let multi = matches!(kind, Kind::List | Kind::Json) || original.contains('\n');
            let input = cx.new(|cx| {
                let mut input = TextInput::new(
                    if kind == Kind::List {
                        "One item per line"
                    } else {
                        &label
                    },
                    multi,
                    theme,
                    cx,
                )
                .with_submit_on_enter(!multi);
                input.reset_text(original.clone(), cx);
                input
            });
            let layer_key = key.clone();
            cx.subscribe(&input, move |this, _, event, cx| {
                if layer(this.store.read(cx)) != layer_key
                    || this.active_section != FactorySection::Settings
                {
                    return;
                }
                match event {
                    TextInputEvent::Submitted(_) => this.apply_setting(cx),
                    TextInputEvent::Cancelled => this.cancel_setting(cx),
                    TextInputEvent::Changed(_) => {
                        this.settings.error = None;
                        cx.notify();
                    }
                    TextInputEvent::Left(_) => {}
                }
            })
            .detach();
            fields.push(Field {
                key: id,
                label,
                input,
                kind,
                original,
            });
        }
        if let Some(first) = fields.first() {
            window.focus(&first.input.focus_handle(cx), cx);
        }
        self.disarm_destructive();
        self.settings.pending.insert(
            key,
            Editor {
                title,
                source,
                editing,
                fields,
            },
        );
        self.settings.error = None;
        cx.notify();
    }

    fn cancel_setting(&mut self, cx: &mut Context<Self>) {
        self.settings.pending.remove(&layer(self.store.read(cx)));
        self.settings.error = None;
        cx.notify();
    }

    fn apply_setting(&mut self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let key = layer(store);
        let Some(editor) = self.settings.pending.get(&key) else {
            return;
        };
        let Some(form) = store
            .config_editors
            .get(&key.0)
            .and_then(|ed| ed.fields.as_ref().ok())
        else {
            return;
        };
        match editor.changes(form, cx) {
            Ok(changes) => self.patch_settings(changes, cx),
            Err(message) => {
                self.settings.error = Some(message);
                cx.notify();
            }
        }
    }

    fn patch_settings(&mut self, edits: Vec<ConfigEdit>, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        let scope = s.active_settings_scope;
        let Some(ed) = s.config_editors.get(&scope) else {
            return;
        };
        if !s.can_edit_config(scope) || ed.read_only || ed.saving {
            return;
        }
        match scope.form(&ed.draft_source, &edits) {
            Ok(next) => {
                self.disarm_destructive();
                self.cancel_setting(cx);
                self.store.update(cx, |s, cx| {
                    if s.edit_config_draft(scope, next.source) {
                        cx.notify();
                    }
                });
                self.connection
                    .update(cx, |c, cx| c.preview_settings(scope, cx));
            }
            Err(message) => {
                self.settings.error = Some(message);
                cx.notify();
            }
        }
    }

    fn settings_editor(
        &self,
        editor: &Editor,
        form: &ConfigForm,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let s = self.store.read(cx);
        let mut body = col(t)
            .child(super::super::components::heading(
                editor.title.clone(),
                16.,
                t,
            ))
            .child(hint("Apply updates the draft. Save writes the layer.", t));
        let provider = editor
            .fields
            .iter()
            .find(|f| f.key == "provider")
            .map(|f| f.input.read(cx).text());
        for field in &editor.fields {
            let mut options = Vec::new();
            let current = field.input.read(cx).text();
            let mut group = col(t);
            if !matches!(editor.editing, Editing::Single(_)) {
                group = group.child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(field.label.clone()),
                );
            }
            if field.kind == Kind::List {
                group = group.child(hint("One item per line", t));
            }
            if field.kind == Kind::Toggle {
                options.extend(["true".into(), "false".into(), String::new()]);
            } else {
                let selector = format!("settings-field-{}", field.key);
                group = group.child(
                    div()
                        .debug_selector(move || selector.clone())
                        .child(field.input.clone()),
                );
            }
            match field.key.as_str() {
                "provider" | "cli" => {
                    if field.key == "provider" {
                        options.extend(
                            form.values
                                .get("providers")
                                .and_then(Value::as_object)
                                .into_iter()
                                .flat_map(|m| m.keys().cloned()),
                        );
                        options.extend(s.providers.iter().map(|p| p.id.clone()));
                    }
                    options.extend(KnownCli::ALL.iter().map(|c| c.profile().id.to_string()));
                    options.sort();
                    options.dedup();
                }
                "model" => {
                    if let Some(entry) = s
                        .provider_models
                        .iter()
                        .find(|c| Some(c.provider.as_str()) == provider)
                    {
                        options.extend(entry.models.iter().cloned());
                    }
                    if options.is_empty() && !s.active_daemon.is_preview {
                        group = group.child(row(t).child(small_btn(
                            "settings-models",
                            "Load available models",
                            editable,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.connection.update(cx, |c, cx| c.load_providers(cx))
                            }),
                        )));
                    }
                }
                _ => {}
            }
            if !options.is_empty() {
                let mut choices = row(t);
                for (idx, value) in options.into_iter().enumerate() {
                    let id = format!("settings-choice-{}-{idx}", field.key);
                    let chosen = value == current;
                    let label = match value.as_str() {
                        "true" => "On",
                        "false" => "Off",
                        "" => "Inherit",
                        _ => &value,
                    }
                    .to_string();
                    let input = field.input.clone();
                    let btn = small_btn(
                        &id,
                        &label,
                        editable,
                        t,
                        cx.listener(move |this, _, _, cx| {
                            input.update(cx, |i, cx| i.set_text(value.clone(), cx));
                            this.settings.error = None;
                            cx.notify();
                        }),
                    )
                    .debug_selector(move || id.clone());
                    choices = choices.child(selected(btn, chosen, t));
                }
                group = group.child(choices);
            }
            body = body.child(group);
        }
        if let Some(message) = &self.settings.error {
            body = body.child(div().text_color(t.tone_danger_fg()).child(message.clone()));
        }
        body
    }

    pub(super) fn settings_edit_actions(
        &self,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        row(t)
            .child(
                primary_btn(
                    "settings-apply",
                    "Apply to draft",
                    editable,
                    t,
                    cx.listener(|this, _, _, cx| this.apply_setting(cx)),
                )
                .debug_selector(|| "settings-apply".into()),
            )
            .child(
                small_btn(
                    "settings-cancel",
                    "Cancel",
                    true,
                    t,
                    cx.listener(|this, _, _, cx| this.cancel_setting(cx)),
                )
                .debug_selector(|| "settings-cancel".into()),
            )
    }

    fn reset_button(
        &self,
        path: Vec<String>,
        label: &str,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let id = format!("settings-reset-{}", path.join("."));
        small_btn(
            &id,
            label,
            true,
            t,
            cx.listener(move |this, _, _, cx| {
                this.patch_settings(vec![ConfigEdit::Unset { path: path.clone() }], cx);
            }),
        )
        .border_0()
        .text_color(t.ink_muted())
        .bg(gpui::transparent_black())
        .debug_selector(move || id.clone())
    }

    fn field_row(
        &self,
        field: &ConfigField,
        value: Option<&Value>,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let key = field.path.join(".");
        // Effective values arrive after the source. Putting them beside the
        // label keeps the controls in place as the daemon answers.
        let mut title = row(t).child(
            div()
                .font_weight(gpui::FontWeight::MEDIUM)
                .child(field.label.clone()),
        );
        let effective = field
            .effective
            .as_ref()
            .filter(|resolved| value.is_none_or(|v| as_text(v) != **resolved));
        if value.is_none() || effective.is_some() {
            let status = match (value, effective.map(String::as_str)) {
                (None, Some("")) => "Inherited · empty".into(),
                (None, Some(v)) => format!("Inherited · {v}"),
                (None, None) => "Inherited".into(),
                (Some(_), Some(v)) => format!("Effective · {v}"),
                _ => String::new(),
            };
            title = title.child(hint(status, t));
        }
        let mut line = col(t)
            .flex_initial()
            .flex_grow(1.)
            .flex_basis(t.scaled(260.))
            .gap(t.space(Space::Xxs))
            .child(title);
        if !field.description.is_empty() {
            line = line.child(hint(field.description.clone(), t));
        }
        let mut controls = row(t);
        let mut options = Vec::new();
        let kind = Kind::of(field);
        if editable && kind == Kind::Toggle {
            options.extend([
                ("On".to_string(), Value::Bool(true)),
                ("Off".to_string(), Value::Bool(false)),
            ]);
        } else if editable && kind == Kind::Choice {
            options.extend(
                field
                    .options
                    .iter()
                    .map(|o| (o.replace('_', " "), Value::String(o.clone()))),
            );
        }
        if options.is_empty() {
            if let Some(value) = value {
                let display = if field
                    .path
                    .iter()
                    .any(|p| matches!(p.as_str(), "env" | "secrets" | "upstream_proxy"))
                {
                    "Value set".to_string()
                } else {
                    let text = as_text(value);
                    if text.is_empty() {
                        "Empty".to_string()
                    } else {
                        text
                    }
                };
                controls = controls.child(display);
            }
            if editable {
                let id = format!("settings-edit-{key}");
                let spec = field.clone();
                controls = controls.child(
                    small_btn(
                        &id,
                        if value.is_none() { "Set value" } else { "Edit" },
                        true,
                        t,
                        cx.listener(move |this, _, window, cx| {
                            this.begin_edit(Editing::Single(spec.clone()), window, cx)
                        }),
                    )
                    .debug_selector(move || id.clone()),
                );
            }
        } else {
            for (label, choice) in options {
                let path = field.path.clone();
                let id = format!("settings-set-{key}-{label}");
                let active = value == Some(&choice);
                let button = small_btn(
                    &id,
                    &label,
                    true,
                    t,
                    cx.listener(move |this, _, _, cx| {
                        this.patch_settings(
                            vec![ConfigEdit::Set {
                                path: path.clone(),
                                value: choice.clone(),
                            }],
                            cx,
                        );
                    }),
                )
                .debug_selector(move || id.clone());
                controls = controls.child(selected(button, active, t));
            }
        }
        if editable && value.is_some() {
            controls = controls.child(self.reset_button(field.path.clone(), "Reset", t, cx));
        }
        row(t)
            .border_t_1()
            .border_color(t.border_subtle())
            .py(t.space(Space::Md))
            .justify_between()
            .child(line)
            .child(controls.max_w_full())
    }

    fn record_list(
        &self,
        record: Record,
        values: &Value,
        query: &str,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let (section, group, label) = record.id();
        let mut body = col(t);
        let mut shown = false;
        let show_group = query.is_empty() || group.contains(query);
        let mut top = row(t).child(super::super::components::heading(section, 15., t));
        if editable && show_group {
            let id = format!("settings-add-{group}");
            top = top.child(
                small_btn(
                    &id,
                    &format!("Add {label}"),
                    true,
                    t,
                    cx.listener(move |this, _, window, cx| {
                        this.begin_edit(Editing::Record(record, None), window, cx)
                    }),
                )
                .debug_selector(move || id.clone()),
            );
        }
        body = body.child(top);
        for (name, value) in values[group].as_object().into_iter().flatten() {
            let get = |k: &str| value[k].as_str().unwrap_or_default();
            let summary = match record {
                Record::Runner => format!(
                    "{} · {}",
                    get("provider"),
                    value["model"].as_str().unwrap_or("Automatic")
                ),
                Record::Command => value.as_str().unwrap_or_else(|| get("cmd")).to_owned(),
                Record::Provider => value["cli"].as_str().unwrap_or("ACP").to_owned(),
                Record::Mcp => if value["url"].is_string() {
                    "Remote"
                } else {
                    "Local"
                }
                .into(),
            };
            if !show_group && !format!("{name} {summary}").to_lowercase().contains(query) {
                continue;
            }
            shown = true;
            let mut line = row(t)
                .child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(name.clone()),
                )
                .child(hint(summary, t));
            if editable {
                let id = format!("settings-edit-{group}-{name}");
                let existing = name.clone();
                line = line
                    .child(
                        small_btn(
                            &id,
                            "Edit",
                            true,
                            t,
                            cx.listener(move |this, _, window, cx| {
                                this.begin_edit(
                                    Editing::Record(record, Some(existing.clone())),
                                    window,
                                    cx,
                                );
                            }),
                        )
                        .debug_selector(move || id.clone()),
                    )
                    .child(self.reset_button(
                        vec![group.into(), name.clone()],
                        "Remove from draft",
                        t,
                        cx,
                    ));
            }
            body = body.child(
                line.py(t.space(Space::Sm))
                    .border_t_1()
                    .border_color(t.border_subtle()),
            );
        }
        if !shown && show_group {
            let message = if matches!(record, Record::Runner) {
                "No runners in this layer. A runner pairs a provider with a model. Leave the model blank for automatic selection.".into()
            } else {
                format!("No {} in this layer.", section.to_lowercase())
            };
            body = body.child(hint(message, t));
        }
        (shown || show_group).then_some(body)
    }

    pub(super) fn render_settings_fields(
        &self,
        ed: &ConfigScopeEditorState,
        notices: gpui::Div,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let store = self.store.read(cx);
        let scope = ed.scope;
        let key = layer(store);
        let active = self.settings.pending.get(&key);
        let editable = store.can_edit_config(scope) && !ed.read_only && !ed.saving;
        let query = self.settings.search.read(cx).text().trim().to_lowercase();
        let id = format!(
            "settings-body-{}-{}-{}-{}",
            scope.api_scope(),
            self.settings.section,
            active.is_some(),
            !query.is_empty()
        );
        let scroll = div()
            .id(SharedString::from(id))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(notices);
        let mut body = col(t).p(t.space(Space::Lg));
        let mut head = row(t);
        let title = match scope {
            ConfigScope::Project => format!(
                "Project · {}",
                key.1.as_deref().unwrap_or("Default repository")
            ),
            ConfigScope::Person => "Personal settings on this host".into(),
            ConfigScope::Organization => "Organization policy".into(),
        };
        head = head.child(super::super::components::heading(title, 16., t));
        if ed.is_dirty() {
            head = head.child(hint("Unsaved changes", t));
        }
        if store.start_preflight.is_some() && scope == ConfigScope::Project {
            head = head.child(
                small_btn(
                    "settings-return-run",
                    "Back to New run",
                    !ed.saving,
                    t,
                    cx.listener(|this, _, _, cx| {
                        this.jump_to_factory_section(FactorySection::StartRun, cx)
                    }),
                )
                .debug_selector(|| "settings-return-run".into()),
            );
        }
        body = body.child(head);
        if let Some(error) = &ed.preview_error {
            body = body.child(
                div()
                    .text_color(t.tone_warning_fg())
                    .child(format!("Cannot resolve effective values. {error}")),
            );
        }
        if scope == ConfigScope::Person && store.active_daemon.is_remote {
            return scroll.child(body);
        }
        let form = match &ed.fields {
            Ok(form) => form,
            Err(error) => {
                return scroll.child(
                    body.child(div().text_color(t.tone_danger_fg()).child(error.clone()))
                        .child(hint(
                            "Open Advanced YAML to correct this layer. Your draft stays here.",
                            t,
                        )),
                )
            }
        };
        if let Some(editor) = active {
            return scroll.child(body.child(self.settings_editor(editor, form, editable, t, cx)));
        }
        if let Some(error) = &self.settings.error {
            body = body.child(div().text_color(t.tone_danger_fg()).child(error.clone()));
        }
        body = body.child(
            div()
                .debug_selector(|| "settings-search".into())
                .child(self.settings.search.clone()),
        );
        let is_policy = scope == ConfigScope::Organization;
        if !is_policy {
            let mut tabs = row(t).gap(t.space(Space::Xxs));
            let mut sections = Vec::new();
            for field in &form.fields {
                if !sections.contains(&field.section.as_str()) {
                    sections.push(field.section.as_str());
                }
            }
            sections.extend(RECORDS.iter().map(|r| r.id().0));
            sections.push("Other");
            for section in sections {
                let id = format!("settings-section-{section}");
                let current = query.is_empty() && self.settings.section == section;
                let name = section.to_string();
                let tab = small_btn(
                    &id,
                    section,
                    true,
                    t,
                    cx.listener(move |this, _, _, cx| {
                        this.settings.section = name.clone();
                        this.settings.switch_scope(cx);
                        cx.notify();
                    }),
                )
                .debug_selector(move || id.clone());
                tabs = tabs.child(
                    tab.border_0()
                        .rounded(t.radius(RadiusStep::Sm))
                        .py(t.space(Space::Xs))
                        .bg(if current {
                            t.control_selected()
                        } else {
                            gpui::transparent_black()
                        })
                        .text_color(if current {
                            t.tone_accent_fg()
                        } else {
                            t.ink_body()
                        })
                        .when(current, |tab| tab.font_weight(gpui::FontWeight::SEMIBOLD)),
                );
            }
            body = body.child(tabs);
        }
        let mut results = 0;
        let other = if is_policy || !query.is_empty() || self.settings.section == "Other" {
            other_fields(form)
        } else {
            Vec::new()
        };
        for field in form.fields.iter().chain(&other) {
            if query.is_empty() {
                if !is_policy && field.section != self.settings.section {
                    continue;
                }
            } else if !format!(
                "{} {} {} {}",
                field.label,
                field.path.join("."),
                field.description,
                field.section
            )
            .to_lowercase()
            .contains(&query)
            {
                continue;
            }
            let value = value_at(&form.values, &field.path);
            body = body.child(self.field_row(field, value, editable, t, cx));
            results += 1;
        }
        if !is_policy {
            for record in RECORDS {
                if query.is_empty() && self.settings.section != record.id().0 {
                    continue;
                }
                if let Some(list) = self.record_list(record, &form.values, &query, editable, t, cx)
                {
                    body = body.child(list);
                    results += 1;
                }
            }
        }
        if results == 0 {
            body = body.child(hint(
                if query.is_empty() {
                    "This layer has no additional properties."
                } else {
                    "No matching settings. Clear the search or choose a section."
                },
                t,
            ));
        }
        scroll.child(body)
    }
}

/// Visit keys outside the registry, including extensions of named records.
/// Each path component remains literal, even if a name contains a period.
fn other_fields(form: &ConfigForm) -> Vec<ConfigField> {
    fn visit(form: &ConfigForm, node: &Value, path: &mut Vec<String>, out: &mut Vec<ConfigField>) {
        if form.fields.iter().any(|f| &f.path == path) {
            return;
        }
        if matches!(path.as_slice(), [key] if key == "version") {
            return;
        }
        if let [group, _, tail @ ..] = path.as_slice() {
            if let Some(r) = RECORDS.iter().find(|r| r.id().1 == group) {
                if (path.len() == 2 && node.is_string())
                    || matches!(tail, [property] if r.fields().iter().any(|(key, ..)| *key == property))
                {
                    return;
                }
            }
        }
        let kind = match node {
            Value::Object(map) => {
                for (name, child) in map {
                    path.push(name.clone());
                    visit(form, child, path, out);
                    path.pop();
                }
                return;
            }
            Value::Array(a) if a.iter().all(Value::is_string) => "list",
            Value::String(_) => "text",
            Value::Number(n) if n.is_u64() => "number",
            Value::Bool(_) => "toggle",
            _ => "json",
        };
        out.push(ConfigField {
            path: path.clone(),
            label: path.join("  ›  "),
            kind: kind.into(),
            section: "Other".into(),
            description: String::new(),
            effective: None,
            rules: None,
            options: Vec::new(),
        });
    }
    let mut fields = Vec::new();
    visit(form, &form.values, &mut Vec::new(), &mut fields);
    fields
}
