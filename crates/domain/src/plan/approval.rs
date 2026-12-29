//! What a person reads and picks where they say yes to a plan: what the yes starts, how far the
//! run goes by itself, and the ways it can go for this plan alone.
//!
//! It is worded once and comes with the decision, so a screen paints it and works nothing out: each
//! option already holds the line that picking it gives. A surface with no way to pick reads
//! [`PlanApproval::starts`] and [`PlanApproval::how_far`] and is done.
//! [`Telling::approval`](super::telling::Telling::approval) makes one.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::id::OptionId;
use crate::outside_plan::{Choice, OutsidePlan, Together};

/// What comes with a decision that approves a plan. Not
/// [`Approval`](super::telling::Approval), which is who already did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanApproval {
    /// `Changes 3 files on a branch. Nothing reaches customers until you ship.`
    pub starts: String,
    /// The same as the one of the option in force.
    pub how_far: HowFar,
    /// What the workflow adds under both lines, in its own words. The question of the decision is
    /// the same sentence, so a surface that shows the question leaves this out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
    /// The answers of the decision that say yes. What a person picks goes with one of them and with
    /// no other.
    pub yes: Vec<OptionId>,
    /// Over the options: `Only for this plan`.
    pub title: String,
    /// From loose to strict.
    pub options: Vec<LeewayOption>,
    /// What the machine and the organization say, which stands over whatever is picked. The options
    /// count with it already.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub floors: Vec<OutsidePlan>,
}

/// How far the run goes by itself, as one line in pieces: a screen that offers the options makes
/// [`HowFar::opens`] what opens them. Its `Display` is the whole line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HowFar {
    /// `It works `.
    pub before: String,
    /// `on its own`.
    pub opens: String,
    /// `. It asks you again before it ships, or if it gets stuck.`
    pub after: String,
    /// ` Only for this plan.`, after a choice that holds for no other. A screen leaves it out while
    /// it shows the options, whose title says the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_here: Option<String>,
}

impl fmt::Display for HowFar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let only_here = self.only_here.as_deref().unwrap_or_default();
        write!(f, "{}{}{}{only_here}", self.before, self.opens, self.after)
    }
}

/// One way to go on with what the plan does not name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LeewayOption {
    /// Which of the options it is. A plan has each one once.
    pub choice: Choice,
    /// What goes with the yes that picks it.
    pub value: OutsidePlan,
    /// `Ask first in some cases`.
    pub name: String,
    /// `In migrations/**. Past 4 files in one step. It goes on in the rest.`
    pub says: String,
    /// The one that holds with nothing picked. To pick it is to pick nothing, so a screen sends
    /// none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_force: bool,
    /// The line of the decision once it is picked.
    pub how_far: HowFar,
    /// Why nobody can pick it here. Whoever sends it anyway is refused with the same words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
}

impl PlanApproval {
    /// The two lines as text, with `picked` for this plan alone. A choice that is none of the
    /// options, which only a line or a program can write, says what it does in words of its own,
    /// with the cases that stand over it.
    #[must_use]
    pub fn lines(&self, picked: Option<&OutsidePlan>) -> [String; 2] {
        let how_far = match picked {
            None => self.how_far.to_string(),
            Some(picked) => match self.option_of(picked) {
                Some(option) => option.how_far.to_string(),
                None => {
                    let all: Together<'_> = self.floors.iter().chain([picked]).collect();
                    let held = all.as_one();
                    format!("{}. {} {}.", held.choice().label(), held.says(), self.title)
                }
            },
        };
        [self.starts.clone(), how_far]
    }

    /// The option that picks `value`.
    #[must_use]
    pub fn option_of(&self, value: &OutsidePlan) -> Option<&LeewayOption> {
        self.options.iter().find(|option| option.value == *value)
    }
}
