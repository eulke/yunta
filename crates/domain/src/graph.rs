//! Semantic workflow links shared by the native and browser canvases.
//! Positions, strokes and display identifiers belong to the layout in each client.

use crate::workflow::{FailureRoute, NodeKind, ReadKind, TaskPlanSource, Workflow};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeKind {
    After,
    Read,
    Gate,
    Failure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkflowEdge<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub kind: EdgeKind,
    pub label: &'a str,
    pub loop_back: bool,
}

/// Includes invalid references so each client can show diagnostics while editing.
#[must_use]
pub fn workflow_edges(workflow: &Workflow) -> Vec<WorkflowEdge<'_>> {
    let mut edges = Vec::new();
    for (index, (id, node)) in workflow.nodes.iter().enumerate() {
        let here = id.as_str();
        for (_, source) in &node.common.after {
            edges.push(WorkflowEdge {
                from: source.as_str(),
                to: here,
                kind: EdgeKind::After,
                label: "after",
                loop_back: false,
            });
        }
        if let NodeKind::Gate(gate) = &node.kind {
            for option in &gate.options {
                if let Some((_, target)) = &option.to {
                    edges.push(WorkflowEdge {
                        from: here,
                        to: target.as_str(),
                        kind: EdgeKind::Gate,
                        label: option.id.as_str(),
                        loop_back: workflow
                            .nodes
                            .get_index_of(target)
                            .is_some_and(|i| i <= index),
                    });
                }
            }
        }
        for (pattern, (_, route)) in &node.common.on_failure {
            if let FailureRoute::To { target, .. } = route {
                edges.push(WorkflowEdge {
                    from: here,
                    to: target.as_str(),
                    kind: EdgeKind::Failure,
                    label: pattern,
                    loop_back: false,
                });
            }
        }
        let first_read = edges.len();
        let mut read = |from, label| {
            let edge = WorkflowEdge {
                from,
                to: here,
                kind: EdgeKind::Read,
                label,
                loop_back: false,
            };
            if from != here && !edges.iter().skip(first_read).any(|e| e == &edge) {
                edges.push(edge);
            }
        };
        let reads = match &node.kind {
            NodeKind::Tasks(t) => {
                if let TaskPlanSource::Ref(plan) = &t.plan {
                    if let Some((source, _)) =
                        plan.strip_prefix("nodes.").and_then(|s| s.split_once('.'))
                    {
                        read(source, "plan");
                    }
                }
                if let Some((_, ReadKind::NodeOutput { node, output, .. })) = &t.spec {
                    read(node.as_str(), output.as_str());
                }
                &t.context
            }
            NodeKind::Agent(a) => &a.context,
            NodeKind::Command(c) => &c.context,
            NodeKind::Gate(g) => {
                if let Some((_, source)) = &g.recommended_by {
                    read(source.as_str(), "recommendation");
                }
                &g.shows
            }
            NodeKind::PullRequest(_) | NodeKind::Call(_) => continue,
        };
        for spec in reads {
            if let ReadKind::NodeOutput { node, output, .. } = &spec.kind {
                read(node.as_str(), output.as_str());
            }
        }
    }
    edges
}
