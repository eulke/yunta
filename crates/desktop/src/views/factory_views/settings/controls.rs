//! Record and scalar controls share one set of inputs. Buttons change the open
//! editor only, so cancelling also discards list moves and provider changes.

use super::*;
use yunta_domain::settings::ConfigQuantity;

enum ListEdit {
    Add(String),
    Remove(usize),
    Move(usize, usize),
}

fn warning(message: impl Into<SharedString>, t: &DesktopTheme) -> gpui::Div {
    hint(message, t).text_color(t.tone_warning_fg())
}

impl FactoryWorkspaceView {
    fn active_editor(&mut self, cx: &App) -> Option<&mut Editor> {
        self.settings.pending.get_mut(&layer(self.store.read(cx)))
    }

    fn change_list(&mut self, key: &str, op: ListEdit, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor(cx) else {
            return;
        };
        let Some(field) = editor.fields.iter_mut().find(|field| field.key == key) else {
            return;
        };
        let Kind::Reference(reference) = field.kind else {
            return;
        };
        let items = &mut field.names;
        match op {
            ListEdit::Add(name) => {
                if let Err(reason) = reference.validate(&name, items) {
                    self.settings.error = Some(reason.into());
                    cx.notify();
                    return;
                }
                items.push(name);
                field.input.update(cx, |input, cx| input.clear(cx));
            }
            ListEdit::Remove(index) if index < items.len() => {
                items.remove(index);
            }
            ListEdit::Move(from, to) if from < items.len() && to < items.len() => {
                items.swap(from, to)
            }
            _ => return,
        }
        self.settings.error = None;
        cx.notify();
    }

    pub(super) fn field_input(
        key: &str,
        label: &str,
        kind: Kind,
        initial: String,
        layer_key: Layer,
        theme: DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        let multi =
            matches!(kind, Kind::List | Kind::Json | Kind::Script) || initial.contains('\n');
        let placeholder = match kind {
            Kind::List => "One item per line",
            Kind::Reference(_) => "Find or enter a name",
            Kind::Program => "Executable name or path",
            _ => label,
        };
        let input = cx.new(|cx| {
            let mut input = TextInput::new(placeholder, multi, theme, cx)
                .into_form_field(label)
                .with_submit_on_enter(!multi);
            input.reset_text(initial, cx);
            input
        });
        let key = key.to_string();
        cx.subscribe(&input, move |this, _, event, cx| {
            if layer(this.store.read(cx)) != layer_key
                || this.active_section != FactorySection::Settings
            {
                return;
            }
            match event {
                TextInputEvent::Submitted(text) if matches!(kind, Kind::Reference(_)) => {
                    this.change_list(&key, ListEdit::Add(text.clone()), cx);
                }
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
        input
    }

    fn references(
        &self,
        field: &Field,
        reference: Reference,
        form: &ConfigForm,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let choices = reference.choices(form);
        let search = field.text(cx);
        let mut body = col(t).gap(t.space(Space::Xs));
        if form.catalog.is_none() {
            body = body.child(hint(
                "Only local suggestions are available. Check references before launch.",
                t,
            ));
        }
        if reference == Reference::Secret {
            body = body.child(hint("Use names only. Never enter secret values.", t));
        }
        for (index, name) in field.names.iter().enumerate() {
            let position = index + 1;
            let mut line = row(t)
                .max_w(t.scaled(550.))
                .child(format!("{position}. {name}"));
            if !choices.contains(name) {
                line = line.child(warning("Unverified reference", t));
            }
            let before = field.names.get(..index).unwrap_or_default();
            if let Err(reason) = reference.validate(name, before) {
                line = line.child(warning(reason, t));
            }
            line = line.child(div().flex_1());
            for (label, to) in [
                ("Up", index.checked_sub(1)),
                ("Down", Some(index + 1)),
                ("Remove", None),
            ] {
                let id = format!("settings-{}-{label}-{index}", field.key);
                let key = field.key.clone();
                let enabled = label == "Remove" || to.is_some_and(|to| to < field.names.len());
                line = line.child(
                    small_btn(
                        &id,
                        label,
                        editable && enabled,
                        t,
                        cx.listener(move |this, _, _, cx| {
                            let op =
                                to.map_or(ListEdit::Remove(index), |to| ListEdit::Move(index, to));
                            this.change_list(&key, op, cx);
                        }),
                    )
                    .aria_label(format!("{label} · {name} · position {position}"))
                    .debug_selector(move || id.clone()),
                );
            }
            body = body.child(line);
        }
        let selector = format!("settings-field-{}", field.key);
        let mut actions = row(t).child(
            div()
                .flex_1()
                .min_w(t.scaled(160.))
                .debug_selector(move || selector.clone())
                .child(field.input.clone()),
        );
        let key = field.key.clone();
        let input = field.input.clone();
        let id = format!("settings-{}-add", field.key);
        actions = actions.child(
            small_btn(
                &id,
                "Add name",
                editable && !search.is_empty(),
                t,
                cx.listener(move |this, _, window, cx| {
                    this.change_list(&key, ListEdit::Add(input.read(cx).text().to_string()), cx);
                    input.focus_handle(cx).focus(window, cx);
                }),
            )
            .debug_selector(move || id.clone()),
        );
        body = body.child(actions);
        if !search.is_empty() {
            if let Err(reason) = reference.validate(search, &field.names) {
                body = body.child(warning(reason, t));
            } else if !choices.contains(search) {
                body = body.child(hint(
                    "A manual name can stay in the draft. Check it before launch.",
                    t,
                ));
            }
        }
        let query = search.to_lowercase();
        let mut candidates = row(t);
        let mut found = false;
        for name in choices {
            // A space typed after a whole name still finds it.
            if reference.validate(&name, &field.names).is_err()
                || !format!("{name} ").to_lowercase().contains(&query)
            {
                continue;
            }
            let label = name.clone();
            let id = format!("settings-add-{}-{name}", field.key);
            let key = field.key.clone();
            let input = field.input.clone();
            candidates = candidates.child(
                small_btn(
                    &id,
                    &label,
                    editable,
                    t,
                    cx.listener(move |this, _, window, cx| {
                        this.change_list(&key, ListEdit::Add(name.clone()), cx);
                        input.focus_handle(cx).focus(window, cx);
                    }),
                )
                .aria_label(format!("Add {label}"))
                .debug_selector(move || id.clone()),
            );
            found = true;
        }
        if found {
            body.child(candidates)
        } else {
            body.child(hint(
                "No more matching names. You can add a name manually.",
                t,
            ))
        }
    }

    fn arguments(
        &self,
        field: &Field,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let mut body = col(t).gap(t.space(Space::Xs));
        let executable = field.text(cx);
        if executable.split_whitespace().count() > 1 {
            body = body.child(warning(
                "This entire path is one executable. Put flags and other arguments below.",
                t,
            ));
        }
        for (idx, input) in field.arguments.iter().enumerate() {
            let id = format!("settings-{}-argument-{idx}", field.key);
            let key = field.key.clone();
            body = body.child(
                row(t)
                    .child(hint(format!("Argument {}", idx + 1), t))
                    .child(
                        div()
                            .flex_1()
                            .min_w(t.scaled(150.))
                            .debug_selector(move || id.clone())
                            .child(input.clone()),
                    )
                    .child(
                        small_btn(
                            &format!("remove-{}-{idx}", field.key),
                            "Remove",
                            editable,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                if let Some(field) = this
                                    .active_editor(cx)
                                    .and_then(|e| e.fields.iter_mut().find(|f| f.key == key))
                                {
                                    if idx < field.arguments.len() {
                                        field.arguments.remove(idx);
                                    }
                                }
                                this.settings.error = None;
                                cx.notify();
                            }),
                        )
                        .aria_label(format!("Remove argument {}", idx + 1)),
                    ),
            );
        }
        let id = format!("settings-add-{}-argument", field.key);
        let key = field.key.clone();
        body.child(
            row(t).child(
                small_btn(
                    &id,
                    "Add argument",
                    editable,
                    t,
                    cx.listener(move |this, _, window, cx| {
                        let store = this.store.read(cx);
                        let input = Self::field_input(
                            "argument",
                            "Argument",
                            Kind::Text,
                            String::new(),
                            layer(store),
                            store.theme,
                            cx,
                        );
                        if let Some(field) = this
                            .active_editor(cx)
                            .and_then(|e| e.fields.iter_mut().find(|f| f.key == key))
                        {
                            input.focus_handle(cx).focus(window, cx);
                            field.arguments.push(input);
                        }
                        cx.notify();
                    }),
                )
                .debug_selector(move || id.clone()),
            ),
        )
    }

    fn quantity_controls(
        &self,
        field: &Field,
        spec: &ConfigField,
        t: &DesktopTheme,
        editable: bool,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let mut section = col(t)
            .gap(t.space(Space::Xs))
            .children(guidance(spec).into_iter().map(|message| hint(message, t)));
        let Some(q) = quantity(spec) else {
            return section;
        };
        let raw = field.text(cx);
        let mut buttons = row(t);
        for unit in units(q) {
            let id = format!("settings-unit-{unit}");
            let input = field.input.clone();
            let value = single_amount(raw).map(|number| format!("{number}{unit}"));
            let active = value.as_deref() == Some(raw);
            let btn = small_btn(
                &id,
                unit,
                editable && value.is_some(),
                t,
                cx.listener(move |this, _, window, cx| {
                    if let Some(value) = &value {
                        input.update(cx, |i, cx| i.set_text(value.clone(), cx));
                        input.focus_handle(cx).focus(window, cx);
                        this.settings.error = None;
                        cx.notify();
                    }
                }),
            )
            .debug_selector(move || id.clone());
            buttons = buttons.child(selected(btn, active, t));
        }
        section = section.child(buttons);
        if let Ok(n) = magnitude(q, raw) {
            let unit = match q {
                ConfigQuantity::Duration => Some("seconds"),
                ConfigQuantity::Bytes => Some("bytes"),
                // Both are written the way the whole product reads them.
                ConfigQuantity::Money | ConfigQuantity::Tokens => None,
            };
            section = section.children(unit.map(|unit| hint(format!("{n} {unit}"), t)));
        }
        section
    }

    fn field_choices(
        &self,
        field: &Field,
        options: Vec<String>,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let key = field.key.as_str();
        let current = match (key, field.text(cx)) {
            ("report", "") => "none",
            (_, value) => value,
        };
        let mut choices = row(t);
        for (idx, value) in distinct(options).enumerate() {
            let id = format!("settings-choice-{key}-{idx}");
            let chosen = current == value;
            let label = match (key, value.as_str()) {
                ("cli", "") => "ACP",
                ("report", "none") => "None",
                ("report", "junit_xml") => "JUnit XML",
                ("loads", "run") => "Run",
                ("loads", "person") => "Person",
                (_, "") => continue,
                _ => &value,
            }
            .to_owned();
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
            .aria_label(format!("{} · {label}", field.label))
            .debug_selector(move || id.clone());
            choices = choices.child(selected(btn, chosen, t));
        }
        choices
    }

    fn reset_input(&self, field: &Field, t: &DesktopTheme, cx: &Context<Self>) -> impl IntoElement {
        let input = field.input.clone();
        small_btn(
            &format!("settings-reset-{}", field.key),
            "Reset",
            true,
            t,
            cx.listener(move |this, _, _, cx| {
                input.update(cx, |input, cx| input.clear(cx));
                this.settings.error = None;
                cx.notify();
            }),
        )
        .aria_label(format!("Reset {}", field.label))
        .border_0()
        .text_color(t.ink_muted())
        .bg(gpui::transparent_black())
    }

    pub(super) fn settings_editor(
        &self,
        editor: &Editor,
        form: &ConfigForm,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let mut body = col(t).child(
            row(t)
                .child(crate::views::components::heading(
                    editor.title.clone(),
                    16.,
                    t,
                ))
                .child(hint("Apply updates the draft. Save writes the layer.", t)),
        );
        if let Some(message) = &self.settings.error {
            body = body.child(
                div()
                    .id("settings-problem")
                    .role(gpui::Role::Alert)
                    .aria_label(message.clone())
                    .text_color(t.tone_danger_fg())
                    .child(message.clone()),
            );
        }
        if let Editing::Line(_, fields) = &editor.editing {
            // Every amount of a line says the same of itself.
            let says = fields
                .first()
                .map(|field| hint(field.description.clone(), t));
            body = body.children(says);
        }
        for field in &editor.fields {
            let key = field.key.as_str();
            let mut group = if field.kind == Kind::Toggle || key == "cli" {
                row(t).gap(t.space(Space::Sm))
            } else {
                col(t).gap(t.space(Space::Xs))
            };
            let mut options = Vec::new();
            let current = field.text(cx);
            let mut show_input = true;
            if key == "acp" && !editor.text("cli", cx).is_empty() {
                if !current.is_empty() || !field.arguments.is_empty() {
                    body = body.child(warning(
                        "Applying a CLI removes the ACP program. Select ACP to keep it.",
                        t,
                    ));
                }
                continue;
            }
            if !matches!(editor.editing, Editing::Single(_)) {
                group = group.child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(field.label.clone()),
                );
            }
            if field.kind == Kind::Toggle {
                // A command owns its flags. An omitted flag is off and stays
                // omitted until the person operates its switch.
                let input = field.input.clone();
                let on = current == "true";
                group = group.child(switch::on_off(
                    key,
                    &field.label,
                    on,
                    (!editable).then_some("Read only"),
                    t,
                    cx.listener(move |this, _, _, cx| {
                        input.update(cx, |input, cx| input.set_text((!on).to_string(), cx));
                        this.settings.error = None;
                        cx.notify();
                    }),
                ));
                if editable && !current.is_empty() {
                    group = group.child(self.reset_input(field, t, cx));
                }
                body = body.child(group);
                continue;
            }
            if let Kind::Reference(kind) = field.kind {
                body = body.child(group.child(self.references(field, kind, form, editable, t, cx)));
                continue;
            }
            match key {
                "name" => {
                    group = group.child(hint(
                        "Use lowercase letters, digits and hyphens, such as check-tests.",
                        t,
                    ))
                }
                "cli" => {
                    show_input = false;
                    options.push(String::new());
                    options.extend(KnownCli::ALL.iter().map(|c| c.profile().id.to_owned()));
                }
                "agent_profile" => {
                    options = role_assignments::profiles(form);
                    show_input = form.catalog.is_none();
                    if !show_input && options.is_empty() {
                        group =
                            group.child(hint("Add an agent profile before assigning a role.", t));
                    }
                }
                "report" => {
                    show_input = false;
                    options.extend(["none".into(), "junit_xml".into()]);
                }
                "loads" => {
                    show_input = false;
                    options.extend(["run".into(), "person".into()]);
                    if current.is_empty() {
                        group = group.child(hint("Follows the session setting.", t));
                    }
                }
                "environment" => {
                    if let Some(catalog) = &form.catalog {
                        options.extend(catalog.environments.iter().cloned());
                        if !current.is_empty() && !catalog.environments.iter().any(|e| e == current)
                        {
                            group = group.child(warning(
                                "Unknown environment. Check the name before launch.",
                                t,
                            ));
                        } else if catalog.environments.is_empty() {
                            group = group.child(hint(
                                "No environments in this draft. You can enter a name manually.",
                                t,
                            ));
                        }
                    }
                }
                "command" if matches!(editor.editing, Editing::Record(Record::Provider, _)) => {
                    group = group.child(hint(
                        "An override runs instead of the selected CLI or ACP program.",
                        t,
                    ));
                }
                _ => {}
            }
            if field.kind == Kind::List {
                group = group.child(hint("One item per line", t));
            }
            if show_input {
                let selector = format!("settings-field-{key}");
                group = group.child(
                    div()
                        .debug_selector(move || selector.clone())
                        .child(field.input.clone()),
                );
            }
            if field.kind == Kind::Program {
                group = group.child(self.arguments(field, editable, t, cx));
            }
            if let Editing::Single(spec) = &editor.editing {
                let spec = form
                    .fields
                    .iter()
                    .find(|f| f.path == spec.path)
                    .unwrap_or(spec);
                group = group.child(self.quantity_controls(field, spec, t, editable, cx));
            }
            let reset = editable
                && !current.is_empty()
                && matches!(key, "environment" | "report" | "loads");
            if !options.is_empty() || reset {
                let mut choices = self.field_choices(field, options, editable, t, cx);
                if reset {
                    choices = choices.child(self.reset_input(field, t, cx));
                }
                group = group.child(choices);
            }
            body = body.child(group);
        }
        body
    }
}
