//! `provider.models`, for every place of the app that shows the models of the providers.
//!
//! [`yunta_render::model_picker::ModelLists`] says when to ask and with what, so nothing here asks
//! on its own.

use crate::workspace::ConfigScope;
use gpui::{App, Context};
use yunta_protocol::methods::{ConfigGetParams, Method, ModelRefresh, ProviderModelsParams};
use yunta_protocol::views::{ConfigGetResult, ProviderModelsView};
use yunta_render::next_model::NextModel;
use yunta_render::project_runners::ProjectRunners;

use super::DaemonConnection;
use crate::next_model::StoppedPlace;
use crate::preview;

impl DaemonConnection {
    /// Asks the daemon the app is on for the models of its providers, and gives `take` the
    /// answer: `None` when there is none, or when it is of a daemon the app left. `take` never
    /// runs inside this call, so a view can ask while it changes.
    pub(crate) fn list_models(
        &self,
        refresh: ModelRefresh,
        cx: &mut Context<Self>,
        take: impl FnOnce(Option<Vec<ProviderModelsView>>, &mut App) + 'static,
    ) {
        let store = self.store.read(cx);
        let daemon = store.active_daemon.id.clone();
        let sample =
            (store.active_daemon.is_preview).then(|| preview::models::lists(store.clock.now()));
        let answer = (sample.is_none() && !self.is_switching()).then(|| {
            let params = ProviderModelsParams { refresh };
            self.ask::<Vec<ProviderModelsView>, _>(Method::ProviderModels, params)
        });
        cx.spawn(async move |conn, cx| {
            let lists = match answer {
                Some(answer) => answer.await.ok(),
                None => sample,
            };
            cx.update(|cx| {
                // The connection lives as long as the app.
                let Some(conn) = conn.upgrade() else { return };
                let stayed = conn.read(cx).store.read(cx).active_daemon.id == daemon;
                take(lists.filter(|_| stayed), cx);
            });
        })
        .detach();
    }

    /// Someone comes to a page that shows every model, or `looks_for_new` ones from it.
    pub(crate) fn read_provider_models(&self, looks_for_new: bool, cx: &mut Context<Self>) {
        let ask = self.store.update(cx, |s, cx| {
            cx.notify();
            if looks_for_new {
                s.provider_models.look_for_new()
            } else {
                s.provider_models.opened()
            }
        });
        if let Some(refresh) = ask {
            self.ask_provider_models(refresh, cx);
        }
    }

    /// Reads the runners of the project the app is on, for who writes a workflow.
    pub(crate) fn read_project_runners(&self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let project = store.new_run_place().project;
        if store.active_daemon.is_preview {
            let runners = preview::models::project_runners();
            self.store.update(cx, |s, cx| {
                s.project_runners = Some(runners);
                cx.notify();
            });
            return;
        }
        if self.is_switching() {
            return;
        }
        let daemon = store.active_daemon.id.clone();
        let params = ConfigGetParams {
            scope: None,
            project: project.clone(),
        };
        let answer = self.ask::<ConfigGetResult, _>(Method::ConfigGet, params);
        let store = self.store.clone();
        cx.spawn(async move |_, cx| {
            let answer = answer.await;
            cx.update(|cx| {
                store.update(cx, |s, cx| {
                    let stayed =
                        s.active_daemon.id == daemon && s.new_run_place().project == project;
                    if !stayed {
                        return;
                    }
                    s.project_runners = match answer {
                        Ok(ConfigGetResult::Resolved(config)) => {
                            Some(ProjectRunners::new(project, *config))
                        }
                        // Without them the inspector says the names alone.
                        Ok(ConfigGetResult::Source(_)) | Err(_) => None,
                    };
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Opens the runners of the project in Settings.
    pub(crate) fn open_runners(&self, cx: &mut Context<Self>) {
        self.store.update(cx, |s, _| s.settings_at_runners = true);
        self.open_settings(ConfigScope::Project, cx);
    }

    fn ask_provider_models(&self, refresh: ModelRefresh, cx: &mut Context<Self>) {
        let connection = cx.weak_entity();
        self.list_models(refresh, cx, move |lists, cx| {
            // best-effort: the connection lives as long as the app.
            let _ = connection.update(cx, |conn, cx| {
                let next = conn.store.update(cx, |s, cx| {
                    cx.notify();
                    match lists {
                        Some(lists) => s.provider_models.listed(refresh, lists),
                        None => {
                            s.provider_models.unanswered(refresh);
                            None
                        }
                    }
                });
                if let Some(refresh) = next {
                    conn.ask_provider_models(refresh, cx);
                }
            });
        });
    }

    /// A stopped session a person can go on from is on screen at `place`.
    pub(crate) fn follow_stopped(&self, place: &StoppedPlace, cx: &mut Context<Self>) {
        let ask = self.store.update(cx, |s, _| s.follow_stopped(place));
        if let Some(refresh) = ask {
            self.ask_next_models(place.clone(), refresh, cx);
            self.load_provider_statuses(cx);
        }
    }

    /// Takes a `step` with the model the session at `place` goes on with.
    pub(crate) fn step_next_model(
        &self,
        place: &StoppedPlace,
        cx: &mut Context<Self>,
        step: impl FnOnce(&mut NextModel) -> Option<ModelRefresh>,
    ) {
        let ask = self.store.update(cx, |s, cx| {
            cx.notify();
            s.step_next_model(place, step)
        });
        if let Some(refresh) = ask {
            self.ask_next_models(place.clone(), refresh, cx);
        }
    }

    fn ask_next_models(&self, place: StoppedPlace, refresh: ModelRefresh, cx: &mut Context<Self>) {
        let connection = cx.weak_entity();
        self.list_models(refresh, cx, move |lists, cx| {
            // best-effort: the connection lives as long as the app.
            let _ = connection.update(cx, |conn, cx| {
                let next = conn.store.update(cx, |s, cx| {
                    cx.notify();
                    s.next_models_listed(&place, refresh, lists)
                });
                if let Some(refresh) = next {
                    conn.ask_next_models(place, refresh, cx);
                }
            });
        });
    }
}
