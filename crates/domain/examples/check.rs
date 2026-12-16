//! Example binary checking a workflow YAML file against a config file.
//!
//! Usage:
//! `cargo run -p yunta-domain --example check -- <workflow.yaml> --config <config.yaml> [--profile untrusted-safe]`

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;

use yunta_domain::check::{check_workflow, CheckContext, CheckProfile};
use yunta_domain::config::parse_single_config;
use yunta_domain::workflow::parse_workflow;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut workflow_path: Option<String> = None;
    let mut config_path: Option<String> = None;
    let mut profile = CheckProfile::Standard;

    let mut i = 0usize;
    while i < args.len() {
        match args.get(i).map(String::as_str) {
            Some("--config") => {
                config_path = args.get(i + 1).cloned();
                i += 2;
            }
            Some("--profile") => {
                if args.get(i + 1).map(String::as_str) == Some("untrusted-safe") {
                    profile = CheckProfile::UntrustedSafe;
                }
                i += 2;
            }
            Some(path) => {
                workflow_path = Some(path.to_string());
                i += 1;
            }
            None => break,
        }
    }

    let Some(wf_path) = workflow_path else {
        eprintln!(
            "usage: check <workflow.yaml> [--config <config.yaml>] [--profile untrusted-safe]"
        );
        return ExitCode::FAILURE;
    };

    let wf_src = match std::fs::read_to_string(&wf_path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error reading `{wf_path}`: {err}");
            return ExitCode::FAILURE;
        }
    };
    let workflow = match parse_workflow(&wf_src) {
        Ok(w) => w,
        Err(err) => {
            eprintln!("parse error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let config = match config_path {
        Some(path) => {
            let cfg_src = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error reading `{path}`: {err}");
                    return ExitCode::FAILURE;
                }
            };
            match parse_single_config(&cfg_src) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("config error: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
        None => yunta_domain::config::Config::default(),
    };

    let known_prompt_files = collect_prompt_files(Path::new(&wf_path));
    let ctx = CheckContext {
        profile,
        known_workflows: BTreeSet::new(),
        known_prompt_files,
        prompt_file_contents: BTreeMap::new(),
        call_depth: 0,
        ..CheckContext::default()
    };

    match check_workflow(workflow, &config, &ctx) {
        Ok(checked) => {
            println!(
                "ok: `{wf_path}` passed check ({} nodes, {} invariants)",
                checked.workflow.nodes.len(),
                checked.invariants.len()
            );
            ExitCode::SUCCESS
        }
        Err(diags) => {
            for diag in &diags {
                eprintln!("{diag}");
            }
            ExitCode::FAILURE
        }
    }
}

fn collect_prompt_files(workflow_path: &Path) -> Option<BTreeSet<String>> {
    let wf_dir = workflow_path.parent()?;
    let pack_root = wf_dir.parent().unwrap_or(wf_dir);
    let mut found = BTreeSet::new();
    for base in [wf_dir, pack_root] {
        let prompts_dir = base.join("prompts");
        if prompts_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&prompts_dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        found.insert(format!("prompts/{name}"));
                    }
                }
            }
        }
    }
    (!found.is_empty()).then_some(found)
}
