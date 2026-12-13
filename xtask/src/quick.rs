//! `cargo xtask quick`: diff-aware verification over the affected crate subgraph.
//!
//! Reads the working tree diff against `HEAD`, maps changed paths to workspace
//! crates and their transitive reverse dependents, and runs `cargo nextest`
//! (falling back to `cargo test`), scoped `clippy`, scoped `rustdoc` with
//! `-D warnings`, and `deps --check` only on that subgraph. Heavy hosts
//! (`yunta-desktop`, `yunta-web`) stay out of the run unless directly touched
//! by the diff.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use cargo_metadata::{Metadata, Package, PackageId};

use crate::deps;
use crate::{docs, schema, sdk, smells, tokens, workspace_root, Mode};

/// Heavy host crates excluded from transitive fan-out unless directly edited.
const HEAVY_HOSTS: &[&str] = &["yunta-desktop", "yunta-web"];

/// Runs diff-aware quick verification over affected crates.
pub fn run() -> Result<(), String> {
    let root = workspace_root()?;
    let changed = changed_files(&root)?;
    let meta = deps::load_metadata(&root, None)?;
    let affected = affected_crates(&root, &meta, &changed);

    deps::check()?;
    run_fmt(&root)?;
    schema::run(Mode::Check)?;
    sdk::run(Mode::Check)?;
    tokens::run(Mode::Check)?;

    if affected.is_empty() {
        println!("quick: no workspace crates affected by diff");
    } else {
        println!("quick: testing subgraph [{}]", affected.join(", "));
        run_tests(&root, &affected)?;
        run_clippy(&root, &affected)?;
        run_doc(&root, &affected)?;
    }

    if touches_docs(&changed) {
        docs::check()?;
    }
    if touches_checked_source(&changed) {
        smells::check()?;
    }

    println!("quick: passed");
    Ok(())
}

/// Computes the sorted list of workspace crates to verify for `changed` relative paths.
pub(crate) fn affected_crates(root: &Path, meta: &Metadata, changed: &[String]) -> Vec<String> {
    let ws_ids: BTreeSet<&PackageId> = meta.workspace_members.iter().collect();
    let ws_pkgs: Vec<&Package> = meta
        .packages
        .iter()
        .filter(|pkg| ws_ids.contains(&pkg.id))
        .collect();

    let mut crate_dirs: BTreeMap<String, String> = BTreeMap::new();
    let mut reverse_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let ws_names: BTreeSet<String> = ws_pkgs.iter().map(|p| p.name.to_string()).collect();

    for pkg in &ws_pkgs {
        if let Some(manifest_dir) = pkg.manifest_path.as_std_path().parent() {
            let rel = manifest_dir
                .strip_prefix(root)
                .unwrap_or(manifest_dir)
                .to_string_lossy()
                .replace('\\', "/");
            crate_dirs.insert(pkg.name.to_string(), rel);
        }
        for dep in &pkg.dependencies {
            if ws_names.contains(&dep.name) {
                reverse_deps
                    .entry(dep.name.clone())
                    .or_default()
                    .insert(pkg.name.to_string());
            }
        }
    }

    let mut directly_touched = BTreeSet::new();
    let mut root_config_touched = false;

    for path in changed {
        let norm = path.replace('\\', "/");
        if matches!(
            norm.as_str(),
            "Cargo.toml" | "Cargo.lock" | "clippy.toml" | "rust-toolchain.toml"
        ) {
            root_config_touched = true;
            continue;
        }
        for (name, dir) in &crate_dirs {
            let prefix = format!("{dir}/");
            if norm == *dir || norm.starts_with(&prefix) {
                directly_touched.insert(name.clone());
            }
        }
    }

    let mut selected = BTreeSet::new();
    if root_config_touched || changed.is_empty() {
        for name in &ws_names {
            if !HEAVY_HOSTS.contains(&name.as_str()) {
                selected.insert(name.clone());
            }
        }
    }

    let mut stack: Vec<String> = directly_touched.iter().cloned().collect();
    while let Some(curr) = stack.pop() {
        if !selected.insert(curr.clone()) {
            continue;
        }
        if let Some(dependents) = reverse_deps.get(&curr) {
            for dep in dependents {
                if HEAVY_HOSTS.contains(&dep.as_str()) && !directly_touched.contains(dep) {
                    continue;
                }
                if !selected.contains(dep) {
                    stack.push(dep.clone());
                }
            }
        }
    }

    selected.into_iter().collect()
}

fn changed_files(root: &Path) -> Result<Vec<String>, String> {
    let mut files = BTreeSet::new();
    for args in [
        &["diff", "--name-only", "HEAD"][..],
        &["ls-files", "--others", "--exclude-standard"][..],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .map_err(|error| format!("cannot run git {}: {error}", args.join(" ")))?;
        if output.status.success() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    files.insert(trimmed.to_string());
                }
            }
        }
    }
    Ok(files.into_iter().collect())
}

fn has_nextest() -> bool {
    Command::new("cargo")
        .args(["nextest", "--version"])
        .output()
        .is_ok_and(|out| out.status.success())
}

fn run_fmt(root: &Path) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["fmt", "--all", "--", "--check"]);
    run_checked(&mut cmd, "quick fmt")
}

fn run_tests(root: &Path, crates: &[String]) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root);
    if has_nextest() {
        cmd.args(["nextest", "run"]);
    } else {
        cmd.arg("test");
    }
    for name in crates {
        cmd.arg("-p").arg(name);
    }
    run_checked(&mut cmd, "quick tests")
}

fn run_clippy(root: &Path, crates: &[String]) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root).args(["clippy", "--all-targets"]);
    for name in crates {
        cmd.arg("-p").arg(name);
    }
    cmd.args(["--", "-D", "warnings"]);
    run_checked(&mut cmd, "quick clippy")
}

fn run_doc(root: &Path, crates: &[String]) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .env("RUSTDOCFLAGS", "-D warnings")
        .args(["doc", "--no-deps", "--document-private-items"]);
    for name in crates {
        cmd.arg("-p").arg(name);
    }
    run_checked(&mut cmd, "quick rustdoc")
}

fn touches_docs(changed: &[String]) -> bool {
    changed.iter().any(|path| {
        path == "AGENTS.md"
            || path == "README.md"
            || path == "SECURITY.md"
            || path == "CONTRIBUTING.md"
            || path.starts_with(".agents/")
            || path.starts_with("docs/")
    })
}

fn touches_checked_source(changed: &[String]) -> bool {
    changed.iter().any(|path| {
        path.ends_with(".rs")
            || path.ends_with(".md")
            || path.ends_with(".yml")
            || path.ends_with(".yaml")
    })
}

fn run_checked(cmd: &mut Command, label: &str) -> Result<(), String> {
    let status = cmd
        .status()
        .map_err(|error| format!("cannot run {label}: {error}"))?;
    if !status.success() {
        return Err(format!("{label} failed with status {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::{dep_json, metadata_from_packages, pkg_json};
    use serde_json::json;

    #[test]
    fn reverse_dependents_include_light_crates_and_skip_untouched_heavy_hosts() {
        let meta = metadata_from_packages(
            vec![
                pkg_json("yunta-domain", "crates/domain", vec![], json!({})),
                pkg_json(
                    "yunta-ui",
                    "crates/ui",
                    vec![dep_json("yunta-domain", false, None)],
                    json!({}),
                ),
                pkg_json(
                    "yunta-desktop",
                    "crates/desktop",
                    vec![dep_json("yunta-ui", false, None)],
                    json!({}),
                ),
                pkg_json("xtask", "xtask", vec![], json!({})),
            ],
            None,
        );
        let affected = affected_crates(
            Path::new("/repo"),
            &meta,
            &["crates/domain/src/lib.rs".to_string()],
        );
        assert_eq!(affected, vec!["yunta-domain", "yunta-ui"]);

        let direct_desktop = affected_crates(
            Path::new("/repo"),
            &meta,
            &["crates/desktop/src/main.rs".to_string()],
        );
        assert_eq!(direct_desktop, vec!["yunta-desktop"]);
    }
}
