//! The launch form shows the daemon's execution plan, including locked roles.
//! Picking a runner changes only the current draft. A fresh preflight gates Start.

use super::*;
use crate::workspace::StartDestination;
use yunta_protocol::methods::RunRequest;
use yunta_protocol::views::{ExecutionPlan, ExecutionRunner};

#[derive(Clone, PartialEq, Eq)]
enum Target {
    All,
    Step(String),
}

impl Target {
    fn path(&self) -> Option<&str> {
        match self {
            Self::All => None,
            Self::Step(path) => Some(path),
        }
    }
}

#[derive(Default)]
pub(super) struct LaunchOptions {
    context: Option<(StartDestination, String)>,
    steps: bool,
    picker: Option<Target>,
    search: Option<Entity<TextInput>>,
    confirm_turn: Option<String>,
}

impl LaunchOptions {
    pub(super) fn sync(&mut self, store: &DesktopStore) {
        let context = (store.start_destination(), store.effective_start_workflow());
        if self.context.as_ref() != Some(&context) {
            *self = Self {
                context: Some(context),
                ..Self::default()
            };
        }
        if store.start_settled_report().is_none()
            || !store.start_form_takes_edits()
            || store
                .start_run_asked
                .as_ref()
                .is_none_or(|asked| store.start_run_request_for(&asked.workflow) != *asked)
        {
            self.picker = None;
            self.confirm_turn = None;
        }
    }
}

fn runner_description(r: &ExecutionRunner) -> String {
    let mut text = format!(
        "{} · {}",
        r.provider,
        r.model.as_deref().unwrap_or("Automatic")
    );
    if let Some(effort) = &r.effort {
        text.push_str(&format!(" · {effort} effort"));
    }
    text
}

fn binding(r: &ExecutionRunner) -> String {
    format!("{} · {}", r.name, runner_description(r))
}

fn row(t: &DesktopTheme) -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(t.space(Space::Sm))
}

fn col(t: &DesktopTheme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w_0()
        .gap(t.space(Space::Xs))
        .text_size(t.scaled(12.5))
        .text_color(t.ink_primary())
}

fn runner_details(r: &ExecutionRunner, plan: &ExecutionPlan, t: &DesktopTheme) -> gpui::Div {
    let mut details = col(t).child(div().text_color(t.ink_body()).child(runner_description(r)));
    if !r.fallback.is_empty() {
        let fallback = r
            .fallback
            .iter()
            .map(|name| {
                plan.choices
                    .iter()
                    .find(|c| c.name == *name)
                    .map(binding)
                    .unwrap_or_else(|| name.clone())
            })
            .collect::<Vec<_>>()
            .join(" → ");
        details = details.child(
            div()
                .text_color(t.ink_muted())
                .child(format!("Fallback  {fallback}")),
        );
    }
    if let Some(warning) = &r.warning {
        details = details.child(div().text_color(t.tone_warning_fg()).child(warning.clone()));
    }
    if let Some(blocked) = &r.blocked {
        details = details.child(
            div()
                .text_color(t.tone_danger_fg())
                .child(blocked.message.clone()),
        );
    }
    details
}

impl FactoryWorkspaceView {
    /// Expanding a picker near the footer makes room for the choices below it.
    fn reveal_launch_options(&self, event: &gpui::ClickEvent) {
        let bounds = self.launch_scroll.bounds();
        let below = bounds.bottom() - event.position().y;
        let space = bounds.size.height * 0.5;
        if below < space {
            let mut offset = self.launch_scroll.offset();
            offset.y -= space - below;
            self.launch_scroll.set_offset(offset);
        }
    }

    fn runner_choice(
        &self,
        target: Target,
        runner: Option<&ExecutionRunner>,
        asked: &RunRequest,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let asked = asked.clone();
        let id = format!(
            "start-runner-{}-{}",
            target.path().unwrap_or("*"),
            runner.map_or("*", |r| r.name.as_str())
        );
        let name = runner.map(|r| r.name.clone());
        let label = name
            .as_deref()
            .unwrap_or("Use workflow defaults")
            .to_string();
        small_btn(
            &id,
            &label,
            runner.is_none_or(|r| r.blocked.is_none()),
            t,
            cx.listener(move |this, _, _, cx| {
                this.execution.picker = None;
                let changed = this.store.update(cx, |s, _| {
                    s.choose_start_runner(&asked, target.path(), name.as_deref())
                });
                if changed {
                    this.connection
                        .update(cx, |c, cx| c.run_preflight(asked.workflow.clone(), cx));
                }
                cx.notify();
            }),
        )
        .when_some(runner, |btn, r| btn.aria_description(runner_description(r)))
        .debug_selector(move || id.clone())
    }

    fn runner_picker(
        &self,
        target: Target,
        plan: &ExecutionPlan,
        asked: &RunRequest,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let id = format!("start-choose-{}", target.path().unwrap_or("*"));
        let open = self.execution.picker.as_ref() == Some(&target);
        let label = match (&target, open) {
            (_, true) => "Close choices",
            (Target::All, _) if plan.steps.len() == 1 => "Choose runner",
            (Target::All, _) => "Change eligible steps",
            (Target::Step(_), _) => "Change runner",
        };
        let select = target.clone();
        let searchable = plan.choices.len() > 5;
        let theme = *t;
        let mut buttons = row(t).child(
            small_btn(
                &id,
                label,
                true,
                t,
                cx.listener(move |this, event, window, cx| {
                    if !open {
                        this.reveal_launch_options(event);
                    }
                    this.execution.search = if !open && searchable {
                        let search = cx.new(|cx| {
                            TextInput::new("Find a runner, provider or model", false, theme, cx)
                                .into_form_field("Find a runner, provider or model")
                        });
                        cx.subscribe(&search, |this, _, event, cx| {
                            if matches!(event, TextInputEvent::Cancelled) {
                                this.execution.picker = None;
                            }
                            cx.notify();
                        })
                        .detach();
                        search.focus_handle(cx).focus(window, cx);
                        Some(search)
                    } else {
                        None
                    };
                    this.execution.picker = (!open).then(|| select.clone());
                    this.execution.confirm_turn = None;
                    cx.notify();
                }),
            )
            .debug_selector(move || id.clone()),
        );
        if target
            .path()
            .is_some_and(|path| asked.runners.contains_key(path))
        {
            buttons = buttons.child(self.runner_choice(target.clone(), None, asked, t, cx));
        }
        let mut choices = col(t).child(buttons);
        if open {
            let mut query = String::new();
            if let Some(search) = &self.execution.search {
                query = search.read(cx).text().trim().to_lowercase();
                choices = choices.child(
                    div()
                        .debug_selector(|| "start-runner-search".into())
                        .child(search.clone()),
                );
            }
            let mut found = false;
            for r in &plan.choices {
                if !query.is_empty() && !binding(r).to_lowercase().contains(&query) {
                    continue;
                }
                found = true;
                choices = choices.child(
                    col(t)
                        .pl(t.space(Space::Sm))
                        .border_l_1()
                        .border_color(t.border_default())
                        .child(row(t).child(self.runner_choice(
                            target.clone(),
                            Some(r),
                            asked,
                            t,
                            cx,
                        )))
                        .child(runner_details(r, plan, t)),
                );
            }
            if !found {
                choices = choices.child("No matching runners.");
            }
        }
        choices
    }

    fn launch_probe_actions(
        &self,
        provider: &str,
        running: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let id = provider.to_string();
        let check = id.clone();
        let action = format!("start-check-{provider}");
        let pay = format!("start-test-{provider}");
        let mut actions = row(t).child(
            small_btn(
                &action,
                &format!("Check {provider} setup"),
                !running,
                t,
                cx.listener(move |this, _, _, cx| {
                    this.execution.confirm_turn = None;
                    this.connection
                        .update(cx, |c, cx| c.probe_start_provider(check.clone(), false, cx));
                }),
            )
            .debug_selector(move || action.clone()),
        );
        if self.execution.confirm_turn.as_deref() == Some(provider) {
            let send = id.clone();
            actions = actions
                .child(div().text_color(t.tone_warning_fg()).child(format!(
                    "Send one test to {provider}? This uses tokens and may cost money."
                )))
                .child(
                    primary_btn(
                        "start-confirm-turn",
                        "Send test",
                        !running,
                        t,
                        cx.listener(move |this, _, _, cx| {
                            if this.execution.confirm_turn.take().as_deref() == Some(&send) {
                                this.connection.update(cx, |c, cx| {
                                    c.probe_start_provider(send.clone(), true, cx)
                                });
                            }
                        }),
                    )
                    .debug_selector(|| "start-confirm-turn".into()),
                )
                .child(
                    small_btn(
                        "start-cancel-turn",
                        "Cancel",
                        true,
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.execution.confirm_turn = None;
                            cx.notify();
                        }),
                    )
                    .debug_selector(|| "start-cancel-turn".into()),
                );
        } else {
            actions = actions.child(
                small_btn(
                    &pay,
                    "Test with tokens…",
                    !running,
                    t,
                    cx.listener(move |this, event, _, cx| {
                        this.reveal_launch_options(event);
                        this.execution.confirm_turn = Some(id.clone());
                        cx.notify();
                    }),
                )
                .debug_selector(move || pay.clone()),
            );
        }
        actions
    }

    pub(super) fn render_execution(
        &self,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let s = self.store.read(cx);
        let asked = s.start_run_request_for(&s.effective_start_workflow());
        let plan = s
            .start_settled_report()
            .filter(|r| s.start_target_matches(r))
            .map(|r| &r.execution);
        let custom = !asked.runners.is_empty();
        if plan.is_none_or(|p| p.steps.is_empty() && !p.truncated) && !custom {
            return None;
        }
        let mut heading = row(t)
            .child(super::super::components::heading("Runner", 14., t))
            .child(div().text_color(t.ink_muted()).child(if custom {
                if asked.runners.len() == 1 {
                    "This run only".into()
                } else {
                    format!("This run only · {} overrides", asked.runners.len())
                }
            } else {
                "Workflow defaults".to_string()
            }));
        if custom && s.start_form_takes_edits() && !s.start_run_preflight_loading {
            heading = heading.child(self.runner_choice(Target::All, None, &asked, t, cx));
        }
        let mut panel = col(t)
            .border_t_1()
            .border_color(t.border_subtle())
            .pt(t.space(Space::Md))
            .child(heading);
        let Some(plan) = plan.filter(|p| !p.steps.is_empty() || p.truncated) else {
            return Some(panel.child(if s.start_run_preflight_loading {
                "Checking choices…"
            } else {
                "No runner plan available. Recheck or restore the workflow defaults."
            }));
        };
        let checked = s.start_form_takes_edits() && s.start_run_asked.as_ref() == Some(&asked);
        let mut active = BTreeMap::<&str, Vec<&str>>::new();
        let mut steps = col(t);
        for step in &plan.steps {
            let names = match asked.runners.get(&step.path) {
                Some(name) => vec![name.as_str()],
                None => step.runners.iter().map(String::as_str).collect(),
            };
            if names.is_empty() {
                panel = panel.child(
                    div()
                        .text_color(t.tone_warning_fg())
                        .child(format!("{} needs a runner.", step.path)),
                );
            }
            for name in &names {
                active.entry(name).or_default().push(step.path.as_str());
            }
            if self.execution.steps {
                let mut line = col(t)
                    .border_t_1()
                    .border_color(t.border_subtle())
                    .pt(t.space(Space::Xs))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(step.path.clone())
                            .child(if asked.runners.contains_key(&step.path) {
                                " · This run only"
                            } else {
                                " · Workflow default"
                            }),
                    )
                    .child(
                        names
                            .iter()
                            .map(|name| {
                                plan.choices
                                    .iter()
                                    .find(|c| c.name == *name)
                                    .map(binding)
                                    .unwrap_or_else(|| name.to_string())
                            })
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                if let Some(reason) = &step.locked {
                    line = line.child(
                        div()
                            .text_color(t.ink_muted())
                            .child(format!("Locked · {reason}")),
                    );
                } else if checked {
                    line = line.child(self.runner_picker(
                        Target::Step(step.path.clone()),
                        plan,
                        &asked,
                        t,
                        cx,
                    ));
                }
                steps = steps.child(line);
            }
        }
        let mut providers = BTreeSet::new();
        for (name, paths) in active {
            if let Some(r) = plan.choices.iter().find(|r| r.name == name) {
                if r.blocked.is_none() {
                    providers.insert(r.provider.as_str());
                }
                let used = match paths.as_slice() {
                    [path] => format!("Step · {path}"),
                    _ => format!("{} steps", paths.len()),
                };
                panel = panel
                    .child(
                        row(t)
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(r.name.clone()),
                            )
                            .child(div().text_color(t.ink_muted()).child(used)),
                    )
                    .child(runner_details(r, plan, t));
            } else {
                panel = panel.child(
                    div()
                        .text_color(t.tone_danger_fg())
                        .child(format!("{name} · Runner unavailable")),
                );
            }
        }
        if plan.truncated {
            panel = panel.child(
                div()
                    .text_color(t.tone_warning_fg())
                    .child("Partial plan. Choose a runner for each visible step."),
            );
        }
        let mut actions = row(t);
        if checked
            && !plan.truncated
            && plan.steps.iter().any(|s| s.locked.is_none())
            && !plan.choices.is_empty()
        {
            let choose = self.runner_picker(Target::All, plan, &asked, t, cx);
            if self.execution.picker == Some(Target::All) {
                panel = panel.child(choose);
            } else {
                actions = actions.child(choose);
            }
        }
        if plan.steps.len() > 1 || plan.truncated || plan.steps.iter().any(|s| s.locked.is_some()) {
            let toggle = if self.execution.steps {
                "Hide steps".to_string()
            } else {
                format!("Review steps ({})", plan.steps.len())
            };
            actions = actions.child(
                small_btn(
                    "start-steps",
                    &toggle,
                    true,
                    t,
                    cx.listener(|this, event, _, cx| {
                        if !this.execution.steps {
                            this.reveal_launch_options(event);
                        }
                        this.execution.steps = !this.execution.steps;
                        this.execution.picker = None;
                        cx.notify();
                    }),
                )
                .debug_selector(|| "start-steps".to_owned()),
            );
        }
        if s.can_edit_config(ConfigScope::Project) {
            actions = actions.child(
                small_btn(
                    "start-configure-runners",
                    "Configure runners",
                    !s.start_in_flight(),
                    t,
                    cx.listener(|this, _, _, cx| {
                        this.settings.open_runners(cx);
                        this.jump_to_settings_scope(ConfigScope::Project, cx);
                    }),
                )
                .debug_selector(|| "start-configure-runners".to_owned()),
            );
        }
        panel = panel.child(actions);
        if self.execution.steps {
            panel = panel.child(steps);
        }
        panel = panel.child(
            div()
                .text_color(t.ink_muted())
                .child("Checks do not verify remaining credits or model quota."),
        );
        if checked
            && !s.active_daemon.is_preview
            && s.connected_role
                .is_some_and(|r| r.can_invoke(Method::ProviderProbe))
        {
            for provider in providers {
                panel = panel.child(self.launch_probe_actions(
                    provider,
                    matches!(s.start_probe, Some((_, ProviderProbe::Running))),
                    t,
                    cx,
                ));
            }
            if let Some((provider, result)) = &s.start_probe {
                panel = match result {
                    ProviderProbe::Running => panel.child(format!("Checking {provider}…")),
                    ProviderProbe::Failed(fix) => {
                        panel.child(toned_row(format!("{provider} · {fix}"), Tone::Danger, t))
                    }
                    ProviderProbe::Answered(answer) => panel.children(
                        provider_probe_rows(answer)
                            .into_iter()
                            .map(|(text, tone)| toned_row(text, tone, t)),
                    ),
                };
            }
        }
        Some(panel)
    }
}
