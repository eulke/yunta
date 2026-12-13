//! WebAssembly bindings exposing pure [`yunta_domain`] workflow parsing/checking,
//! lossless comment-preserving [`WorkflowEdit`] mutations, and workspace naming previews
//! to browser clients without pulling async runtimes or UI frameworks.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::wasm_bindgen;
use yunta_domain::check::{check_workflow, CheckContext, CheckDiagnostic, CheckProfile};
use yunta_domain::config::Config;
use yunta_domain::edit::{apply_edit, apply_edits, WorkflowEdit};
use yunta_domain::naming::{
    resolve_workspace_names, NamingContext, ResolvedWorkspaceNames, WorkspaceNamingConfig,
};
use yunta_domain::workflow::{
    parse_workflow, FailureRoute, NodeKind, PromptSource, ReadKind, TaskPlanSource, Workflow,
};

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

/// Parses and statically checks a workflow YAML string, returning a JSON-encoded
/// [`WasmWorkflowCheckResult`] with graph topology and exact line/column diagnostics.
#[wasm_bindgen]
#[must_use]
pub fn parse_and_check_workflow(yaml: &str) -> String {
    let result = parse_and_check_workflow_impl(yaml);
    serde_json::to_string(&result).unwrap_or_else(|e| {
        let escaped =
            serde_json::to_string(&e.to_string()).unwrap_or_else(|_| "\"serialization failed\"".to_string());
        format!(
            "{{\"ok\":false,\"diagnostics\":[{{\"rule\":\"serialize\",\"start_line\":1,\"start_col\":1,\"message\":{escaped},\"fix\":\"retry\"}}]}}"
        )
    })
}

/// Applies one [`WorkflowEdit`] JSON object (or JSON array of edits) to `yaml`,
/// preserving comments and untouched lines, and returns a JSON-encoded [`WasmWorkflowEditResult`].
#[wasm_bindgen]
#[must_use]
pub fn apply_workflow_edit(yaml: &str, edit_json: &str) -> String {
    let result = apply_workflow_edit_impl(yaml, edit_json);
    serde_json::to_string(&result).unwrap_or_else(|e| {
        let escaped = serde_json::to_string(&e.to_string())
            .unwrap_or_else(|_| "\"serialization failed\"".to_string());
        format!("{{\"ok\":false,\"error\":{escaped}}}")
    })
}

/// Evaluates a JSON-encoded [`WorkspaceNamingConfig`] against a JSON-encoded
/// [`WasmNamingFixture`] and returns a JSON-encoded [`WasmNamingPreviewResult`].
#[wasm_bindgen]
#[must_use]
pub fn preview_workspace_naming(template_json: &str, fixture_json: &str) -> String {
    let result = preview_workspace_naming_impl(template_json, fixture_json);
    serde_json::to_string(&result).unwrap_or_else(|e| {
        let escaped = serde_json::to_string(&e.to_string())
            .unwrap_or_else(|_| "\"serialization failed\"".to_string());
        format!("{{\"ok\":false,\"error\":{escaped}}}")
    })
}

/// Pure Rust entry point for workflow parsing and static checking.
#[must_use]
pub fn parse_and_check_workflow_impl(yaml: &str) -> WasmWorkflowCheckResult {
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
    let cfg = Config::default();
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

/// Pure Rust entry point for lossless structural workflow edits.
#[must_use]
pub fn apply_workflow_edit_impl(yaml: &str, edit_json: &str) -> WasmWorkflowEditResult {
    let outcome = if edit_json.trim_start().starts_with('[') {
        match serde_json::from_str::<Vec<WorkflowEdit>>(edit_json) {
            Ok(batch) => apply_edits(yaml, &batch),
            Err(err) => {
                return WasmWorkflowEditResult {
                    ok: false,
                    source: None,
                    error: Some(format!("invalid WorkflowEdit batch JSON payload: {err}")),
                };
            }
        }
    } else {
        match serde_json::from_str::<WorkflowEdit>(edit_json) {
            Ok(single) => apply_edit(yaml, &single),
            Err(err) => {
                return WasmWorkflowEditResult {
                    ok: false,
                    source: None,
                    error: Some(format!("invalid WorkflowEdit JSON payload: {err}")),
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
                error: Some(format!("invalid workspace naming config JSON: {err}")),
            };
        }
    };
    let fixture: WasmNamingFixture = match serde_json::from_str(fixture_json) {
        Ok(f) => f,
        Err(err) => {
            return WasmNamingPreviewResult {
                ok: false,
                resolved: None,
                error: Some(format!("invalid naming fixture JSON: {err}")),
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

fn format_read_kind(kind: &ReadKind) -> String {
    match kind {
        ReadKind::NodeOutput {
            node,
            output,
            optional,
        } => {
            if *optional {
                format!("nodes.{}.{output}?", node.as_str())
            } else {
                format!("nodes.{}.{output}", node.as_str())
            }
        }
        ReadKind::Input { name, optional } => {
            if *optional {
                format!("inputs.{}?", name.as_str())
            } else {
                format!("inputs.{}", name.as_str())
            }
        }
        ReadKind::File { path, optional } => {
            if *optional {
                format!("file:{path}?")
            } else {
                format!("file:{path}")
            }
        }
        ReadKind::Files { glob, optional } => {
            if *optional {
                format!("files:{glob}?")
            } else {
                format!("files:{glob}")
            }
        }
        ReadKind::Command(cmd) => format!("command:{}", cmd.as_str()),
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

fn extract_workflow_graph(wf: &Workflow) -> WasmWorkflowGraph {
    let mut nodes = Vec::with_capacity(wf.nodes.len());
    let mut node_index = BTreeMap::new();
    for (idx, (id, node)) in wf.nodes.iter().enumerate() {
        node_index.insert(id.as_str(), idx);
        let (kind, runner, detail, options, read_specs) = match &node.kind {
            NodeKind::Agent(a) => {
                let d = a.prompt.as_ref().map(|(_, p)| match p {
                    PromptSource::Inline(s) => s.clone(),
                    PromptSource::File(f) => format!("file:{f}"),
                });
                (
                    "agent",
                    a.runner.as_ref().map(|r| r.as_str().to_string()),
                    d,
                    Vec::new(),
                    Some(a.context.as_slice()),
                )
            }
            NodeKind::Tasks(t) => {
                let d = t.prompt.as_ref().map(|(_, p)| match p {
                    PromptSource::Inline(s) => s.clone(),
                    PromptSource::File(f) => format!("file:{f}"),
                });
                (
                    "tasks",
                    t.runner.as_ref().map(|r| r.as_str().to_string()),
                    d,
                    Vec::new(),
                    Some(t.context.as_slice()),
                )
            }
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
    for (id, node) in &wf.nodes {
        let target = id.as_str();
        let target_idx = node_index.get(target).copied().unwrap_or(0);

        for (_, dep) in &node.common.after {
            let from = dep.as_str();
            edges.push(WasmGraphEdge {
                id: format!("after:{from}->{target}#{seq}"),
                from: from.to_string(),
                to: target.to_string(),
                kind: "after".to_string(),
                style: "open".to_string(),
                role: "forward".to_string(),
                label: "after".to_string(),
            });
            seq += 1;
        }

        if let NodeKind::Gate(gate) = &node.kind {
            for opt in &gate.options {
                if let Some((_, dest)) = &opt.to {
                    let to = dest.as_str();
                    let dest_idx = node_index.get(to).copied().unwrap_or(target_idx + 1);
                    let role = if dest_idx <= target_idx {
                        "loop_back"
                    } else {
                        "branch"
                    };
                    let label = opt.id.as_str().to_string();
                    edges.push(WasmGraphEdge {
                        id: format!("gate:{target}:{label}->{to}#{seq}"),
                        from: target.to_string(),
                        to: to.to_string(),
                        kind: "gate".to_string(),
                        style: "thick".to_string(),
                        role: role.to_string(),
                        label,
                    });
                    seq += 1;
                }
            }
        }

        for (pattern, (_, route)) in &node.common.on_failure {
            if let FailureRoute::To { target: dest, .. } = route {
                let to = dest.as_str();
                edges.push(WasmGraphEdge {
                    id: format!("fail:{target}:{pattern}->{to}#{seq}"),
                    from: target.to_string(),
                    to: to.to_string(),
                    kind: "failure".to_string(),
                    style: "dotted".to_string(),
                    role: "side_lane".to_string(),
                    label: pattern.clone(),
                });
                seq += 1;
            }
        }

        // Data-flow read edges (`arrow` / `forward`), deduplicated per (from, to, output).
        let mut seen_reads = BTreeSet::new();
        if let NodeKind::Tasks(t) = &node.kind {
            if let TaskPlanSource::Ref(plan_ref) = &t.plan {
                if let Some(src) = extract_node_ref_from_plan(plan_ref) {
                    if src != target && seen_reads.insert((src.to_string(), "plan".to_string())) {
                        edges.push(WasmGraphEdge {
                            id: format!("read:{src}->{target}#plan#{seq}"),
                            from: src.to_string(),
                            to: target.to_string(),
                            kind: "read".to_string(),
                            style: "arrow".to_string(),
                            role: "forward".to_string(),
                            label: "plan".to_string(),
                        });
                        seq += 1;
                    }
                }
            }
            if let Some((
                _,
                ReadKind::NodeOutput {
                    node: src, output, ..
                },
            )) = &t.spec
            {
                let from = src.as_str();
                let out = output.as_str();
                if from != target && seen_reads.insert((from.to_string(), out.to_string())) {
                    edges.push(WasmGraphEdge {
                        id: format!("read:{from}->{target}#{out}#{seq}"),
                        from: from.to_string(),
                        to: target.to_string(),
                        kind: "read".to_string(),
                        style: "arrow".to_string(),
                        role: "forward".to_string(),
                        label: out.to_string(),
                    });
                    seq += 1;
                }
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
                    let from = src.as_str();
                    let out = output.as_str();
                    if from != target && seen_reads.insert((from.to_string(), out.to_string())) {
                        edges.push(WasmGraphEdge {
                            id: format!("read:{from}->{target}#{out}#{seq}"),
                            from: from.to_string(),
                            to: target.to_string(),
                            kind: "read".to_string(),
                            style: "arrow".to_string(),
                            role: "forward".to_string(),
                            label: out.to_string(),
                        });
                        seq += 1;
                    }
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
}
