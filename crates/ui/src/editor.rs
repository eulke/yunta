//! Host-independent visual and keyboard workflow editor state.
//!
//! Operates directly over the workflow YAML text through
//! [`yunta_domain::edit::apply_edit`], re-parsing and running
//! [`yunta_domain::check::check_workflow`] on every edit so canvas, node form,
//! and YAML stay synchronized identically across TUI, Web, and Desktop.

use surco_core::components::{Fields, Heading, Prose, Section};
use surco_core::diagram::{Diagram, Direction, Edge, Flowchart, Node as DiagramNode};
use surco_core::{Doc, Line, Mark, Tone};
use yunta_domain::check::{check_workflow, CheckContext};
use yunta_domain::config::Config;
use yunta_domain::edit::{apply_edit, EditError, WorkflowEdit};
use yunta_domain::workflow::{parse_workflow, NodeKind, Workflow};
use yunta_protocol::methods::{WorkflowSaveParams, WorkflowSaveResult};
use yunta_protocol::views::{ExpectedRevision, WorkflowPlace, WorkflowSourceView};

/// Interactive state for the visual and keyboard workflow editor screen.
#[derive(Debug, Clone)]
pub struct WorkflowEditorState {
    pub workflow_name: String,
    pub source: String,
    pub revision: String,
    pub save_place: WorkflowPlace,
    pub selected_node: usize,
    pub node_ids: Vec<String>,
    pub node_kinds: Vec<(String, String)>,
    pub edges: Vec<(String, String, String)>,
    pub diagnostics: Vec<String>,
    pub dirty: bool,
    pub conflict_notice: Option<String>,
    pub draft_pr_revision: Option<String>,
}

impl WorkflowEditorState {
    /// Opens an existing [`WorkflowSourceView`] in the editor and runs initial static checks.
    #[must_use]
    pub fn open(view: WorkflowSourceView) -> Self {
        let mut state = Self {
            workflow_name: view.name,
            source: view.source,
            revision: view.revision,
            save_place: view.place,
            selected_node: 0,
            node_ids: Vec::new(),
            node_kinds: Vec::new(),
            edges: Vec::new(),
            diagnostics: Vec::new(),
            dirty: false,
            conflict_notice: None,
            draft_pr_revision: None,
        };
        state.reparse_and_check();
        state
    }

    /// Opens raw workflow YAML text (for seeded stories, tests, and local scratch editing).
    #[must_use]
    pub fn from_source(name: impl Into<String>, source: impl Into<String>) -> Self {
        Self::open(WorkflowSourceView {
            name: name.into(),
            place: WorkflowPlace::Project,
            source: source.into(),
            revision: "initial".to_string(),
            inputs: Vec::new(),
            gates: Default::default(),
        })
    }

    /// Applies one structural [`WorkflowEdit`] to the YAML source, preserving untouched
    /// comments and formatting, then re-parses and re-runs `check_workflow`.
    pub fn apply(&mut self, edit: &WorkflowEdit) -> Result<(), EditError> {
        let updated = apply_edit(&self.source, edit)?;
        self.source = updated;
        self.dirty = true;
        self.conflict_notice = None;
        self.reparse_and_check();
        Ok(())
    }

    /// Cycles the target save place across `Project` -> `Person` -> `OtherProject`.
    pub fn cycle_save_place(&mut self) {
        self.save_place = match &self.save_place {
            WorkflowPlace::Project => WorkflowPlace::Person,
            WorkflowPlace::Person => WorkflowPlace::OtherProject {
                project: "shared".to_string(),
            },
            WorkflowPlace::OtherProject { .. } => WorkflowPlace::Project,
        };
    }

    /// Moves selection to the next node on the canvas.
    pub fn select_next_node(&mut self) {
        if !self.node_ids.is_empty() {
            self.selected_node = (self.selected_node + 1) % self.node_ids.len();
        }
    }

    /// Moves selection to the previous node on the canvas.
    pub fn select_prev_node(&mut self) {
        if !self.node_ids.is_empty() {
            self.selected_node = if self.selected_node == 0 {
                self.node_ids.len() - 1
            } else {
                self.selected_node - 1
            };
        }
    }

    /// Returns the currently selected node id, if any.
    #[must_use]
    pub fn selected_node_id(&self) -> Option<&str> {
        self.node_ids.get(self.selected_node).map(String::as_str)
    }

    /// Builds [`WorkflowSaveParams`] for compare-and-swap saving (`workflow.save`).
    #[must_use]
    pub fn save_params(&self, overwrite: bool) -> WorkflowSaveParams {
        let expected = if overwrite || self.revision.is_empty() || self.revision == "initial" {
            ExpectedRevision::Absent
        } else {
            ExpectedRevision::Revision {
                sha256: self.revision.clone(),
            }
        };
        WorkflowSaveParams {
            name: self.workflow_name.clone(),
            place: self.save_place.clone(),
            source: self.source.clone(),
            expected,
        }
    }

    /// Records a successful `workflow.save` result, carrying forward draft PR revision ids.
    pub fn record_saved(&mut self, res: &WorkflowSaveResult) {
        self.revision = res.revision.clone();
        self.dirty = false;
        self.conflict_notice = None;
        if res.revision.starts_with("draft-pr#") {
            self.draft_pr_revision = Some(res.revision.clone());
        }
    }

    /// Records a save conflict while preserving the user's edited YAML text intact.
    pub fn record_conflict(&mut self, message: String) {
        self.conflict_notice = Some(message);
    }

    /// Re-parses the YAML text and updates graph nodes, edges, and check diagnostics.
    pub fn reparse_and_check(&mut self) {
        self.node_ids.clear();
        self.node_kinds.clear();
        self.edges.clear();
        self.diagnostics.clear();

        match parse_workflow(&self.source) {
            Ok(wf) => {
                collect_graph(
                    &wf,
                    &mut self.node_ids,
                    &mut self.node_kinds,
                    &mut self.edges,
                );
                if self.selected_node >= self.node_ids.len() && !self.node_ids.is_empty() {
                    self.selected_node = self.node_ids.len() - 1;
                }
                let cfg = Config::default();
                if let Err(errs) = check_workflow(wf, &cfg, &CheckContext::default()) {
                    for e in errs {
                        // Filter out config-only unknown runner/command hints when no daemon config is loaded locally.
                        if e.rule != yunta_domain::check::CheckRule::KnownNames {
                            self.diagnostics.push(e.message);
                        }
                    }
                }
            }
            Err(err) => {
                self.diagnostics.push(err.to_string());
            }
        }
    }

    /// Builds a deterministic Surco [`Flowchart`] identical across native and `wasm32` targets.
    #[must_use]
    pub fn build_flowchart(&self) -> Flowchart {
        let mut chart = Flowchart::new(Direction::Right);
        for (idx, (id, kind)) in self.node_kinds.iter().enumerate() {
            let mark = if idx == self.selected_node {
                Mark::Running
            } else if self.diagnostics.iter().any(|d| d.contains(id.as_str())) {
                Mark::Caution
            } else {
                Mark::Done
            };
            let label = format!("{id} ({kind})");
            chart = chart.with_node(DiagramNode::new(id, label).with_mark(mark));
        }
        for (from, to, label) in &self.edges {
            if let (Some(fi), Some(ti)) = (
                self.node_ids.iter().position(|n| n == from),
                self.node_ids.iter().position(|n| n == to),
            ) {
                let mut edge = Edge::new(fi, ti);
                if !label.is_empty() {
                    edge = edge.with_label(label.clone());
                }
                chart = chart.with_edge(edge);
            }
        }
        chart
    }

    /// Renders the workflow editor as a Surco [`Doc`] combining the canvas flowchart,
    /// selected node fields, live check status, and save place controls.
    #[must_use]
    pub fn render_doc(&self) -> Doc {
        let place_label = match &self.save_place {
            WorkflowPlace::Project => "project (.yunta/workflows/)".to_string(),
            WorkflowPlace::Person => "person (~/.yunta/workflows/)".to_string(),
            WorkflowPlace::OtherProject { project } => format!("project `{project}`"),
        };
        let selected_label = self
            .node_kinds
            .get(self.selected_node)
            .map(|(id, kind)| format!("{id} ({kind})"))
            .unwrap_or_else(|| "none".to_string());

        let mut fields = Fields::new()
            .push_if("workflow", self.workflow_name.clone())
            .push_if("save place", place_label)
            .push_if("selected node", selected_label)
            .push_if("nodes", self.node_ids.len().to_string())
            .push_if(
                "status",
                if self.dirty {
                    "unsaved changes"
                } else {
                    "saved"
                },
            );
        if let Some(pr) = &self.draft_pr_revision {
            fields = fields.push_if("draft PR", pr.clone());
        }

        let mut doc = Doc::new()
            .with(Heading::new(format!(
                "Workflow editor: {}",
                self.workflow_name
            )))
            .with(fields)
            .with(
                Section::new(Line::new().push(Tone::Strong, "Canvas"))
                    .with(Diagram::from(self.build_flowchart())),
            );

        if let Some(conflict) = &self.conflict_notice {
            doc = doc.with(Prose::new(format!(
                "Save conflict (your text is preserved): {conflict}"
            )));
        }

        if self.diagnostics.is_empty() {
            doc = doc.with(Prose::new("Static check: clean."));
        } else {
            doc = doc.with(Prose::new(format!(
                "Static check ({} issues): {}",
                self.diagnostics.len(),
                self.diagnostics.join(" | ")
            )));
        }
        doc
    }
}

fn collect_graph(
    wf: &Workflow,
    node_ids: &mut Vec<String>,
    node_kinds: &mut Vec<(String, String)>,
    edges: &mut Vec<(String, String, String)>,
) {
    for (id, node) in &wf.nodes {
        let id_str = id.as_str().to_string();
        let kind_str = match &node.kind {
            NodeKind::Agent(_) => "agent",
            NodeKind::Command(_) => "command",
            NodeKind::Gate(_) => "gate",
            NodeKind::Tasks(_) => "tasks",
            NodeKind::PullRequest(_) => "pull_request",
            NodeKind::Call(_) => "call",
        };
        node_ids.push(id_str.clone());
        node_kinds.push((id_str, kind_str.to_string()));
    }
    for (id, node) in &wf.nodes {
        let target = id.as_str().to_string();
        for dep in &node.common.after {
            edges.push((
                dep.1.as_str().to_string(),
                target.clone(),
                "after".to_string(),
            ));
        }
        if let NodeKind::Gate(gate) = &node.kind {
            for opt in &gate.options {
                if let Some((_, route_id)) = &opt.to {
                    edges.push((
                        target.clone(),
                        route_id.as_str().to_string(),
                        opt.id.as_str().to_string(),
                    ));
                }
            }
        }
    }
}
