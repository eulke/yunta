//! Window-modal Layer 2 confirmation sheet enforcing all four decision safety gates.
//!
//! Strictly gates submission on:
//! 1. Active focus inside the exact modal dialog matching `arm.source_window`
//!    (focus on a blank toolbar or parent window never submits).
//! 2. Non-repeat key event (`!event.is_held`).
//! 3. `>= 400 ms` arm lock elapsed AND explicit acknowledgment of any unopened places.
//! 4. Matching `review_rev` and `active_daemon` (edits or daemon switches disarm).
//!
//! Plain `Enter` is never bound to confirm: only explicit click or `Cmd+Enter`.
//!
//! An option the engine labels is named by its label, which says what confirming applies. A
//! `grant` field starts with the engine's proposal and is sent as the person left it, trimmed,
//! with no text when empty, which applies the proposal; the screen judges no number and no unit.
//! When the engine refuses a sent confirmation, its words show at the field and the sheet stays
//! open with what the person typed.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, Context, Entity, FocusHandle, Focusable, KeyDownEvent, MouseButton, Render,
    SharedString, Window,
};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_protocol::views::{MigrationSeverity, NoteDestination};

use crate::actions::PRIMARY_MOD_LABEL;
use crate::connection::DaemonConnection;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{
    format_migration_domain, format_migration_risk, ArmedMigrationConfirmation,
    ConfirmationBlockReason, DesktopStore, PlanPlace, WindowOrigin, CONFIRMATION_ARM_LOCK_MS,
};

/// Confirmation sheet width in logical pixels (`520px`, scaled with active UI zoom).
const SHEET_WIDTH_PX: f32 = 520.0;

/// Wider confirmation sheet width in logical pixels for migration diff/SQL previews (`600px`).
const MIGRATION_SHEET_WIDTH_PX: f32 = 600.0;

/// Caps per-item preview lines in the Layer 2 modal so backup paths and action buttons stay visible.
const MAX_MIGRATION_SHEET_PREVIEW_LINES: usize = 32;

/// Top inset matching the unified titlebar height (`38px`, scaled with active UI zoom).
const SHEET_TOP_INSET_PX: f32 = 38.0;

/// Maximum scrollable height in logical pixels for read-only operation inputs in the Layer 2 modal (`160px`).
const CONFIRMATION_OPERATION_INPUTS_MAX_HEIGHT_PX: f32 = 160.0;

/// What the field says while empty on an option that takes adjustment instructions.
const ADJUSTMENT_PLACEHOLDER: &str = "Optional adjustment note for the next revision...";

/// GPUI entity rendering the Layer 2 confirmation modal scoped strictly to `origin`.
pub struct ConfirmationSheet {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    origin: WindowOrigin,
    dialog_focus: FocusHandle,
    previous_focus: Option<FocusHandle>,
    was_open: bool,
    adjustment_input: Entity<TextInput>,
    /// The arm whose starting text the field holds, so a new arm refills it and the same arm
    /// keeps what the person typed.
    field_filled_for: Option<Instant>,
    lock_timer_armed_at: Option<Instant>,
    last_block_reason: Option<ConfirmationBlockReason>,
    _lock_timer_task: Option<gpui::Task<()>>,
}

impl Focusable for ConfirmationSheet {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.dialog_focus.clone()
    }
}

impl ConfirmationSheet {
    /// Creates a [`ConfirmationSheet`] bound strictly to `origin`.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        origin: WindowOrigin,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_theme = store.read(cx).theme;
        let adjustment_input = cx.new(|cx| {
            TextInput::new(ADJUSTMENT_PLACEHOLDER, true, initial_theme, cx)
                .with_submit_on_enter(false)
        });
        cx.subscribe(&adjustment_input, |this, _, event, cx| {
            if let TextInputEvent::Changed(text) = event {
                this.store.update(cx, |s, _| {
                    s.set_confirmation_adjustment_text(text.clone());
                });
            }
        })
        .detach();
        cx.observe(&store, |this, store, cx| {
            let (theme, decision_arm, migration_arm_at) = {
                let s = store.read(cx);
                let dec_arm = s
                    .armed_confirmation
                    .as_ref()
                    .filter(|a| a.source_window == this.origin)
                    .map(|a| {
                        // An empty grant field applies the proposal, which the label words.
                        let placeholder = match (&a.grant, &a.label) {
                            (Some(_), Some(label)) => label.clone(),
                            (Some(_), None) => a.option.to_string(),
                            (None, _) => ADJUSTMENT_PLACEHOLDER.to_string(),
                        };
                        (a.armed_at, a.adjustment_text.clone(), placeholder)
                    });
                let mig_at = s
                    .armed_migration_confirmation
                    .as_ref()
                    .filter(|a| a.source_window == this.origin)
                    .map(|a| a.armed_at);
                (s.theme, dec_arm, mig_at)
            };
            let decision_arm_at = decision_arm.as_ref().map(|(at, _, _)| *at);
            let refill = decision_arm.filter(|(at, _, _)| this.field_filled_for != Some(*at));
            this.field_filled_for = decision_arm_at;
            this.adjustment_input.update(cx, |inp, cx| {
                inp.set_theme(theme);
                if let Some((_, text, placeholder)) = refill {
                    inp.set_disabled(false, Some(placeholder));
                    inp.reset_text(text, cx);
                } else if decision_arm_at.is_none() && !inp.text().is_empty() {
                    inp.clear(cx);
                }
            });
            if decision_arm_at.is_none() && migration_arm_at.is_none() {
                this.lock_timer_armed_at = None;
                this.last_block_reason = None;
                this._lock_timer_task = None;
            }
            cx.notify();
        })
        .detach();
        Self {
            store,
            connection,
            origin,
            dialog_focus: cx.focus_handle(),
            previous_focus: None,
            was_open: false,
            adjustment_input,
            field_filled_for: None,
            lock_timer_armed_at: None,
            last_block_reason: None,
            _lock_timer_task: None,
        }
    }

    /// The field a `grant` amount or an adjustment's instructions are typed in.
    #[must_use]
    pub const fn adjustment_input(&self) -> &Entity<TextInput> {
        &self.adjustment_input
    }

    /// Saves the prior window focus handle and focuses this window's confirmation dialog.
    pub fn focus_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_dialog_focused(window, cx) {
            if let Some(prev) = window.focused(cx) {
                self.previous_focus = Some(prev);
            }
        }
        window.focus(&self.dialog_focus, cx);
    }

    fn restore_previous_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prev) = self.previous_focus.take() {
            window.focus(&prev, cx);
        }
    }

    fn is_dialog_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.dialog_focus.is_focused(window)
            || self
                .adjustment_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
    }

    /// Attempts to submit the armed confirmation after enforcing every safety invariant.
    pub fn try_submit(
        &mut self,
        dialog_focused: bool,
        is_repeat: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), ConfirmationBlockReason> {
        let now = Instant::now();
        let arm = {
            let store = self.store.read(cx);
            match store.can_submit_confirmation(self.origin, dialog_focused, is_repeat, now) {
                Ok(a) => a.clone(),
                Err(reason) => {
                    self.last_block_reason = Some(reason);
                    cx.notify();
                    return Err(reason);
                }
            }
        };
        self.last_block_reason = None;

        let marked = self.store.update(cx, |s, cx| {
            let ok = s.begin_submit_confirmation();
            cx.notify();
            ok
        });
        if !marked {
            self.last_block_reason = Some(ConfirmationBlockReason::AlreadySubmitting);
            cx.notify();
            return Err(ConfirmationBlockReason::AlreadySubmitting);
        }

        // Send only answers belonging to this decision's declared questions so prior
        // decision answers in the same run never cause `unknown_question` server errors.
        let answers: BTreeMap<String, serde_json::Value> = self
            .store
            .read(cx)
            .answers_for_decision(&arm.run_id, &arm.decision_id);
        let trimmed = arm.adjustment_text.trim();
        let text = (!trimmed.is_empty()).then(|| trimmed.to_string());

        self.connection.update(cx, |conn, cx| {
            conn.resolve_decision(
                arm.run_id,
                arm.decision_id,
                arm.option,
                text,
                answers,
                arm.with.map(|with| with.pick),
                arm.expected_run_revision,
                cx,
            );
        });
        Ok(())
    }

    /// Attempts to submit an armed migration confirmation after enforcing all Layer 2 safety gates.
    pub fn try_submit_migration(
        &mut self,
        dialog_focused: bool,
        is_repeat: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), ConfirmationBlockReason> {
        let now = Instant::now();
        let arm = {
            let store = self.store.read(cx);
            match store.can_submit_migration_confirmation(
                self.origin,
                dialog_focused,
                is_repeat,
                now,
            ) {
                Ok(a) => a.clone(),
                Err(reason) => {
                    self.last_block_reason = Some(reason);
                    cx.notify();
                    return Err(reason);
                }
            }
        };
        self.last_block_reason = None;

        let marked = self.store.update(cx, |s, cx| {
            let ok = s.begin_submit_migration_confirmation();
            cx.notify();
            ok
        });
        if !marked {
            self.last_block_reason = Some(ConfirmationBlockReason::AlreadySubmitting);
            cx.notify();
            return Err(ConfirmationBlockReason::AlreadySubmitting);
        }

        let ids: Vec<String> = arm.items.iter().map(|item| item.id.clone()).collect();
        self.connection.update(cx, |conn, cx| {
            conn.apply_migrations(ids, arm.include_advisory, arm.expected_revisions, cx);
        });
        Ok(())
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        if ks.key == "escape" {
            self.store.update(cx, |s, cx| {
                let mut changed = false;
                if s.armed_confirmation
                    .as_ref()
                    .is_some_and(|a| a.source_window == self.origin)
                {
                    s.disarm_confirmation();
                    changed = true;
                }
                if s.armed_migration_confirmation
                    .as_ref()
                    .is_some_and(|a| a.source_window == self.origin)
                {
                    s.disarm_migration_confirmation();
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
            self.restore_previous_focus(window, cx);
            cx.stop_propagation();
            return;
        }
        if self.dialog_focus.is_focused(window)
            && !ks.modifiers.modified()
            && !event.is_held
            && self
                .store
                .read(cx)
                .armed_confirmation
                .as_ref()
                .is_some_and(|arm| arm.source_window == self.origin)
        {
            match ks.key.as_str() {
                "space" => {
                    self.store.update(cx, |s, cx| {
                        s.toggle_unopened_acknowledged();
                        cx.notify();
                    });
                    cx.stop_propagation();
                    return;
                }
                "tab"
                    if self
                        .store
                        .read(cx)
                        .armed_confirmation
                        .as_ref()
                        .is_some_and(|arm| {
                            matches!(arm.option.as_str(), "grant" | "adjust")
                                || arm.next_round.is_some()
                        }) =>
                {
                    window.focus(&self.adjustment_input.read(cx).focus_handle(cx), cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        let primary = if cfg!(target_os = "macos") {
            ks.modifiers.platform
        } else {
            ks.modifiers.control
        };
        // Plain Enter NEVER confirms; only Cmd/Ctrl+Enter with dialog focus & non-repeat.
        if primary && ks.key == "enter" {
            let dialog_focused = self.is_dialog_focused(window, cx);
            let is_migration_armed = self
                .store
                .read(cx)
                .armed_migration_confirmation
                .as_ref()
                .is_some_and(|a| a.source_window == self.origin);
            if is_migration_armed {
                // best-effort: blocked submissions remain open with their visual gate indicator.
                let _ = self.try_submit_migration(dialog_focused, event.is_held, cx);
            } else {
                // best-effort: blocked submissions remain open with their visual gate indicator.
                let _ = self.try_submit(dialog_focused, event.is_held, cx);
            }
            cx.stop_propagation();
        }
    }

    fn render_migration_sheet(
        &mut self,
        arm: ArmedMigrationConfirmation,
        theme: DesktopTheme,
        daemon_label: String,
        is_admin: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if !self.was_open {
            if !self.is_dialog_focused(window, cx) {
                if let Some(prev) = window.focused(cx) {
                    self.previous_focus = Some(prev);
                }
            }
            self.was_open = true;
        }

        let elapsed = Instant::now().saturating_duration_since(arm.armed_at);
        let lock_remaining =
            Duration::from_millis(CONFIRMATION_ARM_LOCK_MS).saturating_sub(elapsed);
        if !lock_remaining.is_zero() && self.lock_timer_armed_at != Some(arm.armed_at) {
            self.lock_timer_armed_at = Some(arm.armed_at);
            let wait = lock_remaining;
            self._lock_timer_task = Some(cx.spawn(async move |entity, cx| {
                cx.background_executor().timer(wait).await;
                // best-effort: refresh button enabled state once 400ms arm lock expires.
                let _ = entity.update(cx, |_, cx| cx.notify());
            }));
        }

        let dialog_focused = self.is_dialog_focused(window, cx);
        let can_confirm = !arm.submitting && is_admin && lock_remaining.is_zero();
        let has_blocking = arm
            .items
            .iter()
            .any(|item| item.severity == MigrationSeverity::Blocking);
        let item_count = arm.items.len();
        let item_noun = if item_count == 1 {
            "migration"
        } else {
            "migrations"
        };
        let heading = if has_blocking {
            format!("Confirm blocking {item_noun} ({item_count})")
        } else {
            format!("Confirm config {item_noun} ({item_count})")
        };

        let store_cancel = self.store.clone();
        let block_notice = self.last_block_reason.map(|reason| {
            div()
                .px(theme.space(Space::Sm))
                .py(theme.space(Space::Xs))
                .rounded(theme.radius(RadiusStep::Xs))
                .bg(theme.tone_danger_bg())
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.tone_danger_fg())
                .child(reason.message())
        });

        let mut items_col = div()
            .id("migration-confirm-items-scroll")
            .max_h(theme.scaled(360.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm));

        for item in &arm.items {
            let sev_label = match item.severity {
                MigrationSeverity::Blocking => "blocking",
                MigrationSeverity::Advisory => "advisory",
            };
            let dom_label = format_migration_domain(item.domain);
            let risk_label = format_migration_risk(item.risk);
            let backup_row = item.backup_path.as_ref().map(|bp| {
                div()
                    .px(theme.space(Space::Sm))
                    .py(theme.space(Space::Xxs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.tone_info_bg())
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.tone_info_fg())
                    .child(SharedString::from(format!("Backup path: {bp}")))
            });
            let total_preview_lines = item.preview.lines().count();
            let preview_lines: Vec<String> = item
                .preview
                .lines()
                .take(MAX_MIGRATION_SHEET_PREVIEW_LINES)
                .map(str::to_string)
                .collect();
            let omitted_lines = total_preview_lines.saturating_sub(preview_lines.len());
            let preview_block = (!preview_lines.is_empty()).then(|| {
                let mut pre = div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .flex()
                    .flex_col();
                for line in preview_lines {
                    let fg = if line.starts_with('+') && !line.starts_with("+++") {
                        theme.tone_success_fg()
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        theme.tone_danger_fg()
                    } else if line.starts_with("@@") {
                        theme.tone_info_fg()
                    } else {
                        theme.ink_body()
                    };
                    pre = pre.child(div().text_color(fg).child(SharedString::from(line)));
                }
                if omitted_lines > 0 {
                    let noun = if omitted_lines == 1 { "line" } else { "lines" };
                    pre = pre.child(
                        div()
                            .pt(theme.space(Space::Xxs))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!(
                                "... {omitted_lines} more {noun} omitted"
                            ))),
                    );
                }
                pre
            });

            items_col = items_col.child(
                div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs))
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
                                    .text_size(theme.type_px(TypeRole::Label))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(item.id.clone())),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(if item.severity == MigrationSeverity::Blocking {
                                        theme.tone_warning_fg()
                                    } else {
                                        theme.tone_info_fg()
                                    })
                                    .child(SharedString::from(format!(
                                        "{sev_label} | {dom_label} | {risk_label}"
                                    ))),
                            ),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!("Target: {}", item.target))),
                    )
                    .child(
                        div()
                            .text_size(theme.type_px(TypeRole::Label))
                            .text_color(theme.ink_body())
                            .child(SharedString::from(item.summary.clone())),
                    )
                    .children(backup_row)
                    .children(preview_block),
            );
        }

        let signature_line = format!("Admin migration apply | {daemon_label}");

        div()
            .id("migration-confirmation-scrim")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(theme.surface_scrim())
            .flex()
            .justify_center()
            .items_start()
            .pt(theme.scaled(SHEET_TOP_INSET_PX))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("migration-confirmation-dialog")
                    .track_focus(&self.dialog_focus)
                    .w(theme.scaled(MIGRATION_SHEET_WIDTH_PX))
                    .flex()
                    .flex_col()
                    .rounded_b(theme.radius(RadiusStep::Lg))
                    .bg(theme.surface_overlay())
                    .border_1()
                    .border_color(if dialog_focused {
                        theme.border_focus()
                    } else {
                        theme.border_default()
                    })
                    .shadow(theme.shadow(theme.tokens.shadows.lg))
                    .p(theme.space(Space::Lg))
                    .gap(theme.space(Space::Md))
                    .on_key_down(cx.listener(Self::handle_key_down))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme.type_px(TypeRole::Title3))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(heading)),
                            )
                            .child(
                                div()
                                    .id("migration-confirm-close-x")
                                    .cursor_pointer()
                                    .text_size(theme.type_px(TypeRole::Body))
                                    .text_color(theme.ink_muted())
                                    .child("×")
                                    .on_click(move |_, _, cx| {
                                        store_cancel.update(cx, |s, cx| {
                                            s.disarm_migration_confirmation();
                                            cx.notify();
                                        });
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .border_t_1()
                            .border_color(theme.border_subtle())
                            .pt(theme.space(Space::Sm))
                            .flex()
                            .flex_col()
                            .gap(theme.space(Space::Sm))
                            .child(items_col)
                            .children(block_notice)
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(signature_line)),
                            ),
                    )
                    .child(
                        div()
                            .border_t_1()
                            .border_color(theme.border_subtle())
                            .pt(theme.space(Space::Md))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(if !lock_remaining.is_zero() {
                                        SharedString::from(format!(
                                            "Locked for {CONFIRMATION_ARM_LOCK_MS}ms"
                                        ))
                                    } else {
                                        SharedString::from("Enter alone won’t submit")
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(theme.space(Space::Sm))
                                    .child(
                                        div()
                                            .id("migration-confirm-back-btn")
                                            .cursor_pointer()
                                            .px(theme.space(Space::Md))
                                            .py(theme.space(Space::Xs))
                                            .rounded(theme.radius(RadiusStep::Sm))
                                            .border_1()
                                            .border_color(theme.border_default())
                                            .bg(theme.surface_base())
                                            .hover(|s| s.bg(theme.control_highlight()))
                                            .text_size(theme.type_px(TypeRole::Body))
                                            .text_color(theme.ink_primary())
                                            .child("Back (Esc)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.disarm_migration_confirmation();
                                                    cx.notify();
                                                });
                                                this.restore_previous_focus(window, cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("migration-confirm-apply-btn")
                                            .cursor_pointer()
                                            .px(theme.space(Space::Md))
                                            .py(theme.space(Space::Xs))
                                            .rounded(theme.radius(RadiusStep::Sm))
                                            .bg(if can_confirm {
                                                theme.control_primary_bg()
                                            } else {
                                                theme.surface_subtle()
                                            })
                                            .text_size(theme.type_px(TypeRole::Body))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(if can_confirm {
                                                theme.control_primary_ink()
                                            } else {
                                                theme.ink_disabled()
                                            })
                                            .child(if arm.submitting {
                                                SharedString::from("Applying...")
                                            } else {
                                                SharedString::from(format!(
                                                    "Confirm & Apply ({PRIMARY_MOD_LABEL}+Enter)"
                                                ))
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                window.focus(&this.dialog_focus, cx);
                                                // best-effort: blocked submissions remain open.
                                                let _ = this.try_submit_migration(true, false, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for ConfirmationSheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            theme,
            arm_opt,
            mig_arm_opt,
            daemon_label,
            is_readonly,
            is_admin,
            dec_open,
            unanswered_req,
            proof_files,
            operation_inputs,
        ) = {
            let s = self.store.read(cx);
            let arm = s.armed_confirmation.clone();
            let mig_arm = s.armed_migration_confirmation.clone();
            let (dec_open, unanswered, proofs, op_inputs) = arm
                .as_ref()
                .map(|a| {
                    let dec = s.loaded_decisions.get(&a.decision_id);
                    let open = dec.is_none_or(|d| d.open);
                    let req = if s.option_requires_questions(&a.decision_id, &a.option) {
                        s.unanswered_required_questions(&a.run_id, &a.decision_id)
                    } else {
                        Vec::new()
                    };
                    let pfiles: std::collections::BTreeSet<String> = dec
                        .map(|d| d.proof_files.keys().cloned().collect())
                        .unwrap_or_default();
                    let inputs = dec.map(|d| d.operation_inputs.clone()).unwrap_or_default();
                    (open, req, pfiles, inputs)
                })
                .unwrap_or((
                    true,
                    Vec::new(),
                    std::collections::BTreeSet::new(),
                    BTreeMap::new(),
                ));
            (
                s.theme,
                arm,
                mig_arm,
                s.active_daemon.label.clone(),
                !s.online()
                    || s.armed_confirmation
                        .as_ref()
                        .is_some_and(|arm| !s.can_answer_decision(&arm.decision_id)),
                s.is_admin(),
                dec_open,
                unanswered,
                proofs,
                op_inputs,
            )
        };
        let Some(arm) = arm_opt.filter(|a| a.source_window == self.origin) else {
            if let Some(mig_arm) = mig_arm_opt.filter(|a| a.source_window == self.origin) {
                return self.render_migration_sheet(
                    mig_arm,
                    theme,
                    daemon_label,
                    is_admin,
                    window,
                    cx,
                );
            }
            if self.was_open {
                self.was_open = false;
                self.restore_previous_focus(window, cx);
            }
            return div().into_any_element();
        };
        if !self.was_open {
            if !self.is_dialog_focused(window, cx) {
                if let Some(prev) = window.focused(cx) {
                    self.previous_focus = Some(prev);
                }
            }
            self.was_open = true;
        }

        let elapsed = Instant::now().saturating_duration_since(arm.armed_at);
        let lock_remaining =
            Duration::from_millis(CONFIRMATION_ARM_LOCK_MS).saturating_sub(elapsed);
        if !lock_remaining.is_zero() && self.lock_timer_armed_at != Some(arm.armed_at) {
            self.lock_timer_armed_at = Some(arm.armed_at);
            let wait = lock_remaining;
            self._lock_timer_task = Some(cx.spawn(async move |entity, cx| {
                cx.background_executor().timer(wait).await;
                // best-effort: refresh button enabled state once 400ms arm lock expires.
                let _ = entity.update(cx, |_, cx| cx.notify());
            }));
        }

        let dialog_focused = self.is_dialog_focused(window, cx);
        let can_confirm = !arm.submitting
            && !is_readonly
            && dec_open
            && lock_remaining.is_zero()
            && unanswered_req.is_empty()
            && (arm.unopened_places.is_empty() || arm.unopened_acknowledged);

        let store_ack = self.store.clone();
        let store_cancel = self.store.clone();
        let origin_for_jump = self.origin;
        let run_for_jump = arm.run_id.clone();
        let dec_for_jump = arm.decision_id.clone();
        let store_q_jump = self.store.clone();
        let round_badge = arm.next_round.map(|nr| {
            let is_final = arm.max_rounds.is_some_and(|mr| nr >= mr);
            let label = match arm.max_rounds {
                Some(mr) if is_final => format!("Round {nr} of {mr} (final adjustment round)"),
                Some(mr) => format!("Round {nr} of {mr}"),
                None => format!("Round {nr}"),
            };
            div()
                .px(theme.space(Space::Sm))
                .py(theme.space(Space::Xxs))
                .rounded(theme.radius(RadiusStep::Xs))
                .bg(if is_final {
                    theme.tone_warning_bg()
                } else {
                    theme.surface_raised()
                })
                .text_size(theme.type_px(TypeRole::Label))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(if is_final {
                    theme.tone_warning_fg()
                } else {
                    theme.ink_primary()
                })
                .child(SharedString::from(label))
        });

        let to_node_row = arm.to_node.as_ref().map(|target| {
            div()
                .font_family(mono_font_family())
                .text_size(theme.type_px(TypeRole::Label))
                .text_color(theme.ink_body())
                .child(SharedString::from(format!("Returns to: {target}")))
        });

        let next_nodes_row = (!arm.next_nodes.is_empty()).then(|| {
            let nodes_list = arm.next_nodes.join(", ");
            let task_suffix = arm
                .next_task_count
                .map(|c| {
                    let noun = if c == 1 { "task" } else { "tasks" };
                    format!(" ({c} {noun})")
                })
                .unwrap_or_default();
            div()
                .font_family(mono_font_family())
                .text_size(theme.type_px(TypeRole::Label))
                .text_color(theme.ink_body())
                .child(SharedString::from(format!(
                    "Runs next: {nodes_list}{task_suffix}"
                )))
        });

        let findings_settled_row = (!arm.settles_findings.is_empty()).then(|| {
            let summary = arm
                .settles_findings
                .iter()
                .map(|(sev, count)| format!("{count} {sev}"))
                .collect::<Vec<_>>()
                .join(", ");
            div()
                .text_size(theme.type_px(TypeRole::Label))
                .text_color(theme.tone_info_fg())
                .child(SharedString::from(format!("Settles findings: {summary}")))
        });

        let questions_summary_row = (arm.total_questions > 0).then(|| {
            let noun = if arm.total_questions == 1 {
                "question"
            } else {
                "questions"
            };
            div()
                .text_size(theme.type_px(TypeRole::Label))
                .text_color(theme.ink_muted())
                .child(SharedString::from(format!(
                    "Answered {} of {} {noun}.",
                    arm.answered_questions, arm.total_questions
                )))
        });

        let note_routing_block = (!arm.note_routing.is_empty()).then(|| {
            let mut col = div()
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xs))
                .p(theme.space(Space::Sm))
                .rounded(theme.radius(RadiusStep::Sm))
                .bg(theme.surface_raised())
                .border_1()
                .border_color(theme.border_subtle())
                .child(
                    div()
                        .text_size(theme.type_px(TypeRole::Caption))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "NOTE ROUTING ({})",
                            arm.note_routing.len()
                        ))),
                );
            for dest in &arm.note_routing {
                let target_line = format_note_destination_line(dest);
                col = col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Xxs))
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(TypeRole::Caption))
                                .text_color(theme.ink_body())
                                .child(SharedString::from(target_line)),
                        )
                        .when(dest.builder_cannot_edit_proof, |row| {
                            row.child(
                                div()
                                    .px(theme.space(Space::Xs))
                                    .py(theme.space(Space::Xxs))
                                    .rounded(theme.radius(RadiusStep::Xs))
                                    .bg(theme.tone_warning_bg())
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(theme.tone_warning_fg())
                                    .child("Note targets a proof file; the builder cannot edit proof files directly."),
                            )
                        }),
                );
            }
            col
        });

        let unanswered_row = (!unanswered_req.is_empty()).then(|| {
            let decision = arm.decision_id.clone();
            let req_list = unanswered_req.join(", ");
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(Space::Sm))
                .py(theme.space(Space::Xs))
                .child(
                    div()
                        .text_size(theme.type_px(TypeRole::Label))
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!(
                            "Required questions unanswered: {req_list}"
                        ))),
                )
                .child(
                    div()
                        .id("confirm-jump-questions")
                        .cursor_pointer()
                        .text_size(theme.type_px(TypeRole::Label))
                        .text_color(theme.tone_accent_fg())
                        .child("Answer now ->")
                        .on_click(move |_, _, cx| {
                            store_q_jump.update(cx, |s, cx| {
                                s.disarm_confirmation();
                                s.pending_plan_jump = Some((
                                    origin_for_jump,
                                    decision.clone(),
                                    PlanPlace::Questions,
                                    None,
                                ));
                                cx.notify();
                            });
                        }),
                )
        });
        let block_notice = self.last_block_reason.map(|reason| {
            div()
                .px(theme.space(Space::Sm))
                .py(theme.space(Space::Xs))
                .rounded(theme.radius(RadiusStep::Xs))
                .bg(theme.tone_danger_bg())
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.tone_danger_fg())
                .child(reason.message())
        });
        let unopened_rows = (!arm.unopened_places.is_empty()).then(|| {
            let list = arm.unopened_places.join(", ");
            let first = arm.unopened_places.first().cloned().unwrap_or_default();
            let first_is_proof = proof_files.contains(&first);
            let store_jump = self.store.clone();
            div()
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xs))
                .py(theme.space(Space::Xs))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(theme.type_px(TypeRole::Label))
                                .text_color(theme.tone_warning_fg())
                                .child(SharedString::from(format!(
                                    "Unopened ({}): {list}",
                                    arm.unopened_places.len()
                                ))),
                        )
                        .child(
                            div()
                                .id("confirm-open-unopened")
                                .cursor_pointer()
                                .text_size(theme.type_px(TypeRole::Label))
                                .text_color(theme.tone_accent_fg())
                                .child("Open now ->")
                                .on_click(move |_, _, cx| {
                                    store_jump.update(cx, |s, cx| {
                                        s.disarm_confirmation();
                                        if origin_for_jump == WindowOrigin::Main {
                                            s.open_decision_tab(&run_for_jump, &dec_for_jump);
                                        }
                                        let (target_place, target_file) = if first == "summary" {
                                            (PlanPlace::Summary, None)
                                        } else if first_is_proof {
                                            (PlanPlace::Proof, Some(first.clone()))
                                        } else {
                                            (PlanPlace::Diff, Some(first.clone()))
                                        };
                                        // Navigate the originating window directly to the unopened place;
                                        // PlanReviewView marks it opened only once actually displayed.
                                        s.pending_plan_jump = Some((
                                            origin_for_jump,
                                            dec_for_jump.clone(),
                                            target_place,
                                            target_file,
                                        ));
                                        cx.notify();
                                    });
                                }),
                        ),
                )
                .child(
                    div()
                        .id("confirm-ack-unopened")
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .text_size(theme.type_px(TypeRole::Label))
                        .text_color(theme.ink_primary())
                        .on_click(move |_, _, cx| {
                            store_ack.update(cx, |s, cx| {
                                s.toggle_unopened_acknowledged();
                                cx.notify();
                            });
                        })
                        .child(if arm.unopened_acknowledged {
                            "[x]"
                        } else {
                            "[ ]"
                        })
                        .child("Continue without opening these items (Space)"),
                )
        });

        let operation_inputs_block = crate::views::render_operation_inputs_card(
            &format!("confirm-op-inputs-{}", arm.decision_id),
            "OPERATION INPUTS",
            Some("Authoritative external operation inputs for this decision."),
            &operation_inputs,
            CONFIRMATION_OPERATION_INPUTS_MAX_HEIGHT_PX,
            &theme,
        );

        let destination = self
            .store
            .read(cx)
            .runs
            .iter()
            .find(|run| run.id == arm.run_id)
            .and_then(crate::views::factory_views::run_destination)
            .map(|destination| div().text_color(theme.ink_muted()).child(destination));
        let signature_line = format!(
            "Desktop · {} · Run revision {}",
            daemon_label,
            arm.expected_run_revision
                .map(|rev| rev.to_string())
                .unwrap_or_else(|| "unavailable".into())
        );
        let takes_text =
            arm.grant.is_some() || arm.option.as_str() == "adjust" || arm.next_round.is_some();
        let refusal_row = arm.refusal.clone().map(|words| {
            div()
                .id("confirm-refusal")
                .debug_selector(|| "confirm-refusal".to_string())
                .px(theme.space(Space::Sm))
                .py(theme.space(Space::Xs))
                .rounded(theme.radius(RadiusStep::Xs))
                .bg(theme.tone_danger_bg())
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.tone_danger_fg())
                .child(SharedString::from(words))
        });

        div()
            .id("confirmation-scrim")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(theme.surface_scrim())
            .flex()
            .justify_center()
            .items_start()
            .pt(theme.scaled(SHEET_TOP_INSET_PX))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("confirmation-dialog")
                    .max_h_full()
                    .overflow_y_scroll()
                    .track_focus(&self.dialog_focus)
                    .w(theme.scaled(SHEET_WIDTH_PX))
                    .flex()
                    .flex_col()
                    .rounded_b(theme.radius(RadiusStep::Lg))
                    .bg(theme.surface_overlay())
                    .border_1()
                    .border_color(if dialog_focused {
                        theme.border_focus()
                    } else {
                        theme.border_default()
                    })
                    .shadow(theme.shadow(theme.tokens.shadows.lg))
                    .p(theme.space(Space::Lg))
                    .gap(theme.space(Space::Md))
                    .on_key_down(cx.listener(Self::handle_key_down))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme.type_px(TypeRole::Title3))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "Confirm decision: {} (r/{})",
                                        arm.label.as_deref().unwrap_or(arm.option.as_str()),
                                        arm.run_id.short_id()
                                    ))),
                            )
                            .child(
                                div()
                                    .id("confirm-close-x")
                                    .cursor_pointer()
                                    .text_size(theme.type_px(TypeRole::Body))
                                    .text_color(theme.ink_muted())
                                    .child("×")
                                    .on_click(move |_, _, cx| {
                                        store_cancel.update(cx, |s, cx| {
                                            s.disarm_confirmation();
                                            cx.notify();
                                        });
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .border_t_1()
                            .border_color(theme.border_subtle())
                            .pt(theme.space(Space::Sm))
                            .flex()
                            .flex_col()
                            .gap(theme.space(Space::Xs))
                            .children(destination)
                            .children(round_badge)
                            .children(to_node_row)
                            .child(
                                div()
                                    .text_size(theme.type_px(TypeRole::Body))
                                    .text_color(theme.ink_body())
                                    .child(SharedString::from(arm.consequence.clone())),
                            )
                            .children(next_nodes_row)
                            .children(findings_settled_row)
                            .children(questions_summary_row)
                            .child(
                                div()
                                    .text_size(theme.type_px(TypeRole::Label))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(format!(
                                        "Attached notes: {}",
                                        arm.note_count
                                    ))),
                            )
                            .children(note_routing_block)
                            .children(operation_inputs_block)
                            .children(unopened_rows)
                            .children(unanswered_row)
                            .children(block_notice)
                            .when(takes_text, |col| {
                                // A grant's field needs no caption: the label above it says
                                // whose cap rises and by how much.
                                col.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(theme.space(Space::Xs))
                                        .pt(theme.space(Space::Xs))
                                        .when(arm.grant.is_none(), |field| {
                                            field.child(
                                                div()
                                                    .text_size(theme.type_px(TypeRole::Caption))
                                                    .text_color(theme.ink_muted())
                                                    .child("Adjustment instructions"),
                                            )
                                        })
                                        .child(self.adjustment_input.clone()),
                                )
                            })
                            .children(refusal_row)
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(signature_line)),
                            ),
                    )
                    .child(
                        div()
                            .border_t_1()
                            .border_color(theme.border_subtle())
                            .pt(theme.space(Space::Md))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(if !lock_remaining.is_zero() {
                                        SharedString::from(format!(
                                            "Locked for {CONFIRMATION_ARM_LOCK_MS}ms"
                                        ))
                                    } else {
                                        SharedString::from("Enter alone won’t submit")
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(theme.space(Space::Sm))
                                    .child(
                                        div()
                                            .id("confirm-back-btn")
                                            .cursor_pointer()
                                            .px(theme.space(Space::Md))
                                            .py(theme.space(Space::Xs))
                                            .rounded(theme.radius(RadiusStep::Sm))
                                            .border_1()
                                            .border_color(theme.border_default())
                                            .bg(theme.surface_base())
                                            .hover(|s| s.bg(theme.control_highlight()))
                                            .text_size(theme.type_px(TypeRole::Body))
                                            .text_color(theme.ink_primary())
                                            .child("Back (Esc)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.disarm_confirmation();
                                                    cx.notify();
                                                });
                                                this.restore_previous_focus(window, cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("confirm-sign-btn")
                                            .debug_selector(|| "confirm-sign-btn".into())
                                            .cursor_pointer()
                                            .px(theme.space(Space::Md))
                                            .py(theme.space(Space::Xs))
                                            .rounded(theme.radius(RadiusStep::Sm))
                                            .bg(if can_confirm {
                                                theme.control_primary_bg()
                                            } else {
                                                theme.surface_subtle()
                                            })
                                            .text_size(theme.type_px(TypeRole::Body))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(if can_confirm {
                                                theme.control_primary_ink()
                                            } else {
                                                theme.ink_disabled()
                                            })
                                            .child(if arm.submitting {
                                                SharedString::from("Submitting...")
                                            } else {
                                                SharedString::from(format!(
                                                    "Confirm · {PRIMARY_MOD_LABEL}+Enter"
                                                ))
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                window.focus(&this.dialog_focus, cx);
                                                // best-effort: blocked submissions remain open.
                                                let _ = this.try_submit(true, false, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

fn format_note_destination_line(dest: &NoteDestination) -> String {
    let where_part = dest.part.to_string();
    let passage = match dest.passage {
        Some(p) if p.start == p.end => format!(" L{}", p.start),
        Some(p) => format!(" L{}-L{}", p.start, p.end),
        None => String::new(),
    };
    let target = match (dest.target_kind.as_str(), dest.target_name.as_deref()) {
        ("no_session" | "none", _) => "reaches no active session".to_string(),
        (kind, Some(name)) if !name.is_empty() => format!("{kind} `{name}`"),
        (kind, _) => kind.to_string(),
    };
    format!("{where_part}{passage} -> {target}")
}
