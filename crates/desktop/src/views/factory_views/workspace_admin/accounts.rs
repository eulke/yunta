//! Whose account in the tool of a bridge is whose. What somebody asks for in that tool is theirs in
//! Yunta once their account there is linked to them.

use gpui::{div, prelude::*, SharedString};
use yunta_domain::bridges::AccountLink;

use super::{
    caption, error_banner, labeled_field, primary_btn, section_label, small_btn, told,
    AdminFieldBinding, AdminInputSpec, Context, DesktopTheme, Div, FactoryWorkspaceView,
    PendingDestructiveAction, RadiusStep, Space,
};
use crate::workspaces_model::{
    bridge_description, bridge_title, offered_bridges, AccountDraft, BridgePick, KnownBridge,
};

/// A text of the form that links an account.
#[derive(Clone)]
pub(super) enum AccountField {
    Bridge,
    Account,
    Person,
}

impl AccountField {
    pub(super) fn write(&self, draft: &mut AccountDraft, text: String) {
        draft.refusal = None;
        match self {
            Self::Bridge => draft.bridge = Some(BridgePick::Written(text)),
            Self::Account => draft.account = text,
            Self::Person => draft.subject = text,
        }
    }

    /// What the field is for, for whoever does not see it.
    pub(super) const fn label(&self) -> &'static str {
        match self {
            Self::Bridge => "Name of the bridge",
            Self::Account => "Account",
            Self::Person => "Person",
        }
    }

    const fn key(&self) -> &'static str {
        match self {
            Self::Bridge => "account:bridge",
            Self::Account => "account:account",
            Self::Person => "account:person",
        }
    }
}

/// The inputs of the form. How the account is written is for its bridge to say.
pub(super) fn account_inputs(draft: &AccountDraft, bridges: &[KnownBridge]) -> Vec<AdminInputSpec> {
    let input = |field: AccountField, placeholder: &str, text: &str| {
        (
            field.key().to_string(),
            placeholder.to_string(),
            text.to_string(),
            false,
            false,
            AdminFieldBinding::Account(field),
        )
    };
    let Some(bridge) = &draft.bridge else {
        return Vec::new();
    };
    let known = (bridge.so_far()).and_then(|name| bridge_description(bridges, &name));
    let account = known.and_then(|known| known.account.as_ref());
    let example = account.map_or("As the bridge writes it", |account| {
        account.example.as_str()
    });
    let mut inputs = vec![
        input(AccountField::Account, example, &draft.account),
        input(AccountField::Person, "alice", &draft.subject),
    ];
    if let BridgePick::Written(name) = bridge {
        inputs.push(input(AccountField::Bridge, "Name of the bridge", name));
    }
    inputs
}

impl FactoryWorkspaceView {
    pub(super) fn render_accounts_tab(
        &self,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (bridges, links, error, draft, busy) = {
            let admin = &self.store.read(cx).workspace_admin;
            (
                admin.bridges.clone(),
                admin.account_links.clone(),
                admin.account_links_error.clone(),
                admin.account_draft.clone(),
                admin.saving || admin.removing,
            )
        };
        let tab = div().flex().flex_col().gap(theme.space(Space::Md));
        let tab = tab.children(error.map(|error| error_banner(error, theme)));
        let Some(links) = links else {
            return tab.into_any_element();
        };
        if bridges.is_empty() && links.is_empty() {
            return tab
                .child(told(
                    "accounts-no-bridge",
                    "No bridge is connected: install one with `yunta bridge install <name>`, and \
                     start it with `yunta bridge <name>`.",
                    theme,
                ))
                .into_any_element();
        }

        let mut rows = Vec::new();
        for link in &links {
            let AccountLink {
                bridge,
                account,
                subject,
            } = link;
            let row = div()
                .px(theme.space(Space::Md))
                .py(theme.space(Space::Sm))
                .rounded(theme.radius(RadiusStep::Sm))
                .bg(theme.surface_raised())
                .border_1()
                .border_color(theme.border_subtle())
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(Space::Sm))
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_primary())
                        .child(gpui::Text::new(
                            SharedString::from(format!("account-person-{bridge}-{account}")).into(),
                            SharedString::from(subject.clone()),
                        )),
                )
                .child(
                    told(
                        &format!("account-{bridge}-{account}"),
                        format!("{}  ·  {account}", bridge_title(&bridges, bridge)),
                        theme,
                    )
                    .flex_1(),
                );
            rows.push(self.append_destructive_button(
                row,
                &format!("account-unlink-{bridge}-{account}"),
                "Unlink",
                "Confirm Unlink",
                PendingDestructiveAction::UnlinkAccount {
                    bridge: bridge.clone(),
                    account: account.clone(),
                },
                !busy,
                theme,
                cx,
            ));
        }
        tab.child(self.render_account_form(&draft, &bridges, &links, busy, theme, cx))
            .when(rows.is_empty(), |tab| {
                tab.child(told("accounts-none", "No account is linked.", theme))
            })
            .children(rows)
            .into_any_element()
    }

    fn account_input(&self, field: &AccountField) -> Option<Div> {
        let key = field.key();
        let input = self.ws_input(key)?;
        Some(div().debug_selector(|| key.to_string()).child(input))
    }

    fn render_account_form(
        &self,
        draft: &AccountDraft,
        bridges: &[KnownBridge],
        links: &[AccountLink],
        busy: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let pick =
            |id: &str, label: &str, is_chosen: bool, cx: &mut Context<Self>, to: BridgePick| {
                small_btn(
                    &format!("account-bridge-{id}"),
                    label,
                    !busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            let draft = &mut s.workspace_admin.account_draft;
                            draft.bridge = Some(to.clone());
                            draft.refusal = None;
                            cx.notify();
                        });
                    }),
                )
                .when(is_chosen, |chip| {
                    chip.bg(theme.control_selected())
                        .border_color(theme.control_selected_border())
                })
            };
        let mut choices = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme.space(Space::Xs))
            .child(caption("Bridge:", theme));
        // A bridge that says nothing of accounts has none to link.
        let with_accounts = bridges.iter().filter(|b| b.description.account.is_some());
        let with_accounts: Vec<KnownBridge> = with_accounts.cloned().collect();
        let linked = links.iter().map(|link| link.bridge.clone());
        for name in offered_bridges(&with_accounts, linked) {
            let title = bridge_title(bridges, &name);
            let to = BridgePick::Offered(name.clone());
            let is_chosen = draft.bridge.as_ref() == Some(&to);
            choices = choices.child(pick(name.as_str(), &title, is_chosen, cx, to));
        }
        let written = match &draft.bridge {
            Some(BridgePick::Written(name)) => Some(name.clone()),
            _ => None,
        };
        let is_written = written.is_some();
        let another = BridgePick::Written(written.unwrap_or_default());
        let choices = choices
            .child(pick("another", "Another bridge", is_written, cx, another))
            .children(
                self.account_input(&AccountField::Bridge)
                    .map(|input| input.w(theme.scaled(160.0))),
            );

        let chosen = draft.bridge.as_ref().and_then(BridgePick::so_far);
        let known = chosen.and_then(|name| bridge_description(bridges, &name));
        let account = known.and_then(|known| known.account.as_ref());
        let title = account.map_or("Account", |account| account.title.as_str());
        let hint = account.and_then(|account| account.hint.clone());
        let fields = self
            .account_input(&AccountField::Account)
            .zip(self.account_input(&AccountField::Person))
            .map(|(account, person)| {
                div()
                    .flex()
                    .flex_row()
                    .items_end()
                    .gap(theme.space(Space::Sm))
                    .child(labeled_field(title, account, theme))
                    .child(labeled_field("Person", person, theme))
                    .child(primary_btn(
                        "account-link",
                        if busy { "Linking..." } else { "Link" },
                        !busy,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.connection.update(cx, |c, cx| c.link_account(cx));
                        }),
                    ))
            });

        div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.border_subtle())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm))
            .child(section_label("LINK AN ACCOUNT", theme))
            .child(caption(
                "What a person asks for from a linked account is theirs in Yunta.",
                theme,
            ))
            .child(choices)
            .children(fields)
            .children(hint.map(|hint| told("account-hint", hint, theme)))
            .children(draft.refusal.clone().map(|why| {
                error_banner(why.clone(), theme)
                    .id("account-refusal")
                    .role(gpui::Role::Alert)
                    .aria_label(why)
            }))
    }
}
