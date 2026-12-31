//! `cargo xtask schema [--check]`: JSON Schema generation and drift check.
//!
//! Public document, event, and protocol types emit their JSON Schemas under
//! their owning crates. When no schema-bearing crate is in the workspace yet,
//! the command verifies cleanly with zero schemas.

use std::path::Path;

use crate::{workspace_root, Mode};

/// Generates or checks committed JSON Schemas.
pub fn run(mode: Mode) -> Result<(), String> {
    let root = workspace_root()?;
    let mut owned: Vec<(String, String)> = yunta_domain::event::public_schemas()
        .into_iter()
        .map(|(file, mut val)| {
            val.sort_all_objects();
            let rendered = serde_json::to_string_pretty(&val)
                .map(|s| format!("{s}\n"))
                .unwrap_or_else(|_| "{}\n".to_string());
            (format!("schemas/{file}"), rendered)
        })
        .collect();
    let connectors = yunta_protocol::connectors::manifest::schemas()
        .map(|(file, schema)| ("protocol", file, schema));
    let forge = yunta_forge::program::schemas().map(|(file, schema)| ("forge", file, schema));
    for (owner, file, schema) in connectors.into_iter().chain(forge) {
        let mut value = serde_json::Value::from(schema);
        value.sort_all_objects();
        let json = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
        owned.push((
            format!("crates/{owner}/schemas/{file}"),
            format!("{json}\n"),
        ));
    }
    let mut methods_doc = yunta_protocol::methods::methods_document();
    for spec in &mut methods_doc.methods {
        spec.params_schema.sort_all_objects();
        spec.result_schema.sort_all_objects();
    }
    for notif in &mut methods_doc.notifications {
        notif.params_schema.sort_all_objects();
    }
    let methods_json = serde_json::to_string_pretty(&methods_doc)
        .map(|s| format!("{s}\n"))
        .unwrap_or_else(|_| "{}\n".to_string());
    owned.push((
        "crates/protocol/schemas/methods.json".to_string(),
        methods_json,
    ));
    let borrowed: Vec<(&str, String)> = owned
        .iter()
        .map(|(p, body)| (p.as_str(), body.clone()))
        .collect();
    check_schemas_in(&root, mode, &borrowed)
}

/// Checks or writes `entries` (`(relative_path, json_contents)`) under `root`.
pub(crate) fn check_schemas_in(
    root: &Path,
    mode: Mode,
    entries: &[(&str, String)],
) -> Result<(), String> {
    let mut stale = Vec::new();
    for (rel, rendered) in entries {
        let path = root.join(rel);
        match mode {
            Mode::Write => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| {
                        format!("cannot create `{}`: {error}", parent.display())
                    })?;
                }
                std::fs::write(&path, rendered)
                    .map_err(|error| format!("cannot write `{}`: {error}", path.display()))?;
                println!("wrote {}", path.display());
            }
            Mode::Check => {
                let current = std::fs::read_to_string(&path).unwrap_or_default();
                if current != *rendered {
                    stale.push((*rel).to_string());
                }
            }
        }
    }
    if stale.is_empty() {
        if mode == Mode::Check {
            let count = entries.len();
            let noun = if count == 1 { "schema" } else { "schemas" };
            println!("schema: {count} committed {noun} up to date");
        }
        return Ok(());
    }
    Err(format!(
        "stale schema files; run `cargo xtask schema` and commit the result:\n{}",
        stale
            .iter()
            .map(|p| format!("  {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planted_stale_schema_fails_check_until_written() {
        let dir = tempfile::Builder::new()
            .prefix("yunta-xtask-schema-")
            .tempdir()
            .unwrap();
        let entries = [(
            "schemas/example.json",
            "{\"type\":\"object\"}\n".to_string(),
        )];

        let err = check_schemas_in(dir.path(), Mode::Check, &entries).unwrap_err();
        assert!(err.contains("schemas/example.json"), "{err}");

        check_schemas_in(dir.path(), Mode::Write, &entries).unwrap();
        check_schemas_in(dir.path(), Mode::Check, &entries).unwrap();
    }

    #[test]
    fn sort_all_objects_renders_deterministic_key_order_under_preserve_order() {
        let mut a: serde_json::Value =
            serde_json::from_str(r#"{"z":1,"a":{"d":4,"b":2}}"#).unwrap();
        let mut b: serde_json::Value =
            serde_json::from_str(r#"{"a":{"b":2,"d":4},"z":1}"#).unwrap();
        a.sort_all_objects();
        b.sort_all_objects();
        assert_eq!(
            serde_json::to_string_pretty(&a).unwrap(),
            serde_json::to_string_pretty(&b).unwrap()
        );
    }
}
