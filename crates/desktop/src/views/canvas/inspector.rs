//! The inspector keeps an unapplied form bound to the workflow source that opened it.
//! Apply checks the original source and commits one undo step, including reroutes.
//! The fields stay mounted through an interruption so selection and input methods survive.

use super::{
    section_heading, toolbar_btn, CanvasGateOption, CanvasNode, DesktopTheme, TextInput,
    WorkflowCanvasView, WorkflowEdit,
};
use crate::actions::PRIMARY_MOD_LABEL;
use crate::workspace::StatusNotice;
use gpui::{div, prelude::*, App, Context, Entity, Focusable, KeyDownEvent, Window};
use surco_tokens::{Space, TypeRole};
use yunta_domain::id::NodeId;
use yunta_domain::workflow::FailureRoute;

#[derive(Clone)]
pub(super) enum Target {
    Property {
        node: Option<String>,
        key: String,
        value: Option<String>,
    },
    Option {
        gate: String,
        choice: Option<CanvasGateOption>,
    },
    Failure {
        node: String,
        rule: Option<(String, FailureRoute)>,
    },
    Dependency {
        node: String,
        from: Option<String>,
    },
}

impl Target {
    fn heading(&self) -> String {
        match self {
            Self::Property { node, key, .. } => {
                format!("{} · {key}", node.as_deref().unwrap_or("Workflow"))
            }
            Self::Option { gate, .. } => format!("{gate} · Gate option"),
            Self::Failure { node, .. } => format!("{node} · On failure"),
            Self::Dependency { node, .. } => format!("{node} · Run after"),
        }
    }

    fn fields(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::Property { key, value, .. } => {
                let mut fields = vec![];
                if key.is_empty() {
                    fields.push(("Key", String::new()));
                }
                fields.push(("Value", value.clone().unwrap_or_default()));
                fields
            }
            Self::Option { choice, .. } => {
                let choice = choice.as_ref();
                vec![
                    ("Label", choice.map(|o| o.label.clone()).unwrap_or_default()),
                    ("ID", choice.map(|o| o.id.clone()).unwrap_or_default()),
                    (
                        "Target",
                        choice.and_then(|o| o.to.clone()).unwrap_or_default(),
                    ),
                    (
                        "Maximum",
                        choice
                            .and_then(|o| o.max)
                            .map(|v| v.to_string())
                            .unwrap_or_default(),
                    ),
                    (
                        "Requires",
                        choice.and_then(|o| o.requires.clone()).unwrap_or_default(),
                    ),
                    (
                        "Fits",
                        choice.and_then(|o| o.fits.clone()).unwrap_or_default(),
                    ),
                ]
            }
            Self::Failure { rule, .. } => {
                let (action, to, max) = match rule.as_ref().map(|(_, route)| route) {
                    Some(FailureRoute::Retry { max }) => ("retry", String::new(), max.to_string()),
                    Some(FailureRoute::To { target, max }) => {
                        ("to", target.to_string(), max.to_string())
                    }
                    Some(FailureRoute::Ask) | None => ("ask", String::new(), String::new()),
                };
                vec![
                    (
                        "Pattern",
                        rule.as_ref()
                            .map(|(pattern, _)| pattern.clone())
                            .unwrap_or_default(),
                    ),
                    ("Action", action.into()),
                    ("Target", to),
                    ("Maximum", max),
                ]
            }
            Self::Dependency { from, .. } => {
                vec![("Upstream node", from.clone().unwrap_or_default())]
            }
        }
    }

    fn edits(&self, get: impl Fn(&str) -> String) -> Result<Vec<WorkflowEdit>, String> {
        let required = |name: &str| {
            let value = get(name).trim().to_string();
            if value.is_empty() {
                Err(format!("Enter a value for {name}."))
            } else {
                Ok(value)
            }
        };
        let optional = |name: &str| required(name).ok();
        let maximum = || {
            optional("Maximum")
                .map(|v| {
                    v.parse::<u32>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| "Maximum must be a positive whole number.".to_string())
                })
                .transpose()
        };
        let mut edits = Vec::new();
        match self {
            Self::Property { node, key, .. } => {
                let key = if key.is_empty() {
                    required("Key")?
                } else {
                    key.clone()
                };
                edits.push(WorkflowEdit::SetKey {
                    node: node.clone(),
                    key,
                    value: get("Value"),
                });
            }
            Self::Dependency { node, from } => {
                let next = required("Upstream node")?;
                if let Some(old) = from {
                    if *old == next {
                        return Ok(edits);
                    }
                    edits.push(WorkflowEdit::Disconnect {
                        from: old.clone(),
                        to: node.clone(),
                    });
                }
                edits.push(WorkflowEdit::Connect {
                    from: next,
                    to: node.clone(),
                });
            }
            Self::Option { gate, choice } => {
                let id = required("ID")?;
                let label = required("Label")?;
                let max = maximum()?;
                let to = optional("Target");
                if choice.is_none() {
                    edits.push(WorkflowEdit::AddOption {
                        gate: gate.clone(),
                        id: id.clone(),
                        label: label.clone(),
                        to: to.clone(),
                        max,
                    });
                }
                edits.push(WorkflowEdit::UpdateOption {
                    gate: gate.clone(),
                    from: choice
                        .as_ref()
                        .map(|o| o.id.clone())
                        .unwrap_or_else(|| id.clone()),
                    id,
                    label,
                    to,
                    max,
                    requires: optional("Requires"),
                    fits: optional("Fits"),
                });
            }
            Self::Failure { node, rule } => {
                let pattern = required("Pattern")?;
                let limit =
                    || maximum()?.ok_or_else(|| "Enter a maximum for this route.".to_owned());
                let route = match required("Action")?.as_str() {
                    "ask" => FailureRoute::Ask,
                    "retry" => FailureRoute::Retry { max: limit()? },
                    "to" => FailureRoute::To {
                        target: NodeId::parse(required("Target")?).map_err(|e| e.to_string())?,
                        max: limit()?,
                    },
                    _ => return Err("Choose ask, retry, or to.".into()),
                };
                edits.push(WorkflowEdit::EditFailureRoute {
                    node: node.clone(),
                    from: rule.as_ref().map(|(pattern, _)| pattern.clone()),
                    pattern,
                    route: Some(route),
                });
            }
        }
        Ok(edits)
    }

    fn remove(&self) -> Option<WorkflowEdit> {
        match self {
            Self::Property {
                node,
                key,
                value: Some(_),
            } => Some(WorkflowEdit::RemoveKey {
                node: node.clone(),
                key: key.clone(),
            }),
            Self::Dependency {
                node,
                from: Some(old),
            } => Some(WorkflowEdit::Disconnect {
                from: old.clone(),
                to: node.clone(),
            }),
            Self::Failure {
                node,
                rule: Some((pattern, _)),
            } => Some(WorkflowEdit::EditFailureRoute {
                node: node.clone(),
                from: Some(pattern.clone()),
                pattern: pattern.clone(),
                route: None,
            }),
            _ => None,
        }
    }
}

pub(super) struct InspectorForm {
    target: Target,
    source: String,
    fields: Vec<(&'static str, Entity<TextInput>)>,
}

impl InspectorForm {
    pub(super) fn sync(&self, theme: DesktopTheme, readonly: bool, cx: &mut App) {
        for (_, input) in &self.fields {
            input.update(cx, |i, _| {
                i.set_theme(theme);
                i.set_disabled(readonly, None);
            });
        }
    }
}

impl WorkflowCanvasView {
    pub(super) fn issue(&mut self, message: String, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.status_notice = Some(StatusNotice {
                message,
                is_error: true,
            });
            cx.notify();
        });
    }

    pub(super) fn has_pending_form(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(form) = self.forms.get(&self.workflow_name) else {
            return false;
        };
        self.issue(
            format!("Apply or cancel {} first.", form.target.heading()),
            cx,
        );
        self.inspector_scroll.scroll_to_item(0);
        true
    }

    pub(super) fn open_form(
        &mut self,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_pending_form(cx) {
            return;
        }
        let store = self.store.read(cx);
        if store.is_read_only() {
            return;
        }
        let Some(ed) = store.workflow_editors.get(&self.workflow_name) else {
            return;
        };
        let source = ed.draft_source.clone();
        let theme = store.theme;
        let fields:Vec<_>=target.fields().into_iter().map(|(label,value)|{
            let multiline=label=="Value" && (value.contains('\n')||matches!(&target,Target::Property{key,..} if matches!(key.as_str(),"script"|"prompt"|"message")));
            let input=cx.new(|cx|{
                let mut field=TextInput::new(label,multiline,theme,cx).with_submit_on_enter(false);
                field.set_text(value,cx);
                field
            });
            (label,input)
        }).collect();
        if let Some((_, input)) = fields.first() {
            window.focus(&input.read(cx).focus_handle(cx), cx);
        }
        self.forms.insert(
            self.workflow_name.clone(),
            InspectorForm {
                target,
                source,
                fields,
            },
        );
        self.inspector_scroll
            .set_offset(gpui::point(gpui::px(0.), gpui::px(0.)));
        cx.notify();
    }

    fn close_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.forms.remove(&self.workflow_name);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn submit_form(&mut self, remove: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.forms.get(&self.workflow_name) else {
            return;
        };
        let s = self.store.read(cx);
        if s.is_read_only() {
            return;
        }
        if !s
            .workflow_editors
            .get(&self.workflow_name)
            .is_some_and(|ed| ed.draft_source == form.source)
        {
            self.issue(
                "Source changed. Copy your edits and reopen this field before applying.".into(),
                cx,
            );
            return;
        }
        let edits = if remove {
            let Some(edit) = form.target.remove() else {
                return;
            };
            vec![edit]
        } else {
            match form.target.edits(|name| {
                form.fields
                    .iter()
                    .find(|(label, _)| *label == name)
                    .map(|(_, input)| input.read(cx).text().to_owned())
                    .unwrap_or_default()
            }) {
                Ok(edits) => edits,
                Err(message) => {
                    self.issue(message, cx);
                    return;
                }
            }
        };
        if self.commit_edits(&edits, cx) {
            self.close_form(window, cx);
        }
    }

    pub(super) fn form_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = self.forms.get(&self.workflow_name) else {
            return;
        };
        let Some(index) = form
            .fields
            .iter()
            .position(|(_, input)| input.read(cx).focus_handle(cx).is_focused(window))
        else {
            return;
        };
        let key = &event.keystroke;
        let primary = if cfg!(target_os = "macos") {
            key.modifiers.platform
        } else {
            key.modifiers.control
        };
        match key.key.as_str() {
            "tab" => {
                let n = form.fields.len();
                let next = (index + if key.modifiers.shift { n - 1 } else { 1 }) % n;
                if let Some((_, input)) = form.fields.get(next) {
                    window.focus(&input.read(cx).focus_handle(cx), cx);
                }
                self.inspector_scroll.scroll_to_item(next + 2);
            }
            "enter" if primary && !event.is_held => self.submit_form(false, window, cx),
            "escape" => self.close_form(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(super) fn render_form(
        &self,
        theme: &DesktopTheme,
        readonly: bool,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Div> {
        let Some(form) = self.forms.get(&self.workflow_name) else {
            return Vec::new();
        };
        let mut parts = vec![section_heading(&form.target.heading(), theme)];
        let actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(theme.space(Space::Xs))
            .child(toolbar_btn(
                "inspector-apply",
                &format!("Apply · {PRIMARY_MOD_LABEL}+Enter"),
                !readonly,
                theme,
                cx.listener(|this, _, window, cx| this.submit_form(false, window, cx)),
            ))
            .child(toolbar_btn(
                "inspector-cancel",
                "Cancel",
                true,
                theme,
                cx.listener(|this, _, window, cx| this.close_form(window, cx)),
            ))
            .when(form.target.remove().is_some(), |row| {
                row.child(toolbar_btn(
                    "inspector-remove",
                    "Remove",
                    !readonly,
                    theme,
                    cx.listener(|this, _, window, cx| this.submit_form(true, window, cx)),
                ))
            });
        parts.push(actions);
        for (label, input) in &form.fields {
            let label = if *label == "Action" {
                "Action · ask, retry, or to"
            } else {
                label
            };
            parts.push(
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap(theme.space(Space::Xs))
                    .child(section_heading(label, theme))
                    .child(input.clone()),
            );
        }
        parts
    }

    pub(super) fn form_button(
        &self,
        id: &str,
        label: &str,
        target: Target,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        toolbar_btn(
            id,
            label,
            !self.store.read(cx).is_read_only(),
            theme,
            cx.listener(move |this, _, window, cx| this.open_form(target.clone(), window, cx)),
        )
    }

    pub(super) fn properties(
        &self,
        node: Option<&CanvasNode>,
        properties: &[(String, Option<String>)],
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut fields = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme.space(Space::Xs))
            .child(section_heading("PROPERTIES", theme));
        let node = node.map(|n| n.id.clone());
        let mut available = div().flex().flex_wrap().gap(theme.space(Space::Xs));
        // The runners have controls of their own.
        let is_text =
            |(key, _): &&(String, Option<String>)| !matches!(key.as_str(), "runner" | "runners");
        for (key, value) in properties.iter().filter(is_text) {
            let target = Target::Property {
                node: node.clone(),
                key: key.clone(),
                value: value.clone(),
            };
            if let Some(text) = value {
                let label = format!("{key} · {}", super::truncate_preview(text, 24));
                fields = fields.child(self.form_button(
                    &format!("wf-key-{key}"),
                    &label,
                    target,
                    theme,
                    cx,
                ));
            } else {
                available = available.child(self.form_button(
                    &format!("wf-key-{key}"),
                    key,
                    target,
                    theme,
                    cx,
                ));
            }
        }
        fields
            .child(
                div()
                    .text_color(theme.ink_muted())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .child("Add a property"),
            )
            .child(available)
            .child(self.form_button(
                "wf-other-key",
                "Other key",
                Target::Property {
                    node,
                    key: String::new(),
                    value: None,
                },
                theme,
                cx,
            ))
    }
}
