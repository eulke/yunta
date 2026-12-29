//! The calls a New run screen makes, and the way of each answer back to the screen that asked.
//!
//! [`DaemonConnection`] observes the store, and [`DaemonConnection::attend_new_run`] sends what a
//! screen asks for after a change. An answer goes to the [`NewRunPlace`] it was asked for, never
//! to the one on screen: a person can change project, or daemon, while a call is in flight. A
//! call names the daemon generation it was made on, so no other daemon ever receives it.
//!
//! An answer can move what the box shows, and with it the control a person is pressing. So an
//! answer waits while a control of the box is held down, see [`DaemonConnection::press_new_run`].

use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use gpui::{App, Context};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::json;
use yunta_domain::id::RunId;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    Method, ProjectParams, Refresh, RunPreflightParams, RunStartParams, RunStartResult,
    WorkflowUsageParams,
};
use yunta_protocol::usage::WorkflowUsageView;
use yunta_protocol::views::{PreflightReport, ProjectView, ProviderModelsView};
use yunta_render::new_run::{Action, Call, Question, Reaction, Remedy};

use super::models::ModelsOutcome;
use super::{daemon_switched_err, DaemonConnection};
use crate::errors::{decode_protocol_error, task_failed_protocol_error};
use crate::new_run::{NewRunPlace, StartAccess};
use crate::preview;
use crate::run_window::RunPlace;
use crate::workspace::{ConnectionState, FactorySection, StatusNotice};

impl DaemonConnection {
    /// Tells the New run screen on show what changed, and sends what it asks for.
    pub(super) fn attend_new_run(&self, cx: &mut Context<Self>) {
        if *self.new_run_pressed.borrow() {
            if self.store.read(cx).shows_new_run() {
                return;
            }
            // The control went away with its screen, and no window hears its release any more.
            self.new_run_pressed.send_replace(false);
        }
        let Some(attended) = self.store.update(cx, |s, _| s.attend_new_run()) else {
            return;
        };
        let told = !attended.reactions.is_empty();
        for reaction in attended.reactions {
            self.follow_new_run(&attended.place, reaction, cx);
        }
        if attended.reads_project {
            self.read_new_run_project(attended.place, cx);
        }
        if told {
            self.store.update(cx, |_, cx| cx.notify());
        }
    }

    /// Opens the New run screen in the main window. In a window that `shows_it`, it only puts the
    /// person back in what the screen asks them to write.
    pub fn open_new_run(&self, shows_it: bool, cx: &mut Context<Self>) {
        let on_show = self.store.read(cx).shows_new_run();
        if !shows_it {
            self.open_section(FactorySection::NewRun, cx);
        }
        if on_show {
            self.act_on_new_run(Action::Open, cx);
        }
    }

    /// Takes one step of a person on the New run screen. A person who may not start there can
    /// still write and choose, and `Check again` asks the daemon how things stand.
    pub fn act_on_new_run(&self, action: Action, cx: &mut Context<Self>) {
        let starts = action.starts();
        if self.store.read(cx).start_access() != StartAccess::Granted {
            if action == Action::Take(Remedy::CheckAgain) {
                self.refresh_all(cx);
                return;
            }
            if starts {
                return;
            }
        }
        if starts && self.reject_if_switching("run.start", cx) {
            return;
        }
        let (place, reaction) = self.store.update(cx, |s, cx| {
            cx.notify();
            (s.new_run_place(), s.act_on_new_run(action))
        });
        self.follow_new_run(&place, reaction, cx);
    }

    /// A person presses a control of the box, or lets it go. Answers wait in between, so the
    /// control that takes the click is the one under the pointer when the press began.
    pub fn press_new_run(&self, pressed: bool, cx: &mut Context<Self>) {
        if self.new_run_pressed.send_replace(pressed) && !pressed {
            self.attend_new_run(cx);
        }
    }

    /// Opens the New run screen on the correction of `source`, or back on the project selected.
    pub fn correct_run(&self, source: Option<RunId>, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let stands = source.as_ref().is_none_or(|id| {
            store.connection_state == ConnectionState::Connected
                && (store.runs.iter())
                    .find(|run| run.id == *id)
                    .is_some_and(|run| store.can_follow(run))
        });
        if store.init_submitting || !stands {
            return;
        }
        // What setting up the other project would write has no reader any more.
        self.init_preview_seq.fetch_add(1, Ordering::AcqRel);
        self.store.update(cx, |s, cx| {
            match &source {
                Some(source) => s.correct_run(source),
                None => s.leave_correction(),
            }
            s.open_factory_tab(FactorySection::NewRun);
            cx.notify();
        });
    }

    fn follow_new_run(&self, place: &NewRunPlace, reaction: Reaction, cx: &mut Context<Self>) {
        let Reaction { send, focus } = reaction;
        if let Some(focus) = focus {
            self.store.update(cx, |s, cx| {
                s.focus_new_run(place, focus);
                cx.notify();
            });
        }
        for call in send {
            match call {
                Call::Preflight { question, params } => {
                    self.check_new_run(place.clone(), question, *params, cx);
                }
                Call::Start(params) => self.start_new_run(place.clone(), *params, cx),
                Call::ListModels(params) => {
                    self.list_new_run_models(place.clone(), params.refresh, cx);
                }
                Call::ReadUsage(params) => self.read_workflow_usage(place.clone(), params, cx),
            }
        }
    }

    fn read_workflow_usage(
        &self,
        place: NewRunPlace,
        params: WorkflowUsageParams,
        cx: &mut Context<Self>,
    ) {
        let workflow = params.workflow.clone();
        if self.store.read(cx).active_daemon.is_preview {
            let usage = preview::new_run::usage(&workflow, self.store.read(cx).clock.now());
            self.take_workflow_usage(&place, &workflow, Some(usage), cx);
            return;
        }
        if !self.is_on_daemon(&place, cx) {
            self.take_workflow_usage(&place, &workflow, None, cx);
            return;
        }
        let answer = self.ask::<WorkflowUsageView, _>(Method::WorkflowUsage, params);
        cx.spawn(async move |conn, cx| {
            // The limit is written without it, and opening it asks again.
            let usage = answer.await.ok();
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| {
                conn.take_workflow_usage(&place, &workflow, usage, cx);
            });
        })
        .detach();
    }

    fn take_workflow_usage(
        &self,
        place: &NewRunPlace,
        workflow: &str,
        usage: Option<WorkflowUsageView>,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |s, cx| {
            s.new_run_usage_read(place, workflow, usage);
            cx.notify();
        });
    }

    fn list_new_run_models(&self, place: NewRunPlace, refresh: Refresh, cx: &mut Context<Self>) {
        if !self.is_on_daemon(&place, cx) {
            self.take_new_run_models(&place, refresh, None, cx);
            return;
        }
        let connection = cx.weak_entity();
        self.list_models(refresh, cx, move |outcome, cx| {
            // best-effort: the connection lives as long as the app.
            let _ = connection.update(cx, |conn, cx| match outcome {
                ModelsOutcome::Listed(lists) => {
                    conn.take_new_run_models(&place, refresh, Some(lists), cx);
                }
                ModelsOutcome::Failed(err) => {
                    if conn.is_on_daemon(&place, cx) {
                        conn.store.update(cx, |s, cx| {
                            s.status_notice = Some(StatusNotice::of_protocol_error(&err));
                            cx.notify();
                        });
                    }
                    conn.take_new_run_models(&place, refresh, None, cx);
                }
                ModelsOutcome::StaleDaemon => {
                    conn.take_new_run_models(&place, refresh, None, cx);
                }
            });
        });
    }

    fn take_new_run_models(
        &self,
        place: &NewRunPlace,
        refresh: Refresh,
        lists: Option<Vec<ProviderModelsView>>,
        cx: &mut Context<Self>,
    ) {
        let reaction = self.store.update(cx, |s, cx| {
            cx.notify();
            s.new_run_models_listed(place, refresh, lists)
        });
        self.follow_new_run(place, reaction, cx);
    }

    fn check_new_run(
        &self,
        place: NewRunPlace,
        question: Question,
        params: RunPreflightParams,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.read(cx);
        if store.start_access() != StartAccess::Granted || self.is_switching() {
            self.store
                .update(cx, |s, _| s.new_run_check_withheld(&place, question));
            return;
        }
        if store.active_daemon.is_preview {
            let report = preview::new_run::report(&params, self.store.read(cx).clock.now());
            self.take_new_run_check(&place, question, Ok(report), cx);
            return;
        }
        let answer = self.ask::<PreflightReport, _>(Method::RunPreflight, params);
        cx.spawn(async move |conn, cx| {
            let answer = answer.await;
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| {
                let maintained =
                    matches!(&answer, Err(error) if error.rule.as_deref() == Some("migration_required"));
                conn.take_new_run_check(&place, question, answer, cx);
                conn.preview_new_run_setup(&place, cx);
                if maintained && conn.is_on_daemon(&place, cx) {
                    conn.refresh_all(cx);
                }
            });
        })
        .detach();
    }

    fn take_new_run_check(
        &self,
        place: &NewRunPlace,
        question: Question,
        answer: Result<PreflightReport, ProtocolError>,
        cx: &mut Context<Self>,
    ) {
        let reaction = self.store.update(cx, |s, cx| {
            cx.notify();
            s.new_run_checked(place, question, answer)
        });
        self.follow_new_run(place, reaction, cx);
    }

    fn start_new_run(&self, place: NewRunPlace, params: RunStartParams, cx: &mut Context<Self>) {
        // A correction goes out on an answer, and the person can leave its daemon meanwhile.
        if self.is_switching() || !self.is_on_daemon(&place, cx) {
            self.refuse_new_run(&place, daemon_switched_err("before the run started"), cx);
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            let words = format!(
                "Preview mode: connect to a daemon to start `{}`",
                params.run.workflow
            );
            let error = ProtocolError::new(ErrorCode::Unavailable, Some("preview"), words);
            self.refuse_new_run(&place, error, cx);
            return;
        }
        let answer = self.ask::<RunStartResult, _>(Method::RunStart, params);
        cx.spawn(async move |conn, cx| {
            let answer = answer.await;
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| match answer {
                Ok(started) => conn.show_started_run(&place, started, cx),
                Err(error) => conn.refuse_new_run(&place, error, cx),
            });
        })
        .detach();
    }

    fn show_started_run(
        &self,
        place: &NewRunPlace,
        started: RunStartResult,
        cx: &mut Context<Self>,
    ) {
        let RunStartResult { run, warnings } = started;
        let here = self.is_on_daemon(place, cx);
        let shown = self.store.update(cx, |s, cx| {
            cx.notify();
            let id = run.id.clone();
            let is_gone = here && !s.take_awaited_run(run);
            let (waited, new) = s.new_run_started(place, warnings);
            if is_gone {
                return false;
            }
            let began = RunPlace {
                daemon: place.daemon.clone(),
                run: id.clone(),
            };
            s.run_began_with(began, &new);
            let shows = here && waited;
            if shows {
                s.show_run_for_new_run(&id, cx.background_executor().now());
            }
            shows
        });
        if shown {
            self.sync_active_session_data(cx);
        }
    }

    fn refuse_new_run(&self, place: &NewRunPlace, error: ProtocolError, cx: &mut Context<Self>) {
        let maintained = error.rule.as_deref() == Some("migration_required");
        let notice = StatusNotice::of_protocol_error(&error);
        let (reaction, there) = self.store.update(cx, |s, cx| {
            cx.notify();
            let (reaction, there) = s.new_run_refused(place, error);
            // The screen says it to a person who is there.
            if !there {
                s.status_notice = Some(notice.clone());
            }
            (reaction, there)
        });
        self.follow_new_run(place, reaction, cx);
        self.preview_new_run_setup(place, cx);
        if maintained && self.is_on_daemon(place, cx) {
            self.refresh_all_with_notice((!there).then_some(notice), cx);
        }
    }

    fn read_new_run_project(&self, place: NewRunPlace, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.new_run_project_read(&place, preview::new_run::project());
                cx.notify();
            });
            return;
        }
        let params = ProjectParams {
            name: place.project.clone(),
            path: None,
            force: false,
        };
        let answer = self.ask::<ProjectView, _>(Method::ProjectGet, params);
        cx.spawn(async move |conn, cx| {
            // A project that cannot be read leaves the title without its branches, and the check
            // of the same project says why.
            let Ok(project) = answer.await else {
                return;
            };
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| {
                conn.store.update(cx, |s, cx| {
                    s.new_run_project_read(&place, project);
                    cx.notify();
                });
                conn.preview_new_run_setup(&place, cx);
            });
        })
        .detach();
    }

    /// Shows an administrator what setting the project up would write, once the screen says the
    /// project has no configuration.
    fn preview_new_run_setup(&self, place: &NewRunPlace, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        if store.new_run_place() == *place
            && store.new_run_needs_setup()
            && store.is_admin()
            && store.init_preview.is_none()
            && !store.init_preview_loading
        {
            self.preview_project_init(cx);
        }
    }

    fn is_on_daemon(&self, place: &NewRunPlace, cx: &App) -> bool {
        self.store.read(cx).active_daemon.id == place.daemon
    }

    /// Sends `method` to the daemon the app is on. What it returns waits for the answer, and for
    /// a person to let go of the box of New run.
    pub(super) fn ask<T: DeserializeOwned + Send + 'static, P: Serialize>(
        &self,
        method: Method,
        params: P,
    ) -> impl Future<Output = Result<T, ProtocolError>> + use<T, P> {
        let transport = Arc::clone(&self.transport);
        let generation = transport.current_generation();
        let params = json!(params);
        let call = self.runtime.spawn(async move {
            let value = transport
                .invoke_for_generation(generation, method, params)
                .await?;
            serde_json::from_value::<T>(value).map_err(|error| decode_protocol_error(&error))
        });
        let mut pressed = self.new_run_pressed.subscribe();
        async move {
            let answer = call
                .await
                .unwrap_or_else(|error| Err(task_failed_protocol_error(method.name(), &error)));
            // best-effort: an error says the connection is gone, and nothing is held down any more.
            let _ = pressed.wait_for(|pressed| !pressed).await;
            answer
        }
    }
}
