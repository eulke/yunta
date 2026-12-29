//! `provider.quotas` and `provider.prices` for the Providers page, and the price a person sets of
//! their own.
//!
//! A price is a line of the person's own configuration, so setting one reads that layer, edits it
//! and saves it with the check and the revision of any other save. A draft open in Settings is left
//! as it is, and its own save finds the revision that changed.

use gpui::{App, Context};
use yunta_domain::settings::{ConfigEdit, ConfigForm};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    ConfigEditParams, ConfigGetParams, ConfigSaveParams, Method, ProviderPricesParams,
    ProviderQuotasParams, Refresh,
};
use yunta_protocol::usage::{ProviderPricesView, ProviderQuotasView};
use yunta_protocol::views::{ConfigGetResult, ExpectedRevision};

use serde_json::{json, Value};
use std::sync::Arc;

use super::{save_checked_layer, DaemonConnection, DesktopTransport};
use crate::errors::{decode_protocol_error, present_protocol_inline, task_failed_message};
use crate::plans_and_prices::{PlansAndPrices, Question};
use crate::preview;
use crate::workspace::ConfigScope;

impl DaemonConnection {
    /// The Providers page comes up: what the daemon kept, and what is old read again.
    pub(crate) fn read_plans_and_prices(&self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let project = store.new_run_place().project;
        let now = store.clock.now();
        let is_preview = store.active_daemon.is_preview;
        self.store.update(cx, |s, cx| {
            s.plans_and_prices.opened(project.as_ref());
            if is_preview && s.plans_and_prices.prices.answer.is_none() {
                let page = &mut s.plans_and_prices;
                page.plans_answered(Question::WhatIsOld, Ok(preview::usage::quotas(now)));
                page.prices_answered(Question::WhatIsOld, Ok(preview::usage::prices(now)));
            }
            cx.notify();
        });
        if is_preview {
            return;
        }
        for (question, refresh) in [
            (Question::WhatIsKept, Refresh::Never),
            (Question::WhatIsOld, Refresh::WhenOld),
        ] {
            let params = ProviderQuotasParams {
                project: project.clone(),
                refresh,
            };
            self.ask_for_page(
                Method::ProviderQuotas,
                params,
                cx,
                move |page, answer: Result<ProviderQuotasView, String>| {
                    page.plans_answered(question, answer);
                },
            );
            self.ask_prices(question, refresh, cx);
        }
    }

    /// Downloads the published prices again, for a person who asked for it.
    pub(crate) fn update_prices(&self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        if store.plans_and_prices.updating {
            return;
        }
        let now = store.clock.now();
        let is_preview = store.active_daemon.is_preview;
        self.store.update(cx, |s, cx| {
            let page = &mut s.plans_and_prices;
            page.updating = !is_preview;
            if let Some(prices) = page.prices.answer.as_mut().filter(|_| is_preview) {
                prices.updated_at = Some(now);
            }
            cx.notify();
        });
        if !is_preview {
            self.ask_prices(Question::WhatIsOld, Refresh::Now, cx);
        }
    }

    fn ask_prices(&self, question: Question, refresh: Refresh, cx: &mut Context<Self>) {
        let params = ProviderPricesParams {
            project: self.store.read(cx).new_run_place().project,
            refresh,
        };
        self.ask_for_page(
            Method::ProviderPrices,
            params,
            cx,
            move |page, answer: Result<ProviderPricesView, String>| {
                page.prices_answered(question, answer);
                if refresh == Refresh::Now {
                    page.updating = false;
                }
            },
        );
    }

    /// Asks for what the page shows, and gives `take` the answer unless the app left the daemon or
    /// the project it is of.
    fn ask_for_page<
        T: serde::de::DeserializeOwned + Send + 'static,
        P: serde::Serialize + 'static,
    >(
        &self,
        method: Method,
        params: P,
        cx: &mut Context<Self>,
        take: impl FnOnce(&mut PlansAndPrices, Result<T, String>) + 'static,
    ) {
        let store = self.store.read(cx);
        let daemon = store.active_daemon.id.clone();
        let project = store.new_run_place().project;
        let answer = self.ask::<T, _>(method, params);
        let store = self.store.clone();
        cx.spawn(async move |_, cx| {
            let answer = answer
                .await
                .map_err(|error| present_protocol_inline(&error));
            cx.update(|cx| {
                store.update(cx, |s, cx| {
                    let stayed =
                        s.active_daemon.id == daemon && s.plans_and_prices.is_of(project.as_ref());
                    if stayed {
                        take(&mut s.plans_and_prices, answer);
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    /// Writes `rate` as the person's own price of `model`, and gives `done` why it could not. Also
    /// an answer that is at hand comes after this call, because who asks is being updated in it.
    pub(crate) fn set_price(
        &self,
        model: String,
        rate: Value,
        cx: &mut Context<Self>,
        done: impl FnOnce(Result<(), String>, &mut App) + 'static,
    ) {
        let store = self.store.read(cx);
        if store.active_daemon.is_preview {
            let set = self.store.update(cx, |s, cx| {
                cx.notify();
                let prices = s.plans_and_prices.prices.answer.as_mut();
                prices.map_or(Ok(()), |prices| {
                    preview::usage::set_price(prices, &model, &rate)
                })
            });
            cx.defer(move |cx| done(set, cx));
            return;
        }
        if !store.can_edit_config(ConfigScope::Person) || self.is_switching() {
            let refusal = "Your role on this daemon cannot write your configuration.";
            cx.defer(move |cx| done(Err(refusal.to_owned()), cx));
            return;
        }
        let daemon = store.active_daemon.id.clone();
        let transport = Arc::clone(&self.transport);
        let generation = transport.current_generation();
        let call = self.runtime.spawn(async move {
            let edit = ConfigEdit::Set {
                path: ["prices", "models", &model].map(String::from).to_vec(),
                value: rate,
            };
            save_edit(transport.as_ref(), generation, edit).await
        });
        cx.spawn(async move |conn, cx| {
            let answer = match call.await {
                Ok(answer) => answer.map_err(|error| present_protocol_inline(&error)),
                Err(error) => Err(task_failed_message("saving the price", &error)),
            };
            cx.update(|cx| {
                // The connection lives as long as the app.
                let Some(conn) = conn.upgrade() else { return };
                conn.update(cx, |conn, cx| {
                    let stayed = conn.store.read(cx).active_daemon.id == daemon;
                    if answer.is_ok() && stayed {
                        conn.price_was_set(cx);
                    }
                });
                done(answer, cx);
            });
        })
        .detach();
    }

    /// What costs what changed, for every screen that shows it.
    fn price_was_set(&self, cx: &mut Context<Self>) {
        self.store.update(cx, |s, _| s.recheck_new_runs());
        self.ask_prices(Question::WhatIsOld, Refresh::WhenOld, cx);
        let store = self.store.read(cx);
        let editor = store.config_editors.get(&ConfigScope::Person);
        if editor.is_some_and(|editor| !editor.is_dirty() && !editor.saving) {
            self.load_config_scope(ConfigScope::Person, cx);
        }
    }
}

/// Saves `edit` in the configuration of the person.
async fn save_edit(
    transport: &dyn DesktopTransport,
    generation: u64,
    edit: ConfigEdit,
) -> Result<(), ProtocolError> {
    let scope = ConfigScope::Person.api_scope().to_owned();
    let file = transport
        .invoke_for_generation(
            generation,
            Method::ConfigGet,
            json!(ConfigGetParams {
                scope: Some(scope.clone()),
                project: None,
            }),
        )
        .await?;
    let file = match serde_json::from_value(file).map_err(|error| decode_protocol_error(&error))? {
        ConfigGetResult::Source(file) => file,
        ConfigGetResult::Resolved(_) => {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("decode"),
                "The daemon did not return your configuration.",
            ))
        }
    };
    let params = ConfigEditParams {
        scope: scope.clone(),
        source: file.source,
        edits: vec![edit],
        project: None,
    };
    let edited = transport
        .invoke_for_generation(generation, Method::ConfigEdit, json!(params))
        .await?;
    let edited: ConfigForm =
        serde_json::from_value(edited).map_err(|error| decode_protocol_error(&error))?;
    let layer = ConfigSaveParams {
        scope,
        source: edited.source,
        expected: match file.revision {
            Some(sha256) => ExpectedRevision::Revision { sha256 },
            None => ExpectedRevision::Absent,
        },
        project: None,
    };
    save_checked_layer(transport, generation, layer).await?;
    Ok(())
}
