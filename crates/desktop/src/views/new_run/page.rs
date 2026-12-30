//! What stays on the page: the title, the box, what the run does and the recent runs.

use std::ops::Range;
use std::rc::Rc;

use gpui::{
    canvas, div, prelude::*, AnyElement, ClipboardItem, Context, Div, Focusable, FontWeight,
    HighlightStyle, Hsla, MouseButton, Role, SharedString, Stateful, StyledText, Text, Window,
};
use yunta_domain::id::Timestamp;
use yunta_protocol::views::{RemediationAction, RunOutline, RunTargetView};
use yunta_render::new_run::{
    Action, BoxText, Control, Field, FieldView, NewRun, Notice, Pill, PillKind, PillState, WayOut,
    DETAILS, HIDE_DETAILS, RECENT_RUNS,
};

use super::limit::{low_plans, noticed};
use super::pickers::{Choosing, Value};
use super::{control_of, way_out_id, NewRunView, Picker};
use crate::new_run::StartAccess;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::components::{agent_mark, tip, Icon};
use crate::views::picker::{beside, focus_ring, pill_outline, text_link, PanelRow, Select};
use crate::views::project_setup;
use crate::views::route_rail::route_rail;
use crate::views::writing_box::{
    delivery_bar, send_button, side_button, writing_area, writing_box, writing_column, SendFace,
    LETTER, LINE,
};
use crate::workspace::{DaemonProblem, DesktopStore, StatusNotice};

/// The labels of the fields line up, and a name of twenty letters fits in one row.
const LABEL_WIDTH: f32 = 148.;

/// Words of the model: `lead` stands out, and what is between backticks is in the letters of
/// code. A reader who does not see them hears the words without the marks.
pub(super) fn words(id: impl Into<SharedString>, lead: &str, text: &str) -> Stateful<Div> {
    let mut plain = String::with_capacity(lead.len() + text.len() + 1);
    let mut code: Vec<(Range<usize>, SharedString)> = Vec::new();
    let mut write = |marked: &str, plain: &mut String| {
        for (at, part) in marked.split('`').enumerate() {
            let from = plain.len();
            plain.push_str(part);
            if at % 2 == 1 {
                code.push((from..plain.len(), mono_font_family()));
            }
        }
    };
    write(lead, &mut plain);
    let strong = 0..plain.len();
    if !lead.is_empty() && !text.is_empty() {
        plain.push(' ');
    }
    write(text, &mut plain);
    let plain = SharedString::from(plain);
    let weight = HighlightStyle {
        font_weight: Some(FontWeight::SEMIBOLD),
        ..HighlightStyle::default()
    };
    let highlights = (!strong.is_empty()).then_some((strong, weight));
    div()
        .id(id.into())
        .role(Role::Label)
        .aria_label(plain.clone())
        .child(
            StyledText::new(plain)
                .with_highlights(highlights)
                .with_font_family_overrides(code),
        )
}

impl NewRunView {
    pub(super) fn page(
        &mut self,
        narrow: bool,
        t: &DesktopTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let store = self.store.clone();
        let store = store.read(cx);
        let Some(run) = store.new_run() else {
            return div();
        };
        let column = div()
            .child(self.title(store, run, t, cx))
            .child(self.writing(store, run, narrow, t, window, cx))
            .children(self.outline(run, store.clock.now(), t, cx))
            .children(self.recent_runs(run, t, cx));
        writing_column(column, narrow, t)
            .pt(t.scaled(38.))
            .pb(t.scaled(18.))
    }

    // The title.

    fn title(
        &mut self,
        store: &DesktopStore,
        run: &NewRun,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let title = run.title();
        let read = title.to_string();
        // A correction starts where its stopped run did.
        let offered = store.corrected_run().is_none() && store.workspace_picker.offers_a_choice();
        let half = || div().flex().flex_none().items_center();
        let first = half()
            .child(div().mr(t.scaled(6.)).child(title.lead))
            .children((offered || title.project.is_some()).then(|| {
                half().child("in").child(match &title.project {
                    Some(project) if !offered => Self::title_word(project, t).into_any_element(),
                    project => {
                        let shown = project.as_deref().unwrap_or("Choose a project");
                        self.title_pick(Picker::Project, shown, false, t, cx)
                    }
                })
            }));
        let second = title.from.as_ref().map(|from| {
            half()
                .child("from")
                .child(if run.start_from_picker().is_some() {
                    self.title_pick(Picker::StartFrom, from, title.from_changed, t, cx)
                } else {
                    Self::title_word(from, t).into_any_element()
                })
        });
        div()
            .mb(t.scaled(14.))
            .flex()
            .flex_col()
            .gap(t.scaled(4.))
            .child(
                div()
                    .id("new-run-title")
                    .role(Role::Heading)
                    .aria_level(1)
                    .aria_label(read)
                    .debug_selector(|| "new-run-title".to_string())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(t.scaled(6.))
                    .text_size(t.scaled(24.))
                    .line_height(t.scaled(34.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.ink_muted())
                    .child(first)
                    .children(second),
            )
            .children(title.note.map(|note| {
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(t.scaled(12.))
                    .gap_y(t.scaled(6.))
                    .text_size(t.scaled(13.))
                    .line_height(t.scaled(20.))
                    .text_color(t.ink_muted())
                    .child(Text::new("new-run-note".into(), note.into()))
                    .child(self.back_to_new_run(run, t, cx))
            }))
    }

    /// The way from a correction to the run a person would start otherwise.
    fn back_to_new_run(
        &mut self,
        run: &NewRun,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = SharedString::from("new-run-leave-correction");
        let handle = self.handle(&id, cx);
        let still = run.is_starting();
        text_link(id, "Back to new run", t)
            .track_focus(&handle)
            .when(!still, |link| {
                link.on_click(cx.listener(|view, _, _, cx| {
                    view.connection
                        .update(cx, |connection, cx| connection.correct_run(None, cx));
                }))
            })
            .into_any_element()
    }

    fn title_word(word: &str, t: &DesktopTheme) -> Div {
        div()
            .pl(t.scaled(6.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.ink_primary())
            .child(SharedString::from(word.to_string()))
    }

    fn title_pick(
        &mut self,
        picker: Picker,
        shown: &str,
        changed: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let open = self.is_open(picker);
        let id = SharedString::from(picker.control());
        let handle = self.handle(&id, cx);
        let shown = SharedString::from(shown.to_string());
        let control = div()
            .id(id)
            .role(Role::Button)
            .aria_label(format!("{}: {shown}", picker.label()))
            .aria_expanded(open)
            .debug_selector(move || picker.control().to_string())
            .track_focus(&handle)
            .max_w_full()
            .flex()
            .items_center()
            .gap(t.scaled(4.))
            .h(t.scaled(34.))
            .mx(t.scaled(1.))
            .pl(t.scaled(7.))
            .pr(t.scaled(5.))
            .rounded(t.scaled(7.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(if changed {
                t.tone_accent_fg()
            } else {
                t.ink_primary()
            })
            .cursor_pointer()
            .hover(|pick| pick.bg(t.control_highlight()))
            .when(open, |pick| pick.bg(t.control_active()))
            .focus_visible(|pick| pick.shadow(focus_ring(t)))
            .child(div().min_w_0().truncate().child(shown))
            .child(Icon::Down.draw(t, 16., t.ink_muted()))
            .on_click(cx.listener(move |view, _, window, cx| view.toggle(picker, window, cx)));
        self.with_picker(beside(control), picker, cx)
    }

    // The box.

    fn writing(
        &mut self,
        store: &DesktopStore,
        run: &NewRun,
        narrow: bool,
        t: &DesktopTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let notice = store.new_run_notice();
        let fields = run.fields();
        let writing = self
            .texts
            .iter()
            .any(|text| text.input.focus_handle(cx).is_focused(window));
        let mut stopped: Vec<(String, String)> = (fields.iter())
            .filter_map(|field| Some((field.input.clone(), field.words.clone()?)))
            .collect();
        if let BoxText::Shown(text) = run.text_box() {
            stopped.extend(text.words.map(|words| ("text".to_string(), words)));
        }
        let said = stopped.into_iter().map(|(at, said)| {
            words(format!("new-run-words-{at}"), "", &said)
                .px(t.scaled(16.))
                .pb(t.scaled(4.))
                .text_size(t.scaled(13.))
                .line_height(t.scaled(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.tone_danger_fg())
        });
        let said: Vec<_> = said.collect();
        let body = writing_area(t)
            .flex()
            .flex_col()
            .when(!fields.is_empty(), |body| {
                let rows = self.field_rows(run, &fields, t, window, cx);
                body.pb(t.scaled(8.))
                    .child(div().mt(t.scaled(-8.)).children(rows))
            })
            .children(run.needs_nothing().map(|calm| {
                div()
                    .text_size(t.scaled(LETTER))
                    .line_height(t.scaled(LINE))
                    .text_color(t.ink_primary())
                    .child(Text::new("new-run-calm".into(), calm.into()))
            }))
            .child(self.text_of_run(run, &fields, t, cx));
        let writing_box = writing_box("new-run-box", run.title().lead, writing, narrow, t)
            .child(body)
            .children(said)
            .children(notice.map(|notice| self.notice(store, &notice, t, cx)))
            .child(self.foot(store, run, narrow, t, cx));
        self.kept.writing_box.note(writing_box)
    }

    fn field_rows(
        &mut self,
        run: &NewRun,
        fields: &[FieldView],
        t: &DesktopTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        fields
            .iter()
            .map(|view| {
                let field = Field::Input(view.input.clone());
                let id = control_of(&field);
                let selector = id.to_string();
                let (control, writing) = match self.text_of(&field) {
                    Some(input) => {
                        let writing = input.read(cx).focus_handle(cx).is_focused(window);
                        (input.clone().into_any_element(), writing)
                    }
                    None => (self.choice(run, view, t, cx), false),
                };
                let line = if view.words.is_some() {
                    t.tone_danger_fg()
                } else if writing {
                    t.border_focus()
                } else {
                    t.border_subtle()
                };
                div()
                    .id(SharedString::from(format!("{id}-row")))
                    .debug_selector(move || selector.clone())
                    .min_h(t.scaled(42.))
                    .flex()
                    .items_center()
                    .gap(t.scaled(12.))
                    .border_b_1()
                    .border_color(line)
                    .child(
                        div()
                            .w(t.scaled(LABEL_WIDTH))
                            .max_w(gpui::relative(0.25))
                            .flex_shrink_0()
                            .truncate()
                            .text_size(t.scaled(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.ink_muted())
                            .child(SharedString::from(view.label.clone())),
                    )
                    .child(div().flex_1().min_w_0().child(control))
                    .into_any_element()
            })
            .collect()
    }

    /// The select of an input with a closed set of values.
    pub(super) fn choice(
        &mut self,
        run: &NewRun,
        view: &FieldView,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Control::Choice(choices) = &view.control else {
            return div().into_any_element();
        };
        let id = control_of(&Field::Input(view.input.clone()));
        let choose = |value: &str| Action::Choose {
            input: view.input.clone(),
            value: value.to_string(),
        };
        let choices = choices.iter().map(|choice| {
            let picked = choice.value == view.text;
            Value::new(&choice.label, picked, choose(&choice.value))
        });
        self.select(
            Choosing {
                select: Select {
                    id,
                    label: view.label.clone().into(),
                    shown: SharedString::default(),
                    values: Vec::new(),
                    changed: false,
                    wrong: view.words.is_some(),
                    off: run.is_starting(),
                    open: false,
                },
                values: choices.collect(),
            },
            t,
            cx,
        )
        .0
    }

    fn text_of_run(
        &mut self,
        run: &NewRun,
        fields: &[FieldView],
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let alone = fields.is_empty() && run.needs_nothing().is_none();
        match (run.text_box(), self.text_of(&Field::Text).cloned()) {
            (BoxText::Shown(text), Some(input)) => {
                let empty = text.text.is_empty();
                div()
                    .id("new-run-text-area")
                    .debug_selector(|| "new-run-text".to_string())
                    .when(!alone, |area| area.mt(t.scaled(10.)))
                    .capture_key_down(cx.listener(move |view, event, window, cx| {
                        if empty {
                            view.open_on_slash(event, window, cx);
                        }
                    }))
                    .children((!alone).then(|| {
                        div()
                            .mb(t.scaled(2.))
                            .text_size(t.scaled(13.))
                            .line_height(t.scaled(20.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.ink_muted())
                            .child(text.label)
                    }))
                    .child(input)
                    .into_any_element()
            }
            (BoxText::Shown(_), None) => div().into_any_element(),
            (BoxText::Offered(offer), _) => {
                let id = SharedString::from("new-run-offer");
                let handle = self.handle(&id, cx);
                div()
                    .flex()
                    .child(
                        div()
                            .id(id)
                            .role(Role::Button)
                            .aria_label(offer)
                            .debug_selector(|| "new-run-offer".to_string())
                            .track_focus(&handle)
                            .flex()
                            .items_center()
                            .gap(t.scaled(6.))
                            .h(t.scaled(32.))
                            .mt(t.scaled(6.))
                            .ml(t.scaled(-8.))
                            .pl(t.scaled(8.))
                            .pr(t.scaled(10.))
                            .rounded(t.scaled(6.))
                            .text_size(t.scaled(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.tone_accent_fg())
                            .cursor_pointer()
                            .hover(|offer| offer.bg(t.control_highlight()))
                            .focus_visible(|offer| offer.shadow(focus_ring(t)))
                            .child(Icon::Plus.draw(t, 16., t.tone_accent_fg()))
                            .child(offer)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.act(Action::OpenText, cx);
                            })),
                    )
                    .into_any_element()
            }
        }
    }

    // What stops the start.

    fn notice(
        &mut self,
        store: &DesktopStore,
        notice: &Notice,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let setup = WayOut::Elsewhere(RemediationAction::InitProject);
        let needs_setup = notice.ways_out.contains(&setup);
        let sets_up = needs_setup && store.is_admin();
        let said = notice
            .says
            .iter()
            .enumerate()
            .map(|(at, said)| words(format!("new-run-says-{at}"), &said.lead, &said.text));
        let buttons = notice.ways_out.iter().enumerate().map(|(at, way_out)| {
            let id = way_out_id(at);
            let handle = self.handle(&id, cx);
            let label = if *way_out == setup && store.init_submitting {
                "Initializing…".to_string()
            } else {
                way_out.label_in(&notice.ways_out)
            };
            let taken = way_out.clone();
            side_button(id, label, at == 0, t)
                .track_focus(&handle)
                .when(!(*way_out == setup && store.init_submitting), |button| {
                    button
                        .on_click(cx.listener(move |view, _, _, cx| view.take_way_out(&taken, cx)))
                })
        });
        let buttons: Vec<_> = buttons.collect();
        let look = sets_up
            .then(|| project_setup::next_look(store))
            .flatten()
            .map(|label| {
                let id = SharedString::from("new-run-setup-look");
                let handle = self.handle(&id, cx);
                side_button(id, label, false, t)
                    .track_focus(&handle)
                    .on_click(cx.listener(|view, _, _, cx| {
                        project_setup::look(&view.store, &view.connection, cx);
                    }))
            });
        let setup_preview = sets_up.then(|| project_setup::preview(store, t)).flatten();
        let problem = store.start_access_problem();
        let mut extra_actions: Vec<AnyElement> = Vec::new();
        if let Some(problem) = problem {
            match problem {
                DaemonProblem::Unauthenticated(_) => {
                    let id = SharedString::from("new-run-access-signin");
                    let handle = self.handle(&id, cx);
                    let is_remote = store.active_daemon.is_remote;
                    let label = if is_remote { "Sign in" } else { "Reconnect" };
                    extra_actions.push(
                        side_button(id.clone(), label, false, t)
                            .debug_selector(move || id.to_string())
                            .track_focus(&handle)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.connection.update(cx, |c, cx| {
                                    if is_remote {
                                        c.switch_to_unconfigured(cx);
                                    } else {
                                        c.refresh_all(cx);
                                    }
                                });
                            }))
                            .into_any_element(),
                    );
                }
                DaemonProblem::Forbidden(_) => {
                    if store.available_daemons.len() > 1 || store.active_daemon.is_remote {
                        let id = SharedString::from("new-run-access-switch");
                        let handle = self.handle(&id, cx);
                        extra_actions.push(
                            side_button(id.clone(), "Switch server", false, t)
                                .debug_selector(move || id.to_string())
                                .track_focus(&handle)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.store.update(cx, |s, cx| {
                                        s.daemon_popover_open = true;
                                        cx.notify();
                                    });
                                }))
                                .into_any_element(),
                        );
                    }
                }
                DaemonProblem::Incompatible(_) => {
                    let id = SharedString::from("new-run-access-switch");
                    let handle = self.handle(&id, cx);
                    extra_actions.push(
                        side_button(id.clone(), "Switch daemon", false, t)
                            .debug_selector(move || id.to_string())
                            .track_focus(&handle)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.store.update(cx, |s, cx| {
                                    s.daemon_popover_open = true;
                                    cx.notify();
                                });
                            }))
                            .into_any_element(),
                    );
                }
                DaemonProblem::Offline(_)
                | DaemonProblem::Maintenance(_)
                | DaemonProblem::RequestFailed(_) => {}
            }
        }
        let technical_copy = problem
            .and_then(|p| p.info().technical_copy_text())
            .or_else(|| {
                store
                    .new_run()
                    .and_then(NewRun::failed_error)
                    .map(|e| e.technical.copy_text())
            });
        if let Some(copy_text) = technical_copy {
            let id = SharedString::from("new-run-copy-details");
            let handle = self.handle(&id, cx);
            extra_actions.push(
                side_button(id.clone(), "Copy details", false, t)
                    .debug_selector(move || id.to_string())
                    .track_focus(&handle)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                        view.store.update(cx, |s, cx| {
                            s.status_notice = Some(StatusNotice {
                                message: "Copied technical details.".to_string(),
                                is_error: false,
                            });
                            cx.notify();
                        });
                    }))
                    .into_any_element(),
            );
        }
        div()
            .id("new-run-notice")
            .debug_selector(|| "new-run-notice".to_string())
            .role(Role::Alert)
            .mt(t.scaled(4.))
            .mx(t.scaled(10.))
            .mb(t.scaled(6.))
            .px(t.scaled(12.))
            .py(t.scaled(10.))
            .rounded(t.scaled(8.))
            .bg(t.tone_warning_bg())
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(t.tone_warning_fg())
            .flex()
            .flex_col()
            .gap(t.scaled(4.))
            .children(said)
            .children(setup_preview.map(|preview| preview.mt(t.scaled(4.))))
            .when(needs_setup && !sets_up, |notice| {
                notice.child(words(
                    "new-run-ask-admin",
                    "",
                    "Ask a project Admin to initialize `.yunta/config.yaml`.",
                ))
            })
            .when(
                !buttons.is_empty() || look.is_some() || !extra_actions.is_empty(),
                |notice| {
                    notice.child(
                        div()
                            .mt(t.scaled(4.))
                            .flex()
                            .flex_wrap()
                            .gap(t.scaled(6.))
                            .children(buttons)
                            .children(look)
                            .children(extra_actions),
                    )
                },
            )
            .into_any_element()
    }

    // The foot.

    fn foot(
        &mut self,
        store: &DesktopStore,
        run: &NewRun,
        narrow: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let access = store.start_access();
        let mut pills = run.pills();
        let coming = if access == StartAccess::Connecting {
            Some("Connecting to daemon and checking role permissions...")
        } else if pills.is_empty() && access == StartAccess::Granted && !store.knows_workflows() {
            Some("Loading workflows…")
        } else {
            None
        };
        let release = |view: &mut Self, window: &Window, cx: &mut Context<Self>| {
            let connection = view.connection.clone();
            // After the click this press ends in, which is the one the answers waited for.
            window.defer(cx, move |_, cx| {
                connection.update(cx, |connection, cx| connection.press_new_run(false, cx));
            });
        };
        let limit = pills.pop_if(|pill| pill.kind == PillKind::Limit);
        let row = PanelRow::default();
        let place = Rc::clone(&row);
        let measure = canvas(move |bounds, _, _| place.set(bounds), |_, (), _, _| {});
        let choices = pills.iter().map(|pill| self.pill(pill, &row, t, cx));
        delivery_bar(narrow, t)
            .relative()
            .gap_y(t.scaled(2.))
            // Measure before the first picker. Its panel must clear Start even on a later line.
            .child(measure.absolute().size_full())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    view.connection
                        .update(cx, |connection, cx| connection.press_new_run(true, cx));
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| release(view, window, cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| release(view, window, cx)),
            )
            .children(choices)
            .children(coming.map(|coming| {
                div()
                    .px(t.scaled(6.))
                    .line_height(t.scaled(21.))
                    .text_size(t.scaled(13.))
                    .text_color(t.ink_muted())
                    .child(Text::new("new-run-coming".into(), coming.into()))
            }))
            .child(
                div()
                    .flex()
                    .flex_grow_1()
                    .min_w_0()
                    .max_w_full()
                    .justify_end()
                    .items_center()
                    .gap(t.scaled(if narrow { 3. } else { 7. }))
                    .children(limit.map(|pill| self.pill(&pill, &row, t, cx)))
                    .child(self.start_button(run, &access, t, cx)),
            )
    }

    fn pill(
        &mut self,
        pill: &Pill,
        row: &PanelRow,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let picker = Picker::Pill(pill.kind);
        let open = self.is_open(picker);
        let id = SharedString::from(picker.control());
        let workflow = pill.kind == PillKind::Workflow;
        let (ink, sign, fill): (Hsla, Hsla, Hsla) = match pill.state {
            PillState::Default if workflow => (
                t.ink_primary(),
                t.tone_accent_fg(),
                gpui::transparent_black(),
            ),
            PillState::Default => (t.ink_body(), t.ink_muted(), gpui::transparent_black()),
            PillState::Changed => (t.tone_accent_fg(), t.tone_accent_fg(), t.tone_accent_bg()),
            PillState::Problem => (
                t.tone_warning_fg(),
                t.tone_warning_fg(),
                t.tone_warning_bg(),
            ),
        };
        let icon = match (pill.state, pill.kind) {
            (PillState::Problem, _) => Some(Icon::Warning),
            (_, PillKind::Workflow) => Some(Icon::Workflow),
            (_, PillKind::Model) => pill.marks.is_empty().then_some(Icon::Agent),
            (_, PillKind::Decisions) => Some(Icon::Waiting),
            (_, PillKind::Limit) => Some(Icon::Gauge),
            (_, PillKind::Options) => Some(Icon::Options),
        };
        let plain = pill.state == PillState::Default;
        let mark = if plain { t.ink_primary() } else { sign };
        let marks = pill.marks.iter().map(|cli| {
            div()
                .debug_selector(move || format!("new-run-mark-{}", cli.profile().id))
                .child(agent_mark(Some(*cli), t, 16., mark))
        });
        let reads = SharedString::from(format!("{id}-reads"));
        let theme = *t;
        let control = pill_outline(picker.control(), t)
            .min_w_0()
            .h(t.scaled(40.))
            .gap(t.scaled(4.))
            .px(t.scaled(6.))
            .rounded(t.scaled(10.))
            .border_0()
            .when(workflow, |control| {
                control
                    .text_size(t.scaled(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(!open, |control| {
                let label = SharedString::from(pill.spoken.clone());
                control.tooltip(move |_, cx| tip(label.clone(), theme, cx))
            })
            .aria_label(pill.spoken.clone())
            .when(!plain, |control| {
                control.aria_description(match pill.state {
                    PillState::Problem => "Needs attention",
                    _ => "Changed",
                })
            })
            .bg(fill)
            .text_color(ink)
            .children(icon.map(|icon| icon.draw(t, if workflow { 19. } else { 16. }, sign)))
            .children((!pill.marks.is_empty()).then(|| {
                div()
                    .flex_shrink_0()
                    .flex()
                    .gap(t.scaled(3.))
                    .children(marks)
            }))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .child(Text::new(reads.into(), pill.label.clone().into())),
            );
        if !pill.opens {
            return control.role(Role::Label).into_any_element();
        }
        let handle = self.handle(&id, cx);
        let control = control
            .role(Role::Button)
            .aria_expanded(open)
            .track_focus(&handle)
            .cursor_pointer()
            .hover(|pill| pill.bg(t.control_highlight()))
            .when(open, |pill| pill.bg(t.control_active()))
            .focus_visible(|pill| pill.shadow(focus_ring(t)))
            .child(
                div()
                    .ml(t.scaled(-2.))
                    .child(if open { Icon::Up } else { Icon::Down }.draw(t, 14., t.ink_muted())),
            )
            .on_click(cx.listener(move |view, _, window, cx| view.toggle(picker, window, cx)));
        self.with_picker(beside(control).in_row(row), picker, cx)
    }

    fn start_button(
        &mut self,
        run: &NewRun,
        access: &StartAccess,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = SharedString::from("new-run-start");
        let handle = self.handle(&id, cx);
        let label = run.start_label().into();
        let face = if run.is_starting() {
            SendFace::Busy(label)
        } else {
            SendFace::Keys(label)
        };
        let off = *access != StartAccess::Granted || run.awaits_workflows();
        let button = send_button("new-run-start", face, off, t)
            .track_focus(&handle)
            .when(!off, |button| {
                button.on_click(cx.listener(|view, _, _, cx| view.start(cx)))
            });
        let place = Rc::clone(&self.start_place);
        div()
            .flex_shrink_0()
            .on_children_prepainted(move |bounds, _, _| {
                place.set(bounds.first().copied().unwrap_or_default());
            })
            .child(button)
            .into_any_element()
    }

    // Under the box.

    /// What the run does, and what to know before it starts.
    fn outline(
        &mut self,
        run: &NewRun,
        now: Timestamp,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let does = (run.outline()).map(|outline| self.what_it_does(run, outline, t, cx));
        let warnings = run.warnings(now);
        let low = run.low_plans(now);
        if does.is_none() && low.is_none() && warnings.is_empty() {
            return None;
        }
        let warnings = warnings.into_iter().enumerate().map(|(at, warning)| {
            let id = format!("new-run-warning-{at}");
            noticed(id, &warning, t.ink_body(), t).mt(t.scaled(10.))
        });
        Some(
            div()
                .pt(t.scaled(12.))
                .pl(t.scaled(6.))
                .pr(t.scaled(4.))
                .text_size(t.scaled(13.))
                .line_height(t.scaled(20.))
                .text_color(t.ink_muted())
                .children(does)
                .children(low.map(|low| low_plans(&low, now, t)))
                .children(warnings),
        )
    }

    fn what_it_does(
        &mut self,
        run: &NewRun,
        outline: &RunOutline,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let target = run.report().and_then(|report| report.target.as_ref());
        let detailed = self.detailed;
        let toggle = target.map(|_| {
            let id = SharedString::from("new-run-details");
            let handle = self.handle(&id, cx);
            text_link(id, if detailed { HIDE_DETAILS } else { DETAILS }, t)
                .aria_expanded(detailed)
                .track_focus(&handle)
                .on_click(cx.listener(|view, _, _, cx| {
                    view.detailed = !view.detailed;
                    cx.notify();
                }))
        });
        div()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x(t.scaled(6.))
                    .child(
                        div()
                            .max_w_full()
                            .child(words("new-run-summary", "", &outline.summary)),
                    )
                    .children(toggle),
            )
            .children(target.filter(|_| detailed).map(|target| details(target, t)))
            .child(
                div()
                    .mt(t.scaled(10.))
                    .child(
                        self.kept
                            .rail
                            .note(route_rail("new-run", &outline.stops, t)),
                    ),
            )
    }

    fn recent_runs(&mut self, run: &NewRun, t: &DesktopTheme, cx: &Context<Self>) -> Option<Div> {
        let recent = run.recent_runs();
        if recent.is_empty() {
            return None;
        }
        let rows: Vec<AnyElement> = recent
            .into_iter()
            .enumerate()
            .map(|(at, recent)| {
                let id = SharedString::from(format!("new-run-recent-{at}"));
                let selector = id.to_string();
                let handle = self.handle(&id, cx);
                let picked = recent.clone();
                div()
                    .id(id)
                    .role(Role::Button)
                    .aria_label(recent.request.clone())
                    .aria_description(recent.workflow.clone())
                    .debug_selector(move || selector.clone())
                    .track_focus(&handle)
                    .min_h(t.scaled(42.))
                    .px(t.scaled(6.))
                    .flex()
                    .items_center()
                    .gap(t.scaled(16.))
                    .border_t_1()
                    .border_color(t.border_subtle())
                    .cursor_pointer()
                    .hover(|row| row.bg(t.control_highlight()).text_color(t.ink_primary()))
                    .focus_visible(|row| row.shadow(focus_ring(t)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(first_line(&recent.request))),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(t.scaled(13.))
                            .text_color(t.ink_muted())
                            .child(SharedString::from(recent.workflow.clone())),
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.act(Action::PickRecent(picked.clone()), cx);
                    }))
                    .into_any_element()
            })
            .collect();
        Some(
            div()
                .mt(t.scaled(34.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(t.scaled(6.))
                        .pb(t.scaled(6.))
                        .text_size(t.scaled(13.))
                        .line_height(t.scaled(20.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.ink_primary())
                        .child(RECENT_RUNS),
                )
                .children(rows),
        )
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_string()
}

/// Where the run may write and in what repository.
fn details(target: &RunTargetView, t: &DesktopTheme) -> Div {
    let protected = target.protected_paths.join(", ");
    let rows = [
        ("Writes", Some(writes(target))),
        ("Protected", (!protected.is_empty()).then_some(protected)),
        ("Repository", Some(repository(target))),
    ];
    div()
        .mt(t.scaled(8.))
        .flex()
        .flex_col()
        .gap(t.scaled(2.))
        .children(rows.into_iter().filter_map(|(name, said)| {
            let said = said?;
            Some(
                div()
                    .flex()
                    .gap(t.scaled(14.))
                    .child(div().w(t.scaled(72.)).flex_shrink_0().child(name))
                    .child(
                        div()
                            .id(name)
                            .role(Role::Label)
                            .aria_label(format!("{name}: {said}"))
                            .flex_1()
                            .min_w_0()
                            .text_color(t.ink_body())
                            .child(SharedString::from(said)),
                    ),
            )
        }))
}

fn writes(target: &RunTargetView) -> String {
    let named = match target.writable_paths.as_slice() {
        [] if target.dynamic_scope => return "Selected at runtime".to_string(),
        [] => return "Nothing".to_string(),
        paths if paths.iter().any(|path| path == "**") => "Any file in its worktree".to_string(),
        paths => paths.join(", "),
    };
    if target.dynamic_scope {
        format!("{named} + runtime paths")
    } else {
        named
    }
}

fn repository(target: &RunTargetView) -> String {
    match &target.repository {
        Some(repository) => repository.clone(),
        None => {
            let id = target.repository_id.as_str();
            let hex = id.strip_prefix("sha256:").unwrap_or(id);
            let short: String = hex.chars().take(12).collect();
            format!("Local · {short}")
        }
    }
}
