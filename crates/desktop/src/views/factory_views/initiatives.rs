//! Native GPUI multi-repository Initiatives view inside `Delivery -> Initiatives`.
//!
//! Supports defining and validating initiatives with published-operation and
//! local-workflow stages (both structured form and Advanced JSON), referencing
//! public upstream outputs from `available_contracts`, launching a defined
//! initiative (`initiative.start { id, workspace, work_item }`) optionally
//! continuing an existing Work Item, and following stage outcomes without
//! exposing private owner repository or workflow details.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use gpui::{div, prelude::*, Context, Div, Entity, Focusable, SharedString};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_domain::initiative::{
    InitiativeStageSpec, InitiativeStageStatus, InitiativeState, StageWaitFor,
    UpstreamNoChangesPolicy,
};
use yunta_domain::workspaces::Workspace;
use yunta_protocol::methods::Method;

use super::{
    format_initiative_state, format_stage_status, primary_btn, section_label, small_btn,
    DesktopTheme, FactoryWorkspaceView, PendingDestructiveAction,
};
use crate::theme::mono_font_family;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::WorkSubtab;
use crate::workspaces_model::{
    available_operation_names, cycle_no_changes_policy, cycle_stage_wait_for, format_work_status,
    operation_contract, runnable_projects, work_item_can_continue_in_initiative, AdminEditorMode,
    InitiativeEditorDraft, WorkInboxState,
};

#[derive(Clone)]
enum InitFieldBinding {
    Id,
    Description,
    Json,
    StageId(usize),
    StageWorkflow(usize),
    StageInput { stage_idx: usize, key: String },
    StagePendingInputKey(usize),
}

type InitInputSpec = (String, String, String, bool, bool, InitFieldBinding);

impl FactoryWorkspaceView {
    /// Synchronizes dynamic `TextInput` entities for `store.initiative_panel.draft`.
    pub(super) fn sync_initiative_inputs(&mut self, cx: &mut Context<Self>) {
        let (theme, busy, specs): (DesktopTheme, bool, Vec<InitInputSpec>) = {
            let s = self.store.read(cx);
            let mut out = Vec::new();
            let mut busy = false;
            if let Some(ref draft) = s.initiative_panel.draft {
                busy = draft.checking || draft.defining;
                let p = format!("init:{}", draft.draft_epoch);
                let active_ws = draft
                    .workspace
                    .as_deref()
                    .and_then(|wid| s.workspace_admin.workspaces.iter().find(|w| w.id == wid));
                out.push((
                    format!("{p}:id"),
                    "Initiative slug (e.g. checkout-audit-rollout)".to_string(),
                    draft.spec.id.clone(),
                    false,
                    false,
                    InitFieldBinding::Id,
                ));
                out.push((
                    format!("{p}:desc"),
                    "Describe the multi-repository goal...".to_string(),
                    draft.spec.description.clone(),
                    false,
                    false,
                    InitFieldBinding::Description,
                ));
                if draft.mode == AdminEditorMode::Json {
                    out.push((
                        format!("{p}:json"),
                        "InitiativeSpec JSON...".to_string(),
                        draft.json_source.clone(),
                        true,
                        false,
                        InitFieldBinding::Json,
                    ));
                } else {
                    for (idx, st) in draft.spec.stages.iter().enumerate() {
                        out.push((
                            format!("{p}:st:{idx}:id"),
                            "Stage ID (e.g. audit)".to_string(),
                            st.id.clone(),
                            false,
                            false,
                            InitFieldBinding::StageId(idx),
                        ));
                        if let Some(ref op_name) = st.operation {
                            if let Some(contract) =
                                active_ws.and_then(|w| operation_contract(w, op_name))
                            {
                                for key in &contract.inputs {
                                    out.push((
                                        format!("{p}:st:{idx}:op:{op_name}:in:{key}"),
                                        format!(
                                            "Value for `{key}` (or ${{stages.<id>.outputs.<k>}})"
                                        ),
                                        st.inputs.get(key).cloned().unwrap_or_default(),
                                        false,
                                        false,
                                        InitFieldBinding::StageInput {
                                            stage_idx: idx,
                                            key: key.clone(),
                                        },
                                    ));
                                }
                            }
                        } else {
                            out.push((
                                format!("{p}:st:{idx}:wf"),
                                "Workflow name (e.g. review)".to_string(),
                                st.workflow.clone(),
                                false,
                                false,
                                InitFieldBinding::StageWorkflow(idx),
                            ));
                            for (key, val) in &st.inputs {
                                out.push((
                                    format!("{p}:st:{idx}:wf:in:{key}"),
                                    format!("Value for `{key}`"),
                                    val.clone(),
                                    false,
                                    false,
                                    InitFieldBinding::StageInput {
                                        stage_idx: idx,
                                        key: key.clone(),
                                    },
                                ));
                            }
                            out.push((
                                format!("{p}:st:{idx}:new_key"),
                                "New input key (e.g. audit-ref)".to_string(),
                                draft
                                    .pending_input_key
                                    .get(&idx)
                                    .cloned()
                                    .unwrap_or_default(),
                                false,
                                false,
                                InitFieldBinding::StagePendingInputKey(idx),
                            ));
                        }
                    }
                }
            }
            (s.theme, busy, out)
        };

        let active_keys: BTreeSet<String> = specs.iter().map(|(k, ..)| k.clone()).collect();
        self.init_inputs.retain(|k, _| active_keys.contains(k));

        for (key, placeholder, value, multiline, field_disabled, binding) in specs {
            let disabled = busy || field_disabled;
            if let Some(entity) = self.init_inputs.get(&key) {
                entity.update(cx, |ti, cx| {
                    ti.set_theme(theme);
                    ti.set_disabled(disabled, None);
                    ti.set_text(value, cx);
                });
            } else {
                let entity = cx.new(|cx| {
                    TextInput::new(placeholder, multiline, theme, cx).with_submit_on_enter(false)
                });
                entity.update(cx, |ti, cx| {
                    ti.set_disabled(disabled, None);
                    if !value.is_empty() {
                        ti.set_text(value, cx);
                    }
                });
                let store_sub = self.store.clone();
                let bind_sub = binding.clone();
                cx.subscribe(&entity, move |_this, _, event, cx| {
                    if let TextInputEvent::Changed(text) = event {
                        store_sub.update(cx, |s, cx| {
                            apply_init_field_edit(s, &bind_sub, text.clone());
                            cx.notify();
                        });
                    }
                })
                .detach();
                self.init_inputs.insert(key, entity);
            }
        }
    }

    fn init_input(&self, key: &str) -> Option<Entity<TextInput>> {
        self.init_inputs.get(key).cloned()
    }

    /// Renders `WorkSubtab::Initiatives`.
    pub(super) fn render_initiatives(
        &self,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (
            initiatives,
            highlighted_id,
            workspaces,
            ws_workflows,
            projects,
            work_items,
            panel,
            can_mutate,
            is_readonly,
        ) = {
            let s = self.store.read(cx);
            (
                s.initiatives.clone(),
                s.work_inbox.highlighted_initiative_id.clone(),
                s.workspace_admin.workspaces.clone(),
                s.workspace_admin.workspace_workflows.clone(),
                s.projects.clone(),
                s.work_inbox.items.clone(),
                s.initiative_panel.clone(),
                WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some()),
                s.is_read_only(),
            )
        };

        let runnable_workspaces: Vec<Workspace> = workspaces
            .iter()
            .filter(|w| !runnable_projects(w).is_empty())
            .cloned()
            .collect();
        let default_ws = runnable_workspaces.first().map(|w| w.id.clone());
        let default_proj = runnable_workspaces
            .first()
            .and_then(|w| runnable_projects(w).into_iter().next())
            .or_else(|| projects.first().map(|p| p.name.clone()));

        let mut col = div().flex().flex_col().gap(theme.space(Space::Md)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(Space::Sm))
                .child(section_label(
                    &format!("MULTI-REPOSITORY INITIATIVES ({})", initiatives.len()),
                    theme,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .child(small_btn(
                            "init-refresh",
                            "Refresh",
                            true,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.connection.update(cx, |c, cx| {
                                    c.load_initiatives(cx);
                                    c.load_work_items(None, cx);
                                });
                            }),
                        ))
                        .when(can_mutate, |row| {
                            let d_ws = default_ws.clone();
                            let d_proj = default_proj.clone();
                            let open = panel.draft.is_some();
                            row.child(primary_btn(
                                "init-new-btn",
                                if open {
                                    "Close editor"
                                } else {
                                    "+ Define initiative"
                                },
                                true,
                                theme,
                                cx.listener(move |this, _, window, cx| {
                                    let opened_epoch = this.store.update(cx, |s, cx| {
                                        if s.initiative_panel.draft.is_some() {
                                            s.initiative_panel.draft = None;
                                            cx.notify();
                                            None
                                        } else {
                                            let ep = s.initiative_panel.allocate_draft_epoch();
                                            s.initiative_panel.draft =
                                                Some(InitiativeEditorDraft::new_draft(
                                                    d_ws.clone(),
                                                    d_proj.clone(),
                                                    ep,
                                                ));
                                            s.initiative_panel.error = None;
                                            cx.notify();
                                            Some(ep)
                                        }
                                    });
                                    this.sync_initiative_inputs(cx);
                                    if let Some(ep) = opened_epoch {
                                        if let Some(wid) = d_ws.clone() {
                                            this.connection.update(cx, |c, cx| {
                                                c.load_workspace_workflows(wid, cx)
                                            });
                                        }
                                        if let Some(inp) = this.init_input(&format!("init:{ep}:id"))
                                        {
                                            inp.focus_handle(cx).focus(window, cx);
                                        }
                                    }
                                }),
                            ))
                        }),
                ),
        );

        if let Some(ref err) = panel.error {
            col = col.child(error_box(err.clone(), theme));
        }

        if let Some(ref draft) = panel.draft {
            if can_mutate {
                col = col.child(self.render_initiative_composer(
                    draft,
                    &runnable_workspaces,
                    &ws_workflows,
                    &projects,
                    theme,
                    cx,
                ));
            }
        }

        if initiatives.is_empty() {
            col = col.child(
                div()
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("No multi-repository initiatives active."),
            );
            return col.into_any_element();
        }

        let eligible_work_items: Vec<_> = work_items
            .iter()
            .filter(|wi| work_item_can_continue_in_initiative(wi))
            .cloned()
            .collect();

        for init in initiatives {
            let init_id = init.id.clone();
            let id_resume = init.id.clone();
            let id_abort = init.id.clone();
            let state_str = format_initiative_state(init.state);
            let highlighted = highlighted_id.as_deref() == Some(init.id.as_str());
            let is_starting = panel.starting_id.as_deref() == Some(init.id.as_str());

            let mut header_actions = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(Space::Xs));

            if init.state != InitiativeState::Defined {
                header_actions = header_actions
                    .child(small_btn(
                        &format!("init-resume-{}", init.id),
                        "Resume",
                        !is_readonly,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection.update(cx, |c, cx| {
                                c.initiative_action(Method::InitiativeResume, id_resume.clone(), cx)
                            });
                        }),
                    ))
                    .when(
                        self.armed_state_for(&PendingDestructiveAction::AbortInitiative(
                            id_abort.clone(),
                        ))
                        .is_none(),
                        |row| {
                            let action_arm =
                                PendingDestructiveAction::AbortInitiative(id_abort.clone());
                            row.child(small_btn(
                                &format!("init-abort-{}", init.id),
                                "Abort",
                                !is_readonly,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.arm_destructive(action_arm.clone(), cx);
                                }),
                            ))
                        },
                    )
                    .when_some(
                        self.armed_state_for(&PendingDestructiveAction::AbortInitiative(
                            id_abort.clone(),
                        )),
                        |row, unlocked| {
                            let action_confirm =
                                PendingDestructiveAction::AbortInitiative(id_abort.clone());
                            row.child(small_btn(
                                &format!("init-abort-cancel-{}", init.id),
                                "Cancel",
                                true,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.disarm_destructive();
                                    cx.notify();
                                }),
                            ))
                            .child(small_btn(
                                &format!("init-abort-confirm-{}", init.id),
                                if unlocked {
                                    "Confirm Abort"
                                } else {
                                    "Wait 0.4s..."
                                },
                                !is_readonly && unlocked,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.try_confirm_destructive(
                                        &action_confirm,
                                        Instant::now(),
                                        cx,
                                    );
                                }),
                            ))
                        },
                    );
            }

            let mut card = div()
                .p(theme.space(Space::Md))
                .rounded(theme.radius(RadiusStep::Sm))
                .bg(theme.surface_raised())
                .border_1()
                .border_color(if highlighted {
                    theme.control_selected_border()
                } else {
                    theme.border_subtle()
                })
                .flex()
                .flex_col()
                .gap(theme.space(Space::Sm))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(theme.space(Space::Xxs))
                                .child(
                                    div()
                                        .font_family(mono_font_family())
                                        .text_size(theme.scaled(12.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.ink_primary())
                                        .child(SharedString::from(format!(
                                            "{} [{}]",
                                            init.id, state_str
                                        ))),
                                )
                                .child(
                                    div()
                                        .text_size(theme.scaled(12.0))
                                        .text_color(theme.ink_body())
                                        .child(SharedString::from(init.description.clone())),
                                ),
                        )
                        .child(header_actions),
                );

            // Launch strip for `Defined` initiatives (`initiative.start { id, workspace, work_item }`)
            if init.state == InitiativeState::Defined && can_mutate {
                let selected_ws = panel
                    .start_workspace
                    .get(&init_id)
                    .cloned()
                    .or_else(|| default_ws.clone());
                let selected_wi = panel.start_work_item.get(&init_id).cloned();

                let mut launch_box = div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs))
                    .child(section_label("LAUNCH DEFINED INITIATIVE", theme));

                if !runnable_workspaces.is_empty() {
                    let mut ws_row = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .child(caption("Workspace:", theme));
                    for ws in &runnable_workspaces {
                        let wid = ws.id.clone();
                        let iid = init_id.clone();
                        let active = selected_ws.as_deref() == Some(wid.as_str());
                        ws_row = ws_row.child(
                            small_btn(
                                &format!("init-start-ws-{init_id}-{wid}"),
                                &ws.name,
                                !is_starting,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.initiative_panel
                                            .start_workspace
                                            .insert(iid.clone(), wid.clone());
                                        // Clear work item if it belonged to a different workspace.
                                        if let Some(existing_wi) =
                                            s.initiative_panel.start_work_item.get(&iid).cloned()
                                        {
                                            let matches_ws =
                                                s.work_inbox.items.iter().any(|i| {
                                                    i.id == existing_wi && i.workspace == wid
                                                });
                                            if !matches_ws {
                                                s.initiative_panel.start_work_item.remove(&iid);
                                            }
                                        }
                                        cx.notify();
                                    });
                                }),
                            )
                            .when(active, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    }
                    launch_box = launch_box.child(ws_row);
                }

                let matching_wis: Vec<_> = eligible_work_items
                    .iter()
                    .filter(|wi| {
                        selected_ws
                            .as_deref()
                            .is_none_or(|ws_id| wi.workspace == ws_id)
                    })
                    .collect();
                if !matching_wis.is_empty() {
                    let iid_none = init_id.clone();
                    let mut wi_row = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .child(caption("Continue work item:", theme))
                        .child(
                            small_btn(
                                &format!("init-start-wi-none-{init_id}"),
                                "Standalone",
                                !is_starting,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.initiative_panel.start_work_item.remove(&iid_none);
                                        cx.notify();
                                    });
                                }),
                            )
                            .when(selected_wi.is_none(), |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    for wi in matching_wis {
                        let wid = wi.id.clone();
                        let wi_ws = wi.workspace.clone();
                        let iid = init_id.clone();
                        let active = selected_wi.as_deref() == Some(wid.as_str());
                        let label = format!("{} ({})", wi.id, wi.workspace);
                        wi_row = wi_row.child(
                            small_btn(
                                &format!("init-start-wi-{init_id}-{wid}"),
                                &label,
                                !is_starting,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.initiative_panel
                                            .start_work_item
                                            .insert(iid.clone(), wid.clone());
                                        s.initiative_panel
                                            .start_workspace
                                            .insert(iid.clone(), wi_ws.clone());
                                        cx.notify();
                                    });
                                }),
                            )
                            .when(active, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    }
                    launch_box = launch_box.child(wi_row);
                }

                let start_id = init_id.clone();
                let start_ws = selected_ws.clone();
                let start_wi = selected_wi.clone();
                launch_box = launch_box.child(div().flex().flex_row().child(primary_btn(
                    &format!("init-start-{init_id}"),
                    if is_starting {
                        "Starting..."
                    } else if start_wi.is_some() {
                        "Start initiative with work item"
                    } else {
                        "Start initiative"
                    },
                    !is_starting,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection.update(cx, |c, cx| {
                            c.start_initiative(
                                start_id.clone(),
                                start_ws.clone(),
                                start_wi.clone(),
                                cx,
                            );
                        });
                    }),
                )));
                card = card.child(launch_box);
            }

            // Stage cards with operation status, safe work-item link, exported public outputs,
            // audience-safe failure reasons, and clickable runs.
            let mut stages_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Sm));

            for st in init.stages {
                let st_col = match st.status {
                    InitiativeStageStatus::Succeeded => theme.tone_success_fg(),
                    InitiativeStageStatus::Running => theme.tone_info_fg(),
                    InitiativeStageStatus::Failed
                    | InitiativeStageStatus::MergedNeedsCompensation => theme.tone_danger_fg(),
                    InitiativeStageStatus::Pending
                    | InitiativeStageStatus::NoChanges
                    | InitiativeStageStatus::Skipped => theme.ink_muted(),
                };
                let target_label = if let Some(ref op) = st.operation {
                    format!("op:{op}")
                } else if !st.workflow.is_empty() {
                    st.workflow.clone()
                } else {
                    "workflow".to_string()
                };
                let mut headline = format!(
                    "{} ({} · {target_label}) : {}",
                    st.id,
                    st.project_id,
                    format_stage_status(st.status)
                );
                if let Some(op_status) = st.operation_status {
                    headline.push_str(&format!(" [{}]", format_work_status(op_status)));
                }

                let mut stage_card = div()
                    .id(SharedString::from(format!(
                        "init-stage-{}-{}",
                        init.id, st.id
                    )))
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xxs))
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(st_col)
                            .child(SharedString::from(headline)),
                    );

                if !st.outputs.is_empty() {
                    let pairs: Vec<String> =
                        st.outputs.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    stage_card = stage_card
                        .child(caption(format!("Outputs: {}", pairs.join("  ·  ")), theme));
                }
                if let Some(ref reason) = st.failure_reason {
                    stage_card = stage_card.child(
                        div()
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.tone_danger_fg())
                            .child(SharedString::from(reason.clone())),
                    );
                }
                if let Some(ref pr) = st.pr_url {
                    stage_card = stage_card.child(caption(format!("PR: {pr}"), theme));
                }

                let mut stage_links = div().flex().flex_row().gap(theme.space(Space::Xs));
                let mut has_links = false;
                if let Some(rid) = st.run_id {
                    has_links = true;
                    let rid_open = rid.clone();
                    stage_links = stage_links.child(small_btn(
                        &format!("init-stage-run-{}-{}", init.id, st.id),
                        "Open Run →",
                        true,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.open_run_by_id(rid_open.clone(), cx));
                        }),
                    ));
                }
                if let Some(wid) = st.work_item_id {
                    has_links = true;
                    let wid_open = wid.clone();
                    stage_links = stage_links.child(small_btn(
                        &format!("init-stage-wi-{}-{}", init.id, st.id),
                        "Work item →",
                        true,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.work_subtab = WorkSubtab::WorkItems;
                                s.work_inbox.selected_id = Some(wid_open.clone());
                                cx.notify();
                            });
                            this.connection.update(cx, |c, cx| {
                                c.load_work_item_detail(wid_open.clone(), cx);
                            });
                        }),
                    ));
                }
                if has_links {
                    stage_card = stage_card.child(stage_links);
                }
                stages_row = stages_row.child(stage_card);
            }

            card = card.child(stages_row);
            col = col.child(card);
        }

        col.into_any_element()
    }

    fn render_initiative_composer(
        &self,
        draft: &InitiativeEditorDraft,
        runnable_workspaces: &[Workspace],
        ws_workflows: &BTreeMap<String, Vec<crate::workspaces_model::WorkspaceWorkflowEntry>>,
        projects: &[crate::workspace::ProjectEntry],
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = format!("init:{}", draft.draft_epoch);
        let busy = draft.checking || draft.defining;
        let active_ws = draft
            .workspace
            .as_deref()
            .and_then(|wid| runnable_workspaces.iter().find(|w| w.id == wid));
        let stage_projects: Vec<String> = active_ws
            .map(runnable_projects)
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| projects.iter().map(|pr| pr.name.clone()).collect());
        let available_ops: Vec<String> =
            active_ws.map(available_operation_names).unwrap_or_default();
        let workflows = draft
            .workspace
            .as_deref()
            .and_then(|wid| ws_workflows.get(wid))
            .cloned()
            .unwrap_or_default();

        let mut card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.control_selected_border())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_label("DEFINE INITIATIVE", theme))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.space(Space::Xs))
                            .child(
                                small_btn(
                                    "init-editor-mode-form",
                                    "Form",
                                    !busy,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            if let Some(d) = s.initiative_panel.draft.as_mut() {
                                                if d.mode == AdminEditorMode::Json {
                                                    match d.parse_json_into_spec() {
                                                        Ok(_) => {
                                                            d.mode = AdminEditorMode::Form;
                                                            d.json_error = None;
                                                        }
                                                        Err(err) => d.json_error = Some(err),
                                                    }
                                                }
                                                cx.notify();
                                            }
                                        });
                                        this.sync_initiative_inputs(cx);
                                    }),
                                )
                                .when(
                                    draft.mode == AdminEditorMode::Form,
                                    |el| {
                                        el.bg(theme.control_selected())
                                            .border_color(theme.control_selected_border())
                                    },
                                ),
                            )
                            .child(
                                small_btn(
                                    "init-editor-mode-json",
                                    "Advanced JSON",
                                    !busy,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            if let Some(d) = s.initiative_panel.draft.as_mut() {
                                                d.sync_json_from_spec();
                                                d.mode = AdminEditorMode::Json;
                                                cx.notify();
                                            }
                                        });
                                        this.sync_initiative_inputs(cx);
                                    }),
                                )
                                .when(
                                    draft.mode == AdminEditorMode::Json,
                                    |el| {
                                        el.bg(theme.control_selected())
                                            .border_color(theme.control_selected_border())
                                    },
                                ),
                            ),
                    ),
            );

        // Consumer workspace selector
        if !runnable_workspaces.is_empty() {
            let mut ws_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(theme.space(Space::Xs))
                .child(caption("Consumer workspace:", theme));
            for ws in runnable_workspaces {
                let wid = ws.id.clone();
                let active = draft.workspace.as_deref() == Some(wid.as_str());
                ws_row = ws_row.child(
                    small_btn(
                        &format!("init-draft-ws-{wid}"),
                        &ws.name,
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                let ws_obj = s
                                    .workspace_admin
                                    .workspaces
                                    .iter()
                                    .find(|w| w.id == wid)
                                    .cloned();
                                if let Some(d) = s.initiative_panel.draft.as_mut() {
                                    d.set_workspace(Some(wid.clone()), ws_obj.as_ref());
                                    cx.notify();
                                }
                            });
                            this.sync_initiative_inputs(cx);
                            this.connection
                                .update(cx, |c, cx| c.load_workspace_workflows(wid.clone(), cx));
                        }),
                    )
                    .when(active, |el| {
                        el.bg(theme.control_selected())
                            .border_color(theme.control_selected_border())
                    }),
                );
            }
            card = card.child(ws_row);
        }

        if draft.mode == AdminEditorMode::Json {
            card = card.child(caption(
                "Edit the InitiativeSpec JSON directly (supports operation and workflow stages with ${stages.<id>.outputs.<key>} references).",
                theme,
            ));
            if let Some(inp) = self.init_input(&format!("{p}:json")) {
                card = card.child(inp);
            }
            if let Some(ref err) = draft.json_error {
                card = card.child(error_box(err.clone(), theme));
            }
        } else {
            let mut meta_row = div().flex().flex_row().gap(theme.space(Space::Sm));
            if let Some(inp) = self.init_input(&format!("{p}:id")) {
                meta_row = meta_row.child(labeled_field("Initiative ID", inp, theme));
            }
            if let Some(inp) = self.init_input(&format!("{p}:desc")) {
                meta_row = meta_row.child(labeled_field("Description", inp, theme));
            }
            card = card.child(meta_row);

            let all_stage_ids: Vec<String> =
                draft.spec.stages.iter().map(|s| s.id.clone()).collect();
            let stage_snapshots = draft.spec.stages.clone();

            for (idx, st) in draft.spec.stages.iter().enumerate() {
                let is_op = st.operation.is_some();
                let mut st_box = div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs));

                let mut top = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.space(Space::Xs));
                if let Some(inp) = self.init_input(&format!("{p}:st:{idx}:id")) {
                    top = top.child(div().w(theme.scaled(140.0)).child(inp));
                }
                top = top
                    .child(
                        small_btn(
                            &format!("init-st-{idx}-kind-wf"),
                            "Workflow stage",
                            !busy,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    if let Some(d) = s.initiative_panel.draft.as_mut() {
                                        d.set_stage_operation(idx, None);
                                        cx.notify();
                                    }
                                });
                                this.sync_initiative_inputs(cx);
                            }),
                        )
                        .when(!is_op, |el| {
                            el.bg(theme.control_selected())
                                .border_color(theme.control_selected_border())
                        }),
                    )
                    .when(!available_ops.is_empty(), |row| {
                        let first_op = available_ops.first().cloned();
                        row.child(
                            small_btn(
                                &format!("init-st-{idx}-kind-op"),
                                "Operation stage",
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                                            if d.spec
                                                .stages
                                                .get(idx)
                                                .is_some_and(|s| s.operation.is_none())
                                            {
                                                d.set_stage_operation(idx, first_op.clone());
                                            }
                                            cx.notify();
                                        }
                                    });
                                    this.sync_initiative_inputs(cx);
                                }),
                            )
                            .when(is_op, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        )
                    })
                    .when(draft.spec.stages.len() > 1, |row| {
                        row.child(small_btn(
                            &format!("init-st-{idx}-rm"),
                            "×",
                            !busy,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    if let Some(d) = s.initiative_panel.draft.as_mut() {
                                        if idx < d.spec.stages.len() {
                                            d.spec.stages.remove(idx);
                                            d.check_result = None;
                                        }
                                        cx.notify();
                                    }
                                });
                                this.sync_initiative_inputs(cx);
                            }),
                        ))
                    });
                st_box = st_box.child(top);

                // Consumer project selector
                if !stage_projects.is_empty() {
                    let mut p_row = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .child(caption("Project:", theme));
                    for proj in &stage_projects {
                        let active = st.project_id == *proj;
                        let p_click = proj.clone();
                        p_row = p_row.child(
                            small_btn(
                                &format!("init-st-{idx}-proj-{proj}"),
                                proj,
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                                            if let Some(stage) = d.spec.stages.get_mut(idx) {
                                                stage.project_id = p_click.clone();
                                                d.check_result = None;
                                            }
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                            .when(active, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    }
                    st_box = st_box.child(p_row);
                }

                // Operation or Workflow target
                if let Some(ref op_name) = st.operation {
                    let mut op_row = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .child(caption("Operation:", theme));
                    for op in &available_ops {
                        let active = op_name == op;
                        let op_click = op.clone();
                        op_row = op_row.child(
                            small_btn(
                                &format!("init-st-{idx}-op-{op}"),
                                op,
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                                            d.set_stage_operation(idx, Some(op_click.clone()));
                                            cx.notify();
                                        }
                                    });
                                    this.sync_initiative_inputs(cx);
                                }),
                            )
                            .when(active, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    }
                    st_box = st_box.child(op_row);
                    if let Some(contract) = active_ws.and_then(|w| operation_contract(w, op_name)) {
                        if !contract.outputs.is_empty() {
                            st_box = st_box.child(caption(
                                format!("Public outputs exported: {}", contract.outputs.join(", ")),
                                theme,
                            ));
                        }
                        for key in &contract.inputs {
                            if let Some(inp) =
                                self.init_input(&format!("{p}:st:{idx}:op:{op_name}:in:{key}"))
                            {
                                st_box = st_box.child(labeled_field(
                                    &format!("Input `{key}`"),
                                    inp,
                                    theme,
                                ));
                            }
                        }
                    }
                } else {
                    if let Some(inp) = self.init_input(&format!("{p}:st:{idx}:wf")) {
                        st_box = st_box.child(labeled_field("Workflow", inp, theme));
                    }
                    let matching_wfs: Vec<_> = workflows
                        .iter()
                        .filter(|w| st.project_id.is_empty() || w.project == st.project_id)
                        .collect();
                    if !matching_wfs.is_empty() {
                        let mut wf_row = div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(theme.space(Space::Xs));
                        for wf in matching_wfs {
                            let wf_name = wf.workflow.clone();
                            wf_row = wf_row.child(small_btn(
                                &format!("init-st-{idx}-wf-{}-{}", wf.project, wf.workflow),
                                &wf.workflow,
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                                            if let Some(stage) = d.spec.stages.get_mut(idx) {
                                                stage.workflow = wf_name.clone();
                                                d.check_result = None;
                                            }
                                            cx.notify();
                                        }
                                    });
                                    this.sync_initiative_inputs(cx);
                                }),
                            ));
                        }
                        st_box = st_box.child(wf_row);
                    }
                    st_box = st_box.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.space(Space::Xs))
                            .child(small_btn(
                                &format!("init-st-{idx}-wait"),
                                &format!(
                                    "Wait: {}",
                                    match st.wait_for {
                                        StageWaitFor::Merged => "merged",
                                        StageWaitFor::PrOpened => "pr_opened",
                                    }
                                ),
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                                            if let Some(stage) = d.spec.stages.get_mut(idx) {
                                                stage.wait_for =
                                                    cycle_stage_wait_for(stage.wait_for);
                                                d.check_result = None;
                                            }
                                            cx.notify();
                                        }
                                    });
                                }),
                            ))
                            .child(small_btn(
                                &format!("init-st-{idx}-nochanges"),
                                &format!(
                                    "On no changes: {}",
                                    match st.on_upstream_no_changes {
                                        UpstreamNoChangesPolicy::Skip => "skip",
                                        UpstreamNoChangesPolicy::Fail => "fail",
                                        UpstreamNoChangesPolicy::Continue => "continue",
                                    }
                                ),
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                                            if let Some(stage) = d.spec.stages.get_mut(idx) {
                                                stage.on_upstream_no_changes =
                                                    cycle_no_changes_policy(
                                                        stage.on_upstream_no_changes,
                                                    );
                                                d.check_result = None;
                                            }
                                            cx.notify();
                                        }
                                    });
                                }),
                            )),
                    );

                    // Workflow stage inputs
                    for key in st.inputs.keys() {
                        let rm_key = key.clone();
                        let mut in_row = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme.space(Space::Xs))
                            .child(caption(format!("{key}:"), theme));
                        if let Some(inp) = self.init_input(&format!("{p}:st:{idx}:wf:in:{key}")) {
                            in_row = in_row.child(div().flex_1().child(inp));
                        }
                        in_row = in_row.child(small_btn(
                            &format!("init-st-{idx}-rm-in-{key}"),
                            "×",
                            !busy,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    if let Some(d) = s.initiative_panel.draft.as_mut() {
                                        if let Some(stage) = d.spec.stages.get_mut(idx) {
                                            stage.inputs.remove(&rm_key);
                                            d.check_result = None;
                                        }
                                        cx.notify();
                                    }
                                });
                                this.sync_initiative_inputs(cx);
                            }),
                        ));
                        st_box = st_box.child(in_row);
                    }

                    // Public upstream output quick-insert chips for downstream workflow stages
                    let mut ref_chips = Vec::new();
                    for dep_id in &st.after {
                        if let Some(up) = stage_snapshots.iter().find(|s| &s.id == dep_id) {
                            if let Some(ref up_op) = up.operation {
                                if let Some(contract) =
                                    active_ws.and_then(|w| operation_contract(w, up_op))
                                {
                                    for out_key in &contract.outputs {
                                        ref_chips.push((
                                            out_key.clone(),
                                            format!("${{stages.{dep_id}.outputs.{out_key}}}"),
                                        ));
                                    }
                                }
                            } else {
                                ref_chips.push((
                                    format!("{dep_id}-pr-url"),
                                    format!("${{stages.{dep_id}.pr_url}}"),
                                ));
                                if up.wait_for == StageWaitFor::Merged {
                                    ref_chips.push((
                                        format!("{dep_id}-merge-sha"),
                                        format!("${{stages.{dep_id}.merge_sha}}"),
                                    ));
                                }
                            }
                        }
                    }
                    if !ref_chips.is_empty() {
                        let mut chips_row = div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(theme.space(Space::Xs))
                            .child(caption("Wire upstream output:", theme));
                        for (in_key, expr) in ref_chips {
                            let k_click = in_key.clone();
                            let v_click = expr.clone();
                            chips_row = chips_row.child(small_btn(
                                &format!("init-st-{idx}-wire-{in_key}"),
                                &format!("+ {in_key}={expr}"),
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                                            if let Some(stage) = d.spec.stages.get_mut(idx) {
                                                stage
                                                    .inputs
                                                    .insert(k_click.clone(), v_click.clone());
                                                d.check_result = None;
                                            }
                                            cx.notify();
                                        }
                                    });
                                    this.sync_initiative_inputs(cx);
                                }),
                            ));
                        }
                        st_box = st_box.child(chips_row);
                    }

                    let mut add_in_row = div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme.space(Space::Xs));
                    if let Some(inp) = self.init_input(&format!("{p}:st:{idx}:new_key")) {
                        add_in_row = add_in_row.child(div().flex_1().child(inp));
                    }
                    let pending_non_empty = draft
                        .pending_input_key
                        .get(&idx)
                        .is_some_and(|k| !k.trim().is_empty());
                    add_in_row = add_in_row.child(small_btn(
                        &format!("init-st-{idx}-add-in"),
                        "+ Add input",
                        !busy && pending_non_empty,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.initiative_panel.draft.as_mut() {
                                    let key = d
                                        .pending_input_key
                                        .remove(&idx)
                                        .unwrap_or_default()
                                        .trim()
                                        .to_string();
                                    if !key.is_empty() {
                                        if let Some(stage) = d.spec.stages.get_mut(idx) {
                                            stage.inputs.entry(key).or_default();
                                            d.check_result = None;
                                        }
                                    }
                                    cx.notify();
                                }
                            });
                            this.sync_initiative_inputs(cx);
                        }),
                    ));
                    st_box = st_box.child(add_in_row);
                }

                // Upstream `after` dependencies
                let other_stages: Vec<String> = all_stage_ids
                    .iter()
                    .enumerate()
                    .filter(|(other_idx, id)| *other_idx != idx && !id.trim().is_empty())
                    .map(|(_, id)| id.clone())
                    .collect();
                if !other_stages.is_empty() {
                    let mut after_row = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .child(caption("After:", theme));
                    for dep in other_stages {
                        let active = st.after.contains(&dep);
                        let dep_click = dep.clone();
                        after_row = after_row.child(
                            small_btn(
                                &format!("init-st-{idx}-after-{dep}"),
                                &if active {
                                    format!("✓ {dep}")
                                } else {
                                    dep.clone()
                                },
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                                            if let Some(stage) = d.spec.stages.get_mut(idx) {
                                                if stage.after.contains(&dep_click) {
                                                    stage.after.retain(|x| x != &dep_click);
                                                } else {
                                                    stage.after.push(dep_click.clone());
                                                }
                                                d.check_result = None;
                                            }
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                            .when(active, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    }
                    st_box = st_box.child(after_row);
                }

                card = card.child(st_box);
            }

            let next_proj = stage_projects.first().cloned().unwrap_or_default();
            card = card.child(div().flex().flex_row().child(small_btn(
                "init-draft-add-stage",
                "+ Add stage",
                !busy,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        if let Some(d) = s.initiative_panel.draft.as_mut() {
                            let next_num = d.spec.stages.len() + 1;
                            let prev_id = d.spec.stages.last().map(|st| st.id.clone());
                            d.spec.stages.push(InitiativeStageSpec {
                                id: format!("stage-{next_num}"),
                                project_id: next_proj.clone(),
                                workflow: String::new(),
                                operation: None,
                                wait_for: StageWaitFor::Merged,
                                after: prev_id
                                    .filter(|id| !id.trim().is_empty())
                                    .into_iter()
                                    .collect(),
                                on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                                inputs: BTreeMap::new(),
                            });
                            d.check_result = None;
                            cx.notify();
                        }
                    });
                    this.sync_initiative_inputs(cx);
                }),
            )));
        }

        if let Some(ref res) = draft.check_result {
            if res.ok {
                card = card.child(
                    div()
                        .p(theme.space(Space::Sm))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .border_1()
                        .border_color(theme.tone_success_fg())
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.tone_success_fg())
                        .child("Initiative spec passed validation."),
                );
            } else if !res.errors.is_empty() {
                card = card.child(error_box(res.errors.join("\n"), theme));
            }
        } else if let Some(ref err) = draft.error {
            card = card.child(error_box(err.clone(), theme));
        }

        card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(Space::Sm))
                .child(small_btn(
                    "init-draft-validate",
                    if draft.checking {
                        "Validating..."
                    } else {
                        "Validate"
                    },
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.check_initiative_draft(cx));
                    }),
                ))
                .child(primary_btn(
                    "init-draft-define",
                    if draft.defining {
                        "Defining..."
                    } else {
                        "Define initiative"
                    },
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.define_initiative_draft(cx));
                    }),
                ))
                .child(small_btn(
                    "init-draft-cancel",
                    "Cancel",
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.initiative_panel.draft = None;
                            s.initiative_panel.error = None;
                            cx.notify();
                        });
                    }),
                )),
        )
    }
}

fn apply_init_field_edit(
    s: &mut crate::workspace::DesktopStore,
    binding: &InitFieldBinding,
    text: String,
) {
    let Some(d) = s.initiative_panel.draft.as_mut() else {
        return;
    };
    match binding {
        InitFieldBinding::Id => {
            d.spec.id = text;
            d.check_result = None;
            d.error = None;
        }
        InitFieldBinding::Description => {
            d.spec.description = text;
            d.check_result = None;
        }
        InitFieldBinding::Json => {
            d.json_source = text;
            d.json_error = None;
            d.check_result = None;
            d.error = None;
        }
        InitFieldBinding::StageId(idx) => {
            if let Some(st) = d.spec.stages.get_mut(*idx) {
                st.id = text;
                d.check_result = None;
            }
        }
        InitFieldBinding::StageWorkflow(idx) => {
            if let Some(st) = d.spec.stages.get_mut(*idx) {
                st.workflow = text;
                d.check_result = None;
            }
        }
        InitFieldBinding::StageInput { stage_idx, key } => {
            if let Some(st) = d.spec.stages.get_mut(*stage_idx) {
                st.inputs.insert(key.clone(), text);
                d.check_result = None;
            }
        }
        InitFieldBinding::StagePendingInputKey(idx) => {
            d.pending_input_key.insert(*idx, text);
        }
    }
}

fn labeled_field(label: &str, input: Entity<TextInput>, theme: &DesktopTheme) -> Div {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(theme.space(Space::Xxs))
        .child(caption(label, theme))
        .child(input)
}

fn caption(text: impl Into<SharedString>, theme: &DesktopTheme) -> Div {
    div()
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(theme.ink_muted())
        .child(text.into())
}

fn error_box(text: impl Into<SharedString>, theme: &DesktopTheme) -> Div {
    div()
        .w_full()
        .p(theme.space(Space::Sm))
        .rounded(theme.radius(RadiusStep::Sm))
        .bg(theme.tone_danger_bg())
        .border_1()
        .border_color(theme.tone_danger_fg())
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(theme.tone_danger_fg())
        .child(text.into())
}
