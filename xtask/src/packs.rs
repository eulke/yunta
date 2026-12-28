//! `cargo xtask packs`: validates every bundled workflow pack under `packs/`.
//!
//! Installs each bundled pack through [`yunta_engine::packs::PackManager`] into
//! a temporary checkout (verifying `pack.yaml`, content audit, and `packs.lock`)
//! and validates every bundled workflow file against static checks.

use yunta_domain::breakdown::counted;
use yunta_domain::check::{check_workflow, CheckContext};
use yunta_domain::config::{CommandReportFormat, CommandSpec, Config, RunnerConfig};
use yunta_domain::id::{CommandName, ProviderId, RunnerName};
use yunta_domain::workflow::parse_workflow;

use crate::workspace_root;

/// Validates all bundled packs under `<workspace>/packs/`.
pub fn run() -> Result<(), String> {
    let root = workspace_root()?;
    let packs_dir = root.join("packs");
    let entries = std::fs::read_dir(&packs_dir)
        .map_err(|e| format!("cannot read `{}`: {e}", packs_dir.display()))?;

    let mut cfg = Config::default();
    cfg.run.workspace.test_paths.push("tests/**".to_string());
    for runner in ["builder", "triage", "reviewer", "reviewer-alt", "fixer"] {
        let name = RunnerName::parse(runner).map_err(|e| e.to_string())?;
        let provider = ProviderId::parse("codex").map_err(|e| e.to_string())?;
        cfg.run.runners.insert(
            name,
            RunnerConfig {
                provider,
                model: None,
                effort: None,
                fallback: Vec::new(),
            },
        );
    }
    let test_cmd = CommandName::parse("test").map_err(|e| e.to_string())?;
    cfg.run.commands.insert(
        test_cmd,
        CommandSpec {
            cmd: "cargo test".to_string(),
            network: None,
            secrets: Vec::new(),
            repeatable: true,
            flake_sensitive: false,
            report: CommandReportFormat::default(),
            environment: None,
        },
    );

    let scratch = tempfile::TempDir::new().map_err(|e| format!("cannot create tempdir: {e}"))?;
    let manager = yunta_engine::packs::PackManager::new(
        scratch.path().join("project"),
        scratch.path().join("person"),
    );

    let mut checked_packs = 0usize;
    let mut checked_workflows = 0usize;

    for entry in entries.flatten() {
        let pack_dir = entry.path();
        if !pack_dir.is_dir() || !pack_dir.join("pack.yaml").is_file() {
            continue;
        }
        let summary = manager
            .add_from_dir(&pack_dir, false)
            .map_err(|e| format!("pack `{}` failed install/check: {e}", pack_dir.display()))?;
        let audit = manager
            .audit(false)
            .map_err(|e| format!("pack `{}` audit error: {e}", summary.name))?;
        if !audit.is_empty() {
            return Err(format!(
                "pack `{}` audit findings: {}",
                summary.name,
                audit.join("; ")
            ));
        }

        let wf_dir = pack_dir.join("workflows");
        if wf_dir.is_dir() {
            let mut prompt_files = std::collections::BTreeSet::new();
            collect_pack_files(&pack_dir, &pack_dir, &mut prompt_files);
            let mut known_workflows = std::collections::BTreeSet::new();
            for wf_entry in std::fs::read_dir(&wf_dir)
                .map_err(|e| format!("cannot read `{}`: {e}", wf_dir.display()))?
                .flatten()
            {
                let wf_path = wf_entry.path();
                if wf_path.extension().and_then(|s| s.to_str()) == Some("yaml") {
                    if let Some(stem) = wf_path.file_stem().and_then(|s| s.to_str()) {
                        known_workflows.insert(stem.to_string());
                        known_workflows.insert(format!("{}/{stem}", summary.publisher));
                    }
                }
            }
            let ctx = CheckContext {
                known_workflows,
                known_prompt_files: Some(prompt_files),
                ..CheckContext::default()
            };
            for wf_entry in std::fs::read_dir(&wf_dir)
                .map_err(|e| format!("cannot read `{}`: {e}", wf_dir.display()))?
                .flatten()
            {
                let wf_path = wf_entry.path();
                if wf_path.extension().and_then(|s| s.to_str()) != Some("yaml") {
                    continue;
                }
                let raw_wf = std::fs::read_to_string(&wf_path)
                    .map_err(|e| format!("cannot read `{}`: {e}", wf_path.display()))?;
                let parsed = parse_workflow(&raw_wf)
                    .map_err(|e| format!("invalid workflow `{}`: {e}", wf_path.display()))?;
                check_workflow(parsed, &cfg, &ctx).map_err(|diags| {
                    let msg = diags
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ");
                    format!("workflow `{}` failed checks: {msg}", wf_path.display())
                })?;
                checked_workflows += 1;
            }
        }
        checked_packs += 1;
    }

    if checked_packs == 0 {
        return Err("no bundled packs found under `packs/`".to_string());
    }
    let packs = counted(checked_packs, "bundled pack", "bundled packs");
    let workflows = counted(checked_workflows, "workflow", "workflows");
    println!("packs: {packs} and {workflows} verified");
    Ok(())
}

fn collect_pack_files(
    root: &std::path::Path,
    dir: &std::path::Path,
    out: &mut std::collections::BTreeSet<String>,
) {
    for entry in walkdir::WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_file() {
            if let Ok(rel) = entry.path().strip_prefix(root) {
                out.insert(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}
