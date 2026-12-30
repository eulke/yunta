//! A delivery reply only updates the review that issues its request.
//! Changing the daemon, target or access closes that review.

use super::*;
use crate::workspace::delivery::{Action, Step};
use yunta_render::delivery_settings::Delivery;
use yunta_render::settings_calls::{acknowledged, SettingsCall};

impl DaemonConnection {
    pub(crate) fn delivery_action(&self, generation: u64, action: Action, cx: &mut Context<Self>) {
        let Some((target, call, ticket)) = self.store.update(cx, |s, cx| {
            let target = s.delivery_target()?;
            let panel = &mut s.owners.delivery;
            if panel.generation != generation {
                return None;
            }
            cx.notify();
            let call = panel.act(&target, action)?;
            Some((target, call, panel.generation))
        }) else {
            return;
        };
        let epoch = self.epoch.load(Ordering::Acquire);
        let request = self.ask::<serde_json::Value, _>(call.method(), call.params());
        cx.spawn(async move |entity, cx| {
            let answer = request.await;
            // best-effort: closing the last window drops the connection.
            let _ = entity.update(cx, |conn, cx| {
                if epoch != conn.epoch.load(Ordering::Acquire) {
                    return;
                }
                conn.store.update(cx, |s, cx| {
                    if s.owners.delivery.generation != ticket {
                        return;
                    }
                    cx.notify();
                    if s.delivery_target().as_ref() != Some(&target) {
                        s.owners.delivery.close();
                        return;
                    }
                    let result = match call {
                        SettingsCall::Delivery { .. } => {
                            Delivery::read(&target, answer).map(|details| Step::Review {
                                details,
                                selected: None,
                            })
                        }
                        SettingsCall::Choose { .. } => acknowledged(answer).map(|()| Step::Saved),
                        _ => return,
                    };
                    s.owners.delivery.step =
                        result.unwrap_or_else(|err| Step::Failed(present_protocol_inline(&err)));
                });
            });
        })
        .detach();
    }
}
