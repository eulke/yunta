//! Deterministic TypeScript 7 protocol SDK generator (`cargo xtask sdk [--check]`).
//!
//! Reads `crates/protocol/schemas/methods.json`, [`yunta_protocol::error::ErrorCode`],
//! [`yunta_domain::event::CapKind`] and [`PreflightReport::REFUSAL_RULE`] to emit
//! `web/src/protocol/generated.ts` strictly compatible with TypeScript 7 (`strict`,
//! `noUncheckedIndexedAccess`, `exactOptionalPropertyTypes`) and Biome.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};
use yunta_domain::event::CapKind;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::MethodsDocument;
use yunta_protocol::views::PreflightReport;

use crate::{workspace_root, Mode};

/// Relative path of the generated TypeScript protocol SDK from the workspace root.
pub(crate) const GENERATED_SDK_PATH: &str = "web/src/protocol/generated.ts";

/// Relative path of the committed machine-readable protocol catalog.
const METHODS_JSON_PATH: &str = "crates/protocol/schemas/methods.json";

/// Generates or verifies `web/src/protocol/generated.ts` from `crates/protocol/schemas/methods.json`.
pub fn run(mode: Mode) -> Result<(), String> {
    let root = workspace_root()?;
    run_in(&root, mode)
}

fn run_in(root: &Path, mode: Mode) -> Result<(), String> {
    let methods_path = root.join(METHODS_JSON_PATH);
    let raw = fs::read_to_string(&methods_path).map_err(|err| {
        format!(
            "cannot read {}: {err} (run `cargo xtask schema` first)",
            methods_path.display()
        )
    })?;
    let doc: MethodsDocument = serde_json::from_str(&raw)
        .map_err(|err| format!("invalid {}: {err}", methods_path.display()))?;
    let rendered = generate_typescript_sdk(&doc)?;
    let out_path = root.join(GENERATED_SDK_PATH);

    match mode {
        Mode::Write => {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
            }
            fs::write(&out_path, &rendered)
                .map_err(|err| format!("cannot write {}: {err}", out_path.display()))?;
            println!("wrote {}", out_path.display());
            Ok(())
        }
        Mode::Check => {
            let existing = fs::read_to_string(&out_path).map_err(|err| {
                format!(
                    "sdk drift: cannot read {} ({err}); run `cargo xtask sdk`",
                    out_path.display()
                )
            })?;
            if existing != rendered {
                return Err(format!(
                    "sdk drift: {} is out of date; run `cargo xtask sdk`",
                    out_path.display()
                ));
            }
            println!(
                "sdk: {} matches {} ({} methods)",
                GENERATED_SDK_PATH,
                METHODS_JSON_PATH,
                doc.methods.len()
            );
            Ok(())
        }
    }
}

/// Compiles `doc` into deterministic, Biome-formatted TypeScript 7 source code.
pub(crate) fn generate_typescript_sdk(doc: &MethodsDocument) -> Result<String, String> {
    // 1. Collect all shared `$defs` entries deterministically across methods and notifications.
    let mut named_defs: BTreeMap<String, Value> = BTreeMap::new();
    for spec in &doc.methods {
        collect_defs(&spec.params_schema, &mut named_defs)?;
        collect_defs(&spec.result_schema, &mut named_defs)?;
    }
    for notif in &doc.notifications {
        collect_defs(&notif.params_schema, &mut named_defs)?;
    }

    // Also hoist unique non-generic top-level titles (excluding generic `Page` and map wrappers).
    let mut hoisted_top: BTreeMap<String, Value> = BTreeMap::new();

    let register_top = |schema: &Value,
                        named_defs: &BTreeMap<String, Value>,
                        hoisted: &mut BTreeMap<String, Value>| {
        let Some(title) = top_level_hoist_name(schema) else {
            return;
        };
        if named_defs.contains_key(&title) {
            return;
        }
        let body = strip_schema_meta(schema);
        if let Some(existing) = hoisted.get(&title) {
            if existing != &body {
                // Non-identical top-level titles (e.g. monomorphized generics) stay inline.
                return;
            }
        }
        hoisted.insert(title, body);
    };

    // Detect conflicting top-level definitions with the same title before hoisting.
    let mut conflicting_titles: BTreeSet<String> = BTreeSet::new();
    let mut first_body: BTreeMap<String, Value> = BTreeMap::new();
    let check_conflict =
        |schema: &Value, first: &mut BTreeMap<String, Value>, conflicts: &mut BTreeSet<String>| {
            let Some(title) = top_level_hoist_name(schema) else {
                return;
            };
            let body = strip_schema_meta(schema);
            match first.get(&title) {
                Some(prev) if prev != &body => {
                    conflicts.insert(title);
                }
                Some(_) => {}
                None => {
                    first.insert(title, body);
                }
            }
        };
    for spec in &doc.methods {
        check_conflict(
            &spec.params_schema,
            &mut first_body,
            &mut conflicting_titles,
        );
        check_conflict(
            &spec.result_schema,
            &mut first_body,
            &mut conflicting_titles,
        );
    }
    for notif in &doc.notifications {
        check_conflict(
            &notif.params_schema,
            &mut first_body,
            &mut conflicting_titles,
        );
    }

    for spec in &doc.methods {
        if top_level_hoist_name(&spec.params_schema)
            .is_some_and(|t| !conflicting_titles.contains(&t))
        {
            register_top(&spec.params_schema, &named_defs, &mut hoisted_top);
        }
        if top_level_hoist_name(&spec.result_schema)
            .is_some_and(|t| !conflicting_titles.contains(&t))
        {
            register_top(&spec.result_schema, &named_defs, &mut hoisted_top);
        }
    }
    for notif in &doc.notifications {
        if top_level_hoist_name(&notif.params_schema)
            .is_some_and(|t| !conflicting_titles.contains(&t))
        {
            register_top(&notif.params_schema, &named_defs, &mut hoisted_top);
        }
    }

    for (name, body) in hoisted_top {
        named_defs.entry(name).or_insert(body);
    }

    let mut out = String::with_capacity(64 * 1024);
    out.push_str("// @generated by `cargo xtask sdk`. Do not edit by hand.\n");
    out.push_str("// Source: crates/protocol/schemas/methods.json\n\n");

    out.push_str(&format!(
        "export const PROTOCOL_VERSION = {} as const;\n\n",
        doc.protocol_version
    ));

    // Emit all 9 closed `ProtocolErrorCode` variants directly from `ErrorCode::ALL`.
    out.push_str("export const PROTOCOL_ERROR_CODES = [\n");
    for code in ErrorCode::ALL {
        out.push_str(&format!("  \"{}\",\n", code.as_str()));
    }
    out.push_str("] as const;\n\n");
    out.push_str("export type ProtocolErrorCode = (typeof PROTOCOL_ERROR_CODES)[number];\n\n");

    out.push_str("export const SUBSCRIPTION_TOPICS = [\n");
    if let Some(notif) = doc.notifications.first() {
        for topic in &notif.topics {
            out.push_str(&format!("  \"{topic}\",\n"));
        }
    }
    out.push_str("] as const;\n\n");

    out.push_str(
        "export type SubscriptionTopic =\n  | \"runs\"\n  | `run:${string}`\n  | `run:${string}/voice`\n  | \"decisions\"\n  | \"merge_queue\"\n  | \"initiatives\";\n\n",
    );

    out.push_str("export const SUBSCRIPTION_EVENT_METHOD = \"subscription.event\" as const;\n\n");

    // Emit every cap and the caps that are the run's alone from `CapKind`, so a screen that
    // offers a grant lists what the engine accepts and asks for a node only where one can rise.
    out.push_str("export const CAP_KINDS = [\n");
    for cap in CapKind::ALL {
        out.push_str(&format!("  \"{cap}\",\n"));
    }
    out.push_str("] as const satisfies readonly CapKind[];\n\n");
    out.push_str("/** Caps that are the run's alone: a grant of one names no node. */\n");
    out.push_str("export const RUN_ONLY_CAP_KINDS = [\n");
    for cap in CapKind::ALL.into_iter().filter(|cap| cap.belongs_to_run()) {
        out.push_str(&format!("  \"{cap}\",\n"));
    }
    out.push_str("] as const satisfies readonly CapKind[];\n\n");

    // Emit the rule a refused start carries from the report's own constant, so the web
    // recognizes the refusal the daemon builds.
    out.push_str(
        "/** The rule of the error a start is refused with, whose data is the launch preflight report. */\n",
    );
    out.push_str(&format!(
        "export const PREFLIGHT_REFUSAL_RULE = \"{}\";\n\n",
        PreflightReport::REFUSAL_RULE
    ));

    // Emit every collected named schema type in deterministic alphabetical order.
    for (name, schema) in &named_defs {
        let ts_name = sanitize_type_name(name);
        let ts_type = schema_to_ts(schema, 0);
        out.push_str(&format!("export type {ts_name} = {ts_type};\n\n"));
    }

    // Emit `PROTOCOL_METHODS` tuple and `MethodName` union across all protocol methods.
    out.push_str("export const PROTOCOL_METHODS = [\n");
    for spec in &doc.methods {
        out.push_str(&format!("  \"{}\",\n", spec.method));
    }
    out.push_str("] as const;\n\n");
    out.push_str("export type MethodName = (typeof PROTOCOL_METHODS)[number];\n\n");

    // Emit `MethodMap` linking each method name to its exact typed params, result, minRole, and errors.
    out.push_str("export interface MethodMap {\n");
    for spec in &doc.methods {
        let params_ts = top_level_schema_ref_or_inline(
            &spec.params_schema,
            &named_defs,
            &conflicting_titles,
            2,
        );
        let result_ts = top_level_schema_ref_or_inline(
            &spec.result_schema,
            &named_defs,
            &conflicting_titles,
            2,
        );
        let min_role = serde_json::to_string(&spec.min_role)
            .map_err(|e| format!("cannot serialize role: {e}"))?;
        out.push_str(&format!("  \"{}\": {{\n", spec.method));
        out.push_str(&format!("    params: {params_ts};\n"));
        out.push_str(&format!("    result: {result_ts};\n"));
        out.push_str(&format!("    minRole: {min_role};\n"));
        out.push_str("    errors: ProtocolErrorCode;\n");
        out.push_str("  };\n");
    }
    out.push_str("}\n\n");

    out.push_str("export type MethodParams<M extends MethodName> = MethodMap[M][\"params\"];\n");
    out.push_str("export type MethodResult<M extends MethodName> = MethodMap[M][\"result\"];\n");

    Ok(out)
}

/// Adds every named type of `schema` to `out`. The methods share their types by name, so a second
/// type with the name of another is refused: a client would read it with the shape of the first.
fn collect_defs(schema: &Value, out: &mut BTreeMap<String, Value>) -> Result<(), String> {
    let defs = ["$defs", "definitions"]
        .into_iter()
        .filter_map(|key| schema.get(key)?.as_object());
    for (name, def_schema) in defs.flatten() {
        let body = strip_schema_meta(def_schema);
        match out.get(name) {
            None => {
                out.insert(name.clone(), body);
            }
            Some(known) if *known == body => {}
            Some(_) => {
                return Err(format!(
                    "two types of the protocol are called `{name}` and differ: rename one of them"
                ));
            }
        }
    }
    Ok(())
}

fn top_level_hoist_name(schema: &Value) -> Option<String> {
    let obj = schema.as_object()?;
    if obj.contains_key("$ref") {
        return None;
    }
    let title = obj.get("title").and_then(Value::as_str)?.trim();
    if title.is_empty()
        || title == "Page"
        || title.starts_with("Map_of_")
        || title.starts_with("Array_of_")
        || title.eq_ignore_ascii_case("boolean")
        || title == "String"
        || title == "Null"
        || title.starts_with("Nullable_")
        || title.starts_with("int")
        || title.starts_with("uint")
    {
        return None;
    }
    if !title.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(title.to_string())
}

fn strip_schema_meta(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut clean = Map::new();
            for (k, v) in map {
                if matches!(k.as_str(), "$schema" | "$defs" | "definitions" | "title") {
                    continue;
                }
                clean.insert(k.clone(), v.clone());
            }
            Value::Object(clean)
        }
        other => other.clone(),
    }
}

fn top_level_schema_ref_or_inline(
    schema: &Value,
    named_defs: &BTreeMap<String, Value>,
    conflicting: &BTreeSet<String>,
    indent: usize,
) -> String {
    if let Some(title) = top_level_hoist_name(schema) {
        if !conflicting.contains(&title) && named_defs.contains_key(&title) {
            return sanitize_type_name(&title);
        }
    }
    schema_to_ts(schema, indent)
}

fn sanitize_type_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("T_{out}")
    } else {
        out
    }
}

fn schema_to_ts(schema: &Value, indent: usize) -> String {
    match schema {
        Value::Bool(true) => "unknown".to_string(),
        Value::Bool(false) => "never".to_string(),
        Value::Object(obj) => schema_object_to_ts(obj, indent),
        _ => "unknown".to_string(),
    }
}

fn schema_object_to_ts(obj: &Map<String, Value>, indent: usize) -> String {
    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        if let Some(name) = ref_str
            .strip_prefix("#/$defs/")
            .or_else(|| ref_str.strip_prefix("#/definitions/"))
        {
            let name = sanitize_type_name(name);
            // A variant that is a type of its own has the tag of its union beside the reference.
            return match obj.contains_key("properties") {
                true => format!("({name} & {})", object_schema_to_ts(obj, indent)),
                false => name,
            };
        }
    }

    if let Some(const_val) = obj.get("const") {
        return json_literal(const_val);
    }

    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        let mut items: Vec<String> = Vec::new();
        for v in enum_vals {
            let lit = json_literal(v);
            if !items.contains(&lit) {
                items.push(lit);
            }
        }
        return if items.is_empty() {
            "never".to_string()
        } else {
            items.join(" | ")
        };
    }

    for union_key in ["oneOf", "anyOf"] {
        if let Some(variants) = obj.get(union_key).and_then(Value::as_array) {
            let mut parts: Vec<String> = Vec::new();
            for v in variants {
                let ts = schema_to_ts(v, indent);
                if !parts.contains(&ts) {
                    parts.push(ts);
                }
            }
            if !parts.is_empty() {
                return parts.join(" | ");
            }
        }
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        let parts: Vec<String> = all_of
            .iter()
            .map(|v| schema_to_ts(v, indent))
            .filter(|s| s != "unknown")
            .collect();
        if !parts.is_empty() {
            return parts.join(" & ");
        }
    }

    if let Some(ty_val) = obj.get("type") {
        match ty_val {
            Value::String(ty) => return typed_object_to_ts(ty, obj, indent),
            Value::Array(types) => {
                let mut parts: Vec<String> = Vec::new();
                for t in types {
                    if let Some(ts_name) = t.as_str() {
                        let rendered = typed_object_to_ts(ts_name, obj, indent);
                        if !parts.contains(&rendered) {
                            parts.push(rendered);
                        }
                    }
                }
                if !parts.is_empty() {
                    return parts.join(" | ");
                }
            }
            _ => {}
        }
    }

    if obj.contains_key("properties") || obj.contains_key("additionalProperties") {
        return object_schema_to_ts(obj, indent);
    }

    "unknown".to_string()
}

fn typed_object_to_ts(ty: &str, obj: &Map<String, Value>, indent: usize) -> String {
    match ty {
        "string" => "string".to_string(),
        "integer" | "number" => "number".to_string(),
        "boolean" => "boolean".to_string(),
        "null" => "null".to_string(),
        "array" => {
            if let Some(prefix) = obj.get("prefixItems").and_then(Value::as_array) {
                let elems: Vec<String> = prefix.iter().map(|s| schema_to_ts(s, indent)).collect();
                return format!("[{}]", elems.join(", "));
            }
            if let Some(items) = obj.get("items") {
                if let Some(tuple_items) = items.as_array() {
                    let elems: Vec<String> = tuple_items
                        .iter()
                        .map(|s| schema_to_ts(s, indent))
                        .collect();
                    return format!("[{}]", elems.join(", "));
                }
                let inner = schema_to_ts(items, indent);
                return format!("Array<{inner}>");
            }
            "Array<unknown>".to_string()
        }
        "object" => object_schema_to_ts(obj, indent),
        _ => "unknown".to_string(),
    }
}

fn object_schema_to_ts(obj: &Map<String, Value>, indent: usize) -> String {
    let props = obj.get("properties").and_then(Value::as_object);
    let required: BTreeSet<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let add_props = obj.get("additionalProperties");

    match props {
        Some(prop_map) if !prop_map.is_empty() => {
            let pad = "  ".repeat(indent);
            let inner_pad = "  ".repeat(indent + 1);
            let mut out = String::from("{\n");
            for (k, prop_schema) in prop_map {
                let key_rendered = format_prop_key(k);
                let val_ts = schema_to_ts(prop_schema, indent + 1);
                if required.contains(k.as_str()) {
                    out.push_str(&format!("{inner_pad}{key_rendered}: {val_ts};\n"));
                } else if val_ts.contains("undefined") {
                    out.push_str(&format!("{inner_pad}{key_rendered}?: {val_ts};\n"));
                } else {
                    out.push_str(&format!(
                        "{inner_pad}{key_rendered}?: {val_ts} | undefined;\n"
                    ));
                }
            }
            if let Some(ap) = add_props {
                if ap != &Value::Bool(false) {
                    let ap_ts = schema_to_ts(ap, indent + 1);
                    out.push_str(&format!("{inner_pad}[key: string]: {ap_ts};\n"));
                }
            }
            out.push_str(&format!("{pad}}}"));
            out
        }
        _ => match add_props {
            Some(Value::Bool(false)) => "Record<string, never>".to_string(),
            Some(ap_schema) => {
                let val_ts = schema_to_ts(ap_schema, indent);
                format!("Record<string, {val_ts}>")
            }
            None => "Record<string, unknown>".to_string(),
        },
    }
}

fn format_prop_key(key: &str) -> String {
    let valid_ident = !key.is_empty()
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if valid_ident {
        key.to_string()
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    }
}

fn json_literal(val: &Value) -> String {
    serde_json::to_string(val).unwrap_or_else(|_| "unknown".to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use yunta_protocol::methods::{methods_document, Method};

    /// TypeScript refuses a file that declares a name twice, which a type of the schemas can do to
    /// one that is written here.
    /// Reached by: `crates/protocol/src/methods.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn the_generated_sdk_declares_each_name_once() {
        let sdk = generate_typescript_sdk(&methods_document()).unwrap();
        let exports = (sdk.lines()).filter_map(|line| line.strip_prefix("export "));
        let mut names = BTreeSet::new();
        let twice: Vec<&str> = exports
            .filter_map(|export| export.split(' ').nth(1))
            .filter(|name| !names.insert(*name))
            .collect();
        assert!(twice.is_empty(), "declared twice: {twice:?}");
        assert!(names.contains("ProtocolError"));
    }

    #[test]
    fn a_variant_that_is_a_type_of_its_own_keeps_its_tag() {
        let steps = json!({
            "$ref": "#/$defs/StepsView",
            "type": "object",
            "properties": { "kind": { "type": "string", "const": "steps" } },
            "required": ["kind"],
        });
        assert_eq!(
            schema_to_ts(&steps, 0),
            "(StepsView & {\n  kind: \"steps\";\n})"
        );
    }

    #[test]
    fn two_types_with_one_name_are_refused() {
        let route =
            |field: &str| json!({ "$defs": { "Route": { "properties": { field: true } } } });
        let mut defs = BTreeMap::new();
        for _ in 0..2 {
            collect_defs(&route("nodes"), &mut defs).unwrap();
        }
        let refused = collect_defs(&route("places"), &mut defs).unwrap_err();
        assert!(refused.contains("`Route`"), "{refused}");
    }

    #[test]
    fn generated_sdk_is_deterministic_covers_all_methods_error_codes_and_notifications() {
        let doc = methods_document();
        let a = generate_typescript_sdk(&doc).unwrap();
        let b = generate_typescript_sdk(&doc).unwrap();
        assert_eq!(a, b, "TypeScript SDK generation must be deterministic");
        assert!(
            !a.contains(": any") && !a.contains("<any>"),
            "generated TypeScript must never emit `any`"
        );
        assert!(a.contains("export const PROTOCOL_ERROR_CODES = ["));
        assert!(
            a.contains("export type ProtocolErrorCode = (typeof PROTOCOL_ERROR_CODES)[number];")
        );
        for code in ErrorCode::ALL {
            assert!(
                a.contains(&format!("  \"{}\",", code.as_str())),
                "PROTOCOL_ERROR_CODES missing {}",
                code.as_str()
            );
        }
        assert!(a.contains("export const PROTOCOL_METHODS = ["));
        assert!(a.contains("export type MethodName = (typeof PROTOCOL_METHODS)[number];"));
        for method in Method::ALL {
            assert!(
                a.contains(&format!("  \"{}\",", method.name())),
                "PROTOCOL_METHODS missing {}",
                method.name()
            );
        }
        let caps = |name: &str| -> Vec<String> {
            let start = a
                .find(&format!("export const {name} = [\n"))
                .unwrap_or_else(|| panic!("{name} missing"));
            let body = &a[start..];
            let end = body.find("] as const").unwrap();
            body[..end]
                .lines()
                .skip(1)
                .map(|line| {
                    line.trim()
                        .trim_end_matches(',')
                        .trim_matches('"')
                        .to_string()
                })
                .collect()
        };
        let every: Vec<String> = CapKind::ALL.iter().map(ToString::to_string).collect();
        assert_eq!(caps("CAP_KINDS"), every, "a screen offers every cap");
        let run_only: Vec<String> = CapKind::ALL
            .iter()
            .filter(|cap| cap.belongs_to_run())
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            caps("RUN_ONLY_CAP_KINDS"),
            run_only,
            "a node's field is absent only for the caps that are the run's alone"
        );
        assert!(
            a.contains(&format!(
                "export const PREFLIGHT_REFUSAL_RULE = \"{}\";",
                PreflightReport::REFUSAL_RULE
            )),
            "the web recognizes a refused start by the rule the report gives"
        );
        assert!(a.contains("export type ConfigGetResult ="));
        assert!(a.contains("export type SubscriptionEvent ="));
        for kind in [
            "\"run_changed\"",
            "\"run_voice\"",
            "\"decisions_changed\"",
            "\"merge_queue_changed\"",
            "\"initiatives_changed\"",
        ] {
            assert!(a.contains(kind), "SubscriptionEvent missing {kind}");
        }
    }
}
