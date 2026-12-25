//! Native 120fps GPU Workflow DAG Canvas and lossless synced YAML editor.
//!
//! Parses live workflow YAML via `yunta_domain::workflow::parse_workflow` into a
//! wrapped multi-row topological graph (`MAX_CANVAS_COLUMNS = 5`), paints four
//! semantic edge styles (`Arrow`, `Open`, `Thick`, `Dotted`) with GPUI
//! `PathBuilder`, supports zoom-to-cursor and mouse pan, and exposes
//! comment-preserving [`yunta_domain::edit::WorkflowEdit`] operations beside a
//! `tree-sitter-yaml` highlighted editor and CAS `workflow.save` workflow.

mod inspector;
mod runners;

use inspector::{InspectorForm, Target};
use runners::RunnerPicker;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, point, prelude::*, px, App, Bounds, Context, Entity, FocusHandle, Focusable, Hsla,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathBuilder, PinchEvent, Pixels,
    Point, Render, ScrollDelta, ScrollEvent, SharedString, Window,
};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_domain::edit::WorkflowEdit;
use yunta_domain::graph::{workflow_edges, EdgeKind, WorkflowEdge};
use yunta_domain::id::RunnerName;
use yunta_domain::workflow::{
    parse_workflow, FailureRoute, Node, NodeKind, TaskPlanSource, Workflow,
};
use yunta_protocol::views::{ExpectedRevision, WorkflowCheckView, WorkflowPlace};

use crate::actions::{EditRedo, EditUndo};
use crate::connection::DaemonConnection;
use crate::syntax::{highlight_lines_for_language, LanguageId, SyntaxSpan};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{DesktopStore, StatusNotice, CONFIRMATION_ARM_LOCK_MS};

/// Maximum node columns rendered in a single horizontal row before wrapping to a new row.
pub const MAX_CANVAS_COLUMNS: usize = 5;

/// Logical node card width in world canvas coordinates (`188px`).
const NODE_WIDTH_PX: f32 = 188.0;

/// Logical node card height in world canvas coordinates (`74px`).
const NODE_HEIGHT_PX: f32 = 74.0;

/// Minimum rendered card width in logical pixels when zoomed out (`116px`).
const MIN_CARD_WIDTH_PX: f32 = 116.0;

/// Minimum rendered card height in logical pixels when zoomed out (`52px`).
const MIN_CARD_HEIGHT_PX: f32 = 52.0;

/// Horizontal spacing between adjacent node columns in world coordinates (`58px`).
const COL_GAP_PX: f32 = 58.0;

/// Vertical spacing between adjacent node rows in world coordinates (`44px`).
const ROW_GAP_PX: f32 = 44.0;

/// World coordinate margin around the top-left of the laid-out DAG (`28px`).
const CANVAS_PADDING_PX: f32 = 28.0;

/// Pixels scrolled per discrete wheel line detent when panning the workflow canvas (`24px`).
const CANVAS_PAN_LINE_PX: f32 = 24.0;

/// Minimum canvas zoom scale (`40%`).
const MIN_CANVAS_ZOOM: f32 = 0.4;

/// Maximum canvas zoom scale (`220%`).
const MAX_CANVAS_ZOOM: f32 = 2.2;

/// Canvas zoom step per toolbar button press or scroll wheel detent (`12%`).
const CANVAS_ZOOM_STEP: f32 = 0.12;

/// Holds the name of a runner beside the model it runs, on one line.
const INSPECTOR_WIDTH_PX: f32 = 332.0;

/// Height of the bottom synced YAML editor drawer when visible (`228px`).
const YAML_DRAWER_HEIGHT_PX: f32 = 228.0;

/// Top canvas toolbar height in logical pixels (`34px`).
const CANVAS_TOOLBAR_HEIGHT_PX: f32 = 34.0;

/// Arrowhead side length in logical pixels at 1.0x zoom (`8px`).
const ARROWHEAD_SIZE_PX: f32 = 8.0;

/// Maximum lines rendered in the syntax-highlighted YAML preview strip (`400` lines).
const MAX_YAML_PREVIEW_LINES: usize = 400;

/// Minimum pointer travel in logical pixels before a port press becomes a wire drag (`6px`).
const WIRE_DRAG_THRESHOLD_PX: f32 = 6.0;

/// Minimum multiplicative zoom factor accepted from a single pinch gesture event (`0.5x`).
const MIN_PINCH_SCALE_FACTOR: f32 = 0.5;

/// Maximum multiplicative zoom factor accepted from a single pinch gesture event (`2.0x`).
const MAX_PINCH_SCALE_FACTOR: f32 = 2.0;

fn pointer_distance(a: Point<Pixels>, b: Point<Pixels>) -> f32 {
    let dx = f32::from(b.x - a.x);
    let dy = f32::from(b.y - a.y);
    dx.hypot(dy)
}

fn scaled_node_size(zoom: f32) -> (f32, f32) {
    (
        (NODE_WIDTH_PX * zoom).max(MIN_CARD_WIDTH_PX),
        (NODE_HEIGHT_PX * zoom).max(MIN_CARD_HEIGHT_PX),
    )
}

fn source_sig(source: &str) -> (u64, usize) {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    (hasher.finish(), source.len())
}

/// Lightweight per-frame snapshot of editor metadata (avoids cloning undo stacks at 120Hz).
struct CanvasRenderSnapshot {
    name: String,
    place: WorkflowPlace,
    draft_source: String,
    dirty: bool,
    can_undo: bool,
    can_redo: bool,
    check_view: Option<WorkflowCheckView>,
    check_is_server: bool,
    conflict_notice: Option<String>,
    selected_node: Option<String>,
    focus_connections: bool,
    connect_from_node: Option<String>,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    show_yaml_pane: bool,
}

/// Semantic stroke style drawn by GPUI `PathBuilder` between two workflow nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeStyle {
    /// Solid `after` execution dependency edge with filled arrowhead.
    Arrow,
    /// Data output/context read edge with hollow chevron arrowhead and output label.
    Open,
    /// Primary forward gate option route drawn with thick emphasis stroke.
    Thick,
    /// Failure route (`on_failure`) or bounded loop-back gate route drawn dashed.
    Dotted,
}

/// Positioned workflow node produced by [`build_workflow_graph`].
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasNode {
    pub id: String,
    pub kind_label: &'static str,
    pub detail: String,
    pub after: Vec<String>,
    pub outputs: Vec<String>,
    pub options: Vec<CanvasGateOption>,
    pub properties: Vec<(String, Option<String>)>,
    /// The runner it names, when it names one alone.
    pub runner: Option<RunnerName>,
    /// The runners it names as reviewers.
    pub runners: Vec<RunnerName>,
    pub failure_routes: Vec<(String, FailureRoute)>,
    pub standby: bool,
    pub invariant: bool,
    pub writes_tree: bool,
    pub col: usize,
    pub row: usize,
    pub x: f32,
    pub y: f32,
}

/// Summarized gate option surfaced in the inspector for reordering and route edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasGateOption {
    pub id: String,
    pub label: String,
    pub to: Option<String>,
    pub max: Option<u32>,
    pub requires: Option<String>,
    pub fits: Option<String>,
}

/// Directed semantic edge between two positioned workflow nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasEdge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
    pub style: EdgeStyle,
    pub label: Option<String>,
}

impl CanvasEdge {
    fn touches(&self, node: &str) -> bool {
        self.from == node || self.to == node
    }
}

/// Complete laid-out workflow DAG rendered by [`WorkflowCanvasView`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkflowGraph {
    pub nodes: Vec<CanvasNode>,
    pub edges: Vec<CanvasEdge>,
    pub parse_error: Option<String>,
    pub properties: Vec<(String, Option<String>)>,
    /// The runner of the steps that name none.
    pub default_runner: Option<RunnerName>,
}

/// Parses `source` and lays out its nodes into a wrapped multi-row DAG (`<= MAX_CANVAS_COLUMNS`
/// columns per row) along with all four semantic edge styles.
#[must_use]
pub fn build_workflow_graph(source: &str) -> WorkflowGraph {
    let wf = match parse_workflow(source) {
        Ok(parsed) => parsed,
        Err(err) => {
            return WorkflowGraph {
                parse_error: Some(err.to_string()),
                ..WorkflowGraph::default()
            };
        }
    };

    let mut graph = layout_parsed_workflow(&wf);
    if let Ok(root) = yunta_domain::yaml::parse_yaml(source) {
        graph.properties = yunta_domain::workflow::node_properties("workflow", &root);
        if let Some(nodes) = root
            .as_mapping("workflow")
            .ok()
            .and_then(|map| map.get("nodes"))
            .and_then(|(_, nodes)| nodes.as_mapping("nodes").ok())
        {
            for node in &mut graph.nodes {
                if let Some((_, value)) = nodes.get(&node.id) {
                    node.properties =
                        yunta_domain::workflow::node_properties(node.kind_label, value);
                }
            }
        }
    }
    graph
}

fn layout_parsed_workflow(wf: &Workflow) -> WorkflowGraph {
    let node_ids: Vec<String> = wf.nodes.keys().map(|k| k.as_str().to_string()).collect();
    let links = workflow_edges(wf);

    // Compute longest-path topological rank with cycle guard so layout stays deterministic.
    let mut rank: BTreeMap<String, usize> = BTreeMap::new();
    for id in &node_ids {
        let mut visited = BTreeSet::new();
        let depth = compute_node_rank(&links, id, &mut rank, &mut visited);
        rank.insert(id.clone(), depth);
    }

    // Group nodes by topological rank. In multi-rank DAGs, siblings sharing a rank
    // stack vertically inside their rank column so forward edges do not cross behind
    // sibling cards; wide pipelines wrap cleanly into bands of <= MAX_CANVAS_COLUMNS.
    let mut by_rank: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for id in &node_ids {
        let r = rank.get(id).copied().unwrap_or(0);
        by_rank.entry(r).or_default().push(id.clone());
    }

    let mut positioned: Vec<CanvasNode> = Vec::with_capacity(node_ids.len());
    if by_rank.len() <= 1 {
        let mut cur_row = 0usize;
        let mut cur_col = 0usize;
        for group in by_rank.into_values() {
            for id in group {
                let Some(node) = wf.nodes.values().find(|n| n.common.id.as_str() == id) else {
                    continue;
                };
                let col = cur_col;
                let row = cur_row;
                cur_col += 1;
                if cur_col >= MAX_CANVAS_COLUMNS {
                    cur_col = 0;
                    cur_row += 1;
                }
                let x = CANVAS_PADDING_PX + (col as f32) * (NODE_WIDTH_PX + COL_GAP_PX);
                let y = CANVAS_PADDING_PX + (row as f32) * (NODE_HEIGHT_PX + ROW_GAP_PX);
                positioned.push(build_canvas_node(&id, node, col, row, x, y));
            }
        }
    } else {
        let mut by_band: BTreeMap<usize, Vec<(usize, Vec<String>)>> = BTreeMap::new();
        for (r, group) in by_rank {
            by_band
                .entry(r / MAX_CANVAS_COLUMNS)
                .or_default()
                .push((r, group));
        }
        let mut band_base_row = 0usize;
        for band_ranks in by_band.into_values() {
            let max_lanes = band_ranks
                .iter()
                .map(|(_, g)| g.len())
                .max()
                .unwrap_or(1)
                .max(1);
            for (r, group) in band_ranks {
                let col = r % MAX_CANVAS_COLUMNS;
                for (lane, id) in group.into_iter().enumerate() {
                    let Some(node) = wf.nodes.values().find(|n| n.common.id.as_str() == id) else {
                        continue;
                    };
                    let row = band_base_row + lane;
                    let x = CANVAS_PADDING_PX + (col as f32) * (NODE_WIDTH_PX + COL_GAP_PX);
                    let y = CANVAS_PADDING_PX + (row as f32) * (NODE_HEIGHT_PX + ROW_GAP_PX);
                    positioned.push(build_canvas_node(&id, node, col, row, x, y));
                }
            }
            band_base_row += max_lanes;
        }
    }

    let edges = links
        .into_iter()
        .map(|edge| CanvasEdge {
            from: edge.from.into(),
            to: edge.to.into(),
            kind: edge.kind,
            style: match edge.kind {
                EdgeKind::After => EdgeStyle::Arrow,
                EdgeKind::Read => EdgeStyle::Open,
                EdgeKind::Gate if !edge.loop_back => EdgeStyle::Thick,
                EdgeKind::Gate | EdgeKind::Failure => EdgeStyle::Dotted,
            },
            label: (edge.kind != EdgeKind::After).then(|| edge.label.into()),
        })
        .collect();

    WorkflowGraph {
        nodes: positioned,
        edges,
        parse_error: None,
        properties: Vec::new(),
        default_runner: wf.defaults.runner.clone(),
    }
}

fn compute_node_rank(
    links: &[WorkflowEdge<'_>],
    id: &str,
    memo: &mut BTreeMap<String, usize>,
    visiting: &mut BTreeSet<String>,
) -> usize {
    if let Some(&cached) = memo.get(id) {
        return cached;
    }
    if !visiting.insert(id.to_string()) {
        return 0;
    }
    let mut best = 0usize;
    for link in links
        .iter()
        .filter(|edge| edge.to == id && matches!(edge.kind, EdgeKind::After | EdgeKind::Read))
    {
        let depth = compute_node_rank(links, link.from, memo, visiting);
        best = best.max(depth + 1);
    }
    visiting.remove(id);
    memo.insert(id.to_string(), best);
    best
}

fn build_canvas_node(id: &str, node: &Node, col: usize, row: usize, x: f32, y: f32) -> CanvasNode {
    let (kind_label, detail, options) = match &node.kind {
        NodeKind::Agent(a) => {
            let d = a
                .runner
                .as_ref()
                .map(|r| format!("runner: {r}"))
                .unwrap_or_else(|| "agent node".to_string());
            ("agent", d, Vec::new())
        }
        NodeKind::Command(c) => {
            let d = c
                .run
                .as_ref()
                .map(|(_, cmd)| format!("run: {cmd}"))
                .or_else(|| c.script.as_ref().map(|(_, s)| truncate_preview(s, 28)))
                .unwrap_or_else(|| "command".to_string());
            ("command", d, Vec::new())
        }
        NodeKind::Tasks(t) => {
            let d = match &t.plan {
                TaskPlanSource::SelfPlan => "plan: self".to_string(),
                TaskPlanSource::Ref(r) => format!("plan: {r}"),
            };
            ("tasks", d, Vec::new())
        }
        NodeKind::Gate(g) => {
            let d = g
                .message
                .as_deref()
                .map(|m| truncate_preview(m, 30))
                .unwrap_or_else(|| format!("{} options", g.options.len()));
            let opts = g
                .options
                .iter()
                .map(|o| CanvasGateOption {
                    id: o.id.to_string(),
                    label: o.label.clone(),
                    to: o.to.as_ref().map(|(_, t)| t.as_str().to_string()),
                    max: o.max,
                    requires: o.requires.as_ref().map(|e| e.2.clone()),
                    fits: o.fits.as_ref().map(|e| e.2.clone()),
                })
                .collect();
            ("gate", d, opts)
        }
        NodeKind::Call(c) => ("call", format!("workflow: {}", c.workflow), Vec::new()),
        NodeKind::PullRequest(p) => (
            "pull_request",
            p.title
                .as_deref()
                .map(|t| truncate_preview(t, 28))
                .unwrap_or_else(|| "open pull request".to_string()),
            Vec::new(),
        ),
    };

    let after = node
        .common
        .after
        .iter()
        .map(|(_, dep)| dep.as_str().to_string())
        .collect();
    let outputs = node
        .declared_outputs()
        .keys()
        .map(|o| o.as_str().to_string())
        .collect();
    let failure_routes = node
        .common
        .on_failure
        .iter()
        .map(|(k, (_, route))| (k.clone(), route.clone()))
        .collect();

    let (runner, runners) = match &node.kind {
        NodeKind::Agent(agent) => (agent.runner.clone(), agent.runners.clone()),
        NodeKind::Tasks(tasks) => (tasks.runner.clone(), Vec::new()),
        NodeKind::Command(_) | NodeKind::Gate(_) | NodeKind::Call(_) | NodeKind::PullRequest(_) => {
            (None, Vec::new())
        }
    };

    CanvasNode {
        id: id.to_string(),
        kind_label,
        detail,
        after,
        outputs,
        options,
        properties: Vec::new(),
        runner,
        runners,
        failure_routes,
        standby: node.common.standby,
        invariant: node.is_invariant(),
        writes_tree: node.writes_tree(),
        col,
        row,
        x,
        y,
    }
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or(text).trim();
    if first.chars().count() <= max_chars {
        return first.to_string();
    }
    let shortened: String = first.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{shortened}...")
}

/// Stateful GPUI entity hosting the workflow canvas, inspector,
/// and bidirectional lossless YAML editor.
pub struct WorkflowCanvasView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    workflow_name: String,
    focus: FocusHandle,
    drag_pan_anchor: Option<(Point<Pixels>, f32, f32)>,
    dragging_wire: Option<(String, Point<Pixels>, Point<Pixels>)>,
    suppress_next_port_click: bool,
    confirm_overwrite_armed_at: Option<Instant>,
    _overwrite_unlock_task: Option<gpui::Task<()>>,
    canvas_bounds: Option<Bounds<Pixels>>,
    yaml_input: Entity<TextInput>,
    add_node_id_input: Entity<TextInput>,
    add_node_detail_input: Entity<TextInput>,
    add_node_kind: &'static str,
    rename_input: Entity<TextInput>,
    forms: BTreeMap<String, InspectorForm>,
    runner_picker: RunnerPicker,
    inspector_scroll: gpui::ScrollHandle,
    last_synced_yaml: String,
    cached_graph_sig: Option<(u64, usize)>,
    cached_graph: WorkflowGraph,
    cached_yaml_sig: Option<(u64, usize)>,
    cached_yaml_lines: Vec<Vec<SyntaxSpan>>,
}

impl Focusable for WorkflowCanvasView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl WorkflowCanvasView {
    /// Creates a new [`WorkflowCanvasView`] observing `store` and `connection`.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        let yaml_input = cx.new(|cx| {
            TextInput::new("Workflow YAML source...", true, theme, cx)
                .with_submit_on_enter(false)
                .for_source()
        });
        let add_node_id_input = cx.new(|cx| TextInput::new("new-node-id", false, theme, cx));
        let add_node_detail_input =
            cx.new(|cx| TextInput::new("Prompt, command, or gate message...", false, theme, cx));
        let rename_input = cx.new(|cx| TextInput::new("new-name", false, theme, cx));
        let store_for_yaml = store.clone();
        cx.subscribe(&yaml_input, move |this, _, event, cx| {
            if let TextInputEvent::Changed(next_yaml) = event {
                let wf = this.workflow_name.clone();
                if wf.is_empty() {
                    return;
                }
                if store_for_yaml.read(cx).is_read_only() {
                    return;
                }
                this.last_synced_yaml = next_yaml.clone();
                store_for_yaml.update(cx, |s, cx| {
                    if let Some(ed) = s.workflow_editors.get_mut(&wf) {
                        ed.set_draft_source(next_yaml.clone());
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        cx.observe(&store, |this, _store, cx| {
            this.sync_inputs_from_store(cx);
            cx.notify();
        })
        .detach();

        Self {
            store,
            connection,
            workflow_name: String::new(),
            focus: cx.focus_handle(),
            drag_pan_anchor: None,
            dragging_wire: None,
            suppress_next_port_click: false,
            confirm_overwrite_armed_at: None,
            _overwrite_unlock_task: None,
            canvas_bounds: None,
            yaml_input,
            add_node_id_input,
            add_node_detail_input,
            add_node_kind: "agent",
            rename_input,
            forms: BTreeMap::new(),
            runner_picker: RunnerPicker::default(),
            inspector_scroll: gpui::ScrollHandle::new(),
            last_synced_yaml: String::new(),
            cached_graph_sig: None,
            cached_graph: WorkflowGraph::default(),
            cached_yaml_sig: None,
            cached_yaml_lines: Vec::new(),
        }
    }

    fn sync_inputs_from_store(&mut self, cx: &mut Context<Self>) {
        let (theme, is_readonly, draft, has_conflict) = {
            let s = self.store.read(cx);
            let ed = s.workflow_editors.get(&self.workflow_name);
            (
                s.theme,
                s.is_read_only(),
                ed.map(|e| e.draft_source.clone()),
                ed.is_some_and(|e| e.conflict_notice.is_some()),
            )
        };
        if !has_conflict && self.confirm_overwrite_armed_at.is_some() {
            self.disarm_conflict_overwrite();
        }
        for inp in [
            &self.add_node_id_input,
            &self.add_node_detail_input,
            &self.rename_input,
        ] {
            inp.update(cx, |i, _| {
                i.set_theme(theme);
                i.set_disabled(is_readonly, None);
            });
        }
        self.forms
            .retain(|name, _| self.store.read(cx).workflow_editors.contains_key(name));
        if let Some(form) = self.forms.get(&self.workflow_name) {
            form.sync(theme, is_readonly, cx);
        }
        let yaml_placeholder = if is_readonly {
            "Read-only access: YAML editing disabled".to_string()
        } else {
            "Workflow YAML source...".to_string()
        };
        self.yaml_input.update(cx, |i, _| {
            i.set_theme(theme);
            i.set_disabled(is_readonly, Some(yaml_placeholder));
        });
        if let Some(src) = draft {
            if src != self.last_synced_yaml {
                self.last_synced_yaml = src.clone();
                self.yaml_input.update(cx, |inp, cx| inp.set_text(src, cx));
            }
        }
    }

    fn ensure_cached_graph(&mut self, source: &str) {
        let sig = source_sig(source);
        if self.cached_graph_sig != Some(sig) {
            self.cached_graph = build_workflow_graph(source);
            self.cached_graph_sig = Some(sig);
        }
    }

    fn ensure_cached_yaml(&mut self, source: &str) {
        let sig = source_sig(source);
        if self.cached_yaml_sig != Some(sig) {
            self.cached_yaml_lines = highlight_lines_for_language(LanguageId::Yaml, source);
            self.cached_yaml_sig = Some(sig);
        }
    }

    fn perform_undo(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).is_read_only() {
            return;
        }
        let wf = self.workflow_name.clone();
        let mut next = None;
        self.store.update(cx, |s, cx| {
            if let Some(e) = s.workflow_editors.get_mut(&wf) {
                e.undo();
                next = Some(e.draft_source.clone());
                cx.notify();
            }
        });
        if let Some(src) = next {
            self.last_synced_yaml = src.clone();
            self.yaml_input.update(cx, |i, cx| i.set_text(src, cx));
        }
    }

    fn perform_redo(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).is_read_only() {
            return;
        }
        let wf = self.workflow_name.clone();
        let mut next = None;
        self.store.update(cx, |s, cx| {
            if let Some(e) = s.workflow_editors.get_mut(&wf) {
                e.redo();
                next = Some(e.draft_source.clone());
                cx.notify();
            }
        });
        if let Some(src) = next {
            self.last_synced_yaml = src.clone();
            self.yaml_input.update(cx, |i, cx| i.set_text(src, cx));
        }
    }

    /// Binds this view to workflow `name` and keeps the YAML editor synchronized.
    pub fn bind_workflow(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.workflow_name != name {
            self.workflow_name = name.to_string();
            self.drag_pan_anchor = None;
            self.dragging_wire = None;
            self.suppress_next_port_click = false;
            self.disarm_conflict_overwrite();
            self.last_synced_yaml.clear();
            self.cached_graph_sig = None;
            self.cached_yaml_sig = None;
            self.cached_yaml_lines.clear();
            self.yaml_input.update(cx, |inp, cx| inp.clear(cx));
            self.runner_picker.close();
        }
        self.read_runners(cx);
        self.sync_inputs_from_store(cx);
    }

    /// Arms two-step inline confirmation for overwriting a workflow save conflict.
    pub fn arm_conflict_overwrite(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.confirm_overwrite_armed_at = Some(now);
        self._overwrite_unlock_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 10))
                .await;
            // best-effort: canvas entity may have been dropped before the lock window elapsed.
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
        cx.notify();
    }

    /// Disarms any pending workflow conflict overwrite confirmation.
    pub fn disarm_conflict_overwrite(&mut self) {
        self.confirm_overwrite_armed_at = None;
        self._overwrite_unlock_task = None;
    }

    /// Returns whether workflow conflict overwrite is currently armed.
    pub fn is_conflict_overwrite_armed(&self) -> bool {
        self.confirm_overwrite_armed_at.is_some()
    }

    /// Returns the timestamp when conflict overwrite confirmation was armed, if any.
    pub fn conflict_overwrite_armed_at(&self) -> Option<Instant> {
        self.confirm_overwrite_armed_at
    }

    /// Attempts to execute an armed workflow conflict overwrite once the arm lock has elapsed.
    pub fn try_confirm_conflict_overwrite(&mut self, now: Instant, cx: &mut Context<Self>) -> bool {
        let Some(armed_at) = self.confirm_overwrite_armed_at else {
            return false;
        };
        if now.saturating_duration_since(armed_at) < Duration::from_millis(CONFIRMATION_ARM_LOCK_MS)
        {
            return false;
        }
        let can_overwrite = {
            let s = self.store.read(cx);
            !s.is_read_only()
                && s.workflow_editors
                    .get(&self.workflow_name)
                    .is_some_and(|e| e.conflict_notice.is_some())
        };
        self.disarm_conflict_overwrite();
        if !can_overwrite {
            cx.notify();
            return false;
        }
        self.save_current_workflow(true, cx);
        cx.notify();
        true
    }

    /// Applies a single lossless [`WorkflowEdit`] to the currently bound workflow.
    pub fn apply_edit(&mut self, edit: WorkflowEdit, cx: &mut Context<Self>) {
        if self.has_pending_form(cx) {
            return;
        }
        self.commit_edits(std::slice::from_ref(&edit), cx);
    }

    fn commit_edits(&mut self, edits: &[WorkflowEdit], cx: &mut Context<Self>) -> bool {
        let wf = self.workflow_name.clone();
        if wf.is_empty() {
            return false;
        }
        let mut updated_yaml = None;
        self.store.update(cx, |s, cx| {
            if s.is_read_only() {
                s.status_notice = Some(StatusNotice {
                    message: "Read-only role: workflow edits are disabled".to_string(),
                    is_error: true,
                });
                cx.notify();
                return;
            }
            if let Some(ed) = s.workflow_editors.get_mut(&wf) {
                match ed.apply_workflow_edits(edits) {
                    Ok(()) => {
                        for edit in edits {
                            if let WorkflowEdit::RenameNode { from, to } = edit {
                                if ed.selected_node.as_deref() == Some(from.as_str()) {
                                    ed.selected_node = Some(to.clone());
                                }
                            } else if let WorkflowEdit::RemoveNode { id } = edit {
                                if ed.selected_node.as_deref() == Some(id.as_str()) {
                                    ed.selected_node = None;
                                }
                            } else if let WorkflowEdit::AddNode { id, .. } = edit {
                                ed.selected_node = Some(id.clone());
                            }
                        }
                        updated_yaml = Some(ed.draft_source.clone());
                        s.status_notice = None;
                    }
                    Err(msg) => {
                        s.status_notice = Some(StatusNotice {
                            message: msg,
                            is_error: true,
                        });
                    }
                }
                cx.notify();
            }
        });
        if let Some(src) = updated_yaml {
            self.last_synced_yaml = src.clone();
            self.yaml_input.update(cx, |inp, cx| inp.set_text(src, cx));
            return true;
        }
        false
    }

    fn set_zoom_around(
        &mut self,
        target_zoom: f32,
        cursor: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let wf = self.workflow_name.clone();
        let bounds = self.canvas_bounds;
        self.store.update(cx, |s, cx| {
            let Some(ed) = s.workflow_editors.get_mut(&wf) else {
                return;
            };
            let old_zoom = ed.zoom.max(MIN_CANVAS_ZOOM);
            let new_zoom = target_zoom.clamp(MIN_CANVAS_ZOOM, MAX_CANVAS_ZOOM);
            if (new_zoom - old_zoom).abs() < f32::EPSILON {
                return;
            }
            if let (Some(pt), Some(b)) = (cursor, bounds) {
                let local_x = f32::from(pt.x - b.origin.x);
                let local_y = f32::from(pt.y - b.origin.y);
                let ratio = new_zoom / old_zoom;
                ed.pan_x = local_x - (local_x - ed.pan_x) * ratio;
                ed.pan_y = local_y - (local_y - ed.pan_y) * ratio;
            }
            ed.zoom = new_zoom;
            cx.notify();
        });
    }

    fn adjust_zoom_around(
        &mut self,
        delta: f32,
        cursor: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let wf = self.workflow_name.clone();
        let old_zoom = self
            .store
            .read(cx)
            .workflow_editors
            .get(&wf)
            .map(|e| e.zoom.max(MIN_CANVAS_ZOOM))
            .unwrap_or(1.0);
        self.set_zoom_around(old_zoom + delta, cursor, cx);
    }

    /// Applies a trackpad pinch magnification delta multiplicatively around `cursor`.
    pub fn apply_pinch_delta(
        &mut self,
        delta: f32,
        cursor: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        if delta.abs() <= 0.001 {
            return;
        }
        let factor = (1.0 + delta).clamp(MIN_PINCH_SCALE_FACTOR, MAX_PINCH_SCALE_FACTOR);
        let wf = self.workflow_name.clone();
        let old_zoom = self
            .store
            .read(cx)
            .workflow_editors
            .get(&wf)
            .map(|e| e.zoom.max(MIN_CANVAS_ZOOM))
            .unwrap_or(1.0);
        self.set_zoom_around(old_zoom * factor, cursor, cx);
    }

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let zoom_modifier = event.modifiers.platform || event.modifiers.control;
        if zoom_modifier {
            let dy = match event.delta {
                ScrollDelta::Pixels(p) => f32::from(p.y) * 0.004,
                ScrollDelta::Lines(l) => l.y * CANVAS_ZOOM_STEP,
            };
            if dy.abs() > 0.001 {
                self.adjust_zoom_around(dy, Some(event.position), cx);
            }
            return;
        }
        // Plain two-finger trackpad scroll / mouse wheel pans the DAG canvas smoothly.
        let (dx, dy) = match event.delta {
            ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
            ScrollDelta::Lines(l) => (l.x * CANVAS_PAN_LINE_PX, l.y * CANVAS_PAN_LINE_PX),
        };
        if dx.abs() > 0.01 || dy.abs() > 0.01 {
            let wf = self.workflow_name.clone();
            self.store.update(cx, |s, cx| {
                if let Some(ed) = s.workflow_editors.get_mut(&wf) {
                    ed.pan_x += dx;
                    ed.pan_y += dy;
                    cx.notify();
                }
            });
        }
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.apply_pinch_delta(event.delta, Some(event.position), cx);
    }

    /// Starts tracking a potential drag-to-wire gesture from `from_id` output port.
    pub fn begin_port_press(&mut self, from_id: String, pos: Point<Pixels>) {
        self.dragging_wire = Some((from_id, pos, pos));
        self.suppress_next_port_click = false;
    }

    /// Updates an active drag-to-wire pointer position.
    pub fn update_port_drag(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some((ref from_id, start_pos, _)) = self.dragging_wire {
            self.dragging_wire = Some((from_id.clone(), start_pos, pos));
            cx.notify();
        }
    }

    /// Handles a click on an output port, toggling click-to-connect unless a drag consumed it.
    pub fn toggle_output_port_connect(&mut self, node_id: &str, cx: &mut Context<Self>) {
        if self.suppress_next_port_click {
            self.suppress_next_port_click = false;
            return;
        }
        let wf = self.workflow_name.clone();
        self.store.update(cx, |s, cx| {
            if let Some(e) = s.workflow_editors.get_mut(&wf) {
                if e.connect_from_node.as_deref() == Some(node_id) {
                    e.connect_from_node = None;
                } else {
                    e.connect_from_node = Some(node_id.to_string());
                }
                cx.notify();
            }
        });
    }

    /// Finishes an active drag-to-wire gesture on `target_id` if one was started from another node.
    pub fn finish_drag_wire_on(&mut self, target_id: &str, cx: &mut Context<Self>) -> bool {
        let Some((from_id, start_pos, cur_pos)) = self.dragging_wire.take() else {
            return false;
        };
        let dragged = pointer_distance(start_pos, cur_pos) >= WIRE_DRAG_THRESHOLD_PX;
        if from_id == target_id {
            if dragged {
                self.suppress_next_port_click = true;
                let wf = self.workflow_name.clone();
                self.store.update(cx, |s, cx| {
                    if let Some(e) = s.workflow_editors.get_mut(&wf) {
                        e.connect_from_node = None;
                        cx.notify();
                    }
                });
            }
            cx.notify();
            return false;
        }
        self.suppress_next_port_click = true;
        self.apply_edit(
            WorkflowEdit::Connect {
                from: from_id,
                to: target_id.to_string(),
            },
            cx,
        );
        let wf = self.workflow_name.clone();
        self.store.update(cx, |s, cx| {
            if let Some(e) = s.workflow_editors.get_mut(&wf) {
                e.connect_from_node = None;
                e.selected_node = Some(target_id.to_string());
                cx.notify();
            }
        });
        true
    }

    /// Cancels an active wire drag released over empty canvas space.
    pub fn cancel_wire_drag(&mut self, cx: &mut Context<Self>) {
        if let Some((_, start_pos, cur_pos)) = self.dragging_wire.take() {
            if pointer_distance(start_pos, cur_pos) >= WIRE_DRAG_THRESHOLD_PX {
                self.suppress_next_port_click = true;
                let wf = self.workflow_name.clone();
                self.store.update(cx, |s, cx| {
                    if let Some(e) = s.workflow_editors.get_mut(&wf) {
                        e.connect_from_node = None;
                        cx.notify();
                    }
                });
            }
            cx.notify();
        }
    }

    fn handle_canvas_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left {
            return;
        }
        let wf = self.workflow_name.clone();
        if let Some(ed) = self.store.read(cx).workflow_editors.get(&wf) {
            self.drag_pan_anchor = Some((event.position, ed.pan_x, ed.pan_y));
        }
    }

    fn handle_canvas_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dragging_wire.is_some() {
            if event.pressed_button != Some(MouseButton::Left) {
                self.cancel_wire_drag(cx);
            } else {
                self.update_port_drag(event.position, cx);
            }
            return;
        }
        let Some((origin_pt, start_pan_x, start_pan_y)) = self.drag_pan_anchor else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag_pan_anchor = None;
            return;
        }
        let dx = f32::from(event.position.x - origin_pt.x);
        let dy = f32::from(event.position.y - origin_pt.y);
        let wf = self.workflow_name.clone();
        self.store.update(cx, |s, cx| {
            if let Some(ed) = s.workflow_editors.get_mut(&wf) {
                ed.pan_x = start_pan_x + dx;
                ed.pan_y = start_pan_y + dy;
                cx.notify();
            }
        });
    }

    fn handle_canvas_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drag_pan_anchor = None;
        self.cancel_wire_drag(cx);
    }

    fn save_current_workflow(&mut self, use_conflict_revision: bool, cx: &mut Context<Self>) {
        if self.has_pending_form(cx) {
            return;
        }
        let wf = self.workflow_name.clone();
        let save_req = {
            let s = self.store.read(cx);
            if s.is_read_only() {
                return;
            }
            s.workflow_editors.get(&wf).map(|ed| {
                let expected = if use_conflict_revision {
                    match &ed.conflict_found_revision {
                        Some(Some(r)) => ExpectedRevision::Revision { sha256: r.clone() },
                        Some(None) => ExpectedRevision::Absent,
                        None => match &ed.revision {
                            Some(r) => ExpectedRevision::Revision { sha256: r.clone() },
                            None => ExpectedRevision::Absent,
                        },
                    }
                } else {
                    match &ed.revision {
                        Some(r) => ExpectedRevision::Revision { sha256: r.clone() },
                        None => ExpectedRevision::Absent,
                    }
                };
                (
                    ed.name.clone(),
                    ed.place.clone(),
                    ed.draft_source.clone(),
                    expected,
                )
            })
        };
        if let Some((name, place, source, expected)) = save_req {
            self.connection.update(cx, |c, cx| {
                c.save_workflow_source(name, place, source, expected, cx)
            });
        }
    }

    fn toggle_focus(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            if let Some(editor) = store.workflow_editors.get_mut(&self.workflow_name) {
                if editor.selected_node.is_some() {
                    editor.focus_connections = !editor.focus_connections;
                    cx.notify();
                }
            }
        });
    }

    pub(crate) fn handle_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        if event.keystroke.modifiers.modified() {
            let mods = event.keystroke.modifiers;
            if key == "s"
                && !event.is_held
                && (if cfg!(target_os = "macos") {
                    mods.platform
                } else {
                    mods.control
                })
            {
                self.save_current_workflow(false, cx);
                cx.stop_propagation();
            }
            return;
        }
        let s = self.store.read(cx);
        let Some(editor) = s.workflow_editors.get(&self.workflow_name) else {
            return;
        };
        let current = editor.selected_node.clone();
        let pending = editor.connect_from_node.clone();
        match key {
            "up" | "down" | "left" | "right" => {
                let nodes = &self.cached_graph.nodes;
                let index = nodes.iter().position(|n| Some(&n.id) == current.as_ref());
                let next = match key {
                    "left" | "up" => index.map(|i| i.saturating_sub(1)).unwrap_or_default(),
                    _ => index
                        .map(|i| (i + 1).min(nodes.len().saturating_sub(1)))
                        .unwrap_or_default(),
                };
                let Some(node) = nodes.get(next) else { return };
                self.rename_input
                    .update(cx, |i, cx| i.set_text(node.id.clone(), cx));
                self.store.update(cx, |s, cx| {
                    if let Some(editor) = s.workflow_editors.get_mut(&self.workflow_name) {
                        editor.selected_node = Some(node.id.clone());
                        if let Some(bounds) = self.canvas_bounds {
                            let (w, h) = scaled_node_size(editor.zoom);
                            let (x, y) = (
                                node.x * editor.zoom + editor.pan_x,
                                node.y * editor.zoom + editor.pan_y,
                            );
                            let (width, height) =
                                (f32::from(bounds.size.width), f32::from(bounds.size.height));
                            editor.pan_x += x.clamp(0.0, (width - w).max(0.0)) - x;
                            editor.pan_y += y.clamp(0.0, (height - h).max(0.0)) - y;
                        }
                        cx.notify();
                    }
                });
            }
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"
                if !s.is_read_only() && !event.is_held =>
            {
                let Some(gate) = self
                    .cached_graph
                    .nodes
                    .iter()
                    .find(|node| Some(&node.id) == current.as_ref())
                else {
                    return;
                };
                let Some(choice) = key
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|ix| gate.options.get(ix))
                else {
                    return;
                };
                self.open_form(
                    Target::Option {
                        gate: gate.id.clone(),
                        choice: Some(choice.clone()),
                    },
                    window,
                    cx,
                );
                cx.stop_propagation();
                return;
            }
            "r" if !s.is_read_only() && !event.is_held => {
                let Some(node) = self
                    .cached_graph
                    .nodes
                    .iter()
                    .find(|node| Some(&node.id) == current.as_ref())
                else {
                    return;
                };
                self.open_form(
                    Target::Dependency {
                        node: node.id.clone(),
                        from: node.after.first().cloned(),
                    },
                    window,
                    cx,
                );
                cx.stop_propagation();
                return;
            }
            "f" if !event.is_held => self.toggle_focus(cx),
            "c" if !event.is_held && !s.is_read_only() => {
                let Some(node) = current else { return };
                self.toggle_output_port_connect(&node, cx);
            }
            "enter" | "backspace" if !event.is_held && !s.is_read_only() => {
                let (Some(from), Some(to)) = (pending, current) else {
                    return;
                };
                self.toggle_output_port_connect(&from, cx);
                let edit = if key == "enter" {
                    WorkflowEdit::Connect { from, to }
                } else {
                    WorkflowEdit::Disconnect { from, to }
                };
                self.apply_edit(edit, cx);
            }
            "escape" if pending.is_some() => {
                self.toggle_output_port_connect(pending.as_deref().unwrap_or_default(), cx)
            }
            _ => return,
        }
        window.focus(&self.focus, cx);
        cx.stop_propagation();
    }

    fn render_toolbar(
        &self,
        ed: &CanvasRenderSnapshot,
        theme: &DesktopTheme,
        is_readonly: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let wf_name = ed.name.clone();
        let dirty = ed.dirty;
        let check_ok = ed.check_view.as_ref().is_none_or(|c| c.ok);
        let diag_count = ed
            .check_view
            .as_ref()
            .map(|c| c.diagnostics.len())
            .unwrap_or(0);
        let zoom_pct = (ed.zoom * 100.0).round() as i32;
        let show_yaml = ed.show_yaml_pane;
        let place = ed.place.clone();
        let can_undo = ed.can_undo;
        let can_redo = ed.can_redo;

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .flex_wrap()
            .flex_shrink_0()
            .min_h(theme.scaled(CANVAS_TOOLBAR_HEIGHT_PX))
            .px(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled(12.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(format!(
                                "{}.yaml{}",
                                wf_name,
                                if dirty { " *" } else { "" }
                            ))),
                    )
                    .child(
                        div()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if check_ok {
                                theme.tone_success_bg()
                            } else {
                                theme.tone_danger_bg()
                            })
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(if check_ok {
                                theme.tone_success_fg()
                            } else {
                                theme.tone_danger_fg()
                            })
                            .child(SharedString::from(if check_ok {
                                if ed.check_is_server {
                                    "valid".to_string()
                                } else {
                                    "valid (local)".to_string()
                                }
                            } else if diag_count == 1 {
                                "1 issue".to_string()
                            } else {
                                format!("{diag_count} issues")
                            })),
                    )
                    .child(toolbar_btn(
                        "wf-focus-connections",
                        if ed.focus_connections {
                            "Focus connections · On"
                        } else {
                            "Focus connections · Off"
                        },
                        ed.selected_node.is_some(),
                        theme,
                        cx.listener(|this, _, window, cx| {
                            this.toggle_focus(cx);
                            window.focus(&this.focus, cx);
                        }),
                    ))
                    .child(toolbar_btn(
                        "wf-undo-btn",
                        "Undo",
                        can_undo && !is_readonly,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.perform_undo(cx);
                        }),
                    ))
                    .child(toolbar_btn(
                        "wf-redo-btn",
                        "Redo",
                        can_redo && !is_readonly,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.perform_redo(cx);
                        }),
                    ))
                    .child(toolbar_btn(
                        "wf-zoom-out",
                        "-",
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.adjust_zoom_around(-CANVAS_ZOOM_STEP, None, cx);
                        }),
                    ))
                    .child(
                        div()
                            .id("wf-zoom-reset")
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Xs))
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .hover(|st| st.text_color(theme.ink_primary()))
                            .child(SharedString::from(format!("{zoom_pct}%")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let wf = this.workflow_name.clone();
                                this.store.update(cx, |s, cx| {
                                    if let Some(e) = s.workflow_editors.get_mut(&wf) {
                                        e.zoom = 1.0;
                                        e.pan_x = 24.0;
                                        e.pan_y = 24.0;
                                        cx.notify();
                                    }
                                });
                            })),
                    )
                    .child(toolbar_btn(
                        "wf-zoom-in",
                        "+",
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.adjust_zoom_around(CANVAS_ZOOM_STEP, None, cx);
                        }),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(
                        div()
                            .id("wf-place-project")
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if place == WorkflowPlace::Project {
                                theme.control_selected()
                            } else {
                                gpui::transparent_black()
                            })
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_primary())
                            .child("Project")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let wf = this.workflow_name.clone();
                                this.store.update(cx, |s, cx| {
                                    if let Some(e) = s.workflow_editors.get_mut(&wf) {
                                        e.set_place(WorkflowPlace::Project);
                                        cx.notify();
                                    }
                                });
                            })),
                    )
                    .child(
                        div()
                            .id("wf-place-person")
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if place == WorkflowPlace::Person {
                                theme.control_selected()
                            } else {
                                gpui::transparent_black()
                            })
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_primary())
                            .child("Person")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let wf = this.workflow_name.clone();
                                this.store.update(cx, |s, cx| {
                                    if let Some(e) = s.workflow_editors.get_mut(&wf) {
                                        e.set_place(WorkflowPlace::Person);
                                        cx.notify();
                                    }
                                });
                            })),
                    )
                    .child(toolbar_btn(
                        "wf-toggle-yaml",
                        if show_yaml { "Hide YAML" } else { "Show YAML" },
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            let wf = this.workflow_name.clone();
                            this.store.update(cx, |s, cx| {
                                if let Some(e) = s.workflow_editors.get_mut(&wf) {
                                    e.show_yaml_pane = !e.show_yaml_pane;
                                    cx.notify();
                                }
                            });
                        }),
                    ))
                    .child(toolbar_btn(
                        "wf-check-btn",
                        "Check",
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            let wf = this.workflow_name.clone();
                            let src = this
                                .store
                                .read(cx)
                                .workflow_editors
                                .get(&wf)
                                .map(|e| e.draft_source.clone());
                            if let Some(source) = src {
                                this.connection
                                    .update(cx, |c, cx| c.check_workflow_source(wf, source, cx));
                            }
                        }),
                    ))
                    .child(
                        div()
                            .id("wf-save-btn")
                            .debug_selector(|| "wf-save-btn".into())
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Md))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if is_readonly {
                                theme.surface_raised()
                            } else {
                                theme.control_primary_bg()
                            })
                            .hover(|st| {
                                if is_readonly {
                                    st
                                } else {
                                    st.bg(theme.control_primary_highlight())
                                }
                            })
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(if is_readonly {
                                theme.ink_disabled()
                            } else {
                                theme.control_primary_ink()
                            })
                            .child("Save")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_current_workflow(false, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_canvas_surface(
        &self,
        ed: &CanvasRenderSnapshot,
        graph: &WorkflowGraph,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let zoom = ed.zoom;
        let pan_x = ed.pan_x;
        let pan_y = ed.pan_y;
        let selected_node = ed.selected_node.clone();
        let connect_from = ed.connect_from_node.clone();
        let diag_messages: Vec<String> = ed
            .check_view
            .as_ref()
            .map(|c| c.diagnostics.iter().map(|d| d.message.clone()).collect())
            .unwrap_or_default();

        let node_positions: BTreeMap<String, (f32, f32)> = graph
            .nodes
            .iter()
            .map(|n| (n.id.clone(), (n.x, n.y)))
            .collect();
        let focused = selected_node.as_deref().filter(|_| ed.focus_connections);
        let visible = |edge: &CanvasEdge| focused.is_none_or(|id| edge.touches(id));
        let edges_for_paint: Vec<_> = graph
            .edges
            .iter()
            .filter(|edge| visible(edge))
            .cloned()
            .collect();
        let neighbors: BTreeSet<_> = edges_for_paint
            .iter()
            .flat_map(|edge| [edge.from.clone(), edge.to.clone()])
            .collect();
        let sel_for_paint = selected_node.clone();
        let col_arrow = theme.border_strong();
        let col_open = theme.tone_info_fg();
        let col_thick = theme.tone_accent_fg();
        let col_dotted = theme.tone_warning_fg();
        let col_grid = theme.border_subtle();
        let entity_for_bounds = cx.entity().clone();
        let live_wire_drag = self.dragging_wire.clone();

        let edge_layer = canvas(
            move |bounds, _window, cx| {
                entity_for_bounds.update(cx, |this, _| {
                    this.canvas_bounds = Some(bounds);
                });
                bounds
            },
            move |bounds, _pre, window, _cx| {
                paint_canvas_grid(bounds, pan_x, pan_y, zoom, col_grid, window);
                paint_workflow_edges(
                    bounds,
                    &node_positions,
                    &edges_for_paint,
                    sel_for_paint.as_deref(),
                    pan_x,
                    pan_y,
                    zoom,
                    EdgePalette {
                        arrow: col_arrow,
                        open: col_open,
                        thick: col_thick,
                        dotted: col_dotted,
                    },
                    window,
                );
                if let Some((ref src_id, start_pt, cursor_pt)) = live_wire_drag {
                    if pointer_distance(start_pt, cursor_pt) >= WIRE_DRAG_THRESHOLD_PX {
                        if let Some(&(fx, fy)) = node_positions.get(src_id) {
                            let (card_w, card_h) = scaled_node_size(zoom);
                            let sx = f32::from(bounds.origin.x) + pan_x + fx * zoom + card_w;
                            let sy = f32::from(bounds.origin.y) + pan_y + fy * zoom + card_h * 0.5;
                            let start = point(px(sx), px(sy));
                            let end = cursor_pt;
                            let dx = (f32::from(end.x) - sx).abs().max(40.0) * 0.45;
                            let ctrl1 = point(px(sx + dx), px(sy));
                            let ctrl2 = point(px(f32::from(end.x) - dx), end.y);
                            let mut builder = PathBuilder::stroke(px(2.0));
                            builder.move_to(start);
                            builder.cubic_bezier_to(end, ctrl1, ctrl2);
                            if let Ok(path) = builder.build() {
                                window.paint_path(path, col_thick);
                            }
                        }
                    }
                }
            },
        )
        .size_full()
        .absolute()
        .top_0()
        .left_0();

        let mut surface = div()
            .id("workflow-dag-surface")
            .relative()
            .flex_1()
            .h_full()
            .overflow_hidden()
            .bg(theme.surface_base())
            .on_scroll(cx.listener(Self::handle_scroll_wheel))
            .on_pinch(cx.listener(Self::handle_pinch))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(Self::handle_canvas_mouse_down),
            )
            .on_mouse_move(cx.listener(Self::handle_canvas_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_canvas_mouse_up))
            .child(edge_layer);

        // Render edge labels at bezier midpoints (aligned with clamped card dimensions and loop-back arc).
        let (card_w, card_h) = scaled_node_size(zoom);
        for (edge_idx, edge) in graph
            .edges
            .iter()
            .enumerate()
            .filter(|(_, edge)| visible(edge))
        {
            let Some(ref label) = edge.label else {
                continue;
            };
            let (Some((fx, fy)), Some((tx, ty))) = (
                graph
                    .nodes
                    .iter()
                    .find(|n| n.id == edge.from)
                    .map(|n| (n.x, n.y)),
                graph
                    .nodes
                    .iter()
                    .find(|n| n.id == edge.to)
                    .map(|n| (n.x, n.y)),
            ) else {
                continue;
            };
            let sx = pan_x + fx * zoom + card_w;
            let sy = pan_y + fy * zoom + card_h * 0.5;
            let ex = pan_x + tx * zoom;
            let ey = pan_y + ty * zoom + card_h * 0.5;
            let dx = ex - sx;
            let vertical_arc = if dx < 20.0 { -48.0 * zoom } else { 0.0 };
            let mid_x = (sx + ex) * 0.5 - 32.0;
            let mid_y = (sy + ey) * 0.5 + vertical_arc * 0.75 - 10.0;
            let label_col = match edge.style {
                EdgeStyle::Dotted => theme.tone_warning_fg(),
                EdgeStyle::Open => theme.tone_info_fg(),
                EdgeStyle::Thick => theme.tone_accent_fg(),
                EdgeStyle::Arrow => theme.ink_muted(),
            };
            surface = surface.child(
                div()
                    .id(("wf-edge-label", edge_idx))
                    .absolute()
                    .left(px(mid_x))
                    .top(px(mid_y))
                    .px(theme.space(surco_tokens::Space::Xs))
                    .py(theme.space(surco_tokens::Space::Xxs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .bg(theme.surface_overlay())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .font_family(mono_font_family())
                    .text_size(theme.scaled((10.0 * zoom).clamp(8.5, 12.0)))
                    .text_color(label_col)
                    .child(SharedString::from(label.clone())),
            );
        }

        // Render interactive positioned node cards.
        for node in &graph.nodes {
            let is_sel = selected_node.as_deref() == Some(node.id.as_str());
            let is_connect_src = connect_from.as_deref() == Some(node.id.as_str());
            let has_diag = diag_messages.iter().any(|m| m.contains(&node.id));
            let kind_fg = match node.kind_label {
                "gate" => theme.tone_warning_fg(),
                "command" => theme.tone_success_fg(),
                "tasks" => theme.tone_info_fg(),
                "call" => theme.tone_info_fg(),
                "pull_request" => theme.tone_accent_fg(),
                _ => theme.ink_primary(),
            };
            let border_col = if has_diag {
                theme.tone_danger_fg()
            } else if is_connect_src {
                theme.tone_info_fg()
            } else if is_sel {
                theme.control_selected_border()
            } else {
                theme.border_default()
            };

            let nid_select = node.id.clone();
            let nid_card_up = node.id.clone();
            let nid_in = node.id.clone();
            let nid_in_up = node.id.clone();
            let nid_out = node.id.clone();
            let nid_out_down = node.id.clone();
            let (card_w, card_h) = scaled_node_size(zoom);
            let card_x = pan_x + node.x * zoom;
            let card_y = pan_y + node.y * zoom;

            surface = surface.child(
                div()
                    .id(SharedString::from(format!("wf-node-card-{}", node.id)))
                    .when(
                        focused.is_some() && !is_sel && !neighbors.contains(&node.id),
                        |card| card.opacity(0.36),
                    )
                    .absolute()
                    .left(px(card_x))
                    .top(px(card_y))
                    .w(px(card_w))
                    .h(px(card_h))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(if is_sel {
                        theme.control_selected()
                    } else {
                        theme.surface_raised()
                    })
                    .border_1()
                    .border_color(border_col)
                    .shadow(theme.shadow(theme.tokens.shadows.sm))
                    .px(theme.space(Space::Sm))
                    .py(theme.space(Space::Xs))
                    .flex()
                    .flex_col()
                    .justify_between()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if this.finish_drag_wire_on(&nid_card_up, cx) {
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        let wf = this.workflow_name.clone();
                        let pending_from = this
                            .store
                            .read(cx)
                            .workflow_editors
                            .get(&wf)
                            .and_then(|e| e.connect_from_node.clone());
                        if let Some(from_id) = pending_from {
                            if from_id != nid_select {
                                this.apply_edit(
                                    WorkflowEdit::Connect {
                                        from: from_id,
                                        to: nid_select.clone(),
                                    },
                                    cx,
                                );
                            }
                            this.store.update(cx, |s, cx| {
                                if let Some(e) = s.workflow_editors.get_mut(&wf) {
                                    e.connect_from_node = None;
                                    e.selected_node = Some(nid_select.clone());
                                    cx.notify();
                                }
                            });
                        } else {
                            this.store.update(cx, |s, cx| {
                                if let Some(e) = s.workflow_editors.get_mut(&wf) {
                                    e.selected_node = Some(nid_select.clone());
                                    cx.notify();
                                }
                            });
                            this.rename_input
                                .update(cx, |i, cx| i.set_text(nid_select.clone(), cx));
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme.space(surco_tokens::Space::Xs))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(theme.space(surco_tokens::Space::Xs))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "wf-port-in-{}",
                                                node.id
                                            )))
                                            .cursor_pointer()
                                            .w(px(8.0))
                                            .h(px(8.0))
                                            .rounded(px(4.0))
                                            .bg(if connect_from.is_some() {
                                                theme.tone_info_fg()
                                            } else {
                                                theme.border_strong()
                                            })
                                            .on_mouse_up(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    if this.finish_drag_wire_on(&nid_in_up, cx) {
                                                        cx.stop_propagation();
                                                    }
                                                }),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                let wf = this.workflow_name.clone();
                                                let src = this
                                                    .store
                                                    .read(cx)
                                                    .workflow_editors
                                                    .get(&wf)
                                                    .and_then(|e| e.connect_from_node.clone());
                                                if let Some(from_id) = src {
                                                    if from_id != nid_in {
                                                        this.apply_edit(
                                                            WorkflowEdit::Connect {
                                                                from: from_id,
                                                                to: nid_in.clone(),
                                                            },
                                                            cx,
                                                        );
                                                    }
                                                    this.store.update(cx, |s, cx| {
                                                        if let Some(e) =
                                                            s.workflow_editors.get_mut(&wf)
                                                        {
                                                            e.connect_from_node = None;
                                                            cx.notify();
                                                        }
                                                    });
                                                }
                                            })),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(
                                                theme.scaled((12.0 * zoom).clamp(10.0, 14.0)),
                                            )
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.ink_primary())
                                            .child(SharedString::from(node.id.clone())),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(theme.space(surco_tokens::Space::Xs))
                                    .child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(theme.scaled((10.0 * zoom).clamp(8.5, 11.5)))
                                            .text_color(kind_fg)
                                            .child(node.kind_label),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "wf-port-out-{}",
                                                node.id
                                            )))
                                            .cursor_pointer()
                                            .w(px(8.0))
                                            .h(px(8.0))
                                            .rounded(px(4.0))
                                            .bg(
                                                if is_connect_src
                                                    || self
                                                        .dragging_wire
                                                        .as_ref()
                                                        .is_some_and(|(id, _, _)| id == &node.id)
                                                {
                                                    theme.tone_accent_fg()
                                                } else {
                                                    theme.border_strong()
                                                },
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(
                                                    move |this, ev: &MouseDownEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        this.begin_port_press(
                                                            nid_out_down.clone(),
                                                            ev.position,
                                                        );
                                                        cx.notify();
                                                    },
                                                ),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.toggle_output_port_connect(&nid_out, cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.scaled((11.0 * zoom).clamp(9.0, 12.5)))
                            .text_color(theme.ink_muted())
                            .overflow_hidden()
                            .child(SharedString::from(node.detail.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled((9.5 * zoom).clamp(8.0, 11.0)))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(if node.invariant {
                                "invariant".to_string()
                            } else if node.standby {
                                "standby".to_string()
                            } else if node.writes_tree {
                                "edits tree".to_string()
                            } else {
                                "read-only".to_string()
                            }))
                            .when(has_diag, |row| {
                                row.child(div().text_color(theme.tone_danger_fg()).child("! check"))
                            }),
                    ),
            );
        }

        if let Some(ref err) = graph.parse_error {
            surface = surface.child(
                div()
                    .absolute()
                    .bottom(px(10.0))
                    .left(px(10.0))
                    .right(px(10.0))
                    .px(theme.space(surco_tokens::Space::Md))
                    .py(theme.space(surco_tokens::Space::Sm))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.tone_danger_bg())
                    .border_1()
                    .border_color(theme.tone_danger_fg())
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(theme.tone_danger_fg())
                    .child(SharedString::from(format!("YAML parse error: {err}"))),
            );
        } else if let Some(ref src) = connect_from {
            surface = surface.child(
                div()
                    .absolute()
                    .top(px(10.0))
                    .left(px(10.0))
                    .px(theme.space(surco_tokens::Space::Md))
                    .py(theme.space(surco_tokens::Space::Xs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.tone_info_bg())
                    .border_1()
                    .border_color(theme.tone_info_fg())
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(theme.tone_info_fg())
                    .child(SharedString::from(format!(
                        "Connecting from `{src}`: click any target node or input port (click `{src}` output dot to cancel)"
                    ))),
            );
        }

        surface.into_any_element()
    }

    fn render_inspector(
        &mut self,
        ed: &CanvasRenderSnapshot,
        graph: &WorkflowGraph,
        theme: &DesktopTheme,
        is_readonly: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let selected = ed
            .selected_node
            .as_deref()
            .and_then(|id| graph.nodes.iter().find(|n| n.id == id));

        let mut panel = div()
            .id("workflow-node-inspector")
            .track_scroll(&self.inspector_scroll)
            .flex_shrink_0()
            .w(px(INSPECTOR_WIDTH_PX))
            .h_full()
            .overflow_y_scroll()
            .bg(theme.surface_subtle())
            .border_l_1()
            .border_color(theme.border_subtle())
            .p(theme.space(surco_tokens::Space::Md))
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Md));

        panel = panel.children(self.render_form(theme, is_readonly, cx));
        panel = panel.child(section_heading(
            &ed.connect_from_node.as_deref().map_or_else(
                || "← →  Select  ·  F  Focus  ·  C  Connect".to_owned(),
                |from| format!("From {from} · Enter links · Backspace unlinks · Esc cancels"),
            ),
            theme,
        ));
        if selected.is_none() {
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .pb(theme.space(surco_tokens::Space::Sm))
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .child(section_heading("ADD NODE", theme))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(theme.space(surco_tokens::Space::Xs))
                            .children(
                                ["agent", "gate", "tasks", "command", "call", "pull_request"]
                                    .into_iter()
                                    .map(|kind| {
                                        let active = self.add_node_kind == kind;
                                        div()
                                            .id(SharedString::from(format!("wf-kind-{kind}")))
                                            .cursor_pointer()
                                            .px(theme.space(surco_tokens::Space::Xs))
                                            .py(theme.space(surco_tokens::Space::Xxs))
                                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                            .bg(if active {
                                                theme.control_selected()
                                            } else {
                                                theme.surface_base()
                                            })
                                            .border_1()
                                            .border_color(theme.border_subtle())
                                            .font_family(mono_font_family())
                                            .text_size(
                                                theme.type_px(surco_tokens::TypeRole::Caption),
                                            )
                                            .text_color(theme.ink_primary())
                                            .child(kind)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.add_node_kind = kind;
                                                cx.notify();
                                            }))
                                    }),
                            ),
                    )
                    .child(self.add_node_id_input.clone())
                    .child(self.add_node_detail_input.clone())
                    .child(toolbar_btn(
                        "wf-add-node-submit",
                        "Add Node",
                        !is_readonly,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            let id = this.add_node_id_input.read(cx).text().trim().to_string();
                            let detail = this
                                .add_node_detail_input
                                .read(cx)
                                .text()
                                .trim()
                                .to_string();
                            if id.is_empty() {
                                return;
                            }
                            let detail_text = if detail.is_empty() {
                                match this.add_node_kind {
                                    "command" => "test".to_string(),
                                    "gate" => "Approve step?".to_string(),
                                    "call" => "sub-workflow".to_string(),
                                    "pull_request" => "Open pull request".to_string(),
                                    _ => "Describe step work.".to_string(),
                                }
                            } else {
                                detail
                            };
                            this.apply_edit(
                                WorkflowEdit::AddNode {
                                    id,
                                    kind: this.add_node_kind.to_string(),
                                    detail: detail_text,
                                },
                                cx,
                            );
                            this.add_node_id_input.update(cx, |i, cx| i.clear(cx));
                            this.add_node_detail_input.update(cx, |i, cx| i.clear(cx));
                        }),
                    )),
            );
        } else {
            panel = panel.child(toolbar_btn(
                "wf-root",
                "Workflow properties and add node",
                true,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.store.update(cx, |s, cx| {
                        if let Some(ed) = s.workflow_editors.get_mut(&this.workflow_name) {
                            ed.selected_node = None;
                            ed.focus_connections = false;
                            ed.connect_from_node = None;
                            cx.notify();
                        }
                    });
                    window.focus(&this.focus, cx);
                }),
            ));
        }
        if let Some(node) = selected {
            let sel_id = node.id.clone();
            let sel_id_rename = sel_id.clone();
            let sel_id_remove = sel_id.clone();
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .pb(theme.space(surco_tokens::Space::Sm))
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(section_heading(&format!("NODE: {}", node.id), theme))
                            .child(toolbar_btn(
                                "wf-remove-node-btn",
                                "Remove",
                                !is_readonly,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.apply_edit(
                                        WorkflowEdit::RemoveNode {
                                            id: sel_id_remove.clone(),
                                        },
                                        cx,
                                    );
                                }),
                            )),
                    )
                    .child(self.rename_input.clone())
                    .child(toolbar_btn(
                        "wf-rename-node-btn",
                        "Rename Node",
                        !is_readonly,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            let to = this.rename_input.read(cx).text().trim().to_string();
                            if to.is_empty() || to == sel_id_rename {
                                return;
                            }
                            this.apply_edit(
                                WorkflowEdit::RenameNode {
                                    from: sel_id_rename.clone(),
                                    to,
                                },
                                cx,
                            );
                        }),
                    )),
            );

            // Gate options (`AddOption`, `RemoveOption`, `MoveOption`)
            if node.kind_label == "gate" {
                let mut opts_box = div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .pb(theme.space(surco_tokens::Space::Sm))
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .child(section_heading("GATE OPTIONS", theme));

                let opt_len = node.options.len();
                for (idx, opt) in node.options.iter().enumerate() {
                    let g_up = node.id.clone();
                    let g_dn = node.id.clone();
                    let g_rm = node.id.clone();
                    let oid_up = opt.id.clone();
                    let oid_dn = opt.id.clone();
                    let oid_rm = opt.id.clone();
                    let label = format!("{}  {}", idx + 1, opt.id);
                    let target = Target::Option {
                        gate: node.id.clone(),
                        choice: Some(opt.clone()),
                    };
                    opts_box = opts_box.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(theme.surface_base())
                            .child(self.form_button(
                                &format!("wf-option-{idx}"),
                                &label,
                                target,
                                theme,
                                cx,
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(theme.space(surco_tokens::Space::Xs))
                                    .child(toolbar_btn(
                                        &format!("wf-opt-up-{idx}-{}", opt.id),
                                        "↑",
                                        idx > 0 && !is_readonly,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.apply_edit(
                                                WorkflowEdit::MoveOption {
                                                    gate: g_up.clone(),
                                                    id: oid_up.clone(),
                                                    index: idx.saturating_sub(1),
                                                },
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(toolbar_btn(
                                        &format!("wf-opt-dn-{idx}-{}", opt.id),
                                        "↓",
                                        idx + 1 < opt_len && !is_readonly,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.apply_edit(
                                                WorkflowEdit::MoveOption {
                                                    gate: g_dn.clone(),
                                                    id: oid_dn.clone(),
                                                    index: idx + 1,
                                                },
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(toolbar_btn(
                                        &format!("wf-opt-rm-{idx}-{}", opt.id),
                                        "×",
                                        !is_readonly,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.apply_edit(
                                                WorkflowEdit::RemoveOption {
                                                    gate: g_rm.clone(),
                                                    id: oid_rm.clone(),
                                                },
                                                cx,
                                            );
                                        }),
                                    )),
                            ),
                    );
                }

                panel = panel.child(opts_box.child(self.form_button(
                    "wf-add-option",
                    "Add option",
                    Target::Option {
                        gate: node.id.clone(),
                        choice: None,
                    },
                    theme,
                    cx,
                )));
            }
            panel = panel.children(self.runners_of(node, graph, theme, cx));
            panel = panel.child(section_heading("DEPENDENCIES", theme));
            for (i, dep) in node.after.iter().enumerate() {
                panel = panel.child(self.form_button(
                    &format!("wf-dependency-{i}"),
                    &format!("After {dep} · Reroute or remove"),
                    Target::Dependency {
                        node: node.id.clone(),
                        from: Some(dep.clone()),
                    },
                    theme,
                    cx,
                ));
            }
            panel = panel.child(self.form_button(
                "wf-add-dependency",
                "Add upstream node",
                Target::Dependency {
                    node: node.id.clone(),
                    from: None,
                },
                theme,
                cx,
            ));
            panel = panel.child(section_heading("ON FAILURE", theme));
            for (i, (pattern, route)) in node.failure_routes.iter().enumerate() {
                let label = match route {
                    FailureRoute::Ask => format!("{pattern} · ask"),
                    FailureRoute::Retry { max } => format!("{pattern} · retry up to {max}"),
                    FailureRoute::To { target, max } => format!("{pattern} → {target} · max {max}"),
                };
                panel = panel.child(self.form_button(
                    &format!("wf-failure-{i}"),
                    &label,
                    Target::Failure {
                        node: node.id.clone(),
                        rule: Some((pattern.clone(), route.clone())),
                    },
                    theme,
                    cx,
                ));
            }
            panel = panel.child(self.form_button(
                "wf-add-failure",
                "Add failure route",
                Target::Failure {
                    node: node.id.clone(),
                    rule: None,
                },
                theme,
                cx,
            ));
            panel = panel.child(self.properties(Some(node), &node.properties, theme, cx));
        } else {
            panel = panel
                .child(self.default_runner(graph, theme, cx))
                .child(self.properties(None, &graph.properties, theme, cx));
        }

        panel.into_any_element()
    }

    fn render_yaml_drawer(
        &self,
        ed: &CanvasRenderSnapshot,
        theme: &DesktopTheme,
    ) -> gpui::AnyElement {
        let diags = ed
            .check_view
            .as_ref()
            .map(|c| c.diagnostics.clone())
            .unwrap_or_default();

        let mut preview_col = div()
            .id("workflow-yaml-syntax-preview")
            .flex_1()
            .h_full()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Sm))
            .bg(theme.surface_base())
            .border_l_1()
            .border_color(theme.border_subtle())
            .font_family(mono_font_family())
            .text_size(theme.type_px(surco_tokens::TypeRole::Caption));

        for (idx, spans) in self
            .cached_yaml_lines
            .iter()
            .take(MAX_YAML_PREVIEW_LINES)
            .enumerate()
        {
            let mut row = div()
                .flex()
                .flex_row()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(
                    div()
                        .w(px(28.0))
                        .text_color(theme.ink_disabled())
                        .child(SharedString::from(format!("{:>3}", idx + 1))),
                );
            let mut line_runs = div().flex().flex_row();
            for sp in spans {
                let col = sp
                    .role
                    .map(|r| theme.syntax_color(r))
                    .unwrap_or_else(|| theme.ink_body());
                line_runs = line_runs.child(
                    div()
                        .text_color(col)
                        .child(SharedString::from(sp.text.clone())),
                );
            }
            row = row.child(line_runs);
            preview_col = preview_col.child(row);
        }

        let mut drawer = div()
            .h(px(YAML_DRAWER_HEIGHT_PX))
            .w_full()
            .border_t_1()
            .border_color(theme.border_subtle())
            .bg(theme.surface_subtle())
            .flex()
            .flex_col();

        if !diags.is_empty() {
            let mut diag_bar = div()
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Xs))
                .bg(theme.tone_danger_bg())
                .border_b_1()
                .border_color(theme.border_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Xxs));
            for d in diags.iter().take(3) {
                diag_bar = diag_bar.child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .text_color(theme.tone_danger_fg())
                        .child(SharedString::from(format!(
                            "[{}] {} ({})",
                            d.rule, d.message, d.fix
                        ))),
                );
            }
            drawer = drawer.child(diag_bar);
        }

        drawer
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("workflow-yaml-raw-editor")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .p(theme.space(surco_tokens::Space::Sm))
                            .child(self.yaml_input.clone()),
                    )
                    .child(preview_col),
            )
            .into_any_element()
    }
}

impl Render for WorkflowCanvasView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (theme, is_readonly, editor_opt) = {
            let s = self.store.read(cx);
            let snap = s
                .workflow_editors
                .get(&self.workflow_name)
                .map(|ed| CanvasRenderSnapshot {
                    name: ed.name.clone(),
                    place: ed.place.clone(),
                    draft_source: ed.draft_source.clone(),
                    dirty: ed.is_dirty(),
                    can_undo: !ed.undo_stack.is_empty(),
                    can_redo: !ed.redo_stack.is_empty(),
                    check_view: ed.check_view.clone(),
                    check_is_server: ed.check_is_server,
                    conflict_notice: ed.conflict_notice.clone(),
                    selected_node: ed.selected_node.clone(),
                    focus_connections: ed.focus_connections,
                    connect_from_node: ed.connect_from_node.clone(),
                    zoom: ed.zoom,
                    pan_x: ed.pan_x,
                    pan_y: ed.pan_y,
                    show_yaml_pane: ed.show_yaml_pane,
                });
            (s.theme, s.is_read_only(), snap)
        };

        let Some(ed) = editor_opt else {
            let wf_reload = self.workflow_name.clone();
            return div()
                .id("workflow-canvas-loading")
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(theme.space(surco_tokens::Space::Sm))
                .bg(theme.surface_base())
                .child(
                    div()
                        .text_size(theme.scaled(13.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(format!(
                            "Loading workflow `{}`...",
                            self.workflow_name
                        ))),
                )
                .child(toolbar_btn(
                    "wf-reload-empty",
                    "Load from Daemon",
                    true,
                    &theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.load_workflow_source(wf_reload.clone(), cx));
                    }),
                ))
                .into_any_element();
        };

        self.ensure_cached_graph(&ed.draft_source);
        if ed.show_yaml_pane {
            self.ensure_cached_yaml(&ed.draft_source);
        }
        let graph = self.cached_graph.clone();
        let toolbar = self.render_toolbar(&ed, &theme, is_readonly, cx);
        if ed.conflict_notice.is_none() && self.confirm_overwrite_armed_at.is_some() {
            self.disarm_conflict_overwrite();
        }
        let overwrite_armed_at = self.confirm_overwrite_armed_at;
        let overwrite_unlocked = overwrite_armed_at
            .is_some_and(|at| at.elapsed() >= Duration::from_millis(CONFIRMATION_ARM_LOCK_MS));
        let conflict_banner = ed.conflict_notice.as_ref().map(|msg| {
            let wf_reload = ed.name.clone();
            div()
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Sm))
                .bg(theme.tone_warning_bg())
                .border_b_1()
                .border_color(theme.tone_warning_fg())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(
                    div()
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!("Save conflict: {msg}"))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(Space::Xs))
                        .child(toolbar_btn(
                            "wf-conflict-reload",
                            "Reload",
                            true,
                            &theme,
                            cx.listener(move |this, _, _, cx| {
                                this.disarm_conflict_overwrite();
                                this.connection.update(cx, |c, cx| {
                                    c.load_workflow_source(wf_reload.clone(), cx)
                                });
                            }),
                        ))
                        .when(overwrite_armed_at.is_none(), |row| {
                            row.child(toolbar_btn(
                                "wf-conflict-overwrite",
                                "Overwrite Latest",
                                !is_readonly,
                                &theme,
                                cx.listener(|this, _, _, cx| {
                                    this.arm_conflict_overwrite(cx);
                                }),
                            ))
                        })
                        .when(overwrite_armed_at.is_some(), |row| {
                            row.child(toolbar_btn(
                                "wf-conflict-overwrite-cancel",
                                "Cancel",
                                true,
                                &theme,
                                cx.listener(|this, _, _, cx| {
                                    this.disarm_conflict_overwrite();
                                    cx.notify();
                                }),
                            ))
                            .child(toolbar_btn(
                                "wf-conflict-overwrite-confirm",
                                if overwrite_unlocked {
                                    "Confirm Overwrite"
                                } else {
                                    "Wait 0.4s..."
                                },
                                !is_readonly && overwrite_unlocked,
                                &theme,
                                cx.listener(|this, _, _, cx| {
                                    this.try_confirm_conflict_overwrite(Instant::now(), cx);
                                }),
                            ))
                        }),
                )
        });

        let canvas_surface = self.render_canvas_surface(&ed, &graph, &theme, cx);
        let inspector = self.render_inspector(&ed, &graph, &theme, is_readonly, cx);
        let yaml_drawer = ed
            .show_yaml_pane
            .then(|| self.render_yaml_drawer(&ed, &theme));

        div()
            .id("workflow-canvas-root")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if this.focus.is_focused(window) {
                    this.handle_key_down(event, window, cx);
                } else {
                    this.form_key_down(event, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &EditUndo, _, cx| {
                this.perform_undo(cx);
            }))
            .on_action(cx.listener(|this, _: &EditRedo, _, cx| {
                this.perform_redo(cx);
            }))
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.surface_base())
            .child(toolbar)
            .children(conflict_banner)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(canvas_surface)
                    .child(inspector),
            )
            .children(yaml_drawer)
            .into_any_element()
    }
}

#[derive(Clone, Copy)]
struct EdgePalette {
    arrow: Hsla,
    open: Hsla,
    thick: Hsla,
    dotted: Hsla,
}

fn paint_canvas_grid(
    bounds: Bounds<Pixels>,
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    color: Hsla,
    window: &mut Window,
) {
    let step = (24.0 * zoom).clamp(12.0, 48.0);
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 1.0 || h <= 1.0 {
        return;
    }

    let start_x = pan_x.rem_euclid(step);
    let start_y = pan_y.rem_euclid(step);
    let mut builder = PathBuilder::stroke(px(1.0));
    let mut gx = start_x;
    while gx < w {
        let mut gy = start_y;
        while gy < h {
            let p = point(px(ox + gx), px(oy + gy));
            builder.move_to(p);
            builder.line_to(point(px(ox + gx + 1.2), px(oy + gy)));
            gy += step;
        }
        gx += step;
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_workflow_edges(
    bounds: Bounds<Pixels>,
    positions: &BTreeMap<String, (f32, f32)>,
    edges: &[CanvasEdge],
    selected_node: Option<&str>,
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    palette: EdgePalette,
    window: &mut Window,
) {
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let (card_w, card_h) = scaled_node_size(zoom);

    for edge in edges {
        let (Some(&(fx, fy)), Some(&(tx, ty))) =
            (positions.get(&edge.from), positions.get(&edge.to))
        else {
            continue;
        };

        let start = point(
            px(ox + pan_x + fx * zoom + card_w),
            px(oy + pan_y + fy * zoom + card_h * 0.5),
        );
        let end = point(
            px(ox + pan_x + tx * zoom),
            px(oy + pan_y + ty * zoom + card_h * 0.5),
        );

        let touches_selected = selected_node.is_some_and(|s| s == edge.from || s == edge.to);
        let (stroke_width, color) = match edge.style {
            EdgeStyle::Arrow => (
                if touches_selected { 2.0 } else { 1.4 },
                if touches_selected {
                    palette.thick
                } else {
                    palette.arrow
                },
            ),
            EdgeStyle::Open => (1.5, palette.open),
            EdgeStyle::Thick => (2.5, palette.thick),
            EdgeStyle::Dotted => (1.6, palette.dotted),
        };

        let dx = f32::from(end.x - start.x);
        let ctrl_offset = if dx >= 20.0 {
            (dx * 0.45).clamp(24.0, 120.0 * zoom)
        } else {
            64.0 * zoom
        };
        let vertical_arc = if dx < 20.0 { -48.0 * zoom } else { 0.0 };
        let c1 = point(start.x + px(ctrl_offset), start.y + px(vertical_arc));
        let c2 = point(end.x - px(ctrl_offset), end.y + px(vertical_arc));

        let mut path_builder = PathBuilder::stroke(px((stroke_width * zoom).clamp(1.0, 3.5)));
        if edge.style == EdgeStyle::Dotted {
            path_builder = path_builder.dash_array(&[px(5.0 * zoom), px(4.0 * zoom)]);
        }
        path_builder.move_to(start);
        path_builder.cubic_bezier_to(end, c1, c2);
        if let Ok(path) = path_builder.build() {
            window.paint_path(path, color);
        }

        // Compute tangent direction at end from `c2 -> end` for accurate arrowhead angle.
        let tx_dir = f32::from(end.x - c2.x);
        let ty_dir = f32::from(end.y - c2.y);
        let len = (tx_dir * tx_dir + ty_dir * ty_dir).sqrt().max(0.001);
        let ux = tx_dir / len;
        let uy = ty_dir / len;
        let arrow_len = (ARROWHEAD_SIZE_PX * zoom).clamp(5.0, 11.0);
        let arrow_w = arrow_len * 0.55;
        let base_x = f32::from(end.x) - ux * arrow_len;
        let base_y = f32::from(end.y) - uy * arrow_len;
        let left = point(px(base_x - uy * arrow_w), px(base_y + ux * arrow_w));
        let right = point(px(base_x + uy * arrow_w), px(base_y - ux * arrow_w));

        if edge.style == EdgeStyle::Open {
            let mut chev = PathBuilder::stroke(px((1.5 * zoom).clamp(1.0, 2.5)));
            chev.move_to(left);
            chev.line_to(end);
            chev.line_to(right);
            if let Ok(path) = chev.build() {
                window.paint_path(path, color);
            }
        } else {
            let mut head = PathBuilder::fill();
            head.add_polygon(&[end, left, right], true);
            if let Ok(path) = head.build() {
                window.paint_path(path, color);
            }
        }
    }
}

fn section_heading(title: &str, theme: &DesktopTheme) -> gpui::Div {
    div()
        .text_size(theme.type_px(TypeRole::Caption))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.ink_muted())
        .child(SharedString::from(title.to_string()))
}

fn toolbar_btn(
    id: &str,
    label: &str,
    enabled: bool,
    theme: &DesktopTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let mut btn = div()
        .id(SharedString::from(id.to_string()))
        .px(theme.space(Space::Sm))
        .py(theme.space(Space::Xxs))
        .rounded(theme.radius(RadiusStep::Xs))
        .border_1()
        .border_color(theme.border_default())
        .bg(theme.surface_base())
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(if enabled {
            theme.ink_primary()
        } else {
            theme.ink_disabled()
        })
        .child(SharedString::from(label.to_string()));
    if enabled {
        btn = btn
            .cursor_pointer()
            .hover(|st| st.bg(theme.control_highlight()))
            .on_click(on_click);
    }
    btn
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::WorkflowEditorState;
    use yunta_protocol::views::WorkflowSourceView;

    const COMMENTED_WORKFLOW: &str = "\
# Top-level workflow comment preserved across edits
version: 1
description: Commented workflow for lossless canvas edits
defaults:
  runner: builder
  on_failure: { \"*\": ask }
nodes:
  # Planning agent comment
  plan:
    kind: agent
    prompt: Draft implementation plan.
    outputs: { tasks: tasks }
  # Approval gate comment
  approve:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    options:
      - { id: approve, label: Approve }
      - { id: revise, label: Revise, to: plan, max: 2 }
";

    #[test]
    fn all_twelve_workflow_edits_preserve_comments_and_parse_cleanly() {
        let view = WorkflowSourceView {
            name: "sample".to_string(),
            place: WorkflowPlace::Project,
            source: COMMENTED_WORKFLOW.to_string(),
            revision: "rev-1".to_string(),
            inputs: Vec::new(),
            gates: BTreeMap::new(),
        };
        let mut editor = WorkflowEditorState::from_source_view(view);
        assert!(editor.check_view.as_ref().is_some_and(|c| c.ok));

        // 1. AddNode
        editor
            .apply_workflow_edit(&WorkflowEdit::AddNode {
                id: "verify".to_string(),
                kind: "command".to_string(),
                detail: "test".to_string(),
            })
            .expect("AddNode");
        // 2. AddNode (temporary node to verify RemoveNode)
        editor
            .apply_workflow_edit(&WorkflowEdit::AddNode {
                id: "scratch".to_string(),
                kind: "agent".to_string(),
                detail: "Temporary node".to_string(),
            })
            .expect("AddNode scratch");
        // 3. RemoveNode
        editor
            .apply_workflow_edit(&WorkflowEdit::RemoveNode {
                id: "scratch".to_string(),
            })
            .expect("RemoveNode");
        // 4. Connect
        editor
            .apply_workflow_edit(&WorkflowEdit::Connect {
                from: "approve".to_string(),
                to: "verify".to_string(),
            })
            .expect("Connect");
        // 5. Disconnect and reconnect
        editor
            .apply_workflow_edit(&WorkflowEdit::Disconnect {
                from: "approve".to_string(),
                to: "verify".to_string(),
            })
            .expect("Disconnect");
        editor
            .apply_workflow_edit(&WorkflowEdit::Connect {
                from: "approve".to_string(),
                to: "verify".to_string(),
            })
            .expect("Reconnect");
        // 6. SetKey
        editor
            .apply_workflow_edit(&WorkflowEdit::SetKey {
                node: Some("plan".to_string()),
                key: "runner".to_string(),
                value: "planner".to_string(),
            })
            .expect("SetKey");
        // 7. RemoveKey
        editor
            .apply_workflow_edit(&WorkflowEdit::RemoveKey {
                node: Some("plan".to_string()),
                key: "runner".to_string(),
            })
            .expect("RemoveKey");
        // 8. AddOption
        editor
            .apply_workflow_edit(&WorkflowEdit::AddOption {
                gate: "approve".to_string(),
                id: "hold".to_string(),
                label: "Hold".to_string(),
                to: None,
                max: None,
            })
            .expect("AddOption");
        // 9. SetRoute
        editor
            .apply_workflow_edit(&WorkflowEdit::SetRoute {
                node: "approve".to_string(),
                option_or_failure: "hold".to_string(),
                to: "plan".to_string(),
            })
            .expect("SetRoute");
        // 10. MoveOption
        editor
            .apply_workflow_edit(&WorkflowEdit::MoveOption {
                gate: "approve".to_string(),
                id: "hold".to_string(),
                index: 1,
            })
            .expect("MoveOption");
        // 11. RemoveRoute & RemoveOption
        editor
            .apply_workflow_edit(&WorkflowEdit::RemoveRoute {
                node: "approve".to_string(),
                option_or_failure: "hold".to_string(),
            })
            .expect("RemoveRoute");
        editor
            .apply_workflow_edit(&WorkflowEdit::RemoveOption {
                gate: "approve".to_string(),
                id: "hold".to_string(),
            })
            .expect("RemoveOption");
        // 12. RenameNode
        editor
            .apply_workflow_edit(&WorkflowEdit::RenameNode {
                from: "plan".to_string(),
                to: "draft-plan".to_string(),
            })
            .expect("RenameNode");

        // All original comments survive intact.
        assert!(editor
            .draft_source
            .contains("# Top-level workflow comment preserved across edits"));
        assert!(editor.draft_source.contains("# Planning agent comment"));
        assert!(editor.draft_source.contains("# Approval gate comment"));
        assert!(editor.draft_source.contains("nodes.draft-plan.tasks"));

        let graph = build_workflow_graph(&editor.draft_source);
        assert!(graph.parse_error.is_none());
        assert_eq!(graph.nodes.len(), 3);
        assert!(graph.edges.iter().any(|e| e.style == EdgeStyle::Arrow));
        assert!(graph.edges.iter().any(|e| e.style == EdgeStyle::Open));
        assert!(graph.edges.iter().any(|e| e.style == EdgeStyle::Dotted));

        // Undo / redo roundtrip works deterministically.
        let after_rename = editor.draft_source.clone();
        editor.undo();
        assert!(editor.draft_source.contains("plan:"));
        editor.redo();
        assert_eq!(editor.draft_source, after_rename);
    }

    #[test]
    fn wide_workflow_wraps_to_max_canvas_columns_and_clears_conflict_on_place_change() {
        let mut yaml = String::from("version: 1\nnodes:\n");
        for i in 1..=8 {
            yaml.push_str(&format!("  step{i}:\n    kind: command\n    run: test\n"));
        }
        let graph = build_workflow_graph(&yaml);
        assert!(graph.parse_error.is_none());
        assert_eq!(graph.nodes.len(), 8);
        assert!(graph.nodes.iter().all(|n| n.col < MAX_CANVAS_COLUMNS));
        assert!(graph.nodes.iter().any(|n| n.row >= 1));

        let mut editor = WorkflowEditorState::from_source_view(WorkflowSourceView {
            name: "wide".to_string(),
            place: WorkflowPlace::Project,
            source: yaml,
            revision: "rev-1".to_string(),
            inputs: Vec::new(),
            gates: BTreeMap::new(),
        });
        editor.conflict_notice = Some("revision mismatch".to_string());
        editor.conflict_found_revision = Some(Some("rev-2".to_string()));
        editor.set_place(WorkflowPlace::Person);
        assert!(editor.conflict_notice.is_none());
        assert!(editor.conflict_found_revision.is_none());
        assert!(editor.revision.is_none());
    }
}
