//! What an adapter declares it can do: its capabilities, constant for the
//! adapter's lifetime. The engine reads them before it asks for anything and
//! never emulates what an adapter does not declare. Each capability's absence
//! has one policy in [`crate::port::policy`]: `yunta check` refuses a
//! workflow that needs what an adapter lacks, or the run goes on under a
//! stated fallback and records it as `capability_degraded`. The struct is also
//! the `capabilities` field of `agent_session_opened`, so the log and the
//! [`crate::port::ProviderRuntime`] trait share one definition.

use std::fmt;

use serde::{Deserialize, Serialize};

/// An adapter's declared capabilities. Constant for the
/// lifetime of the adapter — the engine consults this before asking
/// for anything, and never emulates what is not declared.
///
/// Lives in `yunta-core` rather than `yunta-adapters` because it is also
/// the shape of `agent_session_opened`'s `capabilities` field;
/// both the event log and the [`crate::port::ProviderRuntime`] trait
/// share this one definition instead of duplicating it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(default)]
pub struct Capabilities {
    /// Can resume a previous conversation via `resume_session()`.
    pub resume_session: bool,
    /// What this adapter can build to keep a session's writes inside
    /// its fence. `None` means nothing: the post-check diff is the only
    /// thing that catches a write outside the scope. A log written
    /// before the fence existed carries `edit_hooks` instead, which this
    /// field's `default` reads as `None`.
    pub fence: FenceLevel,
    /// Distinguishes permission profiles (`read_only`/`edit`/`full`).
    pub permission_profiles: bool,
    /// Can add an agent's instructions (`SessionOpenRequest.agent`), which the
    /// run resolved from its own definition, to its CLI's own.
    pub custom_agents: bool,
    /// Emits trustworthy token usage in the stream.
    pub usage_reporting: bool,
    /// Can mount skill directories (`SessionOpenRequest.skills`) by the
    /// CLI's native mechanism. A skill is added instruction,
    /// never correctness: absence degrades with `capability_degraded`,
    /// never a fatal error.
    #[serde(default)]
    pub skills: bool,
    /// Can connect to Yunta's per-run MCP server as a client.
    pub run_tools: bool,
    /// Can confine a session's process to no network access, enforcing a
    /// node's `network: false`. Declarative policy is never an OS sandbox
    /// Yunta core promises: where this is absent, a node's
    /// `network: false` degrades with `capability_degraded` — recorded for
    /// policy and audit, never enforced.
    #[serde(default)]
    pub network_isolation: bool,
    /// Whether the CLI reports a session's token use while the session
    /// runs, so the run's token cap can end the session as it passes the
    /// cap. Absent, the cap is checked when the session ends.
    #[serde(default)]
    pub mid_session_token_cap: bool,
    /// How the model in this adapter's sessions calls a tool of a server
    /// the adapter mounts — the name every text the engine shows a
    /// session gives a run tool, so a session never calls a name its CLI
    /// does not have.
    #[serde(default)]
    pub tool_naming: ToolNaming,
}

/// How a CLI names the tools of an MCP server it mounts, as its model
/// calls them: a rule over the server's name and the tool's, never a
/// table, so it names every tool — including one added after the
/// adapter was written.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ToolNaming {
    /// The tool's own name: `yunta_task`.
    #[default]
    Bare,
    /// `mcp__<server>__<tool>`, the server's name as it was configured.
    McpPrefixed,
    /// `mcp__<server>__<tool>`, with every `-` of the server's name
    /// written `_`.
    McpPrefixedUnderscored,
}

impl ToolNaming {
    /// What the model calls `tool` of `server` by.
    pub fn call_name(self, server: &str, tool: &str) -> String {
        match self {
            ToolNaming::Bare => tool.to_string(),
            ToolNaming::McpPrefixed => format!("mcp__{server}__{tool}"),
            ToolNaming::McpPrefixedUnderscored => {
                format!("mcp__{}__{tool}", server.replace('-', "_"))
            }
        }
    }

    /// The tool of `server` that `called` names under this rule, when it
    /// names one of that server's.
    pub fn tool_of<'a>(self, server: &str, called: &'a str) -> Option<&'a str> {
        let prefix = self.call_name(server, "");
        called.strip_prefix(prefix.as_str())
    }
}

/// What an adapter can build to keep a session's writes inside its
/// fence. Three levels, because three is what the market has: nothing;
/// a judgement before each file-tool call; or a filesystem sandbox the
/// process itself runs under. A level names what is built, never how a
/// call reaches the engine: a hook, an extension and a delegated program
/// that each ask before a write are one level, `tool_calls`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FenceLevel {
    #[default]
    None,
    ToolCalls,
    Filesystem,
}

/// One capability an adapter can declare: the closed set of
/// [`Capabilities`] fields, spelled the way `capability_degraded` records
/// them (`resume_session`, `run_tools`, …). The engine names the
/// capability it consulted with this type, so a degradation can never
/// cite a capability no adapter has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    ResumeSession,
    Fence,
    PermissionProfiles,
    CustomAgents,
    UsageReporting,
    Skills,
    RunTools,
    NetworkIsolation,
    MidSessionTokenCap,
}

impl Capability {
    /// Every capability an adapter can declare. The closed set, in the
    /// order [`Capabilities`] declares them — what a table about
    /// capabilities is checked against, so one added here and nowhere
    /// else stops compiling or fails its test.
    pub const ALL: [Capability; 9] = [
        Capability::ResumeSession,
        Capability::Fence,
        Capability::PermissionProfiles,
        Capability::CustomAgents,
        Capability::UsageReporting,
        Capability::Skills,
        Capability::RunTools,
        Capability::NetworkIsolation,
        Capability::MidSessionTokenCap,
    ];

    /// The field name, as the log spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::ResumeSession => "resume_session",
            Capability::Fence => "fence",
            Capability::PermissionProfiles => "permission_profiles",
            Capability::CustomAgents => "custom_agents",
            Capability::UsageReporting => "usage_reporting",
            Capability::Skills => "skills",
            Capability::RunTools => "run_tools",
            Capability::NetworkIsolation => "network_isolation",
            Capability::MidSessionTokenCap => "mid_session_token_cap",
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Capabilities {
    /// Whether this adapter declares `capability`. The engine asks here
    /// before relying on anything a capability names, and records a
    /// `capability_degraded` for the same [`Capability`] when the answer
    /// is `false`.
    pub fn declares(&self, capability: Capability) -> bool {
        match capability {
            Capability::ResumeSession => self.resume_session,
            Capability::Fence => self.fence != FenceLevel::None,
            Capability::PermissionProfiles => self.permission_profiles,
            Capability::CustomAgents => self.custom_agents,
            Capability::UsageReporting => self.usage_reporting,
            Capability::Skills => self.skills,
            Capability::RunTools => self.run_tools,
            Capability::NetworkIsolation => self.network_isolation,
            Capability::MidSessionTokenCap => self.mid_session_token_cap,
        }
    }
}

/// Two-tier capability model: static Tier 1 `minimum` declared before
/// session initialization, and optional Tier 2 `negotiated` resolved once
/// `initialize` completes on a live session.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct TieredCapabilities {
    /// Tier 1: static baseline capabilities declared before `initialize`.
    pub minimum: Capabilities,
    /// Tier 2: capabilities negotiated with the runtime during `initialize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negotiated: Option<Capabilities>,
}

impl TieredCapabilities {
    /// Builds a [`TieredCapabilities`] whose negotiated capabilities match its
    /// fixed static capabilities.
    pub fn fixed(capabilities: Capabilities) -> Self {
        Self {
            minimum: capabilities,
            negotiated: Some(capabilities),
        }
    }

    /// Returns the effective capabilities: `negotiated` when known, otherwise
    /// `minimum`.
    pub fn effective(&self) -> Capabilities {
        self.negotiated.unwrap_or(self.minimum)
    }

    /// Lists capabilities present in `minimum` that `negotiated` drops.
    pub fn degraded(&self) -> Vec<Capability> {
        let Some(negotiated) = self.negotiated else {
            return Vec::new();
        };
        Capability::ALL
            .into_iter()
            .filter(|cap| self.minimum.declares(*cap) && !negotiated.declares(*cap))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spelling_is_the_one_serde_writes() {
        for capability in [
            Capability::ResumeSession,
            Capability::Fence,
            Capability::PermissionProfiles,
            Capability::CustomAgents,
            Capability::UsageReporting,
            Capability::Skills,
            Capability::RunTools,
            Capability::NetworkIsolation,
            Capability::MidSessionTokenCap,
        ] {
            let written = serde_json::to_value(capability).unwrap();
            assert_eq!(written, serde_json::json!(capability.as_str()));
            assert_eq!(capability.to_string(), capability.as_str());
        }
    }

    #[test]
    fn a_tool_is_called_by_the_rule_its_cli_names_it_by_and_read_back_by_it() {
        let server = "yunta-run";
        for (naming, called) in [
            (ToolNaming::Bare, "yunta_task"),
            (ToolNaming::McpPrefixed, "mcp__yunta-run__yunta_task"),
            (
                ToolNaming::McpPrefixedUnderscored,
                "mcp__yunta_run__yunta_task",
            ),
        ] {
            assert_eq!(naming.call_name(server, "yunta_task"), called);
            assert_eq!(naming.tool_of(server, called), Some("yunta_task"));
        }
        assert_eq!(
            ToolNaming::McpPrefixed.tool_of(server, "mcp__other__yunta_task"),
            None,
            "a tool of another server is not this server's"
        );
    }

    #[test]
    fn declares_reads_the_field_the_capability_names() {
        let caps = Capabilities {
            run_tools: true,
            ..Capabilities::default()
        };
        assert!(caps.declares(Capability::RunTools));
        assert!(!caps.declares(Capability::Skills));
    }

    #[test]
    fn tiered_capabilities_reports_effective_and_degraded() {
        let min = Capabilities {
            resume_session: true,
            run_tools: true,
            skills: true,
            fence: FenceLevel::ToolCalls,
            ..Capabilities::default()
        };
        let pending = TieredCapabilities {
            minimum: min,
            negotiated: None,
        };
        assert_eq!(pending.effective(), min);
        assert!(pending.degraded().is_empty());

        let negotiated = Capabilities {
            resume_session: false,
            run_tools: true,
            skills: false,
            fence: FenceLevel::ToolCalls,
            ..Capabilities::default()
        };
        let resolved = TieredCapabilities {
            minimum: min,
            negotiated: Some(negotiated),
        };
        assert_eq!(resolved.effective(), negotiated);
        assert_eq!(
            resolved.degraded(),
            vec![Capability::ResumeSession, Capability::Skills]
        );
    }
}
