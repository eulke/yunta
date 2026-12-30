//! The face people recognize across clients and the working style an agent profile takes to a visit.
//! Both stay with the agent profile when its model changes.

use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

macro_rules! agent_profile_icons {
    ($($face:ident => $key:literal),+ $(,)?) => {
        /// A built-in drawing. The same key names the asset on every graphical client.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
        pub enum AgentProfileIcon {
            $(#[serde(rename = $key)] $face),+
        }

        impl AgentProfileIcon {
            pub const ALL: &'static [Self] = &[$(Self::$face),+];

            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$face => $key),+ }
            }

            #[must_use]
            pub const fn label(self) -> &'static str {
                match self { $(Self::$face => stringify!($face)),+ }
            }
        }
    };
}

agent_profile_icons! {
    Helmet => "helmet",
    Robot => "robot",
    Cat => "cat",
    Owl => "owl",
    Fox => "fox",
    Wizard => "wizard",
    Sprout => "sprout",
    Astronaut => "astronaut",
}

impl FromStr for AgentProfileIcon {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let icons = Self::ALL.iter().copied();
        icons
            .clone()
            .find(|icon| icon.as_str() == raw)
            .ok_or_else(|| {
                let keys = icons.map(Self::as_str).collect::<Vec<_>>().join(", ");
                format!("Choose an agent profile icon from {keys}.")
            })
    }
}

/// Literal guidance for one agent profile. The workflow and its permissions still govern the visit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct AgentProfilePersonality(String);

impl AgentProfilePersonality {
    /// Limit the extra context sent to the provider on every fresh visit.
    pub const MAX_CHARS: usize = 2000;

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AgentProfilePersonality {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err("Remove control characters from the agent profile personality.".to_owned());
        }
        let text = raw.trim();
        if text.is_empty() {
            return Err("Enter a personality or remove the field.".to_owned());
        }
        if text.chars().count() > Self::MAX_CHARS {
            return Err(format!(
                "Keep the agent profile personality within {} characters.",
                Self::MAX_CHARS
            ));
        }
        Ok(Self(text.to_owned()))
    }
}

impl TryFrom<String> for AgentProfilePersonality {
    type Error = String;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}
