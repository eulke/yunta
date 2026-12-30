//! Shared settings use the owner supplied by the daemon. A revision covers
//! both the source and the affected projects. The next write can only use a
//! revision read back for exactly what the person just reviewed.

use super::*;
use yunta_domain::id::Digest;
use yunta_domain::settings::SettingsOwner;
use yunta_protocol::methods::{AckResult, EmptyParams};
use yunta_protocol::settings::{
    SaveSettingsParams, SettingsDirectory, SettingsParams, SharedSettingsSource,
};

impl DaemonConnection {
    /// Refresh permissions on entry. Keep drafts for owners the caller can still manage.
    pub(crate) fn read_settings_directory(&self, discard: bool, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        if store.active_daemon.is_preview || store.maintenance_reason.is_some() {
            return;
        }
        let scope = ConfigScope::Shared;
        let at = store.config_scope_seq(scope);
        let epoch = self.epoch.load(Ordering::Acquire);
        let request = self.store.update(cx, |s, cx| {
            s.owners.delivery.close();
            s.owners.loading = true;
            s.owners.sequence += 1;
            cx.notify();
            s.owners.sequence
        });
        let result = self.ask::<SettingsDirectory, _>(Method::SettingsList, EmptyParams {});
        cx.spawn(async move |entity, cx| {
            let directory = result.await;
            // best-effort: closing the last window drops the connection.
            let _ = entity.update(cx, |conn, cx| {
                if conn.epoch.load(Ordering::Acquire) != epoch
                    || conn.store.read(cx).owners.sequence != request
                {
                    return;
                }
                let read = conn.store.update(cx, |s, cx| {
                    s.owners.loading = false;
                    cx.notify();
                    match directory {
                        Ok(directory) => s.install_directory(directory),
                        Err(error) => {
                            if access_denied(&error) {
                                s.install_directory(SettingsDirectory { items: Vec::new() });
                            }
                            s.owners.error = Some(present_protocol_inline(&error));
                            return false;
                        }
                    }
                    s.active_settings_scope == scope
                });
                if read {
                    conn.read_defaults(
                        discard && at == conn.store.read(cx).config_scope_seq(scope),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(crate) fn read_defaults(&self, discard: bool, cx: &mut Context<Self>) {
        let scope = ConfigScope::Shared;
        let store = self.store.read(cx);
        let Some(owner) = store.owners.managed().cloned() else {
            return;
        };
        if store.active_daemon.is_preview || store.maintenance_reason.is_some() {
            return;
        }
        if let Some(editor) = store.config_editors.get(&scope) {
            if editor.saving {
                return;
            }
            if !discard && (editor.is_dirty() || editor.conflict_notice.is_some()) {
                self.preview_settings(scope, cx);
                return;
            }
        }
        let seq = self.store.update(cx, |s, _| s.bump_config_scope_seq(scope));
        let epoch = self.epoch.load(Ordering::Acquire);
        let read =
            self.ask::<SharedSettingsSource, _>(Method::SettingsGet, SettingsParams { owner });
        cx.spawn(async move |entity, cx| {
            let result = read.await;
            // best-effort: closing the last window drops the connection.
            let _ = entity.update(cx, |conn, cx| {
                if conn.epoch.load(Ordering::Acquire) != epoch
                    || conn.store.read(cx).config_scope_seq(scope) != seq
                {
                    return;
                }
                conn.store.update(cx, |s, cx| {
                    match result {
                        Ok(source) if s.owners.managed() == Some(&source.owner) => {
                            s.install_defaults(source)
                        }
                        Ok(_) => {
                            s.owners.error =
                                Some("The owner changed. Reload shared settings.".into())
                        }
                        Err(error) => {
                            if let Some(key) = s.owners.key().filter(|_| access_denied(&error)) {
                                s.deny_defaults(&key);
                            }
                            s.owners.error = Some(present_protocol_inline(&error));
                        }
                    }
                    cx.notify();
                });
                if conn.store.read(cx).owners.error.is_none() {
                    conn.preview_settings(scope, cx);
                }
            });
        })
        .detach();
    }
}

pub(super) fn access_denied(error: &ProtocolError) -> bool {
    matches!(
        error.code,
        ErrorCode::Forbidden | ErrorCode::Unauthenticated
    )
}

pub(super) async fn save_defaults(
    transport: &dyn DesktopTransport,
    generation: u64,
    owner: SettingsOwner,
    projects: Vec<String>,
    source: String,
    expected: ExpectedRevision,
) -> Result<Option<String>, ProtocolError> {
    let invalid =
        || ProtocolError::invalid("settings_revision", "Reload shared settings before saving.");
    let ExpectedRevision::Revision { sha256 } = expected else {
        return Err(invalid());
    };
    let expected = Digest::parse(sha256).map_err(|_| invalid())?;
    let ack = transport
        .invoke_for_generation(
            generation,
            Method::SettingsSave,
            json!(SaveSettingsParams {
                owner: owner.clone(),
                expected,
                source: source.clone(),
            }),
        )
        .await?;
    let ack: AckResult =
        serde_json::from_value(ack).map_err(|error| decode_protocol_error(&error))?;
    if !ack.ok {
        return Err(ProtocolError::invalid(
            "settings_save",
            "The daemon declined the change.",
        ));
    }
    let read = transport
        .invoke_for_generation(
            generation,
            Method::SettingsGet,
            json!(SettingsParams {
                owner: owner.clone()
            }),
        )
        .await;
    Ok(read
        .ok()
        .and_then(|v| serde_json::from_value::<SharedSettingsSource>(v).ok())
        .filter(|saved| {
            saved.owner == owner && saved.source == source && saved.projects == projects
        })
        .map(|saved| saved.revision.to_string()))
}
