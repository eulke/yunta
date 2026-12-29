//! What a person's configuration says now that differs from what a run froze at its start.
//!
//! A run freezes its configuration when it starts, and a live run never rereads a file. When a
//! session node fails, its decision lists `rebind`, which applies to the run only the runner
//! definitions the configuration now gives that node's runners and their fallbacks; every other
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

use crate::config::{ConfigScope, RunConfig, RunnerConfig};
use crate::id::RunnerName;

/// The words of the option that applies the runner definitions the configuration now gives.
pub const REBIND_LABEL: &str = "Apply the new runner from here";

/// The words of `retry` when `rebind` is on offer: a retry keeps the runner the run has.
pub const RETRY_AS_IT_WAS_LABEL: &str = "Retry as it was";

/// The first line of a drift: the file that defines the changed runners now, named as the
/// project names it, or the configuration when no one file does:
/// `Your .yunta/config.yaml changed since this run started:`.
#[must_use]
pub fn heading(defined_in: Option<ConfigScope>) -> String {
    let what = match defined_in {
        Some(ConfigScope::Project) => ".yunta/config.yaml",
        Some(ConfigScope::Person) => "~/.yunta/config.yaml",
        Some(ConfigScope::Machine | ConfigScope::Organization | ConfigScope::RunFlags) | None => {
            "configuration"
        }
    };
    format!("Your {what} changed since this run started:")
}

/// The sentence that names what else the configuration changed, which a live run keeps:
/// `It also changed commands, guards: a live run keeps what it started with. Start a new run to
/// take them.` Without `also` when no runner changed, and `None` when nothing else did.
#[must_use]
pub fn kept(keys: &[String], runners_changed: bool) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    let also = if runners_changed { " also" } else { "" };
    Some(format!(
        "It{also} changed {}: a live run keeps what it started with. Start a new run to take them.",
        keys.join(", ")
    ))
}

/// The [`RunConfig`] key that holds runner definitions, which `rebind` applies and
/// [`frozen_keys`] therefore never names.
const RUNNERS_KEY: &str = "runners";

/// Why the configuration holds no runner change for `rebind` to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoRunnerChange {
    /// The configuration defines every runner the node starts from as the run has it.
    Unchanged,
    /// The configuration no longer defines a runner the node starts from.
    Undefined { runner: RunnerName },
}

impl fmt::Display for NoRunnerChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unchanged => f.write_str(
                "the configuration defines the runner as the run has it; change the runner in \
                 the configuration, then apply it",
            ),
            Self::Undefined { runner } => write!(
                f,
                "the configuration no longer defines runner `{runner}`; define it again, then \
                 apply it"
            ),
        }
    }
}

/// The runner definitions `rebind` applies: for each runner in `roots`, and each runner the
/// fallbacks of `now` reach from them, the definition `now` gives when the run has another or
/// none. With no roots, the node takes the run's first runner, so that runner is the root.
///
/// # Errors
///
/// [`NoRunnerChange`] when no definition differs, or when `now` no longer defines a root.
pub fn runner_change(
    frozen: &RunConfig,
    now: &RunConfig,
    roots: &[RunnerName],
) -> Result<BTreeMap<RunnerName, RunnerConfig>, NoRunnerChange> {
    let first = frozen.runners.keys().take(usize::from(roots.is_empty()));
    let roots: Vec<&RunnerName> = roots.iter().chain(first).collect();
    if let Some(runner) = roots.iter().find(|r| !now.runners.contains_key(**r)) {
        return Err(NoRunnerChange::Undefined {
            runner: (*runner).clone(),
        });
    }
    let reached = now.runners_from(roots).into_iter();
    let changed = reached.filter(|(name, now)| {
        // Rebinding drops a person's model picks. A new face alone cannot warrant that.
        frozen.runners.get(*name).is_none_or(|old| {
            let RunnerConfig {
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
    let change: BTreeMap<RunnerName, RunnerConfig> = changed
        .map(|(name, now)| (name.clone(), now.clone()))
        .collect();
    if change.is_empty() {
        return Err(NoRunnerChange::Unchanged);
    }
    Ok(change)
}

/// The top-level configuration keys whose value `now` states differently from `frozen`, other
/// than `runners`, in key order. A live run keeps these; a new run takes them.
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
        .filter(|key| key.as_str() != RUNNERS_KEY)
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

    fn runner(provider: &str, model: &str, fallback: &[&str]) -> RunnerConfig {
        RunnerConfig {
            model: Some(model.into()),
            fallback: fallback.iter().map(|each| each.parse().unwrap()).collect(),
            ..RunnerConfig::new(ProviderId::parse(provider).unwrap())
        }
    }

    fn name(raw: &str) -> RunnerName {
        RunnerName::parse(raw).unwrap()
    }

    /// Changing the drawing alone cannot drop the model a person picked. Changing how the
    /// runner works gives them a choice to apply the new instructions.
    #[test]
    fn runner_identity_only_requires_rebind_for_a_change_in_behavior() {
        let mut frozen = RunConfig::default();
        let key = name("builder");
        frozen
            .runners
            .insert(key.clone(), runner("claude", "opus", &[]));
        let mut now = frozen.clone();
        now.runners.get_mut(&key).unwrap().icon = Some(crate::config::RunnerIcon::Cat);
        assert_eq!(
            runner_change(&frozen, &now, &[]),
            Err(NoRunnerChange::Unchanged)
        );
        now.runners.get_mut(&key).unwrap().personality =
            Some("Check the evidence.".parse().unwrap());
        assert_eq!(runner_change(&frozen, &now, &[]).unwrap(), now.runners);
    }

    /// The change holds the node's runner and the fallback its new definition names, never a
    /// runner the node does not reach; an unchanged or vanished runner holds none.
    #[test]
    fn a_runner_change_holds_what_the_node_reaches_in_the_new_definitions() {
        let mut frozen = RunConfig::default();
        frozen
            .runners
            .insert(name("builder"), runner("claude", "opus", &[]));
        frozen
            .runners
            .insert(name("judge"), runner("claude", "opus", &[]));
        let mut now = frozen.clone();
        assert_eq!(
            runner_change(&frozen, &now, &[name("builder")]),
            Err(NoRunnerChange::Unchanged)
        );
        now.runners.insert(
            name("builder"),
            runner("antigravity", "gemini-4-neon", &["spare"]),
        );
        now.runners
            .insert(name("spare"), runner("codex", "gpt-6.2-sol", &[]));
        now.runners
            .insert(name("judge"), runner("codex", "gpt-6.2-sol", &[]));
        let change = runner_change(&frozen, &now, &[name("builder")]).unwrap();
        assert_eq!(
            change.keys().cloned().collect::<Vec<_>>(),
            vec![name("builder"), name("spare")]
        );
        assert_eq!(
            runner_change(&frozen, &now, &[]).unwrap().keys().next(),
            Some(&name("builder"))
        );
        now.runners.remove(&name("builder"));
        assert_eq!(
            runner_change(&frozen, &now, &[name("builder")]),
            Err(NoRunnerChange::Undefined {
                runner: name("builder")
            })
        );
    }

    /// Every top-level key that differs is named, though this module names none of them, and
    /// `runners` never is.
    #[test]
    fn frozen_keys_name_every_differing_key_but_runners() {
        let frozen = RunConfig::default();
        let mut now = frozen.clone();
        now.runners
            .insert(name("builder"), runner("claude", "opus", &[]));
        assert!(frozen_keys(&frozen, &now).is_empty());
        now.limits.visits = frozen.limits.visits + 1;
        now.metrics_enabled = !frozen.metrics_enabled;
        assert_eq!(frozen_keys(&frozen, &now), ["limits", "metrics_enabled"]);
    }

    /// The heading names the file that defines the changed runner when one layer does, and the
    /// configuration otherwise; the sentence names every other key, says `also` only beside a
    /// runner change, and is absent when nothing else changed.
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
