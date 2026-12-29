//! The bridges a server knows, and whose accounts in their tools are whose.

use gpui::Context;
use yunta_domain::bridges::AccountLink;
use yunta_domain::id::BridgeName;
use yunta_protocol::bridges::{
    BridgeListResult, IdentityListParams, IdentityListResult, IdentityUnlinkParams,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{AckResult, EmptyParams, Method};

use super::DaemonConnection;
use crate::errors::present_protocol_inline;
use crate::workspaces_model::{account_holder, unlink_first, AccountDraft, WorkspaceAdminState};

/// Puts `link` in the list, in the order the server gives.
fn keep_link(admin: &mut WorkspaceAdminState, link: AccountLink) {
    let is_account =
        |other: &AccountLink| other.bridge == link.bridge && other.account == link.account;
    let links = admin.account_links.get_or_insert_default();
    links.retain(|other| !is_account(other));
    links.push(link);
    links.sort_by_key(|link| (link.bridge.clone(), link.account.clone()));
}

/// Says why an account was not linked. Whoever has it already joins the list, because another
/// administrator can have linked it since the list was read.
fn refuse_link(admin: &mut WorkspaceAdminState, error: &ProtocolError) {
    let why = match account_holder(error) {
        Some(holder) => {
            let why = unlink_first(&admin.bridges, &holder);
            keep_link(admin, holder);
            why
        }
        None => present_protocol_inline(error),
    };
    admin.account_draft.refusal = Some(why);
}

impl DaemonConnection {
    /// Reads how each bridge describes itself. Without an answer the screens go on with the names.
    pub fn load_bridges(&self, cx: &mut Context<Self>) {
        if !self.asks_for_bridges(cx) {
            return;
        }
        let daemon = self.store.read(cx).active_daemon.id.clone();
        let answer = self.ask::<BridgeListResult, _>(Method::BridgeList, EmptyParams {});
        cx.spawn(async move |conn, cx| {
            let Ok(known) = answer.await else {
                return;
            };
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| {
                conn.store.update(cx, |s, cx| {
                    if s.active_daemon.id == daemon {
                        s.workspace_admin.bridges = known.items;
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    /// Reads the linked accounts for an administrator who can change them.
    pub fn load_account_links(&self, cx: &mut Context<Self>) {
        if !self.asks_for_bridges(cx) || !self.links_accounts(cx) {
            return;
        }
        let daemon = self.store.read(cx).active_daemon.id.clone();
        let everybody = IdentityListParams::default();
        let answer = self.ask::<IdentityListResult, _>(Method::IdentityList, everybody);
        cx.spawn(async move |conn, cx| {
            let answer = answer.await;
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| {
                conn.store.update(cx, |s, cx| {
                    if s.active_daemon.id != daemon {
                        return;
                    }
                    let admin = &mut s.workspace_admin;
                    match answer {
                        Ok(links) => {
                            admin.account_links = Some(links.items);
                            admin.account_links_error = None;
                        }
                        Err(error) => {
                            admin.account_links_error = Some(present_protocol_inline(&error))
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Links the account the form says to its person.
    pub fn link_account(&self, cx: &mut Context<Self>) {
        if !self.links_accounts(cx) {
            return;
        }
        let link = self.store.update(cx, |s, cx| {
            cx.notify();
            let admin = &mut s.workspace_admin;
            if admin.saving || admin.removing {
                return None;
            }
            match admin.account_draft.link() {
                Ok(link) => {
                    admin.saving = true;
                    admin.account_draft.refusal = None;
                    Some(link)
                }
                Err(missing) => {
                    admin.account_draft.refusal = Some(missing);
                    None
                }
            }
        });
        let Some(link) = link else {
            return;
        };
        if self.store.read(cx).active_daemon.is_preview {
            self.take_link(Ok(link), cx);
            return;
        }
        let daemon = self.store.read(cx).active_daemon.id.clone();
        let answer = self.ask::<AccountLink, _>(Method::IdentityLink, link);
        cx.spawn(async move |conn, cx| {
            let answer = answer.await;
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| {
                if conn.store.read(cx).active_daemon.id == daemon {
                    conn.take_link(answer, cx);
                }
            });
        })
        .detach();
    }

    fn take_link(&self, answer: Result<AccountLink, ProtocolError>, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            let admin = &mut s.workspace_admin;
            admin.saving = false;
            match answer {
                Ok(link) => {
                    keep_link(admin, link);
                    // The next account is most often of the same tool.
                    let bridge = admin.account_draft.bridge.take();
                    admin.account_draft = AccountDraft {
                        bridge,
                        ..AccountDraft::default()
                    };
                }
                Err(error) => refuse_link(admin, &error),
            }
            cx.notify();
        });
    }

    /// Leaves an account without a person.
    pub fn unlink_account(&self, bridge: BridgeName, account: String, cx: &mut Context<Self>) {
        let admin = &self.store.read(cx).workspace_admin;
        if admin.saving || admin.removing || !self.links_accounts(cx) {
            return;
        }
        let unlinked = IdentityUnlinkParams { bridge, account };
        if self.store.read(cx).active_daemon.is_preview {
            self.take_unlink(&unlinked, Ok(()), cx);
            return;
        }
        self.store.update(cx, |s, cx| {
            s.workspace_admin.removing = true;
            cx.notify();
        });
        let daemon = self.store.read(cx).active_daemon.id.clone();
        let answer = self.ask::<AckResult, _>(Method::IdentityUnlink, unlinked.clone());
        cx.spawn(async move |conn, cx| {
            let answer = match answer.await {
                // Somebody else unlinked it since the list was read.
                Err(error) if error.code != ErrorCode::NotFound => Err(error),
                _ => Ok(()),
            };
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| {
                if conn.store.read(cx).active_daemon.id == daemon {
                    conn.take_unlink(&unlinked, answer, cx);
                }
            });
        })
        .detach();
    }

    fn take_unlink(
        &self,
        unlinked: &IdentityUnlinkParams,
        answer: Result<(), ProtocolError>,
        cx: &mut Context<Self>,
    ) {
        let IdentityUnlinkParams { bridge, account } = unlinked;
        self.store.update(cx, |s, cx| {
            let admin = &mut s.workspace_admin;
            admin.removing = false;
            match answer {
                Ok(()) => {
                    let links = admin.account_links.get_or_insert_default();
                    links.retain(|link| link.bridge != *bridge || link.account != *account);
                    admin.account_links_error = None;
                    // It said to unlink an account first, and that is done.
                    admin.account_draft.refusal = None;
                }
                Err(error) => admin.account_links_error = Some(present_protocol_inline(&error)),
            }
            cx.notify();
        });
    }

    fn asks_for_bridges(&self, cx: &Context<Self>) -> bool {
        let store = self.store.read(cx);
        !store.active_daemon.is_preview
            && !store.active_daemon.is_unconfigured()
            && store.maintenance_reason.is_none()
    }

    fn links_accounts(&self, cx: &Context<Self>) -> bool {
        let store = self.store.read(cx);
        let in_maintenance = store.maintenance_reason.is_some();
        let admin = &store.workspace_admin;
        admin.can_link_accounts(store.connected_role, in_maintenance)
    }
}
