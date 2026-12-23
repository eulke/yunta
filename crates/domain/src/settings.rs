//! Settings reads one YAML layer and changes only the entries a person edits.
//! The effective configuration can explain a field but is never a source for saving.

use crate::config::{parse_config, resolve_layers, Config, ConfigLayer, ConfigScope};
use crate::yaml::parse_yaml;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigEdit {
    Set { path: Vec<String>, value: Value },
    Unset { path: Vec<String> },
}

/// Only keys present in the edited layer occur in `values`. The client can remove
/// any override without copying values inherited from another layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigForm {
    pub source: String,
    pub values: Value,
    pub fields: Vec<ConfigField>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigField {
    pub path: Vec<String>,
    pub label: String,
    pub section: String,
    pub description: String,
    pub kind: String,
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<String>,
}

/// Builds a form without touching a file. Callers keep the original revision for save.
pub fn form(
    source: &str,
    scope: ConfigScope,
    edits: &[ConfigEdit],
    effective: Option<&Config>,
) -> Result<ConfigForm, String> {
    let (mut draft, _) = apply(source, scope, edits)?;
    draft.fields = fields(&draft.values, scope, effective);
    Ok(draft)
}

/// Uses the same layer resolver as launch. Only presentation fields inherit values.
/// The caller supplies trusted parents in precedence order, excluding the edited layer.
pub fn layered_form(
    source: &str,
    scope: ConfigScope,
    edits: &[ConfigEdit],
    parents: Option<Vec<ConfigLayer>>,
    policy: impl FnOnce(&mut Config),
) -> Result<ConfigForm, String> {
    let Some(mut layers) = parents else {
        return form(source, scope, edits, None);
    };
    let (mut draft, layer) = apply(source, scope, edits)?;
    let mut origins = std::collections::BTreeMap::new();
    let mut parent_fields = fields(&draft.values, scope, Some(&Config::default()));
    for (index, parent) in layers.iter().enumerate() {
        let name = match parent.scope {
            Some(ConfigScope::Machine) => "Machine",
            Some(ConfigScope::Organization) => "Organization",
            Some(ConfigScope::Person) => "Personal",
            _ => continue,
        };
        let Some(prefix) = layers.get(..=index) else {
            continue;
        };
        let combined = resolve_layers(prefix);
        let next = fields(&draft.values, scope, Some(&combined));
        for (before, after) in parent_fields.iter().zip(&next) {
            if before.effective != after.effective {
                origins.insert(after.path.clone(), name);
            }
        }
        parent_fields = next;
    }
    layers.extend(layer);
    let mut resolved = resolve_layers(&layers);
    let requested = fields(&draft.values, scope, Some(&resolved));
    policy(&mut resolved);
    draft.fields = fields(&draft.values, scope, Some(&resolved));
    for ((field, before), parent) in draft.fields.iter_mut().zip(requested).zip(parent_fields) {
        if field.effective != before.effective {
            field
                .description
                .push_str(" Organization policy changes the effective value.");
        } else if let Some(name) = origins.get(&field.path) {
            let overridden = field
                .path
                .iter()
                .try_fold(&draft.values, |v, k| v.get(k))
                .is_some();
            if !overridden {
                field
                    .description
                    .push_str(&format!(" Inherited from {name}."));
            } else if field.section == "Limits" {
                if let Some(value) = &parent.effective {
                    field
                        .description
                        .push_str(&format!(" {name} sets the inherited limit to {value}."));
                }
            }
        }
    }
    Ok(draft)
}

fn apply(
    source: &str,
    scope: ConfigScope,
    edits: &[ConfigEdit],
) -> Result<(ConfigForm, Option<ConfigLayer>), String> {
    if edits.len() > 128 {
        return Err("Preview up to 128 changes at a time.".into());
    }
    let empty = source
        .lines()
        .all(|l| l.trim().is_empty() || l.trim_start().starts_with('#'));
    let mut yaml = source.to_owned();
    let mut values = if empty {
        serde_json::json!({})
    } else {
        read_values(source)?
    };
    for edit in edits {
        let (path, value) = match edit {
            ConfigEdit::Set { path, value } => (path, Some(value)),
            ConfigEdit::Unset { path } => (path, None),
        };
        if path.is_empty()
            || path.len() > 16
            || path
                .iter()
                .any(|p| p.trim().is_empty() || p.chars().any(char::is_control))
        {
            return Err("Choose a non-empty configuration key up to 16 levels deep.".into());
        }
        if values == serde_json::json!({}) && empty && value.is_some() {
            if !yaml.is_empty() && !yaml.ends_with('\n') {
                yaml.push('\n');
            }
            yaml.push_str("version: 1\n");
            values = serde_json::json!({"version":1});
        }
        yaml = patch(&yaml, &mut values, path, value)?;
    }
    let layer = if empty && values.as_object().is_some_and(|v| v.is_empty()) {
        None
    } else {
        Some(parse_config(&yaml, scope).map_err(|e| e.to_string())?)
    };
    Ok((
        ConfigForm {
            source: yaml,
            values,
            fields: Vec::new(),
        },
        layer,
    ))
}

fn read_values(yaml: &str) -> Result<Value, String> {
    let parsed = parse_yaml(yaml).map_err(|e| e.to_string())?;
    parsed.as_mapping("config").map_err(|e| e.to_string())?;
    Ok(parsed.to_json())
}

fn patch(
    source: &str,
    values: &mut Value,
    path: &[String],
    value: Option<&Value>,
) -> Result<String, String> {
    use yaml_edit::YamlFile;
    // A block with no children parses as null. Prune only groups emptied by this reset.
    let error = || {
        format!(
            "Cannot safely edit {}. Review the source in Advanced.",
            path.join(".")
        )
    };
    let mut depth = path.len();
    if value.is_none() {
        depth = 1;
        let mut node = &*values;
        for (i, segment) in path.iter().enumerate() {
            if node.as_object().is_some_and(|m| m.len() > 1) {
                depth = i + 1;
            }
            let Some(child) = node.get(segment) else {
                return Ok(source.to_owned());
            };
            node = child;
        }
    }
    let tree = YamlFile::parse(source).tree();
    let mut target = tree
        .document()
        .and_then(|d| d.as_mapping())
        .ok_or_else(error)?;
    let mut parent = &mut *values;
    let mut segments = path.iter().take(depth).peekable();
    let key = loop {
        let key = segments.next().ok_or_else(error)?;
        if segments.peek().is_none() || parent.get(key).is_none() {
            break key.as_str();
        }
        target = target.get_mapping(key.as_str()).ok_or_else(error)?;
        parent = parent.get_mut(key).ok_or_else(error)?;
    };
    let map = parent.as_object_mut().ok_or_else(error)?;
    let next = value.map(|v| {
        segments
            .rev()
            .fold(v.clone(), |child, name| serde_json::json!({(name):child}))
    });
    if map.get(key) == next.as_ref() {
        return Ok(source.to_owned());
    }
    if let Some(next) = next {
        // Flow values keep the surrounding mapping's indentation and style.
        let fragment = YamlFile::parse(&next.to_string()).tree();
        let doc = fragment.document().ok_or_else(error)?;
        if let Some(child) = doc.as_mapping() {
            target.set(key, child);
        } else if let Some(child) = doc.as_sequence() {
            target.set(key, child);
        } else {
            target.set(key, doc.as_scalar().ok_or_else(error)?);
        }
        map.insert(key.into(), next);
    } else {
        target.remove(key).ok_or_else(error)?;
        map.remove(key);
    }
    let updated = tree.to_string();
    if read_values(&updated).as_ref() != Ok(&*values) {
        return Err(error());
    }
    Ok(updated)
}

fn fields(values: &Value, scope: ConfigScope, effective: Option<&Config>) -> Vec<ConfigField> {
    use serde_json::json;
    use Control::{List, Number, Select, Text, Toggle};
    enum Control {
        Text,
        Number,
        Toggle,
        List,
        Select(&'static [&'static str]),
    }
    let mut fields = Vec::new();
    let default;
    let c = if let Some(config) = effective {
        config
    } else {
        default = Config::default();
        &default
    };
    let run = &c.run;
    let mut add =
        |section: &str, key: &str, label: &str, control: Control, description: &str, v: Value| {
            let (kind, options) = match control {
                Text => ("text", vec![]),
                Number => ("number", vec![]),
                Toggle => ("toggle", vec![]),
                List => ("list", vec![]),
                Select(choices) => (
                    "select",
                    choices.iter().copied().map(String::from).collect(),
                ),
            };
            let effective = effective.and_then(|_| match v {
                Value::Null => None,
                Value::String(s) => Some(s),
                Value::Array(items) => Some(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                other => Some(other.to_string()),
            });
            fields.push(ConfigField {
                path: key.split('.').map(String::from).collect(),
                label: label.into(),
                section: section.into(),
                description: description.into(),
                kind: kind.into(),
                options,
                effective,
            });
        };
    add(
        "General",
        "project.base",
        "Base branch",
        Text,
        "Branch new runs start from.",
        json!(run.project_base),
    );
    add(
        "General",
        "defaults.ask",
        "Approval requests",
        Select(&["when_needed", "always"]),
        "Choose when to ask for a decision.",
        json!(run.default_ask),
    );
    add(
        "General",
        "defaults.loads",
        "Session settings",
        Select(&["run", "person"]),
        "Run isolates CLI settings. Person loads personal settings.",
        json!(run.default_loads),
    );
    add(
        "General",
        "metrics.enabled",
        "Collect metrics",
        Toggle,
        "Record usage for Health.",
        json!(run.metrics_enabled),
    );

    let limits = &run.limits;
    let resolved = json!(limits);
    for (key, label, hint) in [
        (
            "weighted_tokens_per_run",
            "Tokens per run",
            "Total weighted token budget.",
        ),
        (
            "weighted_tokens_per_session",
            "Tokens per session",
            "Weighted token budget for a single session.",
        ),
        (
            "downstream_tokens",
            "Reserved tokens",
            "Set aside weighted tokens for steps after the workers.",
        ),
        (
            "parallel_sessions",
            "Parallel sessions",
            "Sessions that can run at once.",
        ),
        (
            "parallel_runs",
            "Parallel runs",
            "Runs that can execute at once.",
        ),
        (
            "parallel_environments",
            "Parallel environments",
            "Environments that can run at once.",
        ),
        (
            "max_concurrent_runs_per_repo",
            "Runs per repository",
            "Limit parallel work in the same repository.",
        ),
        ("visits", "Step visits", "Limit repeated visits to a step."),
        (
            "call_depth",
            "Workflow depth",
            "Limit nested calls to other workflows.",
        ),
        (
            "contest_rounds",
            "Contest rounds",
            "Limit rounds of review.",
        ),
        (
            "knowledge_calls_per_session",
            "Knowledge calls",
            "Limit lookups in one session.",
        ),
        (
            "session_processes",
            "Processes per session",
            "Limit the number of processes a session can start.",
        ),
    ] {
        add(
            "Limits",
            &format!("limits.{key}"),
            label,
            Number,
            hint,
            resolved.get(key).cloned().unwrap_or_default(),
        );
    }
    add(
        "Limits",
        "limits.strict_token_budget",
        "Require enforceable budgets",
        Toggle,
        "Only use providers that can enforce the token limits.",
        json!(limits.strict_token_budget),
    );
    for (key, label, duration) in [
        ("session_idle", "Idle timeout", Some(limits.session_idle)),
        ("session_wall", "Session timeout", limits.session_wall),
        (
            "judgment_timeout",
            "Check timeout",
            Some(limits.judgment_timeout),
        ),
    ] {
        add(
            "Limits",
            &format!("limits.{key}"),
            label,
            Text,
            "Use a duration such as 30s or 10m.",
            json!(duration.map(|v| format!("{}s", v.0))),
        );
    }
    for (key, label) in [
        ("tool_output_inline", "Inline tool output"),
        ("inline_context", "Inline context"),
        ("session_memory", "Session memory"),
        ("disk", "Disk space"),
        ("object_size", "Object size"),
        ("artifact_size", "Artifact size"),
        ("checkpoint_size", "Checkpoint size"),
    ] {
        add(
            "Limits",
            &format!("limits.{key}"),
            label,
            Text,
            "Enter bytes or a size such as 8MiB.",
            resolved.get(key).cloned().unwrap_or_default(),
        );
    }
    let p = &run.permissions;
    add(
        "Permissions",
        "permissions.read.mode",
        "Home access",
        Select(&["private-home", "allowlist", "open"]),
        "Project rules can only tighten host access.",
        json!(c.host.read.mode),
    );
    add(
        "Permissions",
        "permissions.scope_requests.mode",
        "Scope requests",
        Select(&["rules", "ask", "deny"]),
        "Decide how to handle requests for more files.",
        json!(p.scope_requests_mode),
    );
    add(
        "Permissions",
        "permissions.scope_requests.max_files",
        "Files per request",
        Number,
        "Maximum file count for each request.",
        json!(p.scope_requests_max_files),
    );
    for (key, label, hint, entries) in [
        (
            "read.allow",
            "Readable paths",
            "Allow reads inside these paths.",
            &c.host.read.allow,
        ),
        (
            "read.deny",
            "Private paths",
            "Hide these paths from launched processes.",
            &c.host.read.deny,
        ),
        (
            "paths.deny",
            "Protected paths",
            "Block edits to matching paths.",
            &p.paths_deny,
        ),
        (
            "commands.allow",
            "Allowed commands",
            "Allow matching commands.",
            &p.commands_allow,
        ),
        (
            "commands.deny",
            "Blocked commands",
            "Block matching commands.",
            &p.commands_deny,
        ),
        (
            "scope_requests.allow",
            "Extra paths",
            "Allow requests for matching files.",
            &p.scope_requests_allow,
        ),
    ] {
        add(
            "Permissions",
            &format!("permissions.{key}"),
            label,
            List,
            hint,
            json!(entries),
        );
    }
    let w = &run.workspace;
    let shorthand = values
        .pointer("/workspace/branch")
        .is_some_and(Value::is_string);
    add(
        "Workspace",
        if shorthand {
            "workspace.branch"
        } else {
            "workspace.branch.template"
        },
        "Branch template",
        Text,
        "Name the working branch for each run.",
        json!(w.branch_template),
    );
    if !shorthand {
        add(
            "Workspace",
            "workspace.branch.edit_template",
            "Edit branch template",
            Text,
            "Name branches for edits.",
            json!(w.edit_branch_template),
        );
    }
    add(
        "Workspace",
        "workspace.worktree",
        "Worktree template",
        Text,
        "Choose where to create worktrees.",
        json!(w.worktree_template),
    );
    add(
        "Workspace",
        "workspace.test_paths",
        "Test paths",
        List,
        "Identify test files in this repository.",
        json!(w.test_paths),
    );
    add(
        "Workspace",
        "workspace.warm",
        "Warm directories",
        List,
        "Use relative paths such as target or node_modules.",
        json!(w.warm),
    );
    add(
        "Integrations",
        "network.hosts",
        "Network hosts",
        List,
        "Destinations sessions can reach.",
        json!(run.network_hosts),
    );
    add(
        "Integrations",
        "env.pass",
        "Environment variables",
        List,
        "Enter variable names only. Keep their values private.",
        json!(c.host.env_pass),
    );
    add(
        "Integrations",
        "skills.paths",
        "Skill paths",
        List,
        "Directories to search for skills.",
        json!(run.skills_paths),
    );
    if scope == ConfigScope::Person {
        add(
            "Integrations",
            "network.upstream_proxy",
            "Upstream proxy",
            Text,
            "Use the proxy address for this machine.",
            Value::Null,
        );
        add(
            "Integrations",
            "network.ca_bundle",
            "CA bundle",
            Text,
            "Absolute path to a PEM certificate bundle.",
            Value::Null,
        );
    }
    let f = run.redacted_for_wire().forge;
    add(
        "Delivery",
        "forge.remote",
        "Git remote",
        Text,
        "Remote for pull requests.",
        json!(f.remote),
    );
    add(
        "Delivery",
        "forge.repo",
        "Repository",
        Text,
        "Repository on the selected remote.",
        json!(f.repo),
    );
    add(
        "Delivery",
        "forge.title",
        "Pull request title",
        Text,
        "Template for the pull request title.",
        json!(f.title),
    );
    add(
        "Delivery",
        "forge.poll",
        "Polling interval",
        Text,
        "Time between checks, such as 30s.",
        json!(format!("{}s", f.poll.0)),
    );
    add(
        "Delivery",
        "merge_queue.mode",
        "Merge method",
        Select(&["pr_api_strict", "external", "manual_pr_merge"]),
        "Choose who merges approved changes.",
        json!(run.merge_queue.mode),
    );
    add(
        "Delivery",
        "merge_queue.on_stale_approval",
        "Stale approvals",
        Select(&["sync_before_approval", "require_reapproval"]),
        "Handle changes to the base branch.",
        json!(run.merge_queue.on_stale_approval),
    );
    add(
        "Delivery",
        "merge_queue.max_repairs",
        "Repair attempts",
        Number,
        "Limit retries in the merge queue.",
        json!(run.merge_queue.max_repairs),
    );
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(path: &str, value: Value) -> ConfigEdit {
        ConfigEdit::Set {
            path: path.split('.').map(String::from).collect(),
            value,
        }
    }

    #[test]
    fn each_control_supplies_a_value_the_layer_accepts() {
        for scope in [ConfigScope::Project, ConfigScope::Person] {
            let initial = form("", scope, &[], Some(&Config::default())).unwrap();
            for field in initial.fields {
                let name = field.path.join(".");
                let inputs = match field.kind.as_str() {
                    "list" => vec![json!(["/opt/example"])],
                    "toggle" => vec![json!(true), json!(false)],
                    "number" => vec![json!(1)],
                    "select" => {
                        assert!(
                            field
                                .options
                                .iter()
                                .any(|o| Some(o) == field.effective.as_ref()),
                            "{field:?}"
                        );
                        field.options.into_iter().map(Value::String).collect()
                    }
                    "text" => vec![json!(match name.as_str() {
                        "network.ca_bundle" => "/opt/roots.pem",
                        "network.upstream_proxy" => "http://proxy.invalid",
                        _ if name.starts_with("limits.") =>
                            field
                                .effective
                                .as_deref()
                                .unwrap_or(if name == "limits.session_wall" {
                                    "30s"
                                } else {
                                    "2MiB"
                                }),
                        _ => field.effective.as_deref().unwrap_or("example"),
                    })],
                    _ => panic!("{name} does not have a control"),
                };
                for input in inputs {
                    let input = match name.as_str() {
                        "workspace.warm" => json!(["target"]),
                        _ => input,
                    };
                    let change = set(&name, input.clone());
                    let edited = form("", scope, &[change], None)
                        .unwrap_or_else(|e| panic!("{name} {input}: {e}"));
                    let reset = ConfigEdit::Unset {
                        path: field.path.clone(),
                    };
                    let reset = form(&edited.source, scope, &[reset], None).unwrap();
                    assert_eq!(reset.values, json!({"version":1}), "reset {name}");
                }
            }
        }
    }

    #[test]
    fn reset_last_override_in_a_layer_without_a_version_keeps_a_valid_document() {
        let reset = ConfigEdit::Unset {
            path: vec!["limits".into(), "visits".into()],
        };
        let draft = form(
            "# Limits\nlimits:\n  visits: 3\n",
            ConfigScope::Project,
            &[reset],
            None,
        )
        .unwrap();
        assert!(draft.source.contains("# Limits"));
        parse_config(&draft.source, ConfigScope::Project).unwrap();
        assert_eq!(draft.values, json!({}));
    }

    #[test]
    fn list_replacement_keeps_the_following_block_and_hash_characters_in_values() {
        let source = "network:\n  hosts:\n    - old.example\n# Commands\ncommands:\n  test: {cmd: 'echo ok'}\n";
        let inputs = [
            set("network.hosts", json!(["new.example", "other.example"])),
            set("commands.test.cmd", json!("echo 'some: # text'")),
        ];
        let draft = form(source, ConfigScope::Project, &inputs, None).unwrap();
        assert!(draft.source.contains("# Commands"), "{}", draft.source);
    }

    #[test]
    fn new_layer_adds_only_edited_values_and_can_reset_one_group() {
        let edits = [
            set("metrics.enabled", json!(false)),
            set(
                "runners.writer",
                json!({"provider":"claude", "model":"auto"}),
            ),
            set("runners.writer.effort", json!("high")),
            set("network.hosts", json!(["example.com", "localhost"])),
            set("limits.parallel_runs", json!(2)),
            ConfigEdit::Unset {
                path: vec!["metrics".into(), "enabled".into()],
            },
        ];
        let after = form("# Personal", ConfigScope::Person, &edits, None).unwrap();
        assert!(after.source.starts_with("# Personal\n"));
        assert_eq!(after.values["runners"]["writer"]["effort"], "high");
        assert_eq!(after.values["limits"]["parallel_runs"], 2);
        assert_eq!(
            after.values["network"]["hosts"],
            json!(["example.com", "localhost"])
        );
        assert_eq!(after.values.get("metrics"), None);
    }

    #[test]
    fn changing_block_values_preserves_comments_and_keys_with_dots() {
        let src = "version: 1\nlimits:\n  visits: 15 # cap\n  # local preference\n  session_wall: 1h\nworkspace:\n  vars:\n    a.b: '10'\n";
        let edits = [
            set("limits.visits", json!(23)),
            ConfigEdit::Set {
                path: vec!["workspace".into(), "vars".into(), "a.b".into()],
                value: json!("true"),
            },
        ];
        let after = form(src, ConfigScope::Project, &edits, None).unwrap();
        assert!(
            after
                .source
                .contains("23 # cap\n  # local preference\n  session_wall: 1h"),
            "{}",
            after.source
        );
        assert_eq!(after.values["workspace"]["vars"]["a.b"], "true");
    }

    #[test]
    fn invalid_scope_or_invalid_value_never_produces_a_draft() {
        for change in [
            set("network.ca_bundle", json!("/etc/root.pem")),
            set("limits.visits", json!("six")),
            set("defaults.ask", json!("never")),
        ] {
            assert!(form("version: 1\n", ConfigScope::Project, &[change], None).is_err());
        }
    }

    #[test]
    fn setting_one_role_leaves_comments_and_unrelated_layers_alone() {
        let src = "# owned locally\nversion: 1\nrunners:\n  builder: { provider: codex, model: old } # local\n  reviewer: { provider: claude }\n";
        let change = ConfigEdit::Set {
            path: vec!["runners".into(), "builder".into(), "model".into()],
            value: json!("new"),
        };
        let after = form(
            src,
            ConfigScope::Project,
            &[change],
            Some(&Config::default()),
        )
        .unwrap();
        assert_eq!(after.values["runners"]["builder"]["model"], "new");
        assert!(after.source.contains("# local"));
        assert!(after.source.contains("# owned locally"));
        assert!(after.source.contains("  reviewer: { provider: claude }"));
        assert!(!after.source.contains("limits:"));
        let reset = ConfigEdit::Unset {
            path: vec!["runners".into(), "builder".into(), "model".into()],
        };
        let after = form(&after.source, ConfigScope::Project, &[reset], None).unwrap();
        assert_eq!(
            after.values["runners"]["builder"],
            json!({"provider":"codex"})
        );
    }
}
