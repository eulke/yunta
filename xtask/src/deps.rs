//! `cargo xtask deps --check`: workspace dependency boundary rules.
//!
//! Enforces the architectural crate boundaries against `cargo metadata`:
//!
//! 1. Core and worker crates never depend on Surco or presentation crates;
//!    `yunta-worker` never depends on `yunta-store`, `yunta-forge`, or `yunta-engine`.
//! 2. Presentation crates never depend on execution/core runtime crates (`exec`,
//!    `engine`, `store`, `providers`, `sandbox`, `workspace`, `forge`), except `yunta`
//!    (composition root) and `yunta-bridge-github` (uses `yunta-forge` HTTP client).
//! 3. `yunta-domain` never depends on async or I/O crates (`tokio`, `rusqlite`, `rustix`,
//!    `reqwest`, `axum`, `sqlx`).
//! 4. `yunta-client` depends only on `yunta-protocol` unconditionally; every transport
//!    dependency must be optional and owned by a transport feature (`socket`, `https`,
//!    `browser`).
//! 5. Process-spawning ownership is enforced by the `command_new_outside_owner` smell.
//! 6. Browser-capable crates (`domain`, `protocol`, `render`, `client`, `ui`, `web`)
//!    forbid native-only dependencies (`rusqlite`, `rustix`, `nix`, `libproc`).
//! 7. `yunta` (the CLI binary) pulls `yunta-server` only under `cfg(unix)`; its Windows
//!    dependency graph never includes `exec`, `engine`, `store`, `sandbox`, `providers`,
//!    or `workspace`.
//! 8. Surco owns drawing: no Yunta crate depends directly on `unicode-width`, `ratatui`,
//!    `crossterm`, `gpui`, or `wasm-bindgen-futures`. Browser bindings (`wasm-bindgen`,
//!    `web-sys`, `js-sys`) are permitted only in `yunta-client` and `yunta-web`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use serde::Deserialize;

use crate::workspace_root;

const CORE_CRATES: &[&str] = &[
    "yunta-domain",
    "yunta-contract",
    "yunta-store",
    "yunta-sandbox",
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
    "yunta-ui",
    "yunta-tui",
    "yunta-web",
    "yunta-desktop",
    "yunta-mcp",
    "yunta-bridge-github",
    "yunta-bridge-jira",
    "yunta-bridge-slack",
    "yunta",
];

const RUNTIME_CORE_FORBIDDEN_IN_UI: &[&str] = &[
    "yunta-exec",
    "yunta-engine",
    "yunta-store",
    "yunta-providers",
    "yunta-sandbox",
    "yunta-workspace",
    "yunta-forge",
];

const DOMAIN_FORBIDDEN_DEPS: &[&str] = &[
    "tokio", "rusqlite", "rustix", "reqwest", "axum", "sqlx", "nix", "libproc", "sysinfo",
];

const WASM_CRATES: &[&str] = &[
    "yunta-domain",
    "yunta-protocol",
    "yunta-render",
    "yunta-client",
    "yunta-ui",
    "yunta-web",
];

const NATIVE_ONLY_DEPS: &[&str] = &["rusqlite", "rustix", "nix", "libproc", "sysinfo"];

const DRAWING_FORBIDDEN_DEPS: &[&str] = &[
    "unicode-width",
    "ratatui",
    "crossterm",
    "gpui",
    "wasm-bindgen-futures",
];

const BROWSER_BINDING_DEPS: &[&str] = &["wasm-bindgen", "web-sys", "js-sys"];

const WINDOWS_FORBIDDEN_ENGINE_CRATES: &[&str] = &[
    "yunta-exec",
    "yunta-engine",
    "yunta-store",
    "yunta-sandbox",
    "yunta-providers",
    "yunta-workspace",
    "yunta-server",
    "yunta-worker",
];

#[derive(Debug, Deserialize)]
pub(crate) struct Metadata {
    pub(crate) packages: Vec<Package>,
    pub(crate) workspace_members: Vec<String>,
    pub(crate) resolve: Option<Resolve>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Package {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) manifest_path: String,
    pub(crate) dependencies: Vec<Dep>,
    #[serde(default)]
    pub(crate) features: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Dep {
    pub(crate) name: String,
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) optional: bool,
    pub(crate) target: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Resolve {
    pub(crate) nodes: Vec<ResolveNode>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResolveNode {
    pub(crate) id: String,
    pub(crate) deps: Vec<ResolveDep>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResolveDep {
    pub(crate) pkg: String,
}

/// Runs `cargo metadata` at `root`, optionally resolving for a specific target triple.
pub(crate) fn load_metadata(root: &Path, target: Option<&str>) -> Result<Metadata, String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .arg("metadata")
        .arg("--format-version")
        .arg("1");
    if let Some(triple) = target {
        cmd.arg("--filter-platform").arg(triple);
    } else {
        cmd.arg("--no-deps");
    }
    let output = cmd
        .output()
        .map_err(|error| format!("cannot run `cargo metadata`: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "`cargo metadata` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("cannot parse `cargo metadata` output: {error}"))
}

/// Entry point for `cargo xtask deps --check`.
pub fn check() -> Result<(), String> {
    let root = workspace_root()?;
    let meta = load_metadata(&root, None)?;
    let mut violations = check_metadata(&meta);

    // Rule 7: if the CLI crate exists, resolve its Windows dependency graph as well.
    let has_cli = meta.packages.iter().any(|pkg| pkg.name == "yunta");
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
    let ws_ids: BTreeSet<&str> = meta.workspace_members.iter().map(String::as_str).collect();
    let mut violations = Vec::new();

    for pkg in &meta.packages {
        if !ws_ids.contains(pkg.id.as_str()) {
            continue;
        }
        let normal_deps: Vec<&Dep> = pkg
            .dependencies
            .iter()
            .filter(|dep| dep.kind.is_none())
            .collect();

        // Rule 1: core and worker isolation.
        if CORE_CRATES.contains(&pkg.name.as_str()) {
            for dep in &normal_deps {
                if dep.name.starts_with("surco-")
                    || PRESENTATION_CRATES.contains(&dep.name.as_str())
                {
                    violations.push(format!(
                        "[rule 1] `{}` depends on `{}`: core and worker crates never depend on Surco or presentation crates",
                        pkg.name, dep.name
                    ));
                }
            }
        }
        if pkg.name == "yunta-worker" {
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
        if PRESENTATION_CRATES.contains(&pkg.name.as_str()) && pkg.name != "yunta" {
            for dep in &normal_deps {
                let allowed_forge = pkg.name == "yunta-bridge-github" && dep.name == "yunta-forge";
                if !allowed_forge && RUNTIME_CORE_FORBIDDEN_IN_UI.contains(&dep.name.as_str()) {
                    violations.push(format!(
                        "[rule 2] `{}` depends on `{}`: presentation crates access runs through `yunta-client` and `yunta-protocol`",
                        pkg.name, dep.name
                    ));
                }
            }
        }

        // Rule 3: `yunta-domain` stays pure (no async runtime or I/O).
        if pkg.name == "yunta-domain" {
            for dep in &normal_deps {
                if DOMAIN_FORBIDDEN_DEPS.contains(&dep.name.as_str()) {
                    violations.push(format!(
                        "[rule 3] `yunta-domain` depends on `{}`: domain types, fold, and scheduler must stay pure without async or I/O crates",
                        dep.name
                    ));
                }
            }
        }

        // Rule 4: `yunta-client` transport dependencies must be optional and feature-gated.
        if pkg.name == "yunta-client" {
            let feature_owned = client_feature_owned_deps(&pkg.features);
            for dep in &normal_deps {
                if dep.name == "yunta-protocol" {
                    continue;
                }
                if !dep.optional || !feature_owned.contains(&dep.name) {
                    violations.push(format!(
                        "[rule 4] `yunta-client` depends on `{}` without a transport feature (`socket`, `https`, `browser`): keep the client core transport-free",
                        dep.name
                    ));
                }
            }
        }

        // Rule 6: browser-capable crates never pull native-only crates unconditionally.
        if WASM_CRATES.contains(&pkg.name.as_str()) {
            for dep in &normal_deps {
                let unix_only = dep
                    .target
                    .as_deref()
                    .is_some_and(|t| t.contains("unix") && !t.contains("wasm"));
                if !unix_only && !dep.optional && NATIVE_ONLY_DEPS.contains(&dep.name.as_str()) {
                    violations.push(format!(
                        "[rule 6] `{}` depends on native-only `{}`: browser-capable crates must compile cleanly for `wasm32-unknown-unknown`",
                        pkg.name, dep.name
                    ));
                }
            }
        }

        // Rule 7 (manifest check): `yunta` must gate `yunta-server` behind `cfg(unix)`.
        if pkg.name == "yunta" {
            for dep in &normal_deps {
                if dep.name == "yunta-server"
                    && !dep.target.as_deref().is_some_and(|t| t.contains("unix"))
                {
                    violations.push(
                        "[rule 7] `yunta` depends on `yunta-server` outside `cfg(unix)`: Windows ships only clients"
                            .to_string(),
                    );
                }
            }
        }

        // Rule 8: Surco owns drawing and terminal/window/browser runtime bindings.
        if pkg.name != "xtask" && pkg.name != "yunta-testkit" {
            for dep in &normal_deps {
                if DRAWING_FORBIDDEN_DEPS.contains(&dep.name.as_str()) {
                    violations.push(format!(
                        "[rule 8] `{}` depends on `{}`: Surco owns drawing, terminal, window, and browser async bindings",
                        pkg.name, dep.name
                    ));
                }
                if BROWSER_BINDING_DEPS.contains(&dep.name.as_str())
                    && pkg.name != "yunta-client"
                    && pkg.name != "yunta-web"
                {
                    violations.push(format!(
                        "[rule 8] `{}` depends on `{}`: browser bindings are permitted only in `yunta-client` and `yunta-web`",
                        pkg.name, dep.name
                    ));
                }
            }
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
    let id_to_name: BTreeMap<&str, &str> = meta
        .packages
        .iter()
        .map(|p| (p.id.as_str(), p.name.as_str()))
        .collect();
    let Some(cli_pkg) = meta.packages.iter().find(|p| p.name == "yunta") else {
        return Vec::new();
    };
    let node_map: BTreeMap<&str, &ResolveNode> =
        resolve.nodes.iter().map(|n| (n.id.as_str(), n)).collect();

    let mut visited = BTreeSet::new();
    let mut stack = vec![cli_pkg.id.as_str()];
    let mut violations = Vec::new();
    while let Some(curr) = stack.pop() {
        if !visited.insert(curr) {
            continue;
        }
        if let Some(&name) = id_to_name.get(curr) {
            if WINDOWS_FORBIDDEN_ENGINE_CRATES.contains(&name) {
                violations.push(format!(
                    "[rule 7] Windows dependency graph of `yunta` includes `{name}`: gate daemon/engine dependencies under `cfg(unix)`"
                ));
            }
        }
        if let Some(node) = node_map.get(curr) {
            for dep in &node.deps {
                stack.push(dep.pkg.as_str());
            }
        }
    }
    violations
}

fn client_feature_owned_deps(features: &BTreeMap<String, Vec<String>>) -> BTreeSet<String> {
    let mut owned = BTreeSet::new();
    for transport in ["socket", "https", "browser"] {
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
mod tests {
    use super::*;

    fn dep(name: &str) -> Dep {
        Dep {
            name: name.to_string(),
            kind: None,
            optional: false,
            target: None,
        }
    }

    fn pkg(name: &str, deps: Vec<Dep>) -> Package {
        Package {
            id: format!("path+file:///repo/{name}#{name}@0.1.0"),
            name: name.to_string(),
            manifest_path: format!("/repo/{name}/Cargo.toml"),
            dependencies: deps,
            features: BTreeMap::new(),
        }
    }

    fn meta_with(packages: Vec<Package>) -> Metadata {
        let workspace_members = packages.iter().map(|p| p.id.clone()).collect();
        Metadata {
            packages,
            workspace_members,
            resolve: None,
        }
    }

    #[test]
    fn planted_rule_1_core_depending_on_surco_or_worker_on_store_fails() {
        let m = meta_with(vec![
            pkg("yunta-engine", vec![dep("surco-core")]),
            pkg("yunta-worker", vec![dep("yunta-store")]),
        ]);
        let v = check_metadata(&m);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 1]") && s.contains("surco-core")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 1]") && s.contains("yunta-store")));
    }

    #[test]
    fn planted_rule_2_ui_depending_on_engine_fails_while_github_bridge_forge_passes() {
        let m = meta_with(vec![
            pkg("yunta-ui", vec![dep("yunta-engine")]),
            pkg("yunta-bridge-github", vec![dep("yunta-forge")]),
        ]);
        let v = check_metadata(&m);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 2]") && v[0].contains("yunta-engine"));
    }

    #[test]
    fn planted_rule_3_domain_depending_on_tokio_fails() {
        let m = meta_with(vec![pkg("yunta-domain", vec![dep("tokio")])]);
        let v = check_metadata(&m);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 3]") && v[0].contains("tokio"));
    }

    #[test]
    fn planted_rule_4_client_unfeature_gated_dep_fails_and_feature_gated_passes() {
        let mut client_ok = pkg(
            "yunta-client",
            vec![
                dep("yunta-protocol"),
                Dep {
                    name: "reqwest".to_string(),
                    kind: None,
                    optional: true,
                    target: None,
                },
            ],
        );
        client_ok
            .features
            .insert("https".to_string(), vec!["dep:reqwest".to_string()]);
        assert!(check_metadata(&meta_with(vec![client_ok])).is_empty());

        let client_bad = pkg("yunta-client", vec![dep("yunta-protocol"), dep("reqwest")]);
        let v = check_metadata(&meta_with(vec![client_bad]));
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 4]") && v[0].contains("reqwest"));
    }

    #[test]
    fn planted_rule_6_wasm_crate_depending_on_rusqlite_fails() {
        let m = meta_with(vec![pkg("yunta-render", vec![dep("rusqlite")])]);
        let v = check_metadata(&m);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 6]") && v[0].contains("rusqlite"));
    }

    #[test]
    fn planted_rule_7_cli_server_without_unix_cfg_and_windows_graph_fails() {
        let cli_bad = pkg("yunta", vec![dep("yunta-server")]);
        let v = check_metadata(&meta_with(vec![cli_bad]));
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("[rule 7]"));

        let mut win_meta = meta_with(vec![pkg("yunta", vec![]), pkg("yunta-engine", vec![])]);
        let cli_id = win_meta.packages[0].id.clone();
        let eng_id = win_meta.packages[1].id.clone();
        win_meta.resolve = Some(Resolve {
            nodes: vec![
                ResolveNode {
                    id: cli_id,
                    deps: vec![ResolveDep {
                        pkg: eng_id.clone(),
                    }],
                },
                ResolveNode {
                    id: eng_id,
                    deps: vec![],
                },
            ],
        });
        let wv = check_windows_cli_graph(&win_meta);
        assert_eq!(wv.len(), 1, "{wv:?}");
        assert!(wv[0].contains("[rule 7]") && wv[0].contains("yunta-engine"));
    }

    #[test]
    fn planted_rule_8_drawing_or_browser_bindings_outside_allowed_crates_fail() {
        let m = meta_with(vec![
            pkg("yunta-tui", vec![dep("ratatui")]),
            pkg("yunta-render", vec![dep("wasm-bindgen")]),
            pkg("yunta-web", vec![dep("wasm-bindgen")]),
        ]);
        let v = check_metadata(&m);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("ratatui")));
        assert!(v
            .iter()
            .any(|s| s.contains("[rule 8]") && s.contains("wasm-bindgen")));
    }
}
