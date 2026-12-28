//! What is left of the plan a person has with a provider, as its CLI says it.
//!
//! A provider limits a plan by windows of time: some hours, a week, a week of one model. Which
//! windows there are, and how long each lasts, is the provider's to change, so nothing here names
//! one: a [`QuotaWindow`] says what it is called, what it limits and when it starts again.
//!
//! Called a quota because `plan` is the task plan of a run. Not a limit of a run
//! ([`crate::spend::SpendLimit`]): nothing stops a run at a quota but the provider.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_provider_catalog::KnownCli;

use crate::id::Timestamp;
use crate::model::is_of_family;
use crate::spend::MeterLevel;

/// One window of a plan, and how much of it is used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QuotaWindow {
    /// How the CLI tells it from the others: `five_hour`, `seven_day`.
    pub id: String,
    /// What people read: `5 hours`, `Week`, `Week, Fable`.
    pub name: String,
    /// The models it limits, by family or by how their IDs begin. Empty when it limits them all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// From 0 to 100.
    pub used_percent: u8,
    /// When it starts again. Absent when the CLI does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<Timestamp>,
}

impl QuotaWindow {
    /// Whether it limits `model`, an ID of a provider of `cli`.
    #[must_use]
    pub fn limits(&self, cli: Option<KnownCli>, model: &str) -> bool {
        self.models.is_empty()
            || self
                .models
                .iter()
                .any(|name| is_of_family(cli, model, name) || model.starts_with(name.as_str()))
    }

    /// How close it is to being used up.
    #[must_use]
    pub fn level(&self) -> MeterLevel {
        MeterLevel::at(u32::from(self.used_percent))
    }

    /// Whether a run that starts now may not fit in what is left.
    #[must_use]
    pub fn is_low(&self) -> bool {
        self.level() != MeterLevel::Clear
    }

    /// Whether it still says something at `now`: it has not started again since it was read.
    #[must_use]
    pub fn holds_at(&self, now: Timestamp) -> bool {
        self.resets_at.is_none_or(|resets| resets > now)
    }
}

/// What a CLI said of the windows of a plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QuotaReading {
    pub windows: Vec<QuotaWindow>,
    /// Whether it named every window. Otherwise the ones it left out are as they were.
    pub complete: bool,
}

impl QuotaReading {
    /// What is known once `newer` is read after `self`.
    #[must_use]
    pub fn then(mut self, newer: Self) -> Self {
        if newer.complete {
            return newer;
        }
        for window in newer.windows {
            match self.windows.iter_mut().find(|known| known.id == window.id) {
                Some(known) => *known = window,
                None => self.windows.push(window),
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: &str, used_percent: u8) -> QuotaWindow {
        QuotaWindow {
            id: id.to_string(),
            name: id.to_string(),
            models: Vec::new(),
            used_percent,
            resets_at: Some(Timestamp::from_millis(100)),
        }
    }

    #[test]
    fn a_partial_reading_keeps_the_windows_it_leaves_out() {
        let first = QuotaReading {
            windows: vec![window("five_hour", 10), window("seven_day", 50)],
            complete: true,
        };
        let partial = QuotaReading {
            windows: vec![window("five_hour", 12)],
            complete: false,
        };
        assert_eq!(
            first.clone().then(partial).windows,
            [window("five_hour", 12), window("seven_day", 50)]
        );
        let whole = QuotaReading {
            windows: vec![window("seven_day", 51)],
            complete: true,
        };
        assert_eq!(first.then(whole.clone()), whole);
    }

    #[test]
    fn a_window_limits_the_models_it_names() {
        let mut week = window("seven_day_fable", 84);
        let claude = Some(KnownCli::Claude);
        assert!(week.limits(claude, "claude-haiku-5-5"));
        week.models = vec!["fable".to_string()];
        assert!(week.limits(claude, "claude-fable-5-2"));
        assert!(!week.limits(claude, "claude-haiku-5-5"));
        week.models = vec!["gemini".to_string()];
        assert!(week.limits(Some(KnownCli::Antigravity), "gemini-4-neon"));
    }

    #[test]
    fn a_window_is_low_before_it_is_used_up() {
        for (used, level) in [
            (79, MeterLevel::Clear),
            (80, MeterLevel::Near),
            (99, MeterLevel::Near),
            (100, MeterLevel::Reached),
        ] {
            let week = window("seven_day", used);
            assert_eq!(week.level(), level, "{used}");
            assert_eq!(week.is_low(), level != MeterLevel::Clear, "{used}");
        }
    }

    #[test]
    fn a_window_that_started_again_says_nothing() {
        let week = window("seven_day", 84);
        assert!(week.holds_at(Timestamp::from_millis(99)));
        assert!(!week.holds_at(Timestamp::from_millis(100)));
    }
}
