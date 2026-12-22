//! Inbox and run history use the same targets as the tray. The selected row
//! follows its decision ID across reordered snapshots. Reading a row never resolves it.

use gpui::{div, prelude::*, App, ClipboardItem, Entity, ScrollHandle, SharedString};
use surco_tokens::{RadiusStep, Space};
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_protocol::methods::Method;
use yunta_protocol::views::RunView;

use super::factory_views::{primary_btn, run_destination, small_btn};
use crate::actions::PRIMARY_MOD_LABEL;
use crate::connection::DaemonConnection;
use crate::inbox::{attempt_summary, stop_summary, InboxTarget, ReceiptCheck};
use crate::theme::DesktopTheme;
use crate::workspace::{short_decision_id, DesktopStore, FactorySection, StatusNotice};

fn practice(store: &Entity<DesktopStore>, theme: &DesktopTheme) -> gpui::Div {
    div().flex().flex_col().gap(theme.space(Space::Sm))
        .child("Practice locally · No provider required")
        .child(div().text_color(theme.ink_muted()).child("In a local terminal, preview a disposable Git project. Confirm its destination in the second command. Use the same local daemon and refresh Inbox to review the README check."))
        .child(div().flex().flex_wrap().gap(theme.space(Space::Sm)).children(
            ["yunta practice --dry-run","yunta practice"].into_iter().map(|command| {
                let store = store.clone();
                small_btn(command,&format!("Copy  {command}"),true,theme,move |_,_,cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(command.into()));
                    store.update(cx,|s,cx| {
                        s.status_notice = Some(StatusNotice{message:format!("Copied {command}"),is_error:false});
                        cx.notify();
                    });
                })
            })
        ))
}

pub fn render(
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    scroll: &ScrollHandle,
    cx: &App,
) -> gpui::AnyElement {
    let s = store.read(cx);
    let t = &s.theme;
    let count = s.pending_decision_count();
    let targets = s.inbox_targets();
    let selected = s
        .inbox
        .selection
        .as_ref()
        .filter(|key| targets.contains(key))
        .or(targets.first());
    let stopped = s
        .runs
        .iter()
        .filter(|run| run.status == RunStatus::Stopped)
        .count();
    let heading = if !s.online() {
        s.inbox.last_sync.map_or_else(
            || "Waiting for the daemon".to_string(),
            |time| {
                format!(
                    "Last known · {count} pending · Refreshed {}s ago",
                    time.elapsed().as_secs()
                )
            },
        )
    } else if count > 0 {
        format!("Needs you · {count}")
    } else if stopped > 0 {
        format!("Nothing needs your action · {stopped} stopped")
    } else {
        "Nothing needs your action".to_string()
    };
    let local = !s.active_daemon.is_remote && !s.active_daemon.is_preview && cfg!(unix);
    let has_workspaces = !s.workspace_picker.items.is_empty() || s.workspace_picker.can_manage;
    let access = s.connected_role.map_or_else(
        || "Checking access".into(),
        |role| {
            let permission = if !s.workspace_picker.items.is_empty() {
                "All accessible projects"
            } else if s.can_answer() {
                "Review and answer"
            } else if s.is_read_only() {
                "Read only"
            } else {
                "Run workflows · Decisions need an approver"
            };
            format!("{} · {permission}", crate::workspace::role_label(role))
        },
    );
    let mut header = div()
        .flex()
        .flex_col()
        .gap(t.space(Space::Sm))
        .flex_shrink_0()
        .child(
            div()
                .flex()
                .flex_wrap()
                .justify_between()
                .items_center()
                .gap(t.space(Space::Sm))
                .child(
                    div()
                        .text_size(t.scaled(19.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(heading),
                )
                .child(div().text_color(t.ink_muted()).child(access)),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(t.space(Space::Sm))
                .when(s.can_open_start_form(), |row| {
                    let store = store.clone();
                    let connection = connection.clone();
                    row.child(primary_btn(
                        "inbox-new-run",
                        if s.start_correction.is_some() {
                            "Continue correction"
                        } else {
                            "New run"
                        },
                        s.online(),
                        t,
                        move |_, _, cx| {
                            store.update(cx, |s, cx| {
                                s.open_factory_tab(FactorySection::StartRun);
                                cx.notify();
                            });
                            connection.update(cx, |c, cx| {
                                c.hydrate_factory_section(FactorySection::StartRun, cx)
                            });
                        },
                    ))
                })
                .when(has_workspaces, |row| {
                    let store = store.clone();
                    let connection = connection.clone();
                    row.child(small_btn(
                        "inbox-workspaces",
                        "Workspaces",
                        s.online(),
                        t,
                        move |_, _, cx| {
                            store.update(cx, |s, cx| {
                                s.open_factory_tab(FactorySection::Workspaces);
                                cx.notify();
                            });
                            connection.update(cx, |c, cx| {
                                c.hydrate_factory_section(FactorySection::Workspaces, cx)
                            });
                        },
                    ))
                })
                .when(local, |row| {
                    let project = store.clone();
                    let practice = store.clone();
                    row.when(!targets.is_empty(), |row| {
                        row.child(small_btn(
                            "inbox-practice",
                            "Practice locally",
                            true,
                            t,
                            move |_, _, cx| {
                                practice.update(cx, |s, cx| {
                                    s.inbox.practice_open = !s.inbox.practice_open;
                                    cx.notify();
                                });
                            },
                        ))
                    })
                    .child(small_btn(
                        "inbox-add-project",
                        "Connect repository",
                        true,
                        t,
                        move |_, _, cx| {
                            project.update(cx, |s, cx| {
                                s.needs_project_picker = true;
                                cx.notify();
                            });
                        },
                    ))
                })
                .child(small_btn(
                    "inbox-join",
                    if local { "Join a team" } else { "Connection" },
                    true,
                    t,
                    {
                        let store = store.clone();
                        move |_, _, cx| {
                            store.update(cx, |s, cx| {
                                s.daemon_popover_open = true;
                                cx.notify();
                            })
                        }
                    },
                ))
                .child(small_btn("inbox-refresh", "Refresh", true, t, {
                    let connection = connection.clone();
                    move |_, _, cx| connection.update(cx, |c, cx| c.refresh_all(cx))
                })),
        );
    if local && (targets.is_empty() || s.inbox.practice_open) {
        header = header.child(practice(store, t));
    }
    if s.inbox.alert_error {
        header = header.child(
            div()
                .text_color(t.tone_warning_fg())
                .child("Desktop alerts unavailable. You can still review every item here."),
        );
    }
    if !targets.is_empty() {
        header = header.child(div().text_color(t.ink_muted()).child(format!(
            "↑ ↓  Select     Enter  Open     {PRIMARY_MOD_LABEL}+Shift+V  Verify receipt"
        )));
    }
    let mut rows = div()
        .id("inbox-scroll")
        .track_scroll(scroll)
        .overflow_y_scroll()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(t.space(Space::Sm));
    for (index, target) in targets.iter().enumerate() {
        let Some(run) = s.runs.iter().find(|run| run.id == *target.run()) else {
            continue;
        };
        let mut meta = vec![];
        if let Some(destination) = run_destination(run) {
            meta.push(destination);
        }
        if let Some(original) = &run.corrects {
            meta.push(format!("Corrects r/{}", original.short_id()));
        }
        meta.push(run.workflow.clone());
        meta.push(format!("r/{}", run.id.short_id()));
        let label = match target {
            InboxTarget::Decision(_, id) => {
                let Some(summary) = s
                    .open_decisions
                    .get(&run.id)
                    .and_then(|list| list.iter().find(|d| d.id == *id))
                else {
                    continue;
                };
                meta.push(format!("{} · d/{}", summary.node, short_decision_id(id)));
                if let Some(deadline) = summary.expires_at {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis();
                    let left = i128::from(deadline.as_millis()) - now as i128;
                    meta.push(if left > 0 {
                        format!("Due in {} min", (left + 59999) / 60000)
                    } else {
                        "Deadline reached".into()
                    });
                }
                if summary.kind == DecisionKind::Failure {
                    run.failures
                        .iter()
                        .rev()
                        .find(|f| f.node == summary.node)
                        .map(attempt_summary)
                        .unwrap_or_else(|| "Check failed · Details unavailable".into())
                } else {
                    s.loaded_decisions
                        .get(id)
                        .map(|d| d.question.clone())
                        .unwrap_or_else(|| {
                            run.request
                                .clone()
                                .unwrap_or_else(|| format!("Decision at {}", summary.node))
                        })
                }
            }
            InboxTarget::Run(_) => {
                meta.push(run.status.as_str().to_string());
                if run.status == RunStatus::Stopped {
                    stop_summary(run.stop_reason.as_ref())
                } else if let Some(failure) = run
                    .failures
                    .last()
                    .filter(|_| run.status == RunStatus::Running)
                {
                    format!("In progress · {}", attempt_summary(failure))
                } else {
                    run.request.clone().unwrap_or_else(|| run.workflow.clone())
                }
            }
        };
        let open = target.clone();
        let store_open = store.clone();
        let conn = connection.clone();
        let active = selected == Some(target);
        let mut row = div()
            .id(SharedString::from(match target {
                InboxTarget::Run(run) => format!("inbox-run-{run}"),
                InboxTarget::Decision(run, id) => format!("inbox-decision-{run}-{id}"),
            }))
            .flex_shrink_0()
            .cursor_pointer()
            .p(t.space(Space::Md))
            .rounded(t.radius(RadiusStep::Sm))
            .border_1()
            .border_color(if active {
                t.control_selected_border()
            } else {
                t.border_subtle()
            })
            .bg(if active {
                t.control_selected()
            } else {
                t.surface_raised()
            })
            .hover(|style| style.bg(t.control_highlight()))
            .flex()
            .flex_col()
            .gap(t.space(Space::Xs))
            .on_click(move |_, _, cx| {
                store_open.update(cx, |s, cx| {
                    s.open_case(&open);
                    cx.notify();
                });
                conn.update(cx, |c, cx| c.sync_active_session_data(cx));
            })
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap(t.space(Space::Sm))
                    .child(
                        div()
                            .text_size(t.scaled(14.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(t.ink_primary())
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(if index < count {
                                t.tone_warning_fg()
                            } else {
                                t.ink_muted()
                            })
                            .child(if index < count {
                                "Needs you  ›"
                            } else if matches!(target, InboxTarget::Decision(..))
                                || (run.status == RunStatus::Stopped && !s.can_control_run(&run.id))
                            {
                                "View only  ›"
                            } else {
                                "Open  ›"
                            }),
                    ),
            )
            .child(div().text_color(t.ink_muted()).child(meta.join(" · ")));
        if run.receipt.is_some() {
            row = row.child(receipt(run, s, connection));
        }
        rows = rows.child(row);
    }
    div()
        .flex()
        .flex_1()
        .min_h_0()
        .flex_col()
        .p(t.space(Space::Lg))
        .gap(t.space(Space::Md))
        .text_size(t.scaled(12.5))
        .child(header)
        .child(rows)
        .into_any_element()
}

pub fn receipt(
    run: &RunView,
    s: &DesktopStore,
    connection: &Entity<DaemonConnection>,
) -> gpui::Div {
    let t = &s.theme;
    let (label, enable) = match s.inbox.check(run) {
        Some(ReceiptCheck::Verified) => ("Receipt verified".to_owned(), false),
        Some(ReceiptCheck::Checking) => ("Checking receipt…".to_owned(), false),
        Some(ReceiptCheck::Failed(reason)) => (format!("Verification failed · {reason}"), true),
        None => ("Receipt ready · Unverified".to_owned(), true),
    };
    let conn = connection.clone();
    let id = run.id.clone();
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(t.space(Space::Sm))
        .child(label)
        .when(enable, |row| {
            row.child(small_btn(
                &format!("verify-{id}"),
                "Verify receipt",
                s.online()
                    && !s.active_daemon.is_preview
                    && s.connected_role
                        .is_some_and(|role| role.can_invoke(Method::RunVerify)),
                t,
                move |_, _, cx| {
                    cx.stop_propagation();
                    conn.update(cx, |c, cx| c.verify_receipt(id.clone(), cx));
                },
            ))
        })
}
