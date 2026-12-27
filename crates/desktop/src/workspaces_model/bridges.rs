//! How the screens name a bridge, and the accounts of people an administrator links.
//!
//! A bridge describes itself to the server, and nothing here knows one. One that never presented
//! itself works too, so wherever a person picks a bridge they can also write its name
//! ([`BridgePick`]), and what nobody describes is shown by its name.

use yunta_domain::bridges::{AccountLink, BridgeDescription, KnownBridge};
use yunta_domain::id::BridgeName;
use yunta_domain::ingestion::WorkItemSource;
use yunta_protocol::error::ProtocolError;

/// What the bridge `name` says of itself, or `None` when it never presented itself.
#[must_use]
pub fn bridge_description<'a>(
    bridges: &'a [KnownBridge],
    name: &BridgeName,
) -> Option<&'a BridgeDescription> {
    let known = bridges.iter().find(|bridge| bridge.name == *name)?;
    Some(&known.description)
}

/// What people call the tool of `name`. The name goes with it when another bridge has the same
/// title, as two sites of one tool do.
#[must_use]
pub fn bridge_title(bridges: &[KnownBridge], name: &BridgeName) -> String {
    let Some(BridgeDescription { title, .. }) = bridge_description(bridges, name) else {
        return name.to_string();
    };
    let namesakes = bridges.iter().filter(|b| b.description.title == *title);
    if namesakes.count() > 1 {
        format!("{title} ({name})")
    } else {
        title.clone()
    }
}

/// Where a work item comes from, for a person.
#[must_use]
pub fn source_title(bridges: &[KnownBridge], source: &WorkItemSource) -> String {
    match source {
        WorkItemSource::Workspace => "Yunta".to_string(),
        WorkItemSource::Bridge(name) => bridge_title(bridges, name),
    }
}

/// A bridge a person says in a form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgePick {
    /// One of those on offer.
    Offered(BridgeName),
    /// A name they are writing.
    Written(String),
}

impl BridgePick {
    /// The bridge said so far, if that is one already.
    #[must_use]
    pub fn so_far(&self) -> Option<BridgeName> {
        self.name().ok()
    }

    /// The bridge, or why what they wrote names none.
    pub fn name(&self) -> Result<BridgeName, String> {
        match self {
            Self::Offered(name) => Ok(name.clone()),
            Self::Written(text) if text.trim().is_empty() => {
                Err("write the name of the bridge".to_string())
            }
            Self::Written(text) => {
                BridgeName::parse(text.trim()).map_err(|error| error.to_string())
            }
        }
    }
}

/// The bridges a form offers: the ones `bridges` has, and the ones that only the saved data `names`.
#[must_use]
pub fn offered_bridges(
    bridges: &[KnownBridge],
    names: impl IntoIterator<Item = BridgeName>,
) -> Vec<BridgeName> {
    let mut offered: Vec<BridgeName> = bridges.iter().map(|bridge| bridge.name.clone()).collect();
    for name in names {
        if !offered.contains(&name) {
            offered.push(name);
        }
    }
    offered
}

/// An account of a person that an administrator is linking.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountDraft {
    /// Asked for first: how the account is written depends on it.
    pub bridge: Option<BridgePick>,
    pub account: String,
    pub subject: String,
    /// Why the last attempt linked nothing, and what to do.
    pub refusal: Option<String>,
}

impl AccountDraft {
    /// The link to save, or what is missing.
    pub fn link(&self) -> Result<AccountLink, String> {
        let Some(bridge) = &self.bridge else {
            return Err("Choose the bridge first.".to_string());
        };
        let link = AccountLink {
            bridge: bridge.name()?,
            account: self.account.trim().to_string(),
            subject: self.subject.trim().to_string(),
        };
        link.validate().map_err(str::to_string)?;
        Ok(link)
    }
}

/// Whose the account is already, when that is why the server refused to link it.
#[must_use]
pub fn account_holder(error: &ProtocolError) -> Option<AccountLink> {
    if error.rule.as_deref() != Some("account_linked") {
        return None;
    }
    serde_json::from_value(error.data.as_ref().clone()).ok()
}

/// What an administrator does about an account that `holder` says is somebody else's.
#[must_use]
pub fn unlink_first(bridges: &[KnownBridge], holder: &AccountLink) -> String {
    let AccountLink {
        bridge,
        account,
        subject,
    } = holder;
    let title = bridge_title(bridges, bridge);
    format!("`{account}` of {title} is linked to {subject}. Unlink it below, then link it again.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn name(raw: &str) -> BridgeName {
        BridgeName::parse(raw).unwrap()
    }

    fn known(raw: &str, title: &str) -> KnownBridge {
        KnownBridge {
            name: name(raw),
            description: BridgeDescription::new(title, "1.0.0"),
        }
    }

    #[test]
    fn a_source_reads_as_its_title_and_as_its_name_when_nobody_describes_it() {
        let bridges = [
            known("tracker", "Acme Tracker"),
            known("chat-eu", "Acme Chat"),
            known("chat-us", "Acme Chat"),
        ];
        let read = |raw: &str| source_title(&bridges, &raw.parse().unwrap());
        assert_eq!(read("workspace"), "Yunta");
        assert_eq!(read("tracker"), "Acme Tracker");
        assert_eq!(read("alerts"), "alerts");
        assert_eq!(read("chat-eu"), "Acme Chat (chat-eu)");
        assert_eq!(read("chat-us"), "Acme Chat (chat-us)");
    }

    #[test]
    fn a_form_offers_a_bridge_that_only_the_saved_data_names() {
        let bridges = [known("tracker", "Acme Tracker")];
        let offered = offered_bridges(&bridges, [name("alerts"), name("tracker"), name("alerts")]);
        assert_eq!(offered, [name("tracker"), name("alerts")]);
    }

    #[test]
    fn an_account_is_linked_once_the_form_says_all_of_it() {
        let mut draft = AccountDraft {
            account: " A-420 ".into(),
            subject: " ana@acme.test ".into(),
            ..AccountDraft::default()
        };
        assert!(draft.link().unwrap_err().contains("bridge first"));

        draft.bridge = Some(BridgePick::Written("Acme Tracker".into()));
        assert!(draft.link().unwrap_err().contains("Acme Tracker"));

        draft.bridge = Some(BridgePick::Written("tracker".into()));
        let link = draft.link().unwrap();
        assert_eq!(
            (link.account.as_str(), link.subject.as_str()),
            ("A-420", "ana@acme.test")
        );

        draft.subject = "group:web".into();
        assert!(draft.link().unwrap_err().contains("one person"));
    }

    #[test]
    fn a_refusal_names_whoever_has_the_account() {
        let holder = serde_json::json!({
            "bridge": "tracker", "account": "A-420", "subject": "bob@acme.test",
        });
        let taken = ProtocolError::conflict("account_linked", holder, "unlink it first");
        let holder = account_holder(&taken).unwrap();
        assert_eq!(
            unlink_first(&[known("tracker", "Acme Tracker")], &holder),
            "`A-420` of Acme Tracker is linked to bob@acme.test. Unlink it below, then link it again."
        );
        let other = ProtocolError::conflict("revision", serde_json::Value::Null, "reload");
        assert_eq!(account_holder(&other), None);
    }
}
