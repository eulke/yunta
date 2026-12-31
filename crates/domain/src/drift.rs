//! What a person's configuration says now that differs from what a run froze at its start.
//!
//! A run freezes its configuration when it starts, and a live run never rereads a file. When a
//! session node fails, its decision lists `rebind`, which applies to the run only the agent profile
//! definitions the configuration now gives that node's agent profiles and their fallbacks; every other
//! difference is named, so the person knows a new run takes it. Both come from two values, the
//! frozen [`RunConfig`] and the one a start would freeze now: the engine reads the files once to
//! build the second, and replay reads neither, because `rebind` records each definition it
//! applies as its own event.
//!
//! [`frozen_keys`] compares serialized top-level keys instead of a list of fields, so a key added
//! to [`RunConfig`] is covered without touching this module. Not a configuration refresh: the
//! rejected alternative, rereading the whole configuration on retry, would change commands and
//! guards under a run whose earlier visits were judged by the old ones.
//!
//! The sentences a decision shows about the drift ([`heading`], [`kept`]) are worded here beside
//! the option labels, and the view carries them, so every screen paints the same words instead
//! of each building them from keys and layers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::config::{AgentProfile, ConfigScope, RunConfig};
use crate::id::AgentName;

/// The words of the option that applies the agent profile definitions the configuration now gives.
pub const REBIND_LABEL: &str = "Apply the new agent profile from here";

/// The words of `retry` when `rebind` is on offer: a retry keeps the agent profile the run has.
pub const RETRY_AS_IT_WAS_LABEL: &str = "Retry as it was";

/// The first line of a drift: the file that defines the changed agent profiles now, named as the
/// project names it, or the configuration when no one file does:
/// `Your .yunta/config.yaml changed since this run started:`.
#[must_use]
pub fn heading(defined_in: Option<ConfigScope>) -> String {
    let what = match defined_in {
        Some(ConfigScope::Project) => ".yunta/config.yaml",
        Some(ConfigScope::Shared) => "shared configuration",
        Some(ConfigScope::Person) => "~/.yunta/config.yaml",
        Some(ConfigScope::Machine | ConfigScope::Organization | ConfigScope::RunFlags) | None => {
            "configuration"
        }
    };
    format!("Your {what} changed since this run started:")
}

/// The sentence that names what else the configuration changed, which a live run keeps:
/// `It also changed commands, guards: a live run keeps what it started with. Start a new run to
/// take them.` Without `also` when no agent profile changed, and `None` when nothing else did.
#[must_use]
pub fn kept(keys: &[String], agent_profiles_changed: bool) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    let also = if agent_profiles_changed { " also" } else { "" };
    Some(format!(
        "It{also} changed {}: a live run keeps what it started with. Start a new run to take them.",
        keys.join(", ")
    ))
}

/// The [`RunConfig`] key that holds agent profile definitions, which `rebind` applies and
/// [`frozen_keys`] therefore never names.
const AGENT_PROFILES_KEY: &str = "agent_profiles";

/// Why the configuration holds no agent profile change for `rebind` to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoAgentProfileChange {
    /// The configuration defines every agent profile the node starts from as the run has it.
    Unchanged,
    /// The configuration no longer defines an agent profile the node starts from.
    Undefined { agent_profile: AgentName },
}

impl fmt::Display for NoAgentProfileChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unchanged => f.write_str(
                "the configuration defines the agent profile as the run has it; change the agent profile in \
                 the configuration, then apply it",
            ),
            Self::Undefined { agent_profile } => write!(
                f,
                "the configuration no longer defines agent profile `{agent_profile}`; define it again, then \
                 apply it"
            ),
        }
    }
}

/// The agent profile definitions `rebind` applies: for each agent profile in `roots`, and each agent profile the
/// fallbacks of `now` reach from them, the definition `now` gives when the run has another or
/// none. With no roots, the node takes the run's first agent profile, so that agent profile is the root.
///
/// # Errors
///
/// [`NoAgentProfileChange`] when no definition differs, or when `now` no longer defines a root.
pub fn agent_profile_change(
    frozen: &RunConfig,
    now: &RunConfig,
    roots: &[AgentName],
) -> Result<BTreeMap<AgentName, AgentProfile>, NoAgentProfileChange> {
    let first = frozen
        .agent_profiles
        .keys()
        .filter(|name| frozen.configured_agent_profile(name))
        .take(usize::from(roots.is_empty()));
    let roots: Vec<&AgentName> = roots
        .iter()
        .chain(first)
        .filter(|name| frozen.role_plan.workflow_role(name).is_none())
        .collect();
    if let Some(agent_profile) = roots.iter().find(|r| !now.agent_profiles.contains_key(**r)) {
        return Err(NoAgentProfileChange::Undefined {
            agent_profile: (*agent_profile).clone(),
        });
    }
    let reached = now.agent_profiles_from(roots).into_iter();
    let changed = reached.filter(|(name, now)| {
        // Rebinding drops a person's model picks. A new face alone cannot warrant that.
        frozen.agent_profiles.get(*name).is_none_or(|old| {
            let AgentProfile {
                provider,
                model,
                effort,
                fallback,
                personality,
                icon: _,
            } = old;
            provider != &now.provider
                || model != &now.model
                || effort != &now.effort
                || fallback != &now.fallback
                || personality != &now.personality
        })
    });
    let change: BTreeMap<AgentName, AgentProfile> = changed
        .filter(|(name, _)| frozen.role_plan.workflow_role(name).is_none())
        .map(|(name, now)| (name.clone(), now.clone()))
        .collect();
    if change.is_empty() {
        return Err(NoAgentProfileChange::Unchanged);
    }
    Ok(change)
}

/// The top-level configuration keys whose value `now` states differently from `frozen`, other
/// than `agent_profiles`, in key order. A live run keeps these; a new run takes them.
#[must_use]
pub fn frozen_keys(frozen: &RunConfig, now: &RunConfig) -> Vec<String> {
    let as_object = |config: &RunConfig| match serde_json::to_value(config) {
        Ok(serde_json::Value::Object(map)) => map,
        Ok(_) | Err(_) => serde_json::Map::new(),
    };
    let (frozen, now) = (as_object(frozen), as_object(now));
    frozen
        .keys()
        .chain(now.keys())
        .filter(|key| !matches!(key.as_str(), AGENT_PROFILES_KEY | "role_plan"))
        .filter(|key| frozen.get(*key) != now.get(*key))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::ProviderId;

    fn agent_profile(provider: &str, model: &str, fallback: &[&str]) -> AgentProfile {
        AgentProfile {
            model: Some(model.into()),
            fallback: fallback.iter().map(|each| each.parse().unwrap()).collect(),
            ..AgentProfile::new(ProviderId::parse(provider).unwrap())
        }
    }

    fn name(raw: &str) -> AgentName {
        AgentName::parse(raw).unwrap()
    }

    /// Changing the drawing alone cannot drop the model a person picked. Changing how the
    /// agent profile works gives them a choice to apply the new instructions.
    #[test]
    fn agent_profile_identity_only_requires_rebind_for_a_change_in_behavior() {
        let mut frozen = RunConfig::default();
        let key = name("builder");
        frozen
            .agent_profiles
            .insert(key.clone(), agent_profile("claude", "opus", &[]));
        let mut now = frozen.clone();
        now.agent_profiles.get_mut(&key).unwrap().icon = Some(crate::config::AgentProfileIcon::Cat);
        assert_eq!(
            agent_profile_change(&frozen, &now, &[]),
            Err(NoAgentProfileChange::Unchanged)
        );
        now.agent_profiles.get_mut(&key).unwrap().personality =
            Some("Check the evidence.".parse().unwrap());
        assert_eq!(
            agent_profile_change(&frozen, &now, &[]).unwrap(),
            now.agent_profiles
        );
    }

    /// The change holds the node's agent profile and the fallback its new definition names, never a
    /// agent profile the node does not reach; an unchanged or vanished agent profile holds none.
    #[test]
    fn an_agent_profile_change_holds_what_the_node_reaches_in_the_new_definitions() {
        let mut frozen = RunConfig::default();
        frozen
            .agent_profiles
            .insert(name("builder"), agent_profile("claude", "opus", &[]));
        frozen
            .agent_profiles
            .insert(name("judge"), agent_profile("claude", "opus", &[]));
        let mut now = frozen.clone();
        assert_eq!(
            agent_profile_change(&frozen, &now, &[name("builder")]),
            Err(NoAgentProfileChange::Unchanged)
        );
        now.agent_profiles.insert(
            name("builder"),
            agent_profile("antigravity", "gemini-4-neon", &["spare"]),
        );
        now.agent_profiles
            .insert(name("spare"), agent_profile("codex", "gpt-6.2-sol", &[]));
        now.agent_profiles
            .insert(name("judge"), agent_profile("codex", "gpt-6.2-sol", &[]));
        let change = agent_profile_change(&frozen, &now, &[name("builder")]).unwrap();
        assert_eq!(
            change.keys().cloned().collect::<Vec<_>>(),
            vec![name("builder"), name("spare")]
        );
        assert_eq!(
            agent_profile_change(&frozen, &now, &[])
                .unwrap()
                .keys()
                .next(),
            Some(&name("builder"))
        );
        now.agent_profiles.remove(&name("builder"));
        assert_eq!(
            agent_profile_change(&frozen, &now, &[name("builder")]),
            Err(NoAgentProfileChange::Undefined {
                agent_profile: name("builder")
            })
        );
    }

    /// Every top-level key that differs is named, though this module names none of them, and
    /// `agent_profiles` never is.
    #[test]
    fn frozen_keys_name_every_differing_key_but_agent_profiles() {
        let frozen = RunConfig::default();
        let mut now = frozen.clone();
        now.agent_profiles
            .insert(name("builder"), agent_profile("claude", "opus", &[]));
        assert!(frozen_keys(&frozen, &now).is_empty());
        now.limits.visits = frozen.limits.visits + 1;
        now.metrics_enabled = !frozen.metrics_enabled;
        assert_eq!(frozen_keys(&frozen, &now), ["limits", "metrics_enabled"]);
    }

    /// The heading names the file that defines the changed agent profile when one layer does, and the
    /// configuration otherwise; the sentence names every other key, says `also` only beside a
    /// agent profile change, and is absent when nothing else changed.
    #[test]
    fn a_drift_reads_the_file_that_changed_and_what_a_live_run_keeps() {
        assert_eq!(
            heading(Some(ConfigScope::Project)),
            "Your .yunta/config.yaml changed since this run started:"
        );
        assert_eq!(
            heading(Some(ConfigScope::Person)),
            "Your ~/.yunta/config.yaml changed since this run started:"
        );
        for scope in [
            None,
            Some(ConfigScope::Machine),
            Some(ConfigScope::Organization),
            Some(ConfigScope::RunFlags),
        ] {
            assert_eq!(
                heading(scope),
                "Your configuration changed since this run started:"
            );
        }
        let keys = ["commands".to_string(), "guards".to_string()];
        assert_eq!(
            kept(&keys, true).as_deref(),
            Some(
                "It also changed commands, guards: a live run keeps what it started with. \
                 Start a new run to take them."
            )
        );
        assert_eq!(
            kept(&keys[1..], false).as_deref(),
            Some("It changed guards: a live run keeps what it started with. Start a new run to take them.")
        );
        assert_eq!(kept(&[], true), None);
    }
}
