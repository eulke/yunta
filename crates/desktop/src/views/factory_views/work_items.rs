//! Native GPUI Work Items inbox inside `Delivery -> Work Items`.
//!
//! Covers request submission (local workflow or published team operation with
//! typed contract inputs from `available_contracts` on the selected consumer
//! workspace), read-only target diagnosis (`work.diagnose`), project selection
//! (`NeedsSelection`), preflight-verified confirmation (`Ready`), owning-team
//! accept/decline (`Requested`), continuing an existing Work Item into a
//! defined initiative (`initiative.start { id, workspace, work_item }`),
//! history and run/delivery inspection (`work.list { target }`), opening linked
//! runs, and navigating to related initiatives.

use std::collections::{BTreeMap, BTreeSet};

use gpui::{div, prelude::*, Context, Div, Entity, SharedString};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_domain::event::RunOutcome;
use yunta_domain::ingestion::WorkItemSource;
use yunta_domain::initiative::{InitiativeState, InitiativeView};
use yunta_domain::routing::{WorkDiagnosisSuggestion, WorkspaceWorkflowEntry};
use yunta_domain::workspaces::{WorkAction, WorkItem, WorkStatus, Workspace};

use super::workspace_admin::told;
use super::{
    primary_btn, section_label, small_btn, DesktopTheme, FactoryWorkspaceView,
    PendingDestructiveAction,
};
use crate::theme::mono_font_family;
use crate::views::render_operation_inputs_card;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{format_run_status, WorkSubtab};
use crate::workspaces_model::{
    available_operation_names, format_access, format_work_status, operation_contract,
    runnable_projects, source_title, work_item_can_continue_in_initiative, KnownBridge, PlacePick,
    SubmitRefusal, WorkInboxState, WorkSubmitDraft,
};

/// Maximum scrollable height in logical pixels for read-only operation inputs in Work detail and review (`220px`).
const WORK_OPERATION_INPUTS_MAX_HEIGHT_PX: f32 = 220.0;

impl FactoryWorkspaceView {
    /// Returns a managed Work Items published-operation input `TextInput` entity for `key`.
    #[must_use]
    pub fn work_op_input_entity(&self, input_key: &str) -> Option<&Entity<TextInput>> {
        self.work_op_inputs
            .iter()
            .find(|(k, _)| k.ends_with(&format!(":{input_key}")))
            .map(|(_, entity)| entity)
    }

    /// Synchronizes the Work Items composer `TextInput` entities (including declared
    /// published-operation contract inputs keyed by `input_epoch`) with
    /// `store.work_inbox.submit_draft`.
    pub(super) fn sync_work_inbox_inputs(&mut self, cx: &mut Context<Self>) {
        let (theme, wf, req, disabled, op_specs) = {
            let s = self.store.read(cx);
            let can_mutate =
                WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some());
            let draft = &s.work_inbox.submit_draft;
            let mut specs: Vec<(String, String, String)> = Vec::new();
            if s.work_inbox.submit_open {
                if let Some(ref op_name) = draft.operation {
                    if let Some(ws) = s
                        .workspace_admin
                        .workspaces
                        .iter()
                        .find(|w| w.id == draft.workspace)
                    {
                        if let Some(contract) = operation_contract(ws, op_name) {
                            for key in &contract.inputs {
                                let entity_key = format!(
                                    "{}:{}:{}:{}",
                                    draft.input_epoch, draft.workspace, op_name, key
                                );
                                let val = draft.inputs.get(key).cloned().unwrap_or_default();
                                specs.push((entity_key, key.clone(), val));
                            }
                        }
                    }
                }
            }
            (
                s.theme,
                draft.workflow.clone(),
                draft.request.clone(),
                !can_mutate || draft.submitting,
                specs,
            )
        };
        if wf != self.last_work_workflow {
            self.last_work_workflow = wf.clone();
            self.work_workflow_input.update(cx, |inp, cx| {
                inp.set_theme(theme);
                inp.set_disabled(disabled, None);
                inp.set_text(wf, cx);
            });
        } else {
            self.work_workflow_input.update(cx, |inp, _| {
                inp.set_theme(theme);
                inp.set_disabled(disabled, None);
            });
        }
        if req != self.last_work_request {
            self.last_work_request = req.clone();
            self.work_request_input.update(cx, |inp, cx| {
                inp.set_theme(theme);
                inp.set_disabled(disabled, None);
                inp.set_text(req, cx);
            });
        } else {
            self.work_request_input.update(cx, |inp, _| {
                inp.set_theme(theme);
                inp.set_disabled(disabled, None);
            });
        }

        let active_keys: BTreeSet<String> = op_specs.iter().map(|(ek, ..)| ek.clone()).collect();
        self.work_op_inputs.retain(|k, _| active_keys.contains(k));

        for (entity_key, input_key, val) in op_specs {
            if let Some(entity) = self.work_op_inputs.get(&entity_key) {
                entity.update(cx, |ti, cx| {
                    ti.set_theme(theme);
                    ti.set_disabled(disabled, None);
                    ti.set_text(val, cx);
                });
            } else {
                let placeholder = format!("Value for `{input_key}`...");
                let entity = cx.new(|cx| {
                    TextInput::new(placeholder, false, theme, cx).with_submit_on_enter(false)
                });
                entity.update(cx, |ti, cx| {
                    ti.set_disabled(disabled, None);
                    if !val.is_empty() {
                        ti.set_text(val, cx);
                    }
                });
                let store_sub = self.store.clone();
                let key_sub = input_key.clone();
                cx.subscribe(&entity, move |_this, _, event, cx| {
                    if let TextInputEvent::Changed(text) = event {
                        store_sub.update(cx, |s, cx| {
                            s.work_inbox
                                .submit_draft
                                .inputs
                                .insert(key_sub.clone(), text.clone());
                            s.work_inbox.submit_draft.refusal = None;
                            cx.notify();
                        });
                    }
                })
                .detach();
                self.work_op_inputs.insert(entity_key, entity);
            }
        }
    }

    /// Renders `WorkSubtab::WorkItems`.
    pub(super) fn render_work_items(
        &self,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (
            items,
            selected_item,
            workspaces,
            ws_workflows,
            defined_initiatives,
            initiative_starting,
            filter,
            loading,
            list_error,
            detail_loading,
            detail_error,
            submit_open,
            draft,
            diagnose_loading,
            diagnose_error,
            diagnose_suggestions,
            diagnose_for_item,
            review_item_id,
            review_preflight,
            review_preflight_loading,
            review_preflight_error,
            responding_id,
            respond_error,
            can_mutate,
            bridges,
        ) = {
            let s = self.store.read(cx);
            let defined_inits: Vec<InitiativeView> = s
                .initiatives
                .iter()
                .filter(|it| it.state == InitiativeState::Defined)
                .cloned()
                .collect();
            (
                s.work_inbox.items.clone(),
                s.work_inbox.active_item().cloned(),
                s.workspace_admin.workspaces.clone(),
                s.workspace_admin.workspace_workflows.clone(),
                defined_inits,
                s.initiative_panel.starting_id.is_some(),
                s.work_inbox.workspace_filter.clone(),
                s.work_inbox.loading,
                s.work_inbox.error.clone(),
                s.work_inbox.detail_loading,
                s.work_inbox.detail_error.clone(),
                s.work_inbox.submit_open,
                s.work_inbox.submit_draft.clone(),
                s.work_inbox.diagnose_loading,
                s.work_inbox.diagnose_error.clone(),
                s.work_inbox.diagnose_suggestions.clone(),
                s.work_inbox.diagnose_for_item.clone(),
                s.work_inbox.review_item_id.clone(),
                s.work_inbox.review_preflight.clone(),
                s.work_inbox.review_preflight_loading,
                s.work_inbox.review_preflight_error.clone(),
                s.work_inbox.responding_id.clone(),
                s.work_inbox.respond_error.clone(),
                WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some()),
                s.workspace_admin.bridges.clone(),
            )
        };

        let runnable_workspaces: Vec<Workspace> = workspaces
            .iter()
            .filter(|w| !runnable_projects(w).is_empty())
            .cloned()
            .collect();

        // Filter & action toolbar
        let mut filter_chips = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme.space(Space::Xs))
            .child(
                small_btn(
                    "work-items-filter-all",
                    "All workspaces",
                    true,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.load_work_items(Some(None), cx));
                    }),
                )
                .when(filter.is_none(), |el| {
                    el.bg(theme.control_selected())
                        .border_color(theme.control_selected_border())
                }),
            );
        for ws in &workspaces {
            let wid = ws.id.clone();
            let active = filter.as_deref() == Some(wid.as_str());
            filter_chips = filter_chips.child(
                small_btn(
                    &format!("work-items-filter-{wid}"),
                    &ws.name,
                    true,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.load_work_items(Some(Some(wid.clone())), cx));
                    }),
                )
                .when(active, |el| {
                    el.bg(theme.control_selected())
                        .border_color(theme.control_selected_border())
                }),
            );
        }

        let default_submit_ws = filter
            .as_ref()
            .filter(|id| runnable_workspaces.iter().any(|w| &w.id == *id))
            .cloned()
            .or_else(|| runnable_workspaces.first().map(|w| w.id.clone()));

        let toolbar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(theme.space(Space::Sm))
            .child(filter_chips)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(Space::Xs))
                    .child(small_btn(
                        "work-items-refresh",
                        "Refresh",
                        !loading,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.load_work_items(None, cx));
                        }),
                    ))
                    .when(can_mutate && default_submit_ws.is_some(), |row| {
                        let initial_ws = default_submit_ws.clone().unwrap_or_default();
                        row.child(primary_btn(
                            "work-items-new-btn",
                            if submit_open {
                                "Close composer"
                            } else {
                                "+ New work item"
                            },
                            !draft.submitting,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                let open_ws = this.store.update(cx, |s, cx| {
                                    s.work_inbox.submit_open = !s.work_inbox.submit_open;
                                    s.work_inbox.submit_draft.refusal = None;
                                    s.work_inbox.invalidate_diagnose();
                                    if s.work_inbox.submit_open
                                        && s.work_inbox.submit_draft.workspace.is_empty()
                                    {
                                        s.work_inbox.submit_draft.set_workspace(initial_ws.clone());
                                    }
                                    let ws_to_load = s
                                        .work_inbox
                                        .submit_open
                                        .then(|| s.work_inbox.submit_draft.workspace.clone())
                                        .filter(|w| !w.is_empty());
                                    cx.notify();
                                    ws_to_load
                                });
                                this.sync_work_inbox_inputs(cx);
                                if let Some(wid) = open_ws {
                                    this.connection
                                        .update(cx, |c, cx| c.load_workspace_workflows(wid, cx));
                                }
                            }),
                        ))
                    }),
            );

        let mut col = div()
            .flex()
            .flex_col()
            .gap(theme.space(Space::Md))
            .child(toolbar);

        if !can_mutate {
            col = col.child(caption(
                "Read-only mode: submitting requests and responding to work items are disabled.",
                theme,
            ));
        }
        if let Some(err) = list_error {
            col = col.child(error_box(err, theme));
        }
        if let Some(err) = respond_error {
            col = col.child(error_box(err, theme));
        }

        // Composer card
        if submit_open && can_mutate {
            col = col.child(self.render_work_item_composer(
                &draft,
                &runnable_workspaces,
                &ws_workflows,
                diagnose_loading,
                diagnose_error.as_deref(),
                &diagnose_suggestions,
                diagnose_for_item.is_none(),
                theme,
                cx,
            ));
        }

        // Master-detail split: list of items + detail panel
        let visible_items: Vec<WorkItem> = items
            .into_iter()
            .filter(|i| filter.as_ref().is_none_or(|f| &i.workspace == f))
            .collect();

        if loading && visible_items.is_empty() {
            col = col.child(caption("Loading work items...", theme));
        } else if visible_items.is_empty() {
            col = col.child(
                div()
                    .p(theme.space(Space::Md))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("No work items found for this workspace filter."),
            );
        } else {
            let mut list_col = div().flex().flex_col().gap(theme.space(Space::Sm));
            for item in visible_items {
                let is_sel = selected_item.as_ref().is_some_and(|sel| sel.id == item.id);
                let busy = responding_id.is_some();
                list_col = list_col.child(self.render_work_item_row(
                    &item,
                    is_sel,
                    can_mutate && item.can_respond,
                    busy,
                    &bridges,
                    theme,
                    cx,
                ));
            }
            col = col.child(list_col);
        }

        // Selected item detail panel (history, runs/deliveries, review panel, continue in initiative, diagnose)
        if let Some(detail) = selected_item {
            let is_reviewing = review_item_id.as_deref() == Some(detail.id.as_str());
            let show_item_diag = diagnose_for_item.as_deref() == Some(detail.id.as_str());
            col = col.child(self.render_work_item_detail(
                &detail,
                &defined_initiatives,
                initiative_starting,
                detail_loading,
                detail_error.as_deref(),
                is_reviewing,
                review_preflight.as_ref(),
                review_preflight_loading,
                review_preflight_error.as_deref(),
                show_item_diag,
                diagnose_loading,
                diagnose_error.as_deref(),
                &diagnose_suggestions,
                can_mutate,
                can_mutate && detail.can_respond,
                responding_id.is_some(),
                &bridges,
                theme,
                cx,
            ));
        } else {
            if detail_loading {
                col = col.child(caption("Loading work item details...", theme));
            }
            if let Some(err) = detail_error {
                col = col.child(error_box(err, theme));
            }
        }

        col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_work_item_composer(
        &self,
        draft: &WorkSubmitDraft,
        runnable_workspaces: &[Workspace],
        ws_workflows: &BTreeMap<String, Vec<WorkspaceWorkflowEntry>>,
        diagnose_loading: bool,
        diagnose_error: Option<&str>,
        diagnose_suggestions: &[WorkDiagnosisSuggestion],
        show_composer_diag: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let active_ws = runnable_workspaces.iter().find(|w| w.id == draft.workspace);
        let runnable = active_ws.map(runnable_projects).unwrap_or_default();
        let available_ops = active_ws.map(available_operation_names).unwrap_or_default();
        let selected_contract = draft
            .operation
            .as_deref()
            .and_then(|op| active_ws.and_then(|w| operation_contract(w, op)));
        let workflows = ws_workflows
            .get(&draft.workspace)
            .cloned()
            .unwrap_or_default();
        let local = draft.needs_local_workflow();
        let busy = draft.submitting;

        let mut card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.control_selected_border())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm))
            .child(section_label("NEW WORK ITEM", theme))
            .child(caption(
                "Submit a request to a workspace or published team operation. You can run a read-only diagnosis before submitting.",
                theme,
            ));

        // Workspace selector
        let mut ws_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme.space(Space::Xs))
            .child(caption("Workspace:", theme));
        if runnable_workspaces.len() > 1 {
            ws_row = ws_row.child(
                small_btn(
                    "wi-compose-ws-auto",
                    "Resolve from request",
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.work_inbox.submit_draft.set_workspace(String::new());
                            s.work_inbox.invalidate_diagnose();
                            cx.notify();
                        });
                    }),
                )
                .when(draft.workspace.is_empty(), |el| {
                    el.bg(theme.control_selected())
                        .border_color(theme.control_selected_border())
                }),
            );
        }
        for ws in runnable_workspaces {
            let wid = ws.id.clone();
            let active = draft.workspace == wid;
            ws_row = ws_row.child(
                small_btn(
                    &format!("wi-compose-ws-{wid}"),
                    &ws.name,
                    !busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.work_inbox.submit_draft.set_workspace(wid.clone());
                            s.work_inbox.invalidate_diagnose();
                            cx.notify();
                        });
                        this.sync_work_inbox_inputs(cx);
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

        // Optional team operation selector
        if !available_ops.is_empty() {
            let mut op_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(theme.space(Space::Xs))
                .child(caption("Team operation:", theme))
                .child(
                    small_btn(
                        "wi-compose-op-none",
                        "Local workflow only",
                        !busy,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.work_inbox.submit_draft.set_operation(None);
                                cx.notify();
                            });
                            this.sync_work_inbox_inputs(cx);
                        }),
                    )
                    .when(draft.operation.is_none(), |el| {
                        el.bg(theme.control_selected())
                            .border_color(theme.control_selected_border())
                    }),
                );
            for op in available_ops {
                let active = draft.operation.as_deref() == Some(op.as_str());
                let op_click = op.clone();
                op_row = op_row.child(
                    small_btn(
                        &format!("wi-compose-op-{op}"),
                        &op,
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.work_inbox
                                    .submit_draft
                                    .set_operation(Some(op_click.clone()));
                                cx.notify();
                            });
                            this.sync_work_inbox_inputs(cx);
                        }),
                    )
                    .when(active, |el| {
                        el.bg(theme.control_selected())
                            .border_color(theme.control_selected_border())
                    }),
                );
            }
            card = card.child(op_row);

            if let Some(ref op_name) = draft.operation {
                if let Some(contract) = selected_contract {
                    if !contract.inputs.is_empty() {
                        let mut inputs_box = div()
                            .p(theme.space(Space::Sm))
                            .rounded(theme.radius(RadiusStep::Xs))
                            .bg(theme.surface_base())
                            .border_1()
                            .border_color(theme.border_subtle())
                            .flex()
                            .flex_col()
                            .gap(theme.space(Space::Xs))
                            .child(section_label(
                                &format!("OPERATION INPUTS ({})", contract.inputs.len()),
                                theme,
                            ));
                        for key in &contract.inputs {
                            let entity_key = format!(
                                "{}:{}:{}:{}",
                                draft.input_epoch, draft.workspace, op_name, key
                            );
                            if let Some(inp) = self.work_op_inputs.get(&entity_key).cloned() {
                                inputs_box = inputs_box.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(theme.space(Space::Xxs))
                                        .child(caption(format!("{key} (required):"), theme))
                                        .child(inp),
                                );
                            }
                        }
                        if !contract.outputs.is_empty() {
                            inputs_box = inputs_box.child(caption(
                                format!(
                                    "Public outputs returned on completion: {}",
                                    contract.outputs.join(", ")
                                ),
                                theme,
                            ));
                        }
                        card = card.child(inputs_box);
                    } else if !contract.outputs.is_empty() {
                        card = card.child(caption(
                            format!(
                                "No inputs required. Public outputs returned on completion: {}",
                                contract.outputs.join(", ")
                            ),
                            theme,
                        ));
                    } else {
                        card = card.child(caption(
                            "No structured inputs declared for this operation.",
                            theme,
                        ));
                    }
                } else {
                    card = card.child(caption(
                        "No structured inputs declared for this operation.",
                        theme,
                    ));
                }

                card = card.child(
                    div().flex().flex_row().child(
                        small_btn(
                            "wi-compose-continue-local",
                            if draft.continue_locally {
                                "✓ Continue with local workflow after success"
                            } else {
                                "Continue with local workflow after success"
                            },
                            !busy,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    s.work_inbox.submit_draft.continue_locally =
                                        !s.work_inbox.submit_draft.continue_locally;
                                    cx.notify();
                                });
                            }),
                        )
                        .when(draft.continue_locally, |el| {
                            el.bg(theme.control_selected())
                                .border_color(theme.control_selected_border())
                        }),
                    ),
                );
            }
        }

        // Local project + workflow
        if local {
            let mut proj_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(theme.space(Space::Xs))
                .child(caption("Target project:", theme));
            if draft.operation.is_none() {
                proj_row = proj_row.child(
                    small_btn(
                        "wi-compose-proj-auto",
                        "Resolve from workspace",
                        !busy,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.work_inbox.submit_draft.project = None;
                                cx.notify();
                            });
                        }),
                    )
                    .when(draft.project.is_none(), |el| {
                        el.bg(theme.control_selected())
                            .border_color(theme.control_selected_border())
                    }),
                );
            }
            for proj in &runnable {
                let active = draft.project.as_deref() == Some(proj.as_str());
                let p_click = proj.clone();
                proj_row = proj_row.child(
                    small_btn(
                        &format!("wi-compose-proj-{proj}"),
                        proj,
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.work_inbox.submit_draft.project = Some(p_click.clone());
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
            if active_ws.is_some() {
                card = card.child(proj_row);
            }

            card = card
                .child(caption("Local workflow:", theme))
                .child(self.work_workflow_input.clone());

            let filtered_wfs: Vec<_> = workflows
                .iter()
                .filter(|w| w.can_run && draft.project.as_ref().is_none_or(|p| &w.project == p))
                .collect();
            if !filtered_wfs.is_empty() {
                let mut wf_chips = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme.space(Space::Xs));
                for entry in filtered_wfs {
                    let wf_name = entry.workflow.clone();
                    let proj_name = entry.project.clone();
                    let label = format!("{} ({})", entry.workflow, entry.project);
                    wf_chips = wf_chips.child(small_btn(
                        &format!("wi-compose-wf-{}-{}", entry.project, entry.workflow),
                        &label,
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.work_inbox.submit_draft.workflow = wf_name.clone();
                                if s.work_inbox.submit_draft.project.is_none() {
                                    s.work_inbox.submit_draft.project = Some(proj_name.clone());
                                }
                                cx.notify();
                            });
                        }),
                    ));
                }
                card = card.child(wf_chips);
            }
        }

        // Request description
        card = card
            .child(caption("Request:", theme))
            .child(self.work_request_input.clone());

        // Read-only diagnosis results for composer
        if show_composer_diag {
            if diagnose_loading {
                card = card.child(caption(
                    "Running read-only target diagnosis (no run is started)...",
                    theme,
                ));
            }
            if let Some(err) = diagnose_error {
                card = card.child(error_box(err.to_string(), theme));
            }
            if !diagnose_suggestions.is_empty() {
                let mut diag_box = div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs))
                    .child(section_label("DIAGNOSIS SUGGESTIONS (READ-ONLY)", theme));
                for (idx, sug) in diagnose_suggestions.iter().enumerate() {
                    let p_apply = sug.project.clone();
                    let w_apply = sug.workflow.clone();
                    diag_box = diag_box.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme.space(Space::Sm))
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(theme.scaled(12.0))
                                            .text_color(theme.ink_primary())
                                            .child(SharedString::from(format!(
                                                "{}  /  {}",
                                                sug.project, sug.workflow
                                            ))),
                                    )
                                    .child(caption(sug.reason.clone(), theme)),
                            )
                            .child(small_btn(
                                &format!("wi-compose-apply-diag-{idx}"),
                                "Use suggestion",
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.work_inbox.submit_draft.project = Some(p_apply.clone());
                                        s.work_inbox.submit_draft.workflow = w_apply.clone();
                                        s.work_inbox.submit_draft.refusal = None;
                                        cx.notify();
                                    });
                                }),
                            )),
                    );
                }
                card = card.child(diag_box);
            }
        }

        match &draft.refusal {
            Some(SubmitRefusal::Said(why)) => {
                card = card.child(error_box(why.clone(), theme));
            }
            Some(SubmitRefusal::WhichPlace(choice)) => {
                let mut places = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.space(Space::Xs))
                    .child(told("wi-compose-which-place", choice.question(), theme));
                for place in choice.picks() {
                    let id = match &place {
                        PlacePick::Workspace(id) | PlacePick::Project(id) => id.clone(),
                    };
                    places = places.child(small_btn(
                        &format!("wi-compose-send-to-{id}"),
                        &id,
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.submit_work_item_to(place.clone(), cx));
                        }),
                    ));
                }
                card = card.child(places);
            }
            None => {}
        }

        let ws_diag = draft.workspace.clone();
        let req_diag = draft.request.clone();
        let wf_diag = (!draft.workflow.trim().is_empty()).then(|| draft.workflow.clone());
        let proj_diag = draft.project.clone();

        card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(Space::Sm))
                .child(small_btn(
                    "wi-compose-diagnose",
                    if diagnose_loading && show_composer_diag {
                        "Diagnosing..."
                    } else {
                        "Diagnose target"
                    },
                    !busy && !draft.workspace.is_empty() && !draft.request.trim().is_empty(),
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection.update(cx, |c, cx| {
                            c.diagnose_work_target(
                                ws_diag.clone(),
                                req_diag.clone(),
                                wf_diag.clone(),
                                proj_diag.clone(),
                                None,
                                cx,
                            );
                        });
                    }),
                ))
                .child(primary_btn(
                    "wi-compose-submit",
                    if busy {
                        "Submitting..."
                    } else {
                        "Submit request"
                    },
                    !busy && !draft.request.trim().is_empty(),
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.connection.update(cx, |c, cx| c.submit_work_item(cx));
                    }),
                ))
                .child(small_btn(
                    "wi-compose-cancel",
                    "Cancel",
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.work_inbox.submit_open = false;
                            s.work_inbox.submit_draft.refusal = None;
                            s.work_inbox.invalidate_diagnose();
                            cx.notify();
                        });
                    }),
                )),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_work_item_row(
        &self,
        item: &WorkItem,
        selected: bool,
        can_respond: bool,
        busy: bool,
        bridges: &[KnownBridge],
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let id_select = item.id.clone();
        let status_label = format_work_status(item.status);
        let status_color = match item.status {
            WorkStatus::NeedsSelection | WorkStatus::Requested => theme.tone_warning_fg(),
            WorkStatus::Ready | WorkStatus::Running => theme.tone_info_fg(),
            WorkStatus::Finished => theme.tone_success_fg(),
            WorkStatus::Declined | WorkStatus::Stopped | WorkStatus::Closed => theme.ink_muted(),
        };

        let mut meta = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme.space(Space::Xs))
            .child(
                div()
                    .px(theme.space(Space::Xs))
                    .py(theme.space(Space::Xxs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(status_color)
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(status_color)
                    .child(status_label),
            )
            .child(caption(
                match &item.project {
                    Some(proj) => format!("{} / {proj}", item.workspace),
                    None => item.workspace.clone(),
                },
                theme,
            ));

        if let Some(ref op) = item.operation {
            meta = meta.child(caption(format!("operation {op}"), theme));
        }
        if !item.workflow.is_empty() {
            meta = meta.child(caption(item.workflow.clone(), theme));
        }
        meta = meta.child(caption(format!("by {}", item.actor), theme));
        meta = meta.children(brought_by(item, bridges).map(|by| caption(by, theme)));

        if let Some(ref init_id) = item.initiative_id {
            let init_jump = init_id.clone();
            meta = meta.child(small_btn(
                &format!("wi-row-init-{}-{init_id}", item.id),
                &format!("Initiative {init_id} →"),
                true,
                theme,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.jump_to_initiative(init_jump.clone(), cx);
                }),
            ));
        }

        let mut actions = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme.space(Space::Xs));

        if let Some(ref rid) = item.run_id {
            let rid_open = rid.as_str().to_string();
            actions = actions.child(small_btn(
                &format!("wi-row-open-run-{}", item.id),
                &format!("Open Run r/{} →", rid.short_id()),
                true,
                theme,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.connection
                        .update(cx, |c, cx| c.open_run_by_id(rid_open.clone(), cx));
                }),
            ));
        }

        if can_respond && item.status == WorkStatus::NeedsSelection {
            let ws_diag = item.workspace.clone();
            let req_diag = item.request.clone();
            let wf_diag = (!item.workflow.is_empty()).then(|| item.workflow.clone());
            let id_diag = item.id.clone();
            actions = actions.child(small_btn(
                &format!("wi-row-diagnose-{}", item.id),
                "Diagnose",
                !busy,
                theme,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.store.update(cx, |s, cx| {
                        s.work_inbox.selected_id = Some(id_diag.clone());
                        cx.notify();
                    });
                    this.connection.update(cx, |c, cx| {
                        c.diagnose_work_target(
                            ws_diag.clone(),
                            req_diag.clone(),
                            wf_diag.clone(),
                            None,
                            Some(id_diag.clone()),
                            cx,
                        );
                    });
                }),
            ));
            for choice in &item.choices {
                let id_resp = item.id.clone();
                let proj_resp = choice.clone();
                let suggested = item.suggested_project.as_deref() == Some(choice.as_str());
                let label = if suggested {
                    format!("Select {choice} (Suggested)")
                } else {
                    format!("Select {choice}")
                };
                actions = actions.child(small_btn(
                    &format!("wi-row-select-{}-{choice}", item.id),
                    &label,
                    !busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.connection.update(cx, |c, cx| {
                            c.respond_work_item(
                                id_resp.clone(),
                                WorkAction::Select,
                                Some(proj_resp.clone()),
                                cx,
                            );
                        });
                    }),
                ));
            }
        }

        if can_respond && matches!(item.status, WorkStatus::Ready | WorkStatus::Requested) {
            let id_review = item.id.clone();
            let label = if item.status == WorkStatus::Requested {
                "Review request"
            } else {
                "Review and start"
            };
            actions = actions.child(primary_btn(
                &format!("wi-row-review-{}", item.id),
                label,
                !busy,
                theme,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.connection
                        .update(cx, |c, cx| c.begin_review_work_item(id_review.clone(), cx));
                }),
            ));
        }

        div()
            .id(SharedString::from(format!("work-item-row-{}", item.id)))
            .cursor_pointer()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(if selected {
                theme.control_selected_border()
            } else {
                theme.border_subtle()
            })
            .hover(|st| st.bg(theme.control_highlight()))
            .flex()
            .flex_col()
            .gap(theme.space(Space::Xs))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.connection
                    .update(cx, |c, cx| c.load_work_item_detail(id_select.clone(), cx));
            }))
            .child(meta)
            .child(
                div()
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(item.request.clone())),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme.space(Space::Sm))
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(item.id.clone())),
                    )
                    .child(actions),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_work_item_detail(
        &self,
        item: &WorkItem,
        defined_initiatives: &[InitiativeView],
        initiative_starting: bool,
        detail_loading: bool,
        detail_error: Option<&str>,
        is_reviewing: bool,
        review_preflight: Option<&yunta_protocol::views::PreflightReport>,
        review_preflight_loading: bool,
        review_preflight_error: Option<&str>,
        show_item_diag: bool,
        diagnose_loading: bool,
        diagnose_error: Option<&str>,
        diagnose_suggestions: &[WorkDiagnosisSuggestion],
        can_mutate: bool,
        can_respond: bool,
        busy: bool,
        bridges: &[KnownBridge],
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.border_default())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Md));

        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(theme.space(Space::Sm))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(Space::Xs))
                    .child(section_label(
                        &format!(
                            "WORK ITEM {} · {}",
                            item.id,
                            format_work_status(item.status)
                        ),
                        theme,
                    )),
            );

        if let Some(ref init_id) = item.initiative_id {
            let init_jump = init_id.clone();
            header = header.child(small_btn(
                &format!("wi-detail-init-{init_id}"),
                &format!("Open Initiative {init_id} →"),
                true,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.jump_to_initiative(init_jump.clone(), cx);
                }),
            ));
        }

        card = card.child(header).child(
            div()
                .text_size(theme.scaled(12.5))
                .text_color(theme.ink_primary())
                .child(SharedString::from(item.request.clone())),
        );
        if let Some(by) = brought_by(item, bridges) {
            let reference = item.external_ref.as_deref();
            let reference = reference.map(|reference| format!("  ·  {reference}"));
            let by = by + &reference.unwrap_or_default();
            card = card.child(told("wi-detail-brought-by", by, theme));
        }

        if detail_loading {
            card = card.child(caption("Loading history and deliveries...", theme));
        }
        if let Some(err) = detail_error {
            card = card.child(error_box(err.to_string(), theme));
        }

        // Target preview if provided
        if let Some(ref preview) = item.preview {
            let mut scope = preview.writable_paths.clone();
            if preview.dynamic_scope {
                scope.push("paths selected at runtime".to_string());
            }
            let scope_label = if scope.is_empty() {
                "read only".to_string()
            } else {
                scope.join(", ")
            };
            card = card.child(caption(
                format!(
                    "Target: {} / {}  ·  Write scope: {scope_label}",
                    preview
                        .workspace
                        .as_deref()
                        .unwrap_or(item.workspace.as_str()),
                    preview.project_id
                ),
                theme,
            ));
        }

        // Continue existing work item into a defined initiative (`initiative.start { id, workspace, work_item }`)
        if can_mutate
            && work_item_can_continue_in_initiative(item)
            && !defined_initiatives.is_empty()
        {
            let mut cont_row = div()
                .p(theme.space(Space::Sm))
                .rounded(theme.radius(RadiusStep::Xs))
                .bg(theme.surface_base())
                .border_1()
                .border_color(theme.border_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xs))
                .child(section_label("CONTINUE IN INITIATIVE", theme))
                .child(caption(
                    "Start a defined initiative with this work item to preserve work identity across operation and workflow stages.",
                    theme,
                ));
            let mut init_btns = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs));
            for init in defined_initiatives {
                let iid = init.id.clone();
                let ws_id = item.workspace.clone();
                let wi_id = item.id.clone();
                init_btns = init_btns.child(small_btn(
                    &format!("wi-continue-init-{}-{iid}", item.id),
                    &format!("Start `{iid}` →"),
                    !busy && !initiative_starting,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection.update(cx, |c, cx| {
                            c.start_initiative(
                                iid.clone(),
                                Some(ws_id.clone()),
                                Some(wi_id.clone()),
                                cx,
                            );
                        });
                    }),
                ));
            }
            cont_row = cont_row.child(init_btns);
            card = card.child(cont_row);
        }

        // Read-only diagnosis results for this `NeedsSelection` item
        if show_item_diag {
            if diagnose_loading {
                card = card.child(caption("Diagnosing target project (read-only)...", theme));
            }
            if let Some(err) = diagnose_error {
                card = card.child(error_box(err.to_string(), theme));
            }
            if !diagnose_suggestions.is_empty() {
                let mut diag_col = div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs))
                    .child(section_label("READ-ONLY DIAGNOSIS", theme));
                for (idx, sug) in diagnose_suggestions.iter().enumerate() {
                    let id_sel = item.id.clone();
                    let proj_sel = sug.project.clone();
                    let eligible = item.choices.iter().any(|c| c == &sug.project);
                    diag_col = diag_col.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme.space(Space::Sm))
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(theme.scaled(12.0))
                                            .text_color(theme.ink_primary())
                                            .child(SharedString::from(format!(
                                                "{}  /  {}",
                                                sug.project, sug.workflow
                                            ))),
                                    )
                                    .child(caption(sug.reason.clone(), theme)),
                            )
                            .when(
                                can_respond
                                    && item.status == WorkStatus::NeedsSelection
                                    && eligible,
                                |row| {
                                    row.child(small_btn(
                                        &format!("wi-detail-diag-select-{idx}"),
                                        &format!("Select {}", sug.project),
                                        !busy,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.connection.update(cx, |c, cx| {
                                                c.respond_work_item(
                                                    id_sel.clone(),
                                                    WorkAction::Select,
                                                    Some(proj_sel.clone()),
                                                    cx,
                                                );
                                            });
                                        }),
                                    ))
                                },
                            ),
                    );
                }
                card = card.child(diag_col);
            }
        }

        let show_review_panel = is_reviewing
            && can_respond
            && matches!(item.status, WorkStatus::Ready | WorkStatus::Requested);

        if !show_review_panel {
            if let Some(op_inputs_card) = render_operation_inputs_card(
                &format!("wi-detail-op-inputs-{}", item.id),
                "OPERATION INPUTS",
                Some("Authoritative inputs supplied for this published operation."),
                &item.operation_inputs,
                WORK_OPERATION_INPUTS_MAX_HEIGHT_PX,
                theme,
            ) {
                card = card.child(op_inputs_card);
            }
        }

        // Inline confirmation review panel for `Ready` or `Requested`
        if show_review_panel {
            let is_accept = item.status == WorkStatus::Requested;
            let wrong_target = review_preflight.is_some_and(|report| {
                report.ok()
                    && report.target.as_ref().is_some_and(|t| {
                        t.workspace.as_deref() != Some(item.workspace.as_str())
                            || Some(t.project_id.as_str()) != item.project.as_deref()
                    })
            });
            let can_confirm = !busy
                && item.project.is_some()
                && !review_preflight_loading
                && review_preflight_error.is_none()
                && !wrong_target
                && review_preflight.is_some_and(yunta_protocol::views::PreflightReport::ok);

            let mut review_box = div()
                .p(theme.space(Space::Sm))
                .rounded(theme.radius(RadiusStep::Xs))
                .bg(theme.surface_base())
                .border_1()
                .border_color(theme.tone_info_fg())
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xs))
                .child(section_label(
                    if is_accept {
                        "REVIEW TEAM OPERATION REQUEST"
                    } else {
                        "CONFIRM TARGET AND START RUN"
                    },
                    theme,
                ));

            if review_preflight_loading {
                review_box = review_box.child(caption("Running preflight check...", theme));
            }
            if let Some(err) = review_preflight_error {
                review_box = review_box.child(error_box(err.to_string(), theme));
            }
            if wrong_target {
                review_box = review_box.child(error_box(
                    "Preflight returned a different workspace or project than this work item.",
                    theme,
                ));
            }
            if let Some(report) = review_preflight {
                if !report.ok() {
                    let msg = if report.issues.is_empty() {
                        "Preflight reported issues blocking execution.".to_string()
                    } else {
                        report
                            .issues
                            .iter()
                            .map(|issue| issue.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    };
                    review_box = review_box.child(error_box(msg, theme));
                } else {
                    let scope = report
                        .target
                        .as_ref()
                        .map(|t| {
                            if t.writable_paths.is_empty() && !t.dynamic_scope {
                                "read only".to_string()
                            } else {
                                let mut s = t.writable_paths.clone();
                                if t.dynamic_scope {
                                    s.push("dynamic paths".to_string());
                                }
                                s.join(", ")
                            }
                        })
                        .unwrap_or_else(|| "verified".to_string());
                    let base = (report.base_sha.as_ref())
                        .map(|sha| format!(" · base {sha}"))
                        .unwrap_or_default();
                    review_box = review_box.child(caption(
                        format!(
                            "Preflight OK · workflow `{}`{base} · write scope: {scope}",
                            report.workflow
                        ),
                        theme,
                    ));
                }
            }

            if let Some(op_inputs_card) = render_operation_inputs_card(
                &format!("wi-review-op-inputs-{}", item.id),
                "OPERATION INPUTS",
                Some(if is_accept {
                    "Authoritative external inputs passed to this operation when you accept and run."
                } else {
                    "Authoritative inputs supplied for this work item."
                }),
                &item.operation_inputs,
                WORK_OPERATION_INPUTS_MAX_HEIGHT_PX,
                theme,
            ) {
                review_box = review_box.child(op_inputs_card);
            }

            let id_confirm = item.id.clone();
            let confirm_action = if is_accept {
                WorkAction::Accept
            } else {
                WorkAction::Start
            };
            let mut review_actions = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(Space::Sm))
                .child(primary_btn(
                    "wi-review-confirm",
                    if is_accept {
                        "Accept and run"
                    } else {
                        "Confirm and start run"
                    },
                    can_confirm,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection.update(cx, |c, cx| {
                            c.respond_work_item(id_confirm.clone(), confirm_action, None, cx);
                        });
                    }),
                ));

            if is_accept {
                review_actions = self.append_destructive_button(
                    review_actions,
                    "wi-review-decline",
                    "Decline",
                    "Confirm Decline",
                    PendingDestructiveAction::DeclineWorkItem(item.id.clone()),
                    !busy,
                    theme,
                    cx,
                );
            }

            review_actions = review_actions.child(small_btn(
                "wi-review-cancel",
                "Cancel",
                !busy,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.disarm_destructive();
                    this.store.update(cx, |s, cx| {
                        s.work_inbox.close_review();
                        cx.notify();
                    });
                }),
            ));
            review_box = review_box.child(review_actions);
            card = card.child(review_box);
        }

        // Explanation & declared outputs when present
        if let Some(ref exp) = item.explanation {
            let mut parts = vec![
                format!("Origin: {}", exp.origin),
                format!("Decision: {}", exp.decision),
                format!("Audience: {}", exp.audience),
            ];
            if let Some(access) = exp.current_access {
                parts.push(format!("Access: {}", format_access(access)));
            }
            if !exp.granted_projects.is_empty() {
                parts.push(format!("Granted: {}", exp.granted_projects.join(", ")));
            }
            card = card.child(caption(parts.join("  ·  "), theme));
        }
        if !item.outputs.is_empty() {
            let pairs: Vec<String> = item
                .outputs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            card = card.child(caption(format!("Outputs: {}", pairs.join("  ·  ")), theme));
        }

        // History timeline (real `WorkHistoryEntry`)
        let mut history_col =
            div()
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xs))
                .child(section_label(
                    &format!("HISTORY ({})", item.history.len()),
                    theme,
                ));
        if item.history.is_empty() {
            history_col = history_col.child(caption("No transition history recorded yet.", theme));
        } else {
            for entry in &item.history {
                let mut parts = vec![
                    format!("rev {}", entry.revision),
                    format_work_status(entry.status).to_string(),
                ];
                if !entry.kind.is_empty() {
                    parts.push(entry.kind.clone());
                }
                if let Some(ref project) = entry.project {
                    parts.push(format!("project:{project}"));
                }
                if let Some(ref workflow) = entry.workflow {
                    parts.push(format!("workflow:{workflow}"));
                }
                if let Some(ref operation) = entry.operation {
                    parts.push(format!("op:{operation}"));
                }
                if let Some(ref stage) = entry.stage_id {
                    parts.push(format!("stage:{stage}"));
                }
                if let Some(ref actor) = entry.actor {
                    parts.push(format!("by {actor}"));
                }
                let mut entry_box = div()
                    .p(theme.space(Space::Xs))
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
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(parts.join("  ·  "))),
                    );
                if let Some(ref summary) = entry.summary {
                    entry_box = entry_box.child(caption(summary.clone(), theme));
                }
                history_col = history_col.child(entry_box);
            }
        }
        card = card.child(history_col);

        // Deliveries & Runs (real `WorkRunSummary`)
        let mut runs_col =
            div()
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xs))
                .child(section_label(
                    &format!(
                        "RUNS & DELIVERIES ({})",
                        if !item.runs.is_empty() {
                            item.runs.len()
                        } else if item.run_id.is_some() {
                            1
                        } else {
                            0
                        }
                    ),
                    theme,
                ));
        if item.runs.is_empty() {
            if let Some(ref rid) = item.run_id {
                let rid_open = rid.as_str().to_string();
                let mut meta = vec![
                    rid.as_str().to_string(),
                    format_work_status(item.status).to_string(),
                ];
                if let Some(ref proj) = item.project {
                    meta.push(proj.clone());
                }
                if !item.workflow.is_empty() {
                    meta.push(item.workflow.clone());
                }
                runs_col = runs_col.child(
                    div()
                        .p(theme.space(Space::Xs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme.space(Space::Sm))
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(TypeRole::Caption))
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(meta.join("  ·  "))),
                        )
                        .child(small_btn(
                            "wi-detail-open-run-primary",
                            "Open Run →",
                            true,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.connection
                                    .update(cx, |c, cx| c.open_run_by_id(rid_open.clone(), cx));
                            }),
                        )),
                );
            } else {
                runs_col = runs_col.child(caption(
                    "No runs have started for this work item yet.",
                    theme,
                ));
            }
        } else {
            for (idx, run) in item.runs.iter().enumerate() {
                let rid_open = run.run_id.as_str().to_string();
                let mut meta = vec![
                    run.run_id.as_str().to_string(),
                    format_run_status(run.status).to_string(),
                    run.project.clone(),
                    run.workflow.clone(),
                ];
                if let Some(ref rel) = run.relation {
                    meta.push(rel.clone());
                }
                if let Some(ref stage) = run.stage_id {
                    meta.push(format!("stage:{stage}"));
                }
                if let Some(pr) = run.pr_number {
                    meta.push(format!("PR #{pr}"));
                }
                if run.verified == Some(true) {
                    meta.push("verified".to_string());
                }
                if let Some(outcome) = run.outcome {
                    meta.push(format_run_outcome(outcome).to_string());
                }
                if let Some(ref sha) = run.merge_sha {
                    let short = &sha[..sha.len().min(8)];
                    meta.push(format!("merge:{short}"));
                }
                runs_col = runs_col.child(
                    div()
                        .p(theme.space(Space::Xs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme.space(Space::Sm))
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(theme.space(Space::Xxs))
                                .child(
                                    div()
                                        .font_family(mono_font_family())
                                        .text_size(theme.type_px(TypeRole::Caption))
                                        .text_color(theme.ink_primary())
                                        .child(SharedString::from(meta.join("  ·  "))),
                                )
                                .when_some(run.pr_url.clone(), |col, url| {
                                    col.child(caption(format!("PR: {url}"), theme))
                                }),
                        )
                        .child(small_btn(
                            &format!("wi-detail-open-run-{idx}"),
                            "Open Run →",
                            true,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.connection
                                    .update(cx, |c, cx| c.open_run_by_id(rid_open.clone(), cx));
                            }),
                        )),
                );
            }
        }
        card.child(runs_col)
    }

    pub(super) fn jump_to_initiative(&self, initiative_id: String, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.work_inbox.highlighted_initiative_id = Some(initiative_id);
            s.work_subtab = WorkSubtab::Initiatives;
            s.open_factory_tab(crate::workspace::FactorySection::Delivery);
            cx.notify();
        });
        self.connection.update(cx, |c, cx| c.load_initiatives(cx));
    }
}

const fn format_run_outcome(outcome: RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Delivered => "delivered",
        RunOutcome::NoChanges => "no changes",
    }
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

/// The tool a work item came from. One somebody wrote in Yunta says nothing, since most do.
fn brought_by(item: &WorkItem, bridges: &[KnownBridge]) -> Option<String> {
    let source = item.source.as_ref();
    let source = source.filter(|source| **source != WorkItemSource::Workspace)?;
    Some(format!("via {}", source_title(bridges, source)))
}
