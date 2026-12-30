//! Lossless CST structural YAML edit operations built on `yaml-edit`.
//!
//! Every operation mutates the parsed `yaml_edit::YamlFile` syntax tree directly,
//! keeping untouched lines, comments, blank lines, indentation, quote styles, and
//! key order preserved across both block and flow YAML. Compiles cleanly for
//! `wasm32-unknown-unknown`.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use yaml_edit::{AsYaml, Mapping, ScalarValue, Sequence, YamlFile, YamlNode};

/// Routes all `Mapping::set` calls through one `&dyn AsYaml` monomorphization so
/// `yaml-edit` does not duplicate `MappingEntry::build` for every `(K, V)` pair in `wasm32`.
fn map_set(map: &Mapping, key: &dyn AsYaml, value: &dyn AsYaml) {
    map.set(key, value);
}

fn seq_push(seq: &Sequence, value: &dyn AsYaml) {
    seq.push(value);
}

fn seq_insert(seq: &Sequence, index: usize, value: &dyn AsYaml) {
    seq.insert(index, value);
}

use crate::workflow::FailureRoute;
use crate::yaml::parse_yaml;

/// Closed set of structural edits applied to a workflow YAML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkflowEdit {
    /// Adds a new node block under `nodes:`.
    AddNode {
        id: String,
        kind: String,
        /// Prompt text for `agent`/`tasks`, command name for `command`, title for `pull_request`, workflow name for `call`, or message for `gate`.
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
    /// Makes `role` the one of every step that names none, or leaves the workflow without one.
    /// The rest of its `defaults:` stays as it is written.
    SetDefaultRole { role: Option<String> },
    /// Give one role a portable default, or remove only that default.
    SetRole {
        role: String,
        agent_profile: Option<crate::roles::PortableAgentProfile>,
    },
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
    /// Replaces one option in place. The old id identifies the entry and its expiry reference.
    UpdateOption {
        gate: String,
        from: String,
        id: String,
        label: String,
        to: Option<String>,
        max: Option<u32>,
        requires: Option<String>,
        fits: Option<String>,
    },
    /// Changes only the conditions on an option. An empty list removes `on`.
    SetOptionSignals {
        gate: String,
        id: String,
        on: Vec<crate::pull_request::PullRequestSignal>,
    },
    /// Adds a failure rule, or changes the named rule when `from` is present.
    /// A missing route removes the named rule.
    EditFailureRoute {
        node: String,
        from: Option<String>,
        pattern: String,
        route: Option<FailureRoute>,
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
    #[error("`{0}` already exists")]
    AlreadyExists(String),
    #[error("key `{key}` not found")]
    KeyNotFound { key: String },
}

/// Exact historical model pin strings emitted by earlier starter templates that can be
/// migrated cleanly to automatic provider model selection. Custom user pins are never matched.
pub const PRIOR_STARTER_PINNED_MODELS: &[&str] = &[
    "claude-sonnet-4-6",
    "claude-haiku-4-5",
    "gpt-5.3-codex",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
];

/// Only exact matches qualify for the optional starter migration.
#[must_use]
pub fn starter_inherited_pin(model: &str) -> bool {
    PRIOR_STARTER_PINNED_MODELS.contains(&model.trim())
}

/// Inspects a config YAML document and returns sorted `(agent_profile_name, pinned_model)` pairs
/// whose `model:` matches strictly one of [`PRIOR_STARTER_PINNED_MODELS`].
///
/// Invalid YAML or configs with custom user pins return an empty vector.
#[must_use]
pub fn detect_prior_starter_pinned_models(source: &str) -> Vec<(String, String)> {
    let Ok(root) = parse_yaml(source) else {
        return Vec::new();
    };
    let Ok(map) = root.as_mapping("config") else {
        return Vec::new();
    };
    let Some((_, agent_profiles_node)) = map.get("agent_profiles") else {
        return Vec::new();
    };
    let Ok(agent_profiles_map) = agent_profiles_node.as_mapping("agent_profiles") else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for (agent_profile_name, (_, agent_profile_val)) in agent_profiles_map {
        let Ok(rmap) = agent_profile_val.as_mapping("agent_profile") else {
            continue;
        };
        let Some((_, model_node)) = rmap.get("model") else {
            continue;
        };
        let Ok(model_str) = model_node.as_str("agent_profile.model") else {
            continue;
        };
        let trimmed = model_str.trim();
        if starter_inherited_pin(trimmed) {
            matches.push((agent_profile_name.clone(), trimmed.to_string()));
        }
    }
    matches.sort();
    matches
}

/// Takes the version an earlier starter wrote out of `agent_profile_names`, so each follows the default
/// of its provider. An entry a comment belongs to keeps its line, as `model: auto`. Uses
/// lossless `yaml-edit` CST mutation, preserving comments, blank lines, quote style,
/// `effort`, `fallback`, `commands`, `permissions`, and key order.
pub fn migrate_config_remove_pinned_models(
    source: &str,
    agent_profile_names: &[&str],
) -> Result<String, EditError> {
    if agent_profile_names.is_empty() {
        return Ok(source.to_string());
    }
    let parsed = parse_yaml(source).map_err(|e| EditError::InvalidYaml(e.to_string()))?;
    parsed
        .as_mapping("config")
        .map_err(|e| EditError::InvalidYaml(e.to_string()))?;

    let yaml_file = YamlFile::parse(source).tree();
    let doc = yaml_file
        .document()
        .ok_or_else(|| EditError::InvalidYaml("empty YAML document".to_string()))?;
    let root_map = doc
        .as_mapping()
        .ok_or_else(|| EditError::InvalidYaml("config root must be a mapping".to_string()))?;
    let Some(agent_profiles_map) = root_map.get_mapping("agent_profiles") else {
        return Ok(source.to_string());
    };

    for agent_profile in agent_profile_names {
        if let Some(agent_profile_map) = agent_profiles_map.get_mapping(*agent_profile) {
            if agent_profile_map
                .get("model")
                .and_then(|value| value.as_scalar().map(|s| s.as_string()))
                .is_some_and(|model| starter_inherited_pin(&model))
            {
                if let Some(entry) = agent_profile_map
                    .find_entry_by_key("model")
                    .filter(|entry| entry.to_string().contains('#'))
                {
                    entry.set_value("auto", false);
                } else {
                    agent_profile_map.remove("model");
                }
            }
        }
    }
    Ok(yaml_file.to_string())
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
    // Validate strict duplicate-key and alias rules before mutating the CST.
    let parsed = parse_yaml(source).map_err(|e| EditError::InvalidYaml(e.to_string()))?;
    parsed
        .as_mapping("workflow")
        .map_err(|e| EditError::InvalidYaml(e.to_string()))?;

    let yaml_file = YamlFile::parse(source).tree();
    let doc = yaml_file
        .document()
        .ok_or_else(|| EditError::InvalidYaml("empty YAML document".to_string()))?;
    let root_map = doc
        .as_mapping()
        .ok_or_else(|| EditError::InvalidYaml("workflow root must be a mapping".to_string()))?;

    match edit {
        WorkflowEdit::AddNode { id, kind, detail } => {
            let nodes_map = find_nodes_mapping(&root_map)?;
            if nodes_map.contains_key(id.as_str()) {
                return Err(EditError::NodeAlreadyExists(id.clone()));
            }
            let new_node = build_new_node_mapping(kind, detail, nodes_map.is_flow_style());
            map_set(&nodes_map, &id.as_str(), &new_node);
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::RemoveNode { id } => {
            let nodes_map = find_nodes_mapping(&root_map)?;
            if !nodes_map.contains_key(id.as_str()) {
                return Err(EditError::NodeNotFound(id.clone()));
            }
            nodes_map.remove(id.as_str());
            cleanup_removed_node_references(&root_map, id.as_str());
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::RenameNode { from, to } => {
            let nodes_map = find_nodes_mapping(&root_map)?;
            if !nodes_map.contains_key(from.as_str()) {
                return Err(EditError::NodeNotFound(from.clone()));
            }
            if nodes_map.contains_key(to.as_str()) {
                return Err(EditError::NodeAlreadyExists(to.clone()));
            }
            nodes_map.rename_key(from.as_str(), to.as_str());
            rewrite_node_references(&root_map, from, to);
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::SetKey { node, key, value } => {
            let target = if let Some(node_id) = node {
                find_node_mapping(&root_map, node_id)?
            } else {
                root_map
            };
            set_key_value(&target, key, value);
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::RemoveKey { node, key } => {
            let target = if let Some(node_id) = node {
                find_node_mapping(&root_map, node_id)?
            } else {
                root_map
            };
            if !target.contains_key(key.as_str()) {
                return Err(EditError::KeyNotFound { key: key.clone() });
            }
            target.remove(key.as_str());
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::SetDefaultRole { role } => {
            let defaults = root_map.get_mapping("defaults");
            match (defaults, role) {
                (Some(defaults), Some(role)) => map_set(&defaults, &"role", &role.as_str()),
                (None, Some(role)) => {
                    let defaults = Mapping::new();
                    map_set(&defaults, &"role", &role.as_str());
                    map_set(&root_map, &"defaults", &defaults);
                }
                (Some(defaults), None) => {
                    defaults.remove("role");
                    if defaults.is_empty() {
                        root_map.remove("defaults");
                    }
                }
                (None, None) => {}
            }
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::SetRole {
            role,
            agent_profile,
        } => {
            let role = crate::id::AgentName::parse(role)
                .map_err(|err| EditError::InvalidYaml(format!("invalid role name: {err}")))?;
            let key = role.as_str();
            let defaults = root_map.get_mapping("defaults");
            let roles = defaults
                .as_ref()
                .and_then(|group| group.get_mapping("roles"));
            if let Some(agent_profile) = agent_profile {
                let agent_profile = agent_profile
                    .clone()
                    .normalized(parsed.span, parsed.span)
                    .map_err(|e| EditError::InvalidYaml(e.message))?;
                let existing = roles.as_ref().and_then(|group| group.get_mapping(key));
                let recipe = existing.clone().unwrap_or_else(Mapping::new_flow);
                for (field, value) in [
                    ("cli", Some(agent_profile.cli.profile().id)),
                    ("model", Some(agent_profile.model.as_str())),
                    ("effort", agent_profile.effort.as_deref()),
                ] {
                    let old = recipe
                        .get(field)
                        .and_then(|v| v.as_scalar().map(|s| s.as_string()));
                    if old.as_deref() == value {
                        continue;
                    }
                    if let Some(value) = value {
                        map_set(&recipe, &field, &value);
                    } else {
                        recipe.remove(field);
                    }
                }
                if existing.is_some() {
                    return Ok(yaml_file.to_string());
                }
                if let Some(roles) = roles {
                    map_set(&roles, &key, &recipe);
                } else {
                    let roles = Mapping::new_flow();
                    map_set(&roles, &key, &recipe);
                    if let Some(defaults) = defaults {
                        map_set(&defaults, &"roles", &roles);
                    } else {
                        let defaults = Mapping::new_flow();
                        map_set(&defaults, &"roles", &roles);
                        map_set(&root_map, &"defaults", &defaults);
                    }
                }
            } else if let (Some(defaults), Some(roles)) = (defaults, roles) {
                roles.remove(key);
                if roles.is_empty() {
                    defaults.remove("roles");
                }
                if defaults.is_empty() {
                    root_map.remove("defaults");
                }
            }
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::Connect { from, to } => {
            let node_map = find_node_mapping(&root_map, to)?;
            if let Some(after_seq) = node_map.get_sequence("after") {
                if after_seq
                    .values()
                    .any(|item| item.as_scalar().is_some_and(|s| s.as_string() == *from))
                {
                    return Ok(source.to_string());
                }
                seq_push(&after_seq, &from.as_str());
            } else {
                let seq = Sequence::new_flow();
                seq_push(&seq, &from.as_str());
                map_set(&node_map, &"after", &seq);
            }
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::Disconnect { from, to } => {
            let node_map = find_node_mapping(&root_map, to)?;
            let Some(after_seq) = node_map.get_sequence("after") else {
                return Ok(source.to_string());
            };
            let pos = after_seq
                .values()
                .position(|item| item.as_scalar().is_some_and(|s| s.as_string() == *from));
            let Some(idx) = pos else {
                return Ok(source.to_string());
            };
            after_seq.remove(idx);
            if after_seq.is_empty() {
                node_map.remove("after");
            }
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::AddOption {
            gate,
            id,
            label,
            to,
            max,
        } => {
            let node_map = find_node_mapping(&root_map, gate)?;
            if node_map
                .get_sequence("options")
                .is_some_and(|seq| find_option_index(&seq, id).is_some())
            {
                return Err(EditError::AlreadyExists(id.clone()));
            }
            let opt_map = Mapping::new_flow();
            map_set(&opt_map, &"id", &id.as_str());
            map_set(&opt_map, &"label", &label.as_str());
            if let Some(target) = to {
                map_set(&opt_map, &"to", &target.as_str());
            }
            if let Some(m) = max {
                map_set(&opt_map, &"max", &i64::from(*m));
            }
            if let Some(opts_seq) = node_map.get_sequence("options") {
                seq_push(&opts_seq, &opt_map);
            } else if node_map.is_flow_style() {
                let opts_seq = Sequence::new_flow();
                seq_push(&opts_seq, &opt_map);
                map_set(&node_map, &"options", &opts_seq);
            } else {
                let opts_seq = Sequence::new();
                seq_push(&opts_seq, &opt_map);
                map_set(&node_map, &"options", &opts_seq);
            }
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::UpdateOption {
            gate,
            from,
            id,
            label,
            to,
            max,
            requires,
            fits,
        } => {
            let node_map = find_node_mapping(&root_map, gate)?;
            let opts =
                node_map
                    .get_sequence("options")
                    .ok_or_else(|| EditError::OptionNotFound {
                        gate: gate.clone(),
                        option: from.clone(),
                    })?;
            if from != id && find_option_index(&opts, id).is_some() {
                return Err(EditError::AlreadyExists(id.clone()));
            }
            let option = find_option_index(&opts, from)
                .and_then(|i| opts.get(i))
                .ok_or_else(|| EditError::OptionNotFound {
                    gate: gate.clone(),
                    option: from.clone(),
                })?;
            let map = option
                .as_mapping()
                .ok_or_else(|| EditError::InvalidYaml("expected a gate option".into()))?;
            if let Some(target) = to {
                find_node_mapping(&root_map, target)?;
            }
            if from != id && matches_scalar(&node_map, "on_expiry", from) {
                map_set(&node_map, &"on_expiry", &id.as_str());
            }
            for (key, value) in [
                ("id", Some(id)),
                ("label", Some(label)),
                ("to", to.as_ref()),
                ("requires", requires.as_ref()),
                ("fits", fits.as_ref()),
            ] {
                if let Some(v) = value {
                    if !matches_scalar(map, key, v) {
                        map_set(map, &key, &v.as_str());
                    }
                } else {
                    map.remove(key);
                }
            }
            if let Some(limit) = max {
                map_set(map, &"max", &i64::from(*limit));
            } else {
                map.remove("max");
            }
            let updated = yaml_file.to_string();
            crate::workflow::parse_workflow(&updated)
                .map_err(|err| EditError::InvalidYaml(err.to_string()))?;
            Ok(updated)
        }
        WorkflowEdit::SetOptionSignals { gate, id, on } => {
            let node = find_node_mapping(&root_map, gate)?;
            let option = node
                .get_sequence("options")
                .and_then(|opts| opts.get(find_option_index(&opts, id)?))
                .ok_or_else(|| EditError::OptionNotFound {
                    gate: gate.clone(),
                    option: id.clone(),
                })?;
            let map = option
                .as_mapping()
                .ok_or_else(|| EditError::InvalidYaml("expected a gate option".into()))?;
            if on.is_empty() {
                map.remove("on");
            } else {
                crate::pull_request::PullRequestSignal::validate_all(on)
                    .map_err(EditError::InvalidYaml)?;
                if let [only] = on.as_slice() {
                    map_set(map, &"on", &only.as_str());
                } else {
                    let signals = Sequence::new_flow();
                    for signal in on {
                        seq_push(&signals, &signal.as_str());
                    }
                    map_set(map, &"on", &signals);
                }
            }
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::EditFailureRoute {
            node,
            from,
            pattern,
            route,
        } => {
            let node_map = find_node_mapping(&root_map, node)?;
            if let Some(FailureRoute::To { target, .. }) = route {
                find_node_mapping(&root_map, target.as_str())?;
            }
            edit_failure_route(&node_map, from.as_deref(), pattern, route.as_ref())?;
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::RemoveOption { gate, id } => {
            let node_map = find_node_mapping(&root_map, gate)?;
            let opts_seq =
                node_map
                    .get_sequence("options")
                    .ok_or_else(|| EditError::OptionNotFound {
                        gate: gate.clone(),
                        option: id.clone(),
                    })?;
            let pos =
                find_option_index(&opts_seq, id).ok_or_else(|| EditError::OptionNotFound {
                    gate: gate.clone(),
                    option: id.clone(),
                })?;
            if matches_scalar(&node_map, "on_expiry", id) {
                return Err(EditError::InvalidYaml(
                    "change on_expiry before removing this option".into(),
                ));
            }
            opts_seq.remove(pos);
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::MoveOption { gate, id, index } => {
            let node_map = find_node_mapping(&root_map, gate)?;
            let opts_seq =
                node_map
                    .get_sequence("options")
                    .ok_or_else(|| EditError::OptionNotFound {
                        gate: gate.clone(),
                        option: id.clone(),
                    })?;
            let cur =
                find_option_index(&opts_seq, id).ok_or_else(|| EditError::OptionNotFound {
                    gate: gate.clone(),
                    option: id.clone(),
                })?;
            let len = opts_seq.len();
            if len <= 1 {
                return Ok(source.to_string());
            }
            let target = (*index).min(len - 1);
            if cur == target {
                return Ok(source.to_string());
            }
            if let Some(moved) = opts_seq.remove(cur) {
                if let Some(map) = moved.as_mapping() {
                    let rebuilt = if map.is_flow_style() {
                        Mapping::new_flow()
                    } else {
                        Mapping::new()
                    };
                    for (k, v) in map.iter() {
                        map_set(&rebuilt, &k, &v);
                    }
                    seq_insert(&opts_seq, target, &rebuilt);
                } else {
                    seq_insert(&opts_seq, target, &moved);
                }
            }
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::SetRoute {
            node,
            option_or_failure,
            to,
        } => {
            let node_map = find_node_mapping(&root_map, node)?;
            if let Some(opts_seq) = node_map.get_sequence("options") {
                if let Some(pos) = find_option_index(&opts_seq, option_or_failure) {
                    if let Some(opt_node) = opts_seq.get(pos) {
                        if let Some(opt_map) = opt_node.as_mapping() {
                            map_set(opt_map, &"to", &to.as_str());
                            return Ok(yaml_file.to_string());
                        }
                    }
                }
            }
            let target = crate::id::NodeId::parse(to)
                .map_err(|err| EditError::InvalidYaml(err.to_string()))?;
            let add_fallback = !node_map.contains_key("on_failure") && option_or_failure != "*";
            edit_failure_route(
                &node_map,
                None,
                option_or_failure,
                Some(&FailureRoute::To { target, max: 1 }),
            )?;
            if add_fallback {
                edit_failure_route(&node_map, None, "*", Some(&FailureRoute::Ask))?;
            }
            Ok(yaml_file.to_string())
        }
        WorkflowEdit::RemoveRoute {
            node,
            option_or_failure,
        } => {
            let node_map = find_node_mapping(&root_map, node)?;
            if let Some(opts_seq) = node_map.get_sequence("options") {
                if let Some(pos) = find_option_index(&opts_seq, option_or_failure) {
                    if let Some(opt_node) = opts_seq.get(pos) {
                        if let Some(opt_map) = opt_node.as_mapping() {
                            opt_map.remove("to");
                            opt_map.remove("max");
                            return Ok(yaml_file.to_string());
                        }
                    }
                }
            }
            if let Some(fail_map) = node_map.get_mapping("on_failure") {
                if fail_map.contains_key(option_or_failure.as_str()) {
                    fail_map.remove(option_or_failure.as_str());
                    return Ok(yaml_file.to_string());
                }
            }
            Err(EditError::OptionNotFound {
                gate: node.clone(),
                option: option_or_failure.clone(),
            })
        }
    }
}

fn matches_scalar(map: &Mapping, key: &str, value: &str) -> bool {
    map.get(key)
        .is_some_and(|v| v.as_scalar().is_some_and(|s| s.as_string() == value))
}

fn edit_failure_route(
    node: &Mapping,
    from: Option<&str>,
    pattern: &str,
    route: Option<&FailureRoute>,
) -> Result<(), EditError> {
    let current = node.get_mapping("on_failure");
    let rules = current.clone().unwrap_or_else(Mapping::new_flow);
    if let Some(key) = from {
        if !rules.contains_key(key) {
            return Err(EditError::KeyNotFound { key: key.into() });
        }
        if route.is_none() {
            rules.remove(key);
            if rules.is_empty() {
                node.remove("on_failure");
            }
            return Ok(());
        }
    }
    let route =
        route.ok_or_else(|| EditError::InvalidYaml("specify the failure rule to remove".into()))?;
    if from != Some(pattern) && rules.contains_key(pattern) {
        return Err(EditError::AlreadyExists(pattern.into()));
    }
    if let Some(key) = from.filter(|key| *key != pattern) {
        rules.rename_key(key, pattern);
    }
    let key = ScalarValue::double_quoted(pattern);
    let body = Mapping::new_flow();
    match route {
        FailureRoute::Ask => map_set(&rules, &key, &"ask"),
        FailureRoute::To { target, max } => {
            map_set(&body, &"to", &target.as_str());
            map_set(&body, &"max", &i64::from(*max));
            map_set(&rules, &key, &body);
        }
        FailureRoute::Retry { max } => {
            map_set(&body, &"retry", &i64::from(*max));
            map_set(&rules, &key, &body);
        }
    }
    if current.is_none() {
        map_set(node, &"on_failure", &rules);
    }
    Ok(())
}

fn find_nodes_mapping(root_map: &Mapping) -> Result<Mapping, EditError> {
    root_map
        .get_mapping("nodes")
        .ok_or(EditError::MissingNodesSection)
}

fn find_node_mapping(root_map: &Mapping, id: &str) -> Result<Mapping, EditError> {
    let nodes_map = find_nodes_mapping(root_map)?;
    nodes_map
        .get_mapping(id)
        .ok_or_else(|| EditError::NodeNotFound(id.to_string()))
}

fn find_option_index(opts: &Sequence, id: &str) -> Option<usize> {
    opts.values().position(|item| {
        item.as_mapping()
            .and_then(|m| m.get("id"))
            .and_then(|v| v.as_scalar().map(|s| s.as_string()))
            .as_deref()
            == Some(id)
    })
}

fn build_new_node_mapping(kind: &str, detail: &str, flow: bool) -> Mapping {
    let map = if flow {
        Mapping::new_flow()
    } else {
        Mapping::new()
    };
    map_set(&map, &"kind", &kind);
    match kind {
        "command" => map_set(&map, &"run", &detail),
        "gate" => {
            map_set(&map, &"message", &detail);
            let default_opt = Mapping::new_flow();
            map_set(&default_opt, &"id", &"approve");
            map_set(&default_opt, &"label", &"Approve");
            let opts = if flow {
                Sequence::new_flow()
            } else {
                Sequence::new()
            };
            seq_push(&opts, &default_opt);
            map_set(&map, &"options", &opts);
        }
        "pull_request" => map_set(&map, &"title", &detail),
        "call" => map_set(&map, &"workflow", &detail),
        "tasks" => {
            map_set(&map, &"plan", &"self");
            map_set(&map, &"prompt", &detail);
        }
        _ => map_set(&map, &"prompt", &detail),
    }
    map
}

/// Workflow keys whose values are always YAML strings and must never be coerced into
/// sequences, mappings, booleans, or integers by `WorkflowEdit::SetKey`.
const STRING_TYPED_WORKFLOW_KEYS: &[&str] = &[
    "description",
    "message",
    "title",
    "prompt",
    "label",
    "summary",
    "workflow",
    "run",
    "base",
    "cmd",
    "script",
    "when",
    "requires",
    "fits",
    "plan",
    "spec",
    "id",
    "name",
    "role",
    "environment",
    "recommended_by",
    "on_expiry",
    "to",
    "type",
    "default",
    "proves",
];

fn set_key_value(target: &Mapping, key: &str, value: &str) {
    let trimmed = value.trim();
    if key == "prompt" && trimmed.starts_with('{') && trimmed.ends_with('}') {
        let parsed = YamlFile::parse(trimmed);
        if parsed.errors().is_empty() && crate::yaml::parse_yaml(trimmed).is_ok() {
            if let Some(doc) = parsed.tree().document() {
                if let Some(map) = doc.as_mapping() {
                    if map.get("file").is_some() {
                        map_set(target, &key, &map);
                        return;
                    }
                }
            }
        }
        map_set(target, &key, &value);
        return;
    }
    if STRING_TYPED_WORKFLOW_KEYS.contains(&key) {
        map_set(target, &key, &value);
        return;
    }
    let looks_structured = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    if looks_structured {
        let parsed = YamlFile::parse(trimmed);
        if parsed.errors().is_empty() && crate::yaml::parse_yaml(trimmed).is_ok() {
            if let Some(doc) = parsed.tree().document() {
                if let Some(map) = doc.as_mapping() {
                    map_set(target, &key, &map);
                    return;
                }
                if let Some(seq) = doc.as_sequence() {
                    map_set(target, &key, &seq);
                    return;
                }
            }
        }
    }
    if trimmed == "true" {
        map_set(target, &key, &true);
    } else if trimmed == "false" {
        map_set(target, &key, &false);
    } else if let Ok(int_val) = trimmed.parse::<i64>() {
        map_set(target, &key, &int_val);
    } else {
        map_set(target, &key, &value);
    }
}

fn text_references_node(raw: &str, id: &str) -> bool {
    let needle_node = format!("nodes.{id}.");
    let needle_gate = format!("gates.{id}");
    rewrite_expr_text(raw, id, "__yunta_removed__").is_some()
        || raw.contains(&needle_node)
        || raw == needle_gate
}

fn cleanup_removed_node_references(root_map: &Mapping, removed: &str) {
    if let Some(outputs_map) = root_map.get_mapping("outputs") {
        let keys_to_remove: Vec<String> = outputs_map
            .iter()
            .filter_map(|(k, v)| {
                let kstr = k.as_scalar()?.as_string();
                let vstr = v.as_scalar()?.as_string();
                text_references_node(&vstr, removed).then_some(kstr)
            })
            .collect();
        for key in keys_to_remove {
            outputs_map.remove(key.as_str());
        }
    }
    if let Some(defaults_map) = root_map.get_mapping("defaults") {
        cleanup_on_failure_refs(&defaults_map, removed);
    }
    let Some(nodes_map) = root_map.get_mapping("nodes") else {
        return;
    };
    for (_, val) in nodes_map.iter() {
        let Some(nmap) = val.as_mapping() else {
            continue;
        };
        if let Some(after_seq) = nmap.get_sequence("after") {
            let remove_indices: Vec<usize> = after_seq
                .values()
                .enumerate()
                .filter_map(|(idx, item)| {
                    item.as_scalar()
                        .filter(|s| s.as_string() == removed)
                        .map(|_| idx)
                })
                .collect();
            for idx in remove_indices.into_iter().rev() {
                after_seq.remove(idx);
            }
            if after_seq.is_empty() {
                nmap.remove("after");
            }
        }
        if nmap
            .get("recommended_by")
            .is_some_and(|n| n.as_scalar().is_some_and(|s| s.as_string() == removed))
        {
            nmap.remove("recommended_by");
        }
        if let Some(opts_seq) = nmap.get_sequence("options") {
            for opt in opts_seq.values() {
                if let Some(omap) = opt.as_mapping() {
                    if omap
                        .get("to")
                        .is_some_and(|n| n.as_scalar().is_some_and(|s| s.as_string() == removed))
                    {
                        omap.remove("to");
                        omap.remove("max");
                    }
                }
            }
        }
        cleanup_on_failure_refs(nmap, removed);
        for seq_key in ["shows", "context"] {
            if let Some(seq) = nmap.get_sequence(seq_key) {
                let remove_indices: Vec<usize> = seq
                    .values()
                    .enumerate()
                    .filter_map(|(idx, item)| {
                        let matches = item
                            .as_scalar()
                            .is_some_and(|s| text_references_node(&s.as_string(), removed))
                            || item.as_mapping().is_some_and(|m| {
                                m.get("read")
                                    .or_else(|| m.get("from"))
                                    .and_then(|v| v.as_scalar().map(|s| s.as_string()))
                                    .is_some_and(|s| text_references_node(&s, removed))
                            });
                        matches.then_some(idx)
                    })
                    .collect();
                for idx in remove_indices.into_iter().rev() {
                    seq.remove(idx);
                }
                if seq.is_empty() {
                    nmap.remove(seq_key);
                }
            }
        }
        for scalar_key in ["spec", "plan"] {
            if nmap
                .get(scalar_key)
                .and_then(|n| n.as_scalar().map(|s| s.as_string()))
                .is_some_and(|s| text_references_node(&s, removed))
            {
                nmap.remove(scalar_key);
            }
        }
    }
}

fn cleanup_on_failure_refs(container: &Mapping, removed: &str) {
    let Some(fail_map) = container.get_mapping("on_failure") else {
        return;
    };
    let mut keys_to_remove = Vec::new();
    for (k, route) in fail_map.iter() {
        let Some(kstr) = k.as_scalar().map(|s| s.as_string()) else {
            continue;
        };
        if let Some(rmap) = route.as_mapping() {
            if rmap
                .get("to")
                .is_some_and(|n| n.as_scalar().is_some_and(|s| s.as_string() == removed))
            {
                keys_to_remove.push(kstr);
            }
        }
    }
    for key in keys_to_remove {
        fail_map.remove(key.as_str());
    }
}

fn rewrite_node_references(root_map: &Mapping, from: &str, to: &str) {
    rewrite_mapping_entry_refs(root_map, "outputs", from, to);
    if let Some(defaults_map) = root_map.get_mapping("defaults") {
        if let Some(fail_map) = defaults_map.get_mapping("on_failure") {
            for (_, route) in fail_map.iter() {
                if let Some(rmap) = route.as_mapping() {
                    if rmap
                        .get("to")
                        .is_some_and(|n| n.as_scalar().is_some_and(|s| s.as_string() == from))
                    {
                        map_set(rmap, &"to", &to);
                    }
                }
            }
        }
    }
    let Some(nodes_map) = root_map.get_mapping("nodes") else {
        return;
    };
    for (_, val) in nodes_map.iter() {
        let Some(nmap) = val.as_mapping() else {
            continue;
        };
        if let Some(after_seq) = nmap.get_sequence("after") {
            let matching_indices: Vec<usize> = after_seq
                .values()
                .enumerate()
                .filter_map(|(idx, item)| {
                    item.as_scalar()
                        .filter(|s| s.as_string() == from)
                        .map(|_| idx)
                })
                .collect();
            for idx in matching_indices {
                after_seq.set(idx, to);
            }
        }
        if nmap
            .get("recommended_by")
            .is_some_and(|n| n.as_scalar().is_some_and(|s| s.as_string() == from))
        {
            map_set(nmap, &"recommended_by", &to);
        }
        if let Some(opts_seq) = nmap.get_sequence("options") {
            for opt in opts_seq.values() {
                if let Some(omap) = opt.as_mapping() {
                    if omap
                        .get("to")
                        .is_some_and(|n| n.as_scalar().is_some_and(|s| s.as_string() == from))
                    {
                        map_set(omap, &"to", &to);
                    }
                    for expr_key in ["requires", "fits"] {
                        rewrite_mapping_entry_refs(omap, expr_key, from, to);
                    }
                }
            }
        }
        if let Some(fail_map) = nmap.get_mapping("on_failure") {
            for (_, route) in fail_map.iter() {
                if let Some(rmap) = route.as_mapping() {
                    if rmap
                        .get("to")
                        .is_some_and(|n| n.as_scalar().is_some_and(|s| s.as_string() == from))
                    {
                        map_set(rmap, &"to", &to);
                    }
                }
            }
        }
        for key in [
            "when", "shows", "context", "plan", "spec", "prompt", "title", "skills", "criteria",
            "inputs", "gates",
        ] {
            rewrite_mapping_entry_refs(nmap, key, from, to);
        }
    }
}

fn rewrite_expr_text(cur: &str, from: &str, to: &str) -> Option<String> {
    let needle_node = format!("nodes.{from}.");
    let repl_node = format!("nodes.{to}.");
    let needle_gate = format!("gates.{from}");
    let repl_gate = format!("gates.{to}");
    let mut updated = if cur.contains(&needle_node) {
        replace_prefix_token(cur, &needle_node, &repl_node)
    } else {
        cur.to_string()
    };
    if updated.contains(&needle_gate) {
        updated = replace_whole_gate_ref(&updated, &needle_gate, &repl_gate);
    }
    (updated != cur).then_some(updated)
}

fn rewrite_mapping_entry_refs(map: &Mapping, key: &str, from: &str, to: &str) {
    let Some(child) = map.get(key) else {
        return;
    };
    if let Some(scalar) = child.as_scalar() {
        let cur = scalar.as_string();
        if let Some(updated) = rewrite_expr_text(&cur, from, to) {
            map_set(map, &key, &updated.as_str());
        }
    } else if let Some(seq) = child.as_sequence() {
        rewrite_prefix_in_sequence(seq, from, to);
    } else if let Some(sub_map) = child.as_mapping() {
        rewrite_prefix_in_mapping(sub_map, from, to);
    }
}

fn rewrite_prefix_in_mapping(map: &Mapping, from: &str, to: &str) {
    let mut updates: Vec<(String, String)> = Vec::new();
    let mut sub_nodes: Vec<YamlNode> = Vec::new();
    for (k, v) in map.iter() {
        if let Some(scalar) = v.as_scalar() {
            if let Some(key_str) = k.as_scalar().map(|ks| ks.as_string()) {
                let cur = scalar.as_string();
                if let Some(updated) = rewrite_expr_text(&cur, from, to) {
                    updates.push((key_str, updated));
                }
            }
        } else if v.as_mapping().is_some() || v.as_sequence().is_some() {
            sub_nodes.push(v);
        }
    }
    for (k, updated) in updates {
        map_set(map, &k.as_str(), &updated.as_str());
    }
    for node in sub_nodes {
        if let Some(sub) = node.as_mapping() {
            rewrite_prefix_in_mapping(sub, from, to);
        } else if let Some(seq) = node.as_sequence() {
            rewrite_prefix_in_sequence(seq, from, to);
        }
    }
}

fn rewrite_prefix_in_sequence(seq: &Sequence, from: &str, to: &str) {
    let mut updates: Vec<(usize, String)> = Vec::new();
    let mut sub_nodes: Vec<YamlNode> = Vec::new();
    for (idx, item) in seq.values().enumerate() {
        if let Some(scalar) = item.as_scalar() {
            let cur = scalar.as_string();
            if let Some(updated) = rewrite_expr_text(&cur, from, to) {
                updates.push((idx, updated));
            }
        } else if item.as_mapping().is_some() || item.as_sequence().is_some() {
            sub_nodes.push(item);
        }
    }
    for (idx, updated) in updates {
        seq.set(idx, updated.as_str());
    }
    for node in sub_nodes {
        if let Some(sub) = node.as_mapping() {
            rewrite_prefix_in_mapping(sub, from, to);
        } else if let Some(sub_seq) = node.as_sequence() {
            rewrite_prefix_in_sequence(sub_seq, from, to);
        }
    }
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn replace_prefix_token(raw: &str, needle: &str, replacement: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    while let Some(rel) = raw.get(cursor..).and_then(|s| s.find(needle)) {
        let start = cursor + rel;
        let boundary_before =
            start == 0 || !bytes.get(start - 1).copied().is_some_and(is_ident_char);
        out.push_str(raw.get(cursor..start).unwrap_or(""));
        if boundary_before {
            out.push_str(replacement);
        } else {
            out.push_str(needle);
        }
        cursor = start + needle.len();
    }
    out.push_str(raw.get(cursor..).unwrap_or(""));
    out
}

fn replace_whole_gate_ref(raw: &str, needle: &str, replacement: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    while let Some(rel) = raw.get(cursor..).and_then(|s| s.find(needle)) {
        let start = cursor + rel;
        let end = start + needle.len();
        let boundary_before =
            start == 0 || !bytes.get(start - 1).copied().is_some_and(is_ident_char);
        let boundary_after = !bytes.get(end).copied().is_some_and(is_ident_char);
        out.push_str(raw.get(cursor..start).unwrap_or(""));
        if boundary_before && boundary_after {
            out.push_str(replacement);
        } else {
            out.push_str(needle);
        }
        cursor = end;
    }
    out.push_str(raw.get(cursor..).unwrap_or(""));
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
  role: builder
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
  role: builder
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

    /// Wildcard failure patterns need YAML quoting even when replacing a plain key.
    /// Reached by: `web/src/features/editor/NodeInspector.tsx`, `crates/desktop/src/views/canvas.rs`
    #[test]
    fn failure_renames_preserve_others_and_reject_collisions() {
        let replace = |key: &str| WorkflowEdit::EditFailureRoute {
            node: "plan".into(),
            from: Some("command".into()),
            pattern: key.into(),
            route: Some(FailureRoute::Retry { max: 2 }),
        };
        for rules in [
            " { command: ask, timeout: ask } # keep",
            "\n      command: ask\n      timeout: ask # keep",
        ] {
            let source =
                COMMENTED_WF.replace("  plan:", &format!("  plan:\n    on_failure:{rules}"));
            assert!(matches!(
                apply_edits(&source, &[replace("timeout")]),
                Err(EditError::AlreadyExists(_))
            ));
            let changed = apply_edits(&source, &[replace("*")]).unwrap();
            assert!(
                changed.contains("timeout: ask") && changed.contains("# keep"),
                "{changed}"
            );
            let workflow = parse_workflow(&changed).unwrap();
            let plan = workflow
                .nodes
                .get(&crate::id::NodeId::parse("plan").unwrap())
                .unwrap();
            assert!(
                matches!(
                    plan.common.on_failure.get("*"),
                    Some((_, FailureRoute::Retry { max: 2 }))
                ),
                "{changed}"
            );
            assert!(!plan.common.on_failure.contains_key("command"));
        }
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

    /// Reached by: `crates/desktop/src/views/canvas/roles.rs`
    #[test]
    fn the_default_agent_profile_changes_alone() {
        let role = |source: &str, role: Option<&str>| {
            let role = role.map(str::to_owned);
            apply_edits(source, &[WorkflowEdit::SetDefaultRole { role }]).unwrap()
        };
        let node = "nodes:\n  plan:\n    kind: agent\n    prompt: Plan it\n";
        let has_more = format!(
            "version: 1\ndefaults:\n  # Every step.\n  role: builder\n  loads: run\n{node}"
        );
        let changed = role(&has_more, Some("fixer"));
        assert_eq!(changed, has_more.replace("builder", "fixer"));
        let gone = role(&has_more, None);
        assert!(gone.contains("loads: run"), "{gone}");
        assert!(parse_workflow(&gone).unwrap().defaults.role.is_none());

        let alone = format!("version: 1\ndefaults: {{ role: builder }}\n{node}");
        assert!(!role(&alone, None).contains("defaults"));

        let without = format!("version: 1\n{node}");
        let named = parse_workflow(&role(&without, Some("builder"))).unwrap();
        let named = named.defaults.role.map(|role| role.to_string());
        assert_eq!(named.as_deref(), Some("builder"));
        assert_eq!(role(&without, None), without);
    }

    #[test]
    fn rename_preserves_yaml_quoting_on_expressions_multiline_prompts_flow_maps_and_fragua() {
        let fragua = include_str!("../../../packs/fragua/workflows/fragua.yaml");
        let renamed_fragua = apply_edits(
            fragua,
            &[
                WorkflowEdit::RenameNode {
                    from: "sort".into(),
                    to: "triage".into(),
                },
                WorkflowEdit::RenameNode {
                    from: "depth".into(),
                    to: "tier".into(),
                },
            ],
        )
        .expect("renaming sort and depth in fragua.yaml must succeed");
        let parsed_fragua =
            parse_workflow(&renamed_fragua).expect("renamed fragua.yaml must parse cleanly");
        assert!(parsed_fragua
            .nodes
            .contains_key(&crate::id::NodeId::parse("triage").unwrap()));
        assert!(parsed_fragua
            .nodes
            .contains_key(&crate::id::NodeId::parse("tier").unwrap()));

        let special_wf = r#"version: 1
nodes:
  plan:
    kind: agent
    prompt: "Plan it"
    outputs: { tasks: tasks }
  build:
    kind: agent
    after: [plan]
    prompt: |
      Implement ${nodes.plan.tasks}
      Keep line two indented
  flow-node: { kind: agent, after: [plan], prompt: "See ${nodes.plan.tasks}" }
"#;
        let renamed_special = apply_edits(
            special_wf,
            &[
                WorkflowEdit::RenameNode {
                    from: "plan".into(),
                    to: "draft".into(),
                },
                WorkflowEdit::SetKey {
                    node: Some("draft".into()),
                    key: "description".into(),
                    value: "{alpha} and {beta}".into(),
                },
            ],
        )
        .expect("special edits must succeed");
        let parsed_special =
            parse_workflow(&renamed_special).expect("renamed multiline/flow workflow must parse");
        assert!(parsed_special
            .nodes
            .contains_key(&crate::id::NodeId::parse("draft").unwrap()));
    }

    #[test]
    fn prior_starter_pinned_model_detection_and_lossless_cst_migration_preserve_comments() {
        let cfg = r#"# Team header comment
version: 1

commands:
  test: "cargo test" # keep inline comment

agent_profiles:
  # Primary builder agent profile
  builder:
    provider: claude
    model: claude-sonnet-4-6
    effort: high
    fallback: [reviewer]
  triage:
    provider: claude
    model: claude-haiku-4-5 # Keep the deployment note
    effort: low
  reviewer:
    provider: codex
    model: gpt-5.3-codex
  custom:
    provider: claude
    model: claude-opus-custom-pin

permissions:
  read:
    allow: ["~/.cargo"]
"#;
        let detected = detect_prior_starter_pinned_models(cfg);
        assert_eq!(
            detected,
            vec![
                ("builder".to_string(), "claude-sonnet-4-6".to_string()),
                ("reviewer".to_string(), "gpt-5.3-codex".to_string()),
                ("triage".to_string(), "claude-haiku-4-5".to_string()),
            ]
        );
        // Custom user pin must NEVER be flagged.
        assert!(!detected.iter().any(|(name, _)| name == "custom"));

        let names: Vec<&str> = detected
            .iter()
            .map(|(n, _)| n.as_str())
            .chain(["custom"])
            .collect();
        let migrated = migrate_config_remove_pinned_models(cfg, &names).expect("migrate");
        let expected = r#"# Team header comment
version: 1

commands:
  test: "cargo test" # keep inline comment

agent_profiles:
  # Primary builder agent profile
  builder:
    provider: claude
    effort: high
    fallback: [reviewer]
  triage:
    provider: claude
    model: auto # Keep the deployment note
    effort: low
  reviewer:
    provider: codex
  custom:
    provider: claude
    model: claude-opus-custom-pin

permissions:
  read:
    allow: ["~/.cargo"]
"#;
        assert_eq!(
            migrated, expected,
            "CST migration must remove only starter pinned `model:` lines while preserving every comment, blank line, ordering, and custom pin byte-for-byte"
        );
        assert!(detect_prior_starter_pinned_models(&migrated).is_empty());

        let reparsed = crate::config::parse_config(&migrated, crate::config::ConfigScope::Project)
            .expect("migrated config must parse cleanly");
        assert_eq!(
            reparsed
                .config
                .run
                .agent_profiles
                .get(&crate::id::AgentName::parse("builder").unwrap())
                .unwrap()
                .model,
            None
        );
        assert_eq!(
            reparsed
                .config
                .run
                .agent_profiles
                .get(&crate::id::AgentName::parse("custom").unwrap())
                .unwrap()
                .model
                .as_deref(),
            Some("claude-opus-custom-pin")
        );
    }

    #[test]
    fn set_key_preserves_strings_and_remove_node_cleans_dangling_refs() {
        let src = r#"version: 1
description: Initial
defaults:
  role: builder
  on_failure: { "*": ask }
outputs:
  summary: nodes.plan.notes
nodes:
  plan:
    kind: agent
    prompt: Plan it.
    outputs: { notes: text, rec: recommendation }
  approve:
    kind: gate
    after: [plan]
    recommended_by: plan
    shows: [nodes.plan.notes]
    message: Confirm
    options:
      - { id: ship, label: Ship }
      - { id: redo, label: Redo, to: plan, max: 2 }
  pr:
    kind: pull_request
    after: [approve]
    title: Original title
"#;
        let edited = apply_edits(
            src,
            &[
                WorkflowEdit::SetKey {
                    node: None,
                    key: "description".to_string(),
                    value: "[wip] rollout".to_string(),
                },
                WorkflowEdit::SetKey {
                    node: Some("approve".to_string()),
                    key: "message".to_string(),
                    value: "true".to_string(),
                },
                WorkflowEdit::SetKey {
                    node: Some("pr".to_string()),
                    key: "title".to_string(),
                    value: "12345".to_string(),
                },
                WorkflowEdit::RemoveNode {
                    id: "plan".to_string(),
                },
            ],
        )
        .expect("edits must succeed");
        let wf = parse_workflow(&edited).expect("edited workflow must parse cleanly");
        assert_eq!(wf.description.as_deref(), Some("[wip] rollout"));
        assert!(wf.outputs.is_empty());
        let approve = wf
            .nodes
            .get(&crate::id::NodeId::parse("approve").unwrap())
            .unwrap();
        assert!(approve.common.after.is_empty());
        if let crate::workflow::NodeKind::Gate(g) = &approve.kind {
            assert_eq!(g.message.as_deref(), Some("true"));
            assert!(g.recommended_by.is_none());
            assert!(g.shows.is_empty());
            assert!(g.options.iter().all(|o| o.to.is_none() && o.max.is_none()));
        } else {
            panic!("expected gate");
        }
        let pr = wf
            .nodes
            .get(&crate::id::NodeId::parse("pr").unwrap())
            .unwrap();
        if let crate::workflow::NodeKind::PullRequest(pr_node) = &pr.kind {
            assert_eq!(pr_node.title.as_deref(), Some("12345"));
        } else {
            panic!("expected pull_request");
        }
    }
}
