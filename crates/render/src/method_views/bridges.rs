//! The bridges a server knows, and whose accounts in their tools are whose.
//!
//! A bridge says of itself what people read here. Nothing is drawn that it did not say.

use surco_core::{Document, IconKind, TableRow};
use surco_tokens::Tone;
use yunta_domain::bridges::{AccountLink, BridgeDescription, KnownBridge};
use yunta_domain::id::{BridgeName, FactName};

use crate::blocks::{
    cell_plain, cell_strong, col_left, headline_doc, kv_block, kv_code, prose, table_block,
    titled_doc,
};

/// Renders the bridges that presented themselves to the server, and the ones that are `installed`
/// where the list is read, when that is known (`yunta bridge list`).
#[must_use]
pub fn render_bridge_list(bridges: &[KnownBridge], installed: &[BridgeName]) -> Document {
    let doc = titled_doc("Bridges");
    if bridges.is_empty() && installed.is_empty() {
        return doc.with(prose(
            "No bridge has presented itself to this server. Install one with `yunta bridge install <name>` and run it with `yunta bridge <name>`.",
        ));
    }
    let is_known = |name: &BridgeName| bridges.iter().any(|known| known.name == *name);
    let silent: Vec<_> = installed.iter().filter(|name| !is_known(name)).collect();

    let known = bridges
        .iter()
        .map(|known| (&known.name, said_by(&known.description)));
    let every = known.chain(silent.iter().map(|name| (*name, Default::default())));
    let rows = every.map(|(name, said)| {
        let mut cells = vec![cell_strong(name.as_str())];
        cells.extend(said.map(|said| cell_plain(said.unwrap_or_else(|| "-".into()))));
        if !installed.is_empty() {
            let here = installed.contains(name);
            cells.push(cell_plain(if here { "installed" } else { "-" }));
        }
        TableRow::new(cells)
    });
    let mut columns = ["Bridge", "Tool", "Version", "Facts", "Accounts"]
        .map(col_left)
        .to_vec();
    if !installed.is_empty() {
        columns.push(col_left("Here"));
    }
    let doc = doc.with(table_block(columns, rows.collect()));
    if silent.is_empty() {
        return doc;
    }
    doc.with(prose(
        "A bridge says the rest of itself to the server when it starts, with `yunta bridge <name>`.",
    ))
}

/// The tool of a bridge, its version, its facts and how it writes an account.
fn said_by(description: &BridgeDescription) -> [Option<String>; 4] {
    let BridgeDescription {
        title,
        version,
        facts,
        account,
    } = description;
    let facts: Vec<&str> = facts.keys().map(FactName::as_str).collect();
    let facts = (!facts.is_empty()).then(|| facts.join(", "));
    let account = account
        .as_ref()
        .map(|account| format!("{}, such as `{}`", account.title, account.example));
    [Some(title.clone()), Some(version.clone()), facts, account]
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
    use yunta_domain::id::Timestamp;
    use yunta_protocol::methods::Method;

    use super::*;
    use crate::method_views::render_method_typed;
    use crate::plan::card::Reading;

    fn plain(doc: &Document) -> String {
        Terminal::new(
            120,
            Theme::dark(),
            ColorDepth::Plain,
            GlyphSet::Unicode,
            false,
        )
        .draw(doc)
    }

    fn drawn(method: Method, answer: &serde_json::Value) -> String {
        let at = Reading::at(Timestamp::example());
        plain(&render_method_typed(method, answer, at).expect("the answer of the method"))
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
                "account": {"title": "Badge", "example": "A-420"},
            },
            {"name": "alerts", "title": "Alerts", "version": "0.1.0"},
        ]});
        let text = drawn(Method::BridgeList, &known);
        for said in [
            "tracker",
            "Acme Tracker",
            "1.4.0",
            "board, kind",
            "Badge, such as `A-420`",
            "alerts",
        ] {
            assert!(text.contains(said), "missing `{said}` in:\n{text}");
        }
        assert!(!text.contains("Here"), "nobody said what is here:\n{text}");
        let nobody = drawn(Method::BridgeList, &json!({"items": []}));
        assert!(nobody.contains("yunta bridge install <name>"), "{nobody}");
    }

    /// What is installed and never ran has only its name.
    #[test]
    fn what_is_installed_here_is_in_the_same_list() {
        let known = BridgeDescription::new("Acme Tracker", "1.4.0");
        let [tracker, pager] = ["tracker", "pager"].map(|name| BridgeName::parse(name).unwrap());
        let known = KnownBridge {
            name: tracker.clone(),
            description: known,
        };
        let text = plain(&render_bridge_list(
            std::slice::from_ref(&known),
            std::slice::from_ref(&pager),
        ));
        let row = |name: &str| text.lines().find(|line| line.contains(name)).unwrap();
        assert!(!row("tracker").contains("installed"), "{text}");
        assert!(row("pager").contains("installed"), "{text}");
        assert!(text.contains("when it starts"), "{text}");

        let both = plain(&render_bridge_list(&[known], &[tracker]));
        assert!(both.contains("installed"), "{both}");
        assert!(!both.contains("when it starts"), "it did:\n{both}");
    }

    #[test]
    fn an_account_is_shown_with_whose_it_is() {
        let link = json!({"bridge": "tracker", "account": "A-420", "subject": "alice@acme.test"});
        let one = drawn(Method::IdentityLink, &link);
        let several = drawn(Method::IdentityList, &json!({"items": [link]}));
        for text in [&one, &several] {
            for said in ["tracker", "A-420", "alice@acme.test"] {
                assert!(text.contains(said), "missing `{said}` in:\n{text}");
            }
        }
        let nobody = drawn(Method::IdentityList, &json!({"items": []}));
        assert!(nobody.contains("yunta identity link"), "{nobody}");
        let gone = drawn(Method::IdentityUnlink, &json!({"ok": true}));
        assert!(gone.contains("Account unlinked"), "{gone}");
    }
}
