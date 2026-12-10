//! Span-preserving structural YAML edit operations for the visual and keyboard
//! workflow editor.
//!
//! Every operation patches only the touched lines in the workflow YAML text,
//! keeping untouched lines, comments, blank lines, and key order byte-for-byte
//! identical. Runs identically in native builds and `wasm32-unknown-unknown`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    /// Sets a route (`to: <target>`) on a gate option (`option_or_failure`).
    SetRoute {
        node: String,
        option_or_failure: String,
        to: String,
    },
    /// Removes a route (`to: ...`) from a gate option (`option_or_failure`).
    RemoveRoute {
        node: String,
        option_or_failure: String,
    },
}

/// Failure applying a [`WorkflowEdit`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EditError {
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
    let trailing_newline = source.ends_with('\n');
    let mut lines: Vec<String> = source.lines().map(ToString::to_string).collect();

    match edit {
        WorkflowEdit::AddNode { id, kind, detail } => {
            if find_node_range(&lines, id).is_some() {
                return Err(EditError::NodeAlreadyExists(id.clone()));
            }
            let (_, nodes_end) =
                find_nodes_section(&lines).ok_or(EditError::MissingNodesSection)?;
            let mut block = vec![format!("  {id}:"), format!("    kind: {kind}")];
            match kind.as_str() {
                "command" => block.push(format!("    run: {detail}")),
                "gate" => {
                    block.push(format!("    message: {detail}"));
                    block.push("    options:".to_string());
                    block.push("      - { id: approve, label: Approve }".to_string());
                }
                "pull_request" => block.push(format!("    title: {detail}")),
                "tasks" => {
                    block.push("    plan: self".to_string());
                    block.push(format!("    prompt: {detail}"));
                }
                _ => block.push(format!("    prompt: {detail}")),
            }
            lines.splice(nodes_end..nodes_end, block);
        }
        WorkflowEdit::RemoveNode { id } => {
            let (start, end) =
                find_node_range(&lines, id).ok_or_else(|| EditError::NodeNotFound(id.clone()))?;
            lines.drain(start..end);
        }
        WorkflowEdit::RenameNode { from, to } => {
            if find_node_range(&lines, to).is_some() {
                return Err(EditError::NodeAlreadyExists(to.clone()));
            }
            let (start, _) = find_node_range(&lines, from)
                .ok_or_else(|| EditError::NodeNotFound(from.clone()))?;
            if let Some(line) = lines.get_mut(start) {
                *line = line.replacen(&format!("  {from}:"), &format!("  {to}:"), 1);
            }
            for line in &mut lines {
                *line = rewrite_node_references(line, from, to);
            }
        }
        WorkflowEdit::SetKey { node, key, value } => {
            if let Some(node_id) = node {
                let (start, end) = find_node_range(&lines, node_id)
                    .ok_or_else(|| EditError::NodeNotFound(node_id.clone()))?;
                let prefix = format!("    {key}:");
                let existing = (start + 1..end)
                    .find(|&idx| lines.get(idx).is_some_and(|l| l.starts_with(&prefix)));
                let new_line = format!("    {key}: {value}");
                if let Some(idx) = existing {
                    if let Some(slot) = lines.get_mut(idx) {
                        *slot = new_line;
                    }
                } else {
                    lines.insert(end, new_line);
                }
            } else {
                let prefix = format!("{key}:");
                let existing = lines.iter().position(|l| l.starts_with(&prefix));
                let new_line = format!("{key}: {value}");
                if let Some(idx) = existing {
                    if let Some(slot) = lines.get_mut(idx) {
                        *slot = new_line;
                    }
                } else {
                    let insert_at = find_nodes_section(&lines).map_or(lines.len(), |(s, _)| s);
                    lines.insert(insert_at, new_line);
                }
            }
        }
        WorkflowEdit::RemoveKey { node, key } => {
            if let Some(node_id) = node {
                let (start, end) = find_node_range(&lines, node_id)
                    .ok_or_else(|| EditError::NodeNotFound(node_id.clone()))?;
                let prefix = format!("    {key}:");
                let Some(idx) = (start + 1..end)
                    .find(|&i| lines.get(i).is_some_and(|l| l.starts_with(&prefix)))
                else {
                    return Err(EditError::KeyNotFound { key: key.clone() });
                };
                lines.remove(idx);
            } else {
                let prefix = format!("{key}:");
                let Some(idx) = lines.iter().position(|l| l.starts_with(&prefix)) else {
                    return Err(EditError::KeyNotFound { key: key.clone() });
                };
                lines.remove(idx);
            }
        }
        WorkflowEdit::Connect { from, to } => {
            let (start, end) =
                find_node_range(&lines, to).ok_or_else(|| EditError::NodeNotFound(to.clone()))?;
            let existing = (start + 1..end)
                .find(|&i| lines.get(i).is_some_and(|l| l.starts_with("    after:")));
            if let Some(idx) = existing {
                if let Some(line) = lines.get_mut(idx) {
                    let mut items = parse_inline_list(line);
                    if !items.iter().any(|item| item == from) {
                        items.push(from.clone());
                    }
                    *line = format!("    after: [{}]", items.join(", "));
                }
            } else {
                lines.insert(end, format!("    after: [{from}]"));
            }
        }
        WorkflowEdit::Disconnect { from, to } => {
            let (start, end) =
                find_node_range(&lines, to).ok_or_else(|| EditError::NodeNotFound(to.clone()))?;
            let existing = (start + 1..end)
                .find(|&i| lines.get(i).is_some_and(|l| l.starts_with("    after:")));
            if let Some(idx) = existing {
                let items: Vec<String> = lines
                    .get(idx)
                    .map(|l| parse_inline_list(l))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|item| item != from)
                    .collect();
                if items.is_empty() {
                    lines.remove(idx);
                } else if let Some(slot) = lines.get_mut(idx) {
                    *slot = format!("    after: [{}]", items.join(", "));
                }
            }
        }
        WorkflowEdit::AddOption {
            gate,
            id,
            label,
            to,
            max,
        } => {
            let (start, end) = find_node_range(&lines, gate)
                .ok_or_else(|| EditError::NodeNotFound(gate.clone()))?;
            let mut fields = vec![format!("id: {id}"), format!("label: {label}")];
            if let Some(target) = to {
                fields.push(format!("to: {target}"));
            }
            if let Some(m) = max {
                fields.push(format!("max: {m}"));
            }
            let opt_line = format!("      - {{ {} }}", fields.join(", "));
            if let Some((_, opt_end)) = find_options_range(&lines, start, end) {
                lines.insert(opt_end, opt_line);
            } else {
                lines.insert(end, "    options:".to_string());
                lines.insert(end + 1, opt_line);
            }
        }
        WorkflowEdit::RemoveOption { gate, id } => {
            let (start, end) = find_node_range(&lines, gate)
                .ok_or_else(|| EditError::NodeNotFound(gate.clone()))?;
            let (opt_start, opt_end) = find_options_range(&lines, start, end).ok_or_else(|| {
                EditError::OptionNotFound {
                    gate: gate.clone(),
                    option: id.clone(),
                }
            })?;
            let Some(idx) = (opt_start..opt_end)
                .find(|&i| lines.get(i).is_some_and(|l| option_line_matches_id(l, id)))
            else {
                return Err(EditError::OptionNotFound {
                    gate: gate.clone(),
                    option: id.clone(),
                });
            };
            lines.remove(idx);
        }
        WorkflowEdit::MoveOption { gate, id, index } => {
            let (start, end) = find_node_range(&lines, gate)
                .ok_or_else(|| EditError::NodeNotFound(gate.clone()))?;
            let (opt_start, opt_end) = find_options_range(&lines, start, end).ok_or_else(|| {
                EditError::OptionNotFound {
                    gate: gate.clone(),
                    option: id.clone(),
                }
            })?;
            let Some(cur) = (opt_start..opt_end)
                .find(|&i| lines.get(i).is_some_and(|l| option_line_matches_id(l, id)))
            else {
                return Err(EditError::OptionNotFound {
                    gate: gate.clone(),
                    option: id.clone(),
                });
            };
            let line = lines.remove(cur);
            let count = opt_end - opt_start - 1;
            let insert_at = opt_start + (*index).min(count);
            lines.insert(insert_at, line);
        }
        WorkflowEdit::SetRoute {
            node,
            option_or_failure,
            to,
        } => {
            let (start, end) = find_node_range(&lines, node)
                .ok_or_else(|| EditError::NodeNotFound(node.clone()))?;
            if let Some((opt_start, opt_end)) = find_options_range(&lines, start, end) {
                if let Some(idx) = (opt_start..opt_end).find(|&i| {
                    lines
                        .get(i)
                        .is_some_and(|l| option_line_matches_id(l, option_or_failure))
                }) {
                    if let Some(line) = lines.get_mut(idx) {
                        *line = set_inline_option_to(line, Some(to));
                    }
                    return Ok(join_lines(&lines, trailing_newline));
                }
            }
            // Otherwise set route on `on_failure: { ... }` for this node.
            let existing = (start + 1..end).find(|&i| {
                lines
                    .get(i)
                    .is_some_and(|l| l.starts_with("    on_failure:"))
            });
            let entry = format!("{option_or_failure}: {{ to: {to} }}");
            if let Some(idx) = existing {
                if let Some(line) = lines.get_mut(idx) {
                    if let Some(close) = line.rfind('}') {
                        if let Some(prefix) = line.get(..close) {
                            let before = prefix.trim_end();
                            *line = format!("{before}, {entry} }}");
                        }
                    }
                }
            } else {
                lines.insert(end, format!("    on_failure: {{ {entry}, \"*\": ask }}"));
            }
        }
        WorkflowEdit::RemoveRoute {
            node,
            option_or_failure,
        } => {
            let (start, end) = find_node_range(&lines, node)
                .ok_or_else(|| EditError::NodeNotFound(node.clone()))?;
            let (opt_start, opt_end) = find_options_range(&lines, start, end).ok_or_else(|| {
                EditError::OptionNotFound {
                    gate: node.clone(),
                    option: option_or_failure.clone(),
                }
            })?;
            let Some(idx) = (opt_start..opt_end).find(|&i| {
                lines
                    .get(i)
                    .is_some_and(|l| option_line_matches_id(l, option_or_failure))
            }) else {
                return Err(EditError::OptionNotFound {
                    gate: node.clone(),
                    option: option_or_failure.clone(),
                });
            };
            if let Some(line) = lines.get_mut(idx) {
                *line = set_inline_option_to(line, None);
            }
        }
    }

    Ok(join_lines(&lines, trailing_newline))
}

fn join_lines(lines: &[String], trailing_newline: bool) -> String {
    let mut out = lines.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    out
}

fn find_nodes_section(lines: &[String]) -> Option<(usize, usize)> {
    let start = lines.iter().position(|l| l.trim_end() == "nodes:")?;
    let mut end = lines.len();
    for (i, line) in lines.iter().enumerate().skip(start + 1) {
        if !line.is_empty() && !line.starts_with(' ') && !line.starts_with('#') {
            end = i;
            break;
        }
    }
    Some((start, end))
}

fn find_node_range(lines: &[String], id: &str) -> Option<(usize, usize)> {
    let (nodes_start, nodes_end) = find_nodes_section(lines)?;
    let header = format!("  {id}:");
    let start = (nodes_start + 1..nodes_end).find(|&i| {
        lines
            .get(i)
            .is_some_and(|l| l == &header || l.starts_with(&format!("{header} ")))
    })?;
    let mut end = nodes_end;
    for (i, line) in lines.iter().enumerate().take(nodes_end).skip(start + 1) {
        if line.starts_with("  ") && !line.starts_with("   ") && !line.trim_start().starts_with('#')
        {
            end = i;
            break;
        }
    }
    Some((start, end))
}

fn find_options_range(
    lines: &[String],
    node_start: usize,
    node_end: usize,
) -> Option<(usize, usize)> {
    let hdr = (node_start + 1..node_end)
        .find(|&i| lines.get(i).is_some_and(|l| l.trim() == "options:"))?;
    let opt_start = hdr + 1;
    let mut opt_end = node_end;
    for (i, line) in lines.iter().enumerate().take(node_end).skip(opt_start) {
        if !line.starts_with("      ")
            && !line.trim().is_empty()
            && !line.trim_start().starts_with('#')
        {
            opt_end = i;
            break;
        }
    }
    Some((opt_start, opt_end))
}

fn parse_inline_list(line: &str) -> Vec<String> {
    let Some(open) = line.find('[') else {
        return Vec::new();
    };
    let Some(close) = line.rfind(']') else {
        return Vec::new();
    };
    if close <= open {
        return Vec::new();
    }
    line.get(open + 1..close)
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn option_line_matches_id(line: &str, id: &str) -> bool {
    let needle = format!("id: {id}");
    if let Some(pos) = line.find(&needle) {
        let after = pos + needle.len();
        let next = line.as_bytes().get(after).copied();
        return matches!(next, None | Some(b',') | Some(b' ') | Some(b'}'));
    }
    false
}

fn set_inline_option_to(line: &str, new_to: Option<&str>) -> String {
    let Some(open) = line.find('{') else {
        return line.to_string();
    };
    let Some(close) = line.rfind('}') else {
        return line.to_string();
    };
    if close <= open {
        return line.to_string();
    }
    let mut fields: Vec<String> = line
        .get(open + 1..close)
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    fields.retain(|f| !f.starts_with("to:"));
    if let Some(target) = new_to {
        fields.push(format!("to: {target}"));
    }
    format!(
        "{}{{ {} }}{}",
        line.get(..open).unwrap_or(""),
        fields.join(", "),
        line.get(close + 1..).unwrap_or("")
    )
}

fn rewrite_node_references(line: &str, from: &str, to: &str) -> String {
    let mut out = line.replace(&format!("nodes.{from}."), &format!("nodes.{to}."));
    if out.trim_start().starts_with("recommended_by:") {
        out = out.replace(
            &format!("recommended_by: {from}"),
            &format!("recommended_by: {to}"),
        );
    }
    if out.trim_start().starts_with("after:") {
        let items: Vec<String> = parse_inline_list(&out)
            .into_iter()
            .map(|item| if item == from { to.to_string() } else { item })
            .collect();
        out = format!("    after: [{}]", items.join(", "));
    }
    if out.contains(&format!("to: {from}")) {
        out = out
            .replace(&format!("to: {from},"), &format!("to: {to},"))
            .replace(&format!("to: {from} "), &format!("to: {to} "))
            .replace(&format!("to: {from}}}"), &format!("to: {to}}}"));
        if out.ends_with(&format!("to: {from}")) {
            let keep = out.len().saturating_sub(from.len());
            out.truncate(keep);
            out.push_str(to);
        }
    }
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

        // Result must parse cleanly as a valid Workflow AST!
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
}
