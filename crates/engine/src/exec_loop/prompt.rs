//! Runner chain resolution, prompt file loading, `${...}` template rendering,
//! immutable-first KV-cache visit prompt compilation, handover digests, and
//! carried-note / plan / spec collection helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use yunta_contract::tools::SessionNodeKind;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::{Config, KnownCli, ProviderLookupError, RunConfig};
use yunta_domain::document::{DocumentKind, SpecDocument, TaskItem, TasksDocument};
use yunta_domain::event::{Event, EventBody, NoteKey};
use yunta_domain::expr::{eval_expr, extract_template_spans, Expr, ExprValue, MapValueEnv};
use yunta_domain::fold::RunState;
use yunta_domain::id::{
    DecisionId, GateId, NodePath, OptionId, ProviderId, RunId, RunnerName, SecretName, SessionId,
    TaskId,
};
use yunta_domain::scheduler::value_env_for_node;
use yunta_domain::workflow::{
    NodeKind, OutputType, PermissionsMode, PromptSource, ReadKind, ReadSpec, ScopeSpec, SkillRef,
};
use yunta_exec::command::run_confined_command;
use yunta_exec::prompt::{compile_visit_prompt, HandoverDigest, PromptLayers};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::NoteAnswerView;
use yunta_providers::declaration::{ProviderDeclaration, ProviderKind};
use yunta_providers::skills::{SkillLoadMode, SkillSpec};
use yunta_store::traits::BlobStore;
use yunta_store::traits::EventStore;

use crate::engine::Engine;
use crate::exec_loop::confinement::{
    build_command_confinement, host_home_dir, CommandConfinementInput,
};
use crate::exec_loop::session::SessionInvocation;
use crate::exec_loop::{
    effective_inline_limit, next_temp_nonce, short_run_id, DEFAULT_CMD_TIMEOUT_SECS,
    DEFAULT_INLINE_LIMIT_BYTES, MAX_STORED_OUTPUT_BYTES,
};
use crate::projection::decision_diff_files;
use crate::tools::session_handler::{CarriedNoteInfo, PlanDraft};
use crate::tools::validate::is_safe_tree_relative_path;
use crate::workflows::WorkflowStore;
use yunta_sandbox::confinement::expand_home_path;

/// Maximum characters kept from the last agent response inside a [`HandoverDigest`].
const HANDOVER_SUMMARY_MAX_CHARS: usize = 800;

#[derive(Debug, Clone)]
pub(crate) struct ResolvedRunner {
    pub(crate) name: String,
    pub(crate) provider_id: ProviderId,
    pub(crate) kind: ProviderKind,
    pub(crate) declaration: ProviderDeclaration,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) program_override: Option<PathBuf>,
    pub(crate) extra_args: Vec<String>,
    pub(crate) provider_env: BTreeMap<String, String>,
    /// Variable the provider process receives -> declared secret that fills it.
    pub(crate) provider_secrets: BTreeMap<String, SecretName>,
}

pub(crate) fn resolve_runner_chain(
    config: &Config,
    events: &[Event],
    node: &NodePath,
    node_runner: Option<&RunnerName>,
) -> Result<Vec<ResolvedRunner>, ProtocolError> {
    // Only the interrupted visit owns a resume override. A newer resume
    // without a runner clears it even if an older resume names one.
    let resume_override = events.iter().rposition(|e| matches!(e.body, EventBody::RunResumed { .. }))
        .and_then(|index| {
            let (before, rest) = events.split_at(index);
            let EventBody::RunResumed {runner_override: Some(name)} = &rest.first()?.body else {return None};
            if rest.iter().any(|event| matches!(&event.body, EventBody::NodeFinished {node: completed, ..} if completed == node)) {
                return None;
            }
            let owner = before.iter().rev().find_map(|e| match &e.body {
                EventBody::SessionOpened { node, .. } | EventBody::NodeStarted { node, .. } => Some(node),
                _ => None,
            });
            (owner == Some(node)).then(|| name.clone())
        });

    let mut names: Vec<RunnerName> = Vec::new();
    if let Some(ov) = resume_override {
        names.push(ov);
    }
    if let Some(primary) = node_runner {
        if !names.contains(primary) {
            names.push(primary.clone());
        }
    }
    let mut seeded_default_runner = false;
    if names.is_empty() {
        if let Some(first) = config.run.runners.keys().next() {
            names.push(first.clone());
        } else {
            let default_rn = RunnerName::parse(KnownCli::DEFAULT.profile().id).map_err(|err| {
                ProtocolError::invalid(
                    "unknown_provider",
                    format!("default provider identifier is invalid: {err}"),
                )
            })?;
            names.push(default_rn);
            seeded_default_runner = true;
        }
    }

    // Expand `fallback` chains without cycles.
    let mut expanded = Vec::new();
    let mut seen = BTreeSet::new();
    let mut queue = std::collections::VecDeque::from(names);
    while let Some(rn) = queue.pop_front() {
        if !seen.insert(rn.clone()) {
            continue;
        }
        if let Some(rc) = config.run.runners.get(&rn) {
            for fb in &rc.fallback {
                if !seen.contains(fb) {
                    queue.push_back(fb.clone());
                }
            }
            expanded.push(resolve_single_runner(
                rn.as_str(),
                &rc.provider,
                rc.model.clone(),
                rc.effort.clone(),
                config,
            )?);
        } else {
            let pid = ProviderId::parse(rn.as_str()).map_err(|_| {
                ProtocolError::invalid(
                    "unknown_provider",
                    format!(
                        "runner `{rn}` is not a configured runner or valid provider identifier"
                    ),
                )
            })?;
            let display_name = if seeded_default_runner {
                "default"
            } else {
                rn.as_str()
            };
            expanded.push(resolve_single_runner(
                display_name,
                &pid,
                None,
                None,
                config,
            )?);
        }
    }
    Ok(expanded)
}

fn resolve_single_runner(
    name: &str,
    provider_id: &ProviderId,
    model: Option<String>,
    effort: Option<String>,
    config: &Config,
) -> Result<ResolvedRunner, ProtocolError> {
    let resolved = config
        .host.resolve_provider_config(provider_id)
        .map_err(|err| match err {
            ProviderLookupError::UnknownProvider(id) => ProtocolError::invalid(
                "unknown_provider",
                format!("provider `{id}` is not configured and is not a built-in CLI"),
            ),
            ProviderLookupError::AmbiguousCliGateway { cli, profiles } => ProtocolError::invalid(
                "ambiguous_cli_gateway_binding",
                format!(
                    "built-in CLI `{cli}` has multiple gateway-bound profiles ({}); reference a profile explicitly",
                    profiles.join(", ")
                ),
            ),
        })?;
    let (canonical_id, pcfg) = match resolved {
        Some((cid, cfg)) => (cid.clone(), Some(cfg)),
        None => (provider_id.clone(), None),
    };
    let decl = ProviderDeclaration::resolve_checked(canonical_id.as_str(), pcfg)
        .map_err(|msg| ProtocolError::invalid("unknown_provider", msg))?;
    let mut program_override = None;
    let mut extra_args = Vec::new();
    let mut provider_env = BTreeMap::new();
    let mut provider_secrets = BTreeMap::new();
    if let Some(pcfg) = pcfg {
        if let Some((prog, rest)) = pcfg.launch_command().split_first() {
            if !prog.trim().is_empty() {
                program_override = Some(PathBuf::from(prog));
                extra_args = rest.to_vec();
            }
        }
        provider_env = pcfg.env.clone();
        provider_secrets = pcfg.secrets.clone();
    }
    let kind = decl.kind;
    Ok(ResolvedRunner {
        name: name.to_string(),
        provider_id: canonical_id,
        kind,
        declaration: decl,
        model,
        effort,
        program_override,
        extra_args,
        provider_env,
        provider_secrets,
    })
}

fn value_env_for_task(
    state: &RunState,
    checked: &CheckedWorkflow,
    node: Option<&NodePath>,
    current_task: Option<&TaskItem>,
) -> MapValueEnv {
    let node_id = node.map(NodePath::leaf);
    let mut env = value_env_for_node(state, checked, node_id.as_ref());
    if let Some(task) = current_task {
        env.values
            .insert("task.files".to_string(), ExprValue::Paths(task.files()));
        env.values.insert(
            "task.id".to_string(),
            ExprValue::Text(task.id.as_str().to_string()),
        );
    }
    env
}

pub(crate) fn load_and_render_prompt(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    checked: &CheckedWorkflow,
    node: Option<&NodePath>,
    prompt: Option<&(yunta_domain::yaml::SourceSpan, PromptSource)>,
    current_task: Option<&TaskItem>,
) -> Result<String, String> {
    let raw = match prompt {
        Some((_, PromptSource::Inline(s))) => s.clone(),
        Some((_, PromptSource::File(rel))) => load_prompt_file(engine, run_id, node, rel)
            .unwrap_or_else(|| format!("Complete node instructions from `{rel}`.")),
        None => "Complete the requested work according to the session contract.".to_string(),
    };
    render_prompt_templates_strict(&raw, state, checked, node, current_task)
}

fn load_prompt_file(
    engine: &Engine,
    run_id: &RunId,
    node: Option<&NodePath>,
    rel: &str,
) -> Option<String> {
    if let Some(call_path) = node.and_then(NodePath::parent) {
        if let Some(recorded) = engine.call_prompt_file_blob(run_id, &call_path, rel) {
            return Some(recorded);
        }
        // Never fall back to the root workflow's prompt directory for a sub-workflow node.
        let wf_path = engine.call_workflow_path(run_id, &call_path);
        return load_prompt_file_for_workflow(engine, wf_path.as_deref(), rel);
    }
    let wf_path = engine.run_workflow_path(run_id);
    load_prompt_file_for_workflow(engine, wf_path.as_deref(), rel)
}

fn load_prompt_file_for_workflow(
    engine: &Engine,
    wf_path: Option<&Path>,
    rel: &str,
) -> Option<String> {
    if let Some(wf_path) = wf_path {
        let base = WorkflowStore::prompt_base_dir(wf_path);
        if !engine.is_remote_mode() && wf_path.starts_with(engine.person_root()) {
            // Trusted local person-scope workflow: reject `..` and absolute escapes lexically,
            // while permitting symlinked personal prompt repositories under `base`.
            if let Ok(candidate) = crate::workflows::resolve_lexical_relative_path(&base, rel) {
                if candidate.is_file() {
                    if let Ok(text) = std::fs::read_to_string(&candidate) {
                        return Some(text);
                    }
                }
            }
        } else if let Ok(text) = crate::workflows::read_confined_text_file(&base, rel) {
            return Some(text);
        }
    }
    if let Ok(proj_yunta) =
        crate::workflows::ensure_no_symlink_escape_under(engine.project_root(), &[".yunta"])
    {
        if let Ok(text) = crate::workflows::read_confined_text_file(&proj_yunta, rel) {
            return Some(text);
        }
    }
    if let Ok(text) = crate::workflows::read_confined_text_file(engine.project_root(), rel) {
        return Some(text);
    }
    None
}

pub(crate) fn render_prompt_templates_strict(
    raw: &str,
    state: &RunState,
    checked: &CheckedWorkflow,
    node: Option<&NodePath>,
    current_task: Option<&TaskItem>,
) -> Result<String, String> {
    let spans = extract_template_spans(raw)
        .map_err(|e| format!("invalid prompt template expression: {e}"))?;
    if spans.is_empty() {
        return Ok(raw.to_string());
    }
    let env = value_env_for_task(state, checked, node, current_task);
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    for (open_start, close_end, expr) in spans {
        if let Some(before) = raw.get(cursor..open_start) {
            out.push_str(before);
        }
        let span_text = raw.get(open_start..close_end).unwrap_or("${...}");
        // A direct input reference renders the raw supplied text (e.g. JSON documents),
        // while expressions such as `count(inputs.issues)` use the typed value from the scheduler.
        let replacement = match &expr {
            Expr::Ref(path) if path.root == "inputs" && path.segments.len() == 1 => {
                let found = path.segments.first().and_then(|name| {
                    state.inputs.get(name).or_else(|| {
                        let key = yunta_domain::id::InputName::parse(name).ok()?;
                        checked.workflow.inputs.get(&key)?.default.as_ref()
                    })
                });
                match found {
                    Some(v) => v.clone(),
                    None if path.optional => String::new(),
                    None => {
                        return Err(format!("unresolved template reference `{span_text}`"));
                    }
                }
            }
            _ => match eval_expr(&expr, &env) {
                Ok(Some(val)) => format_expr_val(val),
                Ok(None) => {
                    if matches!(&expr, Expr::Ref(path) if path.optional) {
                        String::new()
                    } else {
                        return Err(format!("unresolved template reference `{span_text}`"));
                    }
                }
                Err(err) => {
                    return Err(format!(
                        "template expression `{span_text}` evaluation failed: {err}"
                    ));
                }
            },
        };
        out.push_str(&replacement);
        cursor = close_end;
    }
    if let Some(tail) = raw.get(cursor..) {
        out.push_str(tail);
    }
    Ok(out)
}

fn format_expr_val(v: ExprValue) -> String {
    match v {
        ExprValue::Text(s) => s,
        ExprValue::Int(i) | ExprValue::DocumentCount(i) => i.to_string(),
        ExprValue::Bool(b) => b.to_string(),
        ExprValue::Absent => String::new(),
        ExprValue::Paths(items) | ExprValue::ListText(items) => items.join(", "),
    }
}

pub(crate) fn build_system_rules(offered: &[yunta_contract::tools::ToolSpec]) -> String {
    let mut out = String::from(
        "You are operating inside a confined Yunta workflow session. Follow the declared contract, \
         use the `yunta` MCP tools to submit structured outputs, check criteria, or answer notes, \
         and stay strictly inside your allowed write scope.\n\nOffered Yunta tools:\n",
    );
    for t in offered {
        out.push_str(&format!("- `{}`: {}\n", t.name, t.description));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParkedResumeCandidate {
    pub(crate) session_id: SessionId,
    pub(crate) provider: ProviderId,
    pub(crate) model: String,
    pub(crate) requested_model: Option<String>,
    pub(crate) runner_name: Option<RunnerName>,
    pub(crate) resume_handle: Option<String>,
}

/// Builds a concise follow-up turn prompt delivered into a natively resumed session
/// after a parked decision resolves.
pub(crate) fn build_parked_resume_turn_prompt(inv: &SessionInvocation) -> String {
    let mut out = format!("## Resumed Visit `{}` (visit #{})\n", inv.node, inv.visit);
    if !inv.decision_resolutions.is_empty() {
        out.push_str("\n### Person Decision Responses\n");
        for line in &inv.decision_resolutions {
            out.push_str(&format!("- {line}\n"));
        }
    }
    if !inv.carried_notes.is_empty() {
        out.push_str("\n### Carried Person Notes (answer each via `answer_note`)\n");
        for n in &inv.carried_notes {
            out.push_str(&format!(
                "- Note #{} on `{}`: {}\n",
                n.index, n.part, n.text
            ));
            if let Some(ex) = &n.excerpt {
                out.push_str(&format!("  ```\n{ex}\n  ```\n"));
            }
        }
    }
    out.push_str(
        "\nContinue your visit using the person's decision response above and complete the work.\n",
    );
    out
}

/// Recovers the parked session metadata (provider, model, and durable `resume_handle`)
/// Restricts `events` to the current invocation of `node`'s enclosing `kind: call` frame
/// (if any) so repeatable or re-routed calls never inherit prior invocation session state.
fn events_for_active_invocation<'a>(events: &'a [Event], node: &NodePath) -> &'a [Event] {
    let Some(call_path) = node.parent() else {
        return events;
    };
    let start_idx = events
        .iter()
        .rposition(|ev| {
            matches!(
                &ev.body,
                EventBody::CallEntered { node: entered, .. } if entered == &call_path
            )
        })
        .unwrap_or(0);
    events.get(start_idx..).unwrap_or(&[])
}

/// Finds the latest parked session candidate matching `(node, task_id)` whose
/// for a node visit resuming after a resolved parked decision.
pub(crate) fn find_parked_resume_candidate(
    events: &[Event],
    node: &NodePath,
    task_id: Option<&TaskId>,
) -> Option<ParkedResumeCandidate> {
    let events = events_for_active_invocation(events, node);
    struct SessionMeta {
        node: NodePath,
        task: Option<TaskId>,
        provider: ProviderId,
        model: String,
        requested_model: Option<String>,
        runner_name: Option<RunnerName>,
        resume_handle: Option<String>,
    }

    let mut sessions: BTreeMap<SessionId, SessionMeta> = BTreeMap::new();
    let mut active_tasks_by_node: BTreeMap<NodePath, BTreeSet<TaskId>> = BTreeMap::new();
    let mut open_parked: BTreeMap<
        DecisionId,
        (yunta_domain::event::DecisionKind, NodePath, SessionId),
    > = BTreeMap::new();
    let mut candidate: Option<ParkedResumeCandidate> = None;

    for ev in events {
        match &ev.body {
            EventBody::NodeStarted { node: snode, .. } => {
                active_tasks_by_node.remove(snode);
            }
            EventBody::TaskStarted {
                node: tnode, task, ..
            } => {
                active_tasks_by_node
                    .entry(tnode.clone())
                    .or_default()
                    .insert(task.clone());
            }
            EventBody::TaskClosed {
                node: tnode, task, ..
            } => {
                if let Some(set) = active_tasks_by_node.get_mut(tnode) {
                    set.remove(task);
                }
                if tnode == node && task_id == Some(task) {
                    candidate = None;
                }
            }
            EventBody::NodeFinished { node: fnode, .. }
            | EventBody::NodeFailed { node: fnode, .. } => {
                active_tasks_by_node.remove(fnode);
                if fnode == node {
                    candidate = None;
                }
            }
            EventBody::NodeRouted { .. } => {
                candidate = None;
            }
            EventBody::SessionOpened {
                session,
                node: snode,
                task,
                provider,
                model,
                requested_model,
                runner_name,
                resume_handle,
                ..
            } => {
                let current_task = task.clone().or_else(|| {
                    active_tasks_by_node
                        .get(snode)
                        .filter(|set| set.len() == 1)
                        .and_then(|set| set.iter().next().cloned())
                });
                let clean_handle = resume_handle
                    .as_deref()
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .map(str::to_string);
                sessions.insert(
                    session.clone(),
                    SessionMeta {
                        node: snode.clone(),
                        task: current_task.clone(),
                        provider: provider.clone(),
                        model: model.clone(),
                        requested_model: requested_model.clone(),
                        runner_name: runner_name.clone(),
                        resume_handle: clean_handle,
                    },
                );
                if snode == node && (task_id.is_none() || current_task.as_ref() == task_id) {
                    // A new session has already started for this node/task after any earlier resolution.
                    candidate = None;
                }
            }
            EventBody::SessionModelResolved { session, model } => {
                if let Some(meta) = sessions.get_mut(session) {
                    meta.model = model.clone();
                }
                if let Some(c) = candidate.as_mut() {
                    if &c.session_id == session {
                        c.model = model.clone();
                    }
                }
            }
            EventBody::SessionClosed {
                session,
                resume_handle: Some(handle),
                ..
            } => {
                let trimmed = handle.trim();
                if !trimmed.is_empty() {
                    if let Some(meta) = sessions.get_mut(session) {
                        meta.resume_handle = Some(trimmed.to_string());
                    }
                    if let Some(c) = candidate.as_mut() {
                        if &c.session_id == session {
                            c.resume_handle = Some(trimmed.to_string());
                        }
                    }
                }
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind:
                    kind @ (yunta_domain::event::DecisionKind::Questions
                    | yunta_domain::event::DecisionKind::Scope
                    | yunta_domain::event::DecisionKind::Contest
                    | yunta_domain::event::DecisionKind::JudgeChange
                    | yunta_domain::event::DecisionKind::Reopen),
                node: dnode,
                parked_session: Some(sess),
                ..
            } => {
                open_parked.insert(decision.clone(), (*kind, dnode.clone(), sess.clone()));
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } => {
                if let Some((kind, dnode, sess)) = open_parked.remove(decision) {
                    if let Some(meta) = sessions.get(&sess) {
                        let same_node = &dnode == node || &meta.node == node;
                        let same_task = task_id.is_none() || meta.task.as_ref() == task_id;
                        if same_node && same_task {
                            if kind == yunta_domain::event::DecisionKind::Reopen
                                && option.as_str() != "keep"
                            {
                                // Reopen routed back to an earlier gate/node; never resume pre-reopen session.
                                candidate = None;
                            } else {
                                candidate = Some(ParkedResumeCandidate {
                                    session_id: sess,
                                    provider: meta.provider.clone(),
                                    model: meta.model.clone(),
                                    requested_model: meta.requested_model.clone(),
                                    runner_name: meta.runner_name.clone(),
                                    resume_handle: meta.resume_handle.clone(),
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    candidate
}

/// Restores durable per-visit tool state (`accepted_outputs`, `accepted_tasks`, `accepted_spec`,
/// `answered_notes`, and `posted_findings`) recorded before a visit parked so resumed closing
/// judgment does not reject outputs or `plan: self` plans already accepted earlier in the visit.
pub(crate) fn hydrate_parked_tool_state<B: yunta_store::traits::BlobStore>(
    blobs: &B,
    events: &[Event],
    node: &NodePath,
    task_id: Option<&TaskId>,
    declared_outputs: &BTreeMap<yunta_domain::id::OutputName, OutputType>,
    plan_self: bool,
    contested: BTreeSet<String>,
) -> crate::tools::session_handler::SessionToolState {
    use serde_json::json;
    use yunta_domain::document::{
        DocumentKind, FindingsDocument, RecommendationDocument, SpecDocument, TasksDocument,
    };

    let mut state = crate::tools::session_handler::SessionToolState {
        contested,
        ..Default::default()
    };
    let mut start_idx = 0usize;
    for (idx, ev) in events.iter().enumerate() {
        match &ev.body {
            EventBody::NodeFinished { node: ev_node, .. }
            | EventBody::NodeFailed { node: ev_node, .. }
                if ev_node == node =>
            {
                start_idx = idx + 1;
            }
            EventBody::NodeRouted { .. } => {
                start_idx = idx + 1;
            }
            EventBody::TaskClosed {
                node: ev_node,
                task,
                ..
            } if ev_node == node && task_id == Some(task) => {
                start_idx = idx + 1;
            }
            _ => {}
        }
    }

    for ev in events.get(start_idx..).unwrap_or(&[]) {
        match &ev.body {
            EventBody::DocumentAccepted {
                node: ev_node,
                output,
                doc_kind,
                digest,
                origin_seq,
                ..
            } if ev_node == node => match doc_kind {
                DocumentKind::Tasks => {
                    if let Ok(bytes) = blobs.get(digest) {
                        if let Ok(doc) = serde_json::from_slice::<TasksDocument>(&bytes) {
                            let task_ids: Vec<&str> =
                                doc.tasks.iter().map(|t| t.id.as_str()).collect();
                            let summary = json!({
                                "digest": digest.as_str(),
                                "tasks": task_ids,
                            });
                            state.accepted_tasks = Some(doc);
                            state.accepted_tasks_digest = Some(digest.clone());
                            state.accepted_tasks_origin = Some(origin_seq.unwrap_or(ev.seq.get()));
                            if declared_outputs.contains_key(output) || plan_self {
                                state.accepted_outputs.insert(output.clone(), summary);
                            }
                        }
                    }
                }
                DocumentKind::Spec => {
                    if let Ok(bytes) = blobs.get(digest) {
                        if let Ok(doc) = serde_json::from_slice::<SpecDocument>(&bytes) {
                            state.accepted_spec = Some(doc);
                            state.accepted_spec_digest = Some(digest.clone());
                            state.accepted_spec_origin = Some(origin_seq.unwrap_or(ev.seq.get()));
                        }
                    }
                    if declared_outputs.contains_key(output) {
                        state
                            .accepted_outputs
                            .insert(output.clone(), json!(digest.as_str()));
                    }
                }
                DocumentKind::Recommendation => {
                    if declared_outputs.contains_key(output) {
                        if let Ok(bytes) = blobs.get(digest) {
                            if let Ok(doc) =
                                serde_json::from_slice::<RecommendationDocument>(&bytes)
                            {
                                let gates_map: BTreeMap<String, String> = doc
                                    .gates
                                    .iter()
                                    .map(|(g, r)| {
                                        (g.as_str().to_string(), r.option.as_str().to_string())
                                    })
                                    .collect();
                                state.accepted_outputs.insert(
                                    output.clone(),
                                    json!({
                                        "digest": digest.as_str(),
                                        "gates": gates_map,
                                    }),
                                );
                            }
                        }
                    }
                }
                DocumentKind::Findings => {
                    if declared_outputs.contains_key(output) {
                        if let Ok(bytes) = blobs.get(digest) {
                            if let Ok(doc) = serde_json::from_slice::<FindingsDocument>(&bytes) {
                                let finding_ids: Vec<&str> =
                                    doc.findings.iter().map(|f| f.id.as_str()).collect();
                                state.accepted_outputs.insert(
                                    output.clone(),
                                    json!({
                                        "digest": digest.as_str(),
                                        "findings": finding_ids,
                                    }),
                                );
                            }
                        }
                    }
                }
                DocumentKind::Text => {
                    if declared_outputs.contains_key(output) {
                        if let Ok(bytes) = blobs.get(digest) {
                            if let Ok(text) = String::from_utf8(bytes) {
                                state.accepted_outputs.insert(output.clone(), json!(text));
                            }
                        }
                    }
                }
                DocumentKind::Questions => {
                    if declared_outputs.contains_key(output) {
                        state
                            .accepted_outputs
                            .insert(output.clone(), json!(digest.as_str()));
                    }
                }
            },
            EventBody::NoteAnswered { note, .. } => {
                state.answered_notes.insert(note.clone());
            }
            EventBody::FindingPosted {
                id, node: ev_node, ..
            } if ev_node == node => {
                state.posted_findings.insert(id.clone());
            }
            EventBody::FindingWithdrawn { id, .. } => {
                state.posted_findings.remove(id);
            }
            _ => {}
        }
    }
    state
}

/// Share contracts, not the implementation instructions for unrelated workers.
/// Explicit workflow context reads remain authoritative and complete.
fn relevant_plan(plan: &TasksDocument, task: Option<&TaskItem>) -> String {
    let Some(task) = task else {
        return serde_json::to_string(plan).unwrap_or_default();
    };
    let mut relevant = plan.clone();
    relevant.tasks.retain(|t| task.depends_on.contains(&t.id));
    relevant.shapes.retain(|s| {
        s.owner == task.id || task.depends_on.contains(&s.owner) || task.uses.contains(&s.name)
    });
    serde_json::to_string(&relevant).unwrap_or_default()
}

/// A completed planning visit supplies an editable draft for that same output.
/// It does not satisfy submit, approval, shape, or base validation on a new visit.
pub(super) fn prior_plan_output(
    inv: &SessionInvocation,
    events: &[Event],
) -> Option<(String, BoundDocument)> {
    // Projected state uses local names. Publications in the log use full paths.
    let prior = inv
        .state
        .nodes
        .get(&NodePath::from_node(&inv.node.leaf()))?;
    let mut outputs = inv
        .declared_outputs
        .iter()
        .filter(|(_, ty)| matches!(ty, OutputType::Document(DocumentKind::Tasks)));
    let (name, _) = outputs.next()?;
    if outputs.next().is_some() || prior.last_finished_visit? >= inv.visit {
        return None;
    }
    let digest = prior.outputs.get(name)?.get("digest")?.as_str()?;
    let source = PlanSource::NodeOutput(inv.node.clone(), name.clone());
    let published = frame_documents(events, inv.node.parent().as_ref())
        .into_iter()
        .find(|d| {
            d.kind == DocumentKind::Tasks && d.source == source && d.digest.as_str() == digest
        })?;
    Some((name.to_string(), published))
}

pub(crate) fn task_effort(
    runner: &ResolvedRunner,
    task: Option<&TaskItem>,
    repair: bool,
) -> Option<String> {
    let (Some("adaptive"), Some(cli)) = (runner.effort.as_deref(), runner.declaration.builtin)
    else {
        // Custom profiles own their effort vocabulary, including a literal "adaptive".
        return runner.effort.clone();
    };
    let t = task?;
    let levels = cli.profile().efforts;
    let level =
        if repair || !t.invariants.is_empty() || t.depends_on.len() > 1 || t.unproven.is_some() {
            "high"
        } else if t.scope.len() == 1
            && t.criteria.len() == 1
            && t.changes.len() <= 1
            && !t.scope.iter().any(|s| s.contains(['*', '?', '[']))
        {
            "low"
        } else {
            "medium"
        };
    levels.contains(&level).then(|| level.to_string())
}

pub(crate) fn build_compiled_visit_prompt(
    inv: &SessionInvocation,
    draft: Option<&PlanDraft>,
    compiled_knowledge: &str,
    handover: Option<&HandoverDigest>,
) -> (String, BTreeMap<String, u64>) {
    // System rules are delivered once via `SessionSpec.system_prompt` (honored by Claude,
    // Codex, and ACP drivers), so leave `stable_rules` empty here to avoid duplicating them.
    let stable_rules = String::new();
    let repo_agents =
        crate::workflows::read_confined_text_file(&inv.tree, "AGENTS.md").unwrap_or_default();
    let shared_plan = inv
        .accepted_plan
        .as_ref()
        .map(|p| relevant_plan(p, inv.current_task.as_ref()))
        .map(|j| format!("## Accepted Plan\n```json\n{j}\n```"))
        .unwrap_or_default();

    let mut volatile = String::new();
    volatile.push_str(&format!(
        "## Visit `{}` (visit #{})\n\n",
        inv.node, inv.visit
    ));
    if let Some(req) = inv.state.inputs.get("request") {
        volatile.push_str(&format!("### Request\n{req}\n\n"));
    }
    volatile.push_str(&inv.prompt_body);
    if let Some(feedback) = &inv.recovered_feedback {
        volatile.push_str("\nRecovered checkout needs correction.\n");
        volatile.push_str(feedback);
    }
    if let Some(PlanDraft {
        output,
        digest,
        value,
    }) = draft
    {
        if Some(digest) != inv.accepted_plan_digest.as_ref() {
            volatile.push_str(&format!("\n### Previous output `{output}`\n{value}\n"));
        }
        volatile.push_str(&format!("\nReview the prior plan for `{output}` against the current request and gates. Use `patch_submission` with base_digest and a path or task_id for the first edit, or submit a full replacement. Every revision is validated.\nDraft base digest: {digest}\n"));
    }
    volatile.push('\n');

    if !inv.declared_outputs.is_empty() {
        volatile.push_str("\n### Declared Outputs (submit via `submit`)\n");
        for (name, ty) in &inv.declared_outputs {
            let label = match ty {
                OutputType::Text => "text".to_string(),
                OutputType::Int => "int".to_string(),
                OutputType::Bool => "bool".to_string(),
                OutputType::Paths => "paths".to_string(),
                OutputType::Document(kind) => match kind {
                    DocumentKind::Tasks => "tasks",
                    DocumentKind::Spec => "spec",
                    DocumentKind::Findings => "findings",
                    DocumentKind::Questions => "questions",
                    DocumentKind::Recommendation => "recommendation",
                    DocumentKind::Text => "text",
                }
                .to_string(),
            };
            volatile.push_str(&format!("- `{name}`: {label}\n"));
        }
    }
    if !inv.recommended_gate_menus.is_empty() {
        volatile.push_str("\n### Gate Menus for Recommendation\n");
        for (gate, opts) in &inv.recommended_gate_menus {
            let list: Vec<&str> = opts.iter().map(|o| o.as_str()).collect();
            volatile.push_str(&format!("- `{gate}`: [{}]\n", list.join(", ")));
        }
    }
    if inv.permissions == PermissionsMode::Edit || inv.node_kind == SessionNodeKind::Tasks {
        volatile.push_str("\n### Session Limits\n");
        volatile.push_str(&format!(
            "- Allowed write scope: {}\n",
            inv.scope_patterns.join(", ")
        ));
        if !inv.state.config.judges.is_empty() {
            volatile.push_str(&format!(
                "- Protected judges: {}\n",
                inv.state.config.judges.join(", ")
            ));
        }
        if !inv.state.config.guards.is_empty() {
            let guards: Vec<&str> = inv.state.config.guards.iter().map(|g| g.as_str()).collect();
            volatile.push_str(&format!("- Project guards: {}\n", guards.join(", ")));
        }
        if !inv.state.config.commands.is_empty() {
            let cmds: Vec<String> = inv
                .state
                .config
                .commands
                .iter()
                .map(|(k, v)| format!("`{k}` (`{}`)", v.cmd))
                .collect();
            volatile.push_str(&format!("- Project commands: {}\n", cmds.join(", ")));
        }
    }

    let mut assigned_bytes = 0;
    if let Some(task) = &inv.current_task {
        if let Ok(tj) = serde_json::to_string(task) {
            assigned_bytes = tj.len();
            volatile.push_str(&format!(
                "\n### Current Task (`{}`)\n```json\n{tj}\n```\n",
                task.id
            ));
        }
    }
    if !inv.context_sections.is_empty() {
        volatile.push_str("\n### Context\n");
        volatile.push_str(&inv.context_sections);
        volatile.push('\n');
    }
    if !inv.decision_resolutions.is_empty() {
        volatile.push_str("\n### Person Decision Responses\n");
        for line in &inv.decision_resolutions {
            volatile.push_str(&format!("- {line}\n"));
        }
    }
    if !inv.carried_notes.is_empty() {
        volatile.push_str("\n### Carried Person Notes (answer each via `answer_note`)\n");
        for n in &inv.carried_notes {
            volatile.push_str(&format!(
                "- Note #{} on `{}`: {}\n",
                n.index, n.part, n.text
            ));
            if let Some(ex) = &n.excerpt {
                volatile.push_str(&format!("  ```\n{ex}\n  ```\n"));
            }
        }
    }
    if let Some(hd) = handover {
        volatile.push('\n');
        volatile.push_str(&hd.render_markdown());
    }

    let parts = [
        ("knowledge", compiled_knowledge.len()),
        ("repository", repo_agents.len()),
        ("plan", shared_plan.len()),
        ("assignment", assigned_bytes),
        ("context", inv.context_sections.len()),
    ]
    .into_iter()
    .filter(|(_, bytes)| *bytes > 0)
    .map(|(k, v)| (k.to_owned(), v as u64))
    .collect();
    (
        compile_visit_prompt(&PromptLayers {
            stable_rules,
            org_knowledge: compiled_knowledge.to_string(),
            repo_context: repo_agents,
            shared_plan,
            volatile_visit: volatile,
        }),
        parts,
    )
}

pub(crate) fn build_handover_digest(
    engine: &Engine,
    inv: &SessionInvocation,
    previous_runner: &str,
    reason: &str,
    green_criteria: &[String],
    red_criteria: &[String],
    last_turn: &str,
) -> HandoverDigest {
    let ignored_markers = yunta_sandbox::bwrap::active_markers_under(&inv.tree);
    let audit = engine
        .workspace()
        .audit_tree_excluding(&inv.tree, &inv.base_commit, &[], &ignored_markers, true)
        .unwrap_or_default();
    let mut touched = audit.modified_files;
    touched.extend(audit.untracked_files);
    let open_notes = inv
        .carried_notes
        .iter()
        .map(|n| format!("#{} ({}): {}", n.index, n.part, n.text))
        .collect();
    let summary: String = last_turn
        .trim()
        .chars()
        .take(HANDOVER_SUMMARY_MAX_CHARS)
        .collect();
    HandoverDigest {
        previous_runner: previous_runner.to_string(),
        reason: reason.to_string(),
        diff_stat: audit.diff_stat,
        touched_files: touched,
        green_criteria: green_criteria.to_vec(),
        red_criteria: red_criteria.to_vec(),
        open_notes,
        last_turn_summary: summary,
    }
}

pub(crate) fn resolve_scope_patterns(
    scope: Option<&ScopeSpec>,
    config: &RunConfig,
    run_changed: &[String],
) -> Vec<String> {
    match scope {
        Some(ScopeSpec::Globs(g)) => g.clone(),
        Some(ScopeSpec::Tree) | None => vec!["**".to_string()],
        Some(ScopeSpec::Run) => run_changed.to_vec(),
        Some(ScopeSpec::TestPaths) => {
            if config.workspace.test_paths.is_empty() {
                vec!["tests/**".to_string()]
            } else {
                config.workspace.test_paths.clone()
            }
        }
    }
}

pub(crate) fn collect_recommended_gate_menus(
    wf: &yunta_domain::workflow::Workflow,
    node_name: &str,
) -> BTreeMap<GateId, BTreeSet<OptionId>> {
    let mut out = BTreeMap::new();
    for (nid, node) in &wf.nodes {
        if let NodeKind::Gate(g) = &node.kind {
            if g.recommended_by
                .as_ref()
                .is_some_and(|(_, rec)| rec.as_str() == node_name)
            {
                if let Ok(gid) = GateId::parse(nid.as_str()) {
                    let opts: BTreeSet<OptionId> = g.options.iter().map(|o| o.id.clone()).collect();
                    out.insert(gid, opts);
                }
            }
        }
    }
    out
}

/// Canonical producer identity for a resolved `TasksDocument` (either a node's output
/// or a forwarded sub-workflow input) so byte-identical sibling plans remain distinguishable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanSource {
    NodeOutput(NodePath, yunta_domain::id::OutputName),
    CallInput(String),
}

impl PlanSource {
    /// Derives the exact [`PlanSource`] from a `tasks.plan` reference string within `call_prefix`.
    pub(crate) fn from_plan_ref(call_prefix: Option<&NodePath>, plan_ref: &str) -> Option<Self> {
        let trimmed = plan_ref.trim().trim_end_matches('?');
        if let Some(in_name) = trimmed.strip_prefix("inputs.") {
            return Some(Self::CallInput(in_name.to_string()));
        }
        let (ref_node, ref_out) = trimmed.strip_prefix("nodes.")?.split_once('.')?;
        let nid = yunta_domain::id::NodeId::parse(ref_node).ok()?;
        let out = yunta_domain::id::OutputName::parse(ref_out).ok()?;
        let full_src = match call_prefix {
            Some(cp) => cp.join(&nid),
            None => NodePath::from_node(&nid),
        };
        Some(Self::NodeOutput(full_src, out))
    }
}

/// Publication and original submitter of one document available in a workflow
/// invocation. A call export has a new publication and the same origin.
#[derive(Clone, Debug)]
pub(super) struct BoundDocument {
    pub source: PlanSource,
    pub kind: DocumentKind,
    pub seq: u64,
    pub digest: yunta_domain::id::Digest,
    pub session: Option<SessionId>,
    pub origin: Option<u64>,
}

impl BoundDocument {
    pub fn identity(&self) -> (yunta_domain::id::Digest, u64) {
        (self.digest.clone(), self.origin.unwrap_or(self.seq))
    }

    pub fn load<T: serde::de::DeserializeOwned>(&self, engine: &Engine) -> Result<T, String> {
        let bytes = engine
            .blobs()
            .get(&self.digest)
            .map_err(|_| format!("Missing task document {}", self.digest))?;
        if yunta_domain::id::Digest::of_bytes(&bytes) != self.digest {
            return Err(format!("Corrupt task document {}", self.digest));
        }
        serde_json::from_slice(&bytes).map_err(|_| format!("Invalid task document {}", self.digest))
    }
}

/// Select by source and publication before loading bytes. A failed visit
/// cannot publish a draft. A new invocation evicts its earlier exports.
pub(super) fn frame_documents(events: &[Event], prefix: Option<&NodePath>) -> Vec<BoundDocument> {
    let published = super::published_documents(events);
    let mut bindings = Vec::<BoundDocument>::new();
    for ev in events {
        let seq = ev.seq.get();
        match &ev.body {
            EventBody::CallEntered {
                node,
                input_documents,
                ..
            } if Some(node) == prefix => {
                bindings.clear();
                for (key, doc) in input_documents.iter().rev() {
                    bindings.push(BoundDocument {
                        source: PlanSource::CallInput(key.clone()),
                        kind: doc.doc_kind,
                        seq,
                        digest: doc.digest.clone(),
                        session: doc.source_session.clone(),
                        origin: doc.origin_seq,
                    });
                }
            }
            EventBody::CallEntered { node, .. }
                if prefix.is_some_and(|p| p.strip_prefix(node).is_some()) =>
            {
                bindings.clear()
            }
            EventBody::CallEntered { node, .. } if node.parent().as_ref() == prefix => {
                bindings.retain(|d| !matches!(&d.source,PlanSource::NodeOutput(n,_) if n==node));
            }
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind,
                digest,
                session,
                origin_seq,
                ..
            } if node.parent().as_ref() == prefix && published.contains_key(&seq) => {
                let source = PlanSource::NodeOutput(node.clone(), output.clone());
                bindings.retain(|d| d.source != source);
                bindings.push(BoundDocument {
                    source,
                    kind: *doc_kind,
                    seq,
                    digest: digest.clone(),
                    session: session.clone(),
                    origin: Some(origin_seq.unwrap_or(seq)),
                });
            }
            _ => {}
        }
    }
    bindings
}

/// Selected documents and submitters for context and note routing.
#[allow(clippy::type_complexity)]
pub(crate) struct ResolvedPlanAndSpec {
    pub(crate) plan: Option<(
        yunta_domain::id::Digest,
        Option<yunta_domain::id::SessionId>,
        TasksDocument,
    )>,
    pub(crate) plan_origin: Option<u64>,
    pub(crate) plan_source: Option<PlanSource>,
    pub(crate) spec: Option<(
        yunta_domain::id::Digest,
        Option<yunta_domain::id::SessionId>,
        SpecDocument,
    )>,
    pub(crate) spec_origin: Option<u64>,
    pub(crate) spec_source: Option<PlanSource>,
    /// Set when the selected current plan binding failed to load or deserialize from the blob store.
    pub(crate) plan_error: Option<String>,
    /// Set when the selected current spec binding failed to load or deserialize from the blob store.
    pub(crate) spec_error: Option<String>,
}

/// Resolves the bound `TasksDocument` and `SpecDocument` (with their content digests,
/// originating sessions, and binding sequence) strictly within the requesting workflow frame
/// (`call_prefix`), current walk (`active_nodes`), and verified accepted-document provenance.
pub(crate) fn latest_plan_and_spec_with_digests(
    engine: &Engine,
    events: &[Event],
    call_prefix: Option<&NodePath>,
    active_nodes: Option<&BTreeSet<yunta_domain::id::NodeId>>,
    plan_ref: Option<&str>,
    spec_ref: Option<&ReadKind>,
) -> ResolvedPlanAndSpec {
    let docs = frame_documents(events, call_prefix);
    let select = |kind, explicit, source: Option<PlanSource>| {
        docs.iter().rev().find(|doc| {
            doc.kind == kind
                && if explicit {
                    source.as_ref() == Some(&doc.source)
                } else {
                    match &doc.source {
                        PlanSource::NodeOutput(node, _) => {
                            active_nodes.is_none_or(|ids| ids.contains(&node.leaf()))
                        }
                        PlanSource::CallInput(_) => true,
                    }
                }
        })
    };
    let plan_source = plan_ref.and_then(|r| PlanSource::from_plan_ref(call_prefix, r));
    let spec_source = match spec_ref {
        Some(ReadKind::NodeOutput { node, output, .. }) => Some(PlanSource::NodeOutput(
            call_prefix.map_or_else(|| NodePath::from_node(node), |p| p.join(node)),
            output.clone(),
        )),
        Some(ReadKind::Input { name, .. }) => Some(PlanSource::CallInput(name.to_string())),
        _ => None,
    };
    let plan_doc = select(DocumentKind::Tasks, plan_ref.is_some(), plan_source);
    let spec_doc = select(DocumentKind::Spec, spec_ref.is_some(), spec_source);
    let plan = plan_doc
        .map(|d| {
            d.load(engine)
                .map(|v| (d.digest.clone(), d.session.clone(), v))
        })
        .transpose();
    let spec = spec_doc
        .map(|d| {
            d.load(engine)
                .map(|v| (d.digest.clone(), d.session.clone(), v))
        })
        .transpose();
    ResolvedPlanAndSpec {
        plan_origin: plan_doc.and_then(|d| d.origin),
        plan_source: plan_doc.map(|d| d.source.clone()),
        spec_origin: spec_doc.and_then(|d| d.origin),
        spec_source: spec_doc.map(|d| d.source.clone()),
        plan_error: plan.as_ref().err().cloned(),
        spec_error: spec.as_ref().err().cloned(),
        plan: plan.ok().flatten(),
        spec: spec.ok().flatten(),
    }
}

/// Resolves declared `context:` reads on a node into formatted markdown sections, spilling
/// oversized payloads into the blob store and citing their `sha256:` digest.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_context_reads(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    events: &[Event],
    checked: &CheckedWorkflow,
    tree: &Path,
    reads: &[ReadSpec],
    current_task: Option<&TaskItem>,
) -> String {
    if reads.is_empty() {
        return String::new();
    }
    let env = value_env_for_task(state, checked, None, current_task);
    let active_nodes = yunta_domain::scheduler::active_walk_nodes(state, checked);
    let inline_budget =
        usize::try_from(state.config.limits.inline_context.0).unwrap_or(DEFAULT_INLINE_LIMIT_BYTES);
    let mut out = String::new();

    for spec in reads {
        if let Some(cond) = &spec.when {
            if !matches!(eval_expr(cond, &env), Ok(Some(ExprValue::Bool(true)))) {
                continue;
            }
        }
        let (title, raw_content) = match &spec.kind {
            ReadKind::Changes => {
                let diff = if tree.join(".git").exists() && !state.base_sha.is_empty() {
                    engine
                        .workspace()
                        .git()
                        .diff_unified(tree, &state.base_sha, Some(&state.head_commit))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                if diff.trim().is_empty() {
                    continue;
                }
                ("Changes (diff against base)".to_string(), diff)
            }
            ReadKind::File { path, .. } => {
                if !is_safe_tree_relative_path(path) {
                    continue;
                }
                let tree_owned = tree.to_path_buf();
                let rel_owned = path.clone();
                let Ok(Ok(content)) = tokio::task::spawn_blocking(move || {
                    crate::workflows::read_confined_text_file(&tree_owned, &rel_owned)
                })
                .await
                else {
                    continue;
                };
                (format!("File `{path}`"), content)
            }
            ReadKind::Files { glob, .. } => {
                let Ok(g) = globset::GlobBuilder::new(glob)
                    .literal_separator(true)
                    .build()
                else {
                    continue;
                };
                let matcher = g.compile_matcher();
                let mut matched = Vec::new();
                collect_glob_files(tree, &matcher, &mut matched);
                if matched.is_empty() {
                    continue;
                }
                let mut combined = String::new();
                for rel in matched {
                    let tree_owned = tree.to_path_buf();
                    let rel_owned = rel.clone();
                    if let Ok(Ok(text)) = tokio::task::spawn_blocking(move || {
                        crate::workflows::read_confined_text_file(&tree_owned, &rel_owned)
                    })
                    .await
                    {
                        combined.push_str(&format!("--- {rel} ---\n{text}\n"));
                    }
                }
                (format!("Files matching `{glob}`"), combined)
            }
            ReadKind::NodeOutput { node, output, .. } => {
                if !active_nodes.contains(node) {
                    continue;
                }
                let path = NodePath::from_node(node);
                let Some(ns) = state.nodes.get(&path) else {
                    continue;
                };
                // Prefer stored document content from `BlobStore` over summary output metadata
                // so downstream `context: [nodes.<id>.<doc>]` receives the real document body.
                let text = if let Some(digest) = ns.documents.get(output) {
                    engine
                        .blobs()
                        .get(digest)
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                        .unwrap_or_default()
                } else if let Some(val) = ns.outputs.get(output) {
                    serde_json::to_string_pretty(val).unwrap_or_default()
                } else {
                    continue;
                };
                (format!("Output `nodes.{node}.{output}`"), text)
            }
            ReadKind::Input { name, .. } => {
                let Some(val) = state.inputs.get(name.as_str()) else {
                    continue;
                };
                (format!("Input `{name}`"), val.clone())
            }
            ReadKind::Findings => {
                let rt = engine.runtime_handle();
                let items = crate::exec_loop::closing::collect_findings_json(&rt, run_id, false);
                if items.is_empty() {
                    continue;
                }
                (
                    "Open Findings".to_string(),
                    serde_json::to_string_pretty(&items).unwrap_or_default(),
                )
            }
            ReadKind::Failure => {
                let last_fail = events.iter().rev().find_map(|e| match &e.body {
                    EventBody::NodeFailed { node, failure, .. } => {
                        let detail = serde_json::to_string(failure).unwrap_or_default();
                        Some(format!(
                            "node `{node}` failed ({}): {detail}",
                            failure.kind().as_str()
                        ))
                    }
                    _ => None,
                });
                let Some(fail_str) = last_fail else {
                    continue;
                };
                ("Last Failure".to_string(), fail_str)
            }
            ReadKind::Command(cmd_name) => {
                let Some(cmd_def) = state.config.commands.get(cmd_name) else {
                    continue;
                };
                let short_run = short_run_id(run_id);
                let nonce = next_temp_nonce();
                let sess_dir = engine
                    .data_dir()
                    .join("r")
                    .join(short_run)
                    .join(format!("ctx-cmd-{nonce}"));
                let Ok(launch_config) = engine.run_launch_config(state) else {
                    continue;
                };
                let Ok(conf) = build_command_confinement(&CommandConfinementInput {
                    tree,
                    project_root: engine.project_root(),
                    data_dir: engine.data_dir(),
                    session_dir: &sess_dir,
                    session_mark: &format!("ctx-{short_run}-{nonce}"),
                    step_id: Some("context-command"),
                    writable_tree: false,
                    config: &launch_config,
                    secrets: &BTreeMap::new(),
                    proxy: None,
                    external_sandbox: engine.is_external_sandbox(),
                    helper_binary: super::confinement::resolve_helper_binary(),
                }) else {
                    continue;
                };
                let redactor = engine.active_redactor();
                let Ok(outcome) = run_confined_command(
                    &conf,
                    &cmd_def.cmd,
                    &format!("ctx-{short_run}-{nonce}"),
                    Duration::from_secs(DEFAULT_CMD_TIMEOUT_SECS),
                    effective_inline_limit(&state.config),
                    &redactor,
                )
                .await
                else {
                    continue;
                };
                (
                    format!("Command `{cmd_name}`"),
                    format!("{}\n{}", outcome.stdout, outcome.stderr),
                )
            }
        };

        if raw_content.len() > inline_budget {
            let preview: String = raw_content.chars().take(inline_budget / 2).collect();
            let ref_note = engine
                .blobs()
                .put(raw_content.as_bytes(), MAX_STORED_OUTPUT_BYTES)
                .map(|d| {
                    // Pin truncated context blob to the active run so `RunTool::Read`
                    // authorizes reading it and GC preserves it for the lifetime of the run.
                    if let Err(err) = engine.store_arc().record_object_ref(
                        yunta_store::traits::ObjectRefOwner::Run,
                        run_id.as_str(),
                        &d,
                    ) {
                        tracing::warn!(
                            run_id = %run_id,
                            digest = %d,
                            error = %err,
                            "failed to record object reference for truncated context blob"
                        );
                    }
                    format!("Full content stored at digest `{d}`; inspect with `read`.")
                })
                .unwrap_or_else(|_| "Content truncated to inline context limit.".to_string());
            out.push_str(&format!("#### {title}\n{preview}\n\n[{ref_note}]\n\n"));
        } else {
            out.push_str(&format!("#### {title}\n{raw_content}\n\n"));
        }
    }
    out
}

fn collect_glob_files(root: &Path, matcher: &globset::GlobMatcher, out: &mut Vec<String>) {
    let mut it = walkdir::WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .into_iter();
    while let Some(entry_res) = it.next() {
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name();
        if name == ".git" || name == ".yunta" || name == "target" || name == "node_modules" {
            if entry.file_type().is_dir() {
                it.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_file() {
            if let Ok(rel) = entry.path().strip_prefix(root) {
                let rel_s = rel.to_string_lossy().replace('\\', "/");
                if matcher.is_match(&rel_s) {
                    out.push(rel_s);
                }
            }
        }
    }
}

/// Resolves and loads declared workflow skills for a node visit, respecting `when` conditions.
pub(crate) fn load_node_skills(
    engine: &Engine,
    state: &RunState,
    checked: &CheckedWorkflow,
    skill_refs: &[SkillRef],
    current_task: Option<&TaskItem>,
) -> Vec<SkillSpec> {
    if skill_refs.is_empty() {
        return Vec::new();
    }
    let env = value_env_for_task(state, checked, None, current_task);

    let host_home = host_home_dir();
    // Each entry carries `is_project`: untrusted project/repo skill roots enforce symlink-free
    // containment (`O_NOFOLLOW`), while trusted personal skill paths preserve symlinked repos.
    let mut search_dirs: Vec<(PathBuf, bool)> = Vec::new();
    if let Ok(proj_skills) = crate::workflows::ensure_no_symlink_escape_under(
        engine.project_root(),
        &[".yunta", "skills"],
    ) {
        search_dirs.push((proj_skills, true));
    }
    let remote_mode = engine.is_remote_mode();
    if !remote_mode {
        search_dirs.push((engine.person_root().join("skills"), false));
    }
    for p in &state.config.skills_paths {
        let raw = Path::new(p);
        if remote_mode {
            // In remote mode, allow only symlink-free project-relative skill directories.
            if let Ok(safe_dir) =
                crate::workflows::ensure_no_symlink_escape_relpath(engine.project_root(), p)
            {
                search_dirs.push((safe_dir, true));
            }
        } else if !p.starts_with('~') && raw.is_relative() {
            if let Ok(safe_dir) =
                crate::workflows::ensure_no_symlink_escape_relpath(engine.project_root(), p)
            {
                search_dirs.push((safe_dir, true));
            }
        } else {
            let expanded = expand_home_path(p, &host_home);
            search_dirs.push((expanded, false));
        }
    }
    let mut pack_roots: Vec<(PathBuf, bool)> = Vec::new();
    if let Ok(yunta_packs) = crate::workflows::ensure_no_symlink_escape_under(
        engine.project_root(),
        &[".yunta", "packs"],
    ) {
        pack_roots.push((yunta_packs, true));
    }
    if let Ok(repo_packs) =
        crate::workflows::ensure_no_symlink_escape_under(engine.project_root(), &["packs"])
    {
        pack_roots.push((repo_packs, true));
    }
    if !remote_mode {
        pack_roots.push((engine.person_root().join("packs"), false));
    }

    let mut out = Vec::new();
    for sk in skill_refs {
        if let Some(cond) = &sk.when {
            if !matches!(eval_expr(cond, &env), Ok(Some(ExprValue::Bool(true)))) {
                continue;
            }
        }
        let name = sk.name.as_str();
        let found = search_dirs
            .iter()
            .find_map(|(dir, is_project)| read_skill_from_dir(dir, name, *is_project))
            .or_else(|| {
                let (pack_ns, skill_name) = name.split_once('/')?;
                for (root, is_project) in &pack_roots {
                    let direct_skills = if *is_project {
                        crate::workflows::ensure_no_symlink_escape_under(root, &[pack_ns, "skills"])
                            .ok()
                    } else {
                        Some(root.join(pack_ns).join("skills"))
                    };
                    if let Some(ref sdir) = direct_skills {
                        if let Some(content) = read_skill_from_dir(sdir, skill_name, *is_project) {
                            return Some(content);
                        }
                    }
                    let Ok(entries) = std::fs::read_dir(root) else {
                        continue;
                    };
                    for entry in entries.flatten() {
                        let pdir = entry.path();
                        if *is_project
                            && std::fs::symlink_metadata(&pdir)
                                .is_ok_and(|m| m.file_type().is_symlink())
                        {
                            continue;
                        }
                        if !pdir.is_dir() {
                            continue;
                        }
                        if pack_dir_matches_namespace(&pdir, pack_ns, *is_project) {
                            let sdir = if *is_project {
                                let Ok(safe) = crate::workflows::ensure_no_symlink_escape_under(
                                    &pdir,
                                    &["skills"],
                                ) else {
                                    continue;
                                };
                                safe
                            } else {
                                pdir.join("skills")
                            };
                            if let Some(content) =
                                read_skill_from_dir(&sdir, skill_name, *is_project)
                            {
                                return Some(content);
                            }
                        }
                    }
                }
                None
            });
        if let Some(content) = found {
            out.push(SkillSpec {
                name: name.to_string(),
                content,
                loads: SkillLoadMode::Run,
            });
        }
    }
    out
}

/// Lightweight filesystem signature over skill and pack roots so `load_config_report_scoped`
/// can validate cached `available_skills` outside `config_cache.lock()` without walking
/// absent directories on every hot-path call.
pub(crate) fn skills_roots_mtime_sig(
    project_root: &Path,
    person_root: &Path,
    remote_mode: bool,
    allow_person: bool,
    skills_paths: &[String],
) -> Vec<(PathBuf, Option<(u64, u32)>)> {
    fn dir_stamp(path: &Path) -> Option<(u64, u32)> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        let mtime = meta.modified().ok()?;
        let dur = mtime.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some((dur.as_secs(), dur.subsec_nanos()))
    }

    let mut roots: Vec<PathBuf> = vec![
        project_root.join(".yunta").join("skills"),
        project_root.join(".yunta").join("packs"),
        project_root.join("packs"),
    ];
    if !remote_mode && allow_person {
        roots.push(person_root.join("skills"));
        roots.push(person_root.join("packs"));
    }
    if !skills_paths.is_empty() {
        let host_home = host_home_dir();
        for p in skills_paths {
            let raw = Path::new(p);
            if !p.starts_with('~') && raw.is_relative() {
                roots.push(project_root.join(raw));
            } else if !remote_mode && allow_person {
                roots.push(expand_home_path(p, &host_home));
            }
        }
    }

    let mut sig = Vec::with_capacity(roots.len());
    for root in roots {
        let stamp = dir_stamp(&root);
        let exists = stamp.is_some();
        sig.push((root.clone(), stamp));
        if exists {
            if let Ok(entries) = std::fs::read_dir(&root) {
                let mut child_paths: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                child_paths.sort();
                for child in child_paths {
                    sig.push((child.clone(), dir_stamp(&child)));
                    let nested = child.join("skills");
                    if let Some(nstamp) = dir_stamp(&nested) {
                        sig.push((nested, Some(nstamp)));
                    }
                }
            }
        }
    }
    sig
}

/// Discovers valid skill names on disk across project `.yunta/skills`, optional
/// personal `skills`, configured `skills_paths`, and pack `skills/` directories.
pub(crate) fn discover_available_skill_names(
    project_root: &Path,
    person_root: &Path,
    remote_mode: bool,
    allow_person: bool,
    skills_paths: &[String],
) -> BTreeSet<yunta_domain::id::SkillName> {
    let mut found = BTreeSet::new();
    let host_home = host_home_dir();
    let mut search_dirs: Vec<(PathBuf, bool)> = Vec::new();
    if let Ok(proj_skills) =
        crate::workflows::ensure_no_symlink_escape_under(project_root, &[".yunta", "skills"])
    {
        search_dirs.push((proj_skills, true));
    }
    if !remote_mode && allow_person {
        search_dirs.push((person_root.join("skills"), false));
    }
    for p in skills_paths {
        let raw = Path::new(p);
        if remote_mode || (!p.starts_with('~') && raw.is_relative()) {
            if let Ok(safe_dir) =
                crate::workflows::ensure_no_symlink_escape_relpath(project_root, p)
            {
                search_dirs.push((safe_dir, true));
            }
        } else if allow_person {
            search_dirs.push((expand_home_path(p, &host_home), false));
        }
    }
    for (dir, is_project) in &search_dirs {
        collect_skill_names_in_dir(dir, None, *is_project, &mut found);
    }

    let mut pack_roots: Vec<(PathBuf, bool)> = Vec::new();
    if let Ok(yunta_packs) =
        crate::workflows::ensure_no_symlink_escape_under(project_root, &[".yunta", "packs"])
    {
        pack_roots.push((yunta_packs, true));
    }
    if let Ok(repo_packs) =
        crate::workflows::ensure_no_symlink_escape_under(project_root, &["packs"])
    {
        pack_roots.push((repo_packs, true));
    }
    if !remote_mode && allow_person {
        pack_roots.push((person_root.join("packs"), false));
    }
    for (root, is_project) in &pack_roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let pdir = entry.path();
            if *is_project
                && std::fs::symlink_metadata(&pdir).is_ok_and(|m| m.file_type().is_symlink())
            {
                continue;
            }
            if !pdir.is_dir() {
                continue;
            }
            let sdir = if *is_project {
                let Ok(safe) = crate::workflows::ensure_no_symlink_escape_under(&pdir, &["skills"])
                else {
                    continue;
                };
                safe
            } else {
                pdir.join("skills")
            };
            if !sdir.is_dir() {
                continue;
            }
            let mut namespaces = BTreeSet::new();
            if let Some(dir_name) = pdir.file_name().and_then(|n| n.to_str()) {
                namespaces.insert(dir_name.to_string());
            }
            let manifest_raw = if *is_project {
                crate::workflows::read_confined_text_file(&pdir, "pack.yaml").ok()
            } else {
                std::fs::read_to_string(pdir.join("pack.yaml")).ok()
            };
            if let Some(raw) = manifest_raw {
                for line in raw.lines() {
                    let t = line.trim();
                    if let Some(v) = t
                        .strip_prefix("publisher:")
                        .or_else(|| t.strip_prefix("name:"))
                    {
                        let cleaned = v.trim().trim_matches(['"', '\'']);
                        if !cleaned.is_empty() {
                            namespaces.insert(cleaned.to_string());
                        }
                    }
                }
            }
            for ns in namespaces {
                collect_skill_names_in_dir(&sdir, Some(&ns), *is_project, &mut found);
            }
        }
    }
    found
}

fn collect_skill_names_in_dir(
    dir: &Path,
    namespace: Option<&str>,
    is_project: bool,
    out: &mut BTreeSet<yunta_domain::id::SkillName>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_project && std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
        {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let candidate = if path.is_dir() {
            let has_skill_md = if is_project {
                crate::workflows::read_confined_text_file(&path, "SKILL.md").is_ok()
            } else {
                path.join("SKILL.md").is_file()
            };
            has_skill_md.then(|| file_name.to_string())
        } else if path.is_file() {
            file_name.strip_suffix(".md").map(ToString::to_string)
        } else {
            None
        };
        let Some(base_name) = candidate else {
            continue;
        };
        let full = match namespace {
            Some(ns) => format!("{ns}/{base_name}"),
            None => base_name,
        };
        if let Ok(skill_name) = yunta_domain::id::SkillName::parse(&full) {
            out.insert(skill_name);
        }
    }
}

fn read_skill_from_dir(dir: &Path, name: &str, is_project: bool) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    if is_project {
        let nested_rel = format!("{name}/SKILL.md");
        if let Ok(content) = crate::workflows::read_confined_text_file(dir, &nested_rel) {
            return Some(content);
        }
        let flat_rel = format!("{name}.md");
        if let Ok(content) = crate::workflows::read_confined_text_file(dir, &flat_rel) {
            return Some(content);
        }
        return None;
    }
    let nested = dir.join(name).join("SKILL.md");
    if nested.is_file() {
        if let Ok(content) = std::fs::read_to_string(&nested) {
            return Some(content);
        }
    }
    let flat = dir.join(format!("{name}.md"));
    if flat.is_file() {
        if let Ok(content) = std::fs::read_to_string(&flat) {
            return Some(content);
        }
    }
    None
}

fn pack_dir_matches_namespace(pack_dir: &Path, ns: &str, is_project: bool) -> bool {
    if pack_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == ns)
    {
        return true;
    }
    let raw = if is_project {
        let Ok(text) = crate::workflows::read_confined_text_file(pack_dir, "pack.yaml") else {
            return false;
        };
        text
    } else {
        let manifest = pack_dir.join("pack.yaml");
        let Ok(text) = std::fs::read_to_string(manifest) else {
            return false;
        };
        text
    };
    raw.lines().any(|line| {
        let t = line.trim();
        t.strip_prefix("publisher:")
            .or_else(|| t.strip_prefix("name:"))
            .is_some_and(|v| v.trim().trim_matches(['"', '\'']) == ns)
    })
}

/// Collects previously resolved person decisions and approved scope expansions for `node`
/// so a visit re-entering after a parked decision (`ask`, `scope`, `contest`, `reopen`)
/// carries the person's exact answers and granted paths.
pub(crate) fn collect_resolved_parked_context(
    engine: &Engine,
    events: &[Event],
    node: &NodePath,
    task_id: Option<&TaskId>,
) -> (Vec<String>, Vec<String>) {
    let mut dec_meta: BTreeMap<
        yunta_domain::id::DecisionId,
        (
            yunta_domain::event::DecisionKind,
            NodePath,
            Option<yunta_domain::id::SessionId>,
        ),
    > = BTreeMap::new();
    let mut requests = BTreeMap::new();
    let mut unkeyed = BTreeMap::new();
    let mut replying = BTreeMap::new();
    let mut active = BTreeSet::new();
    let mut session_nodes: BTreeMap<yunta_domain::id::SessionId, NodePath> = BTreeMap::new();
    let mut granted_scope = Vec::new();
    let mut resolutions = Vec::new();

    let events = events_for_active_invocation(events, node);
    for ev in events {
        match &ev.body {
            EventBody::NodeStarted { node: n, .. } if n == node => active.clear(),
            EventBody::TaskStarted { node: n, task, .. } if n == node => {
                active.insert(task);
            }
            EventBody::TaskClosed { node: n, task, .. } if n == node => {
                active.remove(task);
            }
            EventBody::SessionOpened {
                session,
                node: snode,
                task,
                ..
            } if snode == node => {
                let owner = task.as_ref().or_else(|| {
                    if active.len() == 1 {
                        active.first().copied()
                    } else {
                        None
                    }
                });
                if owner == task_id && (owner.is_some() || active.is_empty()) {
                    session_nodes.insert(session.clone(), snode.clone());
                }
            }
            EventBody::ScopeRequested {
                decision,
                session,
                paths,
                ..
            } => {
                if let Some(id) = decision {
                    requests.insert((session, id), paths);
                } else {
                    unkeyed
                        .entry(session)
                        .and_modify(|slot| *slot = None)
                        .or_insert(Some(paths));
                }
            }
            EventBody::ScopeDecided {
                decision,
                session,
                granted,
                ..
            } => {
                let resolved = replying.remove(session);
                let paths = match decision.as_ref().or(resolved) {
                    Some(id) => requests.remove(&(session, id)),
                    None => unkeyed.remove(session).flatten(),
                };
                if *granted && session_nodes.get(session) == Some(node) {
                    if let Some(paths) = paths {
                        granted_scope.extend(paths.iter().cloned());
                    }
                }
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind,
                node: dnode,
                parked_session,
                ..
            } => {
                if *decision_kind == yunta_domain::event::DecisionKind::Scope {
                    if let Some(session) = parked_session {
                        if let Some(Some(paths)) = unkeyed.remove(session) {
                            requests.entry((session, decision)).or_insert(paths);
                        }
                    }
                }
                dec_meta.insert(
                    decision.clone(),
                    (*decision_kind, dnode.clone(), parked_session.clone()),
                );
            }
            EventBody::DecisionResolved {
                decision,
                option,
                text,
                ..
            } => {
                if let Some((kind, dnode, parked_sess)) = dec_meta.get(decision) {
                    if *kind == yunta_domain::event::DecisionKind::Scope {
                        if let Some(session) = parked_sess {
                            replying.insert(session.clone(), decision);
                        }
                    }
                    let belongs = parked_sess.as_ref().map_or_else(
                        || task_id.is_none() && dnode == node,
                        |s| session_nodes.get(s) == Some(node),
                    );
                    if belongs
                        && matches!(
                            kind,
                            yunta_domain::event::DecisionKind::Questions
                                | yunta_domain::event::DecisionKind::Scope
                                | yunta_domain::event::DecisionKind::Contest
                                | yunta_domain::event::DecisionKind::JudgeChange
                                | yunta_domain::event::DecisionKind::Reopen
                        )
                    {
                        let txt = text
                            .as_ref()
                            .and_then(|d| engine.blobs().get(d).ok())
                            .and_then(|b| String::from_utf8(b).ok())
                            .filter(|s| !s.trim().is_empty());
                        let kind_label = match kind {
                            yunta_domain::event::DecisionKind::Questions => "questions",
                            yunta_domain::event::DecisionKind::Scope => "scope",
                            yunta_domain::event::DecisionKind::Contest => "contest",
                            yunta_domain::event::DecisionKind::JudgeChange => "judge_change",
                            yunta_domain::event::DecisionKind::Reopen => "reopen",
                            yunta_domain::event::DecisionKind::Gate => "gate",
                            yunta_domain::event::DecisionKind::Failure => "failure",
                            yunta_domain::event::DecisionKind::Cap => "cap",
                        };
                        let summary = match txt {
                            Some(t) if t.contains('\n') => format!(
                                "Decision `{}` ({kind_label}) resolved as `{option}`:\n{t}",
                                decision.as_str()
                            ),
                            Some(t) => format!(
                                "Decision `{}` ({kind_label}) resolved as `{option}`: {t}",
                                decision.as_str()
                            ),
                            None => format!(
                                "Decision `{}` ({kind_label}) resolved as `{option}`",
                                decision.as_str()
                            ),
                        };
                        resolutions.push(summary);
                    }
                }
            }
            _ => {}
        }
    }
    (granted_scope, resolutions)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(crate) fn collect_carried_notes(
    engine: &Engine,
    run_id: &RunId,
    events: &[Event],
    state: &RunState,
    checked: &CheckedWorkflow,
    node: &NodePath,
    task_id: Option<&TaskId>,
    bound_plan: Option<(
        &yunta_domain::id::Digest,
        Option<u64>,
        Option<&PlanSource>,
        &TasksDocument,
    )>,
    bound_spec: Option<(
        &yunta_domain::id::Digest,
        Option<u64>,
        Option<&PlanSource>,
        &SpecDocument,
    )>,
) -> Vec<CarriedNoteInfo> {
    #[derive(Clone)]
    enum NoteRouteOrigin {
        SameScopeExplicit {
            to_node: NodePath,
        },
        SameScopeContinuing,
        AncestorExplicit {
            call_path: NodePath,
            to_node: NodePath,
        },
        AncestorContinuing {
            anc_idx: usize,
        },
    }
    type DocSlotBinding = (PlanSource, super::DocIdentity);
    let full_events = events;
    let active_nodes = yunta_domain::scheduler::active_walk_nodes(state, checked);
    let events = events_for_active_invocation(full_events, node);
    let (current_plan_id, current_plan_source, plan, current_spec_id, current_spec_source, spec) =
        if let Some((pd, po, ps, p)) = bound_plan {
            (
                Some((pd.clone(), po)),
                ps.cloned(),
                Some(p.clone()),
                bound_spec.map(|(sd, so, _, _)| (sd.clone(), so)),
                bound_spec.and_then(|(_, _, ss, _)| ss.cloned()),
                bound_spec.map(|(_, _, _, s)| s.clone()),
            )
        } else {
            let resolved_docs = latest_plan_and_spec_with_digests(
                engine,
                events,
                node.parent().as_ref(),
                Some(&active_nodes),
                None,
                None,
            );
            let (csi, css, sp) = match bound_spec {
                Some((sd, so, ss, s)) => (Some((sd.clone(), so)), ss.cloned(), Some(s.clone())),
                None => match resolved_docs.spec {
                    Some((sd, _, s)) => (
                        Some((sd, resolved_docs.spec_origin)),
                        resolved_docs.spec_source,
                        Some(s),
                    ),
                    None => (None, None, None),
                },
            };
            (
                resolved_docs
                    .plan
                    .as_ref()
                    .map(|(d, _, _)| (d.clone(), resolved_docs.plan_origin)),
                resolved_docs.plan_source,
                resolved_docs.plan.map(|(_, _, p)| p),
                csi,
                css,
                sp,
            )
        };
    let mut proof_files = BTreeMap::new();
    let mut task_proof_files: BTreeMap<(TaskId, String), String> = BTreeMap::new();
    if let Some(s) = &spec {
        for (tid, ts) in &s.tasks {
            for f in &ts.files {
                proof_files.insert(f.path.clone(), f.content.clone());
                task_proof_files.insert((tid.clone(), f.path.clone()), f.content.clone());
            }
        }
    }

    let mut notes_by_dec: BTreeMap<
        yunta_domain::id::DecisionId,
        BTreeMap<NoteKey, yunta_domain::id::Digest>,
    > = BTreeMap::new();
    let mut answered: BTreeSet<NoteKey> = BTreeSet::new();
    let mut routed_decisions: Vec<(yunta_domain::id::DecisionId, NoteRouteOrigin)> = Vec::new();
    let mut dec_menus: BTreeMap<
        yunta_domain::id::DecisionId,
        Vec<yunta_domain::event::DecisionOption>,
    > = BTreeMap::new();
    let mut dec_nodes: BTreeMap<yunta_domain::id::DecisionId, NodePath> = BTreeMap::new();

    // Determine the active-invocation start sequence for this node and for every ancestor call
    // so parent review notes routed `to: <call>` or continuing over forwarded plan/spec lineage
    // carry cleanly into the child session without crossing distinct plans or specs.
    let invocation_start_seq = events.first().map_or(0, |e| e.seq.get());
    struct AncestorWindow {
        call_path: NodePath,
        parent_start_seq: u64,
        entered_seq: u64,
        input_plan_ids: BTreeSet<super::DocIdentity>,
        input_spec_ids: BTreeSet<super::DocIdentity>,
        /// Maps child input name -> parent `PlanSource` parsed from the enclosing `CallNode.inputs`.
        input_sources: BTreeMap<String, PlanSource>,
    }
    let mut ancestor_windows: Vec<AncestorWindow> = Vec::new();
    let mut cur_anc = node.parent();
    while let Some(anc) = cur_anc {
        let entered_idx = full_events.iter().enumerate().rev().find_map(|(i, ev)| {
            matches!(&ev.body, EventBody::CallEntered { node: cn, .. } if cn == &anc).then_some(i)
        });
        if let Some(eidx) = entered_idx {
            let Some(entered_ev) = full_events.get(eidx) else {
                cur_anc = anc.parent();
                continue;
            };
            let entered_seq = entered_ev.seq.get();
            let (input_plan_ids, input_spec_ids) = match &entered_ev.body {
                EventBody::CallEntered {
                    input_documents, ..
                } => (
                    input_documents
                        .values()
                        .filter(|d| d.doc_kind == DocumentKind::Tasks)
                        .map(|d| (d.digest.clone(), d.origin_seq))
                        .collect(),
                    input_documents
                        .values()
                        .filter(|d| d.doc_kind == DocumentKind::Spec)
                        .map(|d| (d.digest.clone(), d.origin_seq))
                        .collect(),
                ),
                _ => (BTreeSet::new(), BTreeSet::new()),
            };
            let mut input_sources = BTreeMap::new();
            if let Some(yunta_domain::workflow::NodeKind::Call(call_node)) = engine
                .workflow_for_node_path(
                    run_id,
                    full_events.get(..=eidx).unwrap_or(full_events),
                    &anc,
                )
                .and_then(|wf| wf.nodes.get(&anc.leaf()).cloned())
                .map(|n| n.kind)
            {
                let anc_parent = anc.parent();
                for (in_name, raw_val) in &call_node.inputs {
                    if let Some(inner) = raw_val
                        .trim()
                        .strip_prefix("${")
                        .and_then(|s| s.strip_suffix('}'))
                    {
                        if let Some(ps) = PlanSource::from_plan_ref(anc_parent.as_ref(), inner) {
                            input_sources.insert(in_name.as_str().to_string(), ps);
                        }
                    }
                }
            }
            let parent_start_seq = match anc.parent() {
                Some(gp) => full_events
                    .get(..eidx)
                    .unwrap_or(&[])
                    .iter()
                    .rev()
                    .find_map(|ev| {
                        matches!(&ev.body, EventBody::CallEntered { node: cn, .. } if cn == &gp)
                            .then_some(ev.seq.get())
                    })
                    .unwrap_or(0),
                None => 0,
            };
            ancestor_windows.push(AncestorWindow {
                call_path: anc.clone(),
                parent_start_seq,
                entered_seq,
                input_plan_ids,
                input_spec_ids,
                input_sources,
            });
        }
        cur_anc = anc.parent();
    }

    let mut plans_by_producer: BTreeMap<
        (NodePath, yunta_domain::id::OutputName),
        (u64, super::DocIdentity),
    > = BTreeMap::new();
    let mut specs_by_producer: BTreeMap<
        (NodePath, yunta_domain::id::OutputName),
        (u64, super::DocIdentity),
    > = BTreeMap::new();
    let mut call_input_plans_by_node: BTreeMap<NodePath, BTreeMap<String, super::DocIdentity>> =
        BTreeMap::new();
    let mut call_input_specs_by_node: BTreeMap<NodePath, BTreeMap<String, super::DocIdentity>> =
        BTreeMap::new();
    let mut latest_plan_by_scope: BTreeMap<Option<NodePath>, DocSlotBinding> = BTreeMap::new();
    let mut latest_spec_by_scope: BTreeMap<Option<NodePath>, DocSlotBinding> = BTreeMap::new();
    let mut dec_plan_binding: BTreeMap<yunta_domain::id::DecisionId, Option<DocSlotBinding>> =
        BTreeMap::new();
    let mut dec_spec_binding: BTreeMap<yunta_domain::id::DecisionId, Option<DocSlotBinding>> =
        BTreeMap::new();
    let mut dec_shown_plans: BTreeMap<yunta_domain::id::DecisionId, Vec<Option<DocSlotBinding>>> =
        BTreeMap::new();
    let mut dec_shown_specs: BTreeMap<yunta_domain::id::DecisionId, Vec<Option<DocSlotBinding>>> =
        BTreeMap::new();
    #[allow(clippy::type_complexity)]
    let mut dec_shown_outputs: BTreeMap<
        yunta_domain::id::DecisionId,
        Vec<Option<(NodePath, yunta_domain::id::OutputName)>>,
    > = BTreeMap::new();
    let mut dec_opened_seqs: BTreeMap<yunta_domain::id::DecisionId, u64> = BTreeMap::new();

    for (ev_idx, ev) in full_events.iter().enumerate() {
        let ev_seq = ev.seq.get();
        match &ev.body {
            EventBody::CallEntered {
                node: call_node,
                input_documents,
                ..
            } => {
                plans_by_producer
                    .retain(|(p, _), _| p != call_node && p.strip_prefix(call_node).is_none());
                specs_by_producer
                    .retain(|(p, _), _| p != call_node && p.strip_prefix(call_node).is_none());
                call_input_plans_by_node
                    .retain(|p, _| p != call_node && p.strip_prefix(call_node).is_none());
                call_input_specs_by_node
                    .retain(|p, _| p != call_node && p.strip_prefix(call_node).is_none());
                let input_plans: BTreeMap<String, super::DocIdentity> = input_documents
                    .iter()
                    .filter(|(_, doc)| doc.doc_kind == DocumentKind::Tasks)
                    .map(|(name, doc)| (name.clone(), (doc.digest.clone(), doc.origin_seq)))
                    .collect();
                let input_specs: BTreeMap<String, super::DocIdentity> = input_documents
                    .iter()
                    .filter(|(_, doc)| doc.doc_kind == DocumentKind::Spec)
                    .map(|(name, doc)| (name.clone(), (doc.digest.clone(), doc.origin_seq)))
                    .collect();
                if !input_plans.is_empty() {
                    call_input_plans_by_node.insert(call_node.clone(), input_plans.clone());
                }
                if !input_specs.is_empty() {
                    call_input_specs_by_node.insert(call_node.clone(), input_specs.clone());
                }
                latest_plan_by_scope.retain(|scope, (src, (d, orig))| {
                    scope
                        .as_ref()
                        .is_none_or(|s| s != call_node && s.strip_prefix(call_node).is_none())
                        && match src {
                            PlanSource::NodeOutput(p, out) => plans_by_producer
                                .get(&(p.clone(), out.clone()))
                                .is_some_and(|(_, pid)| super::doc_identity_matches(d, *orig, pid)),
                            PlanSource::CallInput(name) => scope
                                .as_ref()
                                .and_then(|cp| call_input_plans_by_node.get(cp))
                                .and_then(|m| m.get(name))
                                .is_some_and(|pid| super::doc_identity_matches(d, *orig, pid)),
                        }
                });
                latest_spec_by_scope.retain(|scope, (src, (d, orig))| {
                    scope
                        .as_ref()
                        .is_none_or(|s| s != call_node && s.strip_prefix(call_node).is_none())
                        && match src {
                            PlanSource::NodeOutput(p, out) => specs_by_producer
                                .get(&(p.clone(), out.clone()))
                                .is_some_and(|(_, sid)| super::doc_identity_matches(d, *orig, sid)),
                            PlanSource::CallInput(name) => scope
                                .as_ref()
                                .and_then(|cp| call_input_specs_by_node.get(cp))
                                .and_then(|m| m.get(name))
                                .is_some_and(|sid| super::doc_identity_matches(d, *orig, sid)),
                        }
                });
                if let Some((in_name, id)) = input_plans.iter().next() {
                    latest_plan_by_scope.insert(
                        Some(call_node.clone()),
                        (PlanSource::CallInput(in_name.clone()), id.clone()),
                    );
                }
                if let Some((in_name, id)) = input_specs.iter().next() {
                    latest_spec_by_scope.insert(
                        Some(call_node.clone()),
                        (PlanSource::CallInput(in_name.clone()), id.clone()),
                    );
                }
            }
            EventBody::DocumentAccepted {
                node: doc_node,
                output,
                doc_kind: DocumentKind::Tasks,
                digest,
                origin_seq,
                ..
            } => {
                let doc_id = (digest.clone(), Some(origin_seq.unwrap_or(ev_seq)));
                plans_by_producer
                    .insert((doc_node.clone(), output.clone()), (ev_seq, doc_id.clone()));
                latest_plan_by_scope.insert(
                    doc_node.parent(),
                    (
                        PlanSource::NodeOutput(doc_node.clone(), output.clone()),
                        doc_id,
                    ),
                );
            }
            EventBody::DocumentAccepted {
                node: doc_node,
                output,
                doc_kind: DocumentKind::Spec,
                digest,
                origin_seq,
                ..
            } => {
                let doc_id = (digest.clone(), Some(origin_seq.unwrap_or(ev_seq)));
                specs_by_producer
                    .insert((doc_node.clone(), output.clone()), (ev_seq, doc_id.clone()));
                latest_spec_by_scope.insert(
                    doc_node.parent(),
                    (
                        PlanSource::NodeOutput(doc_node.clone(), output.clone()),
                        doc_id,
                    ),
                );
            }
            EventBody::DecisionOpened {
                decision,
                node: dec_node,
                menu,
                ..
            } => {
                dec_menus.insert(decision.clone(), menu.clone());
                dec_nodes.insert(decision.clone(), dec_node.clone());
                dec_opened_seqs.insert(decision.clone(), ev_seq);
                // Match projection's exact `shows` resolution (producer + DocIdentity) for BOTH
                // plan and spec so byte-identical sibling plans and specs remain strictly isolated.
                let dec_parent = dec_node.parent();
                let mut explicit_plan: Option<(u64, PlanSource, super::DocIdentity)> = None;
                let mut explicit_spec: Option<(u64, PlanSource, super::DocIdentity)> = None;
                let mut shown_input_names: Vec<String> = Vec::new();
                let mut shown_plans_vec: Vec<Option<DocSlotBinding>> = Vec::new();
                let mut shown_specs_vec: Vec<Option<DocSlotBinding>> = Vec::new();
                let mut shown_outputs_vec: Vec<Option<(NodePath, yunta_domain::id::OutputName)>> =
                    Vec::new();
                if let Some(node_def) = engine
                    .workflow_for_node_path(
                        run_id,
                        full_events.get(..=ev_idx).unwrap_or(full_events),
                        dec_node,
                    )
                    .and_then(|wf| wf.nodes.get(&dec_node.leaf()).cloned())
                {
                    match node_def.kind {
                        yunta_domain::workflow::NodeKind::Gate(g) => {
                            for r in &g.shows {
                                match &r.kind {
                                    yunta_domain::workflow::ReadKind::NodeOutput {
                                        node: src_nid,
                                        output: src_out,
                                        ..
                                    } => {
                                        let full_src = match &dec_parent {
                                            Some(cp) => cp.join(src_nid),
                                            None => NodePath::from_node(src_nid),
                                        };
                                        let key = (full_src.clone(), src_out.clone());
                                        let mut slot_plan = None;
                                        let mut slot_spec = None;
                                        if let Some((s, id)) = plans_by_producer.get(&key) {
                                            let src = PlanSource::NodeOutput(
                                                full_src.clone(),
                                                src_out.clone(),
                                            );
                                            slot_plan = Some((src.clone(), id.clone()));
                                            if explicit_plan
                                                .as_ref()
                                                .is_none_or(|(prev_s, _, _)| *s >= *prev_s)
                                            {
                                                explicit_plan = Some((*s, src, id.clone()));
                                            }
                                        }
                                        if let Some((s, id)) = specs_by_producer.get(&key) {
                                            let src = PlanSource::NodeOutput(
                                                full_src.clone(),
                                                src_out.clone(),
                                            );
                                            slot_spec = Some((src.clone(), id.clone()));
                                            if explicit_spec
                                                .as_ref()
                                                .is_none_or(|(prev_s, _, _)| *s >= *prev_s)
                                            {
                                                explicit_spec = Some((*s, src, id.clone()));
                                            }
                                        }
                                        shown_plans_vec.push(slot_plan);
                                        shown_specs_vec.push(slot_spec);
                                        shown_outputs_vec.push(Some((full_src, src_out.clone())));
                                    }
                                    yunta_domain::workflow::ReadKind::Input { name, .. } => {
                                        let name_s = name.as_str().to_string();
                                        let slot_plan = dec_parent.as_ref().and_then(|cp| {
                                            call_input_plans_by_node.get(cp)?.get(&name_s).map(
                                                |id| {
                                                    (
                                                        PlanSource::CallInput(name_s.clone()),
                                                        id.clone(),
                                                    )
                                                },
                                            )
                                        });
                                        let slot_spec = dec_parent.as_ref().and_then(|cp| {
                                            call_input_specs_by_node.get(cp)?.get(&name_s).map(
                                                |id| {
                                                    (
                                                        PlanSource::CallInput(name_s.clone()),
                                                        id.clone(),
                                                    )
                                                },
                                            )
                                        });
                                        shown_plans_vec.push(slot_plan);
                                        shown_specs_vec.push(slot_spec);
                                        shown_outputs_vec.push(None);
                                        shown_input_names.push(name_s);
                                    }
                                    _ => {
                                        shown_plans_vec.push(None);
                                        shown_specs_vec.push(None);
                                        shown_outputs_vec.push(None);
                                    }
                                }
                            }
                        }
                        yunta_domain::workflow::NodeKind::Tasks(t) => {
                            if let yunta_domain::workflow::TaskPlanSource::Ref(plan_ref) = &t.plan {
                                if let Some(src) =
                                    PlanSource::from_plan_ref(dec_parent.as_ref(), plan_ref)
                                {
                                    match &src {
                                        PlanSource::NodeOutput(p, out) => {
                                            if let Some((s, id)) =
                                                plans_by_producer.get(&(p.clone(), out.clone()))
                                            {
                                                explicit_plan = Some((*s, src, id.clone()));
                                            }
                                        }
                                        PlanSource::CallInput(name) => {
                                            shown_input_names.push(name.clone());
                                        }
                                    }
                                }
                            }
                            if let Some((_, spec_read)) = &t.spec {
                                match spec_read {
                                    yunta_domain::workflow::ReadKind::NodeOutput {
                                        node: src_nid,
                                        output: src_out,
                                        ..
                                    } => {
                                        let full_src = match &dec_parent {
                                            Some(cp) => cp.join(src_nid),
                                            None => NodePath::from_node(src_nid),
                                        };
                                        if let Some((s, id)) = specs_by_producer
                                            .get(&(full_src.clone(), src_out.clone()))
                                        {
                                            let src =
                                                PlanSource::NodeOutput(full_src, src_out.clone());
                                            explicit_spec = Some((*s, src, id.clone()));
                                        }
                                    }
                                    yunta_domain::workflow::ReadKind::Input { name, .. } => {
                                        shown_input_names.push(name.as_str().to_string());
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let resolved_dec_plan = explicit_plan
                    .map(|(_, src, id)| (src, id))
                    .or_else(|| {
                        dec_parent.as_ref().and_then(|cp| {
                            let inputs = call_input_plans_by_node.get(cp)?;
                            shown_input_names.iter().find_map(|name| {
                                inputs
                                    .get(name)
                                    .map(|id| (PlanSource::CallInput(name.clone()), id.clone()))
                            })
                        })
                    })
                    .or_else(|| latest_plan_by_scope.get(&dec_parent).cloned());
                let resolved_dec_spec = explicit_spec
                    .map(|(_, src, id)| (src, id))
                    .or_else(|| {
                        dec_parent.as_ref().and_then(|cp| {
                            let inputs = call_input_specs_by_node.get(cp)?;
                            shown_input_names.iter().find_map(|name| {
                                inputs
                                    .get(name)
                                    .map(|id| (PlanSource::CallInput(name.clone()), id.clone()))
                            })
                        })
                    })
                    .or_else(|| latest_spec_by_scope.get(&dec_parent).cloned());
                dec_plan_binding.insert(decision.clone(), resolved_dec_plan);
                dec_spec_binding.insert(decision.clone(), resolved_dec_spec);
                if !shown_plans_vec.is_empty() {
                    dec_shown_plans.insert(decision.clone(), shown_plans_vec);
                }
                if !shown_specs_vec.is_empty() {
                    dec_shown_specs.insert(decision.clone(), shown_specs_vec);
                }
                if !shown_outputs_vec.is_empty() {
                    dec_shown_outputs.insert(decision.clone(), shown_outputs_vec);
                }
            }
            EventBody::DecisionNoted {
                decision,
                part,
                passage,
                text,
            } => {
                let key = NoteKey {
                    decision: decision.clone(),
                    part: part.clone(),
                    passage: *passage,
                    author: ev.actor.id.clone(),
                };
                let map = notes_by_dec.entry(decision.clone()).or_default();
                if let Some(d) = text {
                    map.insert(key, d.clone());
                } else {
                    map.remove(&key);
                }
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } => {
                let to_node = dec_menus
                    .get(decision)
                    .and_then(|m| m.iter().find(|o| &o.id == option))
                    .and_then(|o| o.to.as_ref());
                let dec_parent = dec_nodes.get(decision).and_then(NodePath::parent);
                let dec_plan = dec_plan_binding.get(decision).and_then(|opt| opt.as_ref());
                let dec_spec = dec_spec_binding.get(decision).and_then(|opt| opt.as_ref());
                let shown_plans = dec_shown_plans.get(decision);
                let shown_specs = dec_shown_specs.get(decision);
                let plan_matches_same_scope = |binding: &DocSlotBinding| -> bool {
                    match current_plan_id.as_ref() {
                        Some((cpd, cpo)) => {
                            super::doc_identity_matches(cpd, *cpo, &binding.1)
                                && current_plan_source
                                    .as_ref()
                                    .is_none_or(|csrc| csrc == &binding.0)
                        }
                        None => true,
                    }
                };
                let spec_matches_same_scope = |binding: &DocSlotBinding| -> bool {
                    match current_spec_id.as_ref() {
                        Some((csd, cso)) => {
                            super::doc_identity_matches(csd, *cso, &binding.1)
                                && current_spec_source
                                    .as_ref()
                                    .is_none_or(|csrc| csrc == &binding.0)
                        }
                        None => false,
                    }
                };
                let same_scope_plan_ok = match dec_plan {
                    Some(b) if plan_matches_same_scope(b) => true,
                    _ if shown_plans.is_some_and(|slots| {
                        slots.iter().flatten().any(plan_matches_same_scope)
                    }) =>
                    {
                        true
                    }
                    None => true,
                    Some(_) => false,
                };
                let same_scope_spec_ok = match dec_spec {
                    Some(b) if spec_matches_same_scope(b) => true,
                    _ if shown_specs.is_some_and(|slots| {
                        slots.iter().flatten().any(spec_matches_same_scope)
                    }) =>
                    {
                        true
                    }
                    _ => false,
                };
                // Collect every spec writer node recorded on this decision so explicit revision
                // routes (`to: X`) can route `ProofFile` notes directly to their spec writer,
                // matching `notes::route_note_for_option`.
                let spec_writers: Vec<&NodePath> = dec_spec
                    .into_iter()
                    .chain(shown_specs.into_iter().flat_map(|s| s.iter().flatten()))
                    .filter_map(|(src, _)| match src {
                        PlanSource::NodeOutput(p, _) => Some(p),
                        PlanSource::CallInput(_) => None,
                    })
                    .collect();
                if ev_seq >= invocation_start_seq && dec_parent == node.parent() {
                    if let Some(target) = to_node {
                        if target == node || spec_writers.contains(&node) {
                            routed_decisions.push((
                                decision.clone(),
                                NoteRouteOrigin::SameScopeExplicit {
                                    to_node: target.clone(),
                                },
                            ));
                        }
                    } else if task_id.is_some() && (same_scope_plan_ok || same_scope_spec_ok) {
                        routed_decisions
                            .push((decision.clone(), NoteRouteOrigin::SameScopeContinuing));
                    }
                } else if let Some(target) = to_node {
                    if let Some(win) = ancestor_windows.iter().find(|w| {
                        ev_seq >= w.parent_start_seq
                            && ev_seq < w.entered_seq
                            && dec_parent == w.call_path.parent()
                            && (target == &w.call_path || spec_writers.contains(&&w.call_path))
                    }) {
                        routed_decisions.push((
                            decision.clone(),
                            NoteRouteOrigin::AncestorExplicit {
                                call_path: win.call_path.clone(),
                                to_node: target.clone(),
                            },
                        ));
                    }
                } else if task_id.is_some() {
                    // Continuing-option approval notes on a parent plan or spec carry into a child
                    // task session when that exact accepted plan or spec lineage was forwarded
                    // along every call boundary from the decision's scope down to here.
                    let plan_candidates: Vec<&DocSlotBinding> = dec_plan
                        .into_iter()
                        .chain(shown_plans.into_iter().flat_map(|s| s.iter().flatten()))
                        .collect();
                    let spec_candidates: Vec<&DocSlotBinding> = dec_spec
                        .into_iter()
                        .chain(shown_specs.into_iter().flat_map(|s| s.iter().flatten()))
                        .collect();
                    let plan_anc_idx = current_plan_id.as_ref().and_then(|(cpd, cpo)| {
                        ancestor_windows.iter().enumerate().find_map(|(idx, w)| {
                            let anc_slice = ancestor_windows.get(..=idx)?;
                            if !(ev_seq >= w.parent_start_seq
                                && ev_seq < w.entered_seq
                                && dec_parent == w.call_path.parent()
                                && anc_slice.iter().all(|aw| {
                                    aw.input_plan_ids
                                        .iter()
                                        .any(|id| super::doc_identity_matches(cpd, *cpo, id))
                                }))
                            {
                                return None;
                            }
                            let any_match = plan_candidates.iter().any(|(dsrc, dpid)| {
                                if !super::doc_identity_matches(cpd, *cpo, dpid) {
                                    return false;
                                }
                                if let Some(mut traced) = current_plan_source.clone() {
                                    for aw in anc_slice {
                                        let PlanSource::CallInput(in_name) = traced else {
                                            return false;
                                        };
                                        let Some(next) = aw.input_sources.get(&in_name) else {
                                            return false;
                                        };
                                        traced = next.clone();
                                    }
                                    &traced == dsrc
                                } else {
                                    true
                                }
                            });
                            any_match.then_some(idx)
                        })
                    });
                    let spec_anc_idx = current_spec_id.as_ref().and_then(|(csd, cso)| {
                        ancestor_windows.iter().enumerate().find_map(|(idx, w)| {
                            let anc_slice = ancestor_windows.get(..=idx)?;
                            if !(ev_seq >= w.parent_start_seq
                                && ev_seq < w.entered_seq
                                && dec_parent == w.call_path.parent()
                                && anc_slice.iter().all(|aw| {
                                    aw.input_spec_ids
                                        .iter()
                                        .any(|id| super::doc_identity_matches(csd, *cso, id))
                                }))
                            {
                                return None;
                            }
                            let any_match = spec_candidates.iter().any(|(dsrc, dsid)| {
                                if !super::doc_identity_matches(csd, *cso, dsid) {
                                    return false;
                                }
                                if let Some(mut traced) = current_spec_source.clone() {
                                    for aw in anc_slice {
                                        let PlanSource::CallInput(in_name) = traced else {
                                            return false;
                                        };
                                        let Some(next) = aw.input_sources.get(&in_name) else {
                                            return false;
                                        };
                                        traced = next.clone();
                                    }
                                    &traced == dsrc
                                } else {
                                    true
                                }
                            });
                            any_match.then_some(idx)
                        })
                    });
                    if let Some(anc_idx) = plan_anc_idx.or(spec_anc_idx) {
                        routed_decisions.push((
                            decision.clone(),
                            NoteRouteOrigin::AncestorContinuing { anc_idx },
                        ));
                    }
                }
            }
            EventBody::NoteAnswered { note, .. } => {
                answered.insert(note.clone());
            }
            _ => {}
        }
    }

    let node_outputs = checked.declared_outputs_for(&node.leaf());
    let node_produces_tasks = node_outputs.values().any(|t| {
        matches!(
            t,
            yunta_domain::workflow::OutputType::Document(DocumentKind::Tasks)
        )
    });
    let node_produces_spec = node_outputs.values().any(|t| {
        matches!(
            t,
            yunta_domain::workflow::OutputType::Document(DocumentKind::Spec)
        )
    });
    let wf_has_tasks_producer = checked.workflow.nodes.keys().any(|nid| {
        active_nodes.contains(nid)
            && checked.declared_outputs_for(nid).values().any(|t| {
                matches!(
                    t,
                    yunta_domain::workflow::OutputType::Document(DocumentKind::Tasks)
                )
            })
    });
    let wf_has_spec_producer = checked.workflow.nodes.keys().any(|nid| {
        active_nodes.contains(nid)
            && checked.declared_outputs_for(nid).values().any(|t| {
                matches!(
                    t,
                    yunta_domain::workflow::OutputType::Document(DocumentKind::Spec)
                )
            })
    });

    let wf_has_non_ref_session = checked.workflow.nodes.iter().any(|(nid, n)| {
        active_nodes.contains(nid)
            && match &n.kind {
                yunta_domain::workflow::NodeKind::Agent(_) => true,
                yunta_domain::workflow::NodeKind::Tasks(t) => {
                    matches!(t.plan, yunta_domain::workflow::TaskPlanSource::SelfPlan)
                }
                _ => false,
            }
    });

    let mut out = Vec::new();
    let mut idx = 0usize;
    for (dec_id, route_origin) in routed_decisions {
        let via_ancestor_call = matches!(route_origin, NoteRouteOrigin::AncestorExplicit { .. });
        let diff_files = decision_diff_files(&dec_id, full_events, engine.blobs().as_ref());
        let decision_plan_binding = dec_plan_binding.get(&dec_id).and_then(|opt| opt.as_ref());
        let decision_spec_binding = dec_spec_binding.get(&dec_id).and_then(|opt| opt.as_ref());
        let decision_shown_plans = dec_shown_plans.get(&dec_id);
        let decision_shown_specs = dec_shown_specs.get(&dec_id);
        let decision_shown_outputs = dec_shown_outputs.get(&dec_id);
        let dec_opened_seq = dec_opened_seqs.get(&dec_id).copied().unwrap_or(u64::MAX);
        if let Some(notes) = notes_by_dec.get(&dec_id) {
            for (key, digest) in notes {
                if answered.contains(key) {
                    continue;
                }
                let qualified_idx = match &key.part {
                    yunta_domain::document::Part::QualifiedShown { index, .. } => Some(*index),
                    _ => None,
                };
                let shown_slot_idx = match &key.part {
                    yunta_domain::document::Part::QualifiedShown { index, .. }
                    | yunta_domain::document::Part::Shown { index } => Some(*index),
                    _ => None,
                };
                let mut unwrapped = &key.part;
                while let yunta_domain::document::Part::QualifiedShown { inner, .. } = unwrapped {
                    unwrapped = inner;
                }
                let is_spec_proof_part =
                    matches!(unwrapped, yunta_domain::document::Part::ProofFile { .. });
                let is_plan_part = crate::notes::is_plan_part(&key.part);
                // Resolve per-note plan/spec bindings so `shown:N#...` notes on multi-document
                // gates bind strictly to slot N's producer and DocIdentity.
                let note_plan_binding = if let Some(qidx) = qualified_idx {
                    decision_shown_plans
                        .and_then(|slots| {
                            usize::try_from(qidx)
                                .ok()
                                .and_then(|n| n.checked_sub(1))
                                .and_then(|i| slots.get(i))
                        })
                        .and_then(Option::as_ref)
                } else {
                    decision_plan_binding
                };
                let note_spec_binding = if let Some(qidx) = qualified_idx {
                    decision_shown_specs
                        .and_then(|slots| {
                            usize::try_from(qidx)
                                .ok()
                                .and_then(|n| n.checked_sub(1))
                                .and_then(|i| slots.get(i))
                        })
                        .and_then(Option::as_ref)
                } else {
                    decision_spec_binding
                };
                // Enforce per-note explicit revision routing via the shared `notes` destination
                // resolver (`explicit_revision_target`), matching `projection.rs`. When routing
                // into a `call` exporting multiple plans/specs from distinct child writers,
                // trace the exported output recursively through recorded `outputs` to the exact
                // child producer so sibling writers never receive each other's notes.
                let note_spec_writer = note_spec_binding.and_then(|(src, _)| match src {
                    PlanSource::NodeOutput(writer_path, _) => Some(writer_path),
                    PlanSource::CallInput(_) => None,
                });
                match &route_origin {
                    NoteRouteOrigin::SameScopeExplicit { to_node } => {
                        let effective_dest = crate::notes::explicit_revision_target(
                            &key.part,
                            to_node,
                            note_spec_writer,
                        );
                        if effective_dest != node {
                            continue;
                        }
                    }
                    NoteRouteOrigin::AncestorExplicit { call_path, to_node } => {
                        let effective_dest = crate::notes::explicit_revision_target(
                            &key.part,
                            to_node,
                            note_spec_writer,
                        );
                        if effective_dest != call_path {
                            continue;
                        }
                        let exported_trace = if let Some(sidx) = shown_slot_idx {
                            decision_shown_outputs
                                .and_then(|slots| {
                                    usize::try_from(sidx)
                                        .ok()
                                        .and_then(|n| n.checked_sub(1))
                                        .and_then(|i| slots.get(i))
                                })
                                .and_then(Option::as_ref)
                                .filter(|(src_node, _)| src_node == call_path)
                                .map(|(_, src_out)| {
                                    crate::notes::trace_exported_output_producer(
                                        engine.blobs().as_ref(),
                                        full_events,
                                        dec_opened_seq,
                                        call_path,
                                        src_out,
                                    )
                                })
                        } else if is_spec_proof_part {
                            match note_spec_binding {
                                Some((PlanSource::NodeOutput(src_node, src_out), _))
                                    if src_node == call_path =>
                                {
                                    Some(crate::notes::trace_exported_output_producer(
                                        engine.blobs().as_ref(),
                                        full_events,
                                        dec_opened_seq,
                                        call_path,
                                        src_out,
                                    ))
                                }
                                _ => None,
                            }
                        } else if is_plan_part {
                            match note_plan_binding {
                                Some((PlanSource::NodeOutput(src_node, src_out), _))
                                    if src_node == call_path =>
                                {
                                    Some(crate::notes::trace_exported_output_producer(
                                        engine.blobs().as_ref(),
                                        full_events,
                                        dec_opened_seq,
                                        call_path,
                                        src_out,
                                    ))
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        match exported_trace {
                            Some(crate::notes::ExportProducerTrace::InsideLeaf(exact_producer)) => {
                                // `InsideLeaf` is always a concrete leaf session node; require
                                // exact path equality so replacing that leaf with a nested `Call`
                                // before revision never leaks notes to unrelated child sessions.
                                if node != &exact_producer {
                                    continue;
                                }
                            }
                            // A document export originating outside `call_path` (for example a
                            // re-exported `inputs.<name>` from an ancestor) or whose leaf writer
                            // cannot be resolved must NOT be broadcast to unrelated child writers
                            // inside `call_path`.
                            Some(crate::notes::ExportProducerTrace::ExternalOrUnresolved) => {
                                continue;
                            }
                            None => {}
                        }
                    }
                    NoteRouteOrigin::SameScopeContinuing
                    | NoteRouteOrigin::AncestorContinuing { .. } => {}
                }
                // Enforce exact per-note plan lineage on continuing routes so multi-plan gates
                // never deliver `shown:1#task:edit` to `shown:2`'s producer (or vice versa).
                if is_plan_part || (qualified_idx.is_some() && !is_spec_proof_part) {
                    match route_origin {
                        NoteRouteOrigin::SameScopeContinuing => {
                            let plan_matches = match (current_plan_id.as_ref(), note_plan_binding) {
                                (Some((cpd, cpo)), Some((dsrc, dpid))) => {
                                    super::doc_identity_matches(cpd, *cpo, dpid)
                                        && current_plan_source
                                            .as_ref()
                                            .is_none_or(|csrc| csrc == dsrc)
                                }
                                (Some(_), None) if qualified_idx.is_some() => false,
                                _ => true,
                            };
                            if !plan_matches {
                                continue;
                            }
                        }
                        NoteRouteOrigin::AncestorContinuing { anc_idx } => {
                            let plan_lineage_ok =
                                current_plan_id.as_ref().is_some_and(|(cpd, cpo)| {
                                    let Some((dsrc, dpid)) = note_plan_binding else {
                                        return false;
                                    };
                                    if !super::doc_identity_matches(cpd, *cpo, dpid) {
                                        return false;
                                    }
                                    let Some(anc_slice) = ancestor_windows.get(..=anc_idx) else {
                                        return false;
                                    };
                                    if !anc_slice.iter().all(|aw| {
                                        aw.input_plan_ids
                                            .iter()
                                            .any(|id| super::doc_identity_matches(cpd, *cpo, id))
                                    }) {
                                        return false;
                                    }
                                    if let Some(mut traced) = current_plan_source.clone() {
                                        for aw in anc_slice {
                                            let PlanSource::CallInput(in_name) = traced else {
                                                return false;
                                            };
                                            let Some(next) = aw.input_sources.get(&in_name) else {
                                                return false;
                                            };
                                            traced = next.clone();
                                        }
                                        &traced == dsrc
                                    } else {
                                        true
                                    }
                                });
                            if !plan_lineage_ok {
                                continue;
                            }
                        }
                        NoteRouteOrigin::SameScopeExplicit { .. }
                        | NoteRouteOrigin::AncestorExplicit { .. } => {}
                    }
                }
                // Only `Part::ProofFile` belongs to a `SpecDocument`; `Part::Proof` addresses
                // criteria in the plan itself and is already bound by exact plan lineage above.
                if is_spec_proof_part {
                    match route_origin {
                        NoteRouteOrigin::SameScopeContinuing => {
                            let spec_matches = match (current_spec_id.as_ref(), note_spec_binding) {
                                (Some((csd, cso)), Some((dsrc, dsid))) => {
                                    super::doc_identity_matches(csd, *cso, dsid)
                                        && current_spec_source
                                            .as_ref()
                                            .is_none_or(|csrc| csrc == dsrc)
                                }
                                (None, Some(_)) => false,
                                (Some(_), None) if qualified_idx.is_some() => false,
                                _ => true,
                            };
                            if !spec_matches {
                                continue;
                            }
                        }
                        NoteRouteOrigin::AncestorContinuing { anc_idx } => {
                            let spec_lineage_ok =
                                current_spec_id.as_ref().is_some_and(|(csd, cso)| {
                                    let Some((dsrc, dsid)) = note_spec_binding else {
                                        return false;
                                    };
                                    if !super::doc_identity_matches(csd, *cso, dsid) {
                                        return false;
                                    }
                                    let Some(anc_slice) = ancestor_windows.get(..=anc_idx) else {
                                        return false;
                                    };
                                    if !anc_slice.iter().all(|aw| {
                                        aw.input_spec_ids
                                            .iter()
                                            .any(|id| super::doc_identity_matches(csd, *cso, id))
                                    }) {
                                        return false;
                                    }
                                    if let Some(mut traced) = current_spec_source.clone() {
                                        for aw in anc_slice {
                                            let PlanSource::CallInput(in_name) = traced else {
                                                return false;
                                            };
                                            let Some(next) = aw.input_sources.get(&in_name) else {
                                                return false;
                                            };
                                            traced = next.clone();
                                        }
                                        &traced == dsrc
                                    } else {
                                        true
                                    }
                                });
                            if !spec_lineage_ok {
                                continue;
                            }
                        }
                        NoteRouteOrigin::SameScopeExplicit { .. }
                        | NoteRouteOrigin::AncestorExplicit { .. } => {}
                    }
                }
                if let Some(tid) = task_id {
                    let part_task = crate::notes::task_of_part(&key.part, plan.as_ref());
                    // In task-only sub-workflows (no agent or `plan: self` session), deliver
                    // call-wide ancestor-routed notes (without a specific task ID) to the active
                    // task session so parent review notes never disappear.
                    let call_wide_fallback =
                        via_ancestor_call && part_task.is_none() && !wf_has_non_ref_session;
                    if !call_wide_fallback && part_task.as_ref() != Some(tid) {
                        continue;
                    }
                } else if via_ancestor_call {
                    if is_spec_proof_part && wf_has_spec_producer && !node_produces_spec {
                        continue;
                    }
                    if is_plan_part && wf_has_tasks_producer && !node_produces_tasks {
                        continue;
                    }
                }
                let text = engine
                    .blobs()
                    .get(digest)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default();
                // Always load decision-time plan/spec bindings for BOTH qualified and unqualified
                // notes so re-entering a call for revision quotes the exact reviewed passage
                // rather than an absent or replaced current-invocation document.
                let decision_plan_override: Option<TasksDocument> =
                    note_plan_binding.and_then(|(_, (d, _))| {
                        engine
                            .blobs()
                            .get(d)
                            .ok()
                            .and_then(|b| serde_json::from_slice(&b).ok())
                    });
                #[allow(clippy::type_complexity)]
                let decision_proof_override: Option<(
                    BTreeMap<String, String>,
                    BTreeMap<(TaskId, String), String>,
                )> = note_spec_binding.and_then(|(_, (d, _))| {
                    engine
                        .blobs()
                        .get(d)
                        .ok()
                        .and_then(|b| serde_json::from_slice::<SpecDocument>(&b).ok())
                        .map(|s| {
                            let mut flat = BTreeMap::new();
                            let mut owned = BTreeMap::new();
                            for (tid, ts) in s.tasks {
                                for f in ts.files {
                                    flat.insert(f.path.clone(), f.content.clone());
                                    owned.insert((tid.clone(), f.path), f.content);
                                }
                            }
                            (flat, owned)
                        })
                });
                let (effective_proofs, effective_task_proofs) = match &decision_proof_override {
                    Some((flat, owned)) => (flat, owned),
                    None => (&proof_files, &task_proof_files),
                };
                let excerpt = match crate::notes::extract_passage_with_task_proofs(
                    &key.part,
                    key.passage,
                    decision_plan_override.as_ref().or(plan.as_ref()),
                    effective_proofs,
                    Some(effective_task_proofs),
                    &diff_files,
                ) {
                    Ok(lines) if !lines.is_empty() => Some(
                        lines
                            .into_iter()
                            .map(|(n, l)| format!("{n:>4} | {l}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    Ok(_) => None,
                    Err(err) if key.passage.is_some() => {
                        Some(format!("[passage unavailable: {}]", err.fix))
                    }
                    Err(_) => None,
                };
                idx += 1;
                out.push(CarriedNoteInfo {
                    index: idx,
                    key: key.clone(),
                    part: key.part.to_string(),
                    text,
                    excerpt,
                });
            }
        }
    }
    out
}

pub(crate) fn collect_note_answers_from_log(
    engine: &Engine,
    run_id: &RunId,
) -> BTreeMap<NoteKey, Vec<NoteAnswerView>> {
    let mut answers: BTreeMap<NoteKey, Vec<NoteAnswerView>> = BTreeMap::new();
    let Ok(events) = engine.events_for_run(run_id) else {
        return answers;
    };
    for ev in &events {
        if let EventBody::NoteAnswered {
            note,
            session,
            task,
            followed,
            text,
        } = &ev.body
        {
            let txt = engine
                .blobs()
                .get(text)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_default();
            answers
                .entry(note.clone())
                .or_default()
                .push(NoteAnswerView {
                    session_id: session.clone(),
                    task_id: task.as_ref().map(ToString::to_string),
                    followed: *followed,
                    text: txt,
                    commit: None,
                    work_not_kept: false,
                });
        }
    }
    answers
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::config::ProviderConfig;

    #[test]
    fn task_context_preserves_dependencies_without_copying_every_assignment() {
        let mut plan = TasksDocument::example();
        let common = plan.tasks[0].clone();
        for index in 1..=27 {
            let mut worker = common.clone();
            worker.id = TaskId::parse(format!("consumer-{index}")).unwrap();
            worker.scope = vec![format!("page-{index}.md")];
            if index < 27 {
                worker.depends_on = vec![common.id.clone()];
            } else {
                worker.depends_on.clear();
                worker.uses.clear();
                worker.notes = Some("private assignment instructions".into());
            }
            plan.tasks.push(worker);
        }
        let full = relevant_plan(&plan, None);
        assert_eq!(serde_json::from_str::<TasksDocument>(&full).unwrap(), plan);
        let mut sent = 0;
        for assignment in &plan.tasks {
            let scoped = relevant_plan(&plan, Some(assignment));
            sent += scoped.len();
            assert!(!scoped.contains("private assignment instructions"));
            let narrowed: TasksDocument = serde_json::from_str(&scoped).unwrap();
            assert_eq!(narrowed.summary, plan.summary);
            if assignment.depends_on.is_empty() {
                assert!(narrowed.tasks.is_empty());
            } else {
                assert_eq!(narrowed.tasks, vec![common.clone()]);
                assert_eq!(narrowed.shapes, plan.shapes);
            }
        }
        let repeated = full.len() * plan.tasks.len();
        assert!(sent < repeated);
        eprintln!("Plan bytes across 28 assignments, complete {repeated}, scoped {sent}");
    }

    /// Reached by: `crates/domain/src/config.rs`, `crates/providers/src/declaration.rs`, `crates/engine/src/exec_loop/session.rs`
    #[test]
    fn effort_follows_the_effective_profile_after_an_override() {
        use yunta_domain::event::Actor;
        use yunta_domain::id::{Seq, Timestamp};

        let config = yunta_domain::config::parse_single_config(
            r#"version: 1
providers:
  custom: {acp: [custom]}
  named: {cli: claude}
runners:
  default: {provider: claude}
  native: {provider: codex, effort: adaptive}
  alias: {provider: agy, effort: adaptive}
  named: {provider: named, effort: adaptive}
  explicit: {provider: claude, effort: medium}
  literal: {provider: custom, effort: adaptive}
"#,
        )
        .unwrap();
        let node = NodePath::parse("build").unwrap();
        let mut simple = TasksDocument::example().tasks[0].clone();
        simple.invariants.clear();
        simple.unproven = None;
        simple.criteria.truncate(1);
        simple.changes.truncate(1);
        simple.scope = vec!["one".into()];
        simple.depends_on.clear();
        let mut complex = simple.clone();
        complex.depends_on = vec![TaskId::parse("a").unwrap(), TaskId::parse("b").unwrap()];
        for (name, narrow, broad, other) in [
            ("default", None, None, None),
            ("explicit", Some("medium"), Some("medium"), Some("medium")),
            ("native", Some("low"), Some("high"), None),
            ("alias", Some("low"), Some("high"), None),
            ("named", Some("low"), Some("high"), None),
            (
                "literal",
                Some("adaptive"),
                Some("adaptive"),
                Some("adaptive"),
            ),
        ] {
            let runner = RunnerName::parse(name).unwrap();
            let chain = resolve_runner_chain(&config, &[], &node, Some(&runner)).unwrap();
            assert_eq!(
                task_effort(&chain[0], Some(&simple), false).as_deref(),
                narrow,
                "{name}"
            );
            assert_eq!(
                task_effort(&chain[0], Some(&complex), false).as_deref(),
                broad,
                "{name}"
            );
            assert_eq!(
                task_effort(&chain[0], Some(&simple), true).as_deref(),
                broad,
                "{name}"
            );
            assert_eq!(
                task_effort(&chain[0], None, false).as_deref(),
                other,
                "{name}"
            );
        }
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            body,
            actor: Actor::engine(),
            at: Timestamp::from_millis(100),
        };
        let events = [
            event(
                1,
                EventBody::NodeStarted {
                    node: node.clone(),
                    visit: 1,
                    base_commit: "base".into(),
                    reads: Vec::new(),
                    owed_by_route: None,
                    run_changed_digest: None,
                },
            ),
            event(
                2,
                EventBody::RunResumed {
                    runner_override: Some(RunnerName::parse("explicit").unwrap()),
                },
            ),
        ];
        let chain = resolve_runner_chain(
            &config,
            &events,
            &node,
            Some(&RunnerName::parse("native").unwrap()),
        )
        .unwrap();
        assert_eq!(
            task_effort(&chain[0], Some(&complex), false).as_deref(),
            Some("medium")
        );
        assert_eq!(
            task_effort(&chain[1], Some(&complex), false).as_deref(),
            Some("high")
        );
    }

    #[test]
    fn prompt_preserves_document_input_and_evaluates_its_count() {
        use yunta_domain::check::{check_workflow, CheckContext};
        let wf = yunta_domain::workflow::parse_workflow(
            r#"
version: 1
inputs:
  issues: {type: findings}
nodes:
  confirm:
    kind: gate
    options: [{id: ok, label: OK}]
"#,
        )
        .expect("workflow");
        let mut state = RunState::default();
        let checked =
            check_workflow(wf, &Config::default(), &CheckContext::default()).expect("checked");
        let raw = r#"{"findings": []}"#;
        state.inputs.insert("issues".into(), raw.into());
        assert_eq!(
            render_prompt_templates_strict(
                "Resolve ${inputs.issues} (${count(inputs.issues)})",
                &state,
                &checked,
                None,
                None
            )
            .unwrap(),
            format!("Resolve {raw} (0)")
        );
    }

    #[test]
    fn explicit_acp_shadows_every_builtin_name_and_binary() {
        for &cli in KnownCli::ALL {
            for id in [cli.profile().id, cli.profile().binary] {
                let yaml = format!("version: 1\nproviders: {{{id}: {{acp: [custom]}}}}\nrunners: {{dev: {{provider: {id}, effort: Custom, model: haiku}}}}\n");
                let cfg = yunta_domain::config::parse_config(
                    &yaml,
                    yunta_domain::config::ConfigScope::Project,
                )
                .unwrap()
                .config;
                let runner = cfg.run.runners.values().next().unwrap();
                assert_eq!(runner.effort.as_deref(), Some("Custom"));
                assert!(matches!(
                    runner.model_selection(&cfg),
                    yunta_domain::config::ModelSelection::ExplicitPin { .. }
                ));
                let resolved =
                    resolve_single_runner("dev", &runner.provider, None, None, &cfg).unwrap();
                assert_eq!(resolved.kind, ProviderKind::Acp);
                assert_eq!(resolved.declaration.builtin, None);
                assert_eq!(resolved.declaration.binary, "custom");
                assert!(resolved.declaration.hosts.is_empty());
                assert!(resolved.declaration.state.is_empty());
                assert!(!resolved.declaration.loopback_ipc);
            }
        }
    }

    #[test]
    fn custom_acp_provider_uses_clean_generic_declaration_without_antigravity_leak() {
        let mut cfg = Config::default();
        let pid = ProviderId::parse("my-acp").expect("provider id");
        cfg.host.providers.insert(
            pid.clone(),
            ProviderConfig {
                cli: None,
                acp: vec!["my-agent".to_string(), "--acp".to_string()],
                command: Vec::new(),
                hosts: vec!["api.example.com".to_string()],
                env: BTreeMap::new(),
                secrets: BTreeMap::new(),
                gateway: None,
                source_scope: None,
            },
        );
        let resolved = resolve_single_runner("custom", &pid, None, None, &cfg).unwrap();
        assert_eq!(resolved.kind, ProviderKind::Acp);
        assert_eq!(resolved.declaration.id, "my-acp");
        assert_eq!(resolved.declaration.binary, "my-agent");
        assert_eq!(resolved.extra_args, vec!["--acp"]);
        assert!(resolved.declaration.default_args.is_empty());
        assert_eq!(resolved.declaration.hosts, vec!["api.example.com"]);
        assert!(resolved.declaration.readable.is_empty());
        assert!(resolved.declaration.state.is_empty());
        assert!(resolved.declaration.protected.is_empty());
        assert!(!resolved.declaration.loopback_ipc);
    }

    #[test]
    fn parked_scope_replay_pairs_unkeyed_requests_before_reversed_replies() {
        use yunta_domain::event::{Actor, DecisionKind, DecisionResolutionHow};
        use yunta_domain::id::{Seq, Timestamp};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let engine = Engine::open(
            root.to_owned(),
            root.join("person"),
            root.join("data"),
            std::sync::Arc::new(yunta_forge::port::InMemoryForge::new()),
            std::sync::Arc::new(|| Timestamp::from_millis(1)),
            true,
        )
        .unwrap();
        let node = NodePath::parse("implement").unwrap();
        let task = TaskId::parse("first").unwrap();
        let other = TaskId::parse("second").unwrap();
        let session = SessionId::example();
        let one = DecisionId::parse("01JABCDEFGHJKMNPQRSTVWXY11").unwrap();
        let two = DecisionId::parse("01JABCDEFGHJKMNPQRSTVWXY12").unwrap();
        let mut bodies = vec![
            EventBody::TaskStarted {
                node: node.clone(),
                task: task.clone(),
                attempt: 1,
                base_commit: "base".into(),
                repair: None,
                isolated: false,
                binding_seq: None,
            },
            EventBody::SessionOpened {
                review_role: None,
                session: session.clone(),
                node: node.clone(),
                task: None,
                visit: 1,
                provider: ProviderId::parse("test").unwrap(),
                model: "auto".into(),
                requested_model: None,
                runner_name: None,
                resume_handle: None,
                gateway: None,
            },
        ];
        for (id, path) in [(&one, "denied"), (&two, "allowed")] {
            bodies.push(EventBody::ScopeRequested {
                decision: None,
                session: session.clone(),
                paths: vec![path.into()],
                reason: path.into(),
            });
            bodies.push(EventBody::DecisionOpened {
                decision: id.clone(),
                decision_kind: DecisionKind::Scope,
                node: node.clone(),
                menu: Vec::new(),
                commit: None,
                expires_at: None,
                parked_session: Some(session.clone()),
                discarded_auto: None,
                allowed_approvers: None,
            });
        }
        for (id, choice) in [(two, "approve"), (one, "deny")] {
            bodies.push(EventBody::DecisionResolved {
                decision: id,
                option: OptionId::parse(choice).unwrap(),
                text: None,
                checked_revision: None,
                how: DecisionResolutionHow::Person,
            });
            bodies.push(EventBody::ScopeDecided {
                decision: None,
                session: session.clone(),
                granted: choice == "approve",
                by: "person".into(),
            });
        }
        let events: Vec<_> = bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| Event {
                run: RunId::example(),
                seq: Seq::new(u64::try_from(i + 1).unwrap()).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::engine(),
                body,
            })
            .collect();
        let (paths, answers) =
            collect_resolved_parked_context(&engine, &events, &node, Some(&task));
        assert_eq!(paths, ["allowed"]);
        assert_eq!(answers.len(), 2);
        assert_eq!(
            collect_resolved_parked_context(&engine, &events, &node, Some(&other)),
            (Vec::new(), Vec::new())
        );
    }

    #[test]
    fn find_parked_resume_candidate_clears_on_reopen_routed_and_node_failed() {
        use yunta_domain::event::{
            Actor, DecisionKind, DecisionResolutionHow, Failure,
            SessionFailureCause as DomainSessionFailureCause,
        };
        use yunta_domain::id::{Seq, Timestamp};

        let run = RunId::example();
        let node = NodePath::parse("implement").expect("node");
        let t1 = TaskId::parse("t1").expect("t1");
        let t2 = TaskId::parse("t2").expect("t2");
        let s1 = SessionId::parse("01JABCDEFGHJKMNPQRSTVWXY01").expect("s1");
        let s2 = SessionId::parse("01JABCDEFGHJKMNPQRSTVWXY02").expect("s2");
        let d1 = DecisionId::parse("01JABCDEFGHJKMNPQRSTVWXY11").expect("d1");
        let d2 = DecisionId::parse("01JABCDEFGHJKMNPQRSTVWXY12").expect("d2");
        let pid = ProviderId::parse("claude").expect("pid");

        let mk = |seq: u32, body: EventBody| Event {
            run: run.clone(),
            seq: Seq::new(u64::from(seq)).expect("seq"),
            at: Timestamp::from_millis(1_760_000_000_000 + i64::from(seq)),
            actor: Actor::engine(),
            body,
        };

        // 1. Reopen resolved with non-`"keep"` option must NOT leave a stale resume candidate.
        let reopen_events = vec![
            mk(
                1,
                EventBody::SessionOpened {
                    review_role: None,
                    task: None,
                    session: s1.clone(),
                    node: node.clone(),
                    visit: 1,
                    provider: pid.clone(),
                    model: "sonnet".into(),
                    requested_model: None,
                    runner_name: None,
                    resume_handle: Some("handle-reopen".into()),
                    gateway: None,
                },
            ),
            mk(
                2,
                EventBody::DecisionOpened {
                    decision: d1.clone(),
                    decision_kind: DecisionKind::Reopen,
                    node: node.clone(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: Some(s1.clone()),
                    discarded_auto: None,
                    allowed_approvers: None,
                },
            ),
            mk(
                3,
                EventBody::DecisionResolved {
                    decision: d1.clone(),
                    option: OptionId::parse("reopen").expect("opt"),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                },
            ),
        ];
        assert!(
            find_parked_resume_candidate(&reopen_events, &node, None).is_none(),
            "non-keep Reopen must clear resume candidate"
        );

        // 2. NodeRouted clears any earlier resolved parked candidate.
        let routed_events = vec![
            mk(
                1,
                EventBody::SessionOpened {
                    review_role: None,
                    task: None,
                    session: s1.clone(),
                    node: node.clone(),
                    visit: 1,
                    provider: pid.clone(),
                    model: "sonnet".into(),
                    requested_model: None,
                    runner_name: None,
                    resume_handle: Some("handle-q".into()),
                    gateway: None,
                },
            ),
            mk(
                2,
                EventBody::DecisionOpened {
                    decision: d1.clone(),
                    decision_kind: DecisionKind::Questions,
                    node: node.clone(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: Some(s1.clone()),
                    discarded_auto: None,
                    allowed_approvers: None,
                },
            ),
            mk(
                3,
                EventBody::DecisionResolved {
                    decision: d1.clone(),
                    option: OptionId::parse("answer").expect("opt"),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                },
            ),
            mk(
                4,
                EventBody::NodeRouted {
                    from: node.clone(),
                    to: NodePath::parse("plan").expect("plan"),
                    round: 1,
                    rule: "re-plan".into(),
                },
            ),
        ];
        assert!(
            find_parked_resume_candidate(&routed_events, &node, None).is_none(),
            "NodeRouted must clear stale resume candidate"
        );

        // 3. NodeFailed on t1 clears active_tasks_by_node so subsequent t2 parks and resumes cleanly!
        let failed_then_t2 = vec![
            mk(
                1,
                EventBody::NodeStarted {
                    node: node.clone(),
                    visit: 1,
                    base_commit: "abc".into(),
                    reads: Vec::new(),
                    owed_by_route: None,
                    run_changed_digest: None,
                },
            ),
            mk(
                2,
                EventBody::TaskStarted {
                    repair: None,
                    isolated: false,
                    binding_seq: None,
                    node: node.clone(),
                    task: t1.clone(),
                    attempt: 1,
                    base_commit: "abc".into(),
                },
            ),
            mk(
                3,
                EventBody::NodeFailed {
                    node: node.clone(),
                    visit: 1,
                    failure: Failure::Session {
                        cause: DomainSessionFailureCause::Died,
                    },
                    retry_at: None,
                },
            ),
            mk(
                4,
                EventBody::NodeStarted {
                    node: node.clone(),
                    visit: 2,
                    base_commit: "abc".into(),
                    reads: Vec::new(),
                    owed_by_route: None,
                    run_changed_digest: None,
                },
            ),
            mk(
                5,
                EventBody::TaskStarted {
                    repair: None,
                    isolated: false,
                    binding_seq: None,
                    node: node.clone(),
                    task: t2.clone(),
                    attempt: 2,
                    base_commit: "abc".into(),
                },
            ),
            mk(
                6,
                EventBody::SessionOpened {
                    review_role: None,
                    task: None,
                    session: s2.clone(),
                    node: node.clone(),
                    visit: 2,
                    provider: pid.clone(),
                    model: "sonnet".into(),
                    requested_model: None,
                    runner_name: None,
                    resume_handle: Some("handle-t2".into()),
                    gateway: None,
                },
            ),
            mk(
                7,
                EventBody::DecisionOpened {
                    decision: d2.clone(),
                    decision_kind: DecisionKind::Questions,
                    node: node.clone(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: Some(s2.clone()),
                    discarded_auto: None,
                    allowed_approvers: None,
                },
            ),
            mk(
                8,
                EventBody::DecisionResolved {
                    decision: d2,
                    option: OptionId::parse("answer").expect("opt"),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                },
            ),
        ];
        let cand = find_parked_resume_candidate(&failed_then_t2, &node, Some(&t2))
            .expect("t2 must still match resume candidate after earlier t1 NodeFailed");
        assert_eq!(cand.session_id, s2);
        assert_eq!(cand.resume_handle.as_deref(), Some("handle-t2"));
        assert!(
            find_parked_resume_candidate(&failed_then_t2, &node, Some(&t1)).is_none(),
            "t1 must not receive t2's resume candidate"
        );
    }

    #[test]
    fn hydrate_parked_tool_state_preserves_document_shapes_and_scopes_findings_to_node() {
        use tempfile::TempDir;
        use yunta_domain::document::{
            DocumentKind, FindingItem, FindingLocation, FindingSeverity, FindingsDocument,
            GateRecommendation, RecommendationDocument,
        };
        use yunta_domain::event::Actor;
        use yunta_domain::id::{FindingId, OutputName, Seq, Timestamp};
        use yunta_store::blobs::LocalBlobStore;
        use yunta_store::traits::BlobStore;

        let tmp = TempDir::new().expect("tempdir");
        let blobs = LocalBlobStore::open(tmp.path().join("blobs")).expect("blobs");

        let rec_doc = RecommendationDocument {
            gates: BTreeMap::from([(
                GateId::parse("approve-plan").expect("gate"),
                GateRecommendation {
                    option: OptionId::parse("approve").expect("opt"),
                    why: "looks solid".into(),
                    evidence: Vec::new(),
                },
            )]),
        };
        let rec_digest = blobs
            .put(&serde_json::to_vec(&rec_doc).expect("rec json"), 1024 * 64)
            .expect("put rec");

        let f_node_a = FindingId::parse("01JABCDEFGHJKMNPQRSTVWXY31").expect("f1");
        let f_node_b = FindingId::parse("01JABCDEFGHJKMNPQRSTVWXY32").expect("f2");
        let loc_a = FindingLocation::Tree {
            path: "src/a.rs".into(),
            line: Some(1),
        };
        let loc_b = FindingLocation::Tree {
            path: "src/b.rs".into(),
            line: Some(2),
        };
        let findings_doc = FindingsDocument {
            findings: vec![FindingItem {
                id: f_node_b.clone(),
                severity: FindingSeverity::Major,
                title: "Node B finding".into(),
                detail: "Detail".into(),
                location: loc_b.clone(),
                proposed_criterion: None,
            }],
        };
        let findings_digest = blobs
            .put(
                &serde_json::to_vec(&findings_doc).expect("findings json"),
                1024 * 64,
            )
            .expect("put findings");

        let text_digest = blobs
            .put(b"Human-readable summary body", 1024 * 64)
            .expect("put text");

        let run = RunId::example();
        let node_a = NodePath::parse("review-a").expect("node a");
        let node_b = NodePath::parse("review-b").expect("node b");
        let mk = |seq: u32, body: EventBody| Event {
            run: run.clone(),
            seq: Seq::new(u64::from(seq)).expect("seq"),
            at: Timestamp::from_millis(1_760_000_000_000 + i64::from(seq)),
            actor: Actor::engine(),
            body,
        };

        let out_rec = OutputName::parse("rec").expect("rec");
        let out_find = OutputName::parse("issues").expect("issues");
        let out_txt = OutputName::parse("notes").expect("notes");

        let events = vec![
            mk(
                1,
                EventBody::FindingPosted {
                    id: f_node_a.clone(),
                    node: node_a,
                    severity: FindingSeverity::Minor,
                    title: "Node A finding".into(),
                    location: loc_a,
                },
            ),
            mk(
                2,
                EventBody::DocumentAccepted {
                    node: node_b.clone(),
                    visit: 1,
                    output: out_rec.clone(),
                    doc_kind: DocumentKind::Recommendation,
                    digest: rec_digest.clone(),
                    session: Some(SessionId::example()),
                    origin_seq: None,
                },
            ),
            mk(
                3,
                EventBody::DocumentAccepted {
                    node: node_b.clone(),
                    visit: 1,
                    output: out_find.clone(),
                    doc_kind: DocumentKind::Findings,
                    digest: findings_digest.clone(),
                    session: Some(SessionId::example()),
                    origin_seq: None,
                },
            ),
            mk(
                4,
                EventBody::FindingPosted {
                    id: f_node_b.clone(),
                    node: node_b.clone(),
                    severity: FindingSeverity::Major,
                    title: "Node B finding".into(),
                    location: loc_b,
                },
            ),
            mk(
                5,
                EventBody::DocumentAccepted {
                    node: node_b.clone(),
                    visit: 1,
                    output: out_txt.clone(),
                    doc_kind: DocumentKind::Text,
                    digest: text_digest,
                    session: Some(SessionId::example()),
                    origin_seq: None,
                },
            ),
        ];

        let declared_outputs = BTreeMap::from([
            (
                out_rec.clone(),
                OutputType::Document(DocumentKind::Recommendation),
            ),
            (
                out_find.clone(),
                OutputType::Document(DocumentKind::Findings),
            ),
            (out_txt.clone(), OutputType::Document(DocumentKind::Text)),
        ]);

        let hydrated = hydrate_parked_tool_state(
            &blobs,
            &events,
            &node_b,
            None,
            &declared_outputs,
            false,
            BTreeSet::new(),
        );
        assert_eq!(
            hydrated.accepted_outputs.get(&out_rec),
            Some(&serde_json::json!({
                "digest": rec_digest.as_str(),
                "gates": { "approve-plan": "approve" },
            }))
        );
        assert_eq!(
            hydrated.accepted_outputs.get(&out_find),
            Some(&serde_json::json!({
                "digest": findings_digest.as_str(),
                "findings": [f_node_b.as_str()],
            }))
        );
        assert_eq!(
            hydrated.accepted_outputs.get(&out_txt),
            Some(&serde_json::json!("Human-readable summary body"))
        );
        assert!(
            hydrated.posted_findings.contains(&f_node_b),
            "node B's own finding must be hydrated"
        );
        assert!(
            !hydrated.posted_findings.contains(&f_node_a),
            "node A's finding must NOT leak into node B's posted_findings"
        );
    }

    #[test]
    fn load_node_skills_skips_person_packs_in_remote_mode() {
        use std::sync::Arc;
        use tempfile::TempDir;
        use yunta_domain::check::{check_workflow, CheckContext};
        use yunta_domain::config::Config;
        use yunta_domain::fold::RunState;
        use yunta_domain::id::SkillName;
        use yunta_domain::workflow::{parse_workflow, SkillRef};
        use yunta_domain::yaml::SourceSpan;
        use yunta_forge::port::InMemoryForge;

        let dir = TempDir::new().expect("tempdir");
        let project = dir.path().join("project");
        let person = dir.path().join("person");
        let data = dir.path().join("data");
        let outside_skills = dir.path().join("outside-skills");
        std::fs::create_dir_all(project.join(".yunta/packs/proj-pack/skills/proj-skill")).unwrap();
        std::fs::create_dir_all(project.join("custom-skills/rel-skill")).unwrap();
        std::fs::create_dir_all(person.join("packs/person-pack/skills/secret-skill")).unwrap();
        std::fs::create_dir_all(outside_skills.join("host-skill")).unwrap();
        std::fs::write(
            project.join(".yunta/packs/proj-pack/skills/proj-skill/SKILL.md"),
            "project skill body",
        )
        .unwrap();
        std::fs::write(
            project.join("custom-skills/rel-skill/SKILL.md"),
            "project relative skill body",
        )
        .unwrap();
        std::fs::write(
            person.join("packs/person-pack/skills/secret-skill/SKILL.md"),
            "host person secret skill",
        )
        .unwrap();
        std::fs::write(
            outside_skills.join("host-skill/SKILL.md"),
            "outside host skill body",
        )
        .unwrap();

        let engine = Engine::open(
            project,
            person,
            data,
            Arc::new(InMemoryForge::new()),
            Arc::new(|| yunta_domain::id::Timestamp::from_millis(1_700_000_000_000)),
            false,
        )
        .expect("engine");

        let wf = parse_workflow(
            "version: 1\ndescription: Skill check\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  a:\n    kind: command\n    script: \"true\"\n",
        )
        .expect("workflow");
        let cfg = Config {
            run: RunConfig {
                skills_paths: vec![
                    "custom-skills".to_string(),
                    "../outside-skills".to_string(),
                    outside_skills.display().to_string(),
                ],
                ..RunConfig::default()
            },
            ..Config::default()
        };
        let checked = check_workflow(wf, &cfg, &CheckContext::default()).expect("checked");
        let state = RunState {
            config: cfg.run,
            ..Default::default()
        };
        let refs = vec![
            SkillRef {
                span: SourceSpan::default(),
                name: SkillName::parse("proj-pack/proj-skill").expect("proj skill"),
                when: None,
            },
            SkillRef {
                span: SourceSpan::default(),
                name: SkillName::parse("person-pack/secret-skill").expect("person skill"),
                when: None,
            },
            SkillRef {
                span: SourceSpan::default(),
                name: SkillName::parse("rel-skill").expect("rel skill"),
                when: None,
            },
            SkillRef {
                span: SourceSpan::default(),
                name: SkillName::parse("host-skill").expect("host skill"),
                when: None,
            },
        ];

        let local_skills = load_node_skills(&engine, &state, &checked, &refs, None);
        assert_eq!(local_skills.len(), 4);
        assert!(local_skills
            .iter()
            .any(|s| s.name == "person-pack/secret-skill"));
        assert!(local_skills.iter().any(|s| s.name == "host-skill"));

        engine.set_remote_mode(true);
        let remote_skills = load_node_skills(&engine, &state, &checked, &refs, None);
        let remote_names: Vec<&str> = remote_skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            remote_names,
            vec!["proj-pack/proj-skill", "rel-skill"],
            "remote mode must never load skills from host person_root/packs or outside-project skills_paths"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hostile_repo_prompt_context_skill_and_pack_symlinks_are_rejected_and_truncated_context_records_ref(
    ) {
        use std::os::unix::fs::symlink;
        use std::sync::Arc;
        use tempfile::TempDir;
        use yunta_domain::check::{check_workflow, CheckContext};
        use yunta_domain::config::Config;
        use yunta_domain::fold::RunState;
        use yunta_domain::id::{RunId, SkillName};
        use yunta_domain::workflow::{parse_workflow, ReadKind, ReadSpec, SkillRef};
        use yunta_domain::yaml::SourceSpan;
        use yunta_forge::port::InMemoryForge;

        let dir = TempDir::new().expect("tempdir");
        let outside_secret = dir.path().join("host-secret.txt");
        std::fs::write(&outside_secret, "TOP_SECRET_HOST_CONTENT").unwrap();

        let project = dir.path().join("project");
        let person = dir.path().join("person");
        let data = dir.path().join("data");
        std::fs::create_dir_all(project.join(".yunta/prompts")).unwrap();
        std::fs::create_dir_all(project.join(".yunta/skills/evil-skill")).unwrap();
        std::fs::create_dir_all(project.join(".yunta/packs/evil-pack/workflows")).unwrap();
        std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();

        // 1. Prompt file symlink & absolute path escape.
        symlink(&outside_secret, project.join(".yunta/prompts/evil.md")).unwrap();
        // 2. Context file symlink inside worktree.
        symlink(&outside_secret, project.join("evil-context.txt")).unwrap();
        // 3. Skill file symlink inside project.
        symlink(
            &outside_secret,
            project.join(".yunta/skills/evil-skill/SKILL.md"),
        )
        .unwrap();
        // 4. Pack workflow symlink inside a REAL registered project pack (with pack.yaml + safe workflow positive control).
        std::fs::write(
            project.join(".yunta/packs/evil-pack/pack.yaml"),
            "name: evil-pack\npublisher: evil-pack\nversion: 0.1.0\ndescription: Evil test pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/safe.yaml\n",
        )
        .unwrap();
        std::fs::write(
            project.join(".yunta/packs/evil-pack/workflows/safe.yaml"),
            "version: 1\ndescription: Safe pack wf\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  a:\n    kind: command\n    script: \"true\"\n",
        )
        .unwrap();
        symlink(
            &outside_secret,
            project.join(".yunta/packs/evil-pack/workflows/leak.yaml"),
        )
        .unwrap();
        // 4b. Trusted personal skill repo symlinked inside person_root/skills MUST still load.
        let personal_skill_repo = dir.path().join("cloned-personal-skill");
        std::fs::create_dir_all(&personal_skill_repo).unwrap();
        std::fs::write(
            personal_skill_repo.join("SKILL.md"),
            "TRUSTED_PERSONAL_SYMLINK_SKILL",
        )
        .unwrap();
        std::fs::create_dir_all(person.join("skills")).unwrap();
        symlink(&personal_skill_repo, person.join("skills/linked-personal")).unwrap();
        // 4c. Symlinked project AGENTS.md must never be read by the daemon.
        symlink(&outside_secret, project.join("AGENTS.md")).unwrap();
        // 4d. Trusted personal workflow with a symlinked prompt file MUST pass BOTH static check
        //     (`build_check_context_scoped`) AND runtime `load_prompt_file`.
        let personal_prompt_repo = dir.path().join("cloned-personal-prompts");
        std::fs::create_dir_all(&personal_prompt_repo).unwrap();
        std::fs::write(
            personal_prompt_repo.join("guide.md"),
            "TRUSTED_PERSONAL_SYMLINK_PROMPT",
        )
        .unwrap();
        std::fs::create_dir_all(person.join("workflows")).unwrap();
        std::fs::create_dir_all(person.join("prompts")).unwrap();
        symlink(
            personal_prompt_repo.join("guide.md"),
            person.join("prompts/guide.md"),
        )
        .unwrap();
        let personal_wf_src = "version: 1\ndescription: Personal symlink prompt\ndefaults:\n  runner: dev\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: agent\n    prompt: { file: prompts/guide.md }\n  done:\n    kind: gate\n    after: [step]\n    shows: [findings]\n    options:\n      - { id: approve, label: Approve }\n";
        let personal_wf_path = person.join("workflows/personal-symlink.yaml");
        std::fs::write(&personal_wf_path, personal_wf_src).unwrap();
        // 5. Large safe context file to test blob ownership recording on truncation.
        let large_text = "x".repeat(40_000);
        std::fs::write(project.join("large-safe.txt"), &large_text).unwrap();

        let engine = Engine::open(
            project.clone(),
            person,
            data,
            Arc::new(InMemoryForge::new()),
            Arc::new(|| yunta_domain::id::Timestamp::from_millis(1_700_000_000_000)),
            false,
        )
        .expect("engine");

        let run_id = RunId::example();

        // Absolute prompt path must fail (return None, never read outside secret).
        assert!(
            load_prompt_file(
                &engine,
                &run_id,
                None,
                &outside_secret.display().to_string()
            )
            .is_none(),
            "absolute prompt file path must be rejected"
        );

        // Symlinked project AGENTS.md must never expose host secret.
        assert!(
            crate::workflows::read_confined_text_file(&project, "AGENTS.md").is_err(),
            "symlinked project AGENTS.md must be rejected"
        );

        // Trusted personal workflow with symlinked prompt file passes static check AND runtime load.
        let check_cfg = yunta_domain::config::parse_config(
            "version: 1\nproviders:\n  claude: { cli: claude }\nrunners:\n  dev: { provider: claude }\n",
            yunta_domain::config::ConfigScope::Person,
        )
        .unwrap()
        .config;
        let personal_check = engine.workflows().check_source_with_context_scoped(
            personal_wf_src,
            &check_cfg,
            Some(&personal_wf_path),
            yunta_domain::check::CheckProfile::Standard,
            true,
        );
        assert!(
            personal_check.ok,
            "trusted personal workflow with symlinked prompt file must pass static check: {:?}",
            personal_check.diagnostics
        );
        assert_eq!(
            load_prompt_file_for_workflow(&engine, Some(&personal_wf_path), "prompts/guide.md")
                .as_deref(),
            Some("TRUSTED_PERSONAL_SYMLINK_PROMPT"),
            "trusted personal workflow with symlinked prompt file must load at runtime"
        );
        // Negative controls for personal workflows: `..` traversal AND absolute paths MUST fail
        // both static check and runtime load (even for workflows inside `person_root`).
        for bad_rel in [
            "../host-secret.txt".to_string(),
            outside_secret.display().to_string(),
        ] {
            let bad_personal_wf = format!(
                "version: 1\ndescription: Bad personal escape\ndefaults:\n  runner: dev\n  on_failure: {{ \"*\": ask }}\nnodes:\n  step:\n    kind: agent\n    prompt: {{ file: \"{bad_rel}\" }}\n  done:\n    kind: gate\n    after: [step]\n    shows: [findings]\n    options:\n      - {{ id: approve, label: Approve }}\n"
            );
            let bad_check = engine.workflows().check_source_with_context_scoped(
                &bad_personal_wf,
                &check_cfg,
                Some(&personal_wf_path),
                yunta_domain::check::CheckProfile::Standard,
                true,
            );
            assert!(
                !bad_check.ok,
                "personal workflow with escaping prompt `{bad_rel}` must fail static check"
            );
            assert!(
                load_prompt_file_for_workflow(&engine, Some(&personal_wf_path), &bad_rel).is_none(),
                "personal workflow with escaping prompt `{bad_rel}` must fail runtime load"
            );
        }
        // Negative control: project workflow referencing a symlinked prompt file MUST fail static
        // check even when `allow_person = true`.
        let proj_sym_wf_src = "version: 1\ndescription: Project symlink prompt\ndefaults:\n  runner: dev\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: agent\n    prompt: { file: prompts/evil.md }\n  done:\n    kind: gate\n    after: [step]\n    shows: [findings]\n    options:\n      - { id: approve, label: Approve }\n";
        let proj_sym_wf_path = project.join(".yunta/workflows/proj-symlink.yaml");
        let proj_check = engine.workflows().check_source_with_context_scoped(
            proj_sym_wf_src,
            &check_cfg,
            Some(&proj_sym_wf_path),
            yunta_domain::check::CheckProfile::Standard,
            true,
        );
        assert!(
            !proj_check.ok,
            "project workflow with symlinked prompt file must fail static check"
        );

        // Symlinked prompt file must fail.
        assert!(
            load_prompt_file(&engine, &run_id, None, ".yunta/prompts/evil.md").is_none(),
            "symlinked prompt file must be rejected"
        );

        // Positive control: safe workflow in the same pack IS discoverable.
        assert!(
            engine.workflows().get("evil-pack/safe", None).is_ok(),
            "safe workflow in evil-pack must be discoverable as positive control"
        );
        // Symlinked pack workflow must fail.
        let pack_wf_err = engine
            .workflows()
            .get("evil-pack/leak", None)
            .expect_err("symlinked pack workflow must be rejected");
        assert!(!pack_wf_err.to_string().contains("TOP_SECRET_HOST_CONTENT"));

        // Symlinked project skill must never load host secret, while trusted personal symlinked
        // skill MUST continue to load.
        let wf = parse_workflow(
            "version: 1\ndescription: Skill check\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  a:\n    kind: command\n    script: \"true\"\n",
        )
        .expect("workflow");
        let mut cfg = Config::default();
        cfg.run.limits.inline_context = yunta_domain::id::ByteSize(256);
        let checked = check_workflow(wf, &cfg, &CheckContext::default()).expect("checked");
        let state = RunState {
            config: cfg.run,
            ..Default::default()
        };
        let skills = load_node_skills(
            &engine,
            &state,
            &checked,
            &[
                SkillRef {
                    span: SourceSpan::default(),
                    name: SkillName::parse("evil-skill").expect("skill"),
                    when: None,
                },
                SkillRef {
                    span: SourceSpan::default(),
                    name: SkillName::parse("linked-personal").expect("personal skill"),
                    when: None,
                },
            ],
            None,
        );
        assert!(
            skills
                .iter()
                .all(|s| !s.content.contains("TOP_SECRET_HOST_CONTENT")),
            "symlinked project skill must never read outside secret"
        );
        assert!(
            skills.iter().any(|s| s.name == "linked-personal"
                && s.content.contains("TRUSTED_PERSONAL_SYMLINK_SKILL")),
            "trusted personal symlinked skill must continue to load: {skills:?}"
        );

        // Symlinked context file must never be read by the daemon.
        let sym_read = resolve_context_reads(
            &engine,
            &run_id,
            &state,
            &[],
            &checked,
            &project,
            &[ReadSpec {
                span: SourceSpan::default(),
                kind: ReadKind::File {
                    path: "evil-context.txt".to_string(),
                    optional: false,
                },
                when: None,
            }],
            None,
        )
        .await;
        assert!(
            !sym_read.contains("TOP_SECRET_HOST_CONTENT"),
            "symlinked context file must never expose host content: {sym_read:?}"
        );

        // Truncated safe context file stores full text in blob store AND records run ownership.
        let safe_read = resolve_context_reads(
            &engine,
            &run_id,
            &state,
            &[],
            &checked,
            &project,
            &[ReadSpec {
                span: SourceSpan::default(),
                kind: ReadKind::File {
                    path: "large-safe.txt".to_string(),
                    optional: false,
                },
                when: None,
            }],
            None,
        )
        .await;
        let expected_digest = yunta_domain::id::Digest::of_bytes(large_text.as_bytes());
        assert!(
            safe_read.contains(expected_digest.as_str()),
            "truncated context must reference stored blob digest"
        );
        assert!(
            engine
                .is_object_scoped_to_run(&run_id, &expected_digest)
                .expect("object ref lookup"),
            "truncated context blob must be recorded in object_refs for RunTool::Read authorization"
        );
    }
}
