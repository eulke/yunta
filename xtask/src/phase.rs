//! `cargo xtask phase <stage>`: stage-scoped verification suites without wiping build caches.
//!
//! Each stage runs the exact unit checks and repository invariants for that layer
//! using the existing warm build directory and shared compiler cache.

use std::process::Command;

use crate::{deps, docs, packs, schema, smells, workspace_root};

/// Available verification stages.
const STAGES: &[&str] = &[
    "base",
    "domain",
    "sandbox",
    "engine",
    "tui",
    "server",
    "organizations",
    "web",
    "knowledge",
    "ingestion",
    "factory",
    "environments",
    "cluster",
    "desktop",
    "all",
];

/// Runs the requested verification stage without cleaning `target/`.
pub fn run(stage: &str) -> Result<(), String> {
    if !STAGES.contains(&stage) {
        return Err(format!(
            "unknown stage `{stage}`; available stages: {}",
            STAGES.join(", ")
        ));
    }

    let root = workspace_root()?;
    run_cargo(&root, &["fmt", "--all", "--", "--check"], "fmt")?;
    deps::check()?;
    smells::check()?;
    docs::check()?;
    schema::run(crate::Mode::Check)?;

    run_cargo(
        &root,
        &[
            "clippy",
            "--all-targets",
            "--locked",
            "--",
            "-D",
            "warnings",
        ],
        "clippy",
    )?;
    run_cargo(
        &root,
        &[
            "build",
            "--bin",
            "yunta",
            "--bin",
            "yunta-worker",
            "--locked",
        ],
        "build yunta and yunta-worker",
    )?;
    run_tests(&root)?;

    if matches!(
        stage,
        "engine"
            | "tui"
            | "server"
            | "organizations"
            | "web"
            | "knowledge"
            | "ingestion"
            | "factory"
            | "environments"
            | "cluster"
            | "desktop"
            | "all"
    ) {
        packs::run()?;
    }

    if matches!(
        stage,
        "domain"
            | "sandbox"
            | "engine"
            | "tui"
            | "server"
            | "organizations"
            | "web"
            | "knowledge"
            | "ingestion"
            | "factory"
            | "environments"
            | "cluster"
            | "desktop"
            | "all"
    ) {
        let wasm_crates: &[&str] = if matches!(
            stage,
            "web"
                | "knowledge"
                | "ingestion"
                | "factory"
                | "environments"
                | "cluster"
                | "desktop"
                | "all"
        ) {
            &[
                "yunta-domain",
                "yunta-domain-wasm",
                "yunta-protocol",
                "yunta-client",
                "yunta-render",
                "yunta-ui",
            ]
        } else if matches!(stage, "tui" | "server" | "organizations") {
            &[
                "yunta-domain",
                "yunta-protocol",
                "yunta-client",
                "yunta-render",
                "yunta-ui",
            ]
        } else if stage == "engine" {
            &[
                "yunta-domain",
                "yunta-protocol",
                "yunta-client",
                "yunta-render",
            ]
        } else {
            &["yunta-domain"]
        };
        for crate_name in wasm_crates {
            run_cargo(
                &root,
                &[
                    "check",
                    "-p",
                    crate_name,
                    "--target",
                    "wasm32-unknown-unknown",
                    "--locked",
                ],
                "wasm32 check",
            )?;
        }
    }

    if matches!(stage, "desktop" | "all") {
        run_cargo(
            &root,
            &[
                "clippy",
                "--manifest-path",
                "crates/desktop/Cargo.toml",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ],
            "desktop clippy",
        )?;
        run_cargo(
            &root,
            &[
                "test",
                "--manifest-path",
                "crates/desktop/Cargo.toml",
                "--locked",
            ],
            "desktop test",
        )?;
        run_cargo(
            &root,
            &[
                "build",
                "--manifest-path",
                "crates/desktop/Cargo.toml",
                "--bin",
                "yunta-desktop",
                "--locked",
            ],
            "build yunta-desktop",
        )?;
    }

    if stage == "all" {
        let mut doc_cmd = Command::new("cargo");
        doc_cmd
            .current_dir(&root)
            .env("RUSTDOCFLAGS", "-D warnings")
            .args(["doc", "--no-deps", "--document-private-items", "--locked"]);
        let status = doc_cmd
            .status()
            .map_err(|error| format!("cannot run cargo doc: {error}"))?;
        if !status.success() {
            return Err(format!("cargo doc failed with status {status}"));
        }
    }

    println!("phase `{stage}`: passed");
    Ok(())
}

fn run_tests(root: &std::path::Path) -> Result<(), String> {
    let use_nextest = Command::new("cargo")
        .args(["nextest", "--version"])
        .output()
        .is_ok_and(|out| out.status.success());
    if use_nextest {
        run_cargo(root, &["nextest", "run", "--locked"], "nextest")
    } else {
        run_cargo(root, &["test", "--locked"], "test")
    }
}

fn run_cargo(root: &std::path::Path, args: &[&str], label: &str) -> Result<(), String> {
    let status = Command::new("cargo")
        .current_dir(root)
        .args(args)
        .status()
        .map_err(|error| format!("cannot run cargo {label}: {error}"))?;
    if !status.success() {
        return Err(format!("cargo {label} failed with status {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_stage_lists_available_stages() {
        let err = run("nonexistent").unwrap_err();
        assert!(err.contains("unknown stage `nonexistent`"));
        assert!(err.contains("base"));
        assert!(err.contains("domain"));
        assert!(err.contains("all"));
    }
}
