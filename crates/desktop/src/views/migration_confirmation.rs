//! The sheet that asks before migrations are applied, over the window they were armed from.
//!
//! Strictly gates submission on:
//! 1. Active focus inside the exact modal dialog matching `arm.source_window`
//!    (focus on a blank toolbar or parent window never submits).
//! 2. Non-repeat key event (`!event.is_held`).
//! 3. `>= 400 ms` arm lock elapsed.
//! 4. Matching `active_daemon` (a daemon switch disarms).
//!
//! Plain `Enter` is never bound to confirm: only explicit click or `Cmd+Enter`.

use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, Context, Entity, FocusHandle, Focusable, KeyDownEvent, MouseButton, Render,
    SharedString, Window,
};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_protocol::views::MigrationSeverity;

use crate::actions::PRIMARY_MOD_LABEL;
use crate::connection::DaemonConnection;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::workspace::{
    format_migration_domain, format_migration_risk, ArmedMigrationConfirmation,
    ConfirmationBlockReason, DesktopStore, WindowOrigin, CONFIRMATION_ARM_LOCK_MS,
};

/// Wide enough for a line of SQL or configuration of eighty letters (`600px`).
const SHEET_WIDTH_PX: f32 = 600.0;

/// Caps per-item preview lines so backup paths and action buttons stay visible.
const MAX_PREVIEW_LINES: usize = 32;

/// Top inset matching the unified titlebar height (`38px`, scaled with active UI zoom).
const SHEET_TOP_INSET_PX: f32 = 38.0;

/// The sheet of one window.
pub struct MigrationConfirmationSheet {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    origin: WindowOrigin,
    dialog_focus: FocusHandle,
    previous_focus: Option<FocusHandle>,
    was_open: bool,
    lock_timer_armed_at: Option<Instant>,
    last_block_reason: Option<ConfirmationBlockReason>,
    _lock_timer_task: Option<gpui::Task<()>>,
}

impl Focusable for MigrationConfirmationSheet {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.dialog_focus.clone()
    }
}

impl MigrationConfirmationSheet {
    /// Creates a sheet bound strictly to `origin`.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        origin: WindowOrigin,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&store, |this, _, cx| {
            if this.arm(cx).is_none() {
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
            lock_timer_armed_at: None,
            last_block_reason: None,
            _lock_timer_task: None,
        }
    }

    /// What this window asks to confirm.
    fn arm<'a>(&self, cx: &'a gpui::App) -> Option<&'a ArmedMigrationConfirmation> {
        let armed = self.store.read(cx).armed_migration_confirmation.as_ref();
        armed.filter(|arm| arm.source_window == self.origin)
    }

    /// Saves the prior window focus handle and focuses this window's confirmation dialog.
    pub fn focus_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_focus(window, cx);
        window.focus(&self.dialog_focus, cx);
    }

    fn remember_focus(&mut self, window: &Window, cx: &gpui::App) {
        if !self.dialog_focus.is_focused(window) {
            if let Some(prev) = window.focused(cx) {
                self.previous_focus = Some(prev);
            }
        }
    }

    fn restore_previous_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prev) = self.previous_focus.take() {
            window.focus(&prev, cx);
        }
    }

    /// Applies the armed migrations, when no gate holds them back.
    pub fn try_submit(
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
            self.disarm(window, cx);
            cx.stop_propagation();
            return;
        }
        // Plain Enter NEVER confirms; only Cmd/Ctrl+Enter with dialog focus & non-repeat.
        if ks.modifiers.secondary(cx) && ks.key == "enter" {
            let dialog_focused = self.dialog_focus.is_focused(window);
            // best-effort: blocked submissions remain open with their visual gate indicator.
            let _ = self.try_submit(dialog_focused, event.is_held, cx);
            cx.stop_propagation();
        }
    }

    fn disarm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.arm(cx).is_some() {
            self.store.update(cx, |s, cx| {
                s.disarm_migration_confirmation();
                cx.notify();
            });
        }
        self.restore_previous_focus(window, cx);
    }

    fn render_sheet(
        &mut self,
        arm: ArmedMigrationConfirmation,
        theme: DesktopTheme,
        daemon_label: String,
        is_admin: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if !self.was_open {
            self.remember_focus(window, cx);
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

        let dialog_focused = self.dialog_focus.is_focused(window);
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
                .take(MAX_PREVIEW_LINES)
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
                                                this.disarm(window, cx);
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
                                                let _ = this.try_submit(true, false, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for MigrationConfirmationSheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(arm) = self.arm(cx).cloned() else {
            if std::mem::take(&mut self.was_open) {
                self.restore_previous_focus(window, cx);
            }
            return div().into_any_element();
        };
        let (theme, daemon_label, is_admin) = {
            let s = self.store.read(cx);
            (s.theme, s.active_daemon.label.clone(), s.is_admin())
        };
        self.render_sheet(arm, theme, daemon_label, is_admin, window, cx)
    }
}
