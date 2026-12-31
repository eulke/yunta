//! WebAssembly bindings exposing pure [`yunta_domain`] workflow parsing/checking,
//! lossless comment-preserving [`WorkflowEdit`] mutations, and workspace naming previews
//! to browser clients without pulling async runtimes or UI frameworks. `folds` exposes how the
//! code a run shows folds.

mod folds;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use wasm_bindgen::prelude::wasm_bindgen;
use yunta_domain::check::{check_local_workflow, CheckDiagnostic, CheckProfile};
use yunta_domain::config::{
    AgentProfile, AskPolicy, CliGatewayResolution, CommandReportFormat, CommandSpec, Config,
    ConfigScope, HookFailPolicy, HookStep, KnownCli, McpServerConfig, ProviderConfig, SecretSource,
};
use yunta_domain::edit::{apply_edits, WorkflowEdit};
use yunta_domain::environment::{EnvResetStrategy, EnvironmentSpec};
use yunta_domain::graph::{workflow_edges, EdgeKind};
use yunta_domain::id::{
    AgentName, CommandName, DurationSpec, EnvName, McpServerName, ProviderId, SecretName,
    SkillName, SourceId,
};
use yunta_domain::naming::{
    resolve_workspace_names, NamingContext, ResolvedWorkspaceNames, WorkspaceNamingConfig,
};
#[cfg(test)]
use yunta_domain::pull_request::PullRequestSignal;
use yunta_domain::roles::{PortableAgentProfile, RoleAssignment, RoleChoice};
use yunta_domain::workflow::{
    node_properties, parse_workflow_node, FailureRoute, NodeKind, PromptSource, ReadKind,
    TaskPlanSource, Workflow,
};
use yunta_domain::yaml::{parse_yaml, YamlNode};

fn json_obj<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Option<&'a serde_json::Map<String, Value>> {
    obj.get(key).and_then(Value::as_object)
}

fn json_arr<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a Vec<Value>> {
    obj.get(key).and_then(Value::as_array)
}

fn json_u32(obj: &serde_json::Map<String, Value>, key: &str) -> Option<u32> {
    obj.get(key)
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

fn json_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn extract_prompt<S>(prompt: Option<&(S, PromptSource)>) -> Option<String> {
    prompt.map(|(_, p)| match p {
        PromptSource::Inline(s) => s.clone(),
        PromptSource::File(f) => join2("file:", f),
    })
}

fn join2(a: &str, b: &str) -> String {
    let mut s = String::with_capacity(a.len() + b.len());
    s.push_str(a);
    s.push_str(b);
    s
}

fn config_scope(value: &str) -> Option<ConfigScope> {
    ConfigScope::deserialize(
        serde::de::value::StrDeserializer::<serde::de::value::Error>::new(value),
    )
    .ok()
}

fn parse_check_config_json(raw: &str) -> Result<Config, String> {
    let val: Value = serde_json::from_str(raw).map_err(|err| err.to_string())?;
    let Some(obj) = val.as_object() else {
        return Err("expected a JSON object".to_string());
    };
    let mut cfg = Config::default();

    if let Some(entries) = obj.get("assignments") {
        let bad = "invalid agent profile assignment";
        for (name, assignment) in entries.as_object().ok_or(bad)? {
            let entry = assignment.as_object().ok_or(bad)?;
            let role = AgentName::parse(name).map_err(|_| bad)?;
            let agent_profile =
                AgentName::parse(json_str(entry, "agent_profile").ok_or(bad)?).map_err(|_| bad)?;
            let source = json_str(entry, "source")
                .and_then(config_scope)
                .ok_or(bad)?;
            cfg.run.assignments.insert(
                role,
                RoleAssignment {
                    agent_profile,
                    source,
                    problem: json_str(entry, "problem").map(str::to_owned),
                },
            );
        }
    }
    if let Some(entries) = obj.get("cli_gateway_bindings") {
        let bad = "invalid CLI binding";
        for (name, binding) in entries.as_object().ok_or(bad)? {
            let cli = KnownCli::from_id(name).ok_or(bad)?;
            let entry = binding.as_object().ok_or(bad)?;
            let binding = match json_str(entry, "kind") {
                Some("unique") => CliGatewayResolution::Unique {
                    provider: ProviderId::parse(json_str(entry, "provider").ok_or(bad)?)
                        .map_err(|_| bad)?,
                    source_scope: None,
                },
                Some("ambiguous") => CliGatewayResolution::Ambiguous {
                    profiles: json_arr(entry, "profiles")
                        .ok_or(bad)?
                        .iter()
                        .filter_map(Value::as_str)
                        .filter_map(|name| ProviderId::parse(name).ok())
                        .collect(),
                    source_scope: None,
                },
                _ => return Err(bad.to_owned()),
            };
            cfg.host.cli_gateway_bindings.insert(cli, binding);
        }
    }

    if let Some(commands) = json_obj(obj, "commands") {
        for (key, cv) in commands {
            if let Ok(name) = CommandName::parse(key) {
                let environment = cv
                    .as_object()
                    .and_then(|o| json_str(o, "environment"))
                    .and_then(|e| EnvName::parse(e).ok());
                cfg.run.commands.insert(
                    name,
                    CommandSpec {
                        cmd: String::new(),
                        network: None,
                        secrets: Vec::new(),
                        repeatable: false,
                        flake_sensitive: false,
                        report: CommandReportFormat::default(),
                        environment,
                    },
                );
            }
        }
    }
    if let Some(agent_profiles) = json_obj(obj, "agent_profiles") {
        for (key, rv) in agent_profiles {
            let Some(robj) = rv.as_object() else {
                continue;
            };
            let Some(provider_str) = json_str(robj, "provider") else {
                continue;
            };
            if let (Ok(name), Ok(provider)) =
                (AgentName::parse(key), ProviderId::parse(provider_str))
            {
                let model = json_str(robj, "model").map(ToString::to_string);
                let effort = json_str(robj, "effort").map(ToString::to_string);
                let fallback = json_arr(robj, "fallback")
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter_map(|each| each.parse().ok())
                            .collect()
                    })
                    .unwrap_or_default();
                cfg.run.agent_profiles.insert(
                    name,
                    AgentProfile {
                        provider,
                        model,
                        effort,
                        fallback,
                        icon: json_str(robj, "icon").map(str::parse).transpose()?,
                        personality: json_str(robj, "personality")
                            .filter(|t| !t.trim().is_empty())
                            .map(str::parse)
                            .transpose()?,
                    },
                );
            }
        }
    }
    if let Some(providers) = json_obj(obj, "providers") {
        for (key, pv) in providers {
            if let Ok(id) = ProviderId::parse(key) {
                let entry = pv.as_object().ok_or("invalid provider")?;
                let cli = json_str(entry, "cli").and_then(KnownCli::from_id);
                let command = json_arr(entry, "command")
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                cfg.host.providers.insert(
                    id,
                    ProviderConfig {
                        cli,
                        acp: Vec::new(),
                        command,
                        hosts: Vec::new(),
                        env: BTreeMap::new(),
                        secrets: BTreeMap::new(),
                        gateway: None,
                        loads: None,
                        source_scope: json_str(entry, "source_scope").and_then(config_scope),
                    },
                );
            }
        }
    }
    if let Some(secrets) = json_obj(obj, "secrets") {
        for key in secrets.keys() {
            if let Ok(name) = SecretName::parse(key) {
                cfg.host
                    .secrets
                    .insert(name, SecretSource::Env(String::new()));
            }
        }
    }
    if let Some(mcp) = json_obj(obj, "mcp") {
        for key in mcp.keys() {
            if let Ok(name) = McpServerName::parse(key) {
                cfg.run.mcp.insert(
                    name,
                    McpServerConfig {
                        command: Vec::new(),
                        url: None,
                        hosts: Vec::new(),
                        secrets: Vec::new(),
                    },
                );
            }
        }
    }
    if let Some(skills) = json_arr(obj, "available_skills") {
        for s in skills.iter().filter_map(Value::as_str) {
            if let Ok(skill) = SkillName::parse(s) {
                cfg.run.available_skills.insert(skill);
            }
        }
    }
    if let Some(ws) = json_obj(obj, "workspace") {
        if let Some(envs) = json_obj(ws, "environments") {
            for key in envs.keys() {
                if let Ok(env_name) = EnvName::parse(key) {
                    cfg.run.workspace.environments.insert(
                        env_name,
                        EnvironmentSpec {
                            name: String::new(),
                            max_total_ttl_secs: 0,
                            reset_strategy: EnvResetStrategy::default(),
                            seed_command: None,
                            services: BTreeMap::new(),
                        },
                    );
                }
            }
        }
        if json_arr(ws, "test_paths").is_some_and(|a| !a.is_empty()) {
            cfg.run.workspace.test_paths.push(String::new());
        }
    }
    if let Some(rags) = json_arr(obj, "knowledge_rag_sources") {
        for s in rags.iter().filter_map(Value::as_str) {
            if let Ok(src) = SourceId::parse(s) {
                cfg.run.knowledge_rag_sources.insert(src);
            }
        }
    }
    if let Some(limits) = json_obj(obj, "limits") {
        if let Some(call_depth) = json_u32(limits, "call_depth") {
            cfg.run.limits.call_depth = call_depth;
        }
        if let Some(visits) = json_u32(limits, "visits") {
            cfg.run.limits.visits = visits;
        }
    }
    if json_str(obj, "default_ask") == Some("always") {
        cfg.run.default_ask = AskPolicy::Always;
    }
    if let Some(hooks) = json_obj(obj, "hooks") {
        let has_any = json_arr(hooks, "before").is_some_and(|a| !a.is_empty())
            || json_arr(hooks, "after").is_some_and(|a| !a.is_empty());
        if has_any {
            if let Ok(placeholder_cmd) = CommandName::parse("hook") {
                cfg.run.hooks.before.push(HookStep {
                    run: placeholder_cmd,
                    if_fails: HookFailPolicy::default(),
                    timeout: DurationSpec(1),
                });
            }
        }
    }
    Ok(cfg)
}

/// Diagnostic entry serialized to JSON for browser editors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmDiagnostic {
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub start_line: usize,
    pub start_col: usize,
    pub message: String,
    pub fix: String,
}

/// Gate option entry exported for interactive workflow node inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmGateOption {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<String>,
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fits: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
}

/// Failure routing entry exported for interactive workflow node inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmFailureRoute {
    pub pattern: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
}

/// Summary node exported for interactive browser workflow canvas rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmGraphNode {
    pub id: String,
    pub kind: String,
    pub standby: bool,
    pub invariant: bool,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub properties: Vec<(String, Option<String>)>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub reads: Vec<String>,
    #[serde(default)]
    pub writes: Vec<String>,
    #[serde(default)]
    pub options: Vec<WasmGateOption>,
    #[serde(default)]
    pub on_failure: Vec<WasmFailureRoute>,
}

/// Directed edge exported for interactive browser workflow canvas rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmGraphEdge {
    pub id: String,
    pub from: String,
    pub to: String,
    pub kind: String,
    pub style: String,
    pub role: String,
    pub label: String,
}

/// Graph topology extracted from a parsed workflow document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmWorkflowGraph {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<AgentName, PortableAgentProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub role_bindings: Vec<RoleChoice>,
    pub role_clis: Vec<RoleCli>,
    pub properties: Vec<(String, Option<String>)>,
    pub description: String,
    pub nodes: Vec<WasmGraphNode>,
    pub edges: Vec<WasmGraphEdge>,
}

/// A portable CLI and the levels its agent profile can request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleCli {
    pub cli: KnownCli,
    pub efforts: Vec<String>,
}

/// Result returned by [`parse_and_check_workflow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmWorkflowCheckResult {
    pub ok: bool,
    pub diagnostics: Vec<WasmDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<WasmWorkflowGraph>,
}

/// Result returned by [`apply_workflow_edit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmWorkflowEditResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Fixture input for [`preview_workspace_naming`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmNamingFixture {
    #[serde(flatten)]
    pub context: NamingContext,
    #[serde(default)]
    pub active_branches: BTreeSet<String>,
    #[serde(default)]
    pub active_worktrees: BTreeSet<String>,
}

/// Result returned by [`preview_workspace_naming`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmNamingPreviewResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<ResolvedWorkspaceNames>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn to_json_or_err<T: Serialize>(value: &T, fallback_is_check: bool) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| {
        if fallback_is_check {
            "{\"ok\":false,\"diagnostics\":[{\"rule\":\"serialize\",\"start_line\":1,\"start_col\":1,\"message\":\"serialization failed\",\"fix\":\"retry\"}]}".to_string()
        } else {
            "{\"ok\":false,\"error\":\"serialization failed\"}".to_string()
        }
    })
}

/// Parses and statically checks a workflow YAML string against an empty default
/// configuration, returning a JSON-encoded [`WasmWorkflowCheckResult`] with graph
/// topology and exact line/column diagnostics.
#[wasm_bindgen]
#[must_use]
pub fn parse_and_check_workflow(yaml: &str) -> String {
    parse_and_check_workflow_with_config(yaml, "")
}

/// Parses and statically checks a workflow YAML string against an effective
/// JSON-encoded [`Config`], returning a JSON-encoded [`WasmWorkflowCheckResult`]
/// with graph topology and exact line/column diagnostics.
#[wasm_bindgen]
#[must_use]
pub fn parse_and_check_workflow_with_config(yaml: &str, config_json: &str) -> String {
    to_json_or_err(
        &parse_and_check_workflow_with_config_impl(yaml, Some(config_json)),
        true,
    )
}

/// Applies one [`WorkflowEdit`] JSON object (or JSON array of edits) to `yaml`,
/// preserving comments and untouched lines, and returns a JSON-encoded [`WasmWorkflowEditResult`].
#[wasm_bindgen]
#[must_use]
pub fn apply_workflow_edit(yaml: &str, edit_json: &str) -> String {
    to_json_or_err(&apply_workflow_edit_impl(yaml, edit_json), false)
}

/// Evaluates a JSON-encoded [`WorkspaceNamingConfig`] against a JSON-encoded
/// [`WasmNamingFixture`] and returns a JSON-encoded [`WasmNamingPreviewResult`].
#[wasm_bindgen]
#[must_use]
pub fn preview_workspace_naming(template_json: &str, fixture_json: &str) -> String {
    to_json_or_err(
        &preview_workspace_naming_impl(template_json, fixture_json),
        false,
    )
}

/// Pure Rust entry point for workflow parsing and static checking using default config.
#[must_use]
pub fn parse_and_check_workflow_impl(yaml: &str) -> WasmWorkflowCheckResult {
    parse_and_check_workflow_with_config_impl(yaml, None)
}

/// Pure Rust entry point for workflow parsing and static checking against an optional
/// JSON-encoded effective [`Config`].
#[must_use]
pub fn parse_and_check_workflow_with_config_impl(
    yaml: &str,
    config_json: Option<&str>,
) -> WasmWorkflowCheckResult {
    let (wf, source) =
        match parse_yaml(yaml).and_then(|root| Ok((parse_workflow_node(&root)?, root))) {
            Ok(parsed) => parsed,
            Err(err) => {
                return WasmWorkflowCheckResult {
                    ok: false,
                    diagnostics: vec![WasmDiagnostic {
                        rule: err.rule.to_string(),
                        node: None,
                        start_line: err.span.start_line.max(1),
                        start_col: err.span.start_col.max(1),
                        message: err.message,
                        fix: err.fix.unwrap_or_else(|| {
                            "fix YAML syntax or schema errors in the workflow document".to_string()
                        }),
                    }],
                    graph: None,
                };
            }
        };
    let mut graph = extract_workflow_graph(&wf, &source);
    let cfg = match config_json
        .map(str::trim)
        .filter(|raw| !raw.is_empty() && *raw != "null")
    {
        Some(raw) => match parse_check_config_json(raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                return WasmWorkflowCheckResult {
                    ok: false,
                    diagnostics: vec![WasmDiagnostic {
                        rule: "config-json".to_string(),
                        node: None,
                        start_line: 1,
                        start_col: 1,
                        message: join2("invalid effective config JSON: ", &err),
                        fix: "reload project configuration and retry".to_string(),
                    }],
                    graph: Some(graph),
                };
            }
        },
        None => Config::default(),
    };
    let named = wf.nodes.values().flat_map(|node| node.seats(&wf.defaults));
    let mut roles: BTreeSet<_> = named.map(|seat| seat.agent_profile).collect();
    roles.extend(wf.defaults.roles.keys().cloned());
    roles.extend(cfg.run.assignments.keys().cloned());
    graph.role_bindings = roles
        .iter()
        .map(|role| RoleChoice::of(role, &wf.defaults, &cfg.run, Some(&cfg.host)))
        .collect();
    match check_local_workflow(wf, &cfg, CheckProfile::Standard) {
        Ok(_) => WasmWorkflowCheckResult {
            ok: true,
            diagnostics: Vec::new(),
            graph: Some(graph),
        },
        Err(diags) => WasmWorkflowCheckResult {
            ok: false,
            diagnostics: diags.into_iter().map(convert_diagnostic).collect(),
            graph: Some(graph),
        },
    }
}

/// Maps keep the browser decoder small as the edit language grows. Reading the
/// entries individually catches duplicate keys before JSON can replace a value.
struct EditFields(serde_json::Map<String, Value>);

impl<'de> Deserialize<'de> for EditFields {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Fields;

        impl<'de> serde::de::Visitor<'de> for Fields {
            type Value = EditFields;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an edit object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<EditFields, M::Error> {
                let mut fields = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.contains_key(&key) {
                        return Err(serde::de::Error::custom("duplicate edit field"));
                    }
                    let value = if key == "route" {
                        map.next_value::<Option<EditFields>>()?
                            .map_or(Value::Null, |r| Value::Object(r.0))
                    } else {
                        map.next_value()?
                    };
                    fields.insert(key, value);
                }
                Ok(EditFields(fields))
            }
        }

        de.deserialize_map(Fields)
    }
}

impl EditFields {
    fn decode(self) -> Option<WorkflowEdit> {
        let obj = &self.0;
        for (key, value) in obj {
            if value.is_null() {
                continue;
            }
            let valid = match key.as_str() {
                "on" => value.as_array()?.iter().all(Value::is_string),
                "max" => json_u32(obj, key).is_some(),
                "index" => usize::try_from(value.as_u64()?).is_ok(),
                "route" => value.is_object(),
                "agent_profile" if json_str(obj, "op") == Some("set_role") => value.is_object(),
                "op" | "id" | "kind" | "detail" | "node" | "gate" | "from" | "to" | "key"
                | "value" | "label" | "fits" | "requires" | "pattern" | "option_or_failure"
                | "role" => value.is_string(),
                _ => true,
            };
            if !valid {
                return None;
            }
        }
        let text = |key| json_str(obj, key).map(str::to_owned);
        let route = match json_obj(obj, "route") {
            None => None,
            Some(route) => {
                let max = json_u32(route, "max");
                if max.is_none() && route.get("max").is_some_and(|v| !v.is_null()) {
                    return None;
                }
                let target = match route.get("target") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(yunta_domain::id::NodeId::parse(value.as_str()?).ok()?),
                };
                Some(match json_str(route, "action")? {
                    "to" => FailureRoute::To {
                        target: target?,
                        max: max?,
                    },
                    "ask" => FailureRoute::Ask,
                    "retry" => FailureRoute::Retry { max: max? },
                    _ => return None,
                })
            }
        };
        Some(match json_str(obj, "op")? {
            "add_node" => WorkflowEdit::AddNode {
                id: text("id")?,
                kind: text("kind")?,
                detail: text("detail")?,
            },
            "remove_node" => WorkflowEdit::RemoveNode { id: text("id")? },
            "rename_node" => WorkflowEdit::RenameNode {
                from: text("from")?,
                to: text("to")?,
            },
            "set_key" => WorkflowEdit::SetKey {
                node: text("node"),
                key: text("key")?,
                value: text("value")?,
            },
            "remove_key" => WorkflowEdit::RemoveKey {
                node: text("node"),
                key: text("key")?,
            },
            "set_default_role" => WorkflowEdit::SetDefaultRole {
                role: match obj.get("role")? {
                    Value::Null => None,
                    value => Some(value.as_str()?.to_owned()),
                },
            },
            "set_role" => WorkflowEdit::SetRole {
                role: text("role")?,
                agent_profile: match obj.get("agent_profile")? {
                    Value::Null => None,
                    Value::Object(entry) => {
                        if !entry.iter().all(|(key, value)| {
                            matches!(key.as_str(), "cli" | "model" | "effort") && value.is_string()
                        }) {
                            return None;
                        }
                        Some(PortableAgentProfile {
                            cli: KnownCli::from_id(json_str(entry, "cli")?)?,
                            model: json_str(entry, "model")?.to_owned(),
                            effort: json_str(entry, "effort").map(str::to_owned),
                        })
                    }
                    _ => return None,
                },
            },
            "connect" => WorkflowEdit::Connect {
                from: text("from")?,
                to: text("to")?,
            },
            "disconnect" => WorkflowEdit::Disconnect {
                from: text("from")?,
                to: text("to")?,
            },
            "add_option" => WorkflowEdit::AddOption {
                gate: text("gate")?,
                id: text("id")?,
                label: text("label")?,
                to: text("to"),
                max: json_u32(obj, "max"),
            },
            "update_option" => WorkflowEdit::UpdateOption {
                gate: text("gate")?,
                from: text("from")?,
                id: text("id")?,
                label: text("label")?,
                to: text("to"),
                max: json_u32(obj, "max"),
                requires: text("requires"),
                fits: text("fits"),
            },
            "set_option_signals" => WorkflowEdit::SetOptionSignals {
                gate: text("gate")?,
                id: text("id")?,
                on: json_arr(obj, "on")?
                    .iter()
                    .map(|name| name.as_str()?.parse().ok())
                    .collect::<Option<_>>()?,
            },
            "remove_option" => WorkflowEdit::RemoveOption {
                gate: text("gate")?,
                id: text("id")?,
            },
            "move_option" => WorkflowEdit::MoveOption {
                gate: text("gate")?,
                id: text("id")?,
                index: usize::try_from(obj.get("index")?.as_u64()?).ok()?,
            },
            "set_route" => WorkflowEdit::SetRoute {
                node: text("node")?,
                option_or_failure: text("option_or_failure")?,
                to: text("to")?,
            },
            "remove_route" => WorkflowEdit::RemoveRoute {
                node: text("node")?,
                option_or_failure: text("option_or_failure")?,
            },
            "edit_failure_route" => WorkflowEdit::EditFailureRoute {
                node: text("node")?,
                pattern: text("pattern")?,
                from: text("from"),
                route,
            },
            _ => return None,
        })
    }
}

/// Pure Rust entry point for lossless structural workflow edits.
#[must_use]
pub fn apply_workflow_edit_impl(yaml: &str, edit_json: &str) -> WasmWorkflowEditResult {
    let batch = edit_json.trim_start().starts_with('[');
    let wrapped;
    let json = if batch {
        edit_json
    } else {
        wrapped = format!("[{edit_json}]");
        &wrapped
    };
    let parsed = serde_json::from_str::<Vec<EditFields>>(json)
        .map_err(|e| e.to_string())
        .and_then(|fields| {
            if !batch && fields.len() != 1 {
                return Err("expected a single edit".to_string());
            }
            fields
                .into_iter()
                .map(EditFields::decode)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| "unknown edit or missing field".to_string())
        });
    let edits = match parsed {
        Ok(edits) => edits,
        Err(err) => {
            return WasmWorkflowEditResult {
                ok: false,
                source: None,
                error: Some(join2(
                    if batch {
                        "invalid WorkflowEdit batch JSON payload: "
                    } else {
                        "invalid WorkflowEdit JSON payload: "
                    },
                    &err,
                )),
            }
        }
    };
    let outcome = apply_edits(yaml, &edits);
    match outcome {
        Ok(source) => WasmWorkflowEditResult {
            ok: true,
            source: Some(source),
            error: None,
        },
        Err(err) => WasmWorkflowEditResult {
            ok: false,
            source: None,
            error: Some(err.to_string()),
        },
    }
}

/// Pure Rust entry point for workspace branch and worktree naming previews.
#[must_use]
pub fn preview_workspace_naming_impl(
    template_json: &str,
    fixture_json: &str,
) -> WasmNamingPreviewResult {
    let cfg: WorkspaceNamingConfig = match serde_json::from_str(template_json) {
        Ok(c) => c,
        Err(err) => {
            return WasmNamingPreviewResult {
                ok: false,
                resolved: None,
                error: Some(join2(
                    "invalid workspace naming config JSON: ",
                    &err.to_string(),
                )),
            };
        }
    };
    let fixture: WasmNamingFixture = match serde_json::from_str(fixture_json) {
        Ok(f) => f,
        Err(err) => {
            return WasmNamingPreviewResult {
                ok: false,
                resolved: None,
                error: Some(join2("invalid naming fixture JSON: ", &err.to_string())),
            };
        }
    };
    match resolve_workspace_names(
        &cfg,
        &fixture.context,
        &fixture.active_branches,
        &fixture.active_worktrees,
    ) {
        Ok(resolved) => WasmNamingPreviewResult {
            ok: true,
            resolved: Some(resolved),
            error: None,
        },
        Err(err) => WasmNamingPreviewResult {
            ok: false,
            resolved: None,
            error: Some(err.to_string()),
        },
    }
}

fn convert_diagnostic(d: CheckDiagnostic) -> WasmDiagnostic {
    WasmDiagnostic {
        rule: d.rule.as_str().to_string(),
        node: d.node.map(|n| n.as_str().to_string()),
        start_line: d.span.start_line.max(1),
        start_col: d.span.start_col.max(1),
        message: d.message,
        fix: d.fix,
    }
}

fn format_optional(parts: &[&str], optional: bool) -> String {
    let mut out = String::new();
    for part in parts {
        out.push_str(part);
    }
    if optional {
        out.push('?');
    }
    out
}

fn format_read_kind(kind: &ReadKind) -> String {
    match kind {
        ReadKind::NodeOutput {
            node,
            output,
            optional,
        } => format_optional(&["nodes.", node.as_str(), ".", output.as_str()], *optional),
        ReadKind::Input { name, optional } => {
            format_optional(&["inputs.", name.as_str()], *optional)
        }
        ReadKind::File { path, optional } => format_optional(&["file:", path], *optional),
        ReadKind::Files { glob, optional } => format_optional(&["files:", glob], *optional),
        ReadKind::Command(cmd) => format_optional(&["command:", cmd.as_str()], false),
        ReadKind::Findings => "findings".to_string(),
        ReadKind::Changes => "changes".to_string(),
        ReadKind::Failure => "failure".to_string(),
        ReadKind::PullRequest => "pull_request".to_string(),
    }
}

fn extract_workflow_graph(wf: &Workflow, source: &YamlNode) -> WasmWorkflowGraph {
    let source_nodes = source
        .as_mapping("workflow")
        .ok()
        .and_then(|map| map.get("nodes"))
        .and_then(|(_, n)| n.as_mapping("nodes").ok());
    let mut nodes = Vec::with_capacity(wf.nodes.len());
    for (id, node) in &wf.nodes {
        let (kind, role, detail, options, read_specs) = match &node.kind {
            NodeKind::Agent(a) => (
                "agent",
                a.role.as_ref().map(|r| r.as_str().to_string()),
                extract_prompt(a.prompt.as_ref()),
                Vec::new(),
                Some(a.context.as_slice()),
            ),
            NodeKind::Tasks(t) => (
                "tasks",
                t.role.as_ref().map(|r| r.as_str().to_string()),
                extract_prompt(t.prompt.as_ref()),
                Vec::new(),
                Some(t.context.as_slice()),
            ),
            NodeKind::Command(c) => {
                let d = c
                    .run
                    .as_ref()
                    .map(|(_, cmd)| cmd.as_str().to_string())
                    .or_else(|| c.script.as_ref().map(|(_, s)| s.clone()));
                ("command", None, d, Vec::new(), Some(c.context.as_slice()))
            }
            NodeKind::Gate(g) => {
                let opts = g
                    .options
                    .iter()
                    .map(|o| WasmGateOption {
                        on: o.on.iter().map(|s| s.as_str().to_owned()).collect(),
                        id: o.id.as_str().to_string(),
                        label: o.label.clone(),
                        requires: o.requires.as_ref().map(|(_, _, raw)| raw.clone()),
                        fits: o.fits.as_ref().map(|(_, _, raw)| raw.clone()),
                        to: o.to.as_ref().map(|(_, target)| target.as_str().to_string()),
                        max: o.max,
                    })
                    .collect();
                (
                    "gate",
                    None,
                    g.message.clone(),
                    opts,
                    Some(g.shows.as_slice()),
                )
            }
            NodeKind::PullRequest(pr) => {
                let change = pr.set.map(|settings| {
                    yunta_domain::outline::pull_request_changes(settings)
                        .collect::<Vec<_>>()
                        .join(", ")
                });
                (
                    "pull_request",
                    None,
                    change.or_else(|| pr.title.clone()),
                    Vec::new(),
                    None,
                )
            }
            NodeKind::Call(call) => (
                "call",
                None,
                Some(call.workflow.as_str().to_string()),
                Vec::new(),
                None,
            ),
        };

        let mut reads = Vec::new();
        if let NodeKind::Tasks(t) = &node.kind {
            if let TaskPlanSource::Ref(r) = &t.plan {
                reads.push(r.clone());
            }
            if let Some((_, spec_kind)) = &t.spec {
                reads.push(format_read_kind(spec_kind));
            }
        }
        if let Some(specs) = read_specs {
            for r in specs {
                reads.push(format_read_kind(&r.kind));
            }
        }

        let mut writes: Vec<String> = node
            .declared_outputs()
            .keys()
            .map(|k| k.as_str().to_string())
            .collect();
        if node.writes_tree() {
            writes.push("tree".to_string());
        }

        let on_failure = node
            .common
            .on_failure
            .iter()
            .map(|(pattern, (_, route))| match route {
                FailureRoute::Retry { max } => WasmFailureRoute {
                    pattern: pattern.clone(),
                    action: "retry".to_string(),
                    target: None,
                    max: Some(*max),
                },
                FailureRoute::To { target, max } => WasmFailureRoute {
                    pattern: pattern.clone(),
                    action: "to".to_string(),
                    target: Some(target.as_str().to_string()),
                    max: Some(*max),
                },
                FailureRoute::Ask => WasmFailureRoute {
                    pattern: pattern.clone(),
                    action: "ask".to_string(),
                    target: None,
                    max: None,
                },
            })
            .collect();

        let start_line = node.common.span.start_line.max(1);
        let end_line = node.common.span.end_line.max(start_line);

        nodes.push(WasmGraphNode {
            id: id.as_str().to_string(),
            kind: kind.to_string(),
            standby: node.common.standby,
            invariant: node.is_invariant(),
            start_line,
            end_line,
            description: node.common.description.clone(),
            role,
            detail,
            properties: source_nodes
                .and_then(|map| map.get(id.as_str()))
                .map(|(_, n)| node_properties(kind, n))
                .unwrap_or_default(),
            after: node
                .common
                .after
                .iter()
                .map(|(_, dep)| dep.as_str().to_string())
                .collect(),
            reads,
            writes,
            options,
            on_failure,
        });
    }

    let edges = workflow_edges(wf)
        .into_iter()
        .enumerate()
        .map(|(index, edge)| {
            let (kind, style, role) = match edge.kind {
                EdgeKind::After => ("after", "open", "forward"),
                EdgeKind::Read => ("read", "arrow", "forward"),
                EdgeKind::Gate => (
                    "gate",
                    "thick",
                    if edge.loop_back {
                        "loop_back"
                    } else {
                        "branch"
                    },
                ),
                EdgeKind::Failure => ("failure", "dotted", "side_lane"),
            };
            WasmGraphEdge {
                id: index.to_string(),
                from: edge.from.to_string(),
                to: edge.to.to_string(),
                kind: kind.to_string(),
                style: style.to_string(),
                role: role.to_string(),
                label: edge.label.to_string(),
            }
        })
        .collect();
    WasmWorkflowGraph {
        roles: wf.defaults.roles.clone(),
        role_bindings: Vec::new(),
        role_clis: KnownCli::ALL
            .iter()
            .map(|&cli| RoleCli {
                cli,
                efforts: yunta_domain::config::effort_choices(cli)
                    .map(str::to_owned)
                    .collect(),
            })
            .collect(),
        properties: node_properties("workflow", source),
        description: wf.description.clone().unwrap_or_default(),
        nodes,
        edges,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const VALID_WF: &str = r#"# keep this comment
version: 1
description: Feature workflow
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: gate
    ask: always
    options:
      - { id: ok, label: Approve }
  finish:
    kind: gate
    ask: always
    after: [plan]
    options:
      - { id: ship, label: Ship }
"#;

    const FAULT_WF: &str = r#"version: 1
description: Workflow with undeclared command
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    run: undeclared-cmd
"#;

    #[test]
    fn parse_and_check_reports_graph_and_fault_diagnostics() {
        let valid = parse_and_check_workflow_impl(VALID_WF);
        assert!(
            valid.ok && valid.diagnostics.is_empty(),
            "valid workflow must pass check: {:?}",
            valid.diagnostics
        );
        let g = valid.graph.unwrap();
        assert_eq!(g.nodes.len(), 2);
        assert!(g.nodes[0].start_line >= 6);
        assert_eq!(g.nodes[0].options.len(), 1);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.edges[0].from, "plan");
        assert_eq!(g.edges[0].to, "finish");
        assert_eq!(g.edges[0].style, "open");
        assert_eq!(g.edges[0].role, "forward");

        let fault = parse_and_check_workflow_impl(FAULT_WF);
        assert!(!fault.ok);
        assert!(fault.graph.is_some());
        assert!(
            fault
                .diagnostics
                .iter()
                .any(|d| d.node.as_deref() == Some("check") && d.start_line >= 6),
            "semantic check fault must carry node and span: {:?}",
            fault.diagnostics
        );

        let broken = parse_and_check_workflow_impl(
            "version: 1\ndescription: bad\nnodes:\n  plan:\n    kind: nonexistent\n",
        );
        assert!(!broken.ok);
        assert!(broken.graph.is_none());
        assert_eq!(broken.diagnostics.len(), 1);
        assert!(
            broken.diagnostics[0].start_line >= 5,
            "parse error must preserve exact line span, got {:?}",
            broken.diagnostics[0]
        );
    }

    #[test]
    fn apply_workflow_edit_preserves_comments_across_structural_ops() {
        let edit = serde_json::to_string(&WorkflowEdit::AddNode {
            id: "verify".to_string(),
            kind: "gate".to_string(),
            detail: "Approve release".to_string(),
        })
        .unwrap();
        let res = apply_workflow_edit_impl(VALID_WF, &edit);
        assert!(res.ok, "edit failed: {:?}", res.error);
        let updated = res.source.unwrap();
        assert!(updated.contains("# keep this comment"));
        assert!(updated.contains("verify:"));

        let bad_edit = apply_workflow_edit_impl(VALID_WF, "{not-valid-json");
        assert!(!bad_edit.ok);
        assert!(bad_edit
            .error
            .as_deref()
            .is_some_and(|e| e.contains("invalid WorkflowEdit JSON payload:")));
    }

    /// Studio edits one role without rewriting other choices or the untouched CLI.
    /// Reached by: `crates/domain/src/edit.rs`, `crates/domain/src/roles.rs`
    #[test]
    fn role_edits_round_trip_block_and_flow_defaults() {
        let yaml = VALID_WF.replace("defaults:", "defaults:\n  roles:\n    reviewer:\n      cli: codex # built-in\n      model: gpt-5.1\n      effort: medium\n    builder: {cli: codex, model: gpt-5.1} # keep");
        let change = r#"{"op":"set_role","role":"reviewer","agent_profile":{"cli":"codex","model":"gpt-5.3-codex"}}"#;
        let remove = r#"{"op":"set_role","role":"reviewer","agent_profile":null}"#;
        let valid = apply_workflow_edit_impl(&yaml, change).source.unwrap();
        assert!(valid.contains("cli: codex # built-in"), "{valid}");
        assert!(
            valid.contains("builder: {cli: codex, model: gpt-5.1} # keep"),
            "{valid}"
        );
        assert!(!valid.contains("effort:"));
        for src in [valid.as_str(), VALID_WF] {
            let edit = apply_workflow_edit_impl(src, change).source.unwrap();
            let wf = parse_and_check_workflow_impl(&edit).graph.unwrap();
            let role = AgentName::parse("reviewer").unwrap();
            assert_eq!(wf.roles[&role].model, "gpt-5.3-codex");
            assert!(wf.role_bindings.iter().any(|item| item.role == role));
            let removed = apply_workflow_edit_impl(&edit, remove).source.unwrap();
            assert!(!removed.contains("reviewer"), "{removed}");
            assert!(parse_and_check_workflow_impl(&removed).ok, "{removed}");
        }
        let invalid = apply_workflow_edit_impl(&yaml, &change.replace("reviewer", "Reviewer"));
        assert!(invalid.error.unwrap().contains("invalid role name"));
    }

    /// An assignment supplied by the server keeps its error in Studio even if a valid
    /// workflow default or a similarly named project agent profile exists.
    /// Reached by: `crates/domain/src/roles.rs`, `crates/domain/src/check.rs`
    #[test]
    fn role_bindings_keep_the_source_and_problem_of_every_assignment() {
        let cfg = r#"{
            "agent_profiles":{"auditor":{"provider":"claude"}},
            "assignments":{
                "reviewer":{"agent_profile":"auditor","source":"person","problem":"Project hides agent profile"},
                "builder":{"agent_profile":"deleted","source":"machine"}
            }
        }"#;
        let graph = parse_and_check_workflow_with_config_impl(VALID_WF, Some(cfg))
            .graph
            .unwrap();
        let shown = serde_json::to_value(&graph.role_bindings).unwrap();
        assert_eq!(shown[0]["source"], "machine");
        assert!(shown[0]["problem"].as_str().unwrap().contains("deleted"));
        assert_eq!(shown[1]["source"], "person");
        assert_eq!(shown[1]["agent_profile"], "auditor");
        assert_eq!(shown[1]["problem"], "Project hides agent profile");
    }

    /// The page sends the edits of the domain, and this crate reads them field by field. One with
    /// no sample here does not compile.
    ///
    /// Reached by: `crates/domain/src/edit.rs`
    #[test]
    fn every_edit_of_the_domain_is_read() {
        let of = |text: &str| text.to_owned();
        let after = |edit: &WorkflowEdit| {
            let next = match edit {
                WorkflowEdit::AddNode { .. } => WorkflowEdit::RemoveNode { id: of("plan") },
                WorkflowEdit::RemoveNode { .. } => WorkflowEdit::RenameNode {
                    from: of("plan"),
                    to: of("draft"),
                },
                WorkflowEdit::RenameNode { .. } => WorkflowEdit::SetKey {
                    node: Some(of("plan")),
                    key: of("prompt"),
                    value: of("Write it"),
                },
                WorkflowEdit::SetKey { .. } => WorkflowEdit::RemoveKey {
                    node: None,
                    key: of("description"),
                },
                WorkflowEdit::RemoveKey { .. } => WorkflowEdit::SetDefaultRole {
                    role: Some(of("fixer")),
                },
                WorkflowEdit::SetDefaultRole { .. } => WorkflowEdit::SetRole {
                    role: of("fixer"),
                    agent_profile: Some(PortableAgentProfile {
                        cli: KnownCli::Codex,
                        model: of("gpt-5.3-codex"),
                        effort: None,
                    }),
                },
                WorkflowEdit::SetRole { .. } => WorkflowEdit::Connect {
                    from: of("plan"),
                    to: of("finish"),
                },
                WorkflowEdit::Connect { .. } => WorkflowEdit::Disconnect {
                    from: of("plan"),
                    to: of("finish"),
                },
                WorkflowEdit::Disconnect { .. } => WorkflowEdit::AddOption {
                    gate: of("finish"),
                    id: of("again"),
                    label: of("Do it again"),
                    to: Some(of("plan")),
                    max: Some(3),
                },
                WorkflowEdit::AddOption { .. } => WorkflowEdit::UpdateOption {
                    gate: of("finish"),
                    from: of("again"),
                    id: of("redo"),
                    label: of("Redo"),
                    to: Some(of("plan")),
                    max: Some(2),
                    requires: Some(of("a note")),
                    fits: Some(of("a small fix")),
                },
                WorkflowEdit::UpdateOption { .. } => WorkflowEdit::SetOptionSignals {
                    gate: of("watch"),
                    id: of("ok"),
                    on: vec![PullRequestSignal::Ready],
                },
                WorkflowEdit::SetOptionSignals { .. } => WorkflowEdit::EditFailureRoute {
                    node: of("plan"),
                    from: Some(of("timeout")),
                    pattern: of("*"),
                    route: Some(FailureRoute::Retry { max: 2 }),
                },
                WorkflowEdit::EditFailureRoute { .. } => WorkflowEdit::RemoveOption {
                    gate: of("finish"),
                    id: of("redo"),
                },
                WorkflowEdit::RemoveOption { .. } => WorkflowEdit::MoveOption {
                    gate: of("finish"),
                    id: of("ship"),
                    index: 1,
                },
                WorkflowEdit::MoveOption { .. } => WorkflowEdit::SetRoute {
                    node: of("finish"),
                    option_or_failure: of("ship"),
                    to: of("plan"),
                },
                WorkflowEdit::SetRoute { .. } => WorkflowEdit::RemoveRoute {
                    node: of("finish"),
                    option_or_failure: of("ship"),
                },
                WorkflowEdit::RemoveRoute { .. } => return None,
            };
            Some(next)
        };
        let first = WorkflowEdit::AddNode {
            id: of("plan"),
            kind: of("agent"),
            detail: of("Plan it"),
        };
        for edit in std::iter::successors(Some(first), after) {
            let sent = serde_json::to_string(&edit).unwrap();
            let read = serde_json::from_str::<EditFields>(&sent).unwrap();
            assert_eq!(read.decode(), Some(edit), "{sent}");
        }
    }

    #[test]
    fn add_node_all_six_kinds_parse_into_valid_graph() {
        let kinds = [
            ("add-agent", "agent", "Describe the work"),
            ("add-cmd", "command", "test"),
            ("add-tasks", "tasks", "Break work into tasks"),
            ("add-gate", "gate", "Review before continuing"),
            ("add-pr", "pull_request", "Open pull request"),
            ("add-call", "call", "fragua"),
        ];
        for (id, kind, detail) in kinds {
            let edit = serde_json::to_string(&WorkflowEdit::AddNode {
                id: id.to_string(),
                kind: kind.to_string(),
                detail: detail.to_string(),
            })
            .unwrap();
            let res = apply_workflow_edit_impl(VALID_WF, &edit);
            assert!(res.ok, "AddNode {kind} failed: {:?}", res.error);
            let source = res.source.unwrap();
            let checked = parse_and_check_workflow_impl(&source);
            let graph = checked.graph.unwrap_or_else(|| {
                panic!("AddNode {kind} failed to parse: {:?}", checked.diagnostics)
            });
            assert!(
                graph.nodes.iter().any(|n| n.id == id && n.kind == kind),
                "AddNode {kind} missing from parsed graph"
            );
        }
    }

    #[test]
    fn preview_workspace_naming_resolves_branch_and_worktree() {
        let cfg = serde_json::to_string(&WorkspaceNamingConfig::default()).unwrap();
        let fixture = serde_json::to_string(&WasmNamingFixture {
            context: NamingContext {
                project_slug: "acme/api-123456".to_string(),
                workflow_name: "feature".to_string(),
                run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
                ..NamingContext::default()
            },
            active_branches: BTreeSet::new(),
            active_worktrees: BTreeSet::new(),
        })
        .unwrap();
        let res = preview_workspace_naming_impl(&cfg, &fixture);
        assert!(res.ok, "naming preview failed: {:?}", res.error);
        let resolved = res.resolved.unwrap();
        assert!(!resolved.branch_name.is_empty());
        assert!(!resolved.worktree_rel_path.is_empty());
    }

    #[test]
    fn extract_graph_emits_all_four_edge_styles_and_roles() {
        let yaml = r#"version: 1
description: Full edge coverage
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Build a plan.
    outputs:
      tasks: tasks
  review:
    kind: gate
    ask: always
    after: [plan]
    shows: [nodes.plan.tasks]
    options:
      - { id: approve, label: Approve, to: ship }
      - { id: adjust, label: Adjust, to: plan, max: 3 }
  ship:
    kind: gate
    ask: always
    on_failure:
      "*": { to: repair, max: 1 }
    options:
      - { id: done, label: Done }
  repair:
    kind: agent
    standby: true
    prompt: Repair failed check.
"#;
        let res = parse_and_check_workflow_impl(yaml);
        let g = res.graph.expect("graph extracted");
        assert!(g
            .edges
            .iter()
            .any(|e| e.style == "arrow" && e.role == "forward"));
        assert!(g
            .edges
            .iter()
            .any(|e| e.style == "open" && e.role == "forward"));
        assert!(g
            .edges
            .iter()
            .any(|e| e.style == "thick" && e.role == "branch"));
        assert!(g
            .edges
            .iter()
            .any(|e| e.style == "thick" && e.role == "loop_back"));
        assert!(g
            .edges
            .iter()
            .any(|e| e.style == "dotted" && e.role == "side_lane"));
        assert!(g.nodes.iter().any(|n| n.id == "repair" && n.standby));
    }

    /// Studio recognizes a trusted login and refuses an executable override like the engine.
    /// Reached by: `crates/domain/src/roles.rs`, `crates/domain/src/config.rs`
    #[test]
    fn a_portable_default_requires_the_trusted_unmodified_cli() {
        let wf = r#"version: 1
defaults:
  role: reviewer
  roles:
    reviewer: {cli: codex, model: gpt-5.3-codex}
  on_failure: {"*": ask}
nodes:
  read: {kind: agent, prompt: Review, permissions: edit, scope: tree}
"#;
        for (scope, command, valid) in [
            ("person", vec![], true),
            ("organization", vec![], true),
            ("project", vec![], false),
            ("person", vec!["other"], false),
        ] {
            let config = serde_json::json!({"providers": {"codex": {
                "cli":"codex", "source_scope":scope, "command":command
            }}});
            let result = parse_and_check_workflow_with_config_impl(wf, Some(&config.to_string()));
            assert_eq!(result.ok, valid, "{scope}: {:?}", result.diagnostics);
        }
    }

    /// The checker reads an agent profile as the project writes it, its model included.
    #[test]
    fn a_checked_agent_profile_keeps_the_model_its_configuration_says() {
        let config = serde_json::json!({ "agent_profiles": {
            "latest": { "provider": "claude", "model": "opus", "effort": "high" },
            "default": { "provider": "claude", "model": null },
        } });
        let config = parse_check_config_json(&config.to_string()).unwrap();
        let written = |name: &str| {
            let agent_profile = &config.run.agent_profiles[&AgentName::parse(name).unwrap()];
            (
                agent_profile.model.as_deref(),
                agent_profile.effort.as_deref(),
            )
        };
        assert_eq!(written("latest"), (Some("opus"), Some("high")));
        assert_eq!(written("default"), (None, None));
    }

    #[test]
    fn parse_and_check_with_config_validates_known_names_against_effective_config() {
        use yunta_domain::config::{CommandReportFormat, CommandSpec};
        use yunta_domain::id::CommandName;

        let mut cfg = Config::default();
        cfg.run.commands.insert(
            CommandName::parse("undeclared-cmd").unwrap(),
            CommandSpec {
                cmd: "echo ok".to_string(),
                network: None,
                secrets: Vec::new(),
                repeatable: false,
                flake_sensitive: false,
                report: CommandReportFormat::default(),
                environment: None,
            },
        );
        let cfg_json = serde_json::to_string(&cfg).unwrap();

        let passed = parse_and_check_workflow_with_config_impl(FAULT_WF, Some(&cfg_json));
        assert!(
            passed.ok && passed.diagnostics.is_empty(),
            "declared command in effective config must pass known-names check: {:?}",
            passed.diagnostics
        );

        let empty_cfg_json = serde_json::to_string(&Config::default()).unwrap();
        let failed = parse_and_check_workflow_with_config_impl(FAULT_WF, Some(&empty_cfg_json));
        assert!(!failed.ok);
        assert!(
            failed.diagnostics.iter().any(|d| d.rule == "known-names"),
            "undeclared command must report known-names diagnostic: {:?}",
            failed.diagnostics
        );

        let invalid_cfg = parse_and_check_workflow_with_config_impl(VALID_WF, Some("{not-json"));
        assert!(!invalid_cfg.ok);
        assert!(invalid_cfg.graph.is_some());
        assert!(invalid_cfg
            .diagnostics
            .iter()
            .any(|d| d.rule == "config-json"));

        // Inherited command.environment must be validated against workspace.environments.
        let mut env_cfg = Config::default();
        env_cfg.run.commands.insert(
            CommandName::parse("undeclared-cmd").unwrap(),
            CommandSpec {
                cmd: "echo ok".to_string(),
                network: None,
                secrets: Vec::new(),
                repeatable: false,
                flake_sensitive: false,
                report: CommandReportFormat::default(),
                environment: Some(EnvName::parse("postgres").unwrap()),
            },
        );
        let missing_env_json = serde_json::to_string(&env_cfg).unwrap();
        let missing_env =
            parse_and_check_workflow_with_config_impl(FAULT_WF, Some(&missing_env_json));
        assert!(
            !missing_env.ok
                && missing_env
                    .diagnostics
                    .iter()
                    .any(|d| d.rule == "known-names" && d.message.contains("postgres")),
            "unknown inherited command.environment must report known-names diagnostic: {:?}",
            missing_env.diagnostics
        );

        env_cfg.run.workspace.environments.insert(
            EnvName::parse("postgres").unwrap(),
            EnvironmentSpec {
                name: "postgres".to_string(),
                max_total_ttl_secs: 60,
                reset_strategy: EnvResetStrategy::default(),
                seed_command: None,
                services: BTreeMap::new(),
            },
        );
        let with_env_json = serde_json::to_string(&env_cfg).unwrap();
        let with_env = parse_and_check_workflow_with_config_impl(FAULT_WF, Some(&with_env_json));
        assert!(
            with_env.ok && with_env.diagnostics.is_empty(),
            "declared inherited command.environment must pass check: {:?}",
            with_env.diagnostics
        );
    }

    /// A new parser key needs a value the inspector can write and read back.
    /// Reached by: `crates/domain/src/workflow.rs`, `crates/domain/src/edit.rs`
    #[test]
    fn inspector_properties_round_trip_through_the_parser() {
        for (kind, body) in [
            ("agent", "roles: [alpha, beta]"),
            ("command", "run: test"),
            ("tasks", "plan: nodes.plan.tasks"),
            ("gate", "options: [{id: ok, label: OK}]"),
            ("call", "workflow: child"),
            ("pull_request", ""),
        ] {
            let source = format!("{VALID_WF}  inspect:\n    kind: {kind}\n    {body}\n");
            let graph = parse_and_check_workflow_impl(&source).graph.unwrap();
            let properties = &graph.nodes.last().unwrap().properties;
            let dedicated = ["kind", "after", "on_failure", "options"];
            for key in yunta_domain::workflow::node_keys(kind)
                .iter()
                .copied()
                .filter(|key| !dedicated.contains(key))
            {
                assert!(properties.iter().any(|(k, _)| k == key), "{kind}.{key}");
                let value = match key {
                    "run" => "check",
                    "script" => "echo review",
                    "role" => "builder",
                    "roles" => r#"["beta", "alpha"]"#,
                    "independence" => "model",
                    "when" => "true",
                    "repeatable" | "standby" | "draft" | "invariant" => "true",
                    "description" | "title" | "message" => "Review the change",
                    "timeout" | "expires" => "10m",
                    "ask" => "always",
                    "outside_plan" => r#"{"ask_in": ["migrations/**"], "ask_after_files": 4}"#,
                    "loads" => "run",
                    "on_expiry" => "ok",
                    "external" => "pull_request",
                    "recommended_by" => "plan",
                    "if_missing" => "skip",
                    "concurrency" | "attempts" => "2",
                    "max_cost" => "$0.50",
                    "max_tokens" => "600,000",
                    "workflow" => "subprocess",
                    "base" => "main",
                    "set" => r#"{"draft": false}"#,
                    "plan" => "nodes.finish.tasks",
                    "spec" => "nodes.plan.spec",
                    "environment" => "local",
                    "permissions" => "read",
                    "scope" => "tree",
                    "network" => "none",
                    "secrets" => r#"["TOKEN"]"#,
                    "mcp"
                    | "knowledge_rag"
                    | "approvers"
                    | "skills"
                    | "allows_protected_proposal" => r#"["project"]"#,
                    "criteria" => r#"[{"run": "test", "proves": "Checks pass"}]"#,
                    "context" | "shows" => r#"["changes"]"#,
                    "outputs" => r#"{"report": "text"}"#,
                    "inputs" | "attributes" | "gates" => r#"{"topic": "sample"}"#,
                    "prompt" => r#"{"file": "prompts/example.txt"}"#,
                    _ => panic!("missing round-trip example for {kind}.{key}"),
                };
                let mut edits = vec![WorkflowEdit::SetKey {
                    node: Some("inspect".into()),
                    key: key.into(),
                    value: value.into(),
                }];
                if key == "script" {
                    edits.push(WorkflowEdit::RemoveKey {
                        node: Some("inspect".into()),
                        key: "run".into(),
                    });
                }
                let changed =
                    apply_workflow_edit_impl(&source, &serde_json::to_string(&edits).unwrap())
                        .source
                        .unwrap();
                assert!(changed.starts_with(VALID_WF));
                let result = parse_and_check_workflow_impl(&changed);
                let parsed = result
                    .graph
                    .unwrap_or_else(|| panic!("{kind}.{key}: {:?}", result.diagnostics));
                assert!(
                    parsed
                        .nodes
                        .last()
                        .unwrap()
                        .properties
                        .iter()
                        .any(|(k, v)| k == key && v.as_deref() == Some(value)),
                    "{kind}.{key} in {changed}"
                );
            }
        }
    }

    /// Repeated task reads, explicit dependencies and routes agree across clients.
    /// Reached by: `crates/domain/src/graph.rs`, `crates/desktop/src/views/canvas.rs`
    #[test]
    fn native_and_browser_project_the_same_relationships() {
        let source = r#"version: 1
nodes:
  plan: {kind: agent, outputs: {tasks: tasks, spec: spec}}
  build:
    kind: tasks
    after: [plan]
    plan: nodes.plan.tasks
    spec: nodes.plan.spec
    context: [nodes.plan.spec]
  verify:
    kind: gate
    recommended_by: plan
    options: [{id: revise, to: plan, max: 2}, {id: ship}]
    on_failure: {"*": {to: repair, max: 1}}
  repair: {kind: command, script: echo repair, standby: true}
"#;
        let native = yunta_domain::workflow::parse_workflow(source).unwrap();
        let browser = parse_and_check_workflow_impl(source).graph.unwrap();
        let native_edges = workflow_edges(&native);
        assert_eq!(native_edges.len(), 6);
        assert_eq!(browser.edges.len(), native_edges.len());
        for (edge, expected) in browser.edges.iter().zip(native_edges) {
            assert_eq!(
                (edge.from.as_str(), edge.to.as_str(), edge.label.as_str()),
                (expected.from, expected.to, expected.label)
            );
            assert_eq!(edge.role == "loop_back", expected.loop_back);
        }
        let read_labels = browser
            .edges
            .iter()
            .filter(|e| e.kind == "read")
            .map(|e| e.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(read_labels, ["plan", "spec", "recommendation"]);
    }

    /// A single option edit keeps expiry in sync and preserves adjacent source.
    /// Reached by: `web/src/features/editor/NodeInspector.tsx`, `crates/domain/src/edit.rs`
    #[test]
    fn complete_option_round_trip() {
        let update = r#"{"op":"update_option","gate":"plan","from":"ok","id":"accept","label":"Accept now","to":"finish","max":3,"requires":"true","fits":"false"}"#;
        for option in [
            "{ id: ok, label: Approve }",
            "id: ok\n        label: Approve",
        ] {
            let src = VALID_WF
                .replace(
                    "    ask: always\n    options:",
                    "    ask: always\n    on_expiry: ok # fallback\n    options:",
                )
                .replace("{ id: ok, label: Approve }", option);
            let changed = apply_workflow_edit_impl(&src, update);
            assert!(changed.ok, "{:?}", changed.error);
            let yaml = changed.source.unwrap();
            assert!(yaml.contains("on_expiry: accept # fallback"), "{yaml}");
            assert!(yaml.ends_with(src.split_once("  finish:").unwrap().1));
            let graph = parse_and_check_workflow_impl(&yaml)
                .graph
                .expect("valid option syntax");
            let value = serde_json::to_value(&graph.nodes[0].options[0]).unwrap();
            assert_eq!(
                value,
                serde_json::json!({"id":"accept","label":"Accept now","to":"finish","max":3,"requires":"true","fits":"false"})
            );
        }
    }

    /// Reached by: `crates/domain/src/edit.rs`, `web/src/features/editor/NodeInspector.tsx`
    #[test]
    fn signal_edits_preserve_the_route_and_reject_contradictions() {
        let source = r#"version: 1
nodes:
  publish: {kind: pull_request}
  watch:
    kind: gate
    after: [publish]
    external: pull_request
    options:
      - {id: discuss, label: Discuss, on: new_comment} # feedback
      - {id: closed}
      - {id: merged}
"#;
        let edit = |source: &str, on: &[&str]| {
            let op = serde_json::json!({"op":"set_option_signals","gate":"watch","id":"discuss","on":on});
            apply_workflow_edit_impl(source, &op.to_string())
        };
        let updated = edit(source, &["new_comment", "ci_passed"]).source.unwrap();
        assert!(updated.contains("# feedback"));
        let graph = parse_and_check_workflow_impl(&updated).graph.unwrap();
        let watch = graph.nodes.iter().find(|node| node.id == "watch").unwrap();
        assert!(watch
            .properties
            .contains(&("external".into(), Some("pull_request".into()))));
        assert_eq!(watch.options[0].on, ["new_comment", "ci_passed"]);
        assert_eq!(watch.options[0].label, "Discuss");
        assert_eq!(watch.options[1].id, "closed");
        assert!(edit(&updated, &["ready"])
            .source
            .unwrap()
            .contains("on: ready"));
        assert!(!edit(&updated, &["ci_passed", "ci_failed"]).ok);
        assert!(!edit(&updated, &["oops"]).ok);
        assert!(!edit(&updated, &[]).source.unwrap().contains("on: ["));
    }

    #[test]
    fn gate_option_ids_and_failure_keys_cannot_collide_on_add() {
        for op in [
            r#"{"op":"add_option","gate":"plan","id":"ok","label":"Other"}"#,
            r#"{"op":"edit_failure_route","node":"plan","pattern":"*","route":{"action":"to","target":"finish","max":2}}"#,
        ] {
            let src = VALID_WF.replace("  plan:", "  plan:\n    on_failure: { \"*\": ask }");
            let result = apply_workflow_edit_impl(&src, op);
            assert!(
                !result.ok && result.error.unwrap().contains("already exists"),
                "{op}"
            );
        }
    }

    #[test]
    fn an_invalid_optional_field_never_clears_a_value_or_applies_part_of_a_batch() {
        for edit in [
            r#"{"op":"set_default_role","role":false}"#,
            r#"{"op":"set_default_role","runner":"builder"}"#,
            r#"{"op":"set_default_role"}"#,
            r#"{"op":"set_role","role":"reviewer","runner":null}"#,
            r#"{"op":"set_key","node":42,"key":"description","value":"change"}"#,
            r#"{"op":"set_option_signals","gate":"finish","id":"ship","on":[false]}"#,
            r#"{"op":"set_option_signals","gate":"finish","id":"ship","on":"approved"}"#,
            r#"{"op":"add_option","gate":"finish","id":"extra","label":"Extra","max":4294967296}"#,
            r#"{"op":"edit_failure_route","node":"plan","pattern":"*","route":{"action":"retry","max":1,"max":2}}"#,
            r#"{"op":"edit_failure_route","node":"plan","pattern":"*","route":{"action":"to","target":5,"max":1}}"#,
            r#"{"op":"edit_failure_route","node":"plan","pattern":"*","route":false}"#,
        ] {
            let batch = format!(r#"[{{"op":"rename_node","from":"plan","to":"start"}},{edit}]"#);
            let rejected = apply_workflow_edit_impl(VALID_WF, &batch);
            assert!(!rejected.ok && rejected.source.is_none(), "{edit}");
            assert!(
                rejected
                    .error
                    .unwrap()
                    .contains("invalid WorkflowEdit batch"),
                "{edit}"
            );
        }
    }

    #[test]
    fn apply_workflow_edit_rejects_duplicate_json_fields() {
        let dup_single = apply_workflow_edit_impl(
            VALID_WF,
            r#"{"op":"remove_node","id":"plan","id":"finish"}"#,
        );
        assert!(!dup_single.ok);
        assert!(dup_single
            .error
            .as_deref()
            .is_some_and(|e| e.contains("invalid WorkflowEdit JSON payload:")));

        let dup_batch = apply_workflow_edit_impl(
            VALID_WF,
            r#"[{"op":"remove_node","id":"plan","id":"finish"}]"#,
        );
        assert!(!dup_batch.ok);
        assert!(dup_batch
            .error
            .as_deref()
            .is_some_and(|e| e.contains("invalid WorkflowEdit batch JSON payload:")));
    }
}
