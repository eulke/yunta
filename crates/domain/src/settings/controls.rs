//! Control metadata for the layer editor. Choices come from the resolved draft,
//! including its parents. Credentials and executable arguments stay out of suggestions.

use std::collections::BTreeSet;

use super::{
    ConfigAgentProfileChoice, ConfigCatalog, ConfigField, ConfigProviderChoice, ConfigQuantity,
    FieldRules,
};
use crate::config::{
    effort_choices, AskPolicy, Config, ConfigLayer, ConfigScope, KnownCli, ReadMode,
};
use crate::ingestion::MAX_ADOPTION_LEVEL;
use crate::outside_plan::Choice;

pub(super) fn explain_limit(
    path: &[String],
    origin: Option<&str>,
    effective: Option<&str>,
) -> String {
    let value = effective.filter(|s| !s.is_empty()).unwrap_or("none");
    match path.join(".").as_str() {
        "defaults.loads" => {
            "A project cannot enable personal settings. Check the trusted layer.".into()
        }
        "env.pass" if value == "none" => {
            "No variables pass through. A trusted layer must authorize them first.".into()
        }
        "permissions.read.mode" => {
            "A project can only restrict access. Check the parent policy.".into()
        }
        "permissions.outside_plan" => {
            format!("Every layer counts, and the strictest decides each file: {value}.")
        }
        "side_chat.enabled" => {
            "Another layer turned the side chat off. This layer cannot turn it on.".into()
        }
        "limits.downstream_cost" | "limits.downstream_tokens" => {
            let who = origin.unwrap_or("Another layer");
            format!("{who} keeps {value}. This layer can keep more, not less.")
        }
        name if name.starts_with("limits.") || name.starts_with("side_chat.") => match origin {
            Some(name) => format!("{name} limits this setting to {value}."),
            None => format!("The inherited limit is {value}. This layer cannot raise it."),
        },
        name if name.starts_with("prices.") => {
            "The machine or the organization sets prices, and those hold.".into()
        }
        _ => "The effective value includes constraints from other layers.".into(),
    }
}

impl ConfigCatalog {
    /// The provider an agent profile that writes `name` runs on: the one of that ID, or the CLI whose
    /// program has that name.
    #[must_use]
    pub fn provider(&self, name: &str) -> Option<&ConfigProviderChoice> {
        let by_id = |id: &str| self.providers.iter().find(|provider| provider.id == id);
        by_id(name).or_else(|| by_id(KnownCli::lookup(name)?.profile().id))
    }

    pub(super) fn resolved(config: &Config) -> Self {
        let host = &config.host;
        let run = &config.run;
        let mut ids: BTreeSet<_> = host.providers.keys().cloned().collect();
        ids.extend(KnownCli::ALL.iter().filter_map(|cli| host.builtin_id(*cli)));
        let providers = ids
            .into_iter()
            .filter_map(|id| {
                let cli = match host.resolve_provider_config(&id).ok()? {
                    Some((_, profile)) => profile.cli,
                    None => KnownCli::lookup(id.as_str()),
                };
                Some(ConfigProviderChoice {
                    id: id.to_string(),
                    cli: cli.map(|c| c.profile().id.to_string()),
                    efforts: cli
                        .into_iter()
                        .flat_map(effort_choices)
                        .map(String::from)
                        .collect(),
                })
            })
            .collect();
        let agent_profiles = run
            .agent_profiles
            .iter()
            .map(|(name, agent_profile)| ConfigAgentProfileChoice {
                name: name.to_string(),
                provider: agent_profile.provider.to_string(),
                model: agent_profile.model.clone(),
                effort: agent_profile.effort.clone(),
                fallback: agent_profile
                    .fallback
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                icon: agent_profile.icon,
                personality: agent_profile.personality.clone(),
            })
            .collect();
        Self {
            providers,
            agent_profiles,
            assignments: run.assignments.clone(),
            commands: run.commands.keys().map(ToString::to_string).collect(),
            environments: run
                .workspace
                .environments
                .keys()
                .map(ToString::to_string)
                .collect(),
            secrets: host.secrets.keys().map(ToString::to_string).collect(),
        }
    }
}

impl FieldRules {
    pub(super) fn for_control(
        key: &str,
        kind: &str,
        quantity: Option<ConfigQuantity>,
    ) -> Option<Self> {
        if kind != "number" && quantity.is_none() {
            return None;
        }
        let max = match key {
            "adoption.level" => Some(u64::from(MAX_ADOPTION_LEVEL)),
            _ if quantity.is_some() => None,
            _ => Some(u64::from(u32::MAX)),
        };
        let zero = match key {
            "limits.disk"
            | "limits.object_size"
            | "limits.artifact_size"
            | "limits.checkpoint_size" => {
                Some("Zero requests no limit. An inherited ceiling still applies.")
            }
            "limits.visits" => Some("Zero prevents every step from starting."),
            "limits.parallel_runs" => Some("Zero blocks new runs."),
            "limits.parallel_environments" => Some("Zero still allows one environment."),
            "limits.parallel_sessions" => Some("Zero still allows one task session."),
            "limits.max_concurrent_runs_per_repo" => {
                Some("Zero still allows one worker lease per repository.")
            }
            "limits.tool_output_inline" => {
                Some("Zero uses the engine default unless a parent sets a limit.")
            }
            "limits.inline_context" => Some("Zero requests no inline context."),
            "limits.contest_rounds" => Some("Zero prevents contest rounds."),
            "limits.session_idle" | "limits.session_wall" => {
                Some("Zero requests a zero-second timeout. Reset to use the inherited timeout.")
            }
            "limits.session_processes" | "limits.session_memory" => {
                Some("Zero requests a zero resource allowance. Reset to inherit the session limit.")
            }
            _ if key.starts_with("prices.") => Some("Zero is a model that costs nothing."),
            "limits.call_depth" => Some("Zero prevents nested workflow calls."),
            "limits.knowledge_calls_per_session" => Some("Zero prevents knowledge lookups."),
            "forge.poll" => Some("Zero turns off periodic checks."),
            "merge_queue.max_repairs" => Some("Zero disables repair attempts."),
            _ => None,
        };
        let above_zero = match quantity {
            // Leaving a limit out is what says there is none.
            Some(ConfigQuantity::Money | ConfigQuantity::Tokens) => !key.starts_with("prices."),
            Some(ConfigQuantity::Duration | ConfigQuantity::Bytes) | None => {
                key == "limits.judgment_timeout"
            }
        };
        Some(Self {
            min: Some(u64::from(above_zero)),
            max,
            quantity,
            zero: zero.map(String::from),
            ..Self::default()
        })
    }
}

pub(super) fn restrict_choices(
    field: &mut ConfigField,
    scope: ConfigScope,
    parents: &[ConfigLayer],
    base: &Config,
    origin: Option<&str>,
) {
    let project = scope == ConfigScope::Project;
    let mut block = |choice: &str, reason: &str| {
        field
            .rules
            .get_or_insert_default()
            .blocked
            .insert(choice.into(), reason.into());
    };
    match field.path.join(".").as_str() {
        "defaults.loads" if project => {
            block("person", "Only trusted host settings can enable this.")
        }
        "defaults.ask" if base.run.default_ask == AskPolicy::Always => {
            block("when_needed", "A policy requires a decision every time.")
        }
        "limits.strict_budget" if base.run.limits.strict_budget => block(
            "false",
            "A policy requires providers to enforce limits exactly.",
        ),
        "side_chat.enabled" if !base.host.side_chat.enabled => {
            let reason = match origin {
                Some("Shared defaults") => "A shared setting turned the side chat off.",
                Some("Organization") => "An organization setting turned the side chat off.",
                Some("Personal") => "A personal setting turned the side chat off.",
                Some("Machine") => "A machine setting turned the side chat off.",
                Some("Organization policy") => "Organization policy turned the side chat off.",
                _ => "Another setting turned the side chat off.",
            };
            block("true", reason)
        }
        "permissions.read.mode" if project || parents.iter().any(|p| p.explicit_read_mode) => {
            let mode = base.host.read.mode;
            if mode > ReadMode::Open {
                block(
                    "open",
                    "This layer cannot expand the inherited home access.",
                );
            }
            if mode > ReadMode::PrivateHome {
                block("private-home", "A parent layer permits only listed paths.");
            }
        }
        "permissions.outside_plan" => {
            for choice in Choice::ALL {
                if let Some(line) = base.run.permissions.outside_plan.blocks(choice) {
                    block(choice.key(), &line);
                }
            }
        }
        _ => {}
    }
}
