//! Span-preserving structural YAML edit operations built on `saphyr-parser`.
//!
//! Every operation locates exact UTF-8 byte spans from the parsed [`YamlNode`]
//! tree and patches only the touched regions, keeping untouched lines,
//! comments, blank lines, indentation, and key order byte-for-byte identical
//! across both flow and block YAML. Compiles cleanly for `wasm32-unknown-unknown`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::yaml::{parse_yaml, SourceSpan, YamlNode, YamlValue};

/// Closed set of structural edits applied to a workflow YAML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkflowEdit {
    /// Adds a new node block under `nodes:`.
    AddNode {
        id: String,
        kind: String,
        /// Prompt text for `agent`/`tasks`, command name for `command`, title for `pull_request`, or message for `gate`.
        detail: String,
    },
    /// Removes an existing node block under `nodes:`.
    RemoveNode { id: String },
    /// Renames a node and rewrites every reference to it (`after`, `to`, `nodes.<id>.`, `recommended_by`).
    RenameNode { from: String, to: String },
    /// Sets or replaces one key on the workflow root (`node: None`) or on a node (`node: Some(id)`).
    SetKey {
        node: Option<String>,
        key: String,
        value: String,
    },
    /// Removes one key from the workflow root (`node: None`) or from a node (`node: Some(id)`).
    RemoveKey { node: Option<String>, key: String },
    /// Connects `from` -> `to` by adding `from` to `to`'s `after` list.
    Connect { from: String, to: String },
    /// Disconnects `from` -> `to` by removing `from` from `to`'s `after` list.
    Disconnect { from: String, to: String },
    /// Appends an option entry to a gate node's `options:` sequence.
    AddOption {
        gate: String,
        id: String,
        label: String,
        to: Option<String>,
        max: Option<u32>,
    },
    /// Removes an option entry by `id` from a gate node's `options:` sequence.
    RemoveOption { gate: String, id: String },
    /// Moves an option entry to `index` inside a gate node's `options:` sequence.
    MoveOption {
        gate: String,
        id: String,
        index: usize,
    },
    /// Sets a route (`to: <target>`) on a gate option or failure key (`option_or_failure`).
    SetRoute {
        node: String,
        option_or_failure: String,
        to: String,
    },
    /// Removes a route (`to: ...`) from a gate option or failure key (`option_or_failure`).
    RemoveRoute {
        node: String,
        option_or_failure: String,
    },
}

/// Failure applying a [`WorkflowEdit`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EditError {
    #[error("workflow YAML is invalid: {0}")]
    InvalidYaml(String),
    #[error("workflow YAML has no `nodes:` mapping")]
    MissingNodesSection,
    #[error("node `{0}` not found in workflow YAML")]
    NodeNotFound(String),
    #[error("node `{0}` already exists in workflow YAML")]
    NodeAlreadyExists(String),
    #[error("option `{option}` not found on gate `{gate}`")]
    OptionNotFound { gate: String, option: String },
    #[error("key `{key}` not found")]
    KeyNotFound { key: String },
}

/// Applies a sequence of [`WorkflowEdit`] operations to `source`.
/// An empty slice returns `source` byte-for-byte unchanged.
pub fn apply_edits(source: &str, edits: &[WorkflowEdit]) -> Result<String, EditError> {
    if edits.is_empty() {
        return Ok(source.to_string());
    }
    let mut current = source.to_string();
    for edit in edits {
        current = apply_edit(&current, edit)?;
    }
    Ok(current)
}

/// Applies one [`WorkflowEdit`] to `source`, preserving all untouched lines and comments.
pub fn apply_edit(source: &str, edit: &WorkflowEdit) -> Result<String, EditError> {
    let root = parse_yaml(source).map_err(|e| EditError::InvalidYaml(e.to_string()))?;
    let root_map = root
        .as_mapping("workflow")
        .map_err(|e| EditError::InvalidYaml(e.to_string()))?;

    match edit {
        WorkflowEdit::AddNode { id, kind, detail } => {
            let (_, nodes_node) = root_map
                .get("nodes")
                .ok_or(EditError::MissingNodesSection)?;
            let nodes_map = nodes_node
                .as_mapping("nodes")
                .map_err(|_| EditError::MissingNodesSection)?;
            if nodes_map.contains_key(id) {
                return Err(EditError::NodeAlreadyExists(id.clone()));
            }
            if is_flow_mapping(source, nodes_node) {
                let flow_val = format_flow_new_node(kind, detail);
                return Ok(insert_flow_map_entry(source, nodes_node, id, &flow_val));
            }
            let indent = block_map_indent(nodes_map, 2);
            let inner = indent + 2;
            let block = format_block_new_node(id, kind, detail, indent, inner);
            Ok(insert_block_map_raw(source, nodes_node, &block))
        }
        WorkflowEdit::RemoveNode { id } => {
            let (_, nodes_node) = root_map
                .get("nodes")
                .ok_or(EditError::MissingNodesSection)?;
            let nodes_map = nodes_node
                .as_mapping("nodes")
                .map_err(|_| EditError::MissingNodesSection)?;
            if !nodes_map.contains_key(id) {
                return Err(EditError::NodeNotFound(id.clone()));
            }
            remove_map_entry(source, nodes_node, id)
        }
        WorkflowEdit::RenameNode { from, to } => {
            let (_, nodes_node) = root_map
                .get("nodes")
                .ok_or(EditError::MissingNodesSection)?;
            let nodes_map = nodes_node
                .as_mapping("nodes")
                .map_err(|_| EditError::MissingNodesSection)?;
            if !nodes_map.contains_key(from) {
                return Err(EditError::NodeNotFound(from.clone()));
            }
            if nodes_map.contains_key(to) {
                return Err(EditError::NodeAlreadyExists(to.clone()));
            }
            let mut patches: Vec<(usize, usize, String)> = Vec::new();
            if let Some((key_span, _)) = nodes_map.get(from) {
                patches.push((
                    key_span.start_byte,
                    key_span.end_byte,
                    replace_scalar_preserving_quotes(source, *key_span, to),
                ));
            }
            collect_rename_patches(source, &root, from, to, &mut patches);
            Ok(apply_byte_patches(source, patches))
        }
        WorkflowEdit::SetKey { node, key, value } => {
            if let Some(node_id) = node {
                let node_val = find_node_mapping(root_map, node_id)?;
                Ok(set_map_entry(source, node_val, key, value, 4))
            } else {
                Ok(set_root_map_entry(source, &root, root_map, key, value))
            }
        }
        WorkflowEdit::RemoveKey { node, key } => {
            if let Some(node_id) = node {
                let node_val = find_node_mapping(root_map, node_id)?;
                remove_map_entry(source, node_val, key)
            } else {
                remove_map_entry(source, &root, key)
            }
        }
        WorkflowEdit::Connect { from, to } => {
            let node_val = find_node_mapping(root_map, to)?;
            let node_map = node_val
                .as_mapping("node")
                .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
            if let Some((_, after_node)) = node_map.get("after") {
                let items = extract_string_seq(after_node)?;
                if items.iter().any(|item| item == from) {
                    return Ok(source.to_string());
                }
                Ok(append_string_seq_item(source, after_node, from))
            } else {
                Ok(set_map_entry(
                    source,
                    node_val,
                    "after",
                    &format!("[{from}]"),
                    4,
                ))
            }
        }
        WorkflowEdit::Disconnect { from, to } => {
            let node_val = find_node_mapping(root_map, to)?;
            let node_map = node_val
                .as_mapping("node")
                .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
            let Some((_, after_node)) = node_map.get("after") else {
                return Ok(source.to_string());
            };
            let items = extract_string_seq(after_node)?;
            let remaining: Vec<String> = items.into_iter().filter(|i| i != from).collect();
            if remaining.is_empty() {
                remove_map_entry(source, node_val, "after")
            } else if is_flow_seq(source, after_node) {
                let replacement = format!("[{}]", remaining.join(", "));
                Ok(patch_span(
                    source,
                    after_node.span.start_byte,
                    after_node.span.end_byte,
                    &replacement,
                ))
            } else {
                remove_block_seq_item(source, after_node, |item| {
                    item.as_scalar_string("after").ok().as_deref() == Some(from.as_str())
                })
            }
        }
        WorkflowEdit::AddOption {
            gate,
            id,
            label,
            to,
            max,
        } => {
            let node_val = find_node_mapping(root_map, gate)?;
            let node_map = node_val
                .as_mapping("gate")
                .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
            let mut fields = vec![
                format!("id: {}", format_scalar_value(id)),
                format!("label: {}", format_scalar_value(label)),
            ];
            if let Some(target) = to {
                fields.push(format!("to: {}", format_scalar_value(target)));
            }
            if let Some(m) = max {
                fields.push(format!("max: {m}"));
            }
            let flow_entry = format!("{{ {} }}", fields.join(", "));

            if let Some((_, opts_node)) = node_map.get("options") {
                if is_flow_seq(source, opts_node) {
                    Ok(insert_flow_seq_item(source, opts_node, &flow_entry))
                } else {
                    let seq_indent = block_seq_indent(source, opts_node, 6);
                    let line = format!("{}- {flow_entry}\n", " ".repeat(seq_indent));
                    Ok(insert_block_seq_raw(source, opts_node, &line))
                }
            } else if is_flow_mapping(source, node_val) {
                Ok(insert_flow_map_entry(
                    source,
                    node_val,
                    "options",
                    &format!("[{flow_entry}]"),
                ))
            } else {
                let indent = block_map_indent(node_map, 4);
                let block = format!(
                    "{}options:\n{}- {flow_entry}\n",
                    " ".repeat(indent),
                    " ".repeat(indent + 2)
                );
                Ok(insert_block_map_raw(source, node_val, &block))
            }
        }
        WorkflowEdit::RemoveOption { gate, id } => {
            let node_val = find_node_mapping(root_map, gate)?;
            let opts_node = find_gate_options(node_val, gate, id)?;
            let opts = opts_node
                .as_seq("options")
                .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
            let pos = find_option_index(opts, id).ok_or_else(|| EditError::OptionNotFound {
                gate: gate.clone(),
                option: id.clone(),
            })?;
            if is_flow_seq(source, opts_node) {
                Ok(remove_flow_seq_index(source, opts_node, opts, pos))
            } else if let Some(opt_node) = opts.get(pos) {
                let (s, e) = block_seq_item_span(source, opt_node);
                Ok(patch_span(source, s, e, ""))
            } else {
                Ok(source.to_string())
            }
        }
        WorkflowEdit::MoveOption { gate, id, index } => {
            let node_val = find_node_mapping(root_map, gate)?;
            let opts_node = find_gate_options(node_val, gate, id)?;
            let opts = opts_node
                .as_seq("options")
                .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
            let cur = find_option_index(opts, id).ok_or_else(|| EditError::OptionNotFound {
                gate: gate.clone(),
                option: id.clone(),
            })?;
            if opts.len() <= 1 {
                return Ok(source.to_string());
            }
            let target = (*index).min(opts.len() - 1);
            if cur == target {
                return Ok(source.to_string());
            }
            if is_flow_seq(source, opts_node) {
                let mut texts: Vec<String> = opts
                    .iter()
                    .map(|item| {
                        source
                            .get(item.span.start_byte..item.span.end_byte)
                            .unwrap_or("")
                            .trim()
                            .to_string()
                    })
                    .collect();
                let moved = texts.remove(cur);
                texts.insert(target, moved);
                let replacement = format!("[{}]", texts.join(", "));
                Ok(patch_span(
                    source,
                    opts_node.span.start_byte,
                    opts_node.span.end_byte,
                    &replacement,
                ))
            } else {
                let spans: Vec<(usize, usize)> = opts
                    .iter()
                    .map(|item| block_seq_item_span(source, item))
                    .collect();
                let first_start = spans.first().map_or(0, |(s, _)| *s);
                let last_end = spans.last().map_or(0, |(_, e)| *e);
                let mut slices: Vec<String> = spans
                    .iter()
                    .map(|&(s, e)| {
                        let mut chunk = source.get(s..e).unwrap_or("").to_string();
                        if !chunk.ends_with('\n') {
                            chunk.push('\n');
                        }
                        chunk
                    })
                    .collect();
                let moved = slices.remove(cur);
                slices.insert(target, moved);
                let mut joined = slices.concat();
                if !source
                    .get(first_start..last_end)
                    .unwrap_or("")
                    .ends_with('\n')
                    && joined.ends_with('\n')
                {
                    joined.pop();
                }
                Ok(patch_span(source, first_start, last_end, &joined))
            }
        }
        WorkflowEdit::SetRoute {
            node,
            option_or_failure,
            to,
        } => {
            let node_val = find_node_mapping(root_map, node)?;
            let node_map = node_val
                .as_mapping("node")
                .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
            if let Some((_, opts_node)) = node_map.get("options") {
                if let Ok(opts) = opts_node.as_seq("options") {
                    if let Some(pos) = find_option_index(opts, option_or_failure) {
                        if let Some(opt_node) = opts.get(pos) {
                            let indent = opt_node.span.start_col.saturating_sub(1).max(8);
                            return Ok(set_map_entry(source, opt_node, "to", to, indent));
                        }
                    }
                }
            }
            // Otherwise set route on `on_failure` (failure `to` routes require a `max` bound).
            let route_val = format!("{{ to: {to}, max: 1 }}");
            if let Some((_, fail_node)) = node_map.get("on_failure") {
                let indent = node_map
                    .get("on_failure")
                    .map_or(6, |(ks, _)| ks.start_col.saturating_sub(1) + 2);
                Ok(set_map_entry(
                    source,
                    fail_node,
                    option_or_failure,
                    &route_val,
                    indent,
                ))
            } else {
                let entry = format!("{option_or_failure}: {route_val}");
                Ok(set_map_entry(
                    source,
                    node_val,
                    "on_failure",
                    &format!("{{ {entry}, \"*\": ask }}"),
                    4,
                ))
            }
        }
        WorkflowEdit::RemoveRoute {
            node,
            option_or_failure,
        } => {
            let node_val = find_node_mapping(root_map, node)?;
            let node_map = node_val
                .as_mapping("node")
                .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
            if let Some((_, opts_node)) = node_map.get("options") {
                if let Ok(opts) = opts_node.as_seq("options") {
                    if let Some(pos) = find_option_index(opts, option_or_failure) {
                        if let Some(opt_node) = opts.get(pos) {
                            return match remove_map_entry(source, opt_node, "to") {
                                Ok(updated) => Ok(updated),
                                Err(EditError::KeyNotFound { .. }) => Ok(source.to_string()),
                                Err(err) => Err(err),
                            };
                        }
                    }
                }
            }
            if let Some((_, fail_node)) = node_map.get("on_failure") {
                if let Ok(fail_map) = fail_node.as_mapping("on_failure") {
                    if fail_map.contains_key(option_or_failure) {
                        return remove_map_entry(source, fail_node, option_or_failure);
                    }
                }
            }
            Err(EditError::OptionNotFound {
                gate: node.clone(),
                option: option_or_failure.clone(),
            })
        }
    }
}

fn find_node_mapping<'a>(
    root_map: &'a indexmap::IndexMap<String, (SourceSpan, YamlNode)>,
    id: &str,
) -> Result<&'a YamlNode, EditError> {
    let (_, nodes_node) = root_map
        .get("nodes")
        .ok_or(EditError::MissingNodesSection)?;
    let nodes_map = nodes_node
        .as_mapping("nodes")
        .map_err(|_| EditError::MissingNodesSection)?;
    nodes_map
        .get(id)
        .map(|(_, v)| v)
        .ok_or_else(|| EditError::NodeNotFound(id.to_string()))
}

fn find_gate_options<'a>(
    node_val: &'a YamlNode,
    gate: &str,
    option: &str,
) -> Result<&'a YamlNode, EditError> {
    let node_map = node_val
        .as_mapping("gate")
        .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
    node_map
        .get("options")
        .map(|(_, v)| v)
        .ok_or_else(|| EditError::OptionNotFound {
            gate: gate.to_string(),
            option: option.to_string(),
        })
}

fn find_option_index(opts: &[YamlNode], id: &str) -> Option<usize> {
    opts.iter().position(|item| {
        item.as_mapping("option")
            .ok()
            .and_then(|m| m.get("id"))
            .and_then(|(_, v)| v.as_scalar_string("id").ok())
            .as_deref()
            == Some(id)
    })
}

fn extract_string_seq(node: &YamlNode) -> Result<Vec<String>, EditError> {
    let items = node
        .as_seq("sequence")
        .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(
            item.as_scalar_string("item")
                .map_err(|e| EditError::InvalidYaml(e.to_string()))?,
        );
    }
    Ok(out)
}

fn is_flow_mapping(source: &str, node: &YamlNode) -> bool {
    source.as_bytes().get(node.span.start_byte) == Some(&b'{')
}

fn is_flow_seq(source: &str, node: &YamlNode) -> bool {
    source.as_bytes().get(node.span.start_byte) == Some(&b'[')
}

/// Computes the exact end byte of the last actual token inside `node` so trailing
/// sibling comments are never swallowed by `saphyr-parser`'s container end marker.
fn last_content_byte(source: &str, node: &YamlNode) -> usize {
    match &node.value {
        YamlValue::Mapping(map) => {
            if is_flow_mapping(source, node) {
                node.span.end_byte
            } else {
                map.values()
                    .last()
                    .map(|(ks, v)| {
                        let vb = last_content_byte(source, v);
                        vb.max(ks.end_byte)
                    })
                    .unwrap_or(node.span.end_byte)
            }
        }
        YamlValue::Sequence(items) => {
            if is_flow_seq(source, node) {
                node.span.end_byte
            } else {
                items
                    .last()
                    .map(|v| last_content_byte(source, v))
                    .unwrap_or(node.span.end_byte)
            }
        }
        _ => node.span.end_byte,
    }
}

fn line_start_byte(source: &str, pos: usize) -> usize {
    let clamped = pos.min(source.len());
    match source.get(..clamped).and_then(|s| s.rfind('\n')) {
        Some(nl) => nl + 1,
        None => 0,
    }
}

fn line_end_byte(source: &str, pos: usize) -> usize {
    let clamped = pos.min(source.len());
    // If `pos` is already sitting right after a newline (e.g. from a trailing newline scalar),
    // avoid swallowing the next line.
    if clamped > 0 && source.as_bytes().get(clamped - 1) == Some(&b'\n') {
        return clamped;
    }
    match source.get(clamped..).and_then(|s| s.find('\n')) {
        Some(rel) => clamped + rel + 1,
        None => source.len(),
    }
}

fn block_map_indent(
    map: &indexmap::IndexMap<String, (SourceSpan, YamlNode)>,
    fallback: usize,
) -> usize {
    map.values()
        .next()
        .map(|(ks, _)| ks.start_col.saturating_sub(1))
        .unwrap_or(fallback)
}

fn block_seq_indent(source: &str, seq_node: &YamlNode, fallback: usize) -> usize {
    if let YamlValue::Sequence(items) = &seq_node.value {
        if let Some(first) = items.first() {
            let (s, _) = block_seq_item_span(source, first);
            let line = source.get(s..).unwrap_or("");
            let spaces = line.bytes().take_while(|&b| b == b' ').count();
            return spaces;
        }
    }
    fallback
}

/// Computes the full line-aligned byte span of one block sequence element,
/// including its leading `- ` marker and any indented continuation lines.
fn block_seq_item_span(source: &str, item: &YamlNode) -> (usize, usize) {
    let mut start = line_start_byte(source, item.span.start_byte);
    // If the item begins on the line below `-` (rare block style), walk back to the `-` line.
    if !source
        .get(start..item.span.start_byte)
        .unwrap_or("")
        .contains('-')
        && start > 0
    {
        let prev_start = line_start_byte(source, start - 1);
        if source
            .get(prev_start..start)
            .unwrap_or("")
            .trim_start()
            .starts_with('-')
        {
            start = prev_start;
        }
    }
    let end = line_end_byte(source, last_content_byte(source, item));
    (start, end)
}

fn patch_span(source: &str, start: usize, end: usize, replacement: &str) -> String {
    let s = start.min(source.len());
    let e = end.clamp(s, source.len());
    let mut out = String::with_capacity(source.len() + replacement.len());
    out.push_str(source.get(..s).unwrap_or(""));
    out.push_str(replacement);
    out.push_str(source.get(e..).unwrap_or(""));
    out
}

fn apply_byte_patches(source: &str, mut patches: Vec<(usize, usize, String)>) -> String {
    patches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut out = source.to_string();
    let mut last_start = usize::MAX;
    for (s, e, rep) in patches {
        if e > last_start {
            continue;
        }
        out = patch_span(&out, s, e, &rep);
        last_start = s;
    }
    out
}

fn set_root_map_entry(
    source: &str,
    root: &YamlNode,
    root_map: &indexmap::IndexMap<String, (SourceSpan, YamlNode)>,
    key: &str,
    value: &str,
) -> String {
    if is_flow_mapping(source, root) || root_map.contains_key(key) {
        return set_map_entry(source, root, key, value, 0);
    }
    // Insert new root keys right before `nodes:` when present, matching standard layout.
    if let Some((nodes_ks, _)) = root_map.get("nodes") {
        let pos = line_start_byte(source, nodes_ks.start_byte);
        let indent = " ".repeat(nodes_ks.start_col.saturating_sub(1));
        let rendered_key = format_yaml_key(key);
        let line = format!("{indent}{rendered_key}: {value}\n");
        return patch_span(source, pos, pos, &line);
    }
    set_map_entry(source, root, key, value, 0)
}

fn set_map_entry(
    source: &str,
    map_node: &YamlNode,
    key: &str,
    value: &str,
    fallback_indent: usize,
) -> String {
    let Ok(map) = map_node.as_mapping("mapping") else {
        return source.to_string();
    };
    if is_flow_mapping(source, map_node) {
        if let Some((_, existing_val)) = map.get(key) {
            return patch_span(
                source,
                existing_val.span.start_byte,
                existing_val.span.end_byte,
                value,
            );
        }
        return insert_flow_map_entry(source, map_node, key, value);
    }

    let indent = block_map_indent(map, fallback_indent);
    let rendered_key = format_yaml_key(key);
    let new_entry = format!("{}{rendered_key}: {value}\n", " ".repeat(indent));
    if let Some((ks, existing_val)) = map.get(key) {
        let start = line_start_byte(source, ks.start_byte);
        let end = line_end_byte(source, last_content_byte(source, existing_val));
        let line_prefix = source.get(start..ks.start_byte).unwrap_or("");
        if line_prefix.trim_start().starts_with('-') {
            // First key of a block mapping nested inline after `- ` (e.g. `- id: foo`).
            let val_end = line_end_byte(source, last_content_byte(source, existing_val));
            let had_nl = source
                .get(ks.start_byte..val_end)
                .unwrap_or("")
                .ends_with('\n');
            let rep = if had_nl {
                format!("{rendered_key}: {value}\n")
            } else {
                format!("{rendered_key}: {value}")
            };
            return patch_span(source, ks.start_byte, val_end, &rep);
        }
        let had_nl = source.get(start..end).unwrap_or("").ends_with('\n');
        let rep = if had_nl {
            new_entry
        } else {
            new_entry.trim_end_matches('\n').to_string()
        };
        return patch_span(source, start, end, &rep);
    }
    insert_block_map_raw(source, map_node, &new_entry)
}

fn remove_map_entry(source: &str, map_node: &YamlNode, key: &str) -> Result<String, EditError> {
    let map = map_node
        .as_mapping("mapping")
        .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
    let Some((ks, val)) = map.get(key) else {
        return Err(EditError::KeyNotFound {
            key: key.to_string(),
        });
    };
    if is_flow_mapping(source, map_node) {
        return Ok(remove_flow_map_entry(source, map_node, *ks, val));
    }
    let start = line_start_byte(source, ks.start_byte);
    let end = line_end_byte(source, last_content_byte(source, val));
    let line_prefix = source.get(start..ks.start_byte).unwrap_or("");
    if line_prefix.trim_start().starts_with('-') && map.len() > 1 {
        // Removing the first key of a `- key: val` block sequence item promotes the next key
        // onto the `- ` line so YAML structure remains valid.
        if let Some((_, (next_ks, _))) = map.get_index(1) {
            return Ok(patch_span(source, ks.start_byte, next_ks.start_byte, ""));
        }
    }
    Ok(patch_span(source, start, end, ""))
}

fn insert_block_map_raw(source: &str, map_node: &YamlNode, raw_block: &str) -> String {
    let last_byte = last_content_byte(source, map_node);
    let insert_at = line_end_byte(source, last_byte);
    let needs_leading_nl = insert_at > 0 && source.as_bytes().get(insert_at - 1) != Some(&b'\n');
    let mut payload = String::new();
    if needs_leading_nl {
        payload.push('\n');
    }
    payload.push_str(raw_block);
    if !source.ends_with('\n') && insert_at == source.len() && payload.ends_with('\n') {
        payload.pop();
    }
    patch_span(source, insert_at, insert_at, &payload)
}

fn insert_block_seq_raw(source: &str, seq_node: &YamlNode, raw_item: &str) -> String {
    let last_byte = last_content_byte(source, seq_node);
    let insert_at = line_end_byte(source, last_byte);
    let needs_leading_nl = insert_at > 0 && source.as_bytes().get(insert_at - 1) != Some(&b'\n');
    let mut payload = String::new();
    if needs_leading_nl {
        payload.push('\n');
    }
    payload.push_str(raw_item);
    if !source.ends_with('\n') && insert_at == source.len() && payload.ends_with('\n') {
        payload.pop();
    }
    patch_span(source, insert_at, insert_at, &payload)
}

fn flow_close_byte(source: &str, node: &YamlNode, closer: char) -> usize {
    let end = node.span.end_byte.min(source.len());
    let start = node.span.start_byte.min(end);
    if let Some(rel) = source.get(start..end).and_then(|s| s.rfind(closer)) {
        start + rel
    } else if let Some(rel) = source.get(start..).and_then(|s| s.find(closer)) {
        start + rel
    } else {
        end
    }
}

fn insert_flow_map_entry(source: &str, map_node: &YamlNode, key: &str, value: &str) -> String {
    let rendered_key = format_yaml_key(key);
    let close = flow_close_byte(source, map_node, '}');
    let inner = source
        .get(map_node.span.start_byte + 1..close)
        .unwrap_or("");
    let trimmed_end = inner.trim_end();
    let insert_pos = map_node.span.start_byte + 1 + trimmed_end.len();
    let sep = if trimmed_end.is_empty() || trimmed_end.ends_with(',') {
        " "
    } else {
        ", "
    };
    let trailing = if trimmed_end.is_empty() && inner.is_empty() {
        " "
    } else {
        ""
    };
    let payload = format!("{sep}{rendered_key}: {value}{trailing}");
    patch_span(source, insert_pos, insert_pos, &payload)
}

fn remove_flow_map_entry(
    source: &str,
    map_node: &YamlNode,
    key_span: SourceSpan,
    val: &YamlNode,
) -> String {
    let open = map_node.span.start_byte + 1;
    let close = flow_close_byte(source, map_node, '}');
    let after = source.get(val.span.end_byte..close).unwrap_or("");
    if let Some(comma_rel) = after.find(',') {
        let mut cut_end = val.span.end_byte + comma_rel + 1;
        while source
            .as_bytes()
            .get(cut_end)
            .is_some_and(|b| *b == b' ' || *b == b'\t')
        {
            cut_end += 1;
        }
        return patch_span(source, key_span.start_byte, cut_end, "");
    }
    let before = source.get(open..key_span.start_byte).unwrap_or("");
    if let Some(comma_rel) = before.rfind(',') {
        let cut_start = open + comma_rel;
        return patch_span(source, cut_start, val.span.end_byte, "");
    }
    patch_span(source, key_span.start_byte, val.span.end_byte, "")
}

fn append_string_seq_item(source: &str, seq_node: &YamlNode, item: &str) -> String {
    if is_flow_seq(source, seq_node) {
        insert_flow_seq_item(source, seq_node, item)
    } else {
        let indent = block_seq_indent(source, seq_node, 6);
        let line = format!("{}- {item}\n", " ".repeat(indent));
        insert_block_seq_raw(source, seq_node, &line)
    }
}

fn insert_flow_seq_item(source: &str, seq_node: &YamlNode, item: &str) -> String {
    let close = flow_close_byte(source, seq_node, ']');
    let inner = source
        .get(seq_node.span.start_byte + 1..close)
        .unwrap_or("");
    let trimmed = inner.trim_end();
    let insert_pos = seq_node.span.start_byte + 1 + trimmed.len();
    let payload = if trimmed.is_empty() {
        item.to_string()
    } else if trimmed.ends_with(',') {
        format!(" {item}")
    } else {
        format!(", {item}")
    };
    patch_span(source, insert_pos, insert_pos, &payload)
}

fn remove_flow_seq_index(
    source: &str,
    seq_node: &YamlNode,
    items: &[YamlNode],
    idx: usize,
) -> String {
    let remaining: Vec<&str> = items
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != idx)
        .map(|(_, item)| {
            source
                .get(item.span.start_byte..item.span.end_byte)
                .unwrap_or("")
                .trim()
        })
        .collect();
    let replacement = format!("[{}]", remaining.join(", "));
    patch_span(
        source,
        seq_node.span.start_byte,
        seq_node.span.end_byte,
        &replacement,
    )
}

fn remove_block_seq_item<F>(source: &str, seq_node: &YamlNode, pred: F) -> Result<String, EditError>
where
    F: Fn(&YamlNode) -> bool,
{
    let items = seq_node
        .as_seq("sequence")
        .map_err(|e| EditError::InvalidYaml(e.to_string()))?;
    if let Some(item) = items.iter().find(|it| pred(it)) {
        let (s, e) = block_seq_item_span(source, item);
        return Ok(patch_span(source, s, e, ""));
    }
    Ok(source.to_string())
}

fn format_yaml_key(key: &str) -> String {
    if key == "*" || key.contains([':', ' ', '{', '}', '[', ']', ',', '#', '"', '\'']) {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    } else {
        key.to_string()
    }
}

fn format_scalar_value(val: &str) -> String {
    if val.is_empty()
        || val.starts_with([
            ' ', '-', '?', ':', '{', '}', '[', ']', ',', '&', '*', '#', '!', '|', '>', '\'', '"',
            '%', '@', '`',
        ])
        || val.contains(": ")
        || val.contains(" #")
        || val.contains([',', '{', '}', '[', ']', '\n'])
    {
        serde_json::to_string(val).unwrap_or_else(|_| format!("\"{val}\""))
    } else {
        val.to_string()
    }
}

fn format_block_new_node(
    id: &str,
    kind: &str,
    detail: &str,
    indent: usize,
    inner: usize,
) -> String {
    let pad = " ".repeat(indent);
    let ip = " ".repeat(inner);
    let mut lines = vec![format!("{pad}{id}:"), format!("{ip}kind: {kind}")];
    match kind {
        "command" => lines.push(format!("{ip}run: {}", format_scalar_value(detail))),
        "gate" => {
            lines.push(format!("{ip}message: {}", format_scalar_value(detail)));
            lines.push(format!("{ip}options:"));
            lines.push(format!(
                "{}- {{ id: approve, label: Approve }}",
                " ".repeat(inner + 2)
            ));
        }
        "pull_request" => lines.push(format!("{ip}title: {}", format_scalar_value(detail))),
        "tasks" => {
            lines.push(format!("{ip}plan: self"));
            lines.push(format!("{ip}prompt: {}", format_scalar_value(detail)));
        }
        _ => lines.push(format!("{ip}prompt: {}", format_scalar_value(detail))),
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn format_flow_new_node(kind: &str, detail: &str) -> String {
    let d = format_scalar_value(detail);
    match kind {
        "command" => format!("{{ kind: command, run: {d} }}"),
        "gate" => {
            format!("{{ kind: gate, message: {d}, options: [{{ id: approve, label: Approve }}] }}")
        }
        "pull_request" => format!("{{ kind: pull_request, title: {d} }}"),
        "tasks" => format!("{{ kind: tasks, plan: self, prompt: {d} }}"),
        _ => format!("{{ kind: {kind}, prompt: {d} }}"),
    }
}

fn replace_scalar_preserving_quotes(source: &str, span: SourceSpan, new_val: &str) -> String {
    let raw = source.get(span.start_byte..span.end_byte).unwrap_or("");
    if raw.starts_with('"') && raw.ends_with('"') {
        serde_json::to_string(new_val).unwrap_or_else(|_| format!("\"{new_val}\""))
    } else if raw.starts_with('\'') && raw.ends_with('\'') {
        format!("'{}'", new_val.replace('\'', "''"))
    } else {
        new_val.to_string()
    }
}

/// Walks the parsed workflow AST collecting exact byte-span patches for renaming node `from` -> `to`.
fn collect_rename_patches(
    source: &str,
    node: &YamlNode,
    from: &str,
    to: &str,
    patches: &mut Vec<(usize, usize, String)>,
) {
    let Ok(root_map) = node.as_mapping("workflow") else {
        return;
    };
    if let Some((_, outputs_node)) = root_map.get("outputs") {
        collect_nodes_prefix_patches(source, outputs_node, from, to, patches);
    }
    let Some((_, nodes_node)) = root_map.get("nodes") else {
        return;
    };
    let Ok(nodes_map) = nodes_node.as_mapping("nodes") else {
        return;
    };
    for (_, (_, nd)) in nodes_map {
        let Ok(nmap) = nd.as_mapping("node") else {
            continue;
        };
        if let Some((_, after)) = nmap.get("after") {
            if let Ok(seq) = after.as_seq("after") {
                for item in seq {
                    if item.as_scalar_string("after").ok().as_deref() == Some(from) {
                        patches.push((
                            item.span.start_byte,
                            item.span.end_byte,
                            replace_scalar_preserving_quotes(source, item.span, to),
                        ));
                    }
                }
            }
        }
        if let Some((_, rec)) = nmap.get("recommended_by") {
            if rec.as_scalar_string("recommended_by").ok().as_deref() == Some(from) {
                patches.push((
                    rec.span.start_byte,
                    rec.span.end_byte,
                    replace_scalar_preserving_quotes(source, rec.span, to),
                ));
            }
        }
        if let Some((_, opts)) = nmap.get("options") {
            if let Ok(seq) = opts.as_seq("options") {
                for opt in seq {
                    if let Ok(omap) = opt.as_mapping("option") {
                        if let Some((_, target)) = omap.get("to") {
                            if target.as_scalar_string("to").ok().as_deref() == Some(from) {
                                patches.push((
                                    target.span.start_byte,
                                    target.span.end_byte,
                                    replace_scalar_preserving_quotes(source, target.span, to),
                                ));
                            }
                        }
                        for expr_key in ["requires", "fits"] {
                            if let Some((_, enode)) = omap.get(expr_key) {
                                collect_nodes_prefix_patches(source, enode, from, to, patches);
                            }
                        }
                    }
                }
            }
        }
        if let Some((_, on_fail)) = nmap.get("on_failure") {
            if let Ok(fmap) = on_fail.as_mapping("on_failure") {
                for (_, (_, route)) in fmap {
                    if let Ok(rmap) = route.as_mapping("route") {
                        if let Some((_, target)) = rmap.get("to") {
                            if target.as_scalar_string("to").ok().as_deref() == Some(from) {
                                patches.push((
                                    target.span.start_byte,
                                    target.span.end_byte,
                                    replace_scalar_preserving_quotes(source, target.span, to),
                                ));
                            }
                        }
                    }
                }
            }
        }
        for key in [
            "when", "shows", "context", "plan", "spec", "prompt", "title", "skills", "criteria",
            "inputs", "gates",
        ] {
            if let Some((_, child)) = nmap.get(key) {
                collect_nodes_prefix_patches(source, child, from, to, patches);
            }
        }
    }
}

fn collect_nodes_prefix_patches(
    source: &str,
    node: &YamlNode,
    from: &str,
    to: &str,
    patches: &mut Vec<(usize, usize, String)>,
) {
    match &node.value {
        YamlValue::String(_) => {
            let raw = source
                .get(node.span.start_byte..node.span.end_byte)
                .unwrap_or("");
            let needle_node = format!("nodes.{from}.");
            let repl_node = format!("nodes.{to}.");
            let needle_gate = format!("gates.{from}");
            let mut updated = if raw.contains(&needle_node) {
                replace_prefix_token(raw, &needle_node, &repl_node)
            } else {
                raw.to_string()
            };
            // Replace `gates.<from>` only at identifier boundaries.
            if updated.contains(&needle_gate) {
                updated = replace_ident_token(&updated, &needle_gate, &format!("gates.{to}"));
            }
            if updated != raw {
                patches.push((node.span.start_byte, node.span.end_byte, updated));
            }
        }
        YamlValue::Sequence(items) => {
            for item in items {
                collect_nodes_prefix_patches(source, item, from, to, patches);
            }
        }
        YamlValue::Mapping(map) => {
            for (_, (_, v)) in map {
                collect_nodes_prefix_patches(source, v, from, to, patches);
            }
        }
        _ => {}
    }
}

fn replace_prefix_token(text: &str, needle: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    while let Some(rel) = text.get(cursor..).and_then(|s| s.find(needle)) {
        let start = cursor + rel;
        let end = start + needle.len();
        let before_ok = start == 0
            || !bytes.get(start - 1).is_some_and(|b| {
                b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' || *b == b'.'
            });
        out.push_str(text.get(cursor..start).unwrap_or(""));
        if before_ok {
            out.push_str(replacement);
        } else {
            out.push_str(needle);
        }
        cursor = end;
    }
    out.push_str(text.get(cursor..).unwrap_or(""));
    out
}

fn replace_ident_token(text: &str, needle: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    while let Some(rel) = text.get(cursor..).and_then(|s| s.find(needle)) {
        let start = cursor + rel;
        let end = start + needle.len();
        let before_ok = start == 0
            || !bytes
                .get(start - 1)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-');
        let after_ok = !bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-');
        out.push_str(text.get(cursor..start).unwrap_or(""));
        if before_ok && after_ok {
            out.push_str(replacement);
        } else {
            out.push_str(needle);
        }
        cursor = end;
    }
    out.push_str(text.get(cursor..).unwrap_or(""));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::parse_workflow;

    const COMMENTED_WF: &str = r#"# Top-level workflow comment
version: 1
description: Commented workflow for span-preserving edit tests
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  # Planning node comment
  plan:
    kind: agent
    prompt: Draft a plan.
    outputs: { tasks: tasks }
  # Approval gate comment
  approve:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    options:
      - { id: approve, label: Approve }
      - { id: revise, label: Revise, to: plan, max: 2 }
"#;

    const BLOCK_STYLE_WF: &str = r#"# Block-style workflow with block sequences and block options
version: 1
description: Block style test
defaults:
  runner: builder
  on_failure:
    "*": ask
nodes:
  # First node
  plan:
    kind: agent
    prompt: |
      Draft a detailed plan.
      Keep steps concise.
    outputs:
      tasks: tasks
  # Gate with multi-line block options and block after list
  approve:
    kind: gate
    after:
      - plan
    shows:
      - nodes.plan.tasks
    options:
      - id: approve
        label: Approve plan
      - id: revise
        label: Revise plan
        to: plan
        max: 2
"#;

    #[test]
    fn no_op_edits_preserve_fragua_byte_for_byte() {
        let fragua = include_str!("../../../packs/fragua/workflows/fragua.yaml");
        let saved = apply_edits(fragua, &[]).unwrap();
        assert_eq!(saved, fragua);
    }

    #[test]
    fn structural_edits_keep_all_comments_and_pass_parser() {
        let edits = vec![
            WorkflowEdit::AddNode {
                id: "verify".into(),
                kind: "command".into(),
                detail: "test".into(),
            },
            WorkflowEdit::Connect {
                from: "approve".into(),
                to: "verify".into(),
            },
            WorkflowEdit::AddOption {
                gate: "approve".into(),
                id: "hold".into(),
                label: "Hold".into(),
                to: None,
                max: None,
            },
            WorkflowEdit::SetRoute {
                node: "approve".into(),
                option_or_failure: "hold".into(),
                to: "plan".into(),
            },
            WorkflowEdit::MoveOption {
                gate: "approve".into(),
                id: "hold".into(),
                index: 1,
            },
            WorkflowEdit::RenameNode {
                from: "plan".into(),
                to: "draft-plan".into(),
            },
        ];

        let updated = apply_edits(COMMENTED_WF, &edits).unwrap();
        assert!(updated.contains("# Top-level workflow comment"));
        assert!(updated.contains("# Planning node comment"));
        assert!(updated.contains("# Approval gate comment"));
        assert!(updated.contains("draft-plan:"));
        assert!(updated.contains("nodes.draft-plan.tasks"));
        assert!(updated.contains("after: [draft-plan]"));
        assert!(updated.contains("verify:"));
        assert!(updated.contains("after: [approve]"));

        let parsed = parse_workflow(&updated).expect("edited workflow must parse cleanly");
        assert!(parsed
            .nodes
            .contains_key(&crate::id::NodeId::parse("draft-plan").unwrap()));
        assert!(parsed
            .nodes
            .contains_key(&crate::id::NodeId::parse("verify").unwrap()));
        assert!(parsed
            .nodes
            .contains_key(&crate::id::NodeId::parse("approve").unwrap()));
    }

    #[test]
    fn edits_handle_block_and_flow_yaml_cleanly_without_corruption() {
        // Test block-style sequences, multi-line block options, block on_failure, and rename.
        let edits = vec![
            WorkflowEdit::AddNode {
                id: "check".into(),
                kind: "command".into(),
                detail: "test".into(),
            },
            WorkflowEdit::Connect {
                from: "check".into(),
                to: "approve".into(),
            },
            WorkflowEdit::Disconnect {
                from: "check".into(),
                to: "approve".into(),
            },
            WorkflowEdit::MoveOption {
                gate: "approve".into(),
                id: "revise".into(),
                index: 0,
            },
            WorkflowEdit::RemoveRoute {
                node: "approve".into(),
                option_or_failure: "revise".into(),
            },
            WorkflowEdit::SetRoute {
                node: "approve".into(),
                option_or_failure: "revise".into(),
                to: "plan".into(),
            },
            WorkflowEdit::SetRoute {
                node: "plan".into(),
                option_or_failure: "document".into(),
                to: "check".into(),
            },
            WorkflowEdit::RenameNode {
                from: "plan".into(),
                to: "design".into(),
            },
        ];
        let updated = apply_edits(BLOCK_STYLE_WF, &edits).unwrap();
        assert!(updated.contains("# Block-style workflow"));
        assert!(updated.contains("# First node"));
        assert!(updated.contains("# Gate with multi-line block options"));
        let parsed = parse_workflow(&updated).expect("block-edited workflow must parse cleanly");
        assert!(parsed
            .nodes
            .contains_key(&crate::id::NodeId::parse("design").unwrap()));
        assert!(parsed
            .nodes
            .contains_key(&crate::id::NodeId::parse("check").unwrap()));

        // Test flow-style nodes mapping too.
        let flow_wf = r#"version: 1
nodes: { plan: { kind: agent, prompt: "hi", outputs: { tasks: tasks } }, gate: { kind: gate, after: [plan], options: [{ id: ok, label: Ok }] } }
"#;
        let flow_edited = apply_edits(
            flow_wf,
            &[
                WorkflowEdit::SetKey {
                    node: Some("plan".into()),
                    key: "description".into(),
                    value: "Updated".into(),
                },
                WorkflowEdit::Connect {
                    from: "gate".into(),
                    to: "plan".into(),
                },
                WorkflowEdit::AddOption {
                    gate: "gate".into(),
                    id: "retry".into(),
                    label: "Retry".into(),
                    to: Some("plan".into()),
                    max: Some(1),
                },
                WorkflowEdit::RenameNode {
                    from: "plan".into(),
                    to: "step-one".into(),
                },
            ],
        )
        .unwrap();
        let parsed_flow = parse_workflow(&flow_edited).expect("flow-edited workflow must parse");
        assert!(parsed_flow
            .nodes
            .contains_key(&crate::id::NodeId::parse("step-one").unwrap()));
    }
}
