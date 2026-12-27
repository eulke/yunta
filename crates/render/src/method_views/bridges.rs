//! The bridges a server knows, and whose accounts in their tools are whose.
//!
//! A bridge says of itself what people read here. Nothing is drawn that it did not say.

use surco_core::{Document, IconKind, TableRow};
use surco_tokens::Tone;
use yunta_domain::bridges::{AccountLink, BridgeDescription, KnownBridge};
use yunta_domain::id::FactName;

use crate::blocks::{
    cell_plain, cell_strong, col_left, headline_doc, kv_block, kv_code, prose, table_block,
    titled_doc,
};

/// Renders the bridges that presented themselves to the server (`yunta bridge list`).
#[must_use]
pub fn render_bridge_list(bridges: &[KnownBridge]) -> Document {
    let doc = titled_doc("Bridges");
    if bridges.is_empty() {
        return doc.with(prose("No bridge has presented itself to this server."));
    }
    let rows = bridges.iter().map(|KnownBridge { name, description }| {
        let BridgeDescription {
            title,
            version,
            facts,
            account,
        } = description;
        let facts: Vec<&str> = facts.keys().map(FactName::as_str).collect();
        let account = account
            .as_ref()
            .map(|account| format!("{}, such as `{}`", account.title, account.example));
        TableRow::new(vec![
            cell_strong(name.as_str()),
            cell_plain(title),
            cell_plain(version),
            cell_plain(if facts.is_empty() {
                "-".into()
            } else {
                facts.join(", ")
            }),
            cell_plain(account.as_deref().unwrap_or("-")),
        ])
    });
    doc.with(table_block(
        vec![
            col_left("Bridge"),
            col_left("Tool"),
            col_left("Version"),
            col_left("Facts"),
            col_left("Accounts"),
        ],
        rows.collect(),
    ))
}

/// Renders whose an account is from now on (`yunta identity link`).
#[must_use]
pub fn render_account_link(link: &AccountLink) -> Document {
    let AccountLink {
        bridge,
        account,
        subject,
    } = link;
    headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Account linked",
        subject,
    )
    .with(kv_block(vec![
        kv_code("bridge", bridge.as_str()),
        kv_code("account", account),
        kv_code("person", subject),
    ]))
}

/// Renders whose each account is (`yunta identity list`).
#[must_use]
pub fn render_account_links(links: &[AccountLink]) -> Document {
    let doc = titled_doc("Linked accounts");
    if links.is_empty() {
        return doc.with(prose(
            "No account is linked. Link one with `yunta identity link <bridge> <account> <person>`.",
        ));
    }
    let rows = links.iter().map(|link| {
        TableRow::new(vec![
            cell_strong(&link.subject),
            cell_plain(link.bridge.as_str()),
            cell_plain(&link.account),
        ])
    });
    doc.with(table_block(
        vec![col_left("Person"), col_left("Bridge"), col_left("Account")],
        rows.collect(),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;
    use yunta_protocol::methods::Method;

    use crate::method_views::render_method_typed;

    fn drawn(method: Method, answer: &serde_json::Value) -> String {
        let doc = render_method_typed(method, answer).expect("the answer of the method");
        Terminal::new(
            120,
            Theme::dark(),
            ColorDepth::Plain,
            GlyphSet::Unicode,
            false,
        )
        .draw(&doc)
    }

    /// Whoever writes a rule or links an account finds here how the bridge writes them.
    #[test]
    fn a_bridge_is_shown_with_what_it_says_of_itself() {
        let known = json!({"items": [
            {
                "name": "tracker", "title": "Acme Tracker", "version": "1.4.0",
                "facts": {
                    "board": {"title": "Board", "example": "PAY"},
                    "kind": {"title": "Kind", "example": "Bug"},
                },
                "account": {"title": "Badge", "example": "A-42"},
            },
            {"name": "alerts", "title": "Alerts", "version": "0.1.0"},
        ]});
        let text = drawn(Method::BridgeList, &known);
        for said in [
            "tracker",
            "Acme Tracker",
            "1.4.0",
            "board, kind",
            "Badge, such as `A-42`",
            "alerts",
        ] {
            assert!(text.contains(said), "missing `{said}` in:\n{text}");
        }
        let nobody = drawn(Method::BridgeList, &json!({"items": []}));
        assert!(
            nobody.contains("No bridge has presented itself"),
            "{nobody}"
        );
    }

    #[test]
    fn an_account_is_shown_with_whose_it_is() {
        let link = json!({"bridge": "tracker", "account": "A-42", "subject": "alice@acme.test"});
        let one = drawn(Method::IdentityLink, &link);
        let several = drawn(Method::IdentityList, &json!({"items": [link]}));
        for text in [&one, &several] {
            for said in ["tracker", "A-42", "alice@acme.test"] {
                assert!(text.contains(said), "missing `{said}` in:\n{text}");
            }
        }
        let nobody = drawn(Method::IdentityList, &json!({"items": []}));
        assert!(nobody.contains("yunta identity link"), "{nobody}");
        let gone = drawn(Method::IdentityUnlink, &json!({"ok": true}));
        assert!(gone.contains("Account unlinked"), "{gone}");
    }
}
