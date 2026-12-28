//! What a bridge says of itself, and whose account in its tool is whose.
//!
//! A bridge is a program of its own that connects one tool to Yunta. Yunta has no list of them and
//! knows none, neither by name nor by what its tool has: a bridge presents itself with a
//! [`BridgeDescription`], and screens ask for its facts and its accounts with the words it gives.
//! Nothing here decides what a bridge can do, so one that never presents itself works all the same.
//!
//! The name of a bridge is not in its description. It is the name of its token, so no bridge can
//! speak for another. [`KnownBridge`] puts the two together.
//!
//! To support something a new tool has, look for a fact of its items or for text of its own that
//! Yunta gives back as it got it, an account or a reference. A type here for what only some tools
//! have, such as a room or a thread, would have to be kept for all the others.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::id::{BridgeName, FactName};
use crate::organizations::{is_valid_directory_subject, is_valid_label};

/// Longest text of a description, in characters. One sentence of help fits, and a page that lists
/// bridges stays a list.
const MAX_BRIDGE_TEXT: usize = 240;

/// Most facts one bridge can describe. A person picks from them in a form, so more is not a help.
const MAX_BRIDGE_FACTS: usize = 24;

/// A bridge in its own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BridgeDescription {
    /// What people call the tool, such as `Acme Tracker`.
    pub title: String,
    pub version: String,
    /// The facts its work items come with, which a rule can ask for.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<FactName, BridgeField>,
    /// How the account of a person in the tool is written. Absent when its people have none to link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<BridgeField>,
}

/// One text of a bridge that a person writes in Yunta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BridgeField {
    pub title: String,
    pub example: String,
    /// Where in the tool a person finds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl BridgeDescription {
    /// A bridge for the tool people call `title`, with no facts and no accounts of its own.
    #[must_use]
    pub fn new(title: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            version: version.into(),
            facts: BTreeMap::new(),
            account: None,
        }
    }

    /// Checks what other people read on their screens: short lines without control characters.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.facts.len() > MAX_BRIDGE_FACTS {
            return Err("a bridge describes too many facts");
        }
        let fields = self.facts.values().chain(&self.account);
        let texts = fields
            .flat_map(|field| {
                [
                    Some(&field.title),
                    Some(&field.example),
                    field.hint.as_ref(),
                ]
            })
            .flatten()
            .chain([&self.title, &self.version]);
        for text in texts {
            if !is_valid_label(text) || text.chars().count() > MAX_BRIDGE_TEXT {
                return Err("a bridge describes itself in short lines, none of them empty");
            }
        }
        Ok(())
    }
}

/// A bridge that presented itself, under the name its token gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnownBridge {
    pub name: BridgeName,
    #[serde(flatten)]
    pub description: BridgeDescription,
}

/// Whose account in the tool of a bridge is whose. It holds for everything the person does through
/// that bridge, in any workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AccountLink {
    pub bridge: BridgeName,
    /// Written as the bridge writes it. Yunta compares it and never reads it.
    pub account: String,
    /// The person, as they sign in to Yunta.
    pub subject: String,
}

impl AccountLink {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !is_valid_label(&self.account) {
            return Err("write the account as the bridge writes it, on one line");
        }
        if !is_valid_directory_subject(&self.subject) || self.subject.starts_with("group:") {
            return Err("link an account to one person, not to a group, a team or a bridge");
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_bridge_describes_itself_in_short_lines() {
        let described = |change: fn(&mut serde_json::Value)| {
            let mut described = serde_json::json!({
                "title": "Acme Tracker",
                "version": "1.4.0",
                "facts": {"team": {"title": "Team", "example": "checkout"}},
                "account": {"title": "Badge", "example": "A-420", "hint": "It is on your profile"},
            });
            change(&mut described);
            let described: BridgeDescription = serde_json::from_value(described).unwrap();
            described.validate()
        };
        assert_eq!(described(|_| ()), Ok(()));

        let refused: [fn(&mut serde_json::Value); 4] = [
            |bridge| bridge["title"] = " ".into(),
            |bridge| bridge["facts"]["team"]["title"] = "two\nlines".into(),
            |bridge| bridge["account"]["hint"] = "a".repeat(MAX_BRIDGE_TEXT + 1).into(),
            |bridge| {
                for number in 0..MAX_BRIDGE_FACTS {
                    let field = bridge["facts"]["team"].clone();
                    bridge["facts"][format!("fact-{number}")] = field;
                }
            },
        ];
        for change in refused {
            assert!(described(change).is_err());
        }
    }

    #[test]
    fn an_account_is_linked_to_one_person() {
        let link = |account: &str, subject: &str| AccountLink {
            bridge: BridgeName::parse("tracker").unwrap(),
            account: account.into(),
            subject: subject.into(),
        };
        assert_eq!(link("A-420/ana", "ana@acme.test").validate(), Ok(()));
        for (account, subject) in [
            (" ", "ana@acme.test"),
            ("A-420\n", "ana@acme.test"),
            ("A-420", ""),
            ("A-420", "group:web"),
            ("A-420", "team:web"),
            ("A-420", "bridge:tracker"),
        ] {
            assert!(link(account, subject).validate().is_err());
        }
    }
}
