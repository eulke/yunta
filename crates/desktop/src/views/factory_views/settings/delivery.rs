//! The owner chooses a provider under Delivery. Each registered project
//! has its own account confirmation. Neither action submits the configuration draft.

use super::*;
use crate::workspace::delivery::{Action, Step};
use yunta_render::settings_calls::Target;

impl FactoryWorkspaceView {
    pub(super) fn delivery_controls(
        &self,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let store = self.store.read(cx);
        let target = store.delivery_target()?;
        let name = match target {
            Target::Owner(_) => {
                let query = self.settings.query(cx);
                if self.settings.section != "Delivery"
                    && (query.is_empty() || !"pull requests provider delivery".contains(&query))
                {
                    return None;
                }
                owners::label(store.owners.current()?)
            }
            Target::Project { name, .. } => name,
        };
        let panel = &store.owners.delivery;
        let at = panel.generation;
        let on = |action| {
            cx.listener(move |view, _, _, cx| {
                view.connection
                    .update(cx, |conn, cx| conn.delivery_action(at, action, cx));
            })
        };
        let button = |id: &str, label: &str, action| small_btn(id, label, true, t, on(action));
        let mut actions = row(t);
        let mut body = col(t).gap(t.space(Space::Xs));
        match &panel.step {
            Step::Closed => {
                return Some(actions.child(button(
                    "settings-delivery",
                    "Pull requests…",
                    Action::Open,
                )))
            }
            Step::Loading => {
                actions = actions.child(hint("Loading pull requests…", t));
            }
            Step::Saving => return Some(actions.child(hint("Saving pull request settings…", t))),
            Step::Failed(error) => {
                actions = actions
                    .child(hint(error.clone(), t).text_color(t.tone_warning_fg()))
                    .child(button("settings-delivery-reload", "Reload", Action::Open));
            }
            Step::Saved => {
                actions = actions
                    .child(hint(format!("Pull request settings saved for {name}."), t))
                    .child(button("settings-delivery", "View settings", Action::Open));
            }
            Step::Review { details, selected } => {
                let summary = details.summary.join("\n");
                body = body.child(
                    div()
                        .id("settings-delivery-summary")
                        .role(gpui::Role::Group)
                        .aria_label(summary.clone())
                        .child(summary),
                );
                if !details.impact.is_empty() {
                    let impact = details.impact.join("\n");
                    body = body.child(
                        div()
                            .id("settings-delivery-impact")
                            .role(gpui::Role::Group)
                            .aria_label(impact.clone())
                            .max_h(t.scaled(54.))
                            .overflow_y_scroll()
                            .child(hint(impact, t)),
                    );
                }
                if let Some(option) = selected.and_then(|i| details.options.get(i)) {
                    let review = format!("{name} · {}. {}", option.title, option.consequence);
                    return Some(
                        body.child(
                            div()
                                .id("settings-delivery-review")
                                .role(gpui::Role::Group)
                                .aria_label(review.clone())
                                .child(review),
                        )
                        .child(
                            row(t)
                                .child(button("settings-delivery-cancel", "Cancel", Action::Cancel))
                                .child(primary_btn(
                                    "settings-delivery-confirm",
                                    option.confirm,
                                    true,
                                    t,
                                    on(Action::Confirm),
                                )),
                        ),
                    );
                }
                if !details.options.is_empty() {
                    let options = details.options.iter().enumerate().map(|(i, option)| {
                        button(
                            &format!("settings-delivery-option-{i}"),
                            &option.title,
                            Action::Select(i),
                        )
                    });
                    body = body.child(
                        div()
                            .id("settings-delivery-options")
                            .max_h(t.scaled(92.))
                            .overflow_y_scroll()
                            .child(row(t).children(options)),
                    );
                }
            }
        }
        Some(body.child(actions.child(button("settings-delivery-close", "Close", Action::Close))))
    }
}
