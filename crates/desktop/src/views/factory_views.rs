//! On-demand control-plane workstation views (`Work`, `Health`, `Knowledge`,
//! `Settings`, `Packs`, and `Providers`) reachable via `Cmd+K` or `Cmd+,`.
//!
//! Every view honors all seven [`OperationalState`] modes (including calm
//! `PolicyOff` notices and `ReadOnly` mutation locks) and renders Health
//! telemetry with GPU `PathBuilder` charts paired with a tabular toggle.

use std::time::{Duration, Instant};

use gpui::{
    canvas, div, point, prelude::*, px, App, Bounds, Context, Entity, FocusHandle, Focusable, Hsla,
    PathBuilder, Pixels, Render, SharedString, Window,
};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_domain::event::RunStatus;
use yunta_domain::id::RunId;
use yunta_domain::initiative::{InitiativeStageStatus, InitiativeState};
use yunta_domain::knowledge::{KnowledgeMode, KnowledgeSourceKind};
use yunta_domain::learning::LearningProposalStatus;
use yunta_domain::merge_queue::{MergeQueueItemState, MergeQueueMode};
use yunta_domain::metrics::{
    EconomicsMetrics, FlowMetrics, HarnessHealthMetrics, QualityReworkMetrics,
};
use yunta_protocol::methods::Method;
use yunta_protocol::views::ExpectedRevision;

use crate::connection::DaemonConnection;
use crate::syntax::{build_unified_diff, highlight_lines_for_language, DiffLineKind, LanguageId};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{
    format_run_status, run_status_glyph, ConfigScope, DesktopStore, FactorySection,
    OperationalState, WorkSubtab, CONFIRMATION_ARM_LOCK_MS,
};

/// Top header strip height inside factory control-plane views (`36px`).
const FACTORY_HEADER_PX: f32 = 36.0;

/// GPU bar-chart height in logical pixels inside Health quadrant cards (`64px`).
const HEALTH_CHART_HEIGHT_PX: f32 = 64.0;

/// Maximum highlighted lines displayed in the Settings YAML preview (`300` lines).
const MAX_SETTINGS_PREVIEW_LINES: usize = 300;

/// Two-step inline confirmation arm for destructive control-plane mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingDestructiveAction {
    /// Stops an active or waiting run.
    StopRun(RunId),
    /// Evicts a queued pull request from the merge queue.
    EvictQueueItem(String),
    /// Aborts a multi-repository initiative.
    AbortInitiative(String),
    /// Overwrites a conflicting configuration scope with the current draft.
    OverwriteConfig(ConfigScope),
}

/// Stateful GPUI entity rendering all six on-demand factory control-plane views.
pub struct FactoryWorkspaceView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    active_section: FactorySection,
    focus: FocusHandle,
    knowledge_search_input: Entity<TextInput>,
    settings_input: Entity<TextInput>,
    last_settings_scope: ConfigScope,
    last_settings_yaml: String,
    pending_destructive: Option<(PendingDestructiveAction, Instant)>,
    _destructive_unlock_task: Option<gpui::Task<()>>,
}

impl Focusable for FactoryWorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl FactoryWorkspaceView {
    /// Creates a new [`FactoryWorkspaceView`] observing `store` and `connection`.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        let knowledge_search_input = cx.new(|cx| {
            TextInput::new(
                "Search authorized knowledge sources (Enter to search)...",
                false,
                theme,
                cx,
            )
        });
        let settings_input = cx.new(|cx| {
            TextInput::new("YAML configuration...", true, theme, cx).with_submit_on_enter(false)
        });

        let store_k = store.clone();
        let conn_k = connection.clone();
        cx.subscribe(
            &knowledge_search_input,
            move |_this, _, event, cx| match event {
                TextInputEvent::Changed(q) => {
                    store_k.update(cx, |s, _| s.knowledge_query = q.clone());
                }
                TextInputEvent::Submitted(q) => {
                    store_k.update(cx, |s, _| s.knowledge_query = q.clone());
                    conn_k.update(cx, |c, cx| c.search_knowledge(q.clone(), cx));
                }
                TextInputEvent::Cancelled => {}
            },
        )
        .detach();

        let store_s = store.clone();
        cx.subscribe(&settings_input, move |this, _, event, cx| {
            if let TextInputEvent::Changed(text) = event {
                let (scope, is_readonly) = {
                    let s = store_s.read(cx);
                    (
                        s.active_settings_scope,
                        matches!(s.operational_state, OperationalState::ReadOnly(_)),
                    )
                };
                if is_readonly {
                    return;
                }
                this.last_settings_yaml = text.clone();
                store_s.update(cx, |s, cx| {
                    if let Some(ed) = s.config_editors.get_mut(&scope) {
                        if !ed.read_only {
                            ed.draft_source = text.clone();
                            ed.conflict_notice = None;
                            ed.conflict_found_revision = None;
                            cx.notify();
                        }
                    }
                });
            }
        })
        .detach();

        cx.observe(&store, |this, store, cx| {
            let theme = store.read(cx).theme;
            this.knowledge_search_input
                .update(cx, |i, _| i.set_theme(theme));
            this.settings_input.update(cx, |i, _| i.set_theme(theme));
            this.sync_settings_input(cx);
            this.prune_stale_destructive_arm(cx);
            cx.notify();
        })
        .detach();

        Self {
            store,
            connection,
            active_section: FactorySection::Work,
            focus: cx.focus_handle(),
            knowledge_search_input,
            settings_input,
            last_settings_scope: ConfigScope::Project,
            last_settings_yaml: String::new(),
            pending_destructive: None,
            _destructive_unlock_task: None,
        }
    }

    /// Binds this entity to `section` and keeps Settings editor state synchronized.
    pub fn bind_section(&mut self, section: FactorySection, cx: &mut Context<Self>) {
        if self.active_section != section {
            self.disarm_destructive();
        }
        self.active_section = section;
        if section == FactorySection::Settings {
            self.sync_settings_input(cx);
        }
    }

    /// Arms a two-step inline confirmation for `action` with a minimum arm-lock window.
    pub fn arm_destructive(&mut self, action: PendingDestructiveAction, cx: &mut Context<Self>) {
        self.pending_destructive = Some((action, Instant::now()));
        self._destructive_unlock_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 10))
                .await;
            // best-effort: factory view may have been dropped before the lock window elapsed.
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
        cx.notify();
    }

    /// Disarms any pending destructive inline confirmation.
    pub fn disarm_destructive(&mut self) {
        self.pending_destructive = None;
        self._destructive_unlock_task = None;
    }

    /// Returns the currently armed destructive action, if any.
    pub fn armed_destructive(&self) -> Option<&PendingDestructiveAction> {
        self.pending_destructive.as_ref().map(|(a, _)| a)
    }

    /// Returns the timestamp when the current destructive action was armed, if any.
    pub fn armed_destructive_at(&self) -> Option<Instant> {
        self.pending_destructive.as_ref().map(|(_, at)| *at)
    }

    fn armed_state_for(&self, action: &PendingDestructiveAction) -> Option<bool> {
        self.pending_destructive
            .as_ref()
            .filter(|(a, _)| a == action)
            .map(|(_, at)| at.elapsed() >= Duration::from_millis(CONFIRMATION_ARM_LOCK_MS))
    }

    fn is_destructive_target_valid(&self, action: &PendingDestructiveAction, cx: &App) -> bool {
        let s = self.store.read(cx);
        if matches!(s.operational_state, OperationalState::ReadOnly(_)) {
            return false;
        }
        match action {
            PendingDestructiveAction::StopRun(rid) => {
                self.active_section == FactorySection::Work
                    && s.work_subtab == WorkSubtab::Runs
                    && s.runs.iter().any(|r| {
                        &r.id == rid && matches!(r.status, RunStatus::Running | RunStatus::Waiting)
                    })
            }
            PendingDestructiveAction::EvictQueueItem(item_id) => {
                self.active_section == FactorySection::Work
                    && s.work_subtab == WorkSubtab::MergeQueue
                    && s.merge_queue
                        .as_ref()
                        .is_some_and(|mq| mq.items.iter().any(|it| &it.item_id == item_id))
            }
            PendingDestructiveAction::AbortInitiative(init_id) => {
                self.active_section == FactorySection::Work
                    && s.work_subtab == WorkSubtab::Initiatives
                    && s.initiatives.iter().any(|it| &it.id == init_id)
            }
            PendingDestructiveAction::OverwriteConfig(scope) => {
                self.active_section == FactorySection::Settings
                    && s.active_settings_scope == *scope
                    && s.config_editors
                        .get(scope)
                        .is_some_and(|e| !e.read_only && e.conflict_notice.is_some())
            }
        }
    }

    fn prune_stale_destructive_arm(&mut self, cx: &App) {
        if let Some((ref action, _)) = self.pending_destructive {
            if !self.is_destructive_target_valid(action, cx) {
                self.disarm_destructive();
            }
        }
    }

    /// Executes an armed destructive confirmation if the arm-lock delay elapsed and target holds.
    pub fn try_confirm_destructive(
        &mut self,
        expected: &PendingDestructiveAction,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((ref armed_action, armed_at)) = self.pending_destructive else {
            return false;
        };
        if armed_action != expected {
            return false;
        }
        if now.saturating_duration_since(armed_at) < Duration::from_millis(CONFIRMATION_ARM_LOCK_MS)
        {
            return false;
        }
        if !self.is_destructive_target_valid(expected, cx) {
            self.disarm_destructive();
            cx.notify();
            return false;
        }
        let action = expected.clone();
        self.disarm_destructive();
        match action {
            PendingDestructiveAction::StopRun(run_id) => {
                self.connection.update(cx, |c, cx| {
                    c.run_lifecycle_action(Method::RunStop, run_id, cx)
                });
            }
            PendingDestructiveAction::EvictQueueItem(item_id) => {
                self.connection.update(cx, |c, cx| {
                    c.merge_queue_action(Method::MergeQueueEvict, item_id, cx)
                });
            }
            PendingDestructiveAction::AbortInitiative(init_id) => {
                self.connection.update(cx, |c, cx| {
                    c.initiative_action(Method::InitiativeAbort, init_id, cx)
                });
            }
            PendingDestructiveAction::OverwriteConfig(scope) => {
                let save_req = self.store.read(cx).config_editors.get(&scope).map(|ed| {
                    let expected_rev = match &ed.conflict_found_revision {
                        Some(Some(r)) => ExpectedRevision::Revision { sha256: r.clone() },
                        Some(None) => ExpectedRevision::Absent,
                        None => match &ed.revision {
                            Some(r) => ExpectedRevision::Revision { sha256: r.clone() },
                            None => ExpectedRevision::Absent,
                        },
                    };
                    (ed.draft_source.clone(), expected_rev)
                });
                if let Some((draft, expected_rev)) = save_req {
                    self.connection.update(cx, |c, cx| {
                        c.save_config_scope(scope, draft, expected_rev, cx)
                    });
                }
            }
        }
        cx.notify();
        true
    }

    fn sync_settings_input(&mut self, cx: &mut Context<Self>) {
        let (scope, text, read_only, global_readonly) = {
            let s = self.store.read(cx);
            let sc = s.active_settings_scope;
            let ed = s.config_editors.get(&sc);
            (
                sc,
                ed.map(|e| e.draft_source.clone()).unwrap_or_default(),
                ed.is_none_or(|e| e.read_only),
                matches!(s.operational_state, OperationalState::ReadOnly(_)),
            )
        };
        let disabled = read_only || global_readonly;
        if scope != self.last_settings_scope || text != self.last_settings_yaml {
            self.last_settings_scope = scope;
            self.last_settings_yaml = text.clone();
            self.settings_input.update(cx, |inp, cx| {
                inp.set_disabled(
                    disabled,
                    Some(if scope == ConfigScope::Organization {
                        "Read-only organization ceiling".to_string()
                    } else {
                        "YAML configuration...".to_string()
                    }),
                );
                inp.set_text(text, cx);
            });
        } else {
            self.settings_input
                .update(cx, |inp, _| inp.set_disabled(disabled, None));
        }
    }

    fn render_header(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let cur = self.active_section;
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(FACTORY_HEADER_PX))
            .px(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .children(FactorySection::ALL.into_iter().map(|sec| {
                        let active = sec == cur;
                        div()
                            .id(SharedString::from(format!(
                                "factory-nav-{}",
                                sec.label().to_ascii_lowercase()
                            )))
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if active {
                                theme.control_selected()
                            } else {
                                gpui::transparent_black()
                            })
                            .hover(|st| st.bg(theme.control_highlight()))
                            .text_size(theme.scaled(12.0))
                            .font_weight(if active {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(if active {
                                theme.ink_primary()
                            } else {
                                theme.ink_muted()
                            })
                            .child(SharedString::from(format!(
                                "{} {}",
                                sec.glyph(),
                                sec.label()
                            )))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    s.open_factory_tab(sec);
                                    cx.notify();
                                });
                                this.connection
                                    .update(cx, |c, cx| c.hydrate_factory_section(sec, cx));
                            }))
                    })),
            )
            .child(small_btn(
                "factory-refresh-btn",
                "Refresh",
                true,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.connection
                        .update(cx, |c, cx| c.hydrate_factory_section(cur, cx));
                }),
            ))
            .into_any_element()
    }

    fn render_work(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (subtab, status_filter, runs, merge_queue, initiatives, is_readonly) = {
            let s = self.store.read(cx);
            (
                s.work_subtab,
                s.work_status_filter,
                s.runs.clone(),
                s.merge_queue.clone(),
                s.initiatives.clone(),
                matches!(s.operational_state, OperationalState::ReadOnly(_)),
            )
        };

        let subtab_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(surco_tokens::Space::Sm))
            .px(theme.space(surco_tokens::Space::Lg))
            .py(theme.space(surco_tokens::Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .children(
                [
                    (WorkSubtab::Runs, "runs", format!("Runs ({})", runs.len())),
                    (
                        WorkSubtab::MergeQueue,
                        "merge-queue",
                        format!(
                            "Merge Queue ({})",
                            merge_queue.as_ref().map_or(0, |m| m.items.len())
                        ),
                    ),
                    (
                        WorkSubtab::Initiatives,
                        "initiatives",
                        format!("Initiatives ({})", initiatives.len()),
                    ),
                ]
                .into_iter()
                .map(|(tab, slug, label)| {
                    let active = tab == subtab;
                    div()
                        .id(SharedString::from(format!("work-subtab-{slug}")))
                        .cursor_pointer()
                        .px(theme.space(surco_tokens::Space::Sm))
                        .py(theme.space(surco_tokens::Space::Xs))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .bg(if active {
                            theme.control_selected()
                        } else {
                            theme.surface_subtle()
                        })
                        .border_1()
                        .border_color(if active {
                            theme.control_selected_border()
                        } else {
                            theme.border_subtle()
                        })
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(label))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.disarm_destructive();
                            this.store.update(cx, |s, cx| {
                                s.work_subtab = tab;
                                cx.notify();
                            });
                        }))
                }),
            );

        let content: gpui::AnyElement = match subtab {
            WorkSubtab::Runs => {
                let filters: [(Option<RunStatus>, &str); 5] = [
                    (None, "All"),
                    (Some(RunStatus::Waiting), "Waiting"),
                    (Some(RunStatus::Running), "Running"),
                    (Some(RunStatus::Stopped), "Stopped"),
                    (Some(RunStatus::Finished), "Finished"),
                ];
                let filter_bar = div()
                    .flex()
                    .flex_row()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .pb(theme.space(surco_tokens::Space::Sm))
                    .children(filters.into_iter().map(|(st_opt, lbl)| {
                        let active = status_filter == st_opt;
                        div()
                            .id(SharedString::from(format!("work-filter-{lbl}")))
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if active {
                                theme.control_selected()
                            } else {
                                theme.surface_subtle()
                            })
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(if active {
                                theme.ink_primary()
                            } else {
                                theme.ink_muted()
                            })
                            .child(lbl)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    s.work_status_filter = st_opt;
                                    cx.notify();
                                });
                            }))
                    }));

                let filtered: Vec<_> = runs
                    .into_iter()
                    .filter(|r| status_filter.is_none_or(|f| r.status == f))
                    .collect();

                let mut rows = div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(filter_bar);
                if filtered.is_empty() {
                    rows = rows.child(
                        div()
                            .py(theme.space(surco_tokens::Space::Lg))
                            .text_size(theme.scaled(12.5))
                            .text_color(theme.ink_muted())
                            .child("No runs match the active status filter."),
                    );
                } else {
                    for run in filtered {
                        let rid_open = run.id.as_str().to_string();
                        let rid_stop = run.id.clone();
                        let rid_resume = run.id.clone();
                        let status_col = match run.status {
                            RunStatus::Waiting => theme.tone_warning_fg(),
                            RunStatus::Running => theme.tone_info_fg(),
                            RunStatus::Finished => theme.tone_success_fg(),
                            _ => theme.ink_muted(),
                        };
                        let title = run
                            .request
                            .clone()
                            .unwrap_or_else(|| format!("{} run", run.workflow));
                        let branch = run.branch.clone().unwrap_or_else(|| "detached".to_string());
                        let is_running_or_waiting =
                            matches!(run.status, RunStatus::Running | RunStatus::Waiting);
                        let is_stopped = run.status == RunStatus::Stopped;

                        rows = rows.child(
                            div()
                                .id(SharedString::from(format!("work-run-{}", run.id)))
                                .cursor_pointer()
                                .p(theme.space(surco_tokens::Space::Md))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                                .bg(theme.surface_raised())
                                .border_1()
                                .border_color(theme.border_subtle())
                                .hover(|st| st.bg(theme.control_highlight()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(theme.space(surco_tokens::Space::Md))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.switch_session(&rid_open);
                                        cx.notify();
                                    });
                                    this.connection
                                        .update(cx, |c, cx| c.sync_active_session_data(cx));
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap(theme.space(surco_tokens::Space::Xxs))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(theme.space(surco_tokens::Space::Sm))
                                                .child(
                                                    div()
                                                        .text_color(status_col)
                                                        .text_size(theme.type_px(
                                                            surco_tokens::TypeRole::Caption,
                                                        ))
                                                        .child(run_status_glyph(run.status)),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(mono_font_family())
                                                        .text_size(theme.type_px(
                                                            surco_tokens::TypeRole::Caption,
                                                        ))
                                                        .text_color(theme.ink_muted())
                                                        .child(SharedString::from(format!(
                                                            "r/{} | {}",
                                                            run.id.short_id(),
                                                            run.workflow
                                                        ))),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(theme.scaled(12.5))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.ink_primary())
                                                        .child(SharedString::from(title)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .font_family(mono_font_family())
                                                .text_size(
                                                    theme.type_px(surco_tokens::TypeRole::Caption),
                                                )
                                                .text_color(theme.ink_muted())
                                                .child(SharedString::from(format!(
                                                    "{} | branch {} | {} weighted tokens",
                                                    format_run_status(run.status),
                                                    branch,
                                                    run.usage.weighted_tokens
                                                ))),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(theme.space(surco_tokens::Space::Xs))
                                        .when(is_running_or_waiting, |r| {
                                            let action =
                                                PendingDestructiveAction::StopRun(rid_stop.clone());
                                            if let Some(unlocked) = self.armed_state_for(&action) {
                                                let action_confirm = action.clone();
                                                r.child(small_btn(
                                                    &format!("work-stop-cancel-{}", run.id),
                                                    "Cancel",
                                                    true,
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.disarm_destructive();
                                                        cx.notify();
                                                    }),
                                                ))
                                                .child(small_btn(
                                                    &format!("work-stop-confirm-{}", run.id),
                                                    if unlocked {
                                                        "Confirm Stop"
                                                    } else {
                                                        "Wait 0.4s..."
                                                    },
                                                    !is_readonly && unlocked,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.try_confirm_destructive(
                                                            &action_confirm,
                                                            Instant::now(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            } else {
                                                let action_arm = action;
                                                r.child(small_btn(
                                                    &format!("work-stop-{}", run.id),
                                                    "Stop",
                                                    !is_readonly,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.arm_destructive(
                                                            action_arm.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            }
                                        })
                                        .when(is_stopped, |r| {
                                            r.child(small_btn(
                                                &format!("work-resume-{}", run.id),
                                                "Resume",
                                                !is_readonly,
                                                theme,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.connection.update(cx, |c, cx| {
                                                        c.run_lifecycle_action(
                                                            Method::RunResume,
                                                            rid_resume.clone(),
                                                            cx,
                                                        )
                                                    });
                                                }),
                                            ))
                                        }),
                                ),
                        );
                    }
                }
                rows.into_any_element()
            }
            WorkSubtab::MergeQueue => {
                let mut mq_col = div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Sm));
                if let Some(mq) = merge_queue {
                    let mode_label = match mq.mode {
                        MergeQueueMode::PrApiStrict => "PR API Strict",
                        MergeQueueMode::External => "External Queue",
                        MergeQueueMode::ManualPrMerge => "Manual PR Merge",
                    };
                    mq_col = mq_col.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme.space(surco_tokens::Space::Sm))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.scaled(12.0))
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "Merge Queue Mode: {mode_label}{}",
                                        if mq.paused { " (PAUSED)" } else { "" }
                                    ))),
                            ),
                    );
                    if mq.items.is_empty() {
                        mq_col = mq_col.child(
                            div()
                                .text_size(theme.scaled(12.5))
                                .text_color(theme.ink_muted())
                                .child("No pull requests currently queued."),
                        );
                    }
                    for item in mq.items {
                        let id_pause = item.item_id.clone();
                        let id_resume = item.item_id.clone();
                        let id_evict = item.item_id.clone();
                        let state_str = format_mq_state(item.state);
                        mq_col = mq_col.child(
                            div()
                                .p(theme.space(surco_tokens::Space::Md))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                                .bg(theme.surface_raised())
                                .border_1()
                                .border_color(theme.border_subtle())
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(theme.space(surco_tokens::Space::Xxs))
                                        .child(
                                            div()
                                                .font_family(mono_font_family())
                                                .text_size(theme.scaled(12.0))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.ink_primary())
                                                .child(SharedString::from(format!(
                                                    "PR #{} | {} -> {} | {}",
                                                    item.pr_number,
                                                    item.branch_name,
                                                    item.target_branch,
                                                    state_str
                                                ))),
                                        )
                                        .child(
                                            div()
                                                .font_family(mono_font_family())
                                                .text_size(
                                                    theme.type_px(surco_tokens::TypeRole::Caption),
                                                )
                                                .text_color(theme.ink_muted())
                                                .child(SharedString::from(format!(
                                                    "project {} | repairs: {}{}",
                                                    item.project_id,
                                                    item.repair_count,
                                                    if item.requires_human_reapproval {
                                                        " | human reapproval required"
                                                    } else {
                                                        ""
                                                    }
                                                ))),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(theme.space(surco_tokens::Space::Xs))
                                        .child(small_btn(
                                            &format!("mq-pause-{}", item.item_id),
                                            "Pause",
                                            !is_readonly,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                this.connection.update(cx, |c, cx| {
                                                    c.merge_queue_action(
                                                        Method::MergeQueuePause,
                                                        id_pause.clone(),
                                                        cx,
                                                    )
                                                });
                                            }),
                                        ))
                                        .child(small_btn(
                                            &format!("mq-resume-{}", item.item_id),
                                            "Resume",
                                            !is_readonly,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                this.connection.update(cx, |c, cx| {
                                                    c.merge_queue_action(
                                                        Method::MergeQueueResume,
                                                        id_resume.clone(),
                                                        cx,
                                                    )
                                                });
                                            }),
                                        ))
                                        .when(
                                            self.armed_state_for(
                                                &PendingDestructiveAction::EvictQueueItem(
                                                    id_evict.clone(),
                                                ),
                                            )
                                            .is_none(),
                                            |row| {
                                                let action_arm =
                                                    PendingDestructiveAction::EvictQueueItem(
                                                        id_evict.clone(),
                                                    );
                                                row.child(small_btn(
                                                    &format!("mq-evict-{}", item.item_id),
                                                    "Evict",
                                                    !is_readonly,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.arm_destructive(
                                                            action_arm.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            },
                                        )
                                        .when_some(
                                            self.armed_state_for(
                                                &PendingDestructiveAction::EvictQueueItem(
                                                    id_evict.clone(),
                                                ),
                                            ),
                                            |row, unlocked| {
                                                let action_confirm =
                                                    PendingDestructiveAction::EvictQueueItem(
                                                        id_evict.clone(),
                                                    );
                                                row.child(small_btn(
                                                    &format!("mq-evict-cancel-{}", item.item_id),
                                                    "Cancel",
                                                    true,
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.disarm_destructive();
                                                        cx.notify();
                                                    }),
                                                ))
                                                .child(small_btn(
                                                    &format!("mq-evict-confirm-{}", item.item_id),
                                                    if unlocked {
                                                        "Confirm Evict"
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
                                        ),
                                ),
                        );
                    }
                } else {
                    mq_col = mq_col.child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .text_color(theme.ink_muted())
                            .child("Merge queue telemetry has not loaded yet."),
                    );
                }
                mq_col.into_any_element()
            }
            WorkSubtab::Initiatives => {
                let mut init_col = div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Md));
                if initiatives.is_empty() {
                    init_col = init_col.child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .text_color(theme.ink_muted())
                            .child("No multi-repository initiatives active."),
                    );
                }
                for init in initiatives {
                    let id_resume = init.id.clone();
                    let id_abort = init.id.clone();
                    let state_str = format_initiative_state(init.state);
                    init_col = init_col.child(
                        div()
                            .p(theme.space(surco_tokens::Space::Md))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                            .bg(theme.surface_raised())
                            .border_1()
                            .border_color(theme.border_subtle())
                            .flex()
                            .flex_col()
                            .gap(theme.space(surco_tokens::Space::Sm))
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
                                            .gap(theme.space(surco_tokens::Space::Xxs))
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
                                                    .child(SharedString::from(init.description)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap(theme.space(surco_tokens::Space::Xs))
                                            .child(small_btn(
                                                &format!("init-resume-{}", init.id),
                                                "Resume",
                                                !is_readonly,
                                                theme,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.connection.update(cx, |c, cx| {
                                                        c.initiative_action(
                                                            Method::InitiativeResume,
                                                            id_resume.clone(),
                                                            cx,
                                                        )
                                                    });
                                                }),
                                            ))
                                            .when(
                                                self.armed_state_for(
                                                    &PendingDestructiveAction::AbortInitiative(
                                                        id_abort.clone(),
                                                    ),
                                                )
                                                .is_none(),
                                                |row| {
                                                    let action_arm =
                                                        PendingDestructiveAction::AbortInitiative(
                                                            id_abort.clone(),
                                                        );
                                                    row.child(small_btn(
                                                        &format!("init-abort-{}", init.id),
                                                        "Abort",
                                                        !is_readonly,
                                                        theme,
                                                        cx.listener(move |this, _, _, cx| {
                                                            this.arm_destructive(
                                                                action_arm.clone(),
                                                                cx,
                                                            );
                                                        }),
                                                    ))
                                                },
                                            )
                                            .when_some(
                                                self.armed_state_for(
                                                    &PendingDestructiveAction::AbortInitiative(
                                                        id_abort.clone(),
                                                    ),
                                                ),
                                                |row, unlocked| {
                                                    let action_confirm =
                                                        PendingDestructiveAction::AbortInitiative(
                                                            id_abort.clone(),
                                                        );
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
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(theme.space(surco_tokens::Space::Sm))
                                    .children(init.stages.into_iter().map(|st| {
                                        let st_col = match st.status {
                                            InitiativeStageStatus::Succeeded => {
                                                theme.tone_success_fg()
                                            }
                                            InitiativeStageStatus::Running => theme.tone_info_fg(),
                                            InitiativeStageStatus::Failed
                                            | InitiativeStageStatus::MergedNeedsCompensation => {
                                                theme.tone_danger_fg()
                                            }
                                            InitiativeStageStatus::Pending
                                            | InitiativeStageStatus::NoChanges
                                            | InitiativeStageStatus::Skipped => theme.ink_muted(),
                                        };
                                        let run_jump = st.run_id.clone();
                                        let mut chip = div()
                                            .id(SharedString::from(format!(
                                                "init-stage-{}-{}",
                                                init.id, st.id
                                            )))
                                            .px(theme.space(surco_tokens::Space::Sm))
                                            .py(theme.space(surco_tokens::Space::Xs))
                                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                            .bg(theme.surface_base())
                                            .border_1()
                                            .border_color(theme.border_subtle())
                                            .font_family(mono_font_family())
                                            .text_size(
                                                theme.type_px(surco_tokens::TypeRole::Caption),
                                            )
                                            .text_color(st_col)
                                            .child(SharedString::from(format!(
                                                "{} ({}) : {}",
                                                st.id,
                                                st.project_id,
                                                format_stage_status(st.status)
                                            )));
                                        if let Some(rid) = run_jump {
                                            chip = chip.cursor_pointer().on_click(cx.listener(
                                                move |this, _, _, cx| {
                                                    this.store.update(cx, |s, cx| {
                                                        s.switch_session(&rid);
                                                        cx.notify();
                                                    });
                                                    this.connection.update(cx, |c, cx| {
                                                        c.sync_active_session_data(cx)
                                                    });
                                                },
                                            ));
                                        }
                                        chip
                                    })),
                            ),
                    );
                }
                init_col.into_any_element()
            }
        };

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(subtab_bar)
            .child(
                div()
                    .id("factory-work-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .p(theme.space(surco_tokens::Space::Lg))
                    .child(content),
            )
            .into_any_element()
    }

    fn render_health(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (summary_opt, table_mode, policy_off_msg) = {
            let s = self.store.read(cx);
            let policy_msg = s
                .health_policy_off
                .clone()
                .or_else(|| match &s.operational_state {
                    OperationalState::PolicyOff(m) => Some(m.clone()),
                    _ => None,
                });
            (s.metrics_summary.clone(), s.health_table_mode, policy_msg)
        };

        if let Some(msg) = policy_off_msg {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(theme.space(surco_tokens::Space::Sm))
                .p(theme.space(surco_tokens::Space::Xl))
                .child(
                    div()
                        .text_size(theme.scaled(14.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child("Telemetry disabled by organization policy"),
                )
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(msg)),
                )
                .into_any_element();
        }

        let top_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(theme.space(surco_tokens::Space::Lg))
            .py(theme.space(surco_tokens::Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .text_size(theme.scaled(12.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.ink_primary())
                    .child("Four-Quadrant Factory Telemetry"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(small_btn(
                        "health-mode-toggle",
                        if table_mode {
                            "Switch to GPU Charts"
                        } else {
                            "Switch to Table"
                        },
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.health_table_mode = !s.health_table_mode;
                                cx.notify();
                            });
                        }),
                    ))
                    .child(small_btn(
                        "health-drill-work",
                        "Drill Down -> Work",
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.open_factory_tab(FactorySection::Work);
                                cx.notify();
                            });
                        }),
                    )),
            );

        let Some(summary) = summary_opt else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .child(top_bar)
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child("Loading four-quadrant telemetry..."),
                )
                .into_any_element();
        };

        let body = if table_mode {
            render_health_table(&summary, theme)
        } else {
            render_health_quadrants(&summary, theme)
        };

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(top_bar)
            .child(
                div()
                    .id("factory-health-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .p(theme.space(surco_tokens::Space::Lg))
                    .child(body),
            )
            .into_any_element()
    }

    fn render_knowledge(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (sources, hits, proposals, is_readonly) = {
            let s = self.store.read(cx);
            (
                s.knowledge_sources.clone(),
                s.knowledge_hits.clone(),
                s.learning_proposals.clone(),
                matches!(s.operational_state, OperationalState::ReadOnly(_)),
            )
        };

        let search_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(surco_tokens::Space::Sm))
            .px(theme.space(surco_tokens::Space::Lg))
            .py(theme.space(surco_tokens::Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(div().flex_1().child(self.knowledge_search_input.clone()))
            .child(small_btn(
                "knowledge-search-btn",
                "Search",
                true,
                theme,
                cx.listener(|this, _, _, cx| {
                    let q = this.knowledge_search_input.read(cx).text().to_string();
                    this.connection
                        .update(cx, |c, cx| c.search_knowledge(q, cx));
                }),
            ))
            .child(small_btn(
                "knowledge-sync-all-btn",
                "Sync All",
                !is_readonly,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.connection
                        .update(cx, |c, cx| c.sync_knowledge(None, cx));
                }),
            ));

        let mut scroll = div()
            .id("factory-knowledge-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Lg));

        if !hits.is_empty() {
            let mut hits_col = div()
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(section_label(
                    &format!("SEARCH RESULTS ({})", hits.len()),
                    theme,
                ));
            for hit in hits {
                hits_col = hits_col.child(
                    div()
                        .p(theme.space(surco_tokens::Space::Sm))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                        .bg(theme.surface_raised())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .flex()
                        .flex_col()
                        .gap(theme.space(surco_tokens::Space::Xs))
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.tone_accent_fg())
                                .child(SharedString::from(format!(
                                    "{} :: {} (precedence {}, score {})",
                                    hit.source_id, hit.path, hit.precedence, hit.score
                                ))),
                        )
                        .child(
                            div()
                                .text_size(theme.scaled(12.0))
                                .text_color(theme.ink_body())
                                .child(SharedString::from(hit.snippet)),
                        ),
                );
            }
            scroll = scroll.child(hits_col);
        }

        let mut src_col = div()
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .child(section_label(
                &format!("AUTHORIZED KNOWLEDGE SOURCES ({})", sources.len()),
                theme,
            ));
        if sources.is_empty() {
            src_col = src_col.child(
                div()
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child("No federated knowledge sources configured."),
            );
        }
        for src in sources {
            let sid = src.source_id.clone();
            let kind_str = match src.kind {
                KnowledgeSourceKind::Git => "git",
                KnowledgeSourceKind::Local => "local",
                KnowledgeSourceKind::Rag => "rag",
            };
            let mode_str = match src.mode {
                KnowledgeMode::Inject => "inject",
                KnowledgeMode::OnDemand => "on-demand",
                KnowledgeMode::Both => "both",
            };
            let sha_note = src
                .pinned_sha
                .as_deref()
                .map(|sha| format!(" | sha {sha}"))
                .unwrap_or_default();
            src_col = src_col.child(
                div()
                    .p(theme.space(surco_tokens::Space::Sm))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme.space(surco_tokens::Space::Xxs))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.scaled(12.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "{} [{kind_str} / {mode_str} / p{}]{}",
                                        src.source_id,
                                        src.precedence,
                                        if src.required { " REQUIRED" } else { "" }
                                    ))),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(format!(
                                        "{}{sha_note}",
                                        src.location
                                    ))),
                            ),
                    )
                    .child(small_btn(
                        &format!("knowledge-sync-{sid}"),
                        "Sync",
                        !is_readonly,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.sync_knowledge(Some(sid.clone()), cx));
                        }),
                    )),
            );
        }
        scroll = scroll.child(src_col);

        let mut prop_col = div()
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .child(section_label(
                &format!("LEARNING PROPOSALS / DRAFT PRS ({})", proposals.len()),
                theme,
            ));
        if proposals.is_empty() {
            prop_col = prop_col.child(
                div()
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child("No pending learning proposals."),
            );
        }
        for prop in proposals {
            let pid = prop.proposal_id.clone();
            let status_str = match prop.status {
                LearningProposalStatus::DraftPrOpen => "draft PR open",
                LearningProposalStatus::Merged => "merged",
                LearningProposalStatus::Dismissed => "dismissed",
                LearningProposalStatus::EvaluatedEffective => "effective",
                LearningProposalStatus::EvaluatedConfounded => "confounded",
                LearningProposalStatus::Reverted => "reverted",
            };
            let pr_label = prop
                .pr_number
                .map(|n| format!(" | PR #{n}"))
                .unwrap_or_default();
            prop_col = prop_col.child(
                div()
                    .p(theme.space(surco_tokens::Space::Sm))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(theme.space(surco_tokens::Space::Xxs))
                            .child(
                                div()
                                    .text_size(theme.scaled(12.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(prop.title)),
                            )
                            .child(
                                div()
                                    .text_size(theme.scaled(12.0))
                                    .text_color(theme.ink_body())
                                    .child(SharedString::from(prop.summary)),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(format!(
                                        "{} :: {} | {status_str}{pr_label}{}",
                                        prop.target_source_id,
                                        prop.target_path,
                                        if prop.requires_human_judge_review {
                                            " | human judge review"
                                        } else {
                                            ""
                                        }
                                    ))),
                            ),
                    )
                    .child(small_btn(
                        &format!("prop-dismiss-{pid}"),
                        "Dismiss",
                        !is_readonly,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.dismiss_learning_proposal(pid.clone(), cx));
                        }),
                    )),
            );
        }
        scroll = scroll.child(prop_col);

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(search_bar)
            .child(scroll)
            .into_any_element()
    }

    fn render_settings(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (scope, ed_opt, global_readonly) = {
            let s = self.store.read(cx);
            let sc = s.active_settings_scope;
            (
                sc,
                s.config_editors.get(&sc).cloned(),
                matches!(s.operational_state, OperationalState::ReadOnly(_)),
            )
        };

        let scope_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(theme.space(surco_tokens::Space::Lg))
            .py(theme.space(surco_tokens::Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .children(ConfigScope::ALL.into_iter().map(|sc| {
                        let active = sc == scope;
                        let suffix = if sc == ConfigScope::Organization {
                            " (Read-only ceiling)"
                        } else {
                            ""
                        };
                        div()
                            .id(SharedString::from(format!(
                                "settings-scope-{}",
                                sc.api_scope()
                            )))
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if active {
                                theme.control_selected()
                            } else {
                                theme.surface_subtle()
                            })
                            .border_1()
                            .border_color(if active {
                                theme.control_selected_border()
                            } else {
                                theme.border_subtle()
                            })
                            .text_size(theme.scaled(12.0))
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(format!("{}{suffix}", sc.label())))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.disarm_destructive();
                                let needs_load =
                                    !this.store.read(cx).config_editors.contains_key(&sc);
                                this.store.update(cx, |s, cx| {
                                    s.active_settings_scope = sc;
                                    cx.notify();
                                });
                                if needs_load {
                                    this.connection
                                        .update(cx, |c, cx| c.load_config_scope(sc, cx));
                                }
                            }))
                    })),
            )
            .when_some(ed_opt.as_ref(), |row, ed| {
                let can_save = !ed.read_only && !global_readonly && ed.is_dirty();
                let show_diff = ed.show_diff_preview;
                let draft_for_save = ed.draft_source.clone();
                let rev_for_save = ed.revision.clone();
                row.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(surco_tokens::Space::Sm))
                        .child(small_btn(
                            "settings-diff-toggle",
                            if show_diff {
                                "Hide Diff"
                            } else {
                                "Preview Diff"
                            },
                            true,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    if let Some(e) = s.config_editors.get_mut(&scope) {
                                        e.show_diff_preview = !e.show_diff_preview;
                                        cx.notify();
                                    }
                                });
                            }),
                        ))
                        .child(small_btn(
                            "settings-save-btn",
                            "Save",
                            can_save,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                let expected = match rev_for_save.clone() {
                                    Some(r) => ExpectedRevision::Revision { sha256: r },
                                    None => ExpectedRevision::Absent,
                                };
                                this.connection.update(cx, |c, cx| {
                                    c.save_config_scope(scope, draft_for_save.clone(), expected, cx)
                                });
                            }),
                        )),
                )
            });

        let Some(ed) = ed_opt else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .child(scope_bar)
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "Loading {} configuration...",
                            scope.label()
                        ))),
                )
                .into_any_element();
        };

        let conflict_banner = ed.conflict_notice.as_ref().map(|msg| {
            let can_overwrite = !ed.read_only && !global_readonly;
            let overwrite_action = PendingDestructiveAction::OverwriteConfig(scope);
            let overwrite_armed = self.armed_state_for(&overwrite_action);
            div()
                .px(theme.space(surco_tokens::Space::Lg))
                .py(theme.space(surco_tokens::Space::Sm))
                .bg(theme.tone_warning_bg())
                .border_b_1()
                .border_color(theme.tone_warning_fg())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(
                    div()
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!("Conflict: {msg}"))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(Space::Xs))
                        .child(small_btn(
                            "settings-conflict-reload",
                            "Reload",
                            true,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.disarm_destructive();
                                this.connection
                                    .update(cx, |c, cx| c.load_config_scope(scope, cx));
                            }),
                        ))
                        .when(overwrite_armed.is_none(), |row| {
                            let action_arm = overwrite_action.clone();
                            row.child(small_btn(
                                "settings-conflict-overwrite",
                                "Overwrite Latest",
                                can_overwrite,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.arm_destructive(action_arm.clone(), cx);
                                }),
                            ))
                        })
                        .when_some(overwrite_armed, |row, unlocked| {
                            let action_confirm = overwrite_action;
                            row.child(small_btn(
                                "settings-conflict-overwrite-cancel",
                                "Cancel",
                                true,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.disarm_destructive();
                                    cx.notify();
                                }),
                            ))
                            .child(small_btn(
                                "settings-conflict-overwrite-confirm",
                                if unlocked {
                                    "Confirm Overwrite"
                                } else {
                                    "Wait 0.4s..."
                                },
                                can_overwrite && unlocked,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.try_confirm_destructive(
                                        &action_confirm,
                                        Instant::now(),
                                        cx,
                                    );
                                }),
                            ))
                        }),
                )
        });

        let looks_json = ed.draft_source.trim_start().starts_with('{');
        let right_preview: gpui::AnyElement = if ed.show_diff_preview {
            let diff_name = if looks_json {
                "config.json"
            } else {
                "config.yaml"
            };
            let rows = build_unified_diff(diff_name, &ed.saved_source, &ed.draft_source);
            let mut diff_col = div()
                .id("settings-diff-preview")
                .flex_1()
                .h_full()
                .overflow_y_scroll()
                .p(theme.space(surco_tokens::Space::Md))
                .bg(theme.surface_base())
                .border_l_1()
                .border_color(theme.border_subtle())
                .font_family(mono_font_family())
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption));
            for r in rows {
                let (bg, sig, fg) = match r.kind {
                    DiffLineKind::Added => (theme.tone_success_bg(), "+", theme.tone_success_fg()),
                    DiffLineKind::Removed => (theme.tone_danger_bg(), "-", theme.tone_danger_fg()),
                    DiffLineKind::HunkHeader => (theme.tone_info_bg(), "@", theme.tone_info_fg()),
                    DiffLineKind::Context => (gpui::transparent_black(), " ", theme.ink_body()),
                };
                diff_col = diff_col.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(surco_tokens::Space::Sm))
                        .px(theme.space(surco_tokens::Space::Xs))
                        .bg(bg)
                        .child(div().text_color(fg).child(sig))
                        .child(div().text_color(fg).child(SharedString::from(r.raw_text))),
                );
            }
            diff_col.into_any_element()
        } else {
            let preview_lang = if looks_json {
                LanguageId::Json
            } else {
                LanguageId::Yaml
            };
            let highlighted = highlight_lines_for_language(preview_lang, &ed.draft_source);
            let mut prev_col = div()
                .id("settings-syntax-preview")
                .flex_1()
                .h_full()
                .overflow_y_scroll()
                .p(theme.space(surco_tokens::Space::Md))
                .bg(theme.surface_base())
                .border_l_1()
                .border_color(theme.border_subtle())
                .font_family(mono_font_family())
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption));
            for (idx, spans) in highlighted
                .into_iter()
                .take(MAX_SETTINGS_PREVIEW_LINES)
                .enumerate()
            {
                let mut line_runs = div().flex().flex_row();
                for sp in spans {
                    let col = sp
                        .role
                        .map(|r| theme.syntax_color(r))
                        .unwrap_or_else(|| theme.ink_body());
                    line_runs =
                        line_runs.child(div().text_color(col).child(SharedString::from(sp.text)));
                }
                prev_col = prev_col.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(surco_tokens::Space::Sm))
                        .child(
                            div()
                                .w(px(28.0))
                                .text_color(theme.ink_disabled())
                                .child(SharedString::from(format!("{:>3}", idx + 1))),
                        )
                        .child(line_runs),
                );
            }
            prev_col.into_any_element()
        };

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(scope_bar)
            .children(conflict_banner)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("settings-raw-editor")
                            .flex_1()
                            .h_full()
                            .overflow_y_scroll()
                            .p(theme.space(surco_tokens::Space::Md))
                            .child(self.settings_input.clone()),
                    )
                    .child(right_preview),
            )
            .into_any_element()
    }

    fn render_packs(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let packs = self.store.read(cx).packs.clone();
        let mut col = div()
            .id("factory-packs-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .child(section_label(
                &format!("INSTALLED PACKS ({})", packs.len()),
                theme,
            ));

        if packs.is_empty() {
            col = col.child(
                div()
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("No workflow packs installed."),
            );
        }
        for pack in packs {
            let wf_count = pack.manifest.contents.workflows.len();
            let prompt_count = pack.manifest.contents.prompts.len();
            let skill_count = pack.manifest.contents.skills.len();
            col = col.child(
                div()
                    .p(theme.space(surco_tokens::Space::Md))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.scaled(12.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "{}/{} @ {}",
                                        pack.publisher, pack.name, pack.version
                                    ))),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(format!(
                                        "{} | {}",
                                        pack.source, pack.manifest.license
                                    ))),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.scaled(12.0))
                            .text_color(theme.ink_body())
                            .child(SharedString::from(pack.manifest.description)),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!(
                                "workflows: {wf_count} | prompts: {prompt_count} | skills: {skill_count}"
                            ))),
                    ),
            );
        }
        col.into_any_element()
    }

    fn render_providers(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let providers = self.store.read(cx).providers.clone();
        let mut col = div()
            .id("factory-providers-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .child(section_label(
                &format!("CONFIGURED PROVIDERS ({})", providers.len()),
                theme,
            ));

        if providers.is_empty() {
            col = col.child(
                div()
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("No provider binaries discovered."),
            );
        }
        for prov in providers {
            let hosts = if prov.hosts.is_empty() {
                "no network egress".to_string()
            } else {
                prov.hosts.join(", ")
            };
            col = col.child(
                div()
                    .p(theme.space(surco_tokens::Space::Md))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme.space(surco_tokens::Space::Xxs))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.scaled(12.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "{} ({})",
                                        prov.id, prov.binary
                                    ))),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(format!(
                                        "egress: {hosts}{}",
                                        if prov.loopback_ipc {
                                            " | loopback IPC"
                                        } else {
                                            ""
                                        }
                                    ))),
                            ),
                    )
                    .child(
                        div()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if prov.available {
                                theme.tone_success_bg()
                            } else {
                                theme.tone_danger_bg()
                            })
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(if prov.available {
                                theme.tone_success_fg()
                            } else {
                                theme.tone_danger_fg()
                            })
                            .child(if prov.available {
                                "available"
                            } else {
                                "missing"
                            }),
                    ),
            );
        }
        col.into_any_element()
    }
}

impl Render for FactoryWorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prune_stale_destructive_arm(cx);
        let theme = self.store.read(cx).theme;
        let header = self.render_header(&theme, cx);
        let body = match self.active_section {
            FactorySection::Work => self.render_work(&theme, cx),
            FactorySection::Health => self.render_health(&theme, cx),
            FactorySection::Knowledge => self.render_knowledge(&theme, cx),
            FactorySection::Settings => self.render_settings(&theme, cx),
            FactorySection::Packs => self.render_packs(&theme, cx),
            FactorySection::Providers => self.render_providers(&theme, cx),
        };

        div()
            .id("factory-workspace-view-root")
            .track_focus(&self.focus)
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.surface_base())
            .child(header)
            .child(body)
    }
}

fn render_health_quadrants(
    summary: &yunta_domain::metrics::MetricsSummaryView,
    theme: &DesktopTheme,
) -> gpui::Div {
    let flow_card = match &summary.flow {
        Some(f) => render_flow_card(f, theme),
        None => render_policy_hidden_card("Flow", theme),
    };
    let quality_card = match &summary.quality_rework {
        Some(q) => render_quality_card(q, theme),
        None => render_policy_hidden_card("Quality & Rework", theme),
    };
    let harness_card = match &summary.harness_health {
        Some(h) => render_harness_card(h, theme),
        None => render_policy_hidden_card("Harness Health", theme),
    };
    let economics_card = match &summary.economics {
        Some(e) => render_economics_card(e, theme),
        None => render_policy_hidden_card("Economics", theme),
    };

    div()
        .flex()
        .flex_col()
        .gap(theme.space(surco_tokens::Space::Md))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(theme.space(surco_tokens::Space::Md))
                .child(flow_card)
                .child(quality_card),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(theme.space(surco_tokens::Space::Md))
                .child(harness_card)
                .child(economics_card),
        )
}

fn render_policy_hidden_card(title: &str, theme: &DesktopTheme) -> gpui::Div {
    div()
        .flex_1()
        .p(theme.space(surco_tokens::Space::Md))
        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
        .bg(theme.surface_raised())
        .border_1()
        .border_color(theme.border_subtle())
        .flex()
        .flex_col()
        .gap(theme.space(surco_tokens::Space::Sm))
        .child(section_label(title, theme))
        .child(
            div()
                .text_size(theme.scaled(12.0))
                .text_color(theme.ink_muted())
                .child("Hidden by organization metrics policy."),
        )
}

fn render_flow_card(f: &FlowMetrics, theme: &DesktopTheme) -> gpui::Div {
    let bars = vec![
        (f.total_runs as f32, theme.tone_accent_fg()),
        (f.delivered_runs as f32, theme.tone_success_fg()),
        (f.running_runs as f32, theme.tone_info_fg()),
        (f.waiting_runs as f32, theme.tone_warning_fg()),
    ];
    let median_s = f.median_duration_ms / 1_000;
    quadrant_card(
        "FLOW",
        &format!(
            "{} delivered / {} total runs",
            f.delivered_runs, f.total_runs
        ),
        &format!(
            "running: {} | waiting: {} | median: {}s",
            f.running_runs, f.waiting_runs, median_s
        ),
        bars,
        theme,
    )
}

fn render_quality_card(q: &QualityReworkMetrics, theme: &DesktopTheme) -> gpui::Div {
    let pct = (q.clean_delivery_rate_bps as f32) / 100.0;
    let bars = vec![
        (pct, theme.tone_success_fg()),
        ((q.total_reroutes as f32) * 10.0, theme.tone_warning_fg()),
        ((q.open_findings as f32) * 10.0, theme.tone_danger_fg()),
        (
            (q.quarantined_flaky_tests as f32) * 10.0,
            theme.tone_info_fg(),
        ),
    ];
    quadrant_card(
        "QUALITY & REWORK",
        &format!("{pct:.1}% clean delivery"),
        &format!(
            "reroutes: {} | open findings: {} | flaky: {}",
            q.total_reroutes, q.open_findings, q.quarantined_flaky_tests
        ),
        bars,
        theme,
    )
}

fn render_harness_card(h: &HarnessHealthMetrics, theme: &DesktopTheme) -> gpui::Div {
    let bars = vec![
        (h.confined_runs as f32, theme.tone_success_fg()),
        (h.untrusted_gated_runs as f32, theme.tone_info_fg()),
        (h.policy_refusals as f32, theme.tone_warning_fg()),
        (h.engine_faults as f32, theme.tone_danger_fg()),
    ];
    quadrant_card(
        "HARNESS HEALTH",
        &format!("{} confined | {} faults", h.confined_runs, h.engine_faults),
        &format!(
            "untrusted gated: {} | policy refusals: {}",
            h.untrusted_gated_runs, h.policy_refusals
        ),
        bars,
        theme,
    )
}

fn render_economics_card(e: &EconomicsMetrics, theme: &DesktopTheme) -> gpui::Div {
    let cache_ratio = if e.total_weighted_tokens > 0 {
        (e.total_cache_read_tokens as f32) / (e.total_weighted_tokens as f32) * 100.0
    } else {
        0.0
    };
    let bars = vec![
        (e.total_weighted_tokens as f32, theme.tone_accent_fg()),
        (e.total_cache_read_tokens as f32, theme.tone_success_fg()),
        (e.avg_weighted_tokens_per_run as f32, theme.tone_info_fg()),
    ];
    let dollars = (e.estimated_cost_cents as f32) / 100.0;
    quadrant_card(
        "ECONOMICS",
        &format!("${dollars:.2} est. | {cache_ratio:.0}% cache read"),
        &format!(
            "total: {} tok | avg/run: {} tok",
            e.total_weighted_tokens, e.avg_weighted_tokens_per_run
        ),
        bars,
        theme,
    )
}

fn quadrant_card(
    title: &str,
    headline: &str,
    detail: &str,
    bars: Vec<(f32, Hsla)>,
    theme: &DesktopTheme,
) -> gpui::Div {
    let baseline_col = theme.border_subtle();
    let chart = canvas(
        |bounds, _window, _cx| bounds,
        move |bounds, _pre, window, _cx| {
            paint_metric_bars(bounds, &bars, baseline_col, window);
        },
    )
    .w_full()
    .h(px(HEALTH_CHART_HEIGHT_PX));

    div()
        .flex_1()
        .p(theme.space(surco_tokens::Space::Md))
        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
        .bg(theme.surface_raised())
        .border_1()
        .border_color(theme.border_subtle())
        .flex()
        .flex_col()
        .gap(theme.space(surco_tokens::Space::Sm))
        .child(section_label(title, theme))
        .child(
            div()
                .font_family(mono_font_family())
                .text_size(theme.scaled(13.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.ink_primary())
                .child(SharedString::from(headline.to_string())),
        )
        .child(chart)
        .child(
            div()
                .font_family(mono_font_family())
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                .text_color(theme.ink_muted())
                .child(SharedString::from(detail.to_string())),
        )
}

fn paint_metric_bars(
    bounds: Bounds<Pixels>,
    bars: &[(f32, Hsla)],
    baseline_col: Hsla,
    window: &mut Window,
) {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 2.0 || h <= 2.0 || bars.is_empty() {
        return;
    }
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);

    let mut base = PathBuilder::stroke(px(1.0));
    base.move_to(point(px(ox), px(oy + h - 1.0)));
    base.line_to(point(px(ox + w), px(oy + h - 1.0)));
    if let Ok(path) = base.build() {
        window.paint_path(path, baseline_col);
    }

    let max_val = bars.iter().map(|(v, _)| v.max(0.0)).fold(1.0_f32, f32::max);
    let count = bars.len() as f32;
    let gap = 8.0_f32;
    let bar_w = ((w - gap * (count + 1.0)) / count).max(8.0);

    for (idx, &(val, col)) in bars.iter().enumerate() {
        let frac = (val.max(0.0) / max_val).clamp(0.06, 1.0);
        let bh = (h - 6.0) * frac;
        let bx = ox + gap + (idx as f32) * (bar_w + gap);
        let by = oy + (h - 2.0) - bh;
        let mut rect = PathBuilder::fill();
        rect.add_polygon(
            &[
                point(px(bx), px(by)),
                point(px(bx + bar_w), px(by)),
                point(px(bx + bar_w), px(oy + h - 2.0)),
                point(px(bx), px(oy + h - 2.0)),
            ],
            true,
        );
        if let Ok(path) = rect.build() {
            window.paint_path(path, col);
        }
    }
}

fn render_health_table(
    summary: &yunta_domain::metrics::MetricsSummaryView,
    theme: &DesktopTheme,
) -> gpui::Div {
    let mut rows: Vec<(&str, &str, String)> = Vec::new();
    if let Some(ref f) = summary.flow {
        rows.push(("Flow", "Total runs", f.total_runs.to_string()));
        rows.push(("Flow", "Delivered runs", f.delivered_runs.to_string()));
        rows.push((
            "Flow",
            "Running / Waiting",
            format!("{} / {}", f.running_runs, f.waiting_runs),
        ));
        rows.push((
            "Flow",
            "Median duration",
            format!("{}s", f.median_duration_ms / 1_000),
        ));
    } else {
        rows.push(("Flow", "Status", "Hidden by policy".to_string()));
    }
    if let Some(ref q) = summary.quality_rework {
        rows.push((
            "Quality",
            "Clean delivery rate",
            format!("{:.1}%", (q.clean_delivery_rate_bps as f32) / 100.0),
        ));
        rows.push(("Quality", "Total reroutes", q.total_reroutes.to_string()));
        rows.push(("Quality", "Open findings", q.open_findings.to_string()));
        rows.push((
            "Quality",
            "Quarantined flaky",
            q.quarantined_flaky_tests.to_string(),
        ));
    } else {
        rows.push(("Quality", "Status", "Hidden by policy".to_string()));
    }
    if let Some(ref h) = summary.harness_health {
        rows.push(("Harness", "Confined runs", h.confined_runs.to_string()));
        rows.push((
            "Harness",
            "Untrusted gated",
            h.untrusted_gated_runs.to_string(),
        ));
        rows.push(("Harness", "Policy refusals", h.policy_refusals.to_string()));
        rows.push(("Harness", "Engine faults", h.engine_faults.to_string()));
    } else {
        rows.push(("Harness", "Status", "Hidden by policy".to_string()));
    }
    if let Some(ref e) = summary.economics {
        rows.push((
            "Economics",
            "Total weighted tokens",
            e.total_weighted_tokens.to_string(),
        ));
        rows.push((
            "Economics",
            "Cache read tokens",
            e.total_cache_read_tokens.to_string(),
        ));
        rows.push((
            "Economics",
            "Avg weighted tokens/run",
            e.avg_weighted_tokens_per_run.to_string(),
        ));
        rows.push((
            "Economics",
            "Estimated cost",
            format!("${:.2}", (e.estimated_cost_cents as f32) / 100.0),
        ));
    } else {
        rows.push(("Economics", "Status", "Hidden by policy".to_string()));
    }

    let mut table = div()
        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
        .border_1()
        .border_color(theme.border_subtle())
        .bg(theme.surface_raised())
        .flex()
        .flex_col();

    for (group, metric, value) in rows {
        table = table.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Sm))
                .border_b_1()
                .border_color(theme.border_subtle())
                .font_family(mono_font_family())
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                .child(
                    div()
                        .w(px(110.0))
                        .text_color(theme.ink_muted())
                        .child(group),
                )
                .child(div().flex_1().text_color(theme.ink_body()).child(metric))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(value)),
                ),
        );
    }
    table
}

fn format_mq_state(state: MergeQueueItemState) -> &'static str {
    match state {
        MergeQueueItemState::Queued => "queued",
        MergeQueueItemState::Syncing => "syncing",
        MergeQueueItemState::Rejudging => "rejudging",
        MergeQueueItemState::AwaitingReapproval => "awaiting human reapproval",
        MergeQueueItemState::Repairing => "repairing",
        MergeQueueItemState::ReadyToMerge => "ready to merge",
        MergeQueueItemState::Merged => "merged",
        MergeQueueItemState::Evicted => "evicted",
        MergeQueueItemState::Paused => "paused",
    }
}

fn format_initiative_state(state: InitiativeState) -> &'static str {
    match state {
        InitiativeState::Defined => "defined",
        InitiativeState::Running => "running",
        InitiativeState::Paused => "paused",
        InitiativeState::Completed => "completed",
        InitiativeState::Aborted => "aborted",
        InitiativeState::Failed => "failed",
    }
}

fn format_stage_status(status: InitiativeStageStatus) -> &'static str {
    match status {
        InitiativeStageStatus::Pending => "pending",
        InitiativeStageStatus::Running => "running",
        InitiativeStageStatus::Succeeded => "succeeded",
        InitiativeStageStatus::NoChanges => "no changes",
        InitiativeStageStatus::Skipped => "skipped",
        InitiativeStageStatus::Failed => "failed",
        InitiativeStageStatus::MergedNeedsCompensation => "needs compensation",
    }
}

fn section_label(text: &str, theme: &DesktopTheme) -> gpui::Div {
    div()
        .text_size(theme.type_px(TypeRole::Caption))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.ink_muted())
        .child(SharedString::from(text.to_string()))
}

fn small_btn(
    id: &str,
    label: &str,
    enabled: bool,
    theme: &DesktopTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let mut btn = div()
        .id(SharedString::from(id.to_string()))
        .px(theme.space(Space::Sm))
        .py(theme.space(Space::Xxs))
        .rounded(theme.radius(RadiusStep::Xs))
        .border_1()
        .border_color(theme.border_default())
        .bg(theme.surface_base())
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(if enabled {
            theme.ink_primary()
        } else {
            theme.ink_disabled()
        })
        .child(SharedString::from(label.to_string()));
    if enabled {
        btn = btn
            .cursor_pointer()
            .hover(|st| st.bg(theme.control_highlight()))
            .on_click(on_click);
    }
    btn
}
