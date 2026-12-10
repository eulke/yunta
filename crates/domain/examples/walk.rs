//! Example binary simulating a workflow walk with gate answers and simulated outputs.
//!
//! Usage:
//! `cargo run -p yunta-domain --example walk -- <workflow.yaml> --config <config.yaml> [--gate depth=quick] [--output nodes.sort.files=3] [--output nodes.plan.tasks=5] [--major-finding]`

use std::process::ExitCode;

use yunta_domain::check::{check_workflow, simulate_walk, CheckContext, WalkOptions};
use yunta_domain::config::parse_single_config;
use yunta_domain::expr::ExprValue;
use yunta_domain::id::{NodeId, OptionId};
use yunta_domain::workflow::parse_workflow;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut workflow_path: Option<String> = None;
    let mut config_path: Option<String> = None;
    let mut opts = WalkOptions::default();

    let mut i = 0usize;
    while i < args.len() {
        match args.get(i).map(String::as_str) {
            Some("--config") => {
                config_path = args.get(i + 1).cloned();
                i += 2;
            }
            Some("--gate") => {
                if let Some(kv) = args.get(i + 1) {
                    if let Some((k, v)) = kv.split_once('=') {
                        if let (Ok(gid), Ok(oid)) = (NodeId::parse(k), OptionId::parse(v)) {
                            opts.gates.insert(gid, oid);
                        }
                    }
                }
                i += 2;
            }
            Some("--output") => {
                if let Some(kv) = args.get(i + 1) {
                    if let Some((k, v)) = kv.split_once('=') {
                        let val = if k.ends_with(".tasks") {
                            ExprValue::DocumentCount(v.parse::<i64>().unwrap_or(0))
                        } else if let Ok(n) = v.parse::<i64>() {
                            ExprValue::Int(n)
                        } else {
                            ExprValue::Text(v.to_string())
                        };
                        opts.outputs.insert(k.to_string(), val);
                    }
                }
                i += 2;
            }
            Some("--major-finding") => {
                opts.simulate_major_finding = true;
                i += 1;
            }
            Some(path) => {
                workflow_path = Some(path.to_string());
                i += 1;
            }
            None => break,
        }
    }

    let Some(wf_path) = workflow_path else {
        eprintln!("usage: walk <workflow.yaml> [--config <config.yaml>] [--gate k=v] [--output k=v] [--major-finding]");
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
        Some(path) => match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|s| parse_single_config(&s).map_err(|e| e.to_string()))
        {
            Ok(c) => c,
            Err(err) => {
                eprintln!("config error: {err}");
                return ExitCode::FAILURE;
            }
        },
        None => yunta_domain::config::Config::default(),
    };

    let checked = match check_workflow(workflow, &config, &CheckContext::default()) {
        Ok(c) => c,
        Err(diags) => {
            for d in diags {
                eprintln!("{d}");
            }
            return ExitCode::FAILURE;
        }
    };

    let trace = simulate_walk(&checked, &opts);
    for entry in &trace.entries {
        let mut line = format!("  {}", entry.node);
        if !entry.note.is_empty() {
            line.push_str(&format!("  [{}]", entry.note));
        }
        if !entry.offered_options.is_empty() {
            let menu: Vec<&str> = entry.offered_options.iter().map(OptionId::as_str).collect();
            line.push_str(&format!("  menu=[{}]", menu.join(", ")));
        }
        if !entry.delivery_invariants.is_empty() {
            let invs: Vec<&str> = entry
                .delivery_invariants
                .iter()
                .map(NodeId::as_str)
                .collect();
            line.push_str(&format!("  delivery_judgment=[{}]", invs.join(", ")));
        }
        println!("{line}");
    }
    if !trace.final_gates.is_empty() {
        let gs: Vec<String> = trace
            .final_gates
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        println!("gates: {}", gs.join(", "));
    }
    ExitCode::SUCCESS
}
