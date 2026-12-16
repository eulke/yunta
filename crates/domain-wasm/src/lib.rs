//! WebAssembly bindings exposing pure [`yunta_domain`] workflow parsing/checking,
//! lossless comment-preserving [`WorkflowEdit`] mutations, and workspace naming previews
//! to browser clients without pulling async runtimes or UI frameworks.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use wasm_bindgen::prelude::wasm_bindgen;
use yunta_domain::check::{check_workflow, CheckContext, CheckDiagnostic, CheckProfile};
use yunta_domain::config::{
    AskPolicy, CommandReportFormat, CommandSpec, Config, HookFailPolicy, HookStep, KnownCli,
    McpServerConfig, ProviderConfig, RunnerConfig, SecretSource,
};
use yunta_domain::edit::{apply_edit, apply_edits, WorkflowEdit};
use yunta_domain::environment::{EnvResetStrategy, EnvironmentSpec};
use yunta_domain::id::{
    CommandName, DurationSpec, EnvName, McpServerName, ProviderId, RunnerName, SecretName,
    SkillName, SourceId,
};
use yunta_domain::naming::{
    resolve_workspace_names, NamingContext, ResolvedWorkspaceNames, WorkspaceNamingConfig,
};
use yunta_domain::workflow::{
    parse_workflow, FailureRoute, NodeKind, PromptSource, ReadKind, TaskPlanSource, Workflow,
};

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

fn parse_check_config_json(raw: &str) -> Result<Config, String> {
    let val: Value = serde_json::from_str(raw).map_err(|err| err.to_string())?;
    let Some(obj) = val.as_object() else {
        return Err("expected a JSON object".to_string());
    };
    let mut cfg = Config::default();

    if let Some(commands) = json_obj(obj, "commands") {
        for (key, cv) in commands {
            if let Ok(name) = CommandName::parse(key) {
                let environment = cv
                    .as_object()
                    .and_then(|o| json_str(o, "environment"))
                    .and_then(|e| EnvName::parse(e).ok());
                cfg.commands.insert(
                    name,
                    CommandSpec {
                        cmd: String::new(),
                        network: Vec::new(),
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
    if let Some(runners) = json_obj(obj, "runners") {
        for (key, rv) in runners {
            let Some(robj) = rv.as_object() else {
                continue;
            };
            let Some(provider_str) = json_str(robj, "provider") else {
                continue;
            };
            if let (Ok(name), Ok(provider)) =
                (RunnerName::parse(key), ProviderId::parse(provider_str))
            {
                let effort = json_str(robj, "effort").map(ToString::to_string);
                let fallback = json_arr(robj, "fallback")
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter_map(|s| RunnerName::parse(s).ok())
                            .collect()
                    })
                    .unwrap_or_default();
                cfg.runners.insert(
                    name,
                    RunnerConfig {
                        provider,
                        model: None,
                        effort,
                        fallback,
                    },
                );
            }
        }
    }
    if let Some(providers) = json_obj(obj, "providers") {
        for (key, pv) in providers {
            if let Ok(id) = ProviderId::parse(key) {
                let cli = pv
                    .as_object()
                    .and_then(|o| json_str(o, "cli"))
                    .and_then(KnownCli::from_id);
                cfg.providers.insert(
                    id,
                    ProviderConfig {
                        cli,
                        acp: Vec::new(),
                        command: Vec::new(),
                        hosts: Vec::new(),
                        env: BTreeMap::new(),
                        secrets: Vec::new(),
                    },
                );
            }
        }
    }
    if let Some(secrets) = json_obj(obj, "secrets") {
        for key in secrets.keys() {
            if let Ok(name) = SecretName::parse(key) {
                cfg.secrets.insert(name, SecretSource::Env(String::new()));
            }
        }
    }
    if let Some(mcp) = json_obj(obj, "mcp") {
        for key in mcp.keys() {
            if let Ok(name) = McpServerName::parse(key) {
                cfg.mcp.insert(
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
                cfg.available_skills.insert(skill);
            }
        }
    }
    if let Some(ws) = json_obj(obj, "workspace") {
        if let Some(envs) = json_obj(ws, "environments") {
            for key in envs.keys() {
                if let Ok(env_name) = EnvName::parse(key) {
                    cfg.workspace.environments.insert(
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
            cfg.workspace.test_paths.push(String::new());
        }
    }
    if let Some(rags) = json_arr(obj, "knowledge_rag_sources") {
        for s in rags.iter().filter_map(Value::as_str) {
            if let Ok(src) = SourceId::parse(s) {
                cfg.knowledge_rag_sources.insert(src);
            }
        }
    }
    if let Some(limits) = json_obj(obj, "limits") {
        if let Some(call_depth) = json_u32(limits, "call_depth") {
            cfg.limits.call_depth = call_depth;
        }
        if let Some(visits) = json_u32(limits, "visits") {
            cfg.limits.visits = visits;
        }
    }
    if json_str(obj, "default_ask") == Some("always") {
        cfg.default_ask = AskPolicy::Always;
    }
    if let Some(hooks) = json_obj(obj, "hooks") {
        let has_any = json_arr(hooks, "before").is_some_and(|a| !a.is_empty())
            || json_arr(hooks, "after").is_some_and(|a| !a.is_empty());
        if has_any {
            if let Ok(placeholder_cmd) = CommandName::parse("hook") {
                cfg.hooks.before.push(HookStep {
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
    pub id: String,
    pub label: String,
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
    pub runner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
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
    pub description: String,
    pub nodes: Vec<WasmGraphNode>,
    pub edges: Vec<WasmGraphEdge>,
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
    let wf = match parse_workflow(yaml) {
        Ok(wf) => wf,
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
    let graph = extract_workflow_graph(&wf);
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
    let ctx = CheckContext {
        profile: CheckProfile::Standard,
        ..CheckContext::default()
    };
    match check_workflow(wf, &cfg, &ctx) {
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

fn req_str(obj: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(join2("expected string for field ", key)),
        None => Err(join2("missing field ", key)),
    }
}

fn opt_str(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(join2("expected string or null for field ", key)),
    }
}

fn opt_u32(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u32>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| join2("expected u32 or null for field ", key)),
    }
}

fn req_usize(obj: &serde_json::Map<String, Value>, key: &str) -> Result<usize, String> {
    match obj.get(key) {
        None => Err(join2("missing field ", key)),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| join2("expected usize for field ", key)),
    }
}

fn parse_workflow_edit_value(value: &Value) -> Result<WorkflowEdit, String> {
    let Some(obj) = value.as_object() else {
        return Err("expected a JSON object".to_string());
    };
    let op = match obj.get("op") {
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err("expected string for field op".to_string()),
        None => return Err("missing field op".to_string()),
    };
    match op {
        "add_node" => Ok(WorkflowEdit::AddNode {
            id: req_str(obj, "id")?,
            kind: req_str(obj, "kind")?,
            detail: req_str(obj, "detail")?,
        }),
        "remove_node" => Ok(WorkflowEdit::RemoveNode {
            id: req_str(obj, "id")?,
        }),
        "rename_node" => Ok(WorkflowEdit::RenameNode {
            from: req_str(obj, "from")?,
            to: req_str(obj, "to")?,
        }),
        "set_key" => Ok(WorkflowEdit::SetKey {
            node: opt_str(obj, "node")?,
            key: req_str(obj, "key")?,
            value: req_str(obj, "value")?,
        }),
        "remove_key" => Ok(WorkflowEdit::RemoveKey {
            node: opt_str(obj, "node")?,
            key: req_str(obj, "key")?,
        }),
        "connect" => Ok(WorkflowEdit::Connect {
            from: req_str(obj, "from")?,
            to: req_str(obj, "to")?,
        }),
        "disconnect" => Ok(WorkflowEdit::Disconnect {
            from: req_str(obj, "from")?,
            to: req_str(obj, "to")?,
        }),
        "add_option" => Ok(WorkflowEdit::AddOption {
            gate: req_str(obj, "gate")?,
            id: req_str(obj, "id")?,
            label: req_str(obj, "label")?,
            to: opt_str(obj, "to")?,
            max: opt_u32(obj, "max")?,
        }),
        "remove_option" => Ok(WorkflowEdit::RemoveOption {
            gate: req_str(obj, "gate")?,
            id: req_str(obj, "id")?,
        }),
        "move_option" => Ok(WorkflowEdit::MoveOption {
            gate: req_str(obj, "gate")?,
            id: req_str(obj, "id")?,
            index: req_usize(obj, "index")?,
        }),
        "set_route" => Ok(WorkflowEdit::SetRoute {
            node: req_str(obj, "node")?,
            option_or_failure: req_str(obj, "option_or_failure")?,
            to: req_str(obj, "to")?,
        }),
        "remove_route" => Ok(WorkflowEdit::RemoveRoute {
            node: req_str(obj, "node")?,
            option_or_failure: req_str(obj, "option_or_failure")?,
        }),
        other => Err(join2("unknown op: ", other)),
    }
}

/// Pure Rust entry point for lossless structural workflow edits.
#[must_use]
pub fn apply_workflow_edit_impl(yaml: &str, edit_json: &str) -> WasmWorkflowEditResult {
    let outcome = if edit_json.trim_start().starts_with('[') {
        let parsed = serde_json::from_str::<Value>(edit_json)
            .map_err(|err| err.to_string())
            .and_then(|val| {
                let Some(items) = val.as_array() else {
                    return Err("expected a JSON array".to_string());
                };
                items
                    .iter()
                    .map(parse_workflow_edit_value)
                    .collect::<Result<Vec<_>, _>>()
            });
        match parsed {
            Ok(batch) => apply_edits(yaml, &batch),
            Err(err) => {
                return WasmWorkflowEditResult {
                    ok: false,
                    source: None,
                    error: Some(join2("invalid WorkflowEdit batch JSON payload: ", &err)),
                };
            }
        }
    } else {
        let parsed = serde_json::from_str::<Value>(edit_json)
            .map_err(|err| err.to_string())
            .and_then(|val| parse_workflow_edit_value(&val));
        match parsed {
            Ok(single) => apply_edit(yaml, &single),
            Err(err) => {
                return WasmWorkflowEditResult {
                    ok: false,
                    source: None,
                    error: Some(join2("invalid WorkflowEdit JSON payload: ", &err)),
                };
            }
        }
    };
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
    }
}

fn extract_node_ref_from_plan(plan_ref: &str) -> Option<&str> {
    let rest = plan_ref.strip_prefix("nodes.")?;
    let (node, _) = rest.split_once('.')?;
    if node.is_empty() {
        None
    } else {
        Some(node)
    }
}

fn extract_workflow_graph<'a>(wf: &'a Workflow) -> WasmWorkflowGraph {
    let mut nodes = Vec::with_capacity(wf.nodes.len());
    let mut node_order: Vec<&str> = Vec::with_capacity(wf.nodes.len());
    for (id, node) in &wf.nodes {
        node_order.push(id.as_str());
        let (kind, runner, detail, options, read_specs) = match &node.kind {
            NodeKind::Agent(a) => (
                "agent",
                a.runner.as_ref().map(|r| r.as_str().to_string()),
                extract_prompt(a.prompt.as_ref()),
                Vec::new(),
                Some(a.context.as_slice()),
            ),
            NodeKind::Tasks(t) => (
                "tasks",
                t.runner.as_ref().map(|r| r.as_str().to_string()),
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
                        id: o.id.as_str().to_string(),
                        label: o.label.clone(),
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
            NodeKind::PullRequest(pr) => ("pull_request", None, pr.title.clone(), Vec::new(), None),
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
            runner,
            detail,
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

    let mut edges = Vec::new();
    let mut seq = 0usize;
    let index_of = |name: &str| node_order.iter().position(|n| *n == name);
    let mut push_edge =
        |prefix: &str, from: &str, to: &str, kind: &str, style: &str, role: &str, label: &str| {
            let mut id = String::from(prefix);
            id.push(':');
            id.push_str(from);
            if prefix == "gate" || prefix == "fail" {
                id.push(':');
                id.push_str(label);
            }
            id.push_str("->");
            id.push_str(to);
            if prefix == "read" {
                id.push('#');
                id.push_str(label);
            }
            id.push('#');
            id.push_str(&seq.to_string());
            edges.push(WasmGraphEdge {
                id,
                from: from.to_string(),
                to: to.to_string(),
                kind: kind.to_string(),
                style: style.to_string(),
                role: role.to_string(),
                label: label.to_string(),
            });
            seq += 1;
        };
    for (target_idx, (id, node)) in wf.nodes.iter().enumerate() {
        let target = id.as_str();

        for (_, dep) in &node.common.after {
            let from = dep.as_str();
            push_edge("after", from, target, "after", "open", "forward", "after");
        }

        if let NodeKind::Gate(gate) = &node.kind {
            for opt in &gate.options {
                if let Some((_, dest)) = &opt.to {
                    let to = dest.as_str();
                    let dest_idx = index_of(to).unwrap_or(target_idx + 1);
                    let role = if dest_idx <= target_idx {
                        "loop_back"
                    } else {
                        "branch"
                    };
                    let label = opt.id.as_str();
                    push_edge("gate", target, to, "gate", "thick", role, label);
                }
            }
        }

        for (pattern, (_, route)) in &node.common.on_failure {
            if let FailureRoute::To { target: dest, .. } = route {
                let to = dest.as_str();
                push_edge(
                    "fail",
                    target,
                    to,
                    "failure",
                    "dotted",
                    "side_lane",
                    pattern,
                );
            }
        }

        // Data-flow read edges (`arrow` / `forward`), deduplicated per (from, to, output).
        let mut seen_reads: Vec<(&str, &str)> = Vec::new();
        let mut push_read = |from: &'a str, out: &'a str| {
            if from != target && !seen_reads.contains(&(from, out)) {
                seen_reads.push((from, out));
                push_edge("read", from, target, "read", "arrow", "forward", out);
            }
        };
        if let NodeKind::Tasks(t) = &node.kind {
            if let TaskPlanSource::Ref(plan_ref) = &t.plan {
                if let Some(src) = extract_node_ref_from_plan(plan_ref) {
                    push_read(src, "plan");
                }
            }
            if let Some((
                _,
                ReadKind::NodeOutput {
                    node: src, output, ..
                },
            )) = &t.spec
            {
                push_read(src.as_str(), output.as_str());
            }
        }
        let read_specs = match &node.kind {
            NodeKind::Agent(a) => Some(a.context.as_slice()),
            NodeKind::Command(c) => Some(c.context.as_slice()),
            NodeKind::Tasks(t) => Some(t.context.as_slice()),
            NodeKind::Gate(g) => Some(g.shows.as_slice()),
            NodeKind::PullRequest(_) | NodeKind::Call(_) => None,
        };
        if let Some(specs) = read_specs {
            for r in specs {
                if let ReadKind::NodeOutput {
                    node: src, output, ..
                } = &r.kind
                {
                    push_read(src.as_str(), output.as_str());
                }
            }
        }
    }

    WasmWorkflowGraph {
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

    #[test]
    fn parse_and_check_with_config_validates_known_names_against_effective_config() {
        use yunta_domain::config::{CommandReportFormat, CommandSpec};
        use yunta_domain::id::CommandName;

        let mut cfg = Config::default();
        cfg.commands.insert(
            CommandName::parse("undeclared-cmd").unwrap(),
            CommandSpec {
                cmd: "echo ok".to_string(),
                network: Vec::new(),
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
        env_cfg.commands.insert(
            CommandName::parse("undeclared-cmd").unwrap(),
            CommandSpec {
                cmd: "echo ok".to_string(),
                network: Vec::new(),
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

        env_cfg.workspace.environments.insert(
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

    #[test]
    fn workflow_edit_value_parser_matches_serde_for_every_variant() {
        let cases = vec![
            WorkflowEdit::AddNode {
                id: "n1".to_string(),
                kind: "agent".to_string(),
                detail: "Prompt".to_string(),
            },
            WorkflowEdit::RemoveNode {
                id: "n1".to_string(),
            },
            WorkflowEdit::RenameNode {
                from: "n1".to_string(),
                to: "n2".to_string(),
            },
            WorkflowEdit::SetKey {
                node: None,
                key: "description".to_string(),
                value: "Updated".to_string(),
            },
            WorkflowEdit::SetKey {
                node: Some("n2".to_string()),
                key: "runner".to_string(),
                value: "fast".to_string(),
            },
            WorkflowEdit::RemoveKey {
                node: None,
                key: "description".to_string(),
            },
            WorkflowEdit::RemoveKey {
                node: Some("n2".to_string()),
                key: "runner".to_string(),
            },
            WorkflowEdit::Connect {
                from: "a".to_string(),
                to: "b".to_string(),
            },
            WorkflowEdit::Disconnect {
                from: "a".to_string(),
                to: "b".to_string(),
            },
            WorkflowEdit::AddOption {
                gate: "g".to_string(),
                id: "ok".to_string(),
                label: "Approve".to_string(),
                to: Some("ship".to_string()),
                max: Some(3),
            },
            WorkflowEdit::AddOption {
                gate: "g".to_string(),
                id: "stop".to_string(),
                label: "Stop".to_string(),
                to: None,
                max: None,
            },
            WorkflowEdit::RemoveOption {
                gate: "g".to_string(),
                id: "ok".to_string(),
            },
            WorkflowEdit::MoveOption {
                gate: "g".to_string(),
                id: "ok".to_string(),
                index: 2,
            },
            WorkflowEdit::SetRoute {
                node: "g".to_string(),
                option_or_failure: "ok".to_string(),
                to: "ship".to_string(),
            },
            WorkflowEdit::RemoveRoute {
                node: "g".to_string(),
                option_or_failure: "ok".to_string(),
            },
        ];

        for expected in cases {
            let val = serde_json::to_value(&expected).unwrap();
            let parsed = parse_workflow_edit_value(&val).unwrap_or_else(|e| {
                panic!("failed to parse serialized {expected:?}: {e}");
            });
            assert_eq!(parsed, expected);
        }

        // Omitted optional fields match serde defaults.
        let omitted_opt = serde_json::json!({
            "op": "add_option",
            "gate": "g",
            "id": "go",
            "label": "Go"
        });
        assert_eq!(
            parse_workflow_edit_value(&omitted_opt).unwrap(),
            WorkflowEdit::AddOption {
                gate: "g".to_string(),
                id: "go".to_string(),
                label: "Go".to_string(),
                to: None,
                max: None,
            }
        );

        // Wrong types and unknown ops fail cleanly.
        assert!(parse_workflow_edit_value(&serde_json::json!({"op": "bogus"})).is_err());
        assert!(parse_workflow_edit_value(&serde_json::json!({
            "op": "move_option",
            "gate": "g",
            "id": "ok",
            "index": -1
        }))
        .is_err());
        assert!(parse_workflow_edit_value(&serde_json::json!({
            "op": "set_key",
            "node": 42,
            "key": "k",
            "value": "v"
        }))
        .is_err());
        let bad_batch = apply_workflow_edit_impl(VALID_WF, "[{\"op\":\"bogus\"}]");
        assert!(!bad_batch.ok);
        assert!(bad_batch
            .error
            .as_deref()
            .is_some_and(|e| e.contains("invalid WorkflowEdit batch JSON payload:")));
    }
}
