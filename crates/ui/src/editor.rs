//! Host-independent visual and keyboard workflow editor state.
//!
//! Operates directly over the workflow YAML text through
//! [`yunta_domain::edit::apply_edit`] (supporting all 12 [`WorkflowEdit`]
//! operations), re-parsing and running [`yunta_domain::check::check_workflow`]
//! on every edit so the interactive [`surco_core::canvas::Canvas`], node
//! inspector controls, and live YAML pane stay synchronized identically across
//! TUI, Web, and Desktop.

use surco_core::canvas::{Canvas, CanvasAsk, CanvasInput};
use surco_core::components::{Fields, Heading, Prose, Section, Split};
use surco_core::diagram::{
    Chosen, Direction, Edge, EdgeKind, EdgeRole, Flowchart, Group, Lane, Node as DiagramNode, Shape,
};
use surco_core::{Doc, Line, Mark, Stroke, Tone};
use yunta_domain::check::{check_workflow, CheckContext};
use yunta_domain::config::Config;
use yunta_domain::edit::{apply_edit, EditError, WorkflowEdit};
use yunta_domain::workflow::{parse_workflow, FailureRoute, NodeKind, ReadKind, Workflow};
use yunta_protocol::methods::{WorkflowSaveParams, WorkflowSaveResult};
use yunta_protocol::views::{
    ExpectedRevision, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};

use crate::controls::{ActionBar, ActionButton, NamedField, NamedSelect, NamedTextArea};

/// Default split share allocated to the interactive canvas pane beside the inspector and YAML.
const EDITOR_CANVAS_SHARE: f32 = 0.56;

/// Terminal/container width in character columns below which editor panes stack vertically.
const EDITOR_SPLIT_COLLAPSE_CH: u16 = 120;

/// Visible row height of the synchronized workflow YAML editor text area.
const EDITOR_YAML_ROWS: usize = 12;

/// Semantic origin of one graph edge rendered on the workflow canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEdgeKind {
    After,
    GateRoute { option_id: String },
    FailureRoute { failure_key: String },
    ContextRead,
}

/// One typed graph edge kept in sync with the Surco [`Canvas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorEdge {
    pub id: String,
    pub from: String,
    pub to: String,
    pub label: String,
    pub kind: EditorEdgeKind,
}

/// Interactive state for the visual and keyboard workflow editor screen.
#[derive(Debug, Clone)]
pub struct WorkflowEditorState {
    pub workflow_name: String,
    pub source: String,
    pub revision: String,
    pub origin_place: Option<WorkflowPlace>,
    pub save_place: WorkflowPlace,
    pub available_workflows: Vec<String>,
    pub available_projects: Vec<String>,
    pub selected_node: usize,
    pub node_ids: Vec<String>,
    pub node_kinds: Vec<(String, String)>,
    pub standby_nodes: Vec<String>,
    pub node_gate_options: Vec<(String, Vec<String>)>,
    pub edges: Vec<(String, String, String)>,
    pub rich_edges: Vec<EditorEdge>,
    pub diagnostics: Vec<String>,
    pub node_faults: Vec<(String, String)>,
    pub canvas: Canvas,
    pub new_node_kind: String,
    pub rename_draft: String,
    pub key_name_draft: String,
    pub key_value_draft: String,
    pub option_id_draft: String,
    pub option_label_draft: String,
    pub failure_key_draft: String,
    pub route_target_draft: String,
    pub dirty: bool,
    pub conflict_notice: Option<String>,
    pub conflict_found_revision: Option<String>,
    pub draft_pr_revision: Option<String>,
}

impl WorkflowEditorState {
    /// Opens an existing [`WorkflowSourceView`] in the editor and runs initial static checks.
    #[must_use]
    pub fn open(view: WorkflowSourceView) -> Self {
        let origin_place = if view.revision.is_empty() || view.revision == "initial" {
            None
        } else {
            Some(view.place.clone())
        };
        let mut state = Self {
            workflow_name: view.name,
            source: view.source,
            revision: view.revision,
            origin_place,
            save_place: view.place,
            available_workflows: Vec::new(),
            available_projects: Vec::new(),
            selected_node: 0,
            node_ids: Vec::new(),
            node_kinds: Vec::new(),
            standby_nodes: Vec::new(),
            node_gate_options: Vec::new(),
            edges: Vec::new(),
            rich_edges: Vec::new(),
            diagnostics: Vec::new(),
            node_faults: Vec::new(),
            canvas: Canvas::new(Flowchart::new(Direction::Right)),
            new_node_kind: "command".to_string(),
            rename_draft: String::new(),
            key_name_draft: "description".to_string(),
            key_value_draft: String::new(),
            option_id_draft: "revise".to_string(),
            option_label_draft: "Request changes".to_string(),
            failure_key_draft: "failed".to_string(),
            route_target_draft: String::new(),
            dirty: false,
            conflict_notice: None,
            conflict_found_revision: None,
            draft_pr_revision: None,
        };
        state.reparse_and_check();
        state.sync_drafts_for_selection();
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

    /// Updates the discovered workflows list (`workflow.list`) used by the workflow picker.
    pub fn set_available_workflows(&mut self, workflows: &[WorkflowSummaryView]) {
        self.available_workflows = workflows.iter().map(|w| w.name.clone()).collect();
    }

    /// Updates the registered projects list (`project.list`) used by the `OtherProject` save selector.
    pub fn set_available_projects(&mut self, raw_entries: &[String]) {
        self.available_projects = raw_entries
            .iter()
            .filter_map(|entry| {
                let name = entry.split('=').next()?.trim();
                (!name.is_empty() && name != "default").then(|| name.to_string())
            })
            .collect();
    }

    /// Applies one structural [`WorkflowEdit`] to the YAML source, preserving untouched
    /// comments and formatting, then re-parses and re-runs `check_workflow`.
    pub fn apply(&mut self, edit: &WorkflowEdit) -> Result<(), EditError> {
        let updated = apply_edit(&self.source, edit)?;
        self.source = updated;
        self.dirty = true;
        self.conflict_notice = None;
        self.reparse_and_check();
        self.sync_drafts_for_selection();
        Ok(())
    }

    /// Replaces the raw YAML source directly from the live YAML pane and updates
    /// the synchronized canvas and static check diagnostics.
    pub fn set_raw_source(&mut self, new_source: String) {
        if self.source == new_source {
            return;
        }
        self.source = new_source;
        self.dirty = true;
        self.conflict_notice = None;
        self.reparse_and_check();
    }

    /// Handles a pointer or keyboard [`CanvasInput`] against the embedded Surco [`Canvas`],
    /// executing structural YAML edits for connect, remove, and add-after asks.
    pub fn handle_canvas_input(&mut self, input: CanvasInput) -> Result<Option<String>, EditError> {
        let Some(ask) = self.canvas.take(input) else {
            return Ok(None);
        };
        match ask {
            CanvasAsk::Chose(Some(Chosen::Node(id))) | CanvasAsk::Open(Chosen::Node(id)) => {
                if let Some(pos) = self.node_ids.iter().position(|n| n == &id) {
                    self.selected_node = pos;
                    self.sync_drafts_for_selection();
                }
                Ok(None)
            }
            CanvasAsk::Chose(_) | CanvasAsk::Open(_) => Ok(None),
            CanvasAsk::Connect { from, to } => {
                if from == to {
                    return Ok(Some("Cannot connect a node to itself.".into()));
                }
                self.apply(&WorkflowEdit::Connect {
                    from: from.clone(),
                    to: to.clone(),
                })?;
                Ok(Some(format!("Connected `{from}` -> `{to}`.")))
            }
            CanvasAsk::Remove(Chosen::Node(id)) => {
                self.apply(&WorkflowEdit::RemoveNode { id: id.clone() })?;
                Ok(Some(format!("Removed node `{id}`.")))
            }
            CanvasAsk::Remove(Chosen::Edge(edge_id)) => {
                let Some(edge) = self.rich_edges.iter().find(|e| e.id == edge_id).cloned() else {
                    return Ok(None);
                };
                match edge.kind {
                    EditorEdgeKind::After => {
                        self.apply(&WorkflowEdit::Disconnect {
                            from: edge.from.clone(),
                            to: edge.to.clone(),
                        })?;
                        Ok(Some(format!(
                            "Disconnected `{}` -> `{}`.",
                            edge.from, edge.to
                        )))
                    }
                    EditorEdgeKind::GateRoute { option_id } => {
                        self.apply(&WorkflowEdit::RemoveRoute {
                            node: edge.from.clone(),
                            option_or_failure: option_id.clone(),
                        })?;
                        Ok(Some(format!(
                            "Removed gate route `{}` on `{}`.",
                            option_id, edge.from
                        )))
                    }
                    EditorEdgeKind::FailureRoute { failure_key } => {
                        self.apply(&WorkflowEdit::RemoveRoute {
                            node: edge.from.clone(),
                            option_or_failure: failure_key.clone(),
                        })?;
                        Ok(Some(format!(
                            "Removed failure route `{}` on `{}`.",
                            failure_key, edge.from
                        )))
                    }
                    EditorEdgeKind::ContextRead => Ok(Some(
                        "Context read edges follow node `context:` declarations.".into(),
                    )),
                }
            }
            CanvasAsk::Remove(Chosen::Group(_)) => Ok(None),
            CanvasAsk::AddAfter(after_id) => {
                let new_id = self.next_unique_node_id();
                let detail = default_detail_for_kind(&self.new_node_kind).to_string();
                self.apply(&WorkflowEdit::AddNode {
                    id: new_id.clone(),
                    kind: self.new_node_kind.clone(),
                    detail,
                })?;
                if let Some(from) = after_id {
                    self.apply(&WorkflowEdit::Connect {
                        from,
                        to: new_id.clone(),
                    })?;
                }
                Ok(Some(format!("Added node `{new_id}`.")))
            }
        }
    }

    /// Generates a unique node id not yet present in `node_ids`.
    #[must_use]
    pub fn next_unique_node_id(&self) -> String {
        let mut num = self.node_ids.len() + 1;
        loop {
            let candidate = format!("step-{num}");
            if !self.node_ids.iter().any(|existing| existing == &candidate) {
                return candidate;
            }
            num += 1;
        }
    }

    /// Cycles the target save place across `Project` -> `Person` -> each registered `OtherProject`.
    pub fn cycle_save_place(&mut self) {
        self.save_place = match &self.save_place {
            WorkflowPlace::Project => WorkflowPlace::Person,
            WorkflowPlace::Person => {
                if let Some(first) = self.available_projects.first() {
                    WorkflowPlace::OtherProject {
                        project: first.clone(),
                    }
                } else {
                    WorkflowPlace::OtherProject {
                        project: "shared".to_string(),
                    }
                }
            }
            WorkflowPlace::OtherProject { project } => {
                if let Some(pos) = self.available_projects.iter().position(|p| p == project) {
                    if let Some(next_proj) = self.available_projects.get(pos + 1) {
                        WorkflowPlace::OtherProject {
                            project: next_proj.clone(),
                        }
                    } else {
                        WorkflowPlace::Project
                    }
                } else {
                    WorkflowPlace::Project
                }
            }
        };
    }

    /// Selects a save place directly from a dropdown option value (`project`, `person`, or `other:<name>`).
    pub fn select_save_place_value(&mut self, value: &str) {
        self.save_place = if value == "project" {
            WorkflowPlace::Project
        } else if value == "person" {
            WorkflowPlace::Person
        } else if let Some(project) = value.strip_prefix("other:") {
            WorkflowPlace::OtherProject {
                project: project.to_string(),
            }
        } else {
            WorkflowPlace::Project
        };
    }

    /// Returns the encoded dropdown value for the active `save_place`.
    #[must_use]
    pub fn save_place_value(&self) -> String {
        match &self.save_place {
            WorkflowPlace::Project => "project".to_string(),
            WorkflowPlace::Person => "person".to_string(),
            WorkflowPlace::OtherProject { project } => format!("other:{project}"),
        }
    }

    /// Moves selection to the next node on the canvas.
    pub fn select_next_node(&mut self) {
        if !self.node_ids.is_empty() {
            self.selected_node = (self.selected_node + 1) % self.node_ids.len();
            self.sync_drafts_for_selection();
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
            self.sync_drafts_for_selection();
        }
    }

    /// Returns the currently selected node id, if any.
    #[must_use]
    pub fn selected_node_id(&self) -> Option<&str> {
        self.node_ids.get(self.selected_node).map(String::as_str)
    }

    /// Returns the kind string (`agent`, `command`, `gate`, etc.) of the currently selected node.
    #[must_use]
    pub fn selected_node_kind(&self) -> Option<&str> {
        self.node_kinds
            .get(self.selected_node)
            .map(|(_, k)| k.as_str())
    }

    /// Returns the option ids of the selected node when it is a `gate`.
    #[must_use]
    pub fn selected_gate_option_ids(&self) -> &[String] {
        let Some(id) = self.selected_node_id() else {
            return &[];
        };
        self.node_gate_options
            .iter()
            .find(|(nid, _)| nid == id)
            .map(|(_, opts)| opts.as_slice())
            .unwrap_or(&[])
    }

    /// Synchronizes inspector draft inputs when the selected node changes.
    pub fn sync_drafts_for_selection(&mut self) {
        if let Some(id) = self.selected_node_id().map(str::to_string) {
            self.rename_draft = id.clone();
            if self.route_target_draft.is_empty() || self.route_target_draft == id {
                if let Some(other) = self.node_ids.iter().find(|n| n.as_str() != id) {
                    self.route_target_draft = other.clone();
                }
            }
        }
    }

    /// Builds [`WorkflowSaveParams`] for compare-and-swap saving (`workflow.save`).
    ///
    /// Saving to a different place than `origin_place` always expects `Absent`.
    /// Passing `overwrite = true` after a conflict sends the `found` revision returned by
    /// the server so the overwrite succeeds under compare-and-swap.
    #[must_use]
    pub fn save_params(&self, overwrite: bool) -> WorkflowSaveParams {
        let expected = if overwrite {
            match &self.conflict_found_revision {
                Some(found) => ExpectedRevision::Revision {
                    sha256: found.clone(),
                },
                None => ExpectedRevision::Absent,
            }
        } else if self.origin_place.as_ref() != Some(&self.save_place)
            || self.revision.is_empty()
            || self.revision == "initial"
        {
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

    /// Records a successful `workflow.save` result, carrying forward draft PR revision ids
    /// and updating `origin_place` to match the saved target place.
    pub fn record_saved(&mut self, res: &WorkflowSaveResult) {
        self.revision = res.revision.clone();
        self.origin_place = Some(res.place.clone());
        self.save_place = res.place.clone();
        self.dirty = false;
        self.conflict_notice = None;
        self.conflict_found_revision = None;
        if res.revision.starts_with("draft-pr#") {
            self.draft_pr_revision = Some(res.revision.clone());
        }
    }

    /// Records a save conflict and any `found` revision returned by the daemon while
    /// preserving the user's edited YAML text intact.
    pub fn record_conflict(&mut self, message: String, found_revision: Option<String>) {
        self.conflict_notice = Some(message);
        self.conflict_found_revision = found_revision;
    }

    /// Re-parses the YAML text and updates graph nodes, all 4 edge kinds, standby lanes,
    /// check diagnostics, and the embedded Surco [`Canvas`] in place without losing
    /// selection or active connect state.
    pub fn reparse_and_check(&mut self) {
        self.node_ids.clear();
        self.node_kinds.clear();
        self.standby_nodes.clear();
        self.node_gate_options.clear();
        self.edges.clear();
        self.rich_edges.clear();
        self.diagnostics.clear();
        self.node_faults.clear();

        match parse_workflow(&self.source) {
            Ok(wf) => {
                collect_graph(
                    &wf,
                    &mut self.node_ids,
                    &mut self.node_kinds,
                    &mut self.standby_nodes,
                    &mut self.node_gate_options,
                    &mut self.edges,
                    &mut self.rich_edges,
                );
                if self.selected_node >= self.node_ids.len() && !self.node_ids.is_empty() {
                    self.selected_node = self.node_ids.len() - 1;
                }
                let cfg = Config::default();
                if let Err(errs) = check_workflow(wf, &cfg, &CheckContext::default()) {
                    for e in errs {
                        // Filter out config-only unknown runner/command hints when no daemon config is loaded locally.
                        if e.rule != yunta_domain::check::CheckRule::KnownNames {
                            let msg = e.message;
                            for nid in &self.node_ids {
                                if msg.contains(nid.as_str()) {
                                    self.node_faults.push((nid.clone(), msg.clone()));
                                }
                            }
                            self.diagnostics.push(msg);
                        }
                    }
                }
            }
            Err(err) => {
                self.diagnostics.push(err.to_string());
            }
        }

        let chart = self.build_flowchart();
        let faults: Vec<(Chosen, String)> = self
            .node_faults
            .iter()
            .map(|(nid, msg)| (Chosen::Node(nid.clone()), msg.clone()))
            .collect();
        let mut canvas = std::mem::replace(
            &mut self.canvas,
            Canvas::new(Flowchart::new(Direction::Right)),
        );
        canvas.set_chart(chart);
        self.canvas = canvas.marked(faults);
    }

    /// Builds a deterministic Surco [`Flowchart`] identical across native and `wasm32` targets,
    /// rendering all 4 edge kinds (`Arrow`, `Open`, `Thick`, `Dotted`), standby secondary lane,
    /// and kind-specific node shapes.
    #[must_use]
    pub fn build_flowchart(&self) -> Flowchart {
        let mut chart = Flowchart::new(Direction::Right);
        for (idx, (id, kind)) in self.node_kinds.iter().enumerate() {
            let mark = if idx == self.selected_node {
                Mark::Running
            } else if self.node_faults.iter().any(|(nid, _)| nid == id) {
                Mark::Caution
            } else {
                Mark::Done
            };
            let shape = match kind.as_str() {
                "gate" => Shape::Decision,
                "agent" | "tasks" => Shape::Round,
                _ => Shape::Box,
            };
            let label = format!("{id} ({kind})");
            chart = chart.with_node(
                DiagramNode::new(id, label)
                    .with_shape(shape)
                    .with_mark(mark),
            );
        }
        let standby_indices: Vec<usize> = self
            .node_ids
            .iter()
            .enumerate()
            .filter_map(|(i, id)| self.standby_nodes.iter().any(|s| s == id).then_some(i))
            .collect();
        if !standby_indices.is_empty() {
            let group_idx = chart.add_node(DiagramNode::new("__standby__", "Standby"));
            chart = chart.with_group(
                Group::named("__standby__", "Standby", group_idx, standby_indices)
                    .with_lane(Lane::Secondary),
            );
        }
        for e in &self.rich_edges {
            if let (Some(fi), Some(ti)) = (
                self.node_ids.iter().position(|n| n == &e.from),
                self.node_ids.iter().position(|n| n == &e.to),
            ) {
                let (ekind, role) = match e.kind {
                    EditorEdgeKind::ContextRead => (EdgeKind::Arrow, EdgeRole::Forward),
                    EditorEdgeKind::After => (EdgeKind::Open, EdgeRole::Forward),
                    EditorEdgeKind::GateRoute { .. } => (
                        EdgeKind::Thick,
                        if ti <= fi {
                            EdgeRole::LoopBack
                        } else {
                            EdgeRole::Branch
                        },
                    ),
                    EditorEdgeKind::FailureRoute { .. } => (EdgeKind::Dotted, EdgeRole::SideLane),
                };
                let mut edge = Edge::new(fi, ti);
                edge.id = e.id.clone();
                edge.kind = ekind;
                edge.role = role;
                if !e.label.is_empty() {
                    edge = edge.with_label(e.label.clone());
                }
                chart = chart.with_edge(edge);
            }
        }
        chart
    }

    /// Renders the workflow editor as a Surco [`Doc`] combining the interactive [`Canvas`],
    /// all 12 structural edit inspector controls, save-place selector, conflict banner, and
    /// synchronized editable YAML pane.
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

        let mut place_options = vec![
            (
                "project".to_string(),
                "This project (.yunta/workflows/)".to_string(),
            ),
            (
                "person".to_string(),
                "Personal layer (~/.yunta/workflows/)".to_string(),
            ),
        ];
        for proj in &self.available_projects {
            place_options.push((format!("other:{proj}"), format!("Project `{proj}`")));
        }
        if let WorkflowPlace::OtherProject { project } = &self.save_place {
            let val = format!("other:{project}");
            if !place_options.iter().any(|(v, _)| v == &val) {
                place_options.push((val, format!("Project `{project}`")));
            }
        }

        let mut save_actions = vec![
            ActionButton::new("editor-save", "Save workflow", Stroke::Char('w')).primary(true),
            ActionButton::new("editor-add-node", "Add node", Stroke::Char('a')),
            ActionButton::new("editor-remove-node", "Remove node", Stroke::Char('x')),
            ActionButton::new("editor-connect", "Connect", Stroke::Char('c')),
            ActionButton::new("editor-disconnect", "Disconnect", Stroke::Char('d')),
        ];
        if self.conflict_notice.is_some() {
            save_actions.push(ActionButton::new(
                "editor-force-save",
                "Save over conflict",
                Stroke::Char('W'),
            ));
        }

        let mut wf_options: Vec<(String, String)> = self
            .available_workflows
            .iter()
            .map(|name| (name.clone(), name.clone()))
            .collect();
        if !wf_options.iter().any(|(v, _)| v == &self.workflow_name) {
            wf_options.insert(0, (self.workflow_name.clone(), self.workflow_name.clone()));
        }

        let mut canvas_pane = Doc::new()
            .with(Heading::new(format!(
                "Workflow editor: {}",
                self.workflow_name
            )))
            .with(fields)
            .with(ActionBar::new(save_actions))
            .with(NamedSelect::new(
                "editor-workflow",
                "Workflow",
                self.workflow_name.clone(),
                wf_options,
            ))
            .with(NamedSelect::new(
                "editor-place",
                "Save place",
                self.save_place_value(),
                place_options,
            ))
            .with(NamedSelect::new(
                "editor-node-kind",
                "New node kind",
                self.new_node_kind.clone(),
                [
                    ("agent", "agent"),
                    ("command", "command"),
                    ("gate", "gate"),
                    ("tasks", "tasks"),
                    ("pull_request", "pull_request"),
                    ("call", "call"),
                ],
            ))
            .with(Section::new(Line::new().push(Tone::Strong, "Canvas")).with(self.canvas.clone()));

        if let Some(conflict) = &self.conflict_notice {
            canvas_pane = canvas_pane.with(Prose::new(format!(
                "Save conflict (your text is preserved): {conflict}"
            )));
        }

        if self.diagnostics.is_empty() {
            canvas_pane = canvas_pane.with(Prose::new("Static check: clean."));
        } else {
            canvas_pane = canvas_pane.with(Prose::new(format!(
                "Static check ({} issues): {}",
                self.diagnostics.len(),
                self.diagnostics.join(" | ")
            )));
        }

        let mut inspector_pane = Doc::new().with(
            Section::new(Line::new().push(Tone::Strong, "Node Inspector"))
                .with(NamedField::new(
                    "editor-rename-input",
                    "Rename node",
                    self.rename_draft.clone(),
                    "new-node-id",
                ))
                .with(ActionBar::new([ActionButton::new(
                    "editor-rename-apply",
                    "Apply rename",
                    Stroke::Char('R'),
                )]))
                .with(NamedField::new(
                    "editor-key-name",
                    "Key",
                    self.key_name_draft.clone(),
                    "description",
                ))
                .with(NamedField::new(
                    "editor-key-value",
                    "Value",
                    self.key_value_draft.clone(),
                    "value",
                ))
                .with(ActionBar::new([
                    ActionButton::new("editor-set-key", "Set key", Stroke::Char('k')),
                    ActionButton::new("editor-remove-key", "Remove key", Stroke::Char('K')),
                ])),
        );

        if self.selected_node_kind() == Some("gate") {
            let opt_summary = if self.selected_gate_option_ids().is_empty() {
                "none".to_string()
            } else {
                self.selected_gate_option_ids().join(", ")
            };
            inspector_pane = inspector_pane.with(
                Section::new(Line::new().push(Tone::Strong, "Gate Options & Routes"))
                    .with(Fields::new().push_if("options", opt_summary))
                    .with(NamedField::new(
                        "editor-opt-id",
                        "Option id",
                        self.option_id_draft.clone(),
                        "revise",
                    ))
                    .with(NamedField::new(
                        "editor-opt-label",
                        "Option label",
                        self.option_label_draft.clone(),
                        "Request changes",
                    ))
                    .with(NamedField::new(
                        "editor-route-target",
                        "Route target",
                        self.route_target_draft.clone(),
                        "target-node",
                    ))
                    .with(ActionBar::new([
                        ActionButton::new("editor-add-option", "Add option", Stroke::Char('o')),
                        ActionButton::new(
                            "editor-remove-option",
                            "Remove option",
                            Stroke::Char('O'),
                        ),
                        ActionButton::new(
                            "editor-move-option",
                            "Move option first",
                            Stroke::Char('m'),
                        ),
                        ActionButton::new("editor-set-route", "Set route", Stroke::Char('t')),
                        ActionButton::new("editor-remove-route", "Remove route", Stroke::Char('T')),
                    ])),
            );
        } else {
            inspector_pane = inspector_pane.with(
                Section::new(Line::new().push(Tone::Strong, "Failure Route"))
                    .with(NamedField::new(
                        "editor-failure-key",
                        "Failure key",
                        self.failure_key_draft.clone(),
                        "failed | criteria | flaky | *",
                    ))
                    .with(NamedField::new(
                        "editor-route-target",
                        "Failure route target",
                        self.route_target_draft.clone(),
                        "target-node",
                    ))
                    .with(ActionBar::new([
                        ActionButton::new("editor-set-route", "Set route", Stroke::Char('t')),
                        ActionButton::new("editor-remove-route", "Remove route", Stroke::Char('T')),
                    ])),
            );
        }

        inspector_pane = inspector_pane.with(
            Section::new(Line::new().push(Tone::Strong, "YAML Source")).with(NamedTextArea::new(
                "editor-yaml",
                "Workflow YAML",
                self.source.clone(),
                "version: 1",
                EDITOR_YAML_ROWS,
            )),
        );

        Doc::new().with(
            Split::new(canvas_pane, inspector_pane)
                .share(EDITOR_CANVAS_SHARE)
                .collapse_at(EDITOR_SPLIT_COLLAPSE_CH),
        )
    }
}

/// Returns a sensible initial detail string for newly inserted workflow nodes by kind.
#[must_use]
pub fn default_detail_for_kind(kind: &str) -> &'static str {
    match kind {
        "agent" | "tasks" => "Implement the requested task.",
        "gate" => "Review before continuing.",
        "pull_request" => "Automated delivery pull request",
        "call" => "fragua",
        _ => "test",
    }
}

fn collect_graph(
    wf: &Workflow,
    node_ids: &mut Vec<String>,
    node_kinds: &mut Vec<(String, String)>,
    standby_nodes: &mut Vec<String>,
    node_gate_options: &mut Vec<(String, Vec<String>)>,
    edges: &mut Vec<(String, String, String)>,
    rich_edges: &mut Vec<EditorEdge>,
) {
    let mut seq = 0usize;
    for (id, node) in &wf.nodes {
        let id_str = id.as_str().to_string();
        let kind_str = match &node.kind {
            NodeKind::Agent(_) => "agent",
            NodeKind::Command(_) => "command",
            NodeKind::Gate(g) => {
                let opts = g
                    .options
                    .iter()
                    .map(|o| o.id.as_str().to_string())
                    .collect();
                node_gate_options.push((id_str.clone(), opts));
                "gate"
            }
            NodeKind::Tasks(_) => "tasks",
            NodeKind::PullRequest(_) => "pull_request",
            NodeKind::Call(_) => "call",
        };
        if node.common.standby {
            standby_nodes.push(id_str.clone());
        }
        node_ids.push(id_str.clone());
        node_kinds.push((id_str, kind_str.to_string()));
    }
    for (id, node) in &wf.nodes {
        let target = id.as_str().to_string();
        for dep in &node.common.after {
            let from = dep.1.as_str().to_string();
            edges.push((from.clone(), target.clone(), "after".to_string()));
            rich_edges.push(EditorEdge {
                id: format!("after:{from}->{target}#{seq}"),
                from,
                to: target.clone(),
                label: "after".to_string(),
                kind: EditorEdgeKind::After,
            });
            seq += 1;
        }
        if let NodeKind::Gate(gate) = &node.kind {
            for opt in &gate.options {
                if let Some((_, route_id)) = &opt.to {
                    let to = route_id.as_str().to_string();
                    let label = opt.id.as_str().to_string();
                    edges.push((target.clone(), to.clone(), label.clone()));
                    rich_edges.push(EditorEdge {
                        id: format!("gate:{target}:{label}->{to}#{seq}"),
                        from: target.clone(),
                        to,
                        label: label.clone(),
                        kind: EditorEdgeKind::GateRoute { option_id: label },
                    });
                    seq += 1;
                }
            }
        }
        for (fail_key, (_, route)) in &node.common.on_failure {
            if let FailureRoute::To { target: dest, .. } = route {
                let to = dest.as_str().to_string();
                edges.push((target.clone(), to.clone(), fail_key.clone()));
                rich_edges.push(EditorEdge {
                    id: format!("fail:{target}:{fail_key}->{to}#{seq}"),
                    from: target.clone(),
                    to,
                    label: fail_key.clone(),
                    kind: EditorEdgeKind::FailureRoute {
                        failure_key: fail_key.clone(),
                    },
                });
                seq += 1;
            }
        }
        let reads = match &node.kind {
            NodeKind::Agent(a) => Some(a.context.as_slice()),
            NodeKind::Command(c) => Some(c.context.as_slice()),
            NodeKind::Tasks(t) => Some(t.context.as_slice()),
            NodeKind::Gate(g) => Some(g.shows.as_slice()),
            NodeKind::PullRequest(_) | NodeKind::Call(_) => None,
        };
        if let Some(specs) = reads {
            for r in specs {
                if let ReadKind::NodeOutput { node: src, .. } = &r.kind {
                    let from = src.as_str().to_string();
                    if from != target {
                        edges.push((from.clone(), target.clone(), "reads".to_string()));
                        rich_edges.push(EditorEdge {
                            id: format!("read:{from}->{target}#{seq}"),
                            from,
                            to: target.clone(),
                            label: "reads".to_string(),
                            kind: EditorEdgeKind::ContextRead,
                        });
                        seq += 1;
                    }
                }
            }
        }
    }
}
