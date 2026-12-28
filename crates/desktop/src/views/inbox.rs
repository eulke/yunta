//! The same ordered cases drive keyboard selection and the two columns.
//! A link opens the run's window at the decision, and at the evidence it names. Only that window
//! records a visit, so seeing a summary here never acknowledges evidence.

use std::collections::BTreeMap;

use gpui::{
    div, prelude::*, relative, App, ClipboardItem, Div, Entity, FontWeight, Hsla, ScrollAnchor,
    ScrollHandle, SharedString, Stateful, Window,
};
use surco_tokens::Space;
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::id::RunId;
use yunta_protocol::methods::Method;
use yunta_protocol::usage::LimitReachedView;
use yunta_protocol::views::{DecisionSummaryView, DecisionView, PartDiffState, RunView};
use yunta_render::views::checks_failed;

use super::components::{badge, heading, plural, run_identity, stage_name, stages, Icon};
use super::factory_views::{run_destination, small_btn};
use super::usage_meter::{beside_its_meter, measured, LimitBar, MeterSize};
use crate::connection::DaemonConnection;
use crate::inbox::{
    attempt_summary, limit_summary, stop_summary, Case, Group, InboxTarget, ReceiptCheck,
};
use crate::theme::DesktopTheme;
use crate::workspace::{role_label, short_decision_id, DesktopStore, FactorySection, StatusNotice};

/// Enough of a request to tell it from another, with its question and its actions still in sight.
const TITLE_ROWS: usize = 3;

/// The bar of a limit is read beside its sentence, so it is no wider than one.
const LIMIT_BAR_WIDTH: f32 = 260.;

#[derive(Default)]
pub(crate) struct InboxScroll {
    handle: ScrollHandle,
    anchors: BTreeMap<InboxTarget, ScrollAnchor>,
}

impl InboxScroll {
    pub(crate) fn reveal(&self, target: &InboxTarget, window: &mut Window, cx: &mut App) {
        if let Some(anchor) = self.anchors.get(target) {
            anchor.scroll_to(window, cx);
        }
    }
}

struct Desk<'a> {
    store: &'a Entity<DesktopStore>,
    connection: &'a Entity<DaemonConnection>,
    state: &'a DesktopStore,
    theme: &'a DesktopTheme,
    compact: bool,
}

/// A line of the featured review that leads to one thing the decision is about.
struct Detail {
    id: &'static str,
    icon: Icon,
    title: String,
    description: String,
    /// The evidence it opens, by the name the daemon marks it opened with. `None` for the decision
    /// itself.
    place: Option<String>,
}

fn first_changed_file(decision: &DecisionView) -> Option<String> {
    let path = decision.diff_files.keys().next()?;
    Some(format!("file:{path}"))
}

/// The questions no answer can go without. What a person wrote and did not send answers none.
fn required_questions(decision: &DecisionView) -> Vec<&str> {
    let asked = decision.questions.iter().flat_map(|held| &held.questions);
    asked
        .filter(|question| question.required && question.assumes.is_none())
        .map(|question| question.text.as_str())
        .collect()
}

fn deadline(summary: &DecisionSummaryView) -> Option<String> {
    let deadline = summary.expires_at?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let left = i128::from(deadline.as_millis()) - now as i128;
    Some(if left > 0 {
        format!("Due in {} min", (left + 59999) / 60000)
    } else {
        "Deadline reached".into()
    })
}

fn context(run: &RunView) -> String {
    let (key, _) = run_identity(run);
    let destination = run_destination(run).unwrap_or_else(|| run.workflow.clone());
    let mut text = format!("{destination}  /  {key}");
    if let Some(follows) = &run.follows {
        text.push_str(&format!("  ·  Follows r/{}", follows.run.short_id()));
    }
    text
}

fn column(t: &DesktopTheme, gap: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .flex_shrink_0()
        .gap(t.scaled(gap))
}

impl Desk<'_> {
    fn link(&self, id: &'static str, label: &'static str) -> Stateful<Div> {
        let t = self.theme;
        div()
            .id(id)
            .role(gpui::Role::Button)
            .debug_selector(|| id.to_owned())
            .cursor_pointer()
            .text_color(t.tone_accent_fg())
            .text_size(t.scaled(12.))
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .hover(|s| s.underline())
            .child(label)
            .child(Icon::Arrow.draw(t, 14., t.tone_accent_fg()))
    }

    fn open_section(
        &self,
        section: FactorySection,
    ) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
        let store = self.store.clone();
        let conn = self.connection.clone();
        move |_, _, cx| {
            store.update(cx, |s, cx| {
                if section == FactorySection::Runs {
                    s.work_status_filter = None;
                }
                s.open_factory_tab(section);
                cx.notify();
            });
            conn.update(cx, |c, cx| c.hydrate_factory_section(section, cx));
        }
    }

    fn open(
        &self,
        target: &InboxTarget,
        place: Option<String>,
    ) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
        let store = self.store.clone();
        let conn = self.connection.clone();
        let target = target.clone();
        move |_, _, cx| {
            cx.stop_propagation();
            store.update(cx, |s, cx| {
                s.open_case_at(&target, place.clone());
                cx.notify();
            });
            conn.update(cx, |c, cx| c.sync_active_session_data(cx));
        }
    }

    fn header(&self, compact: bool) -> Div {
        let s = self.state;
        let t = self.theme;
        let count = s.pending_decision_count();
        let status = if !s.online() {
            s.inbox.last_sync.map_or_else(
                || "Waiting for the daemon".to_owned(),
                |sync| {
                    format!(
                        "Last known · {count} pending · Refreshed {}s ago",
                        sync.elapsed().as_secs()
                    )
                },
            )
        } else {
            match count {
                0 if s.runs.is_empty() => "Start a workflow or connect a project.".into(),
                0 => "Nothing needs your action.".into(),
                1 => "One item needs your attention.".into(),
                n => format!("{n} items need your attention."),
            }
        };
        let store = self.store.clone();
        let role = s.connected_role.map(role_label).unwrap_or("Connection");
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(t.scaled(8.))
            .child(
                column(t, 4.)
                    .flex_1()
                    .child(
                        heading("Inbox", if compact { 28. } else { 36. }, t)
                            .font_weight(FontWeight::BOLD),
                    )
                    .child(div().text_color(t.ink_body()).child(status)),
            )
            .child(
                div()
                    .id("inbox-access")
                    .role(gpui::Role::Button)
                    .aria_label("Connection and project access")
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(t.scaled(6.))
                    .text_size(t.scaled(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .rounded(t.scaled(6.))
                    .border_1()
                    .border_color(t.border_default())
                    .px(t.scaled(12.))
                    .h(t.scaled(32.))
                    .hover(|st| st.bg(t.control_highlight()))
                    .child(div().size(t.scaled(7.)).rounded_full().bg(
                        if s.online() && !s.is_read_only() {
                            t.tone_success_fg()
                        } else {
                            t.tone_warning_fg()
                        },
                    ))
                    .child(if s.online() { role } else { "Offline" })
                    .on_click(move |_, _, cx| {
                        store.update(cx, |s, cx| {
                            s.daemon_popover_open = true;
                            cx.notify();
                        })
                    }),
            )
    }

    fn help(&self, empty: bool) -> Div {
        let s = self.state;
        let t = self.theme;
        let store = self.store.clone();
        let local = cfg!(unix) && !s.active_daemon.is_remote && !s.active_daemon.is_preview;
        let description = if local {
            "Practice here or connect a project."
        } else if s.active_daemon.is_preview {
            "Explore a review or connect a team server."
        } else {
            "Check your access and choose a project."
        };
        let mut help = column(t, if empty { 13. } else { 6. })
            .py(t.scaled(if empty { 0. } else { 12. }))
            .child(
                heading(
                    if empty {
                        "Getting started"
                    } else {
                        "New to Yunta?"
                    },
                    if empty { 19. } else { 13. },
                    t,
                )
                .text_color(t.ink_body()),
            )
            .when(!empty, |col| {
                col.child(div().text_color(t.ink_body()).child(description))
            });
        if !empty {
            help = help.child(
                self.link(
                    "inbox-practice",
                    if s.inbox.practice_open {
                        "Hide getting started"
                    } else {
                        "Getting started"
                    },
                )
                .on_click(move |_, _, cx| {
                    store.update(cx, |s, cx| {
                        s.inbox.practice_open = !s.inbox.practice_open;
                        cx.notify();
                    })
                }),
            );
        }
        if !empty && !s.inbox.practice_open {
            return help;
        }
        if local {
            help = help.child(
                setup_path(
                    t,
                    Icon::Workflow,
                    "Practice locally",
                    "Try a README check in a disposable Git project. No provider required.",
                )
                .child(practice(self.store, t)),
            );
        }
        let manage = !s.workspace_picker.items.is_empty() || s.workspace_picker.can_manage;
        let connect = local && !s.is_read_only();
        if connect || manage || s.can_open_new_run() {
            let project = self.store.clone();
            let links = div()
                .flex()
                .flex_wrap()
                .gap(t.scaled(15.))
                .when(connect, |row| {
                    row.child(
                        self.link("inbox-add-project", "Connect repository")
                            .on_click(move |_, _, cx| {
                                project.update(cx, |s, cx| {
                                    s.needs_project_picker = true;
                                    cx.notify();
                                });
                            }),
                    )
                })
                .when(s.can_open_new_run(), |row| {
                    row.child(
                        self.link(
                            "inbox-new-run",
                            if s.corrected_run().is_some() {
                                "Continue correction"
                            } else {
                                "New run"
                            },
                        )
                        .on_click(self.open_section(FactorySection::NewRun)),
                    )
                })
                .when(manage, |row| {
                    row.child(
                        self.link("inbox-workspaces", "Workspaces")
                            .on_click(self.open_section(FactorySection::Workspaces)),
                    )
                });
            let (title, purpose) = if connect {
                ("My repository", "Choose a Git folder with a commit. Check the workflow and its inputs before starting.")
            } else {
                (
                    "Projects",
                    "Check your workspace, project and access before starting.",
                )
            };
            help = help.child(setup_path(t, Icon::Folder, title, purpose).child(links));
        }
        let team = self.store.clone();
        help.child(
            setup_path(
                t,
                Icon::System,
                "Shared server",
                "Use your team’s server address and check your project access.",
            )
            .child(
                self.link(
                    "inbox-join",
                    if s.active_daemon.is_remote {
                        "Connection"
                    } else {
                        "Join a team"
                    },
                )
                .on_click(move |_, _, cx| {
                    team.update(cx, |s, cx| {
                        s.daemon_popover_open = true;
                        cx.notify();
                    })
                }),
            ),
        )
        .when(!empty, |col| {
            col.child(
                div()
                    .text_size(t.scaled(12.))
                    .text_color(t.ink_muted())
                    .child("↑ ↓  Select a case    Enter  Open"),
            )
        })
    }

    fn detail(&self, target: &InboxTarget, detail: Detail) -> Stateful<Div> {
        let t = self.theme;
        let Detail {
            id,
            icon,
            title,
            description,
            place,
        } = detail;
        div()
            .id(id)
            .role(gpui::Role::Button)
            .aria_label(format!("{title}. {description}"))
            .debug_selector(|| format!("inbox-place-{id}"))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap(t.scaled(12.))
            .min_h(t.scaled(if self.compact { 55. } else { 69. }))
            .px(t.scaled(16.))
            .py(t.scaled(if self.compact { 7. } else { 12. }))
            .hover(|st| st.bg(t.control_highlight()))
            .child(icon.draw(
                t,
                17.,
                if matches!(icon, Icon::Flag) {
                    t.tone_warning_fg()
                } else {
                    t.ink_muted()
                },
            ))
            .child(
                column(t, 2.).flex_1().child(heading(title, 13., t)).child(
                    div()
                        .text_size(t.scaled(12.))
                        .text_color(t.ink_muted())
                        .child(description),
                ),
            )
            .child(Icon::Next.draw(t, 15., t.ink_primary()))
            .on_click(self.open(target, place))
    }

    fn priority(&self, case: &Case<'_>, summary: &DecisionSummaryView) -> Div {
        let t = self.theme;
        let s = self.state;
        let compact = self.compact;
        let run = case.run;
        let (_, title) = run_identity(run);
        let dec = s
            .loaded_decisions
            .get(&summary.id)
            .filter(|d| d.run == run.id && d.open && !s.stale_decisions.contains(&summary.id));
        let read_only = case.group == Group::ReadOnly;
        let mut card = column(t, if compact { 9. } else { 15. })
            .p(t.scaled(if compact { 13. } else { 20. }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(t.scaled(8.))
                    .text_color(t.ink_muted())
                    .child(Icon::Folder.draw(t, 16., t.ink_muted()))
                    .child(div().flex_1().min_w_0().child(context(run)))
                    .when_some(deadline(summary), |row, due| {
                        row.child(div().text_color(t.tone_warning_fg()).child(due))
                    })
                    .child(badge(
                        if read_only { "View only" } else { "Waiting" },
                        t.tone_warning_fg(),
                        t.tone_warning_bg(),
                        t,
                    )),
            )
            // A request can be a page long, and it is read whole in its run.
            .child(
                heading(title, if compact { 18. } else { 20. }, t)
                    .line_clamp(TITLE_ROWS)
                    .text_ellipsis(),
            )
            .child(stages(run, &summary.node, t));
        let prompt = dec
            .map(|d| d.question.clone())
            .filter(|q| !q.trim().is_empty())
            .unwrap_or_else(|| {
                format!(
                    "Decision at {} · d/{}",
                    summary.node,
                    short_decision_id(&summary.id)
                )
            });
        card = card.child(div().text_color(t.ink_body()).child(prompt));
        let mut action = ("Open review", None);
        if let Some(d) = dec {
            card = card.child(self.evidence(case, d));
            if let Some(file) = first_changed_file(d) {
                action = ("Review changes", Some(file));
            } else if !required_questions(d).is_empty() {
                action = ("Review questions", None);
            }
        }
        if read_only {
            card = card.child(div().text_color(t.ink_muted()).child(
                if s.can_answer_decision(&summary.id) {
                    "No answer is available for this decision."
                } else {
                    "Ask a project approver to answer this decision."
                },
            ));
            action = ("View review", None);
        }
        let notes = dec.map_or(summary.note_count, |d| {
            d.notes.len().max(summary.note_count)
        });
        let unsent = s.unsent_for(&run.id, &summary.id);
        card.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(t.scaled(8.))
                .child(
                    div()
                        .id("inbox-notes")
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(t.scaled(5.))
                        .text_color(t.ink_muted())
                        .text_size(t.scaled(12.))
                        .hover(|st| st.text_color(t.tone_accent_fg()))
                        .child(Icon::Note.draw(t, 15., t.ink_muted()))
                        .child(plural(notes, "note"))
                        .on_click(self.open(&case.target, None)),
                )
                .when(unsent > 0, |row| {
                    row.child(
                        div()
                            .id("inbox-unsent")
                            .role(gpui::Role::Button)
                            .debug_selector(|| "inbox-unsent".into())
                            .cursor_pointer()
                            .text_color(t.tone_accent_fg())
                            .child(plural(unsent, "unsent draft"))
                            .on_click(self.open(&case.target, None)),
                    )
                })
                .child(
                    div()
                        .id("inbox-review")
                        .role(gpui::Role::Button)
                        .debug_selector(|| "inbox-review".into())
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(t.scaled(7.))
                        .px(t.scaled(13.))
                        .h(t.scaled(32.))
                        .rounded(t.scaled(6.))
                        .bg(t.control_primary_bg())
                        .text_color(t.control_primary_ink())
                        .font_weight(FontWeight::SEMIBOLD)
                        .hover(|st| st.bg(t.control_primary_highlight()))
                        .child(action.0)
                        .child(Icon::Arrow.draw(t, 15., t.control_primary_ink()))
                        .on_click(self.open(&case.target, action.1)),
                ),
        )
    }

    fn evidence(&self, case: &Case<'_>, d: &DecisionView) -> Div {
        let t = self.theme;
        let mut facts = Vec::new();
        if let Some(previous) = &d.previous_round {
            let changes = previous
                .part_changes
                .values()
                .filter(|s| !matches!(s, PartDiffState::Stands))
                .count();
            facts.push(plural(changes, "changed part"));
        }
        if !d.diff_files.is_empty() {
            facts.push(plural(d.diff_files.len(), "file"));
        }
        if let Some(plan) = &d.plan {
            facts.push(plural(plan.tasks.len(), "task"));
        }
        if facts.is_empty() {
            facts.push(format!("{} · d/{}", d.node, short_decision_id(&d.id)));
        }
        let (id, title, place) = if d.previous_round.is_some() {
            ("summary", "What changed", Some("round".to_owned()))
        } else if let Some(file) = first_changed_file(d) {
            ("diff", "Changes", Some(file))
        } else {
            ("summary", "Decision details", None)
        };
        let mut block = column(t, 0.)
            .border_1()
            .border_color(t.border_subtle())
            .rounded(t.scaled(9.))
            .overflow_hidden()
            .child(self.detail(
                &case.target,
                Detail {
                    id,
                    icon: Icon::Changes,
                    title: title.into(),
                    description: facts.join(" · "),
                    place,
                },
            ));
        let finding = d
            .findings
            .iter()
            .filter(|f| !f.settled)
            .max_by_key(|f| f.severity);
        let required = required_questions(d);
        let proven = d.plan.iter().flat_map(|plan| &plan.tasks).next();
        let next = if let Some(f) = finding {
            let mut description = format!(
                "Open · {}",
                yunta_render::plan::finding_severity_label(f.severity)
            );
            if let Some(location) = &f.location {
                description.push_str(&format!(" · {location}"));
            }
            Some(Detail {
                id: "findings",
                icon: Icon::Flag,
                title: f.summary.clone(),
                description,
                place: Some(format!("finding:{}", f.id)),
            })
        } else if !required.is_empty() {
            Some(Detail {
                id: "questions",
                icon: Icon::Note,
                title: "Answer required".into(),
                description: required.join(", "),
                place: None,
            })
        } else if !d.proof_files.is_empty() || !d.base_criteria.is_empty() {
            Some(Detail {
                id: "proof",
                icon: Icon::Done,
                title: "Inspect proof".into(),
                description: format!(
                    "{} · {}",
                    plural(d.proof_files.len(), "proof file"),
                    plural(d.base_criteria.len(), "check")
                ),
                place: proven.map(|task| format!("task:{}", task.id)),
            })
        } else {
            None
        };
        if let Some(next) = next {
            block = block
                .child(div().h(gpui::px(1.)).bg(t.border_subtle()))
                .child(self.detail(&case.target, next));
        }
        block
    }

    fn row(&self, case: &Case<'_>) -> Div {
        let t = self.theme;
        let run = case.run;
        let mut meta = vec![context(run)];
        let (_, mut title) = run_identity(run);
        let limit = case.limit();
        let (icon, label, color, bg) = match case.group {
            Group::Intervention => (
                Icon::Alert,
                "Needs you",
                t.tone_warning_fg(),
                t.tone_warning_bg(),
            ),
            Group::Review => (
                Icon::Waiting,
                "Waiting",
                t.tone_warning_fg(),
                t.tone_warning_bg(),
            ),
            Group::ReadOnly => (Icon::Waiting, "View only", t.ink_body(), t.surface_subtle()),
            Group::Stopped => (
                Icon::Alert,
                if self.state.can_control_run(&run.id) {
                    "Stopped"
                } else {
                    "View only"
                },
                t.tone_warning_fg(),
                t.tone_warning_bg(),
            ),
            Group::History => (Icon::History, "", t.ink_muted(), t.surface_subtle()),
            Group::Progress => (
                Icon::Activity,
                if run.status == RunStatus::Running {
                    "Running"
                } else {
                    run.status.as_str()
                },
                t.tone_accent_fg(),
                t.control_selected(),
            ),
        };
        if let Some(summary) = case.decision {
            if summary.kind != DecisionKind::Failure {
                meta.push(format!(
                    "{} · d/{}",
                    summary.node,
                    short_decision_id(&summary.id)
                ));
            }
            meta.extend(deadline(summary));
            if let Some(d) = self
                .state
                .loaded_decisions
                .get(&summary.id)
                .filter(|_| !self.state.stale_decisions.contains(&summary.id))
            {
                title.clone_from(&d.question);
            }
            if summary.kind == DecisionKind::Failure {
                let checks = checks_failed(&summary.node, summary.about_the_checks);
                let mut attempts = run.failures.iter().rev();
                if let Some(checks) = checks {
                    meta.push(checks);
                } else if let Some(f) = attempts.find(|f| f.node == summary.node) {
                    meta.push(attempt_summary(f));
                } else {
                    meta.push(format!("{} failed", summary.node));
                }
            }
            let drafts = self.state.unsent_for(&run.id, &summary.id);
            if drafts > 0 {
                meta.push(plural(drafts, "unsent draft"));
            }
        } else if run.status == RunStatus::Stopped {
            if limit.is_none() {
                meta.push(stop_summary(run));
            }
            if let Some(f) = run.failures.last() {
                meta.push(attempt_summary(f));
            }
        } else if case.group == Group::History {
            meta.push(run.status.as_str().to_owned());
            let visits = run
                .route
                .nodes
                .iter()
                .map(|node| node.visits as usize)
                .sum();
            if visits > 0 {
                meta.push(plural(visits, "visit"));
            }
        } else {
            if let Some(node) = run
                .route
                .nodes
                .iter()
                .find(|n| n.status == "running" || n.status == "waiting")
            {
                meta.push(stage_name(&node.path));
            }
            if let Some(f) = run.failures.last() {
                meta.push(format!("Last failure · {}", attempt_summary(f)));
            }
        }
        let (icon, title) = match limit {
            Some(limit) => (Icon::Octagon, limit.title.clone()),
            None => (icon, title),
        };
        let words = column(t, 2.).child(heading(title, 13., t)).child(
            div()
                .text_size(t.scaled(12.))
                .text_color(t.ink_muted())
                .child(meta.join(" · ")),
        );
        let surface = t.surface_base();
        let words = match limit {
            Some(limit) => words
                .flex_1()
                .children(self.where_it_stands(&run.id, limit, surface)),
            None => {
                let id = format!("inbox-usage-{}", run.id);
                beside_its_meter(words, id, run.usage.meter.as_ref(), surface, t)
            }
        };
        div()
            .flex()
            .items_center()
            .gap(t.scaled(12.))
            .min_h(t.scaled(if self.compact { 55. } else { 69. }))
            .px(t.scaled(15.))
            .py(t.scaled(12.))
            .child(icon.draw(t, 17., color))
            .child(words)
            .when(!label.is_empty(), |row| {
                row.child(badge(label, color, bg, t))
            })
            .child(Icon::Next.draw(t, 15., t.ink_primary()))
    }

    /// How far a run got in the limit it reached, in words and as a bar that says nothing else.
    fn where_it_stands(&self, run: &RunId, limit: &LimitReachedView, surface: Hsla) -> [Div; 2] {
        let t = self.theme;
        let says = div()
            .text_color(t.ink_body())
            .child(limit_summary(limit, self.state.clock.now()));
        let bar = limit.meter.as_ref().and_then(|meter| {
            let id = format!("inbox-limit-{run}");
            let bar = LimitBar::of(meter)?.draw_of(&id, MeterSize::Cell, surface, t);
            Some(measured(id, "Used", meter).child(bar))
        });
        let bar = div()
            .max_w(t.scaled(LIMIT_BAR_WIDTH))
            .when(bar.is_some(), |room| room.py(t.scaled(6.)))
            .children(bar);
        [says, bar]
    }

    fn card(&self, case: &Case<'_>, priority: bool, anchor: ScrollAnchor) -> Stateful<Div> {
        let t = self.theme;
        let selected = self.state.inbox.selection.as_ref() == Some(&case.target);
        let id = match &case.target {
            InboxTarget::Run(run) => format!("inbox-run-{run}"),
            InboxTarget::Decision(run, id) => format!("inbox-decision-{run}-{id}"),
        };
        let content = if let Some(summary) = case.decision.filter(|_| priority) {
            self.priority(case, summary)
        } else {
            self.row(case)
        };
        div()
            .id(SharedString::from(id.clone()))
            .debug_selector(|| id)
            .anchor_scroll(Some(anchor))
            .flex()
            .flex_col()
            .flex_shrink_0()
            .cursor_pointer()
            .border_1()
            .border_color(if selected {
                t.border_focus()
            } else if priority {
                t.border_default()
            } else {
                t.border_subtle()
            })
            .rounded(t.scaled(if priority { 11. } else { 9. }))
            .bg(t.surface_base())
            .when(priority, |panel| {
                panel.shadow(t.shadow(t.tokens.shadows.sm))
            })
            .when(!priority, |panel| {
                panel.hover(|st| st.bg(t.control_highlight()))
            })
            .on_click(self.open(&case.target, None))
            .child(content)
            .when(case.run.receipt.is_some(), |card| {
                card.child(
                    receipt(case.run, self.state, self.store, self.connection)
                        .text_size(t.scaled(12.))
                        .px(t.scaled(16.))
                        .pb(t.scaled(12.)),
                )
            })
    }
}

pub(crate) fn render(
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    scroll: &mut InboxScroll,
    width: f32,
    cx: &App,
) -> gpui::AnyElement {
    let s = store.read(cx);
    let t = &s.theme;
    let compact = width / t.zoom < 800.;
    let desk = Desk {
        store,
        connection,
        state: s,
        theme: t,
        compact,
    };
    let cases = s.inbox_cases();
    let priority = cases
        .iter()
        .find(|c| c.priority_review())
        .map(|c| &c.target);
    let padding = if compact {
        20.
    } else {
        (width * 0.05).clamp(24., 58.)
    };
    let mut page = column(t, if compact { 10. } else { 18. })
        .w_full()
        .max_w(t.scaled(1120.))
        .px(t.scaled(padding))
        .py(t.scaled(if compact { 14. } else { 32. }))
        .child(desk.header(compact));
    if s.inbox.alert_error {
        page = page.child(
            div()
                .text_color(t.tone_warning_fg())
                .child("Desktop alerts unavailable. You can still review every item here."),
        );
    }
    if s.corrected_run().is_some() {
        page = page.child(
            desk.link("resume-correction", "Continue correction")
                .on_click(desk.open_section(FactorySection::NewRun)),
        );
    }
    let mut main = column(t, if compact { 10. } else { 15. }).when(!compact, |col| col.flex_1());
    let mut side = column(t, 15.).when(!compact, |col| col.w(relative(0.35)));
    let mut previous = None;
    let mut history = false;
    scroll.anchors.clear();
    for case in &cases {
        let anchor = ScrollAnchor::for_handle(scroll.handle.clone());
        scroll.anchors.insert(case.target.clone(), anchor.clone());
        let card = desk.card(case, priority == Some(&case.target), anchor);
        if case.group == Group::History {
            if !history {
                side = side.child(heading("Recent history", 15., t));
                history = true;
            }
            side = side.child(card);
            continue;
        }
        if previous != Some(case.group) {
            let title = match case.group {
                Group::Review => Some("Needs review"),
                Group::ReadOnly => Some("For your information"),
                Group::Stopped => Some("Stopped"),
                Group::Progress => Some("In progress"),
                _ => None,
            };
            if let Some(title) = title {
                main = main.child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child(heading(title, 15., t))
                        .when(case.group == Group::Review, |row| {
                            row.child(
                                desk.link("inbox-all-runs", "Runs")
                                    .on_click(desk.open_section(FactorySection::Runs)),
                            )
                        }),
                );
            }
        }
        previous = Some(case.group);
        main = main.child(card);
    }
    if cases.is_empty() {
        main = main.child(desk.help(true));
    } else {
        if previous.is_none() {
            main = main.child(heading("All caught up", 20., t)).child(
                div()
                    .text_color(t.ink_body())
                    .child("Open a completed run to inspect its route and receipt."),
            );
        }
        if !history {
            side = side.child(heading("Recent history", 15., t)).child(
                column(t, 4.)
                    .p(t.scaled(16.))
                    .rounded(t.scaled(9.))
                    .border_1()
                    .border_color(t.border_subtle())
                    .child(heading("No completed runs yet", 13., t))
                    .child(
                        div()
                            .text_size(t.scaled(12.))
                            .text_color(t.ink_muted())
                            .child("Finished runs and receipts appear here."),
                    ),
            );
        }
        side = side.child(desk.help(false));
    }
    if !cases.iter().any(|c| c.group == Group::Review) && !cases.is_empty() {
        main = main.child(
            desk.link("inbox-all-runs", "Runs")
                .on_click(desk.open_section(FactorySection::Runs)),
        );
    }
    page = page.child(
        div()
            .flex()
            .when(compact, |row| row.flex_col())
            .items_start()
            .gap(t.scaled(25.))
            .child(main.when(compact, |col| col.w_full()))
            .when(!cases.is_empty(), |row| {
                row.child(side.when(compact, |col| col.w_full()))
            }),
    );
    div()
        .id("inbox-scroll")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .items_center()
        .track_scroll(&scroll.handle)
        .overflow_y_scroll()
        .text_size(t.scaled(13.))
        .line_height(t.scaled(19.))
        .text_color(t.ink_primary())
        .child(page)
        .into_any_element()
}

fn setup_path(t: &DesktopTheme, icon: Icon, title: &'static str, purpose: &'static str) -> Div {
    column(t, 7.)
        .p(t.scaled(15.))
        .rounded(t.scaled(9.))
        .border_1()
        .border_color(t.border_subtle())
        .child(
            div()
                .flex()
                .items_center()
                .gap(t.scaled(8.))
                .child(icon.draw(t, 16., t.tone_accent_fg()))
                .child(heading(title, 14., t)),
        )
        .child(div().text_color(t.ink_body()).child(purpose))
}

fn practice(store: &Entity<DesktopStore>, theme: &DesktopTheme) -> Div {
    let copy = |command: &'static str, label: &str| {
        let store = store.clone();
        small_btn(command, label, true, theme, move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(command.into()));
            store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!("Copied {command}"),
                    is_error: false,
                });
                cx.notify();
            });
        })
    };
    column(theme, 8.)
        .text_size(theme.scaled(12.))
        .text_color(theme.ink_muted())
        .child("Use a terminal connected to the same daemon. Preview the destination, then run the second command and confirm. Refresh Inbox to review the result.")
        .child(div().flex().flex_wrap().gap(theme.space(Space::Sm))
            .child(copy("yunta practice --dry-run", "Copy  yunta practice --dry-run"))
            .child(copy("yunta practice", "Copy  yunta practice")))
        .child(div().flex().items_center().flex_wrap().gap(theme.scaled(8.))
            .child("To practice recovery")
            .child(copy("yunta practice --failure", "Copy  yunta practice --failure")))
}

// GPUI wraps at whitespace. Only the display copy groups long hashes.
fn readable_diagnostic(text: &str) -> String {
    let mut count = 0;
    let mut result = String::new();
    for ch in text.chars() {
        if ch.is_ascii_hexdigit() {
            if count == 16 {
                result.push(' ');
                count = 0;
            }
            count += 1;
        } else {
            count = 0;
        }
        result.push(ch);
    }
    result
        .replace("recorded `", "\nRecorded `")
        .replace(", recomputed `", "\nRecomputed `")
}

pub fn receipt(
    run: &RunView,
    s: &DesktopStore,
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
) -> gpui::Div {
    let t = &s.theme;
    let check = s.inbox.check(run);
    let (label, color, issue) = match check {
        Some(ReceiptCheck::Verified) => ("Receipt verified", t.tone_success_fg(), None),
        Some(ReceiptCheck::Checking) => ("Checking receipt…", t.ink_muted(), None),
        Some(ReceiptCheck::Unavailable(reason)) => (
            "Verification unavailable",
            t.tone_warning_fg(),
            Some((reason, "Check the connection, refresh the run and verify the current receipt again.")),
        ),
        Some(ReceiptCheck::Failed(reason)) => (
            "Verification failed",
            t.tone_danger_fg(),
            Some((reason, "Keep the original receipt and share the diagnostic with the project owner. A log mismatch can also come from a change in format.")),
        ),
        None => ("Receipt ready · Unverified", t.ink_body(), None),
    };
    let conn = connection.clone();
    let id = run.id.clone();
    let mut actions = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(t.space(Space::Sm))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .child(label),
        );
    if check.is_none() || issue.is_some() {
        actions = actions.child(small_btn(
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
        ));
    }
    let Some(digest) = &run.receipt else {
        return actions;
    };
    let expanded = s.receipt_details.as_ref() == Some(&run.id);
    let toggle = store.clone();
    let id = run.id.clone();
    actions = actions.child(small_btn(
        &format!("show-digest-{id}"),
        if expanded {
            "Hide details"
        } else {
            "Receipt details"
        },
        true,
        t,
        move |_, _, cx| {
            cx.stop_propagation();
            toggle.update(cx, |s, cx| {
                s.receipt_details = (!expanded).then(|| id.clone());
                cx.notify();
            });
        },
    ));
    let detail = |text: String| {
        div()
            .w_full()
            .whitespace_normal()
            .text_size(t.scaled(12.))
            .text_color(t.ink_muted())
            .child(text)
    };
    let mut panel = column(t, 6.).w_full().child(actions);
    if let Some((reason, guidance)) = issue {
        let diagnostic = format!("Run {} · {label}\n{reason}", run.id);
        let summary = if expanded {
            reason.as_str()
        } else {
            reason
                .split_once(": recorded `")
                .map_or(reason.as_str(), |(message, _)| message)
        };
        panel = panel
            .child(detail(readable_diagnostic(summary)))
            .child(div().w_full().text_color(t.ink_body()).child(guidance))
            .child(small_btn(
                &format!("receipt-details-{}", run.id),
                "Copy diagnostic",
                true,
                t,
                move |_, _, cx| {
                    cx.stop_propagation();
                    cx.write_to_clipboard(ClipboardItem::new_string(diagnostic.clone()));
                },
            ));
    }
    if expanded {
        let recorded = digest.to_string();
        panel = panel
            .child(detail(format!(
                "Receipt digest\n{}",
                readable_diagnostic(&recorded)
            )))
            .child(small_btn(
                &format!("copy-digest-{}", run.id),
                "Copy receipt digest",
                true,
                t,
                move |_, _, cx| {
                    cx.stop_propagation();
                    cx.write_to_clipboard(ClipboardItem::new_string(recorded.clone()));
                },
            ));
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::readable_diagnostic;

    #[test]
    fn diagnostic_separates_both_log_digests_and_wraps_long_hex_values() {
        let saved = "abcd".repeat(16);
        let checked = "1234".repeat(16);
        let text = readable_diagnostic(&format!(
            "receipt `log_digest` mismatch: recorded `{saved}`, recomputed `{checked}`"
        ));
        assert!(text.contains("\nRecorded `abcdabcdabcdabcd "));
        assert!(text.contains("\nRecomputed `1234123412341234 "));
        assert!(text.replace(' ', "").contains(&saved));
        assert!(text.replace(' ', "").contains(&checked));
        assert_eq!(readable_diagnostic("Disconnected"), "Disconnected");
    }
}
