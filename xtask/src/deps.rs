//! `cargo xtask deps --check`: workspace dependency boundary rules.
//!
//! Enforces the architectural crate boundaries against `cargo metadata`:
//!
//! 1. Core and worker crates never depend on Surco or presentation crates;
//!    `yunta-worker` never depends on `yunta-store`, `yunta-forge`, or `yunta-engine`.
//! 2. Presentation crates never depend on execution/core runtime crates (`exec`,
//!    `engine`, `store`, `providers`, `sandbox`, `environments`, `workspace`, `forge`), except `yunta`
//!    (composition root).
//! 3. The domain, forge port and provider catalog never depend on async or I/O crates (`tokio`, `rusqlite`, `rustix`,
//!    `reqwest`, `axum`, `sqlx`).
//! 4. `yunta-client` depends only on `yunta-protocol` unconditionally; every transport
//!    dependency must be optional and owned by a transport feature (`socket`, `https`).
//! 5. Process-spawning ownership is enforced by the `command_new_outside_owner` smell.
//! 6. Browser-capable crates (`provider-catalog`, `domain`, `domain-wasm`, `protocol`, `render`, `client`)
//!    forbid unconditional native-only dependencies (`rusqlite`, `rustix`, `nix`, `libproc`,
//!    `sysinfo`; optional or `cfg(unix)`-gated transport deps remain exempt).
//! 7. `yunta` (the CLI binary) pulls `yunta-server` only under `cfg(unix)`; its Windows
//!    dependency graph never includes `exec`, `engine`, `store`, `sandbox`, `environments`,
//!    `providers`, or `workspace`.
//! 8. Native surface runtime bindings stay strictly inside their owning crates:
//!    `gpui`, `gpui_platform`, `portable-pty`, `vt100`, `tray-icon`, and `tree-sitter*`
//!    are permitted only in `yunta-desktop`; browser bindings (`wasm-bindgen`,
//!    `wasm-bindgen-futures`, `web-sys`, `js-sys`) are permitted only in `yunta-domain-wasm`;
//!    `ratatui` (strictly without default features or `crossterm`) and `unicode-width` are
//!    permitted only in `yunta-tui`; `crossterm` is forbidden across all workspace crates;
//!    `yunta-tui` and `yunta-desktop` never depend on each other or on `yunta-domain-wasm`.
//! 9. A bridge, `yunta-bridge-<name>`, is a program of its own. No crate depends on one, and only
//!    bridges depend on the toolkit, `yunta-bridge`, tests included. Only the Unix daemon and
//!    the matching bridge can use a connector. Its only links to Yunta are the forge port,
//!    domain types and the blocking helper.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use cargo_metadata::{Dependency, DependencyKind, Metadata, MetadataCommand, Node, PackageId};

use crate::workspace_root;

const CORE_CRATES: &[&str] = &[
    "yunta-blocking",
    "yunta-provider-catalog",
    "yunta-domain",
    "yunta-contract",
    "yunta-store",
    "yunta-sandbox",
    "yunta-environments",
    "yunta-providers",
    "yunta-workspace",
    "yunta-forge",
    "yunta-exec",
    "yunta-engine",
    "yunta-protocol",
    "yunta-server",
    "yunta-client",
    "yunta-worker",
];

const PRESENTATION_CRATES: &[&str] = &[
    "yunta-render",
    "yunta-tui",
    "yunta-desktop",
    "yunta-mcp",
    BRIDGE_TOOLKIT,
    "yunta",
];

/// What every bridge is written with.
const BRIDGE_TOOLKIT: &str = "yunta-bridge";

/// How the name of every bridge starts.
const BRIDGES: &str = "yunta-bridge-";

/// A provider implementation shared by a bridge and the daemon.
const CONNECTORS: &str = "yunta-connector-";

const RUNTIME_CORE_FORBIDDEN_IN_UI: &[&str] = &[
    "yunta-exec",
    "yunta-engine",
    "yunta-store",
    "yunta-providers",
    "yunta-sandbox",
    "yunta-environments",
    "yunta-workspace",
    "yunta-forge",
];

const DOMAIN_FORBIDDEN_DEPS: &[&str] = &[
    "tokio", "rusqlite", "rustix", "reqwest", "axum", "sqlx", "nix", "libproc", "sysinfo",
];

const WASM_CRATES: &[&str] = &[
    "yunta-provider-catalog",
    "yunta-domain",
    "yunta-domain-wasm",
    "yunta-protocol",
    "yunta-render",
    "yunta-client",
];

const NATIVE_ONLY_DEPS: &[&str] = &["rusqlite", "rustix", "nix", "libproc", "sysinfo"];

const TUI_ONLY_DEPS: &[&str] = &["ratatui", "unicode-width"];

const FORBIDDEN_TERMINAL_DEPS: &[&str] = &["crossterm"];

const DESKTOP_ONLY_DEPS: &[&str] = &[
    "gpui",
    "gpui_platform",
    "portable-pty",
    "vt100",
    "tray-icon",
];

const BROWSER_BINDING_DEPS: &[&str] =
    &["wasm-bindgen", "wasm-bindgen-futures", "web-sys", "js-sys"];

fn is_desktop_only_dep(name: &str) -> bool {
    DESKTOP_ONLY_DEPS.contains(&name) || name == "tree-sitter" || name.starts_with("tree-sitter-")
}

const WINDOWS_FORBIDDEN_ENGINE_CRATES: &[&str] = &[
    "yunta-exec",
    "yunta-engine",
    "yunta-store",
    "yunta-sandbox",
    "yunta-environments",
    "yunta-providers",
    "yunta-workspace",
    "yunta-server",
    "yunta-worker",
];

/// Runs `cargo metadata` via `cargo_metadata::MetadataCommand`, optionally
/// resolving for a specific target triple.
pub(crate) fn load_metadata(root: &Path, target: Option<&str>) -> Result<Metadata, String> {
    let mut cmd = MetadataCommand::new();
    cmd.current_dir(root);
    if let Some(triple) = target {
        cmd.other_options(["--filter-platform".to_string(), triple.to_string()]);
    } else {
        cmd.no_deps();
    }
    cmd.exec()
        .map_err(|error| format!("cannot run `cargo metadata`: {error}"))
}

/// Entry point for `cargo xtask deps --check`.
pub fn check() -> Result<(), String> {
    let root = workspace_root()?;
    let meta = load_metadata(&root, None)?;
    let mut violations = check_metadata(&meta);

    // Rule 7: if the CLI crate exists, resolve its Windows dependency graph as well.
    let has_cli = meta.packages.iter().any(|pkg| pkg.name.as_str() == "yunta");
    if has_cli {
        let win_meta = load_metadata(&root, Some("x86_64-pc-windows-msvc"))?;
        violations.extend(check_windows_cli_graph(&win_meta));
    }

    // Rule 2 & 8: check the excluded desktop sub-workspace whenever `crates/desktop` exists.
    let desktop_dir = root.join("crates/desktop");
    if desktop_dir.join("Cargo.toml").is_file() {
        let desktop_meta = load_metadata(&desktop_dir, None)?;
        violations.extend(check_metadata(&desktop_meta));
    }

    if !violations.is_empty() {
        return Err(format!(
            "dependency rules failed:\n{}",
            violations
                .iter()
                .map(|v| format!("  {v}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    println!("deps: all dependency boundary rules hold");
    Ok(())
}

/// Evaluates all static manifest dependency rules (1-4, 6-8) against `meta`.
pub(crate) fn check_metadata(meta: &Metadata) -> Vec<String> {
    let ws_ids: BTreeSet<&PackageId> = meta.workspace_members.iter().collect();
    let mut violations = Vec::new();

    for pkg in &meta.packages {
        if !ws_ids.contains(&pkg.id) {
            continue;
        }
        let pkg_name = pkg.name.as_str();
        let normal_deps: Vec<&Dependency> = pkg
            .dependencies
            .iter()
            .filter(|dep| dep.kind == DependencyKind::Normal)
            .collect();

        // Rule 1: core and worker isolation.
        if CORE_CRATES.contains(&pkg_name) || pkg_name.starts_with(CONNECTORS) {
            for dep in &normal_deps {
                if dep.name.starts_with("surco-")
                    || PRESENTATION_CRATES.contains(&dep.name.as_str())
                {
                    violations.push(format!(
                        "[rule 1] `{pkg_name}` depends on `{}`: core and worker crates never depend on Surco or presentation crates",
                        dep.name
                    ));
                }
            }
        }
        if pkg_name == "yunta-worker" {
            for dep in &normal_deps {
                if matches!(
                    dep.name.as_str(),
                    "yunta-store" | "yunta-forge" | "yunta-engine"
                ) {
                    violations.push(format!(
                        "[rule 1] `yunta-worker` depends on `{}`: workers execute confined steps via `yunta-exec` without store, forge, or engine access",
                        dep.name
                    ));
                }
            }
        }

        // Rule 2: presentation crates talk only through the protocol/client.
        if PRESENTATION_CRATES.contains(&pkg_name) && pkg_name != "yunta" {
            for dep in &normal_deps {
                if RUNTIME_CORE_FORBIDDEN_IN_UI.contains(&dep.name.as_str()) {
                    violations.push(format!(
                        "[rule 2] `{pkg_name}` depends on `{}`: presentation crates access runs through `yunta-client` and `yunta-protocol`",
                        dep.name
                    ));
                }
            }
        }

        // Rule 3: Configuration and workflow checks stay free of async runtime and I/O.
        if matches!(
            pkg_name,
            "yunta-domain" | "yunta-provider-catalog" | "yunta-forge"
        ) {
            for dep in &normal_deps {
                if DOMAIN_FORBIDDEN_DEPS.contains(&dep.name.as_str()) {
                    violations.push(format!(
                        "[rule 3] `{pkg_name}` depends on `{}`: keep async and I/O dependencies in runtime adapters",
                        dep.name
                    ));
                }
            }
        }

        // Rule 4: `yunta-client` transport dependencies must be optional and feature-gated.
        if pkg_name == "yunta-client" {
            let feature_owned = client_feature_owned_deps(&pkg.features);
            for dep in &normal_deps {
                if dep.name == "yunta-protocol" {
                    continue;
                }
                if !dep.optional || !feature_owned.contains(&dep.name) {
                    violations.push(format!(
                        "[rule 4] `yunta-client` depends on `{}` without a transport feature (`socket`, `https`): keep the client core transport-free",
                        dep.name
                    ));
                }
            }
        }

        // Rule 6: browser-capable crates never pull native-only crates unconditionally.
        if WASM_CRATES.contains(&pkg_name) {
            for dep in &normal_deps {
                let unix_only = dep.target.as_ref().is_some_and(|t| {
                    let s = t.to_string();
                    s.contains("unix") && !s.contains("wasm")
                });
                if !unix_only && !dep.optional && NATIVE_ONLY_DEPS.contains(&dep.name.as_str()) {
                    violations.push(format!(
                        "[rule 6] `{pkg_name}` depends on native-only `{}`: browser-capable crates must compile cleanly for `wasm32-unknown-unknown`",
                        dep.name
                    ));
                }
            }
        }

        // Rule 7 (manifest check): `yunta` must gate `yunta-server` behind `cfg(unix)`.
        if pkg_name == "yunta" {
            for dep in &normal_deps {
                if dep.name == "yunta-server"
                    && !dep
                        .target
                        .as_ref()
                        .is_some_and(|t| t.to_string().contains("unix"))
                {
                    violations.push(
                        "[rule 7] `yunta` depends on `yunta-server` outside `cfg(unix)`: Windows ships only clients"
                            .to_string(),
                    );
                }
            }
        }

        // Rule 8: runtime drawing, TUI, desktop-native, and browser bindings stay in their owners.
        if pkg_name != "xtask" && pkg_name != "yunta-testkit" {
            for dep in &normal_deps {
                if FORBIDDEN_TERMINAL_DEPS.contains(&dep.name.as_str()) {
                    violations.push(format!(
                        "[rule 8] `{pkg_name}` depends on `{}`: `surco-tty` is the sole terminal device owner",
                        dep.name
                    ));
                }
                if TUI_ONLY_DEPS.contains(&dep.name.as_str()) {
                    if pkg_name != "yunta-tui" {
                        violations.push(format!(
                            "[rule 8] `{pkg_name}` depends on `{}`: native TUI drawing dependencies are permitted only in `yunta-tui`",
                            dep.name
                        ));
                    } else if dep.name == "ratatui"
                        && (dep.uses_default_features
                            || dep.features.iter().any(|f| f.starts_with("crossterm")))
                    {
                        violations.push(
                            "[rule 8] `yunta-tui` must depend on `ratatui` with `default-features = false` and without `crossterm` features"
                                .to_string(),
                        );
                    }
                }
                if pkg_name == "yunta-tui"
                    && matches!(dep.name.as_str(), "yunta-desktop" | "yunta-domain-wasm")
                {
                    violations.push(format!(
                        "[rule 8] `yunta-tui` depends on `{}`: TUI stays decoupled from desktop and browser bindings",
                        dep.name
                    ));
                }
                if pkg_name == "yunta-desktop"
                    && matches!(
                        dep.name.as_str(),
                        "yunta-tui" | "yunta-domain-wasm" | "ratatui" | "surco-tty"
                    )
                {
                    violations.push(format!(
                        "[rule 8] `yunta-desktop` depends on `{}`: desktop stays decoupled from TUI and browser bindings",
                        dep.name
                    ));
                }
                if is_desktop_only_dep(dep.name.as_str()) && pkg_name != "yunta-desktop" {
                    violations.push(format!(
                        "[rule 8] `{pkg_name}` depends on `{}`: native GPUI desktop dependencies are permitted only in `yunta-desktop`",
                        dep.name
                    ));
                }
                if BROWSER_BINDING_DEPS.contains(&dep.name.as_str())
                    && pkg_name != "yunta-domain-wasm"
                {
                    violations.push(format!(
                        "[rule 8] `{pkg_name}` depends on `{}`: browser bindings are permitted only in `yunta-domain-wasm`",
                        dep.name
                    ));
                }
            }
        }

        // Rule 9: a bridge is a separate program. Only the daemon shares its connector.
        let bridge = pkg_name.strip_prefix(BRIDGES);
        for dep in &pkg.dependencies {
            let name = dep.name.as_str();
            let why = if name.starts_with(BRIDGES) || (name == BRIDGE_TOOLKIT && bridge.is_none()) {
                "Yunta knows no bridge. Use the protocol for calls from a bridge."
            } else if let Some(provider) = name.strip_prefix(CONNECTORS) {
                let daemon = pkg_name == "yunta"
                    && dep
                        .target
                        .as_ref()
                        .is_some_and(|t| t.to_string() == "cfg(unix)");
                if daemon || bridge == Some(provider) {
                    continue;
                }
                "only the matching bridge and the Unix daemon can use this connector"
            } else if pkg_name.starts_with(CONNECTORS)
                && name.starts_with("yunta-")
                && !matches!(name, "yunta-blocking" | "yunta-domain" | "yunta-forge")
            {
                "a connector implements the forge port independently of the engine"
            } else if bridge.is_some()
                && dep.kind == DependencyKind::Normal
                && name.starts_with("yunta-")
                && name != BRIDGE_TOOLKIT
                && !(bridge == Some("github") && name == "yunta-forge")
            {
                "a bridge uses its toolkit and its own connector"
            } else {
                continue;
            };
            violations.push(format!("[rule 9] `{pkg_name}` depends on `{name}`: {why}"));
        }
    }

    violations
}

/// Checks a Windows-resolved metadata graph to ensure `yunta` never transitively
/// pulls in Unix-only engine, store, sandbox, or server crates.
pub(crate) fn check_windows_cli_graph(meta: &Metadata) -> Vec<String> {
    let Some(resolve) = &meta.resolve else {
        return Vec::new();
    };
    let id_to_name: BTreeMap<&PackageId, &str> = meta
        .packages
        .iter()
        .map(|p| (&p.id, p.name.as_str()))
        .collect();
    let Some(cli_pkg) = meta.packages.iter().find(|p| p.name.as_str() == "yunta") else {
        return Vec::new();
    };
    let node_map: BTreeMap<&PackageId, &Node> = resolve.nodes.iter().map(|n| (&n.id, n)).collect();

    let mut visited = BTreeSet::new();
    let mut stack = vec![&cli_pkg.id];
    let mut violations = Vec::new();
    while let Some(curr) = stack.pop() {
        if !visited.insert(curr) {
            continue;
        }
        if let Some(&name) = id_to_name.get(curr) {
            if WINDOWS_FORBIDDEN_ENGINE_CRATES.contains(&name) || name.starts_with(CONNECTORS) {
                violations.push(format!(
                    "[rule 7] Windows dependency graph of `yunta` includes `{name}`: gate daemon/engine dependencies under `cfg(unix)`"
                ));
            }
        }
        if let Some(node) = node_map.get(curr) {
            for dep in &node.deps {
                stack.push(&dep.pkg);
            }
        }
    }
    violations
}

fn client_feature_owned_deps(features: &BTreeMap<String, Vec<String>>) -> BTreeSet<String> {
    let mut owned = BTreeSet::new();
    for transport in ["socket", "https"] {
        if let Some(entries) = features.get(transport) {
            for entry in entries {
                let raw = entry.strip_prefix("dep:").unwrap_or(entry);
                let name = raw.split('/').next().unwrap_or(raw);
                owned.insert(name.to_string());
            }
        }
    }
    owned
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod test_support {
    use super::*;
    use serde_json::{json, Value};

    pub(crate) fn dep_json(name: &str, optional: bool, target: Option<&str>) -> Value {
        json!({
            "name": name,
            "source": null,
            "req": "*",
            "kind": null,
            "rename": null,
            "optional": optional,
            "uses_default_features": true,
            "features": [],
            "target": target,
            "registry": null
        })
    }

    pub(crate) fn pkg_json(
        name: &str,
        dir: &str,
        deps: Vec<Value>,
        features: Value,
    ) -> (String, Value) {
        let id = format!("path+file:///repo/{dir}#{name}@0.1.0");
        let val = json!({
            "name": name,
            "version": "0.1.0",
            "id": id,
            "dependencies": deps,
            "targets": [],
            "features": features,
            "manifest_path": format!("/repo/{dir}/Cargo.toml"),
            "edition": "2021"
        });
        (id, val)
    }

    pub(crate) fn metadata_from_packages(
        pkgs: Vec<(String, Value)>,
        resolve: Option<Value>,
    ) -> Metadata {
        let ws_members: Vec<String> = pkgs.iter().map(|(id, _)| id.clone()).collect();
        let packages: Vec<Value> = pkgs.into_iter().map(|(_, val)| val).collect();
        serde_json::from_value(json!({
            "packages": packages,
            "workspace_members": ws_members,
            "resolve": resolve,
            "target_directory": "/repo/target",
            "version": 1,
            "workspace_root": "/repo"
        }))
        .expect("valid synthetic cargo_metadata::Metadata")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::test_support::{dep_json, metadata_from_packages, pkg_json};
    use super::*;
    use serde_json::json;

    fn dep(name: &str) -> serde_json::Value {
        dep_json(name, false, None)
    }

    fn pkg(name: &str, deps: Vec<serde_json::Value>) -> (String, serde_json::Value) {
        pkg_json(name, name, deps, json!({}))
    }

    #[test]
    fn planted_rule_1_core_depending_on_surco_or_worker_on_store_fails() {
        let m = metadata_from_packages(
            vec![
                pkg("yunta-engine", vec![dep("surco-core")]),
                pkg("yunta-worker", vec![dep("yunta-store")]),
                pkg("yunta-connector-any", vec![dep("surco-core")]),
            ],
            None,
        );
        let v = check_metadata(&m);
        assert_eq!(v.len(), 3, "{v:?}");
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 1]") && s.contains("surco-core")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 1]") && s.contains("yunta-store")));
    }

    #[test]
    fn planted_rule_2_tui_depending_on_engine_fails() {
        let m = metadata_from_packages(vec![pkg("yunta-tui", vec![dep("yunta-engine")])], None);
        let v = check_metadata(&m);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 2]") && v[0].contains("yunta-engine"));
    }

    /// No list says which bridges there are, so the rule holds for one that nobody wrote yet.
    #[test]
    fn planted_rule_9_a_bridge_known_to_yunta_or_with_more_than_the_toolkit_fails() {
        let for_tests = |name: &str| {
            let mut dep = dep(name);
            dep["kind"] = json!("dev");
            dep
        };
        let github = ["yunta-bridge", "yunta-forge", "tokio"].map(dep);
        let bridge = vec![dep("yunta-bridge"), for_tests("yunta-testkit")];
        let toolkit = ["yunta-client", "yunta-domain", "yunta-render"].map(dep);
        let sound = vec![
            pkg("yunta-bridge", toolkit.into()),
            pkg("yunta-bridge-github", github.into()),
            pkg("yunta-bridge-pager", bridge),
        ];
        let found = check_metadata(&metadata_from_packages(sound, None));
        assert!(found.is_empty(), "{found:?}");

        for (package, dependency) in [
            ("yunta", dep("yunta-bridge-pager")),
            ("yunta-mcp", dep("yunta-bridge")),
            ("yunta-tui", for_tests("yunta-bridge-pager")),
            ("yunta-bridge", dep("yunta-bridge-pager")),
            ("yunta-bridge-pager", dep("yunta-forge")),
            ("yunta-bridge-pager", dep("yunta-domain")),
        ] {
            let planted = vec![pkg(package, vec![dependency.clone()])];
            let found = check_metadata(&metadata_from_packages(planted, None));
            assert_eq!(found.len(), 1, "{package} with {dependency}: {found:?}");
            assert!(found[0].contains("[rule 9]"), "{found:?}");
        }
    }

    /// A connector serves the Unix daemon and the bridge of the same name.
    #[test]
    fn planted_rule_9_a_connector_cannot_reach_the_engine_in_either_direction() {
        let connector = "yunta-connector-github";
        let sound = vec![
            pkg("yunta", vec![dep_json(connector, false, Some("cfg(unix)"))]),
            pkg("yunta-bridge-github", vec![dep(connector)]),
            pkg(
                connector,
                ["yunta-forge", "yunta-blocking", "yunta-domain", "reqwest"]
                    .map(dep)
                    .into(),
            ),
        ];
        let found = check_metadata(&metadata_from_packages(sound, None));
        assert!(found.is_empty(), "{found:?}");

        for (package, dependency) in [
            ("yunta", dep(connector)),
            ("yunta", dep_json(connector, false, Some("cfg(windows)"))),
            ("yunta-bridge-pager", dep(connector)),
            ("yunta-engine", dep(connector)),
            ("yunta-forge", dep(connector)),
            ("yunta-worker", dep(connector)),
            ("yunta-engine", dep("yunta-connector-other")),
            (connector, dep("yunta-engine")),
            (connector, dep("yunta-store")),
        ] {
            let planted = vec![pkg(package, vec![dependency.clone()])];
            let found = check_metadata(&metadata_from_packages(planted, None));
            assert_eq!(found.len(), 1, "{package} with {dependency}: {found:?}");
            assert!(found[0].contains("[rule 9]"), "{found:?}");
        }
    }

    #[test]
    fn planted_rule_3_io_in_domain_or_forge_port_fails() {
        for (owner, dependency) in [("yunta-domain", "tokio"), ("yunta-forge", "reqwest")] {
            let m = metadata_from_packages(vec![pkg(owner, vec![dep(dependency)])], None);
            let v = check_metadata(&m);
            assert_eq!(v.len(), 1, "{v:?}");
            assert!(v[0].contains("[rule 3]") && v[0].contains(dependency));
        }
    }

    #[test]
    fn planted_rule_4_client_unfeature_gated_dep_fails_and_feature_gated_passes() {
        let client_ok = pkg_json(
            "yunta-client",
            "crates/client",
            vec![dep("yunta-protocol"), dep_json("reqwest", true, None)],
            json!({ "https": ["dep:reqwest"] }),
        );
        assert!(check_metadata(&metadata_from_packages(vec![client_ok], None)).is_empty());

        let client_bad = pkg("yunta-client", vec![dep("yunta-protocol"), dep("reqwest")]);
        let v = check_metadata(&metadata_from_packages(vec![client_bad], None));
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 4]") && v[0].contains("reqwest"));
    }

    #[test]
    fn planted_rule_6_wasm_crate_depending_on_rusqlite_fails() {
        let m = metadata_from_packages(vec![pkg("yunta-render", vec![dep("rusqlite")])], None);
        let v = check_metadata(&m);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 6]") && v[0].contains("rusqlite"));
    }

    #[test]
    fn planted_rule_7_cli_server_without_unix_cfg_and_windows_graph_fails() {
        let cli_bad = pkg("yunta", vec![dep("yunta-server")]);
        let v = check_metadata(&metadata_from_packages(vec![cli_bad], None));
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 7]"));

        let cli = pkg("yunta", vec![]);
        let eng = pkg("yunta-engine", vec![]);
        let cli_id = cli.0.clone();
        let eng_id = eng.0.clone();
        let resolve = json!({
            "nodes": [
                {
                    "id": cli_id,
                    "dependencies": [eng_id],
                    "deps": [{ "name": "yunta_engine", "pkg": eng_id, "dep_kinds": [] }],
                    "features": []
                },
                {
                    "id": eng_id,
                    "dependencies": [],
                    "deps": [],
                    "features": []
                }
            ],
            "root": null
        });
        let win_meta = metadata_from_packages(vec![cli, eng], Some(resolve));
        let wv = check_windows_cli_graph(&win_meta);
        assert_eq!(wv.len(), 1, "{wv:?}");
        assert!(wv[0].contains("[rule 7]") && wv[0].contains("yunta-engine"));
    }

    #[test]
    fn planted_rule_8_drawing_or_browser_bindings_outside_allowed_crates_fail() {
        let ratatui_clean = json!({
            "name": "ratatui",
            "source": null,
            "req": "*",
            "kind": null,
            "rename": null,
            "optional": false,
            "uses_default_features": false,
            "features": ["std", "layout-cache"],
            "target": null,
            "registry": null
        });
        let ratatui_crossterm = json!({
            "name": "ratatui",
            "source": null,
            "req": "*",
            "kind": null,
            "rename": null,
            "optional": false,
            "uses_default_features": false,
            "features": ["crossterm"],
            "target": null,
            "registry": null
        });
        let m = metadata_from_packages(
            vec![
                pkg(
                    "yunta-tui",
                    vec![
                        ratatui_clean,
                        ratatui_crossterm,
                        dep("unicode-width"),
                        dep("crossterm"),
                        dep("gpui"),
                        dep("yunta-desktop"),
                        dep("yunta-domain-wasm"),
                    ],
                ),
                pkg(
                    "yunta-render",
                    vec![
                        dep("ratatui"),
                        dep("unicode-width"),
                        dep("wasm-bindgen"),
                        dep("wasm-bindgen-futures"),
                        dep("tree-sitter-rust"),
                    ],
                ),
                pkg(
                    "yunta-engine",
                    vec![dep("portable-pty"), dep("vt100"), dep("tray-icon")],
                ),
                pkg("yunta-domain-wasm", vec![dep("wasm-bindgen")]),
                pkg(
                    "yunta-desktop",
                    vec![
                        dep("gpui"),
                        dep("gpui_platform"),
                        dep("portable-pty"),
                        dep("vt100"),
                        dep("tray-icon"),
                        dep("tree-sitter"),
                        dep("tree-sitter-rust"),
                        dep("surco-tty"),
                        dep("yunta-domain-wasm"),
                    ],
                ),
            ],
            None,
        );
        let v = check_metadata(&m);
        assert_eq!(v.len(), 15, "{v:?}");
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("crossterm")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("default-features = false")));
        assert!(v.iter().any(|s| s.contains("[rule 8]")
            && s.contains("yunta-desktop")
            && s.contains("yunta-domain-wasm")));
        assert!(v.iter().any(|s| s.contains("[rule 8]")
            && s.contains("yunta-tui")
            && s.contains("yunta-desktop")));
        assert!(v.iter().any(|s| s.contains("[rule 8]")
            && s.contains("yunta-tui")
            && s.contains("yunta-domain-wasm")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("surco-tty")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("gpui")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("wasm-bindgen-futures")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("tree-sitter-rust")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("portable-pty")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("vt100")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("tray-icon")));
    }
}
