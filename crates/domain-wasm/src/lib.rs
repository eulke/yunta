//! WebAssembly bindings exposing pure [`yunta_domain`] workflow parsing/checking,
//! lossless comment-preserving [`WorkflowEdit`] mutations, and workspace naming previews
//! to browser clients without pulling async runtimes or UI frameworks.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::wasm_bindgen;
use yunta_domain::check::{check_workflow, CheckContext, CheckDiagnostic, CheckProfile};
use yunta_domain::config::Config;
use yunta_domain::edit::{apply_edit, apply_edits, WorkflowEdit};
use yunta_domain::naming::{
    resolve_workspace_names, NamingContext, ResolvedWorkspaceNames, WorkspaceNamingConfig,
};
use yunta_domain::workflow::{parse_workflow, NodeKind, Workflow};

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

/// Summary node exported for interactive browser workflow canvas rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmGraphNode {
    pub id: String,
    pub kind: String,
    pub standby: bool,
    pub invariant: bool,
}

/// Directed edge exported for interactive browser workflow canvas rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmGraphEdge {
    pub from: String,
    pub to: String,
    pub kind: String,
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

fn extract_workflow_graph(wf: &Workflow) -> WasmWorkflowGraph {
    let mut nodes = Vec::with_capacity(wf.nodes.len());
    let mut edges = Vec::new();
    for (id, node) in &wf.nodes {
        let kind = match &node.kind {
            NodeKind::Agent(_) => "agent",
            NodeKind::Tasks(_) => "tasks",
            NodeKind::Command(_) => "command",
            NodeKind::Gate(_) => "gate",
            NodeKind::PullRequest(_) => "pull_request",
            NodeKind::Call(_) => "call",
        };
        nodes.push(WasmGraphNode {
            id: id.as_str().to_string(),
            kind: kind.to_string(),
            standby: node.common.standby,
            invariant: node.is_invariant(),
        });
        for (_, dep) in &node.common.after {
            edges.push(WasmGraphEdge {
                from: dep.as_str().to_string(),
                to: id.as_str().to_string(),
                kind: "after".to_string(),
                label: String::new(),
            });
        }
        if let NodeKind::Gate(gate) = &node.kind {
            for opt in &gate.options {
                if let Some((_, target)) = &opt.to {
                    edges.push(WasmGraphEdge {
                        from: id.as_str().to_string(),
                        to: target.as_str().to_string(),
                        kind: "gate".to_string(),
                        label: opt.id.as_str().to_string(),
                    });
                }
            }
        }
        for (pattern, (_, route)) in &node.common.on_failure {
            if let yunta_domain::workflow::FailureRoute::To { target, .. } = route {
                edges.push(WasmGraphEdge {
                    from: id.as_str().to_string(),
                    to: target.as_str().to_string(),
                    kind: "failure".to_string(),
                    label: pattern.clone(),
                });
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
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.edges[0].from, "plan");
        assert_eq!(g.edges[0].to, "finish");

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
}
