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

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, Context, Entity, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    Render, SharedString, Window,
};

use crate::actions::PRIMARY_MOD_LABEL;
use crate::connection::DaemonConnection;
use crate::theme::mono_font_family;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{
    ConfirmationBlockReason, DesktopStore, OperationalState, PlanPlace, WindowOrigin,
    CONFIRMATION_ARM_LOCK_MS,
};

/// Confirmation sheet width in logical pixels (`520px`).
const SHEET_WIDTH_PX: f32 = 520.0;

/// GPUI entity rendering the Layer 2 confirmation modal scoped strictly to `origin`.
pub struct ConfirmationSheet {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    origin: WindowOrigin,
    dialog_focus: FocusHandle,
    adjustment_input: Entity<TextInput>,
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
            TextInput::new(
                "Optional adjustment note for the next revision...",
                true,
                initial_theme,
                cx,
            )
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
            let (theme, arm_at) = {
                let s = store.read(cx);
                let at = s
                    .armed_confirmation
                    .as_ref()
                    .filter(|a| a.source_window == this.origin)
                    .map(|a| a.armed_at);
                (s.theme, at)
            };
            this.adjustment_input.update(cx, |inp, cx| {
                inp.set_theme(theme);
                if arm_at.is_none() && !inp.text().is_empty() {
                    inp.clear(cx);
                }
            });
            if arm_at.is_none() {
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
            adjustment_input,
            lock_timer_armed_at: None,
            last_block_reason: None,
            _lock_timer_task: None,
        }
    }

    /// Focuses this window's confirmation dialog once armed.
    pub fn focus_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.dialog_focus, cx);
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
        let text = if arm.adjustment_text.trim().is_empty() {
            None
        } else {
            Some(arm.adjustment_text.clone())
        };

        self.connection.update(cx, |conn, cx| {
            conn.resolve_decision(arm.run_id, arm.decision_id, arm.option, text, answers, cx);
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
                if s.armed_confirmation
                    .as_ref()
                    .is_some_and(|a| a.source_window == self.origin)
                {
                    s.disarm_confirmation();
                    cx.notify();
                }
            });
            cx.stop_propagation();
            return;
        }
        let primary = if cfg!(target_os = "macos") {
            ks.modifiers.platform
        } else {
            ks.modifiers.control
        };
        // Plain Enter NEVER confirms; only Cmd/Ctrl+Enter with dialog focus & non-repeat.
        if primary && ks.key == "enter" {
            let dialog_focused = self.is_dialog_focused(window, cx);
            // best-effort: blocked submissions remain open with their visual gate indicator.
            let _ = self.try_submit(dialog_focused, event.is_held, cx);
            cx.stop_propagation();
        }
    }
}

impl Render for ConfirmationSheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (theme, arm_opt, daemon_label, is_readonly, dec_open, unanswered_req, proof_files) = {
            let s = self.store.read(cx);
            let arm = s.armed_confirmation.clone();
            let (dec_open, unanswered, proofs) = arm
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
                    (open, req, pfiles)
                })
                .unwrap_or((true, Vec::new(), std::collections::BTreeSet::new()));
            (
                s.theme,
                arm,
                s.active_daemon.label.clone(),
                matches!(s.operational_state, OperationalState::ReadOnly(_)),
                dec_open,
                unanswered,
                proofs,
            )
        };
        let Some(arm) = arm_opt.filter(|a| a.source_window == self.origin) else {
            return div().into_any_element();
        };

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
        let unanswered_row = (!unanswered_req.is_empty()).then(|| {
            let req_list = unanswered_req.join(", ");
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .py(px(6.0))
                .child(
                    div()
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!(
                            "Required questions unanswered: {req_list}"
                        ))),
                )
                .child(
                    div()
                        .id("confirm-jump-questions")
                        .cursor_pointer()
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.tone_accent_fg())
                        .child("Answer now ->")
                        .on_click(move |_, _, cx| {
                            store_q_jump.update(cx, |s, cx| {
                                s.disarm_confirmation();
                                s.pending_plan_jump =
                                    Some((origin_for_jump, PlanPlace::Questions, None));
                                cx.notify();
                            });
                        }),
                )
        });
        let block_notice = self.last_block_reason.map(|reason| {
            div()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                .bg(theme.tone_danger_bg())
                .text_size(theme.scaled(11.5))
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
                .gap(px(6.0))
                .py(px(6.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(theme.scaled(12.0))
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
                                .text_size(theme.scaled(12.0))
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
                                        s.pending_plan_jump =
                                            Some((origin_for_jump, target_place, target_file));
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
                        .gap(px(6.0))
                        .text_size(theme.scaled(12.0))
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
                        .child("Acknowledge signing with unopened places"),
                )
        });

        let signature_line = format!(
            "Signed via desktop | {} | rev {}",
            daemon_label, arm.review_rev
        );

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
            .pt(px(38.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("confirmation-dialog")
                    .track_focus(&self.dialog_focus)
                    .w(px(SHEET_WIDTH_PX))
                    .flex()
                    .flex_col()
                    .rounded_b(theme.radius(surco_tokens::RadiusStep::Lg))
                    .bg(theme.surface_overlay())
                    .border_1()
                    .border_color(if dialog_focused {
                        theme.border_focus()
                    } else {
                        theme.border_default()
                    })
                    .shadow(theme.shadow(theme.tokens.shadows.lg))
                    .p(px(16.0))
                    .gap(px(10.0))
                    .on_key_down(cx.listener(Self::handle_key_down))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme.scaled(14.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "Confirm decision: {} (r/{})",
                                        arm.option,
                                        arm.run_id.short_id()
                                    ))),
                            )
                            .child(
                                div()
                                    .id("confirm-close-x")
                                    .cursor_pointer()
                                    .text_size(theme.scaled(13.0))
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
                            .pt(px(8.0))
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(theme.scaled(12.5))
                                    .text_color(theme.ink_body())
                                    .child(SharedString::from(arm.consequence.clone())),
                            )
                            .child(
                                div()
                                    .text_size(theme.scaled(12.0))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(format!(
                                        "Attached notes: {}",
                                        arm.note_count
                                    ))),
                            )
                            .children(unopened_rows)
                            .children(unanswered_row)
                            .children(block_notice)
                            .when(arm.option.as_str() == "adjust", |col| {
                                col.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.0))
                                        .pt(px(4.0))
                                        .child(
                                            div()
                                                .text_size(theme.scaled(11.5))
                                                .text_color(theme.ink_muted())
                                                .child("Adjustment instructions"),
                                        )
                                        .child(self.adjustment_input.clone()),
                                )
                            })
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.scaled(11.5))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(signature_line)),
                            ),
                    )
                    .child(
                        div()
                            .border_t_1()
                            .border_color(theme.border_subtle())
                            .pt(px(10.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme.scaled(11.0))
                                    .text_color(theme.ink_muted())
                                    .child(if !lock_remaining.is_zero() {
                                        SharedString::from("Safety lock active (400ms)...")
                                    } else {
                                        SharedString::from(format!(
                                            "Enter never submits; use Confirm or {PRIMARY_MOD_LABEL}+Enter"
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("confirm-back-btn")
                                            .cursor_pointer()
                                            .px(px(10.0))
                                            .py(px(5.0))
                                            .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                                            .border_1()
                                            .border_color(theme.border_default())
                                            .bg(theme.surface_base())
                                            .hover(|s| s.bg(theme.control_highlight()))
                                            .text_size(theme.scaled(12.5))
                                            .text_color(theme.ink_primary())
                                            .child("Back (Esc)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.disarm_confirmation();
                                                    cx.notify();
                                                });
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("confirm-sign-btn")
                                            .cursor_pointer()
                                            .px(px(12.0))
                                            .py(px(5.0))
                                            .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                                            .bg(if can_confirm {
                                                theme.control_primary_bg()
                                            } else {
                                                theme.surface_subtle()
                                            })
                                            .text_size(theme.scaled(12.5))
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
                                                    "Confirm & Sign ({PRIMARY_MOD_LABEL}+Enter)"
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
