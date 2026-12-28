//! The rules of a workspace in its editor: which requests come to it, and which of them start by
//! themselves.
//!
//! The bridge of a rule describes the facts it sends, and those are offered with what it says of
//! each. A person can write any other name, because a bridge that never presented itself works too.

use yunta_domain::bridges::KnownBridge;

use super::{
    caption, next_cycle_option, section_label, small_btn, told, AdminFieldBinding, AdminInputSpec,
    Context, DesktopTheme, Div, FactoryWorkspaceView, RadiusStep, Space, WorkspaceEditorDraft,
};
use crate::workspaces_model::{
    bridge_title, offered_bridges, BridgePick, FactDraft, RuleDraft, SourceDraft,
};
use gpui::{div, prelude::*, Stateful};

/// A text of a rule that a person writes.
#[derive(Clone)]
pub(super) enum RuleField {
    Id,
    Bridge,
    Pattern,
    Label(usize),
    FactName(usize),
    FactValue(usize),
    Workflow,
}

impl RuleField {
    /// What the field is for, for whoever does not see it.
    pub(super) const fn label(&self) -> &'static str {
        match self {
            Self::Id => "Rule ID",
            Self::Bridge => "Name of the bridge",
            Self::Pattern => "Text",
            Self::Label(_) => "Label",
            Self::FactName(_) => "Fact",
            Self::FactValue(_) => "Value",
            Self::Workflow => "Workflow",
        }
    }

    pub(super) fn write(&self, rule: &mut RuleDraft, text: String) {
        let place = match self {
            Self::Id => Some(&mut rule.id),
            Self::Bridge => match &mut rule.source {
                SourceDraft::Bridge(BridgePick::Written(name)) => Some(name),
                _ => None,
            },
            Self::Pattern => Some(&mut rule.pattern),
            Self::Label(row) => rule.labels.get_mut(*row),
            Self::FactName(row) => rule.facts.get_mut(*row).map(|fact| &mut fact.name),
            Self::FactValue(row) => rule.facts.get_mut(*row).map(|fact| &mut fact.value),
            Self::Workflow => Some(&mut rule.workflow),
        };
        if let Some(place) = place {
            *place = text;
        }
    }
}

fn input_key(draft: &WorkspaceEditorDraft, rule: usize, field: &RuleField) -> String {
    let field = match field {
        RuleField::Id => "id".to_string(),
        RuleField::Bridge => "bridge".to_string(),
        RuleField::Pattern => "pattern".to_string(),
        RuleField::Label(row) => format!("label:{row}"),
        RuleField::FactName(row) => format!("fact:{row}:name"),
        RuleField::FactValue(row) => format!("fact:{row}:value"),
        RuleField::Workflow => "workflow".to_string(),
    };
    format!("ws:{}:rule:{rule}:{field}", draft.draft_epoch)
}

/// The inputs of every rule of `draft`.
pub(super) fn rule_inputs(
    draft: &WorkspaceEditorDraft,
    bridges: &[KnownBridge],
) -> Vec<AdminInputSpec> {
    let mut inputs = Vec::new();
    for (idx, rule) in draft.rules.iter().enumerate() {
        let mut input = |field: RuleField, placeholder: &str, text: &str| {
            inputs.push((
                input_key(draft, idx, &field),
                placeholder.to_string(),
                text.to_string(),
                false,
                false,
                AdminFieldBinding::Rule(idx, field),
            ));
        };
        input(RuleField::Id, "Rule ID", &rule.id);
        input(RuleField::Pattern, "Text, or * for any", &rule.pattern);
        if let SourceDraft::Bridge(BridgePick::Written(name)) = &rule.source {
            input(RuleField::Bridge, "Name of the bridge", name);
        }
        for (row, label) in rule.labels.iter().enumerate() {
            input(RuleField::Label(row), "Label", label);
        }
        for (row, FactDraft { name, value }) in rule.facts.iter().enumerate() {
            let described = rule.described_fact(bridges, name);
            let example = described.map_or("Value", |fact| fact.example.as_str());
            input(RuleField::FactName(row), "Fact", name);
            input(RuleField::FactValue(row), example, value);
        }
        if !draft.members_and_defaults_only {
            input(RuleField::Workflow, "Workflow (optional)", &rule.workflow);
        }
    }
    inputs
}

impl FactoryWorkspaceView {
    pub(super) fn render_rules(
        &self,
        draft: &WorkspaceEditorDraft,
        bridges: &[KnownBridge],
        busy: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let (title, about, add) = if draft.members_and_defaults_only {
            (
                "DEFAULTS",
                "Which requests come to this workspace. They start nothing by themselves.",
                "+ Add default",
            )
        } else {
            (
                "RULES",
                "Which requests come to this workspace, and which of them start by themselves.",
                "+ Add rule",
            )
        };
        let rules = draft.rules.iter().enumerate();
        let rules = rules.map(|(idx, rule)| {
            self.render_rule(idx, rule, draft, bridges, busy, theme, cx)
                .into_any_element()
        });
        let rules: Vec<_> = rules.collect();
        div()
            .flex()
            .flex_col()
            .gap(theme.space(Space::Xs))
            .child(section_label(
                &format!("{title} ({})", draft.rules.len()),
                theme,
            ))
            .child(caption(about, theme))
            .children(rules)
            .child(div().flex().flex_row().child(small_btn(
                "ws-draft-add-rule",
                add,
                !busy,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                            let rule = if d.members_and_defaults_only {
                                RuleDraft::new(&d.rules, "default", String::new())
                            } else {
                                let project = d.record.projects.first().cloned();
                                RuleDraft::new(&d.rules, "auto", project.unwrap_or_default())
                            };
                            d.rules.push(rule);
                            cx.notify();
                        }
                    });
                }),
            )))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_rule(
        &self,
        idx: usize,
        rule: &RuleDraft,
        draft: &WorkspaceEditorDraft,
        bridges: &[KnownBridge],
        busy: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let row = || {
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(theme.space(Space::Xs))
        };
        let input = |field: RuleField| {
            let key = input_key(draft, idx, &field);
            let input = self.ws_input(&key)?;
            Some(div().debug_selector(move || key).child(input))
        };
        let sized = |field, width| input(field).map(|i| i.w(theme.scaled(width)));
        let wide = |field| input(field).map(|i| i.flex_1().min_w(theme.scaled(130.0)));
        let edit = |id: &str, label: &str, cx: &mut Context<Self>, change: RuleChange| {
            let id = format!("ws-draft-rule-{id}-{idx}");
            small_btn(
                &id,
                label,
                !busy,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        let draft = s.workspace_admin.workspace_draft.as_mut();
                        if let Some(rule) = draft.and_then(|d| d.rules.get_mut(idx)) {
                            change(rule);
                            cx.notify();
                        }
                    });
                }),
            )
        };
        let chosen = |chip: Stateful<Div>, is_chosen: bool| {
            chip.when(is_chosen, |chip| {
                chip.bg(theme.control_selected())
                    .border_color(theme.control_selected_border())
            })
        };

        let what = row()
            .children(sized(RuleField::Id, 140.0))
            .children(wide(RuleField::Pattern))
            .child(chosen(
                edit(
                    "enabled",
                    if rule.enabled { "Enabled" } else { "Disabled" },
                    cx,
                    Box::new(|rule| rule.enabled = !rule.enabled),
                ),
                rule.enabled,
            ))
            .child(small_btn(
                &format!("ws-draft-rule-rm-{idx}"),
                "×",
                !busy,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                            if idx < d.rules.len() {
                                d.rules.remove(idx);
                            }
                            cx.notify();
                        }
                    });
                }),
            ));

        let mut from = row().child(caption("From:", theme));
        for (id, label, source) in [
            ("anywhere", "Anywhere", SourceDraft::Anywhere),
            ("yunta", "Yunta", SourceDraft::Yunta),
        ] {
            let is_chosen = rule.source == source;
            let pick = edit(
                &format!("from-{id}"),
                label,
                cx,
                Box::new(move |rule| rule.source = source.clone()),
            );
            from = from.child(chosen(pick, is_chosen));
        }
        // The one it was saved with stays on offer once the rule leaves it.
        let saved = draft.original_record.iter().flat_map(|w| &w.automations);
        let saved = saved.map(RuleDraft::from).collect::<Vec<_>>();
        let named = saved.iter().chain(&draft.rules).filter_map(|rule| {
            let SourceDraft::Bridge(BridgePick::Offered(name)) = &rule.source else {
                return None;
            };
            Some(name.clone())
        });
        for name in offered_bridges(bridges, named) {
            let source = SourceDraft::Bridge(BridgePick::Offered(name.clone()));
            let is_chosen = rule.source == source;
            let pick = edit(
                &format!("from-bridge-{name}"),
                &bridge_title(bridges, &name),
                cx,
                Box::new(move |rule| rule.source = source.clone()),
            );
            from = from.child(chosen(pick, is_chosen));
        }
        let is_written = matches!(rule.source, SourceDraft::Bridge(BridgePick::Written(_)));
        let another = edit(
            "from-another",
            "Another bridge",
            cx,
            Box::new(|rule| {
                if !matches!(rule.source, SourceDraft::Bridge(BridgePick::Written(_))) {
                    rule.source = SourceDraft::Bridge(BridgePick::Written(String::new()));
                }
            }),
        );
        let from = from
            .child(chosen(another, is_written))
            .children(sized(RuleField::Bridge, 160.0));

        let mut asks = row();
        for at in 0..rule.labels.len() {
            asks = asks
                .children(sized(RuleField::Label(at), 110.0))
                .child(edit(
                    &format!("label-rm-{at}"),
                    "×",
                    cx,
                    Box::new(move |rule| {
                        if at < rule.labels.len() {
                            rule.labels.remove(at);
                        }
                    }),
                ));
        }
        asks = asks.child(edit(
            "label-add",
            "+ Label",
            cx,
            Box::new(|rule| rule.labels.push(String::new())),
        ));
        for (name, fact) in rule.offered_facts(bridges) {
            let named = FactDraft {
                name: name.to_string(),
                value: String::new(),
            };
            asks = asks.child(edit(
                &format!("fact-add-{name}"),
                &format!("+ {}", fact.title),
                cx,
                Box::new(move |rule| rule.facts.push(named.clone())),
            ));
        }
        let asks = asks.child(edit(
            "fact-add",
            "+ Another fact",
            cx,
            Box::new(|rule| rule.facts.push(FactDraft::default())),
        ));

        let mut facts = Vec::new();
        for (at, FactDraft { name, .. }) in rule.facts.iter().enumerate() {
            let about = rule.described_fact(bridges, name).map(|fact| {
                let hint = fact.hint.iter().map(|hint| format!(": {hint}"));
                let about = format!("{}{}", fact.title, hint.collect::<String>());
                told(
                    &format!("ws-draft-rule-fact-about-{at}-{idx}"),
                    about,
                    theme,
                )
            });
            let fact = row()
                .children(sized(RuleField::FactName(at), 140.0))
                .children(wide(RuleField::FactValue(at)))
                .child(edit(
                    &format!("fact-rm-{at}"),
                    "×",
                    cx,
                    Box::new(move |rule| {
                        if at < rule.facts.len() {
                            rule.facts.remove(at);
                        }
                    }),
                ))
                .children(about);
            facts.push(fact);
        }

        let next = next_cycle_option(&draft.record.projects, &rule.project, true);
        let project = match rule.project.as_str() {
            "" => "Project: as asked".to_string(),
            project => format!("Project: {project}"),
        };
        let leads = row()
            .child(edit(
                "project",
                &project,
                cx,
                Box::new(move |rule| rule.project.clone_from(&next)),
            ))
            .children(sized(RuleField::Workflow, 180.0))
            .child(told(
                &format!("ws-draft-rule-outcome-{idx}"),
                rule.outcome(),
                theme,
            ));

        div()
            .p(theme.space(Space::Xs))
            .rounded(theme.radius(RadiusStep::Xs))
            .bg(theme.surface_base())
            .border_1()
            .border_color(theme.border_subtle())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Xs))
            .child(what)
            .child(from)
            .children(facts)
            .child(asks)
            .child(leads)
    }
}

type RuleChange = Box<dyn Fn(&mut RuleDraft)>;
