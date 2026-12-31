//! `provider.models`, for New run, Settings and the canvas of a workflow. The window of a run asks
//! for itself, with the rest of what it reads: see `connection::run_window`.
//!
//! [`yunta_render::model_picker::ModelLists`] says when to ask and with what, so nothing here asks
//! on its own.

use gpui::{App, Context};
use yunta_domain::id::RunId;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{ConfigGetParams, Method, ProviderModelsParams, Refresh};
use yunta_protocol::views::{ConfigGetResult, ProviderModelsView};
use yunta_render::project_agent_profiles::ProjectAgentProfiles;

use super::DaemonConnection;
use crate::preview;
use crate::workspace::{ConfigScope, SettingsAt, StatusNotice};

/// Outcome of asking a daemon for its provider models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelsOutcome {
    /// Models returned for the active daemon.
    Listed(Vec<ProviderModelsView>),
    /// Real RPC failure on the active daemon (never a stale-daemon discard).
    Failed(ProtocolError),
    /// Discarded because the user switched daemons before or during the request.
    StaleDaemon,
}

impl DaemonConnection {
    /// Asks the daemon the app is on for the models of its providers, and gives `take` the
    /// [`ModelsOutcome`]: distinguishing a real RPC failure on the active daemon from a
    /// stale-daemon discard when the app left. `take` never runs inside this call, so a view can
    /// ask while it changes.
    pub(crate) fn list_models(
        &self,
        refresh: Refresh,
        cx: &mut Context<Self>,
        take: impl FnOnce(ModelsOutcome, &mut App) + 'static,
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
            let outcome = match (sample, answer) {
                (Some(lists), _) => Ok(lists),
                (None, Some(answer)) => answer.await,
                (None, None) => {
                    cx.update(|cx| take(ModelsOutcome::StaleDaemon, cx));
                    return;
                }
            };
            cx.update(|cx| {
                // The connection lives as long as the app.
                let Some(conn) = conn.upgrade() else { return };
                let stayed = conn.read(cx).store.read(cx).active_daemon.id == daemon;
                let models_outcome = if !stayed {
                    ModelsOutcome::StaleDaemon
                } else {
                    match outcome {
                        Ok(lists) => ModelsOutcome::Listed(lists),
                        Err(err) => ModelsOutcome::Failed(err),
                    }
                };
                take(models_outcome, cx);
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

    /// Reads the agent profiles of the project the app is on, for who writes a workflow.
    pub(crate) fn read_project_agent_profiles(&self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let project = store.new_run_place().project;
        if store.active_daemon.is_preview {
            let agent_profiles = preview::models::project_agent_profiles();
            self.store.update(cx, |s, cx| {
                s.project_agent_profiles = Some(agent_profiles);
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
                    s.project_agent_profiles = match answer {
                        Ok(ConfigGetResult::Resolved(config)) => {
                            Some(ProjectAgentProfiles::new(project, *config))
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

    /// Opens the agent profiles of the chosen layer in Settings.
    pub(crate) fn open_agent_profiles(&self, scope: ConfigScope, cx: &mut Context<Self>) {
        self.open_settings_at(scope, SettingsAt::AgentProfiles, cx);
    }

    /// Opens the list of who takes over from `agent_profile` in Settings, for the project of `run`.
    pub(crate) fn open_fallbacks(
        &self,
        run: &RunId,
        agent_profile: String,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.read(cx);
        let target = store.runs.iter().find(|held| held.id == *run);
        let target = target.and_then(|run| run.target.as_ref());
        let on = target.and_then(|it| Some((it.workspace.clone()?, it.project_id.clone())));
        let place = store.new_run_place();
        if let Some((workspace, project)) =
            on.filter(|on| place.workspace.clone().zip(place.project.clone()).as_ref() != Some(on))
        {
            self.select_workspace(Some(workspace), Some(project), cx);
        }
        self.open_settings_at(
            ConfigScope::Project,
            SettingsAt::FallbacksOf(agent_profile),
            cx,
        );
    }

    fn open_settings_at(&self, scope: ConfigScope, at: SettingsAt, cx: &mut Context<Self>) {
        self.store.update(cx, |s, _| s.settings_at = Some(at));
        self.open_settings(scope, cx);
    }

    fn ask_provider_models(&self, refresh: Refresh, cx: &mut Context<Self>) {
        let connection = cx.weak_entity();
        self.list_models(refresh, cx, move |outcome, cx| {
            // best-effort: the connection lives as long as the app.
            let _ = connection.update(cx, |conn, cx| {
                let next = conn.store.update(cx, |s, cx| {
                    cx.notify();
                    match outcome {
                        ModelsOutcome::Listed(lists) => s.provider_models.listed(refresh, lists),
                        ModelsOutcome::Failed(err) => {
                            s.status_notice = Some(StatusNotice::of_protocol_error(&err));
                            s.provider_models.unanswered(refresh);
                            None
                        }
                        ModelsOutcome::StaleDaemon => None,
                    }
                });
                if let Some(refresh) = next {
                    conn.ask_provider_models(refresh, cx);
                }
            });
        });
    }
}
