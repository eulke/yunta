//! Native controls for one configuration layer. A field editor holds incomplete
//! input until Apply. Only a validated patch enters the shared YAML draft.
//! The daemon supplies effective values for display and owns the checked save.

mod agent_profiles;
mod choices;
mod controls;
mod editor;
mod leeway;
mod lines;
mod written;

use super::*;
use crate::workspace::{ConfigScopeEditorState, SettingsAt};
use agent_profiles::Place;
pub(in crate::views::factory_views) use agent_profiles::{AgentProfileEdits, AgentProfilesView};
use choices::*;
pub(in crate::views::factory_views) use leeway::{LeewayEdit, LeewayView};
use lines::{empty_means, inherited, lines_of, AmountLine, LimitPart};
use serde_json::Value;
use yunta_domain::config::{AgentProfile, KnownCli};
use yunta_domain::settings::{ConfigEdit, ConfigField, ConfigForm};
use yunta_protocol::methods::ProjectUsageView;
use yunta_render::role_assignments;

type Layer = (ConfigScope, Option<String>);

/// The section of the table of agent profiles.
const AGENT_PROFILES: &str = "Agent profiles";

/// The section of what runs may use of the machine and of the providers.
const LIMITS: &str = "Limits";

fn layer(s: &DesktopStore) -> Layer {
    let scope = s.active_settings_scope;
    (scope, s.config_target(scope))
}

pub(super) struct Panel {
    search: Entity<TextInput>,
    pub(super) scope_focus: FocusHandle,
    section: String,
    pub(super) advanced: bool,
    pending: BTreeMap<Layer, Editor>,
    error: Option<String>,
}

impl Panel {
    pub(super) fn new(theme: DesktopTheme, cx: &mut Context<FactoryWorkspaceView>) -> Self {
        let search = cx.new(|cx| {
            TextInput::new("Find a setting or profile", false, theme, cx)
                .into_form_field("Find a setting or profile")
        });
        cx.subscribe(&search, |_, field, event, cx| {
            if matches!(event, TextInputEvent::Cancelled) {
                field.update(cx, |i, cx| i.clear(cx));
            }
            cx.notify();
        })
        .detach();
        Self {
            search,
            scope_focus: cx.focus_handle().tab_stop(true),
            section: "General".into(),
            advanced: false,
            pending: BTreeMap::new(),
            error: None,
        }
    }

    /// The words of the search, which look in every section.
    fn query(&self, cx: &App) -> String {
        self.search.read(cx).text().trim().to_lowercase()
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
                for input in std::iter::once(&field.input).chain(&field.arguments) {
                    input.update(cx, |i, _| {
                        i.set_theme(t);
                        i.set_disabled(disabled, None);
                    });
                }
            }
        }
    }

    pub(super) fn switch_scope(&mut self, cx: &mut Context<FactoryWorkspaceView>) {
        self.advanced = false;
        self.search.update(cx, |i, cx| i.clear(cx));
        self.error = None;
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
    Script,
    Program,
    Reference(Reference),
    List,
    Toggle,
    Choice,
    Json,
}

impl Kind {
    fn of(field: &ConfigField) -> Self {
        if field.path == ["guards"] {
            return Self::Reference(Reference::Guard);
        }
        match field.kind.as_str() {
            "number" => Self::Number,
            "toggle" => Self::Toggle,
            "list" if field.path.last().is_some_and(|key| key == "exec") => Self::Program,
            "list" => Self::List,
            "select" => Self::Choice,
            "json" => Self::Json,
            _ => Self::Text,
        }
    }

    fn parse(self, raw: &str) -> Result<Value, String> {
        match self {
            Self::Number if !raw.trim().bytes().all(|b| b.is_ascii_digit()) => {
                Err("Enter a nonnegative whole number.".into())
            }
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
            Self::Json => serde_json::from_str(raw).map_err(|_| "Enter valid JSON.".to_owned()),
            _ => Ok(Value::String(raw.into())),
        }
    }
}

#[derive(Clone, Copy)]
enum Record {
    Assignment,
    Command,
    Provider,
    Mcp,
}

impl Record {
    fn id(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Assignment => (
                role_assignments::SECTION,
                role_assignments::KEY,
                "role assignment",
            ),
            Self::Command => ("Commands", "commands", "command"),
            Self::Provider => ("Providers", "providers", "provider"),
            Self::Mcp => ("MCP", "mcp", "MCP server"),
        }
    }

    fn fields(self) -> &'static [(&'static str, &'static str, Kind)] {
        match self {
            Self::Assignment => &[("agent_profile", "Agent profile", Kind::Text)],
            Self::Command => &[
                ("cmd", "Command", Kind::Script),
                ("environment", "Environment", Kind::Text),
                ("network", "Network hosts", Kind::List),
                (
                    "secrets",
                    "Secret names",
                    Kind::Reference(Reference::Secret),
                ),
                ("repeatable", "Repeatable", Kind::Toggle),
                ("flake_sensitive", "Sensitive to flaky tests", Kind::Toggle),
            ],
            Self::Provider => &[
                ("cli", "Launch with", Kind::Choice),
                ("acp", "ACP executable", Kind::Program),
                ("command", "Override executable (optional)", Kind::Program),
                ("hosts", "Network hosts", Kind::List),
            ],
            Self::Mcp => &[
                (
                    "url",
                    "Server URL (leave blank for a local command)",
                    Kind::Text,
                ),
                ("command", "Local executable", Kind::Program),
                ("hosts", "Network hosts", Kind::List),
                (
                    "secrets",
                    "Secret names",
                    Kind::Reference(Reference::Secret),
                ),
            ],
        }
    }
}

const RECORDS: [Record; 4] = [
    Record::Assignment,
    Record::Provider,
    Record::Command,
    Record::Mcp,
];

#[derive(Clone)]
enum Editing {
    Single(Box<ConfigField>),
    /// The amounts that share the line of this name.
    Line(String, Vec<ConfigField>),
    Record(Record, Option<String>),
}

struct Field {
    key: String,
    label: String,
    input: Entity<TextInput>,
    kind: Kind,
    original: Option<Value>,
    names: Vec<String>,
    arguments: Vec<Entity<TextInput>>,
}

struct Editor {
    title: String,
    source: String,
    editing: Editing,
    fields: Vec<Field>,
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
    btn.aria_toggled(if selected {
        gpui::Toggled::True
    } else {
        gpui::Toggled::False
    })
    .when(selected, |b| {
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
            cx.listener(move |this, _, window, cx| {
                if !this.settings.advanced
                    && !this.agent_profiles.update(cx, |agent_profiles, cx| {
                        agent_profiles.apply_identity(window, cx)
                    })
                {
                    return;
                }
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

    /// Whether the agent profiles of the layer are on the page: their section, or a search over all.
    fn shows_agent_profiles(&self, store: &DesktopStore, cx: &App) -> bool {
        self.active_section == FactorySection::Settings
            && store.active_settings_scope != ConfigScope::Organization
            && !self.settings.advanced
            && !self.settings.editing(store)
            && (self.settings.section == AGENT_PROFILES || !self.settings.query(cx).is_empty())
    }

    /// Whether the page is the section of how far a step goes by itself.
    fn is_on_the_leeway(&self, store: &DesktopStore, cx: &App) -> bool {
        let editor = store.config_editors.get(&store.active_settings_scope);
        let form = editor.and_then(|editor| editor.fields.as_ref().ok());
        let mut fields = form.into_iter().flat_map(|form| &form.fields);
        let of_it = fields.find(|field| field.leeway.is_some());
        self.settings.query(cx).is_empty()
            && of_it.is_some_and(|field| field.section == self.settings.section)
    }

    /// Tells the agent profiles and the leeway where they are before the page paints.
    pub(super) fn place_agent_profiles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_open = self.active_section == FactorySection::Settings;
        let at = is_open.then(|| self.store.update(cx, |s, _| s.settings_at.take()));
        if let Some(at) = at.flatten() {
            if let SettingsAt::FallbacksOf(agent_profile) = at {
                self.agent_profiles.update(cx, |agent_profiles, _| {
                    agent_profiles.opens_fallbacks_of(agent_profile)
                });
            }
            self.settings.section = AGENT_PROFILES.into();
            self.settings.advanced = false;
            self.settings
                .search
                .update(cx, |search, cx| search.clear(cx));
        }
        let store = self.store.read(cx);
        let width = super::super::components::pane_width(store, self.origin, window);
        let place = Place {
            shows: self.shows_agent_profiles(store, cx),
            width,
            query: self.settings.query(cx),
        };
        let on_its_page = self.is_on_the_leeway(store, cx);
        self.leeway
            .update(cx, |leeway, cx| leeway.paints_in(width, on_its_page, cx));
        self.agent_profiles.update(cx, |agent_profiles, cx| {
            agent_profiles.paints_at(place, window, cx)
        });
    }

    pub(super) fn edit_agent_profiles(
        &mut self,
        edits: &AgentProfileEdits,
        cx: &mut Context<Self>,
    ) {
        self.patch_settings(edits.edits.clone(), cx);
        if self.settings.error.is_some() {
            self.agent_profiles.update(cx, |agent_profiles, cx| {
                agent_profiles.read_again(edits, cx)
            });
        }
    }

    pub(super) fn edit_leeway(&mut self, edit: &LeewayEdit, cx: &mut Context<Self>) {
        self.patch_settings(vec![edit.edit.clone()], cx);
        // It is said where it is written, and nothing a person wrote is lost.
        if let Some(why) = self.settings.error.take() {
            let on = edit.on.clone();
            self.leeway
                .update(cx, |leeway, cx| leeway.is_refused(on, why, cx));
        }
    }

    /// The draft of `scope` with any open identity and new agent profile. Keep both if the patch fails.
    pub(super) fn draft_to_save(
        &mut self,
        scope: ConfigScope,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let edits = self
            .agent_profiles
            .update(cx, |agent_profiles, cx| agent_profiles.finish(cx))?;
        if !edits.is_empty() {
            self.patch_settings(edits, cx);
        }
        if self.settings.error.is_some() {
            return None;
        }
        self.agent_profiles
            .update(cx, |agent_profiles, cx| agent_profiles.accepted(cx));
        let editor = self.store.read(cx).config_editors.get(&scope)?;
        Some(editor.draft_source.clone())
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
                let initial = value_at(&form.values, &field.path).cloned();
                specs.push((
                    "value".into(),
                    field.label.clone(),
                    Kind::of(field),
                    initial,
                ));
                field.label.clone()
            }
            Editing::Line(name, fields) => {
                for field in fields {
                    let initial = value_at(&form.values, &field.path).cloned();
                    let key = field.path.join(".");
                    specs.push((key, field.label.clone(), Kind::Text, initial));
                }
                name.clone()
            }
            Editing::Record(record, name) => {
                let (_, group, noun) = record.id();
                let old = name
                    .as_ref()
                    .and_then(|name| form.values.get(group)?.get(name));
                if name.is_none() {
                    let label = if matches!(record, Record::Assignment) {
                        "Workflow role"
                    } else {
                        "Name"
                    };
                    specs.push(("name".into(), label.into(), Kind::Text, None));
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
                        .cloned();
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
            let mut names = Vec::new();
            let mut arguments = Vec::new();
            let mut items = original
                .as_ref()
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            let initial = match kind {
                Kind::Reference(_) => {
                    names.extend(items.map(String::from));
                    String::new()
                }
                Kind::Program => {
                    let executable = items.next().unwrap_or_default().to_string();
                    for argument in items {
                        arguments.push(Self::field_input(
                            "argument",
                            "Argument",
                            Kind::Text,
                            argument.to_string(),
                            key.clone(),
                            theme,
                            cx,
                        ));
                    }
                    executable
                }
                _ => original.as_ref().map(as_text).unwrap_or_default(),
            };
            let input = Self::field_input(&id, &label, kind, initial, key.clone(), theme, cx);
            if let Editing::Line(name, amounts) = &editing {
                let mut amounts = amounts.iter();
                let amount = amounts.find(|field| field.path.join(".") == id);
                let left_empty = amount.map(|field| {
                    let above = inherited(field).map(|raw| format!("{raw}, inherited"));
                    above.unwrap_or_else(|| empty_means(field).to_string())
                });
                input.update(cx, |input, cx| {
                    input.set_form_label(&format!("{name}, {label}"), cx);
                    input.set_placeholder(left_empty.unwrap_or_default());
                });
            }
            fields.push(Field {
                key: id,
                label,
                input,
                kind,
                original,
                names,
                arguments,
            });
        }
        if let Some(first) = fields.iter().find(|f| {
            !matches!(f.kind, Kind::Choice | Kind::Toggle)
                && (f.key != "acp" || f.original.is_some())
        }) {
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
        if edits.is_empty() {
            self.cancel_setting(cx);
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
        let rules = field.rules.as_ref();
        let inherited = rules.and_then(|r| r.inherited.as_deref());
        let origin = rules.and_then(|r| r.origin.as_deref());
        let effective = field.effective.as_deref();
        if value.is_none() {
            let mut status = origin.map_or_else(
                || "Inherited".into(),
                |from| format!("Inherited from {from}"),
            );
            if let Some(v) = inherited.or(effective) {
                status.push_str(&format!(" · {}", format_choice(field, v)));
            }
            title = title.child(hint(status, t));
        } else if let Some(raw) = inherited {
            let source = origin.unwrap_or("Inherited");
            title = title.child(hint(format!("{source} · {}", format_choice(field, raw)), t));
        }
        if let Some(resolved) = effective {
            if value.is_some_and(|v| !matches_effective(field, v, resolved))
                || (value.is_none() && inherited.is_some_and(|v| v != resolved))
            {
                let label = if resolved.is_empty() && field.path == ["env", "pass"] {
                    "No environment variables pass through".to_string()
                } else {
                    format!("Effective · {}", format_choice(field, resolved))
                };
                title = title.child(hint(label, t).text_color(t.tone_warning_fg()));
            }
        }
        let line = col(t)
            .flex_initial()
            .flex_grow(1.)
            .flex_basis(t.scaled(260.))
            .gap(t.space(Space::Xxs))
            .child(title)
            .children(guidance(field).into_iter().map(|text| hint(text, t)));
        let mut controls = row(t);
        let kind = Kind::of(field);
        let options = if !editable {
            Vec::new()
        } else if kind == Kind::Toggle {
            vec!["true".to_string(), "false".to_string()]
        } else {
            field.options.clone()
        };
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
                            this.begin_edit(Editing::Single(Box::new(spec.clone())), window, cx)
                        }),
                    )
                    .debug_selector(move || id.clone()),
                );
            }
        } else {
            if let Some(current) = value.filter(|v| !options.contains(&as_text(v))) {
                controls = controls.child(hint(format!("Set here · {}", as_text(current)), t));
            }
            for option in options {
                let path = field.path.clone();
                let label = format_choice(field, &option);
                let id = format!("settings-set-{key}-{option}");
                let Ok(choice) = kind.parse(&option) else {
                    continue;
                };
                let active = value == Some(&choice);
                let reason = rules.and_then(|r| r.blocked.get(&option));
                let button = small_btn(
                    &id,
                    &label,
                    reason.is_none(),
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
                .aria_label(format!("{} · {label}", field.label))
                .when_some(reason, |btn, message| btn.aria_description(message.clone()))
                .debug_selector(move || id.clone());
                controls = controls.child(selected(button, active, t));
            }
        }
        if editable && (value.is_some() || kind == Kind::Toggle) {
            if kind == Kind::Toggle {
                let label = inherited.map_or_else(
                    || "Inherit".into(),
                    |v| format!("Inherit · {}", format_choice(field, v)),
                );
                let path = field.path.clone();
                let id = format!("settings-reset-{key}");
                let button = small_btn(
                    &id,
                    &label,
                    true,
                    t,
                    cx.listener(move |this, _, _, cx| {
                        this.patch_settings(vec![ConfigEdit::Unset { path: path.clone() }], cx);
                    }),
                )
                .aria_label(format!("{} · {label}", field.label))
                .debug_selector(move || id.clone());
                controls = controls.child(selected(button, value.is_none(), t));
            } else {
                controls = controls.child(self.reset_button(field.path.clone(), "Reset", t, cx));
            }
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
        let show_group = query.is_empty()
            || section.to_lowercase().contains(query)
            || label.contains(query)
            || group.contains(query)
            || record
                .fields()
                .iter()
                .any(|(key, label, _)| key.contains(query) || label.to_lowercase().contains(query));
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
        if matches!(record, Record::Assignment) {
            return show_group.then(|| body.child(hint(role_assignments::GUIDE, t)));
        }
        for (name, value) in values[group].as_object().into_iter().flatten() {
            let summary = match record {
                Record::Assignment => String::new(),
                Record::Command => value["environment"]
                    .as_str()
                    .map(|name| format!("Environment · {name}"))
                    .unwrap_or_default(),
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
            let message = format!("No {} in this layer.", section.to_lowercase());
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
        let query = self.settings.query(cx);
        let id = format!(
            "settings-body-{}-{}-{}-{}",
            scope.api_scope(),
            self.settings.section,
            active.is_some(),
            !query.is_empty()
        );
        let scroll = div()
            .id(SharedString::from(id))
            .role(gpui::Role::TabPanel)
            .aria_label(format!("{} settings", scope.label()))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .debug_selector(|| "settings-body".into())
            .when(self.shows_agent_profiles(store, cx), |page| {
                page.track_scroll(self.agent_profiles.read(cx).page())
            })
            .when_some(self.leeway.read(cx).page(), |page, scroll| {
                page.track_scroll(scroll)
            })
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
        if ed.is_dirty() || self.agent_profiles.read(cx).has_identity_edit(cx) {
            head = head.child(hint("Unsaved changes", t));
        }
        if store.new_run().is_some() && scope == ConfigScope::Project {
            head = head.child(
                small_btn(
                    "settings-return-run",
                    "Back to New run",
                    !ed.saving,
                    t,
                    cx.listener(|this, _, _, cx| this.open_section(FactorySection::NewRun, cx)),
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
            let of_the_leeway = form.fields.iter().find(|field| field.leeway.is_some());
            let of_the_leeway = of_the_leeway.map(|field| field.section.as_str());
            let mut sections = Vec::new();
            for section in form
                .fields
                .iter()
                .take(1)
                .map(|field| field.section.as_str())
                .chain([AGENT_PROFILES])
                .chain(RECORDS.iter().map(|record| record.id().0))
                .chain(
                    form.fields
                        .iter()
                        .skip(1)
                        .map(|field| field.section.as_str()),
                )
                .chain(["Other"])
            {
                if !sections.contains(&section) {
                    sections.push(section);
                }
            }
            for section in sections {
                let id = format!("settings-section-{section}");
                let current = query.is_empty() && self.settings.section == section;
                let name = section.to_string();
                let is_unfinished = (section == AGENT_PROFILES
                    && self.agent_profiles.read(cx).is_unfinished(cx))
                    || (Some(section) == of_the_leeway && self.leeway.read(cx).is_unfinished(cx));
                let label = if is_unfinished {
                    format!("{section} · unfinished")
                } else {
                    section.to_string()
                };
                let tab = small_btn(
                    &id,
                    &label,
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
        let mut last_part = None;
        let mut other = if is_policy || !query.is_empty() || self.settings.section == "Other" {
            other_fields(form)
        } else {
            Vec::new()
        };
        if !is_policy && (!query.is_empty() || self.settings.section == role_assignments::SECTION) {
            other.extend(role_assignments::fields(form));
        }
        let is_limits = query.is_empty() && !is_policy && self.settings.section == LIMITS;
        let mut fields: Vec<&ConfigField> = form.fields.iter().chain(&other).collect();
        if is_limits {
            fields.sort_by_key(|field| LimitPart::of(field));
        }
        let is_shown = |field: &&ConfigField| {
            if query.is_empty() {
                return is_policy || field.section == self.settings.section;
            }
            let part = (field.section == LIMITS).then(|| LimitPart::of(field).title());
            let options = field.leeway.iter().flat_map(|leeway| &leeway.options);
            let path = field.path.join(".");
            let words = [
                field.row.as_deref().unwrap_or_default(),
                &field.label,
                &path,
                &field.description,
                &field.section,
                part.unwrap_or_default(),
            ];
            let words = words
                .into_iter()
                .chain(options.map(|way| way.name.as_str()));
            let words: Vec<&str> = words.collect();
            words.join(" ").to_lowercase().contains(&query)
        };
        for line in lines_of(fields) {
            let Some(first) = line.first().filter(|_| line.iter().any(is_shown)) else {
                continue;
            };
            let part = is_limits.then(|| LimitPart::of(first));
            if part != last_part {
                let title = part.map(LimitPart::title).unwrap_or_default();
                body = body.child(super::super::components::heading(title, 15., t));
                last_part = part;
            }
            body = body.child(match &first.row {
                Some(name) => {
                    let fields = &line;
                    self.amount_line(AmountLine { name, fields }, ed, form, editable, t, cx)
                }
                None if first.leeway.is_some() => div().child(self.leeway.clone()),
                None => {
                    let value = value_at(&form.values, &first.path);
                    self.field_row(first, value, editable, t, cx)
                }
            });
            results += 1;
        }
        if query.is_empty() && self.settings.section == "Prices" && !is_policy {
            body = body.child(
                row(t)
                    .child(hint("To set the price of a model that has none, open", t))
                    .child(
                        small_btn(
                            "settings-open-providers",
                            "Providers",
                            true,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.open_section(FactorySection::Providers, cx);
                            }),
                        )
                        .debug_selector(|| "settings-open-providers".into()),
                    ),
            );
        }
        if self.shows_agent_profiles(store, cx) && self.agent_profiles.read(cx).is_found(cx) {
            body = body.child(self.agent_profiles.clone());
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
        let is_in_table =
            |group: &str, key: &str| group == "agent_profiles" && AgentProfile::KEYS.contains(&key);
        if matches!(path.as_slice(), [key] if key == "version")
            || matches!(path.as_slice(), [group, _, key] if is_in_table(group, key))
        {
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
                if matches!(path.as_slice(), [group, _, key] if group == "providers" && key == "gateway")
                    && !map.contains_key("access")
                {
                    path.push("access".into());
                    visit(form, &Value::String("public".into()), path, out);
                    path.pop();
                }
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
        let (kind, options, description) = match path.as_slice() {
            [group, _, gateway, property]
                if group == "providers" && gateway == "gateway" && property == "access" =>
            {
                (
                    "select",
                    vec!["public".into(), "private".into()],
                    "Public uses internet hosts. Private allows private networks and loopback.",
                )
            }
            _ => (kind, Vec::new(), ""),
        };
        out.push(ConfigField {
            path: path.clone(),
            row: None,
            label: path.join("  ›  "),
            kind: kind.into(),
            section: "Other".into(),
            description: description.into(),
            effective: None,
            options,
            rules: None,
            leeway: None,
        });
    }
    let mut fields = Vec::new();
    visit(form, &form.values, &mut Vec::new(), &mut fields);
    fields
}

#[cfg(test)]
mod tests;
